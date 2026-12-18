//! PTY-backed terminal session with hooks, triggers and recording.

use crate::config::{AppConfig, AuthMode, Hooks, Profile, ProfileKind};
use crate::events::{Level, Runtime};
use crate::log::LogRecorder;
use crate::script::run_hook;
use crate::trigger::{CompiledTrigger, scan_line};
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::{Config as TermConfig, Term};
use alacritty_terminal::vte::ansi::Processor;
use chrono::{DateTime, Local};
use portable_pty::{Child, ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
struct TermDims {
    columns: usize,
    screen_lines: usize,
}

impl Dimensions for TermDims {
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

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum SessionStatus {
    Running,
    Exited { code: u32, signal: Option<String> },
}

impl SessionStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, SessionStatus::Running)
    }
}

/// Environment handed to hooks and trigger scripts.
#[derive(Clone, Debug)]
pub struct HookEnv {
    pub session_id: u64,
    pub profile: String,
    pub kind: String,
    pub host: String,
    pub user: String,
    pub port: String,
    pub recording: Option<PathBuf>,
}

impl HookEnv {
    fn from_profile(id: u64, profile: &Profile, recording: Option<PathBuf>) -> Self {
        Self {
            session_id: id,
            profile: profile.name.clone(),
            kind: profile.kind.as_str().to_owned(),
            host: profile.host.clone(),
            user: profile.user.clone().unwrap_or_default(),
            port: profile.port.map(|p| p.to_string()).unwrap_or_default(),
            recording,
        }
    }

    pub fn vars(
        &self,
        event: &str,
        exit_code: Option<u32>,
        duration_ms: Option<u64>,
        extra: &[(&str, String)],
    ) -> Vec<(String, String)> {
        let mut vars = vec![
            ("BLAZAR_EVENT".to_owned(), event.to_owned()),
            ("BLAZAR_SESSION_ID".to_owned(), self.session_id.to_string()),
            ("BLAZAR_PROFILE".to_owned(), self.profile.clone()),
            ("BLAZAR_KIND".to_owned(), self.kind.clone()),
            ("BLAZAR_HOST".to_owned(), self.host.clone()),
            ("BLAZAR_USER".to_owned(), self.user.clone()),
            ("BLAZAR_PORT".to_owned(), self.port.clone()),
            (
                "BLAZAR_RECORDING".to_owned(),
                self.recording
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            ),
        ];
        if let Some(code) = exit_code {
            vars.push(("BLAZAR_EXIT_CODE".to_owned(), code.to_string()));
        }
        if let Some(ms) = duration_ms {
            vars.push(("BLAZAR_DURATION_MS".to_owned(), ms.to_string()));
        }
        for (key, value) in extra {
            vars.push(((*key).to_owned(), value.clone()));
        }
        vars
    }
}

/// Bridges terminal-generated events (OSC title, DA replies) back to the PTY.
pub struct SessionListener {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    ctx: egui::Context,
    title: Arc<Mutex<Option<String>>>,
}

impl EventListener for SessionListener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => {
                if let Ok(mut writer) = self.writer.lock() {
                    let _ = writer.write_all(text.as_bytes());
                    let _ = writer.flush();
                }
                self.ctx.request_repaint();
            }
            Event::Title(title) => {
                if let Ok(mut slot) = self.title.lock() {
                    *slot = Some(title);
                }
                self.ctx.request_repaint();
            }
            Event::ResetTitle => {
                if let Ok(mut slot) = self.title.lock() {
                    *slot = None;
                }
                self.ctx.request_repaint();
            }
            Event::Bell => self.ctx.request_repaint(),
            _ => {}
        }
    }
}

#[derive(Default)]
struct CommandCapture {
    active: bool,
    buffer: String,
    esc: EscapeState,
}

#[derive(Default)]
enum EscapeState {
    #[default]
    Normal,
    Esc,
    Csi,
    Ss3,
}

impl CommandCapture {
    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut completed = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            match std::mem::replace(&mut self.esc, EscapeState::Normal) {
                EscapeState::Esc => {
                    self.esc = match byte {
                        b'[' => EscapeState::Csi,
                        b'O' => EscapeState::Ss3,
                        _ => EscapeState::Normal,
                    };
                    index += 1;
                }
                EscapeState::Csi => {
                    if (0x40..=0x7e).contains(&byte) {
                        self.esc = EscapeState::Normal;
                    } else {
                        self.esc = EscapeState::Csi;
                    }
                    index += 1;
                }
                EscapeState::Ss3 => {
                    index += 1;
                }
                EscapeState::Normal => match byte {
                    0x1b => {
                        self.esc = EscapeState::Esc;
                        index += 1;
                    }
                    b'\r' | b'\n' => {
                        if !self.buffer.trim().is_empty() {
                            completed.push(self.buffer.trim().to_owned());
                        }
                        self.buffer.clear();
                        index += 1;
                    }
                    0x03 | 0x15 => {
                        self.buffer.clear();
                        self.active = false;
                        index += 1;
                    }
                    0x7f | 0x08 => {
                        self.buffer.pop();
                        index += 1;
                    }
                    0x17 => {
                        let trimmed = self.buffer.trim_end();
                        let new_len = trimmed
                            .rfind(char::is_whitespace)
                            .map(|pos| pos + 1)
                            .unwrap_or(0);
                        self.buffer.truncate(new_len);
                        index += 1;
                    }
                    b if b >= 0x20 && b != 0x7f => {
                        let start = index;
                        while index < bytes.len() && bytes[index] >= 0x20 && bytes[index] != 0x7f {
                            index += 1;
                        }
                        self.buffer
                            .push_str(&String::from_utf8_lossy(&bytes[start..index]));
                    }
                    _ => {
                        index += 1;
                    }
                },
            }
        }
        if !completed.is_empty() {
            self.active = false;
        }
        completed
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvidenceEntry {
    pub session_id: u64,
    /// Human-readable state, especially for entries left without `ended`
    /// after a crash or a detached screen session.
    #[serde(default)]
    pub status: Option<String>,
    /// Stable profile id (0.3.0+); older entries only have the profile name.
    #[serde(default)]
    pub profile_id: Option<String>,
    /// Fingerprint from the user's known_hosts for this session host.
    #[serde(default)]
    pub host_key_fingerprint: Option<String>,
    pub title: String,
    pub profile: String,
    pub kind: String,
    pub host: String,
    pub started: String,
    pub ended: Option<String>,
    pub exit_code: Option<u32>,
    pub signal: Option<String>,
    pub recording: Option<String>,
    pub screen: Option<String>,
    pub trigger_hits: usize,
}

pub struct Session {
    pub id: u64,
    pub base_title: String,
    pub profile_name: String,
    pub label: String,
    pub profile: Profile,
    pub env: HookEnv,
    pub term: Arc<Mutex<Term<SessionListener>>>,
    pub writer: Arc<Mutex<Box<dyn Write + Send>>>,
    pub master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    pub killer: Arc<Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>>,
    pub status: Arc<Mutex<SessionStatus>>,
    pub started_at: DateTime<Local>,
    pub ended_at: Arc<Mutex<Option<DateTime<Local>>>>,
    pub alive: Arc<AtomicBool>,
    pub recording_path: Option<PathBuf>,
    pub screen_name: Option<String>,
    pub screen_dir: Option<PathBuf>,
    pub detached: Arc<AtomicBool>,
    pub trigger_hits: Arc<AtomicUsize>,
    pub hooks: Hooks,
    pub host_key_fingerprint: Option<String>,
    /// True while this pane is the focused/active pane in its window.
    pub active: Arc<AtomicBool>,
    pub rt: Runtime,
    title_slot: Arc<Mutex<Option<String>>>,
    command_capture: Mutex<CommandCapture>,
    close_requested: AtomicBool,
    done: Arc<AtomicBool>,
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn shell_program(profile: &Profile, cfg: &AppConfig) -> String {
    if let Some(shell) = profile.shell.as_deref().filter(|s| !s.trim().is_empty()) {
        return shell.to_owned();
    }
    let configured = cfg.general.shell.trim();
    if !configured.is_empty() {
        return configured.to_owned();
    }
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/bin/bash".to_owned())
}

pub(crate) fn command_spec(
    profile: &Profile,
    cfg: &AppConfig,
) -> Result<(String, Vec<String>), String> {
    match profile.kind {
        ProfileKind::Local => Ok((shell_program(profile, cfg), Vec::new())),
        ProfileKind::Ssh => {
            if profile.host.trim().is_empty() {
                return Err("У SSH-профиля не указан хост.".into());
            }
            let mut args = Vec::new();
            if let Some(user) = profile.user.as_deref().filter(|s| !s.is_empty()) {
                args.push("-l".to_owned());
                args.push(user.to_owned());
            }
            if let Some(port) = profile.port {
                args.push("-p".to_owned());
                args.push(port.to_string());
            }
            if profile.auth == AuthMode::Password {
                // Use only password / keyboard-interactive auth, never a key.
                args.extend([
                    "-o".to_owned(),
                    "PubkeyAuthentication=no".to_owned(),
                    "-o".to_owned(),
                    "PreferredAuthentications=keyboard-interactive,password".to_owned(),
                    "-o".to_owned(),
                    "NumberOfPasswordPrompts=1".to_owned(),
                ]);
            } else if let Some(identity) = profile.identity.as_deref().filter(|s| !s.is_empty()) {
                args.extend([
                    "-i".to_owned(),
                    crate::config::expand_tilde(identity).display().to_string(),
                ]);
            }
            args.extend(profile.extra_args.iter().cloned());
            args.push(profile.host.clone());
            Ok(("ssh".to_owned(), args))
        }
    }
}

/// TERM name for the GNU screen client. Its terminfo entry is based on
/// xterm-256color but has smcup/rmcup removed, so screen does not switch the
/// outer terminal to the alternate screen. That keeps screen's output in
/// Blazar's normal scrollback, and the mouse wheel can scroll it.
const SCREEN_TERM: &str = "xterm-256color-blazar";

fn screen_terminfo_dir(data_dir: &Path) -> Option<PathBuf> {
    let dir = data_dir.join("terminfo");
    let entry = dir.join("x").join(SCREEN_TERM);
    if entry.is_file() {
        return Some(dir);
    }
    std::fs::create_dir_all(&dir).ok()?;
    let source = data_dir.join(format!("{SCREEN_TERM}.ti"));
    if let Err(err) = std::fs::write(&source, include_str!("../assets/xterm-256color-blazar.ti")) {
        log::warn!(
            "cannot write screen terminfo source {}: {err}",
            source.display()
        );
        return None;
    }
    match std::process::Command::new("tic")
        .args(["-x", "-o"])
        .arg(&dir)
        .arg(&source)
        .output()
    {
        Ok(output) if output.status.success() && entry.is_file() => Some(dir),
        Ok(output) => {
            log::warn!(
                "cannot compile screen terminfo with tic: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            None
        }
        Err(err) => {
            log::warn!("cannot run tic for screen terminfo: {err}");
            None
        }
    }
}

fn screen_terminfo_dirs(terminfo_dir: &Path) -> Option<std::ffi::OsString> {
    let mut dirs = vec![terminfo_dir.to_path_buf()];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".terminfo"));
    }
    for dir in [
        "/etc/terminfo",
        "/lib/terminfo",
        "/usr/share/terminfo",
        "/usr/lib/terminfo",
    ] {
        dirs.push(PathBuf::from(dir));
    }
    std::env::join_paths(dirs).ok()
}

fn build_command(
    profile: &Profile,
    cfg: &AppConfig,
    screen_name: Option<&str>,
    start_new_screen: bool,
) -> Result<CommandBuilder, String> {
    let (program, args) = command_spec(profile, cfg)?;
    if let Some(screen_name) = screen_name {
        // Start a detached screen server (if it does not exist yet) and attach
        // a client. The server does not depend on Blazar's PTY, so it survives
        // a Blazar crash/exit and can be reattached later. The command
        // character is moved from Ctrl-A to Ctrl-] so readline shortcuts
        // (Ctrl-A, Ctrl-E, ...) pass through to the shell unchanged.
        let quoted = |value: &str| crate::keys::shell_quote(value);
        let mut start = vec![
            "screen".to_owned(),
            "-dmS".to_owned(),
            screen_name.to_owned(),
            quoted(&program),
        ];
        start.extend(args.iter().map(|arg| quoted(arg)));
        let attach = format!("screen -A -D -RR -e^]^] -S {}", quoted(screen_name));
        let script = if start_new_screen {
            format!(
                "{} >/dev/null 2>&1 || true\nexec {}\n",
                start.join(" "),
                attach
            )
        } else {
            format!("exec {attach}\n")
        };
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", &script]);
        if let Some(cwd) = profile.cwd.as_deref().filter(|s| !s.is_empty()) {
            cmd.cwd(cwd);
        }
        return Ok(cmd);
    }
    let mut cmd = CommandBuilder::new(program);
    cmd.args(args);
    if let Some(cwd) = profile.cwd.as_deref().filter(|s| !s.is_empty()) {
        cmd.cwd(cwd);
    }
    Ok(cmd)
}

fn screen_dir() -> PathBuf {
    let fallback = std::env::temp_dir().join(format!(
        "blazar-screen-{}",
        std::env::var("USER").unwrap_or_else(|_| "user".to_owned())
    ));
    let mut dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join("blazar-screen"))
        .unwrap_or_else(|| fallback.clone());
    if std::fs::create_dir_all(&dir).is_err() {
        dir = fallback;
        let _ = std::fs::create_dir_all(&dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

/// Check whether a named GNU screen server is alive. Used before "Продолжить"
/// so a missing session is reported instead of silently creating a new shell.
pub fn screen_session_exists_named(screen_name: &str) -> bool {
    screen_session_exists(&screen_dir(), screen_name)
}

/// Whether screen-scroll is fully available: GNU screen plus a compiled
/// terminfo entry without the alternate screen.
pub fn screen_scroll_ready(data_dir: &Path) -> bool {
    screen_available() && screen_terminfo_dir(data_dir).is_some()
}

fn screen_session_exists(screen_dir: &Path, screen_name: &str) -> bool {
    let suffix = format!(".{screen_name}");
    let Ok(entries) = std::fs::read_dir(screen_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        let Some(pid) = file_name.strip_suffix(&suffix) else {
            continue;
        };
        if !pid.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        // Ignore stale sockets whose screen server is gone.
        if Path::new("/proc").join(pid).exists() {
            return true;
        }
    }
    false
}

pub fn screen_available_pub() -> bool {
    screen_available()
}

fn screen_available() -> bool {
    static CHECK: OnceLock<bool> = OnceLock::new();
    *CHECK.get_or_init(|| {
        std::process::Command::new("screen")
            .arg("-v")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    term: Arc<Mutex<Term<SessionListener>>>,
    recorder: Option<Arc<Mutex<LogRecorder>>>,
    triggers: Arc<Vec<CompiledTrigger>>,
    env: HookEnv,
    label: String,
    rt: Runtime,
    trigger_hits: Arc<AtomicUsize>,
) {
    thread::spawn(move || {
        let mut parser: Processor = Processor::new();
        let mut buf = [0u8; 16 * 1024];
        let mut line_buf: Vec<u8> = Vec::new();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            let chunk = &buf[..n];

            {
                let mut term_guard = lock_or_recover(&term);
                parser.advance(&mut *term_guard, chunk);
            }

            if let Some(recorder) = &recorder
                && let Ok(mut file) = recorder.lock()
            {
                let _ = file.write_raw(chunk);
            }

            line_buf.extend_from_slice(chunk);
            while let Some(idx) = line_buf.iter().position(|byte| *byte == b'\n') {
                let line_bytes: Vec<u8> = line_buf.drain(..=idx).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                let line = line.trim_end_matches(['\r', '\n']);
                scan_line(&triggers, line, &env, &label, &rt, &trigger_hits);
            }
            if line_buf.len() > 64 * 1024 {
                let cut = line_buf.len() - 8 * 1024;
                line_buf.drain(..cut);
            }

            rt.ctx.request_repaint();
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_waiter(
    mut child: Box<dyn Child + Send + Sync>,
    status: Arc<Mutex<SessionStatus>>,
    ended_at: Arc<Mutex<Option<DateTime<Local>>>>,
    alive: Arc<AtomicBool>,
    env: HookEnv,
    hooks: Hooks,
    label: String,
    rt: Runtime,
    started_at: DateTime<Local>,
    meta_path: Option<PathBuf>,
    recording_path: Option<PathBuf>,
    trigger_hits: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
    detached: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    notify_on_finish: bool,
    notify_after_secs: u64,
) {
    thread::spawn(move || {
        let result = child.wait();
        let (code, signal) = match result {
            Ok(exit) => (exit.exit_code(), exit.signal().map(str::to_owned)),
            Err(err) => {
                let _ = rt.events;
                eprintln!("blazar: ошибка ожидания процесса: {err}");
                (1, Some(format!("ошибка ожидания процесса: {err}")))
            }
        };
        *lock_or_recover(&status) = SessionStatus::Exited {
            code,
            signal: signal.clone(),
        };
        *lock_or_recover(&ended_at) = Some(Local::now());
        alive.store(false, Ordering::SeqCst);

        let duration_ms = Local::now()
            .signed_duration_since(started_at)
            .num_milliseconds()
            .max(0) as u64;

        let was_detached = detached.load(Ordering::SeqCst);
        if !was_detached {
            if let Some(cmd) = hooks.get("post_disconnect") {
                run_hook(
                    "post_disconnect",
                    cmd,
                    &env.vars("post_disconnect", Some(code), Some(duration_ms), &[]),
                    &rt,
                    &label,
                );
            }

            rt.events.push(
                &label,
                Level::Info,
                format!(
                    "сессия завершена с кодом {}{} за {} мс",
                    code,
                    signal
                        .as_deref()
                        .map(|s| format!(" (сигнал {s})"))
                        .unwrap_or_default(),
                    duration_ms
                ),
            );
        } else {
            rt.events.push(
                &label,
                Level::Info,
                format!(
                    "сессия screen отсоединена за {} мс (процесс продолжает работу)",
                    duration_ms
                ),
            );
        }

        if !was_detached
            && notify_on_finish
            && duration_ms >= notify_after_secs.saturating_mul(1000)
            && !active.load(Ordering::SeqCst)
        {
            let minutes = duration_ms / 60_000;
            let message = format!("{} завершена за {} мин", env.profile, minutes.max(1));
            let _ = std::process::Command::new("notify-send")
                .args(["Blazar", &message])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            rt.events.push(&label, Level::Info, message);
        }

        if !was_detached && let Some(path) = meta_path {
            let meta = serde_json::json!({
                "session_id": env.session_id,
                "title": env.profile,
                "profile": env.profile,
                "kind": env.kind,
                "host": env.host,
                "started": started_at.to_rfc3339(),
                "ended": Local::now().to_rfc3339(),
                "exit_code": code,
                "signal": signal,
                "duration_ms": duration_ms,
                "recording": recording_path.as_ref().map(|p| p.display().to_string()),
                "trigger_hits": trigger_hits.load(Ordering::Relaxed),
            });
            if let Err(err) = crate::config::write_private_atomic(
                &path,
                &serde_json::to_string_pretty(&meta).unwrap_or_default(),
            ) {
                rt.events.push(
                    &label,
                    Level::Warn,
                    format!("cannot write metadata {}: {err}", path.display()),
                );
            }
        }
        done.store(true, Ordering::SeqCst);
        rt.ctx.request_repaint();
    });
}

/// Hide arguments that likely contain credentials. Raw terminal recordings
/// still contain everything typed; this only protects the event journal/export.
fn redact_command(command: &str) -> String {
    let lower = command.to_lowercase();
    let sensitive = [
        "password",
        "passwd",
        "token",
        "secret",
        "api_key",
        "apikey",
        "authorization",
        "bearer",
        "sshpass",
        "private_key",
    ];
    let pword =
        (lower.starts_with("mysql") || lower.starts_with("mysqldump")) && lower.contains(" -p");
    if sensitive.iter().any(|word| lower.contains(word)) || pword {
        let program = command.split_whitespace().next().unwrap_or("команда");
        return format!("{program} … [аргументы скрыты: возможен секрет]");
    }
    command.to_owned()
}

fn visible_cursor_line_from_term(term: &Arc<Mutex<Term<SessionListener>>>) -> Option<String> {
    let term = lock_or_recover(term);
    let content = term.renderable_content();
    let cursor_line = content.cursor.point.line;
    let columns = term.columns();
    let mut row = vec![' '; columns];
    let mut has_text = false;
    for indexed in content.display_iter {
        if indexed.point.line != cursor_line {
            continue;
        }
        let column = indexed.point.column.0;
        if column < row.len() {
            let ch = indexed.cell.c;
            if !ch.is_control() {
                row[column] = ch;
                has_text = true;
            }
        }
    }
    if !has_text {
        return None;
    }
    Some(
        row.into_iter()
            .collect::<String>()
            .trim_end()
            .trim()
            .to_owned(),
    )
}

fn is_shell_prompt(line: &str) -> bool {
    let trimmed = line.trim_end();
    let Some(last) = trimmed.chars().last() else {
        return false;
    };
    let lower = trimmed.to_lowercase();
    if lower.contains("password:")
        || lower.contains("passphrase")
        || lower.contains("пароль:")
        || lower.contains("continue connecting")
    {
        return false;
    }
    matches!(last, '$' | '#' | '%' | '❯' | '➜' | '>' | 'λ' | '»')
}

/// Extract the command from a visible prompt line, refusing password prompts.
fn visible_command(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if lower.contains("password:")
        || lower.contains("passphrase")
        || lower.contains("пароль:")
        || lower.contains("введите пароль")
        || lower.ends_with("токен:")
        || lower.ends_with("secret:")
    {
        return None;
    }
    // Only recognize the line as a shell command when a typical prompt
    // marker is visible. This avoids logging editor content or arbitrary
    // yes/no dialogs as commands. The `>` marker is only accepted at the
    // start of a line, otherwise a shell redirection would look like a prompt.
    let markers = ["$ ", "# ", "% ", "❯ ", "➜ "];
    let mut command = trimmed;
    let mut stripped = false;
    let mut earliest: Option<usize> = None;
    for marker in markers {
        if let Some(position) = trimmed.find(marker)
            && earliest.is_none_or(|current| position < current)
        {
            earliest = Some(position);
        }
    }
    if let Some(position) = earliest {
        command = trimmed[position + 2..].trim();
        stripped = true;
    } else if let Some(rest) = trimmed
        .strip_prefix('$')
        .or_else(|| trimmed.strip_prefix('#'))
        .or_else(|| trimmed.strip_prefix('%'))
        .or_else(|| trimmed.strip_prefix('❯'))
        .or_else(|| trimmed.strip_prefix('>'))
        .or_else(|| trimmed.strip_prefix('➜'))
    {
        command = rest.trim();
        stripped = true;
    }
    if !stripped || command.is_empty() {
        return None;
    }
    Some(command.to_owned())
}

/// Resolve hostname/port from ssh_config once per host. `ssh -G` is expensive
/// at 100+ hosts every refresh cycle, so cache the result for the process.
pub(crate) fn ssh_config_host_port(host: &str) -> (String, u16) {
    type Cache = Mutex<HashMap<String, (String, u16)>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = host.trim().to_owned();
    if let Ok(guard) = cache.lock()
        && let Some(found) = guard.get(&key)
    {
        return found.clone();
    }
    let mut hostname = key.clone();
    let mut port = 22u16;
    if let Ok(output) = std::process::Command::new("ssh")
        .args(["-G", host.trim()])
        .output()
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("hostname ") {
                let value = value.trim();
                if !value.is_empty() {
                    hostname = value.to_owned();
                }
            }
            if let Some(value) = line.strip_prefix("port ")
                && let Ok(parsed) = value.trim().parse::<u16>()
            {
                port = parsed;
            }
        }
    }
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, (hostname.clone(), port));
    }
    (hostname, port)
}

fn host_key_fingerprint(profile: &Profile) -> Option<String> {
    if profile.kind != ProfileKind::Ssh || profile.host.trim().is_empty() {
        return None;
    }
    let (hostname, mut port) = ssh_config_host_port(profile.host.trim());
    if let Some(explicit) = profile.port {
        port = explicit;
    }
    let target = if port == 22 {
        hostname
    } else {
        format!("[{hostname}]:{port}")
    };
    let output = std::process::Command::new("ssh-keygen")
        .args(["-F", &target, "-l"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// True only when the target host already has an entry in known_hosts. The
/// saved password (askpass) is used only for known hosts; first connections
/// are confirmed interactively in the terminal, so a new host key is never
/// trusted silently.
pub(crate) fn host_key_known(profile: &Profile) -> bool {
    if profile.host.trim().is_empty() {
        return false;
    }
    let (hostname, mut port) = ssh_config_host_port(profile.host.trim());
    if let Some(explicit) = profile.port {
        port = explicit;
    }
    let target = if port == 22 {
        hostname
    } else {
        format!("[{hostname}]:{port}")
    };
    std::process::Command::new("ssh-keygen")
        .args(["-F", &target])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Create a tiny askpass helper that asks this binary for the saved password
/// of a profile. The secret stays in secrets.toml and never goes into the
/// environment of the ssh child process.
pub(crate) fn ensure_askpass_helper(
    data_dir: &Path,
    _id: u64,
    profile_name: &str,
) -> Result<PathBuf, String> {
    let dir = data_dir.join("runtime");
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("не удалось создать {}: {err}", dir.display()))?;
    // One helper per profile instead of one per metrics refresh: the old
    // implementation left hundreds of files in runtime/ per hour.
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(profile_name.as_bytes());
    let digest = hasher.finalize();
    let hash: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let path = dir.join(format!("askpass-{hash}.sh"));
    let exe = std::env::current_exe()
        .map_err(|err| format!("не удалось найти исполняемый файл Blazar: {err}"))?;
    let script = format!(
        "#!/bin/sh\nexec {} --askpass {} \"$1\"\n",
        crate::keys::shell_quote(&exe.to_string_lossy()),
        crate::keys::shell_quote(profile_name)
    );
    std::fs::write(&path, script)
        .map_err(|err| format!("не удалось записать {}: {err}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("не удалось изменить права {}: {err}", path.display()))?;
    }
    Ok(path)
}

/// Remove old askpass helpers on startup. They are recreated on demand.
pub fn cleanup_askpass_helpers(data_dir: &Path) {
    let dir = data_dir.join("runtime");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("askpass-") && name.ends_with(".sh") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl Session {
    pub fn spawn(
        id: u64,
        profile: &Profile,
        cfg: &AppConfig,
        rt: &Runtime,
        data_dir: &Path,
        triggers: Arc<Vec<CompiledTrigger>>,
    ) -> Result<Self, String> {
        let started_at = Local::now();
        let label = format!("{}#{}", profile.name, id);

        let record = profile.record.unwrap_or(cfg.general.record_by_default);
        let recording_path = if record {
            let safe: String = profile
                .name
                .chars()
                .map(|ch| {
                    if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                        ch
                    } else {
                        '_'
                    }
                })
                .take(24)
                .collect();
            let safe = if safe.is_empty() {
                "session".to_owned()
            } else {
                safe
            };
            let base = format!("{}-{}", started_at.format("%Y-%m-%d_%H-%M-%S-%3f"), safe);
            let dir = data_dir.join("recordings");
            let mut candidate = dir.join(format!("{base}.log"));
            let mut suffix = 2;
            while candidate.exists() && suffix < 10_000 {
                candidate = dir.join(format!("{base}-{suffix}.log"));
                suffix += 1;
            }
            Some(candidate)
        } else {
            None
        };
        let env = HookEnv::from_profile(id, profile, recording_path.clone());
        let host_key_fingerprint = host_key_fingerprint(profile);

        let screen_name = if cfg.general.persistent_sessions && screen_available() {
            Some(profile.screen_session.clone().unwrap_or_else(|| {
                format!(
                    "blazar-{}-{}-{id}",
                    std::process::id(),
                    Local::now().format("%Y%m%d%H%M%S")
                )
            }))
        } else {
            None
        };
        let screen_dir = if screen_name.is_some() {
            // Unix socket paths are limited to ~108 bytes, so use the short
            // per-user runtime directory rather than the data directory.
            Some(screen_dir())
        } else {
            None
        };
        let screen_terminfo = screen_name
            .as_ref()
            .and_then(|_| screen_terminfo_dir(data_dir));
        let screen_exists = screen_name.as_deref().is_some_and(|name| {
            screen_dir
                .as_ref()
                .is_some_and(|dir| screen_session_exists(dir, name))
        });
        let reattached = screen_exists;
        if reattached {
            rt.events.push(
                &label,
                Level::Info,
                "продолжение существующей screen-сессии: pre_connect/on_connect пропущены",
            );
        } else if let Some(cmd) = profile.hooks.get("pre_connect")
            && !run_hook(
                "pre_connect",
                cmd,
                &env.vars("pre_connect", None, None, &[]),
                rt,
                &label,
            )
        {
            return Err(format!("хук pre_connect завершился с ошибкой: {cmd}"));
        }
        let mut cmd = build_command(profile, cfg, screen_name.as_deref(), !screen_exists)?;
        if let Some(dir) = &screen_dir {
            cmd.env("SCREENDIR", dir);
        }
        if let Some(terminfo) = &screen_terminfo {
            cmd.env("TERM", SCREEN_TERM);
            if let Some(dirs) = screen_terminfo_dirs(terminfo) {
                cmd.env("TERMINFO_DIRS", dirs);
            }
        } else {
            cmd.env("TERM", "xterm-256color");
        }
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "Blazar");
        for (key, value) in &profile.env {
            cmd.env(key, value);
        }
        let mut password_automatic = false;
        let mut skip_connect_commands = false;
        if profile.auth == AuthMode::Password {
            let has_password = profile
                .password
                .as_deref()
                .is_some_and(|value| !value.is_empty());
            if has_password && host_key_known(profile) {
                let askpass = ensure_askpass_helper(data_dir, id, &profile.name)?;
                cmd.env("SSH_ASKPASS", &askpass);
                cmd.env("SSH_ASKPASS_REQUIRE", "force");
                if std::env::var_os("DISPLAY").is_none() {
                    cmd.env("DISPLAY", ":0");
                }
                password_automatic = true;
            } else {
                skip_connect_commands = true;
                let message = if has_password {
                    "новый SSH-хост: сохранённый пароль не используется до подтверждения host key в терминале; on_connect пропущен"
                } else {
                    "пароль не сохранён: ssh спросит его в терминале; on_connect пропущен"
                };
                rt.events.push(&label, Level::Warn, message);
            }
        }

        let pair = native_pty_system()
            .openpty(PtySize {
                // Start with a single row: some shells write the first prompt
                // at the bottom of the initial screen. Resizing from one row
                // to the real pane height then leaves the prompt at the top
                // instead of in the middle of the pane.
                rows: 1,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| format!("не удалось открыть PTY: {err}"))?;
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| format!("не удалось запустить процесс: {err}"))?;
        drop(pair.slave);
        let killer = child.clone_killer();
        let writer_box: Box<dyn Write + Send> = pair
            .master
            .take_writer()
            .map_err(|err| format!("не удалось открыть запись PTY: {err}"))?;
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| format!("не удалось открыть чтение PTY: {err}"))?;
        let master = pair.master;

        let writer = Arc::new(Mutex::new(writer_box));
        let title_slot = Arc::new(Mutex::new(None));
        let listener = SessionListener {
            writer: writer.clone(),
            ctx: rt.ctx.clone(),
            title: title_slot.clone(),
        };
        let term_config = TermConfig {
            scrolling_history: cfg.general.scrollback.max(100),
            ..Default::default()
        };
        let term = Term::new(
            term_config,
            &TermDims {
                columns: 80,
                screen_lines: 1,
            },
            listener,
        );
        let term = Arc::new(Mutex::new(term));

        let mut recorder = None;
        if let Some(path) = &recording_path {
            let parent = path.parent().unwrap_or(Path::new("."));
            match std::fs::create_dir_all(parent) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            parent,
                            std::fs::Permissions::from_mode(0o700),
                        );
                    }
                    match LogRecorder::create(path, cfg.general.log_max_lines) {
                        Ok(file) => recorder = Some(Arc::new(Mutex::new(file))),
                        Err(err) => {
                            rt.events.push(
                                &label,
                                Level::Warn,
                                format!(
                                    "запись отключена: не удалось открыть {}: {err}",
                                    path.display()
                                ),
                            );
                        }
                    }
                }
                Err(err) => {
                    rt.events.push(
                        &label,
                        Level::Warn,
                        format!(
                            "запись отключена: не удалось создать {}: {err}",
                            path.display()
                        ),
                    );
                }
            }
        }
        let recording_path = recorder.as_ref().and(recording_path);

        let trigger_hits = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(Mutex::new(SessionStatus::Running));
        let ended_at = Arc::new(Mutex::new(None));
        let alive = Arc::new(AtomicBool::new(true));
        let done = Arc::new(AtomicBool::new(false));
        let detached = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(true));

        spawn_reader(
            reader,
            term.clone(),
            recorder.clone(),
            triggers,
            env.clone(),
            label.clone(),
            rt.clone(),
            trigger_hits.clone(),
        );

        let meta_path = recording_path
            .as_ref()
            .map(|path| path.with_extension("meta.json"));
        spawn_waiter(
            child,
            status.clone(),
            ended_at.clone(),
            alive.clone(),
            env.clone(),
            profile.hooks.clone(),
            label.clone(),
            rt.clone(),
            started_at,
            meta_path,
            recording_path.clone(),
            trigger_hits.clone(),
            done.clone(),
            detached.clone(),
            active.clone(),
            cfg.general.notify_on_finish,
            cfg.general.notify_on_finish_secs,
        );

        let delay = profile
            .on_connect_delay_ms
            .unwrap_or(cfg.general.post_connect_delay_ms);
        let has_post_hook = profile.hooks.get("post_connect").is_some();
        if !reattached
            && !skip_connect_commands
            && (has_post_hook || !profile.on_connect.is_empty())
        {
            let alive = alive.clone();
            let writer = writer.clone();
            let env = env.clone();
            let hooks = profile.hooks.clone();
            let rt = rt.clone();
            let label = label.clone();
            let commands = profile.on_connect.clone();
            let term_for_commands = term.clone();
            thread::spawn(move || {
                let mut remaining = delay;
                while remaining > 0 && alive.load(Ordering::SeqCst) {
                    let step = remaining.min(100);
                    thread::sleep(Duration::from_millis(step));
                    remaining -= step;
                }
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                if password_automatic {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while alive.load(Ordering::SeqCst) {
                        if visible_cursor_line_from_term(&term_for_commands)
                            .is_some_and(|line| is_shell_prompt(&line))
                        {
                            break;
                        }
                        if Instant::now() >= deadline {
                            rt.events.push(
                                &label,
                                Level::Warn,
                                "on_connect пропущен: не дождались shell prompt после входа",
                            );
                            return;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
                if let Some(cmd) = hooks.get("post_connect")
                    && !run_hook(
                        "post_connect",
                        cmd,
                        &env.vars("post_connect", None, None, &[]),
                        &rt,
                        &label,
                    )
                {
                    return;
                }
                for command in commands {
                    if !alive.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Ok(mut writer) = writer.lock() {
                        let _ = writer.write_all(command.as_bytes());
                        let _ = writer.write_all(b"\r");
                        let _ = writer.flush();
                    }
                    thread::sleep(Duration::from_millis(120));
                }
                rt.ctx.request_repaint();
            });
        }

        Ok(Self {
            id,
            base_title: profile.name.clone(),
            profile_name: profile.name.clone(),
            label,
            profile: profile.clone(),
            env,
            term,
            writer,
            master: Arc::new(Mutex::new(master)),
            killer: Arc::new(Mutex::new(Some(killer))),
            status,
            started_at,
            ended_at,
            alive,
            recording_path,
            screen_name: screen_name.clone(),
            screen_dir: screen_dir.clone(),
            detached,
            trigger_hits,
            hooks: profile.hooks.clone(),
            host_key_fingerprint,
            active,
            rt: rt.clone(),
            title_slot,
            command_capture: Mutex::new(CommandCapture::default()),
            close_requested: AtomicBool::new(false),
            done,
        })
    }

    pub fn write(&self, bytes: &[u8]) {
        let mut completed: Vec<String> = Vec::new();
        let mut fallback = false;
        {
            let mut capture = lock_or_recover(&self.command_capture);
            if !capture.active {
                let prompt = self
                    .visible_cursor_line()
                    .is_some_and(|line| is_shell_prompt(&line));
                if prompt {
                    capture.active = true;
                    capture.buffer.clear();
                    capture.esc = EscapeState::Normal;
                }
            }
            if capture.active {
                completed = capture.feed(bytes);
                if !completed.is_empty() {
                    // The parser stopped after an Enter and reset itself.
                } else if bytes.contains(&b'\r') || bytes.contains(&b'\n') {
                    fallback = true;
                }
            } else if bytes.contains(&b'\r') || bytes.contains(&b'\n') {
                fallback = true;
            }
        }
        if fallback && let Some(command) = self.visible_command_before_enter() {
            completed.push(command);
        }
        for command in completed {
            self.rt.events.push(
                &self.label,
                Level::Info,
                format!("команда: {}", redact_command(&command)),
            );
        }
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(bytes);
            let _ = writer.flush();
        }
    }

    /// Keyboard or paste input returns the view to the live bottom before it
    /// is forwarded, matching the behaviour of a normal terminal.
    pub fn write_user_input(&self, bytes: &[u8]) {
        self.scroll_to_bottom();
        self.write(bytes);
    }

    fn visible_cursor_line(&self) -> Option<String> {
        visible_cursor_line_from_term(&self.term)
    }

    fn visible_command_before_enter(&self) -> Option<String> {
        self.visible_cursor_line()
            .and_then(|line| visible_command(&line))
    }

    pub fn resize(&self, columns: usize, rows: usize) {
        let columns = columns.max(2);
        let rows = rows.max(1);
        let current = {
            let term = lock_or_recover(&self.term);
            (term.columns(), term.screen_lines())
        };
        if current == (columns, rows) {
            return;
        }
        {
            let mut term = lock_or_recover(&self.term);
            term.resize(TermDims {
                columns,
                screen_lines: rows,
            });
        }
        if let Ok(master) = self.master.lock() {
            let _ = master.resize(PtySize {
                rows: rows as u16,
                cols: columns as u16,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        self.rt.ctx.request_repaint();
    }

    pub fn scroll(&self, delta: i32) {
        if delta != 0 {
            let mut term = lock_or_recover(&self.term);
            term.scroll_display(Scroll::Delta(delta));
        }
        self.rt.ctx.request_repaint();
    }

    pub fn scroll_to_bottom(&self) {
        {
            let mut term = lock_or_recover(&self.term);
            term.scroll_display(Scroll::Bottom);
        }
        self.rt.ctx.request_repaint();
    }

    /// Scroll so that the given grid line (history coordinates) is visible.
    pub fn scroll_to_line(&self, line: i32) {
        {
            let mut term = lock_or_recover(&self.term);
            let screen_lines = term.screen_lines() as i32;
            let history = term.grid().history_size() as i32;
            let desired_start = line - screen_lines / 2;
            let target_offset = (-desired_start).clamp(0, history.max(0));
            let current = term.grid().display_offset() as i32;
            term.scroll_display(Scroll::Delta(target_offset - current));
        }
        self.rt.ctx.request_repaint();
    }

    pub fn screen_text(&self) -> String {
        use alacritty_terminal::term::cell::Flags;
        let term = lock_or_recover(&self.term);
        let content = term.renderable_content();
        let columns = term.columns();
        let mut rows = vec![String::new(); term.screen_lines()];
        for indexed in content.display_iter {
            if indexed.cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                || indexed.cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let row = (indexed.point.line.0 + content.display_offset as i32).max(0) as usize;
            if row >= rows.len() {
                continue;
            }
            if indexed.point.column.0 < columns {
                rows[row].push(indexed.cell.c);
            }
        }
        rows.iter()
            .map(|row| row.trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn selection_text(&self) -> Option<String> {
        let term = lock_or_recover(&self.term);
        term.selection_to_string()
            .map(|text| text.trim_end_matches('\n').to_owned())
            .filter(|text| !text.is_empty())
    }

    pub fn title(&self) -> String {
        self.title_slot
            .lock()
            .ok()
            .and_then(|t| t.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| self.base_title.clone())
    }

    pub fn is_running(&self) -> bool {
        lock_or_recover(&self.status).is_running()
    }

    /// Best-effort graceful close: pre_disconnect hook, then kill the PTY child.
    pub fn close(&self) {
        if self.close_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        if !self.alive.load(Ordering::SeqCst) {
            return;
        }
        let hooks = self.hooks.clone();
        let env = self.env.clone();
        let rt = self.rt.clone();
        let label = self.label.clone();
        let killer = self.killer.clone();
        let screen = self.screen_name.clone();
        let screen_dir = self.screen_dir.clone();
        thread::spawn(move || {
            if let Some(cmd) = hooks.get("pre_disconnect") {
                run_hook(
                    "pre_disconnect",
                    cmd,
                    &env.vars("pre_disconnect", None, None, &[]),
                    &rt,
                    &label,
                );
            }
            if let Some(name) = screen {
                let mut command = std::process::Command::new("screen");
                command.args(["-S", &name, "-X", "quit"]);
                if let Some(dir) = &screen_dir {
                    command.env("SCREENDIR", dir);
                }
                let _ = command
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            if let Ok(mut killer) = killer.lock()
                && let Some(killer) = killer.as_mut()
            {
                let _ = killer.kill();
            }
        });
    }

    /// Used when the app itself exits: start the normal close sequence and wait
    /// (bounded) for the child and post_disconnect hook to finish.
    pub fn shutdown_blocking(&self) {
        self.close();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.done.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if !self.done.load(Ordering::SeqCst) {
            // A slow hook must not keep the whole app alive.
            if let Ok(mut killer) = self.killer.lock()
                && let Some(killer) = killer.as_mut()
            {
                let _ = killer.kill();
            }
        }
    }

    pub fn is_screen(&self) -> bool {
        self.screen_name.is_some()
    }

    /// Detach a GNU screen client without terminating the session. Used when
    /// the whole application exits so the session can be resumed later.
    pub fn detach_blocking(&self) {
        if self.screen_name.is_none() {
            self.shutdown_blocking();
            return;
        }
        self.detached.store(true, Ordering::SeqCst);
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(b"\x1dd");
            let _ = writer.flush();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.done.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if !self.done.load(Ordering::SeqCst)
            && let Ok(mut killer) = self.killer.lock()
            && let Some(killer) = killer.as_mut()
        {
            let _ = killer.kill();
        }
    }

    pub fn evidence_entry(&self) -> EvidenceEntry {
        let state = lock_or_recover(&self.status).clone();
        let ended = lock_or_recover(&self.ended_at).map(|t| t.to_rfc3339());
        let running = state.is_running();
        let (exit_code, signal) = match state {
            SessionStatus::Running => (None, None),
            SessionStatus::Exited { code, signal } => (Some(code), signal),
        };
        let status = if running {
            Some("в работе".to_owned())
        } else if self.screen_name.is_some() && self.detached.load(Ordering::SeqCst) {
            Some("screen отсоединён, процесс работает".to_owned())
        } else {
            Some("завершена".to_owned())
        };
        EvidenceEntry {
            session_id: self.id,
            status,
            profile_id: (!self.profile.id.is_empty()).then(|| self.profile.id.clone()),
            host_key_fingerprint: self.host_key_fingerprint.clone(),
            title: self.title(),
            profile: self.profile_name.clone(),
            kind: self.profile.kind.as_str().to_owned(),
            host: self.profile.subtitle(),
            started: self.started_at.to_rfc3339(),
            ended,
            exit_code,
            signal,
            recording: self
                .recording_path
                .as_ref()
                .map(|p| p.display().to_string()),
            screen: self.screen_name.clone(),
            trigger_hits: self.trigger_hits.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, General, Profile, TriggerConfig};
    use crate::events::EventLog;
    use crate::trigger::compile_triggers;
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

    fn wait_for(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        condition()
    }

    fn runtime() -> Runtime {
        let ctx = egui::Context::default();
        Runtime {
            ctx: ctx.clone(),
            events: EventLog::new(ctx),
        }
    }

    #[test]
    fn screen_terminfo_has_no_alternate_screen() {
        let source = include_str!("../assets/xterm-256color-blazar.ti");
        assert!(
            source
                .lines()
                .any(|line| line.trim_start().starts_with("xterm-256color-blazar|"))
        );
        assert!(!source.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("smcup=") || line.starts_with("rmcup=")
        }));
    }

    #[test]
    fn screen_terminfo_is_compiled_when_tic_is_available() {
        if std::process::Command::new("tic")
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        let dir = unique_dir("screen-terminfo");
        let terminfo = screen_terminfo_dir(&dir).expect("tic should compile screen terminfo");
        assert!(terminfo.join("x").join(SCREEN_TERM).is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_input_returns_terminal_to_bottom() {
        let dir = unique_dir("user-input-scroll");
        let profile = Profile {
            name: "scroll-test".into(),
            kind: ProfileKind::Local,
            shell: Some("/bin/sh".into()),
            record: Some(false),
            ..Default::default()
        };
        let cfg = AppConfig::default();
        let rt = runtime();
        let session = Session::spawn(1, &profile, &cfg, &rt, &dir, Arc::new(Vec::new()))
            .expect("shell must start");
        wait_for(
            || {
                session
                    .visible_cursor_line()
                    .is_some_and(|line| is_shell_prompt(&line))
            },
            Duration::from_secs(3),
        );
        session.shutdown_blocking();
        session.resize(80, 10);
        {
            let mut term = session.term.lock().unwrap();
            let mut parser: Processor = Processor::new();
            let text = "history line\r\n".repeat(50);
            parser.advance(&mut *term, text.as_bytes());
        }
        session.scroll(3);
        let offset = {
            let term = session.term.lock().unwrap();
            term.renderable_content().display_offset
        };
        assert!(offset > 0);
        session.write_user_input(b"x");
        let offset = {
            let term = session.term.lock().unwrap();
            term.renderable_content().display_offset
        };
        assert_eq!(offset, 0);
    }

    #[test]
    fn local_session_runs_hooks_triggers_and_recording() {
        let dir = unique_dir("session");
        let hooks_log = dir.join("hooks.log");
        let trigger_log = dir.join("trigger.log");
        let onconnect_log = dir.join("onconnect.log");
        let data_dir = dir.join("data");
        let hooks_log_s = hooks_log.display();
        let trigger_log_s = trigger_log.display();
        let onconnect_log_s = onconnect_log.display();

        let profile = Profile {
            name: "sh-test".into(),
            kind: ProfileKind::Local,
            shell: Some("/bin/sh".into()),
            record: Some(true),
            on_connect: vec![format!("printf ok > '{onconnect_log_s}'")],
            on_connect_delay_ms: Some(100),
            hooks: Hooks {
                pre_connect: Some(format!(
                    "printf 'pre:%s\\n' \"$BLAZAR_EVENT\" >> '{hooks_log_s}'"
                )),
                post_connect: Some(format!(
                    "printf 'post:%s\\n' \"$BLAZAR_EVENT\" >> '{hooks_log_s}'"
                )),
                pre_disconnect: Some(format!(
                    "printf 'pred:%s\\n' \"$BLAZAR_EVENT\" >> '{hooks_log_s}'"
                )),
                post_disconnect: Some(format!(
                    "printf 'postd:%s:%s\\n' \"$BLAZAR_EVENT\" \"$BLAZAR_EXIT_CODE\" >> '{hooks_log_s}'"
                )),
            },
            ..Default::default()
        };
        let cfg = AppConfig {
            general: General {
                post_connect_delay_ms: 100,
                ..Default::default()
            },
            ..Default::default()
        };
        let rt = runtime();
        let triggers = compile_triggers(
            &[TriggerConfig {
                name: "trigger-test".into(),
                pattern: "TRIGGERME".into(),
                notify: false,
                script: Some(format!(
                    "printf '%s\\n' \"$BLAZAR_LINE\" >> '{trigger_log_s}'"
                )),
            }],
            &rt,
        );

        let session = Session::spawn(1, &profile, &cfg, &rt, &data_dir, triggers)
            .expect("local session must spawn");

        assert!(
            wait_for(
                || {
                    std::fs::read_to_string(&hooks_log)
                        .map(|text| text.contains("pre:pre_connect"))
                        .unwrap_or(false)
                },
                Duration::from_secs(3)
            ),
            "pre_connect hook did not run: {:?}",
            std::fs::read_to_string(&hooks_log)
        );
        assert!(
            wait_for(|| onconnect_log.exists(), Duration::from_secs(5)),
            "on_connect command did not execute"
        );

        session.write(b"echo TRIGGERME\r");
        assert!(
            wait_for(
                || {
                    std::fs::read_to_string(&trigger_log)
                        .map(|text| text.contains("TRIGGERME"))
                        .unwrap_or(false)
                },
                Duration::from_secs(5)
            ),
            "trigger script did not run: {:?}",
            std::fs::read_to_string(&trigger_log)
        );
        assert!(session.trigger_hits.load(Ordering::Relaxed) >= 1);

        let recording_path = session.recording_path.clone().expect("recording enabled");
        assert!(recording_path.exists());
        let recording_bytes = std::fs::read(&recording_path).unwrap();
        let recording = String::from_utf8_lossy(&recording_bytes);
        assert!(recording.contains("TRIGGERME"));

        session.shutdown_blocking();

        let hooks_text = std::fs::read_to_string(&hooks_log).unwrap();
        assert!(hooks_text.contains("pre:pre_connect"), "{hooks_text}");
        assert!(hooks_text.contains("post:post_connect"), "{hooks_text}");
        assert!(hooks_text.contains("pred:pre_disconnect"), "{hooks_text}");
        assert!(hooks_text.contains("postd:post_disconnect"), "{hooks_text}");

        let meta_path = recording_path.with_extension("meta.json");
        assert!(meta_path.exists(), "metadata was not written");
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
        assert_eq!(meta["profile"], "sh-test");
        assert!(meta["trigger_hits"].as_u64().unwrap_or(0) >= 1);

        assert!(matches!(
            *lock_or_recover(&session.status),
            SessionStatus::Exited { .. }
        ));
    }

    #[test]
    fn pre_connect_failure_aborts_spawn() {
        let dir = unique_dir("prefail");
        let profile = Profile {
            name: "fail-test".into(),
            kind: ProfileKind::Local,
            shell: Some("/bin/sh".into()),
            hooks: Hooks {
                pre_connect: Some("exit 3".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = AppConfig::default();
        let rt = runtime();
        let result = Session::spawn(
            2,
            &profile,
            &cfg,
            &rt,
            &dir.join("data"),
            Arc::new(Vec::new()),
        );
        assert!(result.is_err());
        assert!(result.err().unwrap().contains("pre_connect"));
    }
}

#[cfg(test)]
mod command_tests {
    use super::visible_command;

    #[test]
    fn extracts_commands_after_a_prompt() {
        assert_eq!(
            visible_command("user@host:~$ ls -la").as_deref(),
            Some("ls -la")
        );
        assert_eq!(
            visible_command("root@host:~# systemctl status").as_deref(),
            Some("systemctl status")
        );
        assert_eq!(
            visible_command("> echo hi > file").as_deref(),
            Some("echo hi > file")
        );
    }

    #[test]
    fn redacts_commands_with_secrets() {
        assert_eq!(super::redact_command("ls -la"), "ls -la");
        assert_eq!(
            super::redact_command("export API_TOKEN=abc"),
            "export … [аргументы скрыты: возможен секрет]"
        );
        assert!(super::redact_command("curl -H 'Authorization: Bearer x'").contains("скрыты"));
        assert!(super::redact_command("mysql -u root -psecret").contains("скрыты"));
    }

    #[test]
    fn ignores_password_prompts_and_non_prompts() {
        assert_eq!(visible_command("user@host's password:"), None);
        assert_eq!(
            visible_command("Enter passphrase for key '/tmp/key':"),
            None
        );
        assert_eq!(visible_command("just some editor output"), None);
        assert_eq!(visible_command("user@host:~$"), None);
    }
}

#[cfg(test)]
mod command_capture_tests {
    use super::*;
    use crate::config::{AppConfig, General, Profile, ProfileKind};
    use crate::events::EventLog;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn runtime() -> Runtime {
        let ctx = egui::Context::default();
        Runtime {
            ctx: ctx.clone(),
            events: EventLog::new(ctx),
        }
    }

    #[test]
    fn fast_typed_command_is_logged() {
        let data_dir = std::env::temp_dir().join(format!(
            "blazar-capture-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let profile = Profile {
            name: "capture".into(),
            kind: ProfileKind::Local,
            shell: Some("/bin/sh".into()),
            record: Some(false),
            ..Default::default()
        };
        let cfg = AppConfig {
            general: General {
                post_connect_delay_ms: 100,
                ..Default::default()
            },
            ..Default::default()
        };
        let rt = runtime();
        let session = Session::spawn(1, &profile, &cfg, &rt, &data_dir, Arc::new(Vec::new()))
            .expect("shell must start");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline
            && !session
                .visible_cursor_line()
                .is_some_and(|line| is_shell_prompt(&line))
        {
            thread::sleep(Duration::from_millis(20));
        }
        // Simulate a fast paste: text and Enter arrive in one write call.
        session.write(b"echo FASTOK\r");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut found = false;
        while Instant::now() < deadline {
            if rt
                .events
                .snapshot()
                .iter()
                .any(|event| event.text.contains("команда: echo FASTOK"))
            {
                found = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(found, "fast command was not captured in events");
        session.shutdown_blocking();
    }

    #[test]
    fn char_by_char_command_is_logged() {
        let data_dir = std::env::temp_dir().join(format!(
            "blazar-capture-char-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let profile = Profile {
            name: "capture-chars".into(),
            kind: ProfileKind::Local,
            shell: Some("/bin/sh".into()),
            record: Some(false),
            ..Default::default()
        };
        let cfg = AppConfig {
            general: General {
                post_connect_delay_ms: 100,
                ..Default::default()
            },
            ..Default::default()
        };
        let rt = runtime();
        let session = Session::spawn(1, &profile, &cfg, &rt, &data_dir, Arc::new(Vec::new()))
            .expect("shell must start");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline
            && !session
                .visible_cursor_line()
                .is_some_and(|line| is_shell_prompt(&line))
        {
            thread::sleep(Duration::from_millis(20));
        }
        for byte in b"echo CHARSOK" {
            session.write(&[*byte]);
            thread::sleep(Duration::from_millis(5));
        }
        session.write(b"\r");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut found = false;
        while Instant::now() < deadline {
            if rt
                .events
                .snapshot()
                .iter()
                .any(|event| event.text.contains("команда: echo CHARSOK"))
            {
                found = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(found, "char-by-char command was not captured");
        session.shutdown_blocking();
    }
}
