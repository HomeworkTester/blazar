//! Evidence export: recordings, screen snapshots, manifest and event log.

use crate::config;
use crate::events::EventEntry;
use crate::session::EvidenceEntry;
use chrono::Local;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default)]
pub struct ExportStats {
    pub copied_recordings: usize,
    pub screen_snapshots: usize,
}

/// Copy recordings referenced by `entries`, write live screen snapshots, a JSON
/// manifest and the human-readable event log into `dir`.
pub fn export_evidence(
    dir: &Path,
    entries: &[EvidenceEntry],
    screens: &[(u64, String)],
    events: &[EventEntry],
) -> Result<ExportStats, String> {
    config::harden_dir(dir);

    let mut stats = ExportStats::default();
    for entry in entries {
        let Some(recording) = &entry.recording else {
            continue;
        };
        let source = Path::new(recording);
        if !source.exists() {
            continue;
        }
        let Some(file_name) = source.file_name() else {
            continue;
        };
        let target = dir.join(file_name);
        if std::fs::copy(source, &target).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600));
            }
            stats.copied_recordings += 1;
        }
    }

    for (session_id, text) in screens {
        if config::write_private_atomic(&dir.join(format!("screen-{session_id}.txt")), text).is_ok()
        {
            stats.screen_snapshots += 1;
        }
    }

    let manifest = serde_json::json!({
        "app": "blazar",
        "version": env!("CARGO_PKG_VERSION"),
        "generated_at": Local::now().to_rfc3339(),
        "copied_recordings": stats.copied_recordings,
        "screen_snapshots": stats.screen_snapshots,
        "sessions": entries,
    });
    config::write_private_atomic(
        &dir.join("manifest.json"),
        &serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    )
    .map_err(|err| format!("Не удалось записать manifest.json: {err}"))?;

    let mut events_text = String::new();
    for event in events {
        events_text.push_str(&format!(
            "{} [{}] {}: {}\n",
            event.time,
            event.level.label(),
            event.session,
            event.text
        ));
    }
    config::write_private_atomic(&dir.join("events.log"), &events_text)
        .map_err(|err| format!("Не удалось записать events.log: {err}"))?;

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Level;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_dir(tag: &str) -> PathBuf {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp");
        let _ = std::fs::create_dir_all(&base);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn exports_recordings_manifest_events_and_screen() {
        let dir = unique_dir("evidence");
        let recording = dir.join("session-1.log");
        std::fs::write(&recording, "raw output\n").unwrap();

        let entry = EvidenceEntry {
            session_id: 1,
            title: "prod".into(),
            profile: "prod".into(),
            kind: "ssh".into(),
            host: "root@prod:22".into(),
            started: "start".into(),
            ended: None,
            exit_code: None,
            signal: None,
            recording: Some(recording.display().to_string()),
            screen: None,
            trigger_hits: 2,
        };
        let events = vec![EventEntry {
            date: "2026-12-15".into(),
            time: "12:00:00".into(),
            session: "prod#1".into(),
            session_id: Some(1),
            level: Level::Trigger,
            text: "matched".into(),
            command: None,
        }];
        let screens = vec![(1u64, "screen contents".to_owned())];
        let target = dir.join("export");

        let stats = export_evidence(&target, &[entry], &screens, &events).unwrap();
        assert_eq!(stats.copied_recordings, 1);
        assert_eq!(stats.screen_snapshots, 1);
        assert_eq!(
            std::fs::read_to_string(target.join("session-1.log")).unwrap(),
            "raw output\n"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("screen-1.txt")).unwrap(),
            "screen contents"
        );
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(target.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["copied_recordings"], 1);
        assert_eq!(manifest["sessions"][0]["title"], "prod");
        let event_log = std::fs::read_to_string(target.join("events.log")).unwrap();
        assert!(event_log.contains("[триггер] prod#1: matched"));
    }
}
