use crate::buffer::RecorderOptions;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub hotkey: String,
    pub clips_dir: Option<PathBuf>,
    pub start_buffer_on_launch: bool,
    pub clip_saved_sound: bool,
    pub start_with_windows: bool,
    pub close_to_tray: bool,
    pub appearance_mode: String,
    pub accent_color: String,
    pub animations_enabled: bool,
    pub performance_mode: bool,
    pub follow_windows_appearance: bool,
    pub glass_tint: u8,
    pub reduce_motion: bool,
    pub mute_desktop: bool,
    pub mute_mic: bool,
    pub recorder: RecorderOptions,
    pub voice: VoiceOptions,
    pub drive: DriveOptions,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "Alt+F10".into(),
            clips_dir: None,
            start_buffer_on_launch: false,
            clip_saved_sound: true,
            start_with_windows: false,
            close_to_tray: true,
            appearance_mode: "medal".into(),
            accent_color: "clear".into(),
            animations_enabled: true,
            performance_mode: false,
            follow_windows_appearance: false,
            glass_tint: 20,
            reduce_motion: false,
            mute_desktop: false,
            mute_mic: false,
            recorder: RecorderOptions::default(),
            voice: VoiceOptions::default(),
            drive: DriveOptions::default(),
        }
    }
}

/// Hands-free clip recognition is independent of the microphone recorded into
/// clips. Existing configurations and new profiles opt out until explicitly
/// enabled; no audio recording path is configured.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceOptions {
    pub enabled: bool,
    /// Exact local SAPI input token ID, never a media path. None selects default.
    pub microphone: Option<String>,
    pub phrase: String,
    pub sensitivity: u8,
}

impl Default for VoiceOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            microphone: None,
            phrase: "Hey Rusty, clip that.".into(),
            sensitivity: 65,
        }
    }
}

impl VoiceOptions {
    pub fn validate(&self) -> Result<()> {
        // Limit the recognition grammar to plain natural-language text, not
        // markup, control sequences, a file path or a network location.
        let phrase = self.phrase.trim_matches(' ');
        anyhow::ensure!(
            (3..=120).contains(&phrase.chars().count())
                && self.phrase.chars().count() <= 120
                && self.phrase.chars().all(|c| {
                    c.is_alphanumeric()
                        || matches!(c, ' ' | '\'' | '\u{2019}' | '-' | '.' | ',' | '!' | '?')
                })
                && phrase.chars().filter(|c| c.is_alphanumeric()).count() >= 3
                && phrase.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '\u{2019}')
                    .filter(|word| !word.is_empty()).count() <= 32,
            "Voice clip phrase must be 3–120 characters of plain words and punctuation (up to 32 words)."
        );
        anyhow::ensure!(
            self.microphone.as_ref().is_none_or(|id| {
                !id.trim().is_empty()
                    && id.len() <= 1024
                    && !id.chars().any(char::is_control)
                    && !id.contains("://")
            }),
            "Choose a valid local voice-recognition microphone or the default microphone."
        );
        anyhow::ensure!(
            (1..=100).contains(&self.sensitivity),
            "Voice clipping sensitivity must be between 1 and 100."
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DriveOptions {
    pub auto_upload: bool,
    /// Opt-in: stage only newly captured clips, and remove staged media only after verified upload.
    pub cloud_only: bool,
    pub auto_copy: bool,
    pub anyone_with_link: bool,
    #[serde(alias = "drive_folder_id")]
    pub folder_id: String,
    pub folder_name: String,
    pub folder_owner_session: Option<uuid::Uuid>,
    pub scope: String,
    pub organize_by_date: bool,
    pub organize_by_game: bool,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub desktop_credentials: Option<PathBuf>,
}
impl Default for DriveOptions {
    fn default() -> Self {
        Self {
            auto_upload: false,
            cloud_only: false,
            auto_copy: false,
            anyone_with_link: false,
            folder_id: String::new(),
            folder_name: String::new(),
            folder_owner_session: None,
            scope: "drive.file".into(),
            organize_by_date: false,
            organize_by_game: false,
            client_id: None,
            client_secret: None,
            desktop_credentials: None,
        }
    }
}
/// Serialize app-owned config read/modify/write transactions across both the tray
/// and independent picker process. Never call a locked operation from one.
struct ConfigLock(windows_sys::Win32::Foundation::HANDLE);
impl ConfigLock {
    fn acquire() -> Result<Self> {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0},
            System::Threading::{CreateMutexW, WaitForSingleObject},
        };
        let name = instance_name("Local\\RimfallClip.ConfigWrite.v1")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context("create config write lock");
        }
        let wait = unsafe { WaitForSingleObject(handle, 5000) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Self(handle))
        } else {
            unsafe {
                CloseHandle(handle);
            }
            bail!("settings are busy or the config write lock is unavailable; try again")
        }
    }
}
impl Drop for ConfigLock {
    fn drop(&mut self) {
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::ReleaseMutex};
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreferredDriveFolder {
    pub id: String,
    pub name: String,
}

#[derive(Clone)]
pub struct Paths {
    pub config: PathBuf,
    pub local: PathBuf,
}
impl Paths {
    /// A remembered destination preference is not an authorized upload route.
    /// Keep it separately from config so prior installed versions stay compatible.
    pub fn preferred_drive_folder(&self) -> Option<PreferredDriveFolder> {
        let file = self.local.join("preferred-drive-folder.json");
        let metadata = fs::symlink_metadata(&file).ok()?;
        if !metadata.file_type().is_file() || metadata.len() > 4096 {
            return None;
        }
        let data = fs::read(&file).ok()?;
        if data.len() > 4096 {
            return None;
        }
        let mut preferred: PreferredDriveFolder = serde_json::from_slice(&data).ok()?;
        let id = crate::drive_folders::parse_folder_id(&preferred.id).ok()?;
        if id != preferred.id {
            return None;
        }
        preferred.name = preferred
            .name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect();
        if preferred.name.is_empty() {
            preferred.name = "Preferred Drive folder".into();
        }
        Some(preferred)
    }
    pub fn discover() -> Result<Self> {
        if let Some(home) = env::var_os("RIMFALL_CLIP_HOME") {
            let home = PathBuf::from(home);
            if !home.is_absolute() {
                bail!("RIMFALL_CLIP_HOME must be absolute")
            }
            return Ok(Self {
                config: home.join("config.toml"),
                local: home,
            });
        }
        // A normal launch uses the exact Windows-known profile folders.
        // On unsupported local storage, the old environment paths are a
        // local-only fallback; cloud/IPC independently deny insecure profiles.
        let fallback = |key| -> Result<PathBuf> {
            env::var_os(key)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .ok_or_else(|| anyhow!("Windows did not provide {key}"))
        };
        let local = crate::ui_ipc::known_local_appdata().or_else(|_| fallback("LOCALAPPDATA"))?;
        let roaming = crate::ui_ipc::known_roaming_appdata().or_else(|_| fallback("APPDATA"))?;
        Ok(Self {
            config: roaming.join("RimfallClip").join("config.toml"),
            local: local.join("RimfallClip"),
        })
    }
    pub fn clips(&self, config: &Config) -> PathBuf {
        config
            .clips_dir
            .clone()
            .unwrap_or_else(|| self.local.join("clips"))
    }
    pub fn auth(&self, creds: &Credentials) -> PathBuf {
        self.local
            .join("oauth")
            .join(&creds.profile)
            .join("token.json")
    }
    pub fn load_or_create(&self) -> Result<Config> {
        let _lock = ConfigLock::acquire()?;
        self.load_or_create_unlocked()
    }
    fn load_or_create_unlocked(&self) -> Result<Config> {
        if !self.config.exists() {
            atomic_write(&self.config, include_bytes!("../config.example.toml"))?
        }
        self.load()
    }
    /// Recover only from malformed/invalid configuration, never from failed IO.
    /// The original bytes remain in a uniquely named private-profile backup.
    pub fn load_for_startup(&self) -> Result<(Config, bool)> {
        let _lock = ConfigLock::acquire()?;
        if !self.config.exists() {
            return Ok((self.load_or_create_unlocked()?, false));
        }
        let bytes = read_bounded(&self.config, 1024 * 1024, "config.toml")?;
        match self.parse_config(&bytes) {
            Ok(mut cfg) => {
                crate::dependency_setup::resolve_options(&mut cfg.recorder)?;
                Ok((cfg, false))
            }
            Err(_) => {
                let backup = self
                    .config
                    .with_extension(format!("invalid-{}.toml", uuid::Uuid::new_v4()));
                atomic_write(&backup, &bytes)?;
                let mut cfg = Config {
                    start_buffer_on_launch: false,
                    ..Config::default()
                };
                cfg.validate(self)?;
                let safe = toml::to_string_pretty(&cfg)?;
                atomic_write(&self.config, safe.as_bytes())?;
                crate::dependency_setup::resolve_options(&mut cfg.recorder)?;
                Ok((cfg, true))
            }
        }
    }
    fn parse_config(&self, bytes: &[u8]) -> Result<Config> {
        let bytes = std::str::from_utf8(bytes).context("config.toml must contain UTF-8")?;
        let text = bytes.trim_start_matches('\u{feff}');
        let mut cfg: Config =
            toml::from_str(text).map_err(|e| anyhow!("invalid config.toml at {:?}", e.span()))?;
        // Do not resize or change audio routing on older profiles that predate
        // the new output resolution and all-output defaults. Fresh templates
        // explicitly specify both choices.
        let raw: toml::Value =
            toml::from_str(text).map_err(|e| anyhow!("invalid config.toml at {:?}", e.span()))?;
        let recorder = raw.get("recorder").and_then(toml::Value::as_table);
        if !recorder
            .is_some_and(|r| r.contains_key("output_width") || r.contains_key("output_height"))
        {
            cfg.recorder.output_width = None;
            cfg.recorder.output_height = None;
        }
        if !recorder.is_some_and(|r| r.contains_key("system_audio_all_outputs")) {
            cfg.recorder.system_audio_all_outputs = false;
        }
        cfg.drive.anyone_with_link = false;
        cfg.validate(self)?;
        Ok(cfg)
    }
    pub fn load(&self) -> Result<Config> {
        let bytes = read_bounded(&self.config, 1024 * 1024, "config.toml")?;
        let mut cfg = self.parse_config(&bytes)?;
        crate::dependency_setup::resolve_options(&mut cfg.recorder)?;
        Ok(cfg)
    }
    /// Persist only the shortcut, preserving unrelated edits and Drive routing.
    pub fn save_hotkey(&self, hotkey: &str) -> Result<()> {
        let hotkey = hotkey.trim();
        anyhow::ensure!(
            hotkey.len() <= 80 && hotkey.parse::<global_hotkey::hotkey::HotKey>().is_ok(),
            "Invalid clip hotkey"
        );
        let _lock = ConfigLock::acquire()?;
        let old = String::from_utf8(read_bounded(&self.config, 1024 * 1024, "config.toml")?)?;
        let mut d = old
            .trim_start_matches('\u{feff}')
            .parse::<toml_edit::DocumentMut>()?;
        d["hotkey"] = toml_edit::value(hotkey);
        atomic_write(&self.config, d.to_string().as_bytes())
    }
    pub fn save_ui_settings(&self, next: &Config) -> Result<()> {
        next.voice.validate()?;
        let _lock = ConfigLock::acquire()?;
        let old = String::from_utf8(read_bounded(&self.config, 1024 * 1024, "config.toml")?)?;
        let mut d = old
            .trim_start_matches('\u{feff}')
            .parse::<toml_edit::DocumentMut>()?;
        use toml_edit::{value, Item, Table};
        if next.drive.cloud_only {
            // The picker can change the route independently of the recorder.
            // Do not save destructive-storage opt-in against a stale grant.
            let current = self.parse_config(old.as_bytes())?;
            anyhow::ensure!(
                next.drive.auto_upload
                    && current.drive.folder_owner_session.is_some()
                    && current.drive.folder_owner_session == next.drive.folder_owner_session
                    && current.drive.destination()? == next.drive.destination()?,
                "The Google Drive destination changed. Choose it again before enabling Drive-only storage."
            );
        }
        d["hotkey"] = value(next.hotkey.clone());
        if let Some(ref path) = next.clips_dir {
            d["clips_dir"] = value(path.to_string_lossy().to_string());
        } else {
            d.remove("clips_dir");
        }
        d["start_buffer_on_launch"] = value(next.start_buffer_on_launch);
        d["clip_saved_sound"] = value(next.clip_saved_sound);
        d["start_with_windows"] = value(next.start_with_windows);
        d["close_to_tray"] = value(next.close_to_tray);
        d["appearance_mode"] = value(next.appearance_mode.clone());
        d["accent_color"] = value(next.accent_color.clone());
        d["animations_enabled"] = value(next.animations_enabled);
        d["performance_mode"] = value(next.performance_mode);
        d["follow_windows_appearance"] = value(next.follow_windows_appearance);
        d["glass_tint"] = value(i64::from(next.glass_tint));
        d["reduce_motion"] = value(next.reduce_motion);
        d["mute_desktop"] = value(next.mute_desktop);
        d["mute_mic"] = value(next.mute_mic);
        if d.get("recorder").is_none() {
            d["recorder"] = Item::Table(Table::new())
        }
        let r = d["recorder"]
            .as_table_mut()
            .context("[recorder] must be a table")?;
        r["buffer_seconds"] = value(i64::from(next.recorder.buffer_seconds));
        r["fps"] = value(i64::from(next.recorder.fps));
        r["segment_seconds"] = value(i64::from(next.recorder.segment_seconds));
        r["encoder"] = value(next.recorder.encoder.clone());
        r["capture_backend"] = value(next.recorder.capture_backend.clone());
        r["output_index"] = value(i64::from(next.recorder.output_index));
        r["buffer_disk_cap_mib"] = value(i64::try_from(next.recorder.buffer_disk_cap_mib)?);
        r["video_bitrate_kbps"] = value(i64::from(next.recorder.video_bitrate_kbps));
        r["system_audio"] = value(next.recorder.system_audio);
        r["system_audio_all_outputs"] = value(next.recorder.system_audio_all_outputs);
        r["system_audio_volume"] = value(f64::from(next.recorder.system_audio_volume));
        r["mic_volume"] = value(f64::from(next.recorder.mic_volume));
        r["separate_audio_tracks"] = value(next.recorder.separate_audio_tracks);
        fn maybe(t: &mut Table, k: &str, v: Option<Item>) {
            if let Some(v) = v {
                t[k] = v;
            } else {
                t.remove(k);
            }
        }
        maybe(
            r,
            "output_width",
            next.recorder.output_width.map(|v| value(i64::from(v))),
        );
        maybe(
            r,
            "output_height",
            next.recorder.output_height.map(|v| value(i64::from(v))),
        );
        maybe(
            r,
            "capture_window_title",
            next.recorder.capture_window_title.clone().map(value),
        );
        maybe(
            r,
            "capture_window_exe",
            next.recorder.capture_window_exe.clone().map(value),
        );
        r["offset_x"] = value(i64::from(next.recorder.offset_x));
        r["offset_y"] = value(i64::from(next.recorder.offset_y));
        maybe(r, "width", next.recorder.width.map(|v| value(i64::from(v))));
        maybe(
            r,
            "height",
            next.recorder.height.map(|v| value(i64::from(v))),
        );
        maybe(
            r,
            "desktop_audio_device",
            next.recorder.desktop_audio_device.clone().map(value),
        );
        maybe(r, "mic_device", next.recorder.mic_device.clone().map(value));
        maybe(
            r,
            "system_audio_device",
            next.recorder.system_audio_device.clone().map(value),
        );
        if d.get("voice").is_none() {
            d["voice"] = Item::Table(Table::new());
        }
        let voice = d["voice"]
            .as_table_mut()
            .context("[voice] must be a table")?;
        voice["enabled"] = value(next.voice.enabled);
        maybe(
            voice,
            "microphone",
            next.voice.microphone.clone().map(value),
        );
        voice["phrase"] = value(next.voice.phrase.clone());
        voice["sensitivity"] = value(i64::from(next.voice.sensitivity));
        if d.get("drive").is_none() {
            d["drive"] = Item::Table(Table::new())
        }
        let drive = d["drive"]
            .as_table_mut()
            .context("[drive] must be a table")?;
        drive["auto_upload"] = value(next.drive.auto_upload);
        drive["cloud_only"] = value(next.drive.cloud_only);
        drive["auto_copy"] = value(next.drive.auto_copy);
        drive["anyone_with_link"] = value(next.drive.anyone_with_link);
        drive["organize_by_date"] = value(next.drive.organize_by_date);
        drive["organize_by_game"] = value(next.drive.organize_by_game);
        atomic_write(&self.config, d.to_string().as_bytes())
    }
    pub fn import_oauth_desktop(&self, source: &Path) -> Result<()> {
        developer_oauth_import_allowed()?;
        let bytes = read_bounded(source, 128 * 1024, "OAuth Desktop JSON")?;
        let picked: DesktopCredentials = serde_json::from_slice(&bytes).map_err(|_| {
            anyhow!("Choose a Desktop app OAuth JSON, not a Web client or service account.")
        })?;
        let id = picked.installed.client_id.trim();
        if !id.ends_with(".apps.googleusercontent.com")
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
            || id.len() > 200
        {
            bail!("The selected file does not have a valid Google Desktop OAuth client ID.")
        }
        let _lock = ConfigLock::acquire()?;
        let _ = self.load()?;
        let old = String::from_utf8(read_bounded(&self.config, 1024 * 1024, "config.toml")?)?;
        let mut d = old
            .trim_start_matches('\u{feff}')
            .parse::<toml_edit::DocumentMut>()?;
        let dest = self.local.join("oauth").join("desktop-client.json");
        // Disable the old grant's route before replacing its credential file. A
        // failed write or interrupted import must not leave cloud-only capture
        // bound to the old account under a newly imported client.
        clear_route_in_document(&mut d)?;
        atomic_write(&self.config, d.to_string().as_bytes())?;
        atomic_write(&dest, &bytes)?;
        let drive = d["drive"]
            .as_table_mut()
            .context("[drive] must be a table")?;
        drive.remove("client_id");
        drive.remove("client_secret");
        drive["desktop_credentials"] = toml_edit::value(dest.to_string_lossy().to_string());
        atomic_write(&self.config, d.to_string().as_bytes())
    }
    pub fn clear_drive_route(&self) -> Result<()> {
        let _lock = ConfigLock::acquire()?;
        let old = String::from_utf8(read_bounded(&self.config, 1024 * 1024, "config.toml")?)?;
        let mut doc = old
            .trim_start_matches('\u{feff}')
            .parse::<toml_edit::DocumentMut>()?;
        clear_route_in_document(&mut doc)?;
        atomic_write(&self.config, doc.to_string().as_bytes())
    }

    pub fn save_destination(&self, id: &str, name: &str, owner_session: uuid::Uuid) -> Result<()> {
        let _lock = ConfigLock::acquire()?;
        let _ = self.load()?;
        let old = String::from_utf8(read_bounded(&self.config, 1024 * 1024, "config.toml")?)?;
        let mut doc = old
            .trim_start_matches('\u{feff}')
            .parse::<toml_edit::DocumentMut>()?;
        if doc.get("drive").is_none() {
            doc["drive"] = toml_edit::Item::Table(toml_edit::Table::new())
        }
        let table = doc["drive"]
            .as_table_mut()
            .context("[drive] must be a table")?;
        table.remove("drive_folder_id");
        table["folder_id"] = toml_edit::value(id);
        table["folder_name"] = toml_edit::value(name);
        table["folder_owner_session"] = toml_edit::value(owner_session.to_string());
        atomic_write(&self.config, doc.to_string().as_bytes())
    }
}
fn clear_route_in_document(doc: &mut toml_edit::DocumentMut) -> Result<()> {
    if doc.get("drive").is_none() {
        doc["drive"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let table = doc["drive"]
        .as_table_mut()
        .context("[drive] must be a table")?;
    table.remove("drive_folder_id");
    table["folder_id"] = toml_edit::value("");
    table["folder_name"] = toml_edit::value("");
    table.remove("folder_owner_session");
    table["auto_upload"] = toml_edit::value(false);
    table["cloud_only"] = toml_edit::value(false);
    table["anyone_with_link"] = toml_edit::value(false);
    Ok(())
}

impl Config {
    pub fn ui_settings(&self) -> crate::ui_model::SettingsData {
        crate::ui_model::SettingsData {
            hotkey: self.hotkey.clone(),
            clips_dir: self
                .clips_dir
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
            buffer_seconds: self.recorder.buffer_seconds,
            capture_backend: self.recorder.capture_backend.clone(),
            output_index: self.recorder.output_index,
            output_width: self.recorder.output_width,
            output_height: self.recorder.output_height,
            capture_window_title: self.recorder.capture_window_title.clone(),
            capture_window_exe: self.recorder.capture_window_exe.clone(),
            buffer_disk_cap_mib: self.recorder.buffer_disk_cap_mib,
            width: self.recorder.width,
            height: self.recorder.height,
            fps: self.recorder.fps,
            encoder: self.recorder.encoder.clone(),
            bitrate_kbps: self.recorder.video_bitrate_kbps,
            desktop_audio: self.recorder.desktop_audio_device.clone(),
            system_audio: self.recorder.system_audio,
            system_audio_all_outputs: self.recorder.system_audio_all_outputs,
            system_audio_device: self.recorder.system_audio_device.clone(),
            system_audio_volume: self.recorder.system_audio_volume,
            mic_volume: self.recorder.mic_volume,
            separate_audio_tracks: self.recorder.separate_audio_tracks,
            mic: self.recorder.mic_device.clone(),
            mute_desktop: self.mute_desktop,
            mute_mic: self.mute_mic,
            auto_upload: self.drive.auto_upload,
            cloud_only: self.drive.cloud_only,
            auto_copy: self.drive.auto_copy,
            anyone_with_link: self.drive.anyone_with_link,
            organize_by_date: self.drive.organize_by_date,
            organize_by_game: self.drive.organize_by_game,
            start_buffer_on_launch: self.start_buffer_on_launch,
            clip_saved_sound: self.clip_saved_sound,
            voice_enabled: self.voice.enabled,
            voice_microphone: self.voice.microphone.clone(),
            voice_phrase: self.voice.phrase.clone(),
            voice_sensitivity: self.voice.sensitivity,
            start_with_windows: self.start_with_windows,
            close_to_tray: self.close_to_tray,
            appearance_mode: self.appearance_mode.clone(),
            accent_color: self.accent_color.clone(),
            animations_enabled: self.animations_enabled,
            performance_mode: self.performance_mode,
            follow_windows_appearance: self.follow_windows_appearance,
            glass_tint: self.glass_tint,
            reduce_motion: self.reduce_motion,
        }
    }
    pub fn with_ui(&self, x: crate::ui_model::SettingsData, paths: &Paths) -> Result<Self> {
        let mut next = self.clone();
        next.hotkey = x.hotkey.trim().to_owned();
        if x.clips_dir
            != self
                .clips_dir
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
        {
            next.clips_dir = x
                .clips_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            if let Some(path) = &next.clips_dir {
                // UI-selected destinations must be ordinary local Windows drive paths.
                // Keep legacy manually configured destinations intact unless edited.
                use std::path::{Component, Prefix};
                let mut components = path.components();
                anyhow::ensure!(
                    matches!(components.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
                        && path.is_absolute()
                        && !path.components().any(|c| matches!(c, Component::ParentDir)),
                    "choose an absolute local clip directory without parent traversal"
                );
            }
        }
        if self.recorder.buffer_seconds != x.buffer_seconds
            && !x
                .buffer_seconds
                .is_multiple_of(next.recorder.segment_seconds)
        {
            next.recorder.segment_seconds = [2, 3, 5, 1]
                .into_iter()
                .find(|s| x.buffer_seconds.is_multiple_of(*s))
                .unwrap_or(1);
        }
        next.recorder.buffer_seconds = x.buffer_seconds;
        next.recorder.capture_backend = x.capture_backend;
        next.recorder.output_index = x.output_index;
        if x.capture_window_title.is_some() || x.width.is_none() || x.height.is_none() {
            next.recorder.offset_x = 0;
            next.recorder.offset_y = 0;
        }
        next.recorder.output_width = x.output_width;
        next.recorder.output_height = x.output_height;
        next.recorder.capture_window_title = x.capture_window_title;
        next.recorder.capture_window_exe = x.capture_window_exe;
        next.recorder.buffer_disk_cap_mib = x.buffer_disk_cap_mib;
        next.recorder.width = x.width;
        next.recorder.height = x.height;
        next.recorder.fps = x.fps;
        next.recorder.encoder = x.encoder;
        next.recorder.video_bitrate_kbps = x.bitrate_kbps;
        next.recorder.desktop_audio_device = x.desktop_audio;
        next.recorder.system_audio = x.system_audio;
        next.recorder.system_audio_all_outputs = x.system_audio_all_outputs;
        next.recorder.system_audio_device = x.system_audio_device;
        next.recorder.system_audio_volume = x.system_audio_volume;
        next.recorder.mic_volume = x.mic_volume;
        next.recorder.separate_audio_tracks = x.separate_audio_tracks;
        next.recorder.mic_device = x.mic;
        next.mute_desktop = x.mute_desktop;
        next.mute_mic = x.mute_mic;
        next.drive.cloud_only = x.cloud_only;
        next.drive.auto_upload = x.auto_upload || x.cloud_only;
        next.drive.auto_copy = x.auto_copy;
        next.drive.anyone_with_link = false;
        next.drive.organize_by_date = x.organize_by_date;
        next.drive.organize_by_game = x.organize_by_game;
        next.start_buffer_on_launch = x.start_buffer_on_launch;
        next.clip_saved_sound = x.clip_saved_sound;
        next.voice = VoiceOptions {
            enabled: x.voice_enabled,
            microphone: x.voice_microphone,
            phrase: x.voice_phrase,
            sensitivity: x.voice_sensitivity,
        };
        next.start_with_windows = x.start_with_windows;
        next.close_to_tray = x.close_to_tray;
        next.appearance_mode = x.appearance_mode;
        next.accent_color = x.accent_color;
        next.animations_enabled = x.animations_enabled;
        next.performance_mode = x.performance_mode;
        next.follow_windows_appearance = x.follow_windows_appearance;
        next.glass_tint = x.glass_tint;
        next.reduce_motion = x.reduce_motion;
        next.validate(paths)?;
        Ok(next)
    }
    pub fn validate(&self, paths: &Paths) -> Result<()> {
        self.voice.validate()?;
        if !matches!(
            self.appearance_mode.as_str(),
            "medal" | "liquid" | "frosted" | "dark" | "light"
        ) || !matches!(
            self.accent_color.as_str(),
            "clear" | "amber" | "blue" | "mint" | "violet"
        ) {
            bail!("Invalid appearance mode or accent color")
        }
        if !self.recorder.system_audio_volume.is_finite()
            || !(0.0..=2.0).contains(&self.recorder.system_audio_volume)
            || !self.recorder.mic_volume.is_finite()
            || !(0.0..=2.0).contains(&self.recorder.mic_volume)
        {
            bail!("Audio volumes must be between 0 and 200 percent");
        }
        if !(10..=90).contains(&self.glass_tint) {
            bail!("glass_tint must be between 10 and 90")
        }
        use std::str::FromStr;
        global_hotkey::hotkey::HotKey::from_str(&self.hotkey)
            .map_err(|_| anyhow!("invalid hotkey; try Alt+F10 or F8"))?;
        let clips = paths.clips(self);
        if !clips.is_absolute() {
            bail!("clips_dir must be an absolute path")
        }
        if ["buffer", "oauth", "queue", "cloud-staging"]
            .iter()
            .any(|p| reserved_clip_path(&clips, &paths.local.join(p)))
        {
            bail!("clips_dir must not be in the buffer, OAuth, queue or Drive staging directories")
        }
        if !matches!(self.recorder.segment_seconds, 1 | 2 | 3 | 5)
            || !(15..=120).contains(&self.recorder.fps)
        {
            bail!("segment_seconds must be 1, 2, 3 or 5; fps must be between 15 and 120")
        }
        if !self.drive.folder_id.trim().is_empty() {
            self.drive.destination()?;
        }
        if self.drive.cloud_only {
            anyhow::ensure!(
                self.drive.auto_upload && self.drive.folder_owner_session.is_some(),
                "Drive-only storage requires automatic uploads and a selected, authorized Drive destination."
            );
            self.drive.destination()?;
        }
        self.recorder.validate()?;
        crate::dependency_setup::validate_tool_paths(&self.recorder)?;
        self.drive.scope_name()?;
        Ok(())
    }
}
/// Avoid aliases into private app-owned storage, including case-insensitive
/// Windows spellings and links in an existing ancestor of a not-yet-created path.
/// The uploader also validates the staged file and its ancestors at cleanup time.
fn resolve_existing_ancestor(path: &Path) -> PathBuf {
    let mut at = path;
    let mut tail = Vec::new();
    loop {
        if let Ok(mut base) = fs::canonicalize(at) {
            for part in tail.iter().rev() {
                base.push(part);
            }
            return base;
        }
        let (Some(name), Some(parent)) = (at.file_name(), at.parent()) else {
            return path.to_owned();
        };
        tail.push(name.to_owned());
        at = parent;
    }
}

fn reserved_clip_path(candidate: &Path, reserved: &Path) -> bool {
    fn contains(candidate: &Path, reserved: &Path) -> bool {
        let c: Vec<_> = candidate.components().collect();
        let r: Vec<_> = reserved.components().collect();
        c.len() >= r.len()
            && c.iter().zip(&r).all(|(a, b)| {
                a.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
            })
    }
    contains(candidate, reserved)
        || contains(
            &resolve_existing_ancestor(candidate),
            &resolve_existing_ancestor(reserved),
        )
}

pub struct Credentials {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub scope: String,
    pub profile: String,
}
#[derive(Deserialize)]
struct DesktopCredentials {
    installed: InstalledClient,
}
#[derive(Deserialize)]
struct InstalledClient {
    client_id: String,
    client_secret: Option<String>,
}

fn valid_client_id(id: &str) -> bool {
    id.ends_with(".apps.googleusercontent.com")
        && id.len() <= 200
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

/// Desktop OAuth clients are public-client configuration, not confidential backend secrets.
/// A release must have both configured values. A partial/malformed pair fails closed rather
/// than silently using an unrelated developer client from an existing local profile.
fn publisher_client_from_values(
    id: Option<&str>,
    secret: Option<&str>,
) -> Result<Option<InstalledClient>> {
    let id = id.map(str::trim).filter(|s| !s.is_empty());
    let secret = secret.map(str::trim).filter(|s| !s.is_empty());
    match (id, secret) {
        (None, None) => Ok(None),
        (Some(id), Some(secret)) if valid_client_id(id) => Ok(Some(InstalledClient {
            client_id: id.to_owned(),
            client_secret: Some(secret.to_owned()),
        })),
        _ => bail!("The publisher Google Desktop OAuth configuration is incomplete or invalid. Use a corrected release."),
    }
}

fn publisher_client() -> Result<Option<InstalledClient>> {
    publisher_client_from_values(
        option_env!("RUSTYCLIP_GOOGLE_CLIENT_ID"),
        option_env!("RUSTYCLIP_GOOGLE_CLIENT_SECRET"),
    )
}

/// True only when this executable was built with a complete distribution-owned Desktop client.
pub fn production_client_ready() -> bool {
    matches!(publisher_client(), Ok(Some(_)))
}

fn ensure_developer_client_allowed(publisher: Option<InstalledClient>) -> Result<()> {
    anyhow::ensure!(
        publisher.is_none(),
        "Developer OAuth JSON is unavailable in a publisher-configured release."
    );
    Ok(())
}

pub fn developer_oauth_import_allowed() -> Result<()> {
    ensure_developer_client_allowed(publisher_client()?)
}

impl DriveOptions {
    pub fn destination(&self) -> Result<String> {
        crate::drive_folders::parse_folder_id(self.folder_id.trim())
    }
    /// A selected destination belongs to the grant that verified it. Never
    /// combine cached settings from one account with a newly authenticated token.
    pub fn destination_for_session(&self, session: uuid::Uuid) -> Result<String> {
        anyhow::ensure!(
            self.folder_owner_session == Some(session),
            "Choose a Google Drive destination for the current sign-in before uploading."
        );
        self.destination()
    }

    pub fn scope_name(&self) -> Result<&str> {
        match self
            .scope
            .trim()
            .strip_prefix("https://www.googleapis.com/auth/")
            .unwrap_or(self.scope.trim())
        {
            // Older configurations are narrowed, never used to request full Drive access.
            "drive" | "drive.file" => Ok("drive.file"),
            _ => bail!("RustyClip uses only the drive.file scope"),
        }
    }
    pub fn credentials(&self) -> Result<Credentials> {
        self.credentials_with_publisher(publisher_client()?)
    }

    fn credentials_with_publisher(
        &self,
        publisher: Option<InstalledClient>,
    ) -> Result<Credentials> {
        // Public distribution always uses the publisher's configured Desktop client.
        // Older local JSON files and grants are preserved for rollback, but not read or used
        // by a configured release. Queue/profile and session checks separate the old grant.
        let client = match publisher {
            Some(client) => client,
            None => {
                let path = self.desktop_credentials.as_ref().context(
                    "RustyClip was built without public Google Desktop OAuth credentials; use a configured release or explicitly import a development Desktop JSON",
                )?;
                let bytes = read_bounded(path, 128 * 1024, "OAuth Desktop JSON")?;
                let parsed: DesktopCredentials = serde_json::from_slice(&bytes)
                    .map_err(|_| anyhow!("OAuth JSON must be a downloaded Desktop app client"))?;
                parsed.installed
            }
        };
        let client_id = client.client_id.trim().to_owned();
        if !valid_client_id(&client_id) {
            bail!("invalid Google Desktop OAuth client ID")
        }
        let client_secret = client.client_secret.filter(|s| !s.trim().is_empty());
        let scope = self.scope_name()?.to_owned();
        let profile = format!("{scope}-{client_id}");
        Ok(Credentials {
            client_id,
            client_secret,
            scope,
            profile,
        })
    }
    pub fn label(&self) -> String {
        if !self.folder_name.trim().is_empty() {
            return self.folder_name.trim().to_owned();
        }
        match self.folder_id.trim() {
            "" => "Not selected".into(),
            "root" => "My Drive".into(),
            _ => "Configured folder".into(),
        }
    }
}
/// Avoid allocating arbitrary amounts of memory for settings or credential files.
/// Read one extra byte to catch oversized inputs even if a file grows after it is opened.
fn read_bounded(path: &Path, limit: u64, label: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .with_context(|| format!("could not open {label}"))?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {label}"))?;
    anyhow::ensure!(bytes.len() as u64 <= limit, "{label} is unexpectedly large");
    Ok(bytes)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing parent directory")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file_mut().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Keep developer/preview profiles from opening or quitting the real clip tray.
pub fn instance_name(base: &str) -> String {
    use std::hash::{Hash, Hasher};
    match std::env::var_os("RIMFALL_CLIP_HOME") {
        Some(value) => {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            value.hash(&mut h);
            format!("{base}.{:016x}", h.finish())
        }
        None => base.to_owned(),
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn concurrent_ui_and_destination_updates_preserve_both() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let mut cfg = paths.load_or_create()?;
        cfg.hotkey = "F8".into();
        let other = paths.clone();
        let first = std::thread::spawn(move || other.save_ui_settings(&cfg));
        let session = uuid::Uuid::new_v4();
        paths.save_destination("root", "My Drive", session)?;
        first
            .join()
            .map_err(|_| anyhow!("settings test worker panicked"))??;
        let final_cfg = paths.load()?;
        assert_eq!(final_cfg.hotkey, "F8");
        assert_eq!(final_cfg.drive.folder_id, "root");
        assert_eq!(final_cfg.drive.folder_owner_session, Some(session));
        Ok(())
    }

    #[test]
    fn independent_hotkey_write_preserves_all_other_config_fields() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let original =
            "# Keep comment\nhotkey = 'F8'\n[recorder]\nfps = 60\n[drive]\nauto_upload = false\n";
        fs::write(&paths.config, original)?;
        paths.save_hotkey("Ctrl+Shift+F9")?;
        let result = fs::read_to_string(&paths.config)?;
        assert!(result.contains("# Keep comment"));
        let mut before = original.parse::<toml_edit::DocumentMut>()?;
        let mut after = result.parse::<toml_edit::DocumentMut>()?;
        assert_eq!(after["hotkey"].as_str(), Some("Ctrl+Shift+F9"));
        before.remove("hotkey");
        after.remove("hotkey");
        assert_eq!(before.to_string(), after.to_string());
        assert!(paths.save_hotkey("invalid request").is_err());
        assert_eq!(fs::read_to_string(&paths.config)?, result);
        Ok(())
    }

    #[test]
    fn medal_mode_round_trip_retains_independent_glass_preferences() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let cfg = paths.load_or_create()?;
        assert_eq!(cfg.appearance_mode, "medal");
        let mut ui = cfg.ui_settings();
        ui.appearance_mode = "medal".into();
        ui.accent_color = "clear".into();
        ui.glass_tint = 20;
        let next = cfg.with_ui(ui, &paths)?;
        paths.save_ui_settings(&next)?;
        let saved = paths.load()?;
        saved.validate(&paths)?;
        assert_eq!(saved.appearance_mode, "medal");
        assert_eq!(saved.accent_color, "clear");
        assert_eq!(saved.glass_tint, 20);
        let mut ui = saved.ui_settings();
        ui.appearance_mode = "liquid".into();
        let next = saved.with_ui(ui, &paths)?;
        paths.save_ui_settings(&next)?;
        assert_eq!(paths.load()?.appearance_mode, "liquid");
        Ok(())
    }

    #[test]
    fn clear_accent_and_low_tint_round_trip() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let cfg = paths.load_or_create()?;
        assert_eq!(cfg.accent_color, "clear");
        let mut ui = cfg.ui_settings();
        ui.accent_color = "clear".into();
        ui.glass_tint = 20;
        let next = cfg.with_ui(ui, &paths)?;
        paths.save_ui_settings(&next)?;
        let saved = paths.load()?;
        saved.validate(&paths)?;
        assert_eq!(saved.ui_settings().accent_color, "clear");
        assert_eq!(saved.ui_settings().glass_tint, 20);
        assert_eq!(saved.appearance_mode, cfg.appearance_mode);
        let mut bad = saved.ui_settings();
        bad.glass_tint = 9;
        assert!(saved.with_ui(bad, &paths).is_err());
        Ok(())
    }

    #[test]
    fn app_launch_buffer_preference_round_trips_via_system_settings() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let cfg = paths.load_or_create()?;
        assert!(!cfg.ui_settings().start_buffer_on_launch);
        let mut ui = cfg.ui_settings();
        ui.start_buffer_on_launch = true;
        let next = cfg.with_ui(ui, &paths)?;
        paths.save_ui_settings(&next)?;
        let saved = paths.load()?;
        assert!(saved.start_buffer_on_launch);
        assert!(saved.ui_settings().start_buffer_on_launch);
        assert!(!saved.start_with_windows);
        assert!(!saved.drive.auto_upload);
        Ok(())
    }

    #[test]
    fn old_and_new_config_voice_clipping_is_disabled_by_default() -> Result<()> {
        let old: Config = toml::from_str("hotkey = \"Alt+F10\"\n")?;
        let template: Config = toml::from_str(include_str!("../config.example.toml"))?;
        let fresh = Config::default();
        let partial: Config = toml::from_str("[voice]\nenabled = true\n")?;
        let defaults = VoiceOptions::default();
        for voice in [&old.voice, &template.voice, &fresh.voice] {
            assert_eq!(voice, &defaults);
            assert!(!voice.enabled);
            assert!(voice.microphone.is_none());
            assert_eq!(voice.phrase, "Hey Rusty, clip that.");
            assert_eq!(voice.sensitivity, 65);
        }
        assert!(partial.voice.enabled);
        assert!(partial.voice.microphone.is_none());
        assert_eq!(partial.voice.phrase, defaults.phrase);
        assert_eq!(partial.voice.sensitivity, defaults.sensitivity);
        assert!(toml::from_str::<Config>(
            "[voice]\nexternal_audio_url = \"https://example.test\"\n"
        )
        .is_err());
        assert!(toml::from_str::<Config>("[voice]\nsensitivity = -1\n").is_err());
        Ok(())
    }

    #[test]
    fn voice_settings_round_trip_and_keep_independent_capture_and_drive_controls() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let session = uuid::Uuid::new_v4();
        let original = format!(
            "# Keep this comment\nclip_saved_sound = false\nmute_mic = true\n\n[recorder]\nsystem_audio = false\n\n[drive]\nfolder_id = \"root\"\nfolder_name = \"Fixture\"\nfolder_owner_session = \"{session}\"\nauto_upload = false\n"
        );
        fs::write(&paths.config, &original)?;
        let cfg = paths.load()?;
        let previous_drive = toml::to_string(&cfg.drive)?;
        let previous_capture = toml::to_string(&cfg.recorder)?;
        let mut ui = cfg.ui_settings();
        assert!(!ui.voice_enabled);
        assert!(!ui.clip_saved_sound);
        assert!(ui.mute_mic);
        ui.voice_enabled = true;
        ui.voice_microphone =
            Some(r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Speech\AudioInput\Tokens\fixture".into());
        ui.voice_phrase = "Rusty, save my clip!".into();
        ui.voice_sensitivity = 83;
        let next = cfg.with_ui(ui, &paths)?;
        paths.save_ui_settings(&next)?;
        let saved = paths.load()?;
        assert_eq!(saved.voice, next.voice);
        assert_eq!(saved.ui_settings().voice_sensitivity, 83);
        assert_eq!(saved.ui_settings().voice_phrase, "Rusty, save my clip!");
        assert!(saved.ui_settings().voice_enabled);
        assert_eq!(saved.ui_settings().voice_microphone, next.voice.microphone);
        assert!(!saved.clip_saved_sound);
        assert!(saved.mute_mic);
        assert_eq!(toml::to_string(&saved.drive)?, previous_drive);
        assert_eq!(toml::to_string(&saved.recorder)?, previous_capture);
        assert!(fs::read_to_string(&paths.config)?.contains("# Keep this comment"));

        let mut ui = saved.ui_settings();
        ui.voice_enabled = false;
        ui.voice_microphone = None;
        let next = saved.with_ui(ui, &paths)?;
        paths.save_ui_settings(&next)?;
        let saved = paths.load()?;
        assert!(!saved.voice.enabled);
        assert!(saved.voice.microphone.is_none());
        assert_eq!(saved.voice.phrase, "Rusty, save my clip!");
        assert_eq!(saved.voice.sensitivity, 83);
        let doc: toml::Value = toml::from_str(&fs::read_to_string(&paths.config)?)?;
        assert!(doc["voice"].get("microphone").is_none());
        assert!(!saved.clip_saved_sound);
        assert!(saved.mute_mic);
        assert_eq!(toml::to_string(&saved.drive)?, previous_drive);
        assert_eq!(toml::to_string(&saved.recorder)?, previous_capture);
        Ok(())
    }

    #[test]
    fn malformed_voice_options_are_rejected_without_writing_settings() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let original = b"start_buffer_on_launch = false\n";
        fs::write(&paths.config, original)?;
        let cfg = paths.load()?;
        let mut invalid = Vec::new();
        for phrase in [
            "",
            "hi",
            "   ",
            "???",
            "a!!",
            "Hello\nRusty",
            "file://evil",
            "<grammar>",
        ] {
            invalid.push(VoiceOptions {
                phrase: phrase.into(),
                ..VoiceOptions::default()
            });
        }
        invalid.push(VoiceOptions {
            phrase: "a".repeat(121),
            ..VoiceOptions::default()
        });
        invalid.push(VoiceOptions {
            phrase: "a ".repeat(33),
            ..VoiceOptions::default()
        });
        for microphone in ["", "   ", "input\0one", "https://example.test/input"] {
            invalid.push(VoiceOptions {
                microphone: Some(microphone.into()),
                ..VoiceOptions::default()
            });
        }
        invalid.push(VoiceOptions {
            microphone: Some("a".repeat(1025)),
            ..VoiceOptions::default()
        });
        for sensitivity in [0, 101] {
            invalid.push(VoiceOptions {
                sensitivity,
                ..VoiceOptions::default()
            });
        }
        for voice in invalid {
            assert!(voice.validate().is_err());
            let mut next = cfg.clone();
            next.voice = voice.clone();
            assert!(next.validate(&paths).is_err());
            assert!(paths.save_ui_settings(&next).is_err());
            let mut ui = cfg.ui_settings();
            ui.voice_phrase = voice.phrase;
            ui.voice_microphone = voice.microphone;
            ui.voice_sensitivity = voice.sensitivity;
            assert!(cfg.with_ui(ui, &paths).is_err());
            assert_eq!(fs::read(&paths.config)?, original);
        }
        for sensitivity in [1, 100] {
            assert!(VoiceOptions {
                sensitivity,
                ..VoiceOptions::default()
            }
            .validate()
            .is_ok());
        }
        assert!(VoiceOptions {
            phrase: "Café Rusty, clip that!".into(),
            ..VoiceOptions::default()
        }
        .validate()
        .is_ok());
        Ok(())
    }

    #[test]
    fn invalid_enabled_voice_config_recovers_disabled_and_preserves_backup() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let invalid = b"[voice]\nenabled = true\nsensitivity = 0\n";
        fs::write(&paths.config, invalid)?;
        assert!(paths.load().is_err());
        let (safe, recovered) = paths.load_for_startup()?;
        assert!(recovered);
        assert_eq!(safe.voice, VoiceOptions::default());
        assert!(!safe.voice.enabled);
        assert!(!safe.start_buffer_on_launch);
        let mut backups = fs::read_dir(temp.path())?
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.invalid-")
            });
        assert_eq!(
            fs::read(
                backups
                    .next()
                    .context("missing invalid config backup")?
                    .path()
            )?,
            invalid
        );
        assert!(backups.next().is_none());
        Ok(())
    }

    #[test]
    fn successful_clip_chime_defaults_on_and_independent_mute_persists() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        fs::write(&paths.config, "start_buffer_on_launch = false\n")?;
        let cfg = paths.load()?;
        assert!(cfg.clip_saved_sound);
        let mut ui = cfg.ui_settings();
        assert!(ui.clip_saved_sound);
        ui.clip_saved_sound = false;
        let next = cfg.with_ui(ui, &paths)?;
        paths.save_ui_settings(&next)?;
        let saved = paths.load()?;
        assert!(!saved.clip_saved_sound);
        assert_eq!(cfg.mute_desktop, saved.mute_desktop);
        assert_eq!(cfg.mute_mic, saved.mute_mic);
        assert!(!saved.ui_settings().clip_saved_sound);
        Ok(())
    }

    #[test]
    fn fresh_profiles_opt_out_of_capture_and_auto_clipboard() -> Result<()> {
        assert!(!Config::default().start_buffer_on_launch);
        assert!(!DriveOptions::default().auto_copy);
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let cfg = paths.load_or_create()?;
        assert!(!cfg.start_buffer_on_launch);
        assert!(!cfg.drive.auto_copy);
        assert!(!cfg.drive.auto_upload);
        assert!(cfg.recorder.ffmpeg_path.is_absolute());
        assert!(cfg.recorder.ffprobe_path.is_absolute());
        Ok(())
    }

    #[test]
    fn removing_capture_crop_persists_reset_offsets() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let original = "[recorder]\nwidth = 640\nheight = 480\noffset_x = 20\noffset_y = 30\n";
        fs::write(&paths.config, original)?;
        let cfg = paths.load()?;
        let mut ui = cfg.ui_settings();
        ui.width = None;
        ui.height = None;
        let next = cfg.with_ui(ui, &paths)?;
        paths.save_ui_settings(&next)?;
        let saved = paths.load()?;
        assert_eq!((saved.recorder.width, saved.recorder.height), (None, None));
        assert_eq!((saved.recorder.offset_x, saved.recorder.offset_y), (0, 0));
        Ok(())
    }

    #[test]
    fn oversized_config_is_not_replaced_at_startup() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let original = vec![b' '; 1024 * 1024 + 1];
        fs::write(&paths.config, &original)?;
        assert!(paths.load_for_startup().is_err());
        assert_eq!(fs::read(&paths.config)?, original);
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn invalid_config_is_preserved_and_recovers_paused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let invalid = b"invalid = [";
        fs::write(&paths.config, invalid)?;
        assert!(paths.load().is_err());
        let (cfg, recovered) = paths.load_for_startup()?;
        assert!(recovered);
        assert!(!cfg.start_buffer_on_launch);
        assert!(!cfg.drive.auto_upload);
        assert!(!cfg.drive.anyone_with_link);
        assert!(!paths.load_for_startup()?.1);
        let backups = fs::read_dir(temp.path())?
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.invalid-")
            })
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(backups[0].path())?, invalid);
        Ok(())
    }
}

#[cfg(test)]
mod public_drive_tests {
    use super::*;

    #[test]
    fn preferred_folder_is_local_intent_not_an_authorized_route() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_path_buf(),
        };
        assert!(paths.preferred_drive_folder().is_none());
        fs::write(
            paths.local.join("preferred-drive-folder.json"),
            br#"{"id":"preferred-folder-id","name":"Local preference"}"#,
        )?;
        let pref = paths
            .preferred_drive_folder()
            .context("missing preference")?;
        assert_eq!(pref.id, "preferred-folder-id");
        assert_eq!(pref.name, "Local preference");
        let cfg = Config::default();
        assert!(cfg
            .drive
            .destination_for_session(uuid::Uuid::new_v4())
            .is_err());
        assert!(!cfg.drive.auto_upload);
        fs::write(
            paths.local.join("preferred-drive-folder.json"),
            br#"{"id":"https://untrusted.invalid/path","name":"Invalid"}"#,
        )?;
        assert!(paths.preferred_drive_folder().is_none());
        Ok(())
    }
    #[test]
    fn publisher_client_pair_must_be_complete_and_valid() -> Result<()> {
        const ID: &str = "fixture-publisher.apps.googleusercontent.com";
        const SECRET: &str = "fixture-value-not-a-real-credential";
        assert!(publisher_client_from_values(None, None)?.is_none());
        assert!(publisher_client_from_values(Some(""), Some(" "))?.is_none());
        assert!(publisher_client_from_values(Some(ID), None).is_err());
        assert!(publisher_client_from_values(None, Some(SECRET)).is_err());
        assert!(publisher_client_from_values(Some("invalid.example"), Some(SECRET)).is_err());
        assert!(publisher_client_from_values(
            Some("bad/path.apps.googleusercontent.com"),
            Some(SECRET)
        )
        .is_err());
        let publisher = publisher_client_from_values(Some(ID), Some(SECRET))?;
        assert!(ensure_developer_client_allowed(publisher).is_err());
        assert!(ensure_developer_client_allowed(None).is_ok());
        Ok(())
    }

    #[test]
    fn publisher_client_bypasses_legacy_json_without_removing_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("legacy-client.json");
        let publisher = || {
            publisher_client_from_values(
                Some("fixture-publisher.apps.googleusercontent.com"),
                Some("fixture-value-not-a-real-credential"),
            )
        };
        let mut drive = DriveOptions::default();
        drive.desktop_credentials = Some(path.clone());
        // Missing/broken developer JSON cannot block a publisher-configured release.
        assert!(drive.credentials_with_publisher(None).is_err());
        let expected = "fixture-publisher.apps.googleusercontent.com";
        assert_eq!(
            drive.credentials_with_publisher(publisher()?)?.client_id,
            expected
        );
        let legacy = br#"{"installed":{"client_id":"fixture-developer.apps.googleusercontent.com","client_secret":"fixture-dev-not-a-real-credential"}}"#;
        fs::write(&path, legacy)?;
        assert_eq!(
            drive.credentials_with_publisher(None)?.client_id,
            "fixture-developer.apps.googleusercontent.com"
        );
        assert_eq!(
            drive.credentials_with_publisher(publisher()?)?.client_id,
            expected
        );
        assert_eq!(fs::read(&path)?, legacy);
        Ok(())
    }
    #[test]
    fn cloud_only_is_opt_in_and_requires_an_authorized_destination() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_path_buf(),
        };
        let mut cfg = Config::default();
        assert!(!cfg.drive.cloud_only);
        assert!(!cfg.ui_settings().cloud_only);
        let mut ui = cfg.ui_settings();
        ui.cloud_only = true;
        assert!(cfg.with_ui(ui.clone(), &paths).is_err());
        cfg.drive.folder_id = "root".into();
        assert!(cfg.with_ui(ui.clone(), &paths).is_err());
        cfg.drive.folder_owner_session = Some(uuid::Uuid::new_v4());
        let next = cfg.with_ui(ui, &paths)?;
        assert!(next.drive.cloud_only && next.drive.auto_upload);
        assert!(next.ui_settings().cloud_only);
        Ok(())
    }

    #[test]
    fn drive_staging_is_never_an_ordinary_clip_destination() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().to_path_buf(),
        };
        let mut cfg = Config::default();
        for reserved in ["cloud-staging", "CLOUD-STAGING", "cloud-staging\\nested"] {
            cfg.clips_dir = Some(temp.path().join(reserved));
            assert!(cfg.validate(&paths).is_err());
        }
        assert!(!reserved_clip_path(
            &temp.path().join("clips"),
            &temp.path().join("cloud-staging"),
        ));
        Ok(())
    }

    #[test]
    fn old_route_cannot_be_combined_with_new_grant() -> Result<()> {
        let old = uuid::Uuid::new_v4();
        let new = uuid::Uuid::new_v4();
        let mut drive = DriveOptions::default();
        drive.folder_id = "root".into();
        drive.folder_name = "My Drive".into();
        assert!(drive.destination_for_session(old).is_err());
        drive.folder_owner_session = Some(old);
        assert_eq!(drive.destination_for_session(old)?, "root");
        assert!(drive.destination_for_session(new).is_err());
        Ok(())
    }

    #[test]
    fn legacy_scope_is_narrowed_without_other_config_loss() -> Result<()> {
        let mut drive = DriveOptions::default();
        drive.scope = "drive".into();
        assert_eq!(drive.scope_name()?, "drive.file");
        drive.scope = "https://www.googleapis.com/auth/drive".into();
        assert_eq!(drive.scope_name()?, "drive.file");
        Ok(())
    }

    #[test]
    fn importing_client_disables_old_cloud_only_route_before_write() -> Result<()> {
        // This fixture contains no actual credentials or account information.
        if production_client_ready() {
            return Ok(()); // Publisher builds reject developer import entirely.
        }
        let tmp = tempfile::tempdir()?;
        let paths = Paths {
            config: tmp.path().join("config.toml"),
            local: tmp.path().to_owned(),
        };
        fs::write(
            &paths.config,
            r#"hotkey = "Alt+F10"
[drive]
folder_id = "root"
folder_name = "Old destination"
folder_owner_session = "00000000-0000-0000-0000-000000000001"
auto_upload = true
cloud_only = true
organize_by_game = true
"#,
        )?;
        let source = tmp.path().join("fixture.json");
        fs::write(
            &source,
            r#"{"installed":{"client_id":"synthetic-fixture.apps.googleusercontent.com","client_secret":"synthetic-placeholder"}}"#,
        )?;
        // Simulate an interrupted credential replacement: the destination is a directory.
        let dest = tmp.path().join("oauth").join("desktop-client.json");
        fs::create_dir_all(&dest)?;
        assert!(paths.import_oauth_desktop(&source).is_err());
        let failed_cfg = paths.load()?;
        assert!(!failed_cfg.drive.cloud_only && !failed_cfg.drive.auto_upload);
        assert!(
            failed_cfg.drive.folder_id.is_empty()
                && failed_cfg.drive.folder_owner_session.is_none()
        );
        fs::remove_dir(&dest)?;
        paths.import_oauth_desktop(&source)?;
        let cfg = paths.load()?;
        assert!(!cfg.drive.cloud_only && !cfg.drive.auto_upload);
        assert!(cfg.drive.folder_id.is_empty() && cfg.drive.folder_owner_session.is_none());
        assert!(cfg.drive.organize_by_game);
        Ok(())
    }

    #[test]
    fn clear_drive_route_preserves_other_settings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths {
            config: tmp.path().join("config.toml"),
            local: tmp.path().to_owned(),
        };
        fs::write(
            &paths.config,
            r#"hotkey = "Alt+F10"
[drive]
folder_id = "root"
folder_name = "My Drive"
folder_owner_session = "00000000-0000-0000-0000-000000000001"
auto_upload = true
cloud_only = true
anyone_with_link = true
organize_by_game = true
"#,
        )?;
        paths.clear_drive_route()?;
        let data = fs::read_to_string(&paths.config)?.parse::<toml_edit::DocumentMut>()?;
        assert_eq!(data["hotkey"].as_str(), Some("Alt+F10"));
        assert_eq!(data["drive"]["folder_id"].as_str(), Some(""));
        assert_eq!(data["drive"]["folder_name"].as_str(), Some(""));
        assert!(data["drive"]
            .as_table()
            .and_then(|t| t.get("folder_owner_session"))
            .is_none());
        assert_eq!(data["drive"]["auto_upload"].as_bool(), Some(false));
        assert_eq!(data["drive"]["cloud_only"].as_bool(), Some(false));
        assert_eq!(data["drive"]["anyone_with_link"].as_bool(), Some(false));
        assert_eq!(data["drive"]["organize_by_game"].as_bool(), Some(true));
        Ok(())
    }
}
