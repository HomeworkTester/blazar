//! Small shell/bash syntax highlighter shared by the code editor and the
//! terminal input overlay.

use crate::design::Palette;
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, TextStyle, Ui};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Keyword,
    Command,
    Option,
    String,
    Variable,
    Comment,
    Operator,
    Number,
    Path,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    /// Character offsets (not bytes) into the tokenized string.
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

impl TokenKind {
    pub fn ui_color(self, palette: &Palette) -> Option<Color32> {
        Some(match self {
            Self::Keyword => palette.accent,
            Self::Command => palette.success,
            Self::Option => palette.accent,
            Self::String => palette.warn,
            Self::Variable => palette.accent,
            Self::Comment => palette.muted,
            Self::Operator => palette.danger,
            Self::Number => palette.warn,
            Self::Path => palette.accent,
            Self::Error => palette.danger,
        })
    }

    pub fn terminal_color(self, theme: &crate::terminal::Theme) -> Option<Color32> {
        Some(match self {
            Self::Keyword => theme.ansi[5],
            Self::Command => theme.ansi[2],
            Self::Option => theme.ansi[6],
            Self::String => theme.ansi[3],
            Self::Variable => theme.ansi[5],
            Self::Comment => theme.ansi[8],
            Self::Operator => theme.ansi[1],
            Self::Number => theme.ansi[3],
            Self::Path => theme.ansi[4],
            Self::Error => theme.ansi[1],
        })
    }
}

fn is_word_char(ch: char) -> bool {
    !ch.is_whitespace()
        && !matches!(
            ch,
            '|' | '&' | ';' | '<' | '>' | '(' | ')' | '{' | '}' | '\'' | '"' | '`' | '#'
        )
}

fn is_operator_start(ch: char) -> bool {
    matches!(ch, '|' | '&' | ';' | '<' | '>' | '(' | ')' | '{' | '}')
}

fn is_command_prefix(word: &str) -> bool {
    matches!(
        word,
        "sudo"
            | "env"
            | "command"
            | "nohup"
            | "time"
            | "exec"
            | "xargs"
            | "then"
            | "do"
            | "else"
            | "elif"
            | "if"
            | "while"
            | "until"
            | "!"
            | "builtin"
            | "nice"
            | "ionice"
    )
}

fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "in"
            | "do"
            | "done"
            | "while"
            | "until"
            | "case"
            | "esac"
            | "function"
            | "select"
            | "time"
            | "coproc"
    )
}

fn is_number(word: &str) -> bool {
    !word.is_empty() && word.chars().all(|ch| ch.is_ascii_digit())
}

/// Tokenize shell-like text. Offsets are character positions; newlines are
/// treated as whitespace.
pub fn tokens(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    let mut command_expected = true;

    while index < chars.len() {
        let ch = chars[index];
        if ch == '\n' || ch.is_whitespace() {
            index += 1;
            continue;
        }
        if ch == '#' {
            let mut end = index + 1;
            while end < chars.len() && chars[end] != '\n' {
                end += 1;
            }
            tokens.push(Token {
                start: index,
                end,
                kind: TokenKind::Comment,
            });
            index = end;
            continue;
        }
        if is_operator_start(ch) {
            let start = index;
            // Treat a redirection like `2>` as one operator when it starts
            // with a digit followed by a redirect.
            if ch.is_ascii_digit() {
                let mut end = index + 1;
                while end < chars.len() && chars[end].is_ascii_digit() {
                    end += 1;
                }
                if end < chars.len() && matches!(chars[end], '<' | '>') {
                    index = end;
                }
            }
            index += 1;
            while index < chars.len() && is_operator_start(chars[index]) {
                index += 1;
            }
            let operator: String = chars[start..index].iter().collect();
            tokens.push(Token {
                start,
                end: index,
                kind: TokenKind::Operator,
            });
            if matches!(
                operator.as_str(),
                ";" | "|" | "&" | "&&" | "||" | "|&" | "(" | "{"
            ) {
                command_expected = true;
            }
            continue;
        }
        if matches!(ch, '\'' | '"' | '`') {
            let quote = ch;
            let start = index;
            index += 1;
            let mut closed = false;
            while index < chars.len() {
                if chars[index] == '\\' && quote != '\'' {
                    index += 2.min(chars.len().saturating_sub(index));
                    continue;
                }
                if chars[index] == quote {
                    index += 1;
                    closed = true;
                    break;
                }
                index += 1;
            }
            tokens.push(Token {
                start,
                end: index,
                kind: if closed {
                    TokenKind::String
                } else {
                    TokenKind::Error
                },
            });
            command_expected = false;
            continue;
        }
        if ch == '$' {
            let start = index;
            index += 1;
            if index < chars.len() && chars[index] == '{' {
                index += 1;
                while index < chars.len() && chars[index] != '}' {
                    index += 1;
                }
                if index < chars.len() {
                    index += 1;
                }
            } else if index < chars.len() && chars[index] == '(' {
                index += 1;
                let mut depth = 1;
                while index < chars.len() && depth > 0 {
                    match chars[index] {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    index += 1;
                }
            } else {
                while index < chars.len()
                    && (chars[index].is_ascii_alphanumeric()
                        || matches!(chars[index], '_' | '?' | '*' | '#' | '!' | '-'))
                {
                    index += 1;
                }
            }
            tokens.push(Token {
                start,
                end: index,
                kind: TokenKind::Variable,
            });
            command_expected = false;
            continue;
        }

        let start = index;
        index += 1;
        while index < chars.len() && is_word_char(chars[index]) && chars[index] != '$' {
            index += 1;
        }
        let word: String = chars[start..index].iter().collect();
        let kind = if is_keyword(&word) {
            // Reserved words are highlighted, and several of them still expect
            // a command after them.
            if is_command_prefix(&word) {
                command_expected = true;
            }
            TokenKind::Keyword
        } else if command_expected {
            command_expected = is_command_prefix(&word);
            TokenKind::Command
        } else if word.starts_with('-') && word.len() > 1 {
            TokenKind::Option
        } else if is_number(&word) {
            TokenKind::Number
        } else if word.contains('/') || word.starts_with("~/") || word.starts_with("./") {
            TokenKind::Path
        } else {
            TokenKind::Option
        };
        // Only emit a token for non-option-looking ordinary words? Keep all
        // words, but ordinary arguments use the terminal default color.
        if !matches!(kind, TokenKind::Option) || word.starts_with('-') {
            let kind = if !matches!(kind, TokenKind::Option) {
                kind
            } else {
                TokenKind::Option
            };
            tokens.push(Token {
                start,
                end: index,
                kind: if kind == TokenKind::Option && !word.starts_with('-') {
                    TokenKind::Path
                } else {
                    kind
                },
            });
        }
    }
    tokens
}

/// Start of the command part of a prompt line, as a character index.
pub fn prompt_command_start(line: &str) -> Option<usize> {
    let chars: Vec<char> = line.chars().collect();
    let markers: [(&str, usize); 6] = [
        ("$ ", 2),
        ("# ", 2),
        ("% ", 2),
        ("❯ ", 2),
        ("➜ ", 2),
        ("> ", 2),
    ];
    let mut best: Option<usize> = None;
    let text: String = chars.iter().collect();
    for (marker, len) in markers {
        if let Some(byte) = text.find(marker) {
            let char_start = text[..byte].chars().count() + len;
            if best.is_none_or(|current| char_start < current) {
                best = Some(char_start);
            }
        }
    }
    // Some prompts end with the marker and no trailing space.
    if best.is_none() {
        for (marker, _) in markers {
            if let Some(byte) = text.find(marker.trim_end()) {
                let char_start = text[..byte].chars().count() + marker.trim_end().chars().count();
                if best.is_none_or(|current| char_start < current) {
                    best = Some(char_start);
                }
            }
        }
    }
    best
}

/// Build an egui LayoutJob with shell syntax colors.
pub fn layout_job(ui: &Ui, text: &str, palette: &Palette) -> LayoutJob {
    let font_id = ui
        .style()
        .text_styles
        .get(&TextStyle::Monospace)
        .cloned()
        .unwrap_or_else(|| FontId::monospace(12.5));
    layout_job_with_font(text, palette, font_id)
}

pub fn layout_job_with_font(text: &str, palette: &Palette, font_id: FontId) -> LayoutJob {
    let mut job = LayoutJob::default();
    let chars: Vec<char> = text.chars().collect();
    let mut byte_offsets = Vec::with_capacity(chars.len() + 1);
    let mut byte = 0usize;
    byte_offsets.push(0);
    for ch in &chars {
        byte += ch.len_utf8();
        byte_offsets.push(byte);
    }
    let default = TextFormat {
        font_id: font_id.clone(),
        color: palette.text,
        ..Default::default()
    };
    let mut cursor = 0usize;
    for token in tokens(text) {
        let start = token.start.min(chars.len());
        let end = token.end.min(chars.len());
        if start > cursor {
            job.sections.push(egui::text::LayoutSection::new(
                egui::text::ByteIndex(byte_offsets[cursor])
                    ..egui::text::ByteIndex(byte_offsets[start]),
                default.clone(),
            ));
        }
        job.sections.push(egui::text::LayoutSection::new(
            egui::text::ByteIndex(byte_offsets[start])..egui::text::ByteIndex(byte_offsets[end]),
            TextFormat {
                font_id: font_id.clone(),
                color: token.kind.ui_color(palette).unwrap_or(palette.text),
                ..Default::default()
            },
        ));
        cursor = end.max(cursor);
    }
    if cursor < chars.len() {
        job.sections.push(egui::text::LayoutSection::new(
            egui::text::ByteIndex(byte_offsets[cursor])
                ..egui::text::ByteIndex(byte_offsets[chars.len()]),
            default,
        ));
    }
    job.text = text.to_owned();
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_commands_options_strings_and_comments() {
        let tokens = tokens("sudo apt install -y 'pkg' # note");
        let kinds: Vec<TokenKind> = tokens.iter().map(|token| token.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Command,
                TokenKind::Command,
                TokenKind::Option,
                TokenKind::String,
                TokenKind::Comment
            ]
        );
    }

    #[test]
    fn recognizes_second_command_after_pipe() {
        let tokens = tokens("echo hi | grep -i hi");
        let chars: Vec<char> = "echo hi | grep -i hi".chars().collect();
        let commands: Vec<String> = tokens
            .iter()
            .filter(|token| token.kind == TokenKind::Command)
            .map(|token| chars[token.start..token.end].iter().collect::<String>())
            .collect();
        assert_eq!(commands, vec!["echo", "grep"]);
    }

    #[test]
    fn prompt_marker_finds_command_start() {
        assert_eq!(
            prompt_command_start("user@host:~$ ls -la"),
            Some("user@host:~$ ".chars().count())
        );
        assert_eq!(prompt_command_start("no prompt here"), None);
    }
}
