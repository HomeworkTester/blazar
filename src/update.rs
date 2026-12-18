//! In-app update checks and the self-update helper.
//!
//! The stable channel is the latest GitHub release. The `release` branch is
//! checked as well: its `VERSION` file tells us whether a build is already
//! available there but has not been published as a release yet. Only a
//! published release with a Linux binary and a SHA-256 checksum can be
//! installed automatically.

use crate::config;
use chrono::Local;
use eframe::egui;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

pub const CHECK_INTERVAL: Duration = Duration::from_secs(3 * 60 * 60);
pub const ASSET_NAME: &str = "blazar-x86_64-unknown-linux-gnu";
pub const CHECKSUM_NAME: &str = "blazar-x86_64-unknown-linux-gnu.sha256";

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/HomeworkTester/blazar/releases/latest";
const BRANCH_VERSION_URL: &str =
    "https://raw.githubusercontent.com/HomeworkTester/blazar/release/VERSION";
const REPOSITORY_URL: &str = "https://github.com/HomeworkTester/blazar";
const RELEASE_BRANCH_URL: &str = "https://github.com/HomeworkTester/blazar/tree/release";
const USER_AGENT: &str = concat!("blazar/", env!("CARGO_PKG_VERSION"));
const NETWORK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;

/// A three-component semantic version. Update tags are plain `vX.Y.Z`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn parse(input: &str) -> Option<Self> {
        let text = input.trim();
        let text = text.strip_prefix('v').unwrap_or(text);
        if text.contains('-') || text.contains('+') {
            return None;
        }
        let mut parts = text.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version::new(0, 0, 0))
}

#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    pub version: Version,
    pub tag: String,
    pub name: String,
    pub html_url: String,
    pub published_at: String,
    pub notes: String,
    pub asset_url: Option<String>,
    pub checksum_url: Option<String>,
}

impl ReleaseInfo {
    pub fn installable(&self) -> bool {
        self.asset_url.is_some() && self.checksum_url.is_some()
    }
}

#[derive(Clone, Debug)]
pub struct UpdateCheck {
    pub current: Version,
    pub release: Option<ReleaseInfo>,
    pub release_error: Option<String>,
    pub branch_version: Option<Version>,
    pub branch_error: Option<String>,
    pub checked_at: String,
}

impl UpdateCheck {
    /// A published release newer than the running build.
    pub fn release_update(&self) -> Option<&ReleaseInfo> {
        self.release
            .as_ref()
            .filter(|release| release.version > self.current)
    }

    /// The release branch has a version that is not published yet.
    pub fn branch_ahead(&self) -> Option<Version> {
        let branch = self.branch_version?;
        let release_version = self
            .release
            .as_ref()
            .map(|release| release.version)
            .unwrap_or(Version::new(0, 0, 0));
        (branch > self.current && branch > release_version).then_some(branch)
    }

    pub fn available_version(&self) -> Option<Version> {
        match (
            self.release_update().map(|release| release.version),
            self.branch_ahead(),
        ) {
            (Some(release), Some(branch)) => Some(release.max(branch)),
            (Some(release), None) => Some(release),
            (None, Some(branch)) => Some(branch),
            (None, None) => None,
        }
    }
}

#[derive(Deserialize)]
struct ReleaseJson {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<AssetJson>,
}

#[derive(Deserialize)]
struct AssetJson {
    name: String,
    browser_download_url: String,
}

#[derive(Deserialize)]
struct ApiError {
    message: String,
}

/// A downloaded, checksum-verified binary waiting to replace the running one.
#[derive(Clone, Debug)]
pub struct StagedUpdate {
    pub version: Version,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub enum InstallEvent {
    Progress(String),
    Ready(StagedUpdate),
    Failed(String),
}

/// Worker that checks on start and then every three hours. Manual checks use
/// the same queue, so they never race with the periodic check.
pub struct UpdateService {
    check_tx: Sender<()>,
    result_rx: Receiver<UpdateCheck>,
}

impl UpdateService {
    pub fn start(ctx: egui::Context, current: Version, auto_check: bool) -> Self {
        let (check_tx, check_rx) = mpsc::channel::<()>();
        let (result_tx, result_rx) = mpsc::channel::<UpdateCheck>();
        thread::spawn(move || {
            // With auto-check disabled the worker never opens a network
            // connection on its own; manual checks still work immediately.
            let mut first = auto_check;
            loop {
                if !first {
                    if auto_check {
                        match check_rx.recv_timeout(CHECK_INTERVAL) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match check_rx.recv() {
                            Ok(()) => {}
                            Err(_) => break,
                        }
                    }
                }
                first = false;
                let result = check_for_update(current);
                if result_tx.send(result).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self {
            check_tx,
            result_rx,
        }
    }

    pub fn check_now(&self) {
        let _ = self.check_tx.send(());
    }

    pub fn try_recv(&self) -> Option<UpdateCheck> {
        self.result_rx.try_recv().ok()
    }
}

fn http_get(url: &str, accept: &str) -> Result<ureq::Response, String> {
    ureq::get(url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", accept)
        .timeout(NETWORK_TIMEOUT)
        .call()
        .map_err(|err| match err {
            ureq::Error::Status(404, _) => "ресурс не найден (404)".to_owned(),
            ureq::Error::Status(code, response) => {
                let body = response.into_string().unwrap_or_default();
                let message = serde_json::from_str::<ApiError>(&body)
                    .map(|error| error.message)
                    .unwrap_or_else(|_| {
                        let text = body.trim();
                        if text.is_empty() {
                            "без описания".to_owned()
                        } else {
                            text.chars().take(240).collect()
                        }
                    });
                if matches!(code, 403 | 429) && message.to_lowercase().contains("rate limit") {
                    "GitHub ограничил частоту запросов. Повторите проверку позже.".to_owned()
                } else {
                    format!("GitHub API вернул {code}: {message}")
                }
            }
            ureq::Error::Transport(err) => format!("нет соединения с GitHub: {err}"),
        })
}

fn fetch_latest_release() -> Result<ReleaseInfo, String> {
    let response = http_get(LATEST_RELEASE_URL, "application/vnd.github+json")?;
    let text = response
        .into_string()
        .map_err(|err| format!("не удалось прочитать ответ GitHub: {err}"))?;
    parse_latest_release(&text)
}

fn parse_latest_release(text: &str) -> Result<ReleaseInfo, String> {
    let json: ReleaseJson =
        serde_json::from_str(text).map_err(|err| format!("некорректный ответ GitHub: {err}"))?;
    let version = Version::parse(&json.tag_name)
        .ok_or_else(|| format!("не удалось разобрать версию релиза {}", json.tag_name))?;
    let mut asset_url = None;
    let mut checksum_url = None;
    for asset in json.assets {
        if asset.name == ASSET_NAME {
            asset_url = Some(asset.browser_download_url);
        } else if asset.name == CHECKSUM_NAME {
            checksum_url = Some(asset.browser_download_url);
        }
    }
    Ok(ReleaseInfo {
        version,
        tag: json.tag_name,
        name: json.name.unwrap_or_default(),
        html_url: json.html_url,
        published_at: json.published_at.unwrap_or_default(),
        notes: json.body.unwrap_or_default(),
        asset_url,
        checksum_url,
    })
}

fn fetch_branch_version() -> Result<Version, String> {
    let response = http_get(BRANCH_VERSION_URL, "text/plain")?;
    let text = response
        .into_string()
        .map_err(|err| format!("не удалось прочитать VERSION из ветки release: {err}"))?;
    Version::parse(&text)
        .ok_or_else(|| format!("в ветке release некорректный VERSION: {}", text.trim()))
}

/// Build release metadata from the conventional GitHub Release URL when the
/// API is unavailable. This keeps updates working for users behind a shared
/// IP with an exhausted anonymous API limit: the release branch provides the
/// version and the release download URLs are verified via the checksum asset.
fn release_from_tag(version: Version) -> Result<ReleaseInfo, String> {
    let tag = format!("v{version}");
    let base = format!("{REPOSITORY_URL}/releases/download/{tag}");
    let asset_url = format!("{base}/{ASSET_NAME}");
    let checksum_url = format!("{base}/{CHECKSUM_NAME}");
    let checksum_text = http_get(&checksum_url, "text/plain")?
        .into_string()
        .map_err(|err| format!("не удалось прочитать checksum релиза: {err}"))?;
    if parse_checksum(&checksum_text).is_none() {
        return Err("checksum релиза в неожиданном формате".into());
    }
    Ok(ReleaseInfo {
        version,
        tag: tag.clone(),
        name: format!("Blazar {version}"),
        html_url: format!("{REPOSITORY_URL}/releases/tag/{tag}"),
        published_at: String::new(),
        notes: String::new(),
        asset_url: Some(asset_url),
        checksum_url: Some(checksum_url),
    })
}

pub fn check_for_update(current: Version) -> UpdateCheck {
    let (mut release, mut release_error) = match fetch_latest_release() {
        Ok(release) => (Some(release), None),
        Err(err) => (None, Some(err)),
    };
    let (branch_version, branch_error) = match fetch_branch_version() {
        Ok(version) => (Some(version), None),
        Err(err) => (None, Some(err)),
    };
    if let Some(branch) = branch_version
        && branch > current
        && release
            .as_ref()
            .is_none_or(|latest| branch > latest.version)
        && let Ok(fallback) = release_from_tag(branch)
    {
        release = Some(fallback);
        release_error = None;
    }
    UpdateCheck {
        current,
        release,
        release_error,
        branch_version,
        branch_error,
        checked_at: Local::now().format("%d.%m.%Y %H:%M").to_string(),
    }
}

fn parse_checksum(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?;
    if token.len() != 64 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(token.to_ascii_lowercase())
}

/// Download a release in the background. Progress and the verified binary are
/// sent to the app through `tx`; the UI thread never performs network I/O.
pub fn download_in_background(
    ctx: egui::Context,
    release: ReleaseInfo,
    data_dir: PathBuf,
    tx: Sender<InstallEvent>,
) {
    thread::spawn(move || {
        let send = |event: InstallEvent| {
            let _ = tx.send(event);
            ctx.request_repaint();
        };
        let result = download_release(&release, &data_dir, |text| {
            let _ = tx.send(InstallEvent::Progress(text));
            ctx.request_repaint();
        });
        match result {
            Ok(path) => send(InstallEvent::Ready(StagedUpdate {
                version: release.version,
                path,
            })),
            Err(err) => send(InstallEvent::Failed(err)),
        }
    });
}

fn download_release(
    release: &ReleaseInfo,
    data_dir: &Path,
    mut progress: impl FnMut(String),
) -> Result<PathBuf, String> {
    let asset_url = release
        .asset_url
        .as_deref()
        .ok_or_else(|| format!("в релизе {} нет бинарника {ASSET_NAME}", release.version))?;
    let checksum_url = release
        .checksum_url
        .as_deref()
        .ok_or_else(|| format!("в релизе {} нет файла {CHECKSUM_NAME}", release.version))?;
    if !asset_url.starts_with("https://") || !checksum_url.starts_with("https://") {
        return Err("ссылки на релиз должны использовать HTTPS".into());
    }
    progress("Скачиваю контрольную сумму…".into());
    let checksum_text = http_get(checksum_url, "text/plain")?
        .into_string()
        .map_err(|err| format!("не удалось прочитать контрольную сумму: {err}"))?;
    let expected = parse_checksum(&checksum_text)
        .ok_or_else(|| "сервер вернул контрольную сумму в неожиданном формате".to_owned())?;

    let directory = data_dir.join("updates");
    config::harden_dir(&directory);
    let staged = directory.join(format!("blazar-{}.bin", release.version));
    let part = directory.join(format!("blazar-{}.bin.part", release.version));
    let _ = fs::remove_file(&part);

    let result = (|| -> Result<PathBuf, String> {
        progress("Скачиваю Blazar…".into());
        let response = http_get(asset_url, "application/octet-stream")?;
        let total = response
            .header("Content-Length")
            .and_then(|value| value.trim().parse::<u64>().ok());
        if total.is_some_and(|size| size > MAX_DOWNLOAD_BYTES) {
            return Err(format!(
                "файл больше допустимого размера ({} МБ)",
                MAX_DOWNLOAD_BYTES / 1024 / 1024
            ));
        }
        let mut reader = response.into_reader();
        let mut file = open_private(&part)?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;
        let mut last_percent = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|err| format!("ошибка загрузки: {err}"))?;
            if read == 0 {
                break;
            }
            downloaded += read as u64;
            if downloaded > MAX_DOWNLOAD_BYTES {
                return Err(format!(
                    "файл больше допустимого размера ({} МБ)",
                    MAX_DOWNLOAD_BYTES / 1024 / 1024
                ));
            }
            hasher.update(&buffer[..read]);
            file.write_all(&buffer[..read])
                .map_err(|err| format!("не удалось записать обновление: {err}"))?;
            if let Some(total) = total.filter(|total| *total > 0) {
                let percent = (downloaded * 100 / total).min(100);
                if percent >= last_percent + 5 || percent == 100 {
                    last_percent = percent;
                    progress(format!("Скачано {percent}% ({downloaded}/{total} байт)"));
                }
            }
        }
        file.sync_all()
            .map_err(|err| format!("не удалось сохранить обновление: {err}"))?;
        drop(file);
        let actual = format!("{:x}", hasher.finalize());
        if actual != expected {
            return Err(
                "контрольная сумма не совпала: обновление отклонено, текущая версия не изменена"
                    .into(),
            );
        }
        set_executable(&part)?;
        fs::rename(&part, &staged)
            .map_err(|err| format!("не удалось сохранить {}: {err}", staged.display()))?;
        Ok(staged)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

fn open_private(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o700);
    }
    options
        .open(path)
        .map_err(|err| format!("не удалось открыть {}: {err}", path.display()))
}

fn set_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("не удалось выставить права на {}: {err}", path.display()))?;
    }
    Ok(())
}

const UPDATE_HELPER: &str = r#"#!/bin/sh
# Blazar self-update helper: wait for the old process, replace the binary and
# optionally start the new one. Paths are passed as arguments, not shell text.
pid="$1"
staged="$2"
target="$3"
log="$4"
launch="$5"
say() { printf '%s %s\n' "$(date '+%Y-%m-%dT%H:%M:%S%z')" "$*" >> "$log"; }
i=0
while kill -0 "$pid" 2>/dev/null; do
    i=$((i + 1))
    if [ "$i" -ge 3000 ]; then
        say "old process still running, update aborted"
        exit 1
    fi
    sleep 0.1
done
if [ ! -f "$staged" ]; then
    say "staged file missing: $staged"
    exit 1
fi
if ! chmod 0755 "$staged"; then
    say "chmod failed: $staged"
    exit 1
fi
if [ -f "$target" ]; then
    cp -p "$target" "$target.bak" 2>/dev/null || true
fi
if ! mv -f "$staged" "$target"; then
    say "move failed: $staged -> $target"
    exit 1
fi
say "updated: $target"
if [ "$launch" = "1" ]; then
    exec "$target" >/dev/null 2>&1
fi
"#;

/// Start the detached helper that replaces `target` after this process exits.
/// The install location must be writable by the current user (the default
/// `~/.local/bin` installation is). Configuration and data directories are
/// never touched.
pub fn schedule_install(
    staged: &StagedUpdate,
    target: &Path,
    data_dir: &Path,
    relaunch: bool,
) -> Result<(), String> {
    if !staged.path.is_file() {
        return Err("скачанный файл обновления не найден".into());
    }
    if !target.is_file() {
        return Err(format!(
            "исполняемый файл Blazar не найден: {}",
            target.display()
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| "не удалось определить каталог исполняемого файла".to_owned())?;
    let probe = parent.join(format!(".blazar-update-probe-{}", std::process::id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
        }
        Err(err) => {
            return Err(format!(
                "нет прав на обновление в {}: {err}. Переустановите Blazar в ~/.local/bin или обновитесь вручную.",
                parent.display()
            ));
        }
    }
    spawn_update_helper(std::process::id(), &staged.path, target, data_dir, relaunch)
}

fn spawn_update_helper(
    pid: u32,
    staged: &Path,
    target: &Path,
    data_dir: &Path,
    relaunch: bool,
) -> Result<(), String> {
    let directory = data_dir.join("updates");
    config::harden_dir(&directory);
    let log = directory.join("update.log");
    let _ = fs::OpenOptions::new().create(true).append(true).open(&log);
    Command::new("sh")
        .arg("-c")
        .arg(UPDATE_HELPER)
        .arg("blazar-update")
        .arg(pid.to_string())
        .arg(staged)
        .arg(target)
        .arg(&log)
        .arg(if relaunch { "1" } else { "0" })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("не удалось запустить помощник обновления: {err}"))?;
    Ok(())
}

pub fn repository_url() -> &'static str {
    REPOSITORY_URL
}

pub fn release_branch_url() -> &'static str {
    RELEASE_BRANCH_URL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_orders_versions() {
        assert_eq!(Version::parse("v0.2.0"), Some(Version::new(0, 2, 0)));
        assert_eq!(Version::parse(" 1.10.3 "), Some(Version::new(1, 10, 3)));
        assert!(Version::parse("0.2").is_none());
        assert!(Version::parse("0.2.0-rc1").is_none());
        assert!(Version::parse("0.2.0.1").is_none());
        assert!(Version::new(0, 10, 0) > Version::new(0, 9, 9));
    }

    #[test]
    fn parses_release_assets() {
        let json = r#"{
            "tag_name": "v0.3.0",
            "name": "Blazar 0.3.0",
            "html_url": "https://github.com/HomeworkTester/blazar/releases/tag/v0.3.0",
            "published_at": "2026-12-20T10:00:00Z",
            "body": "Release notes",
            "assets": [
                {"name": "blazar-x86_64-unknown-linux-gnu", "browser_download_url": "https://example.com/blazar"},
                {"name": "blazar-x86_64-unknown-linux-gnu.sha256", "browser_download_url": "https://example.com/blazar.sha256"}
            ]
        }"#;
        let release = parse_latest_release(json).unwrap();
        assert_eq!(release.version, Version::new(0, 3, 0));
        assert!(release.installable());
        assert_eq!(release.name, "Blazar 0.3.0");
    }

    #[test]
    fn selects_update_and_branch_ahead() {
        let release = ReleaseInfo {
            version: Version::new(0, 3, 0),
            tag: "v0.3.0".into(),
            name: String::new(),
            html_url: String::new(),
            published_at: String::new(),
            notes: String::new(),
            asset_url: Some("https://example.com/blazar".into()),
            checksum_url: Some("https://example.com/blazar.sha256".into()),
        };
        let check = UpdateCheck {
            current: Version::new(0, 2, 0),
            release: Some(release.clone()),
            release_error: None,
            branch_version: Some(Version::new(0, 3, 0)),
            branch_error: None,
            checked_at: String::new(),
        };
        assert_eq!(
            check.release_update().map(|r| r.version),
            Some(Version::new(0, 3, 0))
        );
        assert_eq!(check.available_version(), Some(Version::new(0, 3, 0)));
        assert!(check.branch_ahead().is_none());
        assert!(check.release_update().is_some_and(ReleaseInfo::installable));

        let branch = UpdateCheck {
            current: Version::new(0, 2, 0),
            release: Some(release),
            release_error: None,
            branch_version: Some(Version::new(0, 4, 0)),
            branch_error: None,
            checked_at: String::new(),
        };
        assert_eq!(branch.branch_ahead(), Some(Version::new(0, 4, 0)));
        assert_eq!(branch.available_version(), Some(Version::new(0, 4, 0)));
    }

    #[test]
    fn validates_checksum_format() {
        assert_eq!(
            parse_checksum(&format!("{}  blazar\n", "a".repeat(64))),
            Some("a".repeat(64))
        );
        assert!(parse_checksum("not-a-checksum").is_none());
        assert!(parse_checksum(&"z".repeat(64)).is_none());
    }

    fn unique_test_dir(tag: &str) -> PathBuf {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp");
        let _ = fs::create_dir_all(&base);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn helper_replaces_target_after_process_exit() {
        let base = unique_test_dir("update-helper");
        let target = base.join("blazar");
        let staged = base.join("blazar.new");
        fs::write(&target, b"old").unwrap();
        fs::write(&staged, b"new").unwrap();
        let child = Command::new("sh")
            .arg("-c")
            .arg("sleep 0.2")
            .spawn()
            .unwrap();
        let pid = child.id();
        spawn_update_helper(pid, &staged, &target, &base, false).unwrap();
        let mut child = child;
        let _ = child.wait();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if fs::read(&target).is_ok_and(|bytes| bytes == b"new") {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(base.join("blazar.bak").is_file());
        assert!(
            fs::read_to_string(base.join("updates/update.log"))
                .unwrap()
                .contains("updated")
        );
    }

    #[test]
    #[ignore = "requires network and the published v0.2.0 release"]
    fn downloads_and_verifies_published_release() {
        let tag = "v0.2.0";
        let url_base = format!("{REPOSITORY_URL}/releases/download/{tag}");
        let release = ReleaseInfo {
            version: Version::new(0, 2, 0),
            tag: tag.into(),
            name: "Blazar 0.2.0".into(),
            html_url: format!("{REPOSITORY_URL}/releases/tag/{tag}"),
            published_at: String::new(),
            notes: String::new(),
            asset_url: Some(format!("{url_base}/{ASSET_NAME}")),
            checksum_url: Some(format!("{url_base}/{CHECKSUM_NAME}")),
        };
        let base = unique_test_dir("update-download");
        let path = download_release(&release, &base, |_| {}).expect("download and verify");
        assert!(fs::metadata(&path).unwrap().len() > 1_000_000);
    }

    #[test]
    #[ignore = "requires network and the published v0.2.0 release"]
    fn discovers_release_assets_without_api() {
        let release = release_from_tag(Version::new(0, 2, 0)).expect("release assets");
        assert!(release.installable());
        assert_eq!(release.tag, "v0.2.0");
    }
}
