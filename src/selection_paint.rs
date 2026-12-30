use crate::{Region, palette::Accent};
use std::cell::RefCell;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::*;

pub const KEY: u32 = 0x00ff00ff;
const MARGIN: i32 = 8;

thread_local! {
    static BACK_BUFFER: RefCell<Option<BackBuffer>> = const { RefCell::new(None) };
}

pub fn release() {
    BACK_BUFFER.with_borrow_mut(|slot| *slot = None);
}

fn rect_for(region: Region, origin: POINT) -> RECT {
    let left = region.x - origin.x;
    let top = region.y - origin.y;
    RECT {
        left,
        top,
        right: left + region.width,
        bottom: top + region.height,
    }
}

struct Dirty(HRGN);

impl Drop for Dirty {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.0);
        }
    }
}

fn dirty_region(before: Option<RECT>, after: Option<RECT>) -> Option<Dirty> {
    unsafe {
        let empty = || Dirty(CreateRectRgn(0, 0, 0, 0));
        let shape = |r: Option<RECT>| {
            if let Some(r) = r {
                Dirty(CreateRectRgnIndirect(&r))
            } else {
                empty()
            }
        };

        let previous = shape(before);
        let next = shape(after);
        let dirty = empty();
        if [previous.0, next.0, dirty.0].iter().any(|r| r.is_null()) {
            return None;
        }
        if CombineRgn(dirty.0, previous.0, next.0, RGN_XOR) == ERROR {
            return None;
        }
        for mut rect in [before, after].into_iter().flatten() {
            let inner = shape(Some(rect));
            InflateRect(&mut rect, MARGIN, MARGIN);
            let outline = shape(Some(rect));
            if inner.0.is_null() || outline.0.is_null() {
                return None;
            }
            if CombineRgn(outline.0, outline.0, inner.0, RGN_DIFF) == ERROR
                || CombineRgn(dirty.0, dirty.0, outline.0, RGN_OR) == ERROR
            {
                return None;
            }
        }
        Some(dirty)
    }
}

pub unsafe fn invalidate(hwnd: HWND, before: Option<Region>, after: Option<Region>) {
    if before == after {
        return;
    }
    unsafe {
        let mut origin = POINT::default();
        ClientToScreen(hwnd, &mut origin);
        let convert = |region| rect_for(region, origin);
        if let Some(dirty) = dirty_region(before.map(convert), after.map(convert)) {
            InvalidateRgn(hwnd, dirty.0, 0);
        } else {
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    }
}

struct BackBuffer {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    width: i32,
    height: i32,
}

impl BackBuffer {
    fn new(target: HDC, width: i32, height: i32) -> Option<Self> {
        let width = (width + 127) & !127;
        let height = (height + 127) & !127;
        unsafe {
            let dc = CreateCompatibleDC(target);
            if dc.is_null() {
                return None;
            }
            let bitmap = CreateCompatibleBitmap(target, width, height);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            let previous = SelectObject(dc, bitmap);
            if previous.is_null() {
                DeleteObject(bitmap);
                DeleteDC(dc);
                return None;
            }
            Some(Self {
                dc,
                bitmap,
                previous,
                width,
                height,
            })
        }
    }

    fn fits(&self, width: i32, height: i32) -> bool {
        width <= self.width && height <= self.height
    }
}

impl Drop for BackBuffer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

pub unsafe fn paint(hwnd: HWND, active: Option<Region>, accent: Accent) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let target = BeginPaint(hwnd, &mut paint);
        let clip = paint.rcPaint;
        let width = clip.right - clip.left;
        let height = clip.bottom - clip.top;
        if width > 0 && height > 0 {
            let mut origin = POINT::default();
            ClientToScreen(hwnd, &mut origin);
            let active = active.map(|area| rect_for(area, origin));
            if active.is_none() {
                FillRect(target, &clip, GetStockObject(BLACK_BRUSH) as HBRUSH);
            } else {
                BACK_BUFFER.with_borrow_mut(|slot| {
                    if !slot
                        .as_ref()
                        .is_some_and(|buffer| buffer.fits(width, height))
                    {
                        *slot = BackBuffer::new(target, width, height);
                    }
                    if let Some(buffer) = slot {
                        // Translate the client-space coordinates into the dirty area's bitmap.
                        SetViewportOrgEx(buffer.dc, -clip.left, -clip.top, null_mut());
                        render(buffer.dc, clip, active, accent);
                        BitBlt(
                            target, clip.left, clip.top, width, height, buffer.dc, clip.left,
                            clip.top, SRCCOPY,
                        );
                    } else {
                        render(target, clip, active, accent);
                    }
                });
            }
        }
        EndPaint(hwnd, &paint);
    }
}

unsafe fn render(dc: HDC, clip: RECT, active: Option<RECT>, accent: Accent) {
    unsafe {
        FillRect(dc, &clip, GetStockObject(BLACK_BRUSH) as HBRUSH);
        if let Some(rect) = active {
            let transparent = CreateSolidBrush(KEY);
            FillRect(dc, &rect, transparent);
            DeleteObject(transparent);
            for (spread, intensity) in [
                (6, 0.13),
                (5, 0.24),
                (4, 0.34),
                (3, 0.49),
                (2, 0.8),
                (1, 1.0),
            ] {
                let mut line = rect;
                InflateRect(&mut line, spread, spread);
                let pen = CreateSolidBrush(accent.gdi(intensity));
                FrameRect(dc, &line, pen);
                DeleteObject(pen);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn dragging_invalidates_only_changed_pixels_and_the_outline() {
    fn selection(right: i32) -> RECT {
        RECT {
            left: 40,
            top: 50,
            right,
            bottom: 150,
        }
    }
    let dirty = dirty_region(Some(selection(180)), Some(selection(205))).unwrap();
    unsafe {
        assert_eq!(PtInRegion(dirty.0, 80, 90), 0);
        assert_eq!(PtInRegion(dirty.0, 20, 30), 0);
        assert_ne!(PtInRegion(dirty.0, 190, 90), 0);
        assert_ne!(PtInRegion(dirty.0, 208, 90), 0);
        assert_ne!(PtInRegion(dirty.0, 80, 47), 0);
    }
}

#[cfg(test)]
#[test]
fn dragging_from_a_left_monitor_keeps_the_virtual_desktop_coordinates() {
    let window = POINT { x: -1920, y: -120 };
    let selection = Region::from_drag((-125, 0), (160, 200)).unwrap();
    let local = rect_for(selection, window);
    assert_eq!(
        (local.left, local.top, local.right, local.bottom),
        (1795, 120, 2081, 321)
    );
}
