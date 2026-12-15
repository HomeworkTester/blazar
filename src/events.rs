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
    pub time: String,
    pub session: String,
    pub level: Level,
    pub text: String,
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
        let entry = EventEntry {
            time: now.format("%H:%M:%S").to_string(),
            session: session.to_owned(),
            level,
            text: text.into(),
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

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or(0)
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("session-1"));
        assert!(text.contains("command: ls"));
        assert_eq!(log.file_path(), Some(&path));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
