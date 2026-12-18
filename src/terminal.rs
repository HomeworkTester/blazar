//! egui terminal widget: renders alacritty's grid and translates keyboard input.

use crate::session::Session;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use egui::{
    Align2, Color32, Event, EventFilter, FontId, Key, Modifiers, Pos2, Rect, Stroke, StrokeKind,
    Vec2,
};
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

pub enum TermAction {
    Input {
        session_id: u64,
        bytes: Vec<u8>,
    },
    Copy {
        session_id: u64,
    },
    /// Raw mouse report (sent only to the pane that owns the pointer).
    Mouse {
        session_id: u64,
        bytes: Vec<u8>,
    },
    /// Paste that may need confirmation (multi-line or broadcast input).
    Paste {
        session_id: u64,
        bytes: Vec<u8>,
        multiline: bool,
        lines: usize,
    },
}

/// One search hit in the terminal grid, with every cell it covers.
#[derive(Clone, Debug)]
pub struct SearchMatch {
    pub line: i32,
    pub cells: Vec<(i32, usize)>,
}

/// Scrollback search state owned by the application and refreshed by the
/// terminal widget while the search bar is open.
#[derive(Clone, Debug, Default)]
pub struct TermSearch {
    pub session_id: Option<u64>,
    pub query: String,
    pub matches: Vec<SearchMatch>,
    pub active: usize,
    pub needs_focus: bool,
    last_query: String,
    last_run: f64,
}

impl TermSearch {
    pub fn open(session_id: u64) -> Self {
        Self {
            session_id: Some(session_id),
            needs_focus: true,
            ..Default::default()
        }
    }

    pub fn close(&mut self) {
        *self = Self::default();
    }

    pub fn refresh<L: alacritty_terminal::event::EventListener>(
        &mut self,
        term: &Term<L>,
        now: f64,
    ) {
        if self.query == self.last_query && now - self.last_run < 0.4 {
            return;
        }
        self.last_query = self.query.clone();
        self.last_run = now;
        // Full-screen applications (vim/htop/less) own the screen; parsing
        // their grid as scrollback would both mislead and disturb navigation.
        let alt_screen = term
            .renderable_content()
            .mode
            .contains(TermMode::ALT_SCREEN);
        self.matches = if self.query.is_empty() || alt_screen {
            Vec::new()
        } else {
            find_matches(term, &self.query)
        };
        if self.matches.is_empty() {
            self.active = 0;
        } else {
            self.active = self.active.min(self.matches.len() - 1);
        }
    }

    pub fn active_line(&self) -> Option<i32> {
        self.matches.get(self.active).map(|item| item.line)
    }

    pub fn next(&mut self, backwards: bool) {
        if self.matches.is_empty() {
            return;
        }
        let len = self.matches.len();
        self.active = if backwards {
            (self.active + len - 1) % len
        } else {
            (self.active + 1) % len
        };
    }
}

fn find_matches<L: alacritty_terminal::event::EventListener>(
    term: &Term<L>,
    query: &str,
) -> Vec<SearchMatch> {
    let query_lower = query.to_lowercase();
    if query_lower.is_empty() {
        return Vec::new();
    }
    let grid = term.grid();
    let columns = term.columns();
    let first = grid.topmost_line().0;
    let last = grid.bottommost_line().0;
    type SearchRow = (Vec<(char, i32, usize)>, bool);
    let mut rows: Vec<SearchRow> = Vec::new();
    for line in first..=last {
        let mut cells = Vec::new();
        let mut wrapped = false;
        for col in 0..columns {
            let cell = &grid[Point::new(Line(line), Column(col))];
            let flags = cell.flags;
            if col + 1 == columns && flags.contains(Flags::WRAPLINE) {
                wrapped = true;
            }
            if flags.contains(Flags::WIDE_CHAR_SPACER)
                || flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            cells.push((cell.c, line, col));
        }
        rows.push((cells, wrapped));
    }

    // Join soft-wrapped rows into logical lines.
    let mut logical: Vec<Vec<(char, i32, usize)>> = Vec::new();
    let mut current: Vec<(char, i32, usize)> = Vec::new();
    for (cells, wrapped) in rows {
        current.extend(cells);
        if !wrapped {
            while current.last().is_some_and(|(ch, _, _)| *ch == ' ') {
                current.pop();
            }
            logical.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        logical.push(current);
    }

    let mut matches = Vec::new();
    for line in logical {
        let text: String = line.iter().map(|(ch, _, _)| *ch).collect();
        let lower = text.to_lowercase();
        let mut search_from = 0usize;
        while let Some(offset) = lower[search_from..].find(&query_lower) {
            let byte_start = search_from + offset;
            let byte_end = byte_start + query_lower.len();
            let char_start = text[..byte_start].chars().count();
            let char_end = text[..byte_end].chars().count();
            let cells: Vec<(i32, usize)> = line
                .iter()
                .skip(char_start)
                .take(char_end.saturating_sub(char_start))
                .map(|(_, row, col)| (*row, *col))
                .collect();
            if let Some(first) = cells.first() {
                matches.push(SearchMatch {
                    line: first.0,
                    cells,
                });
            }
            search_from = byte_end.max(byte_start + 1);
            if search_from >= lower.len() {
                break;
            }
        }
    }
    matches
}

/// Remove NUL and runaway escape bytes from pasted text. Newlines, tabs and
/// carriage returns are preserved so multi-line commands can still be pasted
/// after explicit confirmation.
fn sanitize_paste(text: &str) -> String {
    text.chars()
        .filter(|ch| *ch != '\0' && *ch != '\x1b')
        .collect()
}

/// Colors for Blazar's own output highlighting. They are intentionally
/// separate from the terminal ANSI palette: programs keep their colors, while
/// timestamps/levels/JSON tokens always pass WCAG AA (>=4.5:1) on the theme
/// background.
#[derive(Clone, Copy, Debug)]
pub struct SyntaxTheme {
    pub time: Color32,
    pub debug: Color32,
    pub info: Color32,
    pub warn: Color32,
    pub error: Color32,
    pub key: Color32,
    pub string: Color32,
    pub number: Color32,
    pub url: Color32,
    pub path: Color32,
    pub bracket: Color32,
    pub constant: Color32,
    pub boolean: Color32,
}

fn syntax_for(name: &str) -> SyntaxTheme {
    let palette = crate::design::Palette::for_theme(name);
    SyntaxTheme {
        time: palette.muted,
        debug: palette.accent_text,
        info: palette.success_text,
        warn: palette.warn_text,
        error: palette.danger_text,
        key: palette.accent_text,
        string: palette.warn_text,
        number: palette.warn_text,
        url: palette.accent_text,
        path: palette.muted,
        bracket: palette.accent_text,
        constant: palette.muted,
        boolean: palette.accent_text,
    }
}

pub struct Theme {
    pub bg: Color32,
    pub fg: Color32,
    pub cursor: Color32,
    pub ansi: [Color32; 16],
    pub syntax: SyntaxTheme,
}

impl Theme {
    pub fn by_name(name: &str) -> Self {
        match crate::design::normalize_theme_name(name) {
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
            syntax: syntax_for("dracula"),
            bg: Color32::from_rgb(0x28, 0x2A, 0x36),
            fg: Color32::from_rgb(0xF8, 0xF8, 0xF2),
            cursor: Color32::from_rgb(0xF8, 0xF8, 0xF2),
            ansi: [
                Color32::from_rgb(0x21, 0x22, 0x2C),
                Color32::from_rgb(0xFF, 0x55, 0x55),
                Color32::from_rgb(0x50, 0xFA, 0x7B),
                Color32::from_rgb(0xF1, 0xFA, 0x8C),
                Color32::from_rgb(0xBD, 0x93, 0xF9),
                Color32::from_rgb(0xFF, 0x79, 0xC6),
                Color32::from_rgb(0x8B, 0xE9, 0xFD),
                Color32::from_rgb(0xF8, 0xF8, 0xF2),
                Color32::from_rgb(0x62, 0x72, 0xA4),
                Color32::from_rgb(0xFF, 0x6E, 0x6E),
                Color32::from_rgb(0x69, 0xFF, 0x94),
                Color32::from_rgb(0xFF, 0xFF, 0xA5),
                Color32::from_rgb(0xD6, 0xAC, 0xFF),
                Color32::from_rgb(0xFF, 0x92, 0xDF),
                Color32::from_rgb(0xA4, 0xFF, 0xFF),
                Color32::from_rgb(0xFF, 0xFF, 0xFF),
            ],
        }
    }

    pub fn one_dark() -> Self {
        Self {
            syntax: syntax_for("one-dark"),
            bg: Color32::from_rgb(0x28, 0x2C, 0x34),
            fg: Color32::from_rgb(0xAB, 0xB2, 0xBF),
            cursor: Color32::from_rgb(0x52, 0x8B, 0xFF),
            ansi: [
                Color32::from_rgb(0x1E, 0x21, 0x27),
                Color32::from_rgb(0xE0, 0x6C, 0x75),
                Color32::from_rgb(0x98, 0xC3, 0x79),
                Color32::from_rgb(0xD1, 0x9A, 0x66),
                Color32::from_rgb(0x61, 0xAF, 0xEF),
                Color32::from_rgb(0xC6, 0x78, 0xDD),
                Color32::from_rgb(0x56, 0xB6, 0xC2),
                Color32::from_rgb(0xAB, 0xB2, 0xBF),
                Color32::from_rgb(0x5C, 0x63, 0x70),
                Color32::from_rgb(0xE0, 0x6C, 0x75),
                Color32::from_rgb(0x98, 0xC3, 0x79),
                Color32::from_rgb(0xD1, 0x9A, 0x66),
                Color32::from_rgb(0x61, 0xAF, 0xEF),
                Color32::from_rgb(0xC6, 0x78, 0xDD),
                Color32::from_rgb(0x56, 0xB6, 0xC2),
                Color32::from_rgb(0xFF, 0xFF, 0xFF),
            ],
        }
    }

    pub fn nord() -> Self {
        Self {
            syntax: syntax_for("nord"),
            bg: Color32::from_rgb(0x2E, 0x34, 0x40),
            fg: Color32::from_rgb(0xD8, 0xDE, 0xE9),
            cursor: Color32::from_rgb(0xD8, 0xDE, 0xE9),
            ansi: [
                Color32::from_rgb(0x3B, 0x42, 0x52),
                Color32::from_rgb(0xBF, 0x61, 0x6A),
                Color32::from_rgb(0xA3, 0xBE, 0x8C),
                Color32::from_rgb(0xEB, 0xCB, 0x8B),
                Color32::from_rgb(0x81, 0xA1, 0xC1),
                Color32::from_rgb(0xB4, 0x8E, 0xAD),
                Color32::from_rgb(0x88, 0xC0, 0xD0),
                Color32::from_rgb(0xE5, 0xE9, 0xF0),
                Color32::from_rgb(0x4C, 0x56, 0x6A),
                Color32::from_rgb(0xBF, 0x61, 0x6A),
                Color32::from_rgb(0xA3, 0xBE, 0x8C),
                Color32::from_rgb(0xEB, 0xCB, 0x8B),
                Color32::from_rgb(0x81, 0xA1, 0xC1),
                Color32::from_rgb(0xB4, 0x8E, 0xAD),
                Color32::from_rgb(0x8F, 0xBC, 0xBB),
                Color32::from_rgb(0xEC, 0xEF, 0xF4),
            ],
        }
    }

    /// Ubuntu GNOME Terminal defaults: aubergine background with the Tango
    /// palette, white text and cursor.
    pub fn ubuntu() -> Self {
        Self {
            syntax: syntax_for("ubuntu"),
            bg: Color32::from_rgb(0x30, 0x0A, 0x24),
            fg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            cursor: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            ansi: [
                Color32::from_rgb(0x2E, 0x34, 0x36),
                Color32::from_rgb(0xCC, 0x00, 0x00),
                Color32::from_rgb(0x4E, 0x9A, 0x06),
                Color32::from_rgb(0xC4, 0xA0, 0x00),
                Color32::from_rgb(0x34, 0x65, 0xA4),
                Color32::from_rgb(0x75, 0x50, 0x7B),
                Color32::from_rgb(0x06, 0x98, 0x9A),
                Color32::from_rgb(0xD3, 0xD7, 0xCF),
                Color32::from_rgb(0x55, 0x57, 0x53),
                Color32::from_rgb(0xEF, 0x29, 0x29),
                Color32::from_rgb(0x8A, 0xE2, 0x34),
                Color32::from_rgb(0xFC, 0xE9, 0x4F),
                Color32::from_rgb(0x72, 0x9F, 0xCF),
                Color32::from_rgb(0xAD, 0x7F, 0xA8),
                Color32::from_rgb(0x34, 0xE2, 0xE2),
                Color32::from_rgb(0xEE, 0xEE, 0xEC),
            ],
        }
    }

    pub fn solarized_light() -> Self {
        Self {
            syntax: syntax_for("solarized-light"),
            bg: Color32::from_rgb(0xFD, 0xF6, 0xE3),
            fg: Color32::from_rgb(0x65, 0x7B, 0x83),
            cursor: Color32::from_rgb(0x58, 0x6E, 0x75),
            ansi: [
                Color32::from_rgb(0x07, 0x36, 0x42),
                Color32::from_rgb(0xDC, 0x32, 0x2F),
                Color32::from_rgb(0x85, 0x99, 0x00),
                Color32::from_rgb(0xB5, 0x89, 0x00),
                Color32::from_rgb(0x26, 0x8B, 0xD2),
                Color32::from_rgb(0xD3, 0x36, 0x82),
                Color32::from_rgb(0x2A, 0xA1, 0x98),
                Color32::from_rgb(0xEE, 0xE8, 0xD5),
                Color32::from_rgb(0x00, 0x2B, 0x36),
                Color32::from_rgb(0xCB, 0x4B, 0x16),
                Color32::from_rgb(0x58, 0x6E, 0x75),
                Color32::from_rgb(0x65, 0x7B, 0x83),
                Color32::from_rgb(0x83, 0x94, 0x96),
                Color32::from_rgb(0x6C, 0x71, 0xC4),
                Color32::from_rgb(0x93, 0xA1, 0xA1),
                Color32::from_rgb(0xFD, 0xF6, 0xE3),
            ],
        }
    }

    pub fn graphite() -> Self {
        Self {
            bg: Color32::from_rgb(0x0E, 0x0E, 0x14),
            fg: Color32::from_rgb(0xF2, 0xF2, 0xF5),
            cursor: Color32::from_rgb(0xA7, 0x9B, 0xFF),
            syntax: syntax_for("graphite"),
            ansi: [
                Color32::from_rgb(0x1A, 0x1A, 0x24),
                Color32::from_rgb(0xE0, 0x70, 0x5C),
                Color32::from_rgb(0x62, 0xC5, 0x84),
                Color32::from_rgb(0xE0, 0xB7, 0x5C),
                Color32::from_rgb(0x87, 0x77, 0xE0),
                Color32::from_rgb(0xB4, 0x8E, 0xAD),
                Color32::from_rgb(0x5E, 0xB8, 0xC8),
                Color32::from_rgb(0xD8, 0xD8, 0xE4),
                Color32::from_rgb(0x6C, 0x6C, 0x80),
                Color32::from_rgb(0xF0, 0x8A, 0x78),
                Color32::from_rgb(0x7F, 0xD8, 0x9E),
                Color32::from_rgb(0xE8, 0xC7, 0x7A),
                Color32::from_rgb(0xA7, 0x9B, 0xFF),
                Color32::from_rgb(0xC8, 0xA6, 0xC0),
                Color32::from_rgb(0x7F, 0xD4, 0xE0),
                Color32::from_rgb(0xFF, 0xFF, 0xFF),
            ],
        }
    }

    pub fn github_light() -> Self {
        Self {
            syntax: syntax_for("github-light"),
            bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            fg: Color32::from_rgb(0x1F, 0x23, 0x28),
            cursor: Color32::from_rgb(0x09, 0x69, 0xDA),
            ansi: [
                Color32::from_rgb(0x24, 0x29, 0x2F),
                Color32::from_rgb(0xCF, 0x22, 0x2E),
                Color32::from_rgb(0x11, 0x6E, 0x29),
                Color32::from_rgb(0x9A, 0x67, 0x00),
                Color32::from_rgb(0x09, 0x69, 0xDA),
                Color32::from_rgb(0x82, 0x50, 0xDF),
                Color32::from_rgb(0x1B, 0x7C, 0x83),
                Color32::from_rgb(0x6E, 0x77, 0x81),
                Color32::from_rgb(0x57, 0x60, 0x6A),
                Color32::from_rgb(0xA4, 0x0E, 0x26),
                Color32::from_rgb(0x1A, 0x7F, 0x37),
                Color32::from_rgb(0x4D, 0x2D, 0x00),
                Color32::from_rgb(0x21, 0x8B, 0xFF),
                Color32::from_rgb(0x82, 0x50, 0xDF),
                Color32::from_rgb(0x31, 0x92, 0xA2),
                Color32::from_rgb(0x8C, 0x95, 0x9F),
            ],
        }
    }
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 * (1.0 - t) + y as f32 * t).round() as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

fn rgb_to_color(rgb: Rgb) -> Color32 {
    Color32::from_rgb(rgb.r, rgb.g, rgb.b)
}

fn named_index(color: NamedColor) -> Option<usize> {
    use NamedColor::*;
    match color {
        Black | DimBlack => Some(0),
        Red | DimRed => Some(1),
        Green | DimGreen => Some(2),
        Yellow | DimYellow => Some(3),
        Blue | DimBlue => Some(4),
        Magenta | DimMagenta => Some(5),
        Cyan | DimCyan => Some(6),
        White | DimWhite => Some(7),
        BrightBlack => Some(8),
        BrightRed => Some(9),
        BrightGreen => Some(10),
        BrightYellow => Some(11),
        BrightBlue => Some(12),
        BrightMagenta => Some(13),
        BrightCyan => Some(14),
        BrightWhite => Some(15),
        _ => None,
    }
}

fn indexed_256(index: u8, theme: &Theme) -> Color32 {
    let index = index as usize;
    if index < 16 {
        return theme.ansi[index];
    }
    if index < 232 {
        let cube = index - 16;
        let value = |component: usize| -> u8 {
            if component == 0 {
                0
            } else {
                (55 + component * 40) as u8
            }
        };
        return Color32::from_rgb(value(cube / 36), value((cube % 36) / 6), value(cube % 6));
    }
    let gray = (8 + (index - 232) * 10) as u8;
    Color32::from_rgb(gray, gray, gray)
}

fn resolve_color(color: Color, colors: &Colors, theme: &Theme) -> Color32 {
    match color {
        Color::Named(named) => {
            if let Some(rgb) = colors[named] {
                return rgb_to_color(rgb);
            }
            match named {
                NamedColor::Foreground
                | NamedColor::BrightForeground
                | NamedColor::DimForeground => theme.fg,
                NamedColor::Background => theme.bg,
                NamedColor::Cursor => theme.cursor,
                other => named_index(other)
                    .map(|i| theme.ansi[i])
                    .unwrap_or(theme.fg),
            }
        }
        Color::Spec(rgb) => rgb_to_color(rgb),
        Color::Indexed(index) => {
            if let Some(rgb) = colors[index as usize] {
                rgb_to_color(rgb)
            } else {
                indexed_256(index, theme)
            }
        }
    }
}

struct Run {
    row: usize,
    col: usize,
    width: usize,
    text: String,
    fg: Color32,
    bg: Color32,
    flags: Flags,
}

struct CursorInfo {
    row: i32,
    col: usize,
    shape: CursorShape,
    color: Color32,
    ch: char,
}

fn modifier_code(modifiers: Modifiers) -> u8 {
    let mut code = 1;
    if modifiers.shift {
        code += 1;
    }
    if modifiers.alt {
        code += 2;
    }
    if modifiers.ctrl || modifiers.command {
        code += 4;
    }
    code
}

fn arrow_sequence(final_char: char, modifiers: Modifiers, app_cursor: bool) -> Vec<u8> {
    let code = modifier_code(modifiers);
    if code > 1 {
        format!("\x1b[1;{code}{final_char}").into_bytes()
    } else if app_cursor {
        format!("\x1bO{final_char}").into_bytes()
    } else {
        format!("\x1b[{final_char}").into_bytes()
    }
}

fn tilde_sequence(number: u8, final_char: char, modifiers: Modifiers) -> Vec<u8> {
    let code = modifier_code(modifiers);
    if code > 1 {
        format!("\x1b[{number};{code}{final_char}").into_bytes()
    } else {
        format!("\x1b[{number}{final_char}").into_bytes()
    }
}

fn function_key_sequence(key: Key, modifiers: Modifiers) -> Option<Vec<u8>> {
    let code = modifier_code(modifiers);
    let simple = |letter: char| -> Vec<u8> {
        if code > 1 {
            format!("\x1b[1;{code}{letter}").into_bytes()
        } else {
            format!("\x1bO{letter}").into_bytes()
        }
    };
    let tilde = |number: u8| -> Vec<u8> { tilde_sequence(number, '~', modifiers) };
    match key {
        Key::F1 => Some(simple('P')),
        Key::F2 => Some(simple('Q')),
        Key::F3 => Some(simple('R')),
        Key::F4 => Some(simple('S')),
        Key::F5 => Some(tilde(15)),
        Key::F6 => Some(tilde(17)),
        Key::F7 => Some(tilde(18)),
        Key::F8 => Some(tilde(19)),
        Key::F9 => Some(tilde(20)),
        Key::F10 => Some(tilde(21)),
        Key::F11 => Some(tilde(23)),
        Key::F12 => Some(tilde(24)),
        _ => None,
    }
}

fn letter_for_key(key: Key) -> Option<char> {
    use Key::*;
    Some(match key {
        A => 'a',
        B => 'b',
        C => 'c',
        D => 'd',
        E => 'e',
        F => 'f',
        G => 'g',
        H => 'h',
        I => 'i',
        J => 'j',
        K => 'k',
        L => 'l',
        M => 'm',
        N => 'n',
        O => 'o',
        P => 'p',
        Q => 'q',
        R => 'r',
        S => 's',
        T => 't',
        U => 'u',
        V => 'v',
        W => 'w',
        X => 'x',
        Y => 'y',
        Z => 'z',
        _ => return None,
    })
}

fn digit_for_key(key: Key) -> Option<char> {
    use Key::*;
    Some(match key {
        Num0 => '0',
        Num1 => '1',
        Num2 => '2',
        Num3 => '3',
        Num4 => '4',
        Num5 => '5',
        Num6 => '6',
        Num7 => '7',
        Num8 => '8',
        Num9 => '9',
        _ => return None,
    })
}

/// Most terminals send control codes for Ctrl+letter. Ctrl+C/X/V are handled
/// earlier because egui turns those into Copy/Cut/Paste events.
fn key_bytes(key: Key, modifiers: Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    let ctrl = modifiers.ctrl || modifiers.command;
    let alt = modifiers.alt;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);

    if ctrl
        && !alt
        && let Some(letter) = letter_for_key(key)
    {
        return Some(vec![(letter as u8) & 0x1f]);
    }
    if ctrl {
        match key {
            Key::Space => return Some(vec![0]),
            Key::OpenBracket => return Some(vec![0x1b]),
            Key::Backslash => return Some(vec![0x1c]),
            Key::CloseBracket => return Some(vec![0x1d]),
            _ => {}
        }
    }
    if alt {
        if let Some(letter) = letter_for_key(key) {
            let mut bytes = vec![0x1b];
            if modifiers.shift {
                bytes.push(letter.to_ascii_uppercase() as u8);
            } else {
                bytes.push(letter as u8);
            }
            return Some(bytes);
        }
        if let Some(digit) = digit_for_key(key) {
            return Some(vec![0x1b, digit as u8]);
        }
    }

    match key {
        Key::Enter => Some(if alt { b"\x1b\r".to_vec() } else { vec![b'\r'] }),
        Key::Escape => Some(vec![0x1b]),
        Key::Tab => {
            if modifiers.shift {
                Some(b"\x1b[Z".to_vec())
            } else if alt {
                Some(b"\x1b\t".to_vec())
            } else {
                Some(vec![b'\t'])
            }
        }
        Key::Backspace => {
            if ctrl && !alt {
                Some(vec![0x08])
            } else if alt {
                Some(b"\x1b\x7f".to_vec())
            } else {
                Some(vec![0x7f])
            }
        }
        Key::Insert => Some(tilde_sequence(2, '~', modifiers)),
        Key::Delete => Some(tilde_sequence(3, '~', modifiers)),
        Key::PageUp => Some(tilde_sequence(5, '~', modifiers)),
        Key::PageDown => Some(tilde_sequence(6, '~', modifiers)),
        Key::Home => Some(arrow_sequence('H', modifiers, app_cursor)),
        Key::End => Some(arrow_sequence('F', modifiers, app_cursor)),
        Key::ArrowUp => Some(arrow_sequence('A', modifiers, app_cursor)),
        Key::ArrowDown => Some(arrow_sequence('B', modifiers, app_cursor)),
        Key::ArrowRight => Some(arrow_sequence('C', modifiers, app_cursor)),
        Key::ArrowLeft => Some(arrow_sequence('D', modifiers, app_cursor)),
        other => function_key_sequence(other, modifiers),
    }
}

fn bracketed_paste(text: &str, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let mut bytes = Vec::with_capacity(text.len() + 12);
        bytes.extend_from_slice(b"\x1b[200~");
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        bytes
    } else {
        text.as_bytes().to_vec()
    }
}

/// Heuristic shell-input and log highlighting. The shell itself may already
/// color the command (zsh-syntax-highlighting); in that case non-default cells
/// are left alone. This overlay makes highlighting work for plain bash and for
/// SSH sessions where the remote shell has no syntax highlighting configured.
/// Command text is often white/gray (default foreground, ANSI white or the
/// prompt's leftover color). Treat any neutral grayscale color as plain text
/// for syntax highlighting, while preserving colors already applied by the
/// shell (green commands, yellow strings, etc.).
fn is_plain_command_color(color: Color32) -> bool {
    let max = color.r().max(color.g()).max(color.b());
    let min = color.r().min(color.g()).min(color.b());
    max - min <= 32
}

/// One character of a visible logical line: character, row, column, and whether
/// the cell still has its default/plain color (so the overlay may recolor it).
type HighlightCell = (char, usize, usize, bool);

static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b\d+(?:[.,]\d+)*(?:[eE][+-]?\d+)?(?:[a-zA-Zµ]+)?\b").expect("valid number regex")
});
static BRACKET_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[[A-Za-z][A-Za-z0-9 _.@:/-]{0,79}\]").expect("valid bracket tag regex")
});
static TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b\d{2}:\d{2}:\d{2}(?:[.,]\d{1,9})?\b").expect("valid time regex")
});
static TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d{1,9})?)?\b")
        .expect("valid timestamp regex")
});
static LEVEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:TRACE|DEBUG|INFO|WARN|WARNING|ERROR|FATAL|CRITICAL)\b")
        .expect("valid level regex")
});
static CONSTANT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Z][A-Z0-9_]{2,}\b").expect("valid constant regex"));
static FILE_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:[\w.-]+/)*[\w.-]+\.(?:go|py|java|kt|kts|rs|js|jsx|ts|tsx|rb|php|cs|c|cc|cpp|h|hpp|sh|sql|lua|swift|scala|groovy|vue|svelte|mjs|cjs|json|yaml|yml|toml|xml|conf):\d+\b")
        .expect("valid file:line regex")
});
static LOGGER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Za-z_$][A-Za-z0-9_$]*(?:\.[A-Za-z_$][A-Za-z0-9_$]*)+\b")
        .expect("valid logger regex")
});
static KEY_VALUE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([A-Za-z_][A-Za-z0-9_.-]*)=").expect("valid key=value regex"));
static BOOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:true|false|null|None|True|False|nil)\b").expect("valid boolean regex")
});
static IPV4_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").expect("valid IPv4 regex"));
static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s"'<>]+"#).expect("valid URL regex"));
static DOUBLE_STRING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""(?:[^"\\]|\\.)*""#).expect("valid double-quoted string regex"));
static SINGLE_STRING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"'(?:[^'\\]|\\.)*'").expect("valid single-quoted string regex"));

fn char_index_at(text: &str, byte: usize) -> usize {
    text[..byte.min(text.len())].chars().count()
}

fn apply_highlight_range(
    line: &[HighlightCell],
    char_start: usize,
    char_end: usize,
    color: Color32,
    result: &mut HashMap<(usize, usize), Color32>,
) {
    for &(ch, row, col, eligible) in line.iter().take(char_end).skip(char_start) {
        if eligible && ch != ' ' {
            result.insert((row, col), color);
        }
    }
}

fn apply_regex_matches(
    regex: &Regex,
    text: &str,
    line: &[HighlightCell],
    color: Color32,
    result: &mut HashMap<(usize, usize), Color32>,
) {
    for matched in regex.find_iter(text) {
        apply_highlight_range(
            line,
            char_index_at(text, matched.start()),
            char_index_at(text, matched.end()),
            color,
            result,
        );
    }
}

fn apply_string_matches(
    regex: &Regex,
    text: &str,
    line: &[HighlightCell],
    theme: &Theme,
    result: &mut HashMap<(usize, usize), Color32>,
    skip_word_adjacent: bool,
) {
    for matched in regex.find_iter(text) {
        if skip_word_adjacent {
            let previous = text[..matched.start()].chars().next_back();
            let next = text[matched.end()..].chars().next();
            if previous.is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
                || next.is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
            {
                continue;
            }
        }
        let is_key = text[matched.end()..].trim_start().starts_with(':');
        apply_highlight_range(
            line,
            char_index_at(text, matched.start()),
            char_index_at(text, matched.end()),
            if is_key {
                theme.syntax.key
            } else {
                theme.syntax.string
            },
            result,
        );
    }
}

fn level_color(level: &str, theme: &Theme) -> Color32 {
    match level {
        "TRACE" | "DEBUG" => theme.syntax.debug,
        "INFO" => theme.syntax.info,
        "WARN" | "WARNING" => theme.syntax.warn,
        "ERROR" | "FATAL" | "CRITICAL" => theme.syntax.error,
        _ => theme.fg,
    }
}

/// Generic token highlighting for terminal output. It does not depend on one
/// log format: timestamps and levels can be anywhere in the line, and JSON /
/// Python dicts, `file:line` sources, `key=value`, IPs, URLs and quoted strings
/// are colored too. Only plain cells are touched, so colors emitted by the
/// program itself (including ANSI-colored levels) are preserved.
fn highlight_output_line(
    text: &str,
    line: &[HighlightCell],
    theme: &Theme,
    result: &mut HashMap<(usize, usize), Color32>,
) {
    if text.trim().is_empty() {
        return;
    }

    // Broad tokens first, then more specific ones so dates, IPs and URLs
    // override the numbers they contain.
    apply_regex_matches(&NUMBER_RE, text, line, theme.syntax.number, result);
    apply_regex_matches(&BRACKET_TAG_RE, text, line, theme.syntax.bracket, result);
    apply_regex_matches(&TIME_RE, text, line, theme.syntax.time, result);
    apply_regex_matches(&TIMESTAMP_RE, text, line, theme.syntax.time, result);
    apply_regex_matches(&CONSTANT_RE, text, line, theme.syntax.constant, result);
    for matched in LEVEL_RE.find_iter(text) {
        apply_highlight_range(
            line,
            char_index_at(text, matched.start()),
            char_index_at(text, matched.end()),
            level_color(matched.as_str(), theme),
            result,
        );
    }
    apply_regex_matches(&FILE_LINE_RE, text, line, theme.syntax.path, result);
    for matched in LOGGER_RE.find_iter(text) {
        if matched.as_str().chars().any(char::is_uppercase) {
            apply_highlight_range(
                line,
                char_index_at(text, matched.start()),
                char_index_at(text, matched.end()),
                theme.syntax.path,
                result,
            );
        }
    }
    for captures in KEY_VALUE_RE.captures_iter(text) {
        if let Some(key) = captures.get(1) {
            apply_highlight_range(
                line,
                char_index_at(text, key.start()),
                char_index_at(text, key.end()),
                theme.syntax.key,
                result,
            );
        }
    }
    apply_regex_matches(&BOOL_RE, text, line, theme.syntax.boolean, result);
    apply_regex_matches(&IPV4_RE, text, line, theme.syntax.url, result);
    apply_regex_matches(&URL_RE, text, line, theme.syntax.url, result);

    // Strings go last: quoted text must not be recolored as timestamps,
    // levels, identifiers or numbers inside it. A string immediately followed
    // by ':' is a JSON / Python dict key.
    apply_string_matches(&DOUBLE_STRING_RE, text, line, theme, result, false);
    apply_string_matches(&SINGLE_STRING_RE, text, line, theme, result, true);
}

/// A prefix before a prompt marker that already looks like log/structured data
/// must not be treated as a shell prompt. This keeps log lines that happen to
/// contain "$ " from being parsed as commands.
fn looks_like_log_prefix(prefix: &str) -> bool {
    TIMESTAMP_RE.is_match(prefix)
        || LEVEL_RE.is_match(prefix)
        || prefix.contains('{')
        || ((prefix.contains('"') || prefix.contains('\'')) && prefix.contains(':'))
}

fn inside_quotes(text: &str, char_index: usize) -> bool {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, ch) in text.chars().enumerate() {
        if index >= char_index {
            break;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None => {}
        }
    }
    quote.is_some()
}

fn input_highlight_cells<L: alacritty_terminal::event::EventListener>(
    term: &Term<L>,
    theme: &Theme,
    rows: usize,
    columns: usize,
    highlight_commands: bool,
    highlight_output: bool,
) -> HashMap<(usize, usize), Color32> {
    let mut result = HashMap::new();
    let content = term.renderable_content();
    let alt_screen = content.mode.contains(TermMode::ALT_SCREEN);
    let display_offset = content.display_offset;
    let mut screen: Vec<Vec<(char, usize, bool)>> = vec![Vec::new(); rows];
    let mut wrapped = vec![false; rows];
    for indexed in content.display_iter {
        let row = indexed.point.line.0 + display_offset as i32;
        if row < 0 || row as usize >= rows {
            continue;
        }
        let col = indexed.point.column.0;
        if col >= columns {
            continue;
        }
        let flags = indexed.cell.flags;
        if col == columns - 1 && flags.contains(Flags::WRAPLINE) {
            wrapped[row as usize] = true;
        }
        if flags.contains(Flags::WIDE_CHAR_SPACER)
            || flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let fg = resolve_color(indexed.cell.fg, content.colors, theme);
        let selected = content
            .selection
            .is_some_and(|range| range.contains(indexed.point));
        let eligible = is_plain_command_color(fg)
            && !selected
            && !flags.contains(Flags::INVERSE)
            && !flags.contains(Flags::HIDDEN);
        screen[row as usize].push((indexed.cell.c, col, eligible));
    }

    // GNU screen/tmux run the remote shell inside the alternate screen. If the
    // cursor is sitting on a shell prompt there, command highlighting is safe.
    // Full-screen applications (nano, vim, less, htop) are never repainted:
    // their own colors are kept untouched, including log-looking output.
    let commands_allowed = highlight_commands
        && if alt_screen {
            let cursor_row = content.cursor.point.line.0 + display_offset as i32;
            cursor_row >= 0 && (cursor_row as usize) < rows && {
                let raw: String = screen[cursor_row as usize]
                    .iter()
                    .map(|(ch, _, _)| *ch)
                    .collect();
                crate::shell::prompt_command_start(&raw).is_some()
            }
        } else {
            true
        };

    // Join wrapped rows back into logical lines. This lets a long command or a
    // long log record keep highlighting across the terminal's soft wraps.
    let mut logical_lines: Vec<Vec<HighlightCell>> = Vec::new();
    let mut current: Vec<HighlightCell> = Vec::new();
    for (row, cells) in screen.iter().enumerate() {
        if row > 0 && !wrapped[row - 1] && !current.is_empty() {
            logical_lines.push(std::mem::take(&mut current));
        }
        let mut end = cells.len();
        if !wrapped[row] {
            while end > 0 && cells[end - 1].0 == ' ' {
                end -= 1;
            }
        }
        for &(ch, col, eligible) in &cells[..end] {
            current.push((ch, row, col, eligible));
        }
    }
    if !current.is_empty() {
        logical_lines.push(current);
    }

    for line in &logical_lines {
        let text: String = line.iter().map(|cell| cell.0).collect();
        let prompt_start = crate::shell::prompt_command_start(&text);
        let is_command = commands_allowed
            && prompt_start.is_some_and(|start| {
                let prefix: String = text.chars().take(start).collect();
                !looks_like_log_prefix(&prefix) && !inside_quotes(&text, start)
            });

        if is_command {
            // Highlight commands after every prompt marker, not only the
            // current input line. This keeps executed commands colored in the
            // visible history (including plain bash over SSH, where the remote
            // shell has no syntax highlighting of its own).
            if let Some(start) = prompt_start {
                let command: String = text.chars().skip(start).collect();
                if !command.trim().is_empty() {
                    let command_chars: Vec<char> = command.chars().collect();
                    for token in crate::shell::tokens(&command) {
                        let Some(color) = token.kind.terminal_color(theme) else {
                            continue;
                        };
                        for char_index in token.start..token.end {
                            let Some(ch) = command_chars.get(char_index) else {
                                continue;
                            };
                            if *ch == ' ' || *ch == '\n' {
                                continue;
                            }
                            let whole_index = start + char_index;
                            if let Some(&(_, row, col, eligible)) = line.get(whole_index)
                                && eligible
                            {
                                result.insert((row, col), color);
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Everything else is output: logs, docker output, JSON, Python dicts,
        // command results. Generic token highlighting works for any format,
        // but alternate-screen applications are left exactly as they draw.
        if highlight_output && !alt_screen {
            highlight_output_line(&text, line, theme, &mut result);
        }
    }
    result
}

fn mouse_report(mode: TermMode, button: u8, col: usize, row: usize, pressed: bool) -> Vec<u8> {
    let col = col.saturating_add(1).min(223);
    let row = row.saturating_add(1).min(223);
    if mode.contains(TermMode::SGR_MOUSE) {
        let final_byte = if pressed { 'M' } else { 'm' };
        format!("\x1b[<{button};{col};{row}{final_byte}").into_bytes()
    } else {
        let mut bytes = vec![0x1b, b'[', b'M'];
        bytes.push(32u8.saturating_add(button));
        bytes.push(32u8.saturating_add(col as u8));
        bytes.push(32u8.saturating_add(row as u8));
        bytes
    }
}

/// Render a terminal and push input actions. Returns true if the widget has focus.
#[allow(clippy::too_many_arguments)]
pub fn show_terminal(
    ui: &mut egui::Ui,
    session: &Session,
    theme: &Theme,
    font_size: f32,
    syntax_highlighting: bool,
    output_highlighting: bool,
    search: Option<&mut TermSearch>,
    focus_target: &mut Option<u64>,
    actions: &mut Vec<TermAction>,
    accept_input: bool,
) -> bool {
    let available = ui.available_size();
    let (rect, response) = ui.allocate_exact_size(available, egui::Sense::click_and_drag());

    if accept_input && focus_target == &Some(session.id) {
        response.request_focus();
        *focus_target = None;
    }
    if accept_input && response.clicked() {
        response.request_focus();
    }

    let focused = accept_input && response.has_focus();
    if focused {
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                response.id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }

    let font_id = FontId::monospace(font_size);
    let (cell_width, cell_height) = {
        let galley =
            ui.painter()
                .layout_no_wrap("MMMMMMMMMM".to_owned(), font_id.clone(), Color32::WHITE);
        (
            (galley.size().x / 10.0).max(1.0),
            galley.size().y.max(font_size),
        )
    };
    let columns = ((rect.width() / cell_width).floor() as usize).max(2);
    let rows = ((rect.height() / cell_height).floor() as usize).max(1);
    session.resize(columns, rows);

    let mut runs: Vec<Run> = Vec::new();
    let mut cursor_info: Option<CursorInfo> = None;
    let mode;
    let display_offset;

    {
        let term = session
            .term
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let content = term.renderable_content();
        let colors = content.colors;
        display_offset = content.display_offset;
        let cursor = content.cursor;
        mode = content.mode;
        let selection = content.selection;
        let input_highlights = if syntax_highlighting || output_highlighting {
            input_highlight_cells(
                &term,
                theme,
                rows,
                columns,
                syntax_highlighting,
                output_highlighting,
            )
        } else {
            HashMap::new()
        };

        let alt_screen = content.mode.contains(TermMode::ALT_SCREEN);
        let mut search_highlights: HashMap<(usize, usize), bool> = HashMap::new();
        if let Some(search) = search
            && search.session_id == Some(session.id)
            && !alt_screen
        {
            {
                // Refresh is a no-op unless the query changed or enough time
                // passed, so typing stays responsive on large scrollbacks.
                search.refresh(&term, ui.input(|input| input.time));
                for (index, found) in search.matches.iter().enumerate() {
                    let active = index == search.active;
                    for &(line, col) in &found.cells {
                        let visible_row = line + display_offset as i32;
                        if visible_row >= 0 && visible_row < rows as i32 {
                            search_highlights.insert((visible_row as usize, col), active);
                        }
                    }
                }
            }
        }

        let cursor_color = resolve_color(Color::Named(NamedColor::Cursor), colors, theme);
        let mut cursor_char = ' ';

        let mut current: Option<Run> = None;
        for indexed in content.display_iter {
            let flags = indexed.cell.flags;
            if flags.contains(Flags::WIDE_CHAR_SPACER)
                || flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let row = indexed.point.line.0 + display_offset as i32;
            if row < 0 || row as usize >= rows {
                continue;
            }
            let row = row as usize;
            let col = indexed.point.column.0;
            if col >= columns {
                continue;
            }
            let mut fg = resolve_color(indexed.cell.fg, colors, theme);
            let mut bg = resolve_color(indexed.cell.bg, colors, theme);
            if flags.contains(Flags::DIM) || flags.contains(Flags::DIM_BOLD) {
                fg = mix(fg, bg, 0.5);
            }
            let selected = selection.is_some_and(|range| range.contains(indexed.point));
            if flags.contains(Flags::INVERSE) || selected {
                std::mem::swap(&mut fg, &mut bg);
            }
            if flags.contains(Flags::HIDDEN) {
                fg = bg;
            }
            if let Some(color) = input_highlights.get(&(row, col)) {
                fg = *color;
            }
            if let Some(active) = search_highlights.get(&(row, col)) {
                if *active {
                    bg = theme.syntax.warn;
                    fg = theme.bg;
                } else {
                    bg = mix(theme.syntax.warn, theme.bg, 0.55);
                }
            }

            if indexed.point == cursor.point {
                cursor_char = indexed.cell.c;
            }

            let new_run = current.as_ref().is_none_or(|run| {
                run.row != row || run.fg != fg || run.bg != bg || run.flags != flags
            });
            if new_run {
                if let Some(run) = current.take() {
                    runs.push(run);
                }
                current = Some(Run {
                    row,
                    col,
                    width: 0,
                    text: String::new(),
                    fg,
                    bg,
                    flags,
                });
            }
            if let Some(run) = current.as_mut() {
                run.text.push(indexed.cell.c);
                run.width += if flags.contains(Flags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
            }
        }
        if let Some(run) = current.take() {
            runs.push(run);
        }

        let cursor_row = cursor.point.line.0 + display_offset as i32;
        if cursor_row >= 0 && cursor_row < rows as i32 && cursor.point.column.0 < columns {
            cursor_info = Some(CursorInfo {
                row: cursor_row,
                col: cursor.point.column.0,
                shape: cursor.shape,
                color: cursor_color,
                ch: cursor_char,
            });
        }
    }

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme.bg);

    for run in &runs {
        let x = rect.min.x + run.col as f32 * cell_width;
        let y = rect.min.y + run.row as f32 * cell_height;
        let run_width = run.width as f32 * cell_width;
        if run.bg != theme.bg {
            painter.rect_filled(
                Rect::from_min_size(Pos2::new(x, y), Vec2::new(run_width, cell_height)),
                0.0,
                run.bg,
            );
        }
        if run.text.trim().is_empty() {
            continue;
        }
        painter.text(
            Pos2::new(x, y),
            Align2::LEFT_TOP,
            &run.text,
            font_id.clone(),
            run.fg,
        );
        let underline = Flags::UNDERLINE
            | Flags::DOUBLE_UNDERLINE
            | Flags::UNDERCURL
            | Flags::DOTTED_UNDERLINE
            | Flags::DASHED_UNDERLINE;
        if run.flags.intersects(underline) {
            painter.line_segment(
                [
                    Pos2::new(x, y + cell_height - 1.0),
                    Pos2::new(x + run_width, y + cell_height - 1.0),
                ],
                Stroke::new(1.0, run.fg),
            );
        }
        if run.flags.contains(Flags::STRIKEOUT) {
            let mid = y + cell_height * 0.5;
            painter.line_segment(
                [Pos2::new(x, mid), Pos2::new(x + run_width, mid)],
                Stroke::new(1.0, run.fg),
            );
        }
    }

    if let Some(cursor) = &cursor_info
        && cursor.shape != CursorShape::Hidden
    {
        let x = rect.min.x + cursor.col as f32 * cell_width;
        let y = rect.min.y + cursor.row as f32 * cell_height;
        let cursor_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(cell_width, cell_height));
        match cursor.shape {
            CursorShape::Block => {
                painter.rect_filled(cursor_rect, 0.0, cursor.color);
                if cursor.ch != ' ' {
                    painter.text(
                        Pos2::new(x, y),
                        Align2::LEFT_TOP,
                        cursor.ch,
                        font_id.clone(),
                        theme.bg,
                    );
                }
            }
            CursorShape::HollowBlock => {
                painter.rect_stroke(
                    cursor_rect,
                    0.0,
                    Stroke::new(1.0, cursor.color),
                    StrokeKind::Inside,
                );
            }
            CursorShape::Beam => {
                painter.rect_filled(
                    Rect::from_min_size(Pos2::new(x, y), Vec2::new(2.0, cell_height)),
                    0.0,
                    cursor.color,
                );
            }
            CursorShape::Underline => {
                painter.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(x, y + cell_height - 2.0),
                        Vec2::new(cell_width, 2.0),
                    ),
                    0.0,
                    cursor.color,
                );
            }
            CursorShape::Hidden => {}
        }
    }

    let mouse_reporting =
        mode.intersects(TermMode::MOUSE_MODE) && !ui.input(|input| input.modifiers.shift);
    // Mouse selection. Selection ranges are stored in grid coordinates.
    if !mouse_reporting
        && let Some(pos) = response.interact_pointer_pos()
        && (response.drag_started() || response.dragged())
    {
        let local = pos - rect.min;
        let col = (local.x / cell_width)
            .floor()
            .clamp(0.0, columns.saturating_sub(1) as f32) as usize;
        let visual_row = (local.y / cell_height)
            .floor()
            .clamp(0.0, rows.saturating_sub(1) as f32) as i32;
        let line = visual_row - display_offset as i32;
        let point = Point::new(Line(line), Column(col));
        let mut term = session
            .term
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if response.drag_started() {
            term.selection = Some(Selection::new(SelectionType::Simple, point, Side::Left));
        } else if let Some(selection) = term.selection.as_mut() {
            selection.update(point, Side::Left);
        }
        drop(term);
        ui.ctx().request_repaint();
    }
    if response.clicked() {
        let mut term = session
            .term
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        term.selection = None;
    }

    // Mouse wheel scrolls through the scrollback, unless the application
    // requested mouse reporting (then the wheel is sent to it).
    if response.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll.abs() > 0.1 {
            if mouse_reporting {
                let pos = response.hover_pos().unwrap_or_else(|| rect.center());
                let local = pos - rect.min;
                let col = (local.x / cell_width)
                    .floor()
                    .clamp(0.0, columns.saturating_sub(1) as f32)
                    as usize;
                let row = (local.y / cell_height)
                    .floor()
                    .clamp(0.0, rows.saturating_sub(1) as f32) as usize;
                let button = if scroll > 0.0 { 64 } else { 65 };
                actions.push(TermAction::Mouse {
                    session_id: session.id,
                    bytes: mouse_report(mode, button, col, row, true),
                });
            } else {
                let lines = (scroll / cell_height).round() as i32;
                if lines != 0 {
                    session.scroll(lines);
                }
            }
        }
    }

    if mouse_reporting && accept_input && response.hovered()
        || mouse_reporting && response.has_focus()
    {
        let raw_pos = response
            .interact_pointer_pos()
            .or_else(|| response.hover_pos());
        if let Some(pos) = raw_pos {
            let local = pos - rect.min;
            let col = (local.x / cell_width)
                .floor()
                .clamp(0.0, columns.saturating_sub(1) as f32) as usize;
            let row = (local.y / cell_height)
                .floor()
                .clamp(0.0, rows.saturating_sub(1) as f32) as usize;
            if response.clicked() {
                actions.push(TermAction::Mouse {
                    session_id: session.id,
                    bytes: mouse_report(mode, 0, col, row, true),
                });
                actions.push(TermAction::Mouse {
                    session_id: session.id,
                    bytes: mouse_report(mode, 0, col, row, false),
                });
            }
            if response.secondary_clicked() {
                actions.push(TermAction::Mouse {
                    session_id: session.id,
                    bytes: mouse_report(mode, 2, col, row, true),
                });
                actions.push(TermAction::Mouse {
                    session_id: session.id,
                    bytes: mouse_report(mode, 2, col, row, false),
                });
            }
            if mode.contains(TermMode::MOUSE_DRAG) {
                if response.drag_started() {
                    actions.push(TermAction::Mouse {
                        session_id: session.id,
                        bytes: mouse_report(mode, 0, col, row, true),
                    });
                } else if response.dragged() {
                    actions.push(TermAction::Mouse {
                        session_id: session.id,
                        bytes: mouse_report(mode, 32, col, row, true),
                    });
                } else if response.drag_stopped() {
                    actions.push(TermAction::Mouse {
                        session_id: session.id,
                        bytes: mouse_report(mode, 0, col, row, false),
                    });
                }
            }
        }
    }

    if focused {
        let modifiers = ui.input(|i| i.modifiers);
        let events = ui.input(|i| i.events.clone());
        for event in events {
            let bytes = match &event {
                Event::Text(text) => {
                    if modifiers.ctrl || modifiers.alt || modifiers.command || text.is_empty() {
                        None
                    } else {
                        Some(text.as_bytes().to_vec())
                    }
                }
                Event::Paste(text) => {
                    let clean = sanitize_paste(text);
                    let multiline = clean.contains('\n') || clean.contains('\r');
                    let lines = clean.lines().count().max(1);
                    let data = bracketed_paste(&clean, mode);
                    if !data.is_empty() {
                        actions.push(TermAction::Paste {
                            session_id: session.id,
                            bytes: data,
                            multiline,
                            lines,
                        });
                    }
                    continue;
                }
                Event::Copy => Some(vec![0x03]),
                Event::Cut => Some(vec![0x18]),
                Event::Key {
                    key,
                    pressed: true,
                    modifiers: event_modifiers,
                    ..
                } => {
                    // Copy shortcut handled here because egui emits Key for Ctrl+Shift+C.
                    if (event_modifiers.ctrl || event_modifiers.command)
                        && event_modifiers.shift
                        && matches!(key, Key::C)
                    {
                        actions.push(TermAction::Copy {
                            session_id: session.id,
                        });
                        None
                    } else if ((event_modifiers.ctrl || event_modifiers.command)
                        && event_modifiers.shift
                        && matches!(key, Key::V))
                        || (event_modifiers.shift && matches!(key, Key::Insert))
                    {
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                        None
                    } else if (event_modifiers.ctrl || event_modifiers.command)
                        && !event_modifiers.shift
                        && matches!(key, Key::Insert)
                    {
                        actions.push(TermAction::Copy {
                            session_id: session.id,
                        });
                        None
                    } else {
                        key_bytes(*key, *event_modifiers, mode)
                    }
                }
                _ => None,
            };
            if let Some(bytes) = bytes
                && !bytes.is_empty()
            {
                actions.push(TermAction::Input {
                    session_id: session.id,
                    bytes,
                });
            }
        }
    }

    if !mouse_reporting {
        response.context_menu(|ui| {
            let selection = session.selection_text();
            if let Some(text) = &selection
                && ui.button("Копировать выделение").clicked()
            {
                ui.ctx().copy_text(text.clone());
                ui.close();
            }
            if ui.button("Копировать экран").clicked() {
                ui.ctx().copy_text(session.screen_text());
                ui.close();
            }
            if ui.button("Вставить").clicked() {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                ui.close();
            }
            ui.separator();
            if ui.button("Прокрутить вниз").clicked() {
                session.scroll_to_bottom();
                ui.close();
            }
        });
    }
    focused
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::term::Config as TermConfig;
    use alacritty_terminal::vte::ansi::Processor;

    struct TestDims {
        columns: usize,
        screen_lines: usize,
    }

    impl Dimensions for TestDims {
        fn total_lines(&self) -> usize {
            self.screen_lines
        }

        fn screen_lines(&self) -> usize {
            self.screen_lines
        }

        fn columns(&self) -> usize {
            self.columns
        }
    }

    fn test_term(columns: usize, screen_lines: usize) -> Term<VoidListener> {
        Term::new(
            TermConfig {
                scrolling_history: 0,
                ..Default::default()
            },
            &TestDims {
                columns,
                screen_lines,
            },
            VoidListener,
        )
    }

    fn feed(term: &mut Term<VoidListener>, text: &str) {
        let mut parser: Processor = Processor::new();
        parser.advance(term, text.as_bytes());
    }

    #[test]
    fn highlights_remote_bash_command() {
        let theme = Theme::dracula();
        let prompt = "iot-user@iot-user:~/iot$ ";
        let plain = format!("{prompt}tail -f /storage/a.log");
        let mut term = test_term(80, 24);
        feed(
            &mut term,
            "\x1b[01;32miot-user@iot-user\x1b[00m:\x1b[01;34m~/iot\x1b[00m$ tail -f /storage/a.log",
        );
        let cells = input_highlight_cells(&term, &theme, 24, 80, true, true);
        let start = crate::shell::prompt_command_start(&plain).unwrap();
        assert_eq!(cells.get(&(0, start)), Some(&theme.ansi[2]));
        assert_eq!(cells.get(&(0, start + 5)), Some(&theme.ansi[6]));
        assert_eq!(
            cells.get(&(0, plain.find("/storage").unwrap())),
            Some(&theme.ansi[4])
        );
    }

    #[test]
    fn highlights_command_after_soft_wrap() {
        let theme = Theme::dracula();
        let columns = 40;
        let prompt = "iot-user@iot-user:~/iot$ ";
        let long_path = "/storage/iot/core/var/log/eltex-sc/2/server.log";
        let plain = format!("{prompt}echo {long_path}");
        let mut term = test_term(columns, 24);
        feed(&mut term, &plain);
        let cells = input_highlight_cells(&term, &theme, 24, columns, true, true);
        let index = plain.find(long_path).unwrap();
        assert_eq!(
            cells.get(&(index / columns, index % columns)),
            Some(&theme.ansi[4])
        );
    }

    #[test]
    fn highlights_log_levels_and_tokens() {
        let theme = Theme::dracula();
        let text = "2026-12-16 04:19:44.993 [olapserviceTaskScheduler-1] DEBUG HazelcastLockProvider.tryLock:156 lock - already locked";
        let mut term = test_term(140, 24);
        feed(&mut term, text);
        let cells = input_highlight_cells(&term, &theme, 24, 140, true, true);
        assert_eq!(cells.get(&(0, 0)), Some(&theme.syntax.time));
        assert_eq!(
            cells.get(&(0, text.find("DEBUG").unwrap())),
            Some(&theme.syntax.debug)
        );
        assert_eq!(
            cells.get(&(0, text.find("olapserviceTaskScheduler-1").unwrap())),
            Some(&theme.syntax.bracket)
        );
        assert_eq!(
            cells.get(&(0, text.find("HazelcastLockProvider").unwrap())),
            Some(&theme.syntax.path)
        );
        assert_eq!(cells.get(&(0, text.find("already").unwrap())), None);
    }

    #[test]
    fn highlights_log_after_soft_wrap() {
        let theme = Theme::dracula();
        let columns = 40;
        let text = "2026-12-16 04:19:44.993 [olapserviceTaskScheduler-1] DEBUG HazelcastLockProvider.tryLock:156 lock - already locked";
        let mut term = test_term(columns, 24);
        feed(&mut term, text);
        let cells = input_highlight_cells(&term, &theme, 24, columns, true, true);
        let index = text.find("DEBUG").unwrap();
        assert_eq!(
            cells.get(&(index / columns, index % columns)),
            Some(&theme.syntax.debug)
        );
    }

    #[test]
    fn alternate_screen_is_not_recolored() {
        let theme = Theme::dracula();
        let text = "2026-12-16 04:19:44.993 [olapserviceTaskScheduler-1] DEBUG HazelcastLockProvider.tryLock:156 lock - already locked";
        let mut term = test_term(140, 24);
        feed(&mut term, "\x1b[?1049h\x1b[2J\x1b[H");
        feed(&mut term, text);
        let cells = input_highlight_cells(&term, &theme, 24, 140, true, true);
        assert!(
            cells.is_empty(),
            "alternate-screen apps keep their own colors"
        );
    }

    #[test]
    fn highlights_go_gateway_log() {
        let theme = Theme::dracula();
        let text = "2026-12-16 04:34:44.929 INFO egress/proxy.go:67 egress connection {\"remote_addr\": \"10.0.1.198:50398\", \"outcome\": \"denied\"}";
        let mut term = test_term(180, 24);
        feed(&mut term, text);
        let cells = input_highlight_cells(&term, &theme, 24, 180, true, true);
        assert_eq!(cells.get(&(0, 0)), Some(&theme.syntax.time));
        assert_eq!(
            cells.get(&(0, text.find("INFO").unwrap())),
            Some(&theme.syntax.info)
        );
        assert_eq!(
            cells.get(&(0, text.find("egress/proxy.go").unwrap())),
            Some(&theme.syntax.path)
        );
        assert_eq!(
            cells.get(&(0, text.find("\"outcome\"").unwrap())),
            Some(&theme.syntax.key)
        );
        assert_eq!(
            cells.get(&(0, text.find("\"denied\"").unwrap() + 1)),
            Some(&theme.syntax.string)
        );
    }

    #[test]
    fn highlights_warning_first_log() {
        let theme = Theme::dracula();
        let text = "WARNING 2026-12-16 04:35:50 [RUNTIME_CONFIG] Registration/heartbeat failed: code=UNIMPLEMENTED";
        let mut term = test_term(160, 24);
        feed(&mut term, text);
        let cells = input_highlight_cells(&term, &theme, 24, 160, true, true);
        assert_eq!(cells.get(&(0, 0)), Some(&theme.syntax.warn));
        assert_eq!(
            cells.get(&(0, text.find("2026-12-16").unwrap())),
            Some(&theme.syntax.time)
        );
        assert_eq!(
            cells.get(&(0, text.find("[RUNTIME_CONFIG]").unwrap())),
            Some(&theme.syntax.bracket)
        );
        assert_eq!(
            cells.get(&(0, text.find("RUNTIME_CONFIG").unwrap())),
            Some(&theme.syntax.constant)
        );
        assert_eq!(
            cells.get(&(0, text.find("code").unwrap())),
            Some(&theme.syntax.key)
        );
        assert_eq!(
            cells.get(&(0, text.find("UNIMPLEMENTED").unwrap())),
            Some(&theme.syntax.constant)
        );
    }

    #[test]
    fn highlights_python_dict_dump() {
        let theme = Theme::dracula();
        let text = r"{'state': 'ok', 'count': 3}";
        let mut term = test_term(80, 24);
        feed(&mut term, text);
        let cells = input_highlight_cells(&term, &theme, 24, 80, true, true);
        assert_eq!(
            cells.get(&(0, text.find("'state'").unwrap())),
            Some(&theme.syntax.key)
        );
        assert_eq!(
            cells.get(&(0, text.find("'ok'").unwrap() + 1)),
            Some(&theme.syntax.string)
        );
        assert_eq!(
            cells.get(&(0, text.find("'count'").unwrap())),
            Some(&theme.syntax.key)
        );
        assert_eq!(
            cells.get(&(0, text.find('3').unwrap())),
            Some(&theme.syntax.number)
        );
    }

    #[test]
    fn log_with_dollar_inside_is_not_a_command() {
        let theme = Theme::dracula();
        let text = r"{'price': '$ 5'}";
        let mut term = test_term(80, 24);
        feed(&mut term, text);
        let cells = input_highlight_cells(&term, &theme, 24, 80, true, true);
        assert_eq!(
            cells.get(&(0, text.find("'price'").unwrap())),
            Some(&theme.syntax.key)
        );
        assert_eq!(
            cells.get(&(0, text.find("'$ 5'").unwrap() + 1)),
            Some(&theme.syntax.string)
        );
    }

    #[test]
    fn plain_output_is_not_highlighted() {
        let theme = Theme::dracula();
        let mut term = test_term(80, 24);
        feed(
            &mut term,
            "plain program output without a prompt or log level",
        );
        let cells = input_highlight_cells(&term, &theme, 24, 80, true, true);
        assert!(cells.is_empty());
    }

    #[test]
    fn maps_enter_tab_and_backspace() {
        assert_eq!(
            key_bytes(Key::Enter, Modifiers::NONE, TermMode::empty()),
            Some(vec![b'\r'])
        );
        assert_eq!(
            key_bytes(Key::Tab, Modifiers::NONE, TermMode::empty()),
            Some(vec![b'\t'])
        );
        assert_eq!(
            key_bytes(Key::Tab, Modifiers::SHIFT, TermMode::empty()),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            key_bytes(Key::Backspace, Modifiers::NONE, TermMode::empty()),
            Some(vec![0x7f])
        );
    }

    #[test]
    fn maps_arrows_with_cursor_mode_and_modifiers() {
        assert_eq!(
            key_bytes(Key::ArrowUp, Modifiers::NONE, TermMode::empty()),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            key_bytes(Key::ArrowUp, Modifiers::NONE, TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            key_bytes(Key::ArrowUp, Modifiers::CTRL, TermMode::empty()),
            Some(b"\x1b[1;5A".to_vec())
        );
        assert_eq!(
            key_bytes(Key::PageUp, Modifiers::SHIFT, TermMode::empty()),
            Some(b"\x1b[5;2~".to_vec())
        );
    }

    #[test]
    fn maps_ctrl_letters_and_alt_prefix() {
        assert_eq!(
            key_bytes(Key::A, Modifiers::CTRL, TermMode::empty()),
            Some(vec![1])
        );
        assert_eq!(
            key_bytes(Key::Space, Modifiers::CTRL, TermMode::empty()),
            Some(vec![0])
        );
        assert_eq!(
            key_bytes(Key::F, Modifiers::ALT, TermMode::empty()),
            Some(b"\x1bf".to_vec())
        );
    }

    #[test]
    fn neutral_command_colors_are_plain() {
        assert!(is_plain_command_color(Color32::from_rgb(255, 255, 255)));
        assert!(is_plain_command_color(Color32::from_rgb(0xf8, 0xf8, 0xf2)));
        assert!(is_plain_command_color(Color32::from_rgb(0x1f, 0x23, 0x28)));
        assert!(!is_plain_command_color(Color32::from_rgb(0x50, 0xfa, 0x7b)));
        assert!(!is_plain_command_color(Color32::from_rgb(0x61, 0xaf, 0xef)));
    }

    #[test]
    fn bracketed_paste_wraps_only_when_enabled() {
        assert_eq!(bracketed_paste("hi", TermMode::empty()), b"hi".to_vec());
        assert_eq!(
            bracketed_paste("hi", TermMode::BRACKETED_PASTE),
            b"\x1b[200~hi\x1b[201~".to_vec()
        );
    }

    #[test]
    fn ubuntu_theme_uses_aubergine_tango_palette() {
        let theme = Theme::by_name("ubuntu");
        assert_eq!(theme.bg, Color32::from_rgb(0x30, 0x0A, 0x24));
        assert_eq!(theme.fg, Color32::WHITE);
        assert_eq!(theme.cursor, Color32::WHITE);
        assert_eq!(theme.ansi[1], Color32::from_rgb(0xCC, 0x00, 0x00));
        assert_eq!(theme.ansi[6], Color32::from_rgb(0x06, 0x98, 0x9A));
        assert_eq!(theme.ansi[10], Color32::from_rgb(0x8A, 0xE2, 0x34));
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
    fn syntax_tokens_meet_wcag_aa_on_every_theme() {
        for (name, _, _) in crate::design::THEMES {
            let theme = Theme::by_name(name);
            for color in [
                theme.syntax.time,
                theme.syntax.debug,
                theme.syntax.info,
                theme.syntax.warn,
                theme.syntax.error,
                theme.syntax.key,
                theme.syntax.string,
                theme.syntax.number,
                theme.syntax.url,
                theme.syntax.path,
                theme.syntax.bracket,
                theme.syntax.constant,
                theme.syntax.boolean,
            ] {
                let ratio = contrast(color, theme.bg);
                assert!(
                    ratio >= 4.5,
                    "{name}: syntax color {color:?} has contrast {ratio:.2}"
                );
            }
        }
    }

    #[test]
    fn output_highlighting_can_be_disabled_separately() {
        let theme = Theme::dracula();
        let text = "2026-12-16 04:19:44.993 DEBUG lock - already locked";
        let mut term = test_term(120, 24);
        feed(&mut term, text);
        let cells = input_highlight_cells(&term, &theme, 24, 120, false, false);
        assert!(cells.is_empty());
        let commands = input_highlight_cells(&term, &theme, 24, 120, true, false);
        assert!(commands.is_empty(), "plain log line is not a command");
    }

    #[test]
    fn search_finds_matches_in_scrollback() {
        let theme = Theme::dracula();
        let mut term = test_term(80, 5);
        feed(&mut term, "alpha needlex\r\nbeta\r\ngamma needle\r\n");
        let mut search = TermSearch {
            session_id: Some(1),
            query: "needle".into(),
            ..Default::default()
        };
        search.refresh(&term, 1.0);
        assert_eq!(search.matches.len(), 2);
        assert_eq!(search.active, 0);
        search.next(false);
        assert_eq!(search.active, 1);
        search.next(true);
        assert_eq!(search.active, 0);
        // Silence unused variable warning for theme in this test.
        let _ = theme;
    }
}
