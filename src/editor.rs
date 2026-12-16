//! Code input fields with line numbers and shell syntax highlighting.

use crate::design::Palette;
use crate::shell;
use egui::{FontId, Margin, Response, RichText, TextEdit, TextStyle, Ui};

/// Multi-line shell editor with line numbers, syntax highlighting and a
/// vertical scroll area for tall content.
#[allow(clippy::too_many_arguments)]
pub fn code_field(
    ui: &mut Ui,
    palette: &Palette,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    annotation: &str,
    text: &mut String,
    min_rows: usize,
    placeholder: &str,
) -> Response {
    ui.label(RichText::new(label).color(palette.muted).small());
    if !annotation.trim().is_empty() {
        ui.label(RichText::new(annotation).color(palette.accent).small());
    }
    let mut layouter = |ui: &Ui, buffer: &dyn egui::TextBuffer, _wrap_width: f32| {
        let job = shell::layout_job(ui, buffer.as_str(), palette);
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    };
    egui::Frame::NONE
        .fill(palette.field)
        .corner_radius(6.0)
        .stroke(egui::Stroke::new(1.0, palette.border))
        .inner_margin(Margin::symmetric(4, 4))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt(("blazar-code-scroll", &id_salt))
                .max_height(320.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let output = TextEdit::multiline(text)
                        .id_salt(&id_salt)
                        .desired_rows(min_rows.max(1))
                        .desired_width(f32::INFINITY)
                        .frame(egui::Frame::NONE.inner_margin(Margin {
                            left: 38,
                            right: 8,
                            top: 5,
                            bottom: 5,
                        }))
                        .hint_text(placeholder)
                        .layouter(&mut layouter)
                        .show(ui);

                    // Paint line numbers at the start of every logical line.
                    // Using the actual galley rows keeps them aligned even
                    // when long lines wrap.
                    let galley = &output.galley;
                    let rect = output.response.response.rect;
                    let painter = ui.painter().with_clip_rect(rect);
                    let font_id = ui
                        .style()
                        .text_styles
                        .get(&TextStyle::Monospace)
                        .cloned()
                        .unwrap_or_else(|| FontId::monospace(12.5));
                    let color = palette.muted;
                    let x = output.galley_pos.x - 28.0;
                    let mut line = 1usize;
                    let mut at_line_start = true;
                    for row in &galley.rows {
                        if at_line_start {
                            painter.text(
                                egui::pos2(x, output.galley_pos.y + row.pos.y),
                                egui::Align2::RIGHT_TOP,
                                line.to_string(),
                                font_id.clone(),
                                color,
                            );
                            line += 1;
                        }
                        at_line_start = row.ends_with_newline;
                    }
                    output.response.response
                })
                .inner
        })
        .inner
}

/// Multi-line text area that grows with the content and has no line numbers.
pub fn text_area(
    ui: &mut Ui,
    palette: &Palette,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    text: &mut String,
    rows: usize,
    placeholder: &str,
) -> Response {
    ui.label(RichText::new(label).color(palette.muted).small());
    egui::Frame::NONE
        .fill(palette.field)
        .corner_radius(6.0)
        .stroke(egui::Stroke::new(1.0, palette.border))
        .inner_margin(Margin::symmetric(6, 4))
        .show(ui, |ui| {
            TextEdit::multiline(text)
                .id_salt(("blazar-text-area", &id_salt))
                .desired_rows(rows.max(1))
                .desired_width(f32::INFINITY)
                .frame(egui::Frame::NONE)
                .hint_text(placeholder)
                .show(ui)
                .response
                .response
        })
        .inner
}
