/** Pinned FFmpeg provisioning. The app does not redistribute FFmpeg.
 * On first use it obtains the original vendor ZIP, after explicit user consent.
 * All network and archive bytes are treated as untrusted until their pinned
 * SHA-256 and exact sizes have been checked. No global installation or PATH
 * modifications are performed.
 */
use crate::buffer::RecorderOptions;
use anyhow::{anyhow, bail, ensure, Context, Result};
use eframe::egui;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufReader, Read, Write},
    os::windows::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::{Duration, Instant},
};

const ARCHIVE_NAME: &str = "ffmpeg-9.1-essentials_build";
const DOWNLOAD_URL: &str =
    "https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip";
const ARCHIVE_BYTES: u64 = 119_467_219;
const ARCHIVE_SHA: &str = "b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const REPARSE_POINT: u32 = 0x400;
const FILES: [(&str, u64, &str); 4] = [
    (
        "bin/ffmpeg.exe",
        110_590_976,
        "ed8f66cb877087a96f5bbb40a2944f0e764f2ad8870d5cb647360d912e62bc07",
    ),
    (
        "bin/ffprobe.exe",
        110_374_912,
        "df0199f606faa88e9ad192732a7c3987acfb647663534c297772e17730611a08",
    ),
    (
        "bin/ffplay.exe",
        112_080_896,
        "b548206c6ecfef75675816c04eda3ca7414dea31ce02ddfc016fd804e0c6a897",
    ),
    (
        "LICENSE",
        35_147,
        "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903",
    ),
];

fn private_parent() -> Result<PathBuf> {
    Ok(crate::ui_ipc::known_local_appdata()?.join("RustyClip-Media"))
}

fn managed_dir() -> Result<PathBuf> {
    Ok(private_parent()?.join(ARCHIVE_NAME))
}

fn plain_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && m.file_attributes() & REPARSE_POINT == 0)
}
fn plain_file(p: &Path, size: u64) -> bool {
    fs::symlink_metadata(p)
        .is_ok_and(|m| m.is_file() && m.file_attributes() & REPARSE_POINT == 0 && m.len() == size)
}
fn digest(p: &Path) -> Result<String> {
    let mut f = BufReader::new(File::open(p)?);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn check_file(p: &Path, size: u64, expected: &str) -> Result<()> {
    ensure!(
        plain_file(p, size),
        "A media component is missing or has an invalid size or file type."
    );
    ensure!(
        digest(p)? == expected,
        "A media component failed SHA-256 verification."
    );
    Ok(())
}

fn bundle_ok(dir: &Path) -> bool {
    let Some(parent) = dir.parent() else {
        return false;
    };
    if !plain_dir(parent) || !plain_dir(dir) || !plain_dir(&dir.join("bin")) {
        return false;
    }
    FILES
        .iter()
        .all(|(rel, size, hash)| check_file(&dir.join(rel), *size, hash).is_ok())
}

/// Older local-only installs may already possess exactly these official tools.
/// Reuse only an exact verified byte-for-byte match in the old sibling Tools
/// directory, never executable names discovered by the PATH search.
fn legacy_tools() -> Option<&'static PathBuf> {
    static TOOLS: OnceLock<Option<PathBuf>> = OnceLock::new();
    TOOLS
        .get_or_init(|| {
            if std::env::var_os("RIMFALL_CLIP_HOME").is_none() {
                return None;
            }
            let exe = std::env::current_exe().ok()?;
            let app = exe.parent()?;
            if !app.file_name()?.to_str()?.eq_ignore_ascii_case("App") {
                return None;
            }
            let tools = app.parent()?.join("Tools");
            if !plain_dir(&tools) || crate::ui_ipc::verify_private_acl(&tools).is_err() {
                return None;
            }
            FILES
                .iter()
                .take(3)
                .all(|(rel, size, hash)| {
                    Path::new(rel).file_name().is_some_and(|name| {
                        let p = tools.join(name);
                        plain_file(&p, *size)
                            && crate::ui_ipc::verify_private_acl(&p).is_ok()
                            && check_file(&p, *size, hash).is_ok()
                    })
                })
                .then_some(tools)
        })
        .as_ref()
}

fn is_default(path: &Path, stem: &str) -> bool {
    path.as_os_str().to_str().is_some_and(|s| {
        s.eq_ignore_ascii_case(stem) || s.eq_ignore_ascii_case(&format!("{stem}.exe"))
    })
}

/// Validate configuration syntax without consulting the operating system.
/// Startup recovery must not overwrite valid settings if media-directory lookup fails.
pub fn validate_tool_paths(opts: &RecorderOptions) -> Result<()> {
    for (path, stem) in [
        (&opts.ffmpeg_path, "ffmpeg"),
        (&opts.ffprobe_path, "ffprobe"),
    ] {
        ensure!(
            is_default(path, stem) || path.is_absolute(),
            "Use an absolute custom {stem} executable path or the automatic default."
        );
    }
    Ok(())
}

/// Resolve only the app's documented automatic names, leaving explicit
/// absolute custom tool choices unchanged. Do not execute a PATH-discovered
/// program or an ambiguous custom relative path.
pub fn resolve_options(opts: &mut RecorderOptions) -> Result<()> {
    validate_tool_paths(opts)?;
    let needs_auto =
        is_default(&opts.ffmpeg_path, "ffmpeg") || is_default(&opts.ffprobe_path, "ffprobe");
    let automatic = if needs_auto {
        Some(match legacy_tools() {
            Some(dir) => dir.clone(),
            None => managed_dir()?.join("bin"),
        })
    } else {
        None
    };
    for (path, stem) in [
        (&mut opts.ffmpeg_path, "ffmpeg"),
        (&mut opts.ffprobe_path, "ffprobe"),
    ] {
        if is_default(path, stem) {
            *path = automatic
                .as_ref()
                .context("Automatic media location is unavailable")?
                .join(format!("{stem}.exe"));
        }
    }
    Ok(())
}

fn managed_bundle_ok(dir: &Path) -> bool {
    let Some(parent) = dir.parent() else {
        return false;
    };
    if !plain_dir(parent) || !plain_dir(dir) || !plain_dir(&dir.join("bin")) {
        return false;
    }
    if [parent.to_path_buf(), dir.to_path_buf(), dir.join("bin")]
        .iter()
        .any(|p| crate::ui_ipc::verify_private_acl(p).is_err())
    {
        return false;
    }
    FILES.iter().all(|(rel, size, hash)| {
        let p = dir.join(rel);
        plain_file(&p, *size)
            && crate::ui_ipc::verify_private_acl(&p).is_ok()
            && check_file(&p, *size, hash).is_ok()
    })
}

fn needs_managed(opts: &RecorderOptions, dir: &Path) -> bool {
    let bin = dir.join("bin");
    [&opts.ffmpeg_path, &opts.ffprobe_path]
        .iter()
        .any(|p| p.starts_with(&bin))
}

/// CLI diagnostics and capture never install/download tools implicitly.
pub fn verify_for_cli(opts: &RecorderOptions) -> Result<()> {
    if let Ok(dir) = managed_dir() {
        if needs_managed(opts, &dir) {
            ensure!(
                managed_bundle_ok(&dir),
                "Open RustyClip normally to complete verified media setup."
            );
        }
    }
    Ok(())
}

/// The tray starts only after verified automatic tools are ready. A separate
/// setup process hosts the cancellable UI; it cannot start recording or cloud.
pub fn prepare_for_gui(opts: &RecorderOptions) -> Result<bool> {
    let Ok(dir) = managed_dir() else {
        return Ok(true);
    };
    if !needs_managed(opts, &dir) {
        return Ok(true); // verified legacy install or deliberate custom paths
    }
    ensure_cache_parent(dir.parent().context("Missing media cache")?)?;
    if managed_bundle_ok(&dir) {
        return Ok(true);
    }
    let status = Command::new(std::env::current_exe()?)
        .arg("--setup-media")
        .status()
        .context("Could not open RustyClip's first-run media setup.")?;
    if status.code() == Some(2) {
        return Ok(false);
    }
    ensure!(
        status.success() && managed_bundle_ok(&dir),
        "Media setup did not complete. Launch RustyClip to retry."
    );
    Ok(true)
}

fn cancelled(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "Media setup cancelled.");
    Ok(())
}

fn allowed_https(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some(
                "github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
            )
        )
}

async fn download_archive(
    path: &Path,
    cancel: &AtomicBool,
    send: &mpsc::Sender<Progress>,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(900))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 4 || !allowed_https(attempt.url()) {
                attempt.error("Refused media download redirect")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|_| anyhow!("Could not prepare secure media download."))?;
    cancelled(cancel)?;
    let mut response = client
        .get(DOWNLOAD_URL)
        .send()
        .await
        .map_err(|_| {
            anyhow!(
                "Could not reach the official FFmpeg download. Check internet access and retry."
            )
        })?
        .error_for_status()
        .map_err(|_| anyhow!("Official FFmpeg download is unavailable. Retry later."))?;
    ensure!(
        allowed_https(response.url()),
        "Refused unofficial media download host."
    );
    if let Some(n) = response.content_length() {
        ensure!(
            n == ARCHIVE_BYTES,
            "The official archive size changed. RustyClip needs an updated media manifest."
        );
    }
    let mut file = OpenOptions::new().create_new(true).write(true).open(path)?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut last = Instant::now();
    loop {
        cancelled(cancel)?;
        let chunk = response
            .chunk()
            .await
            .map_err(|_| anyhow!("Media download was interrupted. Retry from setup."))?;
        let Some(chunk) = chunk else {
            break;
        };
        total = total
            .checked_add(chunk.len() as u64)
            .context("Media size overflow")?;
        ensure!(
            total <= ARCHIVE_BYTES,
            "Official archive exceeded the expected size."
        );
        file.write_all(&chunk)?;
        hasher.update(&chunk);
        if last.elapsed() > Duration::from_millis(100) {
            let _ = send.send(Progress::Bytes(total));
            last = Instant::now();
        }
    }
    ensure!(total == ARCHIVE_BYTES, "Media download was incomplete.");
    ensure!(
        format!("{:x}", hasher.finalize()) == ARCHIVE_SHA,
        "Official archive failed SHA-256 verification. Nothing was installed."
    );
    file.sync_all()?;
    cancelled(cancel)?;
    let _ = send.send(Progress::Bytes(total));
    Ok(())
}

fn system_tar() -> Result<PathBuf> {
    // GetSystemDirectoryW comes from kernel32 and is independent of PATH.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let mut buffer = vec![0u16; 32768];
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    ensure!(
        len > 0 && len < buffer.len(),
        "Windows system directory is unavailable."
    );
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    let tar = PathBuf::from(OsString::from_wide(&buffer[..len])).join("tar.exe");
    ensure!(tar.is_absolute() && fs::symlink_metadata(&tar).is_ok_and(|m| m.is_file() && m.file_attributes() & REPARSE_POINT == 0),
        "Windows' built-in archive extractor is unavailable. RustyClip requires a supported Windows 10/11 system.");
    Ok(tar)
}

fn extract_verified_archive(archive: &Path, stage: &Path, cancel: &AtomicBool) -> Result<PathBuf> {
    // Verify the exact on-disk bytes before running any extractor. Extraction
    // arguments contain only fixed allowlisted archive member names.
    check_file(archive, ARCHIVE_BYTES, ARCHIVE_SHA)?;
    cancelled(cancel)?;
    let mut cmd = Command::new(system_tar()?);
    cmd.arg("-xf").arg(archive).arg("-C").arg(stage);
    for (rel, _, _) in FILES {
        cmd.arg(format!("{ARCHIVE_NAME}/{rel}"));
    }
    let mut child = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(180);
    let status = loop {
        if cancel.load(Ordering::Acquire) || Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Media extraction was cancelled or timed out.");
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.into());
            }
        }
    };
    ensure!(
        status.success(),
        "Windows could not extract the verified FFmpeg archive."
    );
    let payload = stage.join(ARCHIVE_NAME);
    ensure!(
        bundle_ok(&payload),
        "Extracted media components failed verification."
    );
    Ok(payload)
}

fn ensure_cache_parent(parent: &Path) -> Result<()> {
    let base = crate::ui_ipc::known_local_appdata()?;
    ensure!(
        parent == base.join("RustyClip-Media"),
        "Unexpected media cache location."
    );
    let actual = crate::ui_ipc::ensure_private_app_dir(&base, "RustyClip-Media")?;
    ensure!(
        actual == parent && plain_dir(&actual),
        "Media cache must be a regular private directory."
    );
    Ok(())
}

fn install(parent: &Path, cancel: &AtomicBool, send: &mpsc::Sender<Progress>) -> Result<()> {
    ensure_cache_parent(parent)?;
    let dest = parent.join(ARCHIVE_NAME);
    if managed_bundle_ok(&dest) {
        return Ok(());
    }
    if fs::symlink_metadata(&dest).is_ok() {
        ensure!(plain_dir(&dest), "Existing media cache is not a regular directory; remove or relocate it before retrying.");
    }
    let stage = tempfile::Builder::new()
        .prefix("media-setup-")
        .tempdir_in(parent)?;
    let archive = stage.path().join("download.zip");
    let _ = send.send(Progress::Status(
        "Downloading verified FFmpeg components...",
    ));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(download_archive(&archive, cancel, send))?;
    let _ = send.send(Progress::Status("Verifying and extracting media files..."));
    let payload = extract_verified_archive(&archive, stage.path(), cancel)?;
    cancelled(cancel)?;
    // Publish the full validated tree atomically. Preserve a damaged old cache
    // for investigation instead of recursively deleting any pre-existing data.
    if fs::symlink_metadata(&dest).is_ok() {
        if managed_bundle_ok(&dest) {
            return Ok(());
        }
        ensure!(plain_dir(&dest), "Media cache changed unexpectedly.");
        fs::rename(
            &dest,
            parent.join(format!("invalid-media-{}", uuid::Uuid::new_v4())),
        )?;
    }
    fs::rename(&payload, &dest).context("Could not publish the verified media tools")?;
    ensure!(
        managed_bundle_ok(&dest),
        "Published media tools failed readback verification."
    );
    Ok(())
}

enum Progress {
    Status(&'static str),
    Bytes(u64),
    Done(Result<(), String>),
}

struct SetupWindow {
    parent: PathBuf,
    finished: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    rx: Option<mpsc::Receiver<Progress>>,
    worker: Option<std::thread::JoinHandle<()>>,
    status: String,
    bytes: u64,
    can_retry: bool,
}
impl SetupWindow {
    fn begin(&mut self, ctx: &egui::Context) {
        self.cancel.store(false, Ordering::Release);
        self.bytes = 0;
        self.status = "Preparing secure download...".into();
        self.can_retry = false;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let cancel = self.cancel.clone();
        let parent = self.parent.clone();
        let ctx = ctx.clone();
        self.worker = Some(std::thread::spawn(move || {
            let result = install(&parent, &cancel, &tx).map_err(|e| e.to_string());
            let _ = tx.send(Progress::Done(result));
            ctx.request_repaint();
        }));
    }
    fn cancel(&mut self, ctx: &egui::Context) {
        if self.worker.is_some() {
            self.cancel.store(true, Ordering::Release);
            self.status = "Cancelling safely; please wait...".into();
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}
impl eframe::App for SetupWindow {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if self.worker.is_some() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.cancel(ctx);
        }
        let mut result = None;
        let mut disconnected = false;
        if let Some(rx) = &self.rx {
            loop {
                let event = match rx.try_recv() {
                    Ok(event) => event,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                };
                match event {
                    Progress::Status(s) => {
                        if !self.cancel.load(Ordering::Acquire) {
                            self.status = s.to_owned();
                        }
                    }
                    Progress::Bytes(n) => self.bytes = n,
                    Progress::Done(r) => result = Some(r),
                }
            }
        }
        if let Some(result) = result {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            self.rx = None;
            if self.cancel.load(Ordering::Acquire) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                match result {
                    Ok(()) => {
                        self.finished.store(true, Ordering::Release);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(e) => {
                        self.status = format!("Setup couldn't finish. {e}");
                        self.can_retry = true;
                    }
                }
            }
        }
        // Handle an unexpected worker panic rather than waiting forever.
        if self.worker.is_some() && disconnected {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            self.rx = None;
            self.status = "Setup stopped unexpectedly. Retry to finish installation.".into();
            self.can_retry = true;
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(12.0);
            ui.heading("RustyClip media setup");
            ui.add_space(12.0);
            ui.label("RustyClip needs FFmpeg to capture, encode and preview clips.");
            ui.label("Set it up once with a verified 114 MiB download directly from Gyan's official GitHub release. You'll need an internet connection now; afterwards clips work offline.");
            ui.add_space(8.0);
            ui.label("No administrator access, system PATH changes, recording, or Google Drive sign-in will occur during setup.");
            ui.hyperlink_to("FFmpeg GPLv3 licensing and official downloads", "https://www.gyan.dev/ffmpeg/builds/");
            ui.add_space(18.0);
            ui.label(&self.status);
            if self.worker.is_some() {
                let fraction = self.bytes as f32 / ARCHIVE_BYTES as f32;
                ui.add(egui::ProgressBar::new(fraction.clamp(0.0, 1.0)).show_percentage());
                ui.label(format!("{:.1} / {:.1} MiB", self.bytes as f64 / 1_048_576., ARCHIVE_BYTES as f64 / 1_048_576.));
                ui.add_enabled_ui(!self.cancel.load(Ordering::Acquire), |ui| {
                    if ui.button("Cancel").clicked() { self.cancel(ctx); }
                });
                ctx.request_repaint_after(Duration::from_millis(100));
            } else {
                ui.horizontal(|ui| {
                    if ui.button(if self.can_retry { "Retry setup" } else { "Download and set up" }).clicked() { self.begin(ctx); }
                    if ui.button("Not now").clicked() { self.cancel(ctx); }
                });
            }
        });
    }
}

struct SetupLock(windows_sys::Win32::Foundation::HANDLE);
impl SetupLock {
    fn acquire() -> Result<Self> {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS},
            System::Threading::CreateMutexW,
        };
        let name: Vec<u16> = r"Local\RustyClip.MediaSetup.v1"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        ensure!(!handle.is_null(), "Could not acquire the media setup lock.");
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            bail!("RustyClip media setup is already open. Finish or cancel that setup first.");
        }
        Ok(Self(handle))
    }
}
impl Drop for SetupLock {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Runs only as the child setup process. Returns false if user declines.
pub fn setup_gui() -> Result<bool> {
    let _guard = SetupLock::acquire()?;
    let parent = private_parent()?;
    ensure_cache_parent(&parent)?;
    if managed_bundle_ok(&parent.join(ARCHIVE_NAME)) {
        return Ok(true);
    }
    let finished = Arc::new(AtomicBool::new(false));
    let finished_ui = finished.clone();
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("RustyClip media setup")
            .with_inner_size([570.0, 330.0])
            .with_min_inner_size([480.0, 310.0]),
        ..Default::default()
    };
    eframe::run_native(
        "RustyClip media setup",
        native,
        Box::new(move |_cc| {
            Ok(Box::new(SetupWindow {
                parent,
                finished: finished_ui,
                cancel: Arc::new(AtomicBool::new(false)),
                rx: None,
                worker: None,
                status: "Ready to set up RustyClip's capture tools.".into(),
                bytes: 0,
                can_retry: false,
            }))
        }),
    )
    .map_err(|_| anyhow!("Could not open the media setup window."))?;
    Ok(finished.load(Ordering::Acquire))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_vendor_url_only() {
        for u in [
            DOWNLOAD_URL,
            "https://release-assets.githubusercontent.com/asset",
            "https://objects.githubusercontent.com/asset",
        ] {
            assert!(allowed_https(&reqwest::Url::parse(u).unwrap()));
        }
        for u in [
            "http://github.com/asset",
            "https://github.com.evil.example/a",
            "https://github.com:444/asset",
            "https://someone@github.com/asset",
        ] {
            assert!(!allowed_https(&reqwest::Url::parse(u).unwrap()));
        }
    }
    #[test]
    fn default_names_are_exact_and_custom_paths_preserved() -> Result<()> {
        assert!(is_default(Path::new("FFMPEG.EXE"), "ffmpeg"));
        assert!(!is_default(Path::new("foo/ffmpeg.exe"), "ffmpeg"));
        let mut opts = RecorderOptions::default();
        opts.ffmpeg_path = PathBuf::from(r"C:\Custom\ffmpeg.exe");
        opts.ffprobe_path = PathBuf::from(r"C:\Custom\ffprobe.exe");
        resolve_options(&mut opts)?;
        assert_eq!(opts.ffmpeg_path, Path::new(r"C:\Custom\ffmpeg.exe"));
        let mut bad = RecorderOptions::default();
        bad.ffmpeg_path = PathBuf::from("unknown.exe");
        assert!(resolve_options(&mut bad).is_err());
        Ok(())
    }
    #[test]
    fn checksum_and_cancel_guards_fail_closed() -> Result<()> {
        let stage = tempfile::tempdir()?;
        let path = stage.path().join("fake.zip");
        fs::write(&path, b"abc")?;
        assert!(check_file(&path, 3, "bad").is_err());
        check_file(
            &path,
            3,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )?;
        let cancel = AtomicBool::new(true);
        assert!(cancelled(&cancel).is_err());
        assert!(extract_verified_archive(&path, stage.path(), &cancel).is_err());
        assert!(!bundle_ok(&stage.path().join(ARCHIVE_NAME)));
        Ok(())
    }
    // Test the actual downloaded original ZIP without touching the live profile.
    #[test]
    #[ignore = "requires exact verified vendor ZIP in RUSTYCLIP_TEST_MEDIA_ARCHIVE"]
    fn vendor_zip_extracts_only_expected_verified_files() -> Result<()> {
        let archive = PathBuf::from(
            std::env::var_os("RUSTYCLIP_TEST_MEDIA_ARCHIVE")
                .context("set RUSTYCLIP_TEST_MEDIA_ARCHIVE")?,
        );
        let stage = tempfile::tempdir()?;
        let payload = extract_verified_archive(&archive, stage.path(), &AtomicBool::new(false))?;
        assert!(bundle_ok(&payload));
        assert_eq!(fs::read_dir(&payload)?.count(), 2);
        assert_eq!(fs::read_dir(payload.join("bin"))?.count(), 3);
        Ok(())
    }
    #[test]
    #[ignore = "requires exact verified vendor ZIP in RUSTYCLIP_TEST_MEDIA_ARCHIVE and Windows private-storage access"]
    fn vendor_zip_private_atomic_publish_readback() -> Result<()> {
        let archive = PathBuf::from(
            std::env::var_os("RUSTYCLIP_TEST_MEDIA_ARCHIVE")
                .context("set RUSTYCLIP_TEST_MEDIA_ARCHIVE")?,
        );
        let user_temp = tempfile::tempdir_in(crate::ui_ipc::known_local_appdata()?)?;
        let cache = crate::ui_ipc::ensure_private_app_dir(user_temp.path(), "MediaTest")?;
        let stage = tempfile::tempdir_in(&cache)?;
        let payload = extract_verified_archive(&archive, stage.path(), &AtomicBool::new(false))?;
        let final_dir = cache.join(ARCHIVE_NAME);
        fs::rename(payload, &final_dir)?;
        assert!(managed_bundle_ok(&final_dir));
        // A modified component must not be trusted on next app startup.
        let mut f = OpenOptions::new()
            .append(true)
            .open(final_dir.join("bin/ffprobe.exe"))?;
        f.write_all(b"tamper test")?;
        drop(f);
        assert!(!managed_bundle_ok(&final_dir));
        Ok(())
    }

    #[test]
    #[ignore = "requires network access to the pinned official GitHub release"]
    fn vendor_http_download_is_pinned_and_bounded() -> Result<()> {
        let stage = tempfile::tempdir()?;
        let archive = stage.path().join("download.zip");
        let (tx, _rx) = mpsc::channel();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(download_archive(&archive, &AtomicBool::new(false), &tx))?;
        check_file(&archive, ARCHIVE_BYTES, ARCHIVE_SHA)?;
        Ok(())
    }
}
