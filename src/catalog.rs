use crate::{
    config::{atomic_write, Config, Paths},
    ui_model::{ClipAudioTrack, ClipRow, ClipStatus},
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};
use tokio::process::Command;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipMeta {
    pub title: Option<String>,
    pub game: Option<String>,
    pub game_id: String,
    pub artwork_key: String,
    /// User-selected capture configuration, not a promise that an audio input was available.
    pub audio_mode: String,
    pub audio_tracks: Option<Vec<ClipAudioTrack>>,
    pub saved_at: i64,
    pub bytes: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub codec: String,
    pub link: Option<String>,
    pub drive_file: Option<String>,
    pub folder: String,
    pub uploaded: bool,
    /// A remote receipt must refer to the current local source, not a reused filename.
    pub upload_source: Option<UploadSource>,
    pub hidden: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadSource {
    path_sha256: String,
    volume_serial: u32,
    file_index: u64,
    bytes: u64,
    modified_ns: u128,
    created_ns: u128,
}
fn upload_source(path: &Path) -> Result<UploadSource> {
    use sha2::{Digest, Sha256};
    use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    normal_local_file(path)?;
    let file = fs::File::open(path)?;
    let meta = file.metadata()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    anyhow::ensure!(
        unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) } != 0,
        "The original clip identity could not be verified."
    );
    anyhow::ensure!(info.dwFileAttributes & 0x400 == 0, "Clip is redirected.");
    let file_index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    let canonical = path.canonicalize()?;
    let mut hasher = Sha256::new();
    for unit in canonical.as_os_str().encode_wide() {
        hasher.update(unit.to_le_bytes());
    }
    Ok(UploadSource {
        path_sha256: format!("{:x}", hasher.finalize()),
        volume_serial: info.dwVolumeSerialNumber,
        file_index,
        bytes: meta.len(),
        modified_ns: meta.modified()?.duration_since(UNIX_EPOCH)?.as_nanos(),
        created_ns: meta.created()?.duration_since(UNIX_EPOCH)?.as_nanos(),
    })
}
fn check_upload_source(meta: &ClipMeta, path: &Path) -> Result<()> {
    if meta.uploaded || meta.drive_file.is_some() || meta.link.is_some() {
        anyhow::ensure!(meta.upload_source.as_ref() == Some(&upload_source(path)?),
            "An older Drive record has the same clip name but is not bound to this local file. Keep both; use a unique local filename before uploading or deleting.");
    }
    Ok(())
}
fn id_ok(id: &str) -> bool {
    if id.len() > 235
        || id
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
        || id.contains(['\\', '/', ':', '\0'])
        || !id.to_ascii_lowercase().ends_with(".mp4")
    {
        return false;
    }
    // Windows resolves device aliases even when they have an extension. Never pass
    // these names to a shell, media decoder or metadata path.
    let stem = id
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(*prefix).is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }) {
        return false;
    }
    let mut c = Path::new(id).components();
    matches!(c.next(), Some(Component::Normal(_))) && c.next().is_none()
}
pub(crate) fn normal_local_file(path: &Path) -> std::io::Result<fs::Metadata> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let m = path.symlink_metadata()?;
    if !m.file_type().is_file() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Not a normal local file",
        ));
    }
    Ok(m)
}
pub(crate) const CLOUD_STAGING: &str = "cloud-staging";

/// Only RustyClip's opt-in capture worker writes to this separate private directory.
/// Historical clips remain in the configured library directory.
pub(crate) fn staging_dir(paths: &Paths) -> Result<PathBuf> {
    crate::ui_ipc::require_private_cloud_profile(paths)?;
    crate::ui_ipc::secure_storage_child(&paths.local, CLOUD_STAGING)
}

fn existing_staging_dir(paths: &Paths) -> Result<PathBuf> {
    if !paths.local.join(CLOUD_STAGING).is_dir() {
        bail!("No cloud staging directory.");
    }
    staging_dir(paths)
}

pub(crate) fn staged_file(paths: &Paths, id: &str) -> Result<PathBuf> {
    if !id_ok(id) {
        bail!("Invalid clip name.");
    }
    let dir = existing_staging_dir(paths)?;
    let file = dir.join(id);
    normal_local_file(&file)?;
    crate::ui_ipc::verify_private_acl(&file)?;
    anyhow::ensure!(
        file.canonicalize()? == dir.join(id),
        "Cloud staging file was redirected."
    );
    Ok(file)
}

pub(crate) fn is_staged(paths: &Paths, path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|id| staged_file(paths, id).ok())
        .zip(path.canonicalize().ok())
        .is_some_and(|(valid, actual)| valid == actual)
}

pub fn local_file(paths: &Paths, cfg: &Config, id: &str) -> Result<PathBuf> {
    if !id_ok(id) {
        bail!("Invalid clip name.")
    }
    let file = paths.clips(cfg).join(id);
    if normal_local_file(&file).is_ok() {
        return Ok(file);
    }
    staged_file(paths, id).context("This clip no longer exists or is not a normal local file.")
}
fn meta_path(paths: &Paths, id: &str) -> Result<PathBuf> {
    if !id_ok(id) {
        bail!("Invalid clip ID.")
    }
    Ok(paths.local.join("catalog").join(format!("{id}.json")))
}
const MAX_METADATA_BYTES: u64 = 64 * 1024;
fn read_metadata_strict(path: &Path) -> Result<Option<ClipMeta>> {
    // Missing metadata is a new record. Damaged, unreadable or redirected metadata
    // is not a blank record and must never be overwritten by a partial update.
    let info = match normal_local_file(path) {
        Ok(info) => info,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            bail!("The clip metadata is unreadable or not a normal file; it was kept unchanged.")
        }
    };
    anyhow::ensure!(
        info.len() <= MAX_METADATA_BYTES,
        "The clip metadata is too large; it was kept unchanged."
    );
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_METADATA_BYTES,
        "The clip metadata is too large; it was kept unchanged."
    );
    let meta = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow!("The clip metadata is damaged; it was kept unchanged."))?;
    Ok(Some(meta))
}
fn read_metadata(path: &Path) -> Option<ClipMeta> {
    read_metadata_strict(path).ok().flatten()
}
pub fn load_strict(paths: &Paths, id: &str) -> Result<ClipMeta> {
    Ok(read_metadata_strict(&meta_path(paths, id)?)?.unwrap_or_default())
}
pub fn load_for_local(paths: &Paths, path: &Path, id: &str) -> Result<ClipMeta> {
    let meta = load_strict(paths, id)?;
    check_upload_source(&meta, path)?;
    Ok(meta)
}
pub fn load_for_action(paths: &Paths, cfg: &Config, id: &str) -> Result<ClipMeta> {
    match local_file(paths, cfg, id) {
        Ok(path) => load_for_local(paths, &path, id),
        Err(_) => load_strict(paths, id),
    }
}
pub fn load(paths: &Paths, id: &str) -> ClipMeta {
    meta_path(paths, id)
        .ok()
        .and_then(|p| read_metadata(&p))
        .unwrap_or_default()
}
// All metadata writes occur in the tray process, across the uploader, thumbnail
// worker and dashboard commands. Serialize the entire read/modify/write transaction.
static META_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn update_checked(
    paths: &Paths,
    id: &str,
    set: impl FnOnce(&mut ClipMeta) -> Result<()>,
) -> Result<()> {
    let _guard = META_WRITE
        .lock()
        .map_err(|_| anyhow!("Clip metadata lock poisoned"))?;
    let path = meta_path(paths, id)?;
    let mut m = read_metadata_strict(&path)?.unwrap_or_default();
    set(&mut m)?;
    atomic_write(&path, &serde_json::to_vec(&m)?)
}
pub fn update(paths: &Paths, id: &str, set: impl FnOnce(&mut ClipMeta)) -> Result<()> {
    update_checked(paths, id, |m| {
        set(m);
        Ok(())
    })
}
pub fn update_for_local(
    paths: &Paths,
    id: &str,
    source: &Path,
    set: impl FnOnce(&mut ClipMeta),
) -> Result<()> {
    update_checked(paths, id, |m| {
        check_upload_source(m, source)?;
        set(m);
        Ok(())
    })
}
pub fn mark_uploaded(
    paths: &Paths,
    id: &str,
    source: &Path,
    set: impl FnOnce(&mut ClipMeta),
) -> Result<()> {
    update_checked(paths, id, |m| {
        check_upload_source(m, source)?;
        let identity = upload_source(source)?;
        set(m);
        m.upload_source = Some(identity);
        Ok(())
    })
}
pub fn record_game(
    paths: &Paths,
    id: &str,
    game: &crate::game_detection::GameInfo,
    audio_mode: &str,
) -> Result<()> {
    update(paths, id, |m| {
        // Only write metadata at clip save time; later UI refreshes cannot reclassify it.
        if m.game.is_none() {
            m.game = Some(game.title.clone());
            m.game_id = game.id.clone();
            m.artwork_key = game.art_key.clone();
            m.audio_mode = audio_mode.to_owned();
            // Store the time of saving rather than reclassifying on later file modification.
            if m.saved_at == 0 {
                m.saved_at = chrono::Utc::now().timestamp();
            }
        }
    })
}

pub fn stamp(m: &fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|x| x.as_secs() as i64)
        .unwrap_or_default()
}
pub fn index(paths: &Paths, cfg: &Config) -> Vec<ClipRow> {
    use std::collections::BTreeMap;
    let mut names = BTreeMap::new();
    let directories = std::iter::once((paths.clips(cfg), false))
        .chain(existing_staging_dir(paths).ok().map(|dir| (dir, true)));
    for (dir, staged) in directories {
        let Ok(files) = fs::read_dir(dir) else {
            continue;
        };
        for e in files.flatten() {
            let Ok(id) = e.file_name().into_string() else {
                continue;
            };
            if id_ok(&id) && e.file_type().is_ok_and(|f| f.is_file()) {
                if let Ok(m) = normal_local_file(&e.path()) {
                    names.entry(id).or_insert((
                        true,
                        stamp(&m),
                        m.len(),
                        staged,
                        m.modified().ok(),
                    ));
                }
            }
        }
    }
    if let Ok(files) = fs::read_dir(paths.local.join("catalog")) {
        for e in files.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some(id) = n.strip_suffix(".json") {
                if id_ok(id) {
                    names
                        .entry(id.to_owned())
                        .or_insert((false, 0, 0, false, None));
                }
            }
        }
    }
    let thumbnail_dir = existing_local_thumbnail_dir(paths).ok();
    let mut rows = Vec::new();
    for (id, (local, time, size, staged, source_modified)) in names {
        // Preserve the historical sidecar, but do not present its receipt or cached
        // imagery as belonging to a different file which reused the basename.
        let (m, conflict) = if local {
            match local_file(paths, cfg, &id).and_then(|path| load_for_local(paths, &path, &id)) {
                Ok(m) => (m, false),
                Err(_) => (ClipMeta::default(), true),
            }
        } else {
            (load(paths, &id), false)
        };
        if m.hidden || (!local && !m.uploaded) {
            continue;
        }
        let cache_source_matches = m.bytes != 0 && m.bytes == size && m.duration_ms > 0;
        let mut row = ClipRow {
            id: id.clone(),
            title: m.title.unwrap_or_else(|| {
                if id.starts_with("clip_") && time > 0 {
                    chrono::DateTime::from_timestamp(time, 0)
                        .map(|t| {
                            t.with_timezone(&chrono::Local)
                                .format("Replay · %b %-d, %H:%M")
                                .to_string()
                        })
                        .unwrap_or_else(|| id.clone())
                } else {
                    id.trim_end_matches(".mp4").to_owned()
                }
            }),
            saved_at: if m.saved_at != 0 { m.saved_at } else { time },
            bytes: if size == 0 { m.bytes } else { size },
            duration_ms: m.duration_ms,
            width: m.width,
            height: m.height,
            fps: m.fps,
            codec: m.codec,
            game_id: m.game_id,
            game_title: m.game.unwrap_or_default(),
            audio_mode: m.audio_mode,
            audio_tracks: m.audio_tracks,
            artwork_key: m.artwork_key,
            folder: m.folder,
            local,
            cloud_staging: staged,
            metadata_unverified: conflict,
            drive_link: m.link,
            status: if m.uploaded {
                ClipStatus::Uploaded
            } else {
                ClipStatus::Local
            },
            ..ClipRow::default()
        };
        // The cloud-only history must never inherit an old basename image.
        // Verified cloud thumbnails are overlaid by the service using the live grant.
        if local && !conflict && !staged && cache_source_matches {
            if let (Some(dir), Some(source_modified)) = (thumbnail_dir.as_ref(), source_modified) {
                let current_cache = |p: &Path| {
                    normal_local_file(p)
                        .and_then(|meta| meta.modified())
                        .is_ok_and(|modified| modified >= source_modified)
                };
                let p = dir.join(format!("{id}.thumb.jpg"));
                if current_cache(&p) {
                    row.thumbnail = Some(p);
                }
                let p = dir.join(format!("{id}.strip.jpg"));
                if current_cache(&p) {
                    row.contact_sheet = Some(p);
                }
            }
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| b.saved_at.cmp(&a.saved_at).then_with(|| b.id.cmp(&a.id)));
    rows.truncate(4000);
    rows
}
// The clip library auto-indexes files supplied by the user. An .mp4 filename is not
// enough: FFmpeg's automatic format probing will accept a renamed ffconcat playlist.
// Force the expected demuxer, local protocol, and disabled external data references.
const LOCAL_MP4_INPUT_ARGS: &[&str] = &[
    "-f",
    "mov",
    "-protocol_whitelist",
    "file",
    "-enable_drefs",
    "0",
];

async fn cmd(exe: &Path, args: &[&str], path: &Path) -> Result<Vec<u8>> {
    let mut c = Command::new(exe);
    c.args(LOCAL_MP4_INPUT_ARGS)
        .args(args)
        .arg(path)
        .kill_on_drop(true)
        .creation_flags(0x0800_0000);
    let out = tokio::time::timeout(std::time::Duration::from_secs(12), c.output())
        .await
        .context("FFmpeg request timed out")??;
    if !out.status.success() {
        bail!("FFmpeg could not read this clip.")
    }
    Ok(out.stdout)
}
#[derive(Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    format: Option<ProbeFormat>,
}
#[derive(Deserialize)]
struct ProbeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    channels: Option<u32>,
    sample_rate: Option<String>,
    tags: Option<ProbeTags>,
    width: Option<u32>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    duration: Option<String>,
}
#[derive(Deserialize)]
struct ProbeTags {
    handler_name: Option<String>,
}
fn audio_tracks(streams: &[ProbeStream]) -> Vec<ClipAudioTrack> {
    streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .take(16)
        .enumerate()
        .map(|(i, stream)| {
            // Only our known handler labels are recognized. An arbitrary imported file may
            // have private, malicious or misleading tag text; never present it as verified.
            let name = match stream.tags.as_ref().and_then(|t| t.handler_name.as_deref()) {
                Some(n @ ("Mixed (System + Mic)" | "System audio" | "Microphone")) => n.to_owned(),
                _ => format!("Track {}", i + 1),
            };
            let codec = stream
                .codec_name
                .as_deref()
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 24
                        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
                .unwrap_or("")
                .to_owned();
            let sample_rate = stream
                .sample_rate
                .as_deref()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|n| (8000..=384000).contains(n))
                .unwrap_or_default();
            ClipAudioTrack {
                name,
                codec,
                channels: stream
                    .channels
                    .filter(|n| (1..=64).contains(n))
                    .unwrap_or_default(),
                sample_rate,
            }
        })
        .collect()
}
#[derive(Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
}
/// Inspect container streams without decoding video frames. Safe to run on a bounded
/// background worker even when Studio is closed; UI can retry after a transient fault.
pub async fn inspect(paths: &Paths, cfg: &Config, id: &str) -> Result<ClipMeta> {
    let path = local_file(paths, cfg, id)?;
    let meta = path.metadata()?;
    let mut m = load_for_local(paths, &path, id)?;
    if m.duration_ms == 0 || m.bytes != meta.len() || m.audio_tracks.is_none() {
        let probe: Probe = serde_json::from_slice(
            &cmd(
                &cfg.recorder.ffprobe_path,
                &[
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name,width,height,avg_frame_rate,duration,channels,sample_rate:stream_tags=handler_name:format=duration",
                    "-of",
                    "json",
                ],
                &path,
            )
            .await?,
        )?;
        let audio = audio_tracks(&probe.streams);
        let v = probe
            .streams
            .into_iter()
            .find(|s| s.codec_type.as_deref() == Some("video"))
            .context("MP4 has no video stream")?;
        let positive_duration = |value: Option<String>| {
            value
                .and_then(|x| x.parse::<f64>().ok())
                .filter(|x| x.is_finite() && *x > 0.0)
        };
        let duration = positive_duration(v.duration)
            .or_else(|| positive_duration(probe.format.and_then(|f| f.duration)))
            .context("Clip duration unavailable")?;
        let fps = v
            .avg_frame_rate
            .as_deref()
            .and_then(|s| s.split_once('/'))
            .and_then(|(a, b)| Some(a.parse::<f32>().ok()? / b.parse::<f32>().ok()?))
            .filter(|n| n.is_finite() && *n > 0.0)
            .unwrap_or_default();
        update_for_local(paths, id, &path, |m| {
            m.bytes = meta.len();
            if m.saved_at == 0 {
                m.saved_at = stamp(&meta);
            }
            m.audio_tracks = Some(audio);
            m.duration_ms = (duration * 1000.).round() as u64;
            m.width = v.width.unwrap_or_default();
            m.height = v.height.unwrap_or_default();
            m.codec = v.codec_name.unwrap_or_default();
            m.fps = fps;
        })?;
        m = load_for_local(paths, &path, id)?;
    }
    Ok(m)
}
// Individual cached images are bounded; they are never the video or an OAuth credential.
const MAX_THUMBNAIL_BYTES: usize = 5 * 1024 * 1024;
const THUMB_WIDTH: u32 = 832;
const THUMB_HEIGHT: u32 = 468;
const CLOUD_THUMBNAILS: &str = "cloud-thumbnails";
// Automatic clip saves, staging previews and dashboard requests can overlap.
// Only one thumbnail/contact-sheet decode may run at a time.
static THUMBNAIL_WORK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

fn decode_thumbnail_bytes(bytes: &[u8], jpeg_only: bool) -> Result<image::DynamicImage> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_THUMBNAIL_BYTES,
        "Thumbnail exceeds the supported image size."
    );
    let format = image::guess_format(bytes)?;
    ensure!(
        format == image::ImageFormat::Jpeg || (!jpeg_only && format == image::ImageFormat::Png),
        "Unsupported thumbnail image format."
    );
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode()?;
    ensure!(
        decoded.width() > 0 && decoded.height() > 0,
        "The thumbnail has invalid dimensions."
    );
    Ok(decoded)
}

fn read_cached_jpeg(path: &Path) -> Result<image::DynamicImage> {
    let meta = normal_local_file(path)?;
    ensure!(
        meta.len() > 0 && meta.len() <= MAX_THUMBNAIL_BYTES as u64,
        "Invalid thumbnail file size."
    );
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_THUMBNAIL_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    decode_thumbnail_bytes(&bytes, true)
}

fn cached_jpeg_valid(path: &Path) -> bool {
    read_cached_jpeg(path).is_ok()
}

fn cache_needs_render(path: &Path) -> Result<bool> {
    match normal_local_file(path) {
        Ok(_) => Ok(!cached_jpeg_valid(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) => bail!("Preview cache is not a normal local file."),
    }
}

fn normal_cache_directory(path: &Path) -> Result<PathBuf> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && !meta.file_type().is_symlink() && meta.file_attributes() & 0x400 == 0,
        "Preview storage is not a normal directory."
    );
    Ok(path.canonicalize()?)
}

fn existing_local_thumbnail_dir(paths: &Paths) -> Result<PathBuf> {
    let intended = paths.local.canonicalize()?.join("thumbnails");
    let dir = normal_cache_directory(&intended)?;
    ensure!(dir == intended, "Preview storage was redirected.");
    Ok(dir)
}

fn local_thumbnail_dir(paths: &Paths) -> Result<PathBuf> {
    let base = paths.local.canonicalize()?;
    let intended = base.join("thumbnails");
    match fs::create_dir(&intended) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let dir = normal_cache_directory(&intended)?;
    ensure!(dir == intended, "Preview storage was redirected.");
    Ok(dir)
}

// Never use a basename to identify a cloud image. The caller must pass the
// verified grant UUID, and provider verification must match this exact Drive file.
fn cloud_thumbnail_key(clip: &ClipMeta, session: uuid::Uuid) -> Result<String> {
    use sha2::{Digest, Sha256};
    ensure!(
        clip.uploaded && !session.is_nil(),
        "No verified Drive clip session."
    );
    let id = clip
        .drive_file
        .as_deref()
        .context("Missing Drive clip ID.")?;
    ensure!(crate::uploader::valid_id(id), "Invalid Drive clip ID.");
    let link = clip
        .link
        .as_deref()
        .context("Missing Drive clip view link.")?;
    ensure!(link.len() <= 4096, "Invalid Drive clip view link.");
    let parsed = url::Url::parse(link)?;
    ensure!(
        parsed.scheme() == "https"
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.port().is_none()
            && matches!(
                parsed.host_str(),
                Some("drive.google.com" | "docs.google.com")
            ),
        "Invalid Drive clip view link."
    );
    let segments: Vec<_> = parsed
        .path_segments()
        .context("Invalid Drive clip path.")?
        .collect();
    let mut ids = parsed
        .query_pairs()
        .filter_map(|(key, value)| (key == "id").then_some(value));
    let query_id = ids.next();
    ensure!(ids.next().is_none(), "Ambiguous Drive clip view link.");
    let route_matches = match segments.as_slice() {
        ["file", "d", file_id, "view"] | ["file", "d", file_id] => {
            *file_id == id && query_id.as_deref().is_none_or(|value| value == id)
        }
        ["open"] => query_id.as_deref() == Some(id),
        _ => false,
    };
    ensure!(route_matches, "Drive link does not identify this clip.");
    let mut hash = Sha256::new();
    hash.update(b"rustyclip-cloud-thumbnail-v1");
    hash.update(session.as_bytes());
    hash.update(id.as_bytes());
    Ok(format!("{:x}.jpg", hash.finalize()))
}

fn cloud_thumbnail_dir(paths: &Paths, create: bool) -> Result<PathBuf> {
    crate::ui_ipc::require_private_cloud_profile(paths)?;
    let base = normal_cache_directory(&paths.local)?;
    let intended = base.join(CLOUD_THUMBNAILS);
    // Do not create a directory merely because the UI is looking for a thumbnail.
    if !create {
        normal_cache_directory(&intended)?;
    }
    let dir = crate::ui_ipc::secure_storage_child(&base, CLOUD_THUMBNAILS)?;
    ensure!(
        normal_cache_directory(&dir)? == intended,
        "Cloud thumbnail storage was redirected."
    );
    Ok(dir)
}

fn verified_cloud_cache_file(path: &Path) -> Result<()> {
    normal_local_file(path)?;
    ensure!(
        path.canonicalize()? == path,
        "Cloud thumbnail was redirected."
    );
    crate::ui_ipc::verify_private_acl(path)?;
    let image = read_cached_jpeg(path)?;
    ensure!(
        (image.width(), image.height()) == (THUMB_WIDTH, THUMB_HEIGHT),
        "Invalid cloud thumbnail dimensions."
    );
    Ok(())
}

/// Returns only a private, validated image file; never an external image URL.
pub fn cloud_thumbnail(paths: &Paths, clip: &ClipMeta, session: uuid::Uuid) -> Option<PathBuf> {
    let key = cloud_thumbnail_key(clip, session).ok()?;
    let path = cloud_thumbnail_dir(paths, false).ok()?.join(key);
    verified_cloud_cache_file(&path).ok()?;
    Some(path)
}

fn canonical_thumbnail_jpeg(bytes: &[u8]) -> Result<Vec<u8>> {
    let image = decode_thumbnail_bytes(bytes, false)?.to_rgb8();
    let (width, height) = image.dimensions();
    let scale = (f64::from(THUMB_WIDTH) / f64::from(width))
        .min(f64::from(THUMB_HEIGHT) / f64::from(height));
    let fit_width = (f64::from(width) * scale).round().max(1.0) as u32;
    let fit_height = (f64::from(height) * scale).round().max(1.0) as u32;
    let resized = if (fit_width, fit_height) == (width, height) {
        image
    } else {
        image::imageops::resize(
            &image,
            fit_width,
            fit_height,
            image::imageops::FilterType::Lanczos3,
        )
    };
    let mut canvas = image::RgbImage::new(THUMB_WIDTH, THUMB_HEIGHT);
    image::imageops::replace(
        &mut canvas,
        &resized,
        i64::from((THUMB_WIDTH - fit_width) / 2),
        i64::from((THUMB_HEIGHT - fit_height) / 2),
    );
    let mut encoded = Vec::new();
    // Decode and re-encode, never store original EXIF, embedded URLs, or trailing data.
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 88).encode_image(&canvas)?;
    ensure!(
        encoded.len() <= MAX_THUMBNAIL_BYTES,
        "Encoded thumbnail is too large."
    );
    Ok(encoded)
}

fn write_preview_image(dst: &Path, bytes: &[u8], private: bool) -> Result<()> {
    use std::io::Write;
    let parent = dst.parent().context("Missing preview directory.")?;
    let dir = normal_cache_directory(parent)?;
    let filename = dst.file_name().context("Missing preview filename.")?;
    let dst = dir.join(filename);
    match normal_local_file(&dst) {
        Ok(_) => {
            ensure!(dst.canonicalize()? == dst, "Preview file was redirected.");
            if private {
                crate::ui_ipc::verify_private_acl(&dst)?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => bail!("Preview cache is not a normal local file."),
    }
    let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
    if private {
        crate::ui_ipc::verify_private_acl(temp.path())?;
    }
    temp.write_all(bytes)?;
    temp.as_file_mut().sync_all()?;
    ensure!(
        normal_cache_directory(parent)? == dir,
        "Preview directory changed."
    );
    temp.persist(&dst).map_err(|e| e.error)?;
    Ok(())
}

// Cache images only, never clips. Limit retained old grant/file images without
// a remote delete, account migration, or recursive filesystem traversal. Scan
// in batches rather than on every thumbnail retrieval.
const MAX_CLOUD_CACHE_FILES: usize = 4096;
const MAX_CLOUD_CACHE_BYTES: u64 = 512 * 1024 * 1024;
static CLOUD_CACHE_WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn cloud_cache_name(name: &str) -> bool {
    name.strip_suffix(".jpg").is_some_and(|key| {
        key.len() == 64
            && key
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

fn prune_cloud_thumbnail_cache(dir: &Path, keep: &Path) {
    use std::sync::atomic::Ordering;
    if CLOUD_CACHE_WRITES.fetch_add(1, Ordering::Relaxed) % 32 != 0 {
        return;
    }
    prune_cloud_thumbnail_cache_limits(dir, keep, MAX_CLOUD_CACHE_FILES, MAX_CLOUD_CACHE_BYTES);
}

fn prune_cloud_thumbnail_cache_limits(dir: &Path, keep: &Path, max_files: usize, max_bytes: u64) {
    if normal_cache_directory(dir).ok().as_deref() != Some(dir) {
        return;
    }
    let Ok(items) = fs::read_dir(dir) else {
        return;
    };
    let mut entries = Vec::new();
    let mut bytes = 0u64;
    let mut count = 0usize;
    for item in items.flatten() {
        let path = item.path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(cloud_cache_name)
        {
            continue;
        }
        let Ok(meta) = normal_local_file(&path) else {
            continue;
        };
        bytes = bytes.saturating_add(meta.len());
        count += 1;
        if path != keep {
            if let Ok(modified) = meta.modified() {
                entries.push((modified, path, meta.len()));
            }
        }
    }
    if count <= max_files && bytes <= max_bytes {
        return;
    }
    entries.sort_by_key(|(modified, _, _)| *modified);
    for (_, path, size) in entries {
        if count <= max_files && bytes <= max_bytes {
            break;
        }
        // Recheck the exact confined normal file and ACL immediately before
        // deleting the derived cache entry; leave unusual entries untouched.
        if path.parent() == Some(dir)
            && normal_local_file(&path).is_ok()
            && path.canonicalize().ok().as_deref() == Some(path.as_path())
            && crate::ui_ipc::verify_private_acl(&path).is_ok()
            && fs::remove_file(&path).is_ok()
        {
            count = count.saturating_sub(1);
            bytes = bytes.saturating_sub(size);
        }
    }
}

/// Stores only small canonical raster data, partitioned by verified grant and remote
/// file identity. The caller has already confirmed that identity with Drive.
pub async fn store_cloud_thumbnail(
    paths: &Paths,
    clip: &ClipMeta,
    session: uuid::Uuid,
    bytes: Vec<u8>,
) -> Result<PathBuf> {
    let key = cloud_thumbnail_key(clip, session)?;
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || {
        let encoded = canonical_thumbnail_jpeg(&bytes)?;
        let dir = cloud_thumbnail_dir(&paths, true)?;
        let path = dir.join(key);
        write_preview_image(&path, &encoded, true)?;
        verified_cloud_cache_file(&path)?;
        prune_cloud_thumbnail_cache(&dir, &path);
        Ok(path)
    })
    .await
    .context("Cloud thumbnail worker failed.")?
}

// Bounded stdout and time. A malformed imported video cannot allocate an
// unbounded image/JSON buffer; the sidecar is terminated on cap or timeout.
async fn bounded_media_stdout(
    mut command: Command,
    cap: usize,
    timeout: std::time::Duration,
) -> Result<Vec<u8>> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .creation_flags(0x0800_0000);
    let mut child = command.spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .context("Missing preview output pipe.")?
        .take(cap as u64 + 1);
    tokio::time::timeout(timeout, async {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).await?;
        if output.len() > cap {
            let _ = child.kill().await;
            bail!("Preview output exceeded its size limit.");
        }
        ensure!(
            child.wait().await?.success(),
            "Could not decode clip thumbnail."
        );
        Ok(output)
    })
    .await
    .context("Clip thumbnail timed out.")?
}

async fn exact_probe_duration(cfg: &Config, src: &Path) -> Result<u64> {
    let mut command = Command::new(&cfg.recorder.ffprobe_path);
    command
        .args(LOCAL_MP4_INPUT_ARGS)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_type,duration:format=duration",
            "-of",
            "json",
        ])
        .arg(src);
    let probe: Probe = serde_json::from_slice(
        &bounded_media_stdout(command, 64 * 1024, std::time::Duration::from_secs(8)).await?,
    )?;
    let video = probe
        .streams
        .into_iter()
        .find(|s| s.codec_type.as_deref() == Some("video"))
        .context("MP4 has no video stream.")?;
    let positive_duration = |value: Option<String>| {
        value
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
    };
    let seconds = positive_duration(video.duration)
        .or_else(|| positive_duration(probe.format.and_then(|f| f.duration)))
        .context("Clip duration unavailable.")?;
    Ok((seconds * 1000.0).round().max(1.0) as u64)
}

fn thumbnail_seek_times(duration_ms: u64) -> Vec<u64> {
    let mut times = Vec::new();
    for fraction in [42u128, 72, 18] {
        let ms =
            ((u128::from(duration_ms) * fraction / 100) as u64).min(duration_ms.saturating_sub(50));
        if !times.contains(&ms) {
            times.push(ms);
        }
    }
    times
}

// A loading/transition frame can be mostly black. Prefer a real reasonably
// visible frame; if the entire clip is dark, keep the best actual frame instead
// of inventing or substituting an image. The score discounts letterbox bars.
fn thumbnail_quality(image: &image::DynamicImage) -> (bool, u64) {
    let rgb = image.to_rgb8();
    let mut total = 0u64;
    let mut visible = 0u64;
    let mut luminance = 0u64;
    for pixel in rgb.pixels().step_by(4) {
        let [r, g, b] = pixel.0;
        let luma = (54 * u64::from(r) + 183 * u64::from(g) + 19 * u64::from(b)) / 256;
        total += 1;
        luminance += luma;
        if r.max(g).max(b) >= 40 && luma >= 18 {
            visible += 1;
        }
    }
    let total = total.max(1);
    let good = visible * 100 >= total * 8 && luminance >= total * 12;
    (good, visible * 256 + luminance)
}

async fn seek_thumbnail(cfg: &Config, src: &Path, ms: u64) -> Result<Vec<u8>> {
    let at = format!("{}.{:03}", ms / 1000, ms % 1000);
    let filter = format!(
        "scale={THUMB_WIDTH}:{THUMB_HEIGHT}:force_original_aspect_ratio=decrease,pad={THUMB_WIDTH}:{THUMB_HEIGHT}:(ow-iw)/2:(oh-ih)/2,setsar=1"
    );
    let mut command = Command::new(&cfg.recorder.ffmpeg_path);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-nostdin",
            "-threads",
            "1",
            "-ss",
            &at,
        ])
        .args(LOCAL_MP4_INPUT_ARGS)
        .arg("-i")
        .arg(src)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-vf",
            &filter,
            "-frames:v",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "3",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
    bounded_media_stdout(
        command,
        MAX_THUMBNAIL_BYTES,
        std::time::Duration::from_secs(10),
    )
    .await
}

async fn representative_thumbnail(cfg: &Config, src: &Path, duration_ms: u64) -> Result<Vec<u8>> {
    ensure!(duration_ms > 0, "Clip duration unavailable.");
    let mut best: Option<(u64, Vec<u8>)> = None;
    for time in thumbnail_seek_times(duration_ms) {
        let Ok(bytes) = seek_thumbnail(cfg, src, time).await else {
            continue;
        };
        let scored = tokio::task::spawn_blocking(move || -> Result<_> {
            let image = decode_thumbnail_bytes(&bytes, true)?;
            ensure!(
                (image.width(), image.height()) == (THUMB_WIDTH, THUMB_HEIGHT),
                "Thumbnail dimensions invalid."
            );
            let (good, score) = thumbnail_quality(&image);
            Ok((good, score, bytes))
        })
        .await;
        let Ok(Ok((good, score, bytes))) = scored else {
            continue;
        };
        if good {
            return Ok(bytes);
        }
        if best.as_ref().is_none_or(|(previous, _)| score > *previous) {
            best = Some((score, bytes));
        }
    }
    best.map(|(_, image)| image)
        .context("Thumbnail could not be decoded.")
}

// Keep a read-only sharing handle alive throughout probe/decode. Nothing can open
// this staged file for write/delete (or replace it) during thumbnail extraction.
fn open_staged_thumbnail_source(paths: &Paths, id: &str) -> Result<(PathBuf, fs::File)> {
    use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, GetFinalPathNameByHandleW, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    };
    let expected = staged_file(paths, id)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&expected)?;
    let meta = file.metadata()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) } != 0
            && meta.is_file()
            && meta.file_attributes() & 0x400 == 0
            && info.nNumberOfLinks == 1,
        "Staged thumbnail source is redirected, hard-linked or unavailable."
    );
    let mut name = vec![0u16; 32768];
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle().cast(),
            name.as_mut_ptr(),
            name.len() as u32,
            0,
        )
    };
    ensure!(
        len > 0 && (len as usize) < name.len(),
        "Could not verify opened staged thumbnail source."
    );
    let actual = PathBuf::from(std::ffi::OsString::from_wide(&name[..len as usize]));
    ensure!(
        actual == expected,
        "Opened staged thumbnail source was redirected."
    );
    Ok((expected, file))
}

/// Generate in memory from the exact private staged file, with no persisted
/// staging image. Queue publishes its result only after provider verification.
pub async fn staged_thumbnail(paths: &Paths, cfg: &Config, id: &str) -> Result<Vec<u8>> {
    let _permit = THUMBNAIL_WORK.acquire().await?;
    let (path, read_lock) = open_staged_thumbnail_source(paths, id)?;
    let identity = upload_source(&path)?;
    let duration = exact_probe_duration(cfg, &path).await?;
    let image = representative_thumbnail(cfg, &path, duration).await?;
    ensure!(
        staged_file(paths, id)? == path && upload_source(&path)? == identity,
        "Staged clip changed during thumbnail generation."
    );
    // Explicitly hold the same read handle across both asynchronous sidecars.
    drop(read_lock);
    Ok(image)
}

fn local_cache_needs_render(path: &Path, source: &Path) -> Result<bool> {
    if cache_needs_render(path)? {
        return Ok(true);
    }
    Ok(normal_local_file(path)?.modified()? < normal_local_file(source)?.modified()?)
}

async fn prepare_local_thumb(
    paths: &Paths,
    cfg: &Config,
    id: &str,
    path: &Path,
    duration_ms: u64,
) -> Result<()> {
    let dir = local_thumbnail_dir(paths)?;
    let thumb = dir.join(format!("{id}.thumb.jpg"));
    if local_cache_needs_render(&thumb, path)? {
        let _permit = THUMBNAIL_WORK.acquire().await?;
        // A prior save/detail request may have finished while waiting.
        if local_cache_needs_render(&thumb, path)? {
            let identity = upload_source(path)?;
            let bytes = representative_thumbnail(cfg, path, duration_ms).await?;
            ensure!(
                upload_source(path)? == identity,
                "Clip changed during thumbnail generation."
            );
            write_preview_image(&thumb, &bytes, false)?;
        }
    }
    Ok(())
}

/// Best-effort thumbnail creation for a saved local clip, even without an open
/// dashboard. Cloud-only captures use staged_thumbnail instead.
pub async fn prepare_saved_thumbnail(paths: &Paths, cfg: &Config, id: &str) -> Result<()> {
    ensure!(id_ok(id), "Invalid clip ID.");
    let path = paths.clips(cfg).join(id);
    normal_local_file(&path)?;
    ensure!(
        !is_staged(paths, &path),
        "Staged clip requires in-memory thumbnail generation."
    );
    let meta = inspect(paths, cfg, id).await?;
    prepare_local_thumb(paths, cfg, id, &path, meta.duration_ms).await
}

/// A fresh local-only lookup for completed thumbnail work. The scheduler can
/// update the affected row without rescanning the entire catalog.
pub fn local_thumbnail(paths: &Paths, cfg: &Config, id: &str) -> Option<PathBuf> {
    if !id_ok(id) {
        return None;
    }
    let source = paths.clips(cfg).join(id);
    let source_meta = normal_local_file(&source).ok()?;
    if is_staged(paths, &source) {
        return None;
    }
    let clip = load_for_local(paths, &source, id).ok()?;
    if clip.duration_ms == 0 || clip.bytes != source_meta.len() {
        return None;
    }
    let path = existing_local_thumbnail_dir(paths)
        .ok()?
        .join(format!("{id}.thumb.jpg"));
    let image_meta = normal_local_file(&path).ok()?;
    // A thumbnail older than the current source cannot belong to a newer
    // replacement clip. Uploaded files also require the exact upload receipt.
    if image_meta.modified().ok()? < source_meta.modified().ok()?
        || path.canonicalize().ok()? != path
        || !cached_jpeg_valid(&path)
    {
        return None;
    }
    Some(path)
}

pub async fn prepare(paths: Paths, cfg: Config, id: String, sheet: bool) -> Result<()> {
    let path = local_file(&paths, &cfg, &id)?;
    let m = inspect(&paths, &cfg, &id).await?;
    // Do not persist derived video images for unverified cloud-only captures.
    if is_staged(&paths, &path) {
        return Ok(());
    }
    prepare_local_thumb(&paths, &cfg, &id, &path, m.duration_ms).await?;
    let strip = local_thumbnail_dir(&paths)?.join(format!("{id}.strip.jpg"));
    if sheet && local_cache_needs_render(&strip, &path)? {
        let _permit = THUMBNAIL_WORK.acquire().await?;
        if local_cache_needs_render(&strip, &path)? {
            render(&cfg, &path, &strip, true, m.duration_ms).await?;
        }
    }
    Ok(())
}

async fn render(cfg: &Config, src: &Path, dst: &Path, strip: bool, duration_ms: u64) -> Result<()> {
    let dir = dst.parent().context("missing preview directory")?;
    fs::create_dir_all(dir)?;
    let dir = normal_cache_directory(dir)?;
    if !strip {
        let bytes = representative_thumbnail(cfg, src, duration_ms).await?;
        return write_preview_image(dst, &bytes, false);
    }
    // Preserve the existing contact-sheet fps/tile behavior for all media; seeking
    // five independent frames cannot guarantee identical output on VFR imports.
    let identity = upload_source(src)?;
    let tmp = tempfile::Builder::new().suffix(".jpg").tempfile_in(&dir)?;
    let rate = 5.0 / (duration_ms as f64 / 1000.).max(0.1);
    let aspect="scale=256:144:force_original_aspect_ratio=decrease,pad=256:144:(ow-iw)/2:(oh-ih)/2,setsar=1";
    let filter = format!("fps={rate:.7},{aspect},tile=5x1:nb_frames=5");
    let mut c = Command::new(&cfg.recorder.ffmpeg_path);
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args(LOCAL_MP4_INPUT_ARGS)
        .arg("-i")
        .arg(src)
        .args([
            "-an",
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-vf",
            &filter,
            "-frames:v",
            "1",
            "-q:v",
            "4",
        ])
        .arg(tmp.path())
        .kill_on_drop(true)
        .creation_flags(0x0800_0000);
    let out = tokio::time::timeout(std::time::Duration::from_secs(30), c.output())
        .await
        .context("Thumbnail timed out")??;
    if !out.status.success() || !cached_jpeg_valid(tmp.path()) {
        bail!("Thumbnail could not be decoded.")
    }
    ensure!(
        upload_source(src)? == identity,
        "Clip changed during contact sheet generation."
    );
    match normal_local_file(dst) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => bail!("Preview cache is not a normal local file."),
    }
    ensure!(
        normal_cache_directory(dst.parent().context("missing preview directory")?)? == dir,
        "Preview storage changed."
    );
    tmp.persist(dst).map_err(|e| e.error)?;
    Ok(())
}
pub fn rename(paths: &Paths, cfg: &Config, id: &str, title: &str) -> Result<()> {
    let local = local_file(paths, cfg, id).ok();
    if local.is_none() && !load_strict(paths, id)?.uploaded {
        bail!("Clip not found.")
    }
    let t: String = title
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    if t.is_empty() {
        bail!("Enter a clip title.")
    }
    if let Some(path) = local {
        update_for_local(paths, id, &path, |m| m.title = Some(t))
    } else {
        update(paths, id, |m| m.title = Some(t))
    }
}
fn remove_local_thumbnail_cache(paths: &Paths, id: &str) {
    if !id_ok(id) {
        return;
    }
    let Ok(dir) = existing_local_thumbnail_dir(paths) else {
        return;
    };
    for kind in ["thumb", "strip"] {
        let path = dir.join(format!("{id}.{kind}.jpg"));
        // Only a confined, regular file can be a derived local cache entry.
        if normal_local_file(&path).is_ok()
            && path.canonicalize().is_ok_and(|actual| actual == path)
        {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn recycle(paths: &Paths, cfg: &Config, id: &str) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_WANTNUKEWARNING, FO_DELETE, SHFILEOPSTRUCTW,
    };
    let local = local_file(paths, cfg, id)?;
    load_for_local(paths, &local, id)?;
    let encoded = local
        .as_os_str()
        .encode_wide()
        .chain([0, 0])
        .collect::<Vec<_>>();
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = encoded.as_ptr();
    // If Windows cannot recycle the file, do not suppress its permanent-delete warning.
    // Never use NOCONFIRMATION, NOERRORUI or SILENT here.
    op.fFlags = (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING) as u16;
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted != 0 {
        return Err(anyhow!("Windows did not complete the file removal."));
    }
    // Remove only the local derived images after actual media removal. The
    // grant-keyed cloud image, remote video and any newly reused basename stay.
    if fs::symlink_metadata(&local).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        remove_local_thumbnail_cache(paths, id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn remote_fixture(id: &str) -> ClipMeta {
        ClipMeta {
            uploaded: true,
            drive_file: Some(id.to_owned()),
            link: Some(format!(
                "https://drive.google.com/file/d/{id}/view?usp=sharing"
            )),
            ..ClipMeta::default()
        }
    }

    fn raster_fixture() -> Result<Vec<u8>> {
        let image = image::RgbImage::from_pixel(64, 32, image::Rgb([240, 32, 24]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image).write_to(&mut bytes, image::ImageFormat::Png)?;
        Ok(bytes.into_inner())
    }

    #[test]
    fn cloud_image_keys_require_matching_remote_link_and_grant() -> Result<()> {
        let grant = uuid::Uuid::new_v4();
        let other_grant = uuid::Uuid::new_v4();
        let clip = remote_fixture("fixture-remote-1");
        let key = cloud_thumbnail_key(&clip, grant)?;
        assert_eq!(key.len(), 68);
        assert!(key.ends_with(".jpg"));
        assert!(!key.contains("fixture"));
        assert_ne!(key, cloud_thumbnail_key(&clip, other_grant)?);
        assert_ne!(
            key,
            cloud_thumbnail_key(&remote_fixture("fixture-remote-2"), grant)?
        );
        assert!(cloud_thumbnail_key(&clip, uuid::Uuid::nil()).is_err());
        let mut invalid = clip.clone();
        invalid.uploaded = false;
        assert!(cloud_thumbnail_key(&invalid, grant).is_err());
        let mut invalid = clip.clone();
        invalid.drive_file = Some("../unsafe".into());
        assert!(cloud_thumbnail_key(&invalid, grant).is_err());
        for link in [
            "https://drive.google.com/file/d/other/view",
            "http://drive.google.com/file/d/fixture-remote-1/view",
            "https://drive.google.com.evil.example/file/d/fixture-remote-1/view",
            "https://evil@drive.google.com/file/d/fixture-remote-1/view",
            "https://drive.google.com/file/d/fixture-remote-1/view?id=other",
            "https://drive.google.com/open?id=fixture-remote-1&id=fixture-remote-1",
            "https://drive.google.com/folders/fixture-remote-1",
        ] {
            let mut invalid = clip.clone();
            invalid.link = Some(link.into());
            assert!(cloud_thumbnail_key(&invalid, grant).is_err(), "{link}");
        }
        let mut same = clip.clone();
        same.link = Some("https://drive.google.com/open?id=fixture-remote-1".into());
        assert_eq!(cloud_thumbnail_key(&same, grant)?, key);
        Ok(())
    }

    #[test]
    fn canonical_thumbnail_rejects_non_raster_oversized_and_strips_original_bytes() -> Result<()> {
        assert!(canonical_thumbnail_jpeg(b"GIF89a").is_err());
        assert!(canonical_thumbnail_jpeg(b"<!doctype html>").is_err());
        assert!(canonical_thumbnail_jpeg(&vec![0; MAX_THUMBNAIL_BYTES + 1]).is_err());
        let mut png = raster_fixture()?;
        let marker = b"private-test-transient-metadata";
        png.extend_from_slice(marker);
        let canonical = canonical_thumbnail_jpeg(&png)?;
        assert!(!canonical.windows(marker.len()).any(|x| x == marker));
        let decoded = decode_thumbnail_bytes(&canonical, true)?;
        assert_eq!(
            (decoded.width(), decoded.height()),
            (THUMB_WIDTH, THUMB_HEIGHT)
        );
        let center = decoded
            .to_rgb8()
            .get_pixel(THUMB_WIDTH / 2, THUMB_HEIGHT / 2)
            .0;
        assert!(center[0] > 170 && center[1] < 100);
        Ok(())
    }

    #[test]
    fn thumbnail_seek_is_bounded_and_dark_transition_is_not_preferred() {
        assert_eq!(thumbnail_seek_times(4000), vec![1680, 2880, 720]);
        assert_eq!(thumbnail_seek_times(30), vec![0]);
        for duration in [1, 150, 1000, 300_000, u64::MAX] {
            let times = thumbnail_seek_times(duration);
            assert!((1..=3).contains(&times.len()));
            assert!(times.iter().all(|t| *t < duration));
        }
        let black = image::DynamicImage::ImageRgb8(image::RgbImage::new(32, 32));
        let red = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            32,
            32,
            image::Rgb([240, 24, 24]),
        ));
        let dark = thumbnail_quality(&black);
        let bright = thumbnail_quality(&red);
        assert!(!dark.0);
        assert!(bright.0);
        assert!(bright.1 > dark.1);
    }

    #[test]
    fn old_basename_cache_is_hidden_and_requires_regeneration() -> Result<()> {
        let t = tempfile::tempdir()?;
        let paths = Paths {
            config: t.path().join("config.toml"),
            local: t.path().to_path_buf(),
        };
        let mut cfg = Config::default();
        cfg.clips_dir = Some(t.path().join("clips"));
        let clips = paths.clips(&cfg);
        fs::create_dir(&clips)?;
        let id = "replacement.mp4";
        let source = clips.join(id);
        fs::write(&source, b"synthetic replacement")?;
        update(&paths, id, |m| {
            m.bytes = fs::metadata(&source).unwrap().len();
            m.duration_ms = 1000;
        })?;
        let dir = local_thumbnail_dir(&paths)?;
        let thumb = dir.join(format!("{id}.thumb.jpg"));
        fs::write(&thumb, canonical_thumbnail_jpeg(&raster_fixture()?)?)?;
        let old = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&thumb)?
            .set_times(fs::FileTimes::new().set_modified(old))?;
        assert!(local_cache_needs_render(&thumb, &source)?);
        assert!(index(&paths, &cfg)[0].thumbnail.is_none());
        assert!(local_thumbnail(&paths, &cfg, id).is_none());
        fs::OpenOptions::new()
            .write(true)
            .open(&source)?
            .set_times(fs::FileTimes::new().set_modified(old))?;
        assert!(!local_cache_needs_render(&thumb, &source)?);
        assert!(index(&paths, &cfg)[0].thumbnail.is_some());
        assert_eq!(local_thumbnail(&paths, &cfg, id), Some(thumb));
        Ok(())
    }

    #[test]
    fn derived_cache_cleanup_is_confined_and_cloud_rows_never_inherit_basename() -> Result<()> {
        let t = tempfile::tempdir()?;
        let paths = Paths {
            config: t.path().join("config.toml"),
            local: t.path().to_path_buf(),
        };
        let dir = local_thumbnail_dir(&paths)?;
        let id = "fixture.mp4";
        let thumb = dir.join(format!("{id}.thumb.jpg"));
        let sheet = dir.join(format!("{id}.strip.jpg"));
        let unrelated = dir.join("other.mp4.thumb.jpg");
        fs::write(&thumb, canonical_thumbnail_jpeg(&raster_fixture()?)?)?;
        fs::create_dir(&sheet)?;
        fs::write(&unrelated, b"unrelated")?;
        update(&paths, id, |m| *m = remote_fixture("fixture-remote"))?;
        let mut cfg = Config::default();
        cfg.clips_dir = Some(t.path().join("empty"));
        fs::create_dir(cfg.clips_dir.as_ref().unwrap())?;
        let rows = index(&paths, &cfg);
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].local);
        assert!(rows[0].thumbnail.is_none() && rows[0].contact_sheet.is_none());
        remove_local_thumbnail_cache(&paths, id);
        assert!(!thumb.exists());
        assert!(sheet.is_dir());
        assert!(unrelated.is_file());

        let outside = t.path().join("outside");
        fs::create_dir(&outside)?;
        let redirected = dir.join("redirect.mp4.thumb.jpg");
        let sentinel = outside.join("sentinel.jpg");
        fs::write(&sentinel, b"keep")?;
        // Creating a symlink can require Windows developer mode or privilege.
        if std::os::windows::fs::symlink_file(&sentinel, &redirected).is_ok() {
            assert!(write_preview_image(&redirected, b"replace", false).is_err());
            remove_local_thumbnail_cache(&paths, "redirect.mp4");
            assert_eq!(fs::read(&sentinel)?, b"keep");
        }
        let direct = dir.join("directory.jpg");
        fs::create_dir(&direct)?;
        assert!(write_preview_image(&direct, b"replace", false).is_err());
        assert!(direct.is_dir());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires native private AppData ACL in a unique fixture directory"]
    async fn private_cloud_image_cache_is_session_isolated_and_raster_only() -> Result<()> {
        let root = crate::ui_ipc::known_local_appdata()?;
        let fixture = crate::ui_ipc::ensure_private_app_dir(
            &root,
            &format!("RustyClip-preview-test-{}", uuid::Uuid::new_v4().simple()),
        )?;
        let paths = Paths {
            config: fixture.join("config.toml"),
            local: fixture.clone(),
        };
        let clip = remote_fixture("fixture-drive-1");
        let grant = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        assert!(cloud_thumbnail(&paths, &clip, grant).is_none());
        assert!(!fixture.join(CLOUD_THUMBNAILS).exists());
        assert!(
            store_cloud_thumbnail(&paths, &clip, grant, b"not an image".to_vec())
                .await
                .is_err()
        );
        assert!(!fixture.join(CLOUD_THUMBNAILS).exists());
        let path = store_cloud_thumbnail(&paths, &clip, grant, raster_fixture()?).await?;
        assert_eq!(cloud_thumbnail(&paths, &clip, grant), Some(path.clone()));
        assert!(cloud_thumbnail(&paths, &clip, other).is_none());
        assert!(cloud_thumbnail(&paths, &remote_fixture("fixture-drive-2"), grant).is_none());
        assert!(
            store_cloud_thumbnail(&paths, &clip, grant, b"invalid".to_vec())
                .await
                .is_err()
        );
        assert!(cloud_thumbnail(&paths, &clip, grant).is_some());
        // Prune only generated image-cache names, never a clip or arbitrary file.
        let old = store_cloud_thumbnail(
            &paths,
            &remote_fixture("fixture-drive-3"),
            grant,
            raster_fixture()?,
        )
        .await?;
        let cache_dir = path.parent().unwrap();
        let sentinel = cache_dir.join("fixture-keep.mp4");
        fs::write(&sentinel, b"synthetic sentinel, not a thumbnail")?;
        prune_cloud_thumbnail_cache_limits(cache_dir, &path, 1, MAX_CLOUD_CACHE_BYTES);
        assert!(path.is_file());
        assert!(!old.exists());
        assert_eq!(fs::read(&sentinel)?, b"synthetic sentinel, not a thumbnail");
        fs::remove_file(sentinel)?;
        // Remove only the precise test-owned file and the two empty directories.
        fs::remove_file(path)?;
        fs::remove_dir(fixture.join(CLOUD_THUMBNAILS))?;

        let stage = staging_dir(&paths)?;
        let staged = stage.join("lock-fixture.mp4");
        fs::write(&staged, b"synthetic lock fixture")?;
        let (actual, lock) = open_staged_thumbnail_source(&paths, "lock-fixture.mp4")?;
        assert_eq!(actual, staged);
        assert!(fs::File::open(&staged).is_ok());
        assert!(fs::OpenOptions::new().write(true).open(&staged).is_err());
        assert!(fs::remove_file(&staged).is_err());
        drop(lock);
        let alias = stage.join("lock-alias.mp4");
        fs::hard_link(&staged, &alias)?;
        assert!(open_staged_thumbnail_source(&paths, "lock-fixture.mp4").is_err());
        fs::remove_file(alias)?;
        fs::remove_file(staged)?;
        fs::remove_dir(stage)?;
        fs::remove_dir(fixture)?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg/ffprobe; generated color frames only, no capture or audio devices"]
    async fn representative_thumbnail_skips_black_frame_and_persists_only_jpeg() -> Result<()> {
        let tools = std::env::var_os("RUSTYCLIP_TEST_FFTOOLS")
            .map(PathBuf::from)
            .context("set RUSTYCLIP_TEST_FFTOOLS to a trusted FFmpeg tool folder")?;
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_path_buf(),
        };
        let mut cfg = Config::default();
        cfg.recorder.ffmpeg_path = tools.join("ffmpeg.exe");
        cfg.recorder.ffprobe_path = tools.join("ffprobe.exe");
        cfg.clips_dir = Some(temp.path().join("clips"));
        let clips = paths.clips(&cfg);
        fs::create_dir(&clips)?;
        let src = clips.join("synthetic.mp4");
        let out = Command::new(&cfg.recorder.ffmpeg_path)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:r=10:d=2",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:r=10:d=2",
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1:a=0[v]",
                "-map",
                "[v]",
                "-c:v",
                "libx264",
                "-threads",
                "1",
            ])
            .arg(&src)
            .kill_on_drop(true)
            .creation_flags(0x0800_0000)
            .output()
            .await?;
        ensure!(
            out.status.success(),
            "Color fixture failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let before = fs::read(&src)?;
        let first = decode_thumbnail_bytes(&seek_thumbnail(&cfg, &src, 1680).await?, true)?;
        assert!(!thumbnail_quality(&first).0);
        prepare_saved_thumbnail(&paths, &cfg, "synthetic.mp4").await?;
        let rows = index(&paths, &cfg);
        let thumbnail = rows[0]
            .thumbnail
            .as_ref()
            .context("missing saved preview")?;
        assert_eq!(
            local_thumbnail(&paths, &cfg, "synthetic.mp4").as_ref(),
            Some(thumbnail)
        );
        let selected = read_cached_jpeg(thumbnail)?;
        let center = selected
            .to_rgb8()
            .get_pixel(THUMB_WIDTH / 2, THUMB_HEIGHT / 2)
            .0;
        assert!(
            center[0] > 170 && center[1] < 80,
            "selected unexpectedly dark preview"
        );
        assert_eq!(fs::read(&src)?, before);
        assert_eq!(fs::read_dir(local_thumbnail_dir(&paths)?)?.count(), 1);
        Ok(())
    }
    #[test]
    fn invalid_jpeg_cache_can_be_regenerated_without_following_directories() -> Result<()> {
        let t = tempfile::tempdir()?;
        let p = t.path().join("preview.jpg");
        assert!(cache_needs_render(&p)?);
        fs::write(&p, b"corrupt image")?;
        assert!(cache_needs_render(&p)?);
        image::RgbImage::new(16, 16).save(&p)?;
        assert!(!cache_needs_render(&p)?);
        let dir = t.path().join("directory.jpg");
        fs::create_dir(dir.clone())?;
        assert!(cache_needs_render(&dir).is_err());
        Ok(())
    }
    #[test]
    fn damaged_sidecar_is_not_overwritten() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_path_buf(),
        };
        let sidecar = meta_path(&paths, "fixture.mp4")?;
        fs::create_dir(sidecar.parent().unwrap())?;
        let broken = b"{damaged metadata";
        fs::write(&sidecar, broken)?;
        assert!(update(&paths, "fixture.mp4", |m| m.title = Some("new".into())).is_err());
        assert_eq!(fs::read(&sidecar)?, broken);
        Ok(())
    }
    #[test]
    fn local_reused_basename_never_inherits_upload_receipt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_path_buf(),
        };
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        fs::create_dir(&a)?;
        fs::create_dir(&b)?;
        let id = "same.mp4";
        let source = a.join(id);
        let other = b.join(id);
        fs::write(&source, b"original recording")?;
        fs::write(&other, b"different recording")?;
        mark_uploaded(&paths, id, &source, |m| {
            m.uploaded = true;
            m.drive_file = Some("original-id".into());
            m.link = Some("https://drive.google.com/file/d/original-id/view".into());
        })?;
        let sidecar = meta_path(&paths, id)?;
        let old = fs::read(&sidecar)?;
        let mut cfg = Config::default();
        cfg.clips_dir = Some(a.clone());
        assert_eq!(index(&paths, &cfg)[0].status, ClipStatus::Uploaded);
        cfg.clips_dir = Some(b.clone());
        let rows = index(&paths, &cfg);
        assert_eq!(rows[0].status, ClipStatus::Local);
        assert!(rows[0].drive_link.is_none());
        assert!(load_for_action(&paths, &cfg, id).is_err());
        assert!(rename(&paths, &cfg, id, "other title").is_err());
        assert!(mark_uploaded(&paths, id, &other, |_| {}).is_err());
        assert_eq!(fs::read(&sidecar)?, old);
        // A replaced file in its original directory must not inherit the receipt either.
        fs::write(&source, b"replacement content, different size")?;
        cfg.clips_dir = Some(a);
        assert_eq!(index(&paths, &cfg)[0].status, ClipStatus::Local);
        assert_eq!(fs::read(&sidecar)?, old);
        // Historical cloud-only record is still accessible when no conflicting local file exists.
        cfg.clips_dir = Some(temp.path().join("empty"));
        fs::create_dir(cfg.clips_dir.as_ref().unwrap())?;
        let rows = index(&paths, &cfg);
        assert_eq!(rows[0].status, ClipStatus::Uploaded);
        assert!(!rows[0].local);
        assert_eq!(
            rows[0].drive_link.as_deref(),
            Some("https://drive.google.com/file/d/original-id/view")
        );
        Ok(())
    }
    #[test]
    fn legacy_unbound_receipt_does_not_authorize_local_copy() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_path_buf(),
        };
        let id = "legacy.mp4";
        let source = temp.path().join(id);
        fs::write(&source, b"local clip")?;
        update(&paths, id, |m| {
            m.uploaded = true;
            m.drive_file = Some("legacy-id".into());
        })?;
        let mut cfg = Config::default();
        cfg.clips_dir = Some(temp.path().to_path_buf());
        let rows = index(&paths, &cfg);
        assert_eq!(rows[0].status, ClipStatus::Local);
        assert!(rows[0].metadata_unverified);
        assert!(load_for_action(&paths, &cfg, id).is_err());
        let empty = temp.path().join("empty");
        fs::create_dir(&empty)?;
        cfg.clips_dir = Some(empty);
        let historical = index(&paths, &cfg);
        assert_eq!(historical.len(), 1);
        assert_eq!(historical[0].status, ClipStatus::Uploaded);
        assert!(!historical[0].local);
        assert!(!historical[0].metadata_unverified);
        assert_eq!(
            load_for_action(&paths, &cfg, id)?.drive_file.as_deref(),
            Some("legacy-id")
        );
        Ok(())
    }
    #[test]
    fn clip_ids_reject_windows_device_aliases_and_invalid_characters() {
        for id in [
            "CON.mp4",
            "nUl.foo.mp4",
            "COM1.mp4",
            "LPT².mp4",
            "aux .mp4",
            "a?.mp4",
            "a|b.mp4",
            "a\n.mp4",
            "../a.mp4",
            "C:a.mp4",
        ] {
            assert!(!id_ok(id), "invalid name accepted: {id:?}");
        }
        for id in ["COM10.mp4", "console.mp4", "Replay 1.MP4", "game clip.mp4"] {
            assert!(id_ok(id), "valid name rejected: {id:?}");
        }
    }
    #[test]
    fn normal_local_file_rejects_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("folder.mp4");
        fs::create_dir(&directory)?;
        assert!(normal_local_file(&directory).is_err());
        let file = temp.path().join("file.mp4");
        fs::write(&file, b"fixture")?;
        assert!(normal_local_file(&file).is_ok());
        Ok(())
    }
    #[test]
    fn oversized_catalog_sidecar_is_ignored() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("sidecar.json");
        fs::write(&path, br#"{"title":"valid"}"#)?;
        assert_eq!(
            read_metadata(&path).unwrap().title.as_deref(),
            Some("valid")
        );
        fs::File::create(&path)?.set_len(MAX_METADATA_BYTES + 1)?;
        assert!(read_metadata(&path).is_none());
        Ok(())
    }
    #[test]
    fn probe_reports_actual_audio_vs_missing_and_sanitizes_tags() -> Result<()> {
        let probe: Probe = serde_json::from_str(
            r#"{"streams":[{"codec_type":"video","codec_name":"h264"},{"codec_type":"audio","codec_name":"aac","channels":2,"sample_rate":"48000","tags":{"handler_name":"Mixed (System + Mic)"}},{"codec_type":"audio","codec_name":"aac","channels":2,"sample_rate":"48000","tags":{"handler_name":"System audio"}},{"codec_type":"audio","codec_name":"weird/url","channels":999,"sample_rate":"-1","tags":{"handler_name":"private/path"}}]}"#,
        )?;
        let tracks = audio_tracks(&probe.streams);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].name, "Mixed (System + Mic)");
        assert_eq!(tracks[1].sample_rate, 48000);
        assert_eq!(tracks[2].name, "Track 3");
        assert_eq!(tracks[2].channels, 0);
        assert!(tracks[2].codec.is_empty());
        let video_only: Probe = serde_json::from_str(r#"{"streams":[{"codec_type":"video"}]}"#)?;
        assert!(audio_tracks(&video_only.streams).is_empty());
        let legacy: ClipMeta = serde_json::from_str(r#"{"game":"Roblox"}"#)?;
        assert!(legacy.audio_tracks.is_none());
        Ok(())
    }
    #[test]
    fn concurrent_catalog_updates_preserve_both_fields() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_path_buf(),
        };
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                update(&paths, "replay.mp4", |m| {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    m.title = Some("renamed".into());
                })
            });
            let b = scope.spawn(|| {
                barrier.wait();
                update(&paths, "replay.mp4", |m| {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    m.uploaded = true;
                    m.drive_file = Some("test_file".into());
                })
            });
            a.join().map_err(|_| anyhow!("rename thread panicked"))??;
            b.join().map_err(|_| anyhow!("upload thread panicked"))??;
            Ok::<(), anyhow::Error>(())
        })?;
        let m = load(&paths, "replay.mp4");
        assert_eq!(m.title.as_deref(), Some("renamed"));
        assert_eq!(m.drive_file.as_deref(), Some("test_file"));
        assert!(m.uploaded);
        Ok(())
    }
}

#[cfg(test)]
mod local_media_security_tests {
    use super::*;

    #[test]
    fn malicious_media_never_uses_automatic_demux_or_external_protocols() {
        assert_eq!(
            LOCAL_MP4_INPUT_ARGS,
            &[
                "-f",
                "mov",
                "-protocol_whitelist",
                "file",
                "-enable_drefs",
                "0"
            ]
        );
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg and FFprobe in RUSTYCLIP_TEST_FFTOOLS"]
    async fn renamed_playlist_is_rejected_by_real_probe_and_thumbnail() -> Result<()> {
        let tools = std::env::var_os("RUSTYCLIP_TEST_FFTOOLS")
            .map(PathBuf::from)
            .context("set RUSTYCLIP_TEST_FFTOOLS to a trusted FFmpeg tool folder")?;
        let temp = tempfile::tempdir()?;
        let genuine = temp.path().join("synthetic.mp4");
        let fake = temp.path().join("playlist.mp4");
        let mut cfg = Config::default();
        cfg.recorder.ffmpeg_path = tools.join("ffmpeg.exe");
        cfg.recorder.ffprobe_path = tools.join("ffprobe.exe");
        let output = Command::new(&cfg.recorder.ffmpeg_path)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:r=10:d=1",
                "-c:v",
                "libx264",
            ])
            .arg(&genuine)
            .kill_on_drop(true)
            .creation_flags(0x0800_0000)
            .output()
            .await?;
        anyhow::ensure!(output.status.success(), "synthetic MP4 generation failed");
        fs::write(
            &fake,
            b"ffconcat version 1.0\nfile 'synthetic.mp4'\nduration 1\n",
        )?;
        let args = [
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "json",
        ];
        assert!(cmd(&cfg.recorder.ffprobe_path, &args, &genuine)
            .await
            .is_ok());
        assert!(cmd(&cfg.recorder.ffprobe_path, &args, &fake).await.is_err());
        let good_jpg = temp.path().join("good.jpg");
        let bad_jpg = temp.path().join("bad.jpg");
        render(&cfg, &genuine, &good_jpg, false, 1000).await?;
        assert!(good_jpg.is_file());
        assert!(render(&cfg, &fake, &bad_jpg, false, 1000).await.is_err());
        assert!(!bad_jpg.exists());
        Ok(())
    }
}
