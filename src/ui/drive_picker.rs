//! Drive destination picker. Network calls are requested asynchronously from the tray backend.
use super::uploads::display_text;
use crate::ui_model::{AppEvent, FolderPage, FolderRow, Snapshot, UiCommand};
use eframe::egui::{self, Align, Frame, Layout, Margin, RichText, ScrollArea, TextEdit, Ui};
use std::collections::HashSet;
use std::{
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct CloudControls {
    confirm_disconnect: bool,
    waiting_since: Option<Instant>,
    upload_since: Option<Instant>,
    error: Option<String>,
    google_signin_texture: Option<egui::TextureHandle>,
}
impl CloudControls {
    fn send(&mut self, commands: &Sender<UiCommand>, cmd: UiCommand) -> bool {
        if commands.send(cmd).is_ok() {
            self.waiting_since = Some(Instant::now());
            self.error = None;
            true
        } else {
            self.error =
                Some("The tray connection is unavailable. Reopen RustyClip and try again.".into());
            false
        }
    }

    fn busy(&mut self, snapshot: &Snapshot) -> bool {
        if snapshot.drive_auth_busy
            || self
                .waiting_since
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            return true;
        }
        self.waiting_since = None;
        false
    }

    pub(super) fn event(&mut self, event: &AppEvent) {
        if matches!(event, AppEvent::SettingsSaved(_, _)) {
            self.upload_since = None;
        }
    }

    fn google_signin_button(&mut self, ui: &mut Ui, enabled: bool) -> egui::Response {
        const LABEL: &str = "Sign in with Google";
        let size = egui::vec2(180., 40.);
        if self.google_signin_texture.is_none() {
            // Official pre-approved Google asset, not a reconstruction of Google's logo.
            let bytes = include_bytes!("../../assets/google_signin_light_pill_4x.png");
            if let Ok(image) = image::load_from_memory_with_format(bytes, image::ImageFormat::Png) {
                let pixels = image.to_rgba8();
                let colors = egui::ColorImage::from_rgba_unmultiplied(
                    [pixels.width() as usize, pixels.height() as usize],
                    pixels.as_raw(),
                );
                self.google_signin_texture = Some(ui.ctx().load_texture(
                    "google_signin_light_pill_4x",
                    colors,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
        let response = if let Some(texture) = &self.google_signin_texture {
            // Keep the 720:160 source PNG's exact aspect ratio and original colors. Use the
            // standard egui button for Enter/Space activation instead of a click-only image.
            let button = egui::Button::new(egui::Image::new((texture.id(), size)))
                .frame(false)
                .min_size(size);
            ui.add_enabled(enabled, button)
        } else {
            // Defensive fallback: the embedded asset is fixed and is decoded in a unit test.
            ui.add_enabled(enabled, egui::Button::new(LABEL).min_size(size))
        };
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, LABEL));
        if response.has_focus() {
            ui.painter().rect_stroke(
                response.rect.expand(3.),
                23,
                egui::Stroke::new(2.0f32, ui.visuals().selection.stroke.color),
                egui::StrokeKind::Outside,
            );
        }
        response
    }

    pub(super) fn account(
        &mut self,
        ui: &mut Ui,
        snapshot: &Snapshot,
        commands: &Sender<UiCommand>,
    ) {
        use super::theme;
        let busy = self.busy(snapshot);
        if !snapshot.drive_connected {
            self.confirm_disconnect = false;
        }

        ui.horizontal_wrapped(|ui| {
            let state = if snapshot.drive_connected {
                "Connected"
            } else if busy {
                "Connecting"
            } else {
                "Not connected"
            };
            ui.label(RichText::new(state).strong().color(theme::tone(
                if snapshot.drive_connected {
                    theme::READY
                } else {
                    theme::MUTED
                },
            )));
            if snapshot.drive_connected {
                ui.label(RichText::new("Google Drive").weak());
            }
        });
        if snapshot.drive_connected {
            let account = display_text(&snapshot.drive_account, 220);
            if account.trim().is_empty() {
                ui.label(RichText::new("Google account connected").strong());
            } else {
                ui.add(egui::Label::new(RichText::new(&account).strong().size(17.)).truncate())
                    .on_hover_text(account);
            }
            if !snapshot.production_client_ready {
                ui.label(
                    RichText::new("Developer-configured connection")
                        .small()
                        .weak(),
                );
            }
        }
        if snapshot.drive_auth_busy {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label("Google Drive connection in progress");
                if snapshot.drive_auth_can_cancel && ui.button("Cancel").clicked() {
                    let _ = commands.send(UiCommand::CancelDriveSignIn);
                }
            });
        } else if snapshot.drive_connected {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !busy && snapshot.production_client_ready,
                        theme::secondary("Switch account"),
                    )
                    .clicked()
                {
                    self.send(commands, UiCommand::SwitchGoogleAccount);
                }
                if ui
                    .add_enabled(!busy, theme::secondary("Retry connection"))
                    .clicked()
                {
                    self.send(commands, UiCommand::ConnectDrive);
                }
                if ui
                    .add_enabled(!busy, theme::secondary("Disconnect"))
                    .clicked()
                {
                    self.confirm_disconnect = true;
                }
            });
        } else if !snapshot.drive_profile_safe {
            ui.label(RichText::new("Google Drive is disabled for this profile.").strong());
            ui.label("Launch RustyClip normally from your private Windows user account. Your local saved clips are unaffected.");
        } else if snapshot.production_client_ready {
            if self.google_signin_button(ui, !busy).clicked() {
                self.send(commands, UiCommand::ConnectDrive);
            }
            ui.label(RichText::new("Google opens in your browser. Choose your account and approve Drive access there.").small().weak());
        } else {
            ui.label(
                RichText::new("Cloud sign-in is unavailable in this developer build.")
                    .strong()
                    .color(theme::tone(theme::MUTED)),
            );
            ui.label("Local replay recording and your saved clips are unaffected.");
            ui.label(
                RichText::new("Developer-only setup is in Settings > Advanced.")
                    .small()
                    .weak(),
            );
        }
        if self.confirm_disconnect {
            ui.separator();
            ui.label(RichText::new("Disconnect Google Drive?").strong());
            ui.label("Future uploads stop until a new connection is ready. This does not delete local clips or Drive files.");
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !busy,
                        egui::Button::new(
                            RichText::new("Disconnect account").color(theme::tone(theme::LIVE)),
                        ),
                    )
                    .clicked()
                {
                    if self.send(commands, UiCommand::DisconnectGoogle) {
                        self.confirm_disconnect = false;
                    }
                }
                if ui.button("Keep account").clicked() {
                    self.confirm_disconnect = false;
                }
            });
        }
        if !snapshot.drive_auth_message.is_empty() {
            ui.label(RichText::new(display_text(&snapshot.drive_auth_message, 450)).small());
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }

    pub(super) fn destination(
        &mut self,
        ui: &mut Ui,
        snapshot: &Snapshot,
        commands: &Sender<UiCommand>,
    ) {
        let busy = self.busy(snapshot);
        let folder = if snapshot.drive_destination_ready && !snapshot.drive_name.trim().is_empty() {
            display_text(&snapshot.drive_name, 180)
        } else {
            "No folder selected".into()
        };
        ui.label(RichText::new(folder).size(17.).strong());
        if let Some(preferred) = &snapshot.preferred_drive_folder {
            if !snapshot.drive_destination_ready || snapshot.drive_name != preferred.name {
                ui.label(
                    RichText::new(format!("Preferred: {}", display_text(&preferred.name, 120)))
                        .small()
                        .weak(),
                );
                if ui
                    .add_enabled(
                        snapshot.drive_connected && !busy,
                        super::theme::secondary("Verify preferred folder"),
                    )
                    .clicked()
                {
                    self.send(commands, UiCommand::SetFolder(preferred.id.clone()));
                }
                ui.label(RichText::new("Preference only: Google must authorize this folder before any upload. If access is denied, use Choose existing folder and select it in Google Picker.").small().weak());
            }
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    snapshot.drive_connected && !busy,
                    super::theme::secondary("Create RustyClip folder"),
                )
                .clicked()
            {
                self.send(commands, UiCommand::CreateRustyClipFolder);
            }
            if ui
                .add_enabled(
                    snapshot.drive_connected && snapshot.production_picker_ready && !busy,
                    super::theme::secondary("Choose existing folder"),
                )
                .clicked()
            {
                self.send(commands, UiCommand::PickGoogleFolder);
            }
        });
        if !snapshot.drive_connected {
            ui.label(
                RichText::new("Connect your Google account to choose an upload destination.")
                    .small()
                    .weak(),
            );
        } else if !snapshot.production_picker_ready {
            ui.label(RichText::new("Google Picker is unavailable in this build. You can create a RustyClip folder instead.").small().weak());
        } else {
            ui.label(RichText::new("Choose a folder through Google's secure browser picker. Only folders you authorize are accessible.").small().weak());
        }
    }

    fn automatic_upload(&mut self, ui: &mut Ui, snapshot: &Snapshot, commands: &Sender<UiCommand>) {
        if self
            .upload_since
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(30))
        {
            self.upload_since = None;
        }
        let mut enabled = snapshot.settings.auto_upload;
        let ready = snapshot.drive_connected && snapshot.drive_destination_ready;
        let can_change = !snapshot.settings.cloud_only
            && self.upload_since.is_none()
            && (ready || enabled)
            && !snapshot.drive_auth_busy;
        if ui
            .add_enabled(
                can_change,
                egui::Checkbox::new(&mut enabled, "Automatically upload new clips"),
            )
            .changed()
        {
            let mut next = snapshot.settings.clone();
            next.auto_upload = enabled;
            if self.send(commands, UiCommand::SaveSettings(next)) {
                self.upload_since = Some(Instant::now());
            }
        }
        let status = if self.upload_since.is_some() {
            "Saving upload preference..."
        } else if snapshot.settings.cloud_only && ready {
            "Drive-only: verified new uploads free their temporary local video."
        } else if snapshot.settings.cloud_only {
            "Drive-only: temporary clips are retained until their uploads can be verified."
        } else if snapshot.settings.auto_upload && ready {
            "New clips will upload to the selected folder."
        } else if snapshot.settings.auto_upload {
            "Uploads are waiting for an authorized destination."
        } else {
            "Automatic upload is off. Clips remain local."
        };
        ui.label(RichText::new(status).small().weak());
        let pending = snapshot
            .uploads
            .iter()
            .filter(|row| {
                matches!(
                    row.status,
                    crate::ui_model::ClipStatus::Queued | crate::ui_model::ClipStatus::Uploading
                )
            })
            .count();
        let failed = snapshot
            .uploads
            .iter()
            .filter(|row| row.status == crate::ui_model::ClipStatus::Failed)
            .count();
        ui.label(RichText::new(format!("{pending} pending · {failed} need attention")).small());
    }
}

#[derive(Clone)]
struct Breadcrumb {
    id: String,
    name: String,
}

struct Pending {
    parent: String,
    query: String,
    append: bool,
    since: Instant,
}

pub struct DrivePicker {
    cloud: CloudControls,
    trail: Vec<Breadcrumb>,
    query_input: String,
    query_applied: String,
    link_input: String,
    new_folder: String,
    show_creation: bool,
    rows: Vec<FolderRow>,
    next_token: Option<String>,
    pending: Option<Pending>,
    requested: bool,
    connected: bool,
    auth_epoch: u64,
    account: String,
    error: Option<String>,
}

impl Default for DrivePicker {
    fn default() -> Self {
        Self {
            cloud: CloudControls::default(),
            trail: vec![Breadcrumb {
                id: "root".to_owned(),
                name: "My Drive".to_owned(),
            }],
            query_input: String::new(),
            query_applied: String::new(),
            link_input: String::new(),
            new_folder: String::new(),
            show_creation: false,
            rows: Vec::new(),
            next_token: None,
            pending: None,
            requested: false,
            connected: false,
            auth_epoch: 0,
            account: String::new(),
            error: None,
        }
    }
}

impl DrivePicker {
    fn parent(&self) -> &str {
        self.trail
            .last()
            .map(|crumb| crumb.id.as_str())
            .unwrap_or("root")
    }

    fn send(&mut self, commands: &Sender<UiCommand>, action: UiCommand) -> bool {
        if commands.send(action).is_err() {
            self.error =
                Some("The tray utility is not responding. Open it again and retry.".into());
            false
        } else {
            true
        }
    }

    fn load(&mut self, commands: &Sender<UiCommand>, page_token: Option<String>) {
        let pending = Pending {
            parent: self.parent().to_owned(),
            query: self.query_applied.clone(),
            append: page_token.is_some(),
            since: Instant::now(),
        };
        let sent = self.send(
            commands,
            UiCommand::ListFolders {
                parent: pending.parent.clone(),
                query: pending.query.clone(),
                page_token,
            },
        );
        self.requested = true;
        if sent {
            self.error = None;
            self.pending = Some(pending);
        }
    }

    /// Ignore responses for a previous breadcrumb or search. A refresh emitted by the
    /// backend after folder creation is also accepted when it matches the visible folder.
    pub fn event(&mut self, event: &AppEvent) {
        self.cloud.event(event);
        if let AppEvent::Folders(page) = event {
            self.apply_page(page);
        }
    }

    fn apply_page(&mut self, page: &FolderPage) {
        if !self.connected
            || page.auth_epoch != self.auth_epoch
            || page.parent != self.parent()
            || page.query != self.query_applied
        {
            return;
        }
        if let Some(pending) = &self.pending {
            if page.parent != pending.parent
                || page.query != pending.query
                || page.append != pending.append
            {
                return;
            }
        } else if page.append {
            return;
        }
        self.pending = None;
        self.error = page.error.clone();
        if self.error.is_some() {
            return;
        }
        if !page.append {
            self.rows.clear();
        }
        let mut ids = self
            .rows
            .iter()
            .map(|r| r.id.clone())
            .collect::<HashSet<_>>();
        for row in &page.folders {
            if ids.insert(row.id.clone()) {
                self.rows.push(FolderRow {
                    id: row.id.clone(),
                    name: row.name.clone(),
                });
            }
        }
        self.next_token = page.next_page_token.clone();
    }

    fn clear_listing(&mut self) {
        self.query_input.clear();
        self.query_applied.clear();
        self.rows.clear();
        self.next_token = None;
        self.pending = None;
        self.show_creation = false;
        self.new_folder.clear();
    }

    fn enter(&mut self, commands: &Sender<UiCommand>, crumb: Breadcrumb) {
        self.trail.push(crumb);
        self.clear_listing();
        self.load(commands, None);
    }

    fn back_to(&mut self, commands: &Sender<UiCommand>, index: usize) {
        if index + 1 < self.trail.len() {
            self.trail.truncate(index + 1);
            self.clear_listing();
            self.load(commands, None);
        }
    }

    fn use_folder(&mut self, commands: &Sender<UiCommand>, input: &str) {
        match crate::drive_folders::parse_folder_id(input) {
            Ok(id) => {
                if self.send(commands, UiCommand::SetFolder(id)) {
                    self.error = None;
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    pub fn show(&mut self, ui: &mut Ui, snapshot: &Snapshot, commands: &Sender<UiCommand>) {
        ScrollArea::vertical()
            .id_salt("drive-picker-page")
            .auto_shrink([false, false])
            .show(ui, |ui| self.page(ui, snapshot, commands));
    }

    fn page(&mut self, ui: &mut Ui, snapshot: &Snapshot, commands: &Sender<UiCommand>) {
        super::theme::section_title(
            ui,
            "Google Drive",
            "Connect once, choose a destination, and keep your clips organized.",
        );
        super::theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.heading("Your Google account");
            self.cloud.account(ui, snapshot, commands);
        });
        ui.add_space(10.);
        super::theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.heading("Upload destination");
            self.cloud.destination(ui, snapshot, commands);
        });
        ui.add_space(10.);
        super::theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.heading("Automatic uploads");
            self.cloud.automatic_upload(ui, snapshot, commands);
            ui.label(
                RichText::new("Local clips stay on your PC even when a cloud upload fails.")
                    .small()
                    .weak(),
            );
        });
    }

    pub(super) fn sync_identity(&mut self, snapshot: &Snapshot) {
        let connected = snapshot.drive_connected && !snapshot.drive_auth_busy;
        if self.connected != connected
            || self.auth_epoch != snapshot.drive_auth_epoch
            || self.account != snapshot.drive_account
        {
            self.connected = connected;
            self.auth_epoch = snapshot.drive_auth_epoch;
            self.account.clone_from(&snapshot.drive_account);
            self.requested = false;
            self.trail.truncate(1);
            self.clear_listing();
            self.link_input.clear();
            self.error = None;
        }
    }

    pub(super) fn developer_browser(
        &mut self,
        ui: &mut Ui,
        snapshot: &Snapshot,
        commands: &Sender<UiCommand>,
    ) {
        self.sync_identity(snapshot);
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.since.elapsed() >= Duration::from_secs(60))
        {
            self.pending = None;
            self.error = Some("The folder request timed out. Refresh to try again.".into());
        }
        if self.connected && !self.requested {
            self.load(commands, None);
        }

        self.link_surface(ui, commands);
        if !self.connected {
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, display_text(error, 450));
            }
            return;
        }
        ui.add_space(10.0);
        self.breadcrumbs(ui, commands);
        self.search_bar(ui, commands);
        self.creation_bar(ui, commands);
        self.folder_list(ui, commands);
    }

    fn link_surface(&mut self, ui: &mut Ui, commands: &Sender<UiCommand>) {
        surface(ui).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new("Paste a folder link or ID").strong());
            ui.horizontal(|ui| {
                let box_width = (ui.available_width() - 115.0).max(85.0);
                let field = ui.add(
                    TextEdit::singleline(&mut self.link_input)
                        .desired_width(box_width)
                        .char_limit(2048)
                        .hint_text("https://drive.google.com/drive/folders/…"),
                );
                let can_submit = self.connected && !self.link_input.trim().is_empty();
                let enter =
                    field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if ui
                    .add_enabled(can_submit, egui::Button::new("Use link"))
                    .clicked()
                    || (can_submit && enter)
                {
                    let input = self.link_input.clone();
                    self.use_folder(commands, &input);
                }
            });
        });
    }

    fn breadcrumbs(&mut self, ui: &mut Ui, commands: &Sender<UiCommand>) {
        let mut jump = None;
        let mut refresh = false;
        let busy = self.pending.is_some();
        let trail_len = self.trail.len();
        let mut visible = vec![0];
        visible.extend(1.max(trail_len.saturating_sub(4))..trail_len);
        ui.horizontal_wrapped(|ui| {
            for (position, index) in visible.iter().copied().enumerate() {
                let crumb = &self.trail[index];
                if position > 0 {
                    if position == 1 && index > 1 {
                        ui.label(RichText::new("…").weak());
                    }
                    ui.label(RichText::new("/").weak());
                }
                let name = display_text(&crumb.name, 28);
                if index + 1 == trail_len {
                    ui.label(RichText::new(&name).strong())
                        .on_hover_text(display_text(&crumb.name, 180));
                } else if ui
                    .add_enabled(!busy, egui::Button::new(&name).frame(false))
                    .clicked()
                {
                    jump = Some(index);
                }
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Refresh"))
                .clicked()
            {
                refresh = true;
            }
        });
        if let Some(index) = jump {
            self.back_to(commands, index);
        } else if refresh {
            self.load(commands, None);
        }
    }

    fn search_bar(&mut self, ui: &mut Ui, commands: &Sender<UiCommand>) {
        let busy = self.pending.is_some();
        let mut search = false;
        let mut clear = false;
        ui.horizontal_wrapped(|ui| {
            let input = ui.add_enabled(
                !busy,
                TextEdit::singleline(&mut self.query_input)
                    .desired_width(200.0)
                    .char_limit(150)
                    .hint_text("Subfolder name starts with…"),
            );
            let enter = input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if ui.add_enabled(!busy, egui::Button::new("Search")).clicked() || (enter && !busy) {
                search = true;
            }
            if ui
                .add_enabled(
                    !busy && !self.query_applied.is_empty(),
                    egui::Button::new("Clear"),
                )
                .clicked()
            {
                clear = true;
            }
            if ui
                .add_enabled(!busy, egui::Button::new("New subfolder"))
                .clicked()
            {
                self.show_creation = !self.show_creation;
            }
        });
        if clear {
            self.query_input.clear();
        }
        if search || clear {
            self.query_applied = self.query_input.trim().to_owned();
            self.rows.clear();
            self.next_token = None;
            self.load(commands, None);
        }
    }

    fn creation_bar(&mut self, ui: &mut Ui, commands: &Sender<UiCommand>) {
        if !self.show_creation {
            return;
        }
        let mut create = false;
        let mut cancel = false;
        let busy = self.pending.is_some();
        ui.horizontal_wrapped(|ui| {
            let response = ui.add_enabled(
                !busy,
                TextEdit::singleline(&mut self.new_folder)
                    .desired_width(200.0)
                    .char_limit(150)
                    .hint_text("New subfolder name"),
            );
            let enter =
                response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let can_create = !busy && !self.new_folder.trim().is_empty();
            if ui
                .add_enabled(can_create, egui::Button::new("Create"))
                .clicked()
                || (can_create && enter)
            {
                create = true;
            }
            if ui.button("Cancel").clicked() {
                cancel = true;
            }
        });
        if create {
            let name = self.new_folder.trim().to_owned();
            let parent = self.parent().to_owned();
            if self.send(
                commands,
                UiCommand::CreateFolder {
                    parent: parent.clone(),
                    name,
                },
            ) {
                self.pending = Some(Pending {
                    parent,
                    query: String::new(),
                    append: false,
                    since: Instant::now(),
                });
                // The backend refreshes the unfiltered directory after creating a folder.
                self.query_input.clear();
                self.query_applied.clear();
                self.next_token = None;
                self.new_folder.clear();
                self.show_creation = false;
                self.error = None;
            }
        } else if cancel {
            self.show_creation = false;
            self.new_folder.clear();
        }
    }

    fn folder_list(&mut self, ui: &mut Ui, commands: &Sender<UiCommand>) {
        let busy = self.pending.is_some();
        let mut enter = None;
        let mut select = None;
        let mut load_more = false;
        let current = self.parent().to_owned();
        ui.add_space(7.0);
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, display_text(error, 500));
        }
        if busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading folders…");
            });
        }
        if self.rows.is_empty() && !busy && self.error.is_none() {
            let reason = if self.query_applied.is_empty() {
                "No visible subfolders. Check your Drive access scope or create a subfolder here."
            } else {
                "No matching subfolders on this page."
            };
            ui.label(RichText::new(reason).weak());
        }

        if !self.rows.is_empty() {
            let height = (ui.available_height() - 64.0).clamp(130.0, 360.0);
            ScrollArea::vertical()
                .id_salt("drive-folder-rows")
                .max_height(height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for row in &self.rows {
                        ui.push_id(&row.id, |ui| {
                            surface(ui)
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    let name = display_text(&row.name, 180);
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui
                                            .add_enabled(!busy, egui::Button::new("Use folder"))
                                            .clicked()
                                        {
                                            select = Some(row.id.clone());
                                        }
                                        if ui
                                            .add_enabled(!busy, egui::Button::new("Open"))
                                            .clicked()
                                        {
                                            enter = Some(Breadcrumb {
                                                id: row.id.clone(),
                                                name: row.name.clone(),
                                            });
                                        }
                                        ui.with_layout(
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                ui.add(egui::Label::new(&name).truncate())
                                                    .on_hover_text(name);
                                            },
                                        );
                                    });
                                });
                        });
                        ui.add_space(4.0);
                    }
                });
        }

        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Use current folder"))
                .clicked()
            {
                select = Some(current);
            }
            if self.next_token.is_some()
                && ui
                    .add_enabled(!busy, egui::Button::new("Load more"))
                    .clicked()
            {
                load_more = true;
            }
        });
        if let Some(crumb) = enter {
            self.enter(commands, crumb);
        } else if let Some(id) = select {
            self.use_folder(commands, &id);
        } else if load_more {
            self.load(commands, self.next_token.clone());
        }
    }
}

fn surface(ui: &Ui) -> Frame {
    Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(14)
        .inner_margin(Margin::same(11))
}

#[cfg(test)]
mod tests {
    #[test]
    fn google_signin_brand_asset_is_valid_4x_png() {
        let bytes = include_bytes!("../../assets/google_signin_light_pill_4x.png");
        let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
            .expect("official embedded Google sign-in PNG must decode");
        assert_eq!((image.width(), image.height()), (720, 160));
    }
    use super::*;
    #[test]
    fn account_epoch_change_clears_hidden_browser_and_rejects_late_page() {
        let mut picker = DrivePicker::default();
        let mut snap = Snapshot {
            drive_connected: true,
            drive_auth_epoch: 1,
            drive_account: "old".into(),
            ..Default::default()
        };
        picker.sync_identity(&snap);
        let old_page = FolderPage {
            auth_epoch: 1,
            parent: "root".into(),
            folders: vec![FolderRow {
                id: "old-folder".into(),
                name: "old".into(),
            }],
            ..Default::default()
        };
        picker.apply_page(&old_page);
        assert_eq!(picker.rows.len(), 1);
        snap.drive_auth_epoch = 2;
        snap.drive_account = "new".into();
        picker.sync_identity(&snap);
        picker.apply_page(&old_page);
        assert!(picker.rows.is_empty() && !picker.requested);
    }
    #[test]
    fn previous_folder_responses_are_ignored_and_pages_deduplicate() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut picker = DrivePicker::default();
        picker.connected = true;
        picker.enter(
            &sender,
            Breadcrumb {
                id: "new".into(),
                name: "New".into(),
            },
        );
        let _ = receiver.recv().expect("list command");
        let mut page = FolderPage {
            auth_epoch: 0,
            parent: "root".into(),
            query: "".into(),
            folders: vec![FolderRow {
                id: "x".into(),
                name: "X".into(),
            }],
            next_page_token: Some("example".into()),
            error: None,
            append: false,
        };
        picker.apply_page(&page);
        assert!(picker.rows.is_empty() && picker.pending.is_some());
        page.parent = "new".into();
        picker.apply_page(&page);
        assert_eq!(picker.rows.len(), 1);
        assert!(picker.pending.is_none());
        picker.load(&sender, picker.next_token.clone());
        page.append = true;
        page.folders.push(FolderRow {
            id: "y".into(),
            name: "Y".into(),
        });
        page.next_page_token = None;
        picker.apply_page(&page);
        assert_eq!(picker.rows.len(), 2);
    }
}
