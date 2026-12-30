use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::core::PCWSTR;
use windows_sys::w;

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const ITEM: PCWSTR = w!("Clippy");

pub enum Change {
    Enabled,
    Disabled,
    DisabledAfterExit,
}

struct Install {
    copy: PathBuf,
    key_path: PCWSTR,
}

impl Install {
    fn current_user() -> io::Result<Self> {
        let base = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| io::Error::other("LOCALAPPDATA is unavailable."))?;
        Ok(Self {
            copy: PathBuf::from(base)
                .join("Clippy")
                .join("Autostart")
                .join("Clippy.exe"),
            key_path: RUN,
        })
    }

    fn command(&self) -> io::Result<Vec<u16>> {
        quoted_command(&self.copy)
    }

    fn registered(&self) -> io::Result<bool> {
        let mut value = [0u16; 261];
        let mut size = size_of_val(&value) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                self.key_path,
                ITEM,
                RRF_RT_REG_SZ,
                null_mut(),
                value.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Ok(false);
        }
        check(status)?;
        Ok(value.get(..size as usize / 2) == Some(self.command()?.as_slice()))
    }

    fn enable(&self, source: &Path) -> io::Result<()> {
        let command = self.command()?;
        let key = Key::create(self.key_path)?;
        let already_staged =
            fs::canonicalize(source)? == fs::canonicalize(&self.copy).unwrap_or_default();
        let was_present = self.copy.is_file();
        if !already_staged {
            publish_copy(source, &self.copy)?;
        }
        let result = check(unsafe {
            RegSetValueExW(
                key.0,
                ITEM,
                0,
                REG_SZ,
                command.as_ptr().cast(),
                size_of_val(command.as_slice()) as u32,
            )
        });
        if result.is_err() && !was_present {
            let _ = fs::remove_file(&self.copy);
        }
        result
    }

    fn unregister(&self) -> io::Result<()> {
        if !self.registered()? {
            return Ok(());
        }
        let key = Key::open(self.key_path)?;
        let status = unsafe { RegDeleteValueW(key.0, ITEM) };
        if status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            check(status)
        }
    }
}

fn quoted_command(path: &Path) -> io::Result<Vec<u16>> {
    let mut command = vec![u16::from(b'"')];
    command.extend(path.as_os_str().encode_wide());
    command.extend([u16::from(b'"'), 0]);
    if command.len() > 261 {
        return Err(io::Error::other("The Windows startup path is too long."));
    }
    Ok(command)
}

fn check(status: WIN32_ERROR) -> io::Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}

struct Key(HKEY);

impl Key {
    fn create(path: PCWSTR) -> io::Result<Self> {
        let mut key = null_mut();
        check(unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path,
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut key,
                null_mut(),
            )
        })?;
        Ok(Self(key))
    }

    fn open(path: PCWSTR) -> io::Result<Self> {
        let mut key = null_mut();
        check(unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path, 0, KEY_SET_VALUE, &mut key) })?;
        Ok(Self(key))
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

struct Lock(HANDLE);

impl Lock {
    fn acquire() -> io::Result<Self> {
        unsafe {
            let handle = CreateMutexW(null(), 0, w!(r"Local\Clippy.AutostartSettings"));
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let wait = WaitForSingleObject(handle, 3_000);
            if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
                CloseHandle(handle);
                return Err(io::Error::other(
                    "Another Clippy process is updating Autostart.",
                ));
            }
            Ok(Self(handle))
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

pub fn enabled() -> bool {
    Install::current_user()
        .and_then(|install| install.registered())
        .unwrap_or(false)
}

pub fn toggle() -> io::Result<Change> {
    let _guard = Lock::acquire()?;
    let install = Install::current_user()?;
    if !install.registered()? {
        install.enable(&std::env::current_exe()?)?;
        return Ok(Change::Enabled);
    }

    install.unregister()?;
    match remove_file(&install.copy) {
        Ok(()) => Ok(Change::Disabled),
        Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)) => {
            queue_cleanup()?;
            Ok(Change::DisabledAfterExit)
        }
        Err(error) => Err(error),
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn publish_copy(source: &Path, target: &Path) -> io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("The Autostart folder is unavailable."))?;
    fs::create_dir_all(parent)?;
    let partial = target.with_extension(format!("{}.part", std::process::id()));
    // Stage in the destination directory and atomically replace the old copy.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)?;
    let result = fs::copy(source, &partial)
        .and_then(|_| OpenOptions::new().write(true).open(&partial)?.sync_all())
        .and_then(|_| fs::rename(&partial, target));
    if result.is_err() {
        let _ = remove_file(&partial);
    }
    result
}

fn maintenance_dir() -> PathBuf {
    std::env::temp_dir()
        .join("Clippy")
        .join("Autostart maintenance")
}

fn is_helper(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|s| s.strip_prefix("cleanup-"))
        .and_then(|s| s.strip_suffix(".exe"))
        .is_some_and(|prefix| {
            let number =
                |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
            prefix
                .split_once('-')
                .is_some_and(|(pid, stamp)| number(pid) && number(stamp))
        })
}

fn queue_cleanup() -> io::Result<()> {
    let folder = maintenance_dir();
    fs::create_dir_all(&folder)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let helper = folder.join(format!("cleanup-{pid}-{now}.exe"));
    publish_copy(&std::env::current_exe()?, &helper)?;
    if let Err(error) = Command::new(&helper)
        .arg("--cleanup-autostart")
        .arg(pid.to_string())
        .spawn()
    {
        let _ = remove_file(&helper);
        return Err(error);
    }
    Ok(())
}

pub fn cleanup_after_exit(parent: u32) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if parent == 0
        || parent == std::process::id()
        || exe.parent() != Some(maintenance_dir().as_path())
        || !exe.file_name().is_some_and(is_helper)
    {
        return;
    }

    unsafe {
        let other = OpenProcess(PROCESS_SYNCHRONIZE, 0, parent);
        if !other.is_null() {
            WaitForSingleObject(other, INFINITE);
            CloseHandle(other);
        }
    }
    for _ in 0..10 {
        let Ok(_guard) = Lock::acquire() else {
            continue;
        };
        let Ok(install) = Install::current_user() else {
            break;
        };
        match install.registered() {
            Ok(false) if remove_file(&install.copy).is_err() => {}
            _ => break,
        }
        drop(_guard);
        std::thread::sleep(Duration::from_millis(300));
    }
}

pub fn clean_retired_helpers() {
    let Ok(entries) = fs::read_dir(maintenance_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if is_helper(&entry.file_name()) && entry.file_type().is_ok_and(|ty| ty.is_file()) {
            let _ = remove_file(&entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_command_keeps_windows_paths_with_spaces_and_unicode_intact() {
        let path = Path::new(r"C:\Users\Тест Windows\Clippy\Autostart\Clippy.exe");
        let command = quoted_command(path).unwrap();
        let value = String::from_utf16(&command[..command.len() - 1]).unwrap();
        assert_eq!(value, format!("\"{}\"", path.display()));
    }

    #[test]
    fn independent_startup_copy_survives_moving_the_source_and_unregisters_cleanly() {
        let seed = crate::reserve_clip().unwrap();
        let dir = seed.with_extension("autostart tests");
        fs::create_dir(&dir).unwrap();
        let source = dir.join("Clippy from Downloads.exe");
        let moved = dir.join("Moved copy.exe");
        fs::write(&source, b"test source").unwrap();
        // Use an isolated test key, never the real Windows Run key.
        let leaf = format!(r"Software\ClippyAutostartTest-{}", std::process::id());
        let key: Vec<_> = leaf.encode_utf16().chain([0]).collect();
        let install = Install {
            copy: dir.join("Autostart").join("Clippy.exe"),
            key_path: key.as_ptr(),
        };
        assert!(!install.registered().unwrap());
        install.enable(&source).unwrap();
        fs::rename(&source, &moved).unwrap();
        assert!(install.registered().unwrap());
        assert_eq!(fs::read(&install.copy).unwrap(), b"test source");
        install.unregister().unwrap();
        assert!(!install.registered().unwrap());
        assert_eq!(
            unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, key.as_ptr()) },
            ERROR_SUCCESS
        );
        fs::remove_file(&install.copy).unwrap();
        fs::remove_dir(install.copy.parent().unwrap()).unwrap();
        fs::remove_file(moved).unwrap();
        fs::remove_dir(dir).unwrap();
        fs::remove_file(seed).unwrap();
    }
}
