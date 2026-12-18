//! Visual design tokens and the egui style built from them.

use egui::{
    Color32, Context, CornerRadius, FontFamily, FontId, Margin, RichText, Role, Stroke, TextStyle,
    ThemePreference, Visuals, WidgetInfo,
};
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeStyle {
    Standard,
    /// Ubuntu/Yaru window chrome: flat headerbar buttons, round window
    /// controls and orange tab underlines.
    Ubuntu,
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub light: bool,
    pub style: ThemeStyle,
    pub window_bg: Color32,
    pub panel: Color32,
    pub field: Color32,
    pub menu: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub border: Color32,
    /// Border for interactive controls (inputs, combos, secondary buttons):
    /// at least 3:1 against the panel so controls are visible.
    pub border_control: Color32,
    pub accent: Color32,
    /// Foreground-safe accent for text/icons on panel/field/selected.
    pub accent_text: Color32,
    pub text: Color32,
    pub muted: Color32,
    /// Secondary text on a selected surface (>=4.5:1).
    pub muted_selected: Color32,
    pub success: Color32,
    pub success_text: Color32,
    pub warn: Color32,
    pub warn_text: Color32,
    pub danger: Color32,
    pub danger_text: Color32,
    pub scrim: Color32,
}

pub const THEMES: &[(&str, &str, bool)] = &[
    ("dracula", "Dracula", false),
    ("one-dark", "One Dark", false),
    ("nord", "Nord", false),
    ("ubuntu", "Ubuntu", false),
    ("solarized-light", "Solarized Light", true),
    ("github-light", "GitHub Light", true),
    ("graphite", "Graphite", false),
];

pub fn normalize_theme_name(name: &str) -> &'static str {
    match name.trim().to_ascii_lowercase().as_str() {
        "dark" | "darkula" | "dracula" | "default" | "" => "dracula",
        "one-dark" | "onedark" | "one dark" => "one-dark",
        "nord" => "nord",
        "ubuntu" | "ubuntu-terminal" | "ubuntu terminal" | "ubuntu-dark" | "yaru" => "ubuntu",
        "solarized-light" | "solarized" | "solarized light" => "solarized-light",
        "light" | "github-light" | "github light" | "github" => "github-light",
        "graphite" | "graphite-dark" => "graphite",
        _ => "dracula",
    }
}

pub fn theme_label(name: &str) -> &'static str {
    let normalized = normalize_theme_name(name);
    THEMES
        .iter()
        .find(|(id, _, _)| *id == normalized)
        .map(|(_, label, _)| *label)
        .unwrap_or("Dracula")
}

pub fn next_theme(name: &str) -> &'static str {
    let current = normalize_theme_name(name);
    let index = THEMES
        .iter()
        .position(|(id, _, _)| *id == current)
        .unwrap_or(0);
    THEMES[(index + 1) % THEMES.len()].0
}

impl Palette {
    pub fn for_theme(name: &str) -> Self {
        match normalize_theme_name(name) {
            "one-dark" => Self::one_dark(),
            "nord" => Self::nord(),
            "ubuntu" => Self::ubuntu(),
            "solarized-light" => Self::solarized_light(),
            "github-light" => Self::github_light(),
            "graphite" => Self::graphite(),
            _ => Self::dracula(),
        }
    }

    pub fn dracula() -> Self {
        Self {
            light: false,
            style: ThemeStyle::Standard,
            window_bg: rgb(0x1E, 0x1F, 0x29),
            panel: rgb(0x21, 0x22, 0x2C),
            field: rgb(0x28, 0x2A, 0x36),
            menu: rgb(0x19, 0x1A, 0x21),
            hover: rgb(0x34, 0x37, 0x46),
            selected: rgb(0x44, 0x47, 0x5A),
            border: rgb(0x3B, 0x3E, 0x52),
            border_control: rgb(0xB6, 0xBC, 0xD2),
            accent: rgb(0xD0, 0xB0, 0xFF),
            accent_text: rgb(0xD0, 0xB0, 0xFF),
            text: rgb(0xF8, 0xF8, 0xF2),
            muted: rgb(0xB6, 0xBC, 0xD2),
            muted_selected: rgb(0xF8, 0xF8, 0xF2),
            success: rgb(0x50, 0xFA, 0x7B),
            success_text: rgb(0x50, 0xFA, 0x7B),
            warn: rgb(0xFF, 0xB8, 0x6C),
            warn_text: rgb(0xFF, 0xB8, 0x6C),
            danger: rgb(0xFF, 0xA0, 0xA0),
            danger_text: rgb(0xFF, 0xA0, 0xA0),
            scrim: Color32::from_rgba_unmultiplied(0, 0, 0, 128),
        }
    }

    pub fn one_dark() -> Self {
        Self {
            light: false,
            style: ThemeStyle::Standard,
            window_bg: rgb(0x1E, 0x22, 0x27),
            panel: rgb(0x21, 0x25, 0x2B),
            field: rgb(0x28, 0x2C, 0x34),
            menu: rgb(0x18, 0x1A, 0x1F),
            hover: rgb(0x2C, 0x31, 0x3A),
            selected: rgb(0x3E, 0x44, 0x51),
            border: rgb(0x3E, 0x44, 0x51),
            border_control: rgb(0xB0, 0xB6, 0xC2),
            accent: rgb(0x80, 0xC0, 0xFF),
            accent_text: rgb(0x80, 0xC0, 0xFF),
            text: rgb(0xAB, 0xB2, 0xBF),
            muted: rgb(0xB0, 0xB6, 0xC2),
            muted_selected: rgb(0xAB, 0xB2, 0xBF),
            success: rgb(0x98, 0xC3, 0x79),
            success_text: rgb(0x98, 0xC3, 0x79),
            warn: rgb(0xE5, 0xC0, 0x7B),
            warn_text: rgb(0xE5, 0xC0, 0x7B),
            danger: rgb(0xFF, 0x9A, 0xA4),
            danger_text: rgb(0xFF, 0x9A, 0xA4),
            scrim: Color32::from_rgba_unmultiplied(0, 0, 0, 128),
        }
    }

    pub fn nord() -> Self {
        Self {
            light: false,
            style: ThemeStyle::Standard,
            window_bg: rgb(0x24, 0x29, 0x33),
            panel: rgb(0x2E, 0x34, 0x40),
            field: rgb(0x3B, 0x42, 0x52),
            menu: rgb(0x23, 0x28, 0x31),
            hover: rgb(0x3B, 0x42, 0x52),
            selected: rgb(0x43, 0x4C, 0x5E),
            border: rgb(0x4C, 0x56, 0x6A),
            border_control: rgb(0xBC, 0xC4, 0xD4),
            accent: rgb(0xA6, 0xD8, 0xE8),
            accent_text: rgb(0xA6, 0xD8, 0xE8),
            text: rgb(0xEC, 0xEF, 0xF4),
            muted: rgb(0xBC, 0xC4, 0xD4),
            muted_selected: rgb(0xEC, 0xEF, 0xF4),
            success: rgb(0xB4, 0xD2, 0x9C),
            success_text: rgb(0xB4, 0xD2, 0x9C),
            warn: rgb(0xEB, 0xCB, 0x8B),
            warn_text: rgb(0xEB, 0xCB, 0x8B),
            danger: rgb(0xFF, 0xA8, 0xB0),
            danger_text: rgb(0xFF, 0xA8, 0xB0),
            scrim: Color32::from_rgba_unmultiplied(0, 0, 0, 128),
        }
    }

    /// Ubuntu 22.04+ Yaru dark chrome with the aubergine terminal background.
    pub fn ubuntu() -> Self {
        Self {
            light: false,
            style: ThemeStyle::Ubuntu,
            window_bg: rgb(0x18, 0x18, 0x18),
            panel: rgb(0x2B, 0x2B, 0x2B),
            field: rgb(0x3D, 0x3D, 0x3D),
            menu: rgb(0x1D, 0x1D, 0x1D),
            hover: rgb(0x4A, 0x4A, 0x4A),
            selected: rgb(0x5E, 0x27, 0x50),
            border: rgb(0x4A, 0x4A, 0x4A),
            border_control: rgb(0xAE, 0xA7, 0x9F),
            accent: rgb(0xFF, 0x8C, 0x5A),
            accent_text: rgb(0xFF, 0x8C, 0x5A),
            text: rgb(0xF7, 0xF7, 0xF7),
            muted: rgb(0xAE, 0xA7, 0x9F),
            muted_selected: rgb(0xF7, 0xF7, 0xF7),
            success: rgb(0x8A, 0xE2, 0x34),
            success_text: rgb(0x8A, 0xE2, 0x34),
            warn: rgb(0xF9, 0x9B, 0x11),
            warn_text: rgb(0xF9, 0x9B, 0x11),
            danger: rgb(0xFF, 0x9A, 0x9A),
            danger_text: rgb(0xFF, 0x9A, 0x9A),
            scrim: Color32::from_rgba_unmultiplied(0, 0, 0, 140),
        }
    }

    pub fn solarized_light() -> Self {
        Self {
            light: true,
            style: ThemeStyle::Standard,
            window_bg: rgb(0xEE, 0xE8, 0xD5),
            panel: rgb(0xFD, 0xF6, 0xE3),
            field: rgb(0xFF, 0xFB, 0xF0),
            menu: rgb(0xF5, 0xEF, 0xD9),
            hover: rgb(0xEE, 0xE8, 0xD5),
            selected: rgb(0xE4, 0xDD, 0xC8),
            border: rgb(0xD8, 0xD1, 0xBC),
            border_control: rgb(0x93, 0x87, 0x6A),
            accent: rgb(0x1A, 0x5F, 0xA8),
            accent_text: rgb(0x1A, 0x5F, 0xA8),
            text: rgb(0x07, 0x36, 0x42),
            muted: rgb(0x55, 0x60, 0x6F),
            muted_selected: rgb(0x07, 0x36, 0x42),
            success: rgb(0x55, 0x66, 0x00),
            success_text: rgb(0x55, 0x66, 0x00),
            warn: rgb(0x7A, 0x5B, 0x00),
            warn_text: rgb(0x7A, 0x5B, 0x00),
            danger: rgb(0xB8, 0x2A, 0x27),
            danger_text: rgb(0xB8, 0x2A, 0x27),
            scrim: Color32::from_rgba_unmultiplied(0x0B, 0x0E, 0x14, 89),
        }
    }

    /// Dense graphite theme inspired by MC22: dark surfaces, violet accent
    /// and green success signal. Text pairs are tuned for WCAG AA.
    pub fn graphite() -> Self {
        Self {
            light: false,
            style: ThemeStyle::Standard,
            window_bg: rgb(0x0B, 0x0B, 0x10),
            panel: rgb(0x14, 0x14, 0x1C),
            field: rgb(0x1A, 0x1A, 0x24),
            menu: rgb(0x10, 0x10, 0x17),
            hover: rgb(0x24, 0x24, 0x32),
            selected: rgb(0x2A, 0x23, 0x40),
            border: rgb(0x27, 0x27, 0x33),
            border_control: rgb(0x6C, 0x6C, 0x88),
            accent: rgb(0xA7, 0x9B, 0xFF),
            accent_text: rgb(0xA7, 0x9B, 0xFF),
            text: rgb(0xF2, 0xF2, 0xF5),
            muted: rgb(0xA8, 0xA8, 0xBE),
            muted_selected: rgb(0xF2, 0xF2, 0xF5),
            success: rgb(0x62, 0xC5, 0x84),
            success_text: rgb(0x62, 0xC5, 0x84),
            warn: rgb(0xE0, 0xB7, 0x5C),
            warn_text: rgb(0xE0, 0xB7, 0x5C),
            danger: rgb(0xF0, 0x8A, 0x78),
            danger_text: rgb(0xF0, 0x8A, 0x78),
            scrim: Color32::from_rgba_unmultiplied(0, 0, 0, 150),
        }
    }

    pub fn github_light() -> Self {
        Self::light()
    }

    pub fn light() -> Self {
        Self {
            light: true,
            style: ThemeStyle::Standard,
            window_bg: rgb(0xF4, 0xF6, 0xF9),
            panel: rgb(0xFB, 0xFC, 0xFD),
            field: rgb(0xFF, 0xFF, 0xFF),
            menu: rgb(0xFF, 0xFF, 0xFF),
            hover: rgb(0xED, 0xF1, 0xF8),
            selected: rgb(0xE3, 0xEC, 0xFF),
            border: rgb(0xD9, 0xDF, 0xE9),
            border_control: rgb(0x6E, 0x7C, 0x91),
            accent: rgb(0x24, 0x57, 0xD6),
            accent_text: rgb(0x24, 0x57, 0xD6),
            text: rgb(0x1B, 0x22, 0x30),
            muted: rgb(0x4F, 0x5A, 0x6B),
            muted_selected: rgb(0x1B, 0x22, 0x30),
            success: rgb(0x14, 0x6E, 0x34),
            success_text: rgb(0x14, 0x6E, 0x34),
            warn: rgb(0x8A, 0x52, 0x05),
            warn_text: rgb(0x8A, 0x52, 0x05),
            danger: rgb(0xBE, 0x28, 0x24),
            danger_text: rgb(0xBE, 0x28, 0x24),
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

/// 2 px focus ring drawn outside the widget so it stays visible on buttons
/// whose hover state already uses the accent color.
pub fn focus_ring(ui: &egui::Ui, rect: egui::Rect, palette: &Palette) {
    let ring = rect.expand(2.5);
    ui.painter().rect_stroke(
        ring,
        6.0,
        Stroke::new(2.0, palette.accent_text),
        egui::StrokeKind::Outside,
    );
}

static UI_SCALE_BITS: AtomicU32 = AtomicU32::new(0x3F80_0000);

/// Scale a hard-coded UI size relative to the 13 pt base style. Explicit sizes
/// for titles, section headings and stat values follow the system font
/// setting too, not only the named egui text styles.
pub fn scaled(size: f32) -> f32 {
    f32::from_bits(UI_SCALE_BITS.load(Ordering::Relaxed)) * size
}

/// Accessible font range. Full chrome zoom to 28 is a separate task; the
/// supported range is 11–18 so fixed heights stay readable and unclipped.
pub const UI_FONT_MIN: f32 = 11.0;
pub const UI_FONT_MAX: f32 = 18.0;

pub fn clamp_ui_font_size(size: f32) -> f32 {
    size.clamp(UI_FONT_MIN, UI_FONT_MAX)
}

pub fn set_ui_scale(ui_font_size: f32) {
    let scale = (clamp_ui_font_size(ui_font_size) / 13.0).max(0.5);
    UI_SCALE_BITS.store(scale.to_bits(), Ordering::Relaxed);
}

// Spacing, radius, height and type tokens. New code should use these instead
// of magic numbers so the Ubuntu theme and font scaling stay consistent.
#[allow(dead_code)]
pub const SPACE_2: f32 = 2.0;
#[allow(dead_code)]
pub const SPACE_4: f32 = 4.0;
#[allow(dead_code)]
pub const SPACE_8: f32 = 8.0;
#[allow(dead_code)]
pub const SPACE_12: f32 = 12.0;
#[allow(dead_code)]
pub const SPACE_16: f32 = 16.0;
#[allow(dead_code)]
pub const SPACE_20: f32 = 20.0;
#[allow(dead_code)]
pub const SPACE_24: f32 = 24.0;
#[allow(dead_code)]
pub const SPACE_32: f32 = 32.0;
#[allow(dead_code)]
pub const RADIUS_4: f32 = 4.0;
#[allow(dead_code)]
pub const RADIUS_6: f32 = 6.0;
#[allow(dead_code)]
pub const RADIUS_8: f32 = 8.0;
#[allow(dead_code)]
pub const RADIUS_10: f32 = 10.0;
#[allow(dead_code)]
pub const HEIGHT_TOPBAR: f32 = 48.0;
#[allow(dead_code)]
pub const HEIGHT_STATUSBAR: f32 = 28.0;
#[allow(dead_code)]
pub const HEIGHT_TAB: f32 = 32.0;
#[allow(dead_code)]
pub const HEIGHT_CONTROL: f32 = 34.0;
#[allow(dead_code)]
pub const TYPE_DISPLAY: f32 = 20.0;
#[allow(dead_code)]
pub const TYPE_TITLE: f32 = 18.0;
#[allow(dead_code)]
pub const TYPE_GROUP: f32 = 16.0;
#[allow(dead_code)]
pub const TYPE_SECTION: f32 = 15.0;
#[allow(dead_code)]
pub const TYPE_BODY: f32 = 13.0;
#[allow(dead_code)]
pub const TYPE_SMALL: f32 = 11.5;
#[allow(dead_code)]
pub const TYPE_TAB: f32 = 12.5;
#[allow(dead_code)]
pub const TYPE_MONO: f32 = 12.5;
#[allow(dead_code)]
pub const TYPE_STAT: f32 = 24.0;

fn find_font_file(spec: &str) -> Option<std::path::PathBuf> {
    let direct = std::path::Path::new(spec);
    if direct.is_file() {
        return Some(direct.to_path_buf());
    }
    let needle: String = spec
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect();
    if needle.is_empty() {
        return None;
    }
    let mut roots: Vec<std::path::PathBuf> =
        vec!["/usr/share/fonts".into(), "/usr/local/share/fonts".into()];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(std::path::PathBuf::from(&home).join(".local/share/fonts"));
        roots.push(std::path::PathBuf::from(&home).join(".fonts"));
    }
    fn walk(
        dir: &std::path::Path,
        needle: &str,
        depth: usize,
        out: &mut Option<std::path::PathBuf>,
    ) {
        if depth > 6 || out.is_some() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if out.is_some() {
                return;
            }
            if path.is_dir() {
                walk(&path, needle, depth + 1, out);
                continue;
            }
            let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            if !matches!(ext.to_lowercase().as_str(), "ttf" | "otf") {
                continue;
            }
            let stem: String = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
                .to_lowercase()
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .collect();
            if stem.contains(needle) {
                *out = Some(path);
            }
        }
    }
    for root in roots {
        let mut found = None;
        walk(&root, &needle, 0, &mut found);
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Install a user-selected monospace font as the primary terminal/editor font.
/// `spec` is either a path to a .ttf/.otf file or a family/file name found in
/// the system font directories (for example "Ubuntu Mono"). Empty resets to
/// the bundled default font.
pub fn install_monospace_font(ctx: &Context, spec: &str) -> Result<(), String> {
    let mut definitions = egui::FontDefinitions::default();
    if spec.trim().is_empty() {
        ctx.set_fonts(definitions);
        return Ok(());
    }
    let Some(path) = find_font_file(spec.trim()) else {
        ctx.set_fonts(definitions);
        return Err(format!(
            "Моноширинный шрифт «{}» не найден. Укажите путь к .ttf/.otf или установленное имя семейства.",
            spec.trim()
        ));
    };
    let bytes = std::fs::read(&path)
        .map_err(|err| format!("Не удалось прочитать шрифт {}: {err}", path.display()))?;
    let name = "BlazarCustomMono".to_owned();
    definitions.font_data.insert(
        name.clone(),
        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
    );
    if let Some(list) = definitions.families.get_mut(&FontFamily::Monospace) {
        list.insert(0, name);
    }
    ctx.set_fonts(definitions);
    Ok(())
}

pub fn apply(ctx: &Context, theme_name: &str, ui_font_size: f32) {
    set_ui_scale(ui_font_size);
    let palette = Palette::for_theme(theme_name);
    let light = palette.light;
    let ubuntu = palette.style == ThemeStyle::Ubuntu;
    let mut visuals = if light {
        Visuals::light()
    } else {
        Visuals::dark()
    };

    visuals.panel_fill = palette.panel;
    visuals.window_fill = palette.menu;
    visuals.extreme_bg_color = palette.field;
    // GitHub Light uses the same color for menu and field; reusing it as the
    // stripe color would make zebra striping invisible.
    visuals.faint_bg_color = if palette.field == palette.menu {
        palette.hover
    } else {
        palette.field
    };
    visuals.text_edit_bg_color = Some(palette.field);
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.window_corner_radius = CornerRadius::same(if ubuntu { 8 } else { 10 });
    visuals.menu_corner_radius = CornerRadius::same(if ubuntu { 6 } else { 8 });
    visuals.hyperlink_color = palette.accent;
    visuals.warn_fg_color = palette.warn;
    visuals.error_fg_color = palette.danger;
    visuals.weak_text_color = Some(palette.muted);
    visuals.selection.bg_fill = palette.selected;
    visuals.selection.stroke = Stroke::new(1.0, palette.muted_selected);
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
        palette.border_control,
    );
    set_widget(
        &mut visuals.widgets.hovered,
        palette.hover,
        palette.text,
        if ubuntu {
            palette.border
        } else {
            palette.accent
        },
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
        style.spacing.item_spacing = egui::vec2(SPACE_8, 7.0);
        style.spacing.button_padding = egui::vec2(SPACE_12, 7.0);
        style.spacing.interact_size = egui::vec2(0.0, HEIGHT_CONTROL);
        style.spacing.window_margin = Margin::same(12);
        style.spacing.menu_margin = Margin::same(8);

        let base = clamp_ui_font_size(ui_font_size);
        let mut text_styles = style.text_styles.clone();
        text_styles.insert(
            TextStyle::Heading,
            FontId::new(TYPE_TITLE, FontFamily::Proportional),
        );
        text_styles.insert(TextStyle::Body, FontId::new(base, FontFamily::Proportional));
        text_styles.insert(
            TextStyle::Button,
            FontId::new(base, FontFamily::Proportional),
        );
        text_styles.insert(
            TextStyle::Small,
            FontId::new((base - 1.5).max(8.0), FontFamily::Proportional),
        );
        text_styles.insert(
            TextStyle::Monospace,
            FontId::new(TYPE_MONO, FontFamily::Monospace),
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
    Scripts,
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
    Minimize,
    Maximize,
    Restore,
    Folder,
    Sidebar,
    Info,
}

/// Clickable/draggable Blazar brand used as a dashboard button and as the
/// custom window title bar drag handle.
pub fn brand_button(ui: &mut egui::Ui, palette: &Palette) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(78.0, 32.0), egui::Sense::click_and_drag());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Blazar: дашборд"));
    if response.has_focus() {
        focus_ring(ui, rect, palette);
    }
    if response.hovered() || response.dragged() {
        let ubuntu = palette.style == ThemeStyle::Ubuntu;
        ui.painter()
            .rect_filled(rect, if ubuntu { 6.0 } else { 8.0 }, palette.hover);
        if !ubuntu {
            ui.painter().rect_stroke(
                rect,
                8.0,
                Stroke::new(1.0, palette.accent),
                egui::StrokeKind::Inside,
            );
        }
    }
    let logo = egui::Rect::from_center_size(
        egui::pos2(rect.min.x + 16.0, rect.center().y),
        egui::vec2(24.0, 24.0),
    );
    ui.painter().rect_filled(logo, 6.0, palette.accent);
    let center = logo.center();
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
    ui.painter().text(
        egui::pos2(rect.min.x + 32.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Blazar",
        FontId::new(scaled(14.0), FontFamily::Proportional),
        palette.text,
    );
    response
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
        Icon::Scripts => {
            let window = egui::Rect::from_center_size(center, egui::vec2(15.0, 14.0));
            painter.rect_stroke(window, 3.0, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [
                    egui::pos2(center.x - 4.0, center.y - 3.0),
                    egui::pos2(center.x - 1.0, center.y - 0.5),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x - 1.0, center.y - 0.5),
                    egui::pos2(center.x - 4.0, center.y + 2.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x + 1.0, center.y + 2.5),
                    egui::pos2(center.x + 4.5, center.y + 2.5),
                ],
                stroke,
            );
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
        Icon::Minimize => {
            painter.line_segment(
                [
                    egui::pos2(center.x - 5.0, center.y + 4.0),
                    egui::pos2(center.x + 5.0, center.y + 4.0),
                ],
                stroke,
            );
        }
        Icon::Maximize => {
            let outer = egui::Rect::from_center_size(center, egui::vec2(12.0, 12.0));
            painter.rect_stroke(outer, 2.0, stroke, egui::StrokeKind::Inside);
        }
        Icon::Sidebar => {
            let outer = egui::Rect::from_center_size(center, egui::vec2(15.0, 12.0));
            painter.rect_stroke(outer, 2.0, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [
                    egui::pos2(outer.min.x + 5.0, outer.min.y),
                    egui::pos2(outer.min.x + 5.0, outer.max.y),
                ],
                stroke,
            );
        }
        Icon::Info => {
            painter.circle_stroke(center, 6.0, stroke);
            painter.circle_filled(egui::pos2(center.x, center.y - 2.5), 1.1, color);
            painter.line_segment(
                [
                    egui::pos2(center.x, center.y - 0.5),
                    egui::pos2(center.x, center.y + 3.5),
                ],
                stroke,
            );
        }
        Icon::Folder => {
            let body = egui::Rect::from_center_size(
                egui::pos2(center.x, center.y + 1.5),
                egui::vec2(15.0, 10.0),
            );
            painter.rect_stroke(body, 2.0, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [
                    egui::pos2(body.min.x, body.min.y),
                    egui::pos2(body.min.x + 5.0, body.min.y - 3.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(body.min.x + 5.0, body.min.y - 3.0),
                    egui::pos2(body.min.x + 8.0, body.min.y - 3.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(body.min.x + 8.0, body.min.y - 3.0),
                    egui::pos2(body.min.x + 10.0, body.min.y),
                ],
                stroke,
            );
        }
        Icon::Restore => {
            let back = egui::Rect::from_center_size(
                egui::pos2(center.x - 1.5, center.y + 1.5),
                egui::vec2(10.0, 10.0),
            );
            painter.rect_stroke(back, 2.0, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [
                    egui::pos2(center.x - 3.0, center.y - 6.0),
                    egui::pos2(center.x + 5.0, center.y - 6.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x + 5.0, center.y - 6.0),
                    egui::pos2(center.x + 5.0, center.y + 2.0),
                ],
                stroke,
            );
        }
    }
}

/// A tab: macOS-style pill by default, a flat Ubuntu/Yaru tab with an orange
/// underline for the active tab in the Ubuntu theme. Returns
/// `(selected, close_clicked)`.
pub fn tab_pill(
    ui: &mut egui::Ui,
    palette: &Palette,
    id: u64,
    title: &str,
    active: bool,
) -> (bool, bool, egui::Response) {
    let short = if title.chars().count() > 42 {
        format!("{}…", title.chars().take(41).collect::<String>())
    } else {
        title.to_owned()
    };
    let text_color = if active { palette.text } else { palette.muted };
    let font = FontId::new(scaled(12.5), FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(short.clone(), font, text_color);
    let text_width = galley.size().x.min(360.0);
    let width = (text_width + 54.0).clamp(88.0, 420.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, scaled(32.0).max(28.0)),
        egui::Sense::click_and_drag(),
    );
    response.widget_info(|| WidgetInfo::selected(Role::Tab, true, active, title));
    if response.has_focus() {
        focus_ring(ui, rect, palette);
    }
    let close_rect = egui::Rect::from_min_max(
        egui::pos2(rect.max.x - 30.0, rect.min.y + 2.0),
        egui::pos2(rect.max.x - 4.0, rect.max.y - 2.0),
    );
    let close = ui.interact(
        close_rect,
        ui.make_persistent_id(("blazar-tab-close", id)),
        egui::Sense::click(),
    );
    close.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Закрыть вкладку"));
    if close.has_focus() {
        focus_ring(ui, close_rect, palette);
    }
    let hovered = response.hovered() || close.hovered();
    let ubuntu = palette.style == ThemeStyle::Ubuntu;
    let radius = if ubuntu { 6.0 } else { 8.0 };
    let fill = if active {
        if ubuntu {
            palette.field
        } else {
            palette.selected
        }
    } else if hovered {
        palette.hover
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, radius, fill);
    }
    if active {
        if ubuntu {
            let y = rect.max.y - 2.0;
            ui.painter().line_segment(
                [
                    egui::pos2(rect.min.x + 8.0, y),
                    egui::pos2(rect.max.x - 8.0, y),
                ],
                Stroke::new(3.0, palette.accent),
            );
        } else {
            ui.painter().rect_stroke(
                rect,
                radius,
                Stroke::new(1.0, palette.border),
                egui::StrokeKind::Inside,
            );
        }
    }
    let text_pos = egui::pos2(rect.min.x + 10.0, rect.center().y - galley.size().y * 0.5);
    let clipped = ui.painter().with_clip_rect(egui::Rect::from_min_max(
        rect.min,
        egui::pos2(rect.max.x - 26.0, rect.max.y),
    ));
    clipped.galley(text_pos, galley, text_color);
    if close.hovered() {
        let background = if ubuntu {
            Palette::tint(palette.text, 28)
        } else {
            Palette::tint(palette.danger, 48)
        };
        ui.painter()
            .circle_filled(close_rect.center(), 10.0, background);
    }
    let icon_color = if close.hovered() {
        if ubuntu { palette.text } else { palette.danger }
    } else if active || hovered {
        palette.muted
    } else {
        Palette::tint(palette.muted, 90)
    };
    let c = close_rect.center();
    ui.painter().line_segment(
        [
            egui::pos2(c.x - 4.0, c.y - 4.0),
            egui::pos2(c.x + 4.0, c.y + 4.0),
        ],
        Stroke::new(1.6, icon_color),
    );
    ui.painter().line_segment(
        [
            egui::pos2(c.x + 4.0, c.y - 4.0),
            egui::pos2(c.x - 4.0, c.y + 4.0),
        ],
        Stroke::new(1.6, icon_color),
    );
    let close_clicked = close.on_hover_text("Закрыть вкладку").clicked();
    let selected = response.clicked() && !close_clicked;
    let response = response.on_hover_text(title);
    (selected, close_clicked, response)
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
                                .size(scaled(12.0))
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
    let (rect, response) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Button, true, active, tooltip));
    if response.has_focus() {
        focus_ring(ui, rect, palette);
    }
    let hovered = response.hovered();
    if palette.style == ThemeStyle::Ubuntu {
        let pressed = response.is_pointer_button_down_on();
        let background = if active {
            if icon == Icon::Broadcast {
                palette.accent
            } else {
                // Selection fill is reserved for selected surfaces; an active
                // toolbar icon is marked by the orange accent foreground only.
                Color32::TRANSPARENT
            }
        } else if pressed {
            Palette::tint(palette.text, 34)
        } else if hovered {
            Palette::tint(palette.text, 22)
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
        return response.on_hover_text(tooltip);
    }
    let background = if active {
        if icon == Icon::Broadcast {
            palette.accent
        } else {
            palette.selected
        }
    } else if hovered {
        palette.hover
    } else {
        palette.field
    };
    ui.painter().rect_filled(rect, 8.0, background);
    ui.painter().rect_stroke(
        rect,
        8.0,
        Stroke::new(
            1.0,
            if active || hovered {
                palette.accent
            } else {
                palette.border
            },
        ),
        egui::StrokeKind::Inside,
    );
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

/// Window-control button in the title bar. The Ubuntu theme draws round Yaru
/// controls (gray minimize/maximize, orange close); other themes keep the
/// regular square icon button.
pub fn window_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    icon: Icon,
    tooltip: &str,
) -> egui::Response {
    if palette.style != ThemeStyle::Ubuntu {
        return icon_button(ui, palette, icon, false, tooltip);
    }
    let (rect, response) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, tooltip));
    if response.has_focus() {
        focus_ring(ui, rect, palette);
    }
    let hovered = response.hovered();
    let pressed = response.is_pointer_button_down_on();
    let close = icon == Icon::Close;
    let background = if close {
        if pressed {
            rgb(0xC8, 0x45, 0x17)
        } else if hovered {
            rgb(0xF0, 0x6A, 0x3A)
        } else {
            palette.accent
        }
    } else if pressed {
        rgb(0x2E, 0x2E, 0x2E)
    } else if hovered {
        palette.hover
    } else {
        palette.field
    };
    ui.painter().circle_filled(rect.center(), 12.0, background);
    draw_icon(ui.painter(), rect, icon, palette.text, palette);
    response.on_hover_text(tooltip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ubuntu_theme_is_registered_and_aliased() {
        for alias in [
            "ubuntu",
            "Ubuntu",
            "ubuntu-terminal",
            "ubuntu terminal",
            "ubuntu-dark",
            "yaru",
        ] {
            assert_eq!(normalize_theme_name(alias), "ubuntu");
        }
        assert_eq!(theme_label("ubuntu"), "Ubuntu");
        assert!(
            THEMES
                .iter()
                .any(|(id, label, light)| { *id == "ubuntu" && *label == "Ubuntu" && !*light })
        );
        assert_eq!(next_theme("nord"), "ubuntu");
        assert_eq!(next_theme("ubuntu"), "solarized-light");
    }

    #[test]
    fn ubuntu_palette_uses_yaru_colors_and_ubuntu_style() {
        let palette = Palette::for_theme("ubuntu");
        assert!(!palette.light);
        assert_eq!(palette.style, ThemeStyle::Ubuntu);
        // Yaru orange adjusted to pass WCAG AA on panel/field/selected.
        assert_eq!(palette.accent, Color32::from_rgb(0xFF, 0x8C, 0x5A));
        assert_eq!(palette.panel, Color32::from_rgb(0x2B, 0x2B, 0x2B));
        assert_eq!(Palette::for_theme("dracula").style, ThemeStyle::Standard);
    }

    fn luminance(color: Color32) -> f32 {
        fn channel(value: u8) -> f32 {
            let value = value as f32 / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
    }

    fn contrast(left: Color32, right: Color32) -> f32 {
        let a = luminance(left);
        let b = luminance(right);
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn all_themes_meet_wcag_aa_for_ui_text() {
        for (name, _, _) in THEMES {
            let palette = Palette::for_theme(name);
            let backgrounds = [
                palette.window_bg,
                palette.panel,
                palette.field,
                palette.menu,
                palette.selected,
            ];
            for foreground in [
                palette.text,
                palette.muted,
                palette.accent_text,
                palette.success_text,
                palette.warn_text,
                palette.danger_text,
            ] {
                for background in backgrounds {
                    let ratio = contrast(foreground, background);
                    assert!(
                        ratio >= 4.5,
                        "{name}: contrast {ratio:.2} is below AA for {foreground:?} on {background:?}"
                    );
                }
            }
            assert!(
                contrast(palette.on_accent(), palette.accent) >= 4.5,
                "{name}: on_accent contrast is below AA"
            );
            assert!(
                contrast(palette.muted_selected, palette.selected) >= 4.5,
                "{name}: muted_selected contrast is below AA"
            );
            assert!(
                contrast(palette.border_control, palette.panel) >= 3.0,
                "{name}: control border is not visible enough"
            );
        }
    }
}
