//! Game artwork uses only locally identified game IDs, never a remote URL from input.
//! Overrides are optional local JPEG/PNG files, named by the game's stable ID.
//! An unavailable/unknown game is represented by the UI's neutral fallback.

use image::{ImageFormat, ImageReader, Limits};
use std::{
    collections::HashMap,
    fs::File,
    io::{Cursor, Read},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIMENSION: u32 = 2048;
const RETRY_DELAY: Duration = Duration::from_secs(300);
const MAX_FAILURES: usize = 128;
const STEAM_HOST: &str = "shared.steamstatic.com";
const REPARSE_POINT: u32 = 0x400;

/// Never infer a Steam app ID from a title, process path, or user URL.
fn steam_app_id(game_id: &str) -> Option<u32> {
    let n = game_id.strip_prefix("steam:")?;
    let parsed = n.parse::<u32>().ok()?;
    (parsed != 0 && n == parsed.to_string()).then_some(parsed)
}

/// A restricted local filename, not a filepath. Colon is encoded to a plus sign
/// so distinct IDs do not collide on Windows; Steam receives a readable name.
fn local_key(game_id: &str) -> Option<String> {
    if let Some(id) = steam_app_id(game_id) {
        return Some(format!("steam-{id}"));
    }
    if game_id.is_empty()
        || game_id.len() > 96
        || !game_id.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-' | b':')
        })
        || game_id.starts_with("steam:")
        || game_id.starts_with("steam-")
    {
        return None;
    }
    // Prefix other IDs so even Windows reserved base names are harmless.
    Some(format!("game-{}", game_id.replace(':', "+")))
}

/// Show a safe local override hint without revealing a machine-specific absolute path.
/// PNG and JPEG files can be installed in this subfolder by the user; the background
/// resolver validates the actual image format, maximum bytes/dimensions and regular file type.
pub(crate) fn manual_override_path(game_id: &str) -> Option<String> {
    if game_id == "desktop" {
        return None;
    }
    local_key(game_id).map(|key| format!("game_artwork/overrides/{key}.png"))
}

static OVERRIDE_REVISION: AtomicU64 = AtomicU64::new(0);

/// The tray metadata worker can detect a successful local selection or clear operation and
/// refresh its existing cache lookup immediately. No network request is performed here.
pub(crate) fn override_revision() -> u64 {
    OVERRIDE_REVISION.load(Ordering::Acquire)
}

fn override_key(game_id: &str) -> anyhow::Result<String> {
    anyhow::ensure!(game_id != "desktop", "No game is detected.");
    local_key(game_id).ok_or_else(|| anyhow::anyhow!("Invalid detected game."))
}

fn confined_directory(
    cache_root: &Path,
    components: &[&str],
    create: bool,
) -> anyhow::Result<PathBuf> {
    let root = cache_root.canonicalize()?;
    let mut dir = root.clone();
    let mut result = cache_root.to_owned();
    for component in components {
        result.push(component);
        dir.push(component);
        match dir.symlink_metadata() {
            Ok(meta) => anyhow::ensure!(
                meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
                "Artwork directory is not a regular directory."
            ),
            Err(err) if create && err.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&dir) {
                    Ok(()) => (),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(err) => return Err(err.into()),
                }
                // Validate after creation too: another task may have created
                // the directory or a reparse point in the meantime.
                let meta = dir.symlink_metadata()?;
                anyhow::ensure!(
                    meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
                    "Artwork directory is not a regular directory."
                );
            }
            Err(err) => return Err(err.into()),
        }
        dir = dir.canonicalize()?;
        anyhow::ensure!(
            dir.starts_with(&root),
            "Artwork directory is outside the RustyClip profile."
        );
    }
    Ok(result)
}

fn override_dir(cache_root: &Path, game_id: &str) -> anyhow::Result<PathBuf> {
    let key = override_key(game_id)?;
    Ok(confined_directory(
        cache_root,
        &["game_artwork", "overrides", key.as_str()],
        true,
    )?
    .canonicalize()?)
}

/// A pointer identifies a single active immutable file. Existing textures are never edited in
/// place, so the GUI's path-keyed texture cache cannot show stale pixels after replacement.
/// `default` disables old local overrides without deleting any of the user's prior files.
enum ManagedOverride {
    Default,
    Selected(PathBuf),
}

fn managed_override(root: &Path, key: &str) -> Option<ManagedOverride> {
    let dir = confined_directory(root, &["game_artwork", "overrides", key], false).ok()?;
    let marker = dir.join("active.txt");
    let meta = marker.symlink_metadata().ok()?;
    if !meta.file_type().is_file() || meta.file_attributes() & REPARSE_POINT != 0 || meta.len() > 80
    {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(marker)
        .ok()?
        .take(81)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 80 {
        return None;
    }
    let name = std::str::from_utf8(&bytes).ok()?.trim();
    if name == "default" {
        return Some(ManagedOverride::Default);
    }
    let (version, extension) = name.split_once('.')?;
    let version = uuid::Uuid::parse_str(version).ok()?;
    if version.to_string() != name.split_once('.')?.0 || !matches!(extension, "png" | "jpg") {
        return None;
    }
    let path = dir.join(name);
    if !validated_file(&path) {
        return None;
    }
    let selected = path.canonicalize().ok()?;
    let canonical_root = root.canonicalize().ok()?;
    selected
        .starts_with(canonical_root)
        .then_some(ManagedOverride::Selected(selected))
}

pub(crate) fn choose_manual_artwork(
    cache_root: &Path,
    game_id: &str,
    source: &Path,
) -> anyhow::Result<PathBuf> {
    override_key(game_id)?;
    let metadata = source.symlink_metadata()?;
    anyhow::ensure!(
        metadata.file_type().is_file()
            && metadata.file_attributes() & REPARSE_POINT == 0
            && metadata.len() > 0
            && metadata.len() <= MAX_BYTES as u64,
        "Choose a regular PNG or JPEG artwork file under 2 MiB."
    );
    let mut bytes = Vec::new();
    File::open(source)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let (format, width, height) = decoded_image_info(&bytes).ok_or_else(|| {
        anyhow::anyhow!("Choose a valid PNG or JPEG artwork up to 2048 pixels wide/high and 2 MiB.")
    })?;
    anyhow::ensure!(
        width >= 180 && height >= 80,
        "Choose artwork at least 180 × 80 pixels for a clear banner."
    );
    let ext = if format == ImageFormat::Png {
        "png"
    } else {
        "jpg"
    };
    let dir = override_dir(cache_root, game_id)?;
    let filename = format!("{}.{ext}", uuid::Uuid::new_v4());
    let destination = dir.join(&filename);
    crate::config::atomic_write(&destination, &bytes)?;
    crate::config::atomic_write(&dir.join("active.txt"), filename.as_bytes())?;
    OVERRIDE_REVISION.fetch_add(1, Ordering::Release);
    Ok(destination)
}

pub(crate) fn clear_manual_artwork(cache_root: &Path, game_id: &str) -> anyhow::Result<()> {
    let dir = override_dir(cache_root, game_id)?;
    // Reversible: this changes only the active selection marker, preserving downloaded art,
    // old selected images and direct filesystem overrides as local backups.
    crate::config::atomic_write(&dir.join("active.txt"), b"default")?;
    OVERRIDE_REVISION.fetch_add(1, Ordering::Release);
    Ok(())
}

fn decoded_image_info(bytes: &[u8]) -> Option<(ImageFormat, u32, u32)> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return None;
    }
    let format = image::guess_format(bytes).ok()?;
    if !matches!(format, ImageFormat::Jpeg | ImageFormat::Png) {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    (decoded.width() > 0 && decoded.height() > 0).then_some((
        format,
        decoded.width(),
        decoded.height(),
    ))
}

fn valid_image(bytes: &[u8]) -> Option<ImageFormat> {
    decoded_image_info(bytes).map(|(format, _, _)| format)
}

fn validated_file(path: &Path) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    if !meta.file_type().is_file()
        || meta.file_attributes() & REPARSE_POINT != 0
        || meta.len() == 0
        || meta.len() > MAX_BYTES as u64
    {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return false;
    }
    match (
        path.extension().and_then(|e| e.to_str()),
        valid_image(&bytes),
    ) {
        (Some("jpg" | "jpeg"), Some(ImageFormat::Jpeg)) | (Some("png"), Some(ImageFormat::Png)) => {
            true
        }
        _ => false,
    }
}

/// Locate a valid explicit override first, then a previously downloaded image.
/// This function is synchronous and decodes bounded images; run on a worker,
/// not each rendering frame.  The caller may retain the resolved path.
pub fn cached_artwork(cache_root: &Path, game_id: &str) -> Option<PathBuf> {
    let key = local_key(game_id)?;
    let managed = managed_override(cache_root, &key);
    if let Some(ManagedOverride::Selected(path)) = &managed {
        return Some(path.clone());
    }
    for folder in ["overrides", "cache"] {
        if folder == "overrides" && matches!(&managed, Some(ManagedOverride::Default)) {
            continue;
        }
        // Only Steam app IDs may have network-generated cache entries.
        if folder == "cache" && steam_app_id(game_id).is_none() {
            continue;
        }
        let Ok(base) = confined_directory(cache_root, &["game_artwork", folder], false) else {
            continue;
        };
        for ext in ["jpg", "png", "jpeg"] {
            let path = base.join(format!("{key}.{ext}"));
            if validated_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn steam_header_url(appid: u32) -> Option<url::Url> {
    if appid == 0 {
        return None;
    }
    let url = url::Url::parse(&format!(
        "https://{STEAM_HOST}/store_item_assets/steam/apps/{appid}/header.jpg"
    ))
    .ok()?;
    (url.scheme() == "https"
        && url.host_str() == Some(STEAM_HOST)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

async fn download(appid: u32) -> Option<Vec<u8>> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(8))
        .build()
        .ok()?;
    let mut response = client.get(steam_header_url(appid)?).send().await.ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|len| len == 0 || len > MAX_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_BYTES.saturating_sub(bytes.len()) {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

type FailureMap = HashMap<(PathBuf, u32), Instant>;
static REQUESTS: OnceLock<tokio::sync::Mutex<FailureMap>> = OnceLock::new();

async fn lookup(cache_root: &Path, game_id: &str) -> Option<PathBuf> {
    let root = cache_root.to_owned();
    let game_id = game_id.to_owned();
    tokio::task::spawn_blocking(move || cached_artwork(&root, &game_id))
        .await
        .ok()
        .flatten()
}

/// Resolve artwork on a background task. Network access is restricted to fixed,
/// official Steam static URLs, constructed exclusively from a numeric app ID
/// discovered locally. Other games, including unidentified Roblox experiences,
/// use only a manual override; the UI presents a neutral fallback on None.
///
/// Call on game change, not from the GUI render loop. The serial worker prevents
/// overlapping network downloads. Failed requests back off for five minutes.
pub async fn resolve_artwork(cache_root: &Path, game_id: &str) -> Option<PathBuf> {
    if let Some(hit) = lookup(cache_root, game_id).await {
        return Some(hit);
    }
    let appid = steam_app_id(game_id)?;
    let mut failures = REQUESTS
        .get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
        .lock()
        .await;
    // Another request may have completed while this request waited.
    if let Some(hit) = lookup(cache_root, game_id).await {
        return Some(hit);
    }
    let now = Instant::now();
    failures.retain(|_, failed| now.duration_since(*failed) < RETRY_DELAY);
    let failure_key = (cache_root.to_owned(), appid);
    if failures.contains_key(&failure_key) {
        return None;
    }

    let result = async {
        let bytes = download(appid).await?;
        let root = cache_root.to_owned();
        tokio::task::spawn_blocking(move || {
            let ext = match valid_image(&bytes)? {
                ImageFormat::Jpeg => "jpg",
                ImageFormat::Png => "png",
                _ => return None,
            };
            let path = confined_directory(&root, &["game_artwork", "cache"], true)
                .ok()?
                .join(format!("steam-{appid}.{ext}"));
            // Never replace an already-present reparse point.
            if path.symlink_metadata().is_ok_and(|meta| {
                !meta.file_type().is_file() || meta.file_attributes() & REPARSE_POINT != 0
            }) {
                return None;
            }
            // Keep the entire write and validation off of the async/core/UI thread.
            crate::config::atomic_write(&path, &bytes).ok()?;
            Some(path)
        })
        .await
        .ok()
        .flatten()
    }
    .await;

    if result.is_none() {
        if failures.len() >= MAX_FAILURES {
            if let Some(oldest) = failures
                .iter()
                .min_by_key(|(_, t)| *t)
                .map(|(k, _)| k.clone())
            {
                failures.remove(&oldest);
            }
        }
        failures.insert(failure_key, Instant::now());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageBuffer, Rgba};
    use std::fs;

    fn sample(format: ImageFormat) -> Vec<u8> {
        let sample = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(8, 8, image::Rgb([7, 9, 12])));
        let mut bytes = Cursor::new(Vec::new());
        sample.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn confined_cache_checks_directory_types_and_creation() {
        let root = tempfile::tempdir().unwrap();
        assert!(confined_directory(root.path(), &["game_artwork", "cache"], false).is_err());
        let cache = confined_directory(root.path(), &["game_artwork", "cache"], true).unwrap();
        assert!(cache.is_dir());
        assert_eq!(
            confined_directory(root.path(), &["game_artwork", "cache"], false).unwrap(),
            cache
        );
        fs::write(cache.join("not-dir"), b"x").unwrap();
        assert!(
            confined_directory(root.path(), &["game_artwork", "cache", "not-dir"], true).is_err()
        );
    }

    #[test]
    fn only_canonical_positive_numeric_steam_ids_generate_urls() {
        assert_eq!(steam_app_id("steam:730"), Some(730));
        assert_eq!(steam_app_id("steam-730"), None);
        for id in [
            "steam:0",
            "steam:00730",
            "steam:4294967296",
            "steam:730/../../x",
            "steam:730?x",
            "roblox",
            "https://evil.test/",
            "",
            "steam:+730",
        ] {
            assert_eq!(steam_app_id(id), None);
        }
        assert_eq!(
            steam_header_url(730).unwrap().as_str(),
            "https://shared.steamstatic.com/store_item_assets/steam/apps/730/header.jpg"
        );
        assert!(steam_header_url(0).is_none());
    }

    #[test]
    fn manual_override_hint_uses_the_same_sanitized_cache_key() {
        assert_eq!(
            manual_override_path("steam:730").as_deref(),
            Some("game_artwork/overrides/steam-730.png")
        );
        assert_eq!(
            manual_override_path("roblox").as_deref(),
            Some("game_artwork/overrides/game-roblox.png")
        );
        assert!(manual_override_path("desktop").is_none());
        assert!(manual_override_path("../anything").is_none());
    }

    #[test]
    fn accepts_only_valid_bounded_png_jpeg() {
        assert_eq!(
            valid_image(&sample(ImageFormat::Png)),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            valid_image(&sample(ImageFormat::Jpeg)),
            Some(ImageFormat::Jpeg)
        );
        assert!(valid_image(b"hello world").is_none());
        assert!(valid_image(&vec![0; MAX_BYTES + 1]).is_none());
        let img = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(
            MAX_DIMENSION + 1,
            1,
            Rgba([0, 0, 0, 0]),
        ));
        let mut bytes = Cursor::new(Vec::new());
        img.write_to(&mut bytes, ImageFormat::Png).unwrap();
        assert!(valid_image(bytes.get_ref()).is_none());
    }

    #[test]
    fn override_wins_and_wrong_format_or_corrupt_cache_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("game_artwork");
        fs::create_dir_all(base.join("cache")).unwrap();
        let cache = base.join("cache/steam-730.jpg");
        fs::write(&cache, b"invalid").unwrap();
        assert!(cached_artwork(root.path(), "steam:730").is_none());
        fs::write(&cache, sample(ImageFormat::Png)).unwrap();
        assert!(cached_artwork(root.path(), "steam:730").is_none());
        fs::write(&cache, sample(ImageFormat::Jpeg)).unwrap();
        assert_eq!(cached_artwork(root.path(), "steam:730"), Some(cache));
        fs::create_dir_all(base.join("overrides")).unwrap();
        let overr = base.join("overrides/steam-730.png");
        fs::write(&overr, sample(ImageFormat::Png)).unwrap();
        assert_eq!(cached_artwork(root.path(), "steam:730"), Some(overr));
        assert!(cached_artwork(root.path(), "../steam:730").is_none());
    }

    #[test]
    fn selected_override_replaces_by_unique_path_and_clear_retains_every_file() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let path = root.path().join("source.png");
        let image =
            DynamicImage::ImageRgb8(ImageBuffer::from_pixel(240, 100, image::Rgb([7, 9, 12])));
        image.save(&path)?;
        let direct_dir = root.path().join("game_artwork/overrides");
        fs::create_dir_all(&direct_dir)?;
        let direct = direct_dir.join("game-roblox.png");
        fs::copy(&path, &direct)?;
        let first = choose_manual_artwork(root.path(), "roblox", &path)?;
        let second = choose_manual_artwork(root.path(), "roblox", &path)?;
        assert_ne!(first, second);
        assert_eq!(cached_artwork(root.path(), "roblox"), Some(second.clone()));
        clear_manual_artwork(root.path(), "roblox")?;
        assert_eq!(cached_artwork(root.path(), "roblox"), None);
        assert!(first.is_file() && second.is_file() && direct.is_file() && path.is_file());
        let third = choose_manual_artwork(root.path(), "roblox", &path)?;
        assert_eq!(cached_artwork(root.path(), "roblox"), Some(third));
        Ok(())
    }

    #[test]
    fn invalid_manual_selection_does_not_replace_active_override() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("tiny.png");
        fs::write(&path, sample(ImageFormat::Png))?;
        assert!(choose_manual_artwork(root.path(), "roblox", &path).is_err());
        assert!(choose_manual_artwork(root.path(), "../evil", &path).is_err());
        assert!(clear_manual_artwork(root.path(), "desktop").is_err());
        assert!(cached_artwork(root.path(), "roblox").is_none());
        assert!(!root.path().join("game_artwork").exists());
        Ok(())
    }

    #[tokio::test]
    async fn unknown_games_use_overrides_without_any_network() {
        let root = tempfile::tempdir().unwrap();
        assert!(resolve_artwork(root.path(), "desktop").await.is_none());
        let dir = root.path().join("game_artwork/overrides");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("game-roblox.png");
        fs::write(&path, sample(ImageFormat::Png)).unwrap();
        assert_eq!(resolve_artwork(root.path(), "roblox").await, Some(path));
    }
}
