use crate::audio::{
    AudioAvailability, AudioBlock, CHANNELS, Capture, Clock, PCM_ALIGN, RATE, frames_to_ticks,
};
use crate::{AppResult, Region};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PCWSTR};
use windows_sys::Win32::Foundation::{LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, ICONINFO,
};

const OPTIMIZED_FPS: u32 = 30;
const QUALITY_FPS: u32 = 60;
const OPTIMIZED_QP: u32 = 17;
const QUALITY_QP: u32 = 16;
#[cfg(test)]
const FRAME_TICKS: i64 = 10_000_000 / OPTIMIZED_FPS as i64;

struct TimerPrecision(bool);

impl TimerPrecision {
    fn for_high_rate(high_rate: bool) -> Self {
        Self(high_rate && unsafe { timeBeginPeriod(1) } == 0)
    }
}

impl Drop for TimerPrecision {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

pub fn record(
    region: Region,
    path: &Path,
    stop: &AtomicBool,
    sounds: bool,
    motion: bool,
) -> AppResult<AudioAvailability> {
    let _media = Media::start()?;
    let (mut width, mut height) = region.video_size();
    let (fps, mode) = if motion {
        (QUALITY_FPS, RateMode::Quality(QUALITY_QP))
    } else {
        (OPTIMIZED_FPS, RateMode::Quality(OPTIMIZED_QP))
    };
    let frame_time = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let _precision = TimerPrecision::for_high_rate(motion);
    let writer = match Encoder::new_mode(path, width, height, fps, mode) {
        Ok(writer) => writer,
        Err(_) if width > 1920 || height > 1080 => {
            (width, height) = region.within_size(1920.0, 1080.0);
            Encoder::new_mode(path, width, height, fps, mode)?
        }
        Err(error) => return Err(error.into()),
    };
    let mut screen = Desktop::new(region, width, height)?;
    let clock = Clock::new()?;
    let cue = if sounds { crate::cues::start() } else { None };
    let enable_at = Instant::now() + cue.unwrap_or_default();
    let start = clock.ticks();
    let capture = Capture::spawn(clock, start, enable_at)?;
    let mut written_audio = 0;
    let mut pending_audio = None;
    let mut last_video;
    let mut next_frame = Instant::now();

    loop {
        // Quality is paced by its own 60 Hz schedule. Waiting for the next
        // compositor present as well can skip a refresh and halve the rate.
        if !motion {
            unsafe {
                DwmFlush();
            }
        }
        let ticks = clock.ticks() - start;
        writer.write(screen.frame()?, ticks)?;
        last_video = ticks;
        let last_audio_frame = (ticks + writer.duration) * i64::from(RATE) / 10_000_000;
        while let Some(block) = pending_audio.take().or_else(|| capture.ready().next()) {
            if block.first + block.samples.len() as i64 > last_audio_frame {
                pending_audio = Some(block);
                break;
            }
            writer.append_audio(block, &mut written_audio)?;
        }

        if stop.load(Ordering::Acquire) {
            break;
        }
        next_frame += frame_time;
        let now = Instant::now();
        if next_frame < now {
            next_frame = now;
        }
        std::thread::park_timeout(next_frame.saturating_duration_since(now));
        if stop.load(Ordering::Acquire) {
            break;
        }
    }

    let audio_end = last_video + writer.duration;
    let expected_frames = audio_end * i64::from(RATE) / 10_000_000;
    for mut block in pending_audio.into_iter().chain(capture.flush(audio_end)) {
        let count = (expected_frames - block.first).max(0) as usize;
        block.samples.truncate(count);
        if !block.samples.is_empty() {
            writer.append_audio(block, &mut written_audio)?;
        }
    }
    // Only periods missing from the device stream are replaced with silence.
    writer.pad_audio(expected_frames, &mut written_audio)?;
    let availability = capture.join()?;
    if cue.is_some() {
        crate::cues::stop();
    }
    writer.finish()?;
    Ok(availability)
}

struct Media;

impl Media {
    fn start() -> windows::core::Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(error) = MFStartup(0x0002_0070, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(error);
            }
        }
        Ok(Self)
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

#[derive(Clone, Copy)]
enum RateMode {
    Quality(u32),
    #[cfg(test)]
    LegacyPeak(u32),
}

impl RateMode {
    fn parameter(self) -> u32 {
        match self {
            Self::Quality(qp) => qp,
            #[cfg(test)]
            Self::LegacyPeak(peak) => peak,
        }
    }
}

struct Encoder {
    sink: IMFSinkWriter,
    stream: u32,
    audio_stream: u32,
    duration: i64,
    #[cfg(test)]
    mode_enabled: bool,
}

impl Encoder {
    #[cfg(test)]
    fn new(path: &Path, width: u32, height: u32) -> windows::core::Result<Self> {
        Self::new_mode(
            path,
            width,
            height,
            OPTIMIZED_FPS,
            RateMode::Quality(OPTIMIZED_QP),
        )
    }

    fn new_mode(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        mode: RateMode,
    ) -> windows::core::Result<Self> {
        let quality = mode.parameter();
        // Only used if the installed encoder declines quality-based VBR.
        let pixels = u64::from(width) * u64::from(height);
        let nominal = (pixels
            * if quality <= 16 {
                14
            } else if quality == 17 {
                11
            } else {
                8
            }
            * u64::from(fps)
            / 30)
            .clamp(1_000_000, 110_000_000) as u32;
        Self::create(path, width, height, fps, nominal, mode, true)
    }

    fn create(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        mode: RateMode,
        full_range: bool,
    ) -> windows::core::Result<Self> {
        let filename: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let common = |kind: &GUID| -> windows::core::Result<IMFMediaType> {
            unsafe {
                let format = MFCreateMediaType()?;
                format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                format.SetGUID(&MF_MT_SUBTYPE, kind)?;
                format.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
                format.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
                format.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
                format.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                Ok(format)
            }
        };

        unsafe {
            let output = common(&MFVideoFormat_H264)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;

            let input = common(&MFVideoFormat_RGB32)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)?;
            if full_range {
                input.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32)?;
                output.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32)?;
            }
            let sink = MFCreateSinkWriterFromURL(PCWSTR(filename.as_ptr()), None, None)?;
            let stream = sink.AddStream(&output)?;
            let audio_type =
                |subtype: &GUID, bytes_per_second| -> windows::core::Result<IMFMediaType> {
                    let format = MFCreateMediaType()?;
                    format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    format.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                    format.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
                    format.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                    format.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
                    format.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_second)?;
                    Ok(format)
                };
            let aac = audio_type(&MFAudioFormat_AAC, 16_000)?;
            let pcm = audio_type(&MFAudioFormat_PCM, RATE * PCM_ALIGN)?;
            pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, PCM_ALIGN)?;
            let audio_stream = sink.AddStream(&aac)?;
            sink.SetInputMediaType(stream, &input, None)?;
            sink.SetInputMediaType(audio_stream, &pcm, None)?;
            let _mode_enabled = apply_rate_mode(&sink, stream, mode);
            sink.BeginWriting()?;
            Ok(Self {
                sink,
                stream,
                audio_stream,
                duration: 10_000_000 / i64::from(fps),
                #[cfg(test)]
                mode_enabled: _mode_enabled,
            })
        }
    }

    fn write(&self, pixels: &[u8], timestamp: i64) -> windows::core::Result<()> {
        self.write_sample(self.stream, pixels, timestamp, self.duration)
    }

    fn pad_audio(&self, end: i64, written: &mut i64) -> windows::core::Result<()> {
        let silence = [[0i16; 2]; 960];
        while *written < end {
            let count = (end - *written).min(silence.len() as i64) as usize;
            self.write_audio(&silence[..count], *written)?;
            *written += count as i64;
        }
        Ok(())
    }

    fn append_audio(&self, block: AudioBlock, written: &mut i64) -> windows::core::Result<()> {
        self.pad_audio(block.first, written)?;
        let overlap = (*written - block.first).clamp(0, block.samples.len() as i64) as usize;
        let samples = &block.samples[overlap..];
        if !samples.is_empty() {
            self.write_audio(samples, *written)?;
            *written += samples.len() as i64;
        }
        Ok(())
    }

    fn write_audio(&self, samples: &[[i16; 2]], first: i64) -> windows::core::Result<()> {
        // WASAPI's interleaved signed PCM matches Media Foundation's little-endian PCM.
        let bytes = unsafe {
            std::slice::from_raw_parts(samples.as_ptr().cast::<u8>(), size_of_val(samples))
        };
        let duration = frames_to_ticks(first + samples.len() as i64) - frames_to_ticks(first);
        self.write_sample(self.audio_stream, bytes, frames_to_ticks(first), duration)
    }

    fn write_sample(
        &self,
        stream: u32,
        data: &[u8],
        timestamp: i64,
        duration: i64,
    ) -> windows::core::Result<()> {
        let len = data.len() as u32;
        unsafe {
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut destination = null_mut();
            buffer.Lock(&mut destination, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), destination, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(timestamp)?;
            sample.SetSampleDuration(duration)?;
            self.sink.WriteSample(stream, &sample)
        }
    }

    fn finish(self) -> windows::core::Result<()> {
        unsafe { self.sink.Finalize() }
    }
}

fn apply_rate_mode(sink: &IMFSinkWriter, stream: u32, mode: RateMode) -> bool {
    unsafe {
        let mut raw = null_mut();
        let null_service = GUID::zeroed();
        if sink
            .GetServiceForStream(stream, &null_service, &ICodecAPI::IID, &mut raw)
            .is_err()
            || raw.is_null()
        {
            return false;
        }
        let codec = ICodecAPI::from_raw(raw);
        #[cfg(test)]
        let set_mode = |mode: eAVEncCommonRateControlMode| {
            codec
                .SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(mode.0 as u32),
                )
                .is_ok()
        };
        match mode {
            RateMode::Quality(qp) => {
                let mode = codec.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32),
                );
                let q = codec.SetValue(&CODECAPI_AVEncVideoEncodeQP, &VARIANT::from(u64::from(qp)));
                let quality = if q.is_err() {
                    codec.SetValue(
                        &CODECAPI_AVEncCommonQuality,
                        &VARIANT::from(if qp <= 17 { 96u32 } else { 90u32 }),
                    )
                } else {
                    Ok(())
                };
                #[cfg(test)]
                if mode.is_err() || quality.is_err() {
                    eprintln!(
                        "encoder: quality mode={mode:?}, QP={q:?}, fallback quality={quality:?}"
                    );
                }
                mode.is_ok() && quality.is_ok()
            }
            #[cfg(test)]
            RateMode::LegacyPeak(peak) => {
                codec
                    .SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(peak))
                    .is_ok()
                    && set_mode(eAVEncCommonRateControlMode_PeakConstrainedVBR)
            }
        }
    }
}

fn pair(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn frame_bitmap_info(width: u32, height: u32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    }
}

struct Desktop {
    screen: HDC,
    buffer: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pixels: *mut u8,
    area: Region,
    width: i32,
    height: i32,
    content_width: i32,
    content_height: i32,
    pieces: Vec<RECT>,
}

impl Desktop {
    fn new(area: Region, width: u32, height: u32) -> AppResult<Self> {
        let mut display = Self {
            screen: null_mut(),
            buffer: null_mut(),
            bitmap: null_mut(),
            previous: null_mut(),
            pixels: null_mut(),
            area,
            width: width as i32,
            height: height as i32,
            content_width: area.width.min(width as i32),
            content_height: area.height.min(height as i32),
            pieces: Vec::new(),
        };
        unsafe {
            display.screen = GetDC(null_mut());
            if display.screen.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            display.buffer = CreateCompatibleDC(display.screen);
            if display.buffer.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let info = frame_bitmap_info(width, height);
            display.bitmap = CreateDIBSection(
                display.screen,
                &info,
                DIB_RGB_COLORS,
                &mut display.pixels as *mut _ as *mut _,
                null_mut(),
                0,
            );
            if display.bitmap.is_null() || display.pixels.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            display.previous = SelectObject(display.buffer, display.bitmap);
            if display.previous.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            SetStretchBltMode(display.buffer, HALFTONE);
            SetBrushOrgEx(display.buffer, 0, 0, null_mut());
            let rect = RECT {
                left: area.x,
                top: area.y,
                right: area.x + area.width,
                bottom: area.y + area.height,
            };
            let pieces: *mut Vec<RECT> = &mut display.pieces;
            if EnumDisplayMonitors(null_mut(), &rect, Some(collect_monitor), pieces as LPARAM) == 0
                || display.pieces.is_empty()
            {
                return Err("The selected region does not intersect an available display".into());
            }
        }
        Ok(display)
    }

    fn x(&self, x: i32) -> i32 {
        (x - self.area.x) * self.content_width / self.area.width
    }

    fn y(&self, y: i32) -> i32 {
        (y - self.area.y) * self.content_height / self.area.height
    }

    fn frame(&mut self) -> AppResult<&[u8]> {
        unsafe {
            PatBlt(self.buffer, 0, 0, self.width, self.height, BLACKNESS);
            for rect in &self.pieces {
                let left = self.x(rect.left);
                let top = self.y(rect.top);
                let width = self.x(rect.right) - left;
                let height = self.y(rect.bottom) - top;
                if width == 0 || height == 0 {
                    continue;
                }

                let src_width = rect.right - rect.left;
                let src_height = rect.bottom - rect.top;
                // CAPTUREBLT can momentarily hide the system cursor during screen copies.
                // Compose the recorded cursor on the destination after copying the desktop.
                let ok = if width == src_width && height == src_height {
                    BitBlt(
                        self.buffer,
                        left,
                        top,
                        width,
                        height,
                        self.screen,
                        rect.left,
                        rect.top,
                        SRCCOPY,
                    )
                } else {
                    StretchBlt(
                        self.buffer,
                        left,
                        top,
                        width,
                        height,
                        self.screen,
                        rect.left,
                        rect.top,
                        src_width,
                        src_height,
                        SRCCOPY,
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
            self.draw_cursor();
            GdiFlush();
            Ok(std::slice::from_raw_parts(
                self.pixels,
                (self.width * self.height * 4) as usize,
            ))
        }
    }

    unsafe fn draw_cursor(&self) {
        unsafe {
            let mut cursor = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut cursor) == 0 || cursor.flags != CURSOR_SHOWING {
                return;
            }
            let pos = cursor.ptScreenPos;
            if !self
                .pieces
                .iter()
                .any(|r| pos.x >= r.left && pos.x < r.right && pos.y >= r.top && pos.y < r.bottom)
            {
                return;
            }
            let mut icon = ICONINFO::default();
            if GetIconInfo(cursor.hCursor, &mut icon) == 0 {
                return;
            }
            let source = if icon.hbmColor.is_null() {
                icon.hbmMask
            } else {
                icon.hbmColor
            };
            let mut bitmap = BITMAP::default();
            if GetObjectW(
                source,
                size_of::<BITMAP>() as i32,
                (&mut bitmap as *mut BITMAP).cast(),
            ) != 0
            {
                let icon_height = if icon.hbmColor.is_null() {
                    bitmap.bmHeight / 2
                } else {
                    bitmap.bmHeight
                };
                let x = pos.x - icon.xHotspot as i32;
                let y = pos.y - icon.yHotspot as i32;
                DrawIconEx(
                    self.buffer,
                    self.x(x),
                    self.y(y),
                    cursor.hCursor,
                    (bitmap.bmWidth * self.content_width / self.area.width).max(1),
                    (icon_height * self.content_height / self.area.height).max(1),
                    0,
                    null_mut(),
                    DI_NORMAL,
                );
            }
            if !icon.hbmColor.is_null() {
                DeleteObject(icon.hbmColor);
            }
            if !icon.hbmMask.is_null() {
                DeleteObject(icon.hbmMask);
            }
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_null() {
                SelectObject(self.buffer, self.previous);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.buffer.is_null() {
                DeleteDC(self.buffer);
            }
            if !self.screen.is_null() {
                ReleaseDC(null_mut(), self.screen);
            }
        }
    }
}

unsafe extern "system" fn collect_monitor(
    _: HMONITOR,
    _: HDC,
    rect: *mut RECT,
    data: LPARAM,
) -> i32 {
    unsafe {
        (&mut *(data as *mut Vec<RECT>)).push(*rect);
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "offline video comparison"]
    fn compare_v04_to_v03_on_desktop_motion() {
        const W: usize = 640;
        const H: usize = 360;
        const FRAMES: usize = 60;
        fn gray(scene: usize, frame: usize, x: usize, y: usize) -> u8 {
            if scene == 3 {
                static SOURCE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
                let image = SOURCE.get_or_init(|| {
                    std::fs::read(std::env::var_os("CLIPREGION_MOTION_FIXTURE").unwrap()).unwrap()
                });
                let dx = (frame * 11 % 480).abs_diff(240);
                let dy = 36 + (frame * 7 % 340).abs_diff(170);
                return image[(y + dy) * 896 + x + dx];
            }
            let line = y + if scene == 1 { frame * 13 } else { 0 };
            if scene == 2 {
                let x = (x + frame * 19) % W;
                let y = (y + frame * 11) % H;
                let panel = (x / 21 * 53 + y / 17 * 109) % 182;
                return (35 + panel + if (x + y) % 7 < 2 { 27 } else { 0 }) as u8;
            }
            if x > 22 && x < 535 && line % 20 < 13 && x % 8 < 6 {
                let letter = (x / 8 * 17 + line / 20 * 13) % 59 + 3;
                return if letter & (1 << (x % 5)) != 0 {
                    35
                } else {
                    235
                };
            }
            if line % 20 == 19 { 203 } else { 245 }
        }

        fn measure(scene: usize, profile: u8) -> AppResult<(u64, f64, bool)> {
            let path = crate::reserve_clip()?;
            let result = (|| -> AppResult<_> {
                let _media = Media::start()?;
                let writer = if profile == 0 {
                    Encoder::create(
                        &path,
                        W as u32,
                        H as u32,
                        OPTIMIZED_FPS,
                        ((W * H * 233 / 100) as u32).clamp(200_000, 4_850_000),
                        RateMode::LegacyPeak(
                            (((W * H * 233 / 100) as u32).clamp(200_000, 4_850_000)) * 142 / 100,
                        ),
                        false,
                    )?
                } else {
                    Encoder::new_mode(
                        &path,
                        W as u32,
                        H as u32,
                        OPTIMIZED_FPS,
                        RateMode::Quality(if profile == 2 { 17 } else { 19 }),
                    )?
                };
                let peak = writer.mode_enabled;
                let mut pixels = vec![0u8; W * H * 4];
                for frame in 0..FRAMES {
                    for (index, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let value = gray(scene, frame, index % W, index / W);
                        *pixel = [value, value, value, 255];
                    }
                    writer.write(&pixels, frame as i64 * FRAME_TICKS)?;
                    writer.write_audio(&[[0i16; 2]; 1600], frame as i64 * 1600)?;
                }
                writer.finish()?;

                let mut error = 0.0;
                let mut count = 0u32;
                unsafe {
                    let filename: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
                    let source = MFCreateSourceReaderFromURL(PCWSTR(filename.as_ptr()), None)?;
                    let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
                    let decoded = MFCreateMediaType()?;
                    decoded.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    decoded.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                    source.SetCurrentMediaType(video, None, &decoded)?;
                    for index in 0..FRAMES {
                        let sample = decoded_sample(&source, video)?;
                        let buffer = sample.ConvertToContiguousBuffer()?;
                        let mut base = null_mut();
                        buffer.Lock(&mut base, None, None)?;
                        for y in (0..H).step_by(4) {
                            for x in (0..W).step_by(4) {
                                let expected =
                                    f64::from(gray(scene, index, x, y)) * 219.0 / 255.0 + 16.0;
                                let difference = f64::from(*base.add(y * W + x)) - expected;
                                error += difference * difference;
                                count += 1;
                            }
                        }
                        buffer.Unlock()?;
                    }
                }
                let psnr = 10.0 * (255.0_f64.powi(2) * f64::from(count) / error).log10();
                Ok((std::fs::metadata(&path)?.len(), psnr, peak))
            })();
            let _ = std::fs::remove_file(path);
            result
        }

        for (index, label) in [
            "static text",
            "scrolling text",
            "moving tiles",
            "moving crop of original gameplay screenshot",
        ]
        .into_iter()
        .enumerate()
        {
            if index == 3 && std::env::var_os("CLIPREGION_MOTION_FIXTURE").is_none() {
                continue;
            }
            let old = measure(index, 0).unwrap();
            let new = measure(index, 1).unwrap();
            let game = measure(index, 2).unwrap();
            eprintln!(
                "{label}: v0.3 {} B / {:.2} dB, v0.4 {} B / {:.2} dB, game {} B / {:.2} dB, quality VBR: {}",
                old.0,
                old.1,
                new.0,
                new.1,
                game.0,
                game.1,
                new.2 && game.2
            );
        }
    }
    #[test]
    fn full_range_optimized_preserves_more_dark_gradient_detail() {
        const WIDTH: usize = 384;
        const HEIGHT: usize = 192;
        const FRAMES: usize = 24;
        fn luma(x: usize, y: usize, frame: usize) -> u8 {
            let x = (x + (frame * 5 + y / 2) % 330).min(2 * WIDTH - 1);
            let wave = (x * 2).abs_diff(WIDTH) % (WIDTH * 2);
            (19 + wave * 52 / (WIDTH * 2) + y / 16) as u8
        }
        fn encode_and_measure(qp: u32) -> AppResult<f64> {
            let path = crate::reserve_clip()?;
            let result = (|| -> AppResult<_> {
                let _media = Media::start()?;
                let full_range = qp <= OPTIMIZED_QP;
                let bitrate = if full_range { 1_000_000 } else { 800_000 };
                let writer = Encoder::create(
                    &path,
                    WIDTH as u32,
                    HEIGHT as u32,
                    OPTIMIZED_FPS,
                    bitrate,
                    RateMode::Quality(qp),
                    full_range,
                )?;
                let mut frame = vec![0; WIDTH * HEIGHT * 4];
                for index in 0..FRAMES {
                    for (position, pixel) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let v = luma(position % WIDTH, position / WIDTH, index);
                        *pixel = [v, v, v, 255];
                    }
                    writer.write(&frame, index as i64 * FRAME_TICKS)?;
                    writer.write_audio(&[[0; 2]; 1600], index as i64 * 1600)?;
                }
                writer.finish()?;
                let mut squared_error = 0.0;
                let mut count = 0;
                unsafe {
                    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
                    let reader = MFCreateSourceReaderFromURL(PCWSTR(name.as_ptr()), None)?;
                    let track = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
                    let decoded = MFCreateMediaType()?;
                    decoded.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    decoded.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                    reader.SetCurrentMediaType(track, None, &decoded)?;
                    if full_range {
                        assert_eq!(
                            reader
                                .GetCurrentMediaType(track)?
                                .GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)?,
                            MFNominalRange_0_255.0 as u32
                        );
                    }
                    for index in 0..FRAMES {
                        let sample = decoded_sample(&reader, track)?.ConvertToContiguousBuffer()?;
                        let mut bits = null_mut();
                        sample.Lock(&mut bits, None, None)?;
                        for y in (12..HEIGHT - 12).step_by(3) {
                            for x in (12..WIDTH - 12).step_by(3) {
                                let grey = f64::from(luma(x, y, index));
                                let found = f64::from(*bits.add(y * WIDTH + x));
                                // Compare both in source RGB code values, accounting for their encoded range.
                                let decoded = if full_range {
                                    found
                                } else {
                                    (found - 16.0) * 255.0 / 219.0
                                };
                                squared_error += (grey - decoded).powi(2);
                                count += 1;
                            }
                        }
                        sample.Unlock()?;
                    }
                }
                Ok(squared_error / f64::from(count))
            })();
            let _ = std::fs::remove_file(path);
            result
        }
        let previous = encode_and_measure(19).unwrap();
        let new = encode_and_measure(OPTIMIZED_QP).unwrap();
        eprintln!("gradient luma MSE, old {previous:.4}, updated {new:.4}");
        assert!(
            new < previous,
            "expected smaller gradient error: {previous} → {new}"
        );
    }
    #[test]
    fn quality_mp4_advertises_and_decodes_sixty_frames_per_second() {
        let path = crate::reserve_clip().unwrap();
        let result = (|| -> AppResult<()> {
            let _media = Media::start()?;
            let writer = Encoder::new_mode(&path, 320, 180, 60, RateMode::Quality(17))?;
            let mut pixels = vec![0u8; 320 * 180 * 4];
            let silence = [[0i16; 2]; 800];
            for frame in 0..60i64 {
                let bar_x = (frame * 5) as usize;
                pixels.fill(32);
                for row in &mut *pixels.as_chunks_mut::<1280>().0 {
                    row[bar_x * 4..(bar_x + 12) * 4].fill(215);
                }
                writer.write(&pixels, frame * 10_000_000 / 60)?;
                writer.write_audio(&silence, frame * 800)?;
            }
            writer.finish()?;
            unsafe {
                let filename: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
                let source = MFCreateSourceReaderFromURL(PCWSTR(filename.as_ptr()), None)?;
                let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
                let native = source.GetNativeMediaType(stream, 0)?;
                assert_eq!(native.GetUINT64(&MF_MT_FRAME_RATE)?, pair(60, 1));
                let decoded = MFCreateMediaType()?;
                decoded.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                decoded.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                source.SetCurrentMediaType(stream, None, &decoded)?;
                let mut first = None;
                let mut previous = 0;
                for _ in 0..60 {
                    let time = decoded_sample(&source, stream)?.GetSampleTime()?;
                    if first.is_some() {
                        assert!((164_000..=169_000).contains(&(time - previous)));
                    }
                    first.get_or_insert(time);
                    previous = time;
                }
                assert!((9_800_000..=9_900_000).contains(&(previous - first.unwrap())));
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(path);
        result.unwrap();
    }
    fn decoded_sample(source: &IMFSourceReader, stream: u32) -> AppResult<IMFSample> {
        for _ in 0..16 {
            let mut sample = None;
            let mut flags = 0;
            let mut timestamp = 0;
            unsafe {
                source.ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )?;
            }
            if let Some(sample) = sample {
                return Ok(sample);
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Err("decoder reached the end without a sample".into());
            }
        }
        Err("decoder returned no sample".into())
    }
    #[test]
    fn desktop_rows_keep_their_orientation_in_the_mp4() {
        let path = crate::reserve_clip().unwrap();
        let result = (|| -> AppResult<()> {
            let _media = Media::start()?;
            let writer = Encoder::new(&path, 320, 180).map_err(|e| format!("start MP4: {e}"))?;
            let mut frame = vec![0; 320 * 180 * 4];
            for index in 0..15 {
                for (position, pixel) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let row = position / 320;
                    let logical_row = if frame_bitmap_info(320, 180).bmiHeader.biHeight < 0 {
                        row
                    } else {
                        179 - row
                    };
                    let gray = if logical_row < 90 { 32 } else { 224 };
                    *pixel = [gray, gray, gray, 255];
                }
                writer.write(&frame, index * FRAME_TICKS)?;
                let sound: Vec<_> = (0..1600)
                    .map(|n| {
                        let phase = (n + index * 1600) as f64 * 440.0 * std::f64::consts::TAU
                            / f64::from(RATE);
                        [(phase.sin() * 12000.0) as i16; 2]
                    })
                    .collect();
                writer.write_audio(&sound, index * 1600)?;
            }
            writer.finish().map_err(|e| format!("finalize MP4: {e}"))?;

            unsafe {
                let filename: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
                let source = MFCreateSourceReaderFromURL(PCWSTR(filename.as_ptr()), None)?;
                let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
                let decoded = MFCreateMediaType()?;
                decoded.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                decoded.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                source.SetCurrentMediaType(video, None, &decoded)?;
                let buffer = decoded_sample(&source, video)?.ConvertToContiguousBuffer()?;
                let mut base = null_mut();
                buffer.Lock(&mut base, None, None)?;
                let top = *base.add(320 * 20 + 80);
                let bottom = *base.add(320 * 150 + 80);
                buffer.Unlock()?;
                assert!(
                    top < 80 && bottom > 180,
                    "expected dark top and bright bottom, got {top} and {bottom}"
                );
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(path);
        result.unwrap();
    }

    #[test]
    fn media_foundation_encodes_and_decodes_h264_and_aac() {
        let path = crate::reserve_clip().unwrap();
        let result = (|| -> AppResult<()> {
            let _media = Media::start()?;
            let writer = Encoder::new(&path, 320, 180).map_err(|e| format!("start MP4: {e}"))?;
            let mut frame = vec![0; 320 * 180 * 4];
            for index in 0..15 {
                for (position, pixel) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    pixel.copy_from_slice(&[
                        (position % 320) as u8,
                        (position / 320) as u8,
                        (index * 12) as u8,
                        255,
                    ]);
                }
                writer.write(&frame, index * FRAME_TICKS)?;
                let sound: Vec<_> = (0..1600)
                    .map(|n| {
                        let phase = (n + index * 1600) as f64 * 440.0 * std::f64::consts::TAU
                            / f64::from(RATE);
                        [(phase.sin() * 12000.0) as i16; 2]
                    })
                    .collect();
                writer.write_audio(&sound, index * 1600)?;
            }
            writer.finish().map_err(|e| format!("finalize MP4: {e}"))?;

            unsafe {
                let filename: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
                let source = MFCreateSourceReaderFromURL(PCWSTR(filename.as_ptr()), None)?;
                let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
                let format = source.GetNativeMediaType(video, 0)?;
                assert_eq!(format.GetGUID(&MF_MT_SUBTYPE)?, MFVideoFormat_H264);
                let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
                let audio_format = source.GetNativeMediaType(audio, 0)?;
                assert_eq!(audio_format.GetGUID(&MF_MT_SUBTYPE)?, MFAudioFormat_AAC);
                assert_eq!(format.GetUINT64(&MF_MT_FRAME_SIZE)?, pair(320, 180));

                let decoded = MFCreateMediaType()?;
                decoded.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                decoded.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                source.SetCurrentMediaType(video, None, &decoded)?;
                let sample = decoded_sample(&source, video)?;
                assert!(sample.ConvertToContiguousBuffer()?.GetCurrentLength()? >= 320 * 180);

                let pcm = MFCreateMediaType()?;
                pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                source.SetCurrentMediaType(audio, None, &pcm)?;
                let mut peak = 0;
                for _ in 0..4 {
                    let buffer = decoded_sample(&source, audio)?.ConvertToContiguousBuffer()?;
                    let mut base = null_mut();
                    let mut length = 0;
                    buffer.Lock(&mut base, None, Some(&mut length))?;
                    let data = std::slice::from_raw_parts(base, length as usize);
                    for sample in data.as_chunks::<2>().0 {
                        peak = peak.max(i16::from_le_bytes(*sample).unsigned_abs());
                    }
                    buffer.Unlock()?;
                }
                assert!(peak > 1000, "decoded AAC track is silent");
            }

            let bytes = std::fs::read(&path)?;
            for marker in [
                b"ftyp", b"moov", b"mdat", b"avc1", b"vide", b"mp4a", b"soun",
            ] {
                assert!(
                    bytes.windows(4).any(|window| window == marker),
                    "missing {marker:?}"
                );
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(path);
        result.unwrap();
    }
}
