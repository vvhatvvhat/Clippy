#![cfg_attr(not(test), windows_subsystem = "windows")]

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_a_drag_crossing_the_primary_monitor_origin() {
        assert_eq!(
            Region::from_drag((500, -50), (-100, 700)),
            Some(Region {
                x: -100,
                y: -50,
                width: 601,
                height: 751
            })
        );
        assert_eq!(Region::from_drag((4, 5), (4, 20)), None);
    }

    #[test]
    fn video_dimensions_keep_aspect_and_are_even() {
        assert_eq!(
            Region {
                x: -1920,
                y: 0,
                width: 3840,
                height: 1080
            }
            .video_size(),
            (3840, 1080)
        );
        assert_eq!(
            Region {
                x: 0,
                y: 0,
                width: 961,
                height: 541
            }
            .video_size(),
            (962, 542)
        );
        assert_eq!(
            Region {
                x: 0,
                y: 0,
                width: 1080,
                height: 2160
            }
            .video_size(),
            (1080, 2160)
        );
    }

    #[test]
    fn cleanup_accepts_only_owned_clip_names() {
        assert!(owned_clip_name("clip-1234-5678.mp4"));
        assert!(!owned_clip_name("../clip-1234-5678.mp4"));
        assert!(!owned_clip_name("clip-1234-5678.mp4.bak"));
        assert!(!owned_clip_name("clip-1234-.mp4"));
    }

    #[test]
    fn file_drop_has_a_utf16_double_terminated_path() {
        let path = std::path::Path::new(r"C:\Temp\кадр.mp4");
        let payload = file_drop(path);
        assert_eq!(payload[0..4], 20_u32.to_le_bytes());
        assert_eq!(payload[16..20], 1_u32.to_le_bytes());
        let units: Vec<_> = payload[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect();
        assert_eq!(&units[units.len() - 2..], &[0, 0]);
        assert_eq!(
            String::from_utf16(&units[..units.len() - 2]).unwrap(),
            path.to_str().unwrap()
        );
    }
}

mod audio;
mod autostart;
mod border;
mod clips;
mod cues;
mod item_icon;
mod palette;
mod recorder;
mod selection_paint;
mod settings;
mod tray;

#[cfg(test)]
use clips::{owned_clip_name, reserve_clip};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

pub(crate) type AppResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Region {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Region {
    fn from_drag(a: (i32, i32), b: (i32, i32)) -> Option<Self> {
        let width = (a.0 - b.0).abs();
        let height = (a.1 - b.1).abs();
        (width > 0 && height > 0).then_some(Self {
            x: a.0.min(b.0),
            y: a.1.min(b.1),
            width: width + 1,
            height: height + 1,
        })
    }

    fn video_size(self) -> (u32, u32) {
        self.within_size(3840.0, 2160.0)
    }

    fn within_size(self, max_width: f64, max_height: f64) -> (u32, u32) {
        let scale = (max_width / f64::from(self.width))
            .min(max_height / f64::from(self.height))
            .min(1.0);
        let even = |n: i32| ((f64::from(n) * scale / 2.0).ceil() as u32 * 2).max(16);
        (even(self.width), even(self.height))
    }
}

fn file_drop(path: &Path) -> Vec<u8> {
    // DROPFILES: offset to the names, zeroed POINT/fNC, then fWide = TRUE.
    let mut payload = vec![0; 20];
    payload[..4].copy_from_slice(&20_u32.to_le_bytes());
    payload[16..20].copy_from_slice(&1_u32.to_le_bytes());
    for unit in path.as_os_str().encode_wide().chain([0, 0]) {
        payload.extend_from_slice(&unit.to_le_bytes());
    }
    payload
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new("--expire")) {
        if let Some(name) = args.next().and_then(|arg| arg.into_string().ok()) {
            clips::expire_by_name(&name);
        }
        return;
    }
    if first.as_deref() == Some(std::ffi::OsStr::new("--cleanup-autostart")) {
        if let Some(pid) = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .and_then(|id| id.parse().ok())
        {
            autostart::cleanup_after_exit(pid);
        }
        return;
    }
    if let Err(error) = tray::run() {
        tray::startup_error(&error.to_string());
    }
}
