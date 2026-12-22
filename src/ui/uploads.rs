//! Queue dashboard. The background app owns all queue mutations and byte counters.
use crate::ui_model::{ClipStatus, Snapshot, UiCommand, UploadRow};
use eframe::egui::{self, Align, Color32, Frame, Layout, Margin, RichText, ScrollArea, Ui};
use std::sync::mpsc::Sender;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    Active,
    Failed,
    Uploaded,
}

#[derive(Default)]
pub struct UploadsView {
    filter: Filter,
    command_error: bool,
}

impl UploadsView {
    pub fn show(&mut self, ui: &mut Ui, snapshot: &Snapshot, commands: &Sender<UiCommand>) {
        let uploads = &snapshot.uploads;
        let active = uploads
            .iter()
            .filter(|row| matches!(row.status, ClipStatus::Queued | ClipStatus::Uploading))
            .count();
        let failed = uploads
            .iter()
            .filter(|row| matches!(row.status, ClipStatus::Failed))
            .count();
        let completed = uploads
            .iter()
            .filter(|row| matches!(row.status, ClipStatus::Uploaded))
            .count();

        ui.horizontal(|ui| {
            ui.heading("Uploads");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add_enabled(completed > 0, egui::Button::new("Clear completed"))
                    .on_hover_text("Remove completed entries from this list. Local clips and Drive files stay in place.")
                    .clicked()
                {
                    self.command_error = commands.send(UiCommand::ClearCompleted).is_err();
                }
            });
        });
        ui.label(RichText::new("Clips are saved locally before anything is uploaded.").weak());
        ui.add_space(12.0);
        ui.horizontal_wrapped(|ui| {
            for (filter, label) in [
                (Filter::All, format!("All · {}", uploads.len())),
                (Filter::Active, format!("Active · {active}")),
                (Filter::Failed, format!("Needs attention · {failed}")),
                (Filter::Uploaded, format!("Uploaded · {completed}")),
            ] {
                if ui.selectable_label(self.filter == filter, label).clicked() {
                    self.filter = filter;
                }
            }
        });
        ui.add_space(8.0);
        if self.command_error {
            ui.colored_label(
                ui.visuals().error_fg_color,
                "The tray utility is not responding. Open it again and retry.",
            );
        }
        let visible = uploads
            .iter()
            .filter(|row| match self.filter {
                Filter::All => true,
                Filter::Active => matches!(row.status, ClipStatus::Queued | ClipStatus::Uploading),
                Filter::Failed => matches!(row.status, ClipStatus::Failed),
                Filter::Uploaded => matches!(row.status, ClipStatus::Uploaded),
            })
            .collect::<Vec<_>>();
        if visible.is_empty() {
            surface(ui).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let (title, message) = match self.filter {
                    Filter::All => (
                        "No uploads yet",
                        "Save a replay to see it here. Drive uploads appear after you enable them.",
                    ),
                    Filter::Active => (
                        "Nothing uploading",
                        "New queued or running uploads will appear here.",
                    ),
                    Filter::Failed => (
                        "Nothing needs a retry",
                        "Failed uploads will appear here without deleting their local clips.",
                    ),
                    Filter::Uploaded => (
                        "No completed uploads",
                        "Completed Drive uploads will appear here.",
                    ),
                };
                ui.label(RichText::new(title).strong());
                ui.label(RichText::new(message).weak());
            });
            return;
        }

        ScrollArea::vertical()
            .id_salt("upload-queue-rows")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for row in visible {
                    ui.push_id(&row.id, |ui| {
                        let retry = self.row(ui, row);
                        if retry {
                            self.command_error = commands
                                .send(UiCommand::RetryUpload(row.id.clone()))
                                .is_err();
                        }
                    });
                    ui.add_space(7.0);
                }
            });
    }

    fn row(&self, ui: &mut Ui, row: &UploadRow) -> bool {
        let mut retry = false;
        surface(ui).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if matches!(row.status, ClipStatus::Failed) {
                    retry = ui
                        .button("Retry")
                        .on_hover_text("Requeue this clip. The existing local file is reused.")
                        .clicked();
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let (label, color) = status_label(ui, &row.status);
                    ui.label(RichText::new(label).strong().color(color));
                    ui.separator();
                    let title = display_text(&row.title, 210);
                    ui.add(egui::Label::new(RichText::new(&title).strong()).truncate())
                        .on_hover_text(&title);
                });
            });
            if matches!(row.status, ClipStatus::Uploading) && row.bytes_total > 0 {
                let done = row.bytes_done.min(row.bytes_total);
                let ratio = (done as f64 / row.bytes_total as f64) as f32;
                ui.add(
                    egui::ProgressBar::new(ratio)
                        .desired_width(ui.available_width())
                        .show_percentage(),
                );
                let rate = if row.bytes_per_sec > 0 {
                    format!(" · {}/s", bytes(row.bytes_per_sec))
                } else {
                    String::new()
                };
                ui.label(
                    RichText::new(format!(
                        "{} / {}{rate}",
                        bytes(done),
                        bytes(row.bytes_total)
                    ))
                    .small()
                    .weak(),
                );
            } else if matches!(row.status, ClipStatus::Uploading) {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Starting upload…").small().weak());
                });
            }

            let detail = display_text(&row.message, 500);
            if !detail.trim().is_empty() {
                ui.label(RichText::new(detail).small().weak());
            }
        });
        retry
    }
}

fn surface(ui: &Ui) -> Frame {
    Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(14)
        .inner_margin(Margin::same(12))
}

fn status_label(ui: &Ui, status: &ClipStatus) -> (&'static str, Color32) {
    let light = !ui.visuals().dark_mode;
    match status {
        ClipStatus::Local => ("Local", ui.visuals().text_color()),
        ClipStatus::Queued => (
            "Queued",
            if light {
                Color32::from_rgb(113, 70, 13)
            } else {
                Color32::from_rgb(244, 191, 102)
            },
        ),
        ClipStatus::Uploading => (
            "Uploading",
            if light {
                Color32::from_rgb(28, 79, 159)
            } else {
                Color32::from_rgb(130, 176, 255)
            },
        ),
        ClipStatus::Uploaded => (
            "Uploaded",
            if light {
                Color32::from_rgb(23, 111, 66)
            } else {
                Color32::from_rgb(108, 212, 151)
            },
        ),
        ClipStatus::Failed => ("Failed", ui.visuals().error_fg_color),
    }
}

pub(super) fn display_text(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let mut clean: String = chars
        .by_ref()
        .take(max_chars)
        .map(|c| {
            if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    if chars.next().is_some() {
        clean.push('…');
    }
    clean
}

fn bytes(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * KB;
    const GB: u64 = MB * KB;
    match n {
        GB.. => format!("{:.1} GiB", n as f64 / GB as f64),
        MB.. => format!("{:.1} MiB", n as f64 / MB as f64),
        KB.. => format!("{:.1} KiB", n as f64 / KB as f64),
        n => format!("{n} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upload_counters_use_binary_units_and_unicode_safe_truncation() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1_048_576), "1.0 MiB");
        assert_eq!(display_text("a\u{202e}\nb☄", 4), "a  b…");
    }
}
