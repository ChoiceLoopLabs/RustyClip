use crate::{
    catalog,
    config::{Config, Paths},
};
use anyhow::{bail, Context, Result};
use std::time::Duration;
use std::{
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tokio::process::Command;

fn validate_trim(start: u64, end: u64, duration: u64) -> Result<()> {
    if duration == 0 || end > duration || end.saturating_sub(start) < 500 {
        bail!("Choose at least half a second within the clip.");
    }
    // A replay clip can last at most five minutes. Limit work for imported media.
    if end - start > 300_000 {
        bail!("Trimmed clips must be no more than five minutes.");
    }
    Ok(())
}

pub async fn trim(paths: Paths, cfg: Config, id: String, start: u64, end: u64) -> Result<()> {
    let source = catalog::local_file(&paths, &cfg, &id)?;
    let old = catalog::inspect(&paths, &cfg, &id).await?;
    validate_trim(start, end, old.duration_ms)?;
    let directory = paths.clips(&cfg);
    let name = format!("Trim-{}.mp4", uuid::Uuid::new_v4());
    let destination = directory.join(&name);
    // Write only to an owned temporary file, with an explicit MP4 container.
    // Publishing the completed file is atomic and never replaces an existing recording.
    let temporary = tempfile::Builder::new()
        .prefix("trim-")
        .suffix(".tmp")
        .tempfile_in(&directory)?;
    let seek = format!("{:.3}", start as f64 / 1000.);
    let length = format!("{:.3}", (end - start) as f64 / 1000.);
    let mut ffmpeg = Command::new(&cfg.recorder.ffmpeg_path);
    ffmpeg.kill_on_drop(true).creation_flags(0x0800_0000);
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "mov",
            "-protocol_whitelist",
            "file",
            "-enable_drefs",
            "0",
            "-ss",
            &seek,
            "-i",
        ])
        .arg(&source)
        .args([
            "-t",
            &length,
            "-map",
            "0:v:0",
            "-map",
            "0:a?",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
        ]);
    // Strip arbitrary imported tags, but retain the recognized recording track
    // labels so a trim does not turn a System audio/Microphone pair into two
    // indistinguishable generic tracks.
    if let Some(tracks) = &old.audio_tracks {
        for (index, track) in tracks.iter().enumerate() {
            if matches!(
                track.name.as_str(),
                "System audio" | "Microphone" | "Mixed (System + Mic)"
            ) {
                ffmpeg.args([
                    format!("-metadata:s:a:{index}"),
                    format!("handler_name={}", track.name),
                ]);
            }
        }
    }
    ffmpeg
        .args(["-movflags", "+faststart", "-f", "mp4"])
        .arg(temporary.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let status = tokio::time::timeout(Duration::from_secs(900), ffmpeg.status())
        .await
        .context("Trimming timed out.")?
        .context("Could not start the media encoder.")?;
    if !status.success() || temporary.as_file().metadata()?.len() == 0 {
        bail!("The media encoder could not create the trimmed clip.");
    }
    // Validate the completed MP4 before exposing it as a new recording.
    let mut ffprobe = Command::new(&cfg.recorder.ffprobe_path);
    ffprobe.kill_on_drop(true).creation_flags(0x0800_0000);
    ffprobe
        .args([
            "-v",
            "error",
            "-f",
            "mov",
            "-protocol_whitelist",
            "file",
            "-enable_drefs",
            "0",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name:format=duration",
            "-of",
            "json",
        ])
        .arg(temporary.path())
        .stderr(std::process::Stdio::null());
    let probe = tokio::time::timeout(Duration::from_secs(30), ffprobe.output())
        .await
        .context("Trim validation timed out.")??;
    if !probe.status.success() || probe.stdout.len() > 8192 {
        bail!("The trimmed video could not be validated.");
    }
    let report: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
    let video = report["streams"]
        .as_array()
        .and_then(|s| s.first())
        .and_then(|s| s["codec_name"].as_str());
    let actual = report["format"]["duration"]
        .as_str()
        .and_then(|v| v.parse::<f64>().ok());
    let expected = (end - start) as f64 / 1000.;
    if video != Some("h264")
        || !actual.is_some_and(|v| v.is_finite() && v > 0. && (v - expected).abs() <= 0.25)
    {
        bail!("The trimmed video did not match the requested duration.");
    }
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&destination)
        .context("Could not save trimmed clip.")?;
    // Copy only game classification and capture audio hints. This new file is local-only.
    catalog::update(&paths, &name, |m| {
        m.title = Some(format!("{} (trimmed)", old.title.as_deref().unwrap_or(&id)));
        m.game = old.game.clone();
        m.game_id = old.game_id.clone();
        m.artwork_key = old.artwork_key.clone();
        m.audio_mode = old.audio_mode.clone();
        m.saved_at = chrono::Utc::now().timestamp();
    })?;
    // Best-effort thumbnail/stream inspection; the original recording remains untouched.
    let _ = catalog::prepare(paths, cfg, name, false).await;
    Ok(())
}

/// Resolve an immediate local child of the configured clips root, not an arbitrary
/// directory or a Windows junction/reparse point.
fn checked_export_dir(clips: &Path) -> Result<PathBuf> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let root = clips.canonicalize()?;
    if !root.is_dir() {
        bail!("The clips root is not a folder.");
    }
    let directory = root.join("Exports");
    match std::fs::create_dir(&directory) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let metadata = directory.symlink_metadata()?;
    if !metadata.file_type().is_dir()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        bail!("The export destination is not a normal folder.");
    }
    let resolved = directory.canonicalize()?;
    if resolved.parent() != Some(root.as_path())
        || !resolved
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("Exports"))
    {
        bail!("The export destination escapes the clips root.");
    }
    Ok(resolved)
}

pub fn export(paths: &Paths, cfg: &Config, id: &str) -> Result<PathBuf> {
    let source = catalog::local_file(paths, cfg, id)?;
    let directory = checked_export_dir(&paths.clips(cfg))?;
    let destination = directory.join(format!("Export-{}.mp4", uuid::Uuid::new_v4()));
    let mut temporary = tempfile::Builder::new()
        .prefix("export-")
        .suffix(".tmp")
        .tempfile_in(&directory)?;
    let mut input = std::fs::File::open(source)?;
    let copied = std::io::copy(&mut input, temporary.as_file_mut())?;
    if copied == 0 {
        bail!("The recording is empty.");
    }
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&destination)
        .context("Could not save export.")?;
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exported_copy_preserves_source_and_never_uses_user_supplied_paths() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: root.path().join("config.toml"),
            local: root.path().to_owned(),
        };
        let cfg = Config::default();
        let clips = paths.clips(&cfg);
        std::fs::create_dir_all(&clips).unwrap();
        let source = clips.join("demo.mp4");
        let bytes = b"test contents";
        std::fs::write(&source, bytes).unwrap();
        let directory = export(&paths, &cfg, "demo.mp4").unwrap();
        let exported = std::fs::read_dir(&directory)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        assert_eq!(std::fs::read(exported).unwrap(), bytes);
        assert!(export(&paths, &cfg, "../demo.mp4").is_err());
    }
    #[test]
    fn export_dir_rejects_regular_file_and_optional_symlink() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let clips = root.path().join("clips");
        std::fs::create_dir(&clips).unwrap();
        let export = clips.join("Exports");
        std::fs::write(&export, b"not a folder").unwrap();
        assert!(checked_export_dir(&clips).is_err());
        std::fs::remove_file(&export).unwrap();
        // Windows symlink creation may be disabled in an ordinary user account.
        if std::os::windows::fs::symlink_dir(outside.path(), &export).is_ok() {
            assert!(checked_export_dir(&clips).is_err());
            assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
        }
    }

    #[test]
    fn rejects_invalid_and_oversized_trim_ranges() {
        assert!(validate_trim(0, 1000, 30000).is_ok());
        assert!(validate_trim(3000, 1000, 30000).is_err());
        assert!(validate_trim(0, 400, 30000).is_err());
        assert!(validate_trim(0, 30001, 30000).is_err());
        assert!(validate_trim(0, 300001, 600000).is_err());
    }
}

#[cfg(test)]
mod generated_media_integration {
    use super::*;

    #[tokio::test]
    #[ignore = "requires trusted FFmpeg/FFprobe in RUSTYCLIP_TEST_FFTOOLS; generated pattern and tones only"]
    async fn generated_media_trim_preserves_source_tracks_and_local_only_status() -> Result<()> {
        let tools = std::env::var_os("RUSTYCLIP_TEST_FFTOOLS")
            .map(PathBuf::from)
            .context("set RUSTYCLIP_TEST_FFTOOLS to a trusted FFmpeg tool folder")?;
        anyhow::ensure!(tools.is_absolute(), "FFmpeg directory must be absolute");
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_owned(),
        };
        let mut cfg = Config::default();
        cfg.recorder.ffmpeg_path = tools.join("ffmpeg.exe");
        cfg.recorder.ffprobe_path = tools.join("ffprobe.exe");
        // Even when users enable automatic uploads, manual trims are copies that stay local.
        cfg.drive.auto_upload = true;
        let clips = paths.clips(&cfg);
        std::fs::create_dir_all(&clips)?;
        let source_id = "fixture.mp4";
        let source = clips.join(source_id);
        let mut ffmpeg = Command::new(&cfg.recorder.ffmpeg_path);
        ffmpeg
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=4",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-metadata:s:a:0",
                "handler_name=System audio",
                "-metadata:s:a:1",
                "handler_name=Microphone",
                "-t",
                "4",
                "-movflags",
                "+faststart",
            ])
            .arg(&source)
            .kill_on_drop(true)
            .creation_flags(0x0800_0000);
        let generated = tokio::time::timeout(Duration::from_secs(30), ffmpeg.output()).await??;
        anyhow::ensure!(generated.status.success(), "generated-media setup failed");
        let original = std::fs::read(&source)?;
        anyhow::ensure!(!original.is_empty(), "generated source is empty");
        catalog::update(&paths, source_id, |meta| {
            meta.title = Some("Synthetic fixture".into());
            meta.game = Some("Fixture Game".into());
            meta.game_id = "fixture-game".into();
        })?;
        let original_meta = catalog::inspect(&paths, &cfg, source_id).await?;
        assert_eq!(original_meta.audio_tracks.as_ref().map(Vec::len), Some(2));

        trim(paths.clone(), cfg.clone(), source_id.into(), 500, 2500).await?;
        let derived = std::fs::read_dir(&clips)?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with("Trim-") && name.ends_with(".mp4"))
            .collect::<Vec<_>>();
        assert_eq!(derived.len(), 1);
        let derived_id = &derived[0];
        let trimmed_meta = catalog::inspect(&paths, &cfg, derived_id).await?;
        assert!((trimmed_meta.duration_ms as i64 - 2000).abs() <= 100);
        assert_eq!(trimmed_meta.codec, "h264");
        assert_eq!((trimmed_meta.width, trimmed_meta.height), (320, 180));
        assert_eq!(trimmed_meta.audio_tracks.as_ref().map(Vec::len), Some(2));
        let labels = trimmed_meta
            .audio_tracks
            .as_ref()
            .unwrap()
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["System audio", "Microphone"]);
        assert!(trimmed_meta
            .audio_tracks
            .as_ref()
            .unwrap()
            .iter()
            .all(|track| track.codec == "aac" && track.sample_rate == 48000));
        assert_eq!(trimmed_meta.game_id, "fixture-game");
        assert_eq!(
            trimmed_meta.title.as_deref(),
            Some("Synthetic fixture (trimmed)")
        );
        assert!(!trimmed_meta.uploaded);
        assert!(trimmed_meta.link.is_none() && trimmed_meta.drive_file.is_none());
        assert!(!crate::queue::pending_for(&paths, source_id));
        assert!(!crate::queue::pending_for(&paths, derived_id));
        let indexed = catalog::index(&paths, &cfg);
        assert!(indexed.iter().any(|clip| clip.id == *derived_id
            && clip.local
            && clip.status == crate::ui_model::ClipStatus::Local));
        assert_eq!(std::fs::read(&source)?, original);

        // Independently decode all resulting media streams, not just container headers.
        let mut decoder = Command::new(&cfg.recorder.ffmpeg_path);
        decoder
            .args([
                "-nostdin",
                "-v",
                "error",
                "-xerror",
                "-f",
                "mov",
                "-protocol_whitelist",
                "file",
                "-enable_drefs",
                "0",
                "-i",
            ])
            .arg(clips.join(derived_id))
            .args(["-map", "0:v:0", "-map", "0:a", "-f", "null", "-"])
            .kill_on_drop(true)
            .creation_flags(0x0800_0000);
        let decoded = tokio::time::timeout(Duration::from_secs(30), decoder.output()).await??;
        assert!(
            decoded.status.success(),
            "derived video/audio did not decode"
        );

        // A standalone export is also byte-identical to the trimmed MP4 and local-only.
        let folder = export(&paths, &cfg, derived_id)?;
        let exported = std::fs::read_dir(&folder)?
            .next()
            .context("missing exported copy")??
            .path();
        assert_eq!(
            std::fs::read(exported)?,
            std::fs::read(clips.join(derived_id))?
        );
        assert!(!crate::queue::pending_for(&paths, derived_id));
        Ok(())
    }
}
