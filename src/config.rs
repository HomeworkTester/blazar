//! Configuration model, defaults and ~/.ssh/config import.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const DEFAULT_CONFIG_TOML: &str = r#"# Конфигурация Blazar
# Изменения применяются после перезапуска.
# Группы и скрипты — топ-уровневые ключи (до первой таблицы):
# groups = ["production"]
# [[scripts]]
# name = "Uptime"
# command = "uptime"

[general]
# Пусто — используется $SHELL или /bin/bash.
shell = ""
# Размер шрифта терминалов по умолчанию.
font_size = 14.0
# Размер системных шрифтов интерфейса (заголовки, описания, кнопки).
ui_font_size = 13.0
scrollback = 10000
# Максимум строк, сохраняемых в одном логе сессии.
log_max_lines = 10000
# Задержка перед вводом on_connect и запуском post_connect (мс).
# Увеличьте для медленных соединений или входа по паролю.
post_connect_delay_ms = 1200
# Добавлять Host-алиасы из ssh_config в список запуска.
# Совместимый флаг: если ssh_config_path пуст, алиасы не добавляются.
include_ssh_config = true
# Путь к ssh_config. Пусто — Host-алиасы не добавляются.
ssh_config_path = "~/.ssh/config"
# Записывать весь вывод сессий в каталог данных (лог на каждую плитку,
# имя файла — дата и время старта сессии). По умолчанию включено.
record_by_default = true
# Показывать панель «События» при старте.
show_events = false
# Восстанавливать вкладки и панели при следующем запуске.
restore_workspace = true
# Держать сессии в GNU screen, чтобы продолжать их после закрытия Blazar.
persistent_sessions = false
# Открывать окно развёрнутым на весь экран (не полноэкранный режим).
start_maximized = true
# Показывать сворачиваемую левую панель закладок и истории.
show_sidebar = false
# Показывать сворачиваемую правую панель информации о хосте.
show_host_info = false
# Где хранить пароли: auto (OS keyring через secret-tool, fallback secrets.toml),
# file (только secrets.toml 0600) или keyring.
secrets_backend = "auto"
# Оверлей подсветки shell-команд в терминале (работает и в SSH).
terminal_syntax_highlighting = true
# Универсальная подсветка вывода команд и логов (отдельно от команд).
output_syntax_highlighting = true
# Подтверждать многострочную вставку и вставку при широковещательном вводе.
paste_guard = true
# Таймаут одного скрипта при групповом прогоне, секунды.
script_timeout_secs = 60
# Уведомлять о завершении долгой команды в неактивной панели.
notify_on_finish = false
# Порог длительности для уведомления, секунды.
notify_on_finish_secs = 10
# Проверять обновления автоматически (ручная проверка остаётся доступной).
update_check_enabled = true
# Моноширинный шрифт терминала и редактора. Пусто — встроенный моноширинный.
terminal_font_family = ""
# Ремап горячих клавиш: действие = последовательность вида "Ctrl+Shift+T".
# Действия: new_tab, close_tab, next_tab, prev_tab, palette, dashboard,
# settings, manager, keys, sessions, export, broadcast, search, split_four.
key_bindings = {}
# Дашборд: период автообновления статусов, секунды.
dashboard_refresh_secs = 15
dashboard_show_latency = true
dashboard_show_sessions = true
dashboard_show_cpu = true
dashboard_show_ram = true
dashboard_show_memory = true

[theme]
# dracula | one-dark | nord | ubuntu | solarized-light | github-light
name = "dracula"

# --- Подключения ---------------------------------------------------------
# kind = "ssh"   -> запускает ssh (использует ~/.ssh/config, ключи и агента)
# kind = "local" -> запускает локальную оболочку
#
# Хуки профиля — shell-сниппеты, выполняемые НА ЭТОЙ МАШИНЕ:
#   pre_connect     до запуска; ненулевой код отменяет подключение
#   post_connect    после post_connect_delay_ms
#   pre_disconnect  перед завершением процесса при закрытии
#   post_disconnect после выхода процесса
#
# Переменные окружения в хуках:
#   BLAZAR_EVENT BLAZAR_SESSION_ID BLAZAR_PROFILE BLAZAR_KIND
#   BLAZAR_HOST BLAZAR_USER BLAZAR_PORT BLAZAR_RECORDING
#   BLAZAR_EXIT_CODE BLAZAR_DURATION_MS (post_disconnect)
#   BLAZAR_MATCH BLAZAR_LINE (скрипты триггеров)
#
# Команды on_connect вводятся в сессию после задержки.
# group — группа хоста для дашборда.
# auth = "key" | "password". При "password" пароль можно сохранить в
# ~/.config/blazar/secrets.toml (chmod 600): он не попадает в config.toml.

[[profiles]]
name = "Локальная оболочка"
kind = "local"

# [[profiles]]
# name = "prod"
# kind = "ssh"
# host = "my-server"
# user = "root"
# port = 22
# group = "production"
# auth = "key"        # или "password" — пароль хранится в secrets.toml
# identity = "~/.ssh/id_ed25519"
# extra_args = ["-J", "jump-host"]
# on_connect = ["cd /opt/app", "export PS1='\\u@\\h:\\w\\$ '"]
# on_connect_delay_ms = 1500
# record = true
#
# [profiles.hooks]
# pre_connect = "echo подключаюсь к $BLAZAR_HOST"
# post_connect = "notify-send 'Blazar' 'Подключено к $BLAZAR_HOST'"
# pre_disconnect = "echo закрываю $BLAZAR_PROFILE"
# post_disconnect = "echo \"$BLAZAR_PROFILE завершён с кодом $BLAZAR_EXIT_CODE за $BLAZAR_DURATION_MS мс\""

# --- Скрипты --------------------------------------------------------------
# Запускаются в выбранном терминале или в новой вкладке на хосте с дашборда.
#
# [[scripts]]
# name = "Проверка диска"
# description = "df и самые большие каталоги"
# command = "df -h; du -xh --max-depth=1 / 2>/dev/null | sort -h | tail"
#
# --- Макросы -------------------------------------------------------------
# Показываются в палитре команд (Ctrl+P). Каждая команда вводится с Enter.
# В raw используйте управляющие последовательности: \\xNN, \\n, \\r, \\t, \\e.
#
# [[macros]]
# name = "Проверка сервисов"
# description = "Сервисы и последние логи"
# commands = ["uptime", "docker ps", "journalctl -u app.service -n 50 --no-pager"]
# delay_ms = 300
# raw = ["\\x03"]

# --- Триггеры ------------------------------------------------------------
# Regex ищется в строках вывода. notify использует notify-send.
# script выполняется локально в отдельном потоке с BLAZAR_MATCH и BLAZAR_LINE.
#
# [[triggers]]
# name = "Ошибки"
# pattern = "(?i)\\b(error|panic|fatal)\\b"
# notify = true
# script = "printf '%s\\n' \"$BLAZAR_LINE\" >> /tmp/blazar-errors.log"
"#;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct AppConfig {
    pub general: General,
    pub theme: ThemeConfig,
    pub profiles: Vec<Profile>,
    pub groups: Vec<String>,
    pub scripts: Vec<ScriptConfig>,
    pub macros: Vec<MacroConfig>,
    pub triggers: Vec<TriggerConfig>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub shell: String,
    pub font_size: f32,
    /// Size of all proportional UI text (headings, labels, buttons).
    pub ui_font_size: f32,
    pub scrollback: usize,
    /// Maximum number of lines kept in a session recording.
    pub log_max_lines: usize,
    pub post_connect_delay_ms: u64,
    pub include_ssh_config: bool,
    /// Optional custom path to ssh_config. `None` means the legacy
    /// `include_ssh_config` flag decides; `Some("")` disables aliases.
    pub ssh_config_path: Option<String>,
    /// Auto-refresh interval of the dashboard, seconds.
    pub dashboard_refresh_secs: u64,
    pub dashboard_show_latency: bool,
    pub dashboard_show_sessions: bool,
    pub dashboard_show_cpu: bool,
    pub dashboard_show_ram: bool,
    pub dashboard_show_memory: bool,
    pub start_maximized: bool,
    /// Collapsible bookmark/history sidebar.
    pub show_sidebar: bool,
    /// Collapsible host-information sidebar.
    pub show_host_info: bool,
    /// Password storage: "auto" (OS keyring, fallback file), "file", or "keyring".
    pub secrets_backend: String,
    pub terminal_syntax_highlighting: bool,
    /// Universal highlighting of command output and logs.
    pub output_syntax_highlighting: bool,
    /// Confirm multi-line pastes and pastes while broadcast input is active.
    pub paste_guard: bool,
    /// Timeout of one script in a group run, seconds.
    pub script_timeout_secs: u64,
    /// Desktop notification when a long command finishes in an inactive pane.
    pub notify_on_finish: bool,
    pub notify_on_finish_secs: u64,
    /// Automatic update checks; manual check is always available.
    pub update_check_enabled: bool,
    /// Monospace family for terminals and the editor. Empty uses the bundle default.
    pub terminal_font_family: String,
    /// Optional key remapping: action name -> shortcut like "Ctrl+Shift+T".
    pub key_bindings: BTreeMap<String, String>,
    /// Write every session to a log file. On by default and can be disabled
    /// only explicitly in the settings.
    pub record_by_default: bool,
    pub show_events: bool,
    /// Restore tabs and panes from the previous window on launch.
    pub restore_workspace: bool,
    /// Wrap every pane in GNU screen so a session can be resumed later.
    pub persistent_sessions: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            shell: String::new(),
            font_size: 14.0,
            ui_font_size: 13.0,
            scrollback: 10_000,
            log_max_lines: 10_000,
            post_connect_delay_ms: 1200,
            include_ssh_config: true,
            ssh_config_path: None,
            dashboard_refresh_secs: 15,
            dashboard_show_latency: true,
            dashboard_show_sessions: true,
            dashboard_show_cpu: true,
            dashboard_show_ram: true,
            dashboard_show_memory: true,
            start_maximized: true,
            show_sidebar: false,
            show_host_info: false,
            secrets_backend: "auto".into(),
            terminal_syntax_highlighting: true,
            output_syntax_highlighting: true,
            paste_guard: true,
            script_timeout_secs: 60,
            notify_on_finish: false,
            notify_on_finish_secs: 10,
            update_check_enabled: true,
            terminal_font_family: String::new(),
            key_bindings: BTreeMap::new(),
            record_by_default: true,
            show_events: false,
            restore_workspace: true,
            persistent_sessions: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub name: String,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: "dracula".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileKind {
    Ssh,
    #[default]
    Local,
}

impl ProfileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProfileKind::Ssh => "ssh",
            ProfileKind::Local => "local",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    /// Key, ssh-agent or whatever `~/.ssh/config` selects.
    #[default]
    Key,
    /// Password authentication. The password is optional: if empty, ssh
    /// asks for it in the terminal.
    Password,
}

/// A custom command that can be run on one or several hosts from the dashboard.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScriptConfig {
    pub name: String,
    pub description: String,
    pub command: String,
    /// Show this script in the bottom quick-commands bar.
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Hooks {
    pub pre_connect: Option<String>,
    pub post_connect: Option<String>,
    pub pre_disconnect: Option<String>,
    pub post_disconnect: Option<String>,
}

impl Hooks {
    pub fn get(&self, event: &str) -> Option<&str> {
        let value = match event {
            "pre_connect" => self.pre_connect.as_deref(),
            "post_connect" => self.post_connect.as_deref(),
            "pre_disconnect" => self.pre_disconnect.as_deref(),
            "post_disconnect" => self.post_disconnect.as_deref(),
            _ => None,
        };
        value.map(str::trim).filter(|v| !v.is_empty())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Stable identifier used by workspace.json, saved_tabs.json and
    /// sessions.json. Missing in 0.2.x configs and generated on load.
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub kind: ProfileKind,
    /// SSH alias or hostname. Ignored for local profiles.
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity: Option<String>,
    pub extra_args: Vec<String>,
    /// Local shell override (defaults to [general].shell / $SHELL).
    pub shell: Option<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub hooks: Hooks,
    /// Commands typed into the session after post_connect_delay_ms.
    pub on_connect: Vec<String>,
    pub on_connect_delay_ms: Option<u64>,
    pub record: Option<bool>,
    /// Group name for the dashboard and the connection list.
    pub group: Option<String>,
    pub auth: AuthMode,
    /// Password for password authentication. Never written to config.toml:
    /// it is kept in secrets.toml (chmod 600) and merged on load.
    #[serde(skip)]
    pub password: Option<String>,
    /// Transient GNU screen session name used when a pane is resumed.
    #[serde(skip)]
    pub screen_session: Option<String>,
    pub color: Option<String>,
    pub tags: Vec<String>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "Локальная оболочка".into(),
            kind: ProfileKind::Local,
            host: String::new(),
            user: None,
            port: None,
            identity: None,
            extra_args: Vec::new(),
            shell: None,
            cwd: None,
            env: BTreeMap::new(),
            hooks: Hooks::default(),
            on_connect: Vec::new(),
            on_connect_delay_ms: None,
            record: None,
            group: None,
            auth: AuthMode::Key,
            password: None,
            screen_session: None,
            color: None,
            tags: Vec::new(),
        }
    }
}

impl Profile {
    pub fn local_default(general: &General) -> Self {
        Self {
            name: "Локальная оболочка".into(),
            shell: if general.shell.trim().is_empty() {
                None
            } else {
                Some(general.shell.clone())
            },
            ..Default::default()
        }
    }

    pub fn ssh_alias(alias: &str) -> Self {
        Self {
            name: alias.to_owned(),
            kind: ProfileKind::Ssh,
            host: alias.to_owned(),
            ..Default::default()
        }
    }

    pub fn subtitle(&self) -> String {
        match self.kind {
            ProfileKind::Ssh => {
                let mut s = String::new();
                if let Some(user) = self.user.as_deref().filter(|u| !u.is_empty()) {
                    s.push_str(user);
                    s.push('@');
                }
                s.push_str(&self.host);
                if let Some(port) = self.port {
                    s.push(':');
                    s.push_str(&port.to_string());
                }
                s
            }
            ProfileKind::Local => "локальная оболочка".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MacroConfig {
    pub name: String,
    pub description: String,
    pub commands: Vec<String>,
    pub raw: Vec<String>,
    pub delay_ms: u64,
}

impl Default for MacroConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            commands: Vec::new(),
            raw: Vec::new(),
            delay_ms: 250,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TriggerConfig {
    pub name: String,
    pub pattern: String,
    pub notify: bool,
    pub script: Option<String>,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            name: "триггер".into(),
            pattern: String::new(),
            notify: false,
            script: None,
        }
    }
}

/// Deterministic fallback id for configs written before profile ids existed.
fn derived_profile_id(profile: &Profile, salt: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(profile.name.as_bytes());
    hasher.update([0]);
    hasher.update(profile.kind.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(profile.host.as_bytes());
    hasher.update([0]);
    hasher.update(salt.to_string().as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("p-{hex}")
}

/// Fill missing profile ids and make sure ids are unique. Ids are stable for
/// existing profiles, so workspace/saved tabs/session history keep pointing
/// at the same connection after a rename.
pub fn ensure_profile_ids(cfg: &mut AppConfig) {
    let mut seen = std::collections::HashSet::new();
    for index in 0..cfg.profiles.len() {
        if !cfg.profiles[index].id.is_empty() && seen.insert(cfg.profiles[index].id.clone()) {
            continue;
        }
        let mut salt = 0usize;
        let candidate = loop {
            let candidate = derived_profile_id(&cfg.profiles[index], salt);
            if seen.insert(candidate.clone()) {
                break candidate;
            }
            salt += 1;
        };
        cfg.profiles[index].id = candidate;
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Create/ensure a directory is private to the current user. Only applies to
/// Blazar-owned directories: never call it for a directory chosen by the user.
pub fn harden_dir(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
}

/// Create a directory if it does not exist and make only a newly created
/// directory private. Existing user directories keep their permissions.
pub fn ensure_private_dir(path: &Path) -> std::io::Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(true)
}

/// Atomically write a private (0600) file: temp file is created with the
/// restrictive mode before any bytes are written, then renamed into place.
pub fn write_private_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all().ok();
    drop(file);
    std::fs::rename(&tmp, path)
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("BLAZAR_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("blazar");
    }
    home_dir()
        .map(|h| h.join(".config").join("blazar"))
        .unwrap_or_else(|| PathBuf::from(".blazar-config"))
}

pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("BLAZAR_DATA_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(dir).join("blazar");
    }
    home_dir()
        .map(|h| h.join(".local").join("share").join("blazar"))
        .unwrap_or_else(|| PathBuf::from(".blazar-data"))
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(input)
}

/// A configuration problem that must stay visible to the user. `blocking`
/// means the file could not be parsed and the UI must not overwrite it until
/// the user explicitly confirms working with defaults.
#[derive(Clone, Debug)]
pub struct ConfigIssue {
    pub path: PathBuf,
    pub message: String,
    pub backup: Option<PathBuf>,
    pub blocking: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ConfigLoadReport {
    pub cfg: AppConfig,
    pub issues: Vec<ConfigIssue>,
}

impl ConfigLoadReport {
    pub fn blocking_issue(&self) -> Option<&ConfigIssue> {
        self.issues.iter().find(|issue| issue.blocking)
    }
}

/// Copy a broken file aside with a timestamp before anything can overwrite it.
pub fn timestamped_backup(path: &Path, tag: &str) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let name = path.file_name()?.to_string_lossy().to_string();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let backup = path.with_file_name(format!("{name}.{tag}-{stamp}"));
    std::fs::copy(path, &backup).ok().map(|_| backup)
}

fn read_config_file(path: &Path, issues: &mut Vec<ConfigIssue>) -> Option<AppConfig> {
    match std::fs::read_to_string(path) {
        Ok(text) => match toml::from_str::<AppConfig>(&text) {
            Ok(cfg) => Some(cfg),
            Err(err) => {
                let backup = timestamped_backup(path, "broken");
                issues.push(ConfigIssue {
                    path: path.to_path_buf(),
                    message: format!(
                        "Ошибка разбора конфигурации {}: {err}\nФайл не будет перезаписан, пока вы не подтвердите работу с настройками по умолчанию.",
                        path.display()
                    ),
                    backup,
                    blocking: true,
                });
                None
            }
        },
        Err(err) => {
            let backup = timestamped_backup(path, "broken");
            issues.push(ConfigIssue {
                path: path.to_path_buf(),
                message: format!("Не удалось прочитать {}: {err}", path.display()),
                backup,
                blocking: true,
            });
            None
        }
    }
}

/// Load config and return a structured report. On a missing file the
/// annotated default config is written.
pub fn load_config_report(dir: &Path) -> ConfigLoadReport {
    let mut issues = Vec::new();
    let path = dir.join("config.toml");
    let cfg = if !path.exists() {
        if let Err(err) = std::fs::create_dir_all(dir) {
            issues.push(ConfigIssue {
                path: dir.to_path_buf(),
                message: format!("Не удалось создать {}: {err}", dir.display()),
                backup: None,
                blocking: false,
            });
        }
        if let Err(err) = std::fs::write(&path, DEFAULT_CONFIG_TOML) {
            issues.push(ConfigIssue {
                path: path.clone(),
                message: format!("Не удалось записать {}: {err}", path.display()),
                backup: None,
                blocking: false,
            });
        }
        match toml::from_str::<AppConfig>(DEFAULT_CONFIG_TOML) {
            Ok(cfg) => cfg,
            Err(err) => {
                issues.push(ConfigIssue {
                    path: path.clone(),
                    message: format!("Не удалось разобрать конфигурацию по умолчанию: {err}"),
                    backup: None,
                    blocking: true,
                });
                AppConfig::default()
            }
        }
    } else {
        read_config_file(&path, &mut issues).unwrap_or_default()
    };
    let mut cfg = cfg;
    let secret_issues = apply_secrets_report(&mut cfg, dir);
    issues.extend(secret_issues);
    ensure_profile_ids(&mut cfg);
    ConfigLoadReport { cfg, issues }
}

/// Backwards-compatible wrapper: load config and flatten issues to warnings.
pub fn load_config(dir: &Path) -> (AppConfig, Vec<String>) {
    let report = load_config_report(dir);
    let warnings = report
        .issues
        .iter()
        .map(|issue| issue.message.clone())
        .collect();
    (report.cfg, warnings)
}

fn keyring_available() -> bool {
    static CHECK: OnceLock<bool> = OnceLock::new();
    *CHECK.get_or_init(|| {
        std::process::Command::new("secret-tool")
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    })
}

fn backend_uses_keyring(general: &General) -> bool {
    !matches!(
        general.secrets_backend.trim().to_lowercase().as_str(),
        "file" | "secrets.toml" | "off" | "disabled"
    )
}

fn keyring_lookup(profile: &str) -> Option<String> {
    if !keyring_available() {
        return None;
    }
    let output = std::process::Command::new("secret-tool")
        .args(["lookup", "service", "blazar", "profile", profile])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let password = String::from_utf8_lossy(&output.stdout).to_string();
    if password.is_empty() {
        None
    } else {
        Some(password)
    }
}

fn keyring_store(profile: &str, password: &str) -> Result<(), String> {
    use std::io::Write as _;
    let mut child = std::process::Command::new("secret-tool")
        .args([
            "store",
            "--label",
            &format!("Blazar: {profile}"),
            "service",
            "blazar",
            "profile",
            profile,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|err| format!("не удалось запустить secret-tool: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(password.as_bytes());
    }
    let status = child
        .wait()
        .map_err(|err| format!("ошибка secret-tool: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("secret-tool не смог сохранить пароль".into())
    }
}

fn keyring_clear(profile: &str) {
    if !keyring_available() {
        return;
    }
    let _ = std::process::Command::new("secret-tool")
        .args(["clear", "service", "blazar", "profile", profile])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

const SECRETS_FILE: &str = "secrets.toml";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SecretsFile {
    passwords: BTreeMap<String, String>,
}

/// Merge passwords from `secrets.toml` into profiles by name.
fn apply_secrets_report(cfg: &mut AppConfig, dir: &Path) -> Vec<ConfigIssue> {
    let mut issues = Vec::new();
    if backend_uses_keyring(&cfg.general) {
        if keyring_available() {
            for profile in &mut cfg.profiles {
                if let Some(password) = keyring_lookup(&profile.name) {
                    profile.password = Some(password);
                }
            }
        } else if cfg
            .general
            .secrets_backend
            .trim()
            .eq_ignore_ascii_case("keyring")
        {
            issues.push(ConfigIssue {
                path: dir.join(SECRETS_FILE),
                message:
                    "secret-tool (libsecret) не найден: пароли будут читаться из secrets.toml."
                        .into(),
                backup: None,
                blocking: false,
            });
        }
    }
    let path = dir.join(SECRETS_FILE);
    if !path.exists() {
        return issues;
    }
    match std::fs::read_to_string(&path)
        .map_err(|err| format!("Не удалось прочитать {}: {err}", path.display()))
        .and_then(|text| {
            toml::from_str::<SecretsFile>(&text)
                .map_err(|err| format!("Ошибка разбора {}: {err}", path.display()))
        }) {
        Ok(secrets) => {
            for profile in &mut cfg.profiles {
                if profile.password.is_some() {
                    continue;
                }
                if let Some(password) = secrets.passwords.get(&profile.name) {
                    profile.password = Some(password.clone());
                }
            }
        }
        Err(message) => {
            let backup = timestamped_backup(&path, "broken");
            issues.push(ConfigIssue {
                path,
                message,
                backup,
                blocking: true,
            });
        }
    }
    issues
}

fn write_secrets(dir: &Path, cfg: &AppConfig) -> Result<(), String> {
    let use_keyring = backend_uses_keyring(&cfg.general) && keyring_available();
    let mut secrets = SecretsFile::default();
    for profile in &cfg.profiles {
        if use_keyring
            && (profile.auth != AuthMode::Password
                || profile
                    .password
                    .as_deref()
                    .is_none_or(|value| value.is_empty()))
        {
            keyring_clear(&profile.name);
        }
        if profile.auth != AuthMode::Password {
            continue;
        }
        let Some(password) = profile.password.as_ref().filter(|value| !value.is_empty()) else {
            continue;
        };
        if use_keyring && keyring_store(&profile.name, password).is_ok() {
            continue;
        }
        secrets
            .passwords
            .insert(profile.name.clone(), password.clone());
    }
    let path = dir.join(SECRETS_FILE);
    let tmp = dir.join("secrets.toml.tmp");
    let text = toml::to_string_pretty(&secrets)
        .map_err(|err| format!("Не удалось сериализовать секреты: {err}"))?;
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Create the temporary file with 0600 from the very first byte, so
        // passwords are never readable by other users even for a moment.
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|err| format!("Не удалось записать {}: {err}", tmp.display()))?;
    use std::io::Write as _;
    file.write_all(text.as_bytes())
        .map_err(|err| format!("Не удалось записать {}: {err}", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, &path)
        .map_err(|err| format!("Не удалось заменить {}: {err}", path.display()))?;
    Ok(())
}

/// Modification time of config.toml, used to detect edits from another window.
pub fn config_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(dir.join("config.toml"))
        .and_then(|meta| meta.modified())
        .ok()
}

/// Result of a guarded config save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    /// The file changed on disk since it was loaded; nothing was written.
    Conflict,
}

/// Write the whole config back to `dir/config.toml`, keeping one backup.
/// UI edits rewrite the file without the original comments.
pub fn save_config(dir: &Path, cfg: &AppConfig) -> Result<(), String> {
    save_config_inner(dir, cfg)
}

/// Save only if config.toml still has the modification time observed when it
/// was loaded/last saved. Prevents two Blazar windows from silently
/// overwriting each other's edits.
pub fn save_config_checked(
    dir: &Path,
    cfg: &AppConfig,
    expected_mtime: Option<std::time::SystemTime>,
) -> Result<SaveOutcome, String> {
    if expected_mtime.is_some() && config_mtime(dir) != expected_mtime {
        return Ok(SaveOutcome::Conflict);
    }
    save_config_inner(dir, cfg)?;
    Ok(SaveOutcome::Saved)
}

fn save_config_inner(dir: &Path, cfg: &AppConfig) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|err| format!("Не удалось создать {}: {err}", dir.display()))?;
    let path = dir.join("config.toml");
    if path.exists() {
        let backup = dir.join("config.toml.bak");
        std::fs::copy(&path, &backup).map_err(|err| {
            format!(
                "Не удалось сделать резервную копию {}: {err}",
                backup.display()
            )
        })?;
    }
    let text = toml::to_string_pretty(cfg)
        .map_err(|err| format!("Не удалось сериализовать конфигурацию: {err}"))?;
    let tmp = dir.join("config.toml.tmp");
    std::fs::write(&tmp, text)
        .map_err(|err| format!("Не удалось записать {}: {err}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .map_err(|err| format!("Не удалось заменить {}: {err}", path.display()))?;
    write_secrets(dir, cfg)?;
    Ok(())
}

/// Effective path to ssh_config for the requested general settings.
pub fn effective_ssh_config_path(general: &General) -> Option<PathBuf> {
    if let Some(path) = general.ssh_config_path.as_deref() {
        let path = path.trim();
        if path.is_empty() {
            return None;
        }
        return Some(expand_tilde(path));
    }
    if general.include_ssh_config {
        home_dir().map(|home| home.join(".ssh").join("config"))
    } else {
        None
    }
}

pub fn ssh_config_aliases_from(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_ssh_config(&text)
}

/// Parse host aliases from ssh_config text.
pub fn parse_ssh_config(text: &str) -> Vec<String> {
    let mut aliases = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        for alias in parts {
            let alias = alias.trim_matches('"').trim_matches('\'');
            if alias.is_empty()
                || alias.contains('*')
                || alias.contains('?')
                || alias.starts_with('!')
            {
                continue;
            }
            if !aliases.iter().any(|a: &String| a == alias) {
                aliases.push(alias.to_owned());
            }
        }
    }
    aliases
}

/// Remove profile fields that would prevent running a plain ssh alias.
pub fn selectable_profiles(cfg: &AppConfig) -> Vec<Profile> {
    let mut profiles = cfg.profiles.clone();
    if !profiles.iter().any(|p| p.kind == ProfileKind::Local) {
        profiles.insert(0, Profile::local_default(&cfg.general));
    }
    let mut cfg_for_ids = AppConfig {
        profiles: profiles.clone(),
        ..Default::default()
    };
    ensure_profile_ids(&mut cfg_for_ids);
    profiles = cfg_for_ids.profiles;
    if let Some(path) = effective_ssh_config_path(&cfg.general) {
        for alias in ssh_config_aliases_from(&path) {
            let exists = profiles
                .iter()
                .any(|p| p.kind == ProfileKind::Ssh && p.host == alias);
            if !exists {
                profiles.push(Profile::ssh_alias(&alias));
            }
        }
    }
    profiles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid_and_has_local_profile() {
        let cfg: AppConfig =
            toml::from_str(DEFAULT_CONFIG_TOML).expect("default config must parse");
        assert!(cfg.profiles.iter().any(|p| p.kind == ProfileKind::Local));
        assert!(cfg.general.record_by_default);
        assert!(cfg.general.scrollback > 0);
    }

    #[test]
    fn example_config_parses() {
        let cfg: AppConfig = toml::from_str(include_str!("../examples/config.toml"))
            .expect("example config must parse");
        assert_eq!(cfg.profiles.len(), 2);
        assert!(cfg.profiles[1].hooks.get("pre_connect").is_some());
        assert_eq!(cfg.macros.len(), 1);
        assert_eq!(cfg.macros[0].raw, vec!["\\x03"]);
        assert_eq!(cfg.triggers.len(), 1);
        assert!(cfg.triggers[0].notify);
    }

    #[test]
    fn example_automation_parses() {
        let cfg: AppConfig = toml::from_str(include_str!("../examples/automation.toml"))
            .expect("automation example must parse");
        assert!(cfg.profiles.len() >= 3);
        assert!(cfg.profiles[0].hooks.get("pre_connect").is_some());
        assert_eq!(cfg.scripts.len(), 2);
        assert_eq!(cfg.macros.len(), 2);
        assert_eq!(cfg.triggers.len(), 2);
    }

    #[test]
    fn parses_profile_hooks_macros_and_triggers() {
        let text = r#"
            [[profiles]]
            name = "Prod"
            kind = "ssh"
            host = "prod"
            user = "root"
            port = 2222
            on_connect = ["cd /opt/app"]
            [profiles.hooks]
            pre_connect = "echo pre"
            post_disconnect = "echo done $BLAZAR_EXIT_CODE"

            [[macros]]
            name = "Health"
            commands = ["uptime"]
            raw = ["\\x03"]
            delay_ms = 500

            [[triggers]]
            name = "Errors"
            pattern = "(?i)error"
            notify = true
            script = "echo $BLAZAR_LINE >> /tmp/errors"
        "#;
        let cfg: AppConfig = toml::from_str(text).expect("config must parse");
        assert_eq!(cfg.profiles.len(), 1);
        let profile = &cfg.profiles[0];
        assert_eq!(profile.kind, ProfileKind::Ssh);
        assert_eq!(profile.port, Some(2222));
        assert_eq!(profile.on_connect, vec!["cd /opt/app"]);
        assert_eq!(profile.hooks.get("pre_connect"), Some("echo pre"));
        assert_eq!(
            profile.hooks.get("post_disconnect"),
            Some("echo done $BLAZAR_EXIT_CODE")
        );
        assert_eq!(cfg.macros.len(), 1);
        assert_eq!(cfg.macros[0].delay_ms, 500);
        assert_eq!(cfg.macros[0].raw, vec!["\\x03"]);
        assert_eq!(cfg.triggers.len(), 1);
        assert!(cfg.triggers[0].notify);
    }

    #[test]
    fn parses_ssh_config_aliases() {
        let aliases = parse_ssh_config(
            r#"
            # comment
            Host alpha beta
            HostName example.com
            Host *.example.com
            Host !nope
            Host "quoted"
            Host gamma
            Host alpha
            Host delta # inline comment
            "#,
        );
        assert_eq!(aliases, vec!["alpha", "beta", "quoted", "gamma", "delta"]);
    }

    #[test]
    fn adds_local_profile_when_missing() {
        let cfg = AppConfig {
            general: General {
                include_ssh_config: false,
                ..Default::default()
            },
            profiles: vec![Profile {
                name: "Remote".into(),
                kind: ProfileKind::Ssh,
                host: "remote".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let profiles = selectable_profiles(&cfg);
        assert_eq!(profiles[0].kind, ProfileKind::Local);
        assert_eq!(profiles[1].name, "Remote");
    }

    #[test]
    fn ssh_config_path_controls_alias_import() {
        let mut general = General::default();
        assert!(effective_ssh_config_path(&general).is_some());
        general.ssh_config_path = Some(String::new());
        assert!(effective_ssh_config_path(&general).is_none());
        general.ssh_config_path = Some("~/custom/ssh_config".into());
        let path = effective_ssh_config_path(&general).unwrap();
        assert!(path.ends_with("custom/ssh_config"));
        assert!(!path.to_string_lossy().starts_with('~'));
    }

    #[test]
    fn tilde_expands() {
        let expanded = expand_tilde("~/x");
        assert!(expanded.ends_with("x"));
        assert!(!expanded.to_string_lossy().starts_with('~'));
    }

    #[test]
    fn broken_config_is_backed_up_and_reported() {
        let dir = std::env::temp_dir().join(format!(
            "blazar-broken-config-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), "profiles = [ this is not toml").unwrap();
        let report = load_config_report(&dir);
        assert!(report.blocking_issue().is_some());
        assert!(!report.issues.is_empty());
        let backup = report.issues[0].backup.clone().expect("broken file backup");
        assert!(backup.exists(), "timestamped backup must exist");
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            "profiles = [ this is not toml"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_ids_are_stable_unique_and_filled() {
        let mut cfg = AppConfig {
            profiles: vec![
                Profile {
                    name: "prod".into(),
                    kind: ProfileKind::Ssh,
                    host: "prod".into(),
                    ..Default::default()
                },
                Profile {
                    name: "prod".into(),
                    kind: ProfileKind::Ssh,
                    host: "prod".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        ensure_profile_ids(&mut cfg);
        let first = cfg.profiles[0].id.clone();
        assert!(!first.is_empty());
        assert_ne!(cfg.profiles[0].id, cfg.profiles[1].id);
        ensure_profile_ids(&mut cfg);
        assert_eq!(cfg.profiles[0].id, first);
        let renamed = cfg.profiles[0].clone();
        let mut cfg2 = AppConfig {
            profiles: vec![renamed],
            ..Default::default()
        };
        ensure_profile_ids(&mut cfg2);
        assert_eq!(cfg2.profiles[0].id, first);
    }

    #[test]
    fn save_conflict_does_not_overwrite_another_writer() {
        let dir = std::env::temp_dir().join(format!(
            "blazar-conflict-test-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = AppConfig::default();
        save_config(&dir, &cfg).unwrap();
        let observed = config_mtime(&dir);
        // Another window changes the file.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut other = cfg.clone();
        other.theme.name = "nord".into();
        save_config(&dir, &other).unwrap();
        let outcome = save_config_checked(&dir, &cfg, observed).unwrap();
        assert_eq!(outcome, SaveOutcome::Conflict);
        let (loaded, _) = load_config(&dir);
        assert_eq!(loaded.theme.name, "nord");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saves_and_reloads_config() {
        let dir = std::env::temp_dir().join(format!(
            "blazar-config-test-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = AppConfig {
            profiles: vec![Profile {
                name: "prod".into(),
                kind: ProfileKind::Ssh,
                host: "prod".into(),
                hooks: Hooks {
                    pre_connect: Some("echo pre".into()),
                    ..Default::default()
                },
                ..Default::default()
            }],
            macros: vec![MacroConfig {
                name: "m".into(),
                commands: vec!["uptime".into()],
                ..Default::default()
            }],
            triggers: vec![TriggerConfig {
                name: "t".into(),
                pattern: "error".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        save_config(&dir, &cfg).unwrap();
        assert!(!dir.join("config.toml.bak").exists());
        save_config(&dir, &cfg).unwrap();
        assert!(dir.join("config.toml.bak").exists());
        let (loaded, warnings) = load_config(&dir);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(loaded.profiles.len(), 1);
        assert_eq!(
            loaded.profiles[0].hooks.get("pre_connect"),
            Some("echo pre")
        );
        assert_eq!(loaded.macros.len(), 1);
        assert_eq!(loaded.triggers.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod secret_tests {
    use super::*;

    #[test]
    fn passwords_stay_out_of_config_and_are_private() {
        let dir = std::env::temp_dir().join(format!(
            "blazar-secret-test-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = AppConfig {
            profiles: vec![Profile {
                name: "prod".into(),
                kind: ProfileKind::Ssh,
                host: "prod".into(),
                auth: AuthMode::Password,
                password: Some("s3cret".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        save_config(&dir, &cfg).unwrap();
        let config_text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(!config_text.contains("s3cret"));
        assert!(config_text.contains("auth = \"password\""));
        let secrets_text = std::fs::read_to_string(dir.join("secrets.toml")).unwrap();
        assert!(secrets_text.contains("s3cret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("secrets.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let (loaded, warnings) = load_config(&dir);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(loaded.profiles[0].password.as_deref(), Some("s3cret"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
