//! Shared visual tokens for the capture dashboard and its routed views.
use eframe::egui::{self, Color32 as C, FontId, RichText, Stroke, TextStyle, Vec2};

pub const BG: C = C::from_gray(48);
pub const SIDEBAR: C = C::from_gray(73);
pub const CARD: C = C::from_gray(87);
pub const HOVER: C = C::from_gray(112);
pub const AMBER: C = C::from_rgb(0xFE, 0xC9, 0x69);
pub const AMBER_HOVER: C = C::from_rgb(0xFF, 0xDF, 0xA2);
pub const LIVE: C = C::from_rgb(0xFF, 0x4D, 0x4F);
pub const READY: C = C::from_rgb(0x71, 0xE2, 0xA5);
pub const TEXT: C = C::from_rgb(0xF2, 0xF3, 0xF5);
pub const MUTED: C = C::from_gray(226);
pub const BORDER: C = C::from_gray(175);
pub const PRIMARY_INK: C = C::from_gray(26);
pub const RADIUS: u8 = 18;
pub const PILL_RADIUS: u8 = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Appearance {
    pub glass: bool,
    pub medal: bool,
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
            medal: false,
            frosted: false,
            light: false,
            accent: Accent::Clear,
            tint: 20,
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
    Amber,
    Blue,
    Mint,
    #[default]
    Clear,
    Violet,
}
impl Accent {
    pub fn from_id(id: &str) -> Self {
        match id {
            "blue" => Self::Blue,
            "amber" => Self::Amber,
            "violet" => Self::Violet,
            "mint" => Self::Mint,
            _ => Self::Clear,
        }
    }
}
// Exact flat colors sampled from public desktop documentation, excluding media pixels.
const MEDAL_CHROME: C = C::from_rgb(0x16, 0x16, 0x17);
const MEDAL_TOOLBAR: C = C::from_rgb(0x1F, 0x1F, 0x20);
const MEDAL_POPUP_CARD: C = C::from_rgb(0x28, 0x28, 0x29);
const MEDAL_FIELD: C = C::from_rgb(0x0D, 0x0D, 0x0E);
const MEDAL_HOVER: C = C::from_rgb(0x2E, 0x2E, 0x2F);
const MEDAL_RAIL_ACTIVE: C = C::from_rgb(0x3F, 0x3F, 0x40);
const MEDAL_MUTED: C = C::from_rgb(0xB3, 0xB1, 0xB6);
const MEDAL_BORDER: C = C::from_gray(0x31);
const MEDAL_LIME: C = C::from_rgb(0xBF, 0xF8, 0x3E);
const MEDAL_RED: C = C::from_rgb(0xD2, 0x47, 0x4E);

pub fn tone(color: C) -> C {
    let a = appearance();
    if a.medal {
        return match color {
            BG => C::BLACK,
            SIDEBAR | CARD => MEDAL_CHROME,
            HOVER => MEDAL_HOVER,
            BORDER => MEDAL_BORDER,
            TEXT | AMBER | AMBER_HOVER => C::WHITE,
            MUTED => MEDAL_MUTED,
            LIVE => MEDAL_RED,
            READY => MEDAL_LIME,
            PRIMARY_INK => MEDAL_FIELD,
            _ => color,
        };
    }
    if color == AMBER || color == AMBER_HOVER {
        let hover = color == AMBER_HOVER;
        return match (a.accent, a.light, hover) {
            (Accent::Clear, false, false) => C::from_gray(235),
            (Accent::Clear, false, true) => C::WHITE,
            (Accent::Clear, true, false) => C::from_gray(45),
            (Accent::Clear, true, true) => C::from_gray(25),
            (Accent::Amber, false, false) => AMBER,
            (Accent::Amber, false, true) => AMBER_HOVER,
            (Accent::Amber, true, false) => C::from_rgb(0x86, 0x4A, 0x08),
            (Accent::Amber, true, true) => C::from_rgb(0x9A, 0x56, 0x10),
            (Accent::Blue, false, false) => C::from_rgb(0x9D, 0xCA, 0xFF),
            (Accent::Blue, false, true) => C::from_rgb(0xC4, 0xDF, 0xFF),
            (Accent::Blue, true, false) => C::from_rgb(0x20, 0x4E, 0x95),
            (Accent::Blue, true, true) => C::from_rgb(0x2B, 0x62, 0xA8),
            (Accent::Mint, false, false) => C::from_rgb(0x75, 0xE1, 0xA7),
            (Accent::Mint, false, true) => C::from_rgb(0xB2, 0xF7, 0xCA),
            (Accent::Mint, true, false) => C::from_rgb(0x16, 0x6B, 0x48),
            (Accent::Mint, true, true) => C::from_rgb(0x20, 0x78, 0x50),
            (Accent::Violet, false, false) => C::from_rgb(0xC4, 0xAB, 0xFF),
            (Accent::Violet, false, true) => C::from_rgb(0xD8, 0xC8, 0xFF),
            (Accent::Violet, true, false) => C::from_rgb(0x58, 0x3B, 0x96),
            (Accent::Violet, true, true) => C::from_rgb(0x6C, 0x49, 0xAD),
        };
    }
    if a.accent == Accent::Clear && color == READY {
        return if a.light {
            C::from_gray(55)
        } else {
            C::from_gray(230)
        };
    }
    if !a.light {
        return color;
    }
    match color {
        BG => C::from_rgb(0xE9, 0xED, 0xEC),
        SIDEBAR => C::from_rgb(0xE1, 0xE7, 0xE5),
        CARD => C::from_rgb(0xF8, 0xFB, 0xFA),
        HOVER => C::from_rgb(0xD2, 0xE1, 0xDC),
        BORDER => C::from_rgb(0x94, 0xA7, 0xA0),
        TEXT => C::from_rgb(0x1C, 0x28, 0x3D),
        MUTED => C::from_rgb(0x4C, 0x5A, 0x56),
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
    if a.medal || !a.glass {
        return tone(color);
    }
    if color == BORDER {
        return C::from_white_alpha(160);
    }
    // Transparent layered silver; the underlying native acrylic alone provides blur.
    let t = f32::from(a.tint.clamp(10, 90)) / 100.;
    let n = if a.frosted { 24. } else { 0. };
    if color == BG {
        return C::from_black_alpha((6. + t * 70. + n).round() as u8);
    }
    let alpha = if color == SIDEBAR {
        10. + t * 66.
    } else if color == CARD {
        14. + t * 70.
    } else if color == HOVER {
        25. + t * 100.
    } else {
        return tone(color);
    };
    C::from_white_alpha((alpha + n).round() as u8)
}
/// Primary action material: clear in the neutral glass theme, colored only when explicitly selected.
pub fn primary_fill(hover: f32) -> C {
    if appearance().medal {
        return MEDAL_HOVER;
    }
    if appearance().glass && appearance().accent == Accent::Clear {
        blend(surface(CARD), surface(HOVER), hover)
    } else {
        blend(tone(AMBER), tone(AMBER_HOVER), hover)
    }
}
pub fn primary_ink() -> C {
    if appearance().medal {
        return C::WHITE;
    }
    if appearance().glass && appearance().accent == Accent::Clear {
        tone(TEXT)
    } else {
        tone(PRIMARY_INK)
    }
}
/// Keep lime reserved for meaningful actions, not the global chrome.
pub fn warning_text() -> C {
    if appearance().medal {
        C::WHITE
    } else {
        tone(LIVE)
    }
}
pub fn status_text(color: C) -> C {
    if appearance().medal && color == tone(LIVE) {
        C::WHITE
    } else {
        color
    }
}
pub fn button_radius() -> u8 {
    if appearance().medal {
        7
    } else {
        PILL_RADIUS
    }
}
pub fn cta_button(label: &str) -> egui::Button<'_> {
    if appearance().medal {
        egui::Button::new(RichText::new(label).color(C::from_gray(0x0E)).strong()).fill(MEDAL_LIME)
    } else {
        egui::Button::new(label)
    }
}
pub fn toolbar_color() -> C {
    if appearance().medal {
        MEDAL_TOOLBAR
    } else {
        surface(CARD)
    }
}
pub fn footer_color() -> Option<C> {
    appearance().medal.then_some(MEDAL_TOOLBAR)
}
pub fn active_rail() -> C {
    MEDAL_RAIL_ACTIVE
}
pub fn detail_surface() -> C {
    if appearance().medal {
        MEDAL_FIELD
    } else {
        surface(CARD)
    }
}
pub fn settings_rail() -> C {
    if appearance().medal {
        C::from_rgb(0x2F, 0x2F, 0x30)
    } else {
        surface(SIDEBAR)
    }
}
pub fn popup_card() -> C {
    if appearance().medal {
        MEDAL_POPUP_CARD
    } else {
        surface(CARD)
    }
}
pub fn shadow() -> egui::epaint::Shadow {
    egui::epaint::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: C::from_black_alpha(if appearance().glass { 42 } else { 23 }),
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
        0.22,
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
        0.22
    };
    style.spacing.item_spacing = Vec2::new(7.0, 7.0);
    style.spacing.button_padding = Vec2::new(8.0, 4.0);
    style.spacing.interact_size = Vec2::new(30.0, 27.0);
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
    if appearance().medal {
        vis.error_fg_color = warning_text();
    }
    // Keep popups and editable fields opaque for reliable text readability.
    vis.window_fill = if appearance().medal {
        MEDAL_TOOLBAR
    } else if appearance().glass {
        C::from_black_alpha(205)
    } else {
        tone(CARD)
    };
    vis.window_corner_radius = egui::CornerRadius::same(22);
    vis.window_shadow = shadow();
    vis.popup_shadow = shadow();
    vis.panel_fill = surface(BG);
    vis.extreme_bg_color = if appearance().medal {
        MEDAL_FIELD
    } else {
        surface(HOVER)
    };
    vis.faint_bg_color = surface(CARD);
    vis.code_bg_color = surface(SIDEBAR);
    vis.window_stroke = Stroke::new(
        if appearance().medal { 1.0_f32 } else { 1.4_f32 },
        surface(BORDER),
    );
    vis.selection.bg_fill = primary_fill(0.7);
    vis.selection.stroke = Stroke::new(1.0f32, tone(AMBER));
    vis.hyperlink_color = tone(AMBER_HOVER);
    for w in [
        &mut vis.widgets.noninteractive,
        &mut vis.widgets.inactive,
        &mut vis.widgets.hovered,
        &mut vis.widgets.active,
        &mut vis.widgets.open,
    ] {
        w.corner_radius = egui::CornerRadius::same(7);
        w.bg_stroke = Stroke::new(
            if appearance().medal { 0.6_f32 } else { 1.1_f32 },
            surface(BORDER),
        );
        w.fg_stroke = Stroke::new(1.0f32, tone(TEXT));
    }
    vis.widgets.noninteractive.bg_fill = surface(SIDEBAR);
    vis.widgets.noninteractive.weak_bg_fill = surface(SIDEBAR);
    vis.widgets.noninteractive.fg_stroke.color = tone(MUTED);
    vis.widgets.inactive.bg_fill = toolbar_color();
    vis.widgets.inactive.weak_bg_fill = toolbar_color();
    vis.widgets.hovered.bg_fill = surface(HOVER);
    vis.widgets.hovered.weak_bg_fill = surface(HOVER);
    vis.widgets.hovered.bg_stroke.color = if appearance().medal {
        C::WHITE
    } else if appearance().light {
        tone(BORDER)
    } else {
        C::from_white_alpha(230)
    };
    vis.widgets.active.bg_fill = surface(HOVER);
    vis.widgets.active.weak_bg_fill = surface(HOVER);
    vis.widgets.active.bg_stroke.color = tone(AMBER);
    vis.widgets.active.expansion = if appearance().reduced_motion {
        0.0
    } else {
        1.0
    };
    vis.widgets.hovered.expansion = if appearance().reduced_motion {
        0.0
    } else {
        0.6
    };
    vis.widgets.open.bg_fill = surface(HOVER);
    vis.widgets.open.weak_bg_fill = surface(HOVER);
    style.visuals = vis;
    ctx.set_style(style);
}

/// The material is layered onto the DWM acrylic; never sample the desktop.
/// The highlights are geometry, not a second translucent window or a shader.
pub struct GlassFrame {
    frame: egui::Frame,
    radius: u8,
}
impl GlassFrame {
    pub fn inner_margin(mut self, margin: impl Into<egui::Margin>) -> Self {
        self.frame = self.frame.inner_margin(margin);
        self
    }
    pub fn corner_radius(mut self, radius: u8) -> Self {
        self.radius = radius;
        self.frame = self.frame.corner_radius(radius);
        self
    }
    pub fn show<R>(
        self,
        ui: &mut egui::Ui,
        content: impl FnOnce(&mut egui::Ui) -> R,
    ) -> egui::InnerResponse<R> {
        let response = self.frame.show(ui, content);
        let rect = response.response.rect;
        let _ = (rect, self.radius);
        response
    }
}

/// Shared material for all dashboard routes, settings, menus and notifications.
pub fn glass_frame(color: C, radius: u8) -> GlassFrame {
    GlassFrame {
        frame: egui::Frame::new()
            .fill(surface(color))
            .stroke(Stroke::new(
                0.5_f32,
                if appearance().medal {
                    MEDAL_BORDER
                } else {
                    C::from_white_alpha(48)
                },
            ))
            .corner_radius(radius)
            .inner_margin(egui::Margin::same(16)),
        radius,
    }
}

pub fn flat_card() -> egui::Frame {
    egui::Frame::new()
        .fill(surface(CARD))
        .corner_radius(8)
        .inner_margin(10)
}

pub fn card() -> GlassFrame {
    glass_frame(CARD, RADIUS)
}

/// Draw an inner rim and a curved specular highlight without obscuring content.
/// For the opaque/accessibility fallback both are static and neutral.
pub fn edge_finish(p: &egui::Painter, rect: egui::Rect, radius: f32) {
    use egui::{pos2, CornerRadius, Shape, StrokeKind};
    if rect.width() < 12. || rect.height() < 8. {
        return;
    }
    let r = rect.shrink(1.8);
    let radius = (radius - 1.8)
        .max(0.)
        .min(r.height() * 0.5)
        .min(r.width() * 0.5);
    let light = appearance().light;
    p.rect_stroke(
        r,
        CornerRadius::same(radius as u8),
        Stroke::new(
            0.7_f32,
            if light {
                C::from_black_alpha(15)
            } else {
                C::from_white_alpha(60)
            },
        ),
        StrokeKind::Inside,
    );
    let highlight = if light {
        C::from_white_alpha(220)
    } else {
        C::from_white_alpha(if appearance().glass { 235 } else { 145 })
    };
    let mut pts = Vec::with_capacity(11);
    let c = pos2(r.left() + radius, r.top() + radius);
    for i in 0..=8 {
        let t = std::f32::consts::PI + std::f32::consts::FRAC_PI_2 * i as f32 / 8.;
        pts.push(c + Vec2::new(t.cos(), t.sin()) * radius);
    }
    pts.push(pos2(
        (r.left() + r.width() * 0.55).max(r.left() + radius),
        r.top(),
    ));
    p.add(Shape::line(pts, Stroke::new(1.2_f32, highlight)));
    let c = pos2(r.right() - radius, r.bottom() - radius);
    let mut pts = vec![pos2(
        (r.left() + r.width() * 0.54).min(r.right() - radius),
        r.bottom(),
    )];
    for i in 0..=8 {
        let t = std::f32::consts::FRAC_PI_2 * (1. - i as f32 / 8.);
        pts.push(c + Vec2::new(t.cos(), t.sin()) * radius);
    }
    p.add(Shape::line(
        pts,
        Stroke::new(1.05_f32, highlight.gamma_multiply(0.72)),
    ));
}

/// Pure geometry, with the deformation constrained to the stable control rectangle.
fn pill_outline(
    rect: egui::Rect,
    motion: f32,
    anchor: f32,
) -> Option<(egui::Rect, f32, f32, Vec<egui::Pos2>)> {
    use egui::pos2;
    if rect.width() < 12. || rect.height() < 16. {
        return None;
    }
    let r = rect.shrink(1.4);
    let motion = motion.clamp(0., 1.);
    let anchor = anchor.clamp(0.18, 0.82);
    let radius = (r.height() * 0.5 - 1.8).min(r.width() * 0.5).max(1.);
    let top = r.top();
    let bottom = r.bottom() - 4.5;
    let rad = radius.min((bottom - top) * 0.5);
    let mut border = Vec::with_capacity(42);
    let corners = [
        (pos2(r.left() + rad, top + rad), std::f32::consts::PI),
        (pos2(r.right() - rad, top + rad), 1.5 * std::f32::consts::PI),
        (pos2(r.right() - rad, bottom - rad), 0.),
        (
            pos2(r.left() + rad, bottom - rad),
            std::f32::consts::FRAC_PI_2,
        ),
    ];
    for (index, (c, start)) in corners.into_iter().enumerate() {
        if index == 3 {
            // Subtle smooth bulge along the lower edge, as seen in the reference.
            let span = (r.width() - 2. * rad).max(0.);
            for i in 1..16 {
                let t = i as f32 / 16.;
                let distance = ((t - anchor).abs() / 0.40).clamp(0., 1.);
                let dome = (0.5 + 0.5 * (std::f32::consts::PI * distance).cos())
                    * (std::f32::consts::PI * t).sin();
                border.push(pos2(
                    r.right() - rad - span * t,
                    bottom + 4.2 * motion * dome,
                ));
            }
        }
        for i in 0..=8 {
            let t = start + std::f32::consts::FRAC_PI_2 * i as f32 / 8.;
            border.push(c + Vec2::new(t.cos(), t.sin()) * rad);
        }
    }
    Some((r, top, bottom, border))
}

/// An elastic, rounded capsule. All deformation stays inside the stable hit box.
/// One small fan of colored triangles plus strokes; no offscreen buffers or polling.
pub fn liquid_pill(p: &egui::Painter, rect: egui::Rect, fill: C, hover: f32, focus: bool) {
    use egui::{pos2, Mesh, Shape};
    let motion = if appearance().reduced_motion {
        0.
    } else {
        hover.clamp(0., 1.)
    };
    // Use real pointer position, not input injection or screen sampling. Focus and idle use center.
    let anchor = if motion > 0.01 {
        p.ctx()
            .input(|i| i.pointer.hover_pos())
            .filter(|pos| rect.contains(*pos))
            .map_or(0.5, |pos| 1. - (pos.x - rect.left()) / rect.width().max(1.))
    } else {
        0.5
    };
    let Some((r, top, bottom, border)) = pill_outline(rect, motion, anchor) else {
        return;
    };
    let mut mesh = Mesh::default();
    mesh.colored_vertex(pos2(r.center().x, (top + bottom) * 0.5), fill);
    for pt in &border {
        let t = ((pt.y - top) / (bottom - top).max(1.)).clamp(0., 1.);
        let top_tint = C::from_rgba_unmultiplied(245, 245, 245, fill.a());
        let low_tint = C::from_rgba_unmultiplied(18, 18, 18, fill.a());
        let c = if appearance().medal {
            fill
        } else if t < 0.5 {
            blend(fill, top_tint, (1. - 2. * t) * 0.14)
        } else {
            blend(fill, low_tint, (2. * t - 1.) * 0.09)
        };
        mesh.colored_vertex(*pt, c);
    }
    for i in 0..border.len() {
        mesh.add_triangle(0, i as u32 + 1, ((i + 1) % border.len()) as u32 + 1);
    }
    p.add(Shape::mesh(mesh));
    let rim = if appearance().medal && !focus {
        MEDAL_BORDER
    } else if focus {
        tone(AMBER)
    } else if appearance().light {
        tone(BORDER)
    } else {
        C::from_white_alpha((160. + 80. * hover.clamp(0., 1.)) as u8)
    };
    p.add(Shape::closed_line(
        border,
        Stroke::new(if focus { 2.1_f32 } else { 1.35_f32 }, rim),
    ));
}

pub fn secondary(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(12.).strong()).corner_radius(button_radius())
}

pub fn section_title(ui: &mut egui::Ui, name: &str, description: &str) {
    ui.label(RichText::new(name).color(tone(TEXT)).size(29.0).strong());
    if !description.is_empty() {
        ui.label(RichText::new(description).color(tone(MUTED)).size(13.0));
    }
    ui.add_space(14.0);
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
    fn elastic_outline_respects_hit_box_and_moves_towards_hover() {
        let rect = egui::Rect::from_min_size(egui::pos2(20., 40.), egui::vec2(180., 40.));
        let (_, _, _, idle) = pill_outline(rect, 0., 0.5).unwrap();
        let (_, _, _, left) = pill_outline(rect, 1., 0.78).unwrap();
        let (_, _, _, right) = pill_outline(rect, 1., 0.22).unwrap();
        assert_eq!(idle.len(), left.len());
        assert_eq!(left.len(), right.len());
        for p in idle.iter().chain(&left).chain(&right) {
            assert!(rect.contains(*p), "{p:?}");
        }
        let max_y = |points: &[egui::Pos2]| {
            points
                .iter()
                .max_by(|a, b| a.y.total_cmp(&b.y))
                .copied()
                .unwrap()
        };
        assert!(max_y(&left).y > max_y(&idle).y + 1.);
        assert!(max_y(&left).x < max_y(&right).x);
        assert!(pill_outline(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(5., 5.)),
            1.,
            0.5
        )
        .is_none());
    }
    #[test]
    fn medal_palette_uses_exact_opaque_reference_values() {
        APPEARANCE.with(|p| {
            p.set(Appearance {
                medal: true,
                glass: true,
                ..Appearance::default()
            })
        });
        assert_eq!(surface(BG), C::BLACK);
        assert_eq!(surface(SIDEBAR), C::from_rgb(22, 22, 23));
        assert_eq!(surface(CARD), C::from_rgb(22, 22, 23));
        assert_eq!(toolbar_color(), C::from_rgb(31, 31, 32));
        assert_eq!(footer_color(), Some(C::from_rgb(31, 31, 32)));
        assert_eq!(popup_card(), C::from_rgb(40, 40, 41));
        assert_eq!(detail_surface(), C::from_rgb(13, 13, 14));
        assert_eq!(active_rail(), C::from_rgb(63, 63, 64));
        assert_eq!(surface(BORDER), C::from_gray(49));
        assert_eq!(tone(TEXT), C::WHITE);
        assert_eq!(tone(MUTED), C::from_rgb(179, 177, 182));
        assert_eq!(tone(READY), C::from_rgb(191, 248, 62));
        assert_eq!(tone(AMBER), C::WHITE);
        assert_eq!(primary_fill(0.), C::from_rgb(46, 46, 47));
        assert_eq!(primary_ink(), C::WHITE);
        APPEARANCE.with(|p| p.set(Appearance::default()));
    }

    #[test]
    fn clear_glass_controls_are_neutral_and_translucent() {
        APPEARANCE.with(|p| {
            p.set(Appearance {
                glass: true,
                accent: Accent::Clear,
                tint: 20,
                ..Appearance::default()
            })
        });
        let neutral = |c: C| c.r() == c.g() && c.g() == c.b();
        for c in [
            surface(BG),
            surface(SIDEBAR),
            surface(CARD),
            surface(HOVER),
            primary_fill(0.),
            primary_fill(1.),
        ] {
            assert!(neutral(c) && c.a() < 65, "{c:?}");
        }
        assert!(neutral(tone(AMBER)) && neutral(tone(READY)));
        assert_eq!(primary_ink(), tone(TEXT));
        APPEARANCE.with(|p| p.set(Appearance::default()));
    }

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
