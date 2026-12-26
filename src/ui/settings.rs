//! Settings controls for the egui dashboard. Changes are staged locally and saved
//! through the existing tray backend; this view never touches files or devices directly.
use std::{
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

use eframe::egui::{self, RichText};
use global_hotkey::hotkey::HotKey;

use super::theme::{self, AMBER, MUTED, READY, TEXT};
use crate::ui_model::{AppEvent, SettingsData, Snapshot, UiCommand, VoiceStatus};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    Appearance,
    Recorder,
    Audio,
    Voice,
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
    suggestion_pending: Option<(u64, Instant)>,
    scan_since: Option<Instant>,
    voice_scan_sent: Option<Instant>,
    voice_test_sent: Option<Instant>,
    scanned: bool,
    capturing: bool,
    pending_hotkey: Option<String>,
    notice: Option<(bool, String)>,
    cloud: super::drive_picker::CloudControls,
    developer_folders: super::drive_picker::DrivePicker,
}

impl SettingsView {
    pub(super) fn sync_drive_identity(&mut self, snapshot: &Snapshot) {
        self.developer_folders.sync_identity(snapshot);
    }
    pub(super) fn open_recorder(&mut self) {
        self.tab = SettingsTab::Recorder;
    }
    pub(super) fn open_audio(&mut self) {
        self.tab = SettingsTab::Audio;
    }
    pub fn event(&mut self, event: &AppEvent) {
        self.cloud.event(event);
        self.developer_folders.event(event);
        match event {
            AppEvent::ClipsDirectorySelected(path) => {
                if !self.waiting {
                    if let Some(draft) = &mut self.draft {
                        draft.clips_dir = Some(path.clone());
                    }
                }
            }
            AppEvent::DetectedWindowSelected { id, selection } => {
                if self
                    .suggestion_pending
                    .is_some_and(|(pending, _)| pending == *id)
                {
                    self.suggestion_pending = None;
                    if !self.waiting {
                        if let (Some(draft), Some((title, exe))) = (&mut self.draft, selection) {
                            stage_detected_window(draft, title, exe);
                            self.notice = Some((
                                true,
                                "Game window selected. Save settings to apply.".into(),
                            ));
                        } else {
                            self.notice = Some((false, "The detected game window is gone, hidden or ambiguous. Return to the game and retry.".into()));
                        }
                    }
                }
            }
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
            AppEvent::HotkeySaved {
                requested,
                success,
                message,
            } => {
                if self.pending_hotkey.as_ref() != Some(requested) {
                    return;
                }
                self.pending_hotkey = None;
                self.waiting = false;
                self.waiting_since = None;
                if *success {
                    if let Some(baseline) = &mut self.baseline {
                        baseline.hotkey.clone_from(requested);
                    }
                }
                if let (Some(draft), Some(baseline)) = (&mut self.draft, &self.baseline) {
                    draft.hotkey.clone_from(&baseline.hotkey);
                }
                self.notice = Some((*success, message.clone()));
            }
            AppEvent::SettingsSaved(ok, message) => {
                if !self.waiting || self.pending_hotkey.is_some() {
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
        if self.waiting {
            return;
        }
        // A conflict can resolve when an external edit is reverted, or when the
        // user's draft is edited to match the currently active settings.
        if self.external_change {
            if self.draft.as_ref() == Some(settings) {
                self.baseline = Some(settings.clone());
                self.last_snapshot = Some(settings.clone());
                self.external_change = false;
                return;
            }
            if self.baseline.as_ref() == Some(settings) {
                self.last_snapshot = Some(settings.clone());
                self.external_change = false;
                return;
            }
        }
        if self.last_snapshot.as_ref() == Some(settings) {
            return;
        }
        // Merge a dedicated shortcut receipt without losing unrelated unsaved fields.
        if let (Some(previous), Some(baseline)) = (&self.last_snapshot, &self.baseline) {
            let mut merged = previous.clone();
            merged.hotkey.clone_from(&baseline.hotkey);
            if &merged == settings {
                self.last_snapshot = Some(settings.clone());
                return;
            }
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
            self.pending_hotkey = None;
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
        if self
            .suggestion_pending
            .is_some_and(|(_, since)| since.elapsed() >= Duration::from_secs(15))
        {
            self.suggestion_pending = None;
            self.notice = Some((false, "Game window selection timed out. Try again.".into()));
        }
        self.synchronize(&snapshot.settings);
        if self.draft.is_none() {
            return;
        }
        ui.label(RichText::new("Settings").size(23.).strong());

        let dirty = self.draft != self.baseline;
        let validation = self.draft.as_ref().and_then(validate);
        ui.horizontal_wrapped(|ui| {
            let save = egui::Button::new(RichText::new("Save settings").strong().color(
                if dirty
                    && !self.waiting
                    && self.suggestion_pending.is_none()
                    && !self.external_change
                    && validation.is_none()
                {
                    theme::primary_ink()
                } else {
                    theme::tone(MUTED)
                },
            ))
            .fill(
                if dirty
                    && !self.waiting
                    && self.suggestion_pending.is_none()
                    && !self.external_change
                    && validation.is_none()
                {
                    theme::primary_fill(0.4)
                } else {
                    theme::surface(theme::CARD)
                },
            )
            .corner_radius(theme::button_radius());
            if ui
                .add_enabled(
                    dirty
                        && !self.waiting
                        && self.suggestion_pending.is_none()
                        && !self.external_change
                        && validation.is_none(),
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
                    self.suggestion_pending = None;
                    if self.external_change {
                        self.baseline.clone_from(&self.last_snapshot);
                    }
                    self.draft.clone_from(&self.baseline);
                    self.external_change = false;
                    self.capturing = false;
                    self.notice = None;
                }
                if dirty {
                    helper(ui, "Unsaved changes");
                }
            }
        });
        if self.external_change {
            ui.label(RichText::new("Settings changed outside this window. Load the current settings before applying edits.").color(theme::tone(AMBER)).small());
        } else if let Some(error) = validation {
            ui.label(RichText::new(error).color(theme::warning_text()).small());
        }
        if let Some((ok, message)) = &self.notice {
            ui.label(
                RichText::new(message)
                    .color(if *ok {
                        theme::tone(READY)
                    } else {
                        theme::warning_text()
                    })
                    .small(),
            );
        }
        ui.add_space(10.0);
        let Some(mut cfg) = self.draft.take() else {
            return;
        };
        let compact = ui.available_width() < 505.;
        let tabs = |ui: &mut egui::Ui, tab: &mut SettingsTab| {
            for (section, rows) in [
                (
                    "Recording",
                    &[
                        (SettingsTab::Recorder, "Recorder & quality"),
                        (SettingsTab::Hotkeys, "Capture hotkeys"),
                        (SettingsTab::Audio, "Audio"),
                        (SettingsTab::Voice, "Voice clipping"),
                    ][..],
                ),
                (
                    "Cloud & storage",
                    &[(SettingsTab::Drive, "Google Drive")][..],
                ),
                (
                    "App settings",
                    &[
                        (SettingsTab::Appearance, "Appearance"),
                        (SettingsTab::System, "System"),
                        (SettingsTab::Advanced, "Advanced"),
                    ][..],
                ),
            ] {
                ui.label(
                    RichText::new(section)
                        .small()
                        .strong()
                        .color(theme::tone(MUTED)),
                );
                for (id, label) in rows {
                    ui.selectable_value(tab, *id, *label);
                }
                ui.add_space(6.);
            }
        };
        if compact {
            ui.menu_button(
                match self.tab {
                    SettingsTab::Appearance => "Appearance",
                    SettingsTab::Recorder => "Recorder & quality",
                    SettingsTab::Audio => "Audio",
                    SettingsTab::Voice => "Voice clipping",
                    SettingsTab::Hotkeys => "Capture hotkeys",
                    SettingsTab::Drive => "Google Drive",
                    SettingsTab::System => "System",
                    SettingsTab::Advanced => "Advanced",
                },
                |ui| tabs(ui, &mut self.tab),
            );
        }
        ui.horizontal_top(|ui| {
            if !compact {
                egui::Frame::new()
                    .fill(theme::settings_rail())
                    .corner_radius(8)
                    .inner_margin(8)
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(151., 1.),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(151.);
                                ui.set_max_width(151.);
                                tabs(ui, &mut self.tab);
                            },
                        );
                    });
            }
            let content_width = ui.available_width().max(1.);
            ui.vertical(|ui| {
                ui.set_width(content_width);
                ui.set_max_width(content_width);
                // Section list remains visible while content scrolls.
                egui::ScrollArea::vertical()
                    .id_salt("settings_cards")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_enabled_ui(!self.waiting, |ui| match self.tab {
                            SettingsTab::Appearance => self.appearance(ui, &mut cfg),
                            SettingsTab::Recorder => self.recorder(ui, &mut cfg, snapshot, tx),
                            SettingsTab::Audio => self.audio(ui, &mut cfg, snapshot, tx),
                            SettingsTab::Voice => self.voice(ui, &mut cfg, snapshot, tx),
                            SettingsTab::Hotkeys => self.hotkey(ui, &mut cfg, snapshot, tx),
                            SettingsTab::Drive => self.drive(ui, &mut cfg, snapshot, tx),
                            SettingsTab::System => self.system(ui, &mut cfg, tx),
                            SettingsTab::Advanced => self.advanced(ui, snapshot, tx),
                        });
                    });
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
                let status = if appearance.medal {
                    "Medal Dark active"
                } else if appearance.glass {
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
                        ("medal", "Medal Dark"),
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
                    ui.label("Glass tint");
                    ui.add(egui::Slider::new(&mut cfg.glass_tint, 10..=90).suffix("%"));
                });
                helper(ui, "Frosted Glass uses a denser silver tint than Liquid Glass. The luminous rims and elastic capsules are drawn locally; Windows controls native blur.");
            });
                ui.separator();
                ui.label(egui::RichText::new("Accent color").strong());
                ui.add_enabled_ui(cfg.appearance_mode != "medal", |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (id, name) in [
                            ("amber", "Amber"),
                            ("blue", "Ice Blue"),
                            ("clear", "Clear / silver"),
                            ("mint", "Mint"),
                            ("violet", "Violet"),
                        ] {
                            ui.selectable_value(&mut cfg.accent_color, id.into(), name);
                        }
                    });
                });
                if cfg.appearance_mode == "medal" {
                    helper(ui, "Medal Dark uses the documented neutral charcoal palette and lime only for appropriate actions/status. Choose Liquid Glass to restore translucent surfaces.");
                }
            },
        );
        card(
            ui,
            "Motion & efficiency",
            "Choose subtle elastic motion and efficiency without affecting recording.",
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
        card(ui, "Recorder", "", |ui| {
            let capture = if snapshot.paused {
                ("Paused", theme::tone(MUTED))
            } else if snapshot.recording {
                ("Recording", theme::warning_text())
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
            ui.label(RichText::new("Clip destination").strong());
            ui.horizontal_wrapped(|ui| {
                ui.label(cfg.clips_dir.as_deref().unwrap_or("Default folder"));
                if ui.button("Choose folder").clicked() {
                    self.send(tx, UiCommand::PickClipsDirectory);
                }
                if cfg.clips_dir.is_some() && ui.button("Reset to default").clicked() {
                    cfg.clips_dir = None;
                }
            });
            ui.label(RichText::new("New clips are saved here after applying settings. Existing recordings are never moved or deleted.").small().color(theme::tone(MUTED)));
            ui.separator();
            settings_grid(ui, "recorder_values", |ui| {
                ui.label("Buffer length");
                ui.add(
                    egui::DragValue::new(&mut cfg.buffer_seconds)
                        .range(15..=300)
                        .speed(2.0)
                        .suffix(" seconds"),
                );
                ui.end_row();

                ui.label("Output resolution");
                egui::ComboBox::from_id_salt("settings_resolution")
                    .selected_text(format_resolution(cfg.output_width, cfg.output_height))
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
                            let selected = cfg.output_width == width && cfg.output_height == height;
                            if ui
                                .selectable_label(selected, format_resolution(width, height))
                                .clicked()
                            {
                                cfg.output_width = width;
                                cfg.output_height = height;
                            }
                        }
                    });
                ui.end_row();
                if let (Some(w), Some(h)) = (&mut cfg.output_width, &mut cfg.output_height) {
                    ui.label("Width × height");
                    ui.horizontal_wrapped(|ui| {
                        ui.add(egui::DragValue::new(w).range(128..=7680).speed(2.0));
                        ui.label("×");
                        ui.add(egui::DragValue::new(h).range(128..=4320).speed(2.0));
                    });
                    ui.end_row();
                }

                ui.label("Frame rate");
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut cfg.fps, 30, "30 FPS");
                    ui.selectable_value(&mut cfg.fps, 60, "60 FPS");
                    if !matches!(cfg.fps, 30 | 60) {
                        ui.label(format!("{} FPS (custom)", cfg.fps));
                    }
                });
                ui.end_row();
                ui.label("Buffer disk cap");
                ui.add(
                    egui::DragValue::new(&mut cfg.buffer_disk_cap_mib)
                        .range(256..=32768)
                        .speed(256.)
                        .suffix(" MiB"),
                );
                ui.end_row();
                ui.label("Detected game");
                ui.horizontal_wrapped(|ui| {
                    if let Some(hint) = &snapshot.detected_window {
                        ui.label(&hint.game_title);
                        if ui
                            .add_enabled(
                                !self.waiting
                                    && !self.external_change
                                    && self.suggestion_pending.is_none(),
                                egui::Button::new("Use detected game window"),
                            )
                            .clicked()
                        {
                            if tx
                                .send(UiCommand::UseDetectedGameWindow { id: hint.id })
                                .is_ok()
                            {
                                self.suggestion_pending = Some((hint.id, Instant::now()));
                            } else {
                                self.notice =
                                    Some((false, "Recorder connection unavailable.".into()));
                            }
                        }
                    } else {
                        helper(
                            ui,
                            "Open a recognized game, then return here while its window is visible.",
                        );
                    }
                });
                ui.end_row();
                ui.label("");
                helper(ui, "Select a detected window, then save settings. This does not automatically switch games; GDI window capture requires the game to stay visible and not minimized.");
                ui.end_row();
                ui.label("Capture source");
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .selectable_label(cfg.capture_window_title.is_none(), "Monitor")
                        .clicked()
                    {
                        self.suggestion_pending = None;
                        cfg.capture_window_title = None;
                        cfg.capture_window_exe = None;
                    }
                    if ui
                        .selectable_label(cfg.capture_window_title.is_some(), "Window (manual)")
                        .clicked()
                        && cfg.capture_window_title.is_none()
                    {
                        self.suggestion_pending = None;
                        cfg.capture_window_title = Some(String::new());
                        cfg.capture_window_exe = Some(String::new());
                        cfg.capture_backend = "gdigrab".into();
                        cfg.output_index = 0;
                        cfg.width = None;
                        cfg.height = None;
                    }
                });
                ui.end_row();
                if let Some(title) = &mut cfg.capture_window_title {
                    ui.label("Exact window title");
                    if ui
                        .add(
                            egui::TextEdit::singleline(title)
                                .hint_text("Game window title")
                                .char_limit(256),
                        )
                        .changed()
                    {
                        self.suggestion_pending = None;
                    }
                    ui.end_row();
                    ui.label("Executable name");
                    if ui
                        .add(
                            egui::TextEdit::singleline(
                                cfg.capture_window_exe.get_or_insert_with(String::new),
                            )
                            .hint_text("game.exe")
                            .char_limit(128),
                        )
                        .changed()
                    {
                        self.suggestion_pending = None;
                    }
                    ui.end_row();
                } else {
                    ui.label("Monitor index");
                    ui.add(egui::DragValue::new(&mut cfg.output_index).range(0..=31));
                    ui.end_row();
                    ui.label("Capture backend");
                    egui::ComboBox::from_id_salt("capture_backend")
                        .selected_text(&cfg.capture_backend)
                        .show_ui(ui, |ui| {
                            for (id, label) in [
                                ("auto", "Automatic"),
                                ("ddagrab", "DXGI desktop duplication"),
                                ("gdigrab", "GDI compatibility"),
                            ] {
                                ui.selectable_value(&mut cfg.capture_backend, id.to_owned(), label);
                            }
                        });
                    ui.end_row();
                }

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
                            "h264_amf",
                            "hevc_amf",
                            "libx264",
                        ] {
                            ui.selectable_value(&mut cfg.encoder, id.to_owned(), encoder_label(id));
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
                ui.label("Quality presets");
                ui.horizontal_wrapped(|ui| {
                    for (value, label) in [
                        (8000, "Efficient"),
                        (14000, "Balanced"),
                        (25000, "High quality"),
                    ] {
                        if ui
                            .selectable_label(cfg.bitrate_kbps == value, label)
                            .clicked()
                        {
                            cfg.bitrate_kbps = value;
                        }
                    }
                });
                ui.end_row();
            });
            helper(ui, "Choose a 15-300 second buffer. H.264 is easiest to share. Changes may restart the buffer. If recording repeatedly stalls, try 720p / 30 FPS.");
        });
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
        card(ui, "Microphone", "", |ui| {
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
        });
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

    fn voice(
        &mut self,
        ui: &mut egui::Ui,
        cfg: &mut SettingsData,
        snapshot: &Snapshot,
        tx: &Sender<UiCommand>,
    ) {
        card(
            ui,
            "Voice clipping",
            "Say a built-in or custom alternate phrase to save the replay buffer hands-free.",
            |ui| {
                ui.checkbox(&mut cfg.voice_enabled, "Enable voice clipping");
                helper(ui, "Off by default. Saving this opt-in allows RustyClip to listen to the chosen microphone on this PC while the tray recorder is running. The voice listener does not save or upload speech recordings.");
                helper(ui, "This is separate from replay microphone audio. To stop listening, disable voice clipping and save settings. The existing clip hotkey still works.");
                helper(ui, "Offline English recognition requires the verified VoicePack installed next to RustyClip. Test your phrase first. Background voices can still trigger a clip.");

                ui.separator();
                settings_grid(ui, "voice_command_settings", |ui| {
                    ui.label("Activation phrase");
                    ui.add(
                        egui::TextEdit::singleline(&mut cfg.voice_phrase)
                            .desired_width(control_width(ui))
                            .char_limit(120)
                            .hint_text("Hey Rusty, clip that"),
                    );
                    ui.end_row();

                    ui.label("Microphone");
                    voice_device(ui, &snapshot.voice.devices, &mut cfg.voice_microphone);
                    ui.end_row();

                    ui.label("Sensitivity");
                    ui.add(egui::Slider::new(&mut cfg.voice_sensitivity, 1..=100).suffix("%"));
                    ui.end_row();
                });
                helper(ui, "Higher sensitivity allows more permissive recognition. Lower it if clips trigger accidentally.");
                if cfg
                    .voice_microphone
                    .as_ref()
                    .is_some_and(|id| !snapshot.voice.devices.iter().any(|(key, _)| key == id))
                {
                    ui.label(RichText::new("The saved microphone is not in the current device list. Refresh or choose Windows default.").small().color(theme::tone(AMBER)));
                }

                ui.horizontal_wrapped(|ui| {
                    // Enumeration is an explicit action; visiting this page never
                    // starts the recognizer or implicitly opts the user in.
                    let pending = self
                        .voice_scan_sent
                        .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
                    if ui
                        .add_enabled(!pending, theme::secondary("Refresh microphones"))
                        .clicked()
                        && self.send(tx, UiCommand::ScanVoiceDevices)
                    {
                        self.voice_scan_sent = Some(Instant::now());
                    }
                    if pending {
                        helper(ui, "Device refresh requested.");
                    } else if snapshot.voice.devices.is_empty() {
                        helper(
                            ui,
                            "No microphones listed yet; Windows default is still available.",
                        );
                    }
                });
                ui.separator();
                ui.checkbox(
                    &mut cfg.clip_saved_sound,
                    "Play a confirmation sound when a clip is saved",
                );
                helper(ui, "Uses the same successful-save chime as the clip hotkey (not an upload or voice test).");
            },
        );

        card(
            ui,
            "Voice status",
            "Live status reflects the active settings, not unsaved changes.",
            |ui| {
                let state = if snapshot.settings.voice_enabled {
                    &snapshot.voice.state
                } else {
                    &VoiceStatus::Disabled
                };
                let (label, color) = voice_status_label(state);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(label).strong().color(color));
                    if matches!(state, VoiceStatus::Starting | VoiceStatus::Testing) {
                        ui.spinner();
                    }
                });
                if snapshot.settings.voice_enabled && !snapshot.voice.detail.is_empty() {
                    ui.label(
                        RichText::new(&snapshot.voice.detail)
                            .small()
                            .color(theme::tone(MUTED)),
                    );
                } else if !snapshot.settings.voice_enabled {
                    helper(ui, "Voice clipping is disabled in the active settings.");
                }
                if let Some(level) = snapshot
                    .voice
                    .level
                    .filter(|_| snapshot.settings.voice_enabled)
                {
                    ui.label(RichText::new("Live microphone level").small().strong());
                    ui.add(
                        egui::ProgressBar::new(f32::from(level.min(100)) / 100.0)
                            .desired_width(ui.available_width().min(300.0))
                            .show_percentage(),
                    );
                } else {
                    helper(
                        ui,
                        "Microphone level is unavailable until the voice listener supplies it.",
                    );
                }

                let voice_changed = voice_options_differ(cfg, &snapshot.settings);
                if voice_changed {
                    helper(
                        ui,
                        if snapshot.settings.voice_enabled && !cfg.voice_enabled {
                            "Listening remains active until you save the disable change."
                        } else {
                            "Save settings to apply your voice clipping changes."
                        },
                    );
                }

                let reason =
                    voice_test_block_reason(cfg, snapshot, self.waiting, self.external_change);
                let request_pending = self
                    .voice_test_sent
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
                if ui
                    .add_enabled(
                        reason.is_none() && !request_pending,
                        theme::secondary("Test Voice Command"),
                    )
                    .on_disabled_hover_text(reason.unwrap_or("The test request is pending."))
                    .clicked()
                    && self.send(tx, UiCommand::TestVoiceClip)
                {
                    self.voice_test_sent = Some(Instant::now());
                }
                if let Some(reason) = reason {
                    helper(ui, reason);
                } else if request_pending {
                    helper(ui, "Starting voice test.");
                }
                helper(ui, "During a test, say the exact activation phrase. A successful test does not save a clip.");
            },
        );
    }

    fn apply_recorded_hotkey(
        &mut self,
        cfg: &mut SettingsData,
        tx: &Sender<UiCommand>,
        value: String,
    ) {
        let value = value.trim().to_owned();
        if value.len() > 80 || value.parse::<HotKey>().is_err() {
            self.notice = Some((
                false,
                "That key isn't supported. Try a letter, number, or function key.".into(),
            ));
            return;
        }
        self.capturing = false;
        if self.send(tx, UiCommand::SaveHotkey(value.clone())) {
            cfg.hotkey = value.clone();
            self.pending_hotkey = Some(value);
            self.waiting = true;
            self.waiting_since = Some(Instant::now());
            self.notice = None;
        }
    }

    fn hotkey(
        &mut self,
        ui: &mut egui::Ui,
        cfg: &mut SettingsData,
        snapshot: &Snapshot,
        tx: &Sender<UiCommand>,
    ) {
        card(
            ui,
            "Clip hotkey",
            "Save a replay from a game or the Windows desktop.",
            |ui| {
                ui.label(format!("Active shortcut: {}", snapshot.hotkey));
                if self.capturing && ui.input(|input| !input.focused) {
                    self.capturing = false;
                }
                if self.capturing {
                    let key = ui.input(|input| {
                        input.events.iter().find_map(|event| match event {
                            egui::Event::Key {
                                key,
                                physical_key,
                                pressed: true,
                                repeat: false,
                                modifiers,
                                ..
                            } => Some((
                                match key {
                                    egui::Key::Plus
                                    | egui::Key::Colon
                                    | egui::Key::Pipe
                                    | egui::Key::Questionmark
                                    | egui::Key::Exclamationmark
                                    | egui::Key::OpenCurlyBracket
                                    | egui::Key::CloseCurlyBracket => physical_key.unwrap_or(*key),
                                    _ => *key,
                                },
                                *modifiers,
                            )),
                            _ => None,
                        })
                    });
                    if let Some((key, modifiers)) = key {
                        if key == egui::Key::Escape {
                            self.capturing = false;
                        } else {
                            let value = captured_hotkey(key, modifiers);
                            self.apply_recorded_hotkey(cfg, tx, value);
                        }
                    }
                }

                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled(
                        !self.capturing && !self.waiting,
                        egui::TextEdit::singleline(&mut cfg.hotkey)
                            .desired_width(164.0)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("Alt+F10"),
                    );
                    if ui
                        .add_enabled(
                            !self.waiting,
                            theme::secondary(if self.capturing {
                                "Cancel capture"
                            } else {
                                "Record shortcut"
                            }),
                        )
                        .clicked()
                    {
                        self.capturing = !self.capturing;
                    }
                    if ui
                        .add_enabled(
                            !self.waiting && !self.capturing,
                            theme::secondary("Apply hotkey"),
                        )
                        .clicked()
                    {
                        let value = cfg.hotkey.clone();
                        self.apply_recorded_hotkey(cfg, tx, value);
                    }
                    if ui
                        .add_enabled(!self.waiting, theme::secondary("Use Alt+F10"))
                        .clicked()
                    {
                        self.apply_recorded_hotkey(cfg, tx, "Alt+F10".into());
                    }
                });
                if self.capturing {
                    ui.label(
                        RichText::new(
                            "Press the shortcut now to apply it immediately. Esc cancels.",
                        )
                        .color(theme::tone(AMBER))
                        .small(),
                    );
                } else {
                    helper(ui, "Recording a shortcut applies it immediately. Type a shortcut and select Apply hotkey if Windows intercepts it. The active binding is shown above.");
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
            "Clip storage",
            "Choose whether to keep new clips on your PC after uploading.",
            |ui| {
                let ready = snapshot.drive_connected
                    && snapshot.drive_destination_ready
                    && !snapshot.drive_auth_busy;
                ui.add_enabled(
                    !cfg.cloud_only && (cfg.auto_upload || ready),
                    egui::Checkbox::new(&mut cfg.auto_upload, "Automatically upload new clips"),
                );
                ui.add_enabled(
                    cfg.cloud_only || ready,
                    egui::Checkbox::new(&mut cfg.cloud_only, "Google Drive only (new clips)"),
                );
                if cfg.cloud_only {
                    cfg.auto_upload = true;
                    helper(ui, "New clips are staged temporarily. Local video is removed only after Google Drive verifies the uploaded file. Unverified or failed uploads stay on this PC so you never lose a clip.");
                    helper(ui, "Your existing clips are not affected. Sign-out or account changes disable Drive-only storage for new clips; select an authorized destination and enable it again.");
                } else {
                    helper(
                        ui,
                        "Standard mode keeps the original clip on this PC, even after uploading.",
                    );
                }
                if !ready {
                    helper(ui, "Connect an account and choose a destination before enabling Drive-only storage or automatic uploads.");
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
        card(ui, "System", "", |ui| {
            ui.checkbox(
                &mut cfg.start_buffer_on_launch,
                "Start replay buffer when RustyClip opens",
            );
            helper(
                ui,
                "Applies next launch; check the selected capture and audio sources.",
            );
            ui.checkbox(
                &mut cfg.start_with_windows,
                "Launch tray recorder at Windows sign-in",
            );
            ui.checkbox(
                &mut cfg.clip_saved_sound,
                "Play a sound when a clip is saved",
            );
            helper(ui, "A short chime confirms a saved clip (not an upload). System audio capture may include it in a later replay.");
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
        });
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

fn voice_options_differ(draft: &SettingsData, active: &SettingsData) -> bool {
    draft.voice_enabled != active.voice_enabled
        || draft.voice_microphone != active.voice_microphone
        || draft.voice_phrase != active.voice_phrase
        || draft.voice_sensitivity != active.voice_sensitivity
        || draft.clip_saved_sound != active.clip_saved_sound
}

fn voice_test_block_reason(
    draft: &SettingsData,
    snapshot: &Snapshot,
    waiting: bool,
    external_change: bool,
) -> Option<&'static str> {
    if !draft.voice_enabled || !snapshot.settings.voice_enabled {
        return Some("Enable voice clipping and save settings before testing.");
    }
    if waiting || external_change || draft != &snapshot.settings {
        return Some("Apply your settings changes before testing.");
    }
    match snapshot.voice.state {
        VoiceStatus::Listening
        | VoiceStatus::Detected
        | VoiceStatus::TestPassed
        | VoiceStatus::TestTimedOut => None,
        VoiceStatus::Testing => Some("A voice test is already running."),
        VoiceStatus::Unavailable => {
            Some("Voice recognition is unavailable. Check the microphone and the status above.")
        }
        VoiceStatus::Disabled | VoiceStatus::Starting => {
            Some("Wait for the voice listener to become ready.")
        }
    }
}

fn voice_status_label(state: &VoiceStatus) -> (&'static str, egui::Color32) {
    match state {
        VoiceStatus::Disabled => ("Disabled", theme::tone(MUTED)),
        VoiceStatus::Starting => ("Starting", theme::tone(AMBER)),
        VoiceStatus::Listening => ("Listening", theme::tone(READY)),
        VoiceStatus::Detected => ("Command detected", theme::tone(READY)),
        VoiceStatus::Unavailable => ("Unavailable", theme::warning_text()),
        VoiceStatus::Testing => ("Testing", theme::tone(AMBER)),
        VoiceStatus::TestPassed => ("Test passed", theme::tone(READY)),
        VoiceStatus::TestTimedOut => ("Test timed out", theme::warning_text()),
    }
}

fn voice_device(ui: &mut egui::Ui, devices: &[(String, String)], selected: &mut Option<String>) {
    let caption = match selected.as_deref() {
        None => "Follow Windows default".to_owned(),
        Some(id) => devices
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, label)| abbreviated(label, 37))
            .unwrap_or_else(|| "Saved microphone unavailable".into()),
    };
    egui::ComboBox::from_id_salt("voice_microphone")
        .selected_text(caption)
        .width(control_width(ui))
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, None, "Follow Windows default");
            for (id, name) in devices {
                let response =
                    ui.selectable_value(selected, Some(id.clone()), abbreviated(name, 44));
                if name.chars().count() > 44 {
                    response.on_hover_text(name);
                }
            }
        });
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
    theme::flat_card().show(ui, |ui| {
        ui.set_min_width((width - 22.0).max(0.0));
        ui.label(
            RichText::new(title)
                .color(theme::tone(TEXT))
                .size(18.0)
                .strong(),
        );
        if !caption.is_empty() {
            helper(ui, caption);
        }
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
        _ => "Native source resolution".into(),
    }
}

fn encoder_label(encoder: &str) -> &str {
    match encoder {
        "auto" => "Auto (recommended)",
        "h264_qsv" => "H.264 (Intel Quick Sync)",
        "h264_amf" => "H.264 (AMD AMF)",
        "hevc_amf" => "HEVC / H.265 (AMD AMF)",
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
    parts.push(match key {
        egui::Key::Equals => "Equal",
        egui::Key::OpenBracket => "BracketLeft",
        egui::Key::CloseBracket => "BracketRight",
        egui::Key::Backtick => "Backquote",
        _ => key.name(),
    });
    parts.join("+")
}

// Stage only source fields, preserving every unrelated pending UI edit.
fn stage_detected_window(draft: &mut SettingsData, title: &str, exe: &str) {
    draft.capture_window_title = Some(title.into());
    draft.capture_window_exe = Some(exe.into());
    draft.capture_backend = "gdigrab".into();
    draft.output_index = 0;
    draft.width = None;
    draft.height = None;
}

fn validate(settings: &SettingsData) -> Option<&'static str> {
    let phrase = settings.voice_phrase.trim();
    if !(3..=120).contains(&phrase.chars().count())
        || settings.voice_phrase.chars().any(|c| c.is_control())
    {
        return Some("Voice clipping phrase must contain 3 to 120 non-control characters.");
    }
    if !(1..=100).contains(&settings.voice_sensitivity) {
        return Some("Voice clipping sensitivity must be between 1 and 100 percent.");
    }
    if settings.cloud_only && !settings.auto_upload {
        return Some("Google Drive-only storage requires automatic uploads.");
    }
    if !settings.system_audio_volume.is_finite()
        || !(0.0..=2.0).contains(&settings.system_audio_volume)
        || !settings.mic_volume.is_finite()
        || !(0.0..=2.0).contains(&settings.mic_volume)
    {
        return Some("Audio recording gain must be between 0 and 200 percent.");
    }
    if !matches!(
        settings.appearance_mode.as_str(),
        "medal" | "liquid" | "frosted" | "dark" | "light"
    ) || !matches!(
        settings.accent_color.as_str(),
        "clear" | "amber" | "blue" | "mint" | "violet"
    ) {
        return Some("Choose a supported appearance and accent color.");
    }
    if !(10..=90).contains(&settings.glass_tint) {
        return Some("Dark tint must be between 10 and 90 percent.");
    }
    if !(15..=300).contains(&settings.buffer_seconds) {
        return Some("Buffer length must be between 15 and 300 seconds.");
    }
    if !(256..=32768).contains(&settings.buffer_disk_cap_mib) {
        return Some("Buffer disk cap must be between 256 and 32768 MiB.");
    }
    if settings.output_index > 31 {
        return Some("Monitor index must be between 0 and 31.");
    }
    match (&settings.capture_window_title, &settings.capture_window_exe) {
        (None, None) => {
            if settings.capture_backend == "gdigrab" && settings.output_index != 0 {
                return Some("GDI monitor capture only supports the primary monitor.");
            }
        }
        (Some(title), Some(exe)) => {
            if title.trim().is_empty()
                || title.encode_utf16().count() > 256
                || title.chars().any(|c| c.is_control())
            {
                return Some("Enter the exact visible game window title.");
            }
            if exe.len() > 128
                || !exe.to_ascii_lowercase().ends_with(".exe")
                || exe.len() <= 4
                || exe.contains(['/', '\\', ':'])
                || exe.chars().any(|c| c.is_control())
            {
                return Some("Enter the executable basename (such as game.exe), not a path.");
            }
        }
        _ => return Some("Window capture needs both the exact title and executable name."),
    }
    match (settings.output_width, settings.output_height) {
        (None, None) => {}
        (Some(w), Some(h))
            if (128..=7680).contains(&w)
                && (128..=4320).contains(&h)
                && w % 2 == 0
                && h % 2 == 0 => {}
        _ => return Some("Output width and height must be even, within 128 x 128 to 7680 x 4320."),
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
mod detected_window_tests {
    use super::*;
    #[test]
    fn detected_window_stages_only_capture_source_fields() {
        let mut settings = SettingsData {
            fps: 30,
            output_index: 2,
            width: Some(1280),
            height: Some(720),
            output_width: Some(1920),
            output_height: Some(1080),
            hotkey: "Ctrl+F10".into(),
            mic_volume: 0.7,
            ..SettingsData::default()
        };
        let mut expected = settings.clone();
        expected.capture_window_title = Some("Synthetic game".into());
        expected.capture_window_exe = Some("game.exe".into());
        expected.capture_backend = "gdigrab".into();
        expected.output_index = 0;
        expected.width = None;
        expected.height = None;
        stage_detected_window(&mut settings, "Synthetic game", "game.exe");
        assert_eq!(settings, expected);
    }
}

#[cfg(test)]
mod tests {
    use super::{abbreviated, captured_hotkey, validate, AppEvent, SettingsData, SettingsView};
    use eframe::egui;

    #[test]
    fn voice_opt_in_and_edits_remain_staged_until_applied() {
        let active = SettingsData::default();
        assert!(!active.voice_enabled);
        let mut view = SettingsView::default();
        view.synchronize(&active);
        let draft = view.draft.as_mut().unwrap();
        draft.voice_enabled = true;
        draft.voice_phrase = "Hey Rusty clip that".into();
        draft.voice_sensitivity = 42;
        draft.voice_microphone = Some("fixture-mic".into());
        draft.clip_saved_sound = false;
        assert!(super::voice_options_differ(draft, &active));
        assert_eq!(view.baseline.as_ref().unwrap(), &active);
        view.synchronize(&active);
        assert!(view.draft.as_ref().unwrap().voice_enabled);
        assert_eq!(view.draft.as_ref().unwrap().voice_sensitivity, 42);
        assert!(!view.baseline.as_ref().unwrap().voice_enabled);
        view.draft.clone_from(&view.baseline);
        assert_eq!(view.draft.as_ref().unwrap(), &active);
    }

    #[test]
    fn voice_test_requires_explicit_active_opt_in_and_applied_settings() {
        let mut snapshot = super::Snapshot::default();
        let mut draft = snapshot.settings.clone();
        assert!(super::voice_test_block_reason(&draft, &snapshot, false, false).is_some());
        draft.voice_enabled = true;
        assert!(super::voice_test_block_reason(&draft, &snapshot, false, false).is_some());
        snapshot.settings = draft.clone();
        snapshot.voice.state = super::VoiceStatus::Listening;
        assert!(super::voice_test_block_reason(&draft, &snapshot, false, false).is_none());
        assert!(super::voice_test_block_reason(&draft, &snapshot, true, false).is_some());
        assert!(super::voice_test_block_reason(&draft, &snapshot, false, true).is_some());
        draft.voice_phrase.push('!');
        assert!(super::voice_test_block_reason(&draft, &snapshot, false, false).is_some());
        draft = snapshot.settings.clone();
        draft.voice_enabled = false;
        assert!(super::voice_test_block_reason(&draft, &snapshot, false, false).is_some());
        draft = snapshot.settings.clone();
        for state in [
            super::VoiceStatus::Starting,
            super::VoiceStatus::Unavailable,
            super::VoiceStatus::Testing,
        ] {
            snapshot.voice.state = state;
            assert!(super::voice_test_block_reason(&draft, &snapshot, false, false).is_some());
        }
        snapshot.voice.state = super::VoiceStatus::TestPassed;
        assert!(super::voice_test_block_reason(&draft, &snapshot, false, false).is_none());
    }

    #[test]
    fn voice_settings_page_is_read_only_until_interaction() {
        let mut view = SettingsView {
            tab: super::SettingsTab::Voice,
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
                egui::Shape::Vec(parts) => parts.iter().any(|shape| contains_text(shape, text)),
                _ => false,
            }
        }
        assert!(output
            .shapes
            .iter()
            .any(|shape| contains_text(&shape.shape, "Enable voice clipping")));
        assert!(
            rx.try_recv().is_err(),
            "opening voice settings must not start a listener, scan or test"
        );
        assert!(!view.draft.as_ref().unwrap().voice_enabled);
    }

    #[test]
    fn invalid_voice_phrase_and_sensitivity_rejected_before_save() {
        let mut draft = SettingsData::default();
        draft.voice_phrase = "a".into();
        assert!(validate(&draft).is_some());
        draft.voice_phrase = "voice\nclip".into();
        assert!(validate(&draft).is_some());
        draft.voice_phrase = "x".repeat(121);
        assert!(validate(&draft).is_some());
        draft.voice_phrase = "Hey Rusty clip that".into();
        draft.voice_sensitivity = 0;
        assert!(validate(&draft).is_some());
        draft.voice_sensitivity = 101;
        assert!(validate(&draft).is_some());
        draft.voice_sensitivity = 100;
        assert!(validate(&draft).is_none());
    }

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
        assert!(output
            .shapes
            .iter()
            .any(|s| contains_text(&s.shape, "Start replay buffer when RustyClip opens")));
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
    fn recording_a_shortcut_dispatches_immediately_and_receipt_preserves_other_edits() {
        let mut view = SettingsView {
            tab: super::SettingsTab::Hotkeys,
            capturing: true,
            ..Default::default()
        };
        let snapshot = super::Snapshot::default();
        view.synchronize(&snapshot.settings);
        view.draft.as_mut().unwrap().buffer_seconds = 40;
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            focused: true,
            events: vec![egui::Event::Key {
                key: egui::Key::F8,
                physical_key: Some(egui::Key::F8),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::CTRL,
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| view.show(ui, &snapshot, &tx));
        });
        assert!(
            matches!(rx.try_recv().unwrap(), super::UiCommand::SaveHotkey(hotkey) if hotkey == "Ctrl+F8")
        );
        assert!(view.waiting);
        assert_eq!(view.draft.as_ref().unwrap().hotkey, "Ctrl+F8");
        view.event(&AppEvent::HotkeySaved {
            requested: "Ctrl+F8".into(),
            success: true,
            message: "Saved".into(),
        });
        // A pre-save snapshot may arrive immediately after the receipt.
        view.synchronize(&snapshot.settings);
        let mut current = snapshot.settings.clone();
        current.hotkey = "Ctrl+F8".into();
        view.synchronize(&current);
        assert_eq!(view.baseline.as_ref().unwrap().hotkey, "Ctrl+F8");
        assert_eq!(view.draft.as_ref().unwrap().buffer_seconds, 40);
        assert!(!view.external_change);
    }

    #[test]
    fn rejected_hotkey_restores_committed_display_without_discarding_other_edits() {
        let mut view = SettingsView::default();
        view.synchronize(&SettingsData::default());
        let mut draft = view.draft.take().unwrap();
        draft.buffer_seconds = 50;
        let (tx, _rx) = std::sync::mpsc::channel();
        view.apply_recorded_hotkey(&mut draft, &tx, "F8".into());
        view.draft = Some(draft);
        view.event(&AppEvent::HotkeySaved {
            requested: "F8".into(),
            success: false,
            message: "Conflict".into(),
        });
        assert_eq!(view.draft.as_ref().unwrap().hotkey, "Alt+F10");
        assert_eq!(view.draft.as_ref().unwrap().buffer_seconds, 50);
        assert!(!view.waiting);
    }

    #[test]
    fn invalid_buffer_and_resolution_rejected_before_save() {
        assert!(validate(&SettingsData::default()).is_none());
        let bad_buffer = SettingsData {
            buffer_seconds: 301,
            ..Default::default()
        };
        assert!(validate(&bad_buffer).is_some());
        let bad_resolution = SettingsData {
            output_width: Some(1281),
            output_height: Some(720),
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
    fn reverting_external_settings_unblocks_original_draft() {
        let mut view = SettingsView::default();
        let initial = SettingsData::default();
        view.synchronize(&initial);
        let draft = SettingsData {
            buffer_seconds: 40,
            ..initial.clone()
        };
        view.draft = Some(draft.clone());
        let external = SettingsData {
            bitrate_kbps: 20_000,
            ..initial.clone()
        };
        view.synchronize(&external);
        assert!(view.external_change);
        view.synchronize(&initial);
        assert!(!view.external_change);
        assert_eq!(view.draft, Some(draft));
        assert_eq!(view.baseline, Some(initial));
    }

    #[test]
    fn matching_external_settings_clears_conflict_without_new_snapshot() {
        let mut view = SettingsView::default();
        let initial = SettingsData::default();
        view.synchronize(&initial);
        let external = SettingsData {
            bitrate_kbps: 20_000,
            ..initial.clone()
        };
        view.draft = Some(SettingsData {
            buffer_seconds: 40,
            ..initial
        });
        view.synchronize(&external);
        assert!(view.external_change);
        view.draft = Some(external.clone());
        view.synchronize(&external);
        assert!(!view.external_change);
        assert_eq!(view.baseline, Some(external));
    }

    #[test]
    fn device_labels_shorten_on_character_boundary() {
        assert_eq!(abbreviated("Studio 录音", 8), "Studio 录…");
    }
}
