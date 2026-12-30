use std::fs::{self, FileTimes, OpenOptions};
use std::io;
use std::os::windows::fs::FileTimesExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Retention {
    #[default]
    One = 1,
    Two = 2,
    Five = 5,
    Ten = 10,
}

impl Retention {
    pub const ALL: [Self; 4] = [Self::One, Self::Two, Self::Five, Self::Ten];

    pub fn from_minutes(minutes: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|value| *value as u8 == minutes)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::One => "1 min",
            Self::Two => "2 min",
            Self::Five => "5 min",
            Self::Ten => "10 min",
        }
    }

    fn lifetime(self) -> Duration {
        Duration::from_secs(u64::from(self as u8) * 60)
    }
}
const RETRY: Duration = Duration::from_secs(5);
static NEXT_CLIP: AtomicU64 = AtomicU64::new(0);

fn directory() -> PathBuf {
    std::env::temp_dir().join("ClipRegion")
}

#[cfg(test)]
pub fn reserve_clip() -> io::Result<PathBuf> {
    reserve(Retention::One)
}

pub fn reserve(retention: Retention) -> io::Result<PathBuf> {
    let dir = directory();
    fs::create_dir_all(&dir)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let id = nanos * 1_000_000 + u128::from(NEXT_CLIP.fetch_add(1, Ordering::Relaxed) % 1_000_000);
    let path = dir.join(format!(
        "clip-{}-{id}-{}.part.mp4",
        std::process::id(),
        retention as u8
    ));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok(path)
}

pub fn complete_clip(staging_path: &Path) -> io::Result<PathBuf> {
    let stem = staging_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".part.mp4"))
        .ok_or_else(|| io::Error::other("Invalid temporary clip name"))?;
    let ready = staging_path.with_file_name(format!("{stem}.mp4"));
    // Windows keeps the creation time on rename. Start the shared expiry clock
    // while the file still has a staging name, before it is offered for paste.
    set_creation(staging_path, SystemTime::now())?;
    fs::rename(staging_path, &ready)?;
    Ok(ready)
}

fn set_creation(path: &Path, when: SystemTime) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_times(FileTimes::new().set_created(when))
}

#[cfg(test)]
pub fn owned_clip_name(name: &str) -> bool {
    name.ends_with(".mp4") && !name.ends_with(".part.mp4") && file_retention(name).is_some()
}

fn file_retention(name: &str) -> Option<Retention> {
    let staging = name.ends_with(".part.mp4");
    let suffix = if staging { ".part.mp4" } else { ".mp4" };
    let mut fields = name.strip_prefix("clip-")?.strip_suffix(suffix)?.split('-');
    let number = |s: &str| !s.is_empty() && s.bytes().all(|byte| byte.is_ascii_digit());
    if !number(fields.next()?) || !number(fields.next()?) {
        return None;
    }
    let value = match fields.next() {
        Some(minutes) => Retention::from_minutes(minutes.parse().ok()?)?,
        None => Retention::One,
    };
    if fields.next().is_some() {
        return None;
    }
    Some(if staging { Retention::One } else { value })
}

fn remaining(path: &Path, now: SystemTime) -> io::Result<Duration> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(io::Error::other("Expected a regular clip file"));
    }
    let saved = metadata.created().or_else(|_| metadata.modified())?;
    let age = now.duration_since(saved).unwrap_or_default();
    let keep = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(file_retention)
        .ok_or_else(|| io::Error::other("Invalid clip filename"))?;
    Ok(keep.lifetime().saturating_sub(age))
}

pub fn expire_by_name(name: &str) {
    if file_retention(name).is_some() {
        expire(&directory().join(name));
    }
}

fn expire(path: &Path) {
    loop {
        match remaining(path, SystemTime::now()) {
            Ok(delay) if delay.is_zero() => break,
            Ok(delay) => std::thread::sleep(delay.min(RETRY)),
            Err(_) => return,
        }
    }
    for _ in 0..120 {
        match fs::remove_file(path) {
            Ok(()) => return,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(RETRY),
        }
    }
}

pub fn schedule(path: PathBuf) {
    let child = std::env::current_exe().and_then(|exe| {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("Invalid clip filename"))?;
        std::process::Command::new(exe)
            .arg("--expire")
            .arg(name)
            .spawn()
    });
    if child.is_err() {
        let _ = std::thread::Builder::new()
            .name("clip-expiry".into())
            .spawn(move || expire(&path));
    }
}

pub fn recover() {
    recover_in(&directory(), schedule);
}

fn recover_in(folder: &Path, mut queue: impl FnMut(PathBuf)) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if !name.to_str().is_some_and(|s| file_retention(s).is_some()) {
            continue;
        }
        if let Ok(wait) = remaining(&path, now)
            && (!wait.is_zero() || fs::remove_file(&path).is_err())
        {
            queue(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_age(path: &Path, seconds: u64) {
        fs::write(path, b"test only").unwrap();
        let now = SystemTime::now();
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_times(
            FileTimes::new()
                .set_created(now - Duration::from_secs(seconds))
                .set_modified(now),
        )
        .unwrap();
    }

    #[test]
    fn startup_removes_stale_and_preserves_young_and_unrelated_files() {
        let seed = reserve_clip().unwrap();
        let folder = seed.with_extension("recovery-test");
        fs::create_dir(&folder).unwrap();
        let stale = folder.join("clip-1-123.mp4");
        let young = folder.join("clip-1-124.mp4");
        let partial = folder.join("clip-1-125.part.mp4");
        let unrelated = folder.join("keep.mp4");
        set_age(&stale, 61);
        set_age(&young, 22);
        set_age(&partial, 67);
        set_age(&unrelated, 120);

        let mut queued = Vec::new();
        recover_in(&folder, |p| queued.push(p));
        assert_eq!(queued, std::slice::from_ref(&young));
        assert!(!stale.exists() && !partial.exists() && unrelated.exists());
        let wait = remaining(&young, SystemTime::now()).unwrap();
        assert!((Duration::from_secs(35)..=Duration::from_secs(39)).contains(&wait));

        for p in [young, unrelated, seed] {
            fs::remove_file(p).unwrap();
        }
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn every_clip_keeps_its_own_duration_after_restart() {
        assert_eq!(file_retention("clip-1-1.mp4"), Some(Retention::One));
        assert_eq!(file_retention("clip-1-1-10.mp4"), Some(Retention::Ten));
        assert_eq!(file_retention("clip-1-1-5.mp4"), Some(Retention::Five));
        assert_eq!(file_retention("clip-1-1-2.mp4"), Some(Retention::Two));
        assert_eq!(file_retention("clip-1-1-3.mp4"), None);
        assert_eq!(file_retention("clip-1-1-10.part.mp4"), Some(Retention::One));
    }

    #[test]
    fn finishing_a_long_clip_gives_the_result_a_fresh_minute() {
        let staging = reserve_clip().unwrap();
        set_age(&staging, 300);
        let finished = complete_clip(&staging).unwrap();
        assert!(!staging.exists());
        assert!(remaining(&finished, SystemTime::now()).unwrap() > Duration::from_secs(58));
        assert!(owned_clip_name(
            finished.file_name().unwrap().to_str().unwrap()
        ));
        fs::remove_file(finished).unwrap();
    }
}
