use lewton::inside_ogg::OggStreamReader;
use serde_json::Value;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::time::Duration;
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};

const TELEPORT: &str = "minecraft/sounds/mob/endermen/portal2.ogg";
const DEATH: &str = "minecraft/sounds/mob/endermen/death.ogg";
const QUIET_PEAK: i32 = 4096; // -18 dBFS
type Wave = Vec<u32>;

struct Cues {
    start: Wave,
    stop: Wave,
}

static LOCAL: OnceLock<Option<Cues>> = OnceLock::new();

fn installed() -> Option<&'static Cues> {
    LOCAL
        .get_or_init(|| {
            let appdata = PathBuf::from(std::env::var_os("APPDATA")?);
            for assets in [
                appdata.join(".minecraft/assets"),
                appdata.join("PrismLauncher/assets"),
            ] {
                if let Some(pair) = load_from(&assets) {
                    return Some(pair);
                }
            }
            None
        })
        .as_ref()
}

fn load_from(assets: &Path) -> Option<Cues> {
    let mut indexes: Vec<_> = fs::read_dir(assets.join("indexes"))
        .ok()?
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    indexes.sort_by_cached_key(|entry| {
        std::cmp::Reverse(entry.metadata().ok().and_then(|m| m.modified().ok()))
    });
    for index in indexes {
        let pair = (|| {
            let document: Value =
                serde_json::from_reader(BufReader::new(File::open(index.path()).ok()?)).ok()?;
            let objects = document.get("objects")?;
            let start = decode(&asset_path(assets, objects, TELEPORT)?)?;
            let stop = decode(&asset_path(assets, objects, DEATH)?)?;
            Some(Cues { start, stop })
        })();
        if pair.is_some() {
            return pair;
        }
    }
    None
}

fn asset_path(root: &Path, objects: &Value, name: &str) -> Option<PathBuf> {
    let hash = objects.get(name)?.get("hash")?.as_str()?;
    if hash.len() != 40 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(root.join("objects").join(&hash[..2]).join(hash))
}

fn decode(path: &Path) -> Option<Wave> {
    let mut ogg = OggStreamReader::new(BufReader::new(File::open(path).ok()?)).ok()?;
    let rate = ogg.ident_hdr.audio_sample_rate;
    let channels = u16::from(ogg.ident_hdr.audio_channels);
    if !(8_000..=96_000).contains(&rate) || !(1..=2).contains(&channels) {
        return None;
    }
    let mut samples = Vec::new();
    while let Some(packet) = ogg.read_dec_packet_itl().ok()? {
        samples.extend(packet);
        if samples.len() > (rate * u32::from(channels) * 8) as usize {
            return None;
        }
    }
    let peak = i32::from(samples.iter().map(|v| v.unsigned_abs()).max()?);
    if peak == 0 {
        return None;
    }
    let bytes = u32::try_from(samples.len() * 2).ok()?;
    let mut riff = Vec::with_capacity(44 + bytes as usize + 2);
    riff.extend_from_slice(b"RIFF");
    riff.extend_from_slice(&(36 + bytes).to_le_bytes());
    riff.extend_from_slice(b"WAVEfmt ");
    riff.extend_from_slice(&16u32.to_le_bytes());
    riff.extend_from_slice(&1u16.to_le_bytes());
    riff.extend_from_slice(&channels.to_le_bytes());
    riff.extend_from_slice(&rate.to_le_bytes());
    riff.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    riff.extend_from_slice(&(channels * 2).to_le_bytes());
    riff.extend_from_slice(&16u16.to_le_bytes());
    riff.extend_from_slice(b"data");
    riff.extend_from_slice(&bytes.to_le_bytes());
    for sample in samples {
        let quiet = (i32::from(sample) * QUIET_PEAK / peak.max(QUIET_PEAK)) as i16;
        riff.extend_from_slice(&quiet.to_le_bytes());
    }
    riff.resize(riff.len().next_multiple_of(4), 0);
    Some(
        riff.as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect(),
    )
}

pub fn start() -> Option<Duration> {
    let pair = installed()?;
    let played = unsafe {
        PlaySoundW(
            pair.start.as_ptr().cast(),
            null_mut(),
            SND_MEMORY | SND_NODEFAULT | SND_ASYNC,
        )
    } != 0;
    // PCM WAVE stores bytes per second at offset 28 and data length at 40.
    let duration = Duration::from_secs_f64(f64::from(pair.start[10]) / f64::from(pair.start[7]));
    played.then_some(duration + Duration::from_millis(40))
}

pub fn stop() {
    if let Some(pair) = installed() {
        unsafe {
            PlaySoundW(
                pair.stop.as_ptr().cast(),
                null_mut(),
                SND_MEMORY | SND_NODEFAULT | SND_ASYNC,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_path_is_resolved_only_for_valid_asset_hashes() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let objects =
            serde_json::json!({ TELEPORT: {"hash": hash}, DEATH: {"hash": "../../escape"} });
        let root = Path::new("assets");
        assert_eq!(
            asset_path(root, &objects, TELEPORT),
            Some(root.join("objects").join("01").join(hash))
        );
        assert!(asset_path(root, &objects, DEATH).is_none());
    }

    #[test]
    #[ignore = "needs the local Minecraft Java installation, never plays audio"]
    fn installed_originals_decode_with_a_quiet_peak() {
        let pair = installed().expect("local Java sound assets");
        assert_ne!(pair.start, pair.stop);
        for cue in [&pair.start, &pair.stop] {
            let wave: Vec<_> = cue.iter().flat_map(|word| word.to_le_bytes()).collect();
            assert_eq!(&wave[0..4], b"RIFF");
            let bytes = u32::from_le_bytes(wave[40..44].try_into().unwrap()) as usize;
            let peak = wave[44..44 + bytes]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|word| i16::from_le_bytes(*word).unsigned_abs())
                .max()
                .unwrap();
            assert!(peak > 0 && i32::from(peak) <= QUIET_PEAK);
            let speed = u32::from_le_bytes(wave[28..32].try_into().unwrap()) as f64;
            eprintln!(
                "{:.3} s, peak -{:.1} dBFS",
                bytes as f64 / speed,
                -20.0 * (f64::from(peak) / 32768.0).log10()
            );
        }
    }
}
