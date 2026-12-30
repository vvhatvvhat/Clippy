use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const PEARL_PATH: &str = "assets/minecraft/textures/item/ender_pearl.png";

pub struct Sprite {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<[u8; 4]>,
}

pub fn pearl() -> Option<&'static Sprite> {
    static PEARL: OnceLock<Option<Sprite>> = OnceLock::new();
    PEARL.get_or_init(find_local_pearl).as_ref()
}

fn find_local_pearl() -> Option<Sprite> {
    let versions = PathBuf::from(std::env::var_os("APPDATA")?).join(".minecraft/versions");
    let mut jars: Vec<_> = fs::read_dir(versions)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            // Version directory names may contain periods. The file has the full version name.
            let jar = entry
                .path()
                .join(format!("{}.jar", entry.file_name().to_str()?));
            jar.is_file().then_some(jar)
        })
        .collect();
    jars.sort_by_cached_key(|jar| {
        std::cmp::Reverse(jar.metadata().ok().and_then(|m| m.modified().ok()))
    });
    jars.iter().find_map(|jar| load_pearl(jar))
}

fn load_pearl(jar: &Path) -> Option<Sprite> {
    let mut archive = zip::ZipArchive::new(File::open(jar).ok()?).ok()?;
    let mut png = archive.by_name(PEARL_PATH).ok()?;
    if png.size() > 64 * 1024 {
        return None;
    }
    let mut bytes = Vec::with_capacity(png.size() as usize);
    png.read_to_end(&mut bytes).ok()?;
    decode(&bytes)
}

fn decode(bytes: &[u8]) -> Option<Sprite> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut decoder = decoder.read_info().ok()?;
    let info = decoder.info();
    if !matches!(info.width, 1..=64) || !matches!(info.height, 1..=64) {
        return None;
    }
    let mut decoded = vec![0u8; decoder.output_buffer_size()];
    let info = decoder.next_frame(&mut decoded).ok()?;
    let raw = &decoded[..info.buffer_size()];
    let pixels = match info.color_type {
        png::ColorType::Rgba => raw.as_chunks::<4>().0.to_vec(),
        png::ColorType::Rgb => raw
            .as_chunks::<3>()
            .0
            .iter()
            .map(|[r, g, b]| [*r, *g, *b, 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[v, a]| [*v, *v, *v, *a])
            .collect(),
        png::ColorType::Grayscale => raw.iter().map(|v| [*v, *v, *v, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some(Sprite {
        width: info.width as usize,
        height: info.height as usize,
        pixels,
    })
}

#[cfg(test)]
#[test]
#[ignore = "requires the local Minecraft Java installation"]
fn original_item_sprite_loads_from_the_installed_jar() {
    let sprite = pearl().expect("local Ender Pearl sprite");
    assert_eq!((sprite.width, sprite.height), (16, 16));
    assert!(sprite.pixels.iter().any(|px| px[3] == 0));
    assert!(sprite.pixels.iter().any(|px| px[3] == 255 && px[1] > px[0]));
}
