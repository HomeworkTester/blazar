//! Evidence export: recordings, screen snapshots, manifest and event log.

use crate::config;
use crate::events::EventEntry;
use crate::session::EvidenceEntry;
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvidenceMark {
    pub at: String,
    pub comment: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ExportStats {
    pub copied_recordings: usize,
    pub screen_snapshots: usize,
}

/// Copy recordings referenced by `entries`, write live screen snapshots, a JSON
/// manifest with per-file SHA-256 checksums and a combined event log into
/// `dir`. Only a newly created directory is made private; an existing directory
/// chosen by the user keeps its permissions.
/// Same as `export_evidence`, additionally writing manual "mark moment"
/// annotations into the manifest.
pub fn export_evidence_with_marks(
    dir: &Path,
    entries: &[EvidenceEntry],
    screens: &[(u64, String)],
    events: &[EventEntry],
    marks: &[EvidenceMark],
) -> Result<ExportStats, String> {
    config::ensure_private_dir(dir)
        .map_err(|err| format!("Не удалось создать {}: {err}", dir.display()))?;

    let mut stats = ExportStats::default();
    let mut files: Vec<serde_json::Value> = Vec::new();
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
            if let Some((sha256, size)) = file_digest(&target) {
                files.push(serde_json::json!({
                    "name": file_name.to_string_lossy(),
                    "role": "recording",
                    "size": size,
                    "sha256": sha256,
                }));
            }
        }
    }

    for (session_id, text) in screens {
        let name = format!("screen-{session_id}.txt");
        if config::write_private_atomic(&dir.join(&name), text).is_ok() {
            stats.screen_snapshots += 1;
            if let Some((sha256, size)) = file_digest(&dir.join(&name)) {
                files.push(serde_json::json!({
                    "name": name,
                    "role": "screen",
                    "size": size,
                    "sha256": sha256,
                }));
            }
        }
    }

    let mut events_text = String::new();
    for event in events {
        events_text.push_str(&format!(
            "{} {} [{}] {}: {}\n",
            event.date,
            event.time,
            event.level.label(),
            event.session,
            event.text
        ));
    }
    config::write_private_atomic(&dir.join("events.log"), &events_text)
        .map_err(|err| format!("Не удалось записать events.log: {err}"))?;
    if let Some((sha256, size)) = file_digest(&dir.join("events.log")) {
        files.push(serde_json::json!({
            "name": "events.log",
            "role": "events",
            "size": size,
            "sha256": sha256,
        }));
    }

    let context = export_context();
    let mut manifest = serde_json::json!({
        "app": "blazar",
        "version": env!("CARGO_PKG_VERSION"),
        "generated_at": Local::now().to_rfc3339(),
        "copied_recordings": stats.copied_recordings,
        "screen_snapshots": stats.screen_snapshots,
        "scope": {
            "events": "all events-*.log files in the data directory plus the current window buffer",
            "sessions": "session history of this Blazar profile",
            "recordings": "recordings referenced by the exported sessions",
        },
        "context": context,
        "files": files,
        "marks": marks,
        "sessions": entries,
        "secrets_warning": "Записи терминала и events.log могут содержать введённые секреты.",
    });
    let manifest_body = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    let manifest_sha256 = hex_sha256(manifest_body.as_bytes());
    if let Some(object) = manifest.as_object_mut() {
        object.insert(
            "manifest_sha256".into(),
            serde_json::Value::String(manifest_sha256.clone()),
        );
    }
    config::write_private_atomic(
        &dir.join("manifest.json"),
        &serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    )
    .map_err(|err| format!("Не удалось записать manifest.json: {err}"))?;
    config::write_private_atomic(&dir.join("manifest.sha256"), &manifest_sha256)
        .map_err(|err| format!("Не удалось записать manifest.sha256: {err}"))?;

    Ok(stats)
}

fn export_context() -> serde_json::Value {
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|text| text.trim().to_owned());
    let timezone = std::env::var("TZ").ok().or_else(|| {
        std::fs::read_to_string("/etc/timezone")
            .ok()
            .map(|text| text.trim().to_owned())
    });
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|text| text.trim().to_owned());
    serde_json::json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "kernel": kernel,
        "hostname": hostname,
        "timezone": timezone,
        "window_pid": std::process::id(),
    })
}

fn file_digest(path: &Path) -> Option<(String, u64)> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).ok()?;
    let size = bytes.len() as u64;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Some((hex_sha256_from(&hasher.finalize()), size))
}

fn hex_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_sha256_from(&hasher.finalize())
}

fn hex_sha256_from(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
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
            status: Some("завершена".into()),
            profile_id: None,
            host_key_fingerprint: None,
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

        let marks = vec![EvidenceMark {
            at: "2026-12-15T12:01:00+07:00".into(),
            comment: "воспроизведён дефект".into(),
        }];
        let stats =
            export_evidence_with_marks(&target, &[entry], &screens, &events, &marks).unwrap();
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
        assert!(manifest["manifest_sha256"].as_str().is_some());
        assert!(manifest["scope"]["events"].as_str().is_some());
        let files = manifest["files"].as_array().unwrap();
        assert!(files.iter().any(|file| file["role"] == "recording"));
        assert!(files.iter().any(|file| file["role"] == "events"));
        assert!(target.join("manifest.sha256").exists());
        assert_eq!(manifest["marks"][0]["comment"], "воспроизведён дефект");
        let event_log = std::fs::read_to_string(target.join("events.log")).unwrap();
        assert!(event_log.contains("[триггер] prod#1: matched"));
    }
}
