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
    pub hidden: bool,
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
fn read_metadata(path: &Path) -> Option<ClipMeta> {
    // Catalog files are app-created sidecars, not trusted input. Bound both the
    // allocation and reads (the file can change after the initial stat).
    if normal_local_file(path).ok()?.len() > MAX_METADATA_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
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
pub fn update(paths: &Paths, id: &str, set: impl FnOnce(&mut ClipMeta)) -> Result<()> {
    let _guard = META_WRITE
        .lock()
        .map_err(|_| anyhow!("Clip metadata lock poisoned"))?;
    let path = meta_path(paths, id)?;
    let mut m = load(paths, id);
    set(&mut m);
    atomic_write(&path, &serde_json::to_vec(&m)?)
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
        let m = load(paths, &id);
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
            drive_link: m.link,
            status: if m.uploaded {
                ClipStatus::Uploaded
            } else {
                ClipStatus::Local
            },
            ..ClipRow::default()
        };
        let p = cache(paths, &id, "thumb");
        if !staged && p.is_file() {
            row.thumbnail = Some(p);
        }
        let p = cache(paths, &id, "strip");
        if !staged && p.is_file() {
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
    let mut m = load(&paths, &id);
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
        update(&paths, &id, |m| {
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
        m = load(&paths, &id);
    }
    Ok(m)
}
pub async fn prepare(paths: Paths, cfg: Config, id: String, sheet: bool) -> Result<()> {
    let path = local_file(&paths, &cfg, &id)?;
    let m = inspect(&paths, &cfg, &id).await?;
    // Do not persist derived video images for cloud-only captures.
    if is_staged(&paths, &path) {
        return Ok(());
    }
    let thumb = cache(&paths, &id, "thumb");
    if !thumb.is_file() {
        render(&cfg, &path, &thumb, false, m.duration_ms).await?;
    }
    let strip = cache(&paths, &id, "strip");
    if sheet && !strip.is_file() {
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
    if !out.status.success() || tmp.path().metadata()?.len() == 0 {
        bail!("Thumbnail could not be decoded.")
    }
    tmp.persist(dst).map_err(|e| e.error)?;
    Ok(())
}
pub fn rename(paths: &Paths, cfg: &Config, id: &str, title: &str) -> Result<()> {
    if local_file(paths, cfg, id).is_err() && !load(paths, id).uploaded {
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
    update(paths, id, |m| m.title = Some(t))
}
pub fn recycle(paths: &Paths, cfg: &Config, id: &str) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
        SHFILEOPSTRUCTW,
    };
    let local = local_file(paths, cfg, id)?;
    let encoded = local
        .as_os_str()
        .encode_wide()
        .chain([0, 0])
        .collect::<Vec<_>>();
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = encoded.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16;
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted != 0 {
        return Err(anyhow!(
            "Windows did not move this clip to the Recycle Bin."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
