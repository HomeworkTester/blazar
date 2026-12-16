//! Human-readable session recording: strip terminal control sequences and keep
//! the log bounded by a configured number of lines.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscapeState {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
    Charset,
}

/// Removes ANSI/VT escape sequences and control characters that look like
/// garbage when a recording is opened in a normal text editor.
#[derive(Clone, Debug)]
pub struct Sanitizer {
    state: EscapeState,
}

impl Default for Sanitizer {
    fn default() -> Self {
        Self {
            state: EscapeState::Normal,
        }
    }
}

impl Sanitizer {
    pub fn feed(&mut self, input: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(input.len());
        for &byte in input {
            match self.state {
                EscapeState::Normal => match byte {
                    0x1b => self.state = EscapeState::Esc,
                    b'\n' | b'\t' => output.push(byte),
                    0x00..=0x1f | 0x7f => {}
                    _ => output.push(byte),
                },
                EscapeState::Esc => match byte {
                    b'[' => self.state = EscapeState::Csi,
                    b']' => self.state = EscapeState::Osc,
                    b'(' | b')' | b'*' | b'+' => self.state = EscapeState::Charset,
                    _ => self.state = EscapeState::Normal,
                },
                EscapeState::Csi => {
                    if (0x40..=0x7e).contains(&byte) {
                        self.state = EscapeState::Normal;
                    }
                }
                EscapeState::Osc => match byte {
                    0x07 => self.state = EscapeState::Normal,
                    0x1b => self.state = EscapeState::OscEsc,
                    _ => {}
                },
                EscapeState::OscEsc => {
                    self.state = if byte == b'\\' {
                        EscapeState::Normal
                    } else {
                        EscapeState::Osc
                    };
                }
                EscapeState::Charset => self.state = EscapeState::Normal,
            }
        }
        output
    }
}

/// Append-only text recorder with a line limit. Old lines are removed when the
/// limit is crossed, so a long-running terminal does not grow the log forever.
pub struct LogRecorder {
    file: File,
    max_lines: usize,
    lines: usize,
    sanitizer: Sanitizer,
}

impl LogRecorder {
    pub fn create(path: &Path, max_lines: usize) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let mut existing = Vec::new();
        file.read_to_end(&mut existing)?;
        let lines = existing.iter().filter(|byte| **byte == b'\n').count();
        file.seek(SeekFrom::End(0))?;
        let mut recorder = Self {
            file,
            max_lines: max_lines.max(100),
            lines,
            sanitizer: Sanitizer::default(),
        };
        if recorder.lines > recorder.max_lines {
            recorder.trim()?;
        }
        Ok(recorder)
    }

    pub fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        let clean = self.sanitizer.feed(bytes);
        if clean.is_empty() {
            return Ok(());
        }
        self.file.write_all(&clean)?;
        self.file.flush()?;
        self.lines += clean.iter().filter(|byte| **byte == b'\n').count();
        // Trim a little later than the exact limit to avoid rewriting the
        // whole file on every single command. The file stays within ~10 %.
        let threshold = self.max_lines + (self.max_lines / 10).max(10);
        if self.lines > threshold {
            self.trim()?;
        }
        Ok(())
    }

    fn trim(&mut self) -> io::Result<()> {
        self.file.flush()?;
        let mut content = Vec::new();
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_to_end(&mut content)?;

        // Split into lines while preserving line endings.
        let starts: VecDeque<usize> = std::iter::once(0)
            .chain(content.iter().enumerate().filter_map(|(index, byte)| {
                if *byte == b'\n' && index + 1 < content.len() {
                    Some(index + 1)
                } else {
                    None
                }
            }))
            .collect();
        let skip = starts.len().saturating_sub(self.max_lines);
        let start = starts.get(skip).copied().unwrap_or(0);
        let kept = content.get(start..).unwrap_or(&[]).to_vec();
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&kept)?;
        self.file.flush()?;
        self.lines = kept.iter().filter(|byte| **byte == b'\n').count();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_and_control_characters() {
        let mut sanitizer = Sanitizer::default();
        let raw = b"\x1b[?2004huser@host$ ls\x1b[?2004l\r\n\x1b]0;title\x07ok\x08!\x1b(Btext\n";
        let clean = sanitizer.feed(raw);
        let text = String::from_utf8_lossy(&clean);
        assert_eq!(text, "user@host$ ls\nok!text\n");
    }

    #[test]
    fn keeps_utf8_text() {
        let mut sanitizer = Sanitizer::default();
        let raw = "привет\n".as_bytes();
        assert_eq!(sanitizer.feed(raw), raw);
    }

    #[test]
    fn limits_the_number_of_lines() {
        let dir = std::env::temp_dir().join(format!(
            "blazar-log-test-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.log");
        let mut recorder = LogRecorder::create(&path, 100).unwrap();
        for index in 0..500 {
            recorder
                .write_raw(format!("line {index}\n").as_bytes())
                .unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.lines().count() <= 120, "{}", text.lines().count());
        assert!(text.contains("line 499"));
        assert!(!text.contains("line 0\n"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
