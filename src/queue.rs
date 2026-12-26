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
    /// Only newly captured, explicitly staged clips can be purged after verification.
    #[serde(default)]
    cloud_only_sha256: Option<String>,
    /// Durable receipt: fresh Drive verification and catalog write completed.
    #[serde(default)]
    cleanup_verified: bool,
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
    stamp_for_metadata(&path.metadata()?)
}
fn stamp_for_metadata(meta: &fs::Metadata) -> Result<ClipStamp> {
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

/// Open only a validated staging MP4, exclusively and without following a reparse
/// point. The same file handle is kept open through hash verification and removal.
fn open_staged(paths: &Paths, path: &Path, delete: bool) -> Result<fs::File> {
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, GetFinalPathNameByHandleW, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid staging name")?;
    let expected = catalog::staged_file(paths, id)?;
    anyhow::ensure!(
        path.canonicalize()? == expected,
        "Not a private staging clip."
    );
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    if delete {
        // GENERIC_READ | DELETE, never DELETE_ON_CLOSE before verification.
        options.access_mode(0x8000_0000 | 0x0001_0000);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) };
    anyhow::ensure!(
        ok != 0
            && meta.is_file()
            && meta.file_attributes() & 0x400 == 0
            && info.nNumberOfLinks == 1,
        "Staging file is redirected, hard-linked or could not be verified."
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
    anyhow::ensure!(
        len > 0 && (len as usize) < name.len(),
        "Could not verify opened staging path."
    );
    use std::os::windows::ffi::OsStringExt;
    let actual = PathBuf::from(std::ffi::OsString::from_wide(&name[..len as usize]));
    anyhow::ensure!(actual == expected, "Opened staging file was redirected.");
    Ok(file)
}

fn hash_open_file(file: &mut fs::File) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut block = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut block)?;
        if count == 0 {
            break;
        }
        hash.update(&block[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn validate_open_staging(
    file: &mut fs::File,
    stamp: &ClipStamp,
    expected: Option<&str>,
) -> Result<String> {
    if stamp_for_metadata(&file.metadata()?)? != *stamp {
        return Err(UploadIssue::LocalChanged.into());
    }
    let hash = hash_open_file(file)?;
    if stamp_for_metadata(&file.metadata()?)? != *stamp
        || expected.is_some_and(|expected| hash != expected)
    {
        return Err(UploadIssue::LocalChanged.into());
    }
    Ok(hash)
}

fn remove_verified_staging(paths: &Paths, job: &Job) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO,
    };
    anyhow::ensure!(
        job.cleanup_verified && job.state.uploaded && job.state.file_id.is_some(),
        "Missing durable cloud verification receipt."
    );
    let expected = job
        .cloud_only_sha256
        .as_deref()
        .context("Missing staging SHA-256.")?;
    let stamp = job
        .original_stamp
        .as_ref()
        .context("Missing staging source stamp.")?;
    let mut file = open_staged(paths, &job.path, true)?;
    validate_open_staging(&mut file, stamp, Some(expected))?;
    // Delete by the already verified file handle, not by a possibly substituted
    // path. The file remains open exclusively until this exact handle is closed.
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle().cast(),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("Remove verified staged copy");
    }
    drop(file);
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
    let _guard = QUEUE_LOCK
        .lock()
        .map_err(|_| anyhow!("Upload queue lock unavailable"))?;
    validate_local_clip(paths, cfg, &path)?;
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid clip filename")?;
    // Never inherit a remote receipt from a different same-basename file.
    if catalog::load_for_local(paths, &path, id)?.uploaded {
        return Ok(false);
    }
    let existing = all_jobs(paths)
        .into_iter()
        .find(|j| same_local_clip(&j.path, &path));
    if existing.is_some() && !manual {
        return Ok(false);
    }
    let (creds, drive) = client(cfg, paths)?;
    let owner_session = drive
        .session_id()?
        .context("Connect Drive before queuing clips.")?;
    // Even if this config snapshot predates an account switch or route clear,
    // a destination may only be used with the grant that originally verified it.
    let folder = cfg.drive.destination_for_session(owner_session)?;
    if let Some(mut job) = existing {
        if job.complete {
            return Ok(false);
        }
        if ACTIVE
            .lock()
            .map_err(|_| anyhow!("Upload claim unavailable"))?
            .as_ref()
            .is_some_and(|a| a.0 == job.id)
        {
            return Ok(false);
        }
        if promote_manual(&mut job, &creds.profile, owner_session, &folder)? {
            save(paths, &job)?;
            return Ok(true);
        }
        return Ok(false);
    }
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
    let cloud_only_sha256 = if cfg.drive.cloud_only && catalog::is_staged(paths, &path) {
        let mut file = open_staged(paths, &path, false)?;
        Some(validate_open_staging(
            &mut file,
            original_stamp.as_ref().unwrap(),
            None,
        )?)
    } else {
        None
    };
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
        cloud_only_sha256,
        cleanup_verified: false,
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

static QUEUE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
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

/// For an explicit retry UUID, enumerate the actual directory entries before
/// opening a checkpoint. Do not construct and open only the requested path:
/// on Windows, that could accept a differently cased alias that all_jobs rejects.
/// An unreadable directory, mismatched UUID/path, invalid record, or completed
/// checkpoint is still not retryable. Every accepted record is freshly unsealed.
fn find_retryable_job(paths: &Paths, id: Uuid) -> Option<Job> {
    let dir = paths.local.join("queue");
    let expected = path_for(paths, id);
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path != expected {
            continue;
        }
        let job = read_job(&path)?;
        return (job.id == id && path == path_for(paths, job.id) && !job.complete).then_some(job);
    }
    None
}

fn promote_manual(job: &mut Job, profile: &str, session: Uuid, destination: &str) -> Result<bool> {
    anyhow::ensure!(job.owner_profile == profile && job.owner_session == Some(session),
        "This clip has an unfinished upload from a different sign-in. Its original checkpoint was kept; use a distinct filename to queue a separate copy after verifying the destination.");
    anyhow::ensure!(job.folder == destination,
        "This clip has an unfinished upload to a previous folder. Its original checkpoint was kept; use a distinct filename to queue a separate copy after verifying the destination.");
    if job.complete {
        return Ok(false);
    }
    if let Some(stamp) = &job.original_stamp {
        verify_clip_stamp(&job.path, stamp)?;
    }
    if job.manual && job.issue.is_none() && job.failures == 0 && !job.privacy_blocked {
        return Ok(false);
    }
    job.manual = true;
    job.issue = None;
    job.next_attempt = 0;
    Ok(true)
}
fn eligible(job: &Job, profile: &str, session: Uuid, auto: bool, now: i64) -> bool {
    job.owner_profile == profile
        && job.owner_session == Some(session)
        && !job.complete
        && !matches!(
            job.issue,
            Some(UploadIssue::StorageQuota | UploadIssue::LocalChanged)
        )
        && (auto || job.manual)
        && job.next_attempt <= now
}

fn due_jobs(paths: &Paths, profile: &str, session: Uuid, auto: bool) -> Vec<Job> {
    let now = Utc::now().timestamp();
    let mut list = all_jobs(paths);
    list.retain(|j| eligible(j, profile, session, auto, now));
    list.sort_by_key(|j| (j.next_attempt, j.id));
    list
}

/// The worker keeps a claim through final checkpoint/error handling. Do not hold
/// either mutex across network requests; the marker protects the in-flight job.
struct ActiveClaim(Uuid);
impl Drop for ActiveClaim {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE.lock() {
            if active.as_ref().is_some_and(|entry| entry.0 == self.0) {
                *active = None;
            }
        }
    }
}

fn claim_job(
    paths: &Paths,
    id: Uuid,
    profile: &str,
    session: Uuid,
    auto: bool,
) -> Result<Option<(Job, ActiveClaim)>> {
    // All operations taking both locks obey QUEUE_LOCK -> ACTIVE.
    let _guard = QUEUE_LOCK
        .lock()
        .map_err(|_| anyhow!("Upload queue lock unavailable"))?;
    let mut active = ACTIVE
        .lock()
        .map_err(|_| anyhow!("Upload claim unavailable"))?;
    if active.is_some() {
        return Ok(None);
    }
    // due_jobs is only a scheduling hint. A retry or completion may have
    // changed this sealed checkpoint since the scheduler read its snapshot.
    let Some(job) = read_job(&path_for(paths, id)) else {
        return Ok(None);
    };
    if job.id != id || !eligible(&job, profile, session, auto, Utc::now().timestamp()) {
        return Ok(None);
    }
    *active = Some((id, std::time::Instant::now(), job.state.bytes_done));
    Ok(Some((job, ActiveClaim(id))))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GrantProblem {
    Legacy,
    Missing,
    Different,
}

fn grant_problem(job: &Job, current: Option<&(String, Uuid)>) -> Option<GrantProblem> {
    if job.complete {
        return None;
    }
    match (job.owner_session, current) {
        (None, _) => Some(GrantProblem::Legacy),
        (Some(_), None) => Some(GrantProblem::Missing),
        (Some(session), Some((profile, current_session)))
            if session != *current_session || job.owner_profile != *profile =>
        {
            Some(GrantProblem::Different)
        }
        _ => None,
    }
}
fn completed_job_receipt_matches(job: &Job, meta: &catalog::ClipMeta) -> bool {
    meta.uploaded
        && meta.drive_file == job.state.file_id
        && meta
            .link
            .as_deref()
            .zip(job.state.file_id.as_deref())
            .is_some_and(|(link, id)| drive_link_matches(link, id))
}

pub fn rows(paths: &Paths, cfg: &Config) -> Vec<(String, crate::ui_model::UploadRow)> {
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
        let grant = grant_problem(&j, current_grant.as_ref());
        let Some(name) = j.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let size = j.path.metadata().map(|m| m.len()).unwrap_or_else(|_| {
            j.original_stamp
                .as_ref()
                .map(|stamp| stamp.bytes)
                .unwrap_or_default()
        });
        let mut speed = 0;
        let status = if j.complete {
            ClipStatus::Uploaded
        } else if let Some((id, s, begin)) = active.filter(|x| x.0 == j.id) {
            let _ = id;
            let t = s.elapsed().as_secs_f64().max(1.0);
            speed = (j.state.bytes_done.saturating_sub(begin) as f64 / t) as u64;
            ClipStatus::Uploading
        } else if j.failures > 0 || j.privacy_blocked || grant.is_some() {
            ClipStatus::Failed
        } else {
            ClipStatus::Queued
        };
        let msg = match status {
            ClipStatus::Uploaded if j.cleanup_verified && !j.path.exists() => {
                "Verified in Google Drive; staging removed".to_owned()
            }
            ClipStatus::Uploaded => "Uploaded".to_owned(),
            ClipStatus::Uploading => "Sending to Google Drive".to_owned(),
            ClipStatus::Failed if grant == Some(GrantProblem::Legacy) => {
                "Legacy upload not bound to a verified sign-in; clip kept local".into()
            }
            ClipStatus::Failed if grant == Some(GrantProblem::Missing) => {
                "Google Drive authorization unavailable; clip kept local".into()
            }
            ClipStatus::Failed if grant == Some(GrantProblem::Different) => {
                "Previous Google authorization; clip kept local".into()
            }
            ClipStatus::Failed if j.issue.is_some() => j.issue.unwrap().to_string(),
            ClipStatus::Failed if j.privacy_blocked => {
                "Destination sharing is public or could not be verified; clip kept local".into()
            }
            ClipStatus::Failed => format!("Attempt {} failed; scheduled to retry", j.failures),
            _ if !j.manual && !cfg.drive.auto_upload => {
                "Paused: automatic uploads are off; queue manually to resume".to_owned()
            }
            _ => "Waiting to upload".to_owned(),
        };
        let title = catalog::load(paths, name)
            .title
            .unwrap_or_else(|| name.trim_end_matches(".mp4").to_owned());
        // Keep old jobs visible in Uploads, but never let a basename-only job
        // status override a different file currently displayed in the Library.
        let local = catalog::local_file(paths, cfg, name).ok();
        let matches_current = if let Some(ref source) = local {
            same_local_clip(&j.path, source)
                && j.original_stamp
                    .as_ref()
                    .is_some_and(|stamp| verify_clip_stamp(source, stamp).is_ok())
                && catalog::load_for_local(paths, source, name)
                    .ok()
                    .is_some_and(|meta| !j.complete || completed_job_receipt_matches(&j, &meta))
        } else {
            j.complete
                && catalog::load_strict(paths, name)
                    .ok()
                    .is_some_and(|m| completed_job_receipt_matches(&j, &m))
        };
        out.push((
            if matches_current {
                name.to_owned()
            } else {
                String::new()
            },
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
    let _guard = QUEUE_LOCK
        .lock()
        .map_err(|_| anyhow!("Upload queue lock unavailable"))?;
    if ACTIVE
        .lock()
        .map_err(|_| anyhow!("Upload claim unavailable"))?
        .as_ref()
        .is_some_and(|a| a.0 == key)
    {
        return Err(anyhow!("Upload already running."));
    }
    let mut j = find_retryable_job(paths, key).context("No retryable upload was found.")?;
    if reconcile_missing_receipt(paths, &mut j)? {
        return Ok(());
    }
    let cfg = paths.load()?;
    let (creds, drive) = client(&cfg, paths)?;
    anyhow::ensure!(
        j.owner_session.is_some()
            && j.owner_session == drive.session_id()?
            && j.owner_profile == creds.profile,
        "Upload belongs to a different or legacy Google sign-in; clip remains local."
    );
    let session = j.owner_session.unwrap();
    let folder = cfg.drive.destination_for_session(session)?;
    // A user retry may not silently reroute an old checkpoint to a new folder.
    let _ = promote_manual(&mut j, &creds.profile, session, &folder)?;
    save(paths, &j)
}
pub fn clear_completed(paths: &Paths) -> Result<()> {
    let _guard = QUEUE_LOCK
        .lock()
        .map_err(|_| anyhow!("Upload queue lock unavailable"))?;
    let active = ACTIVE
        .lock()
        .map_err(|_| anyhow!("Upload claim unavailable"))?
        .as_ref()
        .map(|a| a.0);
    for j in all_jobs(paths)
        .into_iter()
        .filter(|j| j.complete && active != Some(j.id))
    {
        fs::remove_file(path_for(paths, j.id))?;
    }
    Ok(())
}
pub fn retry_for_clip(paths: &Paths, id: &str) -> Result<bool> {
    let cfg = paths.load()?;
    let local = catalog::local_file(paths, &cfg, id)?;
    let Some(job) = all_jobs(paths).into_iter().find(|job| {
        !job.complete
            && same_local_clip(&job.path, &local)
            && (job.issue.is_some() || job.failures > 0 || job.privacy_blocked)
    }) else {
        return Ok(false);
    };
    retry(paths, &job.id.to_string())?;
    Ok(true)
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

// Different textual paths (eg. drive-letter/case aliases) may refer to the same
// clip. Keep the queue's original pathname, but deduplicate by canonical path.
fn same_local_clip(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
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
pub(crate) fn drive_link_matches(link: &str, id: &str) -> bool {
    drive_view_link(link)
        && url::Url::parse(link.trim()).ok().is_some_and(|url| {
            let segments = url
                .path_segments()
                .map(|parts| parts.collect::<Vec<_>>())
                .unwrap_or_default();
            segments.get(2) == Some(&id)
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

/// Reconcile a verified receipt after a crash between staging deletion and
/// marking the job complete. This proves only previously verified metadata;
/// it performs no network request and never deletes any file.
fn missing_verified_receipt(paths: &Paths, job: &Job) -> Result<bool> {
    if job.cleanup_verified
        && job.cloud_only_sha256.is_some()
        && job.state.uploaded
        && matches!(job.path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        let id = job
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .context("Invalid staged ID.")?;
        let meta = catalog::load(paths, id);
        anyhow::ensure!(
            meta.uploaded
                && meta.drive_file == job.state.file_id
                && meta
                    .link
                    .as_deref()
                    .zip(job.state.file_id.as_deref())
                    .is_some_and(|(link, id)| drive_link_matches(link, id)),
            "Verified receipt exists but catalog link requires recovery."
        );
        return Ok(true);
    }
    Ok(false)
}

fn reconcile_missing_receipt(paths: &Paths, job: &mut Job) -> Result<bool> {
    if !missing_verified_receipt(paths, job)? {
        return Ok(false);
    }
    job.complete = true;
    save(paths, job)?;
    Ok(true)
}

// Only one best-effort metadata hint at a time; it must never delay replay
// capture, the next upload, or the verified staging removal. The video itself
// is never uploaded again and no separate remote thumbnail file is created.
static THUMBNAIL_HINT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

async fn verified_staged_preview(
    paths: &Paths,
    current: &Config,
    job: &Job,
    id: &str,
    drive: &DriveClient,
) -> Result<Vec<u8>> {
    let expected = job
        .cloud_only_sha256
        .clone()
        .context("Missing staging SHA-256.")?;
    let stamp = job
        .original_stamp
        .clone()
        .context("Missing staging source stamp.")?;
    let session = job.owner_session.context("Missing Drive grant.")?;
    anyhow::ensure!(
        drive.session_id()? == Some(session),
        "Drive authorization changed."
    );
    // FFmpeg uses an exact read-locked staged path and bounded seeks. Cache only
    // an image derived from the exact locally rehashed and provider-verified
    // source. Any preview failure is independent of video upload/cleanup.
    let bytes = tokio::time::timeout(
        Duration::from_secs(15),
        catalog::staged_thumbnail(paths, current, id),
    )
    .await
    .context("Thumbnail timed out.")??;
    let p = paths.clone();
    let source = job.path.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut file = open_staged(&p, &source, false)?;
        validate_open_staging(&mut file, &stamp, Some(&expected))?;
        Ok(())
    })
    .await??;
    anyhow::ensure!(
        drive.session_id()? == Some(session),
        "Drive authorization changed."
    );
    let meta = catalog::load_for_local(paths, &job.path, id)?;
    anyhow::ensure!(
        meta.drive_file == job.state.file_id && meta.uploaded,
        "Thumbnail receipt changed."
    );
    catalog::store_cloud_thumbnail(paths, &meta, session, bytes.clone()).await?;
    Ok(bytes)
}

async fn process(
    paths: &Paths,
    job: &mut Job,
    drive: &DriveClient,
    cfg: &watch::Receiver<Config>,
    up: &Sender<Update>,
) -> Result<()> {
    if reconcile_missing_receipt(paths, job)? {
        say(up, "Verified Google Drive save recovered.");
        return Ok(());
    }
    validate_local_clip(paths, &cfg.borrow().clone(), &job.path)?;
    let clip_id = job
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid clip filename")?;
    catalog::load_for_local(paths, &job.path, clip_id)?;
    if let Some(expected) = &job.cloud_only_sha256 {
        let stamp = job
            .original_stamp
            .as_ref()
            .context("Missing staging source stamp.")?;
        let mut file = open_staged(paths, &job.path, false)?;
        validate_open_staging(&mut file, stamp, Some(expected))?;
    }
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
    // Verify binary content via a separate fresh Drive GET. A successful upload,
    // file ID and matching size by themselves are never a deletion authorization.
    let link = if let Some(expected) = &job.cloud_only_sha256 {
        // Capture technical metadata before the final provider read.
        let _ = catalog::inspect(paths, &live, id).await;
        // The link and checksum must come from the same fresh provider metadata.
        drive
            .verify_uploaded_sha256(&file_id, &folder, size, expected)
            .await?
    } else {
        // Never create a public permission, even for a legacy queued job.
        drive.link_for(&file_id).await?
    };
    if !drive_view_link(&link)
        || (job.cloud_only_sha256.is_some() && !drive_link_matches(&link, &file_id))
    {
        return Err(anyhow!("Drive returned an unexpected view URL"));
    }
    atomic_write(&paths.local.join("last-link.txt"), link.as_bytes())?;
    catalog::mark_uploaded(paths, id, &job.path, |m| {
        m.uploaded = true;
        m.link = Some(link.clone());
        m.drive_file = Some(file_id.clone());
        m.bytes = size;
        m.saved_at = saved;
        m.folder = job.folder_name.clone();
    })?;
    let mut thumbnail_hint = None;
    if job.cloud_only_sha256.is_some() {
        // Persist the proof and local metadata BEFORE removing media. A power loss
        // at any point either leaves staging intact or leaves a durable receipt.
        job.cleanup_verified = true;
        save(paths, job)?;
        // Best effort, before the exact staged file is removed. No video
        // changes or copies; the verified cache holds a small image only.
        if live.drive.cloud_only && live.drive.auto_upload {
            if let Ok(bytes) = verified_staged_preview(paths, &live, job, id, drive).await {
                thumbnail_hint = Some(bytes);
            }
        }
        // Keep the live settings read guard throughout the synchronous final
        // hash and handle deletion so a mode change cannot race cleanup.
        {
            let current = cfg.borrow();
            if current.drive.cloud_only
                && current.drive.auto_upload
                && current
                    .drive
                    .credentials()
                    .ok()
                    .as_ref()
                    .map(|c| c.profile.as_str())
                    == Some(&job.owner_profile)
                && job.owner_session.is_some()
                && job.owner_session == drive.session_id()?
                && current
                    .drive
                    .destination_for_session(job.owner_session.unwrap())
                    .ok()
                    .as_deref()
                    == Some(job.folder.as_str())
            {
                remove_verified_staging(paths, job)?;
                say(
                    up,
                    "Saved to Google Drive and verified SHA-256; local staging removed.",
                );
            } else {
                say(up, "Upload verified; storage preference or authorization changed, so staging was kept.");
            }
        }
    }
    job.complete = true;
    save(paths, job)?;
    if let Some(jpeg) = thumbnail_hint {
        if let Ok(permit) = THUMBNAIL_HINT.try_acquire() {
            let client = drive.clone();
            let remote = file_id.clone();
            let session = job.owner_session;
            let profile = job.owner_profile.clone();
            let config = cfg.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let allowed = {
                    let current = config.borrow();
                    current.drive.cloud_only
                        && current.drive.auto_upload
                        && current
                            .drive
                            .credentials()
                            .ok()
                            .is_some_and(|c| c.profile == profile)
                };
                if allowed && session.is_some() && client.session_id().ok().flatten() == session {
                    // Provider thumbnails take precedence. Only a verified new
                    // video's missing native thumbnail can receive this hint.
                    let _ = client.ensure_video_thumbnail_hint(&remote, &jpeg).await;
                }
            });
        }
    }
    if job.cleanup_verified && !job.path.exists() {
        if live.drive.auto_copy {
            let _ = clipboard::copy_text(&link);
        }
        return Ok(());
    }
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

fn recover_completed_receipts(paths: &Paths, jobs: &[Job]) {
    for hint in jobs
        .iter()
        .filter(|job| !job.complete && job.cleanup_verified)
    {
        let Ok(_guard) = QUEUE_LOCK.lock() else {
            return;
        };
        let Ok(active) = ACTIVE.lock() else { return };
        if active.as_ref().is_some_and(|entry| entry.0 == hint.id) {
            continue;
        }
        // Reload under the claim lock, rather than saving a stale snapshot.
        let Some(mut job) = read_job(&path_for(paths, hint.id)) else {
            continue;
        };
        if job.id == hint.id && !job.complete {
            let _ = reconcile_missing_receipt(paths, &mut job);
        }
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
        let jobs = all_jobs(&paths);
        recover_completed_receipts(&paths, &jobs);
        if current.drive.auto_upload || jobs.iter().any(|j| j.manual && !j.complete) {
            if let Ok((creds, drive)) = client(&current, &paths) {
                if let Ok(Some(session)) = drive.session_id() {
                    let Ok(drive) = drive.bind_session(session) else {
                        continue;
                    };
                    for hint in due_jobs(&paths, &creds.profile, session, current.drive.auto_upload)
                        .into_iter()
                        .take(3)
                    {
                        let live = cfg.borrow().clone();
                        if *stop.borrow()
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
                        let Ok(Some((mut job, _claim))) = claim_job(
                            &paths,
                            hint.id,
                            &creds.profile,
                            session,
                            live.drive.auto_upload,
                        ) else {
                            continue;
                        };
                        say(&up, "Uploading saved clip...");
                        let manual = job.manual;
                        let profile = job.owner_profile.clone();
                        let result = tokio::select! {
                            biased;
                            _ = wait_for_upload_stop(cfg.clone(), stop.clone(), manual, profile) => None,
                            result = process(&paths, &mut job, &drive, &cfg, &up) => Some(result),
                        };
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

    fn retry_lookup_fixture() -> Result<(tempfile::TempDir, Paths)> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_owned(),
        };
        fs::create_dir(paths.local.join("queue"))?;
        Ok((temp, paths))
    }

    fn baseline_retry_lookup(paths: &Paths, key: Uuid) -> Option<Job> {
        all_jobs(paths)
            .into_iter()
            .find(|j| j.id == key && !j.complete)
    }

    fn assert_retry_lookup(paths: &Paths, key: Uuid, expected: Option<Uuid>) {
        assert_eq!(
            baseline_retry_lookup(paths, key).map(|job| job.id),
            expected
        );
        assert_eq!(find_retryable_job(paths, key).map(|job| job.id), expected);
    }

    #[test]
    fn exact_retry_lookup_matches_baseline_and_reads_fresh_checkpoint() -> Result<()> {
        let (_temp, paths) = retry_lookup_fixture()?;
        let mut job = fake_job(paths.local.join("target.mp4"));
        let decoy = fake_job(paths.local.join("decoy.mp4"));
        fs::write(path_for(&paths, decoy.id), seal_job(&decoy)?)?;
        let path = path_for(&paths, job.id);
        job.state.bytes_done = 123;
        fs::write(&path, seal_job(&job)?)?;
        assert_retry_lookup(&paths, job.id, Some(job.id));
        assert_eq!(
            find_retryable_job(&paths, job.id).unwrap().state.bytes_done,
            123
        );

        // A newly written checkpoint is authoritative, never a cached job.
        job.state.bytes_done = 456;
        atomic_write(&path, &seal_job(&job)?)?;
        assert_eq!(
            find_retryable_job(&paths, job.id).unwrap().state.bytes_done,
            456
        );
        job.complete = true;
        atomic_write(&path, &seal_job(&job)?)?;
        assert_retry_lookup(&paths, job.id, None);

        fs::remove_file(&path)?;
        assert_retry_lookup(&paths, job.id, None);
        assert_retry_lookup(&paths, Uuid::new_v4(), None);
        Ok(())
    }

    #[test]
    fn exact_retry_lookup_rejects_mismatch_and_case_alias_even_on_windows() -> Result<()> {
        let (_temp, paths) = retry_lookup_fixture()?;
        let mut job = fake_job(paths.local.join("target.mp4"));
        job.id = Uuid::parse_str("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")?;
        let expected = path_for(&paths, job.id);
        let uppercase = paths
            .local
            .join("queue")
            .join(format!("{}.dpapi", job.id.to_string().to_uppercase()));
        assert_ne!(expected, uppercase);
        fs::write(&uppercase, seal_job(&job)?)?;
        assert_retry_lookup(&paths, job.id, None);
        fs::remove_file(&uppercase)?;

        let other = fake_job(paths.local.join("different.mp4"));
        fs::write(&expected, seal_job(&other)?)?;
        assert_retry_lookup(&paths, job.id, None);
        assert_retry_lookup(&paths, other.id, None);

        fs::write(&expected, b"not encrypted")?;
        assert_retry_lookup(&paths, job.id, None);
        let legacy = paths.local.join("queue").join(format!("{}.json", job.id));
        fs::write(&legacy, serde_json::to_vec(&job)?)?;
        assert_retry_lookup(&paths, job.id, None);
        Ok(())
    }

    #[test]
    fn exact_retry_lookup_refuses_unreadable_directory_and_no_queue() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_owned(),
        };
        let key = Uuid::new_v4();
        assert_retry_lookup(&paths, key, None);
        fs::write(paths.local.join("queue"), b"not a directory")?;
        assert_retry_lookup(&paths, key, None);
        Ok(())
    }

    #[test]
    #[ignore = "Synthetic DPAPI queue retry benchmark; run explicitly in isolation"]
    fn benchmark_exact_retry_lookup() -> Result<()> {
        use std::{hint::black_box, time::Instant};

        fn measure(
            paths: &Paths,
            key: Uuid,
            expected: Option<Uuid>,
            count: usize,
            case: &str,
        ) -> Result<()> {
            // Warm both paths against exactly the same data, then alternate
            // order so disk/DPAPI warm-up doesn't selectively benefit one.
            assert_retry_lookup(paths, key, expected);
            let mut baseline_ms = Vec::new();
            let mut exact_ms = Vec::new();
            for round in 0..6 {
                let mut baseline = || {
                    let start = Instant::now();
                    let found = black_box(baseline_retry_lookup(paths, key));
                    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                    assert_eq!(found.map(|job| job.id), expected);
                    baseline_ms.push(elapsed);
                };
                let mut exact = || {
                    let start = Instant::now();
                    let found = black_box(find_retryable_job(paths, key));
                    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                    assert_eq!(found.map(|job| job.id), expected);
                    exact_ms.push(elapsed);
                };
                if round % 2 == 0 {
                    baseline();
                    exact();
                } else {
                    exact();
                    baseline();
                }
            }
            baseline_ms.sort_by(f64::total_cmp);
            exact_ms.sort_by(f64::total_cmp);
            println!(
                "fixtures={count} case={case} baseline_median_ms={:.3} exact_median_ms={:.3}",
                (baseline_ms[2] + baseline_ms[3]) / 2.0,
                (exact_ms[2] + exact_ms[3]) / 2.0,
            );
            Ok(())
        }

        for count in [0, 10, 100, 1000] {
            let (_temp, paths) = retry_lookup_fixture()?;
            let mut target = None;
            let mut mismatch_path = None;
            let mut mismatch_bytes = None;
            for i in 0..count {
                let job = fake_job(paths.local.join(format!("synthetic-{i}.mp4")));
                let path = path_for(&paths, job.id);
                let bytes = seal_job(&job)?;
                fs::write(&path, &bytes)?;
                if i == count / 2 {
                    target = Some(job.id);
                    mismatch_path = Some(path);
                    mismatch_bytes = Some(bytes);
                }
            }
            if let Some(key) = target {
                measure(&paths, key, Some(key), count, "correct")?;
            }
            let missing = Uuid::new_v4();
            measure(&paths, missing, None, count, "missing")?;
            // Keep the number of sealed fixtures exactly the same: rename the
            // target record to a different UUID, preserving its sealed bytes.
            // At count=0 there is no non-empty mismatch case.
            if let (Some(path), Some(bytes)) = (mismatch_path, mismatch_bytes) {
                let wrong_key = Uuid::new_v4();
                let wrong_path = path_for(&paths, wrong_key);
                fs::rename(&path, &wrong_path)?;
                assert_eq!(fs::read(&wrong_path)?, bytes);
                measure(&paths, wrong_key, None, count, "mismatch")?;
            }
        }
        Ok(())
    }

    #[test]
    fn complete_job_without_matching_receipt_cannot_claim_uploaded() {
        let mut job = fake_job(PathBuf::from("fixture.mp4"));
        job.complete = true;
        job.state.file_id = Some("fixture-id".into());
        let mut meta = catalog::ClipMeta::default();
        assert!(!completed_job_receipt_matches(&job, &meta));
        meta.uploaded = true;
        meta.drive_file = Some("fixture-id".into());
        assert!(!completed_job_receipt_matches(&job, &meta));
        meta.link = Some("https://drive.google.com/file/d/other-id/view".into());
        assert!(!completed_job_receipt_matches(&job, &meta));
        meta.link = Some("https://drive.google.com/file/d/fixture-id/view".into());
        assert!(completed_job_receipt_matches(&job, &meta));
    }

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
            cloud_only_sha256: None,
            cleanup_verified: false,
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
    #[ignore = "requires native private AppData ACL and DPAPI outside a restricted test sandbox"]
    fn verified_receipt_deletes_only_exact_new_staging_file() -> Result<()> {
        let root = crate::ui_ipc::known_local_appdata()?;
        let fixture = crate::ui_ipc::ensure_private_app_dir(
            &root,
            &format!("RustyClip-cloud-test-{}", Uuid::new_v4().simple()),
        )?;
        let paths = Paths {
            config: fixture.join("config.toml"),
            local: fixture.clone(),
        };
        let dir = catalog::staging_dir(&paths)?;
        let staged = dir.join("fixture.mp4");
        let historical = fixture.join("historical.mp4");
        fs::write(&staged, b"synthetic staged bytes")?;
        fs::write(&historical, b"historical clip")?;
        let mut job = fake_job(staged.clone());
        let stamp = clip_stamp(&staged)?;
        let hash = validate_open_staging(&mut open_staged(&paths, &staged, false)?, &stamp, None)?;
        job.original_stamp = Some(stamp);
        job.cloud_only_sha256 = Some(hash);
        assert!(remove_verified_staging(&paths, &job).is_err());
        assert!(staged.exists());
        job.state.file_id = Some("fixture-remote-id".into());
        job.state.uploaded = true;
        job.cleanup_verified = true;
        let mut wrong = job.clone();
        wrong.path = historical.clone();
        assert!(remove_verified_staging(&paths, &wrong).is_err());
        assert!(historical.exists());
        remove_verified_staging(&paths, &job)?;
        assert!(!staged.exists());
        assert_eq!(fs::read(&historical)?, b"historical clip");
        // Test-created fixture is inspected before removal; no recursive operation.
        fs::remove_file(historical)?;
        fs::remove_dir(dir)?;
        fs::remove_dir(fixture)?;
        Ok(())
    }

    #[test]
    fn missing_grant_is_not_reported_as_waiting_to_upload() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut job = fake_job(temp.path().join("fixture.mp4"));
        assert_eq!(grant_problem(&job, None), Some(GrantProblem::Missing));
        let current = (job.owner_profile.clone(), job.owner_session.unwrap());
        assert_eq!(grant_problem(&job, Some(&current)), None);
        let different = (job.owner_profile.clone(), Uuid::new_v4());
        assert_eq!(
            grant_problem(&job, Some(&different)),
            Some(GrantProblem::Different)
        );
        job.owner_session = None;
        assert_eq!(grant_problem(&job, None), Some(GrantProblem::Legacy));
        job.complete = true;
        assert_eq!(grant_problem(&job, None), None);
        Ok(())
    }

    #[test]
    fn missing_staging_receipt_can_reconcile_only_exact_verified_catalog_link() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_owned(),
        };
        let staged = temp.path().join("fixture.mp4");
        let mut job = fake_job(staged.clone());
        job.state.file_id = Some("fixture-id".into());
        job.state.uploaded = true;
        job.cloud_only_sha256 = Some("a".repeat(64));
        assert!(!missing_verified_receipt(&paths, &job)?);
        job.cleanup_verified = true;
        assert!(missing_verified_receipt(&paths, &job).is_err());
        catalog::update(&paths, "fixture.mp4", |m| {
            m.uploaded = true;
            m.drive_file = Some("fixture-id".into());
            m.link = Some("https://drive.google.com/file/d/other-id/view".into());
        })?;
        assert!(missing_verified_receipt(&paths, &job).is_err());
        catalog::update(&paths, "fixture.mp4", |m| {
            m.link = Some("https://drive.google.com/file/d/fixture-id/view".into());
        })?;
        assert!(missing_verified_receipt(&paths, &job)?);
        fs::write(&staged, b"still local")?;
        assert!(!missing_verified_receipt(&paths, &job)?);
        assert_eq!(fs::read(staged)?, b"still local");
        Ok(())
    }

    #[test]
    fn manual_promotion_respects_original_grant_and_destination() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("fixture.mp4");
        fs::write(&path, b"fixture")?;
        let mut job = fake_job(path.clone());
        job.original_stamp = Some(clip_stamp(&path)?);
        job.manual = false;
        let profile = job.owner_profile.clone();
        let folder = job.folder.clone();
        let session = job.owner_session.unwrap();
        assert!(!eligible(&job, &profile, session, false, 1));
        assert!(promote_manual(&mut job, &profile, Uuid::new_v4(), &folder).is_err());
        assert!(promote_manual(&mut job, &profile, session, "other-folder").is_err());
        assert!(!job.manual);
        assert!(promote_manual(&mut job, &profile, session, &folder)?);
        assert!(eligible(&job, &profile, session, false, 1));
        Ok(())
    }
    #[test]
    fn retry_state_changes_are_revalidated_before_claim() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut job = fake_job(temp.path().join("fixture.mp4"));
        let session = job.owner_session.unwrap();
        assert!(eligible(&job, &job.owner_profile, session, false, 100));
        job.manual = false;
        assert!(!eligible(&job, &job.owner_profile, session, false, 100));
        job.next_attempt = 200;
        assert!(!eligible(&job, &job.owner_profile, session, true, 100));
        job.next_attempt = 0;
        job.complete = true;
        assert!(!eligible(&job, &job.owner_profile, session, true, 100));
        Ok(())
    }

    #[test]
    fn legacy_job_has_no_cloud_cleanup_authority() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("historical.mp4");
        fs::write(&path, b"fixture never uploaded")?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_owned(),
        };
        let job = fake_job(path.clone());
        assert!(remove_verified_staging(&paths, &job).is_err());
        assert_eq!(fs::read(path)?, b"fixture never uploaded");
        Ok(())
    }

    #[test]
    fn staging_hash_rejects_modified_bytes_even_if_metadata_matches() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("staging.mp4");
        fs::write(&path, b"fixture")?;
        let stamp = clip_stamp(&path)?;
        let mut file = fs::File::open(&path)?;
        let actual = validate_open_staging(&mut file, &stamp, None)?;
        assert_eq!(actual.len(), 64);
        let mut file = fs::File::open(&path)?;
        assert!(validate_open_staging(&mut file, &stamp, Some(&"0".repeat(64))).is_err());
        assert_eq!(fs::read(path)?, b"fixture");
        Ok(())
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
    fn queue_deduplicates_same_file_with_path_aliases() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let sub = dir.path().join("sub");
        fs::create_dir(&sub)?;
        let clip = dir.path().join("same.mp4");
        let different = dir.path().join("other.mp4");
        fs::write(&clip, b"fixture")?;
        fs::write(&different, b"fixture")?;
        assert!(same_local_clip(&clip, &sub.join("..").join("same.mp4")));
        assert!(!same_local_clip(&clip, &different));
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
        assert!(drive_link_matches(
            "https://drive.google.com/file/d/abc/view?usp=sharing",
            "abc"
        ));
        assert!(!drive_link_matches(
            "https://drive.google.com/file/d/other/view",
            "abc"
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
