//! Shared, thread-safe event log used by sessions, hooks and triggers.

use chrono::Local;
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
    Trigger,
    Hook,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Level::Info => "инфо",
            Level::Warn => "предупреждение",
            Level::Error => "ошибка",
            Level::Trigger => "триггер",
            Level::Hook => "хук",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct EventEntry {
    pub date: String,
    pub time: String,
    pub session: String,
    /// Session id parsed from labels like "prod#42". Used to filter the event
    /// panel by the active tab.
    pub session_id: Option<u64>,
    pub level: Level,
    pub text: String,
    /// Original shell command when the event records user input.
    pub command: Option<String>,
}

fn session_id_from_label(label: &str) -> Option<u64> {
    let (_, id) = label.rsplit_once('#')?;
    id.trim().parse().ok()
}

/// Shared log for all sessions. Pushing an event wakes the GUI.
pub struct EventLog {
    entries: Mutex<Vec<EventEntry>>,
    ctx: egui::Context,
    max_entries: usize,
    file: Option<PathBuf>,
}

impl EventLog {
    /// In-memory event log (used by tests and by windows without a data dir).
    #[cfg(test)]
    pub fn new(ctx: egui::Context) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(Vec::new()),
            ctx,
            max_entries: 2000,
            file: None,
        })
    }

    /// Event log that also appends every record to a shared file, so events
    /// from all Blazar windows are kept together.
    pub fn new_with_file(ctx: egui::Context, file: PathBuf) -> Arc<Self> {
        if let Some(parent) = file.parent() {
            crate::config::harden_dir(parent);
        }
        Arc::new(Self {
            entries: Mutex::new(Vec::new()),
            ctx,
            max_entries: 2000,
            file: Some(file),
        })
    }

    pub fn push(&self, session: &str, level: Level, text: impl Into<String>) {
        let now = Local::now();
        let text = text.into();
        let command = text
            .strip_prefix("команда: ")
            .map(str::to_owned)
            .filter(|command| !command.is_empty());
        let entry = EventEntry {
            date: now.format("%Y-%m-%d").to_string(),
            time: now.format("%H:%M:%S").to_string(),
            session: session.to_owned(),
            session_id: session_id_from_label(session),
            level,
            text,
            command,
        };
        if let Some(path) = &self.file {
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            if let Ok(mut file) = options.open(path) {
                let line = format!(
                    "{} [{}] {}: {}\n",
                    now.format("%Y-%m-%d %H:%M:%S"),
                    entry.level.label(),
                    entry.session,
                    entry.text
                );
                let _ = file.write_all(line.as_bytes());
            }
        }
        if let Ok(mut entries) = self.entries.lock() {
            entries.push(entry);
            let len = entries.len();
            if len > self.max_entries {
                entries.drain(0..len - self.max_entries);
            }
        }
        self.ctx.request_repaint();
    }

    /// Path of the shared event file, if persistence is enabled.
    pub fn file_path(&self) -> Option<&PathBuf> {
        self.file.as_ref()
    }

    pub fn snapshot(&self) -> Vec<EventEntry> {
        self.entries
            .lock()
            .map(|entries| entries.clone())
            .unwrap_or_default()
    }

    pub fn clear(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }
}

/// Everything a session thread needs to reach the GUI.
#[derive(Clone)]
pub struct Runtime {
    pub ctx: egui::Context,
    pub events: Arc<EventLog>,
}

/// Parse one line of the shared events-*.log format:
/// `YYYY-MM-DD HH:MM:SS [level] session: text`.
pub fn parse_event_line(line: &str) -> Option<EventEntry> {
    let (stamp, rest) = line.split_once(" [")?;
    let (level, rest) = rest.split_once("] ")?;
    let (session, text) = rest.split_once(": ")?;
    let mut stamp_parts = stamp.split_whitespace();
    let date = stamp_parts.next()?.to_owned();
    let time = stamp_parts.next()?.to_owned();
    let level = match level.trim() {
        "инфо" => Level::Info,
        "предупреждение" => Level::Warn,
        "ошибка" => Level::Error,
        "триггер" => Level::Trigger,
        "хук" => Level::Hook,
        _ => return None,
    };
    Some(EventEntry {
        date,
        time,
        session: session.to_owned(),
        session_id: session_id_from_label(session),
        level,
        text: text.to_owned(),
        command: None,
    })
}

/// Read every events-*.log in `dir` (oldest first), merging in-memory events
/// and dropping exact duplicates. Used by evidence export so events from
/// previous runs and other windows are not lost.
pub fn collect_events(dir: &std::path::Path, current: &[EventEntry]) -> Vec<EventEntry> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("events-") && name.ends_with(".log"))
        })
        .collect();
    files.sort();
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines() {
            let Some(entry) = parse_event_line(line) else {
                continue;
            };
            let key = (
                entry.date.clone(),
                entry.time.clone(),
                entry.session.clone(),
                entry.level.label(),
                entry.text.clone(),
            );
            if seen.insert(key) {
                entries.push(entry);
            }
        }
    }
    for entry in current {
        let key = (
            entry.date.clone(),
            entry.time.clone(),
            entry.session.clone(),
            entry.level.label(),
            entry.text.clone(),
        );
        if seen.insert(key) {
            entries.push(entry.clone());
        }
    }
    entries.sort_by(|left, right| {
        (&left.date, &left.time)
            .cmp(&(&right.date, &right.time))
            .then_with(|| left.session.cmp(&right.session))
    });
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_events_from_all_files_and_current_buffer() {
        let dir = std::env::temp_dir().join(format!(
            "blazar-events-collect-{}-{}",
            std::process::id(),
            Local::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = egui::Context::default();
        let first = EventLog::new_with_file(ctx.clone(), dir.join("events-2026-12-17.log"));
        first.push("конфиг", Level::Error, "ошибка конфигурации");
        let second = EventLog::new_with_file(ctx, dir.join("events-2026-12-18.log"));
        second.push("prod#42", Level::Info, "команда: ls");
        let current = vec![EventEntry {
            date: "2026-12-18".into(),
            time: "12:00:00".into(),
            session: "окно".into(),
            session_id: None,
            level: Level::Info,
            text: "окно запущено".into(),
            command: None,
        }];
        let all = collect_events(&dir, &current);
        assert!(all.iter().any(|e| e.text == "ошибка конфигурации"));
        assert!(all.iter().any(|e| e.text == "команда: ls"));
        assert!(all.iter().any(|e| e.text == "окно запущено"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_events_to_shared_file() {
        let dir = std::env::temp_dir().join(format!(
            "blazar-events-test-{}-{}",
            std::process::id(),
            Local::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.log");
        let ctx = egui::Context::default();
        let log = EventLog::new_with_file(ctx, path.clone());
        log.push("session-1", Level::Info, "command: ls");
        log.push("prod#42", Level::Info, "команда: echo hi");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("session-1"));
        assert!(text.contains("command: ls"));
        assert_eq!(log.file_path(), Some(&path));
        let entries = log.snapshot();
        assert_eq!(entries[1].session_id, Some(42));
        assert_eq!(entries[1].command.as_deref(), Some("echo hi"));
        assert!(!entries[1].date.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
