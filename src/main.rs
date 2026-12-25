#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod audio_capture;
mod audio_devices;
mod buffer;
mod catalog;
mod clip_edit;
mod clip_sound;
mod clipboard;
mod config;
mod dashboard;
mod dependency_setup;
mod drive_folders;
mod game_artwork;
mod game_detection;
mod native_backdrop;
mod native_player;
mod queue;
mod studio_service;
mod tray_hotkey;
mod ui;
mod ui_ipc;
mod ui_model;
mod update_check;
mod uploader;

use anyhow::{anyhow, bail, Context, Result};
use buffer::{ClipRecorder, FfmpegRecorder};
use config::{Config, Paths};
use std::os::windows::process::CommandExt;
use std::{
    env, fs,
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc as async_mpsc, oneshot, watch};
use tray_hotkey::{Action, Update};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE},
    System::{
        Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS},
        Threading::{CreateMutexW, CREATE_NO_WINDOW},
    },
    UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK},
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
struct Single(HANDLE);
impl Drop for Single {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
fn primary_instance() -> Result<Single> {
    let name = wide(&config::instance_name("Local\\RimfallClip.Tray.v1"));
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error()).context("couldn't open the instance mutex");
    }
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let guard = Single(handle);
    if exists {
        bail!("RustyClip is already running. Check the tray overflow.")
    }
    Ok(guard)
}
fn console() {
    // Release is a GUI subsystem executable; only explicit CLI invocations need a console.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        unsafe { AllocConsole() };
    }
}
// A bounded pair of logs. Rotation happens during runtime rather than only on restart.
struct RotatingLog {
    path: PathBuf,
    file: Option<fs::File>,
    size: u64,
}
impl RotatingLog {
    const LIMIT: u64 = 2 * 1024 * 1024;
    fn open(path: PathBuf) -> std::io::Result<Self> {
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            file: Some(file),
            size,
        })
    }
    fn rotate(&mut self) -> std::io::Result<()> {
        drop(self.file.take());
        let old = self.path.with_extension("log.1");
        if old.exists() {
            fs::remove_file(&old)?;
        }
        if self.path.exists() {
            fs::rename(&self.path, old)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.size = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }
}
impl std::io::Write for RotatingLog {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.size >= Self::LIMIT || self.file.is_none() {
            self.rotate()?;
        }
        let n = self
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("log closed"))?
            .write(data)?;
        self.size = self.size.saturating_add(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.file {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}
fn start_log(paths: &Paths) -> Result<()> {
    fs::create_dir_all(&paths.local)?;
    let writer = RotatingLog::open(paths.local.join("rimfall-clip.log"))?;
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(writer))
        .with_env_filter("info,reqwest=off,hyper=off")
        .try_init();
    Ok(())
}
fn status(up: &mpsc::Sender<Update>, msg: impl Into<String>) {
    let _ = up.send(Update::Status(msg.into()));
}

enum Record {
    Toggle(PendingClip),
    Clip(Box<Config>, PendingClip, game_detection::GameInfo),
    Reload(Box<Config>, oneshot::Sender<Result<()>>),
}
/// Only one clip may be queued or exporting. Guard releases even on errors or shutdown.
struct PendingClip(Arc<AtomicBool>);
impl PendingClip {
    fn acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(flag.clone()))
    }
}
impl Drop for PendingClip {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
fn make_recorder(paths: &Paths, cfg: &Config) -> Result<FfmpegRecorder> {
    dependency_setup::verify_for_cli(&cfg.recorder)?;
    let mut opts = cfg.recorder.clone();
    if cfg.mute_desktop {
        opts.desktop_audio_device = None;
        opts.system_audio = false;
    }
    if cfg.mute_mic {
        opts.mic_device = None;
    }
    let output = if cfg.drive.cloud_only {
        catalog::staging_dir(paths)
            .context("Google Drive-only mode requires private capture staging")?
    } else {
        paths.clips(cfg)
    };
    FfmpegRecorder::new(opts, paths.local.join("buffer"), output)
}
/// Single export worker; only a frozen replay crosses the thread boundary.
#[derive(Default)]
struct ClipExportWorker(Option<thread::JoinHandle<()>>);

impl ClipExportWorker {
    fn start(&mut self, work: impl FnOnce() + Send + 'static) -> Result<()> {
        self.reap_finished();
        if self.0.is_some() {
            bail!("A clip is already saving. Try again shortly.");
        }
        self.0 = Some(
            thread::Builder::new()
                .name("rustyclip-export".into())
                .spawn(work)?,
        );
        Ok(())
    }

    fn reap_finished(&mut self) {
        if self.0.as_ref().is_some_and(|job| job.is_finished()) {
            self.join();
        }
    }

    fn join(&mut self) {
        if let Some(job) = self.0.take() {
            if job.join().is_err() {
                tracing::warn!("clip export worker panicked");
            }
        }
    }
}

fn finish_export(
    replay: buffer::PreparedReplay,
    paths: Paths,
    cfg: Box<Config>,
    up: mpsc::Sender<Update>,
    game: game_detection::GameInfo,
    clip_inspect: tokio::sync::mpsc::Sender<(Config, String)>,
) {
    match replay.export() {
        Ok(path) => {
            tracing::info!(path=%path.display(),"saved MP4");
            let audio_mode = if cfg.mute_desktop {
                "System audio muted"
            } else if cfg.recorder.system_audio {
                if cfg.recorder.system_audio_device.is_some() {
                    "Selected Windows output"
                } else if cfg.recorder.system_audio_all_outputs {
                    "All active Windows outputs selected"
                } else {
                    "Windows default output selected"
                }
            } else if cfg.recorder.desktop_audio_device.is_some() {
                "Legacy DirectShow input"
            } else {
                "No system audio selected"
            };
            let annotation = if !cfg.mute_mic && cfg.recorder.mic_device.is_some() {
                format!("{audio_mode} + microphone selected")
            } else {
                audio_mode.to_owned()
            };
            let metadata = path
                .file_name()
                .and_then(|n| n.to_str())
                .context("clip filename unavailable")
                .and_then(|id| catalog::record_game(&paths, id, &game, &annotation));
            clip_sound::after_success(&metadata, cfg.clip_saved_sound);
            if let Err(e) = metadata {
                tracing::warn!(error=%e, "saved clip metadata could not be written");
                status(
                    &up,
                    "Clip saved locally, but game metadata could not be saved. No upload queued.",
                );
                return;
            }
            // Do not race FFprobe against the exclusive staging hash at enqueue.
            // Cloud-only inspection is also attempted before provider verification.
            let inspect_id = path.file_name().and_then(|n| n.to_str()).map(str::to_owned);
            match queue::enqueue(&paths,&cfg,path) {
                Ok(true) if cfg.drive.cloud_only => status(&up, "Clip staged for Google Drive; removing local media only after SHA-256 verification."),
                Ok(true)=>status(&up,"Saved clip locally; Drive upload queued."),
                Ok(false) if cfg.drive.cloud_only => status(&up, "Clip kept in temporary staging. Open the Library to retry uploading."),
                Ok(false)=>status(&up,"Saved clip locally."),
                Err(_) if cfg.drive.cloud_only => status(&up, "Drive could not queue this clip. Staging kept; reconnect or retry from the Library."),
                Err(_)=>status(&up,"Saved locally. Set Drive credentials and destination to queue future clips."),
            }
            if !cfg.drive.cloud_only {
                if let Some(id) = inspect_id {
                    let _ = clip_inspect.try_send((cfg.as_ref().clone(), id));
                }
            }
        }
        Err(e) => {
            tracing::warn!(error=%e,"clip did not export");
            status(
                &up,
                "Clip not saved. Let the buffer fill; see local log if it persists.",
            );
        }
    }
}

fn record_worker(
    paths: Paths,
    mut settings: Config,
    rx: mpsc::Receiver<Record>,
    up: mpsc::Sender<Update>,
    studio: Arc<ui_ipc::Bridge>,
    clip_inspect: tokio::sync::mpsc::Sender<(Config, String)>,
) {
    let mut rec = match make_recorder(&paths, &settings) {
        Ok(rec) => Some(rec),
        Err(e) => {
            tracing::error!(error=%e,"could not initialize recorder");
            status(&up, "Recorder setup failed. See local log.");
            None
        }
    };
    let mut wanted = settings.start_buffer_on_launch;
    if let Ok(mut live) = studio.live.lock() {
        live.capture_quiescent = !wanted;
    }
    let mut wait = Instant::now();
    let mut meter = None;
    let mut pause_unconfirmed = false;
    let mut export = ClipExportWorker::default();
    loop {
        export.reap_finished();
        if pause_unconfirmed {
            let stopped = rec.as_mut().is_none_or(|r| r.pause().is_ok());
            if stopped {
                pause_unconfirmed = false;
                if let Ok(mut live) = studio.live.lock() {
                    live.capture_quiescent = true;
                }
                let _ = up.send(Update::Paused(true));
                status(&up, "Replay buffer paused.");
            }
        }
        let running = pause_unconfirmed || rec.as_mut().is_some_and(ClipRecorder::is_running);
        if !running && wanted && rec.as_ref().is_some_and(FfmpegRecorder::recovery_exhausted) {
            wanted = false;
            let stopped = rec.as_mut().is_none_or(|recorder| recorder.pause().is_ok());
            if let Ok(mut live) = studio.live.lock() {
                live.capture_quiescent = stopped;
            }
            pause_unconfirmed = !stopped;
            let _ = up.send(Update::Paused(stopped));
            status(
                &up,
                if stopped {
                    "Recorder paused after repeated interruptions. Check selected audio and capture settings, then Resume."
                } else {
                    "Pause not confirmed. Retrying; capture may still be active."
                },
            );
        }
        if !running && wanted && Instant::now() >= wait {
            wait = Instant::now() + Duration::from_secs(8);
            if rec.is_none() {
                rec = match make_recorder(&paths, &settings) {
                    Ok(r) => Some(r),
                    Err(e) => {
                        tracing::warn!(error=%e, "could not retry recorder initialization");
                        None
                    }
                };
            }
            match rec
                .as_mut()
                .context("recorder is unavailable")
                .and_then(ClipRecorder::start)
            {
                Ok(()) => {
                    let _ = up.send(Update::Paused(false));
                    status(
                        &up,
                        format!(
                            "Buffer starting. Allow {} seconds to fill.",
                            settings.recorder.buffer_seconds
                        ),
                    );
                }
                Err(e) => {
                    tracing::warn!(error=%e,"recorder could not start");
                    if e.is::<buffer::DirectShowSelectionError>() {
                        status(&up, "Selected audio device unavailable or ambiguous. Reconnect or reselect it in Settings. Retrying.");
                    } else {
                        status(&up, "Recorder unavailable. Retrying. See local log.");
                    }
                }
            }
        }
        let buffer = if pause_unconfirmed {
            (0, true) // conservatively indicate possible active capture until confirmed stopped
        } else if wanted && rec.as_mut().is_some_and(ClipRecorder::is_running) {
            (
                rec.as_ref()
                    .map(FfmpegRecorder::buffered_seconds)
                    .unwrap_or_default(),
                true,
            )
        } else {
            (0, false)
        };
        // An actual native peak reading; None means no loopback endpoint/recorder.
        if let Ok(mut live) = studio.live.lock() {
            live.system_audio_level = rec.as_ref().and_then(FfmpegRecorder::system_audio_level);
            live.loopback_status = rec.as_ref().and_then(FfmpegRecorder::loopback_status);
            live.mic_audio_level = rec.as_ref().and_then(FfmpegRecorder::mic_audio_level);
        }
        if meter != Some(buffer) {
            let _ = up.send(Update::Buffer {
                seconds: buffer.0,
                target_seconds: settings.recorder.buffer_seconds,
                recording: buffer.1,
            });
            if buffer.0 == settings.recorder.buffer_seconds
                && meter.map(|(sec, _)| sec) != Some(settings.recorder.buffer_seconds)
            {
                status(
                    &up,
                    format!(
                        "Ready to save the last {} seconds.",
                        settings.recorder.buffer_seconds
                    ),
                );
            } else if !pause_unconfirmed
                && buffer.0 < settings.recorder.buffer_seconds
                && meter.is_some_and(|(sec, _)| sec >= settings.recorder.buffer_seconds)
            {
                status(
                    &up,
                    if buffer.1 {
                        "Replay buffer refilling after interruption."
                    } else {
                        "Replay buffer is not ready."
                    },
                );
            }
            meter = Some(buffer);
        }
        let cmd = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(cmd) => cmd,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match cmd {
            Record::Toggle(_pending) => {
                // A second click while stop is unconfirmed retries pause, never resumes.
                wanted = !wanted && !pause_unconfirmed;
                // A failed pause is not proof that the capture process stopped.
                let mut stopped = !wanted;
                if wanted {
                    if rec.is_none() {
                        rec = make_recorder(&paths, &settings).ok();
                    }
                    wait = Instant::now();
                } else if let Some(r) = rec.as_mut() {
                    match r.pause() {
                        Ok(()) => status(&up, "Replay buffer paused."),
                        Err(e) => {
                            stopped = false;
                            tracing::warn!(error=%e,"pause failed");
                            status(
                                &up,
                                "Pause not confirmed. Retrying; capture may still be active.",
                            )
                        }
                    }
                }
                if let Ok(mut live) = studio.live.lock() {
                    live.capture_quiescent = stopped;
                }
                pause_unconfirmed = !wanted && !stopped;
                let _ = up.send(Update::Paused(stopped));
            }
            Record::Clip(cfg, pending, game) => {
                if !wanted {
                    status(
                        &up,
                        if pause_unconfirmed {
                            "Pause not confirmed. Wait until capture stops."
                        } else {
                            "Buffer is paused. Resume it first."
                        },
                    );
                    continue;
                }
                status(
                    &up,
                    if cfg.drive.cloud_only {
                        "Staging clip for Google Drive..."
                    } else {
                        "Saving clip locally..."
                    },
                );
                let replay = match rec
                    .as_mut()
                    .context("recorder unavailable")
                    .and_then(FfmpegRecorder::prepare_clip)
                {
                    Ok(replay) => replay,
                    Err(e) => {
                        tracing::warn!(error=%e,"clip snapshot failed");
                        status(
                            &up,
                            "Clip not saved. Let the buffer fill; see local log if it persists.",
                        );
                        continue;
                    }
                };
                let paths = paths.clone();
                let export_up = up.clone();
                let clip_inspect = clip_inspect.clone();
                if let Err(e) = export.start(move || {
                    // Hold admission until publication and enqueue have completed.
                    let _pending = pending;
                    finish_export(replay, paths, cfg, export_up, game, clip_inspect);
                }) {
                    tracing::warn!(error=%e, "could not start clip exporter");
                    status(&up, "Clip export worker unavailable. Try again shortly.");
                }
            }
            Record::Reload(cfg, done) => {
                let old = serde_json::to_value(&settings.recorder);
                let new = serde_json::to_value(&cfg.recorder);
                let changed = match (old, new) {
                    (Ok(a), Ok(b)) => {
                        a != b
                            || settings.clips_dir != cfg.clips_dir
                            || settings.drive.cloud_only != cfg.drive.cloud_only
                            || settings.mute_desktop != cfg.mute_desktop
                            || settings.mute_mic != cfg.mute_mic
                    }
                    _ => true,
                };
                let mut reload = Ok(());
                if changed || rec.is_none() {
                    reload = (|| {
                        let mut replacement = make_recorder(&paths, &cfg)?;
                        if let Some(old) = rec.as_mut() {
                            old.pause()?;
                        }
                        if wanted {
                            if let Err(e) = replacement.start() {
                                if let Some(old) = rec.as_mut() {
                                    let _ = old.start();
                                }
                                return Err(if e.is::<buffer::DirectShowSelectionError>() {
                                    e
                                } else {
                                    e.context("couldn't begin replacement capture")
                                });
                            }
                        }
                        rec = Some(replacement);
                        Ok(())
                    })();
                }
                if reload.is_ok() {
                    settings = *cfg;
                }
                let _ = done.send(reload);
            }
        }
    }
    if let Some(r) = rec.as_mut() {
        let _ = r.pause();
    }
    // Stop capture first, then let the already-frozen clip finish cleanly.
    export.join();
}

async fn game_art_for(cache: PathBuf, game: game_detection::GameInfo) -> Option<PathBuf> {
    if let Some(artwork) = game_artwork::cached_artwork(&cache, &game.id) {
        return Some(artwork);
    }
    game_artwork::resolve_artwork(&cache, &game.art_key).await
}

async fn game_watch(paths: Paths, studio: Arc<ui_ipc::Bridge>, mut stop: watch::Receiver<bool>) {
    let mut detector = game_detection::Detector::default();
    let mut previous: Option<game_detection::GameInfo> = None;
    let mut artwork_task: Option<tokio::task::JoinHandle<Option<PathBuf>>> = None;
    let cache = paths.local.clone();
    let mut last_attempt = Instant::now();
    let mut last_override_revision = game_artwork::override_revision();
    let mut output_task: Option<
        tokio::task::JoinHandle<anyhow::Result<Vec<audio_devices::RenderDevice>>>,
    > = None;
    let mut last_outputs = None;
    loop {
        if *stop.borrow() {
            break;
        }
        // Enumeration stays off the async UI and recording threads. Poll only while
        // a real dashboard is open, once every ten seconds.
        if studio.active()
            && output_task.is_none()
            && last_outputs.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(10))
        {
            output_task = Some(tokio::task::spawn_blocking(
                audio_devices::enumerate_render_devices,
            ));
            last_outputs = Some(Instant::now());
        }
        if output_task.as_ref().is_some_and(|task| task.is_finished()) {
            if let Some(task) = output_task.take() {
                if let Ok(Ok(devices)) = task.await {
                    let rows = devices
                        .into_iter()
                        .map(|d| {
                            let label = if d.is_default {
                                format!("{} (Windows default)", d.name)
                            } else {
                                d.name
                            };
                            (d.id, label)
                        })
                        .collect();
                    if let Ok(mut live) = studio.live.lock() {
                        live.audio_outputs = rows;
                    }
                }
            }
        }
        // File metadata recognition is synchronous but bounded; keep it off the
        // async executor used by the dashboard and upload worker.
        let icon_cache = cache.clone();
        let detected = tokio::task::spawn_blocking(move || {
            let game = detector.poll();
            let icon = detector.icon_for_current(&icon_cache);
            let suggestion = detector.suggested_window();
            (detector, game, icon, suggestion)
        })
        .await;
        let (game, icon, suggestion) = match detected {
            Ok((next, game, icon, suggestion)) => {
                detector = next;
                (game, icon, suggestion)
            }
            Err(_) => {
                detector = game_detection::Detector::default();
                (game_detection::GameInfo::default(), None, None)
            }
        };
        let revision = game_artwork::override_revision();
        let overrides_changed = revision != last_override_revision;
        last_override_revision = revision;
        if let Ok(mut live) = studio.live.lock() {
            live.remember_game(Instant::now(), &game);
            live.game_icon = icon;
            live.detected_window = suggestion;
        }
        if previous.as_ref() != Some(&game) || overrides_changed {
            if let Some(task) = artwork_task.take() {
                task.abort();
            }
            let artwork = game_artwork::cached_artwork(&cache, &game.id)
                .or_else(|| game_artwork::cached_artwork(&cache, &game.art_key));
            if let Ok(mut live) = studio.live.lock() {
                live.game = game.clone();
                live.game_artwork = artwork;
            }
            previous = Some(game.clone());
            artwork_task = Some(tokio::spawn(game_art_for(cache.clone(), game.clone())));
            last_attempt = Instant::now();
        } else if artwork_task.is_none() && last_attempt.elapsed() >= Duration::from_secs(60) {
            // Periodic cache/override refresh; the artwork module itself deduplicates downloads.
            artwork_task = Some(tokio::spawn(game_art_for(cache.clone(), game.clone())));
            last_attempt = Instant::now();
        }
        if artwork_task.as_ref().is_some_and(|task| task.is_finished()) {
            if let Some(task) = artwork_task.take() {
                let artwork = task.await.unwrap_or_default();
                if let Ok(mut live) = studio.live.lock() {
                    if live.game == game {
                        live.game_artwork = artwork;
                    }
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            changed = stop.changed() => if changed.is_err() || *stop.borrow() { break }
        }
    }
    if let Some(task) = artwork_task {
        task.abort();
    }
}

async fn picker(paths: &Paths) -> Result<()> {
    let cfg = paths.load_or_create()?;
    let (keys, drive) = queue::client(&cfg, paths)?;

    if let Some(folder) = drive_folders::browse(&drive).await? {
        let live = paths.load()?;
        if live.drive.credentials()?.profile != keys.profile {
            bail!("OAuth configuration changed while the picker was open")
        }
        let session = drive.session_id()?.context("Connect Drive first.")?;
        paths.save_destination(&folder.id, &folder.name, session)?;
        println!("Saved destination: {}", folder.name);
    }
    Ok(())
}

fn drive_mode(cfg: &Config, paths: &Paths) -> String {
    if ui_ipc::require_private_cloud_profile(paths).is_err() {
        return "Local only - private Windows profile required".into();
    }
    if !cfg.drive.auto_upload {
        return "Local only".into();
    }
    if queue::client(cfg, paths)
        .ok()
        .and_then(|(_, d)| d.session_id().ok().flatten())
        .and_then(|session| cfg.drive.destination_for_session(session).ok())
        .is_none()
    {
        return "Connect and choose a destination".into();
    }
    match cfg.drive.credentials() {
        Ok(creds) if paths.auth(&creds).is_file() => {
            "Upload enabled - existing Drive permissions apply".into()
        }
        _ => "Drive sign-in needed".into(),
    }
}

/// Revalidate the actual Drive authorization and the selected folder when enabling
/// cloud-only storage (or changing its route). A later outage must not prevent
/// staging captures or disable the already selected preference silently.
async fn authorize_cloud_only_change(paths: &Paths, old: &Config, next: &Config) -> Result<()> {
    if !next.drive.cloud_only
        || (old.drive.cloud_only
            && old.drive.folder_id == next.drive.folder_id
            && old.drive.folder_owner_session == next.drive.folder_owner_session)
    {
        return Ok(());
    }
    anyhow::ensure!(
        next.drive.auto_upload,
        "Google Drive-only requires automatic upload."
    );
    let (_, drive) =
        queue::client(next, paths).context("Connect a private Google Drive account first.")?;
    let session = drive
        .session_id()?
        .context("Connect Google Drive before enabling Drive-only storage.")?;
    let folder = next.drive.destination_for_session(session)?;
    let drive = drive.bind_session(session)?;
    drive
        .require_non_public_destination(&folder)
        .await
        .context("Could not verify the selected Drive destination; existing storage mode kept.")?;
    catalog::staging_dir(paths)?;
    Ok(())
}

async fn reload(
    paths: &Paths,
    tx: &mpsc::SyncSender<Record>,
    cfg: &watch::Sender<Config>,
    up: &mpsc::Sender<Update>,
) -> Result<()> {
    let next = paths.load()?;
    let old = cfg.borrow().clone();
    authorize_cloud_only_change(paths, &old, &next).await?;
    let hotkey = next.hotkey != old.hotkey;
    if hotkey {
        check_hotkey(up, &next.hotkey).await?;
    }
    let result = async {
        let (reply, rx) = oneshot::channel();
        tx.try_send(Record::Reload(Box::new(next.clone()), reply))
            .map_err(|_| anyhow!("recorder is busy; try reload again"))?;
        rx.await.context("recorder stopped")??;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(e) = result {
        if hotkey {
            if let Err(rollback) = check_hotkey(up, &old.hotkey).await {
                return Err(anyhow!("Configuration reload failed: {e}; could not restore the previous hotkey: {rollback}. Check the active shortcut and restart RustyClip."));
            }
        }
        return Err(e);
    }
    let _ = up.send(Update::Destination(next.drive.label()));
    let _ = up.send(Update::Drive(drive_mode(&next, paths)));
    cfg.send_replace(next);
    Ok(())
}
fn open_local(p: PathBuf) -> Result<()> {
    open::that_detached(p).context("couldn't open requested path")
}

async fn supervise(
    paths: Paths,
    mut actions: async_mpsc::UnboundedReceiver<Action>,
    action_tx: async_mpsc::UnboundedSender<Action>,
    record: mpsc::SyncSender<Record>,
    cfg: watch::Sender<Config>,
    up: mpsc::Sender<Update>,
    shutdown: watch::Sender<bool>,
    studio: Arc<ui_ipc::Bridge>,
) {
    let mut drive_ui: Option<tokio::task::JoinHandle<()>> = None;
    let clip_pending = studio.clip_pending.clone();
    while let Some(action) = actions.recv().await {
        let current = cfg.borrow().clone();
        let result = match action {
            Action::Quit => break,
            Action::ShowStudio => studio.launch().or_else(|e| {
                tracing::warn!(error=%e,"studio launch failed; opening basic dashboard");
                let _ = up.send(Update::ShowLegacy);
                Ok(())
            }),
            Action::ShowLegacy => {
                let _ = up.send(Update::ShowLegacy);
                Ok(())
            }
            Action::ApplyHotkey(requested) => {
                let requested = requested.trim().to_owned();
                let result = apply_hotkey(&paths, &cfg, &up, &requested).await;
                let message = match &result {
                    Ok(()) => format!("Hotkey active: {requested}"),
                    Err(error) => error.to_string(),
                };
                studio.event(&ui_model::AppEvent::HotkeySaved {
                    requested,
                    success: result.is_ok(),
                    message: message.clone(),
                });
                status(&up, message);
                Ok(())
            }
            Action::ApplyStudio(next) => {
                let result = if studio.live.lock().is_ok_and(|l| l.auth_busy) {
                    Err(anyhow!(
                        "Wait for Google Drive setup to finish before saving settings."
                    ))
                } else if clip_pending.load(Ordering::Acquire) {
                    Err(anyhow!(
                        "Wait until your clip finishes saving before changing settings."
                    ))
                } else {
                    apply_studio_settings(&paths, &record, &cfg, &up, next).await
                };
                let message = match &result {
                    Ok(()) => "Settings saved.".into(),
                    Err(e) => e.to_string(),
                };
                studio.event(&ui_model::AppEvent::SettingsSaved(result.is_ok(), message));
                result
            }
            Action::Clip => PendingClip::acquire(&clip_pending)
                .context("A clip is already saving. Try again shortly.")
                .and_then(|pending| {
                    if studio.live.lock().is_ok_and(|l| l.auth_busy) {
                        bail!("Wait for Google Drive setup to finish before saving a clip.");
                    }
                    let game = if current.recorder.capture_window_title.is_some() {
                        game_detection::GameInfo {
                            id: "window-capture".into(),
                            title: "Window capture".into(),
                            art_key: String::new(),
                        }
                    } else {
                        studio
                            .live
                            .lock()
                            .map(|l| l.replay_game(Instant::now(), current.recorder.buffer_seconds))
                            .unwrap_or_default()
                    };
                    record
                        .try_send(Record::Clip(Box::new(current), pending, game))
                        .map_err(|_| anyhow!("Recorder is busy. Try again shortly."))
                }),
            Action::TogglePause => {
                let live = studio.live.lock();
                if !live.as_ref().is_ok_and(|l| !l.auth_busy) {
                    Err(anyhow!(
                        "Finish Google Drive setup before changing the recording buffer."
                    ))
                } else {
                    // Reserve while holding the same lock used by begin_auth.
                    PendingClip::acquire(&studio.toggle_pending)
                        .context("Pause/resume is already pending.")
                        .and_then(|pending| {
                            record
                                .try_send(Record::Toggle(pending))
                                .map_err(|_| anyhow!("Recorder is busy. Try again shortly."))
                        })
                }
            }
            Action::OpenConfig => Command::new("notepad.exe")
                .arg(&paths.config)
                .spawn()
                .map(|_| ())
                .context("could not open config in Notepad"),
            Action::OpenClips => {
                let p = paths.clips(&current);
                fs::create_dir_all(&p)
                    .context("can't create the clips folder")
                    .and_then(|_| open_local(p))
            }
            Action::OpenLastLink => queue::last_link(&paths)
                .and_then(|link| open::that_detached(link).context("browser could not open")),
            Action::Reload if clip_pending.load(Ordering::Acquire) => Err(anyhow!(
                "Wait for the clip to finish saving before reloading configuration."
            )),
            Action::Reload => match reload(&paths, &record, &cfg, &up).await {
                Ok(()) => {
                    status(&up, "Config reloaded.");
                    Ok(())
                }
                Err(e) => {
                    tracing::warn!(error=%e,"config reload rejected");
                    Err(anyhow!("Reload rejected; prior config kept. See log."))
                }
            },
            Action::HotkeyRejected(msg) => {
                tracing::warn!(message=%msg,"hotkey unavailable");
                Ok(())
            }
            Action::CancelDriveSignIn => {
                if studio.auth_can_cancel() {
                    if let Some(task) = drive_ui.take() {
                        task.abort();
                        let _ = task.await;
                    }
                    studio.finish_auth(
                        "Cancellation requested. Check your connection status; local clips are unchanged.",
                    );
                    status(&up, "Google Drive sign-in cancelled.");
                }
                Ok(())
            }
            action @ (Action::ConnectDrive
            | Action::PickFolder
            | Action::PickGoogleFolder
            | Action::SwitchGoogleAccount
            | Action::DisconnectGoogle
            | Action::CreateRustyClipFolder) => {
                let cancellable = !matches!(
                    action,
                    Action::DisconnectGoogle | Action::CreateRustyClipFolder
                );
                if !matches!(action, Action::DisconnectGoogle) && !studio.capture_allows_auth() {
                    Err(anyhow!("Pause the replay buffer before opening Google Drive setup to keep account information out of recordings."))
                } else if clip_pending.load(Ordering::Acquire) {
                    Err(anyhow!("Wait until your clip finishes saving before changing Google Drive setup."))
                } else if drive_ui.as_ref().is_some_and(|j| !j.is_finished()) ||
                    !studio.begin_auth(cancellable, !matches!(action, Action::DisconnectGoogle), "Connecting securely to Google Drive. Complete any prompts in your default browser.") {
                    Err(anyhow!("Google Drive setup is already open."))
                } else {
                    let p = paths.clone();
                    let u = up.clone();
                    let tx = action_tx.clone();
                    let bridge = studio.clone();
                    drive_ui = Some(tokio::spawn(async move {
                        let current = p.load().unwrap_or(current);
                        let result: Result<&str> = async {
                            let disconnect = matches!(action, Action::DisconnectGoogle);
                            if ui_ipc::require_private_cloud_profile(&p).is_err() {
                                if disconnect { p.clear_drive_route()?; let _ = tx.send(Action::Reload); return Ok("Upload disabled. To revoke access, manage the app in your Google Account."); }
                                return Ok("Google Drive requires a private Windows user profile. Close this portable profile and launch RustyClip normally; local recording stays available.");
                            }
                            let (keys, drive) = match queue::client(&current, &p) {
                                Ok(pair) => pair,
                                Err(e) if disconnect => {
                                    p.clear_drive_route()?;
                                    let _ = tx.send(Action::Reload);
                                    return Err(e);
                                }
                                Err(_) => return Ok("Google sign-in is unavailable in this build. Local recording still works. Developer OAuth setup is in Advanced."),
                            };
                            match action {
                                Action::DisconnectGoogle => {
                                    p.clear_drive_route()?;
                                    let _ = tx.send(Action::Reload);
                                    match drive.disconnect().await {
                                        Ok(()) => Ok("Google Drive disconnected and authorization revoked. Local clips kept."),
                                        Err(_) => Ok("Upload disabled. Google revocation could not be confirmed; check Google Account permissions."),
                                    }
                                }
                                Action::SwitchGoogleAccount => {
                                    drive.switch_account().await?;
                                    p.clear_drive_route()?;
                                    let _ = tx.send(Action::Reload);
                                    Ok("Account switched. Choose its upload destination again.")
                                }
                                Action::CreateRustyClipFolder | Action::PickGoogleFolder | Action::PickFolder => {
                                    let session = drive.session_id()?.context("Connect Drive first.")?;
                                    let folder = if matches!(action, Action::CreateRustyClipFolder) {
                                        Some(drive_folders::resolve_subfolder(&drive, "root", "RustyClip").await?)
                                    } else {
                                        drive_folders::pick_existing_folder(&drive).await?
                                    };
                                    let Some(folder) = folder else { return Ok("Folder selection cancelled. Destination unchanged."); };
                                    let live = p.load()?;
                                    if live.drive.credentials()?.profile != keys.profile || drive.session_id()? != Some(session) {
                                        bail!("Google Drive authorization changed during folder selection.");
                                    }
                                    p.save_destination(&folder.id, &folder.name, session)?;
                                    let _ = tx.send(Action::Reload);
                                    Ok("Google Drive destination saved.")
                                }
                                _ => {
                                    drive.sign_in().await?;
                                    let _ = u.send(Update::Drive(drive_mode(&current, &p)));
                                    Ok("Google Drive connected. Choose an upload destination.")
                                }
                            }
                        }.await;
                        let message = match &result { Ok(s) => *s, Err(e) => uploader::sign_in_message(e) };
                        bridge.finish_auth(message);
                        status(&u, message);
                    }));
                    Ok(())
                }
            }
        };
        if let Err(e) = result {
            status(&up, e.to_string());
        }
    }
    let _ = up.send(Update::Exit);
    shutdown.send_replace(true);
    if let Some(job) = drive_ui {
        job.abort();
    }
}

fn doctor(paths: &Paths, cfg: &Config) -> Result<()> {
    dependency_setup::verify_for_cli(&cfg.recorder)?;
    for (p, flag) in [
        (&cfg.recorder.ffmpeg_path, "-version"),
        (&cfg.recorder.ffprobe_path, "-version"),
    ] {
        let r = Command::new(p)
            .arg(flag)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .with_context(|| format!("couldn't launch {}", p.display()))?;
        if !r.status.success() {
            bail!("{} did not respond", p.display())
        }
        println!(
            "{}",
            String::from_utf8_lossy(&r.stdout)
                .lines()
                .next()
                .unwrap_or_default()
        );
    }
    println!("Config OK. Clips folder: {}", paths.clips(cfg).display());
    println!(
        "Drive auto-upload: {}; anyone-with-link: {}; Drive-only new clips: {}",
        cfg.drive.auto_upload, cfg.drive.anyone_with_link, cfg.drive.cloud_only
    );
    Ok(())
}

fn run(cli: Option<&str>) -> Result<()> {
    if cli == Some("--preview-ui") {
        return tray_hotkey::preview_dashboard();
    }
    let paths = Paths::discover()?;
    // Own the tray mutex before modifying the profile, including config recovery.
    let gui = cli.is_none() || cli == Some("--tray-only");
    let _instance = if gui {
        match primary_instance() {
            Ok(guard) => Some(guard),
            Err(_) if tray_hotkey::signal_dashboard() => return Ok(()),
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    if env::var_os("RIMFALL_CLIP_HOME").is_none() {
        ui_ipc::prepare_private_default_profile()?;
    }
    let (cfg, config_repaired) = if gui {
        paths.load_for_startup()?
    } else {
        (paths.load_or_create()?, false)
    };
    if gui && !dependency_setup::prepare_for_gui(&cfg.recorder)? {
        return Ok(());
    }
    start_log(&paths)?;
    if config_repaired {
        tracing::warn!("invalid config preserved as a backup; safe paused defaults restored");
    }
    if let Some(arg) = cli.filter(|s| *s != "--tray-only") {
        match arg {
            "--doctor" => return doctor(&paths, &cfg),
            "--pick-folder" => {
                return tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(picker(&paths))
            }
            "--test-capture" => {
                dependency_setup::verify_for_cli(&cfg.recorder)?;
                let _instance = primary_instance()?;
                anyhow::ensure!(
                    !cfg.drive.cloud_only,
                    "Use an isolated local-first test profile; this command creates a local MP4."
                );
                let mut rec = make_recorder(&paths, &cfg)?;
                rec.start()?;
                println!(
                    "Testing local replay capture until the configured buffer fills (no upload)."
                );
                let required = cfg.recorder.buffer_seconds;
                let deadline = Instant::now() + Duration::from_secs(u64::from(required) + 60);
                while u32::from(rec.buffered_seconds()) < required {
                    if Instant::now() >= deadline {
                        let _ = rec.pause();
                        bail!("capture did not fill the replay buffer within the test deadline");
                    }
                    if !rec.is_running() {
                        rec.start()?;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
                let clip = rec.clip();
                let _ = rec.pause();
                println!("{}", clip?.display());
                return Ok(());
            }
            _ => bail!("Usage: rimfall-clip [--doctor | --test-capture | --pick-folder]"),
        }
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (atx, arx) = async_mpsc::unbounded_channel();
    let (utx, urx) = mpsc::channel();
    let studio = Arc::new(ui_ipc::Bridge::new(paths.clone())?);
    let (rtx, rrx) = mpsc::sync_channel(3);
    let (cfg_tx, cfg_rx) = watch::channel(cfg.clone());
    let (stop_tx, stop_rx) = watch::channel(false);
    let (clip_inspect, mut clip_inspect_rx) = tokio::sync::mpsc::channel::<(Config, String)>(8);
    let inspect_paths = paths.clone();
    let mut inspect_stop = stop_rx.clone();
    rt.spawn(async move {
        loop {
            tokio::select! {
                biased;
                changed = inspect_stop.changed() => { if changed.is_err() || *inspect_stop.borrow() { break; } }
                next = clip_inspect_rx.recv() => {
                    let Some((cfg, id)) = next else { break; };
                    if let Err(e) = catalog::inspect(&inspect_paths, &cfg, &id).await {
                        tracing::debug!(error=%e, "clip metadata unavailable; Studio can retry");
                    }
                }
            }
        }
    });
    let rec_paths = paths.clone();
    let rec_cfg = cfg.clone();
    let rec_status = utx.clone();
    let rec_studio = studio.clone();
    let capture = thread::Builder::new()
        .name("rimfall-capture".into())
        .spawn(move || {
            record_worker(
                rec_paths,
                rec_cfg,
                rrx,
                rec_status,
                rec_studio,
                clip_inspect,
            )
        })?;
    let _ = utx.send(Update::Destination(cfg.drive.label()));
    let _ = utx.send(Update::Drive(drive_mode(&cfg, &paths)));
    let _ = utx.send(Update::Paused(!cfg.start_buffer_on_launch));
    if config_repaired {
        status(
            &utx,
            "Invalid config backed up. Safe paused defaults restored; review Settings.",
        );
    }
    let bg = rt.spawn(queue::work(
        paths.clone(),
        cfg_rx.clone(),
        stop_rx.clone(),
        utx.clone(),
    ));
    let games = rt.spawn(game_watch(paths.clone(), studio.clone(), stop_rx.clone()));
    let ui_bg = rt.spawn(studio_service::work(
        paths.clone(),
        cfg_rx,
        stop_rx,
        atx.clone(),
        studio.clone(),
    ));
    let ctl = rt.spawn(supervise(
        paths,
        arx,
        atx.clone(),
        rtx,
        cfg_tx,
        utx,
        stop_tx,
        studio.clone(),
    ));
    if cli != Some("--tray-only") {
        let _ = atx.send(Action::ShowStudio);
    }
    let ui = tray_hotkey::run_with_studio(&cfg.hotkey, atx.clone(), urx, Some(studio.clone()));
    let _ = atx.send(Action::Quit);
    let _ = rt.block_on(ctl);
    bg.abort();
    ui_bg.abort();
    games.abort();
    studio.shutdown();
    let _ = capture.join();
    // A folder-picker process is independent and may be open on user input.
    rt.shutdown_timeout(Duration::from_millis(300));
    ui
}
fn main() {
    let mode = env::args().nth(1);
    if mode.as_deref() == Some("--setup-media") {
        match dependency_setup::setup_gui() {
            Ok(true) => std::process::exit(0),
            Ok(false) => std::process::exit(2),
            Err(e) => {
                let msg = wide(&e.to_string());
                let title = wide("RustyClip media setup");
                unsafe {
                    MessageBoxW(
                        std::ptr::null_mut(),
                        msg.as_ptr(),
                        title.as_ptr(),
                        MB_OK | MB_ICONERROR,
                    );
                }
                std::process::exit(1);
            }
        }
    }
    if mode.as_deref() == Some("--studio") {
        let result = env::args()
            .nth(2)
            .context("missing studio session")
            .and_then(|token| {
                let p = Paths::discover()?;
                ui::run(ui_ipc::private_base(&p)?, token)
            });
        if let Err(e) = result {
            let msg = wide(&e.to_string());
            let title = wide("RustyClip Studio");
            unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    msg.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONERROR,
                );
            }
            std::process::exit(1);
        }
        return;
    }
    if mode.is_some() && !matches!(mode.as_deref(), Some("--preview-ui" | "--tray-only")) {
        console();
    }
    if let Err(e) = run(mode.as_deref()) {
        if mode.is_some() && !matches!(mode.as_deref(), Some("--preview-ui" | "--tray-only")) {
            eprintln!("{e}");
        } else {
            let msg = wide(&e.to_string());
            let title = wide("RustyClip");
            unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    msg.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONERROR,
                )
            };
        }
        std::process::exit(1)
    }
}

fn set_launch_at_login(enable: bool) -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER,
            KEY_SET_VALUE, REG_SZ,
        },
    };
    if env::var_os("RIMFALL_CLIP_HOME").is_some() {
        bail!("Startup changes are not allowed in an isolated profile.")
    }
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = wide("Rimfall Clip");
    let exe = env::current_exe()?;
    let data = wide(&format!("\"{}\" --tray-only", exe.display()));
    let mut handle = std::ptr::null_mut();
    let result = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut handle,
        )
    };
    if result != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(result as i32))
            .context("could not update Windows startup");
    }
    let result = unsafe {
        let r = if enable {
            RegSetValueExW(
                handle,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(handle, name.as_ptr())
        };
        RegCloseKey(handle);
        r
    };
    if result != ERROR_SUCCESS && !(result == ERROR_FILE_NOT_FOUND && !enable) {
        return Err(std::io::Error::from_raw_os_error(result as i32))
            .context("could not update Windows startup");
    }
    Ok(())
}
async fn check_hotkey(up: &mpsc::Sender<Update>, wanted: &str) -> Result<()> {
    let (ret, ack) = mpsc::channel();
    up.send(Update::CheckHotkey(wanted.to_owned(), ret))
        .context("tray is shutting down")?;
    tokio::task::spawn_blocking(move || ack.recv_timeout(Duration::from_secs(3)))
        .await?
        .context("hotkey confirmation timed out")?
        .map_err(|msg| anyhow!("Hotkey conflict. Your previous key is still active. {msg}"))
}
/// A shortcut update never restarts the recorder or waits on clip export.
async fn apply_hotkey(
    paths: &Paths,
    cfg: &watch::Sender<Config>,
    up: &mpsc::Sender<Update>,
    requested: &str,
) -> Result<()> {
    anyhow::ensure!(
        requested.len() <= 80 && requested.parse::<global_hotkey::hotkey::HotKey>().is_ok(),
        "Invalid clip hotkey"
    );
    let old = cfg.borrow().hotkey.clone();
    check_hotkey(up, requested).await?;
    if let Err(error) = paths.save_hotkey(requested) {
        return match check_hotkey(up, &old).await {
            Ok(()) => Err(error.context("Could not save hotkey; previous shortcut restored")),
            Err(rollback) => Err(anyhow!(
                "Could not save hotkey or restore the previous shortcut. Check the active hotkey. {error}; {rollback}"
            )),
        };
    }
    cfg.send_modify(|current| current.hotkey = requested.to_owned());
    Ok(())
}

async fn apply_studio_settings(
    paths: &Paths,
    record: &mpsc::SyncSender<Record>,
    cfg: &watch::Sender<Config>,
    up: &mpsc::Sender<Update>,
    ui: ui_model::SettingsData,
) -> Result<()> {
    let old = cfg.borrow().clone();
    let next = old.with_ui(ui, paths)?;
    authorize_cloud_only_change(paths, &old, &next).await?;
    let hotkey = next.hotkey != old.hotkey;
    if hotkey {
        check_hotkey(up, &next.hotkey).await?;
    }
    let startup = old.start_with_windows != next.start_with_windows;
    let mut changed_startup = false;
    let mut changed_recording = false;
    let result = async {
        if startup {
            set_launch_at_login(next.start_with_windows)?;
            changed_startup = true;
        }
        let (ret, ack) = oneshot::channel();
        record
            .try_send(Record::Reload(Box::new(next.clone()), ret))
            .map_err(|_| anyhow!("Recorder is busy; apply again after the clip saves."))?;
        ack.await.context("Recorder stopped")??;
        changed_recording = true;
        paths.save_ui_settings(&next)?;
        let _ = up.send(Update::Drive(drive_mode(&next, paths)));
        cfg.send_replace(next);
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(original) = result {
        let mut failures = Vec::new();
        if changed_recording {
            if let Err(e) = restore_recording_settings(record, old.clone()).await {
                failures.push(format!("recorder: {e}"));
            }
        }
        if changed_startup {
            if let Err(e) = set_launch_at_login(old.start_with_windows) {
                failures.push(format!("Windows startup: {e}"));
            }
        }
        if hotkey {
            if let Err(e) = check_hotkey(up, &old.hotkey).await {
                failures.push(format!("hotkey: {e}"));
            }
        }
        if !failures.is_empty() {
            let details = failures.join("; ");
            tracing::error!(%details, "settings rollback incomplete");
            return Err(anyhow!("Settings were not saved: {original}. Could not fully restore the previous live state ({details}). Quit and restart RustyClip before capturing another clip."));
        }
        return Err(original.context("Settings were not saved; previous live settings restored"));
    }
    Ok(())
}

/// The recorder acknowledges restoration only after successfully applying the old options.
/// A full channel is unlikely after Reload's reply, but allow a bounded retry instead of
/// silently dropping rollback. Never queue a restore after returning a timeout.
async fn restore_recording_settings(record: &mpsc::SyncSender<Record>, old: Config) -> Result<()> {
    let (ret, ack) = oneshot::channel();
    let mut command = Record::Reload(Box::new(old), ret);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match record.try_send(command) {
            Ok(()) => break,
            Err(mpsc::TrySendError::Disconnected(_)) => bail!("Recorder stopped"),
            Err(mpsc::TrySendError::Full(pending)) => {
                if Instant::now() >= deadline {
                    bail!("Recorder remained busy during rollback");
                }
                command = pending;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
    ack.await
        .context("Recorder stopped before acknowledging rollback")??;
    Ok(())
}

#[cfg(test)]
mod architecture_tests {
    use super::*;
    #[test]
    fn simultaneous_clip_requests_are_rejected_until_guard_releases() {
        let gate = Arc::new(AtomicBool::new(false));
        let admitted = PendingClip::acquire(&gate);
        assert!(admitted.is_some());
        assert!(PendingClip::acquire(&gate).is_none());
        drop(admitted);
        assert!(PendingClip::acquire(&gate).is_some());
    }
    #[test]
    fn blocked_export_does_not_block_capture_commands_or_admit_second_export() -> Result<()> {
        let gate = Arc::new(AtomicBool::new(false));
        let pending = PendingClip::acquire(&gate).unwrap();
        let mut export = ClipExportWorker::default();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        export.start(move || {
            let _pending = pending;
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        })?;
        entered_rx.recv_timeout(Duration::from_secs(2))?;
        // Simulate the capture-worker servicing a pause/control message while the
        // export is still blocked. Polling finished workers must never join early.
        export.reap_finished();
        assert!(PendingClip::acquire(&gate).is_none());
        assert!(export.start(|| {}).is_err());
        release_tx.send(())?;
        export.join();
        assert!(PendingClip::acquire(&gate).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn rollback_requires_successful_recorder_acknowledgement() -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            if let Ok(Record::Reload(_, ack)) = rx.recv() {
                let _ = ack.send(Err(anyhow!("fixture restoration refused")));
            }
        });
        let failure = restore_recording_settings(&tx, Config::default()).await;
        assert!(failure
            .unwrap_err()
            .to_string()
            .contains("fixture restoration refused"));
        worker.join().unwrap();
        assert!(restore_recording_settings(&tx, Config::default())
            .await
            .is_err());
        Ok(())
    }
    #[test]
    fn log_rotates_at_boundary() -> Result<()> {
        use std::io::Write;
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("test.log");
        let mut writer = RotatingLog::open(path.clone())?;
        writer.write_all(&vec![b'a'; RotatingLog::LIMIT as usize])?;
        writer.write_all(b"new")?;
        writer.flush()?;
        assert_eq!(
            fs::metadata(path.with_extension("log.1"))?.len(),
            RotatingLog::LIMIT
        );
        assert_eq!(fs::read(path)?, b"new");
        Ok(())
    }
}
