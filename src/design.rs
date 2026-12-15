//! Visual design tokens and the egui style built from them.

use egui::{
    Color32, Context, CornerRadius, FontFamily, FontId, Margin, RichText, Stroke, TextStyle,
    ThemePreference, Visuals,
};

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub light: bool,
    pub window_bg: Color32,
    pub panel: Color32,
    pub field: Color32,
    pub menu: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub border: Color32,
    pub accent: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub success: Color32,
    pub warn: Color32,
    pub danger: Color32,
    pub scrim: Color32,
}

impl Palette {
    pub fn for_theme(name: &str) -> Self {
        if name.eq_ignore_ascii_case("light") {
            Self::light()
        } else {
            Self::dark()
        }
    }

    pub fn dark() -> Self {
        Self {
            light: false,
            window_bg: rgb(0x0B, 0x0E, 0x14),
            panel: rgb(0x11, 0x15, 0x1D),
            field: rgb(0x17, 0x1C, 0x26),
            menu: rgb(0x1C, 0x22, 0x30),
            hover: rgb(0x1F, 0x28, 0x37),
            selected: rgb(0x23, 0x31, 0x4D),
            border: rgb(0x25, 0x2D, 0x3D),
            accent: rgb(0x5B, 0x8C, 0xFF),
            text: rgb(0xE7, 0xEC, 0xF3),
            muted: rgb(0x8D, 0x97, 0xA8),
            success: rgb(0x3F, 0xB9, 0x50),
            warn: rgb(0xD2, 0x99, 0x22),
            danger: rgb(0xF8, 0x51, 0x49),
            scrim: Color32::from_rgba_unmultiplied(0, 0, 0, 128),
        }
    }

    pub fn light() -> Self {
        Self {
            light: true,
            window_bg: rgb(0xF4, 0xF6, 0xF9),
            panel: rgb(0xFB, 0xFC, 0xFD),
            field: rgb(0xFF, 0xFF, 0xFF),
            menu: rgb(0xFF, 0xFF, 0xFF),
            hover: rgb(0xED, 0xF1, 0xF8),
            selected: rgb(0xE3, 0xEC, 0xFF),
            border: rgb(0xD9, 0xDF, 0xE9),
            accent: rgb(0x2F, 0x6B, 0xFF),
            text: rgb(0x1B, 0x22, 0x30),
            muted: rgb(0x5C, 0x67, 0x7A),
            success: rgb(0x17, 0x7F, 0x3D),
            warn: rgb(0xA9, 0x67, 0x0F),
            danger: rgb(0xC9, 0x30, 0x2C),
            scrim: Color32::from_rgba_unmultiplied(0x0B, 0x0E, 0x14, 89),
        }
    }

    pub fn on_accent(&self) -> Color32 {
        if self.light {
            Color32::WHITE
        } else {
            self.window_bg
        }
    }

    pub fn tint(color: Color32, alpha: u8) -> Color32 {
        Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
    }
}

fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

pub fn apply(ctx: &Context, light: bool) {
    let palette = if light {
        Palette::light()
    } else {
        Palette::dark()
    };
    let mut visuals = if light {
        Visuals::light()
    } else {
        Visuals::dark()
    };

    visuals.panel_fill = palette.panel;
    visuals.window_fill = palette.menu;
    visuals.extreme_bg_color = palette.field;
    visuals.faint_bg_color = palette.field;
    visuals.text_edit_bg_color = Some(palette.field);
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.hyperlink_color = palette.accent;
    visuals.warn_fg_color = palette.warn;
    visuals.error_fg_color = palette.danger;
    visuals.weak_text_color = Some(palette.muted);
    visuals.selection.bg_fill = palette.selected;
    visuals.selection.stroke = Stroke::new(1.0, palette.text);
    visuals.button_frame = true;

    let corner = CornerRadius::same(6);
    let set_widget = |widget: &mut egui::style::WidgetVisuals,
                      bg: Color32,
                      fg: Color32,
                      stroke_color: Color32| {
        widget.bg_fill = bg;
        widget.weak_bg_fill = bg;
        widget.bg_stroke = Stroke::new(1.0, stroke_color);
        widget.fg_stroke = Stroke::new(1.0, fg);
        widget.corner_radius = corner;
        widget.expansion = 0.0;
    };
    set_widget(
        &mut visuals.widgets.noninteractive,
        palette.panel,
        palette.text,
        palette.border,
    );
    set_widget(
        &mut visuals.widgets.inactive,
        palette.field,
        palette.text,
        palette.border,
    );
    set_widget(
        &mut visuals.widgets.hovered,
        palette.hover,
        palette.text,
        palette.accent,
    );
    set_widget(
        &mut visuals.widgets.active,
        palette.selected,
        palette.text,
        palette.accent,
    );
    set_widget(
        &mut visuals.widgets.open,
        palette.selected,
        palette.text,
        palette.accent,
    );

    ctx.set_theme(if light {
        ThemePreference::Light
    } else {
        ThemePreference::Dark
    });
    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size = egui::vec2(0.0, 30.0);
        style.spacing.window_margin = Margin::same(12);
        style.spacing.menu_margin = Margin::same(8);

        let mut text_styles = style.text_styles.clone();
        text_styles.insert(
            TextStyle::Heading,
            FontId::new(18.0, FontFamily::Proportional),
        );
        text_styles.insert(TextStyle::Body, FontId::new(13.0, FontFamily::Proportional));
        text_styles.insert(
            TextStyle::Button,
            FontId::new(13.0, FontFamily::Proportional),
        );
        text_styles.insert(
            TextStyle::Small,
            FontId::new(11.5, FontFamily::Proportional),
        );
        text_styles.insert(
            TextStyle::Monospace,
            FontId::new(12.5, FontFamily::Monospace),
        );
        style.text_styles = text_styles;
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Icon {
    Menu,
    Plus,
    Close,
    Split,
    Broadcast,
    Server,
    Key,
    Theme,
    Events,
    More,
    Dashboard,
    Settings,
    Sessions,
    Deploy,
    Group,
    Refresh,
    ChevronDown,
    Play,
    Drag,
}

pub fn brand_logo(ui: &mut egui::Ui, palette: &Palette) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 6.0, palette.accent);
    let center = rect.center();
    let stroke = Stroke::new(1.6, palette.on_accent());
    ui.painter().line_segment(
        [
            egui::pos2(center.x - 6.0, center.y - 4.0),
            egui::pos2(center.x - 1.0, center.y),
        ],
        stroke,
    );
    ui.painter().line_segment(
        [
            egui::pos2(center.x - 1.0, center.y),
            egui::pos2(center.x - 6.0, center.y + 4.0),
        ],
        stroke,
    );
    ui.painter().line_segment(
        [
            egui::pos2(center.x + 1.0, center.y + 4.0),
            egui::pos2(center.x + 6.0, center.y + 4.0),
        ],
        stroke,
    );
}

pub fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.0, color);
}

fn draw_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    icon: Icon,
    color: Color32,
    palette: &Palette,
) {
    let center = rect.center();
    let stroke = Stroke::new(1.5, color);
    match icon {
        Icon::Menu => {
            for dy in [-4.5, 0.0, 4.5] {
                painter.line_segment(
                    [
                        egui::pos2(center.x - 6.0, center.y + dy),
                        egui::pos2(center.x + 6.0, center.y + dy),
                    ],
                    stroke,
                );
            }
        }
        Icon::Plus => {
            painter.line_segment(
                [
                    egui::pos2(center.x - 6.0, center.y),
                    egui::pos2(center.x + 6.0, center.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x, center.y - 6.0),
                    egui::pos2(center.x, center.y + 6.0),
                ],
                stroke,
            );
        }
        Icon::Close => {
            painter.line_segment(
                [
                    egui::pos2(center.x - 5.0, center.y - 5.0),
                    egui::pos2(center.x + 5.0, center.y + 5.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x + 5.0, center.y - 5.0),
                    egui::pos2(center.x - 5.0, center.y + 5.0),
                ],
                stroke,
            );
        }
        Icon::Split => {
            let outer = egui::Rect::from_center_size(center, egui::vec2(14.0, 12.0));
            painter.rect_stroke(outer, 2.0, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [
                    egui::pos2(center.x, center.y - 5.0),
                    egui::pos2(center.x, center.y + 5.0),
                ],
                stroke,
            );
        }
        Icon::Broadcast => {
            painter.circle_filled(egui::pos2(center.x - 4.0, center.y), 2.0, color);
            for radius in [8.0_f32, 12.0] {
                let mut points = Vec::new();
                for i in 0..=12 {
                    let t = i as f32 / 12.0;
                    let angle = -0.75 + 1.5 * t;
                    points.push(egui::pos2(
                        center.x - 4.0 + radius * angle.cos(),
                        center.y + radius * angle.sin(),
                    ));
                }
                painter.line(points, stroke);
            }
        }
        Icon::Server => {
            for dy in [-5.0, 5.0] {
                let rack = egui::Rect::from_center_size(
                    egui::pos2(center.x, center.y + dy),
                    egui::vec2(16.0, 7.0),
                );
                painter.rect_stroke(rack, 2.0, stroke, egui::StrokeKind::Inside);
                painter.circle_filled(egui::pos2(rack.min.x + 4.0, rack.center().y), 1.2, color);
            }
        }
        Icon::Key => {
            painter.circle_stroke(egui::pos2(center.x - 4.0, center.y - 3.0), 3.5, stroke);
            painter.line_segment(
                [
                    egui::pos2(center.x - 1.5, center.y - 0.5),
                    egui::pos2(center.x + 6.0, center.y + 5.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x + 3.0, center.y + 2.0),
                    egui::pos2(center.x + 5.0, center.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x + 5.5, center.y + 4.5),
                    egui::pos2(center.x + 7.5, center.y + 2.5),
                ],
                stroke,
            );
        }
        Icon::Theme => {
            if palette.light {
                painter.circle_stroke(center, 4.5, stroke);
                for i in 0..8 {
                    let angle = i as f32 * std::f32::consts::TAU / 8.0;
                    painter.line_segment(
                        [
                            egui::pos2(center.x + 6.5 * angle.cos(), center.y + 6.5 * angle.sin()),
                            egui::pos2(center.x + 8.5 * angle.cos(), center.y + 8.5 * angle.sin()),
                        ],
                        stroke,
                    );
                }
            } else {
                painter.circle_filled(center, 7.0, color);
                painter.circle_filled(
                    egui::pos2(center.x + 3.5, center.y - 2.0),
                    6.0,
                    palette.panel,
                );
            }
        }
        Icon::Events => {
            for (dy, width) in [(-4.5, 10.0), (0.0, 8.0), (4.5, 12.0)] {
                painter.line_segment(
                    [
                        egui::pos2(center.x - 6.0, center.y + dy),
                        egui::pos2(center.x - 6.0 + width, center.y + dy),
                    ],
                    stroke,
                );
            }
        }
        Icon::More => {
            for dx in [-5.0, 0.0, 5.0] {
                painter.circle_filled(egui::pos2(center.x + dx, center.y), 1.4, color);
            }
        }
        Icon::Dashboard => {
            for (dx, dy, w, h) in [
                (-4.5, -4.5, 5.0, 5.0),
                (1.5, -4.5, 5.0, 3.0),
                (-4.5, 1.5, 4.0, 5.0),
                (1.5, 0.5, 5.0, 6.0),
            ] {
                let cell = egui::Rect::from_min_size(
                    egui::pos2(center.x + dx, center.y + dy),
                    egui::vec2(w, h),
                );
                painter.rect_filled(cell, 1.5, color);
            }
        }
        Icon::Settings => {
            painter.circle_stroke(center, 4.5, stroke);
            painter.circle_filled(center, 1.6, color);
            for i in 0..8 {
                let angle = i as f32 * std::f32::consts::TAU / 8.0;
                painter.line_segment(
                    [
                        egui::pos2(center.x + 5.0 * angle.cos(), center.y + 5.0 * angle.sin()),
                        egui::pos2(center.x + 7.0 * angle.cos(), center.y + 7.0 * angle.sin()),
                    ],
                    stroke,
                );
            }
        }
        Icon::Sessions => {
            painter.circle_stroke(center, 6.0, stroke);
            painter.line_segment([center, egui::pos2(center.x, center.y - 3.5)], stroke);
            painter.line_segment([center, egui::pos2(center.x + 3.0, center.y + 1.5)], stroke);
        }
        Icon::Deploy => {
            painter.line_segment(
                [
                    egui::pos2(center.x, center.y - 6.0),
                    egui::pos2(center.x, center.y + 1.5),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x - 3.5, center.y - 2.5),
                    egui::pos2(center.x, center.y - 6.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x + 3.5, center.y - 2.5),
                    egui::pos2(center.x, center.y - 6.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x - 6.0, center.y + 4.0),
                    egui::pos2(center.x - 6.0, center.y + 6.5),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x - 6.0, center.y + 6.5),
                    egui::pos2(center.x + 6.0, center.y + 6.5),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x + 6.0, center.y + 6.5),
                    egui::pos2(center.x + 6.0, center.y + 4.0),
                ],
                stroke,
            );
        }
        Icon::Group => {
            painter.circle_stroke(egui::pos2(center.x - 3.0, center.y - 3.0), 2.2, stroke);
            painter.circle_stroke(egui::pos2(center.x + 3.0, center.y - 3.0), 2.2, stroke);
            painter.line_segment(
                [
                    egui::pos2(center.x - 6.0, center.y + 5.0),
                    egui::pos2(center.x, center.y + 2.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x, center.y + 2.0),
                    egui::pos2(center.x + 6.0, center.y + 5.0),
                ],
                stroke,
            );
        }
        Icon::Refresh => {
            let radius = 5.5;
            let mut points = Vec::new();
            for i in 0..=20 {
                let angle = -1.2 + (std::f32::consts::TAU - 1.0) * i as f32 / 20.0;
                points.push(egui::pos2(
                    center.x + radius * angle.cos(),
                    center.y + radius * angle.sin(),
                ));
            }
            painter.line(points, stroke);
            painter.line_segment(
                [
                    egui::pos2(center.x + 4.0, center.y - 4.5),
                    egui::pos2(center.x + 5.5, center.y - 4.5),
                ],
                stroke,
            );
        }
        Icon::ChevronDown => {
            painter.line_segment(
                [
                    egui::pos2(center.x - 4.0, center.y - 2.0),
                    egui::pos2(center.x, center.y + 2.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x, center.y + 2.0),
                    egui::pos2(center.x + 4.0, center.y - 2.0),
                ],
                stroke,
            );
        }
        Icon::Play => {
            let points = vec![
                egui::pos2(center.x - 3.5, center.y - 5.0),
                egui::pos2(center.x + 5.0, center.y),
                egui::pos2(center.x - 3.5, center.y + 5.0),
            ];
            painter.add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
        }
        Icon::Drag => {
            for dx in [-3.5, 0.0, 3.5] {
                for dy in [-4.0, 0.0, 4.0] {
                    painter.circle_filled(egui::pos2(center.x + dx, center.y + dy), 1.1, color);
                }
            }
        }
    }
}

/// A macOS-style tab pill: the title and the close glyph live inside one pill.
/// Returns `(selected, close_clicked)`.
pub fn tab_pill(
    ui: &mut egui::Ui,
    palette: &Palette,
    id: u64,
    title: &str,
    active: bool,
) -> (bool, bool) {
    let short = if title.chars().count() > 24 {
        format!("{}…", title.chars().take(23).collect::<String>())
    } else {
        title.to_owned()
    };
    let text_color = if active { palette.text } else { palette.muted };
    let font = FontId::new(12.5, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(short.clone(), font, text_color);
    let text_width = galley.size().x.min(230.0);
    let width = (text_width + 44.0).clamp(82.0, 280.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 28.0), egui::Sense::click());
    let close_rect = egui::Rect::from_min_max(
        egui::pos2(rect.max.x - 24.0, rect.min.y + 4.0),
        egui::pos2(rect.max.x - 2.0, rect.max.y - 4.0),
    );
    let close = ui.interact(
        close_rect,
        ui.make_persistent_id(("blazar-tab-close", id)),
        egui::Sense::click(),
    );
    let hovered = response.hovered() || close.hovered();
    let fill = if active {
        palette.selected
    } else if hovered {
        palette.hover
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 8.0, fill);
    }
    if active {
        ui.painter().rect_stroke(
            rect,
            8.0,
            Stroke::new(1.0, palette.border),
            egui::StrokeKind::Inside,
        );
    }
    let text_pos = egui::pos2(rect.min.x + 10.0, rect.center().y - galley.size().y * 0.5);
    let clipped = ui.painter().with_clip_rect(egui::Rect::from_min_max(
        rect.min,
        egui::pos2(rect.max.x - 26.0, rect.max.y),
    ));
    clipped.galley(text_pos, galley, text_color);
    if close.hovered() {
        ui.painter()
            .circle_filled(close_rect.center(), 8.0, Palette::tint(palette.danger, 48));
    }
    let icon_color = if close.hovered() {
        palette.danger
    } else if active || hovered {
        palette.muted
    } else {
        Palette::tint(palette.muted, 90)
    };
    let c = close_rect.center();
    ui.painter().line_segment(
        [
            egui::pos2(c.x - 3.2, c.y - 3.2),
            egui::pos2(c.x + 3.2, c.y + 3.2),
        ],
        Stroke::new(1.4, icon_color),
    );
    ui.painter().line_segment(
        [
            egui::pos2(c.x + 3.2, c.y - 3.2),
            egui::pos2(c.x - 3.2, c.y + 3.2),
        ],
        Stroke::new(1.4, icon_color),
    );
    let response = response.on_hover_text(title);
    let close_clicked = close.on_hover_text("Закрыть вкладку").clicked();
    let selected = response.clicked() && !close_clicked;
    (selected, close_clicked)
}

/// A framed, selectable but not editable text block (read-only "text field").
pub fn readonly_field(
    ui: &mut egui::Ui,
    palette: &Palette,
    text: &str,
    max_height: f32,
) -> egui::Response {
    egui::Frame::NONE
        .fill(palette.field)
        .corner_radius(6.0)
        .stroke(Stroke::new(1.0, palette.border))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .max_height(max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(text)
                                .family(FontFamily::Monospace)
                                .size(12.0)
                                .color(palette.text),
                        )
                        .selectable(true)
                        .wrap(),
                    )
                });
        })
        .response
}

pub fn icon_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    icon: Icon,
    active: bool,
    tooltip: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::click());
    let hovered = response.hovered();
    let background = if active {
        if icon == Icon::Broadcast {
            palette.accent
        } else {
            palette.selected
        }
    } else if hovered {
        palette.hover
    } else {
        Color32::TRANSPARENT
    };
    if background != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 6.0, background);
    }
    let color = if active && icon == Icon::Broadcast {
        palette.on_accent()
    } else if active {
        palette.accent
    } else if hovered {
        palette.text
    } else {
        palette.muted
    };
    draw_icon(ui.painter(), rect, icon, color, palette);
    response.on_hover_text(tooltip)
}
