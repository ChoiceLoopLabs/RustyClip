//! Responsive, virtualized clip library. Thumbnail decoding never runs on the render thread.
use super::theme;
use crate::ui_model::{ClipRow, ClipStatus, PreviewState, Snapshot, UiCommand};
use chrono::{DateTime, Local, Utc};
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Rect, Response, RichText, Sense, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Ui,
};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::time::{Duration, Instant};

pub(super) const PANEL: Color32 = theme::SIDEBAR;
pub(super) const CARD: Color32 = theme::CARD;
pub(super) const BORDER: Color32 = theme::BORDER;
pub(super) const ACTIVE: Color32 = theme::HOVER;
pub(super) const INK: Color32 = theme::TEXT;
pub(super) const MUTED: Color32 = theme::MUTED;
pub(super) const GOLD: Color32 = theme::AMBER;
pub(super) const RED: Color32 = theme::LIVE;
pub(super) const GREEN: Color32 = theme::READY;
const ROW_HEIGHT: f32 = 76.0;
const GAP: f32 = 9.0;
const TEXTURE_LIMIT: usize = 96;
const PIXEL_LIMIT: u32 = 2048;
const TEXTURE_BYTE_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Filter {
    #[default]
    All,
    Local,
    Queued,
    Uploading,
    Uploaded,
    Failed,
}

impl Filter {
    const OPTIONS: [Self; 6] = [
        Self::All,
        Self::Local,
        Self::Queued,
        Self::Uploading,
        Self::Uploaded,
        Self::Failed,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All statuses",
            Self::Local => "Local only",
            Self::Queued => "Queued",
            Self::Uploading => "Uploading",
            Self::Uploaded => "Uploaded",
            Self::Failed => "Failed",
        }
    }

    fn accepts(self, clip: &ClipRow) -> bool {
        matches!(
            (self, &clip.status),
            (Self::All, _)
                | (Self::Local, ClipStatus::Local)
                | (Self::Queued, ClipStatus::Queued)
                | (Self::Uploading, ClipStatus::Uploading)
                | (Self::Uploaded, ClipStatus::Uploaded)
                | (Self::Failed, ClipStatus::Failed)
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Sort {
    #[default]
    Newest,
    Oldest,
    Name,
    Size,
    Longest,
    Shortest,
}

impl Sort {
    const OPTIONS: [Self; 6] = [
        Self::Newest,
        Self::Oldest,
        Self::Name,
        Self::Size,
        Self::Longest,
        Self::Shortest,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest",
            Self::Oldest => "Oldest",
            Self::Name => "Title A–Z",
            Self::Size => "Largest file",
            Self::Longest => "Longest clip",
            Self::Shortest => "Shortest clip",
        }
    }

    fn arrange(self, clips: &mut [&ClipRow]) {
        // Lowercase once per row instead of during every title comparison.
        if self == Self::Name {
            clips.sort_by_cached_key(|&clip| (clip.title.to_lowercase(), clip.id.as_str()));
            return;
        }
        clips.sort_by(|a, b| {
            let order = match self {
                Self::Newest => b.saved_at.cmp(&a.saved_at),
                Self::Oldest => a.saved_at.cmp(&b.saved_at),
                Self::Name => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
                Self::Size => b.bytes.cmp(&a.bytes),
                Self::Longest => b.duration_ms.cmp(&a.duration_ms),
                Self::Shortest => a.duration_ms.cmp(&b.duration_ms),
            };
            order.then_with(|| a.id.cmp(&b.id))
        });
    }
}

pub(super) const MAX_VISIBLE_THUMBNAILS: usize = 24;

/// A cached remote thumbnail is vouched for by the service's current grant.
/// A fresh network request additionally needs an established account session.
#[derive(Clone, Copy)]
pub(super) struct PreviewAccess {
    pub cached_cloud: bool,
    pub request_cloud: bool,
}
impl PreviewAccess {
    pub(super) fn from_snapshot(snapshot: &Snapshot) -> Self {
        let cached_cloud = snapshot.drive_profile_safe
            && !snapshot.drive_auth_busy
            && snapshot.state_error.is_none();
        Self {
            cached_cloud,
            request_cloud: cached_cloud
                && (snapshot.drive_preview_ready || snapshot.drive_connected),
        }
    }
}

fn verified_archive(clip: &ClipRow) -> bool {
    !clip.local && matches!(clip.status, ClipStatus::Uploaded) && clip.drive_link.is_some()
}

pub(super) fn thumbnail_eligible(clip: &ClipRow, access: PreviewAccess) -> bool {
    !clip.cloud_staging
        && !clip.metadata_unverified
        && (clip.local || (verified_archive(clip) && access.request_cloud))
}

pub(super) fn thumbnail_path(clip: &ClipRow, access: PreviewAccess) -> Option<&Path> {
    if clip.cloud_staging
        || clip.metadata_unverified
        || matches!(
            clip.preview_state,
            PreviewState::Loading | PreviewState::Failed
        )
        || (!clip.local && !(verified_archive(clip) && access.cached_cloud))
    {
        return None;
    }
    clip.thumbnail.as_deref()
}

pub(super) fn timeline_path(clip: &ClipRow) -> Option<&Path> {
    (clip.local && !clip.cloud_staging && !clip.metadata_unverified)
        .then_some(clip.contact_sheet.as_deref())
        .flatten()
}

pub(super) fn collect_visible_thumbnail(
    visible: &mut Vec<String>,
    clip: &ClipRow,
    access: PreviewAccess,
) {
    if visible.len() < MAX_VISIBLE_THUMBNAILS
        && thumbnail_eligible(clip, access)
        && !visible.iter().any(|id| id == &clip.id)
    {
        visible.push(clip.id.clone());
    }
}

pub(super) fn thumbnail_failed(clip: &ClipRow, cache_failed: bool) -> bool {
    cache_failed || matches!(clip.preview_state, PreviewState::Failed)
}

pub(super) fn thumbnail_placeholder(
    clip: &ClipRow,
    access: PreviewAccess,
    cache_failed: bool,
) -> &'static str {
    if clip.cloud_staging {
        "Private staging"
    } else if clip.metadata_unverified {
        "Unverified clip"
    } else if verified_archive(clip) && !access.cached_cloud {
        "Connect Drive"
    } else if thumbnail_failed(clip, cache_failed) {
        "Preview failed"
    } else if thumbnail_path(clip, access).is_some()
        || thumbnail_eligible(clip, access)
        || (access.cached_cloud
            && verified_archive(clip)
            && matches!(clip.preview_state, PreviewState::Loading))
    {
        "Loading..."
    } else if verified_archive(clip) {
        "Connect Drive"
    } else {
        "No preview"
    }
}

fn thumbnail_hint(
    clip: &ClipRow,
    access: PreviewAccess,
    cache_failed: bool,
    texture_ready: bool,
) -> &'static str {
    if texture_ready {
        if clip.local {
            if timeline_path(clip).is_some() {
                "Local sampled frame preview on hover; open details to play"
            } else {
                "Clip thumbnail"
            }
        } else {
            "Drive still image; open details to watch"
        }
    } else if thumbnail_failed(clip, cache_failed) && thumbnail_eligible(clip, access) {
        "Preview failed. Right-click for Retry thumbnail, or open details."
    } else {
        thumbnail_placeholder(clip, access, cache_failed)
    }
}

#[derive(Default)]
pub struct LibraryView {
    search: String,
    manual_game_title: String,
    game_filter: String,
    filter: Filter,
    sort: Sort,
    list: bool,
    cache: TextureCache,
    hover_sample: Option<(String, Instant)>,
    layout_epoch: u64,
}

impl LibraryView {
    /// Shared ordering for the visible library and detail Previous/Next.
    pub(super) fn filtered_sorted<'a>(&self, snapshot: &'a Snapshot) -> Vec<&'a ClipRow> {
        let search = self.search.trim().to_lowercase();
        let mut clips: Vec<_> = snapshot
            .clips
            .iter()
            .filter(|clip| self.filter.accepts(clip))
            .filter(|clip| matches_game(clip, &self.game_filter))
            .filter(|clip| {
                search.is_empty()
                    || clip.title.to_lowercase().contains(&search)
                    || clip.folder.to_lowercase().contains(&search)
                    || game_label(clip).to_lowercase().contains(&search)
                    || date_label(clip.saved_at, false)
                        .to_lowercase()
                        .contains(&search)
            })
            .collect();
        self.sort.arrange(&mut clips);
        clips
    }

    pub(super) fn set_game_filter(&mut self, key: String) {
        self.game_filter = key;
        self.search.clear();
        self.filter = Filter::All;
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
    }

    pub(super) fn show_home(
        &mut self,
        ui: &mut Ui,
        snapshot: &Snapshot,
        tx: &Sender<UiCommand>,
        visible: &mut Vec<String>,
    ) -> (Option<String>, bool) {
        let access = PreviewAccess::from_snapshot(snapshot);
        self.cache.drain(ui.ctx());
        let mut selected = None;
        let mut browse = false;
        egui::ScrollArea::vertical().id_salt("home-content").auto_shrink([false, false]).show(ui, |ui| {
            theme::section_title(ui, "Home", "");
            theme::card().show(ui, |ui| {
                ui.label(RichText::new(if snapshot.paused { "Replay paused" } else if snapshot.recording { "Replay recording" } else { "Waiting for a capture target" }).strong().size(17.).color(theme::tone(INK)));
                ui.label(RichText::new(&snapshot.status).color(theme::tone(MUTED)));
                let target = snapshot.buffer_seconds.max(1);
                let buffered = snapshot.buffered_seconds.min(target);
                ui.add(egui::ProgressBar::new(buffered as f32 / target as f32).text(format!("{buffered} / {target} seconds buffered")));
                ui.label(RichText::new(format!("Save the preceding replay with {}", snapshot.hotkey)).color(theme::tone(MUTED)).small());
            });
            ui.add_space(16.);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Recent clips").strong().size(20.).color(theme::tone(INK)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    browse = ui.button("View library").clicked();
                });
            });
            ui.add_space(7.);
            let mut recent: Vec<_> = snapshot.clips.iter().collect();
            Sort::Newest.arrange(&mut recent);
            if recent.is_empty() {
                theme::card().show(ui, |ui| {
                    ui.label(RichText::new("Your first clip will appear here").strong());
                    ui.label("Start a game, wait for the buffer to fill, then use your clipping hotkey.");
                });
            } else {
                for clip in recent.into_iter().take(6) {
                    ui.push_id(("home", &clip.id), |ui| {
                        let path = thumbnail_path(clip, access);
                        let texture = self.cache.get(path, ui.ctx());
                        let cache_failed = self.cache.failed_for(path);
                        let ready = texture.is_some();
                        let response = list_tile(ui, clip, texture, ui.available_width(),
                            thumbnail_placeholder(clip, access, cache_failed));
                        if ui.is_rect_visible(response.rect) {
                            collect_visible_thumbnail(visible, clip, access);
                        }
                        if response.clicked() {
                            selected = Some(clip.id.clone());
                        }
                        response.context_menu(|ui| {
                            if ui.button("Open details").clicked() {
                                selected = Some(clip.id.clone());
                                ui.close();
                            }
                            if clip.local && ui.button("Play local file").clicked() {
                                send(tx, UiCommand::PlayClip(clip.id.clone()));
                                ui.close();
                            } else if !clip.local && clip.drive_link.is_some()
                                && ui.button("Watch in Drive").clicked()
                            {
                                send(tx, UiCommand::OpenClipDrive(clip.id.clone()));
                                ui.close();
                            }
                            if thumbnail_failed(clip, cache_failed) && thumbnail_eligible(clip, access)
                                && ui.button("Retry thumbnail").clicked()
                            {
                                self.retry_thumbnail(clip, tx);
                                ui.close();
                            }
                        });
                        response.on_hover_text(thumbnail_hint(clip, access, cache_failed, ready));
                    });
                    ui.add_space(6.);
                }
            }
        });
        (selected, browse)
    }

    pub(super) fn show_games(
        &mut self,
        ui: &mut Ui,
        snapshot: &Snapshot,
        tx: &Sender<UiCommand>,
    ) -> Option<String> {
        theme::section_title(ui, "Games", "");
        ui.collapsing("Add an unrecognized game", |ui| {
            ui.label("Choose the game's executable so future recordings can be categorized automatically. The custom label applies whenever that executable is active, not only to a particular level or Roblox experience. Removing it never deletes existing clips.");
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.manual_game_title).char_limit(100).hint_text("Game name"));
                let title = self.manual_game_title.trim();
                if ui.add_enabled(!title.is_empty() && !title.chars().any(|ch| ch.is_control()), egui::Button::new("Choose executable")).clicked() {
                    send(tx, UiCommand::RegisterManualGame { title: title.into() });
                }
                if ui.button("Remove manual game").clicked() {
                    send(tx, UiCommand::RemoveManualGame);
                }
            });
        });
        ui.add_space(8.);
        let mut groups = std::collections::BTreeMap::<&str, (&str, usize)>::new();
        for clip in &snapshot.clips {
            let group = groups
                .entry(game_key(clip))
                .or_insert((game_label(clip), 0));
            group.1 += 1;
        }
        let current = snapshot.game_id.as_str();
        if !current.is_empty() && current != "desktop" && !snapshot.game_title.is_empty() {
            groups
                .entry(current)
                .or_insert((snapshot.game_title.as_str(), 0));
        }
        if groups.is_empty() {
            theme::card().show(ui, |ui| {
                ui.label(egui::RichText::new("No game clips yet").size(17.).strong());
                ui.label("The next replay you save from a detected game will appear here.");
            });
            return None;
        }
        let mut sorted: Vec<_> = groups.into_iter().collect();
        sorted.sort_by_key(|(_, (title, _))| title.to_lowercase());
        let mut selected = None;
        egui::ScrollArea::vertical()
            .id_salt("game_groups")
            .auto_shrink([false, false])
            .show_rows(ui, 70., sorted.len(), |ui, rows| {
                for index in rows {
                    let (id, (title, count)) = sorted[index];
                    ui.push_id(id, |ui| {
                        theme::card()
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let (mark, _) =
                                        ui.allocate_exact_size(vec2(38., 38.), Sense::hover());
                                    ui.painter().rect_filled(mark, 10, theme::surface(ACTIVE));
                                    theme::icon(
                                        ui.painter(),
                                        theme::Icon::Gamepad,
                                        mark.shrink(8.),
                                        theme::tone(GOLD),
                                    );
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new(title).size(15.).strong());
                                        let text = if id == current && current != "desktop" {
                                            format!("{count} saved · detected now")
                                        } else {
                                            format!("{count} saved")
                                        };
                                        ui.label(
                                            RichText::new(text).small().color(theme::tone(MUTED)),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add_enabled(
                                                    count > 0,
                                                    theme::secondary("View clips"),
                                                )
                                                .clicked()
                                            {
                                                selected = Some(id.to_owned());
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(4.);
                    });
                }
            });
        selected
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        snapshot: &Snapshot,
        tx: &Sender<UiCommand>,
        visible_ids: &mut Vec<String>,
    ) -> Option<String> {
        let access = PreviewAccess::from_snapshot(snapshot);
        self.cache.drain(ui.ctx());
        let mut games = std::collections::BTreeMap::new();
        for clip in &snapshot.clips {
            games
                .entry(game_key(clip))
                .or_insert_with(|| game_label(clip));
        }
        if !self.game_filter.is_empty() && !games.contains_key(self.game_filter.as_str()) {
            self.game_filter.clear();
        }
        let clips = self.filtered_sorted(snapshot);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Library")
                    .size(21.)
                    .strong()
                    .color(theme::tone(INK)),
            );
            ui.label(
                RichText::new(if clips.len() == snapshot.clips.len() {
                    format!("{} clips", clips.len())
                } else {
                    format!("{} of {} clips", clips.len(), snapshot.clips.len())
                })
                .small()
                .color(theme::tone(MUTED)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Open clips folder").clicked() {
                    send(tx, UiCommand::OpenClips);
                }
            });
        });
        ui.add_space(3.);
        let mut changed = false;
        theme::flat_card()
            .fill(theme::toolbar_color())
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    changed |= ui
                        .add_sized(
                            [ui.available_width().clamp(125.0, 210.0), 30.0],
                            egui::TextEdit::singleline(&mut self.search)
                                .char_limit(180)
                                .hint_text("Search clips..."),
                        )
                        .changed();
                    let chosen = games
                        .get(self.game_filter.as_str())
                        .copied()
                        .unwrap_or("All games");
                    egui::ComboBox::from_id_salt("clip-game-filter")
                        .selected_text(chosen)
                        .width(97.0)
                        .show_ui(ui, |ui| {
                            changed |= ui
                                .selectable_value(&mut self.game_filter, String::new(), "All games")
                                .changed();
                            for (id, name) in &games {
                                changed |= ui
                                    .selectable_value(
                                        &mut self.game_filter,
                                        (*id).to_owned(),
                                        *name,
                                    )
                                    .changed();
                            }
                        });
                    egui::ComboBox::from_id_salt("clip-status-filter")
                        .selected_text(self.filter.label())
                        .width(94.0)
                        .show_ui(ui, |ui| {
                            for opt in Filter::OPTIONS {
                                changed |= ui
                                    .selectable_value(&mut self.filter, opt, opt.label())
                                    .changed();
                            }
                        });
                    egui::ComboBox::from_id_salt("clip-sort")
                        .selected_text(self.sort.label())
                        .width(72.0)
                        .show_ui(ui, |ui| {
                            for opt in Sort::OPTIONS {
                                changed |= ui
                                    .selectable_value(&mut self.sort, opt, opt.label())
                                    .changed();
                            }
                        });
                    changed |= ui.selectable_value(&mut self.list, false, "Grid").changed();
                    changed |= ui.selectable_value(&mut self.list, true, "List").changed();
                });
            });
        if changed {
            self.layout_epoch = self.layout_epoch.wrapping_add(1);
            ui.ctx().request_repaint();
        }

        ui.add_space(8.0);
        ui.add_space(3.0);

        if clips.is_empty() {
            empty_state(ui, snapshot.clips.is_empty());
            return None;
        }

        let mut picked = None;
        let mut hovered_grid = false;
        let width = (ui.available_width() - 13.0).max(1.0);
        let columns = if self.list {
            1
        } else {
            ((width + GAP) / 214.0).floor().clamp(1.0, 4.0) as usize
        };
        let tile_width = (width - GAP * (columns.saturating_sub(1)) as f32) / columns as f32;
        let photo_height = (tile_width * 9.0 / 16.0).max(64.0);
        let row_height = if self.list {
            ROW_HEIGHT
        } else {
            photo_height + 65.0
        };

        let grouped = matches!(self.sort, Sort::Newest | Sort::Oldest) && !self.list;
        let rows = library_rows(&clips, columns, grouped);
        let header_height = if grouped { 20. } else { 0. };
        egui::ScrollArea::vertical()
            .id_salt(("replay-cards", self.layout_epoch))
            .auto_shrink([false, false])
            .show_rows(ui, row_height + header_height, rows.len(), |ui, visible| {
                for index in visible {
                    let (range, day) = &rows[index];
                    if grouped {
                        ui.allocate_ui_with_layout(
                            vec2(ui.available_width(), 13.),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                if let Some(day) = day {
                                    ui.label(
                                        RichText::new(day)
                                            .small()
                                            .strong()
                                            .color(theme::tone(MUTED)),
                                    );
                                }
                            },
                        );
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = GAP;
                        for clip in &clips[range.clone()] {
                            ui.push_id(&clip.id, |ui| {
                                let path = thumbnail_path(clip, access);
                                let tex = self.cache.get(path, ui.ctx());
                                let cache_failed = self.cache.failed_for(path);
                                let ready = tex.is_some();
                                let fallback = thumbnail_placeholder(clip, access, cache_failed);
                                let response = if self.list {
                                    list_tile(ui, clip, tex, tile_width, fallback)
                                } else {
                                    grid_tile(
                                        ui,
                                        clip,
                                        tex,
                                        tile_width,
                                        photo_height,
                                        fallback,
                                        &mut self.cache,
                                        &mut self.hover_sample,
                                    )
                                };
                                hovered_grid |= !self.list && response.hovered();
                                if ui.is_rect_visible(response.rect) {
                                    collect_visible_thumbnail(visible_ids, clip, access);
                                }
                                if response.clicked() {
                                    picked = Some(clip.id.clone());
                                }
                                response.context_menu(|ui| {
                                    if ui.button("Open details").clicked() {
                                        picked = Some(clip.id.clone());
                                        ui.close();
                                    }
                                    if clip.local && ui.button("Play local file").clicked() {
                                        send(tx, UiCommand::PlayClip(clip.id.clone()));
                                        ui.close();
                                    }
                                    if !clip.local
                                        && clip.drive_link.is_some()
                                        && ui.button("Watch in Drive").clicked()
                                    {
                                        send(tx, UiCommand::OpenClipDrive(clip.id.clone()));
                                        ui.close();
                                    }
                                    if thumbnail_failed(clip, cache_failed)
                                        && thumbnail_eligible(clip, access)
                                        && ui.button("Retry thumbnail").clicked()
                                    {
                                        self.retry_thumbnail(clip, tx);
                                        ui.close();
                                    }
                                    if clip.drive_link.is_some()
                                        && ui.button("Copy Drive link").clicked()
                                    {
                                        send(tx, UiCommand::CopyClipLink(clip.id.clone()));
                                        ui.close();
                                    }
                                });
                                response.on_hover_text(format!(
                                    "{} · {}\n{}",
                                    clip.title,
                                    status_display(clip).0,
                                    thumbnail_hint(clip, access, cache_failed, ready)
                                ));
                            });
                        }
                    });
                }
            });
        if !hovered_grid {
            self.hover_sample = None;
        }
        picked
    }

    fn retry_thumbnail(&mut self, clip: &ClipRow, tx: &Sender<UiCommand>) {
        if tx.send(UiCommand::RetryThumbnail(clip.id.clone())).is_ok() {
            if let Some(path) = clip.thumbnail.as_deref() {
                self.cache.invalidate(path);
            }
        }
    }

    pub(super) fn clear_previews(&mut self) {
        self.cache = TextureCache::default();
        self.hover_sample = None;
    }

    pub(super) fn retain_preview_paths(&mut self, allowed: &HashSet<&Path>) {
        self.cache.retain_paths(allowed);
    }
}

fn local_stamp(raw: i64) -> Option<DateTime<Local>> {
    let stamp = if raw.unsigned_abs() > 99_999_999_999 {
        DateTime::<Utc>::from_timestamp_millis(raw)
    } else {
        DateTime::<Utc>::from_timestamp(raw, 0)
    };
    stamp.map(|x| x.with_timezone(&Local))
}

// The offset is evaluated for this exact instant, including DST. Use floor
// local seconds/day rather than date_naive(), which can panic when a valid
// extreme UTC timestamp crosses Chrono's supported naive-date boundary.
fn local_day_key<Tz: chrono::TimeZone>(stamp: &DateTime<Tz>) -> i64 {
    let offset = chrono::Offset::fix(stamp.offset()).local_minus_utc();
    (stamp.timestamp() + i64::from(offset)).div_euclid(86_400)
}

fn format_day(stamp: Option<DateTime<Local>>) -> String {
    stamp
        .map(|x| x.format("%A, %b %-d, %Y").to_string())
        .unwrap_or_else(|| "Date unavailable".into())
}

/// Keep day boundaries intact; sorting by other properties preserves exact requested order.
fn library_rows(
    clips: &[&ClipRow],
    columns: usize,
    grouped: bool,
) -> Vec<(std::ops::Range<usize>, Option<String>)> {
    let columns = columns.max(1);
    if !grouped {
        return (0..clips.len())
            .step_by(columns)
            .map(|start| (start..(start + columns).min(clips.len()), None))
            .collect();
    }
    let mut dates = clips
        .iter()
        .map(|clip| {
            let stamp = local_stamp(clip.saved_at);
            let key = stamp.as_ref().map(local_day_key);
            (key, stamp)
        })
        .peekable();
    let mut rows = Vec::new();
    let mut previous_key = None;
    let mut start = 0;
    while let Some((key, stamp)) = dates.next() {
        let limit = (start + columns).min(clips.len());
        let mut end = start + 1;
        while end < limit && dates.peek().is_some_and(|(next, _)| *next == key) {
            dates.next();
            end += 1;
        }
        let heading = (previous_key != Some(key)).then(|| format_day(stamp));
        rows.push((start..end, heading));
        previous_key = Some(key);
        start = end;
    }
    rows
}

fn game_key(clip: &ClipRow) -> &str {
    if clip.game_id.trim().is_empty() {
        "uncategorized"
    } else {
        &clip.game_id
    }
}
pub(super) fn game_label(clip: &ClipRow) -> &str {
    if clip.game_title.trim().is_empty() {
        "Uncategorized"
    } else {
        &clip.game_title
    }
}
fn matches_game(clip: &ClipRow, filter: &str) -> bool {
    filter.is_empty() || game_key(clip) == filter
}
fn empty_state(ui: &mut Ui, empty: bool) {
    theme::card()
        .corner_radius(22)
        .inner_margin(22)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(if empty {
                    "No clips yet"
                } else {
                    "No matching clips"
                })
                .size(20.0)
                .strong()
                .color(theme::tone(INK)),
            );
            ui.label(
                RichText::new(if empty {
                    "After the buffer is ready, use your clip hotkey or Save replay."
                } else {
                    "Try another search or choose All statuses."
                })
                .color(theme::tone(MUTED)),
            );
        });
}

// A small sampled hover preview reuses the already generated local five-frame
// timeline strip. No remote download, ffmpeg spawn, audio, or video decoding
// occurs on hover. Motion/performance preferences disable it.
const HOVER_DWELL: Duration = Duration::from_millis(350);
const HOVER_FRAME: Duration = Duration::from_millis(550);

fn sampled_hover_uv(elapsed: Duration) -> Option<Rect> {
    let elapsed = elapsed.checked_sub(HOVER_DWELL)?;
    let index = (elapsed.as_millis() / HOVER_FRAME.as_millis() % 5) as f32;
    Some(Rect::from_min_max(
        pos2(index / 5.0, 0.0),
        pos2((index + 1.0) / 5.0, 1.0),
    ))
}

fn grid_tile(
    ui: &mut Ui,
    clip: &ClipRow,
    texture: Option<TextureHandle>,
    width: f32,
    photo_height: f32,
    fallback: &str,
    cache: &mut TextureCache,
    hover: &mut Option<(String, Instant)>,
) -> Response {
    let (outer, response) = tile(ui, clip, vec2(width, photo_height + 65.));
    let painter = ui.painter_at(outer);
    let image = Rect::from_min_size(
        outer.min + vec2(1., 1.),
        vec2((width - 2.).max(1.), photo_height - 1.),
    );
    let mut sample = None;
    let mut uv = full_uv();
    if response.hovered() && !theme::appearance().reduced_motion {
        if let Some(strip) = timeline_path(clip) {
            if hover.as_ref().is_none_or(|(id, _)| id != &clip.id) {
                *hover = Some((clip.id.clone(), Instant::now()));
            }
            if let Some((_, since)) = hover {
                let elapsed = since.elapsed();
                if let Some(frame_uv) = sampled_hover_uv(elapsed) {
                    sample = cache
                        .get(Some(strip), ui.ctx())
                        .filter(|tex| tex.size() == [1280, 144]);
                    if sample.is_some() {
                        uv = frame_uv;
                        ui.ctx().request_repaint_after(HOVER_FRAME);
                    }
                } else {
                    ui.ctx()
                        .request_repaint_after(HOVER_DWELL.saturating_sub(elapsed));
                }
            }
        }
    }
    paint_texture(
        &painter,
        image,
        sample.as_ref().or(texture.as_ref()),
        uv,
        fallback,
    );
    let duration = duration_label(clip.duration_ms);
    let badge = Rect::from_min_size(pos2(image.max.x - 48., image.max.y - 20.), vec2(43., 16.));
    painter.rect_filled(badge, 4, Color32::from_black_alpha(205));
    painter.text(
        badge.center(),
        Align2::CENTER_CENTER,
        duration,
        FontId::monospace(10.),
        Color32::WHITE,
    );
    let (status, color) = status_display(clip);
    painter.text(
        pos2(outer.min.x + 7., image.max.y + 6.),
        Align2::LEFT_TOP,
        fit_label(ui, &clip.title, width - 14., 13.),
        FontId::proportional(13.),
        theme::tone(INK),
    );
    let meta = format!(
        "{}  ·  {}  ·  {}",
        game_label(clip),
        byte_label(clip.bytes),
        date_label(clip.saved_at, false)
    );
    painter.text(
        pos2(outer.min.x + 7., image.max.y + 24.),
        Align2::LEFT_TOP,
        fit_label(ui, &meta, width - 14., 10.),
        FontId::proportional(10.),
        theme::tone(MUTED),
    );
    if let Some(footer) = theme::footer_color() {
        painter.rect_filled(
            Rect::from_min_max(
                pos2(outer.min.x + 1., outer.max.y - 24.),
                outer.max - vec2(1., 1.),
            ),
            egui::CornerRadius {
                nw: 0,
                ne: 0,
                sw: 5,
                se: 5,
            },
            footer,
        );
    }
    painter.line_segment(
        [
            pos2(outer.min.x + 1., outer.max.y - 24.),
            pos2(outer.max.x - 1., outer.max.y - 24.),
        ],
        Stroke::new(0.5_f32, Color32::from_white_alpha(35)),
    );
    paint_status(
        ui,
        &painter,
        pos2(outer.min.x + 7., outer.max.y - 12.),
        &status,
        color,
        width - 18.,
    );
    paint_progress(clip, &painter, outer);
    response
}

fn list_tile(
    ui: &mut Ui,
    clip: &ClipRow,
    texture: Option<TextureHandle>,
    width: f32,
    fallback: &str,
) -> Response {
    let (outer, response) = tile(ui, clip, vec2(width, ROW_HEIGHT));
    let painter = ui.painter_at(outer);
    let image = Rect::from_min_size(
        outer.min + vec2(8.0, 8.0),
        vec2(106.0_f32.min(width * 0.32), 60.0),
    );
    paint_texture(&painter, image, texture.as_ref(), full_uv(), fallback);
    let left = image.max.x + 12.0;
    let (status, color) = status_display(clip);
    let right_space = if width >= 480.0 { 125.0 } else { 18.0 };
    let title_width = (outer.max.x - left - right_space).max(45.0);
    painter.text(
        pos2(left, outer.min.y + 14.0),
        Align2::LEFT_TOP,
        fit_label(ui, &clip.title, title_width, 15.0),
        FontId::proportional(15.0),
        theme::tone(INK),
    );
    let meta = format!(
        "{} · {} · {}",
        game_label(clip),
        duration_label(clip.duration_ms),
        date_label(clip.saved_at, false)
    );
    painter.text(
        pos2(left, outer.min.y + 37.0),
        Align2::LEFT_TOP,
        fit_label(ui, &meta, title_width, 11.0),
        FontId::proportional(11.0),
        theme::tone(MUTED),
    );
    let pos = if width >= 480.0 {
        pos2(outer.max.x - 109.0, outer.center().y)
    } else {
        pos2(left, outer.max.y - 12.0)
    };
    paint_status(
        ui,
        &painter,
        pos,
        &status,
        color,
        (outer.max.x - pos.x - 8.).max(1.),
    );
    paint_progress(clip, &painter, outer);
    response
}

fn tile(ui: &mut Ui, clip: &ClipRow, size: egui::Vec2) -> (Rect, Response) {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("{} · {}", clip.title, status_display(clip).0),
        )
    });
    let hover = theme::animated(ui, &response);
    let fill = theme::blend(theme::surface(CARD), theme::surface(ACTIVE), hover);
    let edge = if response.has_focus() {
        theme::tone(GOLD)
    } else {
        if theme::appearance().medal {
            theme::tone(BORDER)
        } else {
            Color32::from_white_alpha((25. + 55. * hover) as u8)
        }
    };
    ui.painter_at(rect).rect(
        rect,
        6,
        fill,
        Stroke::new(
            if response.has_focus() {
                1.2_f32
            } else {
                0.5_f32
            },
            edge,
        ),
        StrokeKind::Inside,
    );
    (rect, response)
}

fn paint_status(
    ui: &Ui,
    painter: &egui::Painter,
    origin: egui::Pos2,
    label: &str,
    color: Color32,
    width: f32,
) {
    painter.circle_filled(origin + vec2(3.0, 0.0), 3.0, color);
    painter.text(
        origin + vec2(12.0, 0.0),
        Align2::LEFT_CENTER,
        fit_label(ui, label, (width - 12.).max(1.), 11.),
        FontId::proportional(11.),
        theme::status_text(color),
    );
}

fn paint_progress(clip: &ClipRow, painter: &egui::Painter, outer: Rect) {
    if !matches!(&clip.status, ClipStatus::Uploading) {
        return;
    }
    let Some(progress) = clip.progress else {
        return;
    };
    let width = (outer.width() - 24.0) * f32::from(progress.min(100)) / 100.0;
    painter.rect_filled(
        Rect::from_min_size(
            pos2(outer.min.x + 12.0, outer.max.y - 4.0),
            vec2(width, 2.0),
        ),
        1,
        theme::tone(GOLD),
    );
}

pub(super) fn status_display(clip: &ClipRow) -> (String, Color32) {
    if clip.metadata_unverified {
        return ("History unverified".into(), theme::tone(RED));
    }
    match &clip.status {
        ClipStatus::Local => (
            if clip.cloud_staging {
                "Staged · retry upload"
            } else {
                "Local only"
            }
            .into(),
            theme::tone(MUTED),
        ),
        ClipStatus::Queued => ("Queued".into(), theme::tone(GOLD)),
        ClipStatus::Uploading => (
            clip.progress.map_or_else(
                || "Uploading".into(),
                |progress| format!("Uploading {}%", progress.min(100)),
            ),
            theme::tone(GOLD),
        ),
        ClipStatus::Uploaded => (
            if clip.cloud_staging {
                "Uploaded · staging kept"
            } else if clip.local {
                "Uploaded"
            } else {
                "Drive only"
            }
            .into(),
            theme::tone(GREEN),
        ),
        ClipStatus::Failed => (
            if clip.cloud_staging {
                "Upload failed · staging kept"
            } else {
                "Upload failed"
            }
            .into(),
            theme::tone(RED),
        ),
    }
}

pub(super) fn duration_label(ms: u64) -> String {
    if ms == 0 {
        return "—".into();
    }
    let elapsed = ms.saturating_add(500) / 1000;
    format!("{:02}:{:02}", elapsed / 60, elapsed % 60)
}

pub(super) fn position_label(ms: u64) -> String {
    let elapsed = ms / 1000;
    format!("{:02}:{:02}", elapsed / 60, elapsed % 60)
}

pub(super) fn date_label(raw: i64, long: bool) -> String {
    let stamp = if raw.unsigned_abs() > 99_999_999_999 {
        DateTime::<Utc>::from_timestamp_millis(raw)
    } else {
        DateTime::<Utc>::from_timestamp(raw, 0)
    };
    stamp
        .map(|s| s.with_timezone(&Local))
        .map(|s| {
            s.format(if long {
                "%b %-d, %Y at %H:%M"
            } else {
                "%b %-d  ·  %H:%M"
            })
            .to_string()
        })
        .unwrap_or_else(|| "Date unavailable".into())
}

pub(super) fn byte_label(bytes: u64) -> String {
    if bytes == 0 {
        return "—".into();
    }
    const MIB: f64 = 1_048_576.0;
    let mib = bytes as f64 / MIB;
    if mib < 1.0 {
        format!("{:.0} KiB", bytes as f64 / 1024.0)
    } else if mib < 1024.0 {
        format!("{mib:.1} MiB")
    } else {
        format!("{:.1} GiB", mib / 1024.0)
    }
}

pub(super) fn fit_label(ui: &Ui, value: &str, available: f32, size: f32) -> String {
    let font = FontId::proportional(size);
    let text = if value.is_empty() {
        "Untitled clip"
    } else {
        value
    };
    if ui
        .painter()
        .layout_no_wrap(text.into(), font.clone(), theme::tone(INK))
        .size()
        .x
        <= available
    {
        return text.into();
    }
    let boundaries: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
    let mut lo = 0;
    let mut hi = boundaries.len() - 1;
    while lo < hi {
        let middle = lo + (hi - lo).div_ceil(2);
        let shortened = format!("{}…", &text[..boundaries[middle]]);
        if ui
            .painter()
            .layout_no_wrap(shortened, font.clone(), theme::tone(INK))
            .size()
            .x
            <= available
        {
            lo = middle;
        } else {
            hi = middle - 1;
        }
    }
    format!("{}…", &text[..boundaries[lo]])
}

pub(super) fn send(tx: &Sender<UiCommand>, command: UiCommand) {
    if tx.send(command).is_err() {
        tracing::warn!("dashboard command worker disconnected");
    }
}

pub(super) fn full_uv() -> Rect {
    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))
}

pub(super) fn paint_texture(
    painter: &egui::Painter,
    rect: Rect,
    texture: Option<&TextureHandle>,
    uv: Rect,
    fallback: &str,
) {
    painter.rect_filled(rect, 5, theme::tone(PANEL));
    if let Some(texture) = texture {
        let native = texture.size_vec2() * uv.size();
        if native.x > 0.0 && native.y > 0.0 {
            let scale = (rect.width() / native.x).min(rect.height() / native.y);
            let image = Rect::from_center_size(rect.center(), native * scale);
            painter.image(texture.id(), image, uv, Color32::WHITE);
        }
    } else {
        painter.with_clip_rect(rect).text(
            rect.center(),
            Align2::CENTER_CENTER,
            fallback,
            FontId::proportional(11.0),
            theme::tone(MUTED),
        );
    }
}

#[derive(Default)]
pub(super) struct TextureCache {
    worker: Option<(SyncSender<DecodeJob>, Receiver<Decoded>)>,
    pending: HashMap<PathBuf, u64>,
    textures: HashMap<PathBuf, (TextureHandle, u64)>,
    failed: HashMap<PathBuf, Instant>,
    tick: u64,
    texture_bytes: usize,
}

struct DecodeJob {
    path: PathBuf,
    generation: u64,
    repaint: egui::Context,
}

struct Decoded {
    path: PathBuf,
    generation: u64,
    image: Option<egui::ColorImage>,
}

impl TextureCache {
    pub(super) fn drain(&mut self, ctx: &egui::Context) {
        self.failed.retain(|_, retry| *retry > Instant::now());
        let Some((_, incoming)) = self.worker.as_ref() else {
            return;
        };
        loop {
            let decoded = match incoming.try_recv() {
                Ok(decoded) => decoded,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    // A terminated decoder must not leave its queued paths stuck
                    // forever. The next get() can spawn a fresh bounded worker.
                    self.pending.clear();
                    self.worker = None;
                    break;
                }
            };
            // An old decode may finish after a retry/invalidation. Never install
            // it into a newer ready generation of the same cache pathname.
            if self.pending.get(&decoded.path) != Some(&decoded.generation) {
                continue;
            }
            self.pending.remove(&decoded.path);
            if let Some(image) = decoded.image {
                let bytes = image.pixels.len().saturating_mul(4);
                if bytes > TEXTURE_BYTE_LIMIT {
                    self.failed
                        .insert(decoded.path, Instant::now() + Duration::from_secs(30));
                    continue;
                }
                while self.textures.len() >= TEXTURE_LIMIT
                    || self.texture_bytes + bytes > TEXTURE_BYTE_LIMIT
                {
                    let Some(key) = self
                        .textures
                        .iter()
                        .min_by_key(|(_, (_, age))| *age)
                        .map(|(p, _)| p.clone())
                    else {
                        break;
                    };
                    if let Some((texture, _)) = self.textures.remove(&key) {
                        let [w, h] = texture.size();
                        self.texture_bytes = self
                            .texture_bytes
                            .saturating_sub(w.saturating_mul(h).saturating_mul(4));
                    }
                }
                let name = decoded.path.to_string_lossy().into_owned();
                let tex = ctx.load_texture(name, image, TextureOptions::LINEAR);
                self.texture_bytes += bytes;
                self.textures.insert(decoded.path, (tex, self.tick));
            } else {
                self.failed
                    .insert(decoded.path, Instant::now() + Duration::from_secs(30));
            }
        }
    }

    pub(super) fn get(
        &mut self,
        path: Option<&Path>,
        ctx: &egui::Context,
    ) -> Option<TextureHandle> {
        let path = path?;
        self.tick = self.tick.wrapping_add(1);
        if let Some((texture, stamp)) = self.textures.get_mut(path) {
            *stamp = self.tick;
            return Some(texture.clone());
        }
        if self.pending.contains_key(path) || self.failed.contains_key(path) {
            return None;
        }
        if self.worker.is_none() {
            self.worker = start_decode_worker();
        }
        let (jobs, _) = self.worker.as_ref()?;
        let path = path.to_owned();
        if jobs
            .try_send(DecodeJob {
                path: path.clone(),
                generation: self.tick,
                repaint: ctx.clone(),
            })
            .is_ok()
        {
            self.pending.insert(path, self.tick);
        }
        None
    }

    pub(super) fn failed_for(&self, path: Option<&Path>) -> bool {
        path.is_some_and(|path| self.failed.contains_key(path))
    }

    pub(super) fn invalidate(&mut self, path: &Path) {
        self.pending.remove(path);
        self.failed.remove(path);
        if let Some((texture, _)) = self.textures.remove(path) {
            let [w, h] = texture.size();
            self.texture_bytes = self
                .texture_bytes
                .saturating_sub(w.saturating_mul(h).saturating_mul(4));
        }
    }

    pub(super) fn retain_paths(&mut self, allowed: &HashSet<&Path>) {
        self.pending
            .retain(|path, _| allowed.contains(path.as_path()));
        self.failed
            .retain(|path, _| allowed.contains(path.as_path()));
        let stale: Vec<_> = self
            .textures
            .keys()
            .filter(|path| !allowed.contains(path.as_path()))
            .cloned()
            .collect();
        for path in stale {
            self.invalidate(&path);
        }
    }
}

fn start_decode_worker() -> Option<(SyncSender<DecodeJob>, Receiver<Decoded>)> {
    let (queue, read) = mpsc::sync_channel::<DecodeJob>(10);
    let (write, ready) = mpsc::channel();
    std::thread::Builder::new()
        .name("clip-thumbnail-decode".into())
        .spawn(move || {
            while let Ok(job) = read.recv() {
                let image = decode_thumbnail(&job.path);
                if write
                    .send(Decoded {
                        path: job.path,
                        generation: job.generation,
                        image,
                    })
                    .is_err()
                {
                    break;
                }
                job.repaint.request_repaint();
            }
        })
        .ok()?;
    Some((queue, ready))
}

fn decode_thumbnail(path: &Path) -> Option<egui::ColorImage> {
    // Decode at most 5 MiB from a trusted local cache path. No URL fetches or arbitrary processes.
    if !path.is_absolute() {
        return None;
    }
    let metadata = path.symlink_metadata().ok()?;
    const MAX_BYTES: u64 = 5 * 1024 * 1024;
    if !metadata.file_type().is_file()
        || metadata.file_attributes() & 0x400 != 0
        || metadata.len() > MAX_BYTES
    {
        return None;
    }
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAX_BYTES {
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(PIXEL_LIMIT);
    limits.max_image_height = Some(PIXEL_LIMIT);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    let pixels = reader.decode().ok()?.into_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [pixels.width() as usize, pixels.height() as usize],
        pixels.as_raw(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visible_thumbnail_requests_are_bounded_and_authorized() {
        let access = PreviewAccess {
            cached_cloud: true,
            request_cloud: true,
        };
        let local = ClipRow {
            id: "local.mp4".into(),
            local: true,
            ..Default::default()
        };
        let cloud = ClipRow {
            id: "archive.mp4".into(),
            status: ClipStatus::Uploaded,
            drive_link: Some("private-receipt".into()),
            thumbnail: Some(PathBuf::from("archive.png")),
            ..Default::default()
        };
        let offline = PreviewAccess {
            cached_cloud: true,
            request_cloud: false,
        };
        let signed_out = PreviewAccess {
            cached_cloud: false,
            request_cloud: false,
        };
        let mut visible = Vec::new();
        collect_visible_thumbnail(&mut visible, &local, offline);
        collect_visible_thumbnail(&mut visible, &local, access);
        collect_visible_thumbnail(&mut visible, &cloud, offline);
        collect_visible_thumbnail(&mut visible, &cloud, access);
        assert_eq!(visible, ["local.mp4", "archive.mp4"]);
        assert!(thumbnail_path(&cloud, offline).is_some());
        assert!(thumbnail_path(&cloud, signed_out).is_none());
        let staging = ClipRow {
            cloud_staging: true,
            ..local.clone()
        };
        let conflict = ClipRow {
            metadata_unverified: true,
            ..cloud.clone()
        };
        collect_visible_thumbnail(&mut visible, &staging, access);
        collect_visible_thumbnail(&mut visible, &conflict, access);
        assert_eq!(visible.len(), 2);
        for id in 0..100 {
            let clip = ClipRow {
                id: format!("clip_{id}.mp4"),
                ..local.clone()
            };
            collect_visible_thumbnail(&mut visible, &clip, access);
        }
        assert_eq!(visible.len(), MAX_VISIBLE_THUMBNAILS);
        let failed = ClipRow {
            preview_state: PreviewState::Failed,
            ..cloud.clone()
        };
        assert_eq!(
            thumbnail_placeholder(&failed, access, false),
            "Preview failed"
        );
        assert!(thumbnail_path(&failed, access).is_none());
        assert_eq!(
            thumbnail_placeholder(&cloud, signed_out, false),
            "Connect Drive"
        );
        let loading = ClipRow {
            preview_state: PreviewState::Loading,
            ..cloud
        };
        assert_eq!(thumbnail_placeholder(&loading, access, false), "Loading...");
        assert!(thumbnail_path(&loading, access).is_none());
    }

    #[test]
    fn stale_decode_result_cannot_poison_new_generation() {
        let mut cache = TextureCache::default();
        let path = PathBuf::from("archive.png");
        let (jobs, _incoming) = mpsc::sync_channel::<DecodeJob>(1);
        let (results, ready) = mpsc::channel::<Decoded>();
        cache.worker = Some((jobs, ready));
        cache.pending.insert(path.clone(), 1);
        cache.invalidate(&path);
        cache.pending.insert(path.clone(), 2);
        results
            .send(Decoded {
                path: path.clone(),
                generation: 1,
                image: None,
            })
            .unwrap();
        cache.drain(&egui::Context::default());
        assert_eq!(cache.pending.get(&path), Some(&2));
        assert!(!cache.failed.contains_key(&path));
        cache.retain_paths(&HashSet::new());
        results
            .send(Decoded {
                path: path.clone(),
                generation: 2,
                image: None,
            })
            .unwrap();
        cache.drain(&egui::Context::default());
        assert!(!cache.pending.contains_key(&path));
        assert!(!cache.failed.contains_key(&path));
    }

    #[test]
    fn decoder_disconnect_releases_pending_paths() {
        let mut cache = TextureCache::default();
        let (jobs, _incoming) = mpsc::sync_channel::<DecodeJob>(1);
        let (results, ready) = mpsc::channel::<Decoded>();
        drop(results);
        cache.worker = Some((jobs, ready));
        cache.pending.insert(PathBuf::from("pending.png"), 1);
        cache.drain(&egui::Context::default());
        assert!(cache.pending.is_empty());
        assert!(cache.worker.is_none());
    }

    #[test]
    fn day_rows_preserve_dates_and_sort_order() {
        let a = ClipRow {
            saved_at: 1700000000,
            ..ClipRow::default()
        };
        let b = ClipRow {
            saved_at: 1700000001,
            ..ClipRow::default()
        };
        let c = ClipRow {
            saved_at: 1699827200,
            ..ClipRow::default()
        };
        let clips = [&a, &b, &c];
        let grouped = library_rows(&clips, 4, true);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].0, 0..2);
        assert_eq!(grouped[1].0, 2..3);
        assert!(grouped.iter().all(|(_, d)| d.is_some()));
        assert_eq!(library_rows(&clips, 4, false), vec![(0..3, None)]);
        assert_eq!(library_rows(&clips, 1, true).len(), 3);
    }

    #[test]
    fn cached_title_sort_preserves_unicode_case_and_stable_ties() {
        let make_clip = |id: &str, title: &str| ClipRow {
            id: id.into(),
            title: title.into(),
            ..ClipRow::default()
        };
        let rows = [
            make_clip("b", "Title"),
            make_clip("a", "TITLE"),
            make_clip("same", "\u{0130}"),
            make_clip("same", "i\u{0307}"),
            make_clip("z", "\u{03A9}mega"),
            make_clip("y", "\u{03C9}mega"),
            make_clip("c", "title"),
            make_clip("d", "Stra\u{00DF}e"),
            make_clip("e", "STRA\u{1E9E}E"),
        ];
        let mut baseline: Vec<_> = rows.iter().collect();
        let mut actual = baseline.clone();
        baseline.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        Sort::Name.arrange(&mut actual);
        assert!(baseline
            .iter()
            .zip(actual)
            .all(|(a, b)| std::ptr::eq(*a, b)));
    }

    #[test]
    fn grouping_preserves_exact_local_date_labels_and_column_boundaries() {
        fn reference_day_label(raw: i64) -> String {
            let stamp = if raw.unsigned_abs() > 99_999_999_999 {
                DateTime::<Utc>::from_timestamp_millis(raw)
            } else {
                DateTime::<Utc>::from_timestamp(raw, 0)
            };
            stamp
                .map(|x| x.with_timezone(&Local).format("%A, %b %-d, %Y").to_string())
                .unwrap_or_else(|| "Date unavailable".into())
        }
        /// Keep day boundaries intact; sorting by other properties preserves exact requested order.
        fn reference_library_rows(
            clips: &[&ClipRow],
            columns: usize,
            grouped: bool,
        ) -> Vec<(std::ops::Range<usize>, Option<String>)> {
            let columns = columns.max(1);
            let mut rows = Vec::new();
            let mut start = 0;
            while start < clips.len() {
                let day = grouped.then(|| reference_day_label(clips[start].saved_at));
                let mut end = (start + columns).min(clips.len());
                if let Some(ref d) = day {
                    if let Some(next) =
                        (start + 1..end).find(|i| reference_day_label(clips[*i].saved_at) != *d)
                    {
                        end = next;
                    }
                }
                let heading = day
                    .filter(|d| start == 0 || reference_day_label(clips[start - 1].saved_at) != *d);
                rows.push((start..end, heading));
                start = end;
            }
            rows
        }

        fn grouping_fixture() {
            // Includes date boundaries, seconds vs millis threshold, invalid timestamps,
            // UTC extrema, historical negatives, DST around European transitions, and
            // repeated dates spanning more than one visual row.
            let values = [
                1_700_000_000,
                1_700_000_001,
                1_700_000_002,
                1_700_000_003,
                1_700_000_004,
                1_700_000_005,
                1_700_000_006,
                1_700_000_007,
                1_699_827_200,
                -1,
                -1000,
                -86_400,
                -86_401,
                0,
                1000,
                99_999_999_999,
                100_000_000_000,
                -99_999_999_999,
                -100_000_000_000,
                1_711_846_799,
                1_711_846_800,
                1_711_846_801,
                1_729_990_799_000,
                1_729_990_800_000,
                1_729_990_801_000,
                DateTime::<Utc>::MIN_UTC.timestamp_millis(),
                DateTime::<Utc>::MAX_UTC.timestamp_millis(),
                i64::MAX,
                i64::MIN,
                i64::MAX,
                i64::MIN,
                -86_400,
                0,
            ];
            let rows: Vec<_> = values
                .into_iter()
                .map(|saved_at| ClipRow {
                    saved_at,
                    ..ClipRow::default()
                })
                .collect();
            let mut clips: Vec<_> = rows.iter().collect();
            for columns in 0..=8 {
                for grouped in [false, true] {
                    assert_eq!(
                        library_rows(&clips, columns, grouped),
                        reference_library_rows(&clips, columns, grouped)
                    );
                    assert_eq!(library_rows(&[], columns, grouped), Vec::new());
                }
            }
            clips.reverse();
            for columns in 0..=8 {
                for grouped in [false, true] {
                    assert_eq!(
                        library_rows(&clips, columns, grouped),
                        reference_library_rows(&clips, columns, grouped)
                    );
                }
            }

            // Verify midnight offset math with explicit independent fixed-offset values
            // (including positive/negative half-hour offsets, DST-sized changes, UTC extremes).
            for seconds in [-43_200, -12_600, 0, 3_600, 7_200, 19_800, 50_400] {
                let offset = chrono::FixedOffset::east_opt(seconds).unwrap();
                for raw in [
                    -86_401,
                    -86_400,
                    -1,
                    0,
                    1,
                    86_399,
                    86_400,
                    1_711_846_799,
                    1_711_846_800,
                    DateTime::<Utc>::MIN_UTC.timestamp(),
                    DateTime::<Utc>::MAX_UTC.timestamp(),
                ] {
                    let instant = DateTime::<Utc>::from_timestamp(raw, 0)
                        .unwrap()
                        .with_timezone(&offset);
                    let key = local_day_key(&instant);
                    // Shifted timestamp in UTC is representable except at Chrono's last/first day.
                    let expected = DateTime::<Utc>::from_timestamp(key * 86_400, 0);
                    if let Some(expected) = expected {
                        assert_eq!(
                            instant.format("%A, %b %-d, %Y").to_string(),
                            expected.format("%A, %b %-d, %Y").to_string()
                        );
                    }
                }
                // Equivalent local labels across two nearby timestamps are equal keys.
                let a = DateTime::<Utc>::from_timestamp(-86_401, 0)
                    .unwrap()
                    .with_timezone(&offset);
                let b = DateTime::<Utc>::from_timestamp(-86_400, 0)
                    .unwrap()
                    .with_timezone(&offset);
                assert_eq!(
                    local_day_key(&a) == local_day_key(&b),
                    a.format("%A, %b %-d, %Y").to_string()
                        == b.format("%A, %b %-d, %Y").to_string()
                );
            }
        }

        grouping_fixture();
    }

    #[test]
    fn cached_hover_samples_are_delayed_bounded_and_loop() {
        assert!(sampled_hover_uv(Duration::from_millis(349)).is_none());
        for i in 0..5 {
            let at = HOVER_DWELL + HOVER_FRAME * i;
            let uv = sampled_hover_uv(at).unwrap();
            assert!((uv.min.x - i as f32 / 5.0).abs() < 0.001);
            assert!((uv.max.x - (i + 1) as f32 / 5.0).abs() < 0.001);
        }
        assert_eq!(
            sampled_hover_uv(HOVER_DWELL + HOVER_FRAME * 5),
            sampled_hover_uv(HOVER_DWELL)
        );
    }

    #[test]
    fn library_formats_metadata() {
        assert_eq!(duration_label(29_967), "00:30");
        assert_eq!(position_label(29_967), "00:29");
        assert_eq!(duration_label(0), "—");
        assert_eq!(byte_label(5_242_880), "5.0 MiB");
    }
}

#[cfg(test)]
mod game_filter_tests {
    use super::*;
    #[test]
    fn detail_navigation_uses_visible_library_filters_and_order() {
        let clip = |id: &str, title: &str, game: &str, status, saved_at| ClipRow {
            id: id.into(),
            title: title.into(),
            game_id: game.into(),
            status,
            saved_at,
            ..ClipRow::default()
        };
        let snapshot = Snapshot {
            clips: vec![
                clip("z", "Replay Z", "roblox", ClipStatus::Local, 40),
                clip("a", "Replay A", "roblox", ClipStatus::Local, 10),
                clip(
                    "other-game",
                    "Replay B",
                    "rocket-league",
                    ClipStatus::Local,
                    50,
                ),
                clip(
                    "other-status",
                    "Replay B",
                    "roblox",
                    ClipStatus::Uploaded,
                    60,
                ),
                clip("other-search", "Highlight", "roblox", ClipStatus::Local, 70),
            ],
            ..Snapshot::default()
        };
        let mut view = LibraryView {
            game_filter: "roblox".into(),
            filter: Filter::Local,
            search: "REPLAY".into(),
            sort: Sort::Name,
            ..LibraryView::default()
        };
        let ids = |view: &LibraryView| {
            view.filtered_sorted(&snapshot)
                .iter()
                .map(|clip| clip.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&view), ["a", "z"]);
        view.sort = Sort::Newest;
        assert_eq!(ids(&view), ["z", "a"]);
    }

    #[test]
    fn filter_uses_stable_id_and_supports_archived_clips() {
        let archived = ClipRow::default();
        assert_eq!(game_label(&archived), "Uncategorized");
        assert!(matches_game(&archived, "uncategorized"));
        let tagged = ClipRow {
            game_id: "roblox".into(),
            game_title: "Roblox".into(),
            ..ClipRow::default()
        };
        assert!(matches_game(&tagged, ""));
        assert!(matches_game(&tagged, "roblox"));
        assert!(!matches_game(&tagged, "rocket-league"));
    }
}
