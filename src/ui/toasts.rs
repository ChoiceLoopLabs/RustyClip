use super::theme::{self, Icon, AMBER, LIVE, READY, TEXT};
use eframe::egui::{self, vec2, Align2, Area, Color32, Id, Margin, Order, RichText, Sense};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

struct Toast {
    text: String,
    until: Instant,
    kind: Kind,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Info,
    Success,
    Warning,
}
fn classify_toast(text: &str) -> Kind {
    let lower = text.to_ascii_lowercase();
    if [
        "couldn't",
        "failed",
        "error",
        "not saved",
        "denied",
        "unavailable",
        "disconnected",
        "not connected",
        "could not",
        "connection closed",
        "lost connection",
        "not copied",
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
    }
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
        let kind = classify_toast(&t);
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
                    let opacity = if theme::appearance().reduced_motion {
                        1.
                    } else {
                        (seconds / 0.22).clamp(0., 1.)
                    };
                    ui.scope(|ui| {
                        ui.multiply_opacity(opacity);
                        theme::card()
                            .corner_radius(if theme::appearance().medal { 8 } else { 24 })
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
                                            100_u8,
                                            Color32::from_white_alpha(28),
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
        let near_expiry = !theme::appearance().reduced_motion
            && self
                .items
                .iter()
                .any(|x| x.until.saturating_duration_since(now) < Duration::from_millis(250));
        ctx.request_repaint_after(Duration::from_millis(if near_expiry { 18 } else { 130 }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn negative_connection_is_never_success() {
        assert_eq!(classify_toast("Recorder disconnected"), Kind::Warning);
        assert_eq!(classify_toast("Drive not connected"), Kind::Warning);
        assert_eq!(classify_toast("Clip not saved"), Kind::Warning);
        assert_eq!(classify_toast("Drive connected"), Kind::Success);
        assert_eq!(classify_toast("Clip saved"), Kind::Success);
    }
}
