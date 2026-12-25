pub mod clip_viewer;
pub mod drive_picker;
pub mod library;
pub mod settings;
pub mod sidebar;
pub mod theme;
pub mod toasts;
pub mod uploads;

use crate::ui_ipc;
use crate::ui_model::{AppEvent, Snapshot, UiCommand};
use anyhow::{anyhow, Result};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Layout, Rect, RichText, Sense,
    Stroke, StrokeKind,
};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::Duration;

use clip_viewer::ClipViewer;
use drive_picker::DrivePicker;
use library::LibraryView;
use settings::SettingsView;
use sidebar::Route;
use theme::{
    Icon, AMBER, AMBER_HOVER, BG, CARD, HOVER, LIVE, MUTED, PRIMARY_INK, READY, SIDEBAR, TEXT,
};
use toasts::Toasts;
use uploads::UploadsView;

pub fn run(root: PathBuf, token: String) -> Result<()> {
    let (tx, rx) = ui_ipc::client(root, token);
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("RustyClip")
        .with_transparent(true)
        .with_inner_size([1160.0, 765.0])
        .with_min_inner_size([625.0, 445.0]);
    if let Ok(img) = image::load_from_memory(include_bytes!("../../assets/rimfall_clip.png")) {
        let img = img.into_rgba8();
        let (width, height) = img.dimensions();
        viewport = viewport.with_icon(egui::IconData {
            rgba: img.into_raw(),
            width,
            height,
        });
    }
    let opts = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "RustyClip",
        opts,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(Shell::new(tx, rx)))
        }),
    )
    .map_err(|e| anyhow!("could not open the RustyClip dashboard: {e}"))
}

struct Shell {
    tx: Sender<UiCommand>,
    rx: Receiver<AppEvent>,
    playback_tx: Sender<String>,
    playback_rx: Receiver<String>,
    online: bool,
    has_state: bool,
    native_glass: bool,
    last_glass_request: Option<(bool, bool)>,
    system_light: bool,
    system_reduce_motion: bool,
    last_glass_check: Option<std::time::Instant>,
    close_sent: bool,
    close_at: Option<std::time::Instant>,
    snapshot: Snapshot,
    route: Route,
    selected: Option<String>,
    library: LibraryView,
    game_art_cache: library::TextureCache,
    viewer: ClipViewer,
    uploads: UploadsView,
    picker: DrivePicker,
    settings: SettingsView,
    toasts: Toasts,
}

impl Shell {
    fn new(tx: Sender<UiCommand>, rx: Receiver<AppEvent>) -> Self {
        let (playback_tx, playback_rx) = std::sync::mpsc::channel();
        Self {
            tx,
            rx,
            playback_tx,
            playback_rx,
            online: true,
            has_state: false,
            native_glass: false,
            last_glass_request: None,
            system_light: false,
            system_reduce_motion: false,
            last_glass_check: None,
            close_sent: false,
            close_at: None,
            snapshot: Snapshot::default(),
            route: Route::Home,
            selected: None,
            library: LibraryView::default(),
            game_art_cache: library::TextureCache::default(),
            viewer: ClipViewer::default(),
            uploads: UploadsView::default(),
            picker: DrivePicker::default(),
            settings: SettingsView::default(),
            toasts: Toasts::default(),
        }
    }
    fn receive(&mut self, ctx: &egui::Context) {
        for message in self.playback_rx.try_iter() {
            self.toasts.push(message);
        }
        for _ in 0..96 {
            match self.rx.try_recv() {
                Ok(AppEvent::State(s)) => {
                    self.picker.sync_identity(&s);
                    self.settings.sync_drive_identity(&s);
                    self.has_state = s.state_error.is_none();
                    self.snapshot = s;
                }
                Ok(AppEvent::Toast(text)) => self.toasts.push(text),
                Ok(AppEvent::OpenNativePlayer(path)) => {
                    let notice = self.playback_tx.clone();
                    let repaint = ctx.clone();
                    if let Err(error) = crate::native_player::launch(path, move |result| {
                        if let Err(error) = result {
                            // Worker errors contain operation names and HRESULTs, not
                            // the recording path. Keep the specific failure actionable.
                            tracing::warn!("native playback failed: {error}");
                            let _ = notice.send(format!("{error} Use Play in Windows if needed."));
                            repaint.request_repaint();
                        }
                    }) {
                        let message = if error.to_string().contains("already open") {
                            "The RustyClip player is already open."
                        } else {
                            "Could not open the native player."
                        };
                        self.toasts.push(message.into());
                    }
                }
                Ok(AppEvent::Activate) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                Ok(e) => {
                    self.picker.event(&e);
                    self.settings.event(&e);
                    if let AppEvent::SettingsSaved(_, text) = e {
                        self.toasts.push(text);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.online {
                        self.toasts.push(
                            "Recorder connection closed. Reopen RustyClip from the tray.".into(),
                        );
                        // This IPC client has no reconnect path. Closing the dashboard
                        // lets the tray launch a new client instead of focusing a dead one.
                        if self.close_at.is_none() {
                            self.close_at =
                                Some(std::time::Instant::now() + Duration::from_secs(2));
                        }
                        ctx.request_repaint_after(Duration::from_secs(2));
                        clear_live_state(&mut self.snapshot);
                    }
                    self.online = false;
                    break;
                }
            }
        }
    }
    fn action(&mut self, cmd: UiCommand) {
        if self.tx.send(cmd).is_err() {
            self.toasts
                .push("The recorder is unavailable. Reopen the dashboard from the tray.".into());
        }
    }

    fn request_shutdown(&mut self, ctx: &egui::Context) {
        if !self.close_sent {
            self.action(UiCommand::Quit);
            self.close_sent = true;
            self.close_at = Some(std::time::Instant::now() + Duration::from_millis(350));
            ctx.request_repaint_after(Duration::from_millis(350));
        }
    }

    fn header(&mut self, ctx: &egui::Context, compact: bool) {
        egui::TopBottomPanel::top("rimfall-toolbar")
            .exact_height(75.)
            .frame(
                egui::Frame::new()
                    .fill(theme::surface(BG))
                    .inner_margin(egui::Margin::symmetric(21, 12)),
            )
            .show(ctx, |ui| {
                ui.set_min_height(49.);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let full = ui.max_rect();
                    // A distinct floating, silver capsule rather than a square toolbar.
                    // Paint before layout; all controls retain their original semantics.
                    let shell = full.expand2(vec2(9., 3.));
                    let pointer_over =
                        ui.input(|i| i.pointer.hover_pos().is_some_and(|p| shell.contains(p)));
                    let hover = if theme::appearance().reduced_motion {
                        0.
                    } else {
                        ui.ctx().animate_bool_with_time(
                            ui.make_persistent_id("glass-toolbar"),
                            pointer_over,
                            0.22,
                        )
                    };
                    theme::liquid_pill(ui.painter(), shell, theme::surface(SIDEBAR), hover, false);
                    let (mark, _) = ui.allocate_exact_size(vec2(34., 34.), Sense::hover());
                    ui.painter()
                        .circle_filled(mark.center(), 16.8, theme::primary_fill(0.5));
                    ui.painter().circle_stroke(
                        mark.center(),
                        15.8,
                        Stroke::new(0.9_f32, Color32::from_white_alpha(160)),
                    );
                    theme::icon(
                        ui.painter(),
                        Icon::Mark,
                        mark.shrink(5.),
                        theme::primary_ink(),
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("RustyClip")
                                .size(if compact { 18. } else { 21. })
                                .strong()
                                .color(theme::tone(TEXT)),
                        );
                        if !compact {
                            ui.label(
                                RichText::new("INSTANT REPLAY")
                                    .size(9.)
                                    .color(theme::tone(MUTED)),
                            );
                        }
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.menu_button("Actions", |ui| {
                            // Recorder controls are available on demand, not in the header.
                            state_chip(ui, &self.snapshot, self.online, self.has_state);
                            let pause_label = if self.snapshot.paused {
                                "Resume replay buffer"
                            } else {
                                "Pause replay buffer"
                            };
                            if ui
                                .add_enabled(
                                    self.online && self.has_state,
                                    theme::secondary(pause_label),
                                )
                                .clicked()
                            {
                                self.action(UiCommand::TogglePause);
                                ui.close();
                            }
                            ui.separator();
                            if ui.button("Open clips folder").clicked() {
                                self.action(UiCommand::OpenClips);
                                ui.close();
                            }
                            if ui.button("Open recorder logs").clicked() {
                                self.action(UiCommand::OpenLogs);
                                ui.close();
                            }
                            if ui.button("Legacy dashboard").clicked() {
                                self.action(UiCommand::ShowLegacy);
                                ui.close();
                            }
                            if ui.button("Quit RustyClip").clicked() {
                                self.request_shutdown(ctx);
                                ui.close();
                            }
                        });
                        let ready = self.has_state
                            && self.online
                            && !self.snapshot.paused
                            && self.snapshot.recording
                            && self.snapshot.buffered_seconds
                                >= self.snapshot.buffer_seconds.max(1);
                        if compact && clip_button(ui, ready, "").clicked() && ready {
                            self.action(UiCommand::Clip);
                        }
                    });
                });
            });
    }
}
impl eframe::App for Shell {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Never uncover the ordinary desktop without a successfully applied native backdrop.
        if self.native_glass {
            [0., 0., 0., 0.]
        } else {
            theme::tone(BG).to_normalized_gamma_f32()
        }
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.receive(ctx);
        let settings = &self.snapshot.settings;
        let refresh_system = self
            .last_glass_check
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
        if refresh_system {
            self.system_light = crate::native_backdrop::windows_light_theme();
            self.system_reduce_motion = crate::native_backdrop::system_reduced_motion();
        }
        let light = if settings.follow_windows_appearance {
            self.system_light
        } else {
            settings.appearance_mode == "light"
        };
        let frosted = settings.appearance_mode == "frosted";
        let wanted = !light
            && !settings.performance_mode
            && matches!(settings.appearance_mode.as_str(), "liquid" | "frosted");
        if self.last_glass_request != Some((wanted, light)) || refresh_system {
            self.native_glass = crate::native_backdrop::apply_theme(frame, wanted, light);
            self.last_glass_check = Some(std::time::Instant::now());
            self.last_glass_request = Some((wanted, light));
        }
        theme::configure(
            ctx,
            theme::Appearance {
                glass: self.native_glass,
                frosted,
                light,
                accent: theme::Accent::from_id(&settings.accent_color),
                tint: settings.glass_tint,
                reduced_motion: settings.reduce_motion
                    || !settings.animations_enabled
                    || settings.performance_mode
                    || self.system_reduce_motion,
            },
        );
        if ctx.input(|i| i.viewport().close_requested())
            && self.online
            && self.has_state
            && !self.snapshot.settings.close_to_tray
            && !self.close_sent
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.request_shutdown(ctx);
        }
        if self
            .close_at
            .is_some_and(|t| std::time::Instant::now() >= t)
        {
            self.close_at = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if ctx.input(|i| i.viewport().minimized == Some(true)) && !self.close_sent {
            // Keep the IPC wakeup available without scheduling thumbnail work or animations.
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        }
        let compact = ctx.content_rect().width() < 810.;
        self.header(ctx, compact);
        self.game_art_cache.drain(ctx);
        let art = self
            .game_art_cache
            .get(self.snapshot.game_artwork.as_deref(), ctx);
        let icon = self
            .game_art_cache
            .get(self.snapshot.game_icon.as_deref(), ctx);
        if sidebar::show(
            ctx,
            &mut self.route,
            &self.snapshot.drive_name,
            self.snapshot.drive_connected,
            compact,
            self.has_state
                && self.online
                && !self.snapshot.paused
                && self.snapshot.recording
                && self.snapshot.buffered_seconds >= self.snapshot.buffer_seconds.max(1),
            self.snapshot.hotkey.trim(),
            &self.tx,
            &self.snapshot,
            art.as_ref(),
            icon.as_ref(),
        ) {
            self.settings.open_audio();
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::surface(BG))
                    .inner_margin(egui::Margin::symmetric(if compact { 14 } else { 22 }, 18)),
            )
            .show(ctx, |ui| {
                if !self.online {
                    ui.colored_label(
                        theme::tone(LIVE),
                        "Recorder disconnected. This window will close; reopen RustyClip from the tray.",
                    );
                    ui.label("No clip or settings operations are available on this connection.");
                    return;
                }
                if let Some(error) = &self.snapshot.state_error {
                    ui.colored_label(theme::tone(LIVE), error);
                    return;
                }
                if self.snapshot.catalog_truncated {
                    ui.colored_label(theme::tone(MUTED), "Large library: only part of the catalog and upload list is displayed. All saved records are retained.");
                    ui.add_space(7.);
                }
                if !self.has_state && self.online {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("Connecting to the local recorder…")
                                .color(theme::tone(MUTED)),
                        );
                    });
                    return;
                }
                match self.route {
                    Route::Home => {
                        let (selected, browse) =
                            self.library.show_home(ui, &self.snapshot, &self.tx);
                        if browse || selected.is_some() {
                            self.selected = selected;
                            self.viewer = ClipViewer::default();
                            self.library.set_game_filter(String::new());
                            self.route = Route::Library;
                            ctx.request_repaint();
                        }
                    }
                    Route::Library => {
                        if let Some(id) = self.selected.clone() {
                            if let Some(clip) = self.snapshot.clips.iter().find(|r| r.id == id) {
                                if !self.viewer.show(
                                    ui,
                                    clip,
                                    self.snapshot.drive_destination_ready
                                        && self.snapshot.drive_connected
                                        && !self.snapshot.drive_auth_busy,
                                    &self.tx,
                                ) {
                                    self.selected = None;
                                }
                            } else {
                                self.selected = None;
                            }
                        }
                        if self.selected.is_none() {
                            if let Some(id) = self.library.show(ui, &self.snapshot, &self.tx) {
                                self.selected = Some(id);
                                self.viewer = ClipViewer::default();
                                ctx.request_repaint();
                            }
                        }
                    }
                    Route::Games => {
                        if let Some(game) = self.library.show_games(ui, &self.snapshot, &self.tx) {
                            self.library.set_game_filter(game);
                            self.selected = None;
                            self.route = Route::Library;
                            ctx.request_repaint();
                        }
                    }
                    Route::Uploads => self.uploads.show(ui, &self.snapshot, &self.tx),
                    Route::Settings => self.settings.show(ui, &self.snapshot, &self.tx),
                    Route::Drive => self.picker.show(ui, &self.snapshot, &self.tx),
                }
            });
        self.toasts.show(ctx);
        ctx.request_repaint_after(Duration::from_millis(if !self.online {
            750
        } else if self.snapshot.settings.performance_mode {
            400
        } else {
            180
        }));
    }
}

// Remove stale live indicators without editing persisted settings or recorded clips.
fn clear_live_state(snapshot: &mut Snapshot) {
    snapshot.recording = false;
    snapshot.paused = true;
    snapshot.buffered_seconds = 0;
    snapshot.status = "Recorder disconnected.".into();
    snapshot.system_audio_level = None;
    snapshot.mic_audio_level = None;
    snapshot.loopback_status = None;
    snapshot.game_id = "desktop".into();
    snapshot.game_title = "Desktop".into();
    snapshot.game_artwork = None;
    snapshot.game_icon = None;
    snapshot.detected_window = None;
    snapshot.drive_connected = false;
    snapshot.drive_destination_ready = false;
    snapshot.drive_name = "Recorder offline".into();
}

fn state_chip(ui: &mut egui::Ui, snap: &Snapshot, online: bool, has_state: bool) {
    let (label, color) = if !online {
        ("OFFLINE".to_owned(), theme::tone(LIVE))
    } else if !has_state {
        ("CONNECTING".to_owned(), theme::tone(MUTED))
    } else if snap.paused {
        ("PAUSED".to_owned(), theme::tone(MUTED))
    } else if snap.recording {
        if snap.buffered_seconds >= snap.buffer_seconds.max(1) {
            (
                format!("READY  {}s", snap.buffer_seconds),
                theme::tone(READY),
            )
        } else {
            (
                format!("LIVE  {}/{}s", snap.buffered_seconds, snap.buffer_seconds),
                theme::tone(LIVE),
            )
        }
    } else {
        ("NOT RECORDING".into(), theme::tone(MUTED))
    };
    let width = if label.len() > 12 { 125. } else { 116. };
    let (r, res) = ui.allocate_exact_size(vec2(width, 28.), Sense::hover());
    res.on_hover_text(&snap.status);
    let p = ui.painter();
    theme::liquid_pill(p, r, theme::surface(SIDEBAR), 0., false);
    p.circle_filled(pos2(r.left() + 13., r.center().y), 3., color);
    p.text(
        pos2(r.left() + 23., r.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(11.),
        theme::tone(TEXT),
    );
}

fn clip_button(ui: &mut egui::Ui, ready: bool, shortcut: &str) -> egui::Response {
    let size = vec2(
        (if shortcut.is_empty() {
            108.0_f32
        } else {
            185.0_f32
        })
        .min(ui.available_width().max(108.0)),
        39.,
    );
    let (r, res) = ui.allocate_exact_size(
        size,
        if ready {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    res.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ready, "Clip Now"));
    let p = ui.painter();
    let hover = theme::animated(ui, &res);
    let fill = if !ready {
        theme::surface(CARD)
    } else {
        theme::primary_fill(hover)
    };
    let ink = if ready {
        theme::primary_ink()
    } else {
        theme::tone(MUTED)
    };
    theme::liquid_pill(p, r, fill, hover, res.has_focus());
    if res.has_focus() {
        p.rect_stroke(
            r.shrink(4.),
            CornerRadius::same(18),
            Stroke::new(1.2_f32, ink),
            StrokeKind::Inside,
        );
    }
    theme::icon(
        p,
        Icon::Mark,
        Rect::from_center_size(pos2(r.left() + 17., r.center().y), vec2(16., 16.)),
        ink,
    );
    p.text(
        pos2(r.left() + 30., r.center().y),
        Align2::LEFT_CENTER,
        "Clip Now",
        FontId::proportional(14.),
        ink,
    );
    if !shortcut.is_empty() && r.width() >= 167. {
        let keybox = Rect::from_min_max(
            pos2(r.right() - 71., r.top() + 7.),
            pos2(r.right() - 7., r.bottom() - 7.),
        );
        p.rect_filled(
            keybox,
            CornerRadius::same(16),
            if ready {
                Color32::from_black_alpha(20)
            } else {
                theme::surface(HOVER)
            },
        );
        let key: String = shortcut.chars().take(11).collect();
        p.text(
            keybox.center(),
            Align2::CENTER_CENTER,
            key,
            FontId::proportional(10.5),
            ink,
        );
    }
    if ready {
        res.on_hover_text("Save the current rolling replay.")
    } else {
        res.on_hover_text("Resume the recorder and let the replay buffer fill first.")
    }
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    #[test]
    fn disconnect_clears_live_indicators_without_resetting_settings() {
        let mut snapshot = Snapshot {
            recording: true,
            paused: false,
            buffered_seconds: 30,
            system_audio_level: Some(0.7),
            mic_audio_level: Some(0.4),
            drive_connected: true,
            drive_destination_ready: true,
            ..Default::default()
        };
        let settings = snapshot.settings.clone();
        clear_live_state(&mut snapshot);
        assert!(!snapshot.recording && snapshot.paused);
        assert_eq!(snapshot.buffered_seconds, 0);
        assert!(snapshot.system_audio_level.is_none() && snapshot.mic_audio_level.is_none());
        assert!(!snapshot.drive_connected && !snapshot.drive_destination_ready);
        assert_eq!(snapshot.settings, settings);
    }
}
