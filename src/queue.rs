use crate::{
    catalog, clipboard,
    config::{atomic_write, Config, Credentials, Paths},
    drive_folders::resolve_subfolder,
    tray_hotkey::Update,
    uploader::{DriveClient, UploadIssue, UploadState},
};
use anyhow::{anyhow, Context, Result};
use chrono::{Local, Utc};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::mpsc::Sender,
    time::Duration,
};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
struct Job {
    id: Uuid,
    path: PathBuf,
    owner_profile: String,
    #[serde(default)]
    owner_session: Option<Uuid>,
    folder: String,
    month: Option<String>,
    target: Option<String>,
    #[serde(default)]
    game_folder: Option<String>,
    #[serde(default)]
    privacy_blocked: bool,
    #[serde(default)]
    issue: Option<UploadIssue>,
    #[serde(default)]
    original_stamp: Option<ClipStamp>,
    #[serde(default)]
    manual: bool,
    #[serde(default)]
    folder_name: String,
    #[serde(default)]
    state: UploadState,
    #[serde(default)]
    failures: u32,
    #[serde(default)]
    next_attempt: i64,
    #[serde(default)]
    complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ClipStamp {
    bytes: u64,
    modified_ns: u128,
}
fn clip_stamp(path: &Path) -> Result<ClipStamp> {
    let meta = path.metadata()?;
    Ok(ClipStamp {
        bytes: meta.len(),
        modified_ns: meta
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos(),
    })
}
fn verify_clip_stamp(path: &Path, stamp: &ClipStamp) -> Result<()> {
    if clip_stamp(path)? != *stamp {
        return Err(UploadIssue::LocalChanged.into());
    }
    Ok(())
}

const MAX_SEALED_JOB: u64 = 512 * 1024;

fn path_for(paths: &Paths, id: Uuid) -> PathBuf {
    paths.local.join("queue").join(format!("{id}.dpapi"))
}

/// The session URL, destination, job IDs and manual flag are sensitive/authenticated state,
/// not a plain editable JSON configuration. DPAPI provides per-Windows-user integrity and
/// confidentiality. The purpose-specific entropy keeps queue blobs separate from token blobs.
fn queue_protect(data: &[u8], decrypt: bool) -> Result<Vec<u8>> {
    use std::{ptr, slice};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };
    anyhow::ensure!(
        !data.is_empty() && data.len() as u64 <= MAX_SEALED_JOB,
        "Invalid upload checkpoint size."
    );
    const PURPOSE: &[u8] = b"RustyClip/durable-upload-queue/v1";
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: PURPOSE.len() as u32,
        pbData: PURPOSE.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let ok = unsafe {
        if decrypt {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error())
            .context("Windows could not authenticate this upload checkpoint");
    }
    anyhow::ensure!(
        !output.pbData.is_null(),
        "Windows returned an empty upload checkpoint"
    );
    let result = unsafe {
        let count = output.cbData as usize;
        let result = (count as u64 <= MAX_SEALED_JOB)
            .then(|| slice::from_raw_parts(output.pbData, count).to_vec());
        if decrypt {
            ptr::write_bytes(output.pbData, 0, count);
        }
        LocalFree(output.pbData.cast());
        result
    };
    result.context("Upload checkpoint exceeded its permitted size")
}

fn seal_job(job: &Job) -> Result<Vec<u8>> {
    queue_protect(&serde_json::to_vec(job)?, false)
}

fn unseal_job(bytes: &[u8]) -> Result<Job> {
    let mut plaintext = queue_protect(bytes, true)?;
    let result =
        serde_json::from_slice(&plaintext).context("Invalid authenticated upload checkpoint");
    plaintext.fill(0);
    result
}

fn read_job(path: &Path) -> Option<Job> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_SEALED_JOB {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_SEALED_JOB + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_SEALED_JOB {
        return None;
    }
    unseal_job(&bytes).ok()
}

fn save(paths: &Paths, job: &Job) -> Result<()> {
    // New checkpoint files live below the already verified per-user profile. Never repurpose
    // old plaintext .json records as trusted jobs; their clips, backups and records are kept.
    let dir = crate::ui_ipc::secure_storage_child(&paths.local, "queue")?;
    let path = dir.join(format!("{}.dpapi", job.id));
    atomic_write(&path, &seal_job(job)?)
}

pub fn client(cfg: &Config, paths: &Paths) -> Result<(Credentials, DriveClient)> {
    crate::ui_ipc::require_private_cloud_profile(paths)?;
    let creds = cfg.drive.credentials()?;
    let oauth = crate::ui_ipc::secure_storage_child(&paths.local, "oauth")?;
    let auth_dir = crate::ui_ipc::secure_storage_child(&oauth, &creds.profile)?;
    let token_path = auth_dir.join("token.json");
    if token_path.exists() {
        anyhow::ensure!(
            token_path.symlink_metadata()?.file_type().is_file(),
            "Drive credentials are not a regular local file."
        );
        crate::ui_ipc::verify_private_acl(&token_path)?;
    }
    let drive = DriveClient::new(
        &creds.client_id,
        creds.client_secret.as_deref(),
        &creds.scope,
        token_path,
    )?;
    Ok((creds, drive))
}

pub fn enqueue(paths: &Paths, cfg: &Config, path: PathBuf) -> Result<bool> {
    enqueue_inner(paths, cfg, path, false)
}
pub fn enqueue_manual(paths: &Paths, cfg: &Config, path: PathBuf) -> Result<bool> {
    enqueue_inner(paths, cfg, path, true)
}
fn enqueue_inner(paths: &Paths, cfg: &Config, path: PathBuf, manual: bool) -> Result<bool> {
    if !cfg.drive.auto_upload && !manual {
        return Ok(false);
    }
    let _guard = ENQUEUE_LOCK
        .lock()
        .map_err(|_| anyhow!("Upload queue lock unavailable"))?;
    if all_jobs(paths).iter().any(|j| j.path == path) {
        return Ok(false);
    }
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|id| catalog::load(paths, id).uploaded)
    {
        return Ok(false);
    }
    let (creds, drive) = client(cfg, paths)?;
    let owner_session = drive
        .session_id()?
        .context("Connect Drive before queuing clips.")?;
    // Even if this config snapshot predates an account switch or route clear,
    // a destination may only be used with the grant that originally verified it.
    let folder = cfg.drive.destination_for_session(owner_session)?;
    validate_local_clip(paths, cfg, &path)?;
    let month = cfg
        .drive
        .organize_by_date
        .then(|| Local::now().format("%Y-%m").to_string());
    // Resolve the intended game once, from metadata saved alongside the MP4.
    // Never use the current foreground game or reroute an existing queued job.
    let game_folder = cfg.drive.organize_by_game.then(|| {
        let meta = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|id| catalog::load(paths, id))
            .unwrap_or_default();
        stored_game_folder(&meta)
    });
    let original_stamp = Some(clip_stamp(&path)?);
    let job = Job {
        id: Uuid::new_v4(),
        path,
        owner_profile: creds.profile,
        owner_session: Some(owner_session),
        folder,
        month,
        target: None,
        game_folder,
        privacy_blocked: false,
        issue: None,
        original_stamp,
        manual,
        folder_name: cfg.drive.label(),
        state: UploadState::default(),
        failures: 0,
        next_attempt: 0,
        complete: false,
    };
    save(paths, &job)?;
    Ok(true)
}

static ENQUEUE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static ACTIVE: std::sync::Mutex<Option<(Uuid, std::time::Instant, u64)>> =
    std::sync::Mutex::new(None);

fn all_jobs(paths: &Paths) -> Vec<Job> {
    let dir = paths.local.join("queue");
    let Ok(items) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    // Do not touch legacy plaintext queue records. They cannot establish manual consent or
    // an authenticated destination; users may review Drive and explicitly re-queue originals.
    items
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("dpapi") {
                return None;
            }
            let job = read_job(&path)?;
            (path == path_for(paths, job.id)).then_some(job)
        })
        .collect()
}
fn due_jobs(paths: &Paths, profile: &str, session: Uuid, auto: bool) -> Vec<Job> {
    let now = Utc::now().timestamp();
    let mut list = all_jobs(paths);
    list.retain(|j| {
        j.owner_profile == profile
            && j.owner_session == Some(session)
            && !j.complete
            && !matches!(
                j.issue,
                Some(UploadIssue::StorageQuota | UploadIssue::LocalChanged)
            )
            && (auto || j.manual)
            && j.next_attempt <= now
    });
    list.sort_by_key(|j| (j.next_attempt, j.id));
    list
}
pub fn rows(paths: &Paths) -> Vec<(String, crate::ui_model::UploadRow)> {
    use crate::ui_model::{ClipStatus, UploadRow};
    let active = ACTIVE.lock().ok().and_then(|a| *a);
    let mut out = Vec::new();
    let jobs = all_jobs(paths);
    let current_grant = if jobs.iter().any(|j| !j.complete) {
        paths
            .load()
            .ok()
            .and_then(|cfg| client(&cfg, paths).ok())
            .and_then(|(creds, drive)| {
                drive
                    .session_id()
                    .ok()
                    .flatten()
                    .map(|session| (creds.profile, session))
            })
    } else {
        None
    };
    for j in jobs {
        let wrong_grant = !j.complete
            && current_grant.as_ref().is_some_and(|(profile, session)| {
                j.owner_profile != *profile || j.owner_session != Some(*session)
            });
        let Some(name) = j.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let size = j.path.metadata().map(|m| m.len()).unwrap_or_default();
        let mut speed = 0;
        let status = if j.complete {
            ClipStatus::Uploaded
        } else if let Some((id, s, begin)) = active.filter(|x| x.0 == j.id) {
            let _ = id;
            let t = s.elapsed().as_secs_f64().max(1.0);
            speed = (j.state.bytes_done.saturating_sub(begin) as f64 / t) as u64;
            ClipStatus::Uploading
        } else if j.failures > 0 || j.privacy_blocked || j.owner_session.is_none() || wrong_grant {
            ClipStatus::Failed
        } else {
            ClipStatus::Queued
        };
        let msg = match status {
            ClipStatus::Uploaded => "Uploaded".to_owned(),
            ClipStatus::Uploading => "Sending to Google Drive".to_owned(),
            ClipStatus::Failed if j.owner_session.is_none() => {
                "Legacy upload not bound to a verified sign-in; clip kept local".into()
            }
            ClipStatus::Failed if wrong_grant => {
                "Previous Google authorization; clip kept local".into()
            }
            ClipStatus::Failed if j.issue.is_some() => j.issue.unwrap().to_string(),
            ClipStatus::Failed if j.privacy_blocked => {
                "Destination sharing is public or could not be verified; clip kept local".into()
            }
            ClipStatus::Failed => format!("Attempt {} failed; scheduled to retry", j.failures),
            _ => "Waiting to upload".to_owned(),
        };
        let title = catalog::load(paths, name)
            .title
            .unwrap_or_else(|| name.trim_end_matches(".mp4").to_owned());
        out.push((
            name.to_owned(),
            UploadRow {
                id: j.id.to_string(),
                title,
                status,
                bytes_done: if j.complete { size } else { j.state.bytes_done },
                bytes_total: size,
                bytes_per_sec: speed,
                message: msg,
            },
        ));
    }
    out.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    out
}
pub fn retry(paths: &Paths, id: &str) -> Result<()> {
    let key = Uuid::parse_str(id)?;
    if ACTIVE
        .lock()
        .ok()
        .and_then(|a| *a)
        .is_some_and(|a| a.0 == key)
    {
        return Err(anyhow!("Upload already running."));
    }
    let mut j = all_jobs(paths)
        .into_iter()
        .find(|j| j.id == key && !j.complete)
        .context("No retryable upload was found.")?;
    let cfg = paths.load()?;
    let (creds, drive) = client(&cfg, paths)?;
    anyhow::ensure!(
        j.owner_session.is_some()
            && j.owner_session == drive.session_id()?
            && j.owner_profile == creds.profile,
        "Upload belongs to a different or legacy Google sign-in; clip remains local."
    );
    if let Some(stamp) = &j.original_stamp {
        verify_clip_stamp(&j.path, stamp)?;
    }
    j.issue = None;
    j.next_attempt = 0;
    j.manual = true;
    save(paths, &j)
}
pub fn clear_completed(paths: &Paths) -> Result<()> {
    for j in all_jobs(paths).into_iter().filter(|j| j.complete) {
        fs::remove_file(path_for(paths, j.id))?;
    }
    Ok(())
}
pub fn pending_for(paths: &Paths, id: &str) -> bool {
    all_jobs(paths)
        .iter()
        .any(|j| !j.complete && j.path.file_name().and_then(|f| f.to_str()) == Some(id))
}
fn stored_game_folder(meta: &catalog::ClipMeta) -> String {
    if meta.game_id == "desktop" {
        return "Desktop".to_owned();
    }
    if meta.game_id.trim().is_empty() {
        return "Other Games".to_owned();
    }
    let name = meta
        .game
        .as_deref()
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '/' | '\\')
            {
                '-'
            } else {
                c
            }
        })
        .take(150)
        .collect::<String>();
    let name = name.trim().trim_matches('-').trim();
    if name.is_empty() || matches!(name, "." | "..") {
        "Other Games".to_owned()
    } else {
        name.to_owned()
    }
}

fn is_clip(path: &Path) -> bool {
    path.is_absolute()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
}
fn validate_local_clip(paths: &Paths, cfg: &Config, path: &Path) -> Result<()> {
    anyhow::ensure!(is_clip(path), "Invalid local clip path.");
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid clip filename")?;
    let expected = catalog::local_file(paths, cfg, id)?;
    anyhow::ensure!(
        path.canonicalize()? == expected.canonicalize()?,
        "Queued clip is outside the configured clip directory."
    );
    let meta = path.symlink_metadata()?;
    anyhow::ensure!(
        meta.is_file() && meta.file_type().is_file(),
        "Queued clip is not a regular file."
    );
    Ok(())
}
fn retry_seconds(failures: u32) -> i64 {
    (8_i64 << failures.min(7)).min(900)
}

pub fn drive_view_link(s: &str) -> bool {
    url::Url::parse(s.trim()).ok().is_some_and(|u| {
        u.scheme() == "https"
            && u.host_str() == Some("drive.google.com")
            && u.username().is_empty()
            && u.password().is_none()
            && u.port().is_none()
            && u.path().starts_with("/file/d/")
    })
}
pub fn last_link(paths: &Paths) -> Result<String> {
    let link = fs::read_to_string(paths.local.join("last-link.txt"))
        .context("no Drive share link saved yet")?;
    if !drive_view_link(&link) {
        return Err(anyhow!("last link isn't a Drive video URL"));
    }
    Ok(link.trim().to_owned())
}
fn say(up: &Sender<Update>, msg: &str) {
    let _ = up.send(Update::Status(msg.into()));
}

async fn process(
    paths: &Paths,
    job: &mut Job,
    drive: &DriveClient,
    cfg: &watch::Receiver<Config>,
    up: &Sender<Update>,
) -> Result<()> {
    validate_local_clip(paths, &cfg.borrow().clone(), &job.path)?;
    if let Some(stamp) = &job.original_stamp {
        verify_clip_stamp(&job.path, stamp)?;
    } else {
        job.original_stamp = Some(clip_stamp(&job.path)?);
        save(paths, job)?;
    }
    job.issue = None;
    // Even manual/retried uploads must not send clips into a publicly shared
    // or unverifiable folder. Check before creating any nested folders, then
    // recheck each actual destination because permissions can be changed in Drive.
    async fn guard(job: &mut Job, drive: &DriveClient, folder: &str) -> Result<()> {
        let result = drive.require_non_public_destination(folder).await;
        job.privacy_blocked = result.is_err();
        result.context("Destination sharing is public or could not be verified; clip kept local")
    }
    let parent = job.folder.clone();
    guard(job, drive, &parent).await?;
    if job.target.is_none() {
        let mut target = parent.clone();
        if let Some(game) = job.game_folder.clone() {
            target = resolve_subfolder(drive, &target, &game).await?.id;
            guard(job, drive, &target).await?;
        }
        if let Some(month) = job.month.clone() {
            target = resolve_subfolder(drive, &target, &month).await?.id;
            guard(job, drive, &target).await?;
        }
        job.target = Some(target);
        save(paths, job)?;
    } else {
        let target = job.target.clone().context("missing resolved folder")?;
        if target != parent {
            guard(job, drive, &target).await?;
        }
    }
    let folder = job.target.clone().context("missing resolved folder")?;
    let mut snapshot = job.clone();
    let mut state = job.state.clone();
    let file_id = drive
        .upload(&job.path, &folder, &mut state, |fresh| {
            snapshot.state = fresh.clone();
            // Persist the provider's acknowledged checkpoint even if the source changed; the
            // next attempt is blocked instead of resetting a resumable upload silently.
            save(paths, &snapshot)?;
            if let Some(stamp) = &snapshot.original_stamp {
                verify_clip_stamp(&snapshot.path, stamp)?;
            }
            Ok(())
        })
        .await;
    job.state = state;
    let file_id = file_id?;
    // Recheck the live opt-in; authorization changes must not publish old jobs.
    let live = cfg.borrow().clone();
    if (!live.drive.auto_upload && !job.manual)
        || live
            .drive
            .credentials()
            .ok()
            .as_ref()
            .map(|x| x.profile.as_str())
            != Some(&job.owner_profile)
    {
        return Err(anyhow!("upload settings changed"));
    }
    let id = job
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid clip filename")?;
    let size = job.path.metadata().map(|m| m.len()).unwrap_or_default();
    let saved = job
        .path
        .metadata()
        .map(|m| catalog::stamp(&m))
        .unwrap_or_default();
    // Never create a public permission, even for a legacy queued job.
    let link = drive.link_for(&file_id).await?;
    if !drive_view_link(&link) {
        return Err(anyhow!("Drive returned an unexpected view URL"));
    }
    atomic_write(&paths.local.join("last-link.txt"), link.as_bytes())?;
    catalog::update(paths, id, |m| {
        m.uploaded = true;
        m.link = Some(link.clone());
        m.drive_file = Some(file_id.clone());
        m.bytes = size;
        m.saved_at = saved;
        m.folder = job.folder_name.clone();
    })?;
    job.complete = true;
    save(paths, job)?;
    if live.drive.auto_copy && clipboard::copy_text(&link).is_ok() {
        say(
            up,
            "Uploaded. Drive link copied (existing permissions apply).",
        );
    } else {
        say(up, "Uploaded without changing Drive permissions.");
    }
    Ok(())
}

async fn wait_for_upload_stop(
    mut cfg: watch::Receiver<Config>,
    mut stop: watch::Receiver<bool>,
    manual: bool,
    profile: String,
) {
    loop {
        let allowed = {
            let live = cfg.borrow();
            (manual || live.drive.auto_upload)
                && live
                    .drive
                    .credentials()
                    .ok()
                    .is_some_and(|creds| creds.profile == profile)
        };
        if !allowed || *stop.borrow() {
            return;
        }
        tokio::select! { result = cfg.changed() => { if result.is_err() { return; } }, result = stop.changed() => { if result.is_err() { return; } } }
    }
}

pub async fn work(
    paths: Paths,
    mut cfg: watch::Receiver<Config>,
    mut stop: watch::Receiver<bool>,
    up: Sender<Update>,
) {
    loop {
        if *stop.borrow() {
            break;
        }
        let current = cfg.borrow().clone();
        if current.drive.auto_upload || all_jobs(&paths).iter().any(|j| j.manual && !j.complete) {
            if let Ok((creds, drive)) = client(&current, &paths) {
                if let Ok(Some(session)) = drive.session_id() {
                    let Ok(drive) = drive.bind_session(session) else {
                        continue;
                    };
                    for mut job in
                        due_jobs(&paths, &creds.profile, session, current.drive.auto_upload)
                            .into_iter()
                            .take(3)
                    {
                        let live = cfg.borrow().clone();
                        if *stop.borrow()
                            || (!live.drive.auto_upload && !job.manual)
                            || live
                                .drive
                                .credentials()
                                .ok()
                                .as_ref()
                                .map(|c| c.profile.as_str())
                                != Some(&creds.profile)
                        {
                            break;
                        }
                        say(&up, "Uploading saved clip...");
                        if let Ok(mut a) = ACTIVE.lock() {
                            *a = Some((job.id, std::time::Instant::now(), job.state.bytes_done));
                        }
                        let manual = job.manual;
                        let profile = job.owner_profile.clone();
                        let result = tokio::select! {
                            biased;
                            _ = wait_for_upload_stop(cfg.clone(), stop.clone(), manual, profile) => None,
                            result = process(&paths, &mut job, &drive, &cfg, &up) => Some(result),
                        };
                        if let Ok(mut a) = ACTIVE.lock() {
                            *a = None;
                        }
                        let Some(result) = result else {
                            // The process may have written a newer durable checkpoint. Do not
                            // overwrite it with the older in-memory job after cancelling a future.
                            say(&up, "Upload paused. The local clip and last acknowledged checkpoint were kept.");
                            break;
                        };
                        if let Err(error) = result {
                            job.issue = error.downcast_ref::<UploadIssue>().copied();
                            // Do not leak OAuth, resumable-session URLs or local filenames to logs.
                            job.failures = job.failures.saturating_add(1);
                            let delay = if job.issue == Some(UploadIssue::RateLimited) {
                                retry_seconds(job.failures).max(60)
                            } else {
                                retry_seconds(job.failures)
                            };
                            job.next_attempt = Utc::now().timestamp() + delay;
                            if save(&paths, &job).is_err() {
                                tracing::warn!("couldn't checkpoint a queue entry");
                            }
                            if let Some(issue) = job.issue {
                                say(&up, &issue.to_string());
                            } else if job.privacy_blocked {
                                say(&up, "Drive destination sharing could not be verified as non-public. The MP4 is still local.");
                            } else {
                                say(&up, "Drive upload pending. The MP4 is still local.");
                            }
                        }
                    }
                }
            }
        }
        tokio::select! {
            _=tokio::time::sleep(Duration::from_secs(3))=>{},
            r=cfg.changed()=>{if r.is_err(){break}},
            r=stop.changed()=>{if r.is_err()||*stop.borrow(){break}},
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fake_job(path: PathBuf) -> Job {
        Job {
            id: Uuid::new_v4(),
            path,
            owner_profile: "synthetic-only".into(),
            owner_session: Some(Uuid::new_v4()),
            folder: "fixture-folder".into(),
            month: None,
            target: None,
            game_folder: None,
            privacy_blocked: false,
            issue: None,
            original_stamp: None,
            manual: true,
            folder_name: "fixture".into(),
            state: UploadState {
                session_url: Some(
                    "https://www.googleapis.com/upload/drive/v3/files?upload_id=synthetic-fixture"
                        .into(),
                ),
                ..Default::default()
            },
            failures: 0,
            next_attempt: 0,
            complete: false,
        }
    }

    #[test]
    fn authenticated_queue_rejects_plaintext_and_modified_checkpoints() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let job = fake_job(dir.path().join("synthetic.mp4"));
        let plain = serde_json::to_vec(&job)?;
        assert!(unseal_job(&plain).is_err());
        let sealed = seal_job(&job)?;
        assert!(!sealed
            .windows(b"synthetic-fixture".len())
            .any(|window| window == b"synthetic-fixture"));
        let loaded = unseal_job(&sealed)?;
        assert_eq!(loaded.id, job.id);
        assert_eq!(loaded.state.session_url, job.state.session_url);
        assert!(loaded.manual);
        let mut modified = sealed;
        let middle = modified.len() / 2;
        modified[middle] ^= 0x80;
        assert!(unseal_job(&modified).is_err());
        Ok(())
    }

    #[test]
    fn legacy_queue_records_are_preserved_but_never_processed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_owned(),
        };
        let job = fake_job(temp.path().join("synthetic.mp4"));
        let queue = temp.path().join("queue");
        fs::create_dir(&queue)?;
        let legacy = queue.join(format!("{}.json", job.id));
        let bytes = serde_json::to_vec_pretty(&job)?;
        fs::write(&legacy, &bytes)?;
        assert!(all_jobs(&paths).is_empty());
        assert!(due_jobs(&paths, &job.owner_profile, job.owner_session.unwrap(), true).is_empty());
        assert_eq!(fs::read(&legacy)?, bytes);
        let encrypted_path = path_for(&paths, job.id);
        fs::write(&encrypted_path, seal_job(&job)?)?;
        assert_eq!(all_jobs(&paths).len(), 1);
        assert_eq!(fs::read(&legacy)?, bytes);
        Ok(())
    }

    #[test]
    fn bounded_backoff() {
        assert_eq!(retry_seconds(1), 16);
        assert_eq!(retry_seconds(u32::MAX), 900);
    }
    #[test]
    fn validates_open_link() {
        assert!(drive_view_link(
            "https://drive.google.com/file/d/abc/view?usp=sharing"
        ));
        assert!(!drive_view_link(
            "https://drive.google.com.evil.example/file/d/abc/view"
        ));
        assert!(!drive_view_link(
            "https://evil@drive.google.com/file/d/abc/view"
        ));
        assert!(!drive_view_link(
            "https://drive.google.com/drive/folders/abc"
        ));
    }
    #[test]
    fn queued_path_must_refer_to_normal_file_in_current_clip_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = Paths {
            config: dir.path().join("config.toml"),
            local: dir.path().to_owned(),
        };
        let cfg = Config::default();
        fs::create_dir_all(p.clips(&cfg))?;
        let clip = p.clips(&cfg).join("clip.mp4");
        fs::write(&clip, b"fixture")?;
        assert!(validate_local_clip(&p, &cfg, &clip).is_ok());
        let elsewhere = dir.path().join("clip.mp4");
        fs::write(&elsewhere, b"private fixture")?;
        assert!(validate_local_clip(&p, &cfg, &elsewhere).is_err());
        Ok(())
    }
    #[test]
    fn game_route_uses_immutable_saved_metadata_and_accepts_legacy_jobs() -> Result<()> {
        let meta = catalog::ClipMeta {
            game: Some("Rocket League".into()),
            game_id: "rocket-league".into(),
            ..Default::default()
        };
        assert_eq!(stored_game_folder(&meta), "Rocket League");
        let mut desktop = meta.clone();
        desktop.game_id = "desktop".into();
        assert_eq!(stored_game_folder(&desktop), "Desktop");
        assert_eq!(
            stored_game_folder(&catalog::ClipMeta::default()),
            "Other Games"
        );
        let mut unknown = meta.clone();
        unknown.game = Some("  /\\\u{202e}  ".into());
        assert_eq!(stored_game_folder(&unknown), "Other Games");
        let old_json = serde_json::json!({"id":Uuid::new_v4(),"path":"clip.mp4","owner_profile":"profile",
            "folder":"private-folder","month":"2026-12","target":"already-resolved","share":true});
        let mut job: Job = serde_json::from_value(old_json)?;
        assert_eq!(job.target.as_deref(), Some("already-resolved"));
        assert!(job.game_folder.is_none() && !job.privacy_blocked);
        job.game_folder = Some(stored_game_folder(&meta));
        job.privacy_blocked = true;
        let restored: Job = serde_json::from_str(&serde_json::to_string(&job)?)?;
        assert_eq!(restored.game_folder.as_deref(), Some("Rocket League"));
        assert_eq!(restored.target.as_deref(), Some("already-resolved"));
        assert!(restored.privacy_blocked);
        Ok(())
    }

    #[test]
    fn private_default_never_enqueues() {
        let folder = tempfile::tempdir().expect("test temp");
        let p = Paths {
            config: folder.path().join("config.toml"),
            local: folder.path().to_owned(),
        };
        assert!(!enqueue(&p, &Config::default(), p.local.join("clip.mp4"))
            .expect("no upload requested"));
        assert!(!p.local.join("queue").exists());
    }
}

#[cfg(test)]
mod mvp_cloud_tests {
    use super::*;
    #[test]
    fn changed_clip_is_rejected_without_resetting_resume() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("fixture.mp4");
        fs::write(&file, b"original")?;
        let stamp = clip_stamp(&file)?;
        assert!(verify_clip_stamp(&file, &stamp).is_ok());
        fs::write(&file, b"changed length fixture")?;
        assert_eq!(
            verify_clip_stamp(&file, &stamp)
                .unwrap_err()
                .downcast_ref::<UploadIssue>(),
            Some(&UploadIssue::LocalChanged)
        );
        Ok(())
    }
    #[tokio::test]
    async fn revoked_automatic_upload_opt_in_stops_waiter() {
        let mut config = Config::default();
        config.drive.auto_upload = false;
        let (_tx, rx) = watch::channel(config);
        let (_stop_tx, stop) = watch::channel(false);
        assert!(tokio::time::timeout(
            Duration::from_millis(100),
            wait_for_upload_stop(rx, stop, false, "fixture".into())
        )
        .await
        .is_ok());
    }
}
