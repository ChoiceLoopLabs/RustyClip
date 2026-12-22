use super::theme::{self, Icon, AMBER, BORDER, CARD, HOVER, MUTED, SIDEBAR, TEXT};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Layout, Rect, RichText, Sense,
    Stroke, StrokeKind, TextureHandle,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Home,
    Library,
    Games,
    Uploads,
    Settings,
    Drive,
}

pub const WIDTH: f32 = 210.;
pub const COMPACT: f32 = 69.;

pub fn show(
    ctx: &egui::Context,
    route: &mut Route,
    drive_name: &str,
    connected: bool,
    compact: bool,
    ready: bool,
    hotkey: &str,
    tx: &std::sync::mpsc::Sender<crate::ui_model::UiCommand>,
    snapshot: &crate::ui_model::Snapshot,
    artwork: Option<&TextureHandle>,
    game_icon: Option<&TextureHandle>,
) -> bool {
    let mut open_audio = false;
    egui::SidePanel::left("rimfall-navigation")
        .resizable(false)
        .exact_width(if compact { COMPACT } else { WIDTH })
        .frame(
            egui::Frame::new()
                .fill(theme::surface(SIDEBAR))
                .inner_margin(egui::Margin::symmetric(12, 14)),
        )
        .show(ctx, |ui| {
            let outer = ui.max_rect();
            ui.painter().vline(
                outer.right() + 11.,
                outer.y_range().expand(14.),
                Stroke::new(1.0f32, theme::surface(BORDER)),
            );
            let short = ui.available_height() < 570.;
            now_playing(ui, snapshot, artwork, game_icon, compact, short, tx);
            ui.add_space(5.);
            if !compact {
                ui.add_space(3.);
                if super::clip_button(ui, ready, hotkey).clicked() && ready {
                    let _ = tx.send(crate::ui_model::UiCommand::Clip);
                }
                ui.add_space(if short { 4. } else { 12. });
            }
            for (dest, icon, name) in [
                (Route::Home, Icon::Home, "Home"),
                (Route::Library, Icon::Library, "Clip Library"),
                (Route::Games, Icon::Gamepad, "Games"),
                (Route::Uploads, Icon::Uploads, "Uploads"),
                (Route::Drive, Icon::Folder, "Drive Folders"),
                (Route::Settings, Icon::Settings, "Settings"),
            ] {
                if nav(ui, name, icon, *route == dest, compact, short).clicked() {
                    *route = dest;
                }
                ui.add_space(2.);
            }
            // Keep the five navigation routes accessible even in a short window.
            let free = ui.available_height();
            if free >= (if compact { 42. } else { 98. }) {
                let both = !compact && free >= 239.;
                if both {
                    ui.add_space((free - 239.).max(3.));
                }
                if audio_capture(ui, snapshot, compact) {
                    *route = Route::Settings;
                    open_audio = true;
                }
                if both {
                    ui.add_space(6.);
                }
            }
            if !compact && ui.available_height() >= 124. {
                ui.add_space((ui.available_height() - 124.).max(2.));
                egui::Frame::new()
                    .fill(theme::surface(CARD))
                    .stroke(Stroke::new(1.0f32, theme::surface(BORDER)))
                    .corner_radius(14_u8)
                    .inner_margin(egui::Margin::same(11))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.with_layout(Layout::top_down(Align::Min), |ui| {
                            ui.horizontal(|ui| {
                                let (mark, _) =
                                    ui.allocate_exact_size(vec2(17., 17.), Sense::hover());
                                theme::icon(
                                    ui.painter(),
                                    Icon::Folder,
                                    mark,
                                    if connected {
                                        theme::tone(AMBER)
                                    } else {
                                        theme::tone(MUTED)
                                    },
                                );
                                ui.label(
                                    RichText::new("Drive destination")
                                        .size(11.5)
                                        .color(theme::tone(MUTED)),
                                );
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if drive_name.trim().is_empty() {
                                        if connected {
                                            "No folder selected"
                                        } else {
                                            "Local storage"
                                        }
                                    } else {
                                        drive_name
                                    })
                                    .color(theme::tone(TEXT))
                                    .size(13.5)
                                    .strong(),
                                )
                                .truncate(),
                            )
                            .on_hover_text(drive_name);
                            ui.add_space(2.);
                            let label = if connected {
                                "Change folder"
                            } else {
                                "Connect or select"
                            };
                            if ui
                                .add_sized([ui.available_width(), 30.], theme::secondary(label))
                                .clicked()
                            {
                                *route = Route::Drive;
                            }
                        });
                    });
            }
        });
    open_audio
}

fn cover_uv(size: egui::Vec2, target: egui::Vec2) -> Rect {
    if size.x <= 0. || size.y <= 0. || target.x <= 0. || target.y <= 0. {
        return Rect::from_min_max(pos2(0., 0.), pos2(1., 1.));
    }
    let source_aspect = size.x / size.y;
    let target_aspect = target.x / target.y;
    let uv_size = if source_aspect > target_aspect {
        vec2(target_aspect / source_aspect, 1.)
    } else {
        vec2(1., source_aspect / target_aspect)
    };
    Rect::from_center_size(pos2(0.5, 0.5), uv_size)
}

const ART_FADE_SECONDS: f64 = 0.18;

/// The prior image survives cache eviction only for the small transition window.
/// Keep at most two texture handles; repeated frames with the same texture do not restart a fade.
#[derive(Clone)]
struct ArtworkFade<T> {
    current: Option<T>,
    previous: Option<T>,
    started: f64,
}

impl<T: PartialEq> ArtworkFade<T> {
    fn new(now: f64) -> Self {
        Self {
            current: None,
            previous: None,
            started: now - 2. * ART_FADE_SECONDS,
        }
    }

    fn progress(&self, now: f64) -> f32 {
        let t = ((now - self.started) / ART_FADE_SECONDS).clamp(0., 1.) as f32;
        t * t * (3. - 2. * t)
    }

    fn update(&mut self, next: Option<T>, now: f64, animate: bool) {
        if !animate {
            self.current = next;
            self.previous = None;
            self.started = now - 2. * ART_FADE_SECONDS;
            return;
        }
        if self.current != next {
            self.previous = self.current.take();
            self.current = next;
            self.started = now;
        }
        if self.progress(now) >= 1. {
            self.previous = None;
        }
    }

    fn active(&self, now: f64) -> bool {
        (self.current.is_some() || self.previous.is_some()) && self.progress(now) < 1.
    }
}

fn sufficient_banner_resolution(size: egui::Vec2) -> bool {
    // Do not magnify a tiny executable icon or a placeholder into a fake landscape image.
    size.x >= 180. && size.y >= 80.
}

fn paint_cover(ui: &egui::Ui, texture: &TextureHandle, rect: Rect, radius: u8, opacity: f32) {
    if opacity <= 0. {
        return;
    }
    egui::Image::new((texture.id(), texture.size_vec2()))
        .uv(cover_uv(texture.size_vec2(), rect.size()))
        .corner_radius(radius)
        .tint(Color32::WHITE.gamma_multiply(opacity.clamp(0., 1.)))
        .paint_at(ui, rect);
}

/// Smooth gradient within the rounded image boundary. Unlike a clipped square overlay,
/// the mesh follows the corner arcs of the image and does not obscure the translucent border.
fn hero_shade(rect: Rect, radius: f32, opacity: f32) -> egui::Mesh {
    const ROWS: u32 = 32;
    let mut mesh = egui::Mesh::default();
    if rect.width() <= 0. || rect.height() <= 0. {
        return mesh;
    }
    let radius = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    for i in 0..=ROWS {
        let t = i as f32 / ROWS as f32;
        let y = rect.height() * t;
        let fold = y.min(rect.height() - y).max(0.);
        let inset = if fold < radius {
            radius - (radius * radius - (radius - fold).powi(2)).max(0.).sqrt()
        } else {
            0.
        };
        let color =
            Color32::from_black_alpha(((100. + 126. * t.sqrt()) * opacity.clamp(0., 1.)) as u8);
        mesh.colored_vertex(pos2(rect.left() + inset, rect.top() + y), color);
        mesh.colored_vertex(pos2(rect.right() - inset, rect.top() + y), color);
        if i > 0 {
            let row = i * 2;
            mesh.add_triangle(row - 2, row - 1, row);
            mesh.add_triangle(row - 1, row + 1, row);
        }
    }
    mesh
}

fn capture_label(snap: &crate::ui_model::Snapshot) -> (&'static str, Color32) {
    if snap.paused {
        ("Replay paused", theme::tone(MUTED))
    } else if snap.recording && snap.buffered_seconds >= snap.buffer_seconds.max(1) {
        ("Recording · replay ready", theme::tone(theme::READY))
    } else if snap.recording {
        ("Recording · buffering", theme::tone(theme::LIVE))
    } else {
        ("Recorder idle", theme::tone(MUTED))
    }
}

fn paint_game_icon(ui: &egui::Ui, texture: &TextureHandle, rect: Rect) {
    let source = texture.size_vec2();
    if source.x > 0. && source.y > 0. {
        let scale = (rect.width() / source.x).min(rect.height() / source.y);
        let target = Rect::from_center_size(rect.center(), source * scale);
        egui::Image::new((texture.id(), source)).paint_at(ui, target);
    }
}

fn now_playing(
    ui: &mut egui::Ui,
    snap: &crate::ui_model::Snapshot,
    artwork: Option<&TextureHandle>,
    game_icon: Option<&TextureHandle>,
    compact: bool,
    short: bool,
    tx: &std::sync::mpsc::Sender<crate::ui_model::UiCommand>,
) {
    use std::time::Duration;
    let desktop = snap.game_id.trim().is_empty() || snap.game_id == "desktop";
    let title = if desktop || snap.game_title.trim().is_empty() {
        if snap.recording && !snap.paused {
            "Desktop"
        } else {
            "No game detected"
        }
    } else {
        snap.game_title.as_str()
    };
    let (status, dot) = capture_label(snap);
    let buffer_target = snap.buffer_seconds.max(1);
    let buffered = snap.buffered_seconds.min(buffer_target);
    let fraction = buffered as f32 / buffer_target as f32;
    let height = if compact {
        43.
    } else if short {
        84.
    } else {
        148.
    };
    let customizable =
        !desktop && crate::game_artwork::manual_override_path(&snap.game_id).is_some();
    let (r, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), height),
        if customizable {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if customizable {
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                format!("Customize artwork for {title}"),
            )
        });
    }
    let p = ui.painter_at(r);
    p.rect_filled(r, CornerRadius::same(13), theme::surface(CARD));
    let art = if compact || short {
        r.shrink(2.)
    } else {
        Rect::from_min_size(r.min + vec2(5., 5.), vec2(r.width() - 10., 83.))
    };

    // Keep an intentionally dark neutral RustyClip card for all themes. This is branded
    // fallback UI, not an invented game cover or claimed official game icon.
    p.rect_filled(art, CornerRadius::same(10), Color32::from_rgb(25, 32, 45));
    let fallback_icon = if desktop { Icon::Mark } else { Icon::Gamepad };
    let neutral_center = if compact {
        art.center()
    } else {
        pos2(art.right() - 34., art.center().y + 3.)
    };
    let neutral_size = if compact { 24. } else { 42. };
    theme::icon(
        &p,
        fallback_icon,
        Rect::from_center_size(neutral_center, vec2(neutral_size, neutral_size)),
        Color32::from_rgba_unmultiplied(254, 201, 105, if compact { 255 } else { 100 }),
    );
    let texture = artwork.filter(|t| !desktop && sufficient_banner_resolution(t.size_vec2()));
    let now = ui.input(|input| input.time);
    let fade_id = ui.make_persistent_id("now-playing-artwork-fade");
    let animate = !theme::appearance().reduced_motion
        && snap.settings.animations_enabled
        && !snap.settings.reduce_motion
        && !snap.settings.performance_mode;
    let fade = ui.ctx().data_mut(|data| {
        let mut fade = data
            .get_temp::<ArtworkFade<TextureHandle>>(fade_id)
            .unwrap_or_else(|| ArtworkFade::new(now));
        fade.update(texture.cloned(), now, animate);
        data.insert_temp(fade_id, fade.clone());
        fade
    });
    let progress = fade.progress(now);
    if fade.active(now) {
        ui.ctx().request_repaint_after(Duration::from_millis(16));
    }
    if let Some(previous) = &fade.previous {
        // If a successor exists, keep the old opaque underneath while alpha blending the new
        // image; if not, fade the old image toward the neutral card. No extra texture loads.
        paint_cover(
            ui,
            previous,
            art,
            10,
            if fade.current.is_some() {
                1.
            } else {
                1. - progress
            },
        );
    }
    if let Some(current) = &fade.current {
        paint_cover(ui, current, art, 10, progress);
    }
    let art_coverage = match (fade.previous.is_some(), fade.current.is_some()) {
        (true, true) => 1.,
        (true, false) => 1. - progress,
        (false, true) => progress,
        (false, false) => 0.,
    };
    if art_coverage > 0. {
        p.add(egui::Shape::mesh(hero_shade(art, 10., art_coverage)));
    }
    p.rect_stroke(
        art,
        CornerRadius::same(10),
        Stroke::new(1.0f32, Color32::from_white_alpha(48)),
        StrokeKind::Inside,
    );
    p.line_segment(
        [
            pos2(art.left() + 11., art.top() + 2.),
            pos2(art.right() - 11., art.top() + 2.),
        ],
        Stroke::new(1.0f32, Color32::from_white_alpha(35)),
    );
    p.rect_stroke(
        r,
        CornerRadius::same(13),
        Stroke::new(1.0f32, theme::surface(BORDER)),
        StrokeKind::Inside,
    );

    let game_icon = game_icon.filter(|_| !desktop);
    if compact {
        if let Some(icon) = game_icon {
            let icon_rect = Rect::from_center_size(art.center(), vec2(27., 27.));
            p.rect_filled(icon_rect, 6, Color32::from_black_alpha(155));
            paint_game_icon(ui, icon, icon_rect.shrink(2.));
        }
        let indicator = pos2(r.right() - 7., r.bottom() - 7.);
        p.circle_filled(indicator, 5., Color32::from_rgb(23, 28, 38));
        p.circle_filled(indicator, 3.2, dot);
    } else {
        let label = if desktop {
            "CURRENT CAPTURE"
        } else {
            "NOW PLAYING"
        };
        let heading = Rect::from_min_size(art.min + vec2(6., 6.), vec2(100., 18.));
        p.rect_filled(
            heading,
            CornerRadius::same(5),
            Color32::from_black_alpha(142),
        );
        p.text(
            heading.left_center() + vec2(5., 0.),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(9.5),
            Color32::from_gray(240),
        );
        // Prefer the actual local executable's game icon when available. Otherwise show a
        // thumbnail of resolved cover art, or an honest generic/brand glyph.
        let thumbnail =
            Rect::from_min_size(pos2(art.right() - 27., art.top() + 6.), vec2(21., 21.));
        p.rect_filled(
            thumbnail,
            CornerRadius::same(5),
            Color32::from_black_alpha(140),
        );
        if let Some(icon) = game_icon {
            paint_game_icon(ui, icon, thumbnail.shrink(2.));
        } else {
            theme::icon(
                &p,
                fallback_icon,
                thumbnail.shrink(3.),
                Color32::from_gray(225),
            );
            if let Some(current) = &fade.current {
                paint_cover(ui, current, thumbnail, 5, progress);
            }
        }
        p.rect_stroke(
            thumbnail,
            5,
            Stroke::new(1.0f32, Color32::from_white_alpha(66)),
            StrokeKind::Inside,
        );
        let y = if short {
            art.top() + 28.
        } else {
            art.bottom() - 27.
        };
        p.text(
            pos2(art.left() + 7., y),
            Align2::LEFT_TOP,
            super::library::fit_label(ui, title, (art.width() - 14.).max(0.), 17.),
            FontId::proportional(17.),
            Color32::WHITE,
        );
        let status_at = pos2(
            r.left() + 12.,
            if short { r.top() + 55. } else { r.top() + 100. },
        );
        p.circle_filled(status_at, 3., dot);
        p.text(
            status_at + vec2(8., 0.),
            Align2::LEFT_CENTER,
            super::library::fit_label(ui, status, r.width() - 28., 11.),
            FontId::proportional(11.),
            if short {
                Color32::WHITE
            } else {
                theme::tone(TEXT)
            },
        );
        if !short {
            let track = Rect::from_min_size(
                pos2(r.left() + 10., r.top() + 111.),
                vec2(r.width() - 20., 3.),
            );
            p.rect_filled(track, 2, theme::surface(HOVER));
            p.rect_filled(
                Rect::from_min_size(track.min, vec2(track.width() * fraction, 3.)),
                2,
                dot,
            );
        }
        let bottom = if short { r.top() + 71. } else { r.top() + 133. };
        p.text(
            pos2(r.left() + 10., bottom),
            Align2::LEFT_CENTER,
            format!("{buffered}/{buffer_target}s"),
            FontId::proportional(10.),
            if short {
                Color32::from_gray(230)
            } else {
                theme::tone(MUTED)
            },
        );
        let hotkey_width = (r.width() - 66.).max(0.);
        let hotkey = super::library::fit_label(ui, &snap.hotkey, hotkey_width, 10.);
        p.text(
            pos2(r.right() - 10., bottom),
            Align2::RIGHT_CENTER,
            hotkey,
            FontId::monospace(10.),
            if short {
                Color32::from_rgb(254, 201, 105)
            } else {
                theme::tone(AMBER)
            },
        );
    }
    let mut tip = format!(
        "{title}\n{status} · {buffered}/{buffer_target}s replay buffer\n{} to save. Detected metadata; capture still uses the selected display.",
        snap.hotkey
    );
    if !desktop && texture.is_none() {
        tip.push_str("\nNo suitable game artwork cached; showing a neutral card.");
    }
    if customizable {
        use crate::ui_model::UiCommand;
        let color = if response.has_focus() {
            theme::tone(AMBER)
        } else {
            Color32::from_white_alpha(110)
        };
        if response.has_focus() || response.hovered() {
            p.rect_stroke(
                r.shrink(1.),
                12,
                Stroke::new(1.0f32, color),
                StrokeKind::Inside,
            );
        }
        if !compact {
            p.text(
                pos2(art.right() - 32., art.top() + 15.),
                Align2::RIGHT_CENTER,
                "···",
                FontId::proportional(14.),
                Color32::WHITE,
            );
        }
        egui::Popup::menu(&response).show(|ui| {
            ui.label(RichText::new("Game artwork").strong());
            ui.label(RichText::new(title).small().weak());
            if ui.button("Choose local PNG or JPEG…").clicked() {
                let _ = tx.send(UiCommand::ChooseGameArtwork {
                    game_id: snap.game_id.clone(),
                });
                ui.close();
            }
            if ui
                .button("Use default artwork (keep local files)")
                .clicked()
            {
                let _ = tx.send(UiCommand::ClearGameArtwork {
                    game_id: snap.game_id.clone(),
                });
                ui.close();
            }
        });
        tip.push_str("\nClick the banner to choose local artwork or restore the default. PNG/JPEG, 180 × 80 minimum, 2048 pixels / 2 MiB maximum. Previous local files are preserved.");
    }
    response.on_hover_text(tip);
}

fn audio_capture(ui: &mut egui::Ui, snap: &crate::ui_model::Snapshot, compact: bool) -> bool {
    let level = snap
        .system_audio_level
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0., 1.));
    if compact {
        let (r, response) = ui.allocate_exact_size(vec2(ui.available_width(), 38.), Sense::click());
        ui.painter().rect_filled(r, 11, theme::surface(CARD));
        theme::icon(
            ui.painter(),
            Icon::Audio,
            Rect::from_center_size(r.center(), vec2(17., 17.)),
            theme::tone(AMBER),
        );
        if let Some(level) = level {
            ui.painter().rect_filled(
                Rect::from_min_size(
                    pos2(r.left() + 5., r.bottom() - 5.),
                    vec2((r.width() - 10.) * level, 2.),
                ),
                1,
                theme::tone(theme::READY),
            );
        }
        let clicked = response.clicked();
        response.on_hover_text("Audio capture settings");
        return clicked;
    }
    let mut clicked = false;
    theme::card()
        .inner_margin(egui::Margin::same(9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new("AUDIO CAPTURE")
                    .size(10.)
                    .strong()
                    .color(theme::tone(MUTED)),
            );
            ui.label(
                RichText::new(if snap.settings.mute_desktop {
                    "System muted"
                } else if snap.settings.system_audio {
                    "System playback"
                } else {
                    "Legacy input"
                })
                .size(12.)
                .strong(),
            );
            if let Some(level) = level {
                ui.add(
                    egui::ProgressBar::new(level)
                        .desired_width(ui.available_width())
                        .show_percentage(),
                );
            } else {
                ui.label(
                    RichText::new("Live peak unavailable")
                        .size(10.)
                        .color(theme::tone(MUTED)),
                );
            }
            if let Some((count, limited)) = snap.loopback_status {
                ui.label(
                    RichText::new(format!(
                        "{count} output(s){}",
                        if limited { " (limit reached)" } else { "" }
                    ))
                    .small()
                    .color(theme::tone(MUTED)),
                );
            }
            ui.label(
                RichText::new(if snap.settings.mute_mic || snap.settings.mic.is_none() {
                    "Microphone off"
                } else if snap.mic_audio_level.is_some() {
                    "Microphone active"
                } else {
                    "Microphone selected"
                })
                .small()
                .color(theme::tone(MUTED)),
            );
            if ui.add(theme::secondary("Audio settings")).clicked() {
                clicked = true;
            }
        });
    clicked
}

fn nav(
    ui: &mut egui::Ui,
    label: &str,
    icon: Icon,
    active: bool,
    compact: bool,
    short: bool,
) -> egui::Response {
    let (r, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), if short { 31. } else { 43. }),
        Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            active,
            label,
        )
    });
    let p = ui.painter();
    let fill = if active {
        theme::tone(AMBER).gamma_multiply(0.18)
    } else {
        theme::blend(
            Color32::TRANSPARENT,
            theme::surface(HOVER),
            theme::animated(ui, &response),
        )
    };
    p.rect_filled(r, CornerRadius::same(13), fill);
    if active {
        let marker = Rect::from_min_size(pos2(r.left() + 3., r.center().y - 10.), vec2(3., 20.));
        p.rect_filled(marker, 2, theme::tone(AMBER));
        p.rect_stroke(
            r,
            CornerRadius::same(13),
            Stroke::new(1.0f32, theme::tone(AMBER).gamma_multiply(0.46)),
            StrokeKind::Inside,
        );
    }
    if response.has_focus() {
        p.rect_stroke(
            r.shrink(2.),
            CornerRadius::same(6),
            Stroke::new(1.0f32, theme::tone(AMBER)),
            StrokeKind::Inside,
        );
    }
    let ink = if active {
        theme::tone(AMBER)
    } else if response.hovered() {
        theme::tone(TEXT)
    } else {
        theme::tone(MUTED)
    };
    let center = if compact {
        r.center()
    } else {
        pos2(r.left() + 22., r.center().y)
    };
    theme::icon(p, icon, Rect::from_center_size(center, vec2(19., 19.)), ink);
    if !compact {
        p.text(
            pos2(r.left() + 40., r.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(14.),
            if active || response.hovered() {
                theme::tone(TEXT)
            } else {
                theme::tone(MUTED)
            },
        );
    }
    if compact {
        response.on_hover_text(label)
    } else {
        response
    }
}

#[cfg(test)]
mod cover_tests {
    use super::*;
    #[test]
    fn fading_same_art_does_not_restart_and_releases_old_after_transition() {
        let mut fade = ArtworkFade::new(10.0);
        fade.update(Some(1), 10.0, true);
        assert_eq!(fade.progress(10.0), 0.0);
        fade.update(Some(1), 10.09, true);
        assert!((fade.progress(10.09) - 0.5).abs() < 0.001);
        fade.update(Some(1), 10.3, true);
        assert!(!fade.active(10.3));
        fade.update(Some(2), 11.0, true);
        assert_eq!(fade.previous, Some(1));
        assert_eq!(fade.current, Some(2));
        fade.update(Some(3), 11.09, true);
        assert_eq!(fade.previous, Some(2));
        fade.update(Some(3), 11.5, true);
        assert_eq!(fade.previous, None);
        assert!(!fade.active(11.5));
    }

    #[test]
    fn neutral_and_reduced_motion_never_hold_stale_textures() {
        let mut fade = ArtworkFade::new(0.0);
        fade.update(Some(1), 1.0, false);
        assert_eq!(fade.progress(1.0), 1.0);
        assert_eq!(fade.previous, None);
        fade.update(None, 2.0, true);
        assert_eq!(fade.previous, Some(1));
        assert_eq!(fade.current, None);
        fade.update(None, 2.3, true);
        assert!(!fade.active(2.3));
        assert_eq!(fade.previous, None);
        fade.update(Some(2), 3.0, true);
        fade.update(Some(3), 3.05, false);
        assert_eq!(fade.current, Some(3));
        assert_eq!(fade.previous, None);
        assert!(!fade.active(3.05));
    }

    #[test]
    fn artwork_quality_and_gradient_geometry_are_bounded() {
        assert!(!sufficient_banner_resolution(vec2(32., 32.)));
        assert!(sufficient_banner_resolution(vec2(460., 215.)));
        let rect = Rect::from_min_size(pos2(4., 7.), vec2(180., 83.));
        let mesh = hero_shade(rect, 10., 1.);
        assert!(mesh.is_valid());
        assert!(mesh.vertices.iter().all(|v| rect.contains(v.pos)));
        assert!(mesh.vertices.first().unwrap().pos.x > rect.left());
        assert!(mesh.vertices.last().unwrap().color.a() > mesh.vertices.first().unwrap().color.a());
    }

    #[test]
    fn cover_crops_without_stretching() {
        let uv = cover_uv(vec2(1920., 1080.), vec2(100., 100.));
        assert!((uv.width() - 0.5625).abs() < 0.001);
        assert_eq!(uv.height(), 1.);
    }
}
