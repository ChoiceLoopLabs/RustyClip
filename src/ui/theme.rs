//! Shared visual tokens for the capture dashboard and its routed views.
use eframe::egui::{self, Color32 as C, FontId, RichText, Stroke, TextStyle, Vec2};

pub const BG: C = C::from_rgb(0x10, 0x13, 0x1B);
pub const SIDEBAR: C = C::from_rgb(0x1A, 0x20, 0x2C);
pub const CARD: C = C::from_rgb(0x27, 0x30, 0x40);
pub const HOVER: C = C::from_rgb(0x39, 0x45, 0x58);
pub const AMBER: C = C::from_rgb(0xFE, 0xC9, 0x69);
pub const AMBER_HOVER: C = C::from_rgb(0xFF, 0xDF, 0xA2);
pub const LIVE: C = C::from_rgb(0xFF, 0x4D, 0x4F);
pub const READY: C = C::from_rgb(0x3B, 0xA5, 0x5D);
pub const TEXT: C = C::from_rgb(0xF2, 0xF3, 0xF5);
pub const MUTED: C = C::from_rgb(0xB4, 0xBE, 0xD0);
pub const BORDER: C = C::from_rgb(0x42, 0x4C, 0x61);
pub const PRIMARY_INK: C = C::from_rgb(0x22, 0x1B, 0x08);
pub const RADIUS: u8 = 13;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Appearance {
    pub glass: bool,
    pub frosted: bool,
    pub light: bool,
    pub accent: Accent,
    pub tint: u8,
    pub reduced_motion: bool,
}
impl Default for Appearance {
    fn default() -> Self {
        Self {
            glass: false,
            frosted: false,
            light: false,
            accent: Accent::Amber,
            tint: 60,
            reduced_motion: false,
        }
    }
}
thread_local! {
    static APPEARANCE: std::cell::Cell<Appearance> = std::cell::Cell::new(Appearance::default());
}
pub fn appearance() -> Appearance {
    APPEARANCE.with(std::cell::Cell::get)
}
pub fn configure(ctx: &egui::Context, next: Appearance) {
    if appearance() != next {
        APPEARANCE.with(|p| p.set(next));
        install(ctx);
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Accent {
    #[default]
    Amber,
    Blue,
    Mint,
    Violet,
}
impl Accent {
    pub fn from_id(id: &str) -> Self {
        match id {
            "blue" => Self::Blue,
            "mint" => Self::Mint,
            "violet" => Self::Violet,
            _ => Self::Amber,
        }
    }
}
pub fn tone(color: C) -> C {
    let a = appearance();
    if color == AMBER || color == AMBER_HOVER {
        let hover = color == AMBER_HOVER;
        return match (a.accent, a.light, hover) {
            (Accent::Amber, false, false) => AMBER,
            (Accent::Amber, false, true) => AMBER_HOVER,
            (Accent::Amber, true, false) => C::from_rgb(0x86, 0x4A, 0x08),
            (Accent::Amber, true, true) => C::from_rgb(0x9A, 0x56, 0x10),
            (Accent::Blue, false, false) => C::from_rgb(0x9D, 0xCA, 0xFF),
            (Accent::Blue, false, true) => C::from_rgb(0xC4, 0xDF, 0xFF),
            (Accent::Blue, true, false) => C::from_rgb(0x20, 0x4E, 0x95),
            (Accent::Blue, true, true) => C::from_rgb(0x2B, 0x62, 0xA8),
            (Accent::Mint, false, false) => C::from_rgb(0x85, 0xE2, 0xB6),
            (Accent::Mint, false, true) => C::from_rgb(0xB6, 0xF5, 0xD4),
            (Accent::Mint, true, false) => C::from_rgb(0x16, 0x6B, 0x48),
            (Accent::Mint, true, true) => C::from_rgb(0x20, 0x78, 0x50),
            (Accent::Violet, false, false) => C::from_rgb(0xC4, 0xAB, 0xFF),
            (Accent::Violet, false, true) => C::from_rgb(0xD8, 0xC8, 0xFF),
            (Accent::Violet, true, false) => C::from_rgb(0x58, 0x3B, 0x96),
            (Accent::Violet, true, true) => C::from_rgb(0x6C, 0x49, 0xAD),
        };
    }
    if !a.light {
        return color;
    }
    match color {
        BG => C::from_rgb(0xEA, 0xED, 0xF4),
        SIDEBAR => C::from_rgb(0xE1, 0xE6, 0xF0),
        CARD => C::from_rgb(0xFA, 0xFB, 0xFE),
        HOVER => C::from_rgb(0xD7, 0xE1, 0xF3),
        BORDER => C::from_rgb(0xB4, 0xC1, 0xD6),
        TEXT => C::from_rgb(0x1C, 0x28, 0x3D),
        MUTED => C::from_rgb(0x4C, 0x5D, 0x76),
        PRIMARY_INK => C::WHITE,
        LIVE => C::from_rgb(0xA8, 0x24, 0x30),
        READY => C::from_rgb(0x1C, 0x6D, 0x39),
        _ => color,
    }
}
/// Alpha tints layer on the real DWM backdrop; when DWM is unavailable
/// the exact same palette becomes fully opaque. Content is never globally faded.
pub fn surface(color: C) -> C {
    let a = appearance();
    if !a.glass {
        return tone(color);
    }
    if color == BORDER {
        return C::from_white_alpha(52);
    }
    let base = ((u16::from(a.tint.clamp(45, 90)) * 255) / 100) as u8;
    let base = if a.frosted {
        base.saturating_add(32).min(242)
    } else {
        base
    };
    let alpha = if color == BG {
        base
    } else if color == SIDEBAR {
        base.saturating_add(12).min(247)
    } else if color == CARD {
        base.saturating_add(20).min(248)
    } else if color == HOVER {
        base.saturating_add(35).min(250)
    } else {
        255
    };
    C::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}
pub fn shadow() -> egui::epaint::Shadow {
    egui::epaint::Shadow {
        offset: [0, 3],
        blur: 12,
        spread: 0,
        color: C::from_black_alpha(28),
    }
}
pub fn animated(ui: &egui::Ui, response: &egui::Response) -> f32 {
    if appearance().reduced_motion {
        return if response.hovered() || response.has_focus() {
            1.
        } else {
            0.
        };
    }
    ui.ctx().animate_bool_with_time(
        response.id,
        response.hovered() || response.has_focus(),
        0.15,
    )
}
pub fn blend(a: C, b: C, t: f32) -> C {
    egui::lerp(egui::Rgba::from(a)..=egui::Rgba::from(b), t.clamp(0., 1.)).into()
}

pub fn install(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.animation_time = if appearance().reduced_motion {
        0.
    } else {
        0.15
    };
    style.spacing.item_spacing = Vec2::new(9.0, 9.0);
    style.spacing.button_padding = Vec2::new(12.0, 7.0);
    style.spacing.interact_size = Vec2::new(44.0, 34.0);
    style.spacing.menu_margin = egui::Margin::same(8);
    style
        .text_styles
        .insert(TextStyle::Heading, FontId::proportional(27.));
    style
        .text_styles
        .insert(TextStyle::Body, FontId::proportional(14.));
    style
        .text_styles
        .insert(TextStyle::Button, FontId::proportional(13.));
    style
        .text_styles
        .insert(TextStyle::Small, FontId::proportional(12.));
    style
        .text_styles
        .insert(TextStyle::Monospace, FontId::monospace(13.));
    let mut vis = if appearance().light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    vis.override_text_color = Some(tone(TEXT));
    // Keep popups and editable fields opaque for reliable text readability.
    vis.window_fill = tone(CARD);
    vis.panel_fill = surface(BG);
    vis.extreme_bg_color = tone(BG);
    vis.faint_bg_color = surface(CARD);
    vis.code_bg_color = tone(SIDEBAR);
    vis.window_stroke = Stroke::new(1.0f32, surface(BORDER));
    vis.selection.bg_fill = blend(tone(CARD), tone(AMBER), 0.22);
    vis.selection.stroke = Stroke::new(1.0f32, tone(AMBER));
    vis.hyperlink_color = tone(AMBER_HOVER);
    for w in [
        &mut vis.widgets.noninteractive,
        &mut vis.widgets.inactive,
        &mut vis.widgets.hovered,
        &mut vis.widgets.active,
        &mut vis.widgets.open,
    ] {
        w.corner_radius = egui::CornerRadius::same(RADIUS);
        w.bg_stroke = Stroke::new(1.0f32, surface(BORDER));
        w.fg_stroke = Stroke::new(1.0f32, tone(TEXT));
    }
    vis.widgets.noninteractive.bg_fill = surface(SIDEBAR);
    vis.widgets.noninteractive.weak_bg_fill = surface(SIDEBAR);
    vis.widgets.noninteractive.fg_stroke.color = tone(MUTED);
    vis.widgets.inactive.bg_fill = surface(CARD);
    vis.widgets.inactive.weak_bg_fill = surface(CARD);
    vis.widgets.hovered.bg_fill = surface(HOVER);
    vis.widgets.hovered.weak_bg_fill = surface(HOVER);
    vis.widgets.hovered.bg_stroke.color = C::from_rgb(0x41, 0x46, 0x57);
    vis.widgets.active.bg_fill = surface(HOVER);
    vis.widgets.active.weak_bg_fill = surface(HOVER);
    vis.widgets.active.bg_stroke.color = tone(AMBER);
    vis.widgets.open.bg_fill = surface(HOVER);
    vis.widgets.open.weak_bg_fill = surface(HOVER);
    style.visuals = vis;
    ctx.set_style(style);
}

pub fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(surface(CARD))
        .stroke(Stroke::new(1.0f32, surface(BORDER)))
        .shadow(shadow())
        .corner_radius(RADIUS)
        .inner_margin(egui::Margin::same(16))
}

pub fn secondary(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(12.).strong()).corner_radius(RADIUS)
}

pub fn section_title(ui: &mut egui::Ui, name: &str, description: &str) {
    ui.label(RichText::new(name).color(tone(TEXT)).size(29.0).strong());
    if !description.is_empty() {
        ui.label(RichText::new(description).color(tone(MUTED)).size(13.0));
    }
    ui.add_space(13.0);
}

#[derive(Clone, Copy)]
pub enum Icon {
    Mark,
    Home,
    Library,
    Gamepad,
    Audio,
    Uploads,
    Settings,
    Folder,
    Play,
    Pause,
    Close,
    Back,
    Check,
    Warning,
}

pub fn icon(p: &egui::Painter, icon: Icon, rect: egui::Rect, color: C) {
    use egui::{Pos2, Rect, Shape, StrokeKind};
    let q = |x: f32, y: f32| {
        Pos2::new(
            rect.left() + x * rect.width() / 24.,
            rect.top() + y * rect.height() / 24.,
        )
    };
    let line = |pts: &[(f32, f32)]| {
        p.add(Shape::line(
            pts.iter().map(|(x, y)| q(*x, *y)).collect(),
            Stroke::new(1.45f32, color),
        ));
    };
    let s = Stroke::new(1.45f32, color);
    match icon {
        Icon::Mark => {
            line(&[
                (5., 20.),
                (5., 4.),
                (13.5, 4.),
                (17.5, 7.5),
                (17.5, 10.5),
                (13.5, 14.),
                (5.5, 14.),
            ]);
            line(&[(12.5, 14.), (19.5, 20.)]);
            line(&[(8.6, 8.), (12.7, 8.), (14., 9.), (12.7, 10.), (8.6, 10.)]);
        }
        Icon::Home => {
            line(&[(3., 11.), (12., 3.5), (21., 11.)]);
            line(&[
                (5.5, 10.),
                (5.5, 20.),
                (10., 20.),
                (10., 14.),
                (14., 14.),
                (14., 20.),
                (18.5, 20.),
                (18.5, 10.),
            ]);
        }
        Icon::Library => {
            p.rect_stroke(
                Rect::from_min_max(q(4., 7.), q(20., 19.)),
                2.,
                s,
                StrokeKind::Inside,
            );
            line(&[(7., 4.), (17., 4.)]);
            p.add(Shape::closed_line(
                vec![q(10., 10.5), q(10., 15.5), q(15., 13.)],
                Stroke::new(1.25f32, color),
            ));
        }
        Icon::Gamepad => {
            line(&[
                (4., 8.),
                (8., 6.),
                (16., 6.),
                (20., 8.),
                (22., 16.),
                (19., 19.),
                (15., 15.),
                (9., 15.),
                (5., 19.),
                (2., 16.),
                (4., 8.),
            ]);
            line(&[(6., 11.), (11., 11.)]);
            line(&[(8.5, 8.5), (8.5, 13.5)]);
            p.circle_filled(q(16., 10.), 1.05, color);
            p.circle_filled(q(18.5, 12.5), 1.05, color);
        }
        Icon::Audio => {
            line(&[
                (3., 10.),
                (7., 10.),
                (12., 5.),
                (12., 19.),
                (7., 14.),
                (3., 14.),
                (3., 10.),
            ]);
            line(&[(15., 9.), (17., 12.), (15., 15.)]);
            line(&[(19., 7.), (21., 12.), (19., 17.)]);
        }
        Icon::Uploads => {
            line(&[(4., 16.), (4., 20.), (20., 20.), (20., 16.)]);
            line(&[(12., 17.), (12., 5.)]);
            line(&[(8., 9.), (12., 5.), (16., 9.)]);
        }
        Icon::Settings => {
            for y in [6., 12., 18.] {
                line(&[(4., y), (20., y)]);
            }
            for (x, y) in [(9., 6.), (15., 12.), (10., 18.)] {
                p.circle_filled(q(x, y), 2.3, tone(CARD));
                p.circle_stroke(q(x, y), 2.1, s);
            }
        }
        Icon::Folder => {
            line(&[
                (3.5, 17.5),
                (3.5, 7.),
                (9.5, 7.),
                (11.5, 9.),
                (20.5, 9.),
                (20.5, 18.5),
                (4., 18.5),
                (3.5, 17.5),
            ]);
        }
        Icon::Play => {
            p.add(Shape::convex_polygon(
                vec![q(8., 5.5), q(8., 18.5), q(18., 12.)],
                color,
                Stroke::NONE,
            ));
        }
        Icon::Pause => {
            line(&[(9., 5.), (9., 19.)]);
            line(&[(15., 5.), (15., 19.)]);
        }
        Icon::Close => {
            line(&[(6., 6.), (18., 18.)]);
            line(&[(18., 6.), (6., 18.)]);
        }
        Icon::Back => {
            line(&[(18., 12.), (6., 12.)]);
            line(&[(11., 7.), (6., 12.), (11., 17.)]);
        }
        Icon::Check => {
            line(&[(5., 12.), (10., 17.), (19., 7.)]);
        }
        Icon::Warning => {
            line(&[(12., 3.), (22., 20.), (2., 20.), (12., 3.)]);
            line(&[(12., 8.), (12., 13.)]);
            p.circle_filled(q(12., 16.), 0.8, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_failure_fallback_surfaces_are_opaque() {
        APPEARANCE.with(|p| p.set(Appearance::default()));
        for color in [BG, SIDEBAR, CARD, HOVER, BORDER] {
            assert_eq!(surface(color).a(), 255);
        }
    }
    #[test]
    fn glass_tint_changes_surfaces_without_fading_text() {
        APPEARANCE.with(|p| {
            p.set(Appearance {
                glass: true,
                tint: 45,
                reduced_motion: true,
                ..Appearance::default()
            })
        });
        let low = surface(BG).a();
        assert!(low > 0 && low < 255);
        assert!(surface(CARD).a() > low);
        assert_eq!(surface(TEXT), TEXT);
        APPEARANCE.with(|p| {
            p.set(Appearance {
                glass: true,
                tint: 90,
                reduced_motion: true,
                ..Appearance::default()
            })
        });
        assert!(surface(BG).a() > low && surface(BG).a() < 255);
        APPEARANCE.with(|p| p.set(Appearance::default()));
    }

    #[test]
    fn frosted_is_denser_and_solid_light_is_readable() {
        APPEARANCE.with(|p| {
            p.set(Appearance {
                glass: true,
                tint: 60,
                ..Appearance::default()
            })
        });
        let liquid = surface(BG).a();
        APPEARANCE.with(|p| {
            p.set(Appearance {
                glass: true,
                frosted: true,
                tint: 60,
                ..Appearance::default()
            })
        });
        assert!(surface(BG).a() > liquid);
        APPEARANCE.with(|p| {
            p.set(Appearance {
                light: true,
                accent: Accent::Blue,
                ..Appearance::default()
            })
        });
        let bg = surface(BG);
        assert!(bg.r() > 200 && bg.a() == 255);
        assert!(tone(TEXT).r() < 60 && tone(MUTED).r() < 100);
        assert_ne!(tone(AMBER), AMBER);
        APPEARANCE.with(|p| p.set(Appearance::default()));
    }
}
