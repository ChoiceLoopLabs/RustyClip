use crate::{
    config::{atomic_write, Config, Paths},
    ui_model::{ClipAudioTrack, ClipRow, ClipStatus},
};
use anyhow::{anyhow, bail, Context, Result};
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
fn cache(paths: &Paths, id: &str, which: &str) -> PathBuf {
    paths
        .local
        .join("thumbnails")
        .join(format!("{id}.{which}.jpg"))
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
                    names
                        .entry(id)
                        .or_insert((true, stamp(&m), m.len(), staged));
                }
            }
        }
    }
    if let Ok(files) = fs::read_dir(paths.local.join("catalog")) {
        for e in files.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some(id) = n.strip_suffix(".json") {
                if id_ok(id) {
                    names.entry(id.to_owned()).or_insert((false, 0, 0, false));
                }
            }
        }
    }
    let mut rows = Vec::new();
    for (id, (local, time, size, staged)) in names {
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
        let p = cache(paths, &id, "thumb");
        if !conflict && !staged && p.is_file() {
            row.thumbnail = Some(p);
        }
        let p = cache(paths, &id, "strip");
        if !conflict && !staged && p.is_file() {
            row.contact_sheet = Some(p);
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
fn cached_jpeg_valid(path: &Path) -> bool {
    const MAX_BYTES: u64 = 5 * 1024 * 1024;
    let Ok(meta) = normal_local_file(path) else {
        return false;
    };
    if meta.len() == 0 || meta.len() > MAX_BYTES {
        return false;
    }
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_BYTES {
        return false;
    }
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().is_ok()
}
fn cache_needs_render(path: &Path) -> Result<bool> {
    match normal_local_file(path) {
        Ok(_) => Ok(!cached_jpeg_valid(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) => bail!("Preview cache is not a normal local file."),
    }
}
pub async fn prepare(paths: Paths, cfg: Config, id: String, sheet: bool) -> Result<()> {
    let path = local_file(&paths, &cfg, &id)?;
    let m = inspect(&paths, &cfg, &id).await?;
    // Do not persist derived video images for cloud-only captures.
    if is_staged(&paths, &path) {
        return Ok(());
    }
    let thumb = cache(&paths, &id, "thumb");
    if cache_needs_render(&thumb)? {
        render(&cfg, &path, &thumb, false, m.duration_ms).await?;
    }
    let strip = cache(&paths, &id, "strip");
    if sheet && cache_needs_render(&strip)? {
        render(&cfg, &path, &strip, true, m.duration_ms).await?;
    }
    Ok(())
}
async fn render(cfg: &Config, src: &Path, dst: &Path, strip: bool, duration_ms: u64) -> Result<()> {
    let dir = dst.parent().context("missing preview directory")?;
    fs::create_dir_all(dir)?;
    let tmp = tempfile::Builder::new().suffix(".jpg").tempfile_in(dir)?;
    let at = format!("{:.03}", ((duration_ms as f64 / 1000.) * 0.42).min(12.0));
    let rate = 5.0 / (duration_ms as f64 / 1000.).max(0.1);
    let aspect="scale=256:144:force_original_aspect_ratio=decrease,pad=256:144:(ow-iw)/2:(oh-ih)/2,setsar=1";
    let filter = if strip {
        format!("fps={rate:.7},{aspect},tile=5x1:nb_frames=5")
    } else {
        format!("scale=416:234:force_original_aspect_ratio=decrease,pad=416:234:(ow-iw)/2:(oh-ih)/2,setsar=1")
    };
    let mut c = Command::new(&cfg.recorder.ffmpeg_path);
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    if !strip {
        c.args(["-ss", &at]);
    }
    c.args(LOCAL_MP4_INPUT_ARGS)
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
