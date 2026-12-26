//! Clip detail view. The timeline shows cached real video frames; playback uses the Windows player.
use super::library::{
    byte_label, collect_visible_thumbnail, date_label, duration_label, full_uv, game_label,
    paint_texture, position_label, send, status_display, thumbnail_eligible, thumbnail_failed,
    thumbnail_path, thumbnail_placeholder, timeline_path, PreviewAccess, TextureCache, ACTIVE,
    BORDER, GOLD, INK, MUTED, PANEL,
};
use super::theme;
use crate::ui_model::{ClipRow, ClipStatus, UiCommand};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, Rect, RichText, Sense, Stroke, StrokeKind, Ui,
};
use std::time::{Duration, Instant};
use std::{collections::HashSet, path::Path, sync::mpsc::Sender};

const SHEET_FRAMES: usize = 5;

#[derive(Default)]
pub struct ClipViewer {
    selected: Option<String>,
    scrub: f64,
    cache: TextureCache,
    dialog: Option<Dialog>,
    preview_requested_at: Option<Instant>,
}

enum Dialog {
    Rename(String),
    Delete,
    Trim { start_ms: u64, end_ms: u64 },
    Export,
}

impl ClipViewer {
    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        clip: &ClipRow,
        drive_ready: bool,
        access: PreviewAccess,
        tx: &Sender<UiCommand>,
        visible: &mut Vec<String>,
    ) -> bool {
        if self.selected.as_deref() != Some(&clip.id) {
            self.select(clip);
        }
        self.cache.drain(ui.ctx());
        if self.preview_requested_at.is_none()
            && clip.local
            && !clip.cloud_staging
            && !clip.metadata_unverified
            && clip.contact_sheet.is_none()
        {
            self.request_preview(clip, tx);
        }
        let mut back = false;
        ui.horizontal(|ui| {
            if ui.button("‹  Library").clicked() {
                back = true;
            }
            ui.add_space(6.0);
            let (label, color) = status_display(clip);
            ui.label(
                RichText::new(label)
                    .color(theme::status_text(color))
                    .small()
                    .strong(),
            );
        });
        if self.dialog.is_none() && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            back = true;
        }
        if back {
            self.selected = None;
            self.dialog = None;
            return false;
        }
        ui.add_space(4.0);

        let path = thumbnail_path(clip, access);
        let thumb = self.cache.get(path, ui.ctx());
        let cache_failed = self.cache.failed_for(path);
        // Only a verified, ordinary local clip may show the sampled timeline.
        // Archived clips use a Drive-provided still and play in the browser.
        let sheet = self.cache.get(timeline_path(clip), ui.ctx());
        let scroll = egui::ScrollArea::vertical()
            .id_salt(("clip-details", &clip.id))
            .auto_shrink([false, false]);
        scroll.show(ui, |ui| {
            ui.label(
                RichText::new(&clip.title)
                    .color(theme::tone(INK))
                    .size(22.0)
                    .strong(),
            );
            ui.add_space(5.0);
            ui.label(
                RichText::new(format!(
                    "{}  ·  {}",
                    date_label(clip.saved_at, true),
                    if clip.cloud_staging {
                        "Temporary staging · kept until Drive verification"
                    } else if clip.local {
                        "Local file available"
                    } else if clip.drive_link.is_some() {
                        "Cloud only - watch in Google Drive"
                    } else {
                        "No local file"
                    }
                ))
                .color(theme::tone(MUTED)),
            );
            ui.add_space(7.0);
            if clip.metadata_unverified {
                ui.label(RichText::new("Metadata or Drive history is unverified. Local playback is available, but editing, uploading and deletion are blocked to keep both copies. Check the original file and use a unique local filename before uploading.").color(theme::warning_text()));
                ui.add_space(7.0);
            }
            let width = ui.available_width();
            if width >= 740.0 {
                ui.horizontal_top(|ui| {
                    let facts = (width * 0.30).clamp(222.0, 340.0);
                    let media = (width - facts - 28.0).max(0.0);
                    ui.vertical(|ui| {
                        ui.set_width(media);
                        ui.set_max_width(media);
                        self.preview(ui, clip, access, tx, thumb.as_ref(), sheet.as_ref(), cache_failed, visible);
                        ui.add_space(7.);
                        self.actions(ui, clip, drive_ready, tx);
                    });
                    ui.add_space(13.0);
                    ui.vertical(|ui| {
                        ui.set_width(facts);
                        ui.set_max_width(facts);
                        metadata(ui, clip);
                    });
                });
            } else {
                self.preview(ui, clip, access, tx, thumb.as_ref(), sheet.as_ref(), cache_failed, visible);
                ui.add_space(7.);
                self.actions(ui, clip, drive_ready, tx);
                ui.add_space(10.0);
                metadata(ui, clip);
            }
            ui.add_space(12.0);
        });

        if clip.metadata_unverified {
            self.dialog = None;
        }
        if let Some(dialog) = self.dialog.take() {
            self.dialog = draw_dialog(ui.ctx(), clip, tx, dialog);
        }
        true
    }

    pub(super) fn clear_previews(&mut self) {
        self.cache = TextureCache::default();
    }

    pub(super) fn retain_preview_paths(&mut self, allowed: &HashSet<&Path>) {
        self.cache.retain_paths(allowed);
    }

    fn select(&mut self, clip: &ClipRow) {
        self.selected = Some(clip.id.clone());
        self.scrub = 0.0;
        self.dialog = None;
        self.preview_requested_at = None;
    }

    fn request_preview(&mut self, clip: &ClipRow, tx: &Sender<UiCommand>) {
        send(tx, UiCommand::PreparePreview(clip.id.clone()));
        self.preview_requested_at = Some(Instant::now());
    }

    fn preview(
        &mut self,
        ui: &mut Ui,
        clip: &ClipRow,
        access: PreviewAccess,
        tx: &Sender<UiCommand>,
        thumb: Option<&egui::TextureHandle>,
        sheet: Option<&egui::TextureHandle>,
        cache_failed: bool,
        visible: &mut Vec<String>,
    ) {
        let playable = clip.local || clip.drive_link.is_some();
        let width = ui.available_width().max(1.0);
        let height_cap = (ui.ctx().content_rect().height() - 440.).clamp(170., 445.);
        let height = (width * 9.0 / 16.0).clamp(170.0, height_cap);
        let (preview, response) = ui.allocate_exact_size(
            vec2(width, height),
            if playable {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        if ui.is_rect_visible(preview) {
            collect_visible_thumbnail(visible, clip, access);
        }
        let painter = ui.painter_at(preview);
        let (texture, uv) = if sheet.is_some() {
            (sheet, frame_uv(self.scrub))
        } else {
            (thumb, full_uv())
        };
        let still_waiting = self
            .preview_requested_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(15));
        let empty = if clip.local && still_waiting && !thumbnail_failed(clip, cache_failed) {
            "Loading clip preview..."
        } else {
            thumbnail_placeholder(clip, access, cache_failed)
        };
        paint_texture(&painter, preview, texture, uv, empty);
        painter.rect_stroke(
            preview,
            6,
            Stroke::new(1.0_f32, theme::surface(BORDER)),
            StrokeKind::Inside,
        );

        if playable {
            let at = if texture.is_some() {
                preview.center()
            } else {
                preview.center() - vec2(0.0, 44.0)
            };
            let radius = if response.hovered() { 27.0 } else { 23.0 };
            painter.circle_filled(at, radius, Color32::from_rgba_unmultiplied(13, 14, 18, 220));
            painter.circle_stroke(
                at,
                radius,
                Stroke::new(
                    1.0_f32,
                    if response.hovered() {
                        theme::tone(GOLD)
                    } else {
                        Color32::WHITE
                    },
                ),
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    at + vec2(-5.0, -8.0),
                    at + vec2(9.0, 0.0),
                    at + vec2(-5.0, 8.0),
                ],
                if response.hovered() {
                    theme::tone(GOLD)
                } else {
                    Color32::WHITE
                },
                Stroke::NONE,
            ));
            response.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    true,
                    if clip.local {
                        "Open RustyClip native player"
                    } else {
                        "Open clip in Google Drive"
                    },
                )
            });
            if response.clicked() {
                let action = if clip.local {
                    UiCommand::PlayInApp(clip.id.clone())
                } else {
                    UiCommand::OpenClipDrive(clip.id.clone())
                };
                send(tx, action);
            }
            response.on_hover_text(if clip.local {
                "Open RustyClip player"
            } else {
                "Watch in Google Drive"
            });
        }

        ui.add_space(8.0);
        if !clip.local {
            ui.label(
                RichText::new(if thumb.is_some() {
                    "Google Drive still image. Use Play in Drive for full video and audio."
                } else if thumbnail_failed(clip, cache_failed) && thumbnail_eligible(clip, access) {
                    "Drive thumbnail could not be loaded. Retry the thumbnail or play in Drive."
                } else if thumbnail_eligible(clip, access) {
                    "A Drive thumbnail is being prepared. No video is downloaded."
                } else if clip.drive_link.is_some() && !clip.metadata_unverified {
                    "Connect Google Drive to load a cloud thumbnail."
                } else {
                    "No verified Drive thumbnail is available for this clip."
                })
                .small()
                .color(theme::tone(MUTED)),
            );
        }
        if thumbnail_eligible(clip, access) && thumbnail_failed(clip, cache_failed) {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Thumbnail unavailable.")
                        .small()
                        .color(theme::warning_text()),
                );
                if ui.small_button("Retry thumbnail").clicked()
                    && tx.send(UiCommand::RetryThumbnail(clip.id.clone())).is_ok()
                {
                    if let Some(path) = clip.thumbnail.as_deref() {
                        self.cache.invalidate(path);
                    }
                }
            });
        }
        if clip.local && !clip.cloud_staging && sheet.is_none() {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(if clip.contact_sheet.is_some() {
                        "Loading timeline preview…"
                    } else if still_waiting {
                        "Timeline preview is being prepared."
                    } else {
                        "Timeline preview is not available."
                    })
                    .small()
                    .color(theme::tone(MUTED)),
                );
                if !clip.metadata_unverified && ui.small_button("Refresh preview").clicked() {
                    self.request_preview(clip, tx);
                }
            });
        }
        let time_line = format!(
            "{} / {}",
            if self.scrub >= 1.0 {
                duration_label(clip.duration_ms)
            } else {
                position_label((clip.duration_ms as f64 * self.scrub) as u64)
            },
            duration_label(clip.duration_ms),
        );
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if sheet.is_some() {
                    "Scrub preview"
                } else {
                    "Timeline"
                })
                .small()
                .color(theme::tone(MUTED)),
            );
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(time_line)
                        .monospace()
                        .small()
                        .color(theme::tone(INK)),
                );
            });
        });
        if let Some(sheet) = sheet {
            let strip_h = (width * 9.0 / (16.0 * SHEET_FRAMES as f32)).clamp(31.0, 64.0);
            let (strip, response) =
                ui.allocate_exact_size(vec2(width, strip_h), Sense::click_and_drag());
            let painter = ui.painter_at(strip);
            paint_texture(&painter, strip, Some(sheet), full_uv(), "");
            // Match the exact fitted texture rectangle used by paint_texture, not its letterbox.
            let image = fit_sheet_rect(strip, sheet.size_vec2());
            let segment = image.width() / SHEET_FRAMES as f32;
            let chosen = frame_index(self.scrub);
            let edge = Rect::from_min_size(
                pos2(image.left() + chosen as f32 * segment, image.top()),
                vec2(segment, image.height()),
            );
            painter.rect_stroke(
                edge,
                2,
                Stroke::new(2.0_f32, theme::tone(GOLD)),
                StrokeKind::Inside,
            );
            if let Some(pos) = response.interact_pointer_pos() {
                if (response.clicked() && image.contains(pos)) || response.dragged() {
                    self.scrub = sheet_position(image, pos.x);
                }
            }
            let slider = egui::Slider::new(&mut self.scrub, 0.0..=1.0).show_value(false);
            ui.scope(|ui| {
                ui.spacing_mut().slider_width = width;
                ui.add(slider)
                    .on_hover_text("Move through five sampled frames");
            });
            ui.label(
                RichText::new("Five video frames · use Play for full motion and audio")
                    .small()
                    .color(theme::tone(MUTED)),
            );
        }
    }

    fn actions(&mut self, ui: &mut Ui, clip: &ClipRow, drive_ready: bool, tx: &Sender<UiCommand>) {
        ui.horizontal_wrapped(|ui| {
            if clip.local
                && ui
                    .add(
                        egui::Button::new(
                            RichText::new("Play clip")
                                .strong()
                                .color(theme::primary_ink()),
                        )
                        .fill(theme::primary_fill(0.4)),
                    )
                    .clicked()
            {
                send(tx, UiCommand::PlayInApp(clip.id.clone()));
            }
            if clip.local {
                if ui.button("Play in Windows").clicked() {
                    send(tx, UiCommand::PlayClip(clip.id.clone()));
                }
                if ui.button("Open file location").clicked() {
                    send(tx, UiCommand::OpenClipLocation(clip.id.clone()));
                }
                if clip.metadata_unverified {
                    return;
                }
                if ui
                    .button("Export MP4")
                    .on_hover_text("Creates a separate local copy on request")
                    .clicked()
                {
                    self.dialog = Some(Dialog::Export);
                }
                if ui
                    .add_enabled(clip.duration_ms >= 500, egui::Button::new("Trim"))
                    .on_disabled_hover_text("Wait until video duration is available")
                    .on_hover_text("Creates a separate local trimmed copy on request")
                    .clicked()
                {
                    self.dialog = Some(Dialog::Trim {
                        start_ms: 0,
                        end_ms: clip.duration_ms.min(300_000),
                    });
                }
            }
            if clip.drive_link.is_some() {
                let open = if clip.local {
                    ui.button("Open in Drive")
                } else {
                    ui.add(
                        egui::Button::new(
                            RichText::new("Play in Drive")
                                .strong()
                                .color(theme::primary_ink()),
                        )
                        .fill(theme::primary_fill(0.4)),
                    )
                };
                if open.clicked() {
                    send(tx, UiCommand::OpenClipDrive(clip.id.clone()));
                }
                if ui.add(theme::cta_button("Copy link")).clicked() {
                    send(tx, UiCommand::CopyClipLink(clip.id.clone()));
                }
            }
            if clip.local && matches!(&clip.status, ClipStatus::Local | ClipStatus::Failed) {
                let name = if matches!(&clip.status, ClipStatus::Failed) {
                    "Retry upload"
                } else {
                    "Upload to Drive"
                };
                if ui
                    .add_enabled(drive_ready, egui::Button::new(name))
                    .on_disabled_hover_text(
                        "Connect Google Drive and choose an upload folder first",
                    )
                    .on_hover_text("Uses the configured Drive folder and sharing settings")
                    .clicked()
                {
                    send(tx, UiCommand::QueueClip(clip.id.clone()));
                }
            }
            if ui.button("Rename").clicked() {
                self.dialog = Some(Dialog::Rename(clip.title.clone()));
            }
            if clip.local {
                let response = ui.add_enabled(
                    can_remove_local(clip),
                    egui::Button::new(
                        RichText::new("Delete local copy").color(theme::warning_text()),
                    ),
                );
                if response.clicked() {
                    self.dialog = Some(Dialog::Delete);
                }
                response.on_disabled_hover_text(
                    "Resolve the queued or failed upload before deleting the local file.",
                );
            }
        });
    }
}

fn metadata(ui: &mut Ui, clip: &ClipRow) {
    theme::flat_card()
        .fill(theme::detail_surface())
        .corner_radius(8)
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new("Recording info")
                    .strong()
                    .size(16.0)
                    .color(theme::tone(INK)),
            );
            ui.add_space(6.0);
            field(ui, "Game", game_label(clip));
            field(ui, "Duration", &duration_label(clip.duration_ms));
            let resolution = if clip.width > 0 && clip.height > 0 {
                format!("{} × {}", clip.width, clip.height)
            } else {
                "—".into()
            };
            field(ui, "Resolution", &resolution);
            let fps = if clip.fps.is_finite() && clip.fps > 0.0 {
                if clip.fps.fract().abs() < 0.01 {
                    format!("{:.0} fps", clip.fps)
                } else {
                    format!("{:.2} fps", clip.fps)
                }
            } else {
                "—".into()
            };
            field(ui, "Frame rate", &fps);
            let codec = match clip.codec.to_ascii_lowercase().as_str() {
                "h264" | "h264_nvenc" | "avc1" => "H.264 / AVC".into(),
                "hevc" | "hevc_nvenc" | "hvc1" => "H.265 / HEVC".into(),
                _ if clip.codec.trim().is_empty() => "—".into(),
                _ => clip.codec.to_ascii_uppercase(),
            };
            field(ui, "Codec", &codec);
            field(
                ui,
                "Capture audio setting",
                if clip.audio_mode.trim().is_empty() {
                    "Unknown / older clip"
                } else {
                    &clip.audio_mode
                },
            );
            match &clip.audio_tracks {
                None => field(ui, "Actual audio streams", "Not inspected yet"),
                Some(tracks) if tracks.is_empty() => {
                    field(ui, "Actual audio streams", "No audio track")
                }
                Some(tracks) => {
                    let label = format!(
                        "{} embedded track{}",
                        tracks.len(),
                        if tracks.len() == 1 { "" } else { "s" }
                    );
                    field(ui, "Actual audio streams", &label);
                    for track in tracks {
                        let format = format!(
                            "{}{}{}",
                            if track.codec.is_empty() {
                                "Unknown codec".to_owned()
                            } else {
                                track.codec.to_ascii_uppercase()
                            },
                            if track.channels > 0 {
                                format!(" · {} ch", track.channels)
                            } else {
                                String::new()
                            },
                            if track.sample_rate > 0 {
                                format!(" · {} Hz", track.sample_rate)
                            } else {
                                String::new()
                            }
                        );
                        field(ui, &track.name, &format);
                    }
                }
            }
            field(ui, "File size", &byte_label(clip.bytes));
            field(ui, "Saved", &date_label(clip.saved_at, true));
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);
            field(
                ui,
                "Drive folder",
                if clip.folder.is_empty() {
                    "Not assigned"
                } else {
                    &clip.folder
                },
            );
            field(
                ui,
                "Local copy",
                if clip.local {
                    "On this PC"
                } else {
                    "Unavailable"
                },
            );
            let (label, color) = status_display(clip);
            ui.label(
                RichText::new(label)
                    .color(theme::status_text(color))
                    .small()
                    .strong(),
            );
        });
}

fn field(ui: &mut Ui, name: &str, value: &str) {
    ui.label(RichText::new(name).small().color(theme::tone(MUTED)));
    ui.label(RichText::new(value).color(theme::tone(INK)));
    ui.add_space(5.0);
}

fn can_remove_local(clip: &ClipRow) -> bool {
    clip.local
        && !clip.metadata_unverified
        && matches!(&clip.status, ClipStatus::Local | ClipStatus::Uploaded)
}

fn draw_dialog(
    ctx: &egui::Context,
    clip: &ClipRow,
    tx: &Sender<UiCommand>,
    mut dialog: Dialog,
) -> Option<Dialog> {
    let mut done = false;
    let response = egui::Modal::new(egui::Id::new(("clip-action", &clip.id))).show(ctx, |ui| {
        ui.set_min_width(290.0);
        ui.set_max_width(380.0);
        match &mut dialog {
            Dialog::Rename(title) => {
                ui.label(RichText::new("Rename clip").strong().size(19.0).color(theme::tone(INK)));
                ui.label(RichText::new("This changes the library title, not the file on disk or in Drive.").color(theme::tone(MUTED)));
                ui.add_space(8.0);
                let edit = ui.add(egui::TextEdit::singleline(title).char_limit(120).desired_width(340.0));
                if ui.memory(|mem| mem.focused().is_none()) { edit.request_focus(); }
                let new_title = title.trim();
                let valid = !new_title.is_empty() && !new_title.chars().any(|ch| ch.is_control())
                    && new_title != clip.title;
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() { done = true; }
                    let action = ui.add_enabled(
                        valid,
                        egui::Button::new(RichText::new("Save title").strong().color(theme::tone(PANEL))).fill(theme::primary_fill(0.4)),
                    );
                    if action.clicked() || (valid && edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                        send(tx, UiCommand::RenameClip { id: clip.id.clone(), title: new_title.into() });
                        done = true;
                    }
                });
            }
            Dialog::Export => {
                ui.label(RichText::new("Export MP4").strong().size(19.0));
                ui.label("Save a standalone copy to the Exports subfolder inside your clips directory. The original will stay in your library.");
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() { done = true; }
                    if ui.button("Export copy").clicked() {
                        send(tx, UiCommand::ExportClip(clip.id.clone()));
                        done = true;
                    }
                });
            }
            Dialog::Trim { start_ms, end_ms } => {
                ui.label(RichText::new("Trim clip").strong().size(19.0));
                ui.label("Choose a start and end time. The trimmed video will be a new local library clip; the original stays unchanged.");
                let mut start = *start_ms as f64 / 1000.;
                let mut end = *end_ms as f64 / 1000.;
                let total = clip.duration_ms as f64 / 1000.;
                ui.add(egui::Slider::new(&mut start, 0.0..=total).text("Start (s)").fixed_decimals(2));
                ui.add(egui::Slider::new(&mut end, 0.0..=total).text("End (s)").fixed_decimals(2));
                *start_ms = (start * 1000.).round() as u64;
                *end_ms = ((end * 1000.).round() as u64).min(clip.duration_ms);
                let length = end_ms.saturating_sub(*start_ms);
                ui.label(format!("New clip: {:.2} seconds", length as f64 / 1000.));
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() { done = true; }
                    if ui.add_enabled((500..=300_000).contains(&length), egui::Button::new("Save trimmed copy")).clicked() {
                        send(tx, UiCommand::TrimClip { id: clip.id.clone(), start_ms: *start_ms, end_ms: *end_ms });
                        done = true;
                    }
                });
            }
            Dialog::Delete => {
                ui.label(RichText::new("Delete the local copy?").strong().size(19.0).color(theme::tone(INK)));
                ui.label(RichText::new(&clip.title).color(theme::tone(INK)));
                ui.add_space(4.0);
                let hint = if clip.drive_link.is_some() || matches!(&clip.status, ClipStatus::Uploaded) {
                    "The file will be removed from this PC. Its Google Drive copy and link will stay available."
                } else {
                    "This removes the file from this PC. The library has no confirmed share link for this clip."
                };
                ui.label(RichText::new(hint).color(theme::tone(MUTED)));
                ui.label(RichText::new("Windows will attempt the Recycle Bin; cancel any permanent-delete warning unless you intend to permanently remove the file.").small().color(theme::tone(MUTED)));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() { done = true; }
                    let delete = ui.add_enabled(
                        can_remove_local(clip),
                        egui::Button::new(RichText::new("Delete local copy").strong().color(theme::warning_text())).fill(theme::tone(ACTIVE)),
                    );
                    if delete.clicked() {
                        send(tx, UiCommand::DeleteClip(clip.id.clone()));
                        done = true;
                    }
                });
            }
        }
    });
    if done || response.should_close() {
        None
    } else {
        Some(dialog)
    }
}

fn fit_sheet_rect(container: Rect, native: egui::Vec2) -> Rect {
    if native.x <= 0.0 || native.y <= 0.0 || container.width() <= 0.0 || container.height() <= 0.0 {
        return Rect::from_center_size(container.center(), egui::Vec2::ZERO);
    }
    let scale = (container.width() / native.x).min(container.height() / native.y);
    Rect::from_center_size(container.center(), native * scale)
}

fn sheet_position(rect: Rect, x: f32) -> f64 {
    if !x.is_finite() || rect.width() <= 0.0 {
        return 0.0;
    }
    let ratio = ((x - rect.left()) / rect.width()).clamp(0.0, 1.0);
    let slot = ((ratio * SHEET_FRAMES as f32).floor() as usize).min(SHEET_FRAMES - 1);
    slot as f64 / (SHEET_FRAMES - 1) as f64
}
fn frame_index(ratio: f64) -> usize {
    if !ratio.is_finite() {
        return 0;
    }
    (ratio.clamp(0.0, 1.0) * (SHEET_FRAMES - 1) as f64).round() as usize
}

fn frame_uv(ratio: f64) -> Rect {
    let slot = 1.0 / SHEET_FRAMES as f32;
    let lo = frame_index(ratio) as f32 * slot;
    Rect::from_min_max(pos2(lo, 0.0), pos2(lo + slot, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delete_local_copy_matches_pending_upload_guard() {
        let mut clip = ClipRow {
            local: true,
            ..Default::default()
        };
        for status in [
            ClipStatus::Queued,
            ClipStatus::Uploading,
            ClipStatus::Failed,
        ] {
            clip.status = status;
            assert!(!can_remove_local(&clip));
        }
        for status in [ClipStatus::Local, ClipStatus::Uploaded] {
            clip.status = status;
            assert!(can_remove_local(&clip));
        }
        clip.metadata_unverified = true;
        assert!(!can_remove_local(&clip));
        assert_eq!(status_display(&clip).0, "History unverified");
        clip.metadata_unverified = false;
        clip.local = false;
        assert!(!can_remove_local(&clip));
    }
    #[test]
    fn letterboxed_sheet_uses_real_frame_hitboxes() {
        let strip = Rect::from_min_size(pos2(0.0, 0.0), vec2(1066.0, 64.0));
        let image = fit_sheet_rect(strip, vec2(1600.0, 180.0));
        assert!(image.left() > 200.0 && image.right() < 870.0);
        for frame in 0..SHEET_FRAMES {
            let x = image.left() + (frame as f32 + 0.5) * image.width() / SHEET_FRAMES as f32;
            assert_eq!(frame_index(sheet_position(image, x)), frame);
        }
        assert_eq!(
            frame_index(sheet_position(image, image.left() + 0.19 * image.width())),
            0
        );
        assert_eq!(frame_index(sheet_position(image, image.right())), 4);
        assert_eq!(frame_index(sheet_position(image, image.right() + 10.0)), 4);
    }
    #[test]
    fn scrub_stays_inside_five_frame_sheet() {
        assert_eq!(frame_index(-1.0), 0);
        assert_eq!(frame_index(0.5), 2);
        assert_eq!(frame_index(1.0), 4);
        assert_eq!(frame_index(f64::NAN), 0);
        assert_eq!(frame_uv(1.0).right(), 1.0);
    }
}
