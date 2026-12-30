use std::collections::VecDeque;
use std::io;
use std::ptr::null_mut;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
pub const PCM_ALIGN: u32 = CHANNELS * (size_of::<i16>() as u32);
pub const TICKS_PER_SECOND: i64 = 10_000_000;
const CAPTURE_DELAY: i64 = 1_200_000;
const BLOCK_FRAMES: i64 = RATE as i64 / 50;
type Stereo = [i16; 2];

#[derive(Clone, Copy)]
pub struct Clock {
    frequency: i64,
}

impl Clock {
    pub fn new() -> io::Result<Self> {
        let mut frequency = 0;
        if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 || frequency <= 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { frequency })
    }

    pub fn ticks(&self) -> i64 {
        let mut count = 0;
        unsafe {
            QueryPerformanceCounter(&mut count);
        }
        (i128::from(count) * i128::from(TICKS_PER_SECOND) / i128::from(self.frequency)) as i64
    }
}

pub fn frames_to_ticks(frames: i64) -> i64 {
    frames * TICKS_PER_SECOND / i64::from(RATE)
}

fn ticks_to_frames(ticks: i64) -> i64 {
    (i128::from(ticks) * i128::from(RATE) / i128::from(TICKS_PER_SECOND)) as i64
}

pub struct AudioAvailability {
    pub system: bool,
    pub microphone: bool,
}

struct Mixer {
    system: Option<Endpoint>,
    microphone: Option<Endpoint>,
    written: i64,
    gain: f32,
}

impl Mixer {
    pub fn silent() -> Self {
        Self {
            system: None,
            microphone: None,
            written: 0,
            gain: 1.0,
        }
    }

    pub fn enable_devices(&mut self) {
        self.system = Endpoint::open(eRender).ok();
        self.microphone = Endpoint::open(eCapture).ok();
    }

    pub fn availability(&self) -> AudioAvailability {
        AudioAvailability {
            system: self.system.is_some(),
            microphone: self.microphone.is_some(),
        }
    }

    pub fn collect(&mut self, start: i64, elapsed: i64) {
        for slot in [&mut self.system, &mut self.microphone] {
            if let Some(endpoint) = slot
                && endpoint.collect(start, elapsed, self.written).is_err()
            {
                *slot = None;
            }
        }
    }

    pub fn next_block(&mut self, until: i64, flush: bool) -> Option<AudioBlock> {
        let remaining = ticks_to_frames(until) - self.written;
        let frames = remaining.min(BLOCK_FRAMES);
        if frames <= 0 || (frames < BLOCK_FRAMES && !flush) {
            return None;
        }
        let mut mixed = vec![[0i32; 2]; frames as usize];
        let both = self.system.is_some() && self.microphone.is_some();
        if let Some(endpoint) = &mut self.system {
            mix_packets(
                &mut endpoint.queue,
                self.written,
                &mut mixed,
                if both { 65 } else { 100 },
            );
        }
        if let Some(endpoint) = &mut self.microphone {
            mix_packets(
                &mut endpoint.queue,
                self.written,
                &mut mixed,
                if both { 85 } else { 100 },
            );
        }
        let samples = output_samples(mixed, &mut self.gain);
        let block = AudioBlock {
            first: self.written,
            samples,
        };
        self.written += frames;
        Some(block)
    }
}

pub struct AudioBlock {
    pub first: i64,
    pub samples: Vec<Stereo>,
}

struct Packet {
    first: i64,
    samples: Vec<Stereo>,
}

impl Packet {
    fn end(&self) -> i64 {
        self.first + self.samples.len() as i64
    }
}

fn mix_packets(queue: &mut VecDeque<Packet>, first: i64, output: &mut [[i32; 2]], gain: i32) {
    let end = first + output.len() as i64;
    while let Some(packet) = queue.front() {
        if packet.first >= end {
            break;
        }
        for i in first.max(packet.first)..end.min(packet.end()) {
            let source = packet.samples[(i - packet.first) as usize];
            let target = &mut output[(i - first) as usize];
            for ch in 0..2 {
                target[ch] += i32::from(source[ch]) * gain / 100;
            }
        }
        if packet.end() > end {
            break;
        }
        queue.pop_front();
    }
}

fn output_samples(mixed: Vec<[i32; 2]>, gain: &mut f32) -> Vec<Stereo> {
    const CEILING: f32 = 25_000.0; // Reserve peak headroom for AAC playback.
    let peak = mixed
        .iter()
        .flatten()
        .map(|v| v.unsigned_abs())
        .max()
        .unwrap_or(0);
    let safe_gain = (CEILING / (peak.max(1) as f32)).min(1.0);
    *gain = gain.min(safe_gain);
    mixed
        .into_iter()
        .map(|frame| {
            // The block is buffered already. Apply the attenuation before its first
            // sample, using a shared gain for both channels and a slow release.
            *gain = (*gain + 0.00012).min(safe_gain);
            frame.map(|v| (v as f32 * *gain).round() as i16)
        })
        .collect()
}

pub struct Capture {
    limit: Arc<AtomicI64>,
    worker: Option<JoinHandle<AudioAvailability>>,
    blocks: mpsc::Receiver<AudioBlock>,
}

impl Capture {
    pub fn spawn(clock: Clock, start: i64, enable_at: Instant) -> io::Result<Self> {
        let limit = Arc::new(AtomicI64::new(-1));
        let worker_limit = Arc::clone(&limit);
        let (send, blocks) = mpsc::sync_channel(256);
        let worker = thread::Builder::new()
            .name("clippy-audio".into())
            .spawn(move || {
                let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
                let mut mixer = Mixer::silent();
                let mut opened = false;
                'capture: loop {
                    let elapsed = clock.ticks() - start;
                    let end = worker_limit.load(Ordering::Acquire);
                    let closing = end >= 0;
                    if initialized && !opened && !closing && Instant::now() >= enable_at {
                        mixer.enable_devices();
                        opened = true;
                    }
                    mixer.collect(start, elapsed);
                    let final_pass = closing && elapsed >= end + 450_000;
                    let until = if final_pass {
                        end
                    } else if closing {
                        (elapsed - CAPTURE_DELAY).min(end)
                    } else {
                        elapsed - CAPTURE_DELAY
                    };
                    while let Some(block) = mixer.next_block(until, final_pass) {
                        if final_pass {
                            if send.send(block).is_err() {
                                break 'capture;
                            }
                        } else if matches!(
                            send.try_send(block),
                            Err(mpsc::TrySendError::Disconnected(_))
                        ) {
                            break 'capture;
                        }
                    }
                    if final_pass {
                        break;
                    }
                    thread::park_timeout(Duration::from_millis(5));
                }
                let availability = mixer.availability();
                drop(mixer);
                if initialized {
                    unsafe {
                        CoUninitialize();
                    }
                }
                availability
            })?;
        Ok(Self {
            limit,
            worker: Some(worker),
            blocks,
        })
    }

    pub fn ready(&self) -> impl Iterator<Item = AudioBlock> + '_ {
        self.blocks.try_iter()
    }

    pub fn flush(&self, end: i64) -> impl Iterator<Item = AudioBlock> + '_ {
        self.signal(end);
        self.blocks.iter()
    }

    pub fn join(mut self) -> io::Result<AudioAvailability> {
        self.worker
            .take()
            .expect("audio worker")
            .join()
            .map_err(|_| io::Error::other("The audio capture worker stopped unexpectedly"))
    }

    fn signal(&self, end: i64) {
        self.limit.store(end.max(0), Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.signal(0);
        }
    }
}

struct Endpoint {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    queue: VecDeque<Packet>,
    previous_end: Option<i64>,
}

impl Endpoint {
    fn open(flow: EDataFlow) -> windows::core::Result<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(flow, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: 1, // WAVE_FORMAT_PCM
                nChannels: CHANNELS as u16,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * PCM_ALIGN,
                nBlockAlign: PCM_ALIGN as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mut flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if flow == eRender {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 5_000_000, 0, &format, None)?;
            let capture = client.GetService::<IAudioCaptureClient>()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                queue: VecDeque::new(),
                previous_end: None,
            })
        }
    }

    fn collect(&mut self, start: i64, elapsed: i64, written: i64) -> windows::core::Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? != 0 {
                let mut data = null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;

                if frames == 0 {
                    break;
                }
                let frames_i64 = i64::from(frames);
                let bad_timestamp =
                    flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || qpc == 0;
                let measured = ticks_to_frames(qpc as i64 - start);
                let first = if bad_timestamp {
                    self.previous_end
                        .unwrap_or_else(|| ticks_to_frames(elapsed) - frames_i64)
                } else if let Some(previous) = self.previous_end
                    && measured.abs_diff(previous) <= (RATE / 500) as u64
                {
                    previous
                } else {
                    measured.max(self.previous_end.unwrap_or(i64::MIN))
                };
                self.previous_end = Some(first + frames_i64);

                let silent = data.is_null() || flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                if !silent && first + frames_i64 > written {
                    let samples = (0..frames as usize)
                        .map(|index| data.cast::<Stereo>().add(index).read_unaligned())
                        .collect();
                    self.queue.push_back(Packet { first, samples });
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_video_consumer_does_not_stop_the_audio_clock() {
        let clock = Clock::new().unwrap();
        let start = clock.ticks();
        // An activation far in the future makes this exercise scheduling only.
        let capture =
            Capture::spawn(clock, start, Instant::now() + Duration::from_secs(30)).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(capture.ready().next().is_some());
        let blocks: Vec<_> = capture.flush(2_450_000).collect();
        let last = blocks.last().unwrap();
        assert_eq!(
            last.first + last.samples.len() as i64,
            ticks_to_frames(2_450_000)
        );
        assert!(!capture.join().unwrap().microphone);
    }
    #[test]
    fn loud_sources_do_not_flatten_at_full_scale() {
        let mixed = vec![[34_000, -34_000], [42_000, -42_000], [47_500, -47_500]];
        let out = output_samples(mixed, &mut 1.0);
        assert!(out.windows(2).all(|pair| pair[0][0] < pair[1][0]));
        assert!(out[2][0] < 30_000);
        assert!(out.iter().all(|frame| frame[1] == -frame[0]));
    }

    #[test]
    fn mixes_across_blocks_and_keeps_silent_gaps_on_the_timeline() {
        let mut packets = VecDeque::from([
            Packet {
                first: -1,
                samples: vec![[100, 200]; 3],
            },
            Packet {
                first: 4,
                samples: vec![[400, 800]; 3],
            },
        ]);
        let mut first = [[40, 40]; 5];
        mix_packets(&mut packets, 0, &mut first, 50);
        assert_eq!(
            first,
            [[90, 140], [90, 140], [40, 40], [40, 40], [240, 440]]
        );

        let mut second = [[0; 2]; 3];
        mix_packets(&mut packets, 5, &mut second, 100);
        assert_eq!(second, [[400, 800], [400, 800], [0, 0]]);
        assert!(packets.is_empty());
    }
}
