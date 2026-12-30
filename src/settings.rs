use crate::clips::Retention;
use crate::palette::Accent;
use std::cell::{Cell, RefCell};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED, WM_MOUSELEAVE};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::PCWSTR;
use windows_sys::w;

const CLASS: PCWSTR = w!("Clippy.Settings");
pub const SAVE_MESSAGE: u32 = WM_APP + 3;
const CAPTURE: usize = 10;
const MUTE: usize = 11;
const PEARL: usize = 12;
const CREDIT: usize = 13;
const SAVE: usize = IDOK as usize;
const CANCEL: usize = IDCANCEL as usize;

const HOTKEY_MODIFIERS: u32 = MOD_CONTROL | MOD_SHIFT | MOD_ALT | MOD_WIN;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Hotkey {
    pub modifiers: u32,
    pub key: u32,
}

impl Hotkey {
    fn new(modifiers: u32, key: u32) -> Option<Self> {
        let modifier_only = [
            VK_CONTROL,
            VK_LCONTROL,
            VK_RCONTROL,
            VK_SHIFT,
            VK_LSHIFT,
            VK_RSHIFT,
            VK_MENU,
            VK_LMENU,
            VK_RMENU,
            VK_LWIN,
            VK_RWIN,
        ]
        .contains(&(key as u16));
        if modifiers & !HOTKEY_MODIFIERS != 0
            || !(8..=254).contains(&key)
            || modifier_only
            || [u32::from(VK_F12), u32::from(VK_ESCAPE), 0xe5, 0xe7].contains(&key)
        {
            return None;
        }
        Some(Self { modifiers, key })
    }

    pub unsafe fn register(self, hwnd: HWND, id: i32) -> bool {
        unsafe { RegisterHotKey(hwnd, id, self.modifiers | MOD_NOREPEAT, self.key) != 0 }
    }

    pub fn label(self) -> String {
        let mut label = String::new();
        for (flag, name) in [
            (MOD_CONTROL, "Ctrl+"),
            (MOD_SHIFT, "Shift+"),
            (MOD_ALT, "Alt+"),
            (MOD_WIN, "Win+"),
        ] {
            if self.modifiers & flag != 0 {
                label.push_str(name);
            }
        }
        match self.key {
            0x70..=0x87 => label.push_str(&format!("F{}", self.key - 0x6f)),
            0x30..=0x39 | 0x41..=0x5a => label.push(char::from(self.key as u8)),
            _ => unsafe {
                let scan = MapVirtualKeyW(self.key, MAPVK_VK_TO_VSC_EX);
                let packed = ((scan & 0xff) << 16) | if scan > 0xff { 1 << 24 } else { 0 };
                let mut text = [0_u16; 48];
                let count = GetKeyNameTextW(packed as i32, text.as_mut_ptr(), text.len() as i32);
                if count > 0 {
                    label.push_str(&String::from_utf16_lossy(&text[..count as usize]));
                } else {
                    label.push_str(&format!("VK {:02X}", self.key));
                }
            },
        }
        label
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    pub hotkey: Hotkey,
    pub sounds: bool,
    pub motion: bool,
    pub retention: Retention,
    pub accent: Accent,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: Hotkey {
                modifiers: MOD_CONTROL | MOD_SHIFT,
                key: VK_F9.into(),
            },
            sounds: true,
            motion: false,
            retention: Retention::One,
            accent: Accent::default(),
        }
    }
}

impl Config {
    pub fn load() -> Self {
        config_path()
            .and_then(fs::read_to_string)
            .ok()
            .and_then(|value| Self::decode(&value))
            .unwrap_or_default()
    }

    fn decode(text: &str) -> Option<Self> {
        let mut fields = text.split_whitespace();
        let version = fields.next()?;
        let hotkey = Hotkey::new(fields.next()?.parse().ok()?, fields.next()?.parse().ok()?)?;
        let flag = |value| match value {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        };
        let sounds = flag(fields.next()?)?;
        let (motion, retention) = match version {
            "v1" => (false, Retention::One),
            "v2" | "v3" => (
                flag(fields.next()?)?,
                Retention::from_minutes(fields.next()?.parse().ok()?)?,
            ),
            _ => return None,
        };
        let accent = if version == "v3" {
            *Accent::ALL.get(fields.next()?.parse::<usize>().ok()?)?
        } else {
            Accent::default()
        };
        if fields.next().is_some() {
            return None;
        }
        Some(Self {
            hotkey,
            sounds,
            motion,
            retention,
            accent,
        })
    }

    fn encode(self) -> String {
        format!(
            "v3 {} {} {} {} {} {}\n",
            self.hotkey.modifiers,
            self.hotkey.key,
            u8::from(self.sounds),
            u8::from(self.motion),
            self.retention as u8,
            self.accent as u8
        )
    }

    pub fn save(self) -> io::Result<()> {
        self.write_to(&config_path()?)
    }

    fn write_to(self, path: &Path) -> io::Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("Settings folder is unavailable"))?;
        fs::create_dir_all(parent)?;
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&temporary, self.encode())?;
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(temporary);
            return Err(error);
        }
        Ok(())
    }
}

fn config_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| io::Error::other("LOCALAPPDATA is unavailable"))?;
    Ok(PathBuf::from(base).join("ClipRegion").join("settings.txt"))
}

#[derive(Clone, Copy)]
struct Panel {
    hwnd: HWND,
    owner: HWND,
    proposed: Config,
    listening: bool,
    dpi: u32,
    font: HFONT,
    title_font: HFONT,
    credit_font: HFONT,
}

const WIDTH: i32 = 432;
const HEIGHT: i32 = 370;
const BASIC: usize = 20;
const MOTION: usize = 21;
const KEEP_FIRST: usize = 30;
const COLOR_FIRST: usize = 40;

const fn rgb(red: u32, green: u32, blue: u32) -> u32 {
    red | green << 8 | blue << 16
}
const BG: u32 = rgb(18, 19, 25);
const SURFACE: u32 = rgb(27, 30, 39);
const BORDER: u32 = rgb(46, 52, 65);
const FG: u32 = rgb(238, 246, 250);
const MUTED: u32 = rgb(159, 179, 194);
const ACCENT: u32 = rgb(197, 184, 252);

thread_local! {
    static PANEL: Cell<Option<Panel>> = const { Cell::new(None) };
    static CREDIT_HOVER: Cell<bool> = const { Cell::new(false) };
    static NOTICE: RefCell<String> = const { RefCell::new(String::new()) };
}

impl Panel {
    fn px(self, value: i32) -> i32 {
        (value * self.dpi as i32 + 48) / 96
    }

    fn rect(self, (x, y, w, h): (i32, i32, i32, i32)) -> RECT {
        RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        }
    }
}

pub unsafe fn register(instance: HINSTANCE) -> io::Result<()> {
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: CLASS,
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn is_open() -> bool {
    PANEL.get().is_some()
}

pub unsafe fn dispatch_dialog(message: &MSG) -> bool {
    PANEL.get().is_some_and(|panel| {
        !panel.listening && unsafe { IsDialogMessageW(panel.hwnd, message) != 0 }
    })
}

pub unsafe fn open(instance: HINSTANCE, owner: HWND, config: Config) -> io::Result<()> {
    unsafe {
        if let Some(panel) = PANEL.get() {
            SetForegroundWindow(panel.hwnd);
            return Ok(());
        }
        let mut cursor = POINT::default();
        GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info);
        let style = WS_POPUP | WS_CLIPCHILDREN;
        let ex_style = WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT;
        let hwnd = CreateWindowExW(
            ex_style,
            CLASS,
            w!("Settings"),
            style,
            cursor.x,
            cursor.y,
            200,
            150,
            owner,
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }

        let dpi = GetDpiForWindow(hwnd).max(96);
        let font = |size: i32, weight: i32, underline: bool| {
            CreateFontW(
                -(size * dpi as i32 / 96),
                0,
                0,
                0,
                weight,
                0,
                u32::from(underline),
                0,
                DEFAULT_CHARSET.into(),
                OUT_DEFAULT_PRECIS.into(),
                CLIP_DEFAULT_PRECIS.into(),
                CLEARTYPE_QUALITY.into(),
                DEFAULT_PITCH.into(),
                w!("Segoe UI"),
            )
        };
        let panel = Panel {
            hwnd,
            owner,
            proposed: config,
            listening: false,
            dpi,
            font: font(14, 400, false),
            title_font: font(25, 600, false),
            credit_font: font(14, 400, true),
        };
        // The window region owns the silhouette. Disable DWM's second outline.
        let corner = 1_i32;
        let no_border = 0xffff_fffe_u32;
        DwmSetWindowAttribute(
            hwnd,
            33,
            (&corner as *const i32).cast(),
            size_of::<i32>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd,
            34,
            (&no_border as *const u32).cast(),
            size_of::<u32>() as u32,
        );

        let width = panel.px(WIDTH);
        let height = panel.px(HEIGHT);
        let x = cursor
            .x
            .min(info.rcWork.right - width - panel.px(10))
            .max(info.rcWork.left);
        let y = (cursor.y - height - panel.px(10)).clamp(
            info.rcWork.top,
            info.rcWork
                .bottom
                .saturating_sub(height)
                .max(info.rcWork.top),
        );
        SetWindowPos(
            hwnd,
            null_mut(),
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let radius = panel.px(36);
        let region = CreateRoundRectRgn(0, 0, width, height, radius, radius);
        if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region);
        }
        CREDIT_HOVER.set(false);
        NOTICE.with_borrow_mut(String::clear);
        PANEL.set(Some(panel));

        let add = |label: &str, id, pos| -> io::Result<()> {
            let rect = panel.rect(pos);
            let child = CreateWindowExW(
                0,
                w!("BUTTON"),
                wide(label).as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_OWNERDRAW as u32,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                hwnd,
                id as HMENU,
                instance,
                null(),
            );
            if child.is_null() {
                return Err(io::Error::last_os_error());
            }
            SendMessageW(child, WM_SETFONT, panel.font as usize, 0);
            Ok(())
        };
        let children = || -> io::Result<()> {
            add(&config.hotkey.label(), CAPTURE, (203, 59, 205, 36))?;
            add("Optimized", BASIC, (24, 134, 188, 51))?;
            add("Quality", MOTION, (220, 134, 188, 51))?;
            add("Sound off", MUTE, (24, 219, 42, 42))?;
            add("Sound on", PEARL, (73, 219, 42, 42))?;
            for (index, accent) in Accent::ALL.into_iter().enumerate() {
                add(
                    accent.label(),
                    COLOR_FIRST + index,
                    (220 + 49 * index as i32, 219, 42, 42),
                )?;
            }
            for (index, keep) in Retention::ALL.into_iter().enumerate() {
                add(
                    keep.label(),
                    KEEP_FIRST + index,
                    (24 + 98 * index as i32, 290, 90, 30),
                )?;
            }
            add("made by @vvhatvvhat", CREDIT, (24, 331, 166, 29))?;
            add("Save", SAVE, (304, 331, 104, 30))?;
            Ok(())
        };
        if let Err(error) = children() {
            close();
            return Err(error);
        }
        SetWindowSubclass(GetDlgItem(hwnd, CREDIT as i32), Some(credit_hover), 1, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(GetDlgItem(hwnd, CAPTURE as i32));
        Ok(())
    }
}

pub fn proposed() -> Option<Config> {
    PANEL.get().map(|panel| panel.proposed)
}

pub fn sync_retention(retention: Retention) {
    if let Some(mut panel) = PANEL.get() {
        panel.proposed.retention = retention;
        PANEL.set(Some(panel));
        unsafe {
            refresh(panel);
        }
    }
}

pub unsafe fn close() {
    if let Some(panel) = PANEL.get() {
        unsafe {
            DestroyWindow(panel.hwnd);
        }
    }
}

pub unsafe fn error(message: &str) {
    if let Some(panel) = PANEL.get() {
        NOTICE.with_borrow_mut(|notice| message.clone_into(notice));
        let rect = panel.rect((24, 97, 384, 17));
        unsafe {
            InvalidateRect(panel.hwnd, &rect, 0);
        }
    }
}

pub fn capture_registered(modifiers: u32, key: u32) {
    if let Some(panel) = PANEL.get().filter(|panel| panel.listening) {
        capture_key(panel, modifiers, key);
    }
}

fn capture_key(mut panel: Panel, modifiers: u32, key: u32) {
    if key == u32::from(VK_ESCAPE) || Hotkey::new(modifiers, key).is_some() {
        if let Some(hotkey) = Hotkey::new(modifiers, key) {
            panel.proposed.hotkey = hotkey;
        }
        panel.listening = false;
        PANEL.set(Some(panel));
        let key = panel.proposed.hotkey;
        let plain_text =
            key.modifiers == 0 && matches!(key.key, 0x30..=0x39 | 0x41..=0x5a | 0x20 | 0xba..=0xe2);
        unsafe {
            error(if plain_text {
                "This key will also be reserved while typing."
            } else {
                ""
            });
            refresh(panel);
            SetFocus(GetDlgItem(panel.hwnd, CAPTURE as i32));
        }
    } else if key == u32::from(VK_F12) {
        unsafe {
            error("Windows reserves F12. Choose another key.");
        }
    }
}

unsafe fn refresh(panel: Panel) {
    unsafe {
        let key = if panel.listening {
            String::from("Press a key…")
        } else {
            panel.proposed.hotkey.label()
        };
        SetWindowTextW(GetDlgItem(panel.hwnd, CAPTURE as i32), wide(&key).as_ptr());
        for id in [CAPTURE, MUTE, PEARL, BASIC, MOTION]
            .into_iter()
            .chain(KEEP_FIRST..KEEP_FIRST + 4)
            .chain(COLOR_FIRST..COLOR_FIRST + 4)
        {
            InvalidateRect(GetDlgItem(panel.hwnd, id as i32), null(), 0);
        }
        InvalidateRect(panel.hwnd, null(), 0);
    }
}

unsafe fn render_text(dc: HDC, font: HFONT, color: u32, text: &str, mut rect: RECT, align: u32) {
    unsafe {
        let original = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            wide(text).as_ptr(),
            -1,
            &mut rect,
            align | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        if !original.is_null() {
            SelectObject(dc, original);
        }
    }
}

unsafe fn paint(panel: Panel) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let dc = BeginPaint(panel.hwnd, &mut paint);
        fill(dc, &paint.rcPaint, BG);
        render_text(
            dc,
            panel.title_font,
            FG,
            "Settings",
            panel.rect((24, 10, 384, 39)),
            DT_LEFT,
        );
        for (label, position) in [
            ("Hotkey", (24, 59, 170, 36)),
            ("Recording mode", (24, 116, 384, 17)),
            ("Sound", (24, 196, 120, 18)),
            ("Color", (220, 196, 160, 18)),
            ("Delete clips after", (24, 269, 384, 18)),
        ] {
            render_text(dc, panel.font, MUTED, label, panel.rect(position), DT_LEFT);
        }
        NOTICE.with_borrow(|notice| {
            if !notice.is_empty() {
                render_text(
                    dc,
                    panel.font,
                    ACCENT,
                    notice,
                    panel.rect((24, 97, 384, 17)),
                    DT_LEFT,
                );
            }
        });
        fill(dc, &panel.rect((24, 325, 384, 1)), BORDER);
        EndPaint(panel.hwnd, &paint);
    }
}

unsafe fn fill(dc: HDC, bounds: &RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, bounds, brush);
        DeleteObject(brush);
    }
}

unsafe fn rounded(dc: HDC, rect: RECT, color: u32, edge: u32, radius: i32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let pen = CreatePen(PS_SOLID, 1, edge);
        let old_brush = SelectObject(dc, brush);
        let old_pen = SelectObject(dc, pen);
        RoundRect(
            dc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        DeleteObject(pen);
        DeleteObject(brush);
    }
}

unsafe fn draw_button(panel: Panel, item: &DRAWITEMSTRUCT) {
    let id = item.CtlID as usize;
    let active = match id {
        CAPTURE => panel.listening,
        MUTE => !panel.proposed.sounds,
        PEARL => panel.proposed.sounds,
        BASIC => !panel.proposed.motion,
        MOTION => panel.proposed.motion,
        KEEP_FIRST..=33 => Retention::ALL[id - KEEP_FIRST] == panel.proposed.retention,
        COLOR_FIRST..=43 => Accent::ALL[id - COLOR_FIRST] == panel.proposed.accent,
        _ => false,
    };
    let primary = id == SAVE;
    let pressed = item.itemState & ODS_SELECTED != 0;
    let focus = item.itemState & ODS_FOCUS != 0;
    let background = if pressed {
        rgb(64, 57, 90)
    } else if primary {
        ACCENT
    } else if active {
        rgb(51, 43, 76)
    } else {
        SURFACE
    };
    let edge = if primary {
        ACCENT
    } else if focus {
        rgb(142, 124, 188)
    } else if active {
        rgb(91, 77, 126)
    } else {
        BORDER
    };
    let text_color = if primary && !pressed { BG } else { FG };
    let bounds = item.rcItem;
    let dc = item.hDC;
    unsafe {
        fill(dc, &bounds, BG);
        if id == CREDIT {
            let hover = CREDIT_HOVER.get() || focus;
            render_text(
                dc,
                if hover { panel.credit_font } else { panel.font },
                if hover || pressed { ACCENT } else { MUTED },
                "made by @vvhatvvhat",
                bounds,
                DT_LEFT,
            );
            return;
        }
        let mut rect = bounds;
        InflateRect(&mut rect, -1, -1);
        rounded(dc, rect, background, edge, panel.px(15));
        let cx = (bounds.left + bounds.right) / 2;
        let cy = (bounds.top + bounds.bottom) / 2;
        let center = |half: i32| {
            let h = panel.px(half);
            RECT {
                left: cx - h,
                right: cx + h,
                top: cy - h,
                bottom: cy + h,
            }
        };
        match id {
            MUTE => rounded(dc, center(6), FG, FG, panel.px(4)),
            PEARL => {
                if let Some(pearl) = crate::item_icon::pearl() {
                    draw_item(dc, center(11), pearl, background);
                } else {
                    rounded(
                        dc,
                        center(8),
                        rgb(119, 70, 186),
                        rgb(202, 172, 255),
                        panel.px(16),
                    );
                }
            }
            COLOR_FIRST..=43 => {
                let color = Accent::ALL[id - COLOR_FIRST].gdi(1.0);
                rounded(dc, center(7), color, color, panel.px(14));
            }
            BASIC | MOTION => {
                let (name, fps) = if id == BASIC {
                    ("Optimized", "30 FPS")
                } else {
                    ("Quality", "60 FPS")
                };
                let mut title = bounds;
                title.top += panel.px(5);
                title.bottom = cy + panel.px(3);
                render_text(dc, panel.font, text_color, name, title, DT_CENTER);
                let mut detail = bounds;
                detail.top = cy + panel.px(2);
                detail.bottom -= panel.px(5);
                render_text(dc, panel.font, MUTED, fps, detail, DT_CENTER);
            }
            _ => {
                let mut label = [0u16; 100];
                let count = GetWindowTextW(item.hwndItem, label.as_mut_ptr(), label.len() as i32)
                    .max(0) as usize;
                render_text(
                    dc,
                    panel.font,
                    text_color,
                    &String::from_utf16_lossy(&label[..count]),
                    bounds,
                    DT_CENTER,
                );
            }
        }
    }
}

unsafe fn draw_item(dc: HDC, rect: RECT, sprite: &crate::item_icon::Sprite, background: u32) {
    unsafe {
        let bg = [
            (background & 255) as u8,
            (background >> 8 & 255) as u8,
            (background >> 16) as u8,
        ];
        let scale = |i: usize, extent: i32, full: usize| (i * extent as usize / full) as i32;
        for (index, &[red, green, blue, alpha]) in sprite.pixels.iter().enumerate() {
            if alpha == 0 {
                continue;
            }
            let x = index % sprite.width;
            let y = index / sprite.width;
            let pixel = RECT {
                left: rect.left + scale(x, rect.right - rect.left, sprite.width),
                right: rect.left + scale(x + 1, rect.right - rect.left, sprite.width),
                top: rect.top + scale(y, rect.bottom - rect.top, sprite.height),
                bottom: rect.top + scale(y + 1, rect.bottom - rect.top, sprite.height),
            };
            let a = u32::from(alpha);
            let mix = |front: u8, back: u8| {
                (u32::from(front) * a + u32::from(back) * (255 - a) + 127) / 255
            };
            fill(
                dc,
                &pixel,
                rgb(mix(red, bg[0]), mix(green, bg[1]), mix(blue, bg[2])),
            );
        }
    }
}

unsafe extern "system" fn credit_hover(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEMOVE if !CREDIT_HOVER.get() => {
                let mut watch = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut watch) != 0 {
                    CREDIT_HOVER.set(true);
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            WM_MOUSELEAVE => {
                CREDIT_HOVER.set(false);
                InvalidateRect(hwnd, null(), 0);
            }
            WM_NCDESTROY => {
                RemoveWindowSubclass(hwnd, Some(credit_hover), id);
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if let Some(mut panel) = PANEL.get().filter(|panel| panel.hwnd == hwnd) {
            match msg {
                WM_ACTIVATE if wp & 0xffff == WA_INACTIVE as usize => {
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    return 0;
                }
                WM_CLOSE => {
                    close();
                    return 0;
                }
                WM_NCDESTROY => {
                    PANEL.set(None);
                    DeleteObject(panel.font);
                    DeleteObject(panel.title_font);
                    DeleteObject(panel.credit_font);
                }
                WM_NCHITTEST => {
                    let mut pos = POINT {
                        x: (lp as u16) as i16 as i32,
                        y: ((lp as usize >> 16) as u16) as i16 as i32,
                    };
                    ScreenToClient(hwnd, &mut pos);
                    if pos.y >= 0 && pos.y < panel.px(48) {
                        return HTCAPTION as LRESULT;
                    }
                    return HTCLIENT as LRESULT;
                }
                WM_SETCURSOR if wp as HWND == GetDlgItem(hwnd, CREDIT as i32) => {
                    SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                    return 1;
                }
                DM_GETDEFID => return ((DC_HASDEFID as usize) << 16 | SAVE) as LRESULT,
                WM_ERASEBKGND => return 1,
                WM_PAINT => {
                    paint(panel);
                    return 0;
                }
                WM_DRAWITEM => {
                    if let Some(item) = (lp as *const DRAWITEMSTRUCT).as_ref() {
                        draw_button(panel, item);
                        return 1;
                    }
                }
                WM_GETDLGCODE if panel.listening => return DLGC_WANTALLKEYS as LRESULT,
                WM_KEYDOWN | WM_SYSKEYDOWN if panel.listening => {
                    if lp as u32 & (1 << 30) == 0 {
                        let down = |key| GetKeyState(i32::from(key)) < 0;
                        let mut mods = 0;
                        if down(VK_CONTROL) {
                            mods |= MOD_CONTROL;
                        }
                        if down(VK_SHIFT) {
                            mods |= MOD_SHIFT;
                        }
                        if down(VK_MENU) {
                            mods |= MOD_ALT;
                        }
                        if down(VK_LWIN) || down(VK_RWIN) {
                            mods |= MOD_WIN;
                        }
                        capture_key(panel, mods, wp as u32);
                    }
                    return 0;
                }
                WM_KEYDOWN if wp == usize::from(VK_ESCAPE) => {
                    close();
                    return 0;
                }
                WM_COMMAND => {
                    let id = wp & 0xffff;
                    match id {
                        CAPTURE => {
                            panel.listening = true;
                            error("Esc cancels hotkey capture.");
                            SetFocus(hwnd);
                        }
                        SAVE => {
                            PostMessageW(panel.owner, SAVE_MESSAGE, 0, 0);
                            return 0;
                        }
                        CANCEL => {
                            close();
                            return 0;
                        }
                        CREDIT => {
                            open_credit(hwnd);
                            return 0;
                        }
                        MUTE | PEARL => panel.proposed.sounds = id == PEARL,
                        COLOR_FIRST..=43 => panel.proposed.accent = Accent::ALL[id - COLOR_FIRST],
                        BASIC | MOTION => panel.proposed.motion = id == MOTION,
                        KEEP_FIRST..=33 => {
                            panel.proposed.retention = Retention::ALL[id - KEEP_FIRST]
                        }
                        _ => return DefWindowProcW(hwnd, msg, wp, lp),
                    }
                    PANEL.set(Some(panel));
                    refresh(panel);
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

unsafe fn open_credit(hwnd: HWND) {
    unsafe {
        let link = w!("https://t.me/vvhatvvhat");
        let result = ShellExecuteW(hwnd, w!("open"), link, null(), null(), SW_SHOWNORMAL);
        if (result as isize) <= 32 {
            error("Unable to open Telegram.");
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losing_activation_dismisses_the_panel_without_saving() {
        unsafe {
            let instance = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(null());
            register(instance).unwrap();
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CLASS,
                null(),
                WS_POPUP,
                0,
                0,
                160,
                120,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            assert!(!window.is_null());
            PANEL.set(Some(Panel {
                hwnd: window,
                owner: null_mut(),
                proposed: Config::default(),
                listening: false,
                dpi: 96,
                font: null_mut(),
                title_font: null_mut(),
                credit_font: null_mut(),
            }));
            SendMessageW(window, WM_ACTIVATE, WA_INACTIVE as usize, 0);
            let mut closing = MSG::default();
            assert_ne!(
                PeekMessageW(&mut closing, window, WM_CLOSE, WM_CLOSE, PM_REMOVE),
                0
            );
            DispatchMessageW(&closing);
            assert!(!is_open());
            UnregisterClassW(CLASS, instance);
        }
    }

    #[test]
    fn config_round_trips_single_keys_and_chords() {
        for hotkey in [
            Hotkey::new(0, VK_F8.into()).unwrap(),
            Config::default().hotkey,
        ] {
            let config = Config {
                hotkey,
                sounds: false,
                ..Config::default()
            };
            assert_eq!(Config::decode(&config.encode()), Some(config));
        }
        assert_eq!(Config::decode("v1 0 123 1"), None); // reserved F12
        assert_eq!(Config::decode("v1 0 16 1"), None); // modifier alone
    }

    #[test]
    fn windows_accepts_a_single_key_and_reports_a_conflicting_chord() {
        unsafe {
            let make_window = || {
                CreateWindowExW(
                    0,
                    w!("STATIC"),
                    null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            let first = make_window();
            let second = make_window();
            assert!(!first.is_null() && !second.is_null());
            let single = Hotkey::new(0, VK_F23.into()).unwrap();
            let chord = Hotkey::new(MOD_CONTROL | MOD_SHIFT | MOD_ALT, VK_F24.into()).unwrap();
            let single_ok = single.register(first, 1);
            let chord_ok = chord.register(first, 2);
            let second_got_chord = chord.register(second, 1);
            if single_ok {
                UnregisterHotKey(first, 1);
            }
            if chord_ok {
                UnregisterHotKey(first, 2);
            }
            if second_got_chord {
                UnregisterHotKey(second, 1);
            }
            DestroyWindow(first);
            DestroyWindow(second);
            assert!(single_ok && chord_ok && !second_got_chord);
        }
    }
    #[test]
    fn writing_settings_replaces_the_previous_version() {
        let clip = crate::reserve_clip().unwrap();
        let path = clip.with_extension("settings-test");
        let initial = Config::default();
        initial.write_to(&path).unwrap();
        let replacement = Config {
            hotkey: Hotkey::new(0, VK_F8.into()).unwrap(),
            sounds: false,
            motion: true,
            retention: Retention::Ten,
            accent: Accent::Green,
        };
        replacement.write_to(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&clip);
        assert_eq!(Config::decode(&saved), Some(replacement));
    }
}
