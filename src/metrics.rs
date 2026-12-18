//! Lightweight host metrics for the dashboard (CPU and memory).
//!
//! The command is intentionally POSIX-sh only: it works on most Linux hosts
//! without installing anything. SSH sessions use BatchMode for key/agent auth
//! and the saved password helper for password auth, so a probe never hangs on
//! an interactive prompt.

use crate::config::{AppConfig, AuthMode, Profile, ProfileKind};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const REMOTE_SCRIPT: &str = "head -1 /proc/stat; sleep 0.3; head -1 /proc/stat; grep -E '^(MemTotal|MemAvailable):' /proc/meminfo 2>/dev/null; echo __BLAZAR_DISK__; df -P / 2>/dev/null | tail -1; echo __BLAZAR_PROC__; ps -eo pid=,user=,pcpu=,pmem=,comm= --sort=-pcpu 2>/dev/null | head -8";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub user: String,
    pub cpu: f32,
    pub mem: f32,
    pub command: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostMetrics {
    pub cpu_percent: Option<f32>,
    pub mem_total_kb: Option<u64>,
    pub mem_available_kb: Option<u64>,
    pub disk_percent: Option<f32>,
    pub processes: Vec<ProcessInfo>,
}

impl HostMetrics {
    pub fn ram_percent(&self) -> Option<f32> {
        let total = self.mem_total_kb?;
        let available = self.mem_available_kb?;
        if total == 0 {
            return None;
        }
        Some((1.0 - available as f32 / total as f32).clamp(0.0, 1.0) * 100.0)
    }

    pub fn mem_used_kb(&self) -> Option<u64> {
        Some(self.mem_total_kb?.saturating_sub(self.mem_available_kb?))
    }
}

fn parse_cpu(snapshot: &str) -> Option<(u64, u64)> {
    let mut fields = snapshot.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let values: Vec<u64> = fields.filter_map(|value| value.parse().ok()).collect();
    if values.len() < 4 {
        return None;
    }
    let idle = values.get(3).copied().unwrap_or(0) + values.get(4).copied().unwrap_or(0);
    let total: u64 = values.iter().take(8).sum();
    Some((total, idle))
}

fn parse_metrics(stdout: &str) -> Result<HostMetrics, String> {
    let mut cpu_lines = stdout
        .lines()
        .filter(|line| line.trim_start().starts_with("cpu "));
    let first = cpu_lines
        .next()
        .ok_or_else(|| "нет строки cpu в /proc/stat".to_owned())?;
    let second = cpu_lines
        .next()
        .ok_or_else(|| "нет второй строки cpu в /proc/stat".to_owned())?;
    let (total1, idle1) =
        parse_cpu(first).ok_or_else(|| "не удалось разобрать /proc/stat".to_owned())?;
    let (total2, idle2) =
        parse_cpu(second).ok_or_else(|| "не удалось разобрать /proc/stat".to_owned())?;
    let delta_total = total2.saturating_sub(total1);
    let delta_idle = idle2.saturating_sub(idle1);
    let cpu_percent = if delta_total == 0 {
        None
    } else {
        Some((1.0 - delta_idle as f32 / delta_total as f32).clamp(0.0, 1.0) * 100.0)
    };

    let mut mem_total_kb = None;
    let mut mem_available_kb = None;
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(value) = parts.next().and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "MemTotal:" => mem_total_kb = Some(value),
            "MemAvailable:" => mem_available_kb = Some(value),
            _ => {}
        }
    }
    if mem_total_kb.is_none() && mem_available_kb.is_none() {
        return Err("нет данных о памяти в /proc/meminfo".to_owned());
    }
    let (base, extra) = stdout.split_once("__BLAZAR_DISK__").unwrap_or((stdout, ""));
    let (disk_part, proc_part) = extra.split_once("__BLAZAR_PROC__").unwrap_or((extra, ""));
    let _ = base;
    let disk_percent = disk_part
        .lines()
        .flat_map(str::split_whitespace)
        .find_map(|token| token.strip_suffix('%')?.parse::<f32>().ok());
    let mut processes = Vec::new();
    for line in proc_part.lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(user) = fields.next() else {
            continue;
        };
        let Some(cpu) = fields.next().and_then(|value| value.parse::<f32>().ok()) else {
            continue;
        };
        let Some(mem) = fields.next().and_then(|value| value.parse::<f32>().ok()) else {
            continue;
        };
        let command = fields.collect::<Vec<_>>().join(" ");
        if command.is_empty() {
            continue;
        }
        processes.push(ProcessInfo {
            pid,
            user: user.to_owned(),
            cpu,
            mem,
            command,
        });
    }
    Ok(HostMetrics {
        cpu_percent,
        mem_total_kb,
        mem_available_kb,
        disk_percent,
        processes,
    })
}

static ASKPASS_ID: AtomicU64 = AtomicU64::new(1);

pub fn collect(profile: &Profile, cfg: &AppConfig, data_dir: &Path) -> Result<HostMetrics, String> {
    if profile.kind == ProfileKind::Local {
        let output = Command::new("/bin/sh")
            .args(["-c", REMOTE_SCRIPT])
            .stdin(Stdio::null())
            .output()
            .map_err(|err| format!("не удалось запустить /bin/sh: {err}"))?;
        if !output.status.success() {
            return Err("локальный сбор метрик завершился с ошибкой".to_owned());
        }
        return parse_metrics(&String::from_utf8_lossy(&output.stdout));
    }

    if profile.host.trim().is_empty() {
        return Err("не указан хост".to_owned());
    }

    let (program, mut args) =
        crate::session::command_spec(profile, cfg).map_err(|err| err.to_string())?;
    if program != "ssh" {
        return Err("профиль не является SSH-подключением".to_owned());
    }
    let host = args
        .pop()
        .ok_or_else(|| "не удалось определить хост ssh".to_owned())?;

    let password_mode = profile.auth == AuthMode::Password
        && profile
            .password
            .as_deref()
            .is_some_and(|value| !value.is_empty());
    let askpass = if password_mode {
        if !crate::session::host_key_known(profile) {
            return Err("хост ещё не подтверждён в known_hosts".to_owned());
        }
        let id = ASKPASS_ID.fetch_add(1, Ordering::Relaxed);
        Some(
            crate::session::ensure_askpass_helper(data_dir, id, &profile.name)
                .map_err(|err| err.to_string())?,
        )
    } else {
        None
    };

    args.extend([
        "-o".to_owned(),
        "ConnectTimeout=4".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=3".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=1".to_owned(),
        "-o".to_owned(),
        "NumberOfPasswordPrompts=1".to_owned(),
        "-o".to_owned(),
        "LogLevel=ERROR".to_owned(),
    ]);
    if askpass.is_none() {
        args.extend(["-o".to_owned(), "BatchMode=yes".to_owned()]);
    }
    args.push(host);
    args.push(REMOTE_SCRIPT.to_owned());

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = &askpass {
        command.env("SSH_ASKPASS", path);
        command.env("SSH_ASKPASS_REQUIRE", "force");
        if std::env::var_os("DISPLAY").is_none() {
            command.env("DISPLAY", ":0");
        }
    }
    let output = command
        .output()
        .map_err(|err| format!("не удалось запустить ssh: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.lines().last().unwrap_or("ssh завершился с ошибкой");
        return Err(message.trim().chars().take(160).collect());
    }
    parse_metrics(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cpu_delta_and_memory() {
        let stdout = "\
cpu  100 0 50 800 50 0 0 0 0 0
cpu  110 0 60 900 50 0 0 0 0 0
MemTotal:       16384000 kB
MemAvailable:    8192000 kB
";
        let metrics = parse_metrics(stdout).unwrap();
        let cpu = metrics.cpu_percent.unwrap();
        assert!((cpu - (1.0 - 100.0 / 120.0) * 100.0).abs() < 0.01);
        assert_eq!(metrics.mem_total_kb, Some(16_384_000));
        assert_eq!(metrics.mem_available_kb, Some(8_192_000));
        assert_eq!(metrics.ram_percent().unwrap().round(), 50.0);
        assert!(metrics.disk_percent.is_none());
        assert!(metrics.processes.is_empty());
    }

    #[test]
    fn parses_disk_and_processes() {
        let stdout = "\
cpu  100 0 50 800 50 0 0 0 0 0
cpu  110 0 60 900 50 0 0 0 0 0
MemTotal:       16384000 kB
MemAvailable:    8192000 kB
__BLAZAR_DISK__
/dev/sda1 100000 50000 50000 50% /
__BLAZAR_PROC__
 1234 root 12.5 3.2 nginx
 4321 qa 1.0 0.5 bash
";
        let metrics = parse_metrics(stdout).unwrap();
        assert_eq!(metrics.disk_percent, Some(50.0));
        assert_eq!(metrics.processes.len(), 2);
        assert_eq!(metrics.processes[0].pid, 1234);
        assert_eq!(metrics.processes[0].command, "nginx");
    }

    #[test]
    fn rejects_output_without_cpu() {
        assert!(parse_metrics("MemTotal: 1 kB\n").is_err());
    }
}
