//! egui terminal widget: renders alacritty's grid and translates keyboard input.

use crate::session::Session;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use egui::{
    Align2, Color32, Event, EventFilter, FontId, Key, Modifiers, Pos2, Rect, Stroke, StrokeKind,
    Vec2,
};

pub enum TermAction {
    Input { session_id: u64, bytes: Vec<u8> },
    Copy { session_id: u64 },
}

pub struct Theme {
    pub bg: Color32,
    pub fg: Color32,
    pub cursor: Color32,
    pub ansi: [Color32; 16],
}

impl Theme {
    pub fn by_name(name: &str) -> Self {
        if name.eq_ignore_ascii_case("light") {
            Self::light()
        } else {
            Self::dark()
        }
    }

    pub fn dark() -> Self {
        Self {
            bg: Color32::from_rgb(0x0d, 0x11, 0x17),
            fg: Color32::from_rgb(0xe6, 0xed, 0xf3),
            cursor: Color32::from_rgb(0x58, 0xa6, 0xff),
            ansi: [
                Color32::from_rgb(0x48, 0x4f, 0x58),
                Color32::from_rgb(0xff, 0x7b, 0x72),
                Color32::from_rgb(0x3f, 0xb9, 0x50),
                Color32::from_rgb(0xd2, 0x99, 0x22),
                Color32::from_rgb(0x58, 0xa6, 0xff),
                Color32::from_rgb(0xbc, 0x8c, 0xff),
                Color32::from_rgb(0x39, 0xc5, 0xcf),
                Color32::from_rgb(0xb1, 0xba, 0xc4),
                Color32::from_rgb(0x6e, 0x76, 0x81),
                Color32::from_rgb(0xff, 0xa1, 0x98),
                Color32::from_rgb(0x56, 0xd3, 0x64),
                Color32::from_rgb(0xe3, 0xb3, 0x41),
                Color32::from_rgb(0x79, 0xc0, 0xff),
                Color32::from_rgb(0xd2, 0xa8, 0xff),
                Color32::from_rgb(0x56, 0xd4, 0xdd),
                Color32::from_rgb(0xf0, 0xf6, 0xfc),
            ],
        }
    }

    pub fn light() -> Self {
        Self {
            bg: Color32::from_rgb(0xff, 0xff, 0xff),
            fg: Color32::from_rgb(0x1f, 0x23, 0x28),
            cursor: Color32::from_rgb(0x09, 0x69, 0xda),
            ansi: [
                Color32::from_rgb(0x24, 0x29, 0x2f),
                Color32::from_rgb(0xcf, 0x22, 0x2e),
                Color32::from_rgb(0x11, 0x6e, 0x29),
                Color32::from_rgb(0x9a, 0x67, 0x00),
                Color32::from_rgb(0x09, 0x69, 0xda),
                Color32::from_rgb(0x82, 0x50, 0xdf),
                Color32::from_rgb(0x1b, 0x7c, 0x83),
                Color32::from_rgb(0x6e, 0x77, 0x81),
                Color32::from_rgb(0x57, 0x60, 0x6a),
                Color32::from_rgb(0xa4, 0x0e, 0x26),
                Color32::from_rgb(0x1a, 0x7f, 0x37),
                Color32::from_rgb(0x4d, 0x2d, 0x00),
                Color32::from_rgb(0x21, 0x8b, 0xff),
                Color32::from_rgb(0x82, 0x50, 0xdf),
                Color32::from_rgb(0x31, 0x92, 0xa2),
                Color32::from_rgb(0x8c, 0x95, 0x9f),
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

/// Render a terminal and push input actions. Returns true if the widget has focus.
pub fn show_terminal(
    ui: &mut egui::Ui,
    session: &Session,
    theme: &Theme,
    font_size: f32,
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

    // Mouse selection. Selection ranges are stored in grid coordinates.
    if let Some(pos) = response.interact_pointer_pos()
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

    // Mouse wheel scrolls through the scrollback.
    if response.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll.abs() > 0.1 {
            let lines = (scroll / cell_height).round() as i32;
            if lines != 0 {
                session.scroll(lines);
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
                Event::Paste(text) => Some(bracketed_paste(text, mode)),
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
    focused
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn bracketed_paste_wraps_only_when_enabled() {
        assert_eq!(bracketed_paste("hi", TermMode::empty()), b"hi".to_vec());
        assert_eq!(
            bracketed_paste("hi", TermMode::BRACKETED_PASTE),
            b"\x1b[200~hi\x1b[201~".to_vec()
        );
    }
}
