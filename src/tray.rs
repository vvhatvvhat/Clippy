use crate::border::{self, Surface};
use crate::settings::{self, Config};
use crate::{
    AppResult, Region,
    clips::{self, Retention},
    file_drop, recorder,
};
use crate::{palette::Accent, selection_paint};
use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Ole::CF_HDROP;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::PCWSTR;
use windows_sys::w;

const MAIN: PCWSTR = w!("Clippy.Main");
const SELECTION: PCWSTR = w!("Clippy.Selection");
const BORDER: PCWSTR = w!("Clippy.Border");
const TRAY_MESSAGE: u32 = WM_APP + 1;
const REGION_MESSAGE: u32 = WM_APP + 2;
const HOTKEY: i32 = 1;
const POLL_JOB: usize = 1;
const TRAY_ID: u32 = 1;
const NIN_KEYSELECT_EVENT: u32 = NIN_SELECT | 1;
const MENU_RECORD: usize = 100;
const MENU_EXIT: usize = 101;
const MENU_SETTINGS: usize = 102;
const MENU_AUTOSTART: usize = 103;
const MENU_RETENTION_FIRST: usize = 120;
const POLL_GLOW: usize = 2;

type Drag = ((i32, i32), (i32, i32));

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static SELECTION_ACCENT: Cell<Accent> = const { Cell::new(Accent::Purple) };
    static DRAG: Cell<Option<Drag>> = const { Cell::new(None) };
    static SELECTION_RESULT: Cell<Option<Region>> = const { Cell::new(None) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

struct Instance(HANDLE);

impl Instance {
    fn lock() -> AppResult<Option<Self>> {
        Self::lock_named(w!(r"Local\Clippy.SingleInstance"))
    }

    fn lock_named(name: PCWSTR) -> AppResult<Option<Self>> {
        unsafe {
            let handle = CreateMutexW(null(), 0, name);
            if handle.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let lock = Self(handle);
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return Ok(None);
            }
            Ok(Some(lock))
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct Job {
    stop: Arc<AtomicBool>,
    worker: Thread,
    output: mpsc::Receiver<Result<(PathBuf, crate::audio::AudioAvailability, Retention), String>>,
}

struct App {
    hwnd: HWND,
    instance: HINSTANCE,
    idle_icon: HICON,
    recording_icon: HICON,
    selection: HWND,
    border: Vec<Surface>,
    border_animation: Option<(Region, Instant)>,
    job: Option<Job>,
    closing: bool,
    config: Config,
    hotkey_id: i32,
    modern_tray: bool,
    last_tray_click: Option<Instant>,
}

pub fn run() -> AppResult<()> {
    let Some(_lock) = Instance::lock()? else {
        return Ok(());
    };
    crate::autostart::clean_retired_helpers();
    unsafe {
        // All window coordinates and all GDI coordinates use physical pixels.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        let embedded = LoadImageW(instance, 1usize as PCWSTR, IMAGE_ICON, 32, 32, 0) as HICON;
        let idle_icon = if embedded.is_null() {
            make_icon(false)
        } else {
            embedded
        };
        let recording_icon = make_icon(true);
        let app = App {
            hwnd: null_mut(),
            instance,
            idle_icon,
            recording_icon,
            selection: null_mut(),
            border: Vec::new(),
            border_animation: None,
            job: None,
            closing: false,
            config: Config::load(),
            hotkey_id: 0,
            modern_tray: false,
            last_tray_click: None,
        };

        register(instance, MAIN, Some(main_proc))?;
        register(instance, SELECTION, Some(selection_proc))?;
        register(instance, BORDER, Some(border_proc))?;
        settings::register(instance)?;
        let hwnd = create_window(instance, MAIN, 0, null_mut(), (0, 0, 0, 0));
        if hwnd.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let mut app = app;
        app.hwnd = hwnd;
        app.hotkey_id = if app.config.hotkey.register(hwnd, HOTKEY) {
            HOTKEY
        } else {
            0
        };
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        if !app.add_icon() {
            return Err("Could not add Clippy to the system tray.".into());
        }
        if app.hotkey_id == 0 {
            app.notify(
                "Hotkey unavailable",
                "Click the tray icon to record, or choose another hotkey in Settings.",
                true,
            );
        }
        clips::recover();
        APP.with_borrow_mut(|slot| *slot = Some(app));
        let mut message = MSG::default();
        loop {
            match GetMessageW(&mut message, null_mut(), 0, 0) {
                -1 => return Err(io::Error::last_os_error().into()),
                0 => break,
                _ => {
                    if !settings::dispatch_dialog(&message) {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
        }
        APP.with_borrow_mut(|slot| *slot = None);
        Ok(())
    }
}

pub fn startup_error(message: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(message).as_ptr(),
            w!("Clippy"),
            MB_OK | MB_ICONERROR,
        );
    }
}

impl App {
    fn tray_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        }
    }

    fn set_status(&self, data: &mut NOTIFYICONDATAW) {
        let recording = self.job.is_some() && !self.border.is_empty();
        data.uFlags |= NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.hIcon = if recording {
            self.recording_icon
        } else {
            self.idle_icon
        };
        let key = if self.hotkey_id == 0 {
            String::from("Click")
        } else {
            self.config.hotkey.label()
        };
        let text = if recording {
            format!("Clippy · recording · {key}")
        } else if self.job.is_some() {
            "Clippy · saving video".to_string()
        } else {
            format!("Clippy · record a region · {key}")
        };
        assign(&mut data.szTip, &text);
    }

    unsafe fn add_icon(&mut self) -> bool {
        let mut data = self.tray_data();
        self.set_status(&mut data);
        data.uFlags |= NIF_MESSAGE;
        data.uCallbackMessage = TRAY_MESSAGE;
        unsafe {
            if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
                return false;
            }
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            self.modern_tray = Shell_NotifyIconW(NIM_SETVERSION, &data) != 0;
            true
        }
    }

    unsafe fn status(&self) {
        let mut data = self.tray_data();
        self.set_status(&mut data);
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    unsafe fn notify(&self, title: &str, message: &str, error: bool) {
        let mut data = self.tray_data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = if error { NIIF_ERROR } else { NIIF_INFO } | NIIF_NOSOUND;
        assign(&mut data.szInfoTitle, title);
        assign(&mut data.szInfo, message);
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    unsafe fn toggle(&mut self) {
        unsafe {
            if self.closing {
                return;
            }
            if self.job.is_some() {
                self.stop();
            } else if !self.selection.is_null() {
                self.hide_selection();
            } else {
                self.select();
            }
        }
    }

    unsafe fn select(&mut self) {
        unsafe {
            let Region {
                x,
                y,
                width,
                height,
            } = desktop_region();
            DRAG.set(None);
            SELECTION_RESULT.set(None);
            SELECTION_ACCENT.set(self.config.accent);
            self.selection = create_window(
                self.instance,
                SELECTION,
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                self.hwnd,
                (x, y, width, height),
            );
            if self.selection.is_null() {
                self.notify(
                    "Selection unavailable",
                    "Could not open the selection overlay.",
                    true,
                );
                return;
            }
            SetLayeredWindowAttributes(
                self.selection,
                selection_paint::KEY,
                135,
                LWA_ALPHA | LWA_COLORKEY,
            );
            SetWindowDisplayAffinity(self.selection, WDA_EXCLUDEFROMCAPTURE);
            ShowWindow(self.selection, SW_SHOW);
            SetForegroundWindow(self.selection);
            SetFocus(self.selection);
        }
    }

    unsafe fn hide_selection(&mut self) {
        DRAG.set(None);
        selection_paint::release();
        if !self.selection.is_null() {
            unsafe {
                DestroyWindow(self.selection);
            }
            self.selection = null_mut();
        }
    }

    unsafe fn show_border(&mut self, area: Region) -> bool {
        unsafe {
            let mut anim = 0_i32;
            let animate = SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut anim as *mut i32).cast(),
                0,
            ) != 0
                && anim != 0;
            let result = (|| -> io::Result<()> {
                for rect in border::strips(area) {
                    let hwnd = create_window(
                        self.instance,
                        BORDER,
                        WS_EX_TOPMOST
                            | WS_EX_TOOLWINDOW
                            | WS_EX_NOACTIVATE
                            | WS_EX_TRANSPARENT
                            | WS_EX_LAYERED,
                        self.hwnd,
                        rect,
                    );
                    if hwnd.is_null() {
                        return Err(io::Error::last_os_error());
                    }
                    let mut surface = Surface::new(hwnd, rect)?;
                    surface.draw(area, Duration::ZERO, animate, self.config.accent)?;
                    if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    self.border.push(surface);
                }
                Ok(())
            })();
            if result.is_err() {
                self.hide_border();
                return false;
            }
            if animate && SetTimer(self.hwnd, POLL_GLOW, 32, None) != 0 {
                self.border_animation = Some((area, Instant::now()));
            }
            for surface in &self.border {
                ShowWindow(surface.window, SW_SHOWNOACTIVATE);
            }
        }
        true
    }

    unsafe fn advance_glow(&mut self) {
        if let Some((area, began)) = self.border_animation {
            for surface in &mut self.border {
                let _ = surface.draw(area, began.elapsed(), true, self.config.accent);
            }
        }
    }

    unsafe fn hide_border(&mut self) {
        self.border_animation = None;
        if !self.hwnd.is_null() {
            unsafe {
                KillTimer(self.hwnd, POLL_GLOW);
            }
        }
        self.border.clear();
    }

    unsafe fn start(&mut self, region: Region) {
        unsafe {
            if !self.show_border(region) {
                self.notify(
                    "Could not start recording",
                    "Windows could not exclude the recording outline from capture.",
                    true,
                );
                return;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let config = self.config;
            let (sender, output) = mpsc::sync_channel(1);
            let spawned = thread::Builder::new()
                .name("recorder".into())
                .spawn(move || {
                    let result = clips::reserve(config.retention)
                        .map_err(|e| e.to_string())
                        .and_then(|path| {
                            match recorder::record(
                                region,
                                &path,
                                &thread_stop,
                                config.sounds,
                                config.motion,
                            )
                            .and_then(|audio| {
                                Ok((clips::complete_clip(&path)?, audio, config.retention))
                            }) {
                                Ok(recording) => Ok(recording),
                                Err(error) => {
                                    let _ = std::fs::remove_file(path);
                                    Err(error.to_string())
                                }
                            }
                        });
                    let _ = sender.send(result);
                });
            match spawned {
                Ok(thread) => {
                    self.job = Some(Job {
                        stop,
                        worker: thread.thread().clone(),
                        output,
                    });
                    SetTimer(self.hwnd, POLL_JOB, 60, None);
                    self.status();
                }
                Err(error) => {
                    self.hide_border();
                    self.notify("Could not start recording", &error.to_string(), true);
                }
            }
        }
    }

    unsafe fn stop(&mut self) {
        if let Some(job) = &self.job {
            job.stop.store(true, Ordering::Release);
            job.worker.unpark();
            unsafe {
                self.hide_border();
                self.status();
            }
        }
    }

    unsafe fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        let outcome = match job.output.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The recording process ended unexpectedly.".into())
            }
        };
        self.job = None;
        unsafe {
            KillTimer(self.hwnd, POLL_JOB);
            self.hide_border();
            self.status();
            match outcome {
                Ok((path, audio, retention)) => match publish(self.hwnd, &path) {
                    Ok(()) => {
                        clips::schedule(path);
                        let audio_status = match (audio.system, audio.microphone) {
                            (true, true) => "",
                            (true, false) => " Microphone unavailable.",
                            (false, true) => " System audio unavailable.",
                            (false, false) => " Audio devices unavailable.",
                        };
                        let message = format!(
                            "Ctrl+V to paste · kept for {}.{audio_status}",
                            retention.label()
                        );
                        self.notify("Video copied", &message, false);
                    }
                    Err(error) => {
                        let _ = std::fs::remove_file(&path);
                        self.notify("Could not copy video", &error.to_string(), true);
                    }
                },
                Err(error) => self.notify("Recording error", &error, true),
            }
            if self.closing {
                PostQuitMessage(0);
            }
        }
    }

    unsafe fn menu(&mut self) {
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            let title = if self.job.is_some() {
                w!("Stop recording")
            } else {
                w!("Record region")
            };
            AppendMenuW(menu, MF_STRING, MENU_RECORD, title);
            AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Settings…"));
            let retention_menu = CreatePopupMenu();
            if !retention_menu.is_null() {
                for (index, retention) in Retention::ALL.into_iter().enumerate() {
                    let flags = MF_STRING
                        | if retention == self.config.retention {
                            MF_CHECKED
                        } else {
                            MF_UNCHECKED
                        };
                    AppendMenuW(
                        retention_menu,
                        flags,
                        MENU_RETENTION_FIRST + index,
                        wide(retention.label()).as_ptr(),
                    );
                }
                if AppendMenuW(
                    menu,
                    MF_POPUP | MF_STRING,
                    retention_menu as usize,
                    w!("Delete after"),
                ) == 0
                {
                    DestroyMenu(retention_menu);
                }
            }
            let autostart_flags = MF_STRING
                | if crate::autostart::enabled() {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
            AppendMenuW(menu, autostart_flags, MENU_AUTOSTART, w!("Autostart"));
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("Exit"));
            let mut pos = POINT::default();
            GetCursorPos(&mut pos);
            SetForegroundWindow(self.hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                pos.x,
                pos.y,
                0,
                self.hwnd,
                null(),
            );
            DestroyMenu(menu);
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            match command as usize {
                MENU_RECORD => self.toggle(),
                MENU_SETTINGS => {
                    if let Err(error) = settings::open(self.instance, self.hwnd, self.config) {
                        self.notify("Could not open Settings", &error.to_string(), true);
                    }
                }
                MENU_AUTOSTART => match crate::autostart::toggle() {
                    Ok(crate::autostart::Change::Enabled) => self.notify(
                        "Autostart enabled",
                        "Clippy will start when you sign in to Windows.",
                        false,
                    ),
                    Ok(crate::autostart::Change::Disabled) => {
                        self.notify("Autostart disabled", "The startup copy was removed.", false)
                    }
                    Ok(crate::autostart::Change::DisabledAfterExit) => self.notify(
                        "Autostart disabled",
                        "The startup copy will be removed after Clippy exits.",
                        false,
                    ),
                    Err(error) => {
                        self.notify("Could not update Autostart", &error.to_string(), true)
                    }
                },
                MENU_EXIT => self.quit(),
                id if (MENU_RETENTION_FIRST..MENU_RETENTION_FIRST + Retention::ALL.len())
                    .contains(&id) =>
                {
                    let mut next = self.config;
                    next.retention = Retention::ALL[id - MENU_RETENTION_FIRST];
                    if next.save().is_ok() {
                        self.config = next;
                        settings::sync_retention(next.retention);
                    } else {
                        self.notify(
                            "Settings were not saved",
                            "Could not change the clip retention time.",
                            true,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    unsafe fn save_settings(&mut self) {
        let Some(proposed) = settings::proposed() else {
            return;
        };
        let replace = self.hotkey_id == 0 || self.config.hotkey != proposed.hotkey;
        let next_id = if self.hotkey_id == HOTKEY {
            HOTKEY + 1
        } else {
            HOTKEY
        };
        unsafe {
            if replace && !proposed.hotkey.register(self.hwnd, next_id) {
                settings::error("That hotkey is unavailable. Try another one.");
                return;
            }
            if proposed.save().is_err() {
                if replace {
                    UnregisterHotKey(self.hwnd, next_id);
                }
                settings::error("Could not save settings to disk.");
                return;
            }
            if replace {
                if self.hotkey_id != 0 {
                    UnregisterHotKey(self.hwnd, self.hotkey_id);
                }
                self.hotkey_id = next_id;
            }
            self.config = proposed;
            self.status();
            settings::close();
        }
    }

    unsafe fn tray_click(&mut self) {
        let now = Instant::now();
        if self
            .last_tray_click
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(220))
        {
            return;
        }
        self.last_tray_click = Some(now);
        unsafe {
            settings::close();
            self.toggle();
        }
    }

    unsafe fn quit(&mut self) {
        self.closing = true;
        unsafe {
            settings::close();
            self.hide_selection();
            if self.job.is_some() {
                self.stop();
            } else {
                PostQuitMessage(0);
            }
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        unsafe {
            self.hide_selection();
            self.hide_border();
            if !self.hwnd.is_null() {
                Shell_NotifyIconW(NIM_DELETE, &self.tray_data());
                if self.hotkey_id != 0 {
                    UnregisterHotKey(self.hwnd, self.hotkey_id);
                }
                DestroyWindow(self.hwnd);
            }
            if !self.idle_icon.is_null() {
                DestroyIcon(self.idle_icon);
            }
            if !self.recording_icon.is_null() {
                DestroyIcon(self.recording_icon);
            }
        }
    }
}

unsafe extern "system" fn main_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_created = TASKBAR_CREATED.get();
    let action: Option<unsafe fn(&mut App)> = match msg {
        WM_HOTKEY => Some(App::toggle),
        WM_TIMER if wparam == POLL_GLOW => Some(App::advance_glow),
        settings::SAVE_MESSAGE => Some(App::save_settings),
        WM_TIMER if wparam == POLL_JOB => Some(App::poll),
        WM_DISPLAYCHANGE => Some(display_changed),
        WM_CLOSE => Some(App::quit),
        TRAY_MESSAGE => Some(App::tray_click),
        REGION_MESSAGE => Some(handle_selection),
        _ if taskbar_created != 0 && msg == taskbar_created => Some(restore_tray),
        _ => None,
    };
    if let Some(action) = action {
        // Some Win32 calls deliver messages synchronously while this callback is active.
        let _ = APP.try_with(|slot| {
            if let Ok(mut app) = slot.try_borrow_mut()
                && let Some(app) = app.as_mut()
                && (msg != REGION_MESSAGE || app.selection as usize == wparam)
            {
                unsafe {
                    match msg {
                        WM_HOTKEY if app.hotkey_id != 0 && wparam == app.hotkey_id as usize => {
                            if settings::is_open() {
                                settings::capture_registered(
                                    lparam as u32 & 0x0f,
                                    (lparam as u32 >> 16) & 0xff,
                                );
                            } else {
                                app.toggle();
                            }
                        }
                        TRAY_MESSAGE => match tray_action(app.modern_tray, lparam as u32) {
                            Some(TrayAction::Activate) => app.tray_click(),
                            Some(TrayAction::Menu) => app.menu(),
                            None => {}
                        },
                        WM_HOTKEY => {}
                        _ => action(app),
                    }
                }
            }
        });
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[derive(Debug, PartialEq, Eq)]
enum TrayAction {
    Activate,
    Menu,
}

fn tray_action(modern: bool, packed: u32) -> Option<TrayAction> {
    let event = if modern { packed & 0xffff } else { packed };
    match event {
        WM_LBUTTONUP | NIN_SELECT | NIN_KEYSELECT_EVENT => Some(TrayAction::Activate),
        WM_CONTEXTMENU if modern => Some(TrayAction::Menu),
        WM_RBUTTONUP if !modern => Some(TrayAction::Menu),
        _ => None,
    }
}

unsafe fn display_changed(app: &mut App) {
    unsafe {
        app.hide_selection();
        app.stop();
    }
}

fn desktop_region() -> Region {
    unsafe {
        Region {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

unsafe fn restore_tray(app: &mut App) {
    unsafe {
        app.add_icon();
    }
}

unsafe fn handle_selection(app: &mut App) {
    let region = SELECTION_RESULT.take();
    unsafe {
        app.hide_selection();
        if let Some(region) = region
            && region.width >= 16
            && region.height >= 16
        {
            app.start(region);
        }
    }
}

unsafe extern "system" fn selection_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_SETCURSOR => {
                SetCursor(LoadCursorW(null_mut(), IDC_CROSS));
                return 1;
            }
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                let active = DRAG
                    .get()
                    .and_then(|(start, end)| Region::from_drag(start, end));
                selection_paint::paint(hwnd, active, SELECTION_ACCENT.get());
                return 0;
            }
            WM_LBUTTONDOWN => {
                if let Some(pos) = cursor_position() {
                    DRAG.set(Some((pos, pos)));
                    SetCapture(hwnd);
                }
                return 0;
            }
            WM_MOUSEMOVE => {
                if let Some((start, previous)) = DRAG.get()
                    && let Some(pos) = cursor_position()
                {
                    DRAG.set(Some((start, pos)));
                    selection_paint::invalidate(
                        hwnd,
                        Region::from_drag(start, previous),
                        Region::from_drag(start, pos),
                    );
                }
                return 0;
            }
            WM_LBUTTONUP if DRAG.get().is_some() => {
                let region = DRAG.take().and_then(|(start, end)| {
                    Region::from_drag(start, cursor_position().unwrap_or(end))
                });
                selection_done(hwnd, region);
                return 0;
            }
            WM_CAPTURECHANGED if DRAG.get().is_some() => {
                selection_done(hwnd, None);
                return 0;
            }
            WM_RBUTTONUP | WM_CLOSE => {
                selection_done(hwnd, None);
                return 0;
            }
            WM_KEYDOWN if wparam == VK_RETURN as usize => {
                selection_done(hwnd, Some(desktop_region()));
                return 0;
            }
            WM_KEYDOWN if wparam == VK_ESCAPE as usize => {
                selection_done(hwnd, None);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

unsafe fn selection_done(hwnd: HWND, region: Option<Region>) {
    DRAG.set(None);
    SELECTION_RESULT.set(region);
    unsafe {
        if GetCapture() == hwnd {
            ReleaseCapture();
        }
        ShowWindow(hwnd, SW_HIDE);
        PostMessageW(GetWindow(hwnd, GW_OWNER), REGION_MESSAGE, hwnd as usize, 0);
    }
}

fn cursor_position() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    unsafe { (GetCursorPos(&mut point) != 0).then_some((point.x, point.y)) }
}

unsafe extern "system" fn border_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_ERASEBKGND => 1,
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn publish(hwnd: HWND, path: &Path) -> AppResult<()> {
    let payload = file_drop(path);
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, payload.len());
        if handle.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let memory = GlobalLock(handle);
        if memory.is_null() {
            let error = io::Error::last_os_error();
            GlobalFree(handle);
            return Err(error.into());
        }
        std::ptr::copy_nonoverlapping(payload.as_ptr(), memory.cast(), payload.len());
        GlobalUnlock(handle);

        for attempt in 0..8 {
            if OpenClipboard(hwnd) != 0 {
                let ok = EmptyClipboard() != 0
                    && !SetClipboardData(u32::from(CF_HDROP), handle).is_null();
                let error = io::Error::last_os_error();
                CloseClipboard();
                if ok {
                    return Ok(());
                }
                GlobalFree(handle);
                return Err(error.into());
            }
            if attempt < 7 {
                thread::sleep(Duration::from_millis(35));
            }
        }
        let error = io::Error::last_os_error();
        GlobalFree(handle);
        Err(error.into())
    }
}

unsafe fn register(instance: HINSTANCE, name: PCWSTR, procedure: WNDPROC) -> AppResult<()> {
    let class = WNDCLASSW {
        lpfnWndProc: procedure,
        hInstance: instance,
        lpszClassName: name,
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

unsafe fn create_window(
    instance: HINSTANCE,
    class: PCWSTR,
    flags: u32,
    owner: HWND,
    (x, y, width, height): (i32, i32, i32, i32),
) -> HWND {
    unsafe {
        CreateWindowExW(
            flags,
            class,
            w!("Clippy"),
            WS_POPUP,
            x,
            y,
            width,
            height,
            owner,
            null_mut(),
            instance,
            null(),
        )
    }
}

unsafe fn make_icon(active: bool) -> HICON {
    const SIZE: usize = 32;
    let mut bits = [0_u8; SIZE * SIZE * 4];
    let mut mask = [255_u8; SIZE * SIZE / 8];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let distance = dx.hypot(dy);
            let alpha = (12.75 - distance).clamp(0.0, 1.0);
            if alpha == 0.0 {
                continue;
            }
            let rim = (distance - 10.15).clamp(0.0, 1.0);
            let glow = ((-dx * 0.021 - dy * 0.014) + 0.38).clamp(0.0, 1.0);
            let highlight = (1.0 - (dx + 4.8).hypot(dy + 5.3) / 4.4).max(0.0).powi(2);
            let mut blue = 180.0 + glow * 42.0 + rim * 27.0;
            let mut green = 59.0 + glow * 54.0 + rim * 47.0;
            let mut red = 109.0 + glow * 64.0 + rim * 48.0;
            if active {
                let center = (1.0 - (dx - 3.5).hypot(dy - 3.5) / 4.2).max(0.0);
                red += 68.0 * center;
                green += 24.0 * center;
                blue += 14.0 * center;
            }
            let channels =
                [blue, green, red].map(|c| (c + highlight * 74.0).min(255.0).round() as u8);
            let index = (y * SIZE + x) * 4;
            bits[index..index + 4].copy_from_slice(&[
                channels[0],
                channels[1],
                channels[2],
                (255.0 * alpha).round() as u8,
            ]);
            mask[y * SIZE / 8 + x / 8] &= !(0x80 >> (x % 8));
        }
    }
    unsafe {
        CreateIcon(
            null_mut(),
            SIZE as i32,
            SIZE as i32,
            1,
            32,
            mask.as_ptr(),
            bits.as_ptr(),
        )
    }
}

#[cfg(test)]
#[test]
fn own_mutex_refuses_a_second_instance_and_releases_after_exit() {
    let name = wide(&format!(r"Local\Clippy.TestOnly.{}", std::process::id()));
    let first = Instance::lock_named(name.as_ptr()).unwrap().unwrap();
    assert!(Instance::lock_named(name.as_ptr()).unwrap().is_none());
    drop(first);
    assert!(Instance::lock_named(name.as_ptr()).unwrap().is_some());
}

#[cfg(test)]
#[test]
fn windows_shell_reads_the_clipboard_file_drop_payload() {
    let path = Path::new(r"C:\Clippy\ролик.mp4");
    let payload = file_drop(path);
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, payload.len());
        assert!(!handle.is_null());
        let memory = GlobalLock(handle);
        assert!(!memory.is_null());
        std::ptr::copy_nonoverlapping(payload.as_ptr(), memory.cast(), payload.len());
        GlobalUnlock(handle);

        let count = DragQueryFileW(handle, u32::MAX, null_mut(), 0);
        let mut file = [0u16; 260];
        let length = DragQueryFileW(handle, 0, file.as_mut_ptr(), file.len() as u32);
        GlobalFree(handle);
        assert_eq!(count, 1);
        assert_eq!(
            String::from_utf16_lossy(&file[..length as usize]),
            path.to_str().unwrap()
        );
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn assign(target: &mut [u16], text: &str) {
    let max = target.len() - 1;
    for (to, from) in target.iter_mut().take(max).zip(text.encode_utf16()) {
        *to = from;
    }
}

#[cfg(test)]
#[test]
fn notification_icon_decodes_version_four_and_legacy_mouse_callbacks() {
    let version_four = |event| (TRAY_ID << 16) | event;
    assert_eq!(
        tray_action(true, version_four(NIN_SELECT)),
        Some(TrayAction::Activate)
    );
    assert_eq!(
        tray_action(true, version_four(WM_LBUTTONUP)),
        Some(TrayAction::Activate)
    );
    assert_eq!(
        tray_action(true, version_four(WM_CONTEXTMENU)),
        Some(TrayAction::Menu)
    );
    assert_eq!(tray_action(true, version_four(WM_RBUTTONUP)), None);
    assert_eq!(tray_action(false, WM_LBUTTONUP), Some(TrayAction::Activate));
    assert_eq!(tray_action(false, WM_RBUTTONUP), Some(TrayAction::Menu));
}

#[cfg(test)]
#[test]
fn windows_accepts_hidden_alpha_border_and_capture_exclusion() {
    unsafe {
        let instance = GetModuleHandleW(null());
        let class_name = w!("Clippy.TestBorder");
        register(instance, class_name, Some(border_proc)).unwrap();
        let area = Region {
            x: 100,
            y: 100,
            width: 120,
            height: 80,
        };
        let rect = border::strips(area)[0];
        let hwnd = create_window(
            instance,
            class_name,
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            null_mut(),
            rect,
        );
        assert!(!hwnd.is_null());
        let mut border = Surface::new(hwnd, rect).unwrap();
        border
            .draw(
                area,
                Duration::from_millis(300),
                true,
                crate::palette::Accent::Purple,
            )
            .unwrap();
        assert_ne!(
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE),
            0,
            "{}",
            io::Error::last_os_error()
        );
        drop(border);
        UnregisterClassW(class_name, instance);
    }
}
