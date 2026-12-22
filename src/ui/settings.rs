//! Settings controls for the egui dashboard. Changes are staged locally and saved
//! through the existing tray backend; this view never touches files or devices directly.
use std::{
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

use eframe::egui::{self, RichText};
use global_hotkey::hotkey::HotKey;

use super::theme::{self, AMBER, LIVE, MUTED, PRIMARY_INK, RADIUS, READY, TEXT};
use crate::ui_model::{AppEvent, SettingsData, Snapshot, UiCommand};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    Appearance,
    Recorder,
    Audio,
    Hotkeys,
    Drive,
    System,
    Advanced,
}
#[derive(Default)]
pub struct SettingsView {
    tab: SettingsTab,
    updates: crate::update_check::UpdateView,
    baseline: Option<SettingsData>,
    draft: Option<SettingsData>,
    last_snapshot: Option<SettingsData>,
    external_change: bool,
    waiting: bool,
    waiting_since: Option<Instant>,
    devices: Vec<String>,
    scan_pending: bool,
    scan_since: Option<Instant>,
    scanned: bool,
    capturing: bool,
    notice: Option<(bool, String)>,
    cloud: super::drive_picker::CloudControls,
    developer_folders: super::drive_picker::DrivePicker,
}

impl SettingsView {
    pub(super) fn open_audio(&mut self) {
        self.tab = SettingsTab::Audio;
    }
    pub fn event(&mut self, event: &AppEvent) {
        self.cloud.event(event);
        self.developer_folders.event(event);
        match event {
            AppEvent::Devices(devices) => {
                self.devices = devices
                    .iter()
                    .filter(|device| !device.trim().is_empty())
                    .cloned()
                    .collect();
                self.devices.sort_by_key(|name| name.to_lowercase());
                self.devices.dedup();
                self.scanned = true;
                self.scan_pending = false;
                self.scan_since = None;
            }
            AppEvent::SettingsSaved(ok, message) => {
                if !self.waiting {
                    return;
                }
                self.waiting = false;
                self.waiting_since = None;
                if *ok {
                    // The save receipt may arrive before the following snapshot. Keep the
                    // staged version until the actual active configuration is observed.
                    self.baseline.clone_from(&self.draft);
                    self.external_change = false;
                }
                self.notice = Some((*ok, message.clone()));
            }
            _ => {}
        }
    }

    fn synchronize(&mut self, settings: &SettingsData) {
        if self.waiting || self.last_snapshot.as_ref() == Some(settings) {
            return;
        }
        let dirty = self.draft != self.baseline;
        self.last_snapshot = Some(settings.clone());
        if self.draft.is_none() || !dirty || self.draft.as_ref() == Some(settings) {
            self.baseline = Some(settings.clone());
            self.draft = Some(settings.clone());
            self.external_change = false;
        } else {
            // Keep the user's text intact if an external edit was picked up by the tray.
            self.external_change = true;
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, tx: &Sender<UiCommand>) {
        if self
            .waiting_since
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(30))
        {
            self.waiting = false;
            self.waiting_since = None;
            self.notice = Some((
                false,
                "Settings response timed out. Check current settings before retrying.".into(),
            ));
        }
        if self
            .scan_since
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(30))
        {
            self.scan_pending = false;
            self.scan_since = None;
            self.notice = Some((
                false,
                "Audio device scan timed out. Try Refresh again.".into(),
            ));
        }
        self.synchronize(&snapshot.settings);
        if self.draft.is_none() {
            return;
        }
        theme::section_title(
            ui,
            "Settings",
            "Tune the replay buffer, audio, hotkey, and Google Drive without leaving RustyClip.",
        );

        let dirty = self.draft != self.baseline;
        let validation = self.draft.as_ref().and_then(validate);
        ui.horizontal_wrapped(|ui| {
            let save = egui::Button::new(RichText::new("Save settings").strong().color(
                if dirty && !self.waiting && !self.external_change && validation.is_none() {
                    theme::tone(PRIMARY_INK)
                } else {
                    theme::tone(MUTED)
                },
            ))
            .fill(
                if dirty && !self.waiting && !self.external_change && validation.is_none() {
                    theme::tone(AMBER)
                } else {
                    theme::surface(theme::CARD)
                },
            )
            .corner_radius(RADIUS);
            if ui
                .add_enabled(
                    dirty && !self.waiting && !self.external_change && validation.is_none(),
                    save,
                )
                .clicked()
            {
                if let Some(cfg) = self.draft.clone() {
                    self.waiting = self.send(tx, UiCommand::SaveSettings(cfg));
                    self.waiting_since = self.waiting.then(Instant::now);
                }
            }
            if self.waiting {
                ui.spinner();
                helper(ui, "Applying changes…");
            } else {
                if ui
                    .add_enabled(
                        dirty || self.external_change,
                        theme::secondary(if self.external_change {
                            "Use current settings"
                        } else {
                            "Reset unsaved changes"
                        }),
                    )
                    .clicked()
                {
                    if self.external_change {
                        self.baseline.clone_from(&self.last_snapshot);
                    }
                    self.draft.clone_from(&self.baseline);
                    self.external_change = false;
                    self.capturing = false;
                    self.notice = None;
                }
                helper(
                    ui,
                    if dirty {
                        "Unsaved changes"
                    } else {
                        "Up to date"
                    },
                );
            }
        });
        if self.external_change {
            ui.label(RichText::new("Settings changed outside this window. Load the current settings before applying edits.").color(theme::tone(AMBER)).small());
        } else if let Some(error) = validation {
            ui.label(RichText::new(error).color(theme::tone(LIVE)).small());
        }
        if let Some((ok, message)) = &self.notice {
            ui.label(
                RichText::new(message)
                    .color(if *ok {
                        theme::tone(READY)
                    } else {
                        theme::tone(LIVE)
                    })
                    .small(),
            );
        }
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            for (tab, label) in [
                (SettingsTab::Appearance, "Appearance"),
                (SettingsTab::Recorder, "Recorder"),
                (SettingsTab::Audio, "Audio"),
                (SettingsTab::Hotkeys, "Hotkeys"),
                (SettingsTab::Drive, "Google Drive"),
                (SettingsTab::System, "System"),
                (SettingsTab::Advanced, "Advanced"),
            ] {
                ui.selectable_value(&mut self.tab, tab, label);
            }
        });
        ui.add_space(6.0);

        let Some(mut cfg) = self.draft.take() else {
            return;
        };
        // Leave the header visible while this area scrolls. Its keyboard/tab order
        // is the same as the displayed order of the sections.
        egui::ScrollArea::vertical()
            .id_salt("settings_cards")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_enabled_ui(!self.waiting, |ui| match self.tab {
                    SettingsTab::Appearance => self.appearance(ui, &mut cfg),
                    SettingsTab::Recorder => self.recorder(ui, &mut cfg, snapshot, tx),
                    SettingsTab::Audio => self.audio(ui, &mut cfg, snapshot, tx),
                    SettingsTab::Hotkeys => self.hotkey(ui, &mut cfg),
                    SettingsTab::Drive => self.drive(ui, &mut cfg, snapshot, tx),
                    SettingsTab::System => self.system(ui, &mut cfg, tx),
                    SettingsTab::Advanced => self.advanced(ui, snapshot, tx),
                });
            });
        self.draft = Some(cfg);
    }

    fn appearance(&mut self, ui: &mut egui::Ui, cfg: &mut SettingsData) {
        card(
            ui,
            "Appearance",
            "Native Windows materials and a readable, adaptive interface.",
            |ui| {
                let appearance = theme::appearance();
                let status = if appearance.glass {
                    if appearance.frosted {
                        "Frosted acrylic active"
                    } else {
                        "Liquid acrylic active"
                    }
                } else if appearance.light {
                    "Solid Light active"
                } else {
                    "Solid Dark active"
                };
                ui.label(
                    egui::RichText::new(status)
                        .strong()
                        .color(if appearance.glass {
                            theme::tone(READY)
                        } else {
                            theme::tone(MUTED)
                        }),
                );
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    for (id, name) in [
                        ("liquid", "Liquid Glass"),
                        ("frosted", "Frosted Glass"),
                        ("dark", "Solid Dark"),
                        ("light", "Solid Light"),
                    ] {
                        ui.selectable_value(&mut cfg.appearance_mode, id.into(), name);
                    }
                });
                ui.checkbox(
                    &mut cfg.follow_windows_appearance,
                    "Follow Windows light / dark appearance",
                );
                if cfg.follow_windows_appearance {
                    helper(ui, "Windows light mode uses Solid Light. Windows dark mode uses your selected dark or glass material.");
                }
                ui.add_enabled_ui(matches!(cfg.appearance_mode.as_str(), "liquid" | "frosted") && !cfg.performance_mode, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Dark tint");
                    ui.add(egui::Slider::new(&mut cfg.glass_tint, 45..=90).suffix("%"));
                });
                helper(ui, "Frosted Glass uses a denser tint than Liquid Glass. Native blur radius is controlled by Windows.");
            });
                ui.separator();
                ui.label(egui::RichText::new("Accent color").strong());
                ui.horizontal_wrapped(|ui| {
                    for (id, name) in [
                        ("amber", "Amber"),
                        ("blue", "Ice Blue"),
                        ("mint", "Mint"),
                        ("violet", "Violet"),
                    ] {
                        ui.selectable_value(&mut cfg.accent_color, id.into(), name);
                    }
                });
            },
        );
        card(
            ui,
            "Motion & efficiency",
            "Choose responsiveness and performance without affecting recording.",
            |ui| {
                ui.checkbox(&mut cfg.animations_enabled, "Enable interface animations");
                ui.checkbox(&mut cfg.reduce_motion, "Reduce interface animations");
                ui.checkbox(&mut cfg.performance_mode, "Performance mode");
                helper(ui, "Performance mode uses a solid surface, disables transitions and reduces dashboard refresh frequency. Recorder and uploads continue normally.");
                helper(ui, "Save settings to apply. Windows may disallow Acrylic; the interface then uses a solid material.");
            },
        );
    }

    fn recorder(
        &mut self,
        ui: &mut egui::Ui,
        cfg: &mut SettingsData,
        snapshot: &Snapshot,
        tx: &Sender<UiCommand>,
    ) {
        card(
            ui,
            "Recorder",
            "Rolling replay and encoding quality.",
            |ui| {
                let capture = if snapshot.paused {
                    ("Paused", theme::tone(MUTED))
                } else if snapshot.recording {
                    ("Recording", theme::tone(LIVE))
                } else {
                    ("Not recording", theme::tone(MUTED))
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(capture.0).strong().color(capture.1));
                    if ui
                        .add(theme::secondary(if snapshot.paused {
                            "Resume buffer"
                        } else {
                            "Pause buffer"
                        }))
                        .clicked()
                    {
                        self.send(tx, UiCommand::TogglePause);
                    }
                });
                ui.separator();
                settings_grid(ui, "recorder_values", |ui| {
                    ui.label("Buffer length");
                    ui.add(
                        egui::DragValue::new(&mut cfg.buffer_seconds)
                            .range(10..=120)
                            .speed(2.0)
                            .suffix(" seconds"),
                    );
                    ui.end_row();

                    ui.label("Capture area");
                    egui::ComboBox::from_id_salt("settings_resolution")
                        .selected_text(format_resolution(cfg.width, cfg.height))
                        .width(control_width(ui))
                        .show_ui(ui, |ui| {
                            for (width, height) in [
                                (None, None),
                                (Some(1280), Some(720)),
                                (Some(1600), Some(900)),
                                (Some(1920), Some(1080)),
                                (Some(2560), Some(1440)),
                                (Some(3840), Some(2160)),
                            ] {
                                let selected = cfg.width == width && cfg.height == height;
                                if ui
                                    .selectable_label(selected, format_resolution(width, height))
                                    .clicked()
                                {
                                    cfg.width = width;
                                    cfg.height = height;
                                }
                            }
                        });
                    ui.end_row();
                    if let (Some(w), Some(h)) = (&mut cfg.width, &mut cfg.height) {
                        ui.label("Width × height");
                        ui.horizontal_wrapped(|ui| {
                            ui.add(egui::DragValue::new(w).range(128..=7680).speed(2.0));
                            ui.label("×");
                            ui.add(egui::DragValue::new(h).range(128..=4320).speed(2.0));
                        });
                        ui.end_row();
                    }

                    ui.label("Frame rate");
                    ui.add(
                        egui::DragValue::new(&mut cfg.fps)
                            .range(15..=120)
                            .suffix(" FPS"),
                    );
                    ui.end_row();

                    ui.label("Preferred codec");
                    egui::ComboBox::from_id_salt("settings_codec")
                        .selected_text(encoder_label(&cfg.encoder))
                        .width(control_width(ui))
                        .show_ui(ui, |ui| {
                            for id in [
                                "auto",
                                "h264_nvenc",
                                "hevc_nvenc",
                                "h264_qsv",
                                "hevc_qsv",
                                "libx264",
                            ] {
                                ui.selectable_value(
                                    &mut cfg.encoder,
                                    id.to_owned(),
                                    encoder_label(id),
                                );
                            }
                        });
                    ui.end_row();

                    ui.label("Video bitrate");
                    ui.add(
                        egui::DragValue::new(&mut cfg.bitrate_kbps)
                            .range(1_000..=100_000)
                            .speed(250.0)
                            .suffix(" kbps"),
                    );
                    ui.end_row();
                });
                helper(ui, "Use an even buffer length from 10–120 seconds. H.264 is easiest to share. Changes may restart the buffer.");
            },
        );
    }

    fn audio(
        &mut self,
        ui: &mut egui::Ui,
        cfg: &mut SettingsData,
        snapshot: &Snapshot,
        tx: &Sender<UiCommand>,
    ) {
        card(
            ui,
            "Playback capture",
            "Capture Windows output automatically, or select a legacy input.",
            |ui| {
                ui.checkbox(
                    &mut cfg.system_audio,
                    "Capture system playback automatically",
                );
                if cfg.system_audio {
                    settings_grid(ui, "playback_output", |ui| {
                        ui.label("Playback output");
                        output_device(
                            ui,
                            &snapshot.audio_outputs,
                            &mut cfg.system_audio_device,
                            &mut cfg.system_audio_all_outputs,
                        );
                        ui.end_row();
                    });
                    helper(ui, "All active outputs mixes supported playback from speakers, headphones and virtual devices (up to 8, including private calls and notifications). Follow Windows default tracks default changes. A selected device records silence if disconnected; it never falls back to another output.");
                    if cfg.system_audio_all_outputs && cfg.system_audio_device.is_none() {
                        helper(ui, "If another app mirrors the same sound to multiple devices it can be heard more than once. Choose one output to avoid mirrored audio.");
                    }
                    if snapshot.audio_outputs.is_empty() {
                        helper(ui, "No active outputs found yet. Follow Windows default remains available.");
                    }
                } else {
                    settings_grid(ui, "legacy_audio", |ui| {
                        ui.label("Legacy playback input");
                        device(
                            ui,
                            "settings_desktop_device",
                            &self.devices,
                            &mut cfg.desktop_audio,
                        );
                        ui.end_row();
                    });
                    helper(ui, "Optional Stereo Mix or virtual loopback input. None disables legacy playback capture; the input choice is retained when automatic mode is enabled.");
                }
                ui.separator();
                ui.checkbox(&mut cfg.mute_desktop, "Mute desktop / game audio");
                if let Some(level) = snapshot.system_audio_level.filter(|v| v.is_finite()) {
                    ui.label(
                        egui::RichText::new("Live system playback peak")
                            .small()
                            .strong(),
                    );
                    ui.add(
                        egui::ProgressBar::new(level.clamp(0.0, 1.0))
                            .desired_width(ui.available_width().min(300.0))
                            .show_percentage(),
                    );
                } else {
                    helper(ui, "Live playback peak is unavailable until a supported system audio capture is running.");
                }
                ui.add_enabled_ui(!cfg.mute_desktop, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Playback recording gain");
                        gain_slider(ui, &mut cfg.system_audio_volume);
                    });
                });
            },
        );
        card(
            ui,
            "Microphone",
            "Choose your voice input independently of system playback.",
            |ui| {
                if !self.scanned && !self.scan_pending {
                    self.scan_pending = self.send(tx, UiCommand::ScanDevices);
                    self.scan_since = self.scan_pending.then(Instant::now);
                    self.scanned = true;
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            !self.scan_pending,
                            theme::secondary("Refresh audio devices"),
                        )
                        .clicked()
                    {
                        self.scan_pending = self.send(tx, UiCommand::ScanDevices);
                        self.scan_since = self.scan_pending.then(Instant::now);
                    }
                    if self.scan_pending {
                        ui.spinner();
                        helper(ui, "Scanning DirectShow inputs.");
                    }
                });
                settings_grid(ui, "mic_audio", |ui| {
                    ui.label("Microphone input");
                    device(ui, "settings_mic_device", &self.devices, &mut cfg.mic);
                    ui.end_row();
                });
                ui.separator();
                ui.checkbox(&mut cfg.mute_mic, "Mute microphone");
                ui.add_enabled_ui(!cfg.mute_mic && cfg.mic.is_some(), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Microphone recording gain");
                        gain_slider(ui, &mut cfg.mic_volume);
                    });
                });
                if self.scanned && !self.scan_pending && self.devices.is_empty() {
                    ui.label(egui::RichText::new("No DirectShow microphone inputs found. Automatic playback capture can remain enabled.").color(theme::tone(AMBER)).small());
                }
                if let Some(level) = snapshot.mic_audio_level.filter(|v| v.is_finite()) {
                    ui.label(
                        egui::RichText::new("Recent microphone peak (recorded gain)")
                            .small()
                            .strong(),
                    );
                    ui.add(
                        egui::ProgressBar::new(level.clamp(0.0, 1.0))
                            .desired_width(ui.available_width().min(300.0))
                            .show_percentage(),
                    );
                } else {
                    helper(ui, "Microphone meter unavailable until a selected, unmuted microphone and supported FFmpeg capture are running.");
                }
                helper(ui, "These gain controls change saved recordings, not Windows speaker volume. Save settings to apply; audio changes may restart the replay buffer.");
            },
        );
        card(
            ui,
            "Audio tracks",
            "Choose how game playback and voice are written into the replay.",
            |ui| {
                ui.checkbox(
                    &mut cfg.separate_audio_tracks,
                    "Include separate system and microphone tracks",
                );
                helper(ui, "When both inputs are active, a playable mixed track remains first. Optional isolated tracks can be selected in compatible video editors and players.");
            },
        );
    }

    fn hotkey(&mut self, ui: &mut egui::Ui, cfg: &mut SettingsData) {
        card(
            ui,
            "Clip hotkey",
            "Save a replay from a game or the Windows desktop.",
            |ui| {
                if self.capturing {
                    let key = ui.input(|input| {
                        input.events.iter().find_map(|event| match event {
                            egui::Event::Key {
                                key,
                                pressed: true,
                                repeat: false,
                                modifiers,
                                ..
                            } => Some((*key, *modifiers)),
                            _ => None,
                        })
                    });
                    if let Some((key, modifiers)) = key {
                        if key == egui::Key::Escape {
                            self.capturing = false;
                        } else {
                            let value = captured_hotkey(key, modifiers);
                            if value.parse::<HotKey>().is_ok() {
                                cfg.hotkey = value;
                                self.capturing = false;
                                self.notice = None;
                            } else {
                                self.notice = Some((false, "That key isn’t supported. Try a letter, number, or function key.".into()));
                            }
                        }
                    }
                }

                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled(
                        !self.capturing,
                        egui::TextEdit::singleline(&mut cfg.hotkey)
                            .desired_width(164.0)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("Alt+F10"),
                    );
                    if ui
                        .add(theme::secondary(if self.capturing {
                            "Cancel capture"
                        } else {
                            "Record shortcut"
                        }))
                        .clicked()
                    {
                        self.capturing = !self.capturing;
                    }
                    if ui.add(theme::secondary("Use Alt+F10")).clicked() {
                        cfg.hotkey = "Alt+F10".into();
                        self.capturing = false;
                    }
                });
                if self.capturing {
                    ui.label(
                        RichText::new("Press the shortcut now. Esc cancels.")
                            .color(theme::tone(AMBER))
                            .small(),
                    );
                } else {
                    helper(ui, "The existing shortcut stays active unless Windows accepts its replacement. If capture is intercepted, type the shortcut above.");
                }
            },
        );
    }

    fn drive(
        &mut self,
        ui: &mut egui::Ui,
        cfg: &mut SettingsData,
        snapshot: &Snapshot,
        tx: &Sender<UiCommand>,
    ) {
        card(
            ui,
            "Your Google account",
            "Secure sign-in through your browser.",
            |ui| {
                self.cloud.account(ui, snapshot, tx);
            },
        );
        card(
            ui,
            "Upload destination",
            "Choose where new clips are uploaded.",
            |ui| {
                self.cloud.destination(ui, snapshot, tx);
            },
        );
        card(
            ui,
            "Automatic uploads",
            "Clips are saved locally before anything is uploaded.",
            |ui| {
                ui.add_enabled(
                    cfg.auto_upload
                        || (snapshot.drive_connected && snapshot.drive_destination_ready),
                    egui::Checkbox::new(&mut cfg.auto_upload, "Automatically upload new clips"),
                );
                if !snapshot.drive_connected || !snapshot.drive_destination_ready {
                    helper(ui, "Connect an account and choose a destination before enabling automatic uploads.");
                }
                cfg.anyone_with_link = false;
                ui.checkbox(&mut cfg.auto_copy, "Copy the Drive link after upload");
                ui.checkbox(
                    &mut cfg.organize_by_date,
                    "Organize clips into monthly folders",
                );
                ui.checkbox(
                    &mut cfg.organize_by_game,
                    "Organize clips into game folders",
                );
                helper(ui, "Game folders use the detected game at capture time. If monthly folders are also enabled, they are nested inside the game folder.");
                helper(ui, "RustyClip never grants public link access automatically. Links obey existing Drive permissions; share explicitly in Google Drive.");
                helper(ui, "Save settings to apply these upload preferences.");
            },
        );
    }

    fn advanced(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, tx: &Sender<UiCommand>) {
        card(ui, "Developer Configuration", "Only for testing your own OAuth client in a developer build. Not required for normal Google sign-in.", |ui| {
            if snapshot.production_client_ready {
                ui.label(RichText::new("The production client is configured. No developer credentials are needed.").strong().color(theme::tone(READY)));
            } else {
                ui.label(RichText::new(if snapshot.drive_client_ready { "Developer OAuth client configured" } else { "Developer OAuth client not configured" }).strong());
                helper(ui, "Developers can create a Google Cloud project, enable Drive API, and configure a Desktop OAuth client for their own testing. Its JSON belongs on your PC, not in chat or source code.");
                if ui.button("Open Google Cloud setup").clicked() { self.send(tx, UiCommand::OpenDriveSetup); }
                ui.horizontal_wrapped(|ui| {
                    ui.hyperlink_to("Enable Drive API", "https://console.cloud.google.com/apis/library/drive.googleapis.com");
                    ui.hyperlink_to("Consent / test users", "https://console.cloud.google.com/auth/audience");
                });
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!snapshot.drive_auth_busy, theme::secondary("Import Developer OAuth JSON")).clicked() {
                        self.send(tx, UiCommand::ImportOAuth);
                    }
                    if ui.add_enabled(snapshot.drive_client_ready && !snapshot.drive_auth_busy, theme::secondary("Developer sign-in")).clicked() {
                        self.send(tx, UiCommand::ConnectDrive);
                    }
                    if snapshot.drive_auth_busy && snapshot.drive_auth_can_cancel && ui.button("Cancel").clicked() {
                        self.send(tx, UiCommand::CancelDriveSignIn);
                    }
                });
                if !snapshot.drive_auth_message.is_empty() { helper(ui, &snapshot.drive_auth_message); }
            }
            if ui.button("Open advanced config file").clicked() {
                self.send(tx, UiCommand::OpenConfig);
            }
        });
        if !snapshot.production_client_ready {
            egui::CollapsingHeader::new("Developer folder tools")
                .default_open(false)
                .show(ui, |ui| {
                    helper(ui, "Legacy folder browsing is for developer connections only. Folder visibility depends on the OAuth scope.");
                    self.developer_folders.developer_browser(ui, snapshot, tx);
                });
        }
    }

    fn system(&mut self, ui: &mut egui::Ui, cfg: &mut SettingsData, tx: &Sender<UiCommand>) {
        card(
            ui,
            "System",
            "Windows startup, tray behavior, and troubleshooting.",
            |ui| {
                ui.checkbox(
                    &mut cfg.start_with_windows,
                    "Launch tray recorder at Windows sign-in",
                );
                ui.checkbox(&mut cfg.close_to_tray, "Close dashboard to tray");
                helper(
                    ui,
                    "The recorder stays in the tray while the dashboard is hidden.",
                );
                ui.horizontal_wrapped(|ui| {
                    if ui.add(theme::secondary("Open clips folder")).clicked() {
                        self.send(tx, UiCommand::OpenClips);
                    }
                    if ui.add(theme::secondary("Open logs")).clicked() {
                        self.send(tx, UiCommand::OpenLogs);
                    }
                });
            },
        );
        card(
            ui,
            "Updates",
            "Check for newer stable RustyClip releases.",
            |ui| {
                self.updates.show(ui);
            },
        );
    }

    fn send(&mut self, tx: &Sender<UiCommand>, command: UiCommand) -> bool {
        if tx.send(command).is_ok() {
            true
        } else {
            self.notice = Some((
                false,
                "Recorder connection lost. Reopen the dashboard from the tray.".into(),
            ));
            false
        }
    }
}

fn output_device(
    ui: &mut egui::Ui,
    outputs: &[(String, String)],
    selected: &mut Option<String>,
    all_outputs: &mut bool,
) {
    let choice = match selected.as_deref() {
        None if *all_outputs => "All active playback outputs",
        None => "Follow Windows default",
        Some(id) => outputs
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, label)| label.as_str())
            .unwrap_or("Saved device unavailable"),
    };
    egui::ComboBox::from_id_salt("system_audio_output")
        .selected_text(choice)
        .width(control_width(ui))
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(
                    *all_outputs && selected.is_none(),
                    "All active playback outputs",
                )
                .clicked()
            {
                *selected = None;
                *all_outputs = true;
            }
            if ui
                .selectable_label(
                    !*all_outputs && selected.is_none(),
                    "Follow Windows default",
                )
                .clicked()
            {
                *selected = None;
                *all_outputs = false;
            }
            for (id, name) in outputs {
                if ui
                    .selectable_label(selected.as_ref() == Some(id), name)
                    .clicked()
                {
                    *selected = Some(id.clone());
                    *all_outputs = false;
                }
            }
            if selected
                .as_ref()
                .is_some_and(|id| !outputs.iter().any(|(key, _)| key == id))
            {
                ui.label(egui::RichText::new("Saved device unavailable").weak());
            }
        });
}

fn gain_slider(ui: &mut egui::Ui, gain: &mut f32) {
    let mut percent = (*gain * 100.0).round() as u16;
    if ui
        .add(egui::Slider::new(&mut percent, 0..=200).suffix("%"))
        .changed()
    {
        *gain = f32::from(percent) / 100.0;
    }
}
fn settings_grid(ui: &mut egui::Ui, id: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing(egui::vec2(16.0, 7.0))
        .show(ui, body);
}

fn control_width(ui: &egui::Ui) -> f32 {
    (ui.available_width() - 130.0).clamp(125.0, 240.0)
}

fn device(ui: &mut egui::Ui, id: &str, available: &[String], selected: &mut Option<String>) {
    let caption = match selected {
        Some(name) => abbreviated(name, 37),
        None => "None".into(),
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(caption)
        .width(control_width(ui))
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, None, "None");
            if let Some(name) = selected.clone().filter(|n| !available.contains(n)) {
                if !available.is_empty() {
                    ui.label(
                        RichText::new(format!("Not detected: {}", abbreviated(&name, 44)))
                            .color(theme::tone(AMBER))
                            .small(),
                    );
                }
            }
            for name in available {
                let response =
                    ui.selectable_value(selected, Some(name.clone()), abbreviated(name, 44));
                if name.chars().count() > 44 {
                    response.on_hover_text(name);
                }
            }
        });
}

fn abbreviated(text: &str, size: usize) -> String {
    let mut chars = text.chars();
    let mut label: String = chars.by_ref().take(size).collect();
    if chars.next().is_some() {
        label.push('…');
    }
    label
}

fn card(ui: &mut egui::Ui, title: &str, caption: &str, body: impl FnOnce(&mut egui::Ui)) {
    let width = ui.available_width();
    theme::card().show(ui, |ui| {
        ui.set_min_width((width - 34.0).max(0.0));
        ui.label(
            RichText::new(title)
                .color(theme::tone(TEXT))
                .size(18.0)
                .strong(),
        );
        helper(ui, caption);
        ui.add_space(2.0);
        body(ui);
    });
    ui.add_space(4.0);
}

fn helper(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).color(theme::tone(MUTED)).small());
}

fn format_resolution(width: Option<u32>, height: Option<u32>) -> String {
    match (width, height) {
        (Some(w), Some(h)) => format!("{w} × {h}"),
        _ => "Display resolution".into(),
    }
}

fn encoder_label(encoder: &str) -> &str {
    match encoder {
        "auto" => "Auto (recommended)",
        "h264_qsv" => "H.264 (Intel Quick Sync)",
        "hevc_qsv" => "HEVC / H.265 (Intel Quick Sync)",
        "libx264" => "H.264 (software)",
        "hevc_nvenc" => "HEVC / H.265 (NVENC)",
        "h264_nvenc" => "H.264 (NVENC)",
        _ => encoder,
    }
}

fn captured_hotkey(key: egui::Key, modifiers: egui::Modifiers) -> String {
    let mut parts = Vec::new();
    if modifiers.ctrl {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    parts.push(key.name());
    parts.join("+")
}

fn validate(settings: &SettingsData) -> Option<&'static str> {
    if !settings.system_audio_volume.is_finite()
        || !(0.0..=2.0).contains(&settings.system_audio_volume)
        || !settings.mic_volume.is_finite()
        || !(0.0..=2.0).contains(&settings.mic_volume)
    {
        return Some("Audio recording gain must be between 0 and 200 percent.");
    }
    if !matches!(
        settings.appearance_mode.as_str(),
        "liquid" | "frosted" | "dark" | "light"
    ) || !matches!(
        settings.accent_color.as_str(),
        "amber" | "blue" | "mint" | "violet"
    ) {
        return Some("Choose a supported appearance and accent color.");
    }
    if !(45..=90).contains(&settings.glass_tint) {
        return Some("Dark tint must be between 45 and 90 percent.");
    }
    if !(10..=120).contains(&settings.buffer_seconds) || settings.buffer_seconds % 2 != 0 {
        return Some("Buffer length must be an even number from 10 to 120 seconds.");
    }
    if let (Some(w), Some(h)) = (settings.width, settings.height) {
        if !(128..=7680).contains(&w) || !(128..=4320).contains(&h) || w % 2 != 0 || h % 2 != 0 {
            return Some(
                "Capture width and height must be even and within 128 × 128 to 7680 × 4320.",
            );
        }
    }
    if settings.hotkey.trim().parse::<HotKey>().is_err() {
        return Some("Use a supported shortcut such as Alt+F10, F8, or Ctrl+Shift+F9.");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{abbreviated, captured_hotkey, validate, AppEvent, SettingsData, SettingsView};
    use eframe::egui;

    #[test]
    fn system_settings_renders_manual_update_entry() {
        let mut view = SettingsView {
            tab: super::SettingsTab::System,
            ..Default::default()
        };
        let snapshot = super::Snapshot::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| view.show(ui, &snapshot, &tx));
        });
        fn contains_text(shape: &egui::Shape, text: &str) -> bool {
            match shape {
                egui::Shape::Text(t) => t.galley.job.text.contains(text),
                egui::Shape::Vec(parts) => parts.iter().any(|s| contains_text(s, text)),
                _ => false,
            }
        }
        assert!(output
            .shapes
            .iter()
            .any(|s| contains_text(&s.shape, "Check for updates")));
        assert!(rx.try_recv().is_err()); // rendering alone never checks or sends a recorder command
    }

    #[test]
    fn hotkey_capture_does_not_duplicate_windows_ctrl_modifier() {
        let modifiers = egui::Modifiers {
            ctrl: true,
            command: true,
            alt: true,
            ..Default::default()
        };
        assert_eq!(captured_hotkey(egui::Key::F10, modifiers), "Ctrl+Alt+F10");
    }

    #[test]
    fn invalid_buffer_and_resolution_rejected_before_save() {
        assert!(validate(&SettingsData::default()).is_none());
        let bad_buffer = SettingsData {
            buffer_seconds: 31,
            ..Default::default()
        };
        assert!(validate(&bad_buffer).is_some());
        let bad_resolution = SettingsData {
            width: Some(1281),
            height: Some(720),
            ..Default::default()
        };
        assert!(validate(&bad_resolution).is_some());
    }

    #[test]
    fn new_snapshot_is_deferred_during_commit() {
        let mut view = SettingsView::default();
        let initial = SettingsData::default();
        view.synchronize(&initial);
        let draft = SettingsData {
            hotkey: " Alt+F8 ".into(),
            ..initial.clone()
        };
        let canonical = SettingsData {
            hotkey: "Alt+F8".into(),
            ..initial
        };
        view.draft = Some(draft.clone());
        view.waiting = true;
        view.synchronize(&canonical);
        assert_eq!(view.draft, Some(draft));
        view.event(&AppEvent::SettingsSaved(true, "Saved".into()));
        view.synchronize(&canonical);
        assert_eq!(view.draft, Some(canonical));
        assert_eq!(view.baseline, view.draft);
    }

    #[test]
    fn new_snapshot_does_not_overwrite_uncommitted_edits() {
        let mut view = SettingsView::default();
        let initial = SettingsData::default();
        view.synchronize(&initial);
        let draft = SettingsData {
            buffer_seconds: 40,
            ..initial.clone()
        };
        let external = SettingsData {
            bitrate_kbps: 20_000,
            ..initial
        };
        view.draft = Some(draft.clone());
        view.synchronize(&external);
        assert_eq!(view.draft, Some(draft));
        assert!(view.external_change);
    }

    #[test]
    fn device_labels_shorten_on_character_boundary() {
        assert_eq!(abbreviated("Studio 录音", 8), "Studio 录…");
    }
}
