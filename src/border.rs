use crate::Region;
use crate::palette::Accent;
use std::io;
use std::ptr::null_mut;
use std::time::Duration;
use windows_sys::Win32::Foundation::{HWND, POINT, SIZE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, ULW_ALPHA, UpdateLayeredWindow};

const PAD: i32 = 10;
const INSIDE: i32 = 5;
const STRIP: i32 = PAD + INSIDE;

pub fn strips(r: Region) -> [(i32, i32, i32, i32); 4] {
    let x = r.x - PAD;
    let y = r.y - PAD;
    let width = r.width + 2 * PAD;
    let height = r.height + 2 * PAD;
    [
        (x, y, width, STRIP),
        (x, y + height - STRIP, width, STRIP),
        (x, y + STRIP, STRIP, height - 2 * STRIP),
        (x + width - STRIP, y + STRIP, STRIP, height - 2 * STRIP),
    ]
}

pub struct Surface {
    pub window: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pixels: *mut u32,
    rect: (i32, i32, i32, i32),
}

impl Surface {
    pub fn new(window: HWND, rect: (i32, i32, i32, i32)) -> io::Result<Self> {
        let (_, _, width, height) = rect;
        let mut surface = Self {
            window,
            rect,
            dc: null_mut(),
            bitmap: null_mut(),
            previous: null_mut(),
            pixels: null_mut(),
        };
        unsafe {
            surface.dc = CreateCompatibleDC(null_mut());
            if surface.dc.is_null() {
                return Err(io::Error::last_os_error());
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            surface.bitmap = CreateDIBSection(
                surface.dc,
                &info,
                DIB_RGB_COLORS,
                (&mut surface.pixels as *mut *mut u32).cast(),
                null_mut(),
                0,
            );
            if surface.bitmap.is_null() || surface.pixels.is_null() {
                return Err(io::Error::last_os_error());
            }
            surface.previous = SelectObject(surface.dc, surface.bitmap);
            if surface.previous.is_null() {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(surface)
    }

    pub fn draw(
        &mut self,
        region: Region,
        elapsed: Duration,
        animate: bool,
        accent: Accent,
    ) -> io::Result<()> {
        let (x, y, w, h) = self.rect;
        let style = Lighting::new(region, elapsed, animate, accent);
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(self.pixels, (w * h) as usize);
            for (index, pixel) in pixels.iter_mut().enumerate() {
                *pixel = style.pixel(
                    (x + index as i32 % w - region.x) as f32 + 0.5,
                    (y + index as i32 / w - region.y) as f32 + 0.5,
                );
            }
            let size = SIZE { cx: w, cy: h };
            let dest = POINT { x, y };
            let src = POINT::default();
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            if UpdateLayeredWindow(
                self.window,
                null_mut(),
                &dest,
                &size,
                self.dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            if !self.window.is_null() {
                DestroyWindow(self.window);
            }
            if !self.previous.is_null() {
                SelectObject(self.dc, self.previous);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
        }
    }
}

struct Lighting {
    width: f32,
    height: f32,
    pulse: f32,
    lead: Option<f32>,
    trail: f32,
    channels: [f32; 3],
}

impl Lighting {
    fn new(region: Region, elapsed: Duration, animate: bool, accent: Accent) -> Self {
        let width = region.width as f32;
        let height = region.height as f32;
        let perimeter = 2.0 * (width + height);
        let t = elapsed.as_secs_f32();
        let trail = (perimeter * 0.13).clamp(36.0, 220.0);
        let lead = (animate && t < 0.78).then_some((perimeter + trail) * t / 0.78);
        let pulse = if animate {
            1.0 + 0.17 * (t * std::f32::consts::TAU / 2.8).sin()
        } else {
            1.0
        };
        Self {
            width,
            height,
            pulse,
            lead,
            trail,
            channels: accent.channels().map(f32::from),
        }
    }

    fn pixel(&self, x: f32, y: f32) -> u32 {
        let vertical = x.min(self.width - x);
        let horizontal = y.min(self.height - y);
        let distance = if vertical < 0.0 && horizontal < 0.0 {
            vertical.hypot(horizontal)
        } else {
            -vertical.min(horizontal)
        };
        // Both surfaces at a corner sample the same shape and perimeter coordinate.
        let arc = if horizontal <= vertical {
            if y < self.height / 2.0 {
                x.clamp(0.0, self.width)
            } else {
                self.width + self.height + (self.width - x).clamp(0.0, self.width)
            }
        } else if x < self.width / 2.0 {
            2.0 * self.width + self.height + (self.height - y).clamp(0.0, self.height)
        } else {
            self.width + y.clamp(0.0, self.height)
        };
        let bright = self.lead.map_or(0.0, |lead| {
            let r = lead - arc;
            if (0.0..self.trail).contains(&r) {
                (1.0 - r / self.trail).powi(2)
            } else {
                0.0
            }
        });
        let soft = (1.0 - (distance - 1.35).abs() / 8.0).max(0.0).powi(2);
        let glow = (1.0 - distance.abs() / 5.1).max(0.0).powi(2);
        let core = (1.0 - (distance + 0.34).abs() / 1.7).clamp(0.0, 1.0);
        let shadow_alpha = 132.0 * soft;
        let glow_alpha = (94.0 + 70.0 * bright) * glow * self.pulse;
        let core_alpha = (215.0 + 35.0 * bright) * core;
        let alpha = (shadow_alpha.max(glow_alpha).max(core_alpha)).min(255.0);
        if alpha <= 0.5 {
            return 0;
        }
        let tone = (glow_alpha + core_alpha).min(alpha) / alpha;
        let rgb = self
            .channels
            .map(|c| c + (255.0 - c) * (0.53 * core + 0.44 * bright).min(1.0));
        let premultiply =
            |c: f32| ((c.min(255.0) * tone + 8.0 * (1.0 - tone)) * alpha / 255.0).round() as u32;
        (alpha.round() as u32) << 24
            | premultiply(rgb[0]) << 16
            | premultiply(rgb[1]) << 8
            | premultiply(rgb[2])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_meet_and_all_corners_have_a_continuous_stroke() {
        let area = Region {
            x: -100,
            y: 50,
            width: 80,
            height: 40,
        };
        let [top, bottom, left, right] = strips(area);
        assert_eq!(top.1 + top.3, left.1);
        assert_eq!(left.1 + left.3, bottom.1);
        assert_eq!(right.0 + right.2, top.0 + top.2);
        let lighting = Lighting::new(area, Duration::ZERO, false, Accent::Purple);
        for (x, y) in [(0.5, 0.5), (79.5, 0.5), (0.5, 39.5), (79.5, 39.5)] {
            let pixel = lighting.pixel(x, y);
            assert!(pixel >> 24 > 120);
            for shift in [0, 8, 16] {
                assert!((pixel >> shift) & 255 <= pixel >> 24);
            }
        }
        assert_eq!(lighting.pixel(40.0, 20.0), 0);
    }
}
