use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageReader, RgbImage};

/// Longest side of a preview, in pixels: enough for the preview area on a HiDPI screen,
/// and a small fraction of a 4K wallpaper's memory.
const MAX_SIDE: u32 = 800;

/// Loads a reduced copy of the wallpaper at `source`, keeping it in `cache_dir` so the
/// full-size original is only decoded once. Slow for a large image that isn't cached
/// yet (over a second for a 13000-pixel-wide one), so call it off the UI thread.
pub fn load(source: &Path, cache_dir: &Path) -> anyhow::Result<RgbImage> {
    let cached = cached_path(source, cache_dir)?;
    if let Ok(image) = decode(&cached) {
        return Ok(image.into_rgb8());
    }

    let original = decode(source)?;
    if original.width() <= MAX_SIDE && original.height() <= MAX_SIDE {
        return Ok(original.into_rgb8());
    }
    let reduced = original.thumbnail(MAX_SIDE, MAX_SIDE).into_rgb8();
    if let Err(e) = store(&reduced, &cached) {
        eprintln!("gui: failed to cache a preview: {e}");
    }
    Ok(reduced)
}

/// The name depends on the original's modification time and size, so an edited
/// wallpaper gets a new preview.
fn cached_path(source: &Path, cache_dir: &Path) -> anyhow::Result<PathBuf> {
    let metadata = std::fs::metadata(source)?;
    let mut key = DefaultHasher::new();
    (source, metadata.modified()?, metadata.len()).hash(&mut key);
    Ok(cache_dir.join(format!("{:016x}.jpg", key.finish())))
}

/// Goes by the file's content, not its extension, which is sometimes wrong in
/// downloaded wallpapers.
fn decode(path: &Path) -> anyhow::Result<DynamicImage> {
    Ok(ImageReader::open(path)?.with_guessed_format()?.decode()?)
}

/// Writes to a temporary name first, so another load never sees half a file.
fn store(image: &RgbImage, path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{:?}", std::thread::current().id()));
    image.save_with_format(&tmp, image::ImageFormat::Jpeg)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn save(path: &Path, width: u32, height: u32, color: [u8; 3]) {
        RgbImage::from_pixel(width, height, Rgb(color)).save(path).unwrap();
    }

    fn cached_files(dir: &Path) -> usize {
        std::fs::read_dir(dir).map(|entries| entries.count()).unwrap_or(0)
    }

    #[test]
    fn a_large_image_is_reduced_keeping_its_proportions() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        save(&source, 1600, 900, [10, 20, 30]);

        assert_eq!(load(&source, &dir.path().join("cache")).unwrap().dimensions(), (MAX_SIDE, 450));
    }

    #[test]
    fn a_small_image_is_not_enlarged() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        save(&source, 64, 32, [10, 20, 30]);

        assert_eq!(load(&source, &dir.path().join("cache")).unwrap().dimensions(), (64, 32));
    }

    /// Tampers with the cached copy to prove the second load reads it, rather than
    /// decoding the original again.
    #[test]
    fn a_second_load_comes_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let (source, cache) = (dir.path().join("a.png"), dir.path().join("cache"));
        save(&source, 1600, 900, [10, 20, 30]);
        load(&source, &cache).unwrap();
        assert_eq!(cached_files(&cache), 1);

        let cached = std::fs::read_dir(&cache).unwrap().next().unwrap().unwrap().path();
        save(&cached, 8, 8, [0, 0, 0]);
        assert_eq!(load(&source, &cache).unwrap().dimensions(), (8, 8));
    }

    #[test]
    fn editing_the_original_is_not_hidden_by_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let (source, cache) = (dir.path().join("a.png"), dir.path().join("cache"));
        save(&source, 1600, 900, [10, 20, 30]);
        load(&source, &cache).unwrap();

        save(&source, 900, 1600, [10, 20, 30]);
        // Set explicitly so this doesn't depend on the filesystem's clock resolution.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&source).unwrap().set_modified(later).unwrap();
        assert_eq!(load(&source, &cache).unwrap().dimensions(), (450, MAX_SIDE));
    }

    #[test]
    fn a_corrupt_cached_copy_is_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        let (source, cache) = (dir.path().join("a.png"), dir.path().join("cache"));
        save(&source, 1600, 900, [10, 20, 30]);
        load(&source, &cache).unwrap();

        let cached = std::fs::read_dir(&cache).unwrap().next().unwrap().unwrap().path();
        std::fs::write(&cached, b"garbage").unwrap();
        assert_eq!(load(&source, &cache).unwrap().dimensions(), (MAX_SIDE, 450));
        assert!(image::open(&cached).is_ok());
    }

    #[test]
    fn an_unwritable_cache_still_produces_a_preview() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        save(&source, 1600, 900, [10, 20, 30]);
        let not_a_dir = dir.path().join("file");
        std::fs::write(&not_a_dir, b"x").unwrap();

        assert_eq!(load(&source, &not_a_dir).unwrap().dimensions(), (MAX_SIDE, 450));
    }

    #[test]
    fn a_missing_image_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(&dir.path().join("missing.png"), &dir.path().join("cache")).is_err());
    }
}
