//! Regex triggers over session output.

use crate::config::TriggerConfig;
use crate::events::{Level, Runtime};
use crate::script::run_script;
use crate::session::HookEnv;
use regex::Regex;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct CompiledTrigger {
    pub name: String,
    pub regex: Regex,
    pub notify: bool,
    pub script: Option<String>,
}

pub fn compile_triggers(configs: &[TriggerConfig], rt: &Runtime) -> Arc<Vec<CompiledTrigger>> {
    let mut compiled = Vec::new();
    for cfg in configs {
        if cfg.pattern.trim().is_empty() {
            continue;
        }
        match Regex::new(&cfg.pattern) {
            Ok(regex) => compiled.push(CompiledTrigger {
                name: if cfg.name.trim().is_empty() {
                    cfg.pattern.clone()
                } else {
                    cfg.name.clone()
                },
                regex,
                notify: cfg.notify,
                script: cfg
                    .script
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            }),
            Err(err) => rt.events.push(
                "конфиг",
                Level::Error,
                format!(
                    "триггер «{}»: некорректное регулярное выражение: {err}",
                    cfg.name
                ),
            ),
        }
    }
    Arc::new(compiled)
}

/// Remove CSI/OSC escape sequences so triggers match visible text.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\x07' {
                        break;
                    }
                    if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some('(') | Some(')') => {
                chars.next();
                chars.next();
            }
            _ => {
                chars.next();
            }
        }
    }
    out
}

/// Scan one complete output line. Long lines are clipped for the event log
/// and for BLAZAR_LINE so a runaway binary cannot flood the UI.
pub fn scan_line(
    triggers: &[CompiledTrigger],
    line: &str,
    env: &HookEnv,
    label: &str,
    rt: &Runtime,
    hits: &Arc<AtomicUsize>,
) {
    if triggers.is_empty() || line.trim().is_empty() {
        return;
    }
    let visible = strip_ansi(line);
    let clipped: String = if visible.chars().count() > 1000 {
        visible.chars().take(1000).collect::<String>() + "…"
    } else {
        visible
    };
    for trigger in triggers {
        if trigger.regex.is_match(&clipped) {
            hits.fetch_add(1, Ordering::Relaxed);
            rt.events.push(
                label,
                Level::Trigger,
                format!("[{}] {}", trigger.name, clipped),
            );
            if trigger.notify {
                let _ = std::process::Command::new("notify-send")
                    .arg("Blazar")
                    .arg(format!("Триггер: {}", trigger.name))
                    .arg(clipped.chars().take(240).collect::<String>())
                    .spawn();
            }
            if let Some(script) = trigger.script.clone() {
                let envs = env.vars(
                    "trigger",
                    None,
                    None,
                    &[
                        ("BLAZAR_MATCH", clipped.clone()),
                        ("BLAZAR_LINE", clipped.clone()),
                    ],
                );
                let rt = rt.clone();
                let label = label.to_owned();
                let name = trigger.name.clone();
                std::thread::spawn(move || {
                    let result = run_script(&script, &envs);
                    if !result.output.is_empty() {
                        for line in result.output.lines().take(50) {
                            rt.events
                                .push(&label, Level::Trigger, format!("[{name}] {line}"));
                        }
                    }
                    if !result.success {
                        rt.events.push(
                            &label,
                            Level::Error,
                            format!("[{name}] скрипт триггера завершился с ошибкой"),
                        );
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TriggerConfig;
    use crate::events::EventLog;
    use crate::session::HookEnv;
    use egui::Context;

    #[test]
    fn strips_csi_and_osc_sequences() {
        assert_eq!(strip_ansi("\x1b[31merror\x1b[0m: boom"), "error: boom");
        assert_eq!(strip_ansi("\x1b]0;title\x07error"), "error");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn scan_line_matches_and_counts() {
        let ctx = Context::default();
        let rt = Runtime {
            ctx,
            events: EventLog::new(Context::default()),
        };
        let triggers = compile_triggers(
            &[TriggerConfig {
                name: "Errors".into(),
                pattern: "(?i)error".into(),
                notify: false,
                script: None,
            }],
            &rt,
        );
        let env = HookEnv {
            session_id: 1,
            profile: "test".into(),
            kind: "local".into(),
            host: String::new(),
            user: String::new(),
            port: String::new(),
            recording: None,
        };
        let hits = Arc::new(AtomicUsize::new(0));
        scan_line(
            &triggers,
            "\x1b[31mERROR something\x1b[0m",
            &env,
            "test#1",
            &rt,
            &hits,
        );
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        let events = rt.events.snapshot();
        assert!(
            events
                .iter()
                .any(|event| event.text.contains("ERROR something"))
        );
    }

    #[test]
    fn invalid_regex_is_reported() {
        let rt = Runtime {
            ctx: Context::default(),
            events: EventLog::new(Context::default()),
        };
        let triggers = compile_triggers(
            &[TriggerConfig {
                name: "Bad".into(),
                pattern: "((".into(),
                ..Default::default()
            }],
            &rt,
        );
        assert!(triggers.is_empty());
        assert!(
            rt.events
                .snapshot()
                .iter()
                .any(|e| e.text.contains("некорректное"))
        );
    }
}
