//! SFTP file manager support built on the system OpenSSH `sftp` client.
//!
//! The terminal keeps using the system `ssh`; this module only runs batch
//! `sftp` commands with the same profile authentication, `ssh_config`,
//! `extra_args` and host-key policy.

use crate::config::{AppConfig, AuthMode, Profile, ProfileKind};
use chrono::Local;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: Option<u64>,
    pub modified: Option<String>,
    pub permissions: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CommandOutput {
    pub success: bool,
    pub cancelled: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug)]
pub enum SftpEvent {
    LocalList {
        path: PathBuf,
        result: Result<Vec<Entry>, String>,
    },
    RemoteList {
        path: String,
        result: Result<Vec<Entry>, String>,
    },
    JobDone {
        id: u64,
        result: Result<String, String>,
        cancelled: bool,
    },
}

/// Quote one path for an `sftp` batch command.
pub fn quote(path: &str) -> String {
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Build `sftp` argv (without the askpass environment). The last argument is
/// the destination, matching the system `sftp` CLI.
pub fn sftp_args(profile: &Profile, _cfg: &AppConfig) -> Result<Vec<String>, String> {
    if profile.kind != ProfileKind::Ssh {
        return Err("SFTP доступен только для SSH-подключений.".into());
    }
    if profile.host.trim().is_empty() {
        return Err("У SSH-профиля не указан хост.".into());
    }
    let mut args: Vec<String> = Vec::new();
    if let Some(port) = profile.port {
        args.push("-P".to_owned());
        args.push(port.to_string());
    }
    if profile.auth == AuthMode::Password {
        args.extend([
            "-o".to_owned(),
            "PubkeyAuthentication=no".to_owned(),
            "-o".to_owned(),
            "PreferredAuthentications=keyboard-interactive,password".to_owned(),
            "-o".to_owned(),
            "NumberOfPasswordPrompts=1".to_owned(),
        ]);
    } else {
        if let Some(identity) = profile.identity.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("-i".to_owned());
            args.push(crate::config::expand_tilde(identity).display().to_string());
        }
        args.extend(["-o".to_owned(), "BatchMode=yes".to_owned()]);
    }
    for extra in &profile.extra_args {
        args.push(extra.clone());
    }
    args.extend([
        "-o".to_owned(),
        "ConnectTimeout=10".to_owned(),
        "-b".to_owned(),
        "-".to_owned(),
    ]);
    let target = match profile
        .user
        .as_deref()
        .filter(|user| !user.trim().is_empty())
    {
        Some(user) => format!("{}@{}", user.trim(), profile.host.trim()),
        None => profile.host.trim().to_owned(),
    };
    args.push(target);
    Ok(args)
}

pub fn run_commands(
    profile: &Profile,
    cfg: &AppConfig,
    data_dir: &Path,
    commands: &[String],
    cancel: Option<&AtomicBool>,
) -> Result<CommandOutput, String> {
    let args = sftp_args(profile, cfg)?;
    let askpass = if profile.auth == AuthMode::Password {
        if !crate::session::host_key_known(profile) {
            return Err("новый SSH-хост: сначала подтвердите host key в терминале".into());
        }
        Some(crate::session::ensure_askpass_helper(
            data_dir,
            0,
            &profile.name,
        )?)
    } else {
        None
    };
    let mut command = Command::new("sftp");
    command
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = &askpass {
        command.env("SSH_ASKPASS", path);
        command.env("SSH_ASKPASS_REQUIRE", "force");
        if std::env::var_os("DISPLAY").is_none() {
            command.env("DISPLAY", ":0");
        }
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("не удалось запустить sftp: {err}"))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let script = format!("{}\n", commands.join("\n"));
    let writer = stdin.map(|mut stdin| {
        thread::spawn(move || {
            use std::io::Write as _;
            let _ = stdin.write_all(script.as_bytes());
            let _ = stdin.flush();
        })
    });
    let stdout_thread = stdout.map(|mut stdout| {
        thread::spawn(move || {
            use std::io::Read as _;
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            text
        })
    });
    let stderr_thread = stderr.map(|mut stderr| {
        thread::spawn(move || {
            use std::io::Read as _;
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        })
    });

    let deadline = Instant::now() + Duration::from_secs(24 * 60 * 60);
    let mut cancelled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                    cancelled = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let stdout = stdout_thread
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_thread
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    Ok(CommandOutput {
        success: status.is_some_and(|status| status.success()) && !cancelled,
        cancelled,
        stdout,
        stderr,
    })
}

static LS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?P<perm>[-dlbcps][rwxstST-]{9}[.+@]?)\s+\d+\s+\S+\s+\S+\s+(?P<size>\d+)\s+(?P<month>[A-Za-z]{3})\s+(?P<day>\d{1,2})\s+(?P<when>\d{2}:\d{2}|\d{4})\s+(?P<name>.+)$",
    )
    .expect("valid sftp ls regex")
});

pub fn parse_ls(output: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let line = line.trim_end();
        let Some(captures) = LS_RE.captures(line) else {
            continue;
        };
        let perm = captures.name("perm").map(|m| m.as_str()).unwrap_or("");
        let mut name = captures
            .name("name")
            .map(|m| m.as_str())
            .unwrap_or("")
            .to_owned();
        let is_symlink = perm.starts_with('l');
        if is_symlink && let Some((left, _)) = name.split_once(" -> ") {
            name = left.to_owned();
        }
        if name == "." || name == ".." || name.is_empty() {
            continue;
        }
        let size = captures
            .name("size")
            .and_then(|m| m.as_str().parse::<u64>().ok());
        let modified = Some(format!(
            "{} {} {}",
            captures.name("month").map(|m| m.as_str()).unwrap_or(""),
            captures.name("day").map(|m| m.as_str()).unwrap_or(""),
            captures.name("when").map(|m| m.as_str()).unwrap_or("")
        ));
        entries.push(Entry {
            name,
            is_dir: perm.starts_with('d'),
            is_symlink,
            size,
            modified,
            permissions: Some(perm.to_owned()),
        });
    }
    entries.sort_by(|left, right| {
        right
            .is_dir
            .cmp(&left.is_dir)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    entries
}

pub fn list_remote(
    profile: &Profile,
    cfg: &AppConfig,
    data_dir: &Path,
    path: &str,
) -> Result<Vec<Entry>, String> {
    let path = if path.trim().is_empty() { "." } else { path };
    let output = run_commands(
        profile,
        cfg,
        data_dir,
        &[format!("ls -la {}", quote(path))],
        None,
    )?;
    if !output.success {
        let detail = first_error(&output);
        return Err(if detail.is_empty() {
            "не удалось прочитать удалённый каталог".to_owned()
        } else {
            detail
        });
    }
    Ok(parse_ls(&output.stdout))
}

pub fn remote_pwd(profile: &Profile, cfg: &AppConfig, data_dir: &Path) -> Result<String, String> {
    let output = run_commands(profile, cfg, data_dir, &["pwd".to_owned()], None)?;
    if !output.success {
        return Err(first_error(&output));
    }
    for line in output.stdout.lines() {
        let line = line.trim();
        if let Some(path) = line.strip_prefix("Remote working directory: ") {
            return Ok(path.trim().to_owned());
        }
    }
    output
        .stdout
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with('/'))
        .map(str::to_owned)
        .ok_or_else(|| "sftp не вернул путь домашнего каталога".to_owned())
}

pub fn output_error(output: &CommandOutput) -> String {
    let text = if !output.stderr.trim().is_empty() {
        output.stderr.trim()
    } else {
        output.stdout.trim()
    };
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("операция sftp завершилась с ошибкой")
        .chars()
        .take(300)
        .collect()
}

fn first_error(output: &CommandOutput) -> String {
    output
        .stderr
        .lines()
        .chain(output.stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .unwrap_or_default()
}

pub fn list_local(path: &Path) -> Result<Vec<Entry>, String> {
    let dir = std::fs::read_dir(path)
        .map_err(|err| format!("не удалось прочитать {}: {err}", path.display()))?;
    let mut entries = Vec::new();
    for item in dir.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        let meta = item
            .metadata()
            .or_else(|_| std::fs::symlink_metadata(item.path()))
            .ok();
        let file_type = item.file_type().ok();
        let is_symlink = file_type.as_ref().is_some_and(|kind| kind.is_symlink());
        let is_dir = meta.as_ref().is_some_and(|meta| meta.is_dir());
        let size = meta.as_ref().map(|meta| meta.len());
        let modified = meta
            .as_ref()
            .and_then(|meta| meta.modified().ok())
            .map(|time| {
                let date: chrono::DateTime<Local> = time.into();
                date.format("%Y-%m-%d %H:%M").to_string()
            });
        #[cfg(unix)]
        let permissions = {
            use std::os::unix::fs::PermissionsExt;
            meta.as_ref()
                .map(|meta| format!("{:o}", meta.permissions().mode() & 0o7777))
        };
        #[cfg(not(unix))]
        let permissions = None;
        entries.push(Entry {
            name,
            is_dir,
            is_symlink,
            size,
            modified,
            permissions,
        });
    }
    entries.sort_by(|left, right| {
        right
            .is_dir
            .cmp(&left.is_dir)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    Ok(entries)
}

pub fn remote_join(dir: &str, name: &str) -> String {
    if dir.trim().is_empty() || dir == "." {
        name.to_owned()
    } else if dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

pub fn remote_parent(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() || path == "." {
        return "..".to_owned();
    }
    if path == "/" {
        return "/".to_owned();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    if !trimmed.starts_with('/') {
        return "..".to_owned();
    }
    let parent = Path::new(trimmed)
        .parent()
        .and_then(|parent| parent.to_str())
        .unwrap_or("");
    if parent.is_empty() {
        "/".to_owned()
    } else {
        parent.to_owned()
    }
}

/// Build commands for a recursive delete of a remote file or directory.
/// Directories are walked first so non-empty directories can be removed.
pub fn remote_delete_commands(
    profile: &Profile,
    cfg: &AppConfig,
    data_dir: &Path,
    path: &str,
    is_dir: bool,
) -> Result<Vec<String>, String> {
    let mut commands = Vec::new();
    if !is_dir {
        commands.push(format!("rm {}", quote(path)));
        return Ok(commands);
    }
    let entries = list_remote(profile, cfg, data_dir, path)?;
    for entry in entries {
        let child = remote_join(path, &entry.name);
        if entry.is_dir {
            commands.extend(remote_delete_commands(
                profile, cfg, data_dir, &child, true,
            )?);
        } else {
            commands.push(format!("rm {}", quote(&child)));
        }
    }
    commands.push(format!("rmdir {}", quote(path)));
    Ok(commands)
}

/// Read transfer journal size for a local file or directory (recursive).
pub fn local_size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if meta.is_dir() {
        let mut total = 0;
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                total += local_size(&entry.path());
            }
        }
        total
    } else {
        meta.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sftp_ls_output() {
        let output = "\
drwxr-xr-x    2 root     root         4096 Dec 18 13:00 logs
-rw-r--r--    1 root     root         1024 Dec 18 13:01 app.log
lrwxrwxrwx    1 root     root            7 Dec 18 13:02 latest -> app.log
";
        let entries = parse_ls(output);
        assert_eq!(entries.len(), 3);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].name, "logs");
        assert_eq!(entries[1].name, "app.log");
        assert_eq!(entries[1].size, Some(1024));
        assert!(entries[2].is_symlink);
        assert_eq!(entries[2].name, "latest");
    }

    #[test]
    fn joins_and_navigates_remote_paths() {
        assert_eq!(remote_join("/home/qa", "logs"), "/home/qa/logs");
        assert_eq!(remote_join("/", "etc"), "/etc");
        assert_eq!(remote_parent("/home/qa/logs"), "/home/qa");
        assert_eq!(remote_parent("/"), "/");
    }

    #[test]
    fn sftp_args_keep_extra_args_and_auth_mode() {
        let mut profile = Profile {
            name: "prod".into(),
            kind: ProfileKind::Ssh,
            host: "prod.example.invalid".into(),
            user: Some("root".into()),
            port: Some(2222),
            identity: Some("~/.ssh/id_ed25519".into()),
            extra_args: vec!["-J".into(), "bastion".into()],
            ..Default::default()
        };
        let cfg = AppConfig::default();
        let args = sftp_args(&profile, &cfg).unwrap();
        assert!(args.contains(&"-P".to_owned()));
        assert!(args.contains(&"2222".to_owned()));
        assert!(args.contains(&"-J".to_owned()));
        assert!(args.contains(&"bastion".to_owned()));
        assert!(args.contains(&"BatchMode=yes".to_owned()));
        assert_eq!(
            args.last().map(String::as_str),
            Some("root@prod.example.invalid")
        );
        profile.auth = AuthMode::Password;
        let args = sftp_args(&profile, &cfg).unwrap();
        assert!(args.contains(&"PubkeyAuthentication=no".to_owned()));
        assert!(!args.contains(&"BatchMode=yes".to_owned()));
    }

    #[test]
    fn lists_local_directory() {
        let dir = std::env::temp_dir().join(format!(
            "blazar-sftp-test-{}-{}",
            std::process::id(),
            Local::now().timestamp_millis()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file.txt"), "hello").unwrap();
        let entries = list_local(&dir).unwrap();
        assert_eq!(entries[0].name, "sub");
        assert!(entries.iter().any(|entry| entry.name == "file.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
