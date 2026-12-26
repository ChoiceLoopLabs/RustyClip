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
use eframe::egui::{self, pos2, vec2, Align, Align2, FontId, Layout, RichText, Sense};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::Duration;
use std::{collections::HashSet, path::PathBuf};

use clip_viewer::ClipViewer;
use drive_picker::DrivePicker;
use library::{thumbnail_path, timeline_path, LibraryView, PreviewAccess, MAX_VISIBLE_THUMBNAILS};
use settings::SettingsView;
use sidebar::Route;
use theme::{Icon, BG, LIVE, MUTED, READY, SIDEBAR, TEXT};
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

#[derive(Clone, Debug, Eq, PartialEq)]
enum ThumbnailScope {
    Home,
    Library,
    Detail(String),
}

#[derive(Default)]
struct ThumbnailVisibility {
    scope: Option<ThumbnailScope>,
    ids: Vec<String>,
}
impl ThumbnailVisibility {
    fn sync(
        &mut self,
        tx: &Sender<UiCommand>,
        scope: Option<ThumbnailScope>,
        mut ids: Vec<String>,
    ) {
        // Switching routes/details always releases obsolete demand first. An
        // identical subsequent render does not send repeated network requests.
        if self.scope != scope && !self.ids.is_empty() {
            if tx.send(UiCommand::VisibleThumbnails(Vec::new())).is_err() {
                return;
            }
            self.ids.clear();
        }
        if scope.is_none() {
            ids.clear();
        }
        ids.truncate(MAX_VISIBLE_THUMBNAILS);
        if self.ids != ids {
            if tx.send(UiCommand::VisibleThumbnails(ids.clone())).is_err() {
                return;
            }
            self.ids = ids;
        }
        self.scope = scope;
    }
}

fn preview_identity_changed(old: &Snapshot, next: &Snapshot) -> bool {
    old.drive_auth_epoch != next.drive_auth_epoch
        || old.drive_account != next.drive_account
        || old.drive_connected != next.drive_connected
        || old.drive_profile_safe != next.drive_profile_safe
        || old.drive_preview_ready != next.drive_preview_ready
        || old.drive_auth_busy != next.drive_auth_busy
        || old.state_error != next.state_error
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
    thumbnail_visibility: ThumbnailVisibility,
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
            route: Route::Library,
            selected: None,
            library: LibraryView::default(),
            thumbnail_visibility: ThumbnailVisibility::default(),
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
                    self.reconcile_previews(&s);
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
                        self.clear_preview_demand();
                        self.library.clear_previews();
                        self.viewer.clear_previews();
                        clear_live_state(&mut self.snapshot);
                    }
                    self.online = false;
                    break;
                }
            }
        }
    }
    fn clear_preview_demand(&mut self) {
        self.thumbnail_visibility.sync(&self.tx, None, Vec::new());
    }

    fn reconcile_previews(&mut self, next: &Snapshot) {
        if preview_identity_changed(&self.snapshot, next) {
            // Drop ready textures, pending decoder work, and retry failure
            // state before any new account's snapshot can be rendered.
            self.clear_preview_demand();
            self.library.clear_previews();
            self.viewer.clear_previews();
            return;
        }
        let access = PreviewAccess::from_snapshot(next);
        let allowed: HashSet<_> = next
            .clips
            .iter()
            .flat_map(|clip| [thumbnail_path(clip, access), timeline_path(clip)])
            .flatten()
            .collect();
        // A replaced or no-longer-authorized cache path cannot be reused by an
        // old texture or an in-flight asynchronous decode.
        self.library.retain_preview_paths(&allowed);
        self.viewer.retain_preview_paths(&allowed);
    }

    fn thumbnail_scope(&self) -> Option<ThumbnailScope> {
        if !self.online || !self.has_state || self.close_sent || self.snapshot.state_error.is_some()
        {
            return None;
        }
        match self.route {
            Route::Home => Some(ThumbnailScope::Home),
            Route::Library => self
                .selected
                .as_ref()
                .map(|id| ThumbnailScope::Detail(id.clone()))
                .or(Some(ThumbnailScope::Library)),
            _ => None,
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
            self.clear_preview_demand();
            self.action(UiCommand::Quit);
            self.close_sent = true;
            self.close_at = Some(std::time::Instant::now() + Duration::from_millis(350));
            ctx.request_repaint_after(Duration::from_millis(350));
        }
    }

    fn header(
        &mut self,
        ctx: &egui::Context,
        compact: bool,
        art: Option<&egui::TextureHandle>,
        icon: Option<&egui::TextureHandle>,
    ) {
        egui::TopBottomPanel::top("rimfall-toolbar")
            .exact_height(45.)
            .frame(
                egui::Frame::new()
                    .fill(theme::surface(BG))
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.set_min_height(36.);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 7.;
                    let shell = ui.max_rect().expand2(vec2(4., 1.));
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
                    let (mark, _) = ui.allocate_exact_size(vec2(25., 25.), Sense::hover());
                    theme::icon(ui.painter(), Icon::Mark, mark.shrink(2.), theme::tone(TEXT));
                    if !compact {
                        ui.label(RichText::new("RustyClip").size(14.).strong());
                    }
                    let ready = self.has_state
                        && self.online
                        && !self.snapshot.paused
                        && self.snapshot.recording
                        && self.snapshot.buffered_seconds >= self.snapshot.buffer_seconds.max(1);
                    let game = if !self.has_state || !self.online {
                        "Recorder offline".into()
                    } else if self.snapshot.game_id.is_empty() || self.snapshot.game_id == "desktop"
                    {
                        if self.snapshot.recording && !self.snapshot.paused {
                            "Desktop".into()
                        } else {
                            "Waiting for game".into()
                        }
                    } else {
                        self.snapshot.game_title.clone()
                    };
                    let game_label = compact_label(
                        &game,
                        if ctx.content_rect().width() < 1024. {
                            15
                        } else {
                            23
                        },
                    );
                    ui.menu_button(game_label, |ui| {
                        ui.set_width(288.);
                        ui.set_max_width(288.);
                        ui.label(RichText::new("Recording").strong().size(15.));
                        state_chip(ui, &self.snapshot, self.online, self.has_state);
                        sidebar::now_playing(ui, &self.snapshot, art, icon, false, false, &self.tx);
                        let pause_label = if self.snapshot.paused {
                            "Resume replay buffer"
                        } else {
                            "Pause replay buffer"
                        };
                        if ui
                            .add_enabled(
                                self.online && self.has_state,
                                egui::Button::new(pause_label),
                            )
                            .clicked()
                        {
                            self.action(UiCommand::TogglePause);
                            ui.close();
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} / {}s buffered",
                                self.snapshot.buffered_seconds, self.snapshot.buffer_seconds
                            ))
                            .small(),
                        );
                        if ui.button("Recording settings").clicked() {
                            self.settings.open_recorder();
                            self.route = Route::Settings;
                            ui.close();
                        }
                        if sidebar::audio_capture(ui, &self.snapshot, false) {
                            self.settings.open_audio();
                            self.route = Route::Settings;
                            ui.close();
                        }
                    })
                    .response
                    .on_hover_text(game);
                    let key = &self.snapshot.hotkey;
                    let short_key = compact_label(key, if compact { 11 } else { 15 });
                    let duration = self.snapshot.buffer_seconds;
                    let label = if key.is_empty() {
                        format!("Clip {duration}s")
                    } else {
                        format!("{short_key}  |  Clip {duration}s")
                    };
                    let clip_hint = if key.is_empty() {
                        String::new()
                    } else {
                        format!(" (shortcut: {key})")
                    };
                    if ui
                        .add_enabled(ready, egui::Button::new(label).small())
                        .on_disabled_hover_text(format!(
                            "Wait for the replay buffer to fill{clip_hint}"
                        ))
                        .on_hover_text(format!("Save the current replay now{clip_hint}"))
                        .clicked()
                        && ready
                    {
                        self.action(UiCommand::Clip);
                    }
                    if !compact {
                        if ctx.content_rect().width() >= 960.
                            && (!self.online
                                || !self.has_state
                                || self.snapshot.paused
                                || !self.snapshot.recording)
                        {
                            state_chip(ui, &self.snapshot, self.online, self.has_state);
                        }
                        let settings = &self.snapshot.settings;
                        let quality = settings.output_height.map_or_else(
                            || format!("Native • {} FPS", settings.fps),
                            |h| format!("{h}p {} FPS", settings.fps),
                        );
                        if ui
                            .small_button(quality)
                            .on_hover_text("Recording quality")
                            .clicked()
                        {
                            self.settings.open_recorder();
                            self.route = Route::Settings;
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.menu_button("Actions", |ui| {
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
                        if ui
                            .small_button("Audio")
                            .on_hover_text("Audio and microphone settings")
                            .clicked()
                        {
                            self.settings.open_audio();
                            self.route = Route::Settings;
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
        let medal = settings.appearance_mode == "medal" && !light;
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
                medal,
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
            self.clear_preview_demand();
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        }
        let compact = ctx.content_rect().width() < 810.;
        self.game_art_cache.drain(ctx);
        let art = self
            .game_art_cache
            .get(self.snapshot.game_artwork.as_deref(), ctx);
        let icon = self
            .game_art_cache
            .get(self.snapshot.game_icon.as_deref(), ctx);
        self.header(ctx, compact, art.as_ref(), icon.as_ref());
        if sidebar::show(ctx, &mut self.route) {
            self.selected = None;
        }
        let access = PreviewAccess::from_snapshot(&self.snapshot);
        let mut rendered_scope = None;
        let mut visible_ids = Vec::new();
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::surface(BG))
                    .inner_margin(egui::Margin::symmetric(10, 8)),
            )
            .show(ctx, |ui| {
                if !self.online {
                    ui.colored_label(
                        theme::warning_text(),
                        "Recorder disconnected. This window will close; reopen RustyClip from the tray.",
                    );
                    ui.label("No clip or settings operations are available on this connection.");
                    return;
                }
                if let Some(error) = &self.snapshot.state_error {
                    ui.colored_label(theme::warning_text(), error);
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
                        rendered_scope = Some(ThumbnailScope::Home);
                        let (selected, browse) =
                            self.library.show_home(ui, &self.snapshot, &self.tx, &mut visible_ids);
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
                            let ordered = self.library.filtered_sorted(&self.snapshot);
                            if let Some(index) = ordered.iter().position(|c| c.id == id) {
                                ui.horizontal(|ui| {
                                    if ui.add_enabled(index>0, egui::Button::new("‹ Previous")).clicked() { self.selected=Some(ordered[index-1].id.clone()); self.viewer=ClipViewer::default(); }
                                    ui.label(RichText::new(format!("{} / {}",index+1,ordered.len())).small().color(theme::tone(MUTED)));
                                    if ui.add_enabled(index+1<ordered.len(), egui::Button::new("Next ›")).clicked() { self.selected=Some(ordered[index+1].id.clone()); self.viewer=ClipViewer::default(); }
                                });
                            }
                            if let Some(clip) = self.snapshot.clips.iter().find(|r| Some(&r.id)==self.selected.as_ref()) {
                                rendered_scope = Some(ThumbnailScope::Detail(clip.id.clone()));
                                if !self.viewer.show(
                                    ui,
                                    clip,
                                    self.snapshot.drive_destination_ready
                                        && self.snapshot.drive_connected
                                        && !self.snapshot.drive_auth_busy,
                                    access,
                                    &self.tx,
                                    &mut visible_ids,
                                ) {
                                    self.selected = None;
                                }
                            } else {
                                self.selected = None;
                            }
                        }
                        if self.selected.is_none() {
                            rendered_scope = Some(ThumbnailScope::Library);
                            visible_ids.clear();
                            if let Some(id) = self.library.show(ui, &self.snapshot, &self.tx, &mut visible_ids) {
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
        // Never send visibility for a view navigated away from during this frame.
        // On the next frame the new scope reports its own actual visible IDs.
        let current_scope = self.thumbnail_scope();
        if rendered_scope == current_scope {
            self.thumbnail_visibility
                .sync(&self.tx, rendered_scope, visible_ids);
        } else {
            self.clear_preview_demand();
        }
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

/// Show that a header label is abbreviated; its tooltip retains the full text.
fn compact_label(label: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if label.chars().count() <= max_chars {
        return label.to_owned();
    }
    label
        .chars()
        .take(max_chars - 1)
        .chain(['\u{2026}'])
        .collect()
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

#[cfg(test)]
mod connection_tests {
    use super::*;

    #[test]
    fn thumbnail_visibility_sends_only_changes_and_cancels_obsolete_scope() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut demand = ThumbnailVisibility::default();
        let ids = vec!["clip.mp4".to_owned()];
        let take_ids = || match rx.try_recv().unwrap() {
            UiCommand::VisibleThumbnails(ids) => ids,
            _ => panic!("unexpected UI command"),
        };
        demand.sync(&tx, Some(ThumbnailScope::Library), ids.clone());
        assert_eq!(take_ids(), ids);
        demand.sync(&tx, Some(ThumbnailScope::Library), ids.clone());
        assert!(rx.try_recv().is_err());
        demand.sync(
            &tx,
            Some(ThumbnailScope::Detail("clip.mp4".into())),
            ids.clone(),
        );
        assert!(take_ids().is_empty());
        assert_eq!(take_ids(), ids);
        demand.sync(&tx, None, Vec::new());
        assert!(take_ids().is_empty());
        demand.sync(&tx, None, Vec::new());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn preview_identity_tracks_grant_and_sign_out() {
        let old = Snapshot {
            drive_profile_safe: true,
            drive_connected: true,
            drive_account: "first".into(),
            drive_auth_epoch: 7,
            ..Default::default()
        };
        let mut next = old.clone();
        assert!(!preview_identity_changed(&old, &next));
        next.drive_auth_epoch += 1;
        assert!(preview_identity_changed(&old, &next));
        next = old.clone();
        next.drive_connected = false;
        assert!(preview_identity_changed(&old, &next));
        next = old.clone();
        next.drive_auth_busy = true;
        assert!(preview_identity_changed(&old, &next));
        next = old.clone();
        next.drive_account = "second".into();
        assert!(preview_identity_changed(&old, &next));
    }

    #[test]
    fn compact_header_labels_mark_abbreviation() {
        assert_eq!(compact_label("F11", 11), "F11");
        assert_eq!(
            compact_label("Ctrl+Shift+Alt+F12", 11),
            "Ctrl+Shift\u{2026}"
        );
        assert_eq!(compact_label("A\u{e9}B", 2), "A\u{2026}");
        assert_eq!(compact_label("Long", 0), "");
    }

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
