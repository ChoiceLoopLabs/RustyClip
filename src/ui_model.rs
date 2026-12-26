use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipStatus {
    #[default]
    Local,
    Queued,
    Uploading,
    Uploaded,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreviewState {
    #[default]
    Missing,
    Loading,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipAudioTrack {
    pub name: String,
    pub codec: String,
    pub channels: u32,
    pub sample_rate: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClipRow {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub game_id: String,
    #[serde(default)]
    pub game_title: String,
    #[serde(default)]
    pub audio_mode: String,
    /// None means not measured; Some(empty) means the file contains no audio stream.
    #[serde(default)]
    pub audio_tracks: Option<Vec<ClipAudioTrack>>,
    #[serde(default)]
    pub artwork_key: String,
    pub saved_at: i64,
    pub bytes: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub codec: String,
    pub folder: String,
    pub status: ClipStatus,
    pub progress: Option<u8>,
    pub thumbnail: Option<PathBuf>,
    #[serde(default)]
    pub preview_state: PreviewState,
    pub contact_sheet: Option<PathBuf>,
    pub drive_link: Option<String>,
    pub local: bool,
    /// Temporary private staging retained until a Drive-only clip is verified.
    #[serde(default)]
    pub cloud_staging: bool,
    /// Existing metadata could not be tied to a local file; never advertise cloud backup.
    #[serde(default)]
    pub metadata_unverified: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UploadRow {
    pub id: String,
    pub title: String,
    pub status: ClipStatus,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub bytes_per_sec: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsData {
    pub hotkey: String,
    pub buffer_seconds: u32,
    pub clips_dir: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub output_width: Option<u32>,
    pub output_height: Option<u32>,
    pub capture_window_title: Option<String>,
    pub capture_window_exe: Option<String>,
    pub output_index: u32,
    pub capture_backend: String,
    pub buffer_disk_cap_mib: u64,
    pub fps: u32,
    pub encoder: String,
    pub bitrate_kbps: u32,
    pub desktop_audio: Option<String>,
    pub system_audio: bool,
    pub system_audio_all_outputs: bool,
    pub system_audio_device: Option<String>,
    pub system_audio_volume: f32,
    pub mic_volume: f32,
    pub separate_audio_tracks: bool,
    pub mic: Option<String>,
    pub mute_desktop: bool,
    pub mute_mic: bool,
    pub auto_upload: bool,
    pub cloud_only: bool,
    pub auto_copy: bool,
    pub anyone_with_link: bool,
    pub organize_by_date: bool,
    pub organize_by_game: bool,
    pub start_buffer_on_launch: bool,
    pub clip_saved_sound: bool,
    pub voice_enabled: bool,
    pub voice_microphone: Option<String>,
    pub voice_phrase: String,
    pub voice_sensitivity: u8,
    pub start_with_windows: bool,
    pub close_to_tray: bool,
    pub appearance_mode: String,
    pub accent_color: String,
    pub animations_enabled: bool,
    pub performance_mode: bool,
    pub follow_windows_appearance: bool,
    pub glass_tint: u8,
    pub reduce_motion: bool,
}
impl Default for SettingsData {
    fn default() -> Self {
        let voice = crate::config::VoiceOptions::default();
        Self {
            hotkey: "Alt+F10".into(),
            buffer_seconds: 30,
            clips_dir: None,
            width: None,
            height: None,
            output_width: Some(1920),
            output_height: Some(1080),
            capture_window_title: None,
            capture_window_exe: None,
            output_index: 0,
            capture_backend: "auto".into(),
            buffer_disk_cap_mib: 2048,
            fps: 60,
            encoder: "auto".into(),
            bitrate_kbps: 14000,
            desktop_audio: None,
            system_audio: true,
            system_audio_all_outputs: true,
            system_audio_device: None,
            system_audio_volume: 1.0,
            mic_volume: 1.0,
            separate_audio_tracks: true,
            mic: None,
            mute_desktop: false,
            mute_mic: false,
            auto_upload: false,
            cloud_only: false,
            auto_copy: false,
            anyone_with_link: false,
            organize_by_date: false,
            organize_by_game: false,
            start_buffer_on_launch: false,
            clip_saved_sound: true,
            voice_enabled: voice.enabled,
            voice_microphone: voice.microphone,
            voice_phrase: voice.phrase,
            voice_sensitivity: voice.sensitivity,
            start_with_windows: false,
            close_to_tray: true,
            appearance_mode: "medal".into(),
            accent_color: "clear".into(),
            animations_enabled: true,
            performance_mode: false,
            follow_windows_appearance: false,
            glass_tint: 20,
            reduce_motion: false,
        }
    }
}

/// Public-safe hint only. The raw title, executable path and HWND remain in
/// memory in the tray process until the user chooses the suggestion.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DetectedWindowHint {
    pub id: u64,
    pub game_title: String,
}

/// UI-safe recognition states. Never transport raw speech or PCM over IPC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceStatus {
    #[default]
    Disabled,
    Starting,
    Listening,
    Detected,
    Unavailable,
    Testing,
    TestPassed,
    TestTimedOut,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceInfo {
    pub state: VoiceStatus,
    pub detail: String,
    pub level: Option<u8>,
    /// Local input token ID and human-readable display name.
    pub devices: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub hotkey: String,
    #[serde(default)]
    pub game_id: String,
    #[serde(default)]
    pub game_title: String,
    #[serde(default)]
    pub game_artwork: Option<PathBuf>,
    #[serde(default)]
    pub game_icon: Option<PathBuf>,
    #[serde(default)]
    pub detected_window: Option<DetectedWindowHint>,
    #[serde(default)]
    pub system_audio_level: Option<f32>,
    #[serde(default)]
    pub loopback_status: Option<(u32, bool)>,
    #[serde(default)]
    pub mic_audio_level: Option<f32>,
    #[serde(default)]
    pub audio_outputs: Vec<(String, String)>,
    #[serde(default)]
    pub voice: VoiceInfo,
    pub buffered_seconds: u32,
    pub buffer_seconds: u32,
    pub recording: bool,
    pub paused: bool,
    pub status: String,
    pub drive_name: String,
    pub drive_connected: bool,
    #[serde(default)]
    pub drive_profile_safe: bool,
    /// A locally verified OAuth grant is present, even while the account label is loading.
    #[serde(default)]
    pub drive_preview_ready: bool,
    #[serde(default)]
    pub drive_client_ready: bool,
    #[serde(default)]
    pub production_client_ready: bool,
    #[serde(default)]
    pub production_picker_ready: bool,
    #[serde(default)]
    pub drive_destination_ready: bool,
    #[serde(default)]
    pub preferred_drive_folder: Option<crate::config::PreferredDriveFolder>,
    #[serde(default)]
    pub drive_auth_busy: bool,
    #[serde(default)]
    pub drive_auth_can_cancel: bool,
    #[serde(default)]
    pub drive_auth_message: String,
    #[serde(default)]
    pub drive_auth_epoch: u64,
    pub drive_account: String,
    pub clips: Vec<ClipRow>,
    pub uploads: Vec<UploadRow>,
    /// A bounded IPC snapshot may omit older catalog/queue rows, never deleting them.
    #[serde(default)]
    pub catalog_truncated: bool,
    /// Fail-closed state if even non-catalog data cannot fit the IPC limit.
    #[serde(default)]
    pub state_error: Option<String>,
    pub settings: SettingsData,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            hotkey: "Alt+F10".into(),
            game_id: "desktop".into(),
            game_title: "Desktop".into(),
            game_artwork: None,
            game_icon: None,
            detected_window: None,
            system_audio_level: None,
            loopback_status: None,
            mic_audio_level: None,
            audio_outputs: Vec::new(),
            voice: VoiceInfo::default(),
            buffered_seconds: 0,
            buffer_seconds: 30,
            recording: false,
            paused: true,
            status: "Connecting to the local recorder…".into(),
            drive_name: "Not selected".into(),
            drive_connected: false,
            drive_profile_safe: false,
            drive_preview_ready: false,
            drive_client_ready: false,
            production_client_ready: false,
            production_picker_ready: false,
            drive_destination_ready: false,
            preferred_drive_folder: None,
            drive_auth_busy: false,
            drive_auth_can_cancel: false,
            drive_auth_message: String::new(),
            drive_auth_epoch: 0,
            drive_account: String::new(),
            clips: Vec::new(),
            uploads: Vec::new(),
            catalog_truncated: false,
            state_error: None,
            settings: SettingsData::default(),
        }
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FolderRow {
    pub id: String,
    pub name: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FolderPage {
    #[serde(default)]
    pub auth_epoch: u64,
    pub parent: String,
    pub query: String,
    pub folders: Vec<FolderRow>,
    pub next_page_token: Option<String>,
    pub error: Option<String>,
    pub append: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum UiCommand {
    Clip,
    TogglePause,
    OpenClips,
    OpenLogs,
    ConnectDrive,
    SwitchGoogleAccount,
    DisconnectGoogle,
    PickGoogleFolder,
    CreateRustyClipFolder,
    CancelDriveSignIn,
    OpenDriveSetup,
    ImportOAuth,
    RegisterManualGame {
        title: String,
    },
    RemoveManualGame,
    UseDetectedGameWindow {
        id: u64,
    },
    ChooseGameArtwork {
        game_id: String,
    },
    ClearGameArtwork {
        game_id: String,
    },
    ShowLegacy,
    Quit,
    OpenConfig,
    PlayClip(String),
    PlayInApp(String),
    OpenClipLocation(String),
    ExportClip(String),
    TrimClip {
        id: String,
        start_ms: u64,
        end_ms: u64,
    },
    OpenClipDrive(String),
    CopyClipLink(String),
    DeleteClip(String),
    RenameClip {
        id: String,
        title: String,
    },
    QueueClip(String),
    PreparePreview(String),
    PrepareThumbnail(String),
    /// Visible, prioritized IDs only; the recorder cancels obsolete thumbnail jobs.
    VisibleThumbnails(Vec<String>),
    RetryThumbnail(String),
    RetryUpload(String),
    ClearCompleted,
    ListFolders {
        parent: String,
        query: String,
        page_token: Option<String>,
    },
    CreateFolder {
        parent: String,
        name: String,
    },
    SetFolder(String),
    PickClipsDirectory,
    SaveSettings(SettingsData),
    SaveHotkey(String),
    ScanDevices,
    TestVoiceClip,
    ScanVoiceDevices,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AppEvent {
    State(Snapshot),
    Toast(String),
    Folders(FolderPage),
    Devices(Vec<String>),
    SettingsSaved(bool, String),
    HotkeySaved {
        requested: String,
        success: bool,
        message: String,
    },
    ClipsDirectorySelected(String),
    DetectedWindowSelected {
        id: u64,
        selection: Option<(String, String)>,
    },
    OpenNativePlayer(PathBuf),
    Activate,
}

#[cfg(test)]
mod detected_window_hint_tests {
    use super::*;
    #[test]
    fn hint_serializes_only_safe_game_name_and_request_identity() {
        let snapshot = Snapshot {
            detected_window: Some(DetectedWindowHint {
                id: 42,
                game_title: "Synthetic Game".into(),
            }),
            ..Snapshot::default()
        };
        let value = serde_json::to_value(snapshot).unwrap();
        let hint = value["detected_window"].as_object().unwrap();
        assert_eq!(hint.len(), 2);
        assert_eq!(hint["id"], 42);
        assert_eq!(hint["game_title"], "Synthetic Game");
    }
}

#[cfg(test)]
mod voice_model_tests {
    use super::*;

    #[test]
    fn old_settings_and_state_packets_default_to_disabled_voice() {
        let mut json = serde_json::to_value(Snapshot::default()).unwrap();
        let object = json.as_object_mut().unwrap();
        object.remove("voice");
        let settings = object.get_mut("settings").unwrap().as_object_mut().unwrap();
        for name in [
            "voice_enabled",
            "voice_microphone",
            "voice_phrase",
            "voice_sensitivity",
        ] {
            settings.remove(name);
        }
        let decoded: Snapshot = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.voice, VoiceInfo::default());
        assert_eq!(decoded.voice.state, VoiceStatus::Disabled);
        assert!(!decoded.settings.voice_enabled);
        assert!(decoded.settings.voice_microphone.is_none());
        assert_eq!(decoded.settings.voice_phrase, "Hey Rusty, clip that.");
        assert_eq!(decoded.settings.voice_sensitivity, 65);
        let partial: VoiceInfo = serde_json::from_str("{}").unwrap();
        assert_eq!(partial, VoiceInfo::default());
    }

    #[test]
    fn voice_ipc_roundtrips_status_devices_and_commands_without_audio_data() {
        let states = [
            VoiceStatus::Disabled,
            VoiceStatus::Starting,
            VoiceStatus::Listening,
            VoiceStatus::Detected,
            VoiceStatus::Unavailable,
            VoiceStatus::Testing,
            VoiceStatus::TestPassed,
            VoiceStatus::TestTimedOut,
        ];
        for state in states {
            let voice = VoiceInfo {
                state,
                detail: "Synthetic voice status".into(),
                level: Some(23),
                devices: vec![("fixture-id".into(), "Fixture Mic".into())],
            };
            let encoded = serde_json::to_value(&voice).unwrap();
            assert_eq!(encoded.as_object().unwrap().len(), 4);
            let restored: VoiceInfo = serde_json::from_value(encoded).unwrap();
            assert_eq!(restored, voice);
        }
        for action in [UiCommand::TestVoiceClip, UiCommand::ScanVoiceDevices] {
            let encoded = serde_json::to_string(&action).unwrap();
            let restored: UiCommand = serde_json::from_str(&encoded).unwrap();
            assert_eq!(serde_json::to_string(&restored).unwrap(), encoded);
        }
    }
}
