use super::theme::{self, Icon, AMBER, BORDER, CARD, LIVE, READY, TEXT};
use eframe::egui::{
    self, vec2, Align2, Area, Color32, Frame, Id, Margin, Order, RichText, Sense, Stroke,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

struct Toast {
    text: String,
    until: Instant,
    kind: Kind,
}
#[derive(Clone, Copy)]
enum Kind {
    Info,
    Success,
    Warning,
}
#[derive(Default)]
pub struct Toasts {
    items: VecDeque<Toast>,
}

impl Toasts {
    pub fn push(&mut self, text: String) {
        let t: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(300)
            .collect();
        if t.trim().is_empty() {
            return;
        }
        let n = Instant::now();
        if let Some(last) = self.items.back_mut() {
            if last.text == t {
                last.until = n + Duration::from_secs(5);
                return;
            }
        }
        let lower = t.to_ascii_lowercase();
        let kind = if [
            "couldn't",
            "failed",
            "error",
            "not saved",
            "denied",
            "unavailable",
        ]
        .iter()
        .any(|w| lower.contains(w))
        {
            Kind::Warning
        } else if ["saved", "copied", "connected", "done"]
            .iter()
            .any(|w| lower.contains(w))
        {
            Kind::Success
        } else {
            Kind::Info
        };
        self.items.push_back(Toast {
            text: t,
            until: n + Duration::from_secs(5),
            kind,
        });
        if self.items.len() > 3 {
            self.items.pop_front();
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        self.items.retain(|t| t.until > now);
        if self.items.is_empty() {
            return;
        }
        let mut close = None;
        Area::new(Id::new("rimfall-toasts"))
            .order(Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, [-20., -20.])
            .show(ctx, |ui| {
                ui.set_width(330.);
                for (idx, item) in self.items.iter().enumerate() {
                    let (tint, sym) = match item.kind {
                        Kind::Success => (theme::tone(READY), Icon::Check),
                        Kind::Warning => (theme::tone(LIVE), Icon::Warning),
                        Kind::Info => (theme::tone(AMBER), Icon::Mark),
                    };
                    let seconds = item.until.saturating_duration_since(now).as_secs_f32();
                    let opacity = (seconds / 0.22).clamp(0., 1.);
                    ui.scope(|ui| {
                        ui.multiply_opacity(opacity);
                        Frame::new()
                            .fill(theme::surface(CARD))
                            .stroke(Stroke::new(1.0f32, theme::surface(BORDER)))
                            .corner_radius(9_u8)
                            .inner_margin(Margin::symmetric(10, 9))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (r, _) =
                                        ui.allocate_exact_size(vec2(19., 19.), Sense::hover());
                                    theme::icon(ui.painter(), sym, r, tint);
                                    ui.allocate_ui(vec2(222., 0.), |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&item.text)
                                                    .color(theme::tone(TEXT))
                                                    .size(12.5),
                                            )
                                            .wrap(),
                                        );
                                    });
                                    let (hit, res) =
                                        ui.allocate_exact_size(vec2(25., 25.), Sense::click());
                                    res.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::WidgetType::Button,
                                            true,
                                            "Dismiss notification",
                                        )
                                    });
                                    if res.hovered() {
                                        ui.painter().rect_filled(
                                            hit,
                                            5_u8,
                                            Color32::from_white_alpha(12),
                                        );
                                    }
                                    theme::icon(
                                        ui.painter(),
                                        Icon::Close,
                                        hit.shrink(5.),
                                        theme::tone(TEXT),
                                    );
                                    if res.clicked() {
                                        close = Some(idx);
                                    }
                                });
                            });
                    });
                    ui.add_space(4.);
                }
            });
        if let Some(i) = close {
            self.items.remove(i);
        }
        let near_expiry = self
            .items
            .iter()
            .any(|x| x.until.saturating_duration_since(now) < Duration::from_millis(250));
        ctx.request_repaint_after(Duration::from_millis(if near_expiry { 18 } else { 130 }));
    }
}
