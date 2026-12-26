use crate::{
    config::{atomic_write, Paths},
    ui_model::{AppEvent, Snapshot, UiCommand},
};
use anyhow::{anyhow, bail, Context, Result};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;

/// Security-sensitive storage always uses OS-known profile folders, not caller-supplied
/// `%LOCALAPPDATA%` strings. Portable capture profiles may remain anywhere, but IPC and
/// Drive authorization require a local NTFS directory with a user-only DACL.
mod private_storage {
    use anyhow::{ensure, Context, Result};
    use std::{
        ffi::{c_void, OsString},
        fs,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::{Component, Path, PathBuf},
        ptr,
    };
    use windows_sys::{
        core::GUID,
        Win32::{
            Foundation::{CloseHandle, LocalFree, HANDLE},
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                },
                EqualSid, GetAce, GetFileSecurityW, GetSecurityDescriptorDacl,
                GetSecurityDescriptorOwner, GetTokenInformation, IsWellKnownSid, TokenUser,
                WinBuiltinAdministratorsSid, WinCreatorOwnerSid, WinLocalSystemSid,
                ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, INHERIT_ONLY_ACE,
                OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
            },
            Storage::FileSystem::{
                CreateDirectoryW, GetDriveTypeW, GetVolumeInformationW, GetVolumePathNameW,
            },
            System::{
                Com::CoTaskMemFree,
                Threading::{GetCurrentProcess, OpenProcessToken},
            },
            UI::Shell::{FOLDERID_LocalAppData, FOLDERID_RoamingAppData, SHGetKnownFolderPath},
        },
    };

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn check(result: i32, action: &'static str) -> Result<()> {
        if result == 0 {
            Err(std::io::Error::last_os_error()).context(action)
        } else {
            Ok(())
        }
    }

    unsafe fn wide_owned(value: *const u16) -> Result<OsString> {
        ensure!(!value.is_null(), "Windows returned no profile path.");
        let len = (0..32768)
            .find(|&n| *value.add(n) == 0)
            .context("Windows profile string is too long")?;
        Ok(OsString::from_wide(std::slice::from_raw_parts(value, len)))
    }

    fn known_folder(id: &GUID) -> Result<PathBuf> {
        let mut output: *mut u16 = ptr::null_mut();
        let hr = unsafe { SHGetKnownFolderPath(id, 0, ptr::null_mut(), &mut output) };
        ensure!(
            hr >= 0 && !output.is_null(),
            "Windows did not provide a private profile folder."
        );
        let value = unsafe {
            let value = wide_owned(output);
            CoTaskMemFree(output.cast());
            value?
        };
        let dir = PathBuf::from(value).canonicalize()?;
        require_local_ntfs(&dir)?;
        Ok(dir)
    }

    pub(super) fn local_root() -> Result<PathBuf> {
        known_folder(&FOLDERID_LocalAppData)
    }
    pub(super) fn roaming_root() -> Result<PathBuf> {
        known_folder(&FOLDERID_RoamingAppData)
    }

    fn require_local_ntfs(path: &Path) -> Result<()> {
        let mut volume = vec![0_u16; 32768];
        check(
            unsafe {
                GetVolumePathNameW(
                    wide(path).as_ptr(),
                    volume.as_mut_ptr(),
                    volume.len() as u32,
                )
            },
            "could not identify the profile filesystem",
        )?;
        // DRIVE_FIXED = 3. Refuse network shares and removable media for sensitive state.
        ensure!(
            unsafe { GetDriveTypeW(volume.as_ptr()) } == 3,
            "Private RustyClip storage requires a local fixed drive."
        );
        let mut filesystem = [0_u16; 32];
        let mut flags = 0;
        check(
            unsafe {
                GetVolumeInformationW(
                    volume.as_ptr(),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut flags,
                    filesystem.as_mut_ptr(),
                    filesystem.len() as u32,
                )
            },
            "could not verify the profile filesystem",
        )?;
        let end = filesystem
            .iter()
            .position(|&i| i == 0)
            .unwrap_or(filesystem.len());
        ensure!(
            String::from_utf16_lossy(&filesystem[..end]).eq_ignore_ascii_case("NTFS")
                && flags & 8 != 0,
            "Private RustyClip storage requires NTFS with persistent ACLs."
        );
        Ok(())
    }

    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    struct LocalAllocation(*mut c_void);
    impl Drop for LocalAllocation {
        fn drop(&mut self) {
            unsafe {
                LocalFree(self.0);
            }
        }
    }

    fn with_user_sid<T>(f: impl FnOnce(PSID) -> Result<T>) -> Result<T> {
        let mut handle = ptr::null_mut();
        check(
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) },
            "could not identify the Windows user",
        )?;
        let token = Token(handle);
        let mut size = 0_u32;
        unsafe {
            GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut size);
        }
        ensure!(
            size > 0 && size <= 64 * 1024,
            "Windows returned an invalid user token size."
        );
        let mut words = vec![0_usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        check(
            unsafe {
                GetTokenInformation(
                    token.0,
                    TokenUser,
                    words.as_mut_ptr().cast(),
                    size,
                    &mut size,
                )
            },
            "could not read the Windows user SID",
        )?;
        let user = unsafe { &*words.as_ptr().cast::<TOKEN_USER>() };
        ensure!(
            !user.User.Sid.is_null(),
            "Windows returned an empty user SID."
        );
        f(user.User.Sid)
    }

    fn trusted_sid(sid: PSID, current: PSID) -> bool {
        !sid.is_null()
            && unsafe {
                EqualSid(sid, current) != 0
                    || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
            }
    }

    pub(super) fn verify_acl(path: &Path) -> Result<()> {
        let name = wide(path);
        let requested = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut size = 0_u32;
        unsafe {
            GetFileSecurityW(name.as_ptr(), requested, ptr::null_mut(), 0, &mut size);
        }
        ensure!(
            size > 0 && size <= 1024 * 1024,
            "Could not verify RustyClip profile privacy."
        );
        let mut words = vec![0_usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        let sd = words.as_mut_ptr().cast();
        check(
            unsafe { GetFileSecurityW(name.as_ptr(), requested, sd, size, &mut size) },
            "could not read the profile access control list",
        )?;
        let mut owner: PSID = ptr::null_mut();
        let mut owner_default = 0;
        check(
            unsafe { GetSecurityDescriptorOwner(sd, &mut owner, &mut owner_default) },
            "could not verify profile ownership",
        )?;
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut present = 0;
        let mut defaulted = 0;
        check(
            unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) },
            "could not verify private profile access",
        )?;
        ensure!(
            present != 0 && !dacl.is_null(),
            "RustyClip profile has no restrictive access control list."
        );
        with_user_sid(|current| {
            ensure!(
                trusted_sid(owner, current),
                "RustyClip profile is owned by an unexpected Windows identity."
            );
            let count = unsafe { (*dacl).AceCount } as u32;
            let mut current_allowed = false;
            for i in 0..count {
                let mut raw = ptr::null_mut();
                check(
                    unsafe { GetAce(dacl, i, &mut raw) },
                    "could not verify a profile access entry",
                )?;
                ensure!(!raw.is_null(), "Invalid profile access entry.");
                let header = unsafe { &*raw.cast::<ACE_HEADER>() };
                // Standard allow/deny ACEs. Reject unfamiliar grants, rather than guessing
                // whether conditional/object ACEs expose the profile to other identities.
                match header.AceType {
                    1 => continue, // ACCESS_DENIED_ACE_TYPE does not broaden access
                    0 => {
                        let ace = raw.cast::<ACCESS_ALLOWED_ACE>();
                        let sid: PSID = unsafe { ptr::addr_of_mut!((*ace).SidStart).cast() };
                        let inherit_only = (header.AceFlags as u32 & INHERIT_ONLY_ACE) != 0;
                        let creator_owner =
                            inherit_only && unsafe { IsWellKnownSid(sid, WinCreatorOwnerSid) != 0 };
                        ensure!(trusted_sid(sid, current) || creator_owner,
                            "RustyClip profile grants access to other Windows identities. Cloud and private IPC require a private NTFS profile.");
                        current_allowed |= !inherit_only && unsafe { EqualSid(sid, current) != 0 };
                    }
                    _ => anyhow::bail!("RustyClip profile has an unrecognized access grant."),
                }
            }
            ensure!(
                current_allowed,
                "RustyClip profile lacks an explicit current-user access grant."
            );
            Ok(())
        })
    }

    pub(super) fn private_child(parent: &Path, name: &str) -> Result<PathBuf> {
        let mut components = Path::new(name).components();
        ensure!(
            matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none(),
            "Invalid private storage folder name."
        );
        let parent = parent.canonicalize()?;
        require_local_ntfs(&parent)?;
        let path = parent.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(
                meta.file_type().is_dir() && !meta.file_type().is_symlink(),
                "Private storage is not a regular directory."
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                with_user_sid(|sid| {
                    let mut raw_sid = ptr::null_mut();
                    check(
                        unsafe { ConvertSidToStringSidW(sid, &mut raw_sid) },
                        "could not format the current user SID",
                    )?;
                    let _sid_allocation = LocalAllocation(raw_sid.cast());
                    let user = unsafe { wide_owned(raw_sid)? }
                        .to_string_lossy()
                        .into_owned();
                    let sddl: Vec<u16> =
                        format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{user})")
                            .encode_utf16()
                            .chain(std::iter::once(0))
                            .collect();
                    let mut descriptor = ptr::null_mut();
                    check(
                        unsafe {
                            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                                sddl.as_ptr(),
                                1,
                                &mut descriptor,
                                ptr::null_mut(),
                            )
                        },
                        "could not build a private Windows access control list",
                    )?;
                    let _descriptor_allocation = LocalAllocation(descriptor);
                    let attrs = SECURITY_ATTRIBUTES {
                        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                        lpSecurityDescriptor: descriptor,
                        bInheritHandle: 0,
                    };
                    if unsafe { CreateDirectoryW(wide(&path).as_ptr(), &attrs) } == 0 {
                        let error = std::io::Error::last_os_error();
                        // Another app process may have created the same folder first. The
                        // canonical and ACL checks below still apply to that directory.
                        if error.kind() != std::io::ErrorKind::AlreadyExists {
                            return Err(error.into());
                        }
                    }
                    Ok(())
                })?;
            }
            Err(error) => return Err(error.into()),
        }
        let resolved = path.canonicalize()?;
        ensure!(
            resolved == path,
            "Private storage was redirected to another path."
        );
        verify_acl(&resolved)?;
        Ok(resolved)
    }

    fn verify_beneath(root: &Path, path: &Path) -> Result<PathBuf> {
        let target = path
            .canonicalize()
            .context("Private profile does not exist yet")?;
        let relative = target.strip_prefix(root).context("RustyClip cloud requires a private Windows AppData profile, not a shared or portable folder")?;
        ensure!(
            !relative.as_os_str().is_empty(),
            "Use a dedicated RustyClip profile folder."
        );
        let mut current = root.to_path_buf();
        for part in relative.components() {
            current.push(part);
            let meta = fs::symlink_metadata(&current)?;
            ensure!(
                !meta.file_type().is_symlink(),
                "Private profile contains a redirected path."
            );
            verify_acl(&current)?;
        }
        require_local_ntfs(&target)?;
        Ok(target)
    }

    pub(super) fn cloud_profile(paths: &super::Paths) -> Result<()> {
        let local = local_root()?;
        let roaming = roaming_root()?;
        let data = verify_beneath(&local, &paths.local)?;
        let config_parent = paths
            .config
            .parent()
            .context("Missing RustyClip configuration directory")?;
        if verify_beneath(&local, config_parent).is_err() {
            verify_beneath(&roaming, config_parent)?;
        }
        if paths.config.exists() {
            if verify_beneath(&local, &paths.config).is_err() {
                verify_beneath(&roaming, &paths.config)?;
            }
        }
        for child in ["oauth", "queue"] {
            let path = data.join(child);
            if path.exists() {
                private_child(&data, child)?;
            }
        }
        Ok(())
    }

    pub(super) fn secure_storage_child(parent: &Path, name: &str) -> Result<PathBuf> {
        // The parent must already satisfy the verified private-profile policy.
        verify_acl(parent)?;
        private_child(parent, name)
    }

    pub(super) fn prepare_default() -> Result<()> {
        // First-run app folders are private from their creation. Do NOT modify permissions
        // on historical app folders; those remain usable for local recording even when
        // the cloud-profile verification subsequently rejects them.
        for root in [local_root()?, roaming_root()?] {
            if !root.join("RimfallClip").exists() {
                private_child(&root, "RimfallClip")?;
            }
        }
        Ok(())
    }
}

pub(crate) fn known_local_appdata() -> Result<PathBuf> {
    private_storage::local_root()
}
pub(crate) fn known_roaming_appdata() -> Result<PathBuf> {
    private_storage::roaming_root()
}
pub(crate) fn ensure_private_app_dir(parent: &Path, name: &str) -> Result<PathBuf> {
    private_storage::private_child(parent, name)
}
pub(crate) fn prepare_private_default_profile() -> Result<()> {
    private_storage::prepare_default()
}
pub(crate) fn require_private_cloud_profile(paths: &Paths) -> Result<()> {
    private_storage::cloud_profile(paths)
}
pub(crate) fn secure_storage_child(parent: &Path, name: &str) -> Result<PathBuf> {
    private_storage::secure_storage_child(parent, name)
}
pub(crate) fn verify_private_acl(path: &Path) -> Result<()> {
    private_storage::verify_acl(path)
}

/// The dashboard's UUID session is not an authentication secret. Keep its file IPC in
/// a private OS-known per-user directory even when capture uses a shared portable USB.
/// Hash the profile path to distinguish concurrent isolated profiles without exposing it.
pub(crate) fn private_base(paths: &Paths) -> Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    let root = known_local_appdata()?;
    let app = ensure_private_app_dir(&root, "RustyClip-Ipc")?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    paths.local.hash(&mut hasher);
    ensure_private_app_dir(&app, &format!("{:016x}", hasher.finish()))
}

const MAX_PACKET: u64 = 4 * 1024 * 1024;
const MAX_STATE: u64 = 16 * 1024 * 1024;

// Keep writer and reader on the same bound. Serializing into a limited writer
// also avoids allocating an arbitrarily large packet from an imported catalog.
fn encode_state(snap: &Snapshot, limit: usize) -> Option<Vec<u8>> {
    struct Limited {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Limited {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if data.len() > self.limit.saturating_sub(self.bytes.len()) {
                return Err(std::io::Error::other(
                    "Dashboard state exceeds packet limit",
                ));
            }
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn serialize(snap: &Snapshot, limit: usize) -> Option<Vec<u8>> {
        let mut out = Limited {
            bytes: Vec::new(),
            limit,
        };
        serde_json::to_writer(&mut out, snap).ok()?;
        Some(out.bytes)
    }
    if let Some(bytes) = serialize(snap, limit) {
        return Some(bytes);
    }
    // Catalog clips are already newest-first. Keep a deterministic prefix of
    // both collections until the packet fits; the durable records are untouched.
    let mut reduced = snap.clone();
    reduced.catalog_truncated = true;
    while !reduced.clips.is_empty() || !reduced.uploads.is_empty() {
        reduced.clips.truncate(reduced.clips.len() / 2);
        reduced.uploads.truncate(reduced.uploads.len() / 2);
        if let Some(bytes) = serialize(&reduced, limit) {
            return Some(bytes);
        }
    }
    // A pathological non-catalog field must not masquerade as usable settings.
    let unavailable = Snapshot {
        state_error: Some("Dashboard data exceeds its safe size limit. Recorder operations are unavailable here; use the tray.".into()),
        ..Snapshot::default()
    };
    serialize(&unavailable, limit)
}
const HEARTBEAT: Duration = Duration::from_secs(5);
struct Session {
    root: PathBuf,
    child: Child,
    next_event: u64,
    previous_state: Vec<u8>,
    last_write: Instant,
}
#[derive(Default)]
pub struct LiveStatus {
    pub hotkey: String,
    pub seconds: u32,
    pub recording: bool,
    pub paused: bool,
    // Set by the capture worker only after capture is confirmed stopped.
    pub capture_quiescent: bool,
    pub status: String,
    pub auth_busy: bool,
    pub auth_can_cancel: bool,
    pub auth_message: String,
    pub auth_epoch: u64,
    pub game: crate::game_detection::GameInfo,
    pub game_history: std::collections::VecDeque<(Instant, crate::game_detection::GameInfo)>,
    pub game_artwork: Option<PathBuf>,
    pub game_icon: Option<PathBuf>,
    pub(crate) detected_window: Option<crate::game_detection::DetectedWindow>,
    pub system_audio_level: Option<f32>,
    pub loopback_status: Option<(u32, bool)>,
    pub mic_audio_level: Option<f32>,
    pub audio_outputs: Vec<(String, String)>,
    pub voice: crate::ui_model::VoiceInfo,
}
impl LiveStatus {
    pub fn remember_game(&mut self, now: Instant, game: &crate::game_detection::GameInfo) {
        if !self.recording || self.paused {
            self.game_history.clear();
            return;
        }
        self.game_history.push_back((now, game.clone()));
        while self
            .game_history
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > Duration::from_secs(305))
            || self.game_history.len() > 310
        {
            self.game_history.pop_front();
        }
    }

    /// Approximate the dominant game during the saved replay interval using
    /// timestamped foreground samples. Tie-break in favor of the newest sample.
    pub fn replay_game(&self, now: Instant, seconds: u32) -> crate::game_detection::GameInfo {
        let mut counts = std::collections::HashMap::<
            &str,
            (usize, usize, &crate::game_detection::GameInfo),
        >::new();
        for (index, (time, game)) in self.game_history.iter().enumerate() {
            if now.saturating_duration_since(*time) <= Duration::from_secs(u64::from(seconds)) {
                let item = counts.entry(&game.id).or_insert((0, index, game));
                item.0 += 1;
                item.1 = index;
                item.2 = game;
            }
        }
        counts
            .values()
            .max_by_key(|(count, recent, _)| (*count, *recent))
            .map(|(_, _, game)| (*game).clone())
            .unwrap_or_else(|| self.game.clone())
    }
}
pub struct Bridge {
    base: Option<PathBuf>,
    session: Mutex<Option<Session>>,
    pub live: Mutex<LiveStatus>,
    pub(crate) toggle_pending: Arc<AtomicBool>,
    pub(crate) clip_pending: Arc<AtomicBool>,
    pub(crate) voice_event_pending: Arc<AtomicBool>,
    pub(crate) voice_test_pending: Arc<AtomicBool>,
}
impl Bridge {
    pub fn new(paths: Paths) -> Result<Self> {
        // If a Windows profile cannot provide private file IPC, do not fall back to
        // the portable/shared profile. Keep the local tray recorder and legacy controls usable.
        Ok(Self {
            base: private_base(&paths).ok(),
            session: Mutex::new(None),
            live: Mutex::new(LiveStatus::default()),
            toggle_pending: Arc::new(AtomicBool::new(false)),
            clip_pending: Arc::new(AtomicBool::new(false)),
            voice_event_pending: Arc::new(AtomicBool::new(false)),
            voice_test_pending: Arc::new(AtomicBool::new(false)),
        })
    }
    pub fn capture_allows_auth(&self) -> bool {
        self.live.lock().is_ok_and(|live| {
            live.capture_quiescent
                && !self.toggle_pending.load(Ordering::Acquire)
                && !self.clip_pending.load(Ordering::Acquire)
        })
    }
    pub fn begin_auth(&self, cancellable: bool, requires_pause: bool, message: &str) -> bool {
        let Ok(mut live) = self.live.lock() else {
            return false;
        };
        if live.auth_busy
            || self.clip_pending.load(Ordering::Acquire)
            || (requires_pause
                && (!live.capture_quiescent || self.toggle_pending.load(Ordering::Acquire)))
        {
            return false;
        }
        live.auth_busy = true;
        live.auth_can_cancel = cancellable;
        live.auth_message = message.to_owned();
        true
    }
    pub fn finish_auth(&self, message: &str) {
        if let Ok(mut live) = self.live.lock() {
            live.auth_busy = false;
            live.auth_can_cancel = false;
            live.auth_message = message.to_owned();
            live.auth_epoch = live.auth_epoch.wrapping_add(1);
        }
    }
    pub fn auth_can_cancel(&self) -> bool {
        self.live.lock().is_ok_and(|live| live.auth_can_cancel)
    }
    pub fn launch(&self) -> Result<()> {
        let base = self.base.as_ref().context("Private dashboard storage is unavailable. Use the local tray controls on this profile.")?;
        verify_private_acl(base)?;
        let mut slot = self
            .session
            .lock()
            .map_err(|_| anyhow!("dashboard session unavailable"))?;
        if let Some(s) = slot.as_mut() {
            if s.child.try_wait()?.is_none() {
                let _ = atomic_write(&s.root.join("activate"), b"1");
                return Ok(());
            }
        }
        if let Some(old) = slot.take() {
            cleanup(base, &old.root);
        }
        let id = Uuid::new_v4().simple().to_string();
        let root = ensure_private_app_dir(base, &id)?;
        for folder in ["cmd", "events"] {
            ensure_private_app_dir(&root, folder)?;
        }
        let child = Command::new(std::env::current_exe()?)
            .args(["--studio", &id])
            .spawn()
            .context("open the native clip dashboard")?;
        *slot = Some(Session {
            root,
            child,
            next_event: 0,
            previous_state: Vec::new(),
            last_write: Instant::now(),
        });
        Ok(())
    }
    pub fn active(&self) -> bool {
        let Ok(mut slot) = self.session.lock() else {
            return false;
        };
        let active = slot
            .as_mut()
            .is_some_and(|s| s.child.try_wait().ok() == Some(None));
        if !active {
            if let Some(old) = slot.take() {
                if let Some(base) = &self.base {
                    cleanup(base, &old.root);
                }
            }
        }
        active
    }
    pub fn commands(&self) -> Vec<UiCommand> {
        let Some(root) = self
            .session
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.root.join("cmd")))
        else {
            return Vec::new();
        };
        drain(&root, 48)
    }
    pub fn event(&self, event: &AppEvent) {
        if let Ok(mut g) = self.session.lock() {
            if let Some(s) = g.as_mut() {
                if s.child.try_wait().ok() != Some(None) {
                    return;
                }
                let dir = s.root.join("events");
                if let Ok(entries) = fs::read_dir(&dir) {
                    let mut files = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
                        .collect::<Vec<_>>();
                    files.sort();
                    while files.len() > 90 {
                        let old = files.remove(0);
                        let _ = fs::remove_file(old);
                    }
                }
                let name = format!("{:020}.json", s.next_event);
                s.next_event += 1;
                if let Ok(bytes) = serde_json::to_vec(event) {
                    let _ = atomic_write(&dir.join(name), &bytes);
                }
            }
        }
    }
    pub fn snapshot(&self, snap: &Snapshot) {
        if let Ok(mut g) = self.session.lock() {
            if let Some(s) = g.as_mut() {
                if let Some(bytes) = encode_state(snap, MAX_STATE as usize) {
                    if (bytes != s.previous_state || s.last_write.elapsed() >= HEARTBEAT)
                        && atomic_write(&s.root.join("state.json"), &bytes).is_ok()
                    {
                        s.previous_state = bytes;
                        s.last_write = Instant::now();
                    }
                }
            }
        }
    }
    pub fn shutdown(&self) {
        if let Ok(mut g) = self.session.lock() {
            if let Some(mut s) = g.take() {
                let _ = s.child.kill();
                let _ = s.child.wait();
                if let Some(base) = &self.base {
                    cleanup(base, &s.root);
                }
            }
        }
    }
}

fn session_path(base: &Path, token: &str) -> Result<PathBuf> {
    if token.len() != 32
        || !token.bytes().all(|b| b.is_ascii_hexdigit())
        || Uuid::parse_str(token).is_err()
    {
        bail!("invalid dashboard session")
    }
    Ok(base.join(token))
}
// Only delete files in a validated, directly owned session directory; never
// recursively traverse arbitrary directories or follow directory symlinks.
fn regular_direct_child(parent: &Path, child: &Path) -> bool {
    match (
        parent.canonicalize(),
        child.canonicalize(),
        child.file_name(),
    ) {
        (Ok(parent), Ok(child), Some(name)) => {
            child == parent.join(name)
                && child
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_dir())
        }
        _ => false,
    }
}

fn cleanup(base: &Path, root: &Path) {
    if !regular_direct_child(base, root)
        || root.parent() != Some(base)
        || !root
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|id| session_path(base, id).is_ok())
        || !root
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_dir())
    {
        return;
    }
    for name in ["state.json", "activate"] {
        let _ = fs::remove_file(root.join(name));
    }
    for folder in ["cmd", "events"] {
        let dir = root.join(folder);
        if !regular_direct_child(root, &dir) {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if e.file_type().is_ok_and(|t| t.is_file())
                    && p.extension().is_some_and(|x| x == "json")
                {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let _ = fs::remove_dir(dir);
    }
    let _ = fs::remove_dir(root);
}
fn read<T: serde::de::DeserializeOwned>(p: &Path, max: u64) -> Option<T> {
    let meta = p.symlink_metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > max {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(p)
        .ok()?
        .take(max + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}
fn drain<T: serde::de::DeserializeOwned>(dir: &Path, max: usize) -> Vec<T> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut list = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
        .collect::<Vec<_>>();
    list.sort();
    let mut out = Vec::new();
    for p in list.into_iter().take(max) {
        if let Some(row) = read(&p, MAX_PACKET) {
            out.push(row);
        }
        let _ = fs::remove_file(&p);
    }
    out
}

pub fn client(root: PathBuf, token: String) -> (Sender<UiCommand>, Receiver<AppEvent>) {
    let (req, commands) = mpsc::channel::<UiCommand>();
    let (events, out) = mpsc::channel::<AppEvent>();
    let start = session_path(&root, &token);
    let _ = thread::Builder::new()
        .name("rimfall-studio-bridge".into())
        .spawn(move || {
            let Ok(root) = start else { return };
            let mut seen: Option<SystemTime> = None;
            let mut seq = 0_u64;
            let mut last_contact = Instant::now();
            loop {
                match commands.recv_timeout(Duration::from_millis(150)) {
                    Ok(c) => {
                        for cmd in std::iter::once(c).chain(commands.try_iter().take(32)) {
                            seq += 1;
                            if let Ok(bytes) = serde_json::to_vec(&cmd) {
                                let p = root.join("cmd").join(format!("{seq:020}.json"));
                                if atomic_write(&p, &bytes).is_err() {
                                    let _ = events.send(AppEvent::Toast(
                                        "Could not reach the recorder.".into(),
                                    ));
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    _ => {}
                }
                let state_path = root.join("state.json");
                let modified = fs::metadata(&state_path).and_then(|x| x.modified()).ok();
                if modified.is_some() && modified != seen {
                    if let Some(snap) = read(&state_path, MAX_STATE) {
                        if events.send(AppEvent::State(snap)).is_err() {
                            break;
                        }
                        seen = modified;
                        last_contact = Instant::now();
                    }
                }
                if last_contact.elapsed() > Duration::from_secs(30) {
                    let _ = events.send(AppEvent::Toast(
                        "The recorder stopped responding; reopen the dashboard from the tray."
                            .into(),
                    ));
                    return;
                }
                for e in drain(&root.join("events"), 64) {
                    if events.send(e).is_err() {
                        return;
                    }
                }
                if root.join("activate").is_file() {
                    let _ = fs::remove_file(root.join("activate"));
                    if events.send(AppEvent::Activate).is_err() {
                        return;
                    }
                }
            }
        });
    (req, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oversized_catalog_is_bounded_and_marked_without_mutating_source() {
        let mut snap = Snapshot::default();
        snap.clips = (0..16)
            .map(|i| crate::ui_model::ClipRow {
                id: format!("clip-{i}"),
                title: "x".repeat(1024),
                ..Default::default()
            })
            .collect();
        let cap = serde_json::to_vec(&Snapshot::default()).unwrap().len() + 4000;
        let bytes = encode_state(&snap, cap).unwrap();
        assert!(bytes.len() <= cap);
        let reduced: Snapshot = serde_json::from_slice(&bytes).unwrap();
        assert!(reduced.catalog_truncated && reduced.state_error.is_none());
        assert!(!reduced.clips.is_empty() && reduced.clips.len() < snap.clips.len());
        assert_eq!(reduced.clips[0].id, "clip-0");
        assert_eq!(snap.clips.len(), 16);
    }
    #[test]
    fn oversized_noncatalog_state_fails_closed_instead_of_disconnect() {
        let mut snap = Snapshot::default();
        let cap = serde_json::to_vec(&snap).unwrap().len() + 512;
        snap.status = "x".repeat(cap + 1);
        let bytes = encode_state(&snap, cap).unwrap();
        let reduced: Snapshot = serde_json::from_slice(&bytes).unwrap();
        assert!(reduced.state_error.is_some());
        assert!(!reduced.recording && reduced.paused);
    }
    #[test]
    fn auth_refuses_queued_resume_even_when_tray_says_paused() {
        let bridge = Bridge {
            base: None,
            session: Mutex::new(None),
            live: Mutex::new(LiveStatus {
                capture_quiescent: true,
                paused: true,
                ..Default::default()
            }),
            toggle_pending: Arc::new(AtomicBool::new(false)),
            clip_pending: Arc::new(AtomicBool::new(false)),
            voice_event_pending: Arc::new(AtomicBool::new(false)),
            voice_test_pending: Arc::new(AtomicBool::new(false)),
        };
        assert!(bridge.capture_allows_auth());
        bridge.toggle_pending.store(true, Ordering::Release);
        assert!(!bridge.begin_auth(true, true, "test"));
        bridge.toggle_pending.store(false, Ordering::Release);
        bridge.live.lock().unwrap().capture_quiescent = false;
        assert!(!bridge.begin_auth(true, true, "test"));
        bridge.live.lock().unwrap().capture_quiescent = true;
        bridge.clip_pending.store(true, Ordering::Release);
        assert!(!bridge.capture_allows_auth());
        assert!(!bridge.begin_auth(true, true, "test"));
        assert!(!bridge.begin_auth(false, false, "folder fixture"));
        bridge.clip_pending.store(false, Ordering::Release);
        assert!(bridge.begin_auth(true, true, "test"));
        assert!(!bridge.begin_auth(true, true, "test"));
    }
    #[test]
    fn unsafe_profile_and_private_directory_names_fail_closed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        assert!(ensure_private_app_dir(tmp.path(), "../elsewhere").is_err());
        assert!(ensure_private_app_dir(tmp.path(), "a/b").is_err());
        let absent = tmp.path().join("nonexistent-profile");
        let paths = Paths {
            config: absent.join("config.toml"),
            local: absent.clone(),
        };
        assert!(require_private_cloud_profile(&paths).is_err());
        assert!(!absent.exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires native Windows filesystem ACL creation outside a restricted execution sandbox"]
    fn new_isolated_private_directory_has_verified_user_only_acl() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let private = ensure_private_app_dir(tmp.path(), "rustyclip-private-synthetic")?;
        verify_private_acl(&private)?;
        let nested = ensure_private_app_dir(&private, "fixture")?;
        verify_private_acl(&nested)?;
        fs::write(nested.join("fake.txt"), b"not user data")?;
        verify_private_acl(&nested.join("fake.txt"))?;
        assert!(regular_direct_child(&private, &nested));
        Ok(())
    }

    #[test]
    fn closed_session_cleanup_only_removes_owned_packets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = session_path(tmp.path(), &Uuid::new_v4().simple().to_string())?;
        fs::create_dir_all(root.join("cmd"))?;
        fs::create_dir_all(root.join("events"))?;
        fs::write(root.join("state.json"), b"{}")?;
        fs::write(root.join("cmd").join("0001.json"), b"{}")?;
        let other = tmp.path().join("unrelated");
        fs::create_dir(&other)?;
        fs::write(other.join("state.json"), b"keep")?;
        cleanup(tmp.path(), &other);
        assert!(other.join("state.json").exists());
        cleanup(tmp.path(), &root);
        assert!(!root.exists());
        Ok(())
    }
}

#[cfg(test)]
mod game_timeline_tests {
    use super::*;
    use crate::game_detection::GameInfo;
    #[test]
    fn saved_replay_preserves_dominant_game_not_export_time_focus() {
        let start = Instant::now();
        let mut live = LiveStatus {
            recording: true,
            ..LiveStatus::default()
        };
        let game = GameInfo {
            id: "roblox".into(),
            title: "Roblox".into(),
            art_key: "roblox".into(),
        };
        for i in 0..25 {
            live.remember_game(start + Duration::from_secs(i), &game);
        }
        let desktop = GameInfo::default();
        for i in 25..30 {
            live.remember_game(start + Duration::from_secs(i), &desktop);
        }
        live.game = desktop;
        assert_eq!(live.replay_game(start + Duration::from_secs(30), 30), game);
        live.paused = true;
        live.remember_game(start + Duration::from_secs(31), &GameInfo::default());
        assert!(live.game_history.is_empty());
    }
}
