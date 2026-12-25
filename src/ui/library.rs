//! Responsive, virtualized clip library. Thumbnail decoding never runs on the render thread.
use super::theme;
use crate::ui_model::{ClipRow, ClipStatus, Snapshot, UiCommand};
use chrono::{DateTime, Local, Utc};
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Rect, Response, RichText, Sense, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Ui,
};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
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

#[derive(Default)]
pub struct LibraryView {
    search: String,
    manual_game_title: String,
    game_filter: String,
    filter: Filter,
    sort: Sort,
    list: bool,
    cache: TextureCache,
    layout_epoch: u64,
    requested: HashMap<String, Instant>,
    next_request: Option<Instant>,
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
    ) -> (Option<String>, bool) {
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
            let now = Instant::now();
            self.requested.retain(|_, until| *until > now);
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
                        if clip.local && !clip.cloud_staging && clip.thumbnail.is_none() && !self.requested.contains_key(&clip.id)
                            && self.next_request.is_none_or(|due| now >= due) {
                            if tx.send(UiCommand::PrepareThumbnail(clip.id.clone())).is_ok() {
                                self.requested.insert(clip.id.clone(), now + Duration::from_secs(60));
                            }
                            self.next_request = Some(now + Duration::from_millis(150));
                        }
                        let texture = self.cache.get(clip.thumbnail.as_deref(), ui.ctx());
                        if list_tile(ui, clip, texture, ui.available_width()).clicked() {
                            selected = Some(clip.id.clone());
                        }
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
    ) -> Option<String> {
        self.cache.drain(ui.ctx());
        let now = Instant::now();
        self.requested.retain(|_, retry| *retry > now);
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
                                if clip.local
                                    && !clip.cloud_staging
                                    && clip.thumbnail.is_none()
                                    && !self.requested.contains_key(&clip.id)
                                {
                                    let due = self.next_request.unwrap_or(now);
                                    if now >= due {
                                        if tx
                                            .send(UiCommand::PrepareThumbnail(clip.id.clone()))
                                            .is_ok()
                                        {
                                            self.requested.insert(
                                                clip.id.clone(),
                                                now + Duration::from_secs(60),
                                            );
                                        }
                                        self.next_request = Some(now + Duration::from_millis(150));
                                    } else {
                                        ui.ctx().request_repaint_after(due - now);
                                    }
                                }
                                let tex = self.cache.get(clip.thumbnail.as_deref(), ui.ctx());
                                let response = if self.list {
                                    list_tile(ui, clip, tex, tile_width)
                                } else {
                                    grid_tile(ui, clip, tex, tile_width, photo_height)
                                };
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
                                    if clip.drive_link.is_some()
                                        && ui.button("Copy Drive link").clicked()
                                    {
                                        send(tx, UiCommand::CopyClipLink(clip.id.clone()));
                                        ui.close();
                                    }
                                });
                                response.on_hover_text(format!(
                                    "{} · {}",
                                    clip.title,
                                    status_display(clip).0
                                ));
                            });
                        }
                    });
                }
            });
        picked
    }
}

fn day_label(raw: i64) -> String {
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
fn library_rows(
    clips: &[&ClipRow],
    columns: usize,
    grouped: bool,
) -> Vec<(std::ops::Range<usize>, Option<String>)> {
    let columns = columns.max(1);
    let mut rows = Vec::new();
    let mut start = 0;
    while start < clips.len() {
        let day = grouped.then(|| day_label(clips[start].saved_at));
        let mut end = (start + columns).min(clips.len());
        if let Some(ref d) = day {
            if let Some(next) = (start + 1..end).find(|i| day_label(clips[*i].saved_at) != *d) {
                end = next;
            }
        }
        let heading = day.filter(|d| start == 0 || day_label(clips[start - 1].saved_at) != *d);
        rows.push((start..end, heading));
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

fn grid_tile(
    ui: &mut Ui,
    clip: &ClipRow,
    texture: Option<TextureHandle>,
    width: f32,
    photo_height: f32,
) -> Response {
    let (outer, response) = tile(ui, clip, vec2(width, photo_height + 65.));
    let painter = ui.painter_at(outer);
    let image = Rect::from_min_size(
        outer.min + vec2(1., 1.),
        vec2((width - 2.).max(1.), photo_height - 1.),
    );
    paint_texture(&painter, image, texture.as_ref(), full_uv(), "No preview");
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

fn list_tile(ui: &mut Ui, clip: &ClipRow, texture: Option<TextureHandle>, width: f32) -> Response {
    let (outer, response) = tile(ui, clip, vec2(width, ROW_HEIGHT));
    let painter = ui.painter_at(outer);
    let image = Rect::from_min_size(
        outer.min + vec2(8.0, 8.0),
        vec2(106.0_f32.min(width * 0.32), 60.0),
    );
    paint_texture(&painter, image, texture.as_ref(), full_uv(), "No preview");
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
        painter.text(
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
    pending: HashSet<PathBuf>,
    textures: HashMap<PathBuf, (TextureHandle, u64)>,
    failed: HashMap<PathBuf, Instant>,
    tick: u64,
    texture_bytes: usize,
}

struct DecodeJob {
    path: PathBuf,
    repaint: egui::Context,
}

struct Decoded {
    path: PathBuf,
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
        if self.pending.contains(path) || self.failed.contains_key(path) {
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
                repaint: ctx.clone(),
            })
            .is_ok()
        {
            self.pending.insert(path);
        }
        None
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
    if !metadata.file_type().is_file() || metadata.len() > MAX_BYTES {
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
    fn decoder_disconnect_releases_pending_paths() {
        let mut cache = TextureCache::default();
        let (jobs, _incoming) = mpsc::sync_channel::<DecodeJob>(1);
        let (results, ready) = mpsc::channel::<Decoded>();
        drop(results);
        cache.worker = Some((jobs, ready));
        cache.pending.insert(PathBuf::from("pending.png"));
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
