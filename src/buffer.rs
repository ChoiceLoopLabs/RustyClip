//! Windows/FFmpeg rolling recorder. Run only on a background worker; no UI-thread I/O.
use crate::audio_capture::AudioBridge;
use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};
use tempfile::{Builder, TempDir};
use tracing::{info, warn};

const DEFAULT_BUFFER_SECONDS: u32 = 30;
const DURATION_SHORT_TOLERANCE: f64 = 0.30;
const DURATION_LONG_TOLERANCE: f64 = 0.25;
const PLAYLIST: &str = "rolling.m3u8";
// Reject major gaps/missing track edges, not ordinary frame rate jitter or AAC
// rounding at 2-5s rolling segment boundaries.
const MAX_VIDEO_PACKET_GAP: f64 = 0.50;
const MAX_AUDIO_PACKET_GAP: f64 = 0.25;
const MAX_TRACK_EDGE_GAP: f64 = 0.35;
const MAX_TRACK_SPAN_LOSS: f64 = 0.50;
const PACKET_PROBE_LIMIT: u64 = 4 * 1024 * 1024;
const MAX_VALIDATION_PACKETS: usize = 100_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecorderOptions {
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    pub encoder: String,
    pub capture_backend: String,
    pub output_index: u32,
    pub fps: u32,
    pub buffer_seconds: u32,
    pub segment_seconds: u32,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub offset_x: i32,
    pub offset_y: i32,
    pub video_bitrate_kbps: u32,
    pub system_audio: bool,
    /// False for older configs. New example profiles opt in to all active playback outputs.
    pub system_audio_all_outputs: bool,
    pub system_audio_device: Option<String>,
    pub system_audio_volume: f32,
    pub mic_volume: f32,
    pub separate_audio_tracks: bool,
    pub desktop_audio_device: Option<String>,
    pub mic_device: Option<String>,
}

impl Default for RecorderOptions {
    fn default() -> Self {
        Self {
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            encoder: "auto".into(),
            capture_backend: "auto".into(),
            output_index: 0,
            fps: 60,
            buffer_seconds: DEFAULT_BUFFER_SECONDS,
            segment_seconds: 2,
            width: None,
            height: None,
            offset_x: 0,
            offset_y: 0,
            video_bitrate_kbps: 14_000,
            system_audio: true,
            system_audio_all_outputs: false,
            system_audio_device: None,
            system_audio_volume: 1.0,
            mic_volume: 1.0,
            separate_audio_tracks: true,
            desktop_audio_device: None,
            mic_device: None,
        }
    }
}

impl RecorderOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(
                self.encoder.as_str(),
                "auto" | "h264_nvenc" | "hevc_nvenc" | "h264_qsv" | "hevc_qsv" | "libx264"
            ),
            "encoder must be auto, h264_nvenc, hevc_nvenc, h264_qsv, hevc_qsv or libx264"
        );
        ensure!(
            matches!(
                self.capture_backend.as_str(),
                "auto" | "ddagrab" | "gdigrab"
            ),
            "capture_backend must be auto, ddagrab or gdigrab"
        );
        ensure!(
            self.output_index <= i32::MAX as u32
                && (self.capture_backend != "gdigrab" || self.output_index == 0),
            "output_index requires the ddagrab backend"
        );
        ensure!((15..=120).contains(&self.fps), "fps must be 15–120");
        ensure!(
            matches!(self.segment_seconds, 2 | 3 | 5),
            "segment_seconds must be 2, 3 or 5"
        );
        ensure!(
            (10..=120).contains(&self.buffer_seconds)
                && self.buffer_seconds.is_multiple_of(self.segment_seconds),
            "buffer_seconds must be 10-120 and divisible by segment_seconds"
        );
        ensure!(
            (1_000..=100_000).contains(&self.video_bitrate_kbps),
            "video_bitrate_kbps must be 1000–100000"
        );
        match (self.width, self.height) {
            (Some(w), Some(h)) => ensure!(
                (128..=7_680).contains(&w)
                    && (128..=4_320).contains(&h)
                    && w % 2 == 0
                    && h % 2 == 0,
                "capture width and height must be even and within 128x128–7680x4320"
            ),
            (None, None) => ensure!(
                self.offset_x == 0 && self.offset_y == 0,
                "capture offsets require width and height"
            ),
            _ => bail!("set both capture width and height, or neither"),
        }
        ensure!(
            !self.ffmpeg_path.as_os_str().is_empty() && !self.ffprobe_path.as_os_str().is_empty(),
            "configure non-empty ffmpeg_path and ffprobe_path"
        );
        if let Some(id) = &self.system_audio_device {
            ensure!(
                !id.trim().is_empty()
                    && id.len() <= 2048
                    && !id.chars().any(|c| c == '\0' || c == '\r' || c == '\n'),
                "invalid system audio endpoint ID"
            );
        }
        for volume in [self.system_audio_volume, self.mic_volume] {
            ensure!(
                volume.is_finite() && (0.0..=2.0).contains(&volume),
                "audio volume must be between 0 and 2"
            );
        }
        for name in [&self.desktop_audio_device, &self.mic_device]
            .into_iter()
            .flatten()
        {
            ensure!(
                !name.trim().is_empty() && !name.chars().any(|c| matches!(c, '\0' | '\r' | '\n')),
                "audio device names must be nonempty and cannot contain line breaks or NUL"
            );
        }
        Ok(())
    }
}

pub trait ClipRecorder {
    fn start(&mut self) -> Result<()>;
    fn pause(&mut self) -> Result<()>;
    fn clip(&mut self) -> Result<PathBuf>;
    fn is_running(&mut self) -> bool;
}

pub struct FfmpegRecorder {
    opts: RecorderOptions,
    buffer_root: PathBuf,
    clips_dir: PathBuf,
    capture: Option<Capture>,
    candidates: Vec<(DesktopBackend, String)>,
    wanted: bool,
    mic_meter_supported: Option<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DesktopBackend {
    Dda,
    Gdi,
}

struct Capture {
    dir: TempDir,
    child: Option<Child>,
    started_at: Instant,
    audio: Vec<String>,
    loopback: Option<AudioBridge>,
    mic_meter: Option<MicMeter>,
    backend: DesktopBackend,
    encoder: String,
    #[cfg(windows)]
    _job: Option<std::os::windows::io::OwnedHandle>,
}

impl Capture {
    fn halt(&mut self) -> Result<()> {
        if let Some(worker) = &self.loopback {
            worker.request_stop();
        }
        if let Some(child) = self.child.as_mut() {
            if child.try_wait()?.is_none() {
                child.kill().context("stop FFmpeg capture")?;
                child.wait().context("reap FFmpeg capture")?;
            }
            self.child = None;
        }
        // FFmpeg is now gone; its stdin writer cannot remain blocked.
        if let Some(mut worker) = self.loopback.take() {
            worker.join();
        }
        if let Some(mut meter) = self.mic_meter.take() {
            meter.finish();
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Err(error) = self.halt() {
            warn!(%error, "capture stop during cleanup failed");
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Segment {
    filename: String,
    duration: f64,
}

impl FfmpegRecorder {
    pub fn new(opts: RecorderOptions, buffer_root: PathBuf, clips_dir: PathBuf) -> Result<Self> {
        opts.validate()?;
        let mut opts = opts;
        opts.ffmpeg_path = executable_path(opts.ffmpeg_path)?;
        opts.ffprobe_path = executable_path(opts.ffprobe_path)?;
        fs::create_dir_all(&buffer_root).context("create capture buffer directory")?;
        fs::create_dir_all(&clips_dir).context("create clips directory")?;
        Ok(Self {
            opts,
            buffer_root: absolute(buffer_root)?,
            clips_dir: absolute(clips_dir)?,
            capture: None,
            candidates: Vec::new(),
            wanted: false,
            mic_meter_supported: None,
        })
    }

    fn spawn_capture(
        &mut self,
        backend: DesktopBackend,
        audio: &[String],
        encoder: &str,
    ) -> Result<Capture> {
        let has_mic = audio
            .iter()
            .any(|name| self.opts.mic_device.as_ref() == Some(name));
        if has_mic && self.mic_meter_supported.is_none() {
            self.mic_meter_supported = Some(probe_mic_meter(&self.opts.ffmpeg_path));
            if self.mic_meter_supported == Some(false) {
                warn!(
                    "FFmpeg microphone metering unavailable; microphone recording remains enabled"
                );
            }
        }
        if has_mic && self.mic_meter_supported == Some(true) {
            match self.spawn_capture_inner(backend, audio, encoder, true) {
                Ok(capture) => return Ok(capture),
                Err(error) => {
                    warn!(%error, "could not open metered capture; retrying same microphone without its display meter");
                    self.mic_meter_supported = Some(false);
                }
            }
        }
        self.spawn_capture_inner(backend, audio, encoder, false)
    }

    fn spawn_capture_inner(
        &self,
        backend: DesktopBackend,
        audio: &[String],
        encoder: &str,
        enable_mic_meter: bool,
    ) -> Result<Capture> {
        let dir = Builder::new()
            .prefix("rolling-")
            .tempdir_in(&self.buffer_root)
            .context("create capture session")?;
        let log = File::create(dir.path().join("capture.stderr"))?;
        let mut cmd = quiet_command(&self.opts.ffmpeg_path);
        cmd.current_dir(dir.path())
            .args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        let mut filters = Vec::new();
        let audio_first = match backend {
            DesktopBackend::Gdi => {
                cmd.args(["-thread_queue_size", "8", "-f", "gdigrab", "-framerate"])
                    .arg(self.opts.fps.to_string());
                let (w, h) = match (self.opts.width, self.opts.height) {
                    (Some(w), Some(h)) => (w, h),
                    _ => default_capture_size()?,
                };
                cmd.arg("-video_size").arg(format!("{w}x{h}"));
                cmd.arg("-offset_x")
                    .arg(self.opts.offset_x.to_string())
                    .arg("-offset_y")
                    .arg(self.opts.offset_y.to_string())
                    .args(["-draw_mouse", "1", "-i", "desktop"]);
                filters.push(String::from("[0:v:0]format=nv12[video]"));
                1
            }
            DesktopBackend::Dda => {
                let mut device = format!(
                    "ddagrab=output_idx={}:framerate={}:draw_mouse=1:dup_frames=1:output_fmt=8bit",
                    self.opts.output_index, self.opts.fps
                );
                if let (Some(w), Some(h)) = (self.opts.width, self.opts.height) {
                    device.push_str(&format!(
                        ":video_size={w}x{h}:offset_x={}:offset_y={}",
                        self.opts.offset_x, self.opts.offset_y
                    ));
                }
                // NVENC can consume D3D11 textures directly. Other encoders use system-memory NV12.
                let bridge = if encoder.ends_with("_nvenc") {
                    ""
                } else {
                    ",hwdownload,format=bgra,format=nv12"
                };
                filters.push(format!("{device}{bridge}[video]"));
                0
            }
        };
        let use_loopback = self.opts.system_audio;
        if use_loopback {
            // Fixed raw PCM format; the inherited pipe carries only local system audio.
            cmd.args([
                "-thread_queue_size",
                "8",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-f",
                "f32le",
                "-ar",
                "48000",
                "-ac",
                "2",
                "-i",
                "pipe:0",
            ]);
        }
        for name in audio {
            cmd.args([
                "-thread_queue_size",
                "96",
                "-f",
                "dshow",
                "-rtbufsize",
                "8M",
                "-i",
            ])
            .arg(format!("audio={name}"));
        }
        let mut audio_count = 0usize;
        if use_loopback {
            // Loopback gain is already applied in the native worker.
            filters.push(format!(
                "[{audio_first}:a:0]aresample=48000:async=1:first_pts=0[a0]"
            ));
            audio_count += 1;
        }
        for name in audio {
            let is_mic = self.opts.mic_device.as_ref() == Some(name);
            let gain = if is_mic {
                self.opts.mic_volume
            } else {
                self.opts.system_audio_volume
            };
            let index = audio_first + audio_count;
            // Measure the exact mic signal already feeding the mix, after recording
            // gain. No second hardware input, microphone tap, or saved level log.
            let meter = if enable_mic_meter && is_mic {
                format!(",{MIC_LEVEL_FILTER}")
            } else {
                String::new()
            };
            filters.push(format!(
                "[{index}:a:0]aresample=48000:async=1:first_pts=0,volume={gain:.4}{meter}[a{audio_count}]"
            ));
            audio_count += 1;
        }
        let separate = self.opts.separate_audio_tracks && audio_count == 2;
        append_audio_mix_filters(&mut filters, audio_count, separate);
        cmd.args(["-filter_complex_threads", "2", "-filter_complex"])
            .arg(filters.join(";"))
            .args(["-map", "[video]"]);
        if audio_count == 0 {
            cmd.arg("-an");
        } else {
            cmd.args(["-map", "[audio]"]);
            if separate {
                cmd.args(["-map", "[system_track]", "-map", "[mic_track]"]);
            }
            cmd.args(["-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"]);
        }
        append_encoder_args(&mut cmd, encoder);
        let gop = self.opts.fps * self.opts.segment_seconds;
        let rate = self.opts.video_bitrate_kbps;
        cmd.arg("-b:v")
            .arg(format!("{rate}k"))
            .arg("-maxrate")
            .arg(format!("{rate}k"))
            .arg("-bufsize")
            .arg(format!("{}k", rate * 2))
            .arg("-g")
            .arg(gop.to_string())
            .args(["-bf", "0"])
            .arg("-force_key_frames")
            .arg(format!(
                "expr:gte(t,n_forced*{})",
                self.opts.segment_seconds
            ))
            .args(["-f", "hls", "-hls_time"])
            .arg(self.opts.segment_seconds.to_string())
            .arg("-hls_list_size")
            .arg((self.opts.buffer_seconds / self.opts.segment_seconds).to_string())
            // One recently retired segment gives the snapshot worker a race-safe retention margin.
            .args([
                "-hls_delete_threshold",
                "1",
                "-hls_segment_type",
                "mpegts",
                "-hls_flags",
                "delete_segments+independent_segments+temp_file",
                "-hls_segment_filename",
                "seg_%09d.ts",
                PLAYLIST,
            ])
            .stdin(if use_loopback {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(if enable_mic_meter {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(log);
        let mut child = cmd.spawn().with_context(|| {
            format!(
                "launch FFmpeg recorder ({})",
                self.opts.ffmpeg_path.display()
            )
        })?;
        #[cfg(windows)]
        let job = match kill_on_drop_job(&child) {
            Ok(job) => Some(job),
            Err(error) => {
                warn!(%error, "capture job unavailable; using process cleanup instead");
                None
            }
        };
        let mut mic_meter = if enable_mic_meter {
            let meter = child
                .stdout
                .take()
                .context("missing microphone level pipe")
                .and_then(MicMeter::spawn);
            match meter {
                Ok(meter) => Some(meter),
                Err(error) => {
                    // The writer must not outlive a failed reader; reap before retry.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
        } else {
            None
        };
        let loopback = if use_loopback {
            let bridge = child
                .stdin
                .take()
                .context("missing system audio PCM pipe")
                .and_then(|pipe| {
                    AudioBridge::spawn(
                        pipe,
                        self.opts.system_audio_volume,
                        self.opts.system_audio_device.clone(),
                        self.opts.system_audio_all_outputs,
                    )
                });
            match bridge {
                Ok(worker) => Some(worker),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(mut meter) = mic_meter.take() {
                        meter.finish();
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        info!(
            encoder,
            fps = self.opts.fps,
            audio_inputs = audio_count,
            system_audio = use_loopback,
            ?backend,
            "buffer started"
        );
        Ok(Capture {
            dir,
            child: Some(child),
            started_at: Instant::now(),
            audio: audio.to_vec(),
            loopback,
            mic_meter,
            backend,
            encoder: encoder.into(),
            #[cfg(windows)]
            _job: job,
        })
    }

    fn available_audio(&self) -> Vec<String> {
        let mut requested = Vec::new();
        if !self.opts.system_audio {
            requested.extend(self.opts.desktop_audio_device.iter());
        }
        requested.extend(self.opts.mic_device.iter());
        if requested.is_empty() {
            return Vec::new();
        }
        let listed = match audio_catalog(&self.opts.ffmpeg_path) {
            Ok(list) => list,
            Err(error) => {
                warn!(%error, "could not enumerate DirectShow audio; recording video only");
                return Vec::new();
            }
        };
        choose_directshow_audio(&listed, &requested, self.opts.mic_device.as_ref())
    }

    /// Enumerate usable DirectShow audio device display names without opening a capture input.
    pub fn list_audio_devices(&self) -> Result<Vec<String>> {
        list_audio_devices(&self.opts.ffmpeg_path)
    }

    /// Check the process and detect stalled input. Never spin in a restart loop.
    fn health_check(&mut self) -> Result<bool> {
        let Some(capture) = self.capture.as_mut() else {
            return Ok(false);
        };
        let Some(child) = capture.child.as_mut() else {
            return Ok(false);
        };
        let exited = child.try_wait()?.map(|s| format!("FFmpeg exited ({s})"));
        let stalled = if exited.is_none() {
            let age = capture.started_at.elapsed();
            let limit = Duration::from_secs(u64::from(self.opts.segment_seconds) * 3 + 5);
            let freshness = fs::metadata(capture.dir.path().join(PLAYLIST))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .map_or(age, |lag| lag);
            (age > limit && freshness > limit).then_some("FFmpeg stopped producing segments")
        } else {
            None
        };
        let Some(reason) = exited.or_else(|| stalled.map(str::to_owned)) else {
            return Ok(true);
        };
        let audio = capture.audio.clone();
        let backend = capture.backend;
        let diagnostics =
            tail(&capture.dir.path().join("capture.stderr"), 8192).unwrap_or_default();
        let lower = diagnostics.to_lowercase();
        let audio_problem =
            stalled.is_some() || lower.contains("audio only device") || lower.contains("dshow");
        let encoder = capture.encoder.clone();
        let established = capture.started_at.elapsed()
            > Duration::from_secs(u64::from(self.opts.buffer_seconds) + 10);
        let metered = capture.mic_meter.is_some();
        warn!(%reason, %diagnostics, %encoder, "capture interrupted");
        capture.halt()?;
        self.capture = None;
        if self.wanted {
            // If the optional meter might be responsible, try the same recorder
            // without it once before dropping the user's actual microphone input.
            if metered
                && (!established
                    || stalled.is_some()
                    || lower.contains("astats")
                    || lower.contains("ametadata")
                    || lower.contains("broken pipe"))
            {
                self.mic_meter_supported = Some(false);
                self.capture = Some(self.spawn_capture(backend, &audio, &encoder)?);
                return Ok(true);
            }
            // Recover a disconnected audio input first, without changing video quality.
            if !audio.is_empty() && audio_problem {
                self.capture = Some(self.spawn_capture(backend, &[], &encoder)?);
                return Ok(true);
            }
            // An established session might have lost its display during Alt+Tab,
            // resolution changes or a driver reset. Retry the same successful pair once.
            if established {
                self.capture = Some(self.spawn_capture(backend, &audio, &encoder)?);
                return Ok(true);
            }
            if let Some(idx) = self
                .candidates
                .iter()
                .position(|(b, e)| *b == backend && *e == encoder)
            {
                self.candidates.drain(..=idx);
            }
            for (next_backend, next_encoder) in self.candidates.clone() {
                match self.spawn_capture(next_backend, &audio, &next_encoder) {
                    Ok(next) => {
                        self.capture = Some(next);
                        return Ok(true);
                    }
                    Err(error) => {
                        warn!(%error, encoder=%next_encoder, "capture candidate could not launch")
                    }
                }
            }
        }
        self.wanted = false;
        self.candidates.clear();
        Ok(false)
    }

    fn discover_candidates(&self) -> Vec<(DesktopBackend, String)> {
        let backends: &[DesktopBackend] = match self.opts.capture_backend.as_str() {
            "gdigrab" => &[DesktopBackend::Gdi],
            "ddagrab" => &[DesktopBackend::Dda],
            _ if self.opts.output_index != 0 => &[DesktopBackend::Dda],
            _ => &[DesktopBackend::Dda, DesktopBackend::Gdi],
        };
        let mut pairs = Vec::new();
        for encoder in encoder_preferences(&self.opts.encoder) {
            let mut probe = quiet_command(&self.opts.ffmpeg_path);
            probe.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x240:r=30",
                "-vf",
                "format=nv12",
                "-frames:v",
                "8",
            ]);
            append_encoder_args(&mut probe, encoder);
            probe.args([
                "-b:v", "2000k", "-maxrate", "2000k", "-bufsize", "4000k", "-g", "60", "-bf", "0",
                "-f", "null", "-",
            ]);
            if bounded_output(probe, Duration::from_secs(8)).is_ok_and(|o| o.status.success()) {
                for backend in backends {
                    pairs.push((*backend, encoder.to_owned()));
                }
            } else {
                info!(encoder, "encoding probe unavailable");
            }
        }
        pairs
    }

    pub fn system_audio_level(&self) -> Option<f32> {
        self.capture.as_ref()?.loopback.as_ref()?.peak()
    }

    pub fn mic_audio_level(&self) -> Option<f32> {
        self.capture.as_ref()?.mic_meter.as_ref()?.peak()
    }

    /// Finalized, validated replay duration. Never reads clip pixels or audio samples.
    pub fn buffered_seconds(&self) -> u8 {
        let needed = (self.opts.buffer_seconds / self.opts.segment_seconds) as usize;
        let mut best: f64 = 0.0;
        for session in self.capture.iter() {
            if let Ok(text) = fs::read_to_string(session.dir.path().join(PLAYLIST)) {
                if let Ok(segments) = parse_playlist(&text) {
                    let seconds: f64 = segments.iter().rev().take(needed).map(|s| s.duration).sum();
                    best = best.max(seconds);
                    if segments.len() >= needed
                        && seconds >= f64::from(self.opts.buffer_seconds) - DURATION_SHORT_TOLERANCE
                    {
                        return self.opts.buffer_seconds as u8;
                    }
                }
            }
        }
        best.floor()
            .clamp(0.0, f64::from(self.opts.buffer_seconds - 1)) as u8
    }

    fn available_snapshot(&self) -> Result<(TempDir, Vec<Segment>, String)> {
        let mut last = anyhow!("the recorder has not produced any segments yet");
        for session in self.capture.iter() {
            for attempt in 0..3 {
                match snapshot(
                    session.dir.path(),
                    &self.buffer_root,
                    self.opts.segment_seconds,
                    self.opts.buffer_seconds,
                ) {
                    Ok((frozen, chosen)) => return Ok((frozen, chosen, session.encoder.clone())),
                    Err(error) => {
                        let rolled = error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                            e.kind() == std::io::ErrorKind::NotFound
                                || e.kind() == std::io::ErrorKind::PermissionDenied
                        });
                        last = error;
                        if !rolled || attempt == 2 {
                            break;
                        }
                        thread::sleep(Duration::from_millis(35));
                    }
                }
            }
        }
        Err(last)
    }
}

impl ClipRecorder for FfmpegRecorder {
    fn start(&mut self) -> Result<()> {
        if self.health_check()? {
            return Ok(());
        }
        let audio = self.available_audio();
        self.candidates = self.discover_candidates();
        for (backend, encoder) in self.candidates.clone() {
            match self.spawn_capture(backend, &audio, &encoder) {
                Ok(capture) => {
                    self.capture = Some(capture);
                    self.wanted = true;
                    return Ok(());
                }
                Err(error) => warn!(%error, %encoder, "capture candidate could not launch"),
            }
        }
        bail!("no supported capture encoder/backend could start")
    }

    fn pause(&mut self) -> Result<()> {
        self.wanted = false;
        if let Some(capture) = self.capture.as_mut() {
            capture.halt()?;
        }
        Ok(())
    }

    fn clip(&mut self) -> Result<PathBuf> {
        let _ = self.health_check()?;
        let (frozen, chosen, encoder) = self.available_snapshot()?;
        let mut effective = self.opts.clone();
        effective.encoder = encoder;
        export_snapshot(&effective, &self.clips_dir, &frozen, &chosen)
    }

    fn is_running(&mut self) -> bool {
        match self.health_check() {
            Ok(running) => running,
            Err(error) => {
                warn!(%error, "could not check capture status");
                false
            }
        }
    }
}

/// Read only filenames produced by our private session, never playlist URLs or paths.
fn parse_playlist(text: &str) -> Result<Vec<Segment>> {
    ensure!(
        text.lines().next() == Some("#EXTM3U"),
        "incomplete playback list"
    );
    let mut length: Option<f64> = None;
    let mut segments: Vec<(u64, Segment)> = Vec::new();
    for line in text
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if let Some(v) = line.strip_prefix("#EXTINF:") {
            let t: f64 = v
                .split(',')
                .next()
                .context("missing segment duration")?
                .parse()?;
            ensure!(
                t.is_finite() && t > 0.0 && t <= 6.0,
                "invalid segment duration"
            );
            ensure!(length.is_none(), "playlist is missing a segment filename");
            length = Some(t);
        } else if !line.starts_with('#') {
            let digits = line
                .strip_prefix("seg_")
                .and_then(|v| v.strip_suffix(".ts"))
                .filter(|v| v.len() >= 9 && v.bytes().all(|c| c.is_ascii_digit()))
                .context("unexpected playback list entry")?;
            let index: u64 = digits.parse()?;
            if let Some((prev, _)) = segments.last() {
                ensure!(
                    prev.checked_add(1) == Some(index),
                    "recording segment sequence has a gap or overflow"
                );
            }
            let duration = length.take().context("playback list missing EXTINF")?;
            segments.push((
                index,
                Segment {
                    filename: line.to_owned(),
                    duration,
                },
            ));
        }
    }
    ensure!(length.is_none(), "unfinished segment in playback list");
    Ok(segments.into_iter().map(|(_, seg)| seg).collect())
}

fn snapshot(
    session: &Path,
    buffer_root: &Path,
    seg_seconds: u32,
    buffer_seconds: u32,
) -> Result<(TempDir, Vec<Segment>)> {
    let list = fs::read_to_string(session.join(PLAYLIST))?;
    let data = parse_playlist(&list)?;
    let needed = (buffer_seconds / seg_seconds) as usize;
    let available: f64 = data.iter().rev().take(needed).map(|s| s.duration).sum();
    ensure!(
        data.len() >= needed && available >= f64::from(buffer_seconds) - DURATION_SHORT_TOLERANCE,
        "buffer warming up ({available:.1}/{buffer_seconds} seconds finalized)"
    );
    let segments = data[data.len() - needed..].to_vec();
    let dir = Builder::new()
        .prefix("clip-snapshot-")
        .tempdir_in(buffer_root)?;
    let mut concat = String::from("ffconcat version 1.0\n");
    for seg in &segments {
        let src = session.join(&seg.filename);
        let dst = dir.path().join(&seg.filename);
        ensure!(
            src.symlink_metadata()?.file_type().is_file(),
            "not a regular buffer segment"
        );
        if let Err(error) = fs::hard_link(&src, &dst) {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Err(error.into());
            }
            fs::copy(&src, &dst)?;
        }
        concat.push_str(&format!(
            "file '{}'\nduration {:.6}\n",
            seg.filename, seg.duration
        ));
    }
    fs::write(dir.path().join("clip.ffconcat"), concat)?;
    Ok((dir, segments))
}

fn append_audio_mix_filters(filters: &mut Vec<String>, count: usize, separate: bool) {
    if count == 0 {
        return;
    }
    if count == 1 {
        filters.push("[a0]alimiter=limit=0.98:level=0:latency=1[audio]".into());
        return;
    }
    let labels = if separate {
        filters.push(
            "[a0]alimiter=limit=0.98:level=0:latency=1,asplit=2[system_mix][system_track]".into(),
        );
        filters
            .push("[a1]alimiter=limit=0.98:level=0:latency=1,asplit=2[mic_mix][mic_track]".into());
        "[system_mix][mic_mix]".to_owned()
    } else {
        (0..count).map(|i| format!("[a{i}]")).collect::<String>()
    };
    filters.push(format!("{labels}amix=inputs={count}:duration=longest:dropout_transition=0.25:normalize=0,alimiter=limit=0.98:level=0:latency=1[audio]"));
}

fn audio_stream_count(opts: &RecorderOptions, segment: &Path) -> Result<usize> {
    let mut probe = quiet_command(&opts.ffprobe_path);
    probe
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "stream=index",
            "-of",
            "json",
        ])
        .arg(segment);
    let output = bounded_output(probe, Duration::from_secs(8))?;
    ensure!(
        output.status.success() && clean_diagnostics(&output.stderr),
        "audio stream probe failed: {}",
        diagnostic_excerpt(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let count = parsed
        .get("streams")
        .and_then(|s| s.as_array())
        .context("audio stream probe missing streams")?
        .len();
    ensure!(count <= 3, "unexpected replay audio track count");
    Ok(count)
}

#[derive(Debug, Clone, Default)]
struct PacketTrack {
    first: Option<f64>,
    last: Option<f64>,
    end: f64,
    packets: usize,
}

fn clean_diagnostics(bytes: &[u8]) -> bool {
    bytes.iter().all(u8::is_ascii_whitespace)
}
fn diagnostic_excerpt(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim()
        .chars()
        .take(1024)
        .collect()
}

/// The MP4's container duration alone says nothing about a corrupt or missing
/// video/audio interval. The fixed output mapping reserves stream 0 for video,
/// then exactly the expected AAC streams. Check each stream independently.
fn validate_packet_timeline(csv: &[u8], audio_tracks: usize, target: f64) -> Result<()> {
    ensure!(
        audio_tracks <= 3 && target.is_finite() && target > 0.0,
        "invalid replay validation settings"
    );
    let text = std::str::from_utf8(csv).context("replay packet timestamps are not UTF-8")?;
    let mut tracks = vec![PacketTrack::default(); 1 + audio_tracks];
    let mut count = 0;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        count += 1;
        ensure!(
            count <= MAX_VALIDATION_PACKETS && line.len() <= 128,
            "replay packet validation exceeded safety bounds"
        );
        let mut parts = line.split(',');
        let index: usize = parts
            .next()
            .context("missing replay packet stream index")?
            .parse()
            .context("invalid replay packet stream index")?;
        let dts: f64 = parts
            .next()
            .context("missing replay packet timestamp")?
            .parse()
            .context("invalid replay packet timestamp")?;
        let duration: f64 = parts
            .next()
            .context("missing replay packet duration")?
            .parse()
            .context("invalid replay packet duration")?;
        ensure!(
            parts.next().is_none() && dts.is_finite() && duration.is_finite() && duration > 0.0,
            "invalid replay packet timing"
        );
        let track = tracks
            .get_mut(index)
            .context("unexpected replay packet stream")?;
        let max_gap = if index == 0 {
            MAX_VIDEO_PACKET_GAP
        } else {
            MAX_AUDIO_PACKET_GAP
        };
        // DTS deltas catch missing packets even if the previous MP4 sample's
        // declared duration was stretched to conceal a gap. Duration also catches
        // an elongated last sample without a following packet to compare.
        ensure!(
            duration <= max_gap,
            "replay stream {index} contains an abnormally long packet ({duration:.3}s)"
        );
        if let Some(previous) = track.last {
            let gap = dts - previous;
            ensure!(
                gap >= -0.000_001 && gap <= max_gap,
                "replay stream {index} has a discontinuity ({gap:.3}s)"
            );
        } else {
            track.first = Some(dts);
        }
        track.last = Some(dts);
        track.end = track.end.max(dts + duration);
        track.packets += 1;
    }
    for (index, track) in tracks.iter().enumerate() {
        let first = track
            .first
            .with_context(|| format!("missing replay stream {index}"))?;
        ensure!(
            track.packets > 1
                && first.abs() <= MAX_TRACK_EDGE_GAP
                && track.end >= target - MAX_TRACK_EDGE_GAP
                && track.end <= target + MAX_TRACK_EDGE_GAP
                && track.end - first >= target - MAX_TRACK_SPAN_LOSS,
            "replay stream {index} has incomplete coverage ({first:.3}s to {:.3}s for {target:.3}s)", track.end
        );
    }
    Ok(())
}

/// Bounded, read-only media validation on the staged clip before it enters the
/// library or upload queue. Packet inspection is cheap, and strict full decode
/// catches damaged bitstreams that a successful stream-copy mux can overlook.
fn validate_exported_media(
    opts: &RecorderOptions,
    partial: &Path,
    audio_tracks: usize,
) -> Result<()> {
    let mut packets = quiet_command(&opts.ffprobe_path);
    packets
        .args([
            "-v",
            "error",
            "-show_packets",
            "-show_entries",
            "packet=stream_index,dts_time,duration_time:packet_side_data=",
            "-of",
            "csv=p=0",
        ])
        .arg(partial);
    let result =
        bounded_output_with_limit(packets, Duration::from_secs(30), PACKET_PROBE_LIMIT, true)
            .context("validate replay packet continuity")?;
    ensure!(
        result.status.success() && clean_diagnostics(&result.stderr),
        "replay packet probe failed: {}",
        diagnostic_excerpt(&result.stderr)
    );
    validate_packet_timeline(&result.stdout, audio_tracks, f64::from(opts.buffer_seconds))?;
    let mut decode = quiet_command(&opts.ffmpeg_path);
    decode
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-nostdin",
            "-threads",
            "2",
            "-i",
        ])
        .arg(partial)
        .args(["-map", "0:v:0", "-map", "0:a?", "-f", "null", "-"]);
    // Limit decoder threads to avoid saturating the gaming PC. Longer/high-resolution
    // configured clips get additional wall time, while a stuck decoder is still killed.
    let timeout = Duration::from_secs((u64::from(opts.buffer_seconds) * 4 + 30).clamp(60, 510));
    let result = bounded_output_with_limit(decode, timeout, 512 * 1024, true)
        .context("strict replay decode")?;
    ensure!(
        result.status.success() && clean_diagnostics(&result.stderr),
        "strict replay decode failed: {}",
        diagnostic_excerpt(&result.stderr)
    );
    Ok(())
}

fn export_snapshot(
    opts: &RecorderOptions,
    clips_dir: &Path,
    frozen: &TempDir,
    chosen: &[Segment],
) -> Result<PathBuf> {
    ensure!(!chosen.is_empty(), "the snapshot is empty");
    let work = Builder::new()
        .prefix(".clip-build-")
        .tempdir_in(clips_dir)?;
    let partial = work.path().join("clip.mp4");
    let audio_tracks = audio_stream_count(opts, &frozen.path().join(&chosen[0].filename))?;
    let mut cmd = quiet_command(&opts.ffmpeg_path);
    cmd.current_dir(frozen.path())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-xerror",
            "-f",
            "concat",
            "-safe",
            "1",
            "-fflags",
            "+genpts",
            "-i",
            "clip.ffconcat",
            "-map",
            "0:v:0",
            "-map",
            "0:a?",
            "-t",
        ])
        .arg(opts.buffer_seconds.to_string())
        .args([
            "-c",
            "copy",
            "-avoid_negative_ts",
            "make_zero",
            "-movflags",
            "+faststart",
        ]);
    if audio_tracks == 3 {
        cmd.args([
            "-disposition:a:0",
            "default",
            "-disposition:a:1",
            "0",
            "-disposition:a:2",
            "0",
            "-metadata:s:a:0",
            "handler_name=Mixed (System + Mic)",
            "-metadata:s:a:1",
            "handler_name=System audio",
            "-metadata:s:a:2",
            "handler_name=Microphone",
        ]);
    }
    if opts.encoder.starts_with("hevc_") {
        cmd.args(["-tag:v", "hvc1"]);
    }
    cmd.arg(&partial);
    let output = bounded_output(cmd, Duration::from_secs(45)).context("mux replay clip")?;
    ensure!(
        output.status.success() && clean_diagnostics(&output.stderr),
        "FFmpeg could not mux clip cleanly: {}",
        diagnostic_excerpt(&output.stderr)
    );
    let mut probe = quiet_command(&opts.ffprobe_path);
    probe
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&partial);
    let result =
        bounded_output(probe, Duration::from_secs(12)).context("validate replay duration")?;
    ensure!(
        result.status.success() && clean_diagnostics(&result.stderr),
        "ffprobe failed: {}",
        diagnostic_excerpt(&result.stderr)
    );
    let duration: f64 = std::str::from_utf8(&result.stdout)?
        .trim()
        .parse()
        .context("read exported replay duration")?;
    ensure!(
        (f64::from(opts.buffer_seconds) - DURATION_SHORT_TOLERANCE
            ..=f64::from(opts.buffer_seconds) + DURATION_LONG_TOLERANCE)
            .contains(&duration),
        "replay mux duration {duration:.3}s was outside tolerance for {}s",
        opts.buffer_seconds
    );
    validate_exported_media(opts, &partial, audio_tracks)?;
    let stamp = Utc::now().format("%Y%m%dT%H%M%S%.9fZ");
    let salt = work
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(".clip-build-"))
        .context("invalid clip staging directory name")?;
    let final_path = clips_dir.join(format!("clip_{stamp}_{salt}.mp4"));
    // The staging directory resides on the destination volume; publish only the validated MP4.
    fs::rename(&partial, &final_path).context("publish completed clip")?;
    info!(clip = %final_path.display(), duration, segment_count = chosen.len(), "clip saved");
    Ok(final_path)
}

fn encoder_preferences(requested: &str) -> Vec<&str> {
    let order = if requested.starts_with("hevc_") {
        [
            "hevc_nvenc",
            "hevc_qsv",
            "h264_nvenc",
            "h264_qsv",
            "libx264",
        ]
    } else {
        [
            "h264_nvenc",
            "h264_qsv",
            "libx264",
            "h264_nvenc",
            "h264_qsv",
        ]
    };
    let mut list = Vec::new();
    if requested != "auto" {
        list.push(requested);
    }
    for encoder in order {
        if !list.contains(&encoder) {
            list.push(encoder);
        }
    }
    list
}

fn append_encoder_args(cmd: &mut Command, encoder: &str) {
    cmd.args(["-fps_mode", "cfr", "-c:v", encoder]);
    if encoder.ends_with("_nvenc") {
        cmd.args([
            "-preset",
            "p3",
            "-tune",
            "ull",
            "-rc",
            "cbr",
            "-no-scenecut",
            "1",
            "-forced-idr",
            "1",
        ]);
    } else if encoder.ends_with("_qsv") {
        cmd.args([
            "-preset",
            "fast",
            "-look_ahead",
            "0",
            "-async_depth",
            "1",
            "-forced_idr",
            "1",
        ]);
    } else {
        cmd.args([
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-sc_threshold",
            "0",
            "-threads",
            "4",
            "-forced-idr",
            "1",
        ]);
    }
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

fn executable_path(path: PathBuf) -> Result<PathBuf> {
    // Relative explicit paths must remain relative to launch cwd, not the segment directory.
    if path.is_absolute() || path.components().count() > 1 {
        absolute(path)
    } else {
        Ok(path)
    }
}

#[cfg(windows)]
fn default_capture_size() -> Result<(u32, u32)> {
    // GDI desktop input with explicit dimensions captures the primary display by default.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetSystemMetrics(index: i32) -> i32;
    }
    // SAFETY: documented Win32 signature, integer-only arguments and return values.
    let (w, h) = unsafe { (GetSystemMetrics(0), GetSystemMetrics(1)) };
    ensure!(
        w >= 128 && h >= 128,
        "could not determine primary display dimensions"
    );
    Ok(((w & !1) as u32, (h & !1) as u32))
}

#[cfg(not(windows))]
fn default_capture_size() -> Result<(u32, u32)> {
    bail!("desktop capture is supported only on Windows")
}

#[cfg(windows)]
fn kill_on_drop_job(child: &Child) -> Result<std::os::windows::io::OwnedHandle> {
    use std::{
        ffi::c_void,
        mem::{size_of, zeroed},
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    // SAFETY: null attributes/name create an unnamed job; OwnedHandle closes the valid result exactly once.
    unsafe {
        let handle = CreateJobObjectW(ptr::null(), ptr::null());
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let job = OwnedHandle::from_raw_handle(handle);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        if AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(job)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct DshowAudioDevice {
    display: String,
    alias: Option<String>,
}

/// List friendly DirectShow audio names. Does not start screen capture or open the microphone.
pub fn list_audio_devices(ffmpeg_path: &Path) -> Result<Vec<String>> {
    let mut names: Vec<_> = audio_catalog(ffmpeg_path)?
        .into_iter()
        .map(|d| d.display)
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    names.dedup();
    Ok(names)
}

fn audio_catalog(ffmpeg_path: &Path) -> Result<Vec<DshowAudioDevice>> {
    let mut cmd = quiet_command(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-list_devices",
        "true",
        "-f",
        "dshow",
        "-i",
        "dummy",
    ]);
    // FFmpeg deliberately returns nonzero after listing DirectShow devices.
    let output =
        bounded_output(cmd, Duration::from_secs(8)).context("scan DirectShow audio devices")?;
    let listing = String::from_utf8_lossy(&output.stderr);
    ensure!(
        listing.lines().any(|line| line.contains("(audio)")
            || line.contains("audio)")
            || line.contains("(video)")
            || line.contains("(none)")
            || line.contains("DirectShow audio devices")
            || line.contains("enumerate audio")),
        "this FFmpeg build could not list DirectShow audio devices"
    );
    Ok(parse_audio_catalog(&listing))
}

fn parse_audio_catalog(listing: &str) -> Vec<DshowAudioDevice> {
    let mut devices: Vec<DshowAudioDevice> = Vec::new();
    let mut previous_is_audio = false;
    let mut legacy_audio_group = false;
    for line in listing.lines() {
        let body = line.split_once("] ").map_or(line, |(_, body)| body).trim();
        if body.starts_with("DirectShow audio devices") {
            legacy_audio_group = true;
            previous_is_audio = false;
        } else if body.starts_with("DirectShow video devices") {
            legacy_audio_group = false;
            previous_is_audio = false;
        } else if let Some(after) = body.strip_prefix('"') {
            let Some((display, kind)) = after.rsplit_once('"') else {
                continue;
            };
            previous_is_audio =
                kind.trim().ends_with("audio)") || (kind.trim().is_empty() && legacy_audio_group);
            if previous_is_audio && !display.is_empty() {
                devices.push(DshowAudioDevice {
                    display: display.into(),
                    alias: None,
                });
            }
        } else if previous_is_audio {
            if let Some(alias) = body
                .strip_prefix("Alternative name ")
                .and_then(|s| s.strip_prefix('"'))
                .and_then(|s| s.strip_suffix('"'))
            {
                if let Some(device) = devices.last_mut() {
                    device.alias = Some(alias.into());
                }
            }
        }
    }
    devices
}

/// A DirectShow friendly name and alternate moniker can identify the same
/// physical capture endpoint. Open it at most once, preserving the original
/// choice string so mic gain and metering still match the selected mic role.
fn choose_directshow_audio(
    listed: &[DshowAudioDevice],
    requested: &[&String],
    mic: Option<&String>,
) -> Vec<String> {
    let mut identities: Vec<(String, String)> = Vec::new();
    for &name in requested {
        let Some(device) = listed
            .iter()
            .find(|device| &device.display == name || device.alias.as_ref() == Some(name))
        else {
            warn!(device = %name, "DirectShow input unavailable; skipping it");
            continue;
        };
        let identity = device.alias.as_ref().unwrap_or(&device.display);
        if let Some((_, previous)) = identities.iter_mut().find(|(key, _)| key == identity) {
            if previous != name {
                warn!("legacy playback and microphone selected the same DirectShow endpoint; capturing it once");
                if mic == Some(name) {
                    *previous = name.clone();
                }
            }
        } else {
            identities.push((identity.clone(), name.clone()));
        }
    }
    identities.into_iter().map(|(_, name)| name).collect()
}

fn quiet_command(path: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn tail(path: &Path, max: u64) -> Result<String> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(max)))?;
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// Peak-only stats from the existing mic signal. Pipe 1 transports numerical
// metadata only while FFmpeg continues writing video/audio to the rolling HLS ring.
const MIC_LEVEL_FILTER: &str = r"astats=metadata=1:reset=1:measure_perchannel=none:measure_overall=Peak_level,ametadata=mode=print:key=lavfi.astats.Overall.Peak_level:file='pipe\:1':direct=1";
const MIC_PEAK_PREFIX: &str = "lavfi.astats.Overall.Peak_level=";
const METER_LINE_LIMIT: usize = 256;

fn parse_mic_peak(line: &[u8]) -> Option<f32> {
    let value = std::str::from_utf8(line)
        .ok()?
        .trim()
        .strip_prefix(MIC_PEAK_PREFIX)?;
    if value == "-inf" {
        return Some(0.0);
    }
    let db = value.parse::<f32>().ok()?;
    db.is_finite()
        .then(|| 10.0f32.powf(db.min(0.0) / 20.0).clamp(0.0, 1.0))
}

/// Continue draining even after malformed or oversized lines. The filter can
/// never grow a file or allocate unbounded memory in the meter reader.
fn read_mic_peaks(mut input: impl Read, mut on_peak: impl FnMut(f32)) -> std::io::Result<()> {
    let mut chunk = [0u8; 4096];
    let mut line = [0u8; METER_LINE_LIMIT];
    let mut length = 0;
    let mut discard = false;
    loop {
        let count = match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        for byte in &chunk[..count] {
            if *byte == b'\n' {
                if !discard {
                    if let Some(value) = parse_mic_peak(&line[..length]) {
                        on_peak(value);
                    }
                }
                length = 0;
                discard = false;
            } else if !discard {
                if length == line.len() {
                    discard = true;
                } else {
                    line[length] = *byte;
                    length += 1;
                }
            }
        }
    }
    if !discard && length > 0 {
        if let Some(value) = parse_mic_peak(&line[..length]) {
            on_peak(value);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct PeakWindow {
    value: f32,
    started: Instant,
    last_update: Instant,
}
impl PeakWindow {
    fn update(previous: Option<Self>, measured: f32, now: Instant) -> Self {
        if let Some(previous) = previous
            .filter(|p| now.saturating_duration_since(p.started) <= Duration::from_millis(750))
        {
            return Self {
                value: previous.value.max(measured),
                started: previous.started,
                last_update: now,
            };
        }
        Self {
            value: measured,
            started: now,
            last_update: now,
        }
    }
    fn current(self, now: Instant) -> Option<f32> {
        (now.saturating_duration_since(self.last_update) <= Duration::from_secs(2))
            .then_some(self.value)
    }
}

struct MicMeter {
    worker: Option<thread::JoinHandle<()>>,
    level: Arc<Mutex<Option<PeakWindow>>>,
}
impl MicMeter {
    fn spawn(reader: impl Read + Send + 'static) -> Result<Self> {
        let level = Arc::new(Mutex::new(None));
        let output = Arc::clone(&level);
        let worker = thread::Builder::new()
            .name("mic-level-reader".into())
            .spawn(move || {
                let result = read_mic_peaks(reader, |measured| {
                    // Even if the UI's level lock fails, keep draining the child pipe.
                    if let Ok(mut state) = output.lock() {
                        *state = Some(PeakWindow::update(*state, measured, Instant::now()));
                    }
                });
                if let Err(error) = result {
                    warn!(%error, "microphone level reader unavailable");
                }
                if let Ok(mut state) = output.lock() {
                    *state = None;
                }
            })
            .context("start microphone level reader")?;
        Ok(Self {
            worker: Some(worker),
            level,
        })
    }
    fn peak(&self) -> Option<f32> {
        self.worker.as_ref()?;
        let state = self.level.lock().ok()?;
        state.as_ref().and_then(|peak| peak.current(Instant::now()))
    }
    // Call only once the capture child has exited. The pipe normally reaches EOF
    // immediately; do not hang if an abnormal descendant retains its handle.
    fn finish(&mut self) {
        if let Some(worker) = self.worker.take() {
            let start = Instant::now();
            while !worker.is_finished() && start.elapsed() < Duration::from_millis(250) {
                thread::sleep(Duration::from_millis(5));
            }
            if worker.is_finished() {
                if worker.join().is_err() {
                    warn!("microphone level reader panicked");
                }
            } else {
                warn!("microphone level pipe did not close promptly; detaching reader");
            }
        }
    }
}

fn probe_mic_meter(ffmpeg_path: &Path) -> bool {
    // Only generated silent audio goes through this filter capability probe. No
    // sound is played, and neither a microphone nor any playback endpoint is opened.
    let mut cmd = quiet_command(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=48000:cl=stereo:d=0.04",
        "-af",
        MIC_LEVEL_FILTER,
        "-f",
        "null",
        "-",
    ]);
    let Ok(result) = bounded_output(cmd, Duration::from_secs(5)) else {
        return false;
    };
    let mut valid = false;
    result.status.success()
        && read_mic_peaks(result.stdout.as_slice(), |value| valid |= value == 0.0).is_ok()
        && valid
}

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn bounded_output(cmd: Command, timeout: Duration) -> Result<Output> {
    bounded_output_with_limit(cmd, timeout, 512 * 1024, false)
}

fn bounded_output_with_limit(
    mut cmd: Command,
    timeout: Duration,
    stdout_cap: u64,
    strict_cap: bool,
) -> Result<Output> {
    const STDERR_CAP: u64 = 512 * 1024;
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()?;
    let start = Instant::now();
    loop {
        // Error-heavy or malformed media must not produce an unbounded packet
        // log while a validation sidecar is running. Keep legacy nonstrict callers
        // compatible with their prior truncated output contract.
        if strict_cap
            && (stdout.metadata().is_ok_and(|m| m.len() > stdout_cap)
                || stderr.metadata().is_ok_and(|m| m.len() > STDERR_CAP))
        {
            let _ = child.kill();
            let _ = child.wait();
            bail!("validation sidecar exceeded output limit");
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if strict_cap {
                    ensure!(
                        stdout.metadata()?.len() <= stdout_cap
                            && stderr.metadata()?.len() <= STDERR_CAP,
                        "validation sidecar exceeded output limit"
                    );
                }
                stdout.seek(SeekFrom::Start(0))?;
                stderr.seek(SeekFrom::Start(0))?;
                let mut out = Vec::new();
                let mut err = Vec::new();
                stdout.take(stdout_cap).read_to_end(&mut out)?;
                stderr.take(STDERR_CAP).read_to_end(&mut err)?;
                return Ok(Output {
                    status,
                    stdout: out,
                    stderr: err,
                });
            }
            Ok(None) if start.elapsed() < timeout => thread::sleep(Duration::from_millis(40)),
            result => {
                if let Err(error) = child.kill() {
                    warn!(%error, "could not terminate sidecar after timeout");
                }
                if let Err(error) = child.wait() {
                    warn!(%error, "could not reap sidecar");
                }
                if let Err(error) = result {
                    return Err(error.into());
                }
                bail!("sidecar timed out after {} seconds", timeout.as_secs());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet_csv_fixture(
        seconds: f64,
        audio_tracks: usize,
        omit: Option<(usize, f64, f64)>,
    ) -> Vec<u8> {
        let mut csv = String::new();
        for index in 0..=audio_tracks {
            let duration = if index == 0 {
                1.0 / 30.0
            } else {
                1024.0 / 48_000.0
            };
            let packets = (seconds / duration).ceil() as usize;
            for i in 0..packets {
                let time = i as f64 * duration;
                if omit.is_some_and(|(stream, start, end)| {
                    stream == index && time >= start && time < end
                }) {
                    continue;
                }
                csv.push_str(&format!("{index},{time:.6},{duration:.6}\n"));
            }
        }
        csv.into_bytes()
    }
    #[test]
    fn packet_validation_accepts_short_valid_clips_and_audio_layouts() {
        for audio in [0, 1, 3] {
            assert!(
                validate_packet_timeline(&packet_csv_fixture(10.0, audio, None), audio, 10.0)
                    .is_ok()
            );
            assert!(
                validate_packet_timeline(&packet_csv_fixture(30.0, audio, None), audio, 30.0)
                    .is_ok()
            );
        }
        // Real MPEG4 AAC packets commonly span a few ms beyond the final frame.
        assert!(validate_packet_timeline(&packet_csv_fixture(9.75, 1, None), 1, 10.0).is_ok());
    }
    #[test]
    fn packet_validation_rejects_missing_video_audio_and_track_edges() {
        for stream in 0..=3 {
            let middle = packet_csv_fixture(30.0, 3, Some((stream, 12.0, 14.0)));
            assert!(
                validate_packet_timeline(&middle, 3, 30.0).is_err(),
                "accepted two-second gap in stream {stream}"
            );
            let leading = packet_csv_fixture(30.0, 3, Some((stream, 0.0, 1.0)));
            assert!(validate_packet_timeline(&leading, 3, 30.0).is_err());
            let trailing = packet_csv_fixture(30.0, 3, Some((stream, 29.0, 31.0)));
            assert!(validate_packet_timeline(&trailing, 3, 30.0).is_err());
        }
        assert!(validate_packet_timeline(&packet_csv_fixture(10.0, 1, None), 3, 10.0).is_err());
        assert!(validate_packet_timeline(b"0,NaN,0.033333\n", 0, 10.0).is_err());
        assert!(validate_packet_timeline(b"0,0.0,2.0\n", 0, 10.0).is_err());
        assert!(validate_packet_timeline(b"1,0.0,0.021333\n", 0, 10.0).is_err());
    }
    #[test]
    fn directshow_alias_and_display_do_not_open_same_endpoint_twice() {
        let device = DshowAudioDevice {
            display: "Synthetic Stereo".into(),
            alias: Some("@device_fixture".into()),
        };
        let playback = device.display.clone();
        let mic = device.alias.clone().unwrap();
        let selected = choose_directshow_audio(&[device], &[&playback, &mic], Some(&mic));
        assert_eq!(selected, vec![mic]);
    }
    #[test]
    fn malformed_playlist_index_does_not_overflow() {
        let playlist =
            "#EXTM3U\n#EXTINF:2,\nseg_18446744073709551615.ts\n#EXTINF:2,\nseg_000000000.ts\n";
        assert!(parse_playlist(playlist).is_err());
    }
    #[test]
    fn microphone_peak_parser_uses_measured_db_and_rejects_bad_input() {
        assert_eq!(
            parse_mic_peak(b"lavfi.astats.Overall.Peak_level=-inf"),
            Some(0.0)
        );
        let measured = parse_mic_peak(b"lavfi.astats.Overall.Peak_level=-12.041200\r").unwrap();
        assert!((measured - 0.25).abs() < 0.00001);
        assert_eq!(
            parse_mic_peak(b"lavfi.astats.Overall.Peak_level=2.0"),
            Some(1.0)
        );
        assert_eq!(parse_mic_peak(b"lavfi.astats.Overall.Peak_level=NaN"), None);
        assert_eq!(parse_mic_peak(b"other.metadata=-12"), None);
        let mut stream = vec![b'x'; 1500];
        stream.extend_from_slice(b"\nframe:0 pts:0\nlavfi.astats.Overall.Peak_level=-inf\nlavfi.astats.Overall.Peak_level=0\n");
        let mut levels = Vec::new();
        read_mic_peaks(stream.as_slice(), |value| levels.push(value)).unwrap();
        assert_eq!(levels, vec![0.0, 1.0]);
    }
    #[test]
    fn microphone_meter_holds_recent_peaks_and_expires_missing_data() {
        let start = Instant::now();
        let p = PeakWindow::update(None, 0.4, start);
        let p = PeakWindow::update(Some(p), 0.1, start + Duration::from_millis(500));
        assert_eq!(p.current(start + Duration::from_millis(600)), Some(0.4));
        let p = PeakWindow::update(Some(p), 0.0, start + Duration::from_millis(800));
        assert_eq!(p.current(start + Duration::from_millis(810)), Some(0.0));
        assert_eq!(p.current(start + Duration::from_secs(3)), None);
        let mut worker = MicMeter::spawn(std::io::Cursor::new(
            b"lavfi.astats.Overall.Peak_level=0\n".to_vec(),
        ))
        .unwrap();
        worker.finish();
        assert!(worker.worker.is_none());
        assert_eq!(worker.peak(), None);
    }
    #[test]
    #[ignore = "requires FFmpeg; generated synthetic audio only, no playback or microphone"]
    fn microphone_meter_ffmpeg_generated_fixture() -> Result<()> {
        let ffmpeg_path =
            PathBuf::from(env::var_os("RIMFALL_TEST_FFMPEG").context("set RIMFALL_TEST_FFMPEG")?);
        ensure!(
            probe_mic_meter(&ffmpeg_path),
            "silent capability probe failed"
        );
        let filter = format!("[0:a]aresample=48000:async=1:first_pts=0,volume=0.5,{MIC_LEVEL_FILTER}[a0];[a0]alimiter=limit=0.98:level=0:latency=1[audio]");
        let mut command = quiet_command(&ffmpeg_path);
        command.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.25*sin(2*PI*440*t):s=48000:d=0.08",
            "-filter_complex",
            &filter,
            "-map",
            "[audio]",
            "-f",
            "null",
            "-",
        ]);
        let result = bounded_output(command, Duration::from_secs(5))?;
        ensure!(
            result.status.success(),
            "synthetic metered graph failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let mut measured = Vec::new();
        read_mic_peaks(result.stdout.as_slice(), |value| measured.push(value))?;
        ensure!(
            !measured.is_empty() && measured.iter().all(|value| (*value - 0.125).abs() < 0.001),
            "incorrect synthetic microphone levels"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires FFmpeg/ffprobe; generated media only, no screen or audio devices"]
    fn damaged_segment_export_rejected_before_publication() -> Result<()> {
        let ffmpeg_path =
            PathBuf::from(env::var_os("RIMFALL_TEST_FFMPEG").context("set RIMFALL_TEST_FFMPEG")?);
        let ffprobe_path =
            PathBuf::from(env::var_os("RIMFALL_TEST_FFPROBE").context("set RIMFALL_TEST_FFPROBE")?);
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let clips = root.path().join("clips");
        fs::create_dir(&source)?;
        fs::create_dir(&clips)?;
        let opts = RecorderOptions {
            ffmpeg_path: ffmpeg_path.clone(),
            ffprobe_path: ffprobe_path.clone(),
            encoder: "libx264".into(),
            fps: 30,
            buffer_seconds: 10,
            segment_seconds: 2,
            video_bitrate_kbps: 2000,
            ..RecorderOptions::default()
        };
        let mut command = quiet_command(&ffmpeg_path);
        let mut filters = vec![
            "[0:v]format=yuv420p[video]".to_owned(),
            "[1:a]aresample=48000:async=1:first_pts=0[a0]".to_owned(),
            "[2:a]aresample=48000:async=1:first_pts=0[a1]".to_owned(),
        ];
        append_audio_mix_filters(&mut filters, 2, true);
        command.current_dir(&source).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x240:r=30:d=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:sample_rate=48000:duration=12",
            "-filter_complex_threads",
            "1",
            "-filter_complex",
            &filters.join(";"),
            "-map",
            "[video]",
            "-map",
            "[audio]",
            "-map",
            "[system_track]",
            "-map",
            "[mic_track]",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "2",
            "-g",
            "60",
            "-bf",
            "0",
            "-sc_threshold",
            "0",
            "-force_key_frames",
            "expr:gte(t,n_forced*2)",
            "-c:a",
            "aac",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-b:a",
            "160k",
            "-t",
            "12",
            "-f",
            "hls",
            "-hls_time",
            "2",
            "-hls_list_size",
            "5",
            "-hls_flags",
            "delete_segments+independent_segments+temp_file",
            "-hls_delete_threshold",
            "1",
            "-hls_segment_filename",
            "seg_%09d.ts",
            PLAYLIST,
        ]);
        let output = bounded_output(command, Duration::from_secs(30))?;
        ensure!(
            output.status.success() && clean_diagnostics(&output.stderr),
            "generated fixture failed: {}",
            diagnostic_excerpt(&output.stderr)
        );
        let playlist = fs::read_to_string(source.join(PLAYLIST))?;
        let segments = parse_playlist(&playlist)?;
        ensure!(segments.len() == 5, "unexpected generated segments");
        for variant in [
            "valid",
            "truncated",
            "missing-video",
            "missing-audio",
            "damaged-video",
        ] {
            let session = root.path().join(variant);
            fs::create_dir(&session)?;
            fs::write(session.join(PLAYLIST), &playlist)?;
            for seg in &segments {
                fs::copy(source.join(&seg.filename), session.join(&seg.filename))?;
            }
            if variant != "valid" {
                let middle = session.join(&segments[segments.len() / 2].filename);
                let mut probe = quiet_command(&ffprobe_path);
                probe
                    .args([
                        "-v",
                        "error",
                        "-select_streams",
                        if variant == "missing-audio" {
                            "a:1"
                        } else {
                            "v:0"
                        },
                        "-show_entries",
                        "stream=id",
                        "-of",
                        "json",
                    ])
                    .arg(&middle);
                let output = bounded_output(probe, Duration::from_secs(8))?;
                ensure!(output.status.success(), "fixture packet PID probe failed");
                let stream: serde_json::Value = serde_json::from_slice(&output.stdout)?;
                let raw_id = stream["streams"][0]["id"]
                    .as_str()
                    .context("missing generated PID")?;
                let pid = u16::from_str_radix(raw_id.trim_start_matches("0x"), 16)?;
                let bytes = fs::read(&middle)?;
                ensure!(
                    bytes.len().is_multiple_of(188),
                    "invalid synthetic TS packet size"
                );
                let mut altered = Vec::with_capacity(bytes.len());
                let mut seen = 0;
                let mut damaged = 0;
                let packets = bytes.len() / 188;
                for (i, packet) in bytes.chunks_exact(188).enumerate() {
                    ensure!(packet[0] == 0x47, "unexpected fixture TS packet");
                    let packet_pid = (u16::from(packet[1] & 31) << 8) | u16::from(packet[2]);
                    if variant == "truncated" && i >= packets / 2 {
                        continue;
                    }
                    if packet_pid == pid {
                        seen += 1;
                        if variant.starts_with("missing-") {
                            continue;
                        }
                        if variant == "damaged-video" && (13..90).contains(&seen) {
                            let mut corrupt = packet.to_vec();
                            let control = (corrupt[3] >> 4) & 3;
                            if matches!(control, 1 | 3) {
                                let offset = 4 + if control == 3 {
                                    usize::from(corrupt[4]) + 1
                                } else {
                                    0
                                };
                                if offset < 188 {
                                    corrupt[offset..].fill(0xff);
                                    damaged += 1;
                                }
                            }
                            altered.extend_from_slice(&corrupt);
                            continue;
                        }
                    }
                    altered.extend_from_slice(packet);
                }
                ensure!(
                    seen > 0 && (variant != "damaged-video" || damaged > 0),
                    "fixture did not corrupt expected packets"
                );
                fs::write(middle, altered)?;
            }
            let (frozen, chosen) = snapshot(&session, root.path(), 2, 10)?;
            let result = export_snapshot(&opts, &clips, &frozen, &chosen);
            if variant == "valid" {
                ensure!(
                    result.is_ok(),
                    "valid 10s fixture rejected: {:?}",
                    result.err()
                );
            } else {
                ensure!(result.is_err(), "corrupted {variant} was published");
            }
            let count = fs::read_dir(&clips)?
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "mp4"))
                .count();
            ensure!(count == 1, "invalid replay appeared in final clips folder");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires FFmpeg and NVIDIA NVENC; test pattern and generated tone only"]
    fn nvenc_hls_replay_smoke() -> Result<()> {
        encoder_hls_replay_smoke(&[
            ("h264_nvenc", 2, 30, true),
            ("h264_nvenc", 3, 30, false),
            ("hevc_nvenc", 5, 30, true),
            ("h264_nvenc", 2, 10, true),
        ])
    }

    #[test]
    #[ignore = "requires FFmpeg and Intel QSV; generated video and tone only"]
    fn portable_hls_replay_smoke() -> Result<()> {
        encoder_hls_replay_smoke(&[("h264_qsv", 2, 30, true), ("libx264", 2, 30, true)])
    }

    fn encoder_hls_replay_smoke(cases: &[(&str, u32, u32, bool)]) -> Result<()> {
        let ffmpeg_path =
            PathBuf::from(env::var_os("RIMFALL_TEST_FFMPEG").context("set RIMFALL_TEST_FFMPEG")?);
        let ffprobe_path =
            PathBuf::from(env::var_os("RIMFALL_TEST_FFPROBE").context("set RIMFALL_TEST_FFPROBE")?);
        for &(encoder, seg_s, buffer_s, has_audio) in cases {
            let root = tempfile::tempdir()?;
            let src = tempfile::tempdir_in(root.path())?;
            let recorder = RecorderOptions {
                ffmpeg_path: ffmpeg_path.clone(),
                ffprobe_path: ffprobe_path.clone(),
                encoder: encoder.into(),
                fps: 30,
                segment_seconds: seg_s,
                buffer_seconds: buffer_s,
                video_bitrate_kbps: 2000,
                ..RecorderOptions::default()
            };
            recorder.validate()?;
            let total = buffer_s + 4 * seg_s;
            let mut command = quiet_command(&recorder.ffmpeg_path);
            command.current_dir(src.path()).args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x240:r=30",
            ]);
            if has_audio {
                command.args(["-f", "lavfi", "-i", "sine=frequency=600:sample_rate=48000"]);
                command.args(["-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"]);
            } else {
                command.arg("-an");
            }
            command
                .arg("-t")
                .arg(total.to_string())
                .args(["-vf", "format=nv12"]);
            append_encoder_args(&mut command, encoder);
            command
                .args([
                    "-b:v", "2000k", "-maxrate", "2000k", "-bufsize", "4000k", "-g",
                ])
                .arg((30 * seg_s).to_string())
                .args(["-bf", "0", "-force_key_frames"])
                .arg(format!("expr:gte(t,n_forced*{seg_s})"))
                .args(["-f", "hls", "-hls_time"])
                .arg(seg_s.to_string())
                .arg("-hls_list_size")
                .arg((buffer_s / seg_s).to_string())
                .args([
                    "-hls_delete_threshold",
                    "1",
                    "-hls_segment_type",
                    "mpegts",
                    "-hls_flags",
                    "delete_segments+independent_segments+temp_file",
                    "-hls_segment_filename",
                    "seg_%09d.ts",
                    PLAYLIST,
                ]);
            let captured = bounded_output(command, Duration::from_secs(60))?;
            ensure!(
                captured.status.success(),
                "fixture: {}",
                String::from_utf8_lossy(&captured.stderr)
            );
            let (frozen, chosen) = snapshot(src.path(), root.path(), seg_s, buffer_s)?;
            let expected = total.div_ceil(seg_s) - buffer_s / seg_s;
            ensure!(
                chosen[0].filename.starts_with("seg_"),
                "unexpected fixture segment"
            );
            ensure!(
                chosen[0].filename == format!("seg_{expected:09}.ts"),
                "fixture did not roll"
            );
            let disk_segments = fs::read_dir(src.path())?
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "ts"))
                .count();
            ensure!(
                disk_segments <= (buffer_s / seg_s + 2) as usize,
                "did not prune old TS segments"
            );
            let clip = export_snapshot(&recorder, root.path(), &frozen, &chosen)?;
            // Exercise the real snapshot and export path repeatedly on a stable,
            // synthetic ring. This test never reads the user's display or uploads.
            if encoder == "h264_qsv" {
                let mut unique = std::collections::HashSet::new();
                unique.insert(clip.clone());
                for _ in 1..20 {
                    let (next_frozen, next_chosen) =
                        snapshot(src.path(), root.path(), seg_s, buffer_s)?;
                    let saved =
                        export_snapshot(&recorder, root.path(), &next_frozen, &next_chosen)?;
                    ensure!(unique.insert(saved.clone()), "duplicate output filename");
                    let mut probe = quiet_command(&recorder.ffprobe_path);
                    probe
                        .args([
                            "-v",
                            "error",
                            "-show_entries",
                            "format=duration",
                            "-of",
                            "csv=p=0",
                        ])
                        .arg(&saved);
                    let result = bounded_output(probe, Duration::from_secs(12))?;
                    ensure!(result.status.success(), "repeated clip probe failed");
                    let seconds: f64 = String::from_utf8(result.stdout)?.trim().parse()?;
                    ensure!(
                        (seconds - f64::from(buffer_s)).abs() < 0.12,
                        "invalid clip duration: {seconds}"
                    );
                }
                ensure!(unique.len() == 20, "expected 20 saved clips");
                eprintln!("20 consecutive distinct QSV fixture exports verified");
            }
            let mut inspect = quiet_command(&recorder.ffprobe_path);
            inspect
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_name",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&clip);
            let result = bounded_output(inspect, Duration::from_secs(12))?;
            ensure!(result.status.success(), "ffprobe fixture inspection failed");
            let output = String::from_utf8(result.stdout)?;
            ensure!(
                output.lines().any(|line| if encoder == "libx264" {
                    line == "h264"
                } else {
                    encoder.starts_with(line)
                }),
                "wrong video codec: {output}"
            );
            ensure!(
                output.lines().any(|line| line == "aac") == has_audio,
                "wrong audio streams: {output}"
            );
            let mut readback = quiet_command(&recorder.ffmpeg_path);
            readback
                .args(["-hide_banner", "-loglevel", "error", "-xerror", "-i"])
                .arg(&clip)
                .args(["-f", "null", "-"]);
            let checked = bounded_output(readback, Duration::from_secs(15))?;
            ensure!(
                checked.status.success() && checked.stderr.is_empty(),
                "fixture clip decoding failed: {}",
                String::from_utf8_lossy(&checked.stderr)
            );
            eprintln!(
                "{encoder}, {buffer_s}s buffer in {seg_s}s segments, audio={has_audio}: replay mux and decode verified"
            );
        }
        Ok(())
    }

    #[test]
    fn encoder_preferences_keep_explicit_choice_then_safe_fallbacks() {
        assert_eq!(
            encoder_preferences("auto"),
            ["h264_nvenc", "h264_qsv", "libx264"]
        );
        assert_eq!(
            encoder_preferences("h264_qsv"),
            ["h264_qsv", "h264_nvenc", "libx264"]
        );
        for request in [
            "auto",
            "h264_nvenc",
            "h264_qsv",
            "hevc_nvenc",
            "hevc_qsv",
            "libx264",
        ] {
            assert!(RecorderOptions {
                encoder: request.into(),
                ..RecorderOptions::default()
            }
            .validate()
            .is_ok());
            assert!(encoder_preferences(request).contains(&"libx264"));
        }
    }

    #[test]
    fn legacy_recorders_do_not_expand_audio_scope_but_fresh_example_does() {
        let old: RecorderOptions = toml::from_str("system_audio = true").unwrap();
        assert!(!old.system_audio_all_outputs);
        let muted: RecorderOptions = toml::from_str("system_audio = false").unwrap();
        assert!(!muted.system_audio);
        assert!(!muted.system_audio_all_outputs);
        let fresh: crate::config::Config =
            toml::from_str(include_str!("../config.example.toml")).unwrap();
        assert!(fresh.recorder.system_audio && fresh.recorder.system_audio_all_outputs);
    }
    #[test]
    fn directshow_scan_excludes_video_and_clones_audio_aliases() {
        let listing = concat!(
            "[in#0 @ 0] \"Webcam\" (video)\n",
            "[in#0 @ 0]   Alternative name \"camera-alias\"\n",
            "[in#0 @ 0] \"Stereo Mix\" (audio)\n",
            "[in#0 @ 0]   Alternative name \"audio-alias\"\n",
        );
        assert_eq!(
            parse_audio_catalog(listing),
            vec![DshowAudioDevice {
                display: "Stereo Mix".into(),
                alias: Some("audio-alias".into())
            }]
        );
    }

    fn fake_segments(n: u32) -> String {
        let mut s = String::from("#EXTM3U\n#EXT-X-VERSION:6\n");
        for i in 0..n {
            s.push_str(&format!("#EXTINF:2.000000,\nseg_{i:09}.ts\n"));
        }
        s
    }

    #[test]
    fn playlist_guards_paths_incomplete_segments_and_gaps() {
        let good = fake_segments(15);
        assert_eq!(parse_playlist(&good).expect("valid playlist").len(), 15);
        assert!(parse_playlist(&good.replace("seg_000000004.ts", "../seg_000000004.ts")).is_err());
        assert!(parse_playlist(&good.replace("seg_000000004.ts", "seg_000000020.ts")).is_err());
        assert!(parse_playlist(&format!("{good}#EXTINF:2.0,\n")).is_err());
    }

    #[test]
    fn snapshot_selects_only_latest_thirty_seconds_and_freezes_data() -> Result<()> {
        let root = tempfile::tempdir()?;
        let session = tempfile::tempdir_in(root.path())?;
        fs::write(session.path().join(PLAYLIST), fake_segments(16))?;
        for i in 0..16 {
            fs::write(session.path().join(format!("seg_{i:09}.ts")), [i])?;
        }
        let (frozen, chosen) = snapshot(session.path(), root.path(), 2, 30)?;
        assert_eq!(chosen.len(), 15);
        assert_eq!(chosen[0].filename, "seg_000000001.ts");
        fs::remove_file(session.path().join(&chosen[0].filename))?;
        assert_eq!(fs::read(frozen.path().join(&chosen[0].filename))?, [1]);
        Ok(())
    }

    #[test]
    fn rejects_an_underfilled_buffer_and_invalid_options() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join(PLAYLIST), fake_segments(14))?;
        assert!(snapshot(root.path(), root.path(), 2, 30).is_err());
        assert!(RecorderOptions {
            segment_seconds: 4,
            ..RecorderOptions::default()
        }
        .validate()
        .is_err());
        Ok(())
    }
}
