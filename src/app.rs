//! Blazar application shell: menu, tabs, panes, palette, events, evidence export.

use crate::config::{
    self, AppConfig, AuthMode, ConfigIssue, Hooks, MacroConfig, Profile, ProfileKind, SaveOutcome,
    ScriptConfig,
};
use crate::design::{self, Palette};
use crate::editor;
use crate::events::{EventLog, Level, Runtime};
use crate::evidence::EvidenceMark;
use crate::import;
use crate::keys::{self, GenerateKeyRequest, SshKeyInfo};
use crate::metrics::{self, HostMetrics};
use crate::script::decode_escapes;
use crate::session::{EvidenceEntry, Session, SessionStatus};
use crate::sftp::{self, Entry as SftpEntry, SftpEvent};
use crate::terminal::{TermAction, TermSearch, Theme, show_terminal};
use crate::trigger::{CompiledTrigger, compile_triggers};
use crate::update::{self, InstallEvent, StagedUpdate, UpdateCheck, UpdateService};
use chrono::Local;
use eframe::egui;
use egui::{
    Align, Align2, Key, KeyboardShortcut, Layout as EguiLayout, Modifiers, RichText,
    ViewportCommand,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

struct Tab {
    id: u64,
    /// Cached automatic title (host names joined by " / ").
    title: String,
    /// Name set by the user via the tab context menu. When present it fully
    /// replaces the automatic title.
    custom_title: Option<String>,
    layout: Layout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum SplitDir {
    /// Panes side by side (the divider is vertical).
    Horizontal,
    /// Panes stacked (the divider is horizontal).
    Vertical,
}

/// A binary split tree. Leaves are session ids.
impl SplitDir {
    fn as_str(self) -> &'static str {
        match self {
            Self::Horizontal => "вправо",
            Self::Vertical => "вниз",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Layout {
    Leaf(u64),
    Split {
        dir: SplitDir,
        ratio: f32,
        first: Box<Layout>,
        second: Box<Layout>,
    },
}

impl Layout {
    fn leaf(id: u64) -> Self {
        Self::Leaf(id)
    }

    fn leaves(&self, out: &mut Vec<u64>) {
        match self {
            Self::Leaf(id) => out.push(*id),
            Self::Split { first, second, .. } => {
                first.leaves(out);
                second.leaves(out);
            }
        }
    }

    fn leaf_count(&self) -> usize {
        let mut leaves = Vec::new();
        self.leaves(&mut leaves);
        leaves.len()
    }

    fn first_leaf(&self) -> Option<u64> {
        let mut leaves = Vec::new();
        self.leaves(&mut leaves);
        leaves.first().copied()
    }

    fn contains(&self, id: u64) -> bool {
        let mut leaves = Vec::new();
        self.leaves(&mut leaves);
        leaves.contains(&id)
    }

    fn map_leaf(&mut self, target: u64, replacement: u64) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                *id = replacement;
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.map_leaf(target, replacement) || second.map_leaf(target, replacement)
            }
        }
    }

    fn replace(&mut self, old: u64, new: u64) -> bool {
        self.map_leaf(old, new)
    }

    fn swap(&mut self, a: u64, b: u64) {
        if a == b {
            return;
        }
        let sentinel = u64::MAX;
        if self.map_leaf(a, sentinel) {
            self.map_leaf(b, a);
            self.map_leaf(sentinel, b);
        }
    }

    fn split_leaf(&mut self, target: u64, new_id: u64, dir: SplitDir, before: bool) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                let old = std::mem::replace(self, Self::Leaf(0));
                let (first, second) = if before {
                    (Self::leaf(new_id), old)
                } else {
                    (old, Self::leaf(new_id))
                };
                *self = Self::Split {
                    dir,
                    ratio: 0.5,
                    first: Box::new(first),
                    second: Box::new(second),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.split_leaf(target, new_id, dir, before)
                    || second.split_leaf(target, new_id, dir, before)
            }
        }
    }

    fn remove_leaf(self, id: u64) -> (Option<Self>, bool) {
        match self {
            Self::Leaf(leaf) if leaf == id => (None, true),
            Self::Leaf(leaf) => (Some(Self::Leaf(leaf)), false),
            Self::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let (first, removed_first) = first.remove_leaf(id);
                let (second, removed_second) = second.remove_leaf(id);
                if !removed_first && !removed_second {
                    return (
                        Some(Self::Split {
                            dir,
                            ratio,
                            first: Box::new(first.expect("leaf is present")),
                            second: Box::new(second.expect("leaf is present")),
                        }),
                        false,
                    );
                }
                let collapsed = match (first, second) {
                    (Some(first), Some(second)) => Some(Self::Split {
                        dir,
                        ratio,
                        first: Box::new(first),
                        second: Box::new(second),
                    }),
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                };
                (collapsed, true)
            }
        }
    }

    fn set_ratio_at(&mut self, path: &[bool], value: f32) -> bool {
        match (self, path.split_first()) {
            (Self::Split { ratio, .. }, None) => {
                *ratio = value.clamp(0.08, 0.92);
                true
            }
            (Self::Split { first, .. }, Some((false, rest))) => first.set_ratio_at(rest, value),
            (Self::Split { second, .. }, Some((true, rest))) => second.set_ratio_at(rest, value),
            _ => false,
        }
    }

    /// 2×2 grid from four existing leaves in reading order.
    fn grid_four(leaves: [u64; 4]) -> Self {
        let [a, b, c, d] = leaves;
        Self::Split {
            dir: SplitDir::Vertical,
            ratio: 0.5,
            first: Box::new(Self::Split {
                dir: SplitDir::Horizontal,
                ratio: 0.5,
                first: Box::new(Self::leaf(a)),
                second: Box::new(Self::leaf(b)),
            }),
            second: Box::new(Self::Split {
                dir: SplitDir::Horizontal,
                ratio: 0.5,
                first: Box::new(Self::leaf(c)),
                second: Box::new(Self::leaf(d)),
            }),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct WorkspaceSnapshot {
    version: u32,
    tabs: Vec<WorkspaceTab>,
}

#[derive(Clone, Serialize, Deserialize)]
struct WorkspaceTab {
    title: String,
    #[serde(default)]
    custom_title: Option<String>,
    layout: WorkspaceLayout,
}

#[derive(Clone, Serialize, Deserialize)]
enum WorkspaceLayout {
    Leaf {
        profile: String,
        /// Stable profile id (0.3.0+). Older files only have the name.
        #[serde(default)]
        profile_id: Option<String>,
        screen: Option<String>,
    },
    Split {
        dir: SplitDir,
        ratio: f32,
        first: Box<WorkspaceLayout>,
        second: Box<WorkspaceLayout>,
    },
}

impl WorkspaceLayout {
    fn from_layout(layout: &Layout, sessions: &HashMap<u64, Session>) -> Self {
        match layout {
            Layout::Leaf(id) => {
                let (profile, profile_id, screen) = sessions
                    .get(id)
                    .map(|session| {
                        (
                            session.profile_name.clone(),
                            (!session.profile.id.is_empty()).then(|| session.profile.id.clone()),
                            session.screen_name.clone(),
                        )
                    })
                    .unwrap_or_else(|| (String::new(), None, None));
                Self::Leaf {
                    profile,
                    profile_id,
                    screen,
                }
            }
            Layout::Split {
                dir,
                ratio,
                first,
                second,
            } => Self::Split {
                dir: *dir,
                ratio: *ratio,
                first: Box::new(Self::from_layout(first, sessions)),
                second: Box::new(Self::from_layout(second, sessions)),
            },
        }
    }
}

#[derive(Clone)]
struct PaneGeometry {
    session_id: u64,
    rect: egui::Rect,
}

#[derive(Clone)]
struct DividerGeometry {
    path: Vec<bool>,
    dir: SplitDir,
    rect: egui::Rect,
    container: egui::Rect,
}

fn collect_panes(layout: &Layout, rect: egui::Rect, gap: f32, panes: &mut Vec<PaneGeometry>) {
    match layout {
        Layout::Leaf(session_id) => panes.push(PaneGeometry {
            session_id: *session_id,
            rect,
        }),
        Layout::Split {
            dir,
            ratio,
            first,
            second,
        } => {
            let ratio = ratio.clamp(0.08, 0.92);
            match dir {
                SplitDir::Horizontal => {
                    let usable = (rect.width() - gap).max(1.0);
                    let first_width = usable * ratio;
                    let first_rect =
                        egui::Rect::from_min_size(rect.min, egui::vec2(first_width, rect.height()));
                    let second_rect = egui::Rect::from_min_size(
                        egui::pos2(rect.min.x + first_width + gap, rect.min.y),
                        egui::vec2(usable - first_width, rect.height()),
                    );
                    collect_panes(first, first_rect, gap, panes);
                    collect_panes(second, second_rect, gap, panes);
                }
                SplitDir::Vertical => {
                    let usable = (rect.height() - gap).max(1.0);
                    let first_height = usable * ratio;
                    let first_rect =
                        egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), first_height));
                    let second_rect = egui::Rect::from_min_size(
                        egui::pos2(rect.min.x, rect.min.y + first_height + gap),
                        egui::vec2(rect.width(), usable - first_height),
                    );
                    collect_panes(first, first_rect, gap, panes);
                    collect_panes(second, second_rect, gap, panes);
                }
            }
        }
    }
}

/// Adds the path prefix recursively; divider geometry starts with an empty
/// path, so child splits need their own prefix. This wrapper fills it in.
fn collect_dividers_paths(layout: &Layout, rect: egui::Rect, gap: f32) -> Vec<DividerGeometry> {
    fn walk(
        layout: &Layout,
        rect: egui::Rect,
        gap: f32,
        path: &mut Vec<bool>,
        out: &mut Vec<DividerGeometry>,
    ) {
        let Layout::Split {
            dir,
            ratio,
            first,
            second,
        } = layout
        else {
            return;
        };
        let ratio = ratio.clamp(0.08, 0.92);
        let (first_rect, second_rect, divider_rect) = match dir {
            SplitDir::Horizontal => {
                let usable = (rect.width() - gap).max(1.0);
                let first_width = usable * ratio;
                (
                    egui::Rect::from_min_size(rect.min, egui::vec2(first_width, rect.height())),
                    egui::Rect::from_min_size(
                        egui::pos2(rect.min.x + first_width + gap, rect.min.y),
                        egui::vec2(usable - first_width, rect.height()),
                    ),
                    egui::Rect::from_min_size(
                        egui::pos2(rect.min.x + first_width, rect.min.y),
                        egui::vec2(gap, rect.height()),
                    ),
                )
            }
            SplitDir::Vertical => {
                let usable = (rect.height() - gap).max(1.0);
                let first_height = usable * ratio;
                (
                    egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), first_height)),
                    egui::Rect::from_min_size(
                        egui::pos2(rect.min.x, rect.min.y + first_height + gap),
                        egui::vec2(rect.width(), usable - first_height),
                    ),
                    egui::Rect::from_min_size(
                        egui::pos2(rect.min.x, rect.min.y + first_height),
                        egui::vec2(rect.width(), gap),
                    ),
                )
            }
        };
        out.push(DividerGeometry {
            path: path.clone(),
            dir: *dir,
            rect: divider_rect,
            container: rect,
        });
        path.push(false);
        walk(first, first_rect, gap, path, out);
        path.pop();
        path.push(true);
        walk(second, second_rect, gap, path, out);
        path.pop();
    }
    let mut out = Vec::new();
    let mut path = Vec::new();
    walk(layout, rect, gap, &mut path, &mut out);
    out
}

#[derive(Clone)]
enum Cmd {
    NewTab(usize),
    NewPaneActive(usize),
    SplitPane {
        target: Option<u64>,
        profile: usize,
        dir: SplitDir,
    },
    SwitchPaneProfile {
        session_id: u64,
        profile: usize,
    },
    CloseActiveTab,
    CloseActivePane,
    ClosePane(u64),
    CloseTab(u64),
    SelectTab(u64),
    RenameTab(u64),
    MoveTab {
        tab_id: u64,
        offset: i32,
    },
    ResetTabTitle(u64),
    SaveTab(u64),
    SaveUnsavedSession(u64),
    FocusSession(u64),
    ToggleBroadcast,
    ToggleEvents,
    ToggleSidebar,
    ToggleHostInfo,
    RunQuickScript(usize),
    OpenPalette,
    OpenExport,
    OpenMarkMoment,
    OpenImportProfiles,
    OpenSftp {
        profile: Option<String>,
    },
    OpenManager(ManagerTab),
    OpenScripts,
    OpenQuickConnect,
    OpenDashboard,
    OpenSessions,
    OpenRecording(PathBuf),
    OpenSettings(SettingsTab),
    SplitFour,
    TwoTopOneBottom,
    NewWindow,
    ToggleTheme,
    ClearEvents,
    Export(String),
    RunMacro(usize),
    RunScripts {
        hosts: Vec<String>,
        scripts: Vec<usize>,
    },
    Quit,
}

struct PaletteItem {
    label: String,
    detail: String,
    cmd: Cmd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManagerTab {
    Connections,
    Keys,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsTab {
    General,
    Terminal,
    Dashboard,
    Updates,
    Hotkeys,
}

#[derive(Clone, Debug)]
enum UpdateDownloadState {
    Downloading(String),
    Ready(StagedUpdate),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeployMode {
    Queue,
    Tabs,
    Copy,
}

#[derive(Clone, Debug)]
enum ProbeState {
    Unknown,
    Checking,
    Online { latency_ms: u32 },
    Offline(String),
}

impl ProbeState {
    fn label(&self) -> String {
        match self {
            Self::Unknown => "не проверялся".to_owned(),
            Self::Checking => "проверка…".to_owned(),
            Self::Online { latency_ms } => format!("TCP доступен · {latency_ms} мс"),
            Self::Offline(reason) => format!("TCP недоступен · {reason}"),
        }
    }
}

#[derive(Clone, Debug)]
struct HostProbe {
    state: ProbeState,
    checked_at: Option<String>,
    metrics: Option<HostMetrics>,
    metrics_error: Option<String>,
}

impl Default for HostProbe {
    fn default() -> Self {
        Self {
            state: ProbeState::Unknown,
            checked_at: None,
            metrics: None,
            metrics_error: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DashboardFilter {
    All,
    Online,
    Offline,
    WithSessions,
    Grouped,
}

impl DashboardFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "Все",
            Self::Online => "TCP доступен",
            Self::Offline => "TCP недоступен",
            Self::WithSessions => "С сессиями",
            Self::Grouped => "В группах",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedTab {
    id: u64,
    name: String,
    saved_at: String,
    layout: WorkspaceLayout,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct QuickConnect {
    host: String,
    user: String,
    port: String,
    name: String,
}

enum DashboardAction {
    OpenHost(String),
    RunScripts {
        hosts: Vec<String>,
        scripts: Vec<usize>,
    },
    Probe(String),
    OpenScripts,
    OpenManager,
    OpenSessions,
    OpenSavedTab(u64),
    DeleteSavedTab(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordChoice {
    Default,
    On,
    Off,
}

impl RecordChoice {
    fn from_option(value: Option<bool>) -> Self {
        match value {
            None => Self::Default,
            Some(true) => Self::On,
            Some(false) => Self::Off,
        }
    }

    fn to_option(self) -> Option<bool> {
        match self {
            Self::Default => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Default => "Как в настройках",
            Self::On => "Записывать",
            Self::Off => "Не записывать",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct HookForm {
    pre_connect: String,
    post_connect: String,
    pre_disconnect: String,
    post_disconnect: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HostForm {
    name: String,
    kind: ProfileKind,
    host: String,
    user: String,
    port: String,
    identity: String,
    extra_args: String,
    shell: String,
    cwd: String,
    on_connect: String,
    on_connect_delay_ms: String,
    record: RecordChoice,
    group: String,
    auth: AuthMode,
    password: String,
    hooks: HookForm,
}

impl HostForm {
    fn from_profile(profile: &Profile) -> Self {
        Self {
            name: profile.name.clone(),
            kind: profile.kind,
            host: profile.host.clone(),
            user: profile.user.clone().unwrap_or_default(),
            port: profile
                .port
                .map(|port| port.to_string())
                .unwrap_or_default(),
            identity: profile.identity.clone().unwrap_or_default(),
            extra_args: profile.extra_args.join("\n"),
            shell: profile.shell.clone().unwrap_or_default(),
            cwd: profile.cwd.clone().unwrap_or_default(),
            on_connect: profile.on_connect.join("\n"),
            on_connect_delay_ms: profile
                .on_connect_delay_ms
                .map(|delay| delay.to_string())
                .unwrap_or_default(),
            record: RecordChoice::from_option(profile.record),
            group: profile.group.clone().unwrap_or_default(),
            auth: profile.auth,
            password: profile.password.clone().unwrap_or_default(),
            hooks: HookForm {
                pre_connect: profile.hooks.pre_connect.clone().unwrap_or_default(),
                post_connect: profile.hooks.post_connect.clone().unwrap_or_default(),
                pre_disconnect: profile.hooks.pre_disconnect.clone().unwrap_or_default(),
                post_disconnect: profile.hooks.post_disconnect.clone().unwrap_or_default(),
            },
        }
    }

    fn to_profile(&self, base: &Profile) -> Result<Profile, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Укажите название подключения.".into());
        }
        let host = self.host.trim();
        if self.kind == ProfileKind::Ssh {
            if host.is_empty() {
                return Err("Укажите хост или алиас из ~/.ssh/config.".into());
            }
            if host.starts_with('-') || host.chars().any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return Err(
                    "Хост не должен начинаться с дефиса и содержать пробелы/управляющие символы."
                        .into(),
                );
            }
        }
        if self
            .user
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err("Пользователь не должен содержать пробелы и управляющие символы.".into());
        }
        let port = if self.port.trim().is_empty() {
            None
        } else {
            let port = self
                .port
                .trim()
                .parse::<u16>()
                .map_err(|_| "Порт должен быть числом от 1 до 65535.".to_string())?;
            if port == 0 {
                return Err("Порт должен быть от 1 до 65535.".into());
            }
            Some(port)
        };
        let delay = if self.on_connect_delay_ms.trim().is_empty() {
            None
        } else {
            Some(
                self.on_connect_delay_ms
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| "Задержка должна быть целым числом миллисекунд.".to_string())?,
            )
        };
        let lines = |text: &str| -> Vec<String> {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let hook = |text: &str| -> Option<String> {
            if text.trim().is_empty() {
                None
            } else {
                Some(text.trim_end().to_owned())
            }
        };
        let mut profile = base.clone();
        profile.name = name.to_owned();
        profile.kind = self.kind;
        profile.host = host.to_owned();
        profile.user = non_empty(&self.user);
        profile.port = port;
        profile.identity = non_empty(&self.identity);
        profile.extra_args = lines(&self.extra_args);
        profile.shell = non_empty(&self.shell);
        profile.cwd = non_empty(&self.cwd);
        profile.on_connect = lines(&self.on_connect);
        profile.on_connect_delay_ms = delay;
        profile.record = self.record.to_option();
        profile.group = non_empty(&self.group);
        profile.auth = self.auth;
        profile.password = if self.auth == AuthMode::Password {
            non_empty(&self.password)
        } else {
            None
        };
        profile.hooks = Hooks {
            pre_connect: hook(&self.hooks.pre_connect),
            post_connect: hook(&self.hooks.post_connect),
            pre_disconnect: hook(&self.hooks.pre_disconnect),
            post_disconnect: hook(&self.hooks.post_disconnect),
        };
        Ok(profile)
    }
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[derive(Clone, Debug)]
struct HostDraft {
    index: Option<usize>,
    base: Profile,
    form: HostForm,
}

impl HostDraft {
    fn new() -> Self {
        let base = Profile {
            name: "Новое подключение".into(),
            kind: ProfileKind::Ssh,
            ..Default::default()
        };
        let form = HostForm::from_profile(&base);
        Self {
            index: None,
            base,
            form,
        }
    }

    fn from_profile(index: usize, profile: &Profile) -> Self {
        Self {
            index: Some(index),
            base: profile.clone(),
            form: HostForm::from_profile(profile),
        }
    }

    fn is_dirty(&self) -> bool {
        self.form != HostForm::from_profile(&self.base)
    }
}

#[derive(Clone, Debug)]
struct Notice {
    text: String,
    error: bool,
}

struct SessionRow {
    id: u64,
    title: String,
    profile: String,
    status: String,
    started: String,
    recording: Option<PathBuf>,
    screen: Option<String>,
}

type MacroTarget = (String, Arc<Mutex<Box<dyn Write + Send>>>, Arc<AtomicBool>);

#[derive(Clone, Debug)]
struct ScriptRun {
    id: u64,
    host: String,
    script: String,
    status: String,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
    log: Option<PathBuf>,
    error: Option<String>,
    started: String,
}

#[derive(Clone, Debug)]
struct RunOutcome {
    exit_code: Option<i32>,
    duration_ms: u64,
    timed_out: bool,
    error: Option<String>,
    log: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SftpSide {
    Local,
    Remote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SftpJobStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Clone)]
struct SftpJob {
    id: u64,
    title: String,
    status: SftpJobStatus,
    message: Option<String>,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone)]
struct SftpTask {
    id: u64,
    profile: Profile,
    commands: Vec<String>,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
enum SftpPromptKind {
    NewDir(SftpSide),
    Rename(SftpSide, String),
    Chmod(SftpSide, String),
    Delete(SftpSide, String, bool),
    Overwrite {
        upload: bool,
        local_path: PathBuf,
        remote_path: String,
        is_dir: bool,
    },
}

#[derive(Clone, Default)]
struct ImportState {
    open: bool,
    path: String,
    preview: Vec<Profile>,
    error: Option<String>,
    replace: bool,
    checked: bool,
}

#[derive(Clone, Debug)]
enum SftpUiAction {
    OpenProfile(String),
    Navigate(SftpSide, String),
    Refresh,
    Home(SftpSide),
    Close,
    Upload,
    Download,
    NewDir(SftpSide),
    Rename(SftpSide, String),
    Delete(SftpSide, String, bool),
    Chmod(SftpSide, String),
    CancelJob(u64),
}

#[derive(Clone, Debug)]
struct SftpPrompt {
    kind: SftpPromptKind,
    text: String,
    error: Option<String>,
}

#[derive(Clone)]
struct SftpState {
    open: bool,
    profile_name: String,
    local_path: PathBuf,
    remote_path: String,
    local_entries: Vec<SftpEntry>,
    remote_entries: Vec<SftpEntry>,
    local_selected: Option<String>,
    remote_selected: Option<String>,
    active_side: SftpSide,
    show_hidden: bool,
    filter: String,
    local_loading: bool,
    remote_loading: bool,
    local_error: Option<String>,
    remote_error: Option<String>,
    jobs: Vec<SftpJob>,
    prompt: Option<SftpPrompt>,
}

impl Default for SftpState {
    fn default() -> Self {
        Self {
            open: false,
            profile_name: String::new(),
            local_path: config::home_dir().unwrap_or_else(|| PathBuf::from(".")),
            remote_path: String::new(),
            local_entries: Vec::new(),
            remote_entries: Vec::new(),
            local_selected: None,
            remote_selected: None,
            active_side: SftpSide::Remote,
            show_hidden: false,
            filter: String::new(),
            local_loading: false,
            remote_loading: false,
            local_error: None,
            remote_error: None,
            jobs: Vec::new(),
            prompt: None,
        }
    }
}

#[derive(Clone)]
struct UndoState {
    label: String,
    cfg: AppConfig,
    saved_tabs: Vec<SavedTab>,
    archive: Vec<EvidenceEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseTarget {
    Pane(u64),
    Tab(u64),
    Window,
}

#[derive(Clone)]
struct CloseConfirm {
    target: CloseTarget,
    sessions: Vec<(u64, String, bool)>,
    /// Sessions with `screen` set that cannot be detached are treated as live
    /// processes and need the same confirmation.
    dont_ask: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfirmAction {
    DeleteGroup(String),
    MergeGroups { from: String, to: String },
    DeleteSavedTab(u64),
    ClearHistory,
    OpenManager,
}

struct ConfirmDialog {
    title: String,
    message: String,
    confirm_label: String,
    action: ConfirmAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirtyAction {
    ManagerClose,
    ManagerSelect(Option<usize>),
    ScriptsClose,
    SettingsClose,
    QuickClose,
}

struct DirtyGuard {
    title: String,
    message: String,
    action: DirtyAction,
    can_save: bool,
}

struct PendingPaste {
    session_id: u64,
    bytes: Vec<u8>,
    lines: usize,
    preview: String,
}

pub struct BlazarApp {
    cfg: AppConfig,
    data_dir: PathBuf,
    config_dir: PathBuf,
    runtime: Runtime,
    sessions: HashMap<u64, Session>,
    tabs: Vec<Tab>,
    active_tab: usize,
    next_tab_id: u64,
    next_session_id: u64,
    profiles: Vec<Profile>,
    triggers: Arc<Vec<CompiledTrigger>>,
    theme: Theme,
    palette_colors: Palette,
    focus_request: Option<u64>,
    focused_session: Option<u64>,
    broadcast: bool,
    broadcast_tab: Option<u64>,
    show_events: bool,
    palette_open: bool,
    palette_query: String,
    palette_needs_focus: bool,
    palette_selected: usize,
    palette_submit: bool,
    palette_nav: i32,
    show_export: bool,
    export_needs_focus: bool,
    export_dir: String,
    export_ack_secrets: bool,
    export_ack_existing: bool,
    export_status: Option<String>,
    archive: Vec<EvidenceEntry>,
    completed_tx: Sender<EvidenceEntry>,
    completed_rx: Receiver<EvidenceEntry>,
    last_profile_idx: usize,
    started_at: Instant,
    screenshot_path: Option<PathBuf>,
    screenshot_requested: bool,
    screenshot_done: Arc<AtomicBool>,
    demo_macro: bool,
    demo_macro_done: bool,
    show_manager: bool,
    manager_tab: ManagerTab,
    manager_draft: Option<HostDraft>,
    manager_notice: Option<Notice>,
    manager_filter: String,
    manager_keys: Vec<SshKeyInfo>,
    manager_key_selected: Option<PathBuf>,
    manager_key_reveal_private: bool,
    manager_delete_confirm: bool,
    keygen: GenerateKeyRequest,
    dragging_pane: Option<u64>,
    show_dashboard: bool,
    dashboard_selected_hosts: HashSet<String>,
    dashboard_selected_scripts: HashSet<usize>,
    dashboard_group_filter: Option<String>,
    dashboard_status_filter: DashboardFilter,
    dashboard_search: String,
    dashboard_new_group: String,
    dashboard_renaming_group: Option<String>,
    dashboard_rename_text: String,
    dashboard_notice: Option<Notice>,
    dashboard_probe_at: Instant,
    host_probes: HashMap<String, HostProbe>,
    probe_tx: Sender<(u64, String, HostProbe)>,
    probe_rx: Receiver<(u64, String, HostProbe)>,
    probing: HashSet<String>,
    show_settings: bool,
    settings_tab: SettingsTab,
    settings_general: config::General,
    settings_scripts: Vec<ScriptConfig>,
    settings_theme: String,
    settings_confirm_clear_logs: bool,
    settings_notice: Option<Notice>,
    show_scripts: bool,
    scripts_draft: Vec<ScriptConfig>,
    scripts_notice: Option<Notice>,
    scripts_target: Option<u64>,
    scripts_expanded: Vec<bool>,
    scripts_selected: Vec<bool>,
    show_quick_connect: bool,
    quick_connect: QuickConnect,
    quick_notice: Option<Notice>,
    manager_unsaved_session: Option<u64>,
    tab_rename_dialog: Option<(u64, String)>,
    tab_save_dialog: Option<(u64, String)>,
    saved_tabs: Vec<SavedTab>,
    next_saved_tab_id: u64,
    dragging_tab: Option<u64>,
    tab_rects: Vec<(u64, egui::Rect)>,
    session_font_sizes: HashMap<u64, f32>,
    fullscreen_initialized: bool,
    update_service: UpdateService,
    update_check: Option<UpdateCheck>,
    update_checking: bool,
    update_download: Option<UpdateDownloadState>,
    update_download_rx: Option<Receiver<InstallEvent>>,
    update_notice: Option<Notice>,
    show_sessions: bool,
    sessions_notice: Option<Notice>,
    show_deploy: bool,
    deploy_key: Option<PathBuf>,
    deploy_hosts: HashSet<String>,
    deploy_mode: DeployMode,
    deploy_notice: Option<Notice>,
    // Configuration diagnostics and safe saving.
    config_issues: Vec<ConfigIssue>,
    config_blocked: bool,
    config_issue_open: bool,
    config_mtime: Option<SystemTime>,
    config_conflict_pending: Option<AppConfig>,
    config_conflict_open: bool,
    confirm_dialog: Option<ConfirmDialog>,
    close_confirm: Option<CloseConfirm>,
    skip_close_confirm: bool,
    dirty_guard: Option<DirtyGuard>,
    undo: Option<UndoState>,
    toast: Option<Notice>,
    toast_until: Option<Instant>,
    pending_paste: Option<PendingPaste>,
    terminal_search: Option<TermSearch>,
    show_run_results: bool,
    script_runs: Vec<ScriptRun>,
    next_run_id: u64,
    run_queue: VecDeque<(usize, Profile, String, String)>,
    run_running: usize,
    run_tx: Sender<(usize, RunOutcome)>,
    run_rx: Receiver<(usize, RunOutcome)>,
    run_notice: Option<Notice>,
    evidence_marks: Vec<EvidenceMark>,
    mark_dialog: Option<String>,
    import: ImportState,
    sftp: SftpState,
    sftp_tx: Sender<SftpEvent>,
    sftp_rx: Receiver<SftpEvent>,
    sftp_queue: VecDeque<SftpTask>,
    sftp_running: usize,
    next_sftp_job_id: u64,
    terminal_focused: bool,
    sidebar_search: String,
    allow_close: bool,
    terminate_screen_on_exit: bool,
    // Bounded host probing pool.
    probe_queue: VecDeque<Profile>,
    probe_running: usize,
    probe_epoch: u64,
    metrics_jobs_tx: Sender<(u64, Profile, ProbeState)>,
    metrics_jobs_rx: Receiver<(u64, Profile, ProbeState)>,
    metrics_queue: VecDeque<(u64, Profile, ProbeState)>,
    metrics_running: usize,
    // Non-UI state introduced by 0.3.0 fixes.
    missing_profiles: Vec<String>,
}

impl BlazarApp {
    pub fn new(cc: &eframe::CreationContext, data_dir: PathBuf, config_dir: PathBuf) -> Self {
        let ctx = cc.egui_ctx.clone();
        let event_file = data_dir
            .join("events")
            .join(format!("events-{}.log", Local::now().format("%Y-%m-%d")));
        let events = EventLog::new_with_file(ctx.clone(), event_file);
        let runtime = Runtime {
            ctx: ctx.clone(),
            events: events.clone(),
        };
        crate::session::cleanup_askpass_helpers(&data_dir);
        let report = config::load_config_report(&config_dir);
        let config_blocked_from_file = report.blocking_issue().is_some();
        let mut config_issues = report.issues;
        let config_mtime = config::config_mtime(&config_dir);
        let mut cfg = report.cfg;
        for issue in &config_issues {
            events.push(
                "конфиг",
                if issue.blocking {
                    Level::Error
                } else {
                    Level::Warn
                },
                issue.message.clone(),
            );
        }
        if !cfg
            .profiles
            .iter()
            .any(|profile| profile.kind == ProfileKind::Local)
        {
            cfg.profiles.insert(0, Profile::local_default(&cfg.general));
        }
        config::ensure_profile_ids(&mut cfg);
        for trigger in &cfg.triggers {
            if trigger.pattern.trim().is_empty() {
                continue;
            }
            if let Err(err) = regex::Regex::new(&trigger.pattern) {
                config_issues.push(ConfigIssue {
                    path: config_dir.join("config.toml"),
                    message: format!(
                        "Триггер «{}»: некорректное регулярное выражение: {err}",
                        trigger.name
                    ),
                    backup: None,
                    blocking: false,
                });
            }
        }
        let mut seen_shortcuts: HashMap<String, String> = HashMap::new();
        let known_actions = [
            "new_tab",
            "close_tab",
            "next_tab",
            "prev_tab",
            "palette",
            "dashboard",
            "settings",
            "manager",
            "keys",
            "sessions",
            "export",
            "broadcast",
            "search",
            "split_four",
            "new_window",
        ];
        for (action, value) in &cfg.general.key_bindings {
            if !known_actions.contains(&action.as_str()) {
                config_issues.push(ConfigIssue {
                    path: config_dir.join("config.toml"),
                    message: format!("key_bindings: неизвестное действие «{action}»"),
                    backup: None,
                    blocking: false,
                });
                continue;
            }
            match parse_shortcut(value) {
                Some(shortcut) => {
                    let key = format!("{shortcut:?}");
                    if let Some(previous) = seen_shortcuts.insert(key, action.clone()) {
                        config_issues.push(ConfigIssue {
                            path: config_dir.join("config.toml"),
                            message: format!(
                                "key_bindings: действия «{previous}» и «{action}» используют одну клавишу «{value}»"
                            ),
                            backup: None,
                            blocking: false,
                        });
                    }
                }
                None => config_issues.push(ConfigIssue {
                    path: config_dir.join("config.toml"),
                    message: format!("key_bindings: «{action}» — некорректная клавиша «{value}»"),
                    backup: None,
                    blocking: false,
                }),
            }
        }
        let config_blocked =
            config_blocked_from_file || config_issues.iter().any(|issue| issue.blocking);
        let config_issue_open = !config_issues.is_empty();
        let palette_colors = Palette::for_theme(&cfg.theme.name);
        design::apply(&ctx, &cfg.theme.name, cfg.general.ui_font_size);
        if let Err(err) = design::install_monospace_font(&ctx, &cfg.general.terminal_font_family) {
            events.push("конфиг", Level::Warn, err);
        }
        ctx.options_mut(|options| {
            options.zoom_with_keyboard = false;
            options.input_options.zoom_modifier = Modifiers::NONE;
        });
        let profiles = config::selectable_profiles(&cfg);
        let (completed_tx, completed_rx) = mpsc::channel();
        let (probe_tx, probe_rx) = mpsc::channel();
        let (metrics_jobs_tx, metrics_jobs_rx) = mpsc::channel();
        let (run_tx, run_rx) = mpsc::channel();
        let (sftp_tx, sftp_rx) = mpsc::channel();
        let show_events = cfg.general.show_events;
        let triggers = compile_triggers(&cfg.triggers, &runtime);
        let theme = Theme::by_name(&cfg.theme.name);
        let screenshot_path = std::env::var_os("BLAZAR_SCREENSHOT").map(PathBuf::from);
        let screenshot_done = Arc::new(AtomicBool::new(false));
        if let Some(path) = &screenshot_path {
            let delay_ms: u64 = std::env::var("BLAZAR_SCREENSHOT_DELAY_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(1500);
            let ctx = ctx.clone();
            let path = path.clone();
            let done = screenshot_done.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(delay_ms));
                log::info!("screenshot timer fired for {}", path.display());
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(ViewportCommand::Focus);
                ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
                let deadline = Instant::now() + Duration::from_secs(10);
                while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
                    ctx.request_repaint();
                    thread::sleep(Duration::from_millis(100));
                }
            });
        }
        let demo_macro = std::env::var_os("BLAZAR_DEMO_MACRO").is_some();
        let settings_general = cfg.general.clone();
        let settings_scripts = cfg.scripts.clone();
        let cfg_theme_placeholder = cfg.theme.name.clone();
        let keygen = GenerateKeyRequest {
            name: keys::unique_key_name_in(&keys::ssh_dir(), "id_ed25519"),
            comment: "blazar".into(),
            passphrase: String::new(),
        };
        let update_auto_check = cfg.general.update_check_enabled;
        let update_service =
            UpdateService::start(ctx.clone(), update::current_version(), update_auto_check);

        let mut app = Self {
            cfg,
            data_dir,
            config_dir,
            runtime,
            sessions: HashMap::new(),
            tabs: Vec::new(),
            active_tab: 0,
            next_tab_id: 1,
            next_session_id: 1,
            profiles,
            triggers,
            theme,
            palette_colors,
            focus_request: None,
            focused_session: None,
            broadcast: false,
            broadcast_tab: None,
            show_events,
            palette_open: false,
            palette_query: String::new(),
            palette_needs_focus: false,
            palette_selected: 0,
            palette_submit: false,
            palette_nav: 0,
            show_export: false,
            export_needs_focus: false,
            export_dir: String::new(),
            export_ack_secrets: false,
            export_ack_existing: false,
            export_status: None,
            archive: Vec::new(),
            completed_tx,
            completed_rx,
            last_profile_idx: 0,
            started_at: Instant::now(),
            screenshot_path,
            screenshot_requested: false,
            screenshot_done,
            demo_macro,
            demo_macro_done: false,
            show_manager: false,
            manager_tab: ManagerTab::Connections,
            manager_draft: None,
            manager_notice: None,
            manager_filter: String::new(),
            manager_keys: Vec::new(),
            manager_key_selected: None,
            manager_key_reveal_private: false,
            manager_delete_confirm: false,
            keygen,
            dragging_pane: None,
            show_dashboard: false,
            dashboard_selected_hosts: HashSet::new(),
            dashboard_selected_scripts: HashSet::new(),
            dashboard_group_filter: None,
            dashboard_status_filter: DashboardFilter::All,
            dashboard_search: String::new(),
            dashboard_new_group: String::new(),
            dashboard_renaming_group: None,
            dashboard_rename_text: String::new(),
            dashboard_notice: None,
            dashboard_probe_at: Instant::now(),
            host_probes: HashMap::new(),
            probe_tx,
            probe_rx,
            probing: HashSet::new(),
            show_settings: false,
            settings_tab: SettingsTab::General,
            settings_general,
            settings_scripts,
            settings_theme: cfg_theme_placeholder,
            settings_confirm_clear_logs: false,
            settings_notice: None,
            show_scripts: false,
            scripts_draft: Vec::new(),
            scripts_notice: None,
            scripts_target: None,
            scripts_expanded: Vec::new(),
            scripts_selected: Vec::new(),
            show_quick_connect: false,
            quick_connect: QuickConnect::default(),
            quick_notice: None,
            manager_unsaved_session: None,
            tab_rename_dialog: None,
            tab_save_dialog: None,
            saved_tabs: Vec::new(),
            next_saved_tab_id: 1,
            dragging_tab: None,
            tab_rects: Vec::new(),
            session_font_sizes: HashMap::new(),
            fullscreen_initialized: false,
            update_service,
            update_check: None,
            update_checking: update_auto_check,
            update_download: None,
            update_download_rx: None,
            update_notice: None,
            show_sessions: false,
            sessions_notice: None,
            show_deploy: false,
            deploy_key: None,
            deploy_hosts: HashSet::new(),
            deploy_mode: DeployMode::Queue,
            deploy_notice: None,
            config_issue_open,
            config_issues,
            config_blocked,
            config_mtime,
            config_conflict_pending: None,
            config_conflict_open: false,
            confirm_dialog: None,
            close_confirm: None,
            skip_close_confirm: false,
            dirty_guard: None,
            undo: None,
            toast: None,
            toast_until: None,
            pending_paste: None,
            terminal_search: None,
            show_run_results: false,
            script_runs: Vec::new(),
            next_run_id: 1,
            run_queue: VecDeque::new(),
            run_running: 0,
            run_tx,
            run_rx,
            run_notice: None,
            evidence_marks: Vec::new(),
            mark_dialog: None,
            import: ImportState::default(),
            sftp: SftpState::default(),
            sftp_tx,
            sftp_rx,
            sftp_queue: VecDeque::new(),
            sftp_running: 0,
            next_sftp_job_id: 1,
            terminal_focused: false,
            sidebar_search: String::new(),
            allow_close: false,
            terminate_screen_on_exit: false,
            probe_queue: VecDeque::new(),
            probe_running: 0,
            probe_epoch: 0,
            metrics_jobs_tx,
            metrics_jobs_rx,
            metrics_queue: VecDeque::new(),
            metrics_running: 0,
            missing_profiles: Vec::new(),
        };

        app.load_archive();
        app.load_evidence_marks();
        let had_sessions = !app.archive.is_empty();
        app.load_saved_tabs();
        // Make session ids unique across Blazar windows/processes: otherwise
        // two windows could write the same id into the shared session history.
        let seed =
            ((Local::now().timestamp_millis() as u64) << 16) | (std::process::id() as u64 & 0xffff);
        app.next_session_id = app.next_session_id.max(seed);
        app.runtime.events.push(
            "окно",
            Level::Info,
            format!(
                "окно Blazar запущено (pid {}, профилей: {})",
                std::process::id(),
                app.profiles.len()
            ),
        );
        let local_idx = app
            .profiles
            .iter()
            .position(|profile| profile.kind == ProfileKind::Local)
            .unwrap_or(0);
        let restore = app.cfg.general.restore_workspace && workspace_restore_allowed();
        if !(restore && app.restore_workspace()) {
            app.create_tab(local_idx);
        }
        app.reconcile_archive_with_sessions();
        if !app.missing_profiles.is_empty() && app.confirm_dialog.is_none() {
            let names = app.missing_profiles.join(", ");
            app.confirm_dialog = Some(ConfirmDialog {
                title: "Панели не восстановлены".into(),
                message: format!(
                    "Не найдены профили или screen-сессии: {names}. Локальная оболочка вместо них не подставлена. Проверьте подключения в менеджере; лишние ссылки можно удалить из workspace.json.",
                ),
                confirm_label: "Открыть менеджер".into(),
                action: ConfirmAction::OpenManager,
            });
        }
        if std::env::var_os("BLAZAR_DEMO_SPLIT").is_some()
            && let Some(tab) = app.tabs.get(app.active_tab)
        {
            let tab_id = tab.id;
            let profile_idx = app.last_profile_idx;
            app.add_pane(tab_id, None, profile_idx, SplitDir::Horizontal);
        }
        if std::env::var_os("BLAZAR_DEMO_GRID").is_some() {
            app.split_active_to_four();
        }
        if let Ok(value) = std::env::var("BLAZAR_DEMO_LAYOUT") {
            match value.as_str() {
                "2top1" => app.layout_two_top_one_bottom(),
                "grid" => app.split_active_to_four(),
                "split" => {
                    if let Some(tab_id) = app.tabs.get(app.active_tab).map(|tab| tab.id)
                        && let Some(local) = app.local_profile_index()
                    {
                        app.add_pane(tab_id, None, local, SplitDir::Horizontal);
                    }
                }
                _ => {}
            }
        }
        if std::env::var_os("BLAZAR_DEMO_PALETTE").is_some() {
            app.palette_open = true;
            app.palette_needs_focus = true;
        }
        if let Ok(value) = std::env::var("BLAZAR_DEMO_MANAGER") {
            let tab = if value.eq_ignore_ascii_case("keys") {
                ManagerTab::Keys
            } else {
                ManagerTab::Connections
            };
            app.open_manager(tab);
        }
        if std::env::var_os("BLAZAR_DEMO_DASHBOARD").is_some() {
            app.open_dashboard();
        }
        if std::env::var_os("BLAZAR_DEMO_SFTP").is_some() {
            app.open_sftp(None);
        }
        if std::env::var_os("BLAZAR_DEMO_SIDEBAR").is_some() {
            app.cfg.general.show_sidebar = true;
        }
        if std::env::var_os("BLAZAR_DEMO_HOST_INFO").is_some() {
            app.cfg.general.show_host_info = true;
        }
        if let Ok(value) = std::env::var("BLAZAR_DEMO_SETTINGS") {
            if value == "scripts" {
                app.open_scripts();
            } else {
                let tab = match value.as_str() {
                    "updates" => SettingsTab::Updates,
                    "hotkeys" => SettingsTab::Hotkeys,
                    "terminal" => SettingsTab::Terminal,
                    "dashboard" => SettingsTab::Dashboard,
                    _ => SettingsTab::General,
                };
                app.open_settings(tab);
            }
        }
        if std::env::var_os("BLAZAR_DEMO_SESSIONS").is_some() {
            app.open_sessions();
        }
        if std::env::var_os("BLAZAR_DEMO_DEPLOY").is_some() {
            app.refresh_manager_keys();
            if let Some(key) = app.manager_keys.first().cloned() {
                app.open_deploy_key(&key);
            }
        }
        if let Ok(host) = std::env::var("BLAZAR_DEMO_UNSAVED") {
            let profile = Profile {
                name: host.clone(),
                kind: ProfileKind::Ssh,
                host: host.clone(),
                extra_args: vec![
                    "-o".into(),
                    "ConnectTimeout=1".into(),
                    "-o".into(),
                    "StrictHostKeyChecking=no".into(),
                ],
                ..Default::default()
            };
            app.create_tab_with_profile(&profile, &host);
            app.show_dashboard = false;
        }
        if std::env::var_os("BLAZAR_DEMO_QUICK").is_some() {
            app.show_quick_connect = true;
            app.quick_connect.host = "192.0.2.55".into();
            app.quick_connect.user = "deploy".into();
            app.quick_connect.port = "2222".into();
            app.quick_connect.name = "Новый хост".into();
        }
        if let Ok(id) = std::env::var("BLAZAR_DEMO_OPEN_SAVED") {
            let id = id.trim().parse::<u64>().unwrap_or(1);
            if app.saved_tabs.iter().any(|saved| saved.id == id) {
                app.open_saved_tab(id);
            }
        }
        let demo_active = std::env::vars_os().any(|(key, _)| {
            key.to_str()
                .is_some_and(|key| key.starts_with("BLAZAR_DEMO_"))
        });
        if !had_sessions && !demo_active {
            app.show_dashboard = true;
            app.probe_all_hosts();
            app.dashboard_probe_at = Instant::now();
        }
        app
    }

    fn notify(&mut self, text: impl Into<String>, error: bool) {
        let text = text.into();
        self.runtime.events.push(
            "интерфейс",
            if error { Level::Error } else { Level::Info },
            text.clone(),
        );
        self.toast = Some(Notice { text, error });
        self.toast_until = Some(Instant::now() + Duration::from_secs(8));
    }

    fn record_file_issue(&mut self, path: &std::path::Path, message: String, blocking: bool) {
        let backup = config::timestamped_backup(path, "broken");
        self.runtime.events.push(
            "файлы",
            Level::Error,
            format!(
                "{message}{}",
                backup
                    .as_ref()
                    .map(|path| format!(" (копия: {})", path.display()))
                    .unwrap_or_default()
            ),
        );
        self.config_issues.push(ConfigIssue {
            path: path.to_path_buf(),
            message,
            backup,
            blocking,
        });
        if blocking {
            self.config_blocked = true;
        }
        self.config_issue_open = true;
    }

    fn load_evidence_marks(&mut self) {
        let path = self.data_dir.join("evidence-marks.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        if let Ok(marks) = serde_json::from_str::<Vec<EvidenceMark>>(&text) {
            self.evidence_marks = marks;
        }
    }

    fn save_evidence_marks(&self) {
        let path = self.data_dir.join("evidence-marks.json");
        if let Ok(text) = serde_json::to_string_pretty(&self.evidence_marks) {
            let _ = config::write_private_atomic(&path, &text);
        }
    }

    fn import_modal(&mut self, ctx: &egui::Context) {
        if !self.import.open {
            return;
        }
        let palette = self.palette_colors;
        let existing_names: HashSet<String> = self
            .cfg
            .profiles
            .iter()
            .map(|profile| profile.name.to_lowercase())
            .collect();
        let mut path = self.import.path.clone();
        let mut error = self.import.error.clone();
        let mut preview = self.import.preview.clone();
        let mut replace = self.import.replace;
        let mut checked = self.import.checked;
        let mut load = false;
        let mut import_now = false;
        let mut cancel = false;
        let duplicates = preview
            .iter()
            .filter(|profile| existing_names.contains(&profile.name.to_lowercase()))
            .count();
        egui::Modal::new(egui::Id::unique("blazar-import-profiles"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(680.0);
                ui.label(
                    RichText::new("Импорт профилей")
                        .size(design::scaled(18.0))
                        .color(palette.text),
                );
                ui.label(
                    RichText::new(
                        "Поддерживаются JSON, CSV, экспорт PuTTY (.reg), XShell (.xsh) и простые INI-файлы других клиентов. Импорт выполняется только по явному действию; существующие профили без подтверждения не перезаписываются.",
                    )
                    .small()
                    .color(palette.muted),
                );
                ui.add_space(8.0);
                ui.label(RichText::new("Путь к файлу:").small().color(palette.muted));
                ui.add(
                    egui::TextEdit::singleline(&mut path)
                        .hint_text("~/profiles.json")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                if ui.button("Загрузить и проверить").clicked() {
                    load = true;
                }
                if let Some(error) = &error {
                    ui.label(RichText::new(error).small().color(palette.danger));
                }
                if !preview.is_empty() {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.label(
                        RichText::new(format!(
                            "Найдено профилей: {}. Дубликатов по имени: {duplicates}.",
                            preview.len()
                        ))
                        .small()
                        .color(palette.text),
                    );
                    egui::ScrollArea::vertical()
                        .id_salt("blazar-import-preview")
                        .max_height(180.0)
                        .show(ui, |ui| {
                            for profile in &preview {
                                let duplicate =
                                    existing_names.contains(&profile.name.to_lowercase());
                                ui.label(
                                    RichText::new(format!(
                                        "{}  ·  {}  ·  {}{}",
                                        profile.name,
                                        profile.subtitle(),
                                        profile.group.as_deref().unwrap_or("без группы"),
                                        if duplicate { "  ·  уже существует" } else { "" }
                                    ))
                                    .small()
                                    .color(if duplicate {
                                        palette.warn
                                    } else {
                                        palette.muted
                                    }),
                                );
                            }
                        });
                    if duplicates > 0 {
                        ui.checkbox(
                            &mut replace,
                            "Заменять существующие профили с тем же именем (иначе дубликаты пропускаются)",
                        );
                    }
                    ui.checkbox(&mut checked, "Предпросмотр проверен, импортировать");
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                    let can_import = checked && !preview.is_empty();
                    let button = ui.add_enabled(
                        can_import,
                        egui::Button::new(
                            RichText::new("Импортировать").color(palette.on_accent()),
                        )
                        .fill(palette.accent),
                    );
                    if button.clicked() {
                        import_now = true;
                    }
                });
            });
        if cancel {
            self.import.open = false;
            return;
        }
        if load {
            let target = config::expand_tilde(path.trim());
            match std::fs::read_to_string(&target) {
                Ok(text) => {
                    let filename = target
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("profiles");
                    match import::parse_import(&text, filename) {
                        Ok(profiles) => {
                            preview = profiles;
                            error = None;
                            checked = false;
                            replace = false;
                        }
                        Err(err) => {
                            preview.clear();
                            error = Some(err);
                            checked = false;
                        }
                    }
                }
                Err(err) => {
                    preview.clear();
                    error = Some(format!("Не удалось прочитать {}: {err}", target.display()));
                    checked = false;
                }
            }
        }
        self.import.path = path;
        self.import.preview = preview;
        self.import.error = error;
        self.import.replace = replace;
        self.import.checked = checked;
        if import_now {
            let mut new_cfg = self.cfg.clone();
            let mut added = 0usize;
            let mut replaced = 0usize;
            let mut skipped = 0usize;
            for profile in &self.import.preview {
                if let Some(index) = new_cfg
                    .profiles
                    .iter()
                    .position(|existing| existing.name.eq_ignore_ascii_case(&profile.name))
                {
                    if self.import.replace {
                        let mut replacement = profile.clone();
                        replacement.id = new_cfg.profiles[index].id.clone();
                        new_cfg.profiles[index] = replacement;
                        replaced += 1;
                    } else {
                        skipped += 1;
                    }
                } else {
                    new_cfg.profiles.push(profile.clone());
                    added += 1;
                }
            }
            config::ensure_profile_ids(&mut new_cfg);
            match self.save_config_guarded(&new_cfg) {
                Ok(()) => {
                    self.cfg = new_cfg;
                    self.rebuild_profiles();
                    self.import.open = false;
                    self.import.preview.clear();
                    self.import.checked = false;
                    self.runtime.events.push(
                        "конфиг",
                        Level::Info,
                        format!(
                            "импорт профилей: добавлено {added}, заменено {replaced}, пропущено {skipped}"
                        ),
                    );
                    self.notify(
                        format!(
                            "Импорт завершён: добавлено {added}, заменено {replaced}, пропущено {skipped}."
                        ),
                        false,
                    );
                }
                Err(err) => {
                    self.import.error = Some(err);
                }
            }
        }
    }

    fn mark_moment_modal(&mut self, ctx: &egui::Context) {
        let Some(mut text) = self.mark_dialog.clone() else {
            return;
        };
        let palette = self.palette_colors;
        let mut submit = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("blazar-mark-moment"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(520.0);
                ui.label(
                    RichText::new("Отметить момент")
                        .size(design::scaled(18.0))
                        .color(palette.text),
                );
                ui.label(
                    RichText::new(
                        "Комментарий попадёт в события и manifest.json следующего экспорта evidence.",
                    )
                    .small()
                    .color(palette.muted),
                );
                ui.add_space(8.0);
                let response = ui.add(
                    egui::TextEdit::singleline(&mut text)
                        .hint_text("например: воспроизведён дефект, логи сняты")
                        .desired_width(f32::INFINITY),
                );
                if !response.has_focus() {
                    response.request_focus();
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                    let button = ui.add(
                        egui::Button::new(
                            RichText::new("Отметить").color(palette.on_accent()),
                        )
                        .fill(palette.accent),
                    );
                    if button.clicked() {
                        submit = true;
                    }
                });
            });
        if cancel {
            self.mark_dialog = None;
            return;
        }
        if submit {
            let comment = text.trim().to_owned();
            let comment = if comment.is_empty() {
                "момент без комментария".to_owned()
            } else {
                comment
            };
            let mark = EvidenceMark {
                at: Local::now().to_rfc3339(),
                comment: comment.clone(),
            };
            self.evidence_marks.push(mark);
            self.save_evidence_marks();
            self.runtime.events.push(
                "evidence",
                Level::Info,
                format!("отметка момента: {comment}"),
            );
            self.mark_dialog = None;
            self.notify("Момент отмечен; он попадёт в evidence при экспорте.", false);
        } else {
            self.mark_dialog = Some(text);
        }
    }

    /// Save config.toml only if it was not changed by another Blazar window.
    /// A conflict opens the conflict dialog and returns an error so callers
    /// do not pretend their in-memory change was persisted.
    fn save_config_guarded(&mut self, new_cfg: &AppConfig) -> Result<(), String> {
        if self.config_blocked {
            return Err(
                "Конфигурация не прочитана при запуске. Подтвердите работу с настройками по умолчанию или исправьте config.toml."
                    .into(),
            );
        }
        match config::save_config_checked(&self.config_dir, new_cfg, self.config_mtime)? {
            SaveOutcome::Saved => {
                self.config_mtime = config::config_mtime(&self.config_dir);
                Ok(())
            }
            SaveOutcome::Conflict => {
                self.config_conflict_pending = Some(new_cfg.clone());
                self.config_conflict_open = true;
                Err(
                    "config.toml изменён другим окном Blazar. Выберите «Перечитать с диска» или «Перезаписать» в диалоге конфликта."
                        .into(),
                )
            }
        }
    }

    fn apply_config_globally(&mut self, cfg: AppConfig) {
        self.cfg = cfg;
        self.rebuild_profiles();
        self.palette_colors = Palette::for_theme(&self.cfg.theme.name);
        self.theme = Theme::by_name(&self.cfg.theme.name);
        self.settings_theme = self.cfg.theme.name.clone();
        design::apply(
            &self.runtime.ctx,
            &self.cfg.theme.name,
            self.cfg.general.ui_font_size,
        );
        if let Err(err) = design::install_monospace_font(
            &self.runtime.ctx,
            &self.cfg.general.terminal_font_family,
        ) {
            self.runtime.events.push("конфиг", Level::Warn, err);
        }
        self.refresh_tab_titles();
        self.runtime.ctx.request_repaint();
    }

    fn reload_config_from_disk(&mut self) {
        let report = config::load_config_report(&self.config_dir);
        let mut cfg = report.cfg;
        if !cfg
            .profiles
            .iter()
            .any(|profile| profile.kind == ProfileKind::Local)
        {
            cfg.profiles.insert(0, Profile::local_default(&cfg.general));
        }
        config::ensure_profile_ids(&mut cfg);
        self.config_issues = report.issues;
        self.config_blocked = self.config_issues.iter().any(|issue| issue.blocking);
        self.config_mtime = config::config_mtime(&self.config_dir);
        self.apply_config_globally(cfg);
        self.config_conflict_pending = None;
        self.config_conflict_open = false;
        self.notify("Конфигурация перечитана с диска.", false);
    }

    fn force_overwrite_config(&mut self) {
        let Some(cfg) = self.config_conflict_pending.take() else {
            self.config_conflict_open = false;
            return;
        };
        match config::save_config(&self.config_dir, &cfg) {
            Ok(()) => {
                self.config_mtime = config::config_mtime(&self.config_dir);
                self.config_conflict_open = false;
                self.apply_config_globally(cfg);
                self.notify("Конфигурация перезаписана по вашему выбору.", false);
            }
            Err(err) => {
                self.notify(format!("Не удалось сохранить конфигурацию: {err}"), true);
            }
        }
    }

    fn open_path(&self, path: &std::path::Path) {
        let _ = std::process::Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    fn save_undo_snapshot(&mut self, label: impl Into<String>) {
        self.undo = Some(UndoState {
            label: label.into(),
            cfg: self.cfg.clone(),
            saved_tabs: self.saved_tabs.clone(),
            archive: self.archive.clone(),
        });
    }

    fn undo_last_action(&mut self) {
        let Some(state) = self.undo.take() else {
            return;
        };
        self.cfg = state.cfg;
        self.saved_tabs = state.saved_tabs;
        self.archive = state.archive;
        self.rebuild_profiles();
        self.save_saved_tabs();
        self.save_archive_exact();
        let cfg = self.cfg.clone();
        let _ = self.save_config_guarded(&cfg);
        self.notify(format!("Отменено: {}", state.label), false);
    }

    fn spawn_profile(&mut self, profile: &Profile) -> Option<u64> {
        let cfg = self.cfg.clone();
        self.spawn_profile_with_cfg(profile, &cfg)
    }

    fn spawn_profile_with_cfg(&mut self, profile: &Profile, cfg: &AppConfig) -> Option<u64> {
        let id = self.next_session_id;
        self.next_session_id += 1;
        match Session::spawn(
            id,
            profile,
            cfg,
            &self.runtime,
            &self.data_dir,
            self.triggers.clone(),
        ) {
            Ok(session) => {
                let log = session
                    .recording_path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "запись отключена".to_owned());
                let title = session.title();
                self.sessions.insert(id, session);
                self.runtime.events.push(
                    &profile.name,
                    Level::Info,
                    format!("сессия запущена: {title} · лог: {log}"),
                );
                Some(id)
            }
            Err(err) => {
                let message = format!("Не удалось запустить сессию «{}»: {err}", profile.name);
                self.runtime
                    .events
                    .push(&profile.name, Level::Error, message.clone());
                self.toast = Some(Notice {
                    text: message,
                    error: true,
                });
                self.toast_until = Some(Instant::now() + Duration::from_secs(12));
                None
            }
        }
    }

    fn spawn_session(&mut self, profile_idx: usize) -> Option<u64> {
        let profile = self.profiles.get(profile_idx)?.clone();
        let id = self.spawn_profile(&profile)?;
        self.last_profile_idx = profile_idx;
        Some(id)
    }

    fn local_profile_index(&self) -> Option<usize> {
        self.profiles
            .iter()
            .position(|profile| profile.kind == ProfileKind::Local)
            .or_else(|| (!self.profiles.is_empty()).then_some(0))
    }

    fn create_tab(&mut self, profile_idx: usize) -> Option<u64> {
        let title = self.profiles.get(profile_idx)?.name.clone();
        let session_id = self.spawn_session(profile_idx)?;
        self.push_tab(&title, session_id)
    }

    fn create_tab_with_profile(&mut self, profile: &Profile, title: &str) -> Option<u64> {
        let session_id = self.spawn_profile(profile)?;
        self.push_tab(title, session_id)
    }

    fn resume_screen_session(
        &mut self,
        profile_name: &str,
        screen_name: &str,
    ) -> Result<u64, String> {
        let mut profile = self
            .cfg
            .profiles
            .iter()
            .find(|profile| profile.name == profile_name)
            .cloned()
            .ok_or_else(|| format!("Профиль «{profile_name}» не найден."))?;
        // Do not call `screen -dmS` when the server is gone: that silently
        // creates a new shell while the UI says "продолжено".
        if !crate::session::screen_session_exists_named(screen_name) {
            return Err(format!(
                "Screen-сессия «{screen_name}» не найдена. Новый shell не создан; откройте профиль заново."
            ));
        }
        profile.screen_session = Some(screen_name.to_owned());
        let mut cfg = self.cfg.clone();
        cfg.general.persistent_sessions = true;
        let session_id = self
            .spawn_profile_with_cfg(&profile, &cfg)
            .ok_or_else(|| format!("Не удалось запустить сессию для профиля «{profile_name}»."))?;
        let title = format!("{profile_name} (продолжено)");
        let tab_id = self
            .push_tab(&title, session_id)
            .ok_or_else(|| "Не удалось создать вкладку.".to_owned())?;
        self.runtime.events.push(
            "сессия",
            Level::Info,
            format!("сессия screen «{screen_name}» продолжена"),
        );
        self.reconcile_archive_with_sessions();
        Ok(tab_id)
    }

    fn push_tab(&mut self, title: &str, session_id: u64) -> Option<u64> {
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(Tab {
            id: tab_id,
            title: title.to_owned(),
            custom_title: None,
            layout: Layout::leaf(session_id),
        });
        self.active_tab = self.tabs.len() - 1;
        self.focus_request = Some(session_id);
        self.focused_session = Some(session_id);
        self.runtime
            .events
            .push("окно", Level::Info, format!("вкладка «{title}» открыта"));
        Some(tab_id)
    }

    fn active_tab_session_ids(&self) -> HashSet<u64> {
        let mut ids = HashSet::new();
        if let Some(tab) = self.tabs.get(self.active_tab) {
            let mut leaves = Vec::new();
            tab.layout.leaves(&mut leaves);
            ids.extend(leaves);
        }
        ids
    }

    fn events_for_active_tab(&self) -> Vec<crate::events::EventEntry> {
        let ids = self.active_tab_session_ids();
        self.runtime
            .events
            .snapshot()
            .into_iter()
            .filter(|event| event.session_id.is_some_and(|id| ids.contains(&id)))
            .collect()
    }

    fn active_session_id(&self) -> Option<u64> {
        let tab = self.tabs.get(self.active_tab)?;
        self.focused_session
            .filter(|id| tab.layout.contains(*id))
            .or_else(|| tab.layout.first_leaf())
    }

    /// Running terminal panes across all tabs, in tab/leaf order.
    fn script_targets(&self) -> Vec<(u64, String)> {
        let mut targets = Vec::new();
        for (tab_index, tab) in self.tabs.iter().enumerate() {
            let mut leaves = Vec::new();
            tab.layout.leaves(&mut leaves);
            let tab_title = self.tab_display_title(tab);
            let multi = leaves.len() > 1;
            let has_custom_title = tab.custom_title.is_some();
            for (pane, id) in leaves.into_iter().enumerate() {
                let Some(session) = self.sessions.get(&id) else {
                    continue;
                };
                if !session.is_running() {
                    continue;
                }
                let label = if !multi {
                    format!("Вкладка {} · {}", tab_index + 1, tab_title)
                } else if has_custom_title {
                    format!(
                        "Вкладка {} «{}» · панель {} · {}",
                        tab_index + 1,
                        tab_title,
                        pane + 1,
                        session.title()
                    )
                } else {
                    format!(
                        "Вкладка {} · панель {} · {}",
                        tab_index + 1,
                        pane + 1,
                        session.title()
                    )
                };
                targets.push((id, label));
            }
        }
        targets
    }

    /// Split the target pane (or the active pane) and put a new session there.
    fn add_pane(
        &mut self,
        tab_id: u64,
        target: Option<u64>,
        profile_idx: usize,
        dir: SplitDir,
    ) -> Option<u64> {
        let tab = self.tabs.iter().find(|tab| tab.id == tab_id)?;
        let target = target
            .filter(|id| tab.layout.contains(*id))
            .or(self.focused_session.filter(|id| tab.layout.contains(*id)))
            .or_else(|| tab.layout.first_leaf())?;
        let session_id = self.spawn_session(profile_idx)?;
        let tab = self.tabs.iter_mut().find(|tab| tab.id == tab_id)?;
        if !tab.layout.split_leaf(target, session_id, dir, false) {
            self.shutdown_session(session_id);
            return None;
        }
        self.focus_request = Some(session_id);
        self.focused_session = Some(session_id);
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!(
                "панель разделена ({}): новая сессия {session_id}",
                dir.as_str()
            ),
        );
        Some(session_id)
    }

    fn split_active_to_four(&mut self) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        let tab_id = tab.id;
        let mut leaves = Vec::new();
        tab.layout.leaves(&mut leaves);
        if leaves.len() >= 4 {
            return;
        }
        let Some(local) = self.local_profile_index() else {
            return;
        };
        while leaves.len() < 4 {
            let Some(session_id) = self.spawn_session(local) else {
                break;
            };
            leaves.push(session_id);
        }
        if leaves.len() != 4 {
            return;
        }
        let layout = Layout::grid_four([leaves[0], leaves[1], leaves[2], leaves[3]]);
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
            tab.layout = layout;
        }
        self.focus_request = Some(leaves[0]);
        self.focused_session = Some(leaves[0]);
        self.runtime.events.push(
            "окно",
            Level::Info,
            "сетка 2×2 собрана из локальных панелей",
        );
    }

    fn layout_two_top_one_bottom(&mut self) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        let tab_id = tab.id;
        let mut leaves = Vec::new();
        tab.layout.leaves(&mut leaves);
        if leaves.len() > 3 {
            return;
        }
        let Some(local) = self.local_profile_index() else {
            return;
        };
        while leaves.len() < 3 {
            let Some(session_id) = self.spawn_session(local) else {
                return;
            };
            leaves.push(session_id);
        }
        let tab_id = Some(tab_id);
        let layout = Layout::Split {
            dir: SplitDir::Vertical,
            ratio: 0.62,
            first: Box::new(Layout::Split {
                dir: SplitDir::Horizontal,
                ratio: 0.5,
                first: Box::new(Layout::Leaf(leaves[0])),
                second: Box::new(Layout::Leaf(leaves[1])),
            }),
            second: Box::new(Layout::Leaf(leaves[2])),
        };
        if let Some(tab) =
            tab_id.and_then(|tab_id| self.tabs.iter_mut().find(|tab| tab.id == tab_id))
        {
            tab.layout = layout;
        }
        self.focus_request = Some(leaves[0]);
        self.focused_session = Some(leaves[0]);
        self.runtime.events.push(
            "окно",
            Level::Info,
            "раскладка «2 сверху + 1 снизу» собрана",
        );
    }

    fn select_tab(&mut self, tab_id: u64) {
        if let Some(pos) = self.tabs.iter().position(|tab| tab.id == tab_id) {
            self.active_tab = pos;
            let first = self.tabs[pos].layout.first_leaf();
            self.focus_request = first;
            self.focused_session = first;
        }
    }

    fn switch_pane_profile(&mut self, session_id: u64, profile_idx: usize) {
        let Some(profile) = self.profiles.get(profile_idx).cloned() else {
            return;
        };
        // Clicking the profile that is already in this pane is a no-op; it
        // must not restart the live session (0.2.x restarted it).
        if let Some(current) = self.sessions.get(&session_id) {
            let same = (!current.profile.id.is_empty() && current.profile.id == profile.id)
                || current.profile.name == profile.name;
            if same {
                self.focus_request = Some(session_id);
                self.focused_session = Some(session_id);
                return;
            }
        }
        let Some(new_id) = self.spawn_profile(&profile) else {
            return;
        };
        let mut replaced = false;
        let mut tab_title = String::new();
        for tab in &mut self.tabs {
            if tab.layout.replace(session_id, new_id) {
                replaced = true;
                tab_title = tab.title.clone();
                if tab.layout.leaf_count() == 1 {
                    tab.title = profile.name.clone();
                }
            }
        }
        if !replaced {
            self.shutdown_session(new_id);
            return;
        }
        self.last_profile_idx = profile_idx;
        self.shutdown_session(session_id);
        self.focus_request = Some(new_id);
        self.focused_session = Some(new_id);
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!(
                "панель во вкладке «{tab_title}» переключена на «{}»",
                profile.name
            ),
        );
    }

    fn shutdown_session(&mut self, session_id: u64) {
        self.shutdown_session_with_mode(session_id, false);
    }

    fn shutdown_session_with_mode(&mut self, session_id: u64, detach_screen: bool) {
        if let Some(session) = self.sessions.remove(&session_id) {
            let entry = session.evidence_entry();
            self.archive_upsert(entry);
            // Keep the PTY master alive until pre_disconnect has run and the
            // child has exited, otherwise closing the master could race with
            // the hook and trigger post_disconnect too early.
            let sender = self.completed_tx.clone();
            let ctx = self.runtime.ctx.clone();
            let screen = session.is_screen();
            std::thread::spawn(move || {
                if detach_screen && screen {
                    session.detach_blocking();
                } else {
                    session.shutdown_blocking();
                }
                let _ = sender.send(session.evidence_entry());
                ctx.request_repaint();
            });
        }
    }

    fn close_session_mode(&mut self, session_id: u64, detach_screen: bool) {
        let active_tab_id = self.tabs.get(self.active_tab).map(|tab| tab.id);
        let mut emptied_tabs = Vec::new();
        for tab in &mut self.tabs {
            let layout = std::mem::replace(&mut tab.layout, Layout::leaf(0));
            let (new_layout, removed) = layout.remove_leaf(session_id);
            if removed {
                match new_layout {
                    Some(layout) => tab.layout = layout,
                    None => emptied_tabs.push(tab.id),
                }
            } else if let Some(layout) = new_layout {
                tab.layout = layout;
            }
        }
        if !emptied_tabs.is_empty() {
            self.tabs.retain(|tab| !emptied_tabs.contains(&tab.id));
        }
        if let Some(active_tab_id) = active_tab_id
            && let Some(pos) = self.tabs.iter().position(|tab| tab.id == active_tab_id)
        {
            self.active_tab = pos;
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
        self.shutdown_session_with_mode(session_id, detach_screen);
        if self.focused_session == Some(session_id) || self.focused_session.is_none() {
            self.focused_session = self
                .tabs
                .get(self.active_tab)
                .and_then(|tab| tab.layout.first_leaf());
            self.focus_request = self.focused_session;
        }
        self.runtime
            .events
            .push("окно", Level::Info, format!("панель {session_id} закрыта"));
    }

    fn close_tab_mode(&mut self, tab_id: u64, detach_screen: bool) {
        let Some(pos) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let tab = self.tabs.remove(pos);
        let mut leaves = Vec::new();
        tab.layout.leaves(&mut leaves);
        if pos < self.active_tab {
            self.active_tab = self.active_tab.saturating_sub(1);
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
        for session_id in leaves {
            self.shutdown_session_with_mode(session_id, detach_screen);
        }
        if self
            .focused_session
            .is_some_and(|id| !self.sessions.contains_key(&id))
        {
            self.focused_session = self
                .tabs
                .get(self.active_tab)
                .and_then(|tab| tab.layout.first_leaf());
            self.focus_request = self.focused_session;
        }
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!("вкладка «{}» закрыта", tab.title),
        );
    }

    fn archive_upsert(&mut self, entry: EvidenceEntry) {
        if let Some(existing) = self
            .archive
            .iter_mut()
            .find(|item| item.session_id == entry.session_id)
        {
            *existing = entry;
        } else {
            self.archive.push(entry);
        }
    }

    fn restore_layout(&mut self, workspace: &WorkspaceLayout) -> Option<Layout> {
        match workspace {
            WorkspaceLayout::Leaf {
                profile,
                profile_id,
                screen,
            } => {
                // Never substitute the local shell for a missing SSH profile:
                // a command aimed at production must not run on this machine.
                let missing_name = profile.clone();
                let found = profile_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .and_then(|id| self.cfg.profiles.iter().find(|item| item.id == id).cloned())
                    .or_else(|| {
                        self.cfg
                            .profiles
                            .iter()
                            .find(|item| item.name == *profile)
                            .cloned()
                    });
                let Some(mut profile) = found else {
                    self.missing_profiles.push(missing_name.clone());
                    self.runtime.events.push(
                        "окно",
                        Level::Error,
                        format!(
                            "профиль «{missing_name}» не найден: панель не восстановлена (локальная оболочка не подставлена)"
                        ),
                    );
                    return None;
                };
                if self.cfg.general.persistent_sessions
                    && crate::session::screen_available_pub()
                    && let Some(screen) = screen
                    && !crate::session::screen_session_exists_named(screen)
                {
                    self.runtime.events.push(
                        "окно",
                        Level::Warn,
                        format!(
                            "screen-сессия «{screen}» не найдена: панель «{missing_name}» не восстановлена"
                        ),
                    );
                    self.missing_profiles
                        .push(format!("{missing_name} (screen {screen})"));
                    return None;
                }
                if self.cfg.general.persistent_sessions && crate::session::screen_available_pub() {
                    profile.screen_session = screen.clone();
                } else {
                    profile.screen_session = None;
                }
                let id = self.spawn_profile(&profile)?;
                Some(Layout::Leaf(id))
            }
            WorkspaceLayout::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let first = self.restore_layout(first)?;
                let second = self.restore_layout(second)?;
                Some(Layout::Split {
                    dir: *dir,
                    ratio: *ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                })
            }
        }
    }

    fn restore_workspace(&mut self) -> bool {
        let path = self.data_dir.join("workspace.json");
        if !path.exists() {
            return false;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                self.record_file_issue(
                    &path,
                    format!("Не удалось прочитать {}: {err}", path.display()),
                    false,
                );
                return false;
            }
        };
        let snapshot = match serde_json::from_str::<WorkspaceSnapshot>(&text) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                self.record_file_issue(
                    &path,
                    format!(
                        "Не удалось разобрать {}: {err}. Панели не восстановлены; файл сохранён в резервной копии.",
                        path.display()
                    ),
                    false,
                );
                return false;
            }
        };
        let had_tabs = !snapshot.tabs.is_empty();
        let mut tabs = Vec::new();
        for workspace_tab in snapshot.tabs {
            if let Some(layout) = self.restore_layout(&workspace_tab.layout) {
                let id = self.next_tab_id;
                self.next_tab_id += 1;
                tabs.push(Tab {
                    id,
                    title: workspace_tab.title,
                    custom_title: workspace_tab.custom_title,
                    layout,
                });
            }
        }
        // A split whose second leaf referred to a missing profile leaves the
        // first leaf spawned but unreferenced: close those orphans.
        let mut referenced_list = Vec::new();
        for tab in &tabs {
            tab.layout.leaves(&mut referenced_list);
        }
        let referenced: HashSet<u64> = referenced_list.into_iter().collect();
        let orphans: Vec<u64> = self
            .sessions
            .keys()
            .filter(|id| !referenced.contains(id))
            .copied()
            .collect();
        for id in orphans {
            self.shutdown_session(id);
        }
        if tabs.is_empty() {
            if had_tabs {
                // The workspace existed but every pane referred to a missing
                // profile/screen. Keep the explicit "no tabs" state instead of
                // silently opening a local shell.
                self.show_dashboard = false;
                self.notify(
                    format!(
                        "Рабочая область не восстановлена: не найдены профили/screen-сессии: {}",
                        self.missing_profiles.join(", ")
                    ),
                    true,
                );
                return true;
            }
            return false;
        }
        self.tabs = tabs;
        self.active_tab = 0;
        let first = self.tabs.first().and_then(|tab| tab.layout.first_leaf());
        self.focused_session = first;
        self.focus_request = first;
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!(
                "рабочая область восстановлена: вкладок {}, панелей {}",
                self.tabs.len(),
                self.tabs
                    .iter()
                    .map(|tab| tab.layout.leaf_count())
                    .sum::<usize>()
            ),
        );
        true
    }

    fn save_workspace(&self) {
        if self.tabs.is_empty() || std::env::var_os("BLAZAR_NO_WORKSPACE").is_some() {
            return;
        }
        let snapshot = WorkspaceSnapshot {
            version: 1,
            tabs: self
                .tabs
                .iter()
                .map(|tab| WorkspaceTab {
                    title: tab.title.clone(),
                    custom_title: tab.custom_title.clone(),
                    layout: WorkspaceLayout::from_layout(&tab.layout, &self.sessions),
                })
                .collect(),
        };
        let Ok(text) = serde_json::to_string_pretty(&snapshot) else {
            return;
        };
        let path = self.data_dir.join("workspace.json");
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let _ = config::write_private_atomic(&path, &text);
    }

    fn load_archive(&mut self) {
        let path = self.data_dir.join("sessions.json");
        if !path.exists() {
            return;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                self.record_file_issue(
                    &path,
                    format!("Не удалось прочитать {}: {err}", path.display()),
                    false,
                );
                return;
            }
        };
        match serde_json::from_str::<Vec<EvidenceEntry>>(&text) {
            Ok(mut entries) => {
                entries.sort_by(|left, right| left.started.cmp(&right.started));
                for entry in &mut entries {
                    if entry.ended.is_none()
                        && !entry
                            .status
                            .as_deref()
                            .is_some_and(|status| status.contains("screen отсоединён"))
                    {
                        entry.status = Some(
                        "прервано: нет данных о завершении (возможно, приложение было закрыто аварийно)"
                            .to_owned(),
                    );
                    }
                }
                self.next_session_id = self.next_session_id.max(
                    entries
                        .iter()
                        .map(|entry| entry.session_id + 1)
                        .max()
                        .unwrap_or(1),
                );
                self.archive = entries;
            }
            Err(err) => {
                self.record_file_issue(
                    &path,
                    format!("Не удалось разобрать {}: {err}", path.display()),
                    false,
                );
            }
        }
    }

    fn auto_tab_title(&self, layout: &Layout) -> String {
        let mut leaves = Vec::new();
        layout.leaves(&mut leaves);
        let names: Vec<String> = leaves
            .into_iter()
            .filter_map(|id| self.sessions.get(&id))
            .map(|session| session.profile_name.clone())
            .collect();
        if names.is_empty() {
            "Терминал".to_owned()
        } else {
            names.join(" / ")
        }
    }

    fn tab_display_title(&self, tab: &Tab) -> String {
        tab.custom_title
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&tab.title)
            .to_owned()
    }

    fn refresh_tab_titles(&mut self) {
        let titles: Vec<(u64, String)> = self
            .tabs
            .iter()
            .map(|tab| (tab.id, self.auto_tab_title(&tab.layout)))
            .collect();
        for (id, title) in titles {
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                tab.title = title;
            }
        }
    }

    fn load_saved_tabs(&mut self) {
        let path = self.data_dir.join("saved_tabs.json");
        if !path.exists() {
            return;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                self.record_file_issue(
                    &path,
                    format!("Не удалось прочитать {}: {err}", path.display()),
                    false,
                );
                return;
            }
        };
        let tabs = match serde_json::from_str::<Vec<SavedTab>>(&text) {
            Ok(tabs) => tabs,
            Err(err) => {
                self.record_file_issue(
                    &path,
                    format!(
                        "Не удалось разобрать {}: {err}. Сохранённые вкладки не загружены.",
                        path.display()
                    ),
                    false,
                );
                return;
            }
        };
        self.next_saved_tab_id = tabs.iter().map(|tab| tab.id + 1).max().unwrap_or(1);
        self.saved_tabs = tabs;
    }

    fn save_saved_tabs(&self) {
        let path = self.data_dir.join("saved_tabs.json");
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        if let Ok(text) = serde_json::to_string_pretty(&self.saved_tabs) {
            let _ = config::write_private_atomic(&path, &text);
        }
    }

    fn save_tab_as(&mut self, tab_id: u64, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) else {
            return;
        };
        let layout = WorkspaceLayout::from_layout(&tab.layout, &self.sessions);
        if let Some(existing) = self
            .saved_tabs
            .iter_mut()
            .find(|saved| saved.name.eq_ignore_ascii_case(name))
        {
            existing.layout = layout;
            existing.saved_at = Local::now().to_rfc3339();
        } else {
            let id = self.next_saved_tab_id;
            self.next_saved_tab_id += 1;
            self.saved_tabs.push(SavedTab {
                id,
                name: name.to_owned(),
                saved_at: Local::now().to_rfc3339(),
                layout,
            });
        }
        self.save_saved_tabs();
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!("вкладка «{name}» сохранена для дашборда"),
        );
    }

    fn open_saved_tab(&mut self, id: u64) -> bool {
        let Some(saved) = self.saved_tabs.iter().find(|saved| saved.id == id).cloned() else {
            return false;
        };
        let Some(layout) = self.restore_layout(&saved.layout) else {
            return false;
        };
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(Tab {
            id: tab_id,
            title: saved.name.clone(),
            custom_title: Some(saved.name.clone()),
            layout,
        });
        self.active_tab = self.tabs.len() - 1;
        let first = self.tabs.last().and_then(|tab| tab.layout.first_leaf());
        self.focus_request = first;
        self.focused_session = first;
        self.show_dashboard = false;
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!("сохранённая вкладка «{}» открыта", saved.name),
        );
        true
    }

    fn save_archive_exact(&self) {
        let path = self.data_dir.join("sessions.json");
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let text = match serde_json::to_string_pretty(&self.archive) {
            Ok(text) => text,
            Err(_) => return,
        };
        let _ = config::write_private_atomic(&path, &text);
    }

    fn save_archive(&self) {
        let path = self.data_dir.join("sessions.json");
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        // Merge with records written by other Blazar windows so one window
        // does not overwrite another window's history.
        let mut entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Vec<EvidenceEntry>>(&text).ok())
            .unwrap_or_default();
        for entry in &self.archive {
            if let Some(existing) = entries
                .iter_mut()
                .find(|item| item.session_id == entry.session_id)
            {
                *existing = entry.clone();
            } else {
                entries.push(entry.clone());
            }
        }
        entries.sort_by(|left, right| left.started.cmp(&right.started));
        let text = match serde_json::to_string_pretty(&entries) {
            Ok(text) => text,
            Err(_) => return,
        };
        let _ = config::write_private_atomic(&path, &text);
    }

    fn clear_recordings(&mut self) {
        let dir = self.data_dir.join("recordings");
        let active: HashSet<PathBuf> = self
            .sessions
            .values()
            .filter_map(|session| session.recording_path.clone())
            .collect();
        let mut removed = 0usize;
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if active.contains(&path) {
                    continue;
                }
                if std::fs::metadata(&path)
                    .map(|meta| meta.is_file())
                    .unwrap_or(false)
                    && std::fs::remove_file(&path).is_ok()
                {
                    removed += 1;
                }
            }
        }
        self.runtime.events.push(
            "настройки",
            Level::Info,
            format!("очищено файлов логов: {removed}"),
        );
        self.settings_notice = Some(Notice {
            text: format!("Удалено файлов логов: {removed}. Активные записи не тронуты."),
            error: false,
        });
    }

    fn poll_completed_sessions(&mut self) {
        let mut changed = false;
        while let Ok(entry) = self.completed_rx.try_recv() {
            self.archive_upsert(entry);
            changed = true;
        }
        if changed {
            self.save_archive();
        }
    }

    fn refresh_archive(&mut self) {
        let entries: Vec<EvidenceEntry> = self
            .sessions
            .values()
            .map(|session| session.evidence_entry())
            .collect();
        for entry in entries {
            self.archive_upsert(entry);
        }
    }

    /// Reconcile history records with the sessions restored in this window:
    /// old "running" entries whose screen was resumed are marked as resumed,
    /// and missing screen servers are reported as interrupted.
    fn reconcile_archive_with_sessions(&mut self) {
        let live: HashMap<u64, Option<String>> = self
            .sessions
            .values()
            .map(|session| (session.id, session.screen_name.clone()))
            .collect();
        let mut live_screens: HashMap<String, u64> = HashMap::new();
        for (id, screen) in &live {
            if let Some(screen) = screen {
                live_screens.insert(screen.clone(), *id);
            }
        }
        for entry in &mut self.archive {
            if entry.ended.is_some() {
                continue;
            }
            if let Some(screen) = entry.screen.clone() {
                if let Some(live_id) = live_screens.get(&screen)
                    && *live_id != entry.session_id
                {
                    entry.status = Some(format!("продолжена в сессии #{live_id}"));
                } else if !crate::session::screen_session_exists_named(&screen) {
                    entry.status = Some("прервано: screen-сессия не найдена".to_owned());
                } else {
                    entry.status = Some("screen работает, можно продолжить".to_owned());
                }
            } else if !live.contains_key(&entry.session_id) {
                entry.status = Some("прервано: нет данных о завершении".to_owned());
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let escape = |ctx: &egui::Context| {
            ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        };

        // A dialog always owns the keyboard: Esc closes only the top layer.
        if self.palette_open {
            if ctx.input_mut(|input| {
                input.consume_shortcut(&KeyboardShortcut::new(
                    Modifiers::CTRL | Modifiers::SHIFT,
                    Key::P,
                ))
            }) || ctx.input_mut(|input| {
                input.consume_shortcut(&KeyboardShortcut::new(Modifiers::CTRL, Key::P))
            }) {
                self.close_palette();
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                self.palette_nav += 1;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                self.palette_nav -= 1;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
                self.palette_submit = true;
            }
            if escape(ctx) {
                self.close_palette();
            }
            return;
        }
        if self.show_run_results {
            if escape(ctx) {
                self.show_run_results = false;
            }
            return;
        }
        if self.config_issue_open
            || self.config_conflict_open
            || self.confirm_dialog.is_some()
            || self.close_confirm.is_some()
            || self.worker_is_open()
            || self.sftp.prompt.is_some()
            || self.mark_dialog.is_some()
        {
            if escape(ctx) {
                if self.config_conflict_open {
                    self.config_conflict_open = false;
                    self.config_conflict_pending = None;
                } else if self.confirm_dialog.is_some() {
                    self.confirm_dialog = None;
                } else if self.close_confirm.is_some() {
                    self.close_confirm = None;
                } else if self.dirty_guard.is_some() {
                    self.dirty_guard = None;
                } else if self.pending_paste.is_some() {
                    self.pending_paste = None;
                } else if self.sftp.prompt.is_some() {
                    self.sftp.prompt = None;
                } else if self.mark_dialog.is_some() {
                    self.mark_dialog = None;
                }
                // config_issue_open requires an explicit choice.
            }
            return;
        }
        if self.import.open {
            if escape(ctx) {
                self.import.open = false;
            }
            return;
        }
        if self.show_manager {
            if ctx.any_popup_open() {
                return;
            }
            if escape(ctx) {
                if self.manager_delete_confirm {
                    self.manager_delete_confirm = false;
                } else {
                    self.request_manager_close();
                }
            }
            return;
        }
        if self.show_export {
            if ctx.any_popup_open() {
                return;
            }
            if escape(ctx) {
                self.show_export = false;
                self.focus_request = self.focused_session;
            }
            return;
        }
        if self.show_deploy {
            if ctx.any_popup_open() {
                return;
            }
            if escape(ctx) {
                self.show_deploy = false;
                self.focus_request = self.focused_session;
            }
            return;
        }
        if self.show_scripts {
            if ctx.any_popup_open() {
                return;
            }
            if escape(ctx) {
                self.request_scripts_close();
            }
            return;
        }
        if self.show_settings {
            if ctx.any_popup_open() {
                return;
            }
            if escape(ctx) {
                self.request_settings_close();
            }
            return;
        }
        if self.show_sessions {
            if ctx.any_popup_open() {
                return;
            }
            if escape(ctx) {
                self.show_sessions = false;
                self.focus_request = self.focused_session;
            }
            return;
        }
        if self.show_quick_connect {
            if ctx.any_popup_open() {
                return;
            }
            if escape(ctx) {
                self.request_quick_close();
            }
            return;
        }
        if self.tab_rename_dialog.is_some() {
            if escape(ctx) {
                self.tab_rename_dialog = None;
                self.focus_request = self.focused_session;
            }
            return;
        }
        if self.tab_save_dialog.is_some() {
            if escape(ctx) {
                self.tab_save_dialog = None;
                self.focus_request = self.focused_session;
            }
            return;
        }

        // Scrollback search owns Enter/Esc while it is open.
        if self.terminal_search.is_some() {
            if escape(ctx) {
                self.terminal_search = None;
                self.focus_request = self.focused_session;
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::SHIFT, Key::Enter)) {
                self.search_navigate(true);
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
                self.search_navigate(false);
                return;
            }
            // Other global shortcuts are still available while search is open.
        }

        if self.sftp.open
            && !self.terminal_focused
            && !ctx.any_popup_open()
            && !ctx.egui_wants_keyboard_input()
        {
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F5)) {
                self.sftp_refresh();
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F6)) {
                self.sftp.active_side = match self.sftp.active_side {
                    SftpSide::Local => SftpSide::Remote,
                    SftpSide::Remote => SftpSide::Local,
                };
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F7)) {
                self.sftp.prompt = Some(SftpPrompt {
                    kind: SftpPromptKind::NewDir(self.sftp.active_side),
                    text: String::new(),
                    error: None,
                });
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F8)) {
                match self.sftp.active_side {
                    SftpSide::Local => {
                        if let Some(name) = self.sftp.local_selected.clone() {
                            let is_dir = self
                                .sftp
                                .local_entries
                                .iter()
                                .find(|entry| entry.name == name)
                                .is_some_and(|entry| entry.is_dir);
                            self.sftp.prompt = Some(SftpPrompt {
                                kind: SftpPromptKind::Delete(SftpSide::Local, name, is_dir),
                                text: String::new(),
                                error: None,
                            });
                        }
                    }
                    SftpSide::Remote => {
                        if let Some(name) = self.sftp.remote_selected.clone() {
                            let is_dir = self
                                .sftp
                                .remote_entries
                                .iter()
                                .find(|entry| entry.name == name)
                                .is_some_and(|entry| entry.is_dir);
                            self.sftp.prompt = Some(SftpPrompt {
                                kind: SftpPromptKind::Delete(SftpSide::Remote, name, is_dir),
                                text: String::new(),
                                error: None,
                            });
                        }
                    }
                }
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
                let (side, selected, entries) = match self.sftp.active_side {
                    SftpSide::Local => (
                        SftpSide::Local,
                        self.sftp.local_selected.clone(),
                        self.sftp.local_entries.clone(),
                    ),
                    SftpSide::Remote => (
                        SftpSide::Remote,
                        self.sftp.remote_selected.clone(),
                        self.sftp.remote_entries.clone(),
                    ),
                };
                if let Some(name) = selected
                    && entries
                        .iter()
                        .find(|entry| entry.name == name)
                        .is_some_and(|entry| entry.is_dir)
                {
                    let path = match side {
                        SftpSide::Local => self.sftp.local_path.join(&name).display().to_string(),
                        SftpSide::Remote => sftp::remote_join(&self.sftp.remote_path, &name),
                    };
                    self.sftp_navigate(side, path);
                }
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Backspace)) {
                let side = self.sftp.active_side;
                let path = match side {
                    SftpSide::Local => self
                        .sftp
                        .local_path
                        .parent()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "/".to_owned()),
                    SftpSide::Remote => sftp::remote_parent(&self.sftp.remote_path),
                };
                self.sftp_navigate(side, path);
                return;
            }
        }

        let key_bindings = self.cfg.general.key_bindings.clone();
        let binding = |action: &str, default: egui::KeyboardShortcut| -> egui::KeyboardShortcut {
            key_bindings
                .get(action)
                .and_then(|value| parse_shortcut(value))
                .unwrap_or(default)
        };
        let consume_action = |action: &str, default: egui::KeyboardShortcut| -> bool {
            let shortcut = binding(action, default);
            ctx.input_mut(|input| input.consume_shortcut(&shortcut))
        };
        let ctrl = Modifiers::CTRL;
        let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;

        if consume_action("new_tab", KeyboardShortcut::new(ctrl_shift, Key::T)) {
            self.show_dashboard = false;
            let profile = self.last_profile_idx;
            self.create_tab(profile);
        }
        if consume_action("close_tab", KeyboardShortcut::new(ctrl_shift, Key::W)) {
            self.request_close_target(CloseTarget::Tab(
                self.tabs
                    .get(self.active_tab)
                    .map(|tab| tab.id)
                    .unwrap_or(0),
            ));
        }
        if consume_action("prev_tab", KeyboardShortcut::new(ctrl_shift, Key::Tab))
            && !self.tabs.is_empty()
        {
            self.active_tab = if self.active_tab == 0 {
                self.tabs.len() - 1
            } else {
                self.active_tab - 1
            };
            let tab = &self.tabs[self.active_tab];
            self.focus_request = tab.layout.first_leaf();
            self.focused_session = self.focus_request;
        }
        if consume_action("next_tab", KeyboardShortcut::new(ctrl, Key::Tab))
            && !self.tabs.is_empty()
        {
            self.active_tab = (self.active_tab + 1) % self.tabs.len();
            let tab = &self.tabs[self.active_tab];
            self.focus_request = tab.layout.first_leaf();
            self.focused_session = self.focus_request;
        }
        if consume_action("palette", KeyboardShortcut::new(ctrl_shift, Key::P))
            || consume_action("palette", KeyboardShortcut::new(ctrl, Key::P))
        {
            self.open_palette();
        }
        if consume_action("broadcast", KeyboardShortcut::new(ctrl_shift, Key::B)) {
            self.apply_cmd(Cmd::ToggleBroadcast);
        }
        if consume_action("export", KeyboardShortcut::new(ctrl_shift, Key::E)) {
            self.open_export_window();
        }
        if consume_action("new_window", KeyboardShortcut::new(ctrl_shift, Key::N)) {
            self.open_new_window();
        }
        if consume_action("manager", KeyboardShortcut::new(ctrl_shift, Key::H)) {
            self.open_manager(ManagerTab::Connections);
        }
        if consume_action("keys", KeyboardShortcut::new(ctrl_shift, Key::K)) {
            self.open_manager(ManagerTab::Keys);
        }
        if consume_action("split_four", KeyboardShortcut::new(ctrl_shift, Key::Num4)) {
            self.split_active_to_four();
        }
        if consume_action("dashboard", KeyboardShortcut::new(ctrl_shift, Key::D)) {
            self.open_dashboard();
        }
        if consume_action("sessions", KeyboardShortcut::new(ctrl_shift, Key::S)) {
            self.open_sessions();
        }
        if consume_action("settings", KeyboardShortcut::new(ctrl, Key::Comma)) {
            self.open_settings(SettingsTab::General);
        }
        if consume_action("search", KeyboardShortcut::new(ctrl_shift, Key::F))
            && let Some(session_id) = self.active_session_id()
        {
            self.terminal_search = Some(TermSearch::open(session_id));
        }
        if ctx.input_mut(|input| input.consume_key(ctrl_shift, Key::ArrowRight)) {
            self.focus_pane_in_direction(true);
        }
        if ctx.input_mut(|input| input.consume_key(ctrl_shift, Key::ArrowLeft)) {
            self.focus_pane_in_direction(false);
        }
        if ctx.input_mut(|input| input.consume_key(ctrl_shift, Key::ArrowDown)) {
            self.focus_pane_in_direction(true);
        }
        if ctx.input_mut(|input| input.consume_key(ctrl_shift, Key::ArrowUp)) {
            self.focus_pane_in_direction(false);
        }
        if ctx.input_mut(|input| input.consume_shortcut(&KeyboardShortcut::new(ctrl, Key::Plus)))
            || ctx.input_mut(|input| {
                input.consume_shortcut(&KeyboardShortcut::new(ctrl, Key::Equals))
            })
        {
            self.cfg.general.font_size = (self.cfg.general.font_size + 1.0).min(32.0);
            self.runtime.ctx.request_repaint();
        }
        if ctx.input_mut(|input| input.consume_shortcut(&KeyboardShortcut::new(ctrl, Key::Minus))) {
            self.cfg.general.font_size = (self.cfg.general.font_size - 1.0).max(8.0);
            self.runtime.ctx.request_repaint();
        }
        if ctx.input_mut(|input| input.consume_shortcut(&KeyboardShortcut::new(ctrl, Key::Num0))) {
            self.cfg.general.font_size = 14.0;
            self.runtime.ctx.request_repaint();
        }

        // Esc closes the dashboard only when no modal above it is open.
        if self.show_dashboard && escape(ctx) {
            self.show_dashboard = false;
            self.focus_request = self.focused_session;
        }
    }

    fn worker_is_open(&self) -> bool {
        self.pending_paste.is_some() || self.dirty_guard.is_some() || self.config_issue_open
    }

    fn search_navigate(&mut self, backwards: bool) {
        let Some(search) = self.terminal_search.as_mut() else {
            return;
        };
        search.next(backwards);
        let Some(session_id) = search.session_id else {
            return;
        };
        let Some(line) = search.active_line() else {
            return;
        };
        if let Some(session) = self.sessions.get(&session_id) {
            session.scroll_to_line(line);
        }
    }

    fn focus_pane_in_direction(&mut self, forward: bool) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        let mut leaves = Vec::new();
        tab.layout.leaves(&mut leaves);
        if leaves.is_empty() {
            return;
        }
        let current = self
            .active_session_id()
            .and_then(|id| leaves.iter().position(|leaf| *leaf == id))
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % leaves.len()
        } else {
            (current + leaves.len() - 1) % leaves.len()
        };
        let id = leaves[next];
        self.focus_request = Some(id);
        self.focused_session = Some(id);
    }

    fn sftp_profile(&self, name: &str) -> Option<Profile> {
        self.profiles
            .iter()
            .find(|profile| profile.kind == ProfileKind::Ssh && profile.name == name)
            .cloned()
            .or_else(|| {
                self.cfg
                    .profiles
                    .iter()
                    .find(|profile| profile.kind == ProfileKind::Ssh && profile.name == name)
                    .cloned()
            })
    }

    fn open_sftp(&mut self, profile: Option<String>) {
        let active_profile = self
            .active_session_id()
            .and_then(|id| self.sessions.get(&id))
            .map(|session| session.profile.name.clone())
            .filter(|name| self.sftp_profile(name).is_some());
        let fallback = self
            .profiles
            .iter()
            .find(|profile| profile.kind == ProfileKind::Ssh)
            .map(|profile| profile.name.clone());
        let Some(profile_name) = profile.or(active_profile).or(fallback) else {
            self.notify(
                "Нет SSH-профилей. Добавьте подключение в менеджере, чтобы открыть SFTP.",
                true,
            );
            return;
        };
        if self.sftp.open && self.sftp.profile_name == profile_name {
            self.sftp_refresh();
            return;
        }
        if self.sftp.open {
            self.close_sftp();
        }
        let local_path = config::home_dir().unwrap_or_else(|| PathBuf::from("."));
        self.sftp = SftpState {
            open: true,
            profile_name: profile_name.clone(),
            local_path,
            ..Default::default()
        };
        self.runtime.events.push(
            "sftp",
            Level::Info,
            format!("открыт SFTP для профиля «{profile_name}»"),
        );
        self.sftp_refresh();
    }

    fn close_sftp(&mut self) {
        self.sftp.open = false;
        self.sftp.prompt = None;
        for job in &self.sftp.jobs {
            job.cancel.store(true, Ordering::SeqCst);
        }
        self.sftp_queue.clear();
    }

    fn sftp_refresh(&mut self) {
        self.sftp_refresh_local();
        self.sftp_refresh_remote();
    }

    fn sftp_refresh_local(&mut self) {
        let path = self.sftp.local_path.clone();
        let tx = self.sftp_tx.clone();
        self.sftp.local_loading = true;
        self.sftp.local_error = None;
        thread::spawn(move || {
            let result = sftp::list_local(&path);
            let _ = tx.send(SftpEvent::LocalList { path, result });
        });
    }

    fn sftp_refresh_remote(&mut self) {
        let Some(profile) = self.sftp_profile(&self.sftp.profile_name) else {
            self.sftp.remote_error =
                Some(format!("Профиль «{}» не найден.", self.sftp.profile_name));
            return;
        };
        let cfg = self.cfg.clone();
        let data_dir = self.data_dir.clone();
        let tx = self.sftp_tx.clone();
        let requested = self.sftp.remote_path.clone();
        self.sftp.remote_loading = true;
        self.sftp.remote_error = None;
        thread::spawn(move || {
            let path = if requested.trim().is_empty() {
                match sftp::remote_pwd(&profile, &cfg, &data_dir) {
                    Ok(path) => path,
                    Err(err) => {
                        let _ = tx.send(SftpEvent::RemoteList {
                            path: String::new(),
                            result: Err(err),
                        });
                        return;
                    }
                }
            } else {
                requested
            };
            let result = sftp::list_remote(&profile, &cfg, &data_dir, &path);
            let _ = tx.send(SftpEvent::RemoteList { path, result });
        });
    }

    fn sftp_poll(&mut self) {
        while let Ok(event) = self.sftp_rx.try_recv() {
            match event {
                SftpEvent::LocalList { path, result } => {
                    if path != self.sftp.local_path {
                        continue;
                    }
                    self.sftp.local_loading = false;
                    match result {
                        Ok(entries) => {
                            self.sftp.local_entries = entries;
                            self.sftp.local_error = None;
                            if let Some(selected) = &self.sftp.local_selected
                                && !self
                                    .sftp
                                    .local_entries
                                    .iter()
                                    .any(|entry| &entry.name == selected)
                            {
                                self.sftp.local_selected = None;
                            }
                        }
                        Err(err) => {
                            self.sftp.local_entries.clear();
                            self.sftp.local_error = Some(err);
                        }
                    }
                }
                SftpEvent::RemoteList { path, result } => {
                    self.sftp.remote_loading = false;
                    match result {
                        Ok(entries) => {
                            if !path.is_empty() {
                                self.sftp.remote_path = path;
                            }
                            self.sftp.remote_entries = entries;
                            self.sftp.remote_error = None;
                            if let Some(selected) = &self.sftp.remote_selected
                                && !self
                                    .sftp
                                    .remote_entries
                                    .iter()
                                    .any(|entry| &entry.name == selected)
                            {
                                self.sftp.remote_selected = None;
                            }
                        }
                        Err(err) => {
                            self.sftp.remote_entries.clear();
                            self.sftp.remote_error = Some(err);
                        }
                    }
                }
                SftpEvent::JobDone {
                    id,
                    result,
                    cancelled,
                } => {
                    if let Some(job) = self.sftp.jobs.iter_mut().find(|job| job.id == id) {
                        if cancelled {
                            job.status = SftpJobStatus::Cancelled;
                            job.message = Some("Отменено".into());
                        } else {
                            match result {
                                Ok(_) => {
                                    job.status = SftpJobStatus::Done;
                                    job.message = None;
                                }
                                Err(err) => {
                                    job.status = SftpJobStatus::Failed;
                                    job.message = Some(err);
                                }
                            }
                        }
                    }
                    self.sftp_running = self.sftp_running.saturating_sub(1);
                    if self.sftp.open {
                        self.sftp_refresh();
                    }
                }
            }
        }
        self.sftp_pump();
    }

    fn sftp_enqueue(
        &mut self,
        profile: Profile,
        title: String,
        commands: Vec<String>,
        event_text: String,
    ) {
        let id = self.next_sftp_job_id;
        self.next_sftp_job_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.sftp.jobs.push(SftpJob {
            id,
            title,
            status: SftpJobStatus::Queued,
            message: None,
            cancel: cancel.clone(),
        });
        self.runtime.events.push("sftp", Level::Info, event_text);
        self.sftp_queue.push_back(SftpTask {
            id,
            profile,
            commands,
            cancel,
        });
        self.sftp_pump();
    }

    fn sftp_pump(&mut self) {
        const MAX_PARALLEL: usize = 1;
        while self.sftp_running < MAX_PARALLEL {
            let Some(task) = self.sftp_queue.pop_front() else {
                break;
            };
            if task.cancel.load(Ordering::SeqCst) {
                if let Some(job) = self.sftp.jobs.iter_mut().find(|job| job.id == task.id) {
                    job.status = SftpJobStatus::Cancelled;
                    job.message = Some("Отменено".into());
                }
                continue;
            }
            if let Some(job) = self.sftp.jobs.iter_mut().find(|job| job.id == task.id) {
                job.status = SftpJobStatus::Running;
            }
            self.sftp_running += 1;
            let tx = self.sftp_tx.clone();
            let cfg = self.cfg.clone();
            let data_dir = self.data_dir.clone();
            thread::spawn(move || {
                let result = sftp::run_commands(
                    &task.profile,
                    &cfg,
                    &data_dir,
                    &task.commands,
                    Some(&task.cancel),
                );
                let (result, cancelled) = match result {
                    Ok(output) if output.cancelled => (Err("отменено".to_owned()), true),
                    Ok(output) if output.success => (Ok(output.stdout), false),
                    Ok(output) => (Err(sftp::output_error(&output)), false),
                    Err(err) => (Err(err), false),
                };
                let _ = tx.send(SftpEvent::JobDone {
                    id: task.id,
                    result,
                    cancelled,
                });
            });
        }
    }

    fn sftp_cancel_job(&mut self, id: u64) {
        if let Some(job) = self.sftp.jobs.iter().find(|job| job.id == id) {
            job.cancel.store(true, Ordering::SeqCst);
        }
    }

    fn sftp_start_upload(&mut self) {
        let Some(name) = self.sftp.local_selected.clone() else {
            self.notify("Выберите локальный файл или каталог для загрузки.", true);
            return;
        };
        let local_path = self.sftp.local_path.join(&name);
        let remote_path = sftp::remote_join(&self.sftp.remote_path, &name);
        let is_dir = local_path.is_dir();
        if self
            .sftp
            .remote_entries
            .iter()
            .any(|entry| entry.name == name)
        {
            self.sftp.prompt = Some(SftpPrompt {
                kind: SftpPromptKind::Overwrite {
                    upload: true,
                    local_path,
                    remote_path,
                    is_dir,
                },
                text: String::new(),
                error: None,
            });
            return;
        }
        self.sftp_upload_now(local_path, remote_path, is_dir);
    }

    fn sftp_upload_now(&mut self, local_path: PathBuf, remote_path: String, is_dir: bool) {
        let Some(profile) = self.sftp_profile(&self.sftp.profile_name) else {
            self.notify("SSH-профиль для SFTP не найден.", true);
            return;
        };
        let local = local_path.display().to_string();
        let command = if is_dir {
            format!(
                "put -r {} {}",
                sftp::quote(&local),
                sftp::quote(&remote_path)
            )
        } else {
            format!("put {} {}", sftp::quote(&local), sftp::quote(&remote_path))
        };
        let size = sftp::local_size(&local_path);
        let size_label = if size > 0 {
            format!(" ({:.1} МБ)", size as f64 / 1024.0 / 1024.0)
        } else {
            String::new()
        };
        let title = format!("Загрузка: {local}{size_label} → {remote_path}");
        self.sftp_enqueue(
            profile,
            title,
            vec![command],
            format!("SFTP: загрузка {} → {}", local_path.display(), remote_path),
        );
    }

    fn sftp_start_download(&mut self) {
        let Some(name) = self.sftp.remote_selected.clone() else {
            self.notify("Выберите удалённый файл или каталог для скачивания.", true);
            return;
        };
        let remote_path = sftp::remote_join(&self.sftp.remote_path, &name);
        let local_path = self.sftp.local_path.join(&name);
        let is_dir = self
            .sftp
            .remote_entries
            .iter()
            .find(|entry| entry.name == name)
            .is_some_and(|entry| entry.is_dir);
        if local_path.exists() {
            self.sftp.prompt = Some(SftpPrompt {
                kind: SftpPromptKind::Overwrite {
                    upload: false,
                    local_path,
                    remote_path,
                    is_dir,
                },
                text: String::new(),
                error: None,
            });
            return;
        }
        self.sftp_download_now(local_path, remote_path, is_dir);
    }

    fn sftp_download_now(&mut self, local_path: PathBuf, remote_path: String, is_dir: bool) {
        let Some(profile) = self.sftp_profile(&self.sftp.profile_name) else {
            self.notify("SSH-профиль для SFTP не найден.", true);
            return;
        };
        let local = local_path.display().to_string();
        let command = if is_dir {
            format!(
                "get -r {} {}",
                sftp::quote(&remote_path),
                sftp::quote(&local)
            )
        } else {
            format!("get {} {}", sftp::quote(&remote_path), sftp::quote(&local))
        };
        let title = format!("Скачивание: {remote_path} → {local}");
        self.sftp_enqueue(
            profile,
            title,
            vec![command],
            format!(
                "SFTP: скачивание {} → {}",
                remote_path,
                local_path.display()
            ),
        );
    }

    fn sftp_create_dir(&mut self, side: SftpSide, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Укажите имя каталога.".into());
        }
        if name.contains('/') {
            return Err("Имя каталога не должно содержать /.".into());
        }
        match side {
            SftpSide::Local => {
                let target = self.sftp.local_path.join(name);
                std::fs::create_dir(&target)
                    .map_err(|err| format!("не удалось создать {}: {err}", target.display()))?;
                self.sftp_refresh_local();
                self.runtime.events.push(
                    "sftp",
                    Level::Info,
                    format!("SFTP: создан локальный каталог {}", target.display()),
                );
            }
            SftpSide::Remote => {
                let Some(profile) = self.sftp_profile(&self.sftp.profile_name) else {
                    return Err("SSH-профиль для SFTP не найден.".into());
                };
                let target = sftp::remote_join(&self.sftp.remote_path, name);
                self.sftp_enqueue(
                    profile,
                    format!("Создать каталог: {target}"),
                    vec![format!("mkdir {}", sftp::quote(&target))],
                    format!("SFTP: создание удалённого каталога {target}"),
                );
            }
        }
        Ok(())
    }

    fn sftp_rename(
        &mut self,
        side: SftpSide,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), String> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return Err("Укажите новое имя.".into());
        }
        if new_name.contains('/') {
            return Err("Имя не должно содержать /.".into());
        }
        match side {
            SftpSide::Local => {
                let old = self.sftp.local_path.join(old_name);
                let new = self.sftp.local_path.join(new_name);
                std::fs::rename(&old, &new)
                    .map_err(|err| format!("не удалось переименовать: {err}"))?;
                self.sftp_refresh_local();
                self.runtime.events.push(
                    "sftp",
                    Level::Info,
                    format!("SFTP: переименование {} → {}", old.display(), new.display()),
                );
            }
            SftpSide::Remote => {
                let Some(profile) = self.sftp_profile(&self.sftp.profile_name) else {
                    return Err("SSH-профиль для SFTP не найден.".into());
                };
                let old = sftp::remote_join(&self.sftp.remote_path, old_name);
                let new = sftp::remote_join(&self.sftp.remote_path, new_name);
                self.sftp_enqueue(
                    profile,
                    format!("Переименовать: {old} → {new}"),
                    vec![format!(
                        "rename {} {}",
                        sftp::quote(&old),
                        sftp::quote(&new)
                    )],
                    format!("SFTP: переименование {old} → {new}"),
                );
            }
        }
        Ok(())
    }

    fn sftp_delete(&mut self, side: SftpSide, name: &str, is_dir: bool) -> Result<(), String> {
        match side {
            SftpSide::Local => {
                let target = self.sftp.local_path.join(name);
                if is_dir {
                    std::fs::remove_dir_all(&target)
                        .map_err(|err| format!("не удалось удалить {}: {err}", target.display()))?;
                } else {
                    std::fs::remove_file(&target)
                        .map_err(|err| format!("не удалось удалить {}: {err}", target.display()))?;
                }
                self.sftp_refresh_local();
                self.runtime.events.push(
                    "sftp",
                    Level::Info,
                    format!("SFTP: удалён локальный объект {}", target.display()),
                );
            }
            SftpSide::Remote => {
                let Some(profile) = self.sftp_profile(&self.sftp.profile_name) else {
                    return Err("SSH-профиль для SFTP не найден.".into());
                };
                let target = sftp::remote_join(&self.sftp.remote_path, name);
                let commands = sftp::remote_delete_commands(
                    &profile,
                    &self.cfg,
                    &self.data_dir,
                    &target,
                    is_dir,
                )?;
                if commands.is_empty() {
                    return Err("Не удалось определить объекты для удаления.".into());
                }
                self.sftp_enqueue(
                    profile,
                    format!("Удалить: {target}"),
                    commands,
                    format!("SFTP: удаление {target}"),
                );
            }
        }
        Ok(())
    }

    fn sftp_chmod(&mut self, side: SftpSide, name: &str, mode: &str) -> Result<(), String> {
        let mode = mode.trim();
        if mode.is_empty() || !mode.chars().all(|ch| ch.is_ascii_digit()) {
            return Err("Режим должен состоять из восьмеричных цифр (например 644).".into());
        }
        match side {
            SftpSide::Local => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let target = self.sftp.local_path.join(name);
                    let parsed = u32::from_str_radix(mode, 8)
                        .map_err(|_| "Некорректный восьмеричный режим.".to_owned())?;
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(parsed))
                        .map_err(|err| format!("не удалось изменить права: {err}"))?;
                    self.sftp_refresh_local();
                    self.runtime.events.push(
                        "sftp",
                        Level::Info,
                        format!("SFTP: chmod {mode} {}", target.display()),
                    );
                }
                #[cfg(not(unix))]
                return Err("chmod поддерживается только в Unix.".into());
            }
            SftpSide::Remote => {
                let Some(profile) = self.sftp_profile(&self.sftp.profile_name) else {
                    return Err("SSH-профиль для SFTP не найден.".into());
                };
                let target = sftp::remote_join(&self.sftp.remote_path, name);
                self.sftp_enqueue(
                    profile,
                    format!("chmod {mode}: {target}"),
                    vec![format!("chmod {} {}", mode, sftp::quote(&target))],
                    format!("SFTP: chmod {mode} {target}"),
                );
            }
        }
        Ok(())
    }

    fn sftp_navigate(&mut self, side: SftpSide, path: String) {
        match side {
            SftpSide::Local => {
                self.sftp.local_path = PathBuf::from(path);
                self.sftp.local_selected = None;
                self.sftp_refresh_local();
            }
            SftpSide::Remote => {
                self.sftp.remote_path = path;
                self.sftp.remote_selected = None;
                self.sftp_refresh_remote();
            }
        }
    }

    fn sftp_home(&mut self, side: SftpSide) {
        match side {
            SftpSide::Local => {
                if let Some(home) = config::home_dir() {
                    self.sftp_navigate(SftpSide::Local, home.display().to_string());
                }
            }
            SftpSide::Remote => {
                self.sftp.remote_path.clear();
                self.sftp.remote_selected = None;
                self.sftp_refresh_remote();
            }
        }
    }

    fn sftp_prompt_modal(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.sftp.prompt.clone() else {
            return;
        };
        let palette = self.palette_colors;
        let mut text = prompt.text.clone();
        let mut error = prompt.error.clone();
        let mut submit = false;
        let mut cancel = false;
        let title = match &prompt.kind {
            SftpPromptKind::NewDir(side) => match side {
                SftpSide::Local => "Новый локальный каталог",
                SftpSide::Remote => "Новый удалённый каталог",
            },
            SftpPromptKind::Rename(_, _) => "Переименовать",
            SftpPromptKind::Chmod(_, _) => "Права доступа (chmod)",
            SftpPromptKind::Delete(_, _, _) => "Удалить объект?",
            SftpPromptKind::Overwrite { .. } => "Перезаписать существующий объект?",
        };
        let confirm_label = match &prompt.kind {
            SftpPromptKind::NewDir(_) => "Создать",
            SftpPromptKind::Rename(_, _) => "Переименовать",
            SftpPromptKind::Chmod(_, _) => "Применить",
            SftpPromptKind::Delete(_, _, _) => "Удалить",
            SftpPromptKind::Overwrite { .. } => "Перезаписать",
        };
        let needs_text = matches!(
            prompt.kind,
            SftpPromptKind::NewDir(_) | SftpPromptKind::Rename(_, _) | SftpPromptKind::Chmod(_, _)
        );
        let message = match &prompt.kind {
            SftpPromptKind::Delete(_, name, is_dir) => format!(
                "Удалить {} «{name}»?",
                if *is_dir {
                    "каталог"
                } else {
                    "файл"
                }
            ),
            SftpPromptKind::Overwrite {
                upload,
                local_path,
                remote_path,
                ..
            } => {
                let target = if *upload {
                    remote_path.clone()
                } else {
                    local_path.display().to_string()
                };
                format!("{target} уже существует. Перезаписать?")
            }
            _ => "Введите значение и подтвердите.".to_owned(),
        };
        egui::Modal::new(egui::Id::unique("blazar-sftp-prompt"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(520.0);
                ui.label(
                    RichText::new(title)
                        .size(design::scaled(18.0))
                        .color(palette.text),
                );
                ui.add_space(6.0);
                ui.label(RichText::new(message).color(palette.muted));
                if needs_text {
                    ui.add_space(8.0);
                    let response =
                        ui.add(egui::TextEdit::singleline(&mut text).desired_width(f32::INFINITY));
                    if !response.has_focus() && prompt.error.is_none() {
                        response.request_focus();
                    }
                }
                if let Some(error) = &error {
                    ui.label(RichText::new(error).small().color(palette.danger));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                    let button = ui.add(
                        egui::Button::new(RichText::new(confirm_label).color(palette.on_accent()))
                            .fill(palette.accent),
                    );
                    if button.clicked() {
                        submit = true;
                    }
                });
            });
        if cancel {
            self.sftp.prompt = None;
            return;
        }
        if !submit {
            if needs_text {
                self.sftp.prompt = Some(SftpPrompt {
                    kind: prompt.kind,
                    text,
                    error,
                });
            }
            return;
        }
        let result = match &prompt.kind {
            SftpPromptKind::NewDir(side) => self.sftp_create_dir(*side, &text),
            SftpPromptKind::Rename(side, name) => self.sftp_rename(*side, name, &text),
            SftpPromptKind::Chmod(side, name) => self.sftp_chmod(*side, name, &text),
            SftpPromptKind::Delete(side, name, is_dir) => self.sftp_delete(*side, name, *is_dir),
            SftpPromptKind::Overwrite {
                upload,
                local_path,
                remote_path,
                is_dir,
            } => {
                if *upload {
                    self.sftp_upload_now(local_path.clone(), remote_path.clone(), *is_dir);
                } else {
                    self.sftp_download_now(local_path.clone(), remote_path.clone(), *is_dir);
                }
                Ok(())
            }
        };
        match result {
            Ok(()) => self.sftp.prompt = None,
            Err(err) => {
                error = Some(err);
                self.sftp.prompt = Some(SftpPrompt {
                    kind: prompt.kind,
                    text,
                    error,
                });
            }
        }
    }

    fn open_export_window(&mut self) {
        self.show_dashboard = false;
        self.show_settings = false;
        self.show_sessions = false;
        self.show_deploy = false;
        self.show_manager = false;
        self.palette_open = false;
        if self.export_dir.trim().is_empty() {
            let stamp = Local::now().format("%Y%m%d-%H%M%S");
            self.export_dir = self
                .data_dir
                .join("evidence")
                .join(format!("blazar-{stamp}"))
                .display()
                .to_string();
        }
        self.export_ack_secrets = false;
        self.export_ack_existing = false;
        self.show_export = true;
        self.export_needs_focus = true;
    }

    fn open_palette(&mut self) {
        self.show_manager = false;
        self.show_export = false;
        self.show_dashboard = false;
        self.show_settings = false;
        self.show_sessions = false;
        self.show_deploy = false;
        self.palette_open = true;
        self.palette_query.clear();
        self.palette_needs_focus = true;
        self.palette_selected = 0;
        self.palette_submit = false;
        self.palette_nav = 0;
    }

    fn close_palette(&mut self) {
        if self.palette_open {
            self.palette_open = false;
            self.palette_submit = false;
            self.palette_nav = 0;
            self.focus_request = self.focused_session;
        }
    }

    fn any_modal_open(&self) -> bool {
        self.palette_open
            || self.show_manager
            || self.show_export
            || self.show_settings
            || self.show_sessions
            || self.show_deploy
            || self.show_scripts
            || self.show_quick_connect
            || self.tab_rename_dialog.is_some()
            || self.tab_save_dialog.is_some()
            || self.config_issue_open
            || self.config_conflict_open
            || self.confirm_dialog.is_some()
            || self.close_confirm.is_some()
            || self.dirty_guard.is_some()
            || self.pending_paste.is_some()
            || self.show_run_results
            || self.terminal_search.is_some()
            || self.sftp.prompt.is_some()
            || self.mark_dialog.is_some()
            || self.import.open
    }

    fn close_floating_windows(&mut self) {
        self.palette_open = false;
        self.show_export = false;
        self.show_manager = false;
        self.show_settings = false;
        self.show_sessions = false;
        self.show_deploy = false;
        self.show_scripts = false;
        self.show_quick_connect = false;
    }

    fn live_sessions_for(&self, target: CloseTarget) -> Vec<(u64, String, bool)> {
        let mut ids = Vec::new();
        match target {
            CloseTarget::Pane(id) => ids.push(id),
            CloseTarget::Tab(tab_id) => {
                if let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) {
                    tab.layout.leaves(&mut ids);
                }
            }
            CloseTarget::Window => {
                if let Some(tab) = self.tabs.get(self.active_tab) {
                    tab.layout.leaves(&mut ids);
                }
                for (index, tab) in self.tabs.iter().enumerate() {
                    if index == self.active_tab {
                        continue;
                    }
                    tab.layout.leaves(&mut ids);
                }
            }
        }
        let mut result: Vec<(u64, String, bool)> = Vec::new();
        for id in ids {
            if let Some(session) = self.sessions.get(&id)
                && session.is_running()
            {
                result.push((id, session.title(), session.is_screen()));
            }
        }
        result
    }

    /// Ask before closing live sessions. Screen sessions default to detach.
    fn request_close_target(&mut self, target: CloseTarget) {
        if matches!(target, CloseTarget::Tab(0)) {
            return;
        }
        let live = self.live_sessions_for(target);
        if live.is_empty() || self.skip_close_confirm {
            self.finish_close(target, true);
            return;
        }
        self.close_confirm = Some(CloseConfirm {
            target,
            sessions: live,
            dont_ask: false,
        });
    }

    fn finish_close(&mut self, target: CloseTarget, detach_screen: bool) {
        match target {
            CloseTarget::Pane(id) => self.close_session_mode(id, detach_screen),
            CloseTarget::Tab(tab_id) => self.close_tab_mode(tab_id, detach_screen),
            CloseTarget::Window => {
                self.terminate_screen_on_exit = !detach_screen;
                self.allow_close = true;
                self.skip_close_confirm = true;
                self.runtime.ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }

    fn request_manager_close(&mut self) {
        let dirty = self.manager_draft.as_ref().is_some_and(HostDraft::is_dirty);
        if dirty {
            self.dirty_guard = Some(DirtyGuard {
                title: "Подключения".into(),
                message: "В форме подключения есть несохранённые изменения.".into(),
                action: DirtyAction::ManagerClose,
                can_save: true,
            });
            return;
        }
        self.close_manager_now();
    }

    fn close_manager_now(&mut self) {
        self.show_manager = false;
        self.manager_delete_confirm = false;
        self.focus_request = self.focused_session;
    }

    fn select_manager_index(&mut self, index: Option<usize>) {
        self.manager_draft = match index {
            Some(index) => self
                .cfg
                .profiles
                .get(index)
                .map(|profile| HostDraft::from_profile(index, profile)),
            None => Some(HostDraft::new()),
        };
        self.manager_delete_confirm = false;
        self.manager_notice = None;
    }

    fn request_scripts_close(&mut self) {
        if self.scripts_draft != self.cfg.scripts {
            self.dirty_guard = Some(DirtyGuard {
                title: "Скрипты".into(),
                message: "В списке скриптов есть несохранённые изменения.".into(),
                action: DirtyAction::ScriptsClose,
                can_save: true,
            });
            return;
        }
        self.close_scripts_now();
    }

    fn close_scripts_now(&mut self) {
        self.show_scripts = false;
        self.focus_request = self.focused_session;
    }

    fn request_settings_close(&mut self) {
        let dirty = self.settings_general != self.cfg.general
            || self.settings_scripts != self.cfg.scripts
            || self.settings_theme != self.cfg.theme.name;
        if dirty {
            self.dirty_guard = Some(DirtyGuard {
                title: "Настройки".into(),
                message: "В настройках есть несохранённые изменения.".into(),
                action: DirtyAction::SettingsClose,
                can_save: true,
            });
            return;
        }
        self.close_settings_now();
    }

    fn close_settings_now(&mut self) {
        self.show_settings = false;
        self.focus_request = self.focused_session;
    }

    fn request_quick_close(&mut self) {
        let dirty = !self.quick_connect.host.trim().is_empty()
            || !self.quick_connect.user.trim().is_empty()
            || !self.quick_connect.port.trim().is_empty()
            || !self.quick_connect.name.trim().is_empty();
        if dirty {
            self.dirty_guard = Some(DirtyGuard {
                title: "Быстрое подключение".into(),
                message: "Поля быстрого подключения заполнены. Закрыть без подключения?".into(),
                action: DirtyAction::QuickClose,
                can_save: false,
            });
            return;
        }
        self.close_quick_now();
    }

    fn close_quick_now(&mut self) {
        self.show_quick_connect = false;
        self.focus_request = self.focused_session;
    }

    fn persist_scripts_draft(&mut self) -> bool {
        let mut new_cfg = self.cfg.clone();
        new_cfg.scripts = self.scripts_draft.clone();
        match self.save_config_guarded(&new_cfg) {
            Ok(()) => {
                self.cfg = new_cfg;
                self.settings_scripts = self.cfg.scripts.clone();
                self.scripts_draft = self.cfg.scripts.clone();
                self.scripts_notice = Some(Notice {
                    text: "Скрипты сохранены.".into(),
                    error: false,
                });
                true
            }
            Err(err) => {
                self.scripts_notice = Some(Notice {
                    text: err,
                    error: true,
                });
                false
            }
        }
    }

    fn resolve_dirty(&mut self, save: bool, cancel: bool) {
        let Some(guard) = self.dirty_guard.take() else {
            return;
        };
        if cancel {
            return;
        }
        if save {
            let saved = match guard.action {
                DirtyAction::ManagerClose | DirtyAction::ManagerSelect(_) => {
                    self.manager_save();
                    self.manager_notice
                        .as_ref()
                        .is_some_and(|notice| !notice.error)
                }
                DirtyAction::ScriptsClose => self.persist_scripts_draft(),
                DirtyAction::SettingsClose => {
                    let general = self.settings_general.clone();
                    let scripts = self.settings_scripts.clone();
                    let theme = self.settings_theme.clone();
                    self.apply_settings(general, scripts, &theme);
                    self.settings_notice
                        .as_ref()
                        .is_some_and(|notice| !notice.error)
                }
                DirtyAction::QuickClose => false,
            };
            if !saved {
                // Keep the guard so the user can fix validation errors.
                self.dirty_guard = Some(guard);
                return;
            }
        }
        match guard.action {
            DirtyAction::ManagerClose => self.close_manager_now(),
            DirtyAction::ManagerSelect(index) => self.select_manager_index(index),
            DirtyAction::ScriptsClose => self.close_scripts_now(),
            DirtyAction::SettingsClose => self.close_settings_now(),
            DirtyAction::QuickClose => self.close_quick_now(),
        }
    }

    fn config_issue_modal(&mut self, ctx: &egui::Context) {
        if !self.config_issue_open {
            return;
        }
        if self.config_issues.is_empty() {
            self.config_issue_open = false;
            return;
        }
        let palette = self.palette_colors;
        let blocking = self.config_blocked;
        let issues = self.config_issues.clone();
        let mut open_file: Option<PathBuf> = None;
        let mut open_backup: Option<PathBuf> = None;
        let mut proceed = false;
        egui::Modal::new(egui::Id::unique("blazar-config-issue"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(620.0);
                ui.label(
                    RichText::new(if blocking {
                        "Конфигурация не прочитана"
                    } else {
                        "Файлы состояния не прочитаны"
                    })
                    .size(design::scaled(18.0))
                    .color(palette.text),
                );
                for issue in &issues {
                    ui.add_space(8.0);
                    ui.label(RichText::new(&issue.message).color(palette.danger));
                    ui.label(
                        RichText::new(issue.path.display().to_string())
                            .monospace()
                            .small()
                            .color(palette.muted),
                    );
                    if let Some(backup) = &issue.backup {
                        ui.label(
                            RichText::new(format!("Резервная копия: {}", backup.display()))
                                .small()
                                .color(palette.muted),
                        );
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Открыть файл").clicked() {
                            open_file = Some(issue.path.clone());
                        }
                        if let Some(backup) = &issue.backup
                            && ui.button("Открыть .bak").clicked()
                        {
                            open_backup = Some(backup.clone());
                        }
                    });
                }
                ui.add_space(12.0);
                ui.label(
                    RichText::new(if blocking {
                        "Пока вы не подтвердите, Blazar не будет сохранять конфигурацию из интерфейса. Ваш файл и его копия сохранены."
                    } else {
                        "Blazar продолжит работу; резервная копия проблемного файла сохранена рядом с ним."
                    })
                    .small()
                    .color(palette.muted),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let label = if blocking {
                        "Продолжить с настройками по умолчанию"
                    } else {
                        "Продолжить"
                    };
                    if ui.button(label).clicked() {
                        proceed = true;
                    }
                });
            });
        if let Some(path) = open_file {
            self.open_path(&path);
        }
        if let Some(path) = open_backup {
            self.open_path(&path);
        }
        if proceed {
            self.config_blocked = false;
            self.config_issue_open = false;
            self.notify(
                "Работа продолжена с настройками по умолчанию. Файл не перезаписан до первого сохранения.",
                false,
            );
        }
    }

    fn config_conflict_modal(&mut self, ctx: &egui::Context) {
        if !self.config_conflict_open {
            return;
        }
        let palette = self.palette_colors;
        let mut reload = false;
        let mut overwrite = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("blazar-config-conflict"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(560.0);
                ui.label(
                    RichText::new("config.toml изменён другим окном")
                        .size(design::scaled(18.0))
                        .color(palette.text),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Файл на диске изменился после загрузки. Выберите, что делать: перечитать чужие правки или перезаписать файл текущими настройками этого окна.",
                    )
                    .color(palette.muted),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                    if ui.button("Перечитать с диска").clicked() {
                        reload = true;
                    }
                    let overwrite_button = ui.add(
                        egui::Button::new(
                            RichText::new("Перезаписать").color(palette.on_accent()),
                        )
                        .fill(palette.danger),
                    );
                    if overwrite_button.clicked() {
                        overwrite = true;
                    }
                });
            });
        if cancel {
            self.config_conflict_open = false;
            self.config_conflict_pending = None;
        } else if reload {
            self.reload_config_from_disk();
        } else if overwrite {
            self.force_overwrite_config();
        }
    }

    fn close_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(confirm) = self.close_confirm.clone() else {
            return;
        };
        let palette = self.palette_colors;
        let mut cancel = false;
        let mut detach = false;
        let mut terminate = false;
        let target_title = match confirm.target {
            CloseTarget::Pane(_) => "Закрыть панель?",
            CloseTarget::Tab(_) => "Закрыть вкладку?",
            CloseTarget::Window => "Закрыть Blazar?",
        };
        let has_screen = confirm.sessions.iter().any(|(_, _, screen)| *screen);
        let mut dont_ask = confirm.dont_ask;
        egui::Modal::new(egui::Id::unique("blazar-close-confirm"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(520.0);
                ui.label(
                    RichText::new(target_title)
                        .size(design::scaled(18.0))
                        .color(palette.text),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "Будут затронуты активные сессии ({}):",
                        confirm.sessions.len()
                    ))
                    .color(palette.muted),
                );
                for (_, title, screen) in &confirm.sessions {
                    ui.label(
                        RichText::new(format!(
                            "• {title}{}",
                            if *screen { " (GNU screen)" } else { "" }
                        ))
                        .small()
                        .color(palette.text),
                    );
                }
                ui.add_space(6.0);
                if has_screen {
                    ui.label(
                        RichText::new(
                            "Для screen-сессий «Отсоединить» оставит процесс работать, «Завершить» остановит его.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                }
                ui.add_space(8.0);
                ui.checkbox(
                    &mut dont_ask,
                    "Не спрашивать об этом в текущей сессии Blazar",
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                    if has_screen {
                        let detach_button = ui.add(
                            egui::Button::new(
                                RichText::new("Отсоединить screen").color(palette.on_accent()),
                            )
                            .fill(palette.accent),
                        );
                        if detach_button.clicked() {
                            detach = true;
                        }
                        if ui.button("Завершить все").clicked() {
                            terminate = true;
                        }
                    } else {
                        let close_button = ui.add(
                            egui::Button::new(
                                RichText::new("Закрыть").color(palette.on_accent()),
                            )
                            .fill(palette.danger),
                        );
                        if close_button.clicked() {
                            terminate = true;
                        }
                    }
                });
            });
        if cancel {
            self.close_confirm = None;
            return;
        }
        if detach || terminate {
            let target = confirm.target;
            self.skip_close_confirm = dont_ask;
            self.close_confirm = None;
            self.finish_close(target, detach);
        } else if let Some(current) = self.close_confirm.as_mut() {
            current.dont_ask = dont_ask;
        }
    }

    fn dirty_guard_modal(&mut self, ctx: &egui::Context) {
        let Some(guard) = self.dirty_guard.as_ref() else {
            return;
        };
        let palette = self.palette_colors;
        let title = guard.title.clone();
        let message = guard.message.clone();
        let can_save = guard.can_save;
        let mut save = false;
        let mut discard = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("blazar-dirty-guard"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(520.0);
                ui.label(
                    RichText::new(format!("{title} · есть несохранённые изменения"))
                        .size(design::scaled(18.0))
                        .color(palette.text),
                );
                ui.add_space(8.0);
                ui.label(RichText::new(&message).color(palette.muted));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                    if ui.button("Не сохранять").clicked() {
                        discard = true;
                    }
                    if can_save {
                        let save_button = ui.add(
                            egui::Button::new(
                                RichText::new("Сохранить").color(palette.on_accent()),
                            )
                            .fill(palette.accent),
                        );
                        if save_button.clicked() {
                            save = true;
                        }
                    }
                });
            });
        if cancel {
            self.dirty_guard = None;
        } else if save || discard {
            self.resolve_dirty(save, false);
        }
    }

    fn paste_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_paste.as_ref() else {
            return;
        };
        let palette = self.palette_colors;
        let lines = pending.lines;
        let preview = pending.preview.clone();
        let broadcast = self.broadcast;
        let mut insert = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("blazar-paste-confirm"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(640.0);
                ui.label(
                    RichText::new("Подтвердите вставку")
                        .size(design::scaled(18.0))
                        .color(palette.text),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "Вставляется {lines} строк(и).{}",
                        if broadcast {
                            " Включён синхронный ввод: текст уйдёт во все панели активной вкладки."
                        } else {
                            ""
                        }
                    ))
                    .color(if broadcast {
                        palette.danger
                    } else {
                        palette.muted
                    }),
                );
                ui.add_space(8.0);
                egui::Frame::NONE
                    .fill(palette.field)
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(180.0)
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(preview.clone())
                                        .monospace()
                                        .small()
                                        .color(palette.text),
                                );
                            });
                    });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                    let insert_button = ui.add(
                        egui::Button::new(RichText::new("Вставить").color(palette.on_accent()))
                            .fill(if broadcast {
                                palette.danger
                            } else {
                                palette.accent
                            }),
                    );
                    if insert_button.clicked() {
                        insert = true;
                    }
                });
            });
        if cancel {
            self.pending_paste = None;
        } else if insert && let Some(pending) = self.pending_paste.take() {
            self.dispatch_input(pending.session_id, &pending.bytes);
        }
    }

    fn confirm_dialog_modal(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.confirm_dialog.as_ref() else {
            return;
        };
        let palette = self.palette_colors;
        let title = dialog.title.clone();
        let message = dialog.message.clone();
        let confirm_label = dialog.confirm_label.clone();
        let action = dialog.action.clone();
        let mut confirm = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("blazar-confirm"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(560.0);
                ui.label(
                    RichText::new(&title)
                        .size(design::scaled(18.0))
                        .color(palette.text),
                );
                ui.add_space(8.0);
                ui.label(RichText::new(&message).color(palette.muted));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                    let destructive = matches!(
                        action,
                        ConfirmAction::DeleteGroup(_)
                            | ConfirmAction::MergeGroups { .. }
                            | ConfirmAction::DeleteSavedTab(_)
                            | ConfirmAction::ClearHistory
                    );
                    let button = ui.add(
                        egui::Button::new(RichText::new(&confirm_label).color(palette.on_accent()))
                            .fill(if destructive {
                                palette.danger
                            } else {
                                palette.accent
                            }),
                    );
                    if button.clicked() {
                        confirm = true;
                    }
                });
            });
        if cancel {
            self.confirm_dialog = None;
        } else if confirm {
            self.confirm_dialog = None;
            self.apply_confirm_action(action);
        }
    }

    fn apply_confirm_action(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::DeleteGroup(name) => {
                self.save_undo_snapshot(format!("удаление группы «{name}»"));
                let mut new_cfg = self.cfg.clone();
                new_cfg.groups.retain(|group| group != &name);
                for profile in &mut new_cfg.profiles {
                    if profile.group.as_deref() == Some(name.as_str()) {
                        profile.group = None;
                    }
                }
                match self.save_config_guarded(&new_cfg) {
                    Ok(()) => {
                        self.cfg = new_cfg;
                        self.rebuild_profiles();
                        if self.dashboard_group_filter.as_deref() == Some(name.as_str()) {
                            self.dashboard_group_filter = None;
                        }
                        self.dashboard_notice = Some(Notice {
                            text: format!("Группа «{name}» удалена, хосты остались без группы."),
                            error: false,
                        });
                    }
                    Err(err) => {
                        self.undo = None;
                        self.dashboard_notice = Some(Notice {
                            text: err,
                            error: true,
                        });
                    }
                }
            }
            ConfirmAction::MergeGroups { from, to } => {
                self.save_undo_snapshot(format!("объединение групп «{from}» и «{to}»"));
                let mut new_cfg = self.cfg.clone();
                for profile in &mut new_cfg.profiles {
                    if profile.group.as_deref() == Some(from.as_str()) {
                        profile.group = Some(to.clone());
                    }
                }
                new_cfg.groups.retain(|group| group != &from);
                match self.save_config_guarded(&new_cfg) {
                    Ok(()) => {
                        self.cfg = new_cfg;
                        self.rebuild_profiles();
                        if self.dashboard_group_filter.as_deref() == Some(from.as_str()) {
                            self.dashboard_group_filter = Some(to.clone());
                        }
                        self.dashboard_notice = Some(Notice {
                            text: format!("Группа «{from}» объединена с «{to}»."),
                            error: false,
                        });
                    }
                    Err(err) => {
                        self.undo = None;
                        self.dashboard_notice = Some(Notice {
                            text: err,
                            error: true,
                        });
                    }
                }
            }
            ConfirmAction::DeleteSavedTab(id) => {
                self.save_undo_snapshot("удаление сохранённой вкладки");
                self.saved_tabs.retain(|saved| saved.id != id);
                self.save_saved_tabs();
                self.dashboard_notice = Some(Notice {
                    text: "Сохранённая вкладка удалена.".into(),
                    error: false,
                });
            }
            ConfirmAction::ClearHistory => {
                self.save_undo_snapshot("очистка истории");
                let live: HashSet<u64> = self.sessions.keys().copied().collect();
                self.archive
                    .retain(|entry| live.contains(&entry.session_id));
                self.save_archive_exact();
                self.sessions_notice = Some(Notice {
                    text: "История сессий очищена. Записи и логи не удалены.".into(),
                    error: false,
                });
            }
            ConfirmAction::OpenManager => {
                self.open_manager(ManagerTab::Connections);
            }
        }
    }

    fn sidebar_panel(&mut self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        if !self.cfg.general.show_sidebar || self.show_dashboard {
            return;
        }
        let palette = self.palette_colors;
        let profiles = self.profiles.clone();
        let mut history: Vec<EvidenceEntry> = self.archive.iter().rev().take(12).cloned().collect();
        history.reverse();
        let mut search = self.sidebar_search.clone();
        egui::Panel::left("blazar-sidebar")
            .resizable(true)
            .default_size(190.0)
            .min_size(140.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(8, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Закладки")
                            .size(design::scaled(14.0))
                            .color(palette.text),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Менеджер").small().color(palette.muted),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Открыть менеджер подключений")
                            .clicked()
                        {
                            cmds.push(Cmd::OpenManager(ManagerTab::Connections));
                        }
                    });
                });
                ui.add(
                    egui::TextEdit::singleline(&mut search)
                        .hint_text("поиск")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                let needle = search.trim().to_lowercase();
                let mut last_group: Option<String> = None;
                egui::ScrollArea::vertical()
                    .id_salt("blazar-sidebar-profiles")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (index, profile) in profiles.iter().enumerate() {
                            let haystack = format!(
                                "{} {} {}",
                                profile.name,
                                profile.subtitle(),
                                profile.group.as_deref().unwrap_or("")
                            )
                            .to_lowercase();
                            if !needle.is_empty() && !haystack.contains(&needle) {
                                continue;
                            }
                            let group = profile
                                .group
                                .clone()
                                .filter(|group| !group.is_empty())
                                .unwrap_or_else(|| "Без группы".to_owned());
                            if last_group.as_deref() != Some(group.as_str()) {
                                ui.label(RichText::new(&group).small().color(palette.muted));
                                last_group = Some(group);
                            }
                            let label = format!("{}  ·  {}", profile.name, profile.subtitle());
                            if ui
                                .selectable_label(false, RichText::new(label).small())
                                .on_hover_text("Открыть подключение в новой вкладке")
                                .clicked()
                            {
                                cmds.push(Cmd::NewTab(index));
                            }
                        }
                        ui.add_space(8.0);
                        ui.separator();
                        ui.label(
                            RichText::new("История")
                                .size(design::scaled(14.0))
                                .color(palette.text),
                        );
                        if history.is_empty() {
                            ui.label(
                                RichText::new("Пока нет закрытых сессий.")
                                    .small()
                                    .color(palette.muted),
                            );
                        }
                        for entry in &history {
                            let profile_index = profiles
                                .iter()
                                .position(|profile| profile.name == entry.profile);
                            let title = format!(
                                "{} · {}",
                                entry.title,
                                entry
                                    .started
                                    .replace('T', " ")
                                    .chars()
                                    .take(16)
                                    .collect::<String>()
                            );
                            let response = ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(title).small().color(palette.muted),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text("Открыть профиль заново");
                            if response.clicked() {
                                if let Some(index) = profile_index {
                                    cmds.push(Cmd::NewTab(index));
                                } else {
                                    cmds.push(Cmd::OpenSessions);
                                }
                            }
                        }
                        if ui.button("Все сессии").clicked() {
                            cmds.push(Cmd::OpenSessions);
                        }
                    });
            });
        self.sidebar_search = search;
    }

    fn quick_commands_bar(&mut self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        if self.show_dashboard {
            return;
        }
        let pinned: Vec<(usize, String)> = self
            .cfg
            .scripts
            .iter()
            .enumerate()
            .filter(|(_, script)| script.pinned && !script.command.trim().is_empty())
            .map(|(index, script)| {
                (
                    index,
                    if script.name.trim().is_empty() {
                        "Скрипт".to_owned()
                    } else {
                        script.name.trim().to_owned()
                    },
                )
            })
            .collect();
        if pinned.is_empty() {
            return;
        }
        let palette = self.palette_colors;
        egui::Panel::bottom("blazar-quick")
            .exact_size(32.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Быстрые команды")
                            .small()
                            .color(palette.muted),
                    );
                    for (index, name) in pinned.iter().take(8) {
                        if ui
                            .small_button(name)
                            .on_hover_text("Запустить в активной панели")
                            .clicked()
                        {
                            cmds.push(Cmd::RunQuickScript(*index));
                        }
                    }
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Скрипты").small().color(palette.muted),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            cmds.push(Cmd::OpenScripts);
                        }
                    });
                });
            });
    }

    fn host_info_panel(&mut self, ui: &mut egui::Ui) {
        if !self.cfg.general.show_host_info || self.show_dashboard {
            return;
        }
        let Some((
            session_id,
            title,
            profile_name,
            started,
            host,
            kind,
            recording,
            screen,
            fingerprint,
        )) = self
            .active_session_id()
            .and_then(|id| self.sessions.get(&id))
            .map(|session| {
                (
                    session.id,
                    session.title(),
                    session.profile_name.clone(),
                    session.started_at.format("%Y-%m-%d %H:%M:%S").to_string(),
                    session.profile.subtitle(),
                    session.profile.kind.as_str().to_owned(),
                    session.recording_path.clone(),
                    session.screen_name.clone(),
                    session.host_key_fingerprint.clone(),
                )
            })
        else {
            return;
        };
        let profile = self
            .profiles
            .iter()
            .find(|profile| profile.name == profile_name)
            .cloned();
        if let Some(profile) = profile.as_ref()
            && profile.kind == ProfileKind::Ssh
            && !self.probing.contains(&profile_name)
            && !self.host_probes.contains_key(&profile_name)
        {
            self.start_probe(profile.clone());
        }
        let palette = self.palette_colors;
        let probe = self.host_probes.get(&profile_name).cloned();
        let mut refresh = false;
        egui::Panel::right("blazar-host-info")
            .resizable(true)
            .default_size(260.0)
            .min_size(200.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(8, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Информация о хосте")
                            .size(design::scaled(14.0))
                            .color(palette.text),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("↻").small().color(palette.muted))
                                    .frame(false),
                            )
                            .on_hover_text("Обновить метрики")
                            .clicked()
                        {
                            refresh = true;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("ID сессии: {session_id}"))
                        .small()
                        .color(palette.muted),
                );
                ui.label(RichText::new(&title).color(palette.text));
                ui.label(
                    RichText::new(format!("{kind} · {host}"))
                        .small()
                        .color(palette.muted),
                );
                ui.label(
                    RichText::new(format!("старт: {started}"))
                        .small()
                        .color(palette.muted),
                );
                if let Some(screen) = &screen {
                    ui.label(
                        RichText::new(format!("screen: {screen}"))
                            .small()
                            .color(palette.muted),
                    );
                }
                if let Some(path) = &recording {
                    ui.label(
                        RichText::new(format!("лог: {}", path.display()))
                            .small()
                            .color(palette.muted),
                    );
                }
                if let Some(fingerprint) = &fingerprint {
                    ui.label(
                        RichText::new(format!("host key: {fingerprint}"))
                            .small()
                            .color(palette.muted),
                    );
                }
                ui.separator();
                if let Some(probe) = &probe {
                    ui.label(
                        RichText::new(match probe.state {
                            ProbeState::Checking => "метрики: проверка…".to_owned(),
                            ProbeState::Unknown => "метрики: нет данных".to_owned(),
                            ProbeState::Online { .. } => "метрики хоста".to_owned(),
                            ProbeState::Offline(ref reason) => format!("хост недоступен: {reason}"),
                        })
                        .small()
                        .color(palette.muted),
                    );
                    if let Some(metrics) = &probe.metrics {
                        if let Some(cpu) = metrics.cpu_percent {
                            ui.add(
                                egui::ProgressBar::new((cpu / 100.0).clamp(0.0, 1.0))
                                    .text(format!("CPU {cpu:.0}%")),
                            );
                        }
                        if let Some(ram) = metrics.ram_percent() {
                            ui.add(
                                egui::ProgressBar::new((ram / 100.0).clamp(0.0, 1.0))
                                    .text(format!("RAM {ram:.0}%")),
                            );
                        }
                        if let Some(disk) = metrics.disk_percent {
                            ui.add(
                                egui::ProgressBar::new((disk / 100.0).clamp(0.0, 1.0))
                                    .text(format!("Диск {disk:.0}%")),
                            );
                        }
                        if !metrics.processes.is_empty() {
                            ui.add_space(4.0);
                            ui.label(RichText::new("Процессы").small().color(palette.muted));
                            egui::Grid::new(("blazar-host-processes", session_id))
                                .num_columns(4)
                                .striped(true)
                                .spacing(egui::vec2(6.0, 3.0))
                                .show(ui, |ui| {
                                    for title in ["PID", "CPU", "MEM", "Процесс"] {
                                        ui.label(RichText::new(title).small().color(palette.muted));
                                    }
                                    ui.end_row();
                                    for process in metrics.processes.iter().take(8) {
                                        ui.label(
                                            RichText::new(process.pid.to_string())
                                                .monospace()
                                                .small()
                                                .color(palette.text),
                                        );
                                        ui.label(
                                            RichText::new(format!("{:.1}", process.cpu))
                                                .monospace()
                                                .small()
                                                .color(palette.text),
                                        );
                                        ui.label(
                                            RichText::new(format!("{:.1}", process.mem))
                                                .monospace()
                                                .small()
                                                .color(palette.text),
                                        );
                                        ui.label(
                                            RichText::new(&process.command)
                                                .small()
                                                .color(palette.text),
                                        );
                                        ui.end_row();
                                    }
                                });
                        }
                    }
                    if let Some(error) = &probe.metrics_error {
                        ui.label(RichText::new(error).small().color(palette.danger));
                    }
                } else {
                    ui.label(
                        RichText::new("Метрики появятся после проверки хоста.")
                            .small()
                            .color(palette.muted),
                    );
                }
            });
        if refresh && let Some(profile) = profile {
            self.start_probe(profile);
        }
    }

    fn sftp_panel(&mut self, ui: &mut egui::Ui) {
        if !self.sftp.open {
            return;
        }
        let palette = self.palette_colors;
        let profiles: Vec<(String, String)> = self
            .profiles
            .iter()
            .filter(|profile| profile.kind == ProfileKind::Ssh)
            .map(|profile| (profile.name.clone(), profile.subtitle()))
            .collect();
        let original_profile = self.sftp.profile_name.clone();
        let mut profile_name = self.sftp.profile_name.clone();
        let local_path = self.sftp.local_path.clone();
        let remote_path = self.sftp.remote_path.clone();
        let mut local_selected = self.sftp.local_selected.clone();
        let mut remote_selected = self.sftp.remote_selected.clone();
        let mut active_side = self.sftp.active_side;
        let mut show_hidden = self.sftp.show_hidden;
        let mut filter = self.sftp.filter.clone();
        let local_entries = self.sftp.local_entries.clone();
        let remote_entries = self.sftp.remote_entries.clone();
        let local_loading = self.sftp.local_loading;
        let remote_loading = self.sftp.remote_loading;
        let local_error = self.sftp.local_error.clone();
        let remote_error = self.sftp.remote_error.clone();
        let jobs = self.sftp.jobs.clone();
        let mut actions: Vec<SftpUiAction> = Vec::new();

        egui::Panel::right("blazar-sftp")
            .resizable(true)
            .default_size(700.0)
            .min_size(480.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(10, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("SFTP")
                            .size(design::scaled(15.0))
                            .color(palette.text),
                    );
                    ui.label(
                        RichText::new("файловый менеджер")
                            .small()
                            .color(palette.muted),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Close,
                            false,
                            "Закрыть SFTP",
                        )
                        .clicked()
                        {
                            actions.push(SftpUiAction::Close);
                        }
                        if ui.button("Обновить").clicked() {
                            actions.push(SftpUiAction::Refresh);
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Профиль").small().color(palette.muted));
                    egui::ComboBox::from_id_salt("sftp-profile")
                        .selected_text(
                            profiles
                                .iter()
                                .find(|(name, _)| name == &profile_name)
                                .map(|(name, _)| name.clone())
                                .unwrap_or_else(|| "нет SSH-профиля".to_owned()),
                        )
                        .show_ui(ui, |ui| {
                            for (name, subtitle) in &profiles {
                                ui.selectable_value(
                                    &mut profile_name,
                                    name.clone(),
                                    format!("{name} · {subtitle}"),
                                );
                            }
                        });
                    ui.checkbox(&mut show_hidden, "Скрытые");
                    ui.label(RichText::new("Фильтр").small().color(palette.muted));
                    ui.add(
                        egui::TextEdit::singleline(&mut filter)
                            .hint_text("имя")
                            .desired_width(140.0),
                    );
                });
                ui.separator();
                let filter_lower = filter.trim().to_lowercase();
                let visible = |entry: &SftpEntry| -> bool {
                    (show_hidden || !entry.name.starts_with('.'))
                        && (filter_lower.is_empty()
                            || entry.name.to_lowercase().contains(&filter_lower))
                };
                ui.columns(2, |columns| {
                    // Local pane.
                    {
                        let ui = &mut columns[0];
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Локально")
                                    .color(if active_side == SftpSide::Local {
                                        palette.accent
                                    } else {
                                        palette.muted
                                    })
                                    .small(),
                            );
                            if ui.button("↑").on_hover_text("Вверх").clicked() {
                                let parent = local_path
                                    .parent()
                                    .map(|path| path.to_path_buf())
                                    .unwrap_or_else(|| PathBuf::from("/"));
                                actions.push(SftpUiAction::Navigate(
                                    SftpSide::Local,
                                    parent.display().to_string(),
                                ));
                            }
                            if ui.button("Домой").clicked() {
                                actions.push(SftpUiAction::Home(SftpSide::Local));
                            }
                            if ui.button("Обновить").clicked() {
                                actions.push(SftpUiAction::Refresh);
                            }
                        });
                        ui.label(
                            RichText::new(local_path.display().to_string())
                                .monospace()
                                .small()
                                .color(palette.muted),
                        );
                        if local_loading {
                            ui.label(RichText::new("Чтение…").small().color(palette.muted));
                        }
                        if let Some(error) = &local_error {
                            ui.label(RichText::new(error).small().color(palette.danger));
                        }
                        let list_height = (ui.available_height() - 150.0).max(120.0);
                        egui::ScrollArea::vertical()
                            .id_salt("sftp-local-list")
                            .max_height(list_height)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for entry in local_entries.iter().filter(|entry| visible(entry)) {
                                    let label = entry_label(entry);
                                    let selected = local_selected.as_deref()
                                        == Some(entry.name.as_str());
                                    let response =
                                        ui.selectable_label(selected, label);
                                    if response.clicked() {
                                        local_selected = Some(entry.name.clone());
                                        active_side = SftpSide::Local;
                                    }
                                    if response.double_clicked() && entry.is_dir {
                                        actions.push(SftpUiAction::Navigate(
                                            SftpSide::Local,
                                            local_path.join(&entry.name).display().to_string(),
                                        ));
                                    }
                                }
                            });
                    }
                    // Remote pane.
                    {
                        let ui = &mut columns[1];
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Удалённо")
                                    .color(if active_side == SftpSide::Remote {
                                        palette.accent
                                    } else {
                                        palette.muted
                                    })
                                    .small(),
                            );
                            if ui.button("↑").on_hover_text("Вверх").clicked() {
                                actions.push(SftpUiAction::Navigate(
                                    SftpSide::Remote,
                                    sftp::remote_parent(&remote_path),
                                ));
                            }
                            if ui.button("Домой").clicked() {
                                actions.push(SftpUiAction::Home(SftpSide::Remote));
                            }
                            if ui.button("Обновить").clicked() {
                                actions.push(SftpUiAction::Refresh);
                            }
                        });
                        ui.label(
                            RichText::new(if remote_path.is_empty() {
                                "…".to_owned()
                            } else {
                                remote_path.clone()
                            })
                            .monospace()
                            .small()
                            .color(palette.muted),
                        );
                        if remote_loading {
                            ui.label(RichText::new("Чтение…").small().color(palette.muted));
                        }
                        if let Some(error) = &remote_error {
                            ui.label(RichText::new(error).small().color(palette.danger));
                        }
                        let list_height = (ui.available_height() - 150.0).max(120.0);
                        egui::ScrollArea::vertical()
                            .id_salt("sftp-remote-list")
                            .max_height(list_height)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for entry in remote_entries.iter().filter(|entry| visible(entry)) {
                                    let label = entry_label(entry);
                                    let selected = remote_selected.as_deref()
                                        == Some(entry.name.as_str());
                                    let response =
                                        ui.selectable_label(selected, label);
                                    if response.clicked() {
                                        remote_selected = Some(entry.name.clone());
                                        active_side = SftpSide::Remote;
                                    }
                                    if response.double_clicked() && entry.is_dir {
                                        actions.push(SftpUiAction::Navigate(
                                            SftpSide::Remote,
                                            sftp::remote_join(&remote_path, &entry.name),
                                        ));
                                    }
                                }
                            });
                    }
                });
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    let local_selected_is_dir = local_selected.as_ref().is_some_and(|name| {
                        local_entries
                            .iter()
                            .find(|entry| &entry.name == name)
                            .is_some_and(|entry| entry.is_dir)
                    });
                    let remote_selected_is_dir = remote_selected.as_ref().is_some_and(|name| {
                        remote_entries
                            .iter()
                            .find(|entry| &entry.name == name)
                            .is_some_and(|entry| entry.is_dir)
                    });
                    if ui
                        .add_enabled(local_selected.is_some(), egui::Button::new("Загрузить →"))
                        .on_hover_text("Загрузить выбранный локальный файл или каталог")
                        .clicked()
                    {
                        actions.push(SftpUiAction::Upload);
                    }
                    if ui
                        .add_enabled(remote_selected.is_some(), egui::Button::new("← Скачать"))
                        .on_hover_text("Скачать выбранный удалённый файл или каталог")
                        .clicked()
                    {
                        actions.push(SftpUiAction::Download);
                    }
                    if ui.button("Новый каталог").clicked() {
                        actions.push(SftpUiAction::NewDir(active_side));
                    }
                    let active_selected = match active_side {
                        SftpSide::Local => local_selected.clone(),
                        SftpSide::Remote => remote_selected.clone(),
                    };
                    let active_is_dir = match active_side {
                        SftpSide::Local => local_selected_is_dir,
                        SftpSide::Remote => remote_selected_is_dir,
                    };
                    if let Some(name) = &active_selected {
                        if ui.button("Переименовать").clicked() {
                            actions.push(SftpUiAction::Rename(active_side, name.clone()));
                        }
                        if ui.button("Удалить").clicked() {
                            actions.push(SftpUiAction::Delete(
                                active_side,
                                name.clone(),
                                active_is_dir,
                            ));
                        }
                        if active_side == SftpSide::Remote && ui.button("chmod").clicked() {
                            actions.push(SftpUiAction::Chmod(SftpSide::Remote, name.clone()));
                        }
                    }
                });
                ui.add_space(4.0);
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "Очередь передач: {}/{}",
                        jobs.iter()
                            .filter(|job| matches!(job.status, SftpJobStatus::Done))
                            .count(),
                        jobs.len()
                    ))
                    .small()
                    .color(palette.muted),
                );
                for job in jobs.iter().rev().take(5) {
                    ui.horizontal(|ui| {
                        let (status_text, color) = match job.status {
                            SftpJobStatus::Queued => ("в очереди", palette.muted),
                            SftpJobStatus::Running => ("выполняется", palette.accent),
                            SftpJobStatus::Done => ("готово", palette.success),
                            SftpJobStatus::Failed => ("ошибка", palette.danger),
                            SftpJobStatus::Cancelled => ("отменено", palette.warn),
                        };
                        ui.label(RichText::new(&job.title).small().color(palette.text));
                        ui.label(RichText::new(status_text).small().color(color));
                        if matches!(job.status, SftpJobStatus::Queued | SftpJobStatus::Running) {
                            if matches!(job.status, SftpJobStatus::Running) {
                                ui.add(egui::ProgressBar::new(0.0).animate(true));
                            }
                            if ui.button("Отмена").clicked() {
                                actions.push(SftpUiAction::CancelJob(job.id));
                            }
                        }
                        if let Some(message) = &job.message {
                            ui.label(RichText::new(message).small().color(palette.danger));
                        }
                    });
                }
                ui.label(
                    RichText::new(
                        "F5 обновить, F6 переключить панель, F7 каталог, F8 удалить, Enter — войти, Backspace — вверх. Клавиши не перехватываются, пока фокус в терминале.",
                    )
                    .small()
                    .color(palette.muted),
                );
            });

        self.sftp.show_hidden = show_hidden;
        self.sftp.filter = filter;
        self.sftp.local_selected = local_selected;
        self.sftp.remote_selected = remote_selected;
        self.sftp.active_side = active_side;
        self.sftp.local_path = local_path;
        self.sftp.remote_path = remote_path;
        if profile_name != original_profile {
            actions.insert(0, SftpUiAction::OpenProfile(profile_name));
        }
        for action in actions {
            match action {
                SftpUiAction::OpenProfile(name) => self.open_sftp(Some(name)),
                SftpUiAction::Navigate(side, path) => self.sftp_navigate(side, path),
                SftpUiAction::Refresh => self.sftp_refresh(),
                SftpUiAction::Home(side) => self.sftp_home(side),
                SftpUiAction::Close => self.close_sftp(),
                SftpUiAction::Upload => self.sftp_start_upload(),
                SftpUiAction::Download => self.sftp_start_download(),
                SftpUiAction::NewDir(side) => {
                    self.sftp.prompt = Some(SftpPrompt {
                        kind: SftpPromptKind::NewDir(side),
                        text: String::new(),
                        error: None,
                    });
                }
                SftpUiAction::Rename(side, name) => {
                    self.sftp.prompt = Some(SftpPrompt {
                        kind: SftpPromptKind::Rename(side, name.clone()),
                        text: name,
                        error: None,
                    });
                }
                SftpUiAction::Delete(side, name, is_dir) => {
                    self.sftp.prompt = Some(SftpPrompt {
                        kind: SftpPromptKind::Delete(side, name, is_dir),
                        text: String::new(),
                        error: None,
                    });
                }
                SftpUiAction::Chmod(side, name) => {
                    self.sftp.prompt = Some(SftpPrompt {
                        kind: SftpPromptKind::Chmod(side, name),
                        text: "644".to_owned(),
                        error: None,
                    });
                }
                SftpUiAction::CancelJob(id) => self.sftp_cancel_job(id),
            }
        }
    }

    fn search_bar(&mut self, ctx: &egui::Context) {
        if self.terminal_search.is_none() {
            return;
        }
        let palette = self.palette_colors;
        let mut close = false;
        let mut next = false;
        let mut prev = false;
        {
            let search = self.terminal_search.as_mut().expect("checked above");
            egui::Area::new(egui::Id::unique("blazar-search"))
                .order(egui::Order::Foreground)
                .anchor(Align2::RIGHT_TOP, [-16.0, 56.0])
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(palette.menu)
                        .corner_radius(8.0)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .stroke(egui::Stroke::new(1.0, palette.border_control))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Поиск").small().color(palette.muted));
                                let before = search.query.clone();
                                let response = ui.add(
                                    egui::TextEdit::singleline(&mut search.query)
                                        .hint_text("строка в scrollback")
                                        .desired_width(260.0),
                                );
                                if search.needs_focus {
                                    response.request_focus();
                                    search.needs_focus = false;
                                }
                                if response.changed() && before != search.query {
                                    search.active = 0;
                                }
                                if response.lost_focus()
                                    && ctx.input(|i| i.key_pressed(Key::Escape))
                                {
                                    close = true;
                                }
                                let total = search.matches.len();
                                let label = if total == 0 {
                                    "нет совпадений".to_owned()
                                } else {
                                    format!("{}/{}", search.active + 1, total)
                                };
                                ui.label(RichText::new(label).small().color(palette.muted));
                                if ui.button("▲").clicked() {
                                    prev = true;
                                }
                                if ui.button("▼").clicked() {
                                    next = true;
                                }
                                if ui.button("Закрыть").clicked() {
                                    close = true;
                                }
                            });
                        });
                });
        }
        if close {
            if let Some(mut search) = self.terminal_search.take() {
                search.close();
            }
            self.focus_request = self.focused_session;
        } else if next {
            self.search_navigate(false);
        } else if prev {
            self.search_navigate(true);
        }
    }

    fn toast_bar(&mut self, ctx: &egui::Context) {
        let palette = self.palette_colors;
        if let Some(until) = self.toast_until
            && Instant::now() >= until
        {
            self.toast = None;
            self.toast_until = None;
        }
        let toast = self.toast.clone();
        let undo = self.undo.as_ref().map(|state| state.label.clone());
        if toast.is_none() && undo.is_none() {
            return;
        }
        let mut dismiss = false;
        let mut open_events = false;
        let mut undo_clicked = false;
        egui::Area::new(egui::Id::unique("blazar-toast"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, [0.0, -16.0])
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(8.0)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .stroke(egui::Stroke::new(1.0, palette.border_control))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if let Some(notice) = &toast {
                                ui.label(RichText::new(&notice.text).color(if notice.error {
                                    palette.danger
                                } else {
                                    palette.text
                                }));
                                if notice.error && ui.button("Подробнее").clicked() {
                                    open_events = true;
                                }
                            }
                            if let Some(label) = &undo {
                                ui.label(
                                    RichText::new(format!("Действие: {label}"))
                                        .small()
                                        .color(palette.muted),
                                );
                                if ui.button("Отменить").clicked() {
                                    undo_clicked = true;
                                }
                            }
                            if ui.button("×").clicked() {
                                dismiss = true;
                            }
                        });
                    });
            });
        if undo_clicked {
            self.undo_last_action();
        }
        if open_events {
            self.show_events = true;
            self.show_dashboard = false;
        }
        if dismiss {
            self.toast = None;
            self.undo = None;
        }
    }

    fn open_dashboard(&mut self) {
        self.close_floating_windows();
        self.show_dashboard = true;
        self.dashboard_notice = None;
        self.dashboard_selected_hosts.retain(|name| {
            self.cfg
                .profiles
                .iter()
                .any(|profile| &profile.name == name)
        });
        self.probe_all_hosts();
        self.dashboard_probe_at = Instant::now();
    }

    fn open_settings(&mut self, tab: SettingsTab) {
        self.close_floating_windows();
        self.show_settings = true;
        self.settings_tab = tab;
        self.settings_general = self.cfg.general.clone();
        if self.settings_general.ssh_config_path.is_none() {
            self.settings_general.ssh_config_path =
                Some(if self.settings_general.include_ssh_config {
                    "~/.ssh/config".to_owned()
                } else {
                    String::new()
                });
        }
        self.settings_scripts = self.cfg.scripts.clone();
        self.settings_theme = self.cfg.theme.name.clone();
        self.settings_confirm_clear_logs = false;
        self.settings_notice = None;
    }

    fn open_scripts(&mut self) {
        self.close_floating_windows();
        self.show_scripts = true;
        self.scripts_draft = self.cfg.scripts.clone();
        self.scripts_notice = None;
        self.scripts_target = self.active_session_id();
        self.scripts_expanded = vec![false; self.scripts_draft.len()];
        self.scripts_selected = vec![false; self.scripts_draft.len()];
    }

    fn open_quick_connect(&mut self) {
        self.close_floating_windows();
        self.show_quick_connect = true;
        self.quick_connect = QuickConnect::default();
        self.quick_notice = None;
    }

    fn open_manager_for_unsaved(&mut self, session_id: u64) {
        let Some(session) = self.sessions.get(&session_id) else {
            return;
        };
        let mut profile = session.profile.clone();
        // Credentials and keys are intentionally not carried over: the user
        // must re-enter them when saving an ad-hoc host.
        profile.identity = None;
        profile.password = None;
        profile.auth = AuthMode::Key;
        let mut draft = HostDraft::from_profile(usize::MAX, &profile);
        draft.index = None;
        draft.base = profile.clone();
        draft.form.name = if profile.name.trim().is_empty() {
            profile
                .user
                .as_deref()
                .map(|user| format!("{user}@{}", profile.host))
                .unwrap_or_else(|| profile.host.clone())
        } else {
            profile.name.clone()
        };
        draft.form.identity.clear();
        draft.form.password.clear();
        draft.form.auth = AuthMode::Key;
        self.close_floating_windows();
        self.show_manager = true;
        self.manager_tab = ManagerTab::Connections;
        self.manager_draft = Some(draft);
        self.manager_unsaved_session = Some(session_id);
        self.manager_notice = Some(Notice {
            text: "Новый хост не сохранён. Ключи и пароли нужно ввести заново.".into(),
            error: true,
        });
        self.refresh_manager_keys();
    }

    fn open_recording(&self, path: &std::path::Path) {
        let file = std::process::Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if file.is_err()
            && let Some(parent) = path.parent()
        {
            let _ = std::process::Command::new("xdg-open")
                .arg(parent)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        if let Some(parent) = path.parent() {
            let _ = std::process::Command::new("xdg-open")
                .arg(parent)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }

    fn open_sessions(&mut self) {
        self.close_floating_windows();
        self.show_sessions = true;
        self.sessions_notice = None;
    }

    fn update_available_version(&self) -> Option<update::Version> {
        self.update_check
            .as_ref()
            .and_then(UpdateCheck::available_version)
    }

    fn update_menu_label(&self) -> String {
        match self.update_available_version() {
            Some(version) => format!("Обновления · доступно v{version}"),
            None => "Обновления".to_owned(),
        }
    }

    fn request_update_check(&mut self) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        self.update_notice = None;
        self.update_service.check_now();
        self.runtime
            .events
            .push("обновления", Level::Info, "ручная проверка обновлений");
    }

    fn start_update_download(&mut self, release: update::ReleaseInfo) {
        let version = release.version;
        let (tx, rx) = mpsc::channel();
        update::download_in_background(
            self.runtime.ctx.clone(),
            release,
            self.data_dir.clone(),
            tx,
        );
        self.update_download = Some(UpdateDownloadState::Downloading(
            "Подготовка загрузки…".into(),
        ));
        self.update_download_rx = Some(rx);
        self.update_notice = None;
        self.runtime.events.push(
            "обновления",
            Level::Info,
            format!("загрузка обновления v{version}"),
        );
    }

    fn install_staged_update(&mut self, staged: StagedUpdate) {
        let target = match std::env::current_exe() {
            Ok(target) => target,
            Err(err) => {
                self.update_notice = Some(Notice {
                    text: format!("Не удалось определить путь к Blazar: {err}"),
                    error: true,
                });
                return;
            }
        };
        match update::schedule_install(&staged, &target, &self.data_dir, true) {
            Ok(()) => {
                self.runtime.events.push(
                    "обновления",
                    Level::Info,
                    format!(
                        "установка v{}: Blazar закроется, заменит бинарник и перезапустится",
                        staged.version
                    ),
                );
                self.update_notice = Some(Notice {
                    text: format!(
                        "Устанавливаю v{}. Blazar перезапустится автоматически. Конфигурация и настройки не изменяются.",
                        staged.version
                    ),
                    error: false,
                });
                self.runtime.ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Err(err) => {
                self.update_notice = Some(Notice {
                    text: err,
                    error: true,
                });
            }
        }
    }

    fn poll_updates(&mut self) {
        while let Some(check) = self.update_service.try_recv() {
            self.update_checking = false;
            let available = check.available_version();
            let previous = self.update_available_version();
            if let Some(version) = available
                && previous != Some(version)
            {
                self.runtime.events.push(
                    "обновления",
                    Level::Info,
                    format!("доступно обновление Blazar v{version}"),
                );
            }
            self.update_check = Some(check);
        }

        if let Some(rx) = self.update_download_rx.take() {
            let mut keep_receiver = true;
            loop {
                match rx.try_recv() {
                    Ok(InstallEvent::Progress(text)) => {
                        self.update_download = Some(UpdateDownloadState::Downloading(text));
                    }
                    Ok(InstallEvent::Ready(staged)) => {
                        self.update_download = Some(UpdateDownloadState::Ready(staged));
                        keep_receiver = false;
                        break;
                    }
                    Ok(InstallEvent::Failed(error)) => {
                        self.update_download = Some(UpdateDownloadState::Failed(error));
                        keep_receiver = false;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if matches!(
                            self.update_download,
                            Some(UpdateDownloadState::Downloading(_))
                        ) {
                            self.update_download = Some(UpdateDownloadState::Failed(
                                "загрузка неожиданно прервалась".into(),
                            ));
                        }
                        keep_receiver = false;
                        break;
                    }
                }
            }
            if keep_receiver {
                self.update_download_rx = Some(rx);
            }
        }
    }

    fn open_deploy_key(&mut self, key: &SshKeyInfo) {
        self.close_floating_windows();
        self.show_deploy = true;
        self.deploy_key = Some(key.path.clone());
        self.deploy_hosts.clear();
        self.deploy_notice = None;
        self.deploy_mode = DeployMode::Queue;
    }

    fn probe_all_hosts(&mut self) {
        let hosts: Vec<Profile> = self
            .cfg
            .profiles
            .iter()
            .filter(|profile| profile.kind == ProfileKind::Ssh)
            .cloned()
            .collect();
        for profile in hosts {
            self.start_probe(profile);
        }
    }

    fn start_probe(&mut self, profile: Profile) {
        if profile.kind == ProfileKind::Local || profile.host.trim().is_empty() {
            return;
        }
        let name = profile.name.clone();
        if self.probing.contains(&name) {
            return;
        }
        self.probing.insert(name.clone());
        let previous = self.host_probes.get(&name).cloned().unwrap_or_default();
        self.host_probes.insert(
            name,
            HostProbe {
                state: ProbeState::Checking,
                checked_at: previous.checked_at,
                metrics: previous.metrics,
                metrics_error: previous.metrics_error,
            },
        );
        self.probe_queue.push_back(profile);
        self.pump_probes();
    }

    fn pump_probes(&mut self) {
        const MAX_CONCURRENT_PROBES: usize = 8;
        while self.probe_running < MAX_CONCURRENT_PROBES {
            let Some(profile) = self.probe_queue.pop_front() else {
                break;
            };
            self.probe_running += 1;
            let tx = self.probe_tx.clone();
            let jobs = self.metrics_jobs_tx.clone();
            let epoch = self.probe_epoch;
            let name = profile.name.clone();
            thread::spawn(move || {
                let state = probe_profile(&profile);
                let online = matches!(state, ProbeState::Online { .. });
                let checked_at = Some(Local::now().format("%H:%M:%S").to_string());
                let _ = tx.send((
                    epoch,
                    name,
                    HostProbe {
                        state: state.clone(),
                        checked_at: checked_at.clone(),
                        metrics: None,
                        metrics_error: None,
                    },
                ));
                if online && profile.kind == ProfileKind::Ssh {
                    let _ = jobs.send((epoch, profile, state));
                }
            });
        }
    }

    fn pump_metrics(&mut self) {
        const MAX_CONCURRENT_METRICS: usize = 4;
        while self.metrics_running < MAX_CONCURRENT_METRICS {
            let Some((epoch, profile, state)) = self.metrics_queue.pop_front() else {
                break;
            };
            self.metrics_running += 1;
            let tx = self.probe_tx.clone();
            let cfg = self.cfg.clone();
            let data_dir = self.data_dir.clone();
            let name = profile.name.clone();
            thread::spawn(move || {
                let (metrics_data, metrics_error) =
                    match metrics::collect(&profile, &cfg, &data_dir) {
                        Ok(metrics) => (Some(metrics), None),
                        Err(err) => (None, Some(err)),
                    };
                let _ = tx.send((
                    epoch,
                    name,
                    HostProbe {
                        state,
                        checked_at: Some(Local::now().format("%H:%M:%S").to_string()),
                        metrics: metrics_data,
                        metrics_error,
                    },
                ));
            });
        }
    }

    fn poll_probes(&mut self) {
        while let Ok((epoch, name, probe)) = self.probe_rx.try_recv() {
            if epoch != self.probe_epoch {
                // Stale result from a closed dashboard/filter change: drop it
                // but keep concurrency counters accurate.
                let is_metrics = probe.metrics.is_some() || probe.metrics_error.is_some();
                if is_metrics {
                    self.metrics_running = self.metrics_running.saturating_sub(1);
                } else {
                    self.probe_running = self.probe_running.saturating_sub(1);
                }
                self.probing.remove(&name);
                continue;
            }
            let is_metrics = probe.metrics.is_some() || probe.metrics_error.is_some();
            if is_metrics {
                self.metrics_running = self.metrics_running.saturating_sub(1);
            } else {
                self.probe_running = self.probe_running.saturating_sub(1);
                self.probing.remove(&name);
            }
            self.host_probes.insert(name, probe);
        }
        while let Ok((epoch, profile, state)) = self.metrics_jobs_rx.try_recv() {
            if epoch == self.probe_epoch {
                self.metrics_queue.push_back((epoch, profile, state));
            }
        }
        self.pump_probes();
        self.pump_metrics();
    }

    fn cancel_dashboard_probes(&mut self) {
        self.probe_epoch = self.probe_epoch.wrapping_add(1);
        self.probe_queue.clear();
        self.metrics_queue.clear();
    }

    fn open_manager(&mut self, tab: ManagerTab) {
        self.show_manager = true;
        self.manager_tab = tab;
        self.palette_open = false;
        self.show_export = false;
        self.show_settings = false;
        self.show_sessions = false;
        self.show_deploy = false;
        self.show_scripts = false;
        self.show_quick_connect = false;
        self.manager_delete_confirm = false;
        self.manager_unsaved_session = None;
        self.manager_notice = None;
        self.manager_filter.clear();
        self.refresh_manager_keys();

        let valid_draft = self
            .manager_draft
            .as_ref()
            .is_some_and(|draft| match draft.index {
                Some(index) => index < self.cfg.profiles.len(),
                None => true,
            });
        if !valid_draft {
            self.manager_draft = None;
        }
        if self.manager_draft.is_none()
            && let Some((index, profile)) = self.cfg.profiles.iter().enumerate().next()
        {
            self.manager_draft = Some(HostDraft::from_profile(index, profile));
        }
    }

    fn refresh_manager_keys(&mut self) {
        self.manager_keys = keys::scan_keys();
        if let Some(selected) = self.manager_key_selected.clone() {
            if !self.manager_keys.iter().any(|key| key.path == selected) {
                self.manager_key_selected = self.manager_keys.first().map(|key| key.path.clone());
                self.manager_key_reveal_private = false;
            }
        } else {
            self.manager_key_selected = self.manager_keys.first().map(|key| key.path.clone());
        }
    }

    fn open_new_window(&mut self) {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(err) => {
                self.runtime.events.push(
                    "окно",
                    Level::Error,
                    format!("Не удалось определить путь к Blazar: {err}"),
                );
                return;
            }
        };
        let mut command = std::process::Command::new(exe);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env("BLAZAR_NO_RESTORE", "1")
            .env("BLAZAR_NO_WORKSPACE", "1");
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("BLAZAR_DEMO_")
                || name == "BLAZAR_SCREENSHOT"
                || name == "BLAZAR_SCREENSHOT_DELAY_MS"
            {
                command.env_remove(key);
            }
        }
        let result = command.spawn();
        match result {
            Ok(_) => self
                .runtime
                .events
                .push("окно", Level::Info, "Открыто новое окно Blazar."),
            Err(err) => self.runtime.events.push(
                "окно",
                Level::Error,
                format!("Не удалось открыть новое окно: {err}"),
            ),
        }
    }

    fn rebuild_profiles(&mut self) {
        self.profiles = config::selectable_profiles(&self.cfg);
        if self.last_profile_idx >= self.profiles.len() {
            self.last_profile_idx = 0;
        }
    }

    fn toggle_theme(&mut self) {
        self.cfg.theme.name = crate::design::next_theme(&self.cfg.theme.name).to_owned();
        self.palette_colors = Palette::for_theme(&self.cfg.theme.name);
        self.theme = Theme::by_name(&self.cfg.theme.name);
        self.settings_theme = self.cfg.theme.name.clone();
        design::apply(
            &self.runtime.ctx,
            &self.cfg.theme.name,
            self.cfg.general.ui_font_size,
        );
        let cfg_for_save = self.cfg.clone();
        if let Err(err) = self.save_config_guarded(&cfg_for_save) {
            self.runtime.events.push(
                "конфиг",
                Level::Error,
                format!("Не удалось сохранить тему: {err}"),
            );
        }
        self.runtime.ctx.request_repaint();
    }

    fn manager_save(&mut self) {
        let Some(draft) = self.manager_draft.clone() else {
            return;
        };
        let profile = match draft.form.to_profile(&draft.base) {
            Ok(profile) => profile,
            Err(err) => {
                self.manager_notice = Some(Notice {
                    text: err,
                    error: true,
                });
                return;
            }
        };
        if self
            .cfg
            .profiles
            .iter()
            .enumerate()
            .any(|(index, existing)| {
                Some(index) != draft.index && existing.name.eq_ignore_ascii_case(&profile.name)
            })
        {
            self.manager_notice = Some(Notice {
                text: "Подключение с таким названием уже есть.".into(),
                error: true,
            });
            return;
        }

        let mut new_cfg = self.cfg.clone();
        let new_index = match draft.index {
            Some(index) if index < new_cfg.profiles.len() => {
                new_cfg.profiles[index] = profile;
                index
            }
            Some(_) => {
                self.manager_notice = Some(Notice {
                    text: "Подключение не найдено в конфиге.".into(),
                    error: true,
                });
                return;
            }
            None => {
                new_cfg.profiles.push(profile);
                new_cfg.profiles.len() - 1
            }
        };
        match self.save_config_guarded(&new_cfg) {
            Ok(()) => {
                let saved = new_cfg.profiles[new_index].clone();
                self.cfg = new_cfg;
                self.rebuild_profiles();
                self.manager_draft = Some(HostDraft::from_profile(new_index, &saved));
                self.manager_delete_confirm = false;
                if let Some(session_id) = self.manager_unsaved_session.take()
                    && let Some(session) = self.sessions.get_mut(&session_id)
                    && session.profile.kind == saved.kind
                    && session.profile.host == saved.host
                    && session.profile.user == saved.user
                    && session.profile.port == saved.port
                {
                    session.profile_name = saved.name.clone();
                    session.base_title = saved.name.clone();
                }
                self.refresh_tab_titles();
                self.manager_notice = Some(Notice {
                    text: format!("Подключение «{}» сохранено.", saved.name),
                    error: false,
                });
                self.runtime.events.push(
                    "конфиг",
                    Level::Info,
                    format!("Подключение «{}» сохранено.", saved.name),
                );
            }
            Err(err) => {
                self.manager_notice = Some(Notice {
                    text: err,
                    error: true,
                });
            }
        }
    }

    fn manager_delete(&mut self) {
        let Some(draft) = self.manager_draft.clone() else {
            return;
        };
        let Some(index) = draft.index else {
            self.manager_draft = Some(HostDraft::new());
            self.manager_delete_confirm = false;
            return;
        };
        if index >= self.cfg.profiles.len() {
            self.manager_notice = Some(Notice {
                text: "Подключение не найдено.".into(),
                error: true,
            });
            self.manager_delete_confirm = false;
            return;
        }
        let mut new_cfg = self.cfg.clone();
        let removed = new_cfg.profiles.remove(index);
        let removed_name = removed.name.clone();
        match self.save_config_guarded(&new_cfg) {
            Ok(()) => {
                self.cfg = new_cfg;
                self.rebuild_profiles();
                let next_index = if index < self.cfg.profiles.len() {
                    Some(index)
                } else if index > 0 {
                    Some(index - 1)
                } else {
                    None
                };
                let next = next_index.map(|i| HostDraft::from_profile(i, &self.cfg.profiles[i]));
                self.manager_draft = next;
                self.manager_delete_confirm = false;
                self.manager_notice = Some(Notice {
                    text: format!("Подключение «{removed_name}» удалено."),
                    error: false,
                });
                self.runtime.events.push(
                    "конфиг",
                    Level::Info,
                    format!("Подключение «{removed_name}» удалено."),
                );
            }
            Err(err) => {
                self.manager_notice = Some(Notice {
                    text: err,
                    error: true,
                });
            }
        }
    }

    fn generate_manager_key(&mut self) {
        match keys::generate_key(&self.keygen) {
            Ok(key) => {
                let short = keys::short_path(&key.path);
                self.manager_keys = keys::scan_keys();
                self.manager_key_selected = Some(key.path.clone());
                self.manager_key_reveal_private = false;
                self.keygen.name = keys::unique_key_name_in(&keys::ssh_dir(), "id_ed25519");
                self.keygen.passphrase.clear();
                if let Some(draft) = self.manager_draft.as_mut()
                    && draft.form.identity.trim().is_empty()
                {
                    draft.form.identity = short.clone();
                }
                self.manager_notice = Some(Notice {
                    text: format!("Ключ создан: {short}"),
                    error: false,
                });
            }
            Err(err) => {
                self.keygen.passphrase.clear();
                self.manager_notice = Some(Notice {
                    text: err,
                    error: true,
                });
            }
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        let palette = self.palette_colors;
        let tab_rows: Vec<(u64, String, bool, bool)> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                (
                    tab.id,
                    self.tab_display_title(tab),
                    index == self.active_tab,
                    tab.custom_title.is_some(),
                )
            })
            .collect();
        let mut tab_rects: Vec<(u64, egui::Rect)> = Vec::new();
        let mut drag_started_tab: Option<u64> = None;
        let update_available = self.update_available_version();

        egui::Panel::top("blazar-top")
            .exact_size(design::scaled(design::HEIGHT_TOPBAR))
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(10, 8)),
            )
            .show(ui, |ui| {
                // The custom top bar doubles as the window title bar. This
                // background interaction lets the user drag the window from
                // any empty part of the bar; child tabs and buttons are added
                // later and keep their own clicks.
                let drag_rect = ui.available_rect_before_wrap();
                let titlebar = ui.interact(
                    drag_rect,
                    egui::Id::unique("blazar-titlebar-drag"),
                    egui::Sense::click_and_drag(),
                );
                if titlebar.drag_started() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
                }
                if titlebar.double_clicked() {
                    let fullscreen =
                        ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
                    if fullscreen {
                        ui.ctx().send_viewport_cmd(ViewportCommand::Fullscreen(false));
                    } else {
                        let maximized =
                            ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                        ui.ctx()
                            .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
                    }
                }
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.spacing_mut().interact_size.y =
                    design::scaled(design::HEIGHT_TAB).max(28.0);
                let available = ui.available_width();
                let actions_width = 9.0 * 32.0 + 8.0 * 4.0;
                let left_width = (available - actions_width - 8.0).max(220.0);
                ui.horizontal_centered(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_width, 32.0),
                        EguiLayout::left_to_right(Align::Center),
                        |ui| {
                            let menu = design::icon_button(
                                ui,
                                &palette,
                                design::Icon::Menu,
                                false,
                                "Меню",
                            );
                            egui::Popup::menu(&menu)
                                .show(|ui| self.main_menu_items(ui, cmds));
                            let brand = design::brand_button(ui, &palette)
                                .on_hover_text("Открыть дашборд (Ctrl+Shift+D)");
                            if brand.drag_started() {
                                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
                            } else if brand.clicked() {
                                cmds.push(Cmd::OpenDashboard);
                            }
                            ui.add_space(4.0);
                            let tabs_width = (ui.available_width() - 40.0).max(80.0);
                            egui::ScrollArea::horizontal()
                                .id_salt("blazar-tab-scroll")
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                )
                                .max_width(tabs_width)
                                .auto_shrink([true, true])
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        for (tab_id, title, active, has_custom) in &tab_rows {
                                            let (selected, close, response) = design::tab_pill(
                                                ui,
                                                &palette,
                                                *tab_id,
                                                title,
                                                *active,
                                            );
                                            tab_rects.push((*tab_id, response.rect));
                                            if response.drag_started() {
                                                drag_started_tab = Some(*tab_id);
                                            }
                                            response.context_menu(|ui| {
                                                if ui
                                                    .button("Переименовать…")
                                                    .on_hover_text(
                                                        "Задать имя вкладки. Для вкладки с несколькими терминалами оно заменяет название полностью.",
                                                    )
                                                    .clicked()
                                                {
                                                    cmds.push(Cmd::RenameTab(*tab_id));
                                                    egui::Popup::close_all(ui.ctx());
                                                }
                                                if *has_custom
                                                    && ui.button("Сбросить имя").clicked()
                                                {
                                                    cmds.push(Cmd::ResetTabTitle(*tab_id));
                                                    egui::Popup::close_all(ui.ctx());
                                                }
                                                if ui.button("Переместить влево").clicked() {
                                                    cmds.push(Cmd::MoveTab {
                                                        tab_id: *tab_id,
                                                        offset: -1,
                                                    });
                                                    egui::Popup::close_all(ui.ctx());
                                                }
                                                if ui.button("Переместить вправо").clicked() {
                                                    cmds.push(Cmd::MoveTab {
                                                        tab_id: *tab_id,
                                                        offset: 1,
                                                    });
                                                    egui::Popup::close_all(ui.ctx());
                                                }
                                                ui.separator();
                                                if ui.button("Сохранить вкладку…").clicked() {
                                                    cmds.push(Cmd::SaveTab(*tab_id));
                                                    egui::Popup::close_all(ui.ctx());
                                                }
                                                ui.separator();
                                                if ui.button("Закрыть вкладку").clicked() {
                                                    cmds.push(Cmd::CloseTab(*tab_id));
                                                    egui::Popup::close_all(ui.ctx());
                                                }
                                            });
                                            if close {
                                                cmds.push(Cmd::CloseTab(*tab_id));
                                            } else if selected {
                                                cmds.push(Cmd::SelectTab(*tab_id));
                                            }
                                        }
                                    });
                                });
                            let plus = design::icon_button(
                                ui,
                                &palette,
                                design::Icon::Plus,
                                false,
                                "Новая вкладка",
                            );
                            egui::Popup::menu(&plus)
                                .show(|ui| self.profile_menu_items(ui, cmds, true));
                        },
                    );
                    ui.add_space(6.0);
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        let fullscreen = ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
                        let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                        let close = design::window_button(
                            ui,
                            &palette,
                            design::Icon::Close,
                            "Закрыть окно",
                        );
                        if close.clicked() {
                            cmds.push(Cmd::Quit);
                        }
                        let maximize = design::window_button(
                            ui,
                            &palette,
                            if fullscreen || maximized {
                                design::Icon::Restore
                            } else {
                                design::Icon::Maximize
                            },
                            if fullscreen {
                                "Выйти из полноэкранного режима"
                            } else if maximized {
                                "Восстановить окно"
                            } else {
                                "Развернуть окно"
                            },
                        );
                        if maximize.clicked() {
                            if fullscreen {
                                ui.ctx()
                                    .send_viewport_cmd(ViewportCommand::Fullscreen(false));
                            } else {
                                ui.ctx()
                                    .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
                            }
                        }
                        let minimize = design::window_button(
                            ui,
                            &palette,
                            design::Icon::Minimize,
                            "Свернуть окно",
                        );
                        if minimize.clicked() {
                            ui.ctx()
                                .send_viewport_cmd(ViewportCommand::Minimized(true));
                        }
                        ui.add_space(4.0);
                        ui.separator();
                        let sidebar_button = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Sidebar,
                            self.cfg.general.show_sidebar,
                            "Панель закладок и истории",
                        );
                        if sidebar_button.clicked() {
                            cmds.push(Cmd::ToggleSidebar);
                        }
                        let info_button = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Info,
                            self.cfg.general.show_host_info,
                            "Информация о хосте",
                        );
                        if info_button.clicked() {
                            cmds.push(Cmd::ToggleHostInfo);
                        }
                        let sftp_button = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Folder,
                            self.sftp.open,
                            "SFTP и файловый менеджер",
                        );
                        if sftp_button.clicked() {
                            cmds.push(Cmd::OpenSftp { profile: None });
                        }
                        let settings_tooltip = match &update_available {
                            Some(version) => format!(
                                "Настройки и горячие клавиши (Ctrl+,) · доступно обновление v{version}"
                            ),
                            None => "Настройки и горячие клавиши (Ctrl+,)".to_owned(),
                        };
                        let settings = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Settings,
                            self.show_settings || update_available.is_some(),
                            &settings_tooltip,
                        );
                        if update_available.is_some() {
                            ui.painter().circle_filled(
                                settings.rect.max - egui::vec2(6.0, 6.0),
                                4.0,
                                palette.accent,
                            );
                        }
                        if settings.clicked() {
                            cmds.push(Cmd::OpenSettings(SettingsTab::General));
                        }
                        let events = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Events,
                            self.show_events,
                            "События",
                        );
                        if events.clicked() {
                            cmds.push(Cmd::ToggleEvents);
                        }
                        let scripts = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Scripts,
                            self.show_scripts,
                            "Скрипты",
                        );
                        if scripts.clicked() {
                            cmds.push(Cmd::OpenScripts);
                        }
                        let server = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Server,
                            self.show_manager,
                            "Подключения (Ctrl+Shift+H)",
                        );
                        if server.clicked() {
                            cmds.push(Cmd::OpenManager(ManagerTab::Connections));
                        }
                        let broadcast = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Broadcast,
                            self.broadcast,
                            "Синхронный ввод: клавиши уходят во все панели активной вкладки (Ctrl+Shift+B)",
                        );
                        if broadcast.clicked() {
                            cmds.push(Cmd::ToggleBroadcast);
                        }
                        let split = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Split,
                            false,
                            "Разделить панель (по умолчанию — локальная оболочка)",
                        );
                        egui::Popup::menu(&split)
                            .show(|ui| self.split_menu_items(ui, cmds));
                    });
                });
            });
        if let Some(drag_id) = self.dragging_tab
            && let Some(position) = ui.ctx().input(|input| input.pointer.interact_pos())
            && let Some((target_id, rect)) = tab_rects
                .iter()
                .find(|(id, rect)| *id != drag_id && rect.contains(position))
                .cloned()
        {
            let _ = target_id;
            let x = rect.max.x + 1.0;
            ui.painter().line_segment(
                [egui::pos2(x, rect.min.y), egui::pos2(x, rect.max.y)],
                egui::Stroke::new(2.0, palette.accent),
            );
        }
        self.tab_rects = tab_rects;
        if let Some(id) = drag_started_tab {
            self.dragging_tab = Some(id);
        }
    }

    fn handle_tab_drag(&mut self, ctx: &egui::Context) {
        let pointer = ctx.input(|input| input.pointer.interact_pos());
        let released = ctx.input(|input| input.pointer.any_released());
        if !released {
            return;
        }
        if let Some(drag_id) = self.dragging_tab.take()
            && let Some(position) = pointer
            && let Some((target_id, _)) = self
                .tab_rects
                .iter()
                .find(|(_, rect)| rect.contains(position))
                .cloned()
            && target_id != drag_id
        {
            let active_id = self.tabs.get(self.active_tab).map(|tab| tab.id);
            if let Some(from) = self.tabs.iter().position(|tab| tab.id == drag_id) {
                let moved = self.tabs.remove(from);
                // Insert after the target tab, not swap: A onto C gives B C A D.
                let target_pos = self
                    .tabs
                    .iter()
                    .position(|tab| tab.id == target_id)
                    .map(|index| index + 1)
                    .unwrap_or(self.tabs.len());
                self.tabs.insert(target_pos, moved);
                if let Some(active_id) = active_id {
                    self.active_tab = self
                        .tabs
                        .iter()
                        .position(|tab| tab.id == active_id)
                        .unwrap_or(0);
                }
                self.focus_request = self
                    .tabs
                    .get(self.active_tab)
                    .and_then(|tab| tab.layout.first_leaf());
                self.focused_session = self.focus_request;
                self.refresh_tab_titles();
            }
        }
        if let Some(session_id) = self.dragging_pane.take() {
            if let Some(position) = pointer
                && let Some((target_id, _)) = self
                    .tab_rects
                    .iter()
                    .find(|(_, rect)| rect.contains(position))
                    .cloned()
            {
                self.move_pane_to_tab(session_id, target_id);
            } else {
                self.dragging_pane = Some(session_id);
            }
        }
    }

    fn move_pane_to_tab(&mut self, session_id: u64, target_tab_id: u64) {
        let Some(source_index) = self
            .tabs
            .iter()
            .position(|tab| tab.layout.contains(session_id))
        else {
            return;
        };
        if self.tabs[source_index].id == target_tab_id {
            return;
        }
        let source_layout = self.tabs[source_index].layout.clone();
        let (remaining, removed) = source_layout.remove_leaf(session_id);
        if !removed {
            return;
        }
        match remaining {
            Some(layout) => self.tabs[source_index].layout = layout,
            None => {
                self.tabs.remove(source_index);
                if self.active_tab >= self.tabs.len() {
                    self.active_tab = self.tabs.len().saturating_sub(1);
                }
            }
        }
        let Some(target_index) = self.tabs.iter().position(|tab| tab.id == target_tab_id) else {
            return;
        };
        let target_layout = self.tabs[target_index].layout.clone();
        self.tabs[target_index].layout = Layout::Split {
            dir: SplitDir::Horizontal,
            ratio: 0.5,
            first: Box::new(Layout::Leaf(session_id)),
            second: Box::new(target_layout),
        };
        self.active_tab = self
            .tabs
            .iter()
            .position(|tab| tab.id == target_tab_id)
            .unwrap_or(0);
        self.focus_request = Some(session_id);
        self.focused_session = Some(session_id);
        self.show_dashboard = false;
        self.refresh_tab_titles();
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!("терминал {session_id} перенесён в другую вкладку"),
        );
    }

    fn main_menu_items(&self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        if ui.button("Палитра команд (Ctrl+P)").clicked() {
            cmds.push(Cmd::OpenPalette);
            egui::Popup::close_all(ui.ctx());
        }
        ui.separator();
        ui.menu_button("Терминал и вкладки", |ui| {
            ui.menu_button("Новая вкладка", |ui| {
                self.profile_menu_items(ui, cmds, true);
            });
            ui.menu_button("Разделить вправо", |ui| {
                self.profile_menu_items_split(ui, cmds, SplitDir::Horizontal);
            });
            ui.menu_button("Разделить вниз", |ui| {
                self.profile_menu_items_split(ui, cmds, SplitDir::Vertical);
            });
            ui.separator();
            if ui.button("Сетка 2×2 (Ctrl+Shift+4)").clicked() {
                cmds.push(Cmd::SplitFour);
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("2 сверху + 1 снизу").clicked() {
                cmds.push(Cmd::TwoTopOneBottom);
                egui::Popup::close_all(ui.ctx());
            }
            ui.separator();
            if ui.button("Закрыть активную панель").clicked() {
                cmds.push(Cmd::CloseActivePane);
                egui::Popup::close_all(ui.ctx());
            }
            if ui
                .button("Закрыть активную вкладку (Ctrl+Shift+W)")
                .clicked()
            {
                cmds.push(Cmd::CloseActiveTab);
                egui::Popup::close_all(ui.ctx());
            }
        });
        ui.menu_button("Хосты и сессии", |ui| {
            if ui.button("Дашборд (Ctrl+Shift+D)").clicked() {
                cmds.push(Cmd::OpenDashboard);
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Менеджер подключений (Ctrl+Shift+H)").clicked() {
                cmds.push(Cmd::OpenManager(ManagerTab::Connections));
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Ключи SSH (Ctrl+Shift+K)").clicked() {
                cmds.push(Cmd::OpenManager(ManagerTab::Keys));
                egui::Popup::close_all(ui.ctx());
            }
            ui.separator();
            if ui.button("Сессии и история (Ctrl+Shift+S)").clicked() {
                cmds.push(Cmd::OpenSessions);
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("SFTP и файловый менеджер").clicked() {
                cmds.push(Cmd::OpenSftp { profile: None });
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Импорт профилей…").clicked() {
                cmds.push(Cmd::OpenImportProfiles);
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Новый хост…").clicked() {
                cmds.push(Cmd::OpenQuickConnect);
                egui::Popup::close_all(ui.ctx());
            }
        });
        ui.menu_button("Скрипты и автоматизация", |ui| {
            if ui.button("Скрипты").clicked() {
                cmds.push(Cmd::OpenScripts);
                egui::Popup::close_all(ui.ctx());
            }
            if ui
                .button(if self.broadcast {
                    "Выключить синхронный ввод"
                } else {
                    "Синхронный ввод во все панели"
                })
                .on_hover_text(
                    "Синхронный ввод (broadcast) отправляет каждую нажатую клавишу во все панели активной вкладки. Удобно для одинаковых команд на нескольких хостах.",
                )
                .clicked()
            {
                cmds.push(Cmd::ToggleBroadcast);
                egui::Popup::close_all(ui.ctx());
            }
            if ui
                .button(if self.show_events {
                    "Скрыть панель событий"
                } else {
                    "Показать панель событий"
                })
                .clicked()
            {
                cmds.push(Cmd::ToggleEvents);
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Экспорт доказательств (Ctrl+Shift+E)").clicked() {
                cmds.push(Cmd::OpenExport);
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Отметить момент в evidence").clicked() {
                cmds.push(Cmd::OpenMarkMoment);
                egui::Popup::close_all(ui.ctx());
            }
        });
        ui.menu_button("Настройки", |ui| {
            if ui.button("Настройки (Ctrl+,)").clicked() {
                cmds.push(Cmd::OpenSettings(SettingsTab::General));
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Горячие клавиши").clicked() {
                cmds.push(Cmd::OpenSettings(SettingsTab::Hotkeys));
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button(self.update_menu_label()).clicked() {
                cmds.push(Cmd::OpenSettings(SettingsTab::Updates));
                egui::Popup::close_all(ui.ctx());
            }
            ui.separator();
            if ui
                .button(format!(
                    "Тема: {} (следующая)",
                    crate::design::theme_label(&self.cfg.theme.name)
                ))
                .clicked()
            {
                cmds.push(Cmd::ToggleTheme);
                egui::Popup::close_all(ui.ctx());
            }
        });
        ui.menu_button("Окно", |ui| {
            if ui.button("Новое окно (Ctrl+Shift+N)").clicked() {
                cmds.push(Cmd::NewWindow);
                egui::Popup::close_all(ui.ctx());
            }
            ui.separator();
            if ui.button("Выход").clicked() {
                cmds.push(Cmd::Quit);
                egui::Popup::close_all(ui.ctx());
            }
        });
        ui.separator();
        ui.label(
            RichText::new(format!("Blazar {}", env!("CARGO_PKG_VERSION")))
                .color(self.palette_colors.muted)
                .small(),
        );
    }

    fn profile_menu_items(&self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>, new_tab: bool) {
        for (index, profile) in self.profiles.iter().enumerate() {
            let label = format!("{}  ·  {}", profile.name, profile.subtitle());
            if ui.button(label).clicked() {
                cmds.push(if new_tab {
                    Cmd::NewTab(index)
                } else {
                    Cmd::NewPaneActive(index)
                });
                egui::Popup::close_all(ui.ctx());
            }
        }
        ui.separator();
        if ui
            .button("Новый хост…")
            .on_hover_text("Подключиться к хосту, которого нет в списке")
            .clicked()
        {
            cmds.push(Cmd::OpenQuickConnect);
            egui::Popup::close_all(ui.ctx());
        }
    }

    fn profile_menu_items_split(&self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>, dir: SplitDir) {
        for (index, profile) in self.profiles.iter().enumerate() {
            let label = format!("{}  ·  {}", profile.name, profile.subtitle());
            if ui.button(label).clicked() {
                cmds.push(Cmd::SplitPane {
                    target: None,
                    profile: index,
                    dir,
                });
                egui::Popup::close_all(ui.ctx());
            }
        }
    }

    fn split_menu_items(&self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        let Some(local) = self.local_profile_index() else {
            return;
        };
        if ui.button("Локальная оболочка → вправо (1×2)").clicked() {
            cmds.push(Cmd::SplitPane {
                target: None,
                profile: local,
                dir: SplitDir::Horizontal,
            });
            egui::Popup::close_all(ui.ctx());
        }
        if ui.button("Локальная оболочка ↓ вниз").clicked() {
            cmds.push(Cmd::SplitPane {
                target: None,
                profile: local,
                dir: SplitDir::Vertical,
            });
            egui::Popup::close_all(ui.ctx());
        }
        if ui.button("Сетка 2×2").clicked() {
            cmds.push(Cmd::SplitFour);
            egui::Popup::close_all(ui.ctx());
        }
        if ui.button("2 сверху + 1 снизу").clicked() {
            cmds.push(Cmd::TwoTopOneBottom);
            egui::Popup::close_all(ui.ctx());
        }
        ui.separator();
        ui.menu_button("Подключить хост → вправо", |ui| {
            self.host_menu_items(ui, cmds, SplitDir::Horizontal, "вправо");
        });
        ui.menu_button("Подключить хост ↓ вниз", |ui| {
            self.host_menu_items(ui, cmds, SplitDir::Vertical, "вниз");
        });
    }

    fn host_menu_items(
        &self,
        ui: &mut egui::Ui,
        cmds: &mut Vec<Cmd>,
        dir: SplitDir,
        direction: &str,
    ) {
        let mut found = false;
        for (index, profile) in self.profiles.iter().enumerate() {
            if profile.kind != ProfileKind::Ssh {
                continue;
            }
            found = true;
            if ui
                .button(format!("{}  ·  {}", profile.name, profile.subtitle()))
                .clicked()
            {
                cmds.push(Cmd::SplitPane {
                    target: None,
                    profile: index,
                    dir,
                });
                egui::Popup::close_all(ui.ctx());
            }
        }
        if !found {
            ui.label(
                RichText::new(format!(
                    "Нет SSH-хостов. Добавьте в менеджере подключений ({direction})."
                ))
                .small()
                .color(self.palette_colors.muted),
            );
        }
    }

    fn status_bar(&self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        let palette = self.palette_colors;
        let recording = self
            .active_session_id()
            .and_then(|id| self.sessions.get(&id))
            .and_then(|session| session.recording_path.clone());

        egui::Panel::bottom("blazar-status")
            .exact_size(design::scaled(design::HEIGHT_STATUSBAR).max(28.0))
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.spacing_mut().interact_size.y = 24.0;
                ui.spacing_mut().button_padding = egui::vec2(4.0, 1.0);
                ui.horizontal_centered(|ui| {
                    let session_id = self.active_session_id();
                    if let Some(session) = session_id.and_then(|id| self.sessions.get(&id)) {
                        let status = session
                            .status
                            .lock()
                            .map(|status| status.clone())
                            .unwrap_or(SessionStatus::Running);
                        let (dot_color, status_text, status_color) = match status {
                            SessionStatus::Running => {
                                (palette.success, "запущено".to_owned(), palette.success)
                            }
                            SessionStatus::Exited { code, signal } => {
                                let text = signal
                                    .as_deref()
                                    .map(|signal| format!("завершено (сигнал {signal})"))
                                    .unwrap_or_else(|| format!("завершено (код {code})"));
                                let color = if code == 0 && signal.is_none() {
                                    palette.muted
                                } else {
                                    palette.danger
                                };
                                (color, text, color)
                            }
                        };
                        design::status_dot(ui, dot_color);
                        ui.label(RichText::new(status_text).color(status_color).small());
                        ui.label(RichText::new(session.title()).color(palette.text).small());
                        ui.label(
                            RichText::new(session.profile.subtitle())
                                .color(palette.muted)
                                .small(),
                        );
                        let elapsed = Local::now()
                            .signed_duration_since(session.started_at)
                            .num_seconds()
                            .max(0);
                        ui.label(
                            RichText::new(format!(
                                "{:02}:{:02}:{:02}",
                                elapsed / 3600,
                                (elapsed % 3600) / 60,
                                elapsed % 60
                            ))
                            .monospace()
                            .small()
                            .color(palette.muted),
                        );
                    } else {
                        ui.label(RichText::new("Нет сессии").color(palette.muted).small());
                    }

                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Экспорт").small().color(palette.muted),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Экспорт доказательств")
                            .clicked()
                        {
                            cmds.push(Cmd::OpenExport);
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Скрипты").small().color(
                                    if self.show_scripts {
                                        palette.accent
                                    } else {
                                        palette.muted
                                    },
                                ))
                                .frame(false),
                            )
                            .on_hover_text("Открыть список скриптов и запустить их в терминале")
                            .clicked()
                        {
                            cmds.push(Cmd::OpenScripts);
                        }
                        let events_count = self.events_for_active_tab().len();
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(format!("События {events_count}"))
                                        .small()
                                        .color(if events_count > 0 {
                                            palette.accent
                                        } else {
                                            palette.muted
                                        }),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Показать или скрыть панель событий")
                            .clicked()
                        {
                            cmds.push(Cmd::ToggleEvents);
                        }
                        if let Some(path) = &recording {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!(
                                            "запись {}",
                                            path.file_name().unwrap_or_default().to_string_lossy()
                                        ))
                                        .small()
                                        .color(palette.accent),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text(format!(
                                    "Открыть файл и каталог: {}",
                                    path.display()
                                ))
                                .clicked()
                            {
                                cmds.push(Cmd::OpenRecording(path.clone()));
                            }
                            design::status_dot(ui, palette.danger);
                        }
                        if self.broadcast {
                            egui::Frame::NONE
                                .fill(Palette::tint(palette.warn, 32))
                                .corner_radius(4.0)
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("синхронный ввод")
                                            .color(palette.warn)
                                            .small(),
                                    )
                                    .on_hover_text("Клавиши уходят во все панели активной вкладки");
                                });
                        }
                    });
                });
            });
    }

    fn events_panel(&self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        let palette = self.palette_colors;
        let mut events = self.events_for_active_tab();
        let app_events: Vec<crate::events::EventEntry> = self
            .runtime
            .events
            .snapshot()
            .into_iter()
            .filter(|event| event.session_id.is_none())
            .collect();
        events.extend(app_events);
        events.sort_by(|left, right| {
            (&left.date, &left.time)
                .cmp(&(&right.date, &right.time))
                .then_with(|| left.text.cmp(&right.text))
        });
        let count = events.len();
        let multi = self
            .tabs
            .get(self.active_tab)
            .is_some_and(|tab| tab.layout.leaf_count() > 1);
        egui::Panel::right("blazar-events")
            .resizable(true)
            .default_size(400.0)
            .min_size(280.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(10, 8)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("События")
                            .size(design::scaled(15.0))
                            .color(palette.text),
                    );
                    ui.label(
                        RichText::new(count.to_string())
                            .color(palette.muted)
                            .small(),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        let close = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Close,
                            false,
                            "Скрыть события",
                        );
                        if close.clicked() {
                            cmds.push(Cmd::ToggleEvents);
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Очистить").small().color(palette.muted),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            cmds.push(Cmd::ClearEvents);
                        }
                    });
                });
                ui.label(
                    RichText::new("активная вкладка и события приложения")
                        .small()
                        .color(palette.muted),
                );
                if let Some(path) = self.runtime.events.file_path() {
                    ui.label(
                        RichText::new(format!(
                            "общий журнал: {}",
                            path.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        ))
                        .small()
                        .color(palette.muted),
                    )
                    .on_hover_text(path.display().to_string());
                }
                ui.separator();
                if events.is_empty() {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("Событий пока нет").color(palette.text));
                        ui.label(
                            RichText::new(
                                "Команды, сессии, закрытия, хуки и триггеры появятся здесь.",
                            )
                            .color(palette.muted)
                            .small(),
                        );
                    });
                    return;
                }
                let start = events.len().saturating_sub(500);
                egui::ScrollArea::vertical()
                    .id_salt("blazar-event-scroll")
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut groups: Vec<(String, Vec<&crate::events::EventEntry>)> = Vec::new();
                        for event in &events[start..] {
                            if let Some((_, list)) =
                                groups.iter_mut().find(|(date, _)| date == &event.date)
                            {
                                list.push(event);
                            } else {
                                groups.push((event.date.clone(), vec![event]));
                            }
                        }
                        for (date, list) in groups {
                            egui::CollapsingHeader::new(
                                RichText::new(&date)
                                    .monospace()
                                    .small()
                                    .color(palette.muted),
                            )
                            .id_salt(("blazar-event-date", &date))
                            .default_open(true)
                            .show(ui, |ui| {
                                for event in list {
                                    let (color, message_color) = match event.level {
                                        Level::Error => (palette.danger, palette.danger),
                                        Level::Warn => (palette.warn, palette.warn),
                                        Level::Trigger => (palette.accent, palette.accent),
                                        Level::Hook => (palette.muted, palette.text),
                                        Level::Info => (palette.muted, palette.muted),
                                    };
                                    let session_title = event.session_id.and_then(|id| {
                                        self.sessions.get(&id).map(|session| session.title())
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        design::status_dot(ui, color);
                                        ui.label(
                                            RichText::new(event.level.label()).small().color(color),
                                        );
                                        ui.label(
                                            RichText::new(&event.time)
                                                .monospace()
                                                .small()
                                                .color(palette.muted),
                                        );
                                        if event.session_id.is_none() {
                                            ui.label(
                                                RichText::new("приложение")
                                                    .small()
                                                    .color(palette.warn),
                                            );
                                        } else if multi && let Some(title) = &session_title {
                                            ui.label(
                                                RichText::new(title).small().color(palette.accent),
                                            );
                                        }
                                        let action = if event.command.is_some() {
                                            "команда".to_owned()
                                        } else {
                                            event.text.clone()
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(action).small().color(message_color),
                                            )
                                            .wrap(),
                                        )
                                        .on_hover_text(
                                            format!("[{}] {}", event.level.label(), event.text),
                                        );
                                    });
                                    if let Some(command) = &event.command {
                                        egui::Frame::NONE
                                            .fill(palette.field)
                                            .corner_radius(6.0)
                                            .stroke(egui::Stroke::new(1.0, palette.border))
                                            .inner_margin(egui::Margin::symmetric(8, 6))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                let mut job =
                                                    crate::shell::layout_job(ui, command, &palette);
                                                job.wrap.max_width = ui.available_width();
                                                ui.add(
                                                    egui::Label::new(job).wrap().selectable(true),
                                                );
                                            });
                                    }
                                    ui.add_space(3.0);
                                }
                            });
                        }
                    });
            });
    }

    fn palette_items(&self) -> Vec<PaletteItem> {
        let mut items = vec![
            PaletteItem {
                label: "Менеджер подключений".into(),
                detail: "добавить, изменить или удалить SSH-подключение".into(),
                cmd: Cmd::OpenManager(ManagerTab::Connections),
            },
            PaletteItem {
                label: "Ключи SSH".into(),
                detail: "существующие ключи, генерация и инструкция".into(),
                cmd: Cmd::OpenManager(ManagerTab::Keys),
            },
            PaletteItem {
                label: "Дашборд групп и хостов".into(),
                detail: "статусы, группы, запуск скриптов".into(),
                cmd: Cmd::OpenDashboard,
            },
            PaletteItem {
                label: "Сессии и история".into(),
                detail: "текущие сессии, логи, продолжить".into(),
                cmd: Cmd::OpenSessions,
            },
            PaletteItem {
                label: "Скрипты".into(),
                detail: "список, редактор команд и запуск в терминале".into(),
                cmd: Cmd::OpenScripts,
            },
            PaletteItem {
                label: "Новый хост…".into(),
                detail: "быстрое подключение к незарегистрированному хосту".into(),
                cmd: Cmd::OpenQuickConnect,
            },
            PaletteItem {
                label: "Настройки".into(),
                detail: "темы, шрифты, терминал и дашборд".into(),
                cmd: Cmd::OpenSettings(SettingsTab::General),
            },
            PaletteItem {
                label: self.update_menu_label(),
                detail: "проверить обновления и установить новую версию".into(),
                cmd: Cmd::OpenSettings(SettingsTab::Updates),
            },
            PaletteItem {
                label: "Справка по горячим клавишам".into(),
                detail: "терминал и приложение".into(),
                cmd: Cmd::OpenSettings(SettingsTab::Hotkeys),
            },
            PaletteItem {
                label: "Сетка 2×2".into(),
                detail: "четыре панели в активной вкладке".into(),
                cmd: Cmd::SplitFour,
            },
            PaletteItem {
                label: "2 сверху + 1 снизу".into(),
                detail: "три панели, две в верхнем ряду".into(),
                cmd: Cmd::TwoTopOneBottom,
            },
            PaletteItem {
                label: "Новое окно".into(),
                detail: "Ctrl+Shift+N".into(),
                cmd: Cmd::NewWindow,
            },
        ];
        for (index, profile) in self.profiles.iter().enumerate() {
            items.push(PaletteItem {
                label: format!("Новая вкладка: {}", profile.name),
                detail: profile.subtitle(),
                cmd: Cmd::NewTab(index),
            });
        }
        for (index, profile) in self.profiles.iter().enumerate() {
            items.push(PaletteItem {
                label: format!("Разделить вправо: {}", profile.name),
                detail: format!("{} · новая панель справа", profile.subtitle()),
                cmd: Cmd::SplitPane {
                    target: None,
                    profile: index,
                    dir: SplitDir::Horizontal,
                },
            });
            items.push(PaletteItem {
                label: format!("Разделить вниз: {}", profile.name),
                detail: format!("{} · новая панель снизу", profile.subtitle()),
                cmd: Cmd::SplitPane {
                    target: None,
                    profile: index,
                    dir: SplitDir::Vertical,
                },
            });
        }
        for (index, macro_config) in self.cfg.macros.iter().enumerate() {
            items.push(PaletteItem {
                label: format!("Макрос: {}", macro_config.name),
                detail: macro_config.description.clone(),
                cmd: Cmd::RunMacro(index),
            });
        }
        items.push(PaletteItem {
            label: format!(
                "Следующая тема: {}",
                crate::design::theme_label(crate::design::next_theme(&self.cfg.theme.name))
            ),
            detail: format!(
                "сейчас: {}",
                crate::design::theme_label(&self.cfg.theme.name)
            ),
            cmd: Cmd::ToggleTheme,
        });
        items.push(PaletteItem {
            label: if self.broadcast {
                "Выключить синхронный ввод".into()
            } else {
                "Синхронный ввод во все панели".into()
            },
            detail: "Ctrl+Shift+B".into(),
            cmd: Cmd::ToggleBroadcast,
        });
        items.push(PaletteItem {
            label: if self.show_events {
                "Скрыть события".into()
            } else {
                "Показать события".into()
            },
            detail: "хуки, триггеры, выходы".into(),
            cmd: Cmd::ToggleEvents,
        });
        items.push(PaletteItem {
            label: "Экспорт доказательств".into(),
            detail: "записи, manifest.json и events.log".into(),
            cmd: Cmd::OpenExport,
        });
        items.push(PaletteItem {
            label: "Импорт профилей".into(),
            detail: "JSON, CSV, PuTTY, XShell, INI".into(),
            cmd: Cmd::OpenImportProfiles,
        });
        items.push(PaletteItem {
            label: "Отметить момент в evidence".into(),
            detail: "комментарий в manifest и события".into(),
            cmd: Cmd::OpenMarkMoment,
        });
        items.push(PaletteItem {
            label: "SFTP и файловый менеджер".into(),
            detail: "файлы локально и на SSH-хосте".into(),
            cmd: Cmd::OpenSftp { profile: None },
        });
        items.push(PaletteItem {
            label: "Закрыть активную вкладку".into(),
            detail: "Ctrl+Shift+W".into(),
            cmd: Cmd::CloseActiveTab,
        });
        items.push(PaletteItem {
            label: "Закрыть активную панель".into(),
            detail: "закрыть одну плитку".into(),
            cmd: Cmd::CloseActivePane,
        });
        items.push(PaletteItem {
            label: "Очистить события".into(),
            detail: "очистить панель событий".into(),
            cmd: Cmd::ClearEvents,
        });
        items.push(PaletteItem {
            label: "Выход из Blazar".into(),
            detail: "закрыть приложение".into(),
            cmd: Cmd::Quit,
        });
        items
    }

    fn palette_window(&mut self, ctx: &egui::Context, cmds: &mut Vec<Cmd>) {
        if !self.palette_open {
            return;
        }
        let mut chosen: Option<Cmd> = None;
        let mut needs_focus = self.palette_needs_focus;
        let submit = std::mem::take(&mut self.palette_submit);
        let nav = std::mem::take(&mut self.palette_nav);
        let palette = self.palette_colors;

        let modal = egui::Modal::new(egui::Id::unique("blazar-palette"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(16))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                let screen_width = ctx.content_rect().width();
                ui.set_width(560.0_f32.min((screen_width - 96.0).max(320.0)));
                let query_before = self.palette_query.clone();
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.palette_query)
                        .hint_text("Команда, профиль или макрос…")
                        .desired_width(f32::INFINITY),
                );
                if needs_focus {
                    response.request_focus();
                    needs_focus = false;
                }
                if self.palette_query != query_before {
                    self.palette_selected = 0;
                }
                ui.add_space(8.0);

                let query = self.palette_query.trim().to_lowercase();
                let tokens: Vec<&str> = query.split_whitespace().collect();
                let matches: Vec<PaletteItem> = self
                    .palette_items()
                    .into_iter()
                    .filter(|item| {
                        let haystack = format!("{} {}", item.label, item.detail).to_lowercase();
                        tokens.iter().all(|token| haystack.contains(token))
                    })
                    .collect();

                if matches.is_empty() {
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("Ничего не найдено").color(palette.muted));
                    });
                    ui.add_space(16.0);
                } else {
                    let len = matches.len();
                    let current = self.palette_selected.min(len - 1);
                    self.palette_selected =
                        ((current as i32 + nav).rem_euclid(len as i32)) as usize;
                    let mut clicked: Option<usize> = None;
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .id_salt("blazar-palette-scroll")
                        .show(ui, |ui| {
                            for (index, item) in matches.iter().enumerate() {
                                let selected = index == self.palette_selected;
                                let label = format!("{}  ·  {}", item.label, item.detail);
                                let row = ui.selectable_label(selected, label);
                                if selected {
                                    row.scroll_to_me(Some(Align::Center));
                                }
                                if row.clicked() {
                                    clicked = Some(index);
                                }
                            }
                        });
                    if let Some(index) = clicked {
                        self.palette_selected = index;
                        chosen = Some(matches[index].cmd.clone());
                    }
                    if submit && let Some(item) = matches.get(self.palette_selected) {
                        chosen = Some(item.cmd.clone());
                    }
                }

                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("↑↓ — выбор · Enter — выполнить · Esc — закрыть")
                            .color(palette.muted)
                            .small(),
                    );
                });
            });

        self.palette_needs_focus = needs_focus;
        if let Some(cmd) = chosen {
            cmds.push(cmd);
            self.close_palette();
        } else if modal.should_close() {
            self.close_palette();
        }
    }

    fn apply_settings(
        &mut self,
        mut general: config::General,
        scripts: Vec<ScriptConfig>,
        theme_name: &str,
    ) {
        general.include_ssh_config = general
            .ssh_config_path
            .as_deref()
            .map(|path| !path.trim().is_empty())
            .unwrap_or(general.include_ssh_config);
        let old_auto_check = self.cfg.general.update_check_enabled;
        let mut new_cfg = self.cfg.clone();
        new_cfg.general = general.clone();
        new_cfg.scripts = scripts.clone();
        new_cfg.theme.name = theme_name.to_owned();
        match self.save_config_guarded(&new_cfg) {
            Ok(()) => {
                self.cfg = new_cfg;
                if old_auto_check != self.cfg.general.update_check_enabled {
                    self.update_service = UpdateService::start(
                        self.runtime.ctx.clone(),
                        update::current_version(),
                        self.cfg.general.update_check_enabled,
                    );
                    self.update_check = None;
                    self.update_checking = self.cfg.general.update_check_enabled;
                    if self.cfg.general.update_check_enabled {
                        self.update_service.check_now();
                    }
                }
                self.rebuild_profiles();
                self.palette_colors = Palette::for_theme(&self.cfg.theme.name);
                self.theme = Theme::by_name(&self.cfg.theme.name);
                design::apply(
                    &self.runtime.ctx,
                    &self.cfg.theme.name,
                    self.cfg.general.ui_font_size,
                );
                if let Err(err) = design::install_monospace_font(
                    &self.runtime.ctx,
                    &self.cfg.general.terminal_font_family,
                ) {
                    self.settings_notice = Some(Notice {
                        text: err,
                        error: true,
                    });
                }
                self.settings_general = general;
                self.settings_scripts = scripts;
                self.settings_theme = self.cfg.theme.name.clone();
                self.settings_notice = Some(Notice {
                    text: "Настройки сохранены.".into(),
                    error: false,
                });
                self.runtime
                    .events
                    .push("настройки", Level::Info, "настройки применены");
                if !self.cfg.general.show_events && self.show_events {
                    // Keep the panel state as the user left it; only the
                    // startup default was changed.
                }
            }
            Err(err) => {
                self.settings_notice = Some(Notice {
                    text: err,
                    error: true,
                });
            }
        }
    }

    fn tab_dialogs(&mut self, ctx: &egui::Context) {
        let palette = self.palette_colors;
        if let Some((tab_id, current)) = self.tab_rename_dialog.clone() {
            let mut text = current;
            let mut close = false;
            let mut apply = false;
            let mut error = None;
            egui::Modal::new(egui::Id::unique("blazar-tab-rename"))
                .backdrop_color(palette.scrim)
                .frame(
                    egui::Frame::NONE
                        .fill(palette.menu)
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::same(18))
                        .stroke(egui::Stroke::new(1.0, palette.border)),
                )
                .show(ctx, |ui| {
                    ui.set_min_width(420.0);
                    ui.label(
                        RichText::new("Имя вкладки")
                            .size(design::scaled(16.0))
                            .color(palette.text),
                    );
                    ui.label(
                        RichText::new(
                            "Для вкладки с несколькими терминалами отображается только это имя.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                    ui.add_space(6.0);
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut text)
                            .hint_text("Название вкладки")
                            .desired_width(f32::INFINITY),
                    );
                    if !field.has_focus() {
                        field.request_focus();
                    }
                    if let Some(error) = &error {
                        ui.label(RichText::new(error).small().color(palette.danger));
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Отмена").clicked() {
                            close = true;
                        }
                        let save = ui.add(
                            egui::Button::new(
                                RichText::new("Сохранить").color(palette.on_accent()),
                            )
                            .fill(palette.accent),
                        );
                        if save.clicked() {
                            if text.trim().is_empty() {
                                error = Some("Имя вкладки не может быть пустым.".to_owned());
                            } else {
                                apply = true;
                            }
                        }
                    });
                });
            if apply {
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                    tab.custom_title = Some(text.trim().to_owned());
                }
                self.refresh_tab_titles();
                self.tab_rename_dialog = None;
            } else if close {
                self.tab_rename_dialog = None;
            } else {
                self.tab_rename_dialog = Some((tab_id, text));
            }
        }

        if let Some((tab_id, current)) = self.tab_save_dialog.clone() {
            let mut text = current;
            let mut close = false;
            let mut apply = false;
            egui::Modal::new(egui::Id::unique("blazar-tab-save"))
                .backdrop_color(palette.scrim)
                .frame(
                    egui::Frame::NONE
                        .fill(palette.menu)
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::same(18))
                        .stroke(egui::Stroke::new(1.0, palette.border)),
                )
                .show(ctx, |ui| {
                    ui.set_min_width(420.0);
                    ui.label(
                        RichText::new("Сохранить вкладку")
                            .size(design::scaled(16.0))
                            .color(palette.text),
                    );
                    ui.label(
                        RichText::new(
                            "Сохранённая вкладка появится в разделе «Сохранённые вкладки» на дашборде и откроется одним кликом.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                    ui.add_space(6.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut text)
                            .hint_text("Название сохранённой вкладки")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Отмена").clicked() {
                            close = true;
                        }
                        let save = ui.add(
                            egui::Button::new(
                                RichText::new("Сохранить").color(palette.on_accent()),
                            )
                            .fill(palette.accent),
                        );
                        if save.clicked() && !text.trim().is_empty() {
                            apply = true;
                        }
                    });
                });
            if apply {
                let name = text.trim().to_owned();
                self.save_tab_as(tab_id, &name);
                self.tab_save_dialog = None;
            } else if close {
                self.tab_save_dialog = None;
            } else {
                self.tab_save_dialog = Some((tab_id, text));
            }
        }
    }

    fn quick_connect_window(&mut self, ctx: &egui::Context) {
        if !self.show_quick_connect {
            return;
        }
        let palette = self.palette_colors;
        let mut quick = self.quick_connect.clone();
        let mut notice = self.quick_notice.clone();
        let original_quick = self.quick_connect.clone();
        let mut close = false;
        let mut connect: Option<QuickConnect> = None;

        egui::Modal::new(egui::Id::unique("blazar-quick-connect"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(20))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_size(clamped_min_size(ui, 520.0, 260.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if quick != original_quick {
                            "Новое подключение · не сохранено"
                        } else {
                            "Новое подключение"
                        })
                        .size(design::scaled(18.0))
                        .color(palette.text),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if design::icon_button(ui, &palette, design::Icon::Close, false, "Закрыть")
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
                ui.label(
                    RichText::new(
                        "Хост или IP и данные пользователя подставятся автоматически. Ключ или пароль можно ввести позже при сохранении.",
                    )
                    .small()
                    .color(palette.muted),
                );
                if let Some(notice) = &notice {
                    ui.label(
                        RichText::new(&notice.text)
                            .small()
                            .color(if notice.error {
                                palette.danger
                            } else {
                                palette.success
                            }),
                    );
                }
                ui.add_space(8.0);
                manager_field(ui, "Хост или IP", &palette, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut quick.host)
                            .hint_text("prod или 192.0.2.10")
                            .desired_width(f32::INFINITY),
                    );
                });
                ui.columns(2, |columns| {
                    manager_field(&mut columns[0], "Пользователь", &palette, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut quick.user)
                                .hint_text("как в ssh config")
                                .desired_width(f32::INFINITY),
                        );
                    });
                    manager_field(&mut columns[1], "Порт", &palette, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut quick.port)
                                .hint_text("22")
                                .desired_width(f32::INFINITY),
                        );
                    });
                });
                manager_field(ui, "Название (необязательно)", &palette, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut quick.name)
                            .hint_text("по умолчанию — хост или user@host")
                            .desired_width(f32::INFINITY),
                    );
                });
                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        close = true;
                    }
                    let button = ui.add(
                        egui::Button::new(
                            RichText::new("Подключиться").color(palette.on_accent()),
                        )
                        .fill(palette.accent),
                    );
                    if button.clicked() {
                        connect = Some(quick.clone());
                    }
                });
            });

        self.quick_connect = quick.clone();
        self.quick_notice = notice.take();
        if let Some(quick) = connect {
            match self.connect_new_host(&quick) {
                Ok(()) => {
                    self.show_quick_connect = false;
                    self.quick_connect = QuickConnect::default();
                    self.show_dashboard = false;
                }
                Err(err) => {
                    self.quick_notice = Some(Notice {
                        text: err,
                        error: true,
                    });
                }
            }
        }
        if close {
            self.request_quick_close();
        }
    }

    fn connect_new_host(&mut self, quick: &QuickConnect) -> Result<(), String> {
        let host = quick.host.trim();
        if host.is_empty() {
            return Err("Укажите IP или имя хоста.".into());
        }
        if host.starts_with('-') || host.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err("Хост не должен начинаться с дефиса и содержать пробелы.".into());
        }
        let user = non_empty(&quick.user);
        let port = if quick.port.trim().is_empty() {
            None
        } else {
            let port = quick
                .port
                .trim()
                .parse::<u16>()
                .map_err(|_| "Порт должен быть числом от 1 до 65535.".to_string())?;
            if port == 0 {
                return Err("Порт должен быть от 1 до 65535.".into());
            }
            Some(port)
        };
        if let Some(index) = self.profiles.iter().position(|profile| {
            profile.kind == ProfileKind::Ssh
                && profile.host == host
                && profile.user == user
                && profile.port == port
        }) {
            self.last_profile_idx = index;
            self.create_tab(index);
            return Ok(());
        }
        let name = {
            let name = quick.name.trim();
            if !name.is_empty() {
                name.to_owned()
            } else if let Some(user) = &user {
                format!("{user}@{host}")
            } else {
                host.to_owned()
            }
        };
        let profile = Profile {
            name: name.clone(),
            kind: ProfileKind::Ssh,
            host: host.to_owned(),
            user,
            port,
            ..Default::default()
        };
        if self.create_tab_with_profile(&profile, &name).is_none() {
            return Err("Не удалось запустить SSH-сессию.".into());
        }
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!("новое подключение «{name}» не сохранено"),
        );
        Ok(())
    }

    fn scripts_window(&mut self, ctx: &egui::Context) {
        if !self.show_scripts {
            return;
        }
        let palette = self.palette_colors;
        let mut scripts = self.scripts_draft.clone();
        let mut notice = self.scripts_notice.clone();
        let mut expanded = self.scripts_expanded.clone();
        let mut selected = self.scripts_selected.clone();
        expanded.resize(scripts.len(), false);
        selected.resize(scripts.len(), false);
        let targets = self.script_targets();
        let mut target = self.scripts_target;
        if target.is_none() || !targets.iter().any(|(id, _)| Some(*id) == target) {
            target = targets.first().map(|(id, _)| *id);
        }
        let target_label = target
            .and_then(|id| {
                targets
                    .iter()
                    .find(|(target_id, _)| *target_id == id)
                    .map(|(_, label)| label.clone())
            })
            .unwrap_or_else(|| "нет запущенных терминалов".to_owned());
        let mut close = false;
        let mut save = false;
        let mut remove: Option<usize> = None;
        let mut run_one: Option<usize> = None;
        let mut run_selected = false;
        let original_scripts = self.cfg.scripts.clone();
        let automation_profiles = self.cfg.profiles.clone();
        let automation_macros = self.cfg.macros.clone();
        let automation_triggers = self.cfg.triggers.clone();
        let mut open_config = false;

        egui::Modal::new(egui::Id::unique("blazar-scripts"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(20))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_size(clamped_min_size(ui, 780.0, 600.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if scripts != original_scripts {
                            "Скрипты · не сохранено"
                        } else {
                            "Скрипты"
                        })
                        .size(design::scaled(18.0))
                        .color(palette.text),
                    );
                    ui.label(
                        RichText::new("список, редактор команд и запуск в терминале")
                            .small()
                            .color(palette.muted),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        let close_button = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Close,
                            false,
                            "Закрыть",
                        );
                        if close_button.clicked() {
                            close = true;
                        }
                    });
                });
                if let Some(notice) = &notice {
                    ui.label(RichText::new(&notice.text).small().color(if notice.error {
                        palette.danger
                    } else {
                        palette.success
                    }));
                }
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Терминал:").small().color(palette.muted));
                    if targets.is_empty() {
                        ui.label(
                            RichText::new("запущенных терминалов нет — откройте вкладку")
                                .small()
                                .color(palette.muted),
                        );
                    } else {
                        egui::ComboBox::from_id_salt("blazar-scripts-target")
                            .selected_text(target_label)
                            .width(420.0)
                            .show_ui(ui, |ui| {
                                for (id, label) in &targets {
                                    ui.selectable_value(&mut target, Some(*id), label);
                                }
                            });
                    }
                    ui.label(
                        RichText::new("скрипты отправляются в выбранную панель")
                            .small()
                            .color(palette.muted),
                    );
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Список скриптов · {}", scripts.len()))
                            .color(palette.text),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Свернуть все").small().color(palette.muted),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            expanded.iter_mut().for_each(|value| *value = false);
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Развернуть все").small().color(palette.muted),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            expanded.iter_mut().for_each(|value| *value = true);
                        }
                    });
                });
                ui.label(
                    RichText::new("по умолчанию скрипты свёрнуты; раскройте, чтобы изменить")
                        .small()
                        .color(palette.muted),
                );
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .id_salt("blazar-scripts-scroll")
                    .max_height(370.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (index, script) in scripts.iter_mut().enumerate() {
                            if index >= expanded.len() {
                                expanded.push(false);
                            }
                            if index >= selected.len() {
                                selected.push(false);
                            }
                            egui::Frame::NONE
                                .fill(palette.panel)
                                .corner_radius(8.0)
                                .stroke(egui::Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::same(10))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.checkbox(&mut selected[index], "")
                                            .on_hover_text("Отметить скрипт для запуска");
                                        let toggle = ui.add(
                                            egui::Button::new(
                                                RichText::new(if expanded[index] {
                                                    "▾"
                                                } else {
                                                    "▸"
                                                })
                                                .color(palette.muted),
                                            )
                                            .frame(false),
                                        );
                                        if toggle
                                            .on_hover_text(if expanded[index] {
                                                "Свернуть скрипт"
                                            } else {
                                                "Раскрыть скрипт"
                                            })
                                            .clicked()
                                        {
                                            expanded[index] = !expanded[index];
                                        }
                                        ui.with_layout(
                                            EguiLayout::right_to_left(Align::Center),
                                            |ui| {
                                                let run = ui.add_enabled(
                                                    target.is_some()
                                                        && !script.command.trim().is_empty(),
                                                    egui::Button::new(
                                                        RichText::new("Запустить")
                                                            .small()
                                                            .color(palette.accent),
                                                    )
                                                    .frame(false),
                                                );
                                                if run
                                                    .on_hover_text(
                                                        "Отправить скрипт в выбранный терминал",
                                                    )
                                                    .clicked()
                                                {
                                                    run_one = Some(index);
                                                }
                                                ui.with_layout(
                                                    EguiLayout::left_to_right(Align::Min),
                                                    |ui| {
                                                        ui.vertical(|ui| {
                                                            let name = script.name.trim();
                                                            ui.label(
                                                                RichText::new(if name.is_empty() {
                                                                    "Без названия"
                                                                } else {
                                                                    name
                                                                })
                                                                .color(palette.text),
                                                            );
                                                            let description =
                                                                script.description.trim();
                                                            if !description.is_empty() {
                                                                ui.label(
                                                                    RichText::new(description)
                                                                        .color(palette.muted)
                                                                        .small(),
                                                                );
                                                            }
                                                            if !expanded[index] {
                                                                let preview = script
                                                                    .command
                                                                    .lines()
                                                                    .next()
                                                                    .unwrap_or_default()
                                                                    .trim();
                                                                let empty = preview.is_empty();
                                                                ui.label(
                                                                    RichText::new(if empty {
                                                                        "команда не задана"
                                                                    } else {
                                                                        preview
                                                                    })
                                                                    .monospace()
                                                                    .small()
                                                                    .color(if empty {
                                                                        palette.danger
                                                                    } else {
                                                                        palette.muted
                                                                    }),
                                                                )
                                                                .on_hover_text(
                                                                    script.command.clone(),
                                                                );
                                                            }
                                                        });
                                                    },
                                                );
                                            },
                                        );
                                    });
                                    if expanded[index] {
                                        ui.add_space(6.0);
                                        ui.separator();
                                        ui.add_space(4.0);
                                        manager_field(ui, "Название", &palette, |ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut script.name)
                                                    .desired_width(f32::INFINITY),
                                            );
                                        });
                                        editor::text_area(
                                            ui,
                                            &palette,
                                            ("script-description", index),
                                            "Описание",
                                            &mut script.description,
                                            3,
                                            "Что делает скрипт (необязательно)",
                                        );
                                        editor::code_field(
                                            ui,
                                            &palette,
                                            ("script-command", index),
                                            "Команда",
                                            "Shell / bash · подсветка синтаксиса и нумерация строк",
                                            &mut script.command,
                                            3,
                                            "uptime",
                                        );
                                        ui.checkbox(
                                            &mut script.pinned,
                                            "Показывать в быстрых командах внизу окна",
                                        );
                                        ui.with_layout(
                                            EguiLayout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui
                                                    .button(
                                                        RichText::new("Удалить")
                                                            .color(palette.danger),
                                                    )
                                                    .clicked()
                                                {
                                                    remove = Some(index);
                                                }
                                            },
                                        );
                                    }
                                });
                            ui.add_space(8.0);
                        }
                        if let Some(index) = remove {
                            scripts.remove(index);
                            if index < expanded.len() {
                                expanded.remove(index);
                            }
                            if index < selected.len() {
                                selected.remove(index);
                            }
                            notice = Some(Notice {
                                text:
                                    "Скрипт удалён из формы. Нажмите «Сохранить», чтобы применить."
                                        .into(),
                                error: false,
                            });
                        }
                        if ui.button("+ Добавить скрипт").clicked() {
                            scripts.push(ScriptConfig {
                                name: format!("Скрипт {}", scripts.len() + 1),
                                description: String::new(),
                                command: "uptime".into(),
                                pinned: false,
                            });
                            expanded.push(true);
                            selected.push(false);
                        }
                    });
                ui.add_space(8.0);
                ui.separator();
                egui::CollapsingHeader::new(
                    RichText::new(
                        "Автоматизация: хуки, on_connect, макросы и триггеры (только чтение)",
                    )
                    .size(design::scaled(14.0))
                    .color(palette.text),
                )
                .id_salt("blazar-automation-overview")
                .default_open(false)
                .show(ui, |ui| {
                    for profile in &automation_profiles {
                        let hooks = [
                            ("pre_connect", profile.hooks.pre_connect.as_deref()),
                            ("post_connect", profile.hooks.post_connect.as_deref()),
                            ("pre_disconnect", profile.hooks.pre_disconnect.as_deref()),
                            ("post_disconnect", profile.hooks.post_disconnect.as_deref()),
                        ];
                        let has_hooks = hooks.iter().any(|(_, value)| value.is_some())
                            || !profile.on_connect.is_empty();
                        if !has_hooks {
                            continue;
                        }
                        ui.label(
                            RichText::new(format!("Профиль «{}»", profile.name))
                                .color(palette.text)
                                .small(),
                        );
                        for (name, value) in hooks {
                            if let Some(value) = value {
                                ui.label(
                                    RichText::new(format!("  {name}: {value}"))
                                        .monospace()
                                        .small()
                                        .color(palette.muted),
                                );
                            }
                        }
                        if !profile.on_connect.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "  on_connect: {} команд(ы)",
                                    profile.on_connect.len()
                                ))
                                .small()
                                .color(palette.muted),
                            );
                        }
                    }
                    if automation_macros.is_empty() && automation_triggers.is_empty() {
                        ui.label(
                            RichText::new("Макросы и триггеры не настроены.")
                                .small()
                                .color(palette.muted),
                        );
                    }
                    for (index, macro_config) in automation_macros.iter().enumerate() {
                        ui.label(
                            RichText::new(format!(
                                "Макрос {}. «{}»: {} команд(ы), raw: {}, задержка {} мс",
                                index + 1,
                                macro_config.name,
                                macro_config.commands.len(),
                                macro_config.raw.len(),
                                macro_config.delay_ms
                            ))
                            .small()
                            .color(palette.muted),
                        )
                        .on_hover_text(macro_config.commands.join("\n"));
                    }
                    for (index, trigger) in automation_triggers.iter().enumerate() {
                        let valid = trigger.pattern.trim().is_empty()
                            || regex::Regex::new(&trigger.pattern).is_ok();
                        ui.label(
                            RichText::new(format!(
                                "Триггер {}. «{}»: {}",
                                index + 1,
                                trigger.name,
                                if trigger.pattern.trim().is_empty() {
                                    "шаблон не задан"
                                } else if valid {
                                    "regex корректен"
                                } else {
                                    "ОШИБКА regex — триггер не сработает"
                                }
                            ))
                            .small()
                            .color(if valid {
                                palette.muted
                            } else {
                                palette.danger
                            }),
                        );
                    }
                    if ui.button("Открыть config.toml").clicked() {
                        open_config = true;
                    }
                });
                ui.add_space(8.0);
                ui.separator();
                let selected_count = selected.iter().filter(|value| **value).count();
                let can_run = target.is_some() && selected_count > 0;
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Отмена").clicked() {
                        close = true;
                    }
                    let button = ui.add(
                        egui::Button::new(
                            RichText::new("Сохранить скрипты").color(palette.on_accent()),
                        )
                        .fill(palette.accent),
                    );
                    if button.clicked() {
                        save = true;
                    }
                    let run = ui.add_enabled(
                        can_run,
                        egui::Button::new(format!("Запустить выбранные ({selected_count})")),
                    );
                    if run
                        .on_hover_text("Отправить отмеченные скрипты в выбранный терминал")
                        .clicked()
                    {
                        run_selected = true;
                    }
                    ui.label(
                        RichText::new("Скрипты доступны на дашборде и в терминале.")
                            .small()
                            .color(palette.muted),
                    );
                });
            });

        self.scripts_draft = scripts.clone();
        self.scripts_notice = notice;
        self.scripts_expanded = expanded;
        self.scripts_selected = selected.clone();
        self.scripts_target = target;
        if save {
            let mut new_cfg = self.cfg.clone();
            new_cfg.scripts = scripts.clone();
            match self.save_config_guarded(&new_cfg) {
                Ok(()) => {
                    self.cfg = new_cfg;
                    self.settings_scripts = self.cfg.scripts.clone();
                    self.scripts_draft = self.cfg.scripts.clone();
                    self.scripts_notice = Some(Notice {
                        text: "Скрипты сохранены.".into(),
                        error: false,
                    });
                    self.runtime
                        .events
                        .push("настройки", Level::Info, "скрипты обновлены");
                }
                Err(err) => {
                    self.scripts_notice = Some(Notice {
                        text: err,
                        error: true,
                    });
                }
            }
        }
        if open_config {
            self.open_path(&self.config_dir.join("config.toml"));
        }
        if close {
            self.request_scripts_close();
        }
        if let Some(index) = run_one {
            self.run_scripts_in_terminal(target, &scripts, &[index]);
        } else if run_selected {
            let indices: Vec<usize> = selected
                .iter()
                .enumerate()
                .filter_map(|(index, value)| (*value).then_some(index))
                .collect();
            self.run_scripts_in_terminal(target, &scripts, &indices);
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let palette = self.palette_colors;
        let mut tab = self.settings_tab;
        let data_dir = self.data_dir.clone();
        let original_general = self.cfg.general.clone();
        let original_errors_scripts = self.cfg.scripts.clone();
        let original_theme = self.cfg.theme.name.clone();
        let mut general = self.settings_general.clone();
        let scripts = self.settings_scripts.clone();
        let mut theme = self.settings_theme.clone();
        let mut notice = self.settings_notice.clone();
        let update_check = self.update_check.clone();
        let update_checking = self.update_checking;
        let update_download = self.update_download.clone();
        let update_notice = self.update_notice.clone();
        let mut close = false;
        let mut save = false;
        let mut clear_logs = false;
        let mut confirm_clear_logs = self.settings_confirm_clear_logs;
        let mut check_now = false;
        let mut download_release: Option<update::ReleaseInfo> = None;
        let mut install_staged: Option<StagedUpdate> = None;

        egui::Modal::new(egui::Id::unique("blazar-settings"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(20))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_size(clamped_min_size(ui, 820.0, 580.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(
                            if general != original_general
                                || scripts != original_errors_scripts
                                || theme != original_theme
                            {
                                "Настройки · не сохранено"
                            } else {
                                "Настройки"
                            },
                        )
                        .size(design::scaled(18.0))
                        .color(palette.text),
                    );
                    ui.add_space(16.0);
                    if ui
                        .selectable_label(tab == SettingsTab::General, "Общие")
                        .clicked()
                    {
                        tab = SettingsTab::General;
                        notice = None;
                    }
                    if ui
                        .selectable_label(tab == SettingsTab::Terminal, "Терминал")
                        .clicked()
                    {
                        tab = SettingsTab::Terminal;
                        notice = None;
                    }
                    if ui
                        .selectable_label(tab == SettingsTab::Dashboard, "Дашборд")
                        .clicked()
                    {
                        tab = SettingsTab::Dashboard;
                        notice = None;
                    }
                    ui.separator();
                    if ui
                        .selectable_label(tab == SettingsTab::Updates, "Обновления")
                        .clicked()
                    {
                        tab = SettingsTab::Updates;
                        notice = None;
                    }
                    if ui
                        .selectable_label(tab == SettingsTab::Hotkeys, "Горячие клавиши")
                        .clicked()
                    {
                        tab = SettingsTab::Hotkeys;
                        notice = None;
                    }
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        let close_button =
                            design::icon_button(ui, &palette, design::Icon::Close, false, "Закрыть");
                        if close_button.clicked() {
                            close = true;
                        }
                    });
                });
                if let Some(notice) = &notice {
                    ui.label(
                        RichText::new(&notice.text)
                            .small()
                            .color(if notice.error {
                                palette.danger
                            } else {
                                palette.success
                            }),
                    );
                }
                if tab == SettingsTab::Updates
                    && let Some(notice) = &update_notice
                {
                    ui.label(
                        RichText::new(&notice.text)
                            .small()
                            .color(if notice.error {
                                palette.danger
                            } else {
                                palette.success
                            }),
                    );
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("blazar-settings-scroll")
                    .max_height(520.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| match tab {
                        SettingsTab::General => {
                            ui.label(RichText::new("Интерфейс").size(design::scaled(15.0)).color(palette.text));
                            ui.add_space(4.0);
                            ui.label(RichText::new("Тема").color(palette.muted).small());
                            egui::ComboBox::from_id_salt("settings-theme")
                                .selected_text(design::theme_label(&theme))
                                .show_ui(ui, |ui| {
                                    for (id, label, _) in design::THEMES {
                                        if ui
                                            .selectable_value(&mut theme, (*id).to_owned(), *label)
                                            .clicked()
                                        {
                                            egui::Popup::close_all(ui.ctx());
                                        }
                                    }
                                });
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Размер системных шрифтов").color(palette.muted).small());
                                ui.add(
                                    egui::DragValue::new(&mut general.ui_font_size)
                                        .range(design::UI_FONT_MIN..=design::UI_FONT_MAX)
                                        .speed(0.5),
                                );
                            });
                            ui.checkbox(
                                &mut general.start_maximized,
                                "Открывать развёрнутым на весь экран",
                            );
                            ui.checkbox(
                                &mut general.update_check_enabled,
                                "Автоматически проверять обновления (ручная проверка остаётся доступной)",
                            );
                            ui.label(
                                RichText::new(
                                    "При отключённой автопроверке Blazar не обращается к GitHub сам; кнопка «Проверить обновления» продолжает работать.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                            ui.checkbox(
                                &mut general.show_sidebar,
                                "Показывать левую панель закладок и истории",
                            );
                            ui.checkbox(
                                &mut general.show_host_info,
                                "Показывать правую панель информации о хосте",
                            );
                            ui.label(
                                RichText::new("Хранение паролей")
                                    .color(palette.muted)
                                    .small(),
                            );
                            egui::ComboBox::from_id_salt("settings-secrets-backend")
                                .selected_text(match general.secrets_backend.as_str() {
                                    "file" => "secrets.toml (0600)",
                                    "keyring" => "OS keyring (secret-tool)",
                                    _ => "auto: keyring, fallback secrets.toml",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut general.secrets_backend,
                                        "auto".to_owned(),
                                        "auto: keyring, fallback secrets.toml",
                                    );
                                    ui.selectable_value(
                                        &mut general.secrets_backend,
                                        "file".to_owned(),
                                        "secrets.toml (0600)",
                                    );
                                    ui.selectable_value(
                                        &mut general.secrets_backend,
                                        "keyring".to_owned(),
                                        "OS keyring (secret-tool)",
                                    );
                                });
                            ui.add_space(10.0);
                            ui.separator();
                            ui.label(RichText::new("Поведение Blazar").size(design::scaled(15.0)).color(palette.text));
                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut general.show_events,
                                "Показывать панель событий при запуске",
                            );
                            ui.checkbox(
                                &mut general.restore_workspace,
                                "Восстанавливать вкладки и панели при следующем запуске",
                            );
                            ui.checkbox(
                                &mut general.persistent_sessions,
                                "Сохранять сессии через screen и продолжать их позже",
                            );
                            ui.label(
                                RichText::new(
                                    "Экспериментально: каждая плитка запускается под GNU screen с отдельной командной клавишей. После закрытия Blazar сессия остаётся и её можно продолжить из меню «Сессии».",
                                )
                                .small()
                                .color(palette.muted),
                            );
                            ui.add_space(10.0);
                            ui.separator();
                            ui.label(RichText::new("SSH").size(design::scaled(15.0)).color(palette.text));
                            ui.add_space(4.0);
                            let ssh_path = general
                                .ssh_config_path
                                .get_or_insert_with(|| "~/.ssh/config".to_owned());
                            manager_field(
                                ui,
                                "Путь к ssh_config (пусто — не добавлять Host-алиасы)",
                                &palette,
                                |ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(ssh_path)
                                            .hint_text("~/.ssh/config")
                                            .desired_width(420.0),
                                    );
                                },
                            );
                            ui.label(
                                RichText::new(
                                    "По умолчанию ~/.ssh/config. Из файла добавляются явные Host-алиасы (без масок и отрицаний).",
                                )
                                .small()
                                .color(palette.muted),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Задержка on_connect, мс")
                                        .color(palette.muted)
                                        .small(),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut general.post_connect_delay_ms)
                                        .range(0..=60_000)
                                        .speed(50.0),
                                );
                            });
                        }
                        SettingsTab::Terminal => {
                            ui.label(RichText::new("Терминал").size(design::scaled(15.0)).color(palette.text));
                            ui.add_space(4.0);
                            manager_field(ui, "Оболочка по умолчанию (пусто — $SHELL)", &palette, |ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut general.shell)
                                        .hint_text("/bin/bash")
                                        .desired_width(360.0),
                                );
                            });
                            manager_field(
                                ui,
                                "Моноширинный шрифт терминала и редактора (пусто — встроенный)",
                                &palette,
                                |ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut general.terminal_font_family)
                                            .hint_text("/usr/share/fonts/.../UbuntuMono-Regular.ttf или Ubuntu Mono")
                                            .desired_width(420.0),
                                    );
                                },
                            );
                            ui.label(
                                RichText::new(
                                    "Можно указать путь к .ttf/.otf или имя установленного семейства; если шрифт не найден, останется встроенный моноширинный.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Размер шрифта терминалов")
                                        .color(palette.muted)
                                        .small(),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut general.font_size)
                                        .range(8.0..=32.0)
                                        .speed(0.5),
                                );
                                ui.add_space(12.0);
                                ui.label(
                                    RichText::new("Отображаемых строк (scrollback)")
                                        .color(palette.muted)
                                        .small(),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut general.scrollback)
                                        .range(100..=200_000)
                                        .speed(100.0),
                                );
                            });
                            ui.label(
                                RichText::new(
                                    "Размер шрифта конкретной панели: наведите курсор на терминал и зажмите Ctrl + колесо мыши.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                            ui.checkbox(
                                &mut general.terminal_syntax_highlighting,
                                "Подсветка shell-команд в терминале (работает и в SSH)",
                            );
                            ui.checkbox(
                                &mut general.output_syntax_highlighting,
                                "Подсветка вывода и логов (в полноэкранных приложениях не применяется)",
                            );
                            ui.checkbox(
                                &mut general.paste_guard,
                                "Подтверждать многострочную вставку и вставку при синхронном вводе",
                            );
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Таймаут скрипта в групповом прогоне, с")
                                        .color(palette.muted)
                                        .small(),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut general.script_timeout_secs)
                                        .range(1..=3600)
                                        .speed(5.0),
                                );
                            });
                            ui.checkbox(
                                &mut general.notify_on_finish,
                                "Уведомлять о завершении долгой команды в неактивной панели",
                            );
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Порог уведомления, с")
                                        .color(palette.muted)
                                        .small(),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut general.notify_on_finish_secs)
                                        .range(1..=3600)
                                        .speed(5.0),
                                );
                            });
                            let tic_ready = crate::session::screen_scroll_ready(&data_dir);
                            ui.label(
                                RichText::new(if tic_ready {
                                    "screen-scroll: доступен (GNU screen и terminfo собраны)"
                                } else if crate::session::screen_available_pub() {
                                    "screen-scroll: недоступен — не найден tic (ncurses-bin) или не собрана terminfo. Установите ncurses-bin и перезапустите Blazar."
                                } else {
                                    "screen-scroll: недоступен — не найден GNU screen."
                                })
                                .small()
                                .color(if tic_ready {
                                    palette.success
                                } else {
                                    palette.warn
                                }),
                            );
                            ui.add_space(10.0);
                            ui.separator();
                            ui.label(RichText::new("Логи").size(design::scaled(15.0)).color(palette.text));
                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut general.record_by_default,
                                "Записывать лог каждой сессии (имя — дата и время старта)",
                            );
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Максимум строк в одном логе")
                                        .color(palette.muted)
                                        .small(),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut general.log_max_lines)
                                        .range(100..=1_000_000)
                                        .speed(100.0),
                                );
                            });
                            ui.label(
                                RichText::new(
                                    "Логи пишутся в ~/.local/share/blazar/recordings. Управляющие последовательности терминала вырезаются, старые строки удаляются при достижении лимита. Активные записи не удаляются.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                            if confirm_clear_logs {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Удалить все завершённые логи?")
                                            .color(palette.warn)
                                            .small(),
                                    );
                                    if ui.button("Да, удалить").clicked() {
                                        clear_logs = true;
                                        confirm_clear_logs = false;
                                    }
                                    if ui.button("Отмена").clicked() {
                                        confirm_clear_logs = false;
                                    }
                                });
                            } else if ui.button("Очистить логи").clicked() {
                                confirm_clear_logs = true;
                            }
                        }
                        SettingsTab::Dashboard => {
                            ui.label(RichText::new("Мониторинг").size(design::scaled(15.0)).color(palette.text));
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Обновлять статусы каждые, с")
                                        .color(palette.muted)
                                        .small(),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut general.dashboard_refresh_secs)
                                        .range(2..=3600)
                                        .speed(1.0),
                                );
                            });
                            ui.label(
                                RichText::new("На плитках хостов отображать:")
                                    .color(palette.muted)
                                    .small(),
                            );
                            ui.checkbox(
                                &mut general.dashboard_show_latency,
                                "Задержку сети",
                            );
                            ui.checkbox(
                                &mut general.dashboard_show_sessions,
                                "Активные и сохранённые сессии",
                            );
                            ui.checkbox(
                                &mut general.dashboard_show_cpu,
                                "Загрузку CPU",
                            );
                            ui.checkbox(
                                &mut general.dashboard_show_ram,
                                "Использование RAM",
                            );
                            ui.checkbox(
                                &mut general.dashboard_show_memory,
                                "Свободную и общую память",
                            );
                            ui.label(
                                RichText::new(
                                    "CPU и память собираются по SSH (и локально) командой из /proc; для хостов без ключа/агента или с неподтверждённым ключом метрики могут быть недоступны.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                        }
                        SettingsTab::Updates => {
                            ui.label(
                                RichText::new("Обновления Blazar")
                                    .size(design::scaled(15.0))
                                    .color(palette.text),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(format!(
                                    "Текущая версия: {}",
                                    update::current_version()
                                ))
                                .color(palette.text),
                            );
                            ui.label(
                                RichText::new(
                                    "Проверка идёт при запуске и каждые 3 часа. Обновление заменяет только бинарник: конфигурация в ~/.config/blazar и данные в ~/.local/share/blazar не изменяются.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !update_checking,
                                        egui::Button::new(if update_checking {
                                            "Проверяю…"
                                        } else {
                                            "Проверить обновления"
                                        }),
                                    )
                                    .clicked()
                                {
                                    check_now = true;
                                }
                                if update_checking {
                                    ui.spinner();
                                }
                                ui.hyperlink_to(
                                    "Релизы на GitHub",
                                    format!("{}/releases", update::repository_url()),
                                );
                                ui.hyperlink_to("Ветка release", update::release_branch_url());
                            });
                            ui.add_space(8.0);
                            ui.separator();
                            if let Some(check) = &update_check {
                                if let Some(release) = check.release_update() {
                                    ui.label(
                                        RichText::new(format!(
                                            "Доступна версия v{}",
                                            release.version
                                        ))

                                        .color(palette.accent),
                                    );
                                    if !release.name.trim().is_empty() {
                                        ui.label(
                                            RichText::new(&release.name)
                                                .small()
                                                .color(palette.muted),
                                        );
                                    }
                                    ui.horizontal(|ui| {
                                        ui.hyperlink_to(
                                            &release.tag,
                                            &release.html_url,
                                        );
                                        if !release.published_at.is_empty() {
                                            ui.label(
                                                RichText::new(format!(
                                                    "опубликовано {}",
                                                    release.published_at
                                                ))
                                                .small()
                                                .color(palette.muted),
                                            );
                                        }
                                    });
                                    if let Some(branch) = check.branch_ahead() {
                                        ui.label(
                                            RichText::new(format!(
                                                "В ветке release уже есть v{branch}, но этот релиз ещё не опубликован."
                                            ))
                                            .small()
                                            .color(palette.warn),
                                        );
                                    }
                                    if release.installable() {
                                        match &update_download {
                                            Some(UpdateDownloadState::Downloading(text)) => {
                                                ui.horizontal(|ui| {
                                                    ui.spinner();
                                                    ui.label(
                                                        RichText::new(text)
                                                            .small()
                                                            .color(palette.muted),
                                                    );
                                                });
                                            }
                                            Some(UpdateDownloadState::Ready(staged))
                                                if staged.version == release.version =>
                                            {
                                                ui.label(
                                                    RichText::new(
                                                        "Файл скачан, SHA-256 совпал. Перед установкой Blazar закроется и перезапустится. Открытые сессии будут закрыты штатно.",
                                                    )
                                                    .small()
                                                    .color(palette.muted),
                                                );
                                                ui.add_space(4.0);
                                                if ui
                                                    .button(format!(
                                                        "Установить v{} и перезапустить",
                                                        staged.version
                                                    ))
                                                    .clicked()
                                                {
                                                    install_staged = Some(staged.clone());
                                                }
                                            }
                                            Some(UpdateDownloadState::Failed(error)) => {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "Загрузка не удалась: {error}"
                                                    ))
                                                    .small()
                                                    .color(palette.danger),
                                                );
                                                ui.add_space(4.0);
                                                if ui.button("Повторить загрузку").clicked() {
                                                    download_release = Some(release.clone());
                                                }
                                            }
                                            _ => {
                                                if ui
                                                    .button(format!(
                                                        "Скачать и проверить v{}",
                                                        release.version
                                                    ))
                                                    .clicked()
                                                {
                                                    download_release = Some(release.clone());
                                                }
                                            }
                                        }
                                    } else {
                                        ui.label(
                                            RichText::new(
                                                "В этом релизе нет автоматически устанавливаемого бинарника для Linux x86_64. Скачайте его вручную со страницы релиза.",
                                            )
                                            .small()
                                            .color(palette.warn),
                                        );
                                    }
                                    if !release.notes.trim().is_empty() {
                                        ui.add_space(6.0);
                                        egui::CollapsingHeader::new("Что нового")
                                            .default_open(false)
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&release.notes)
                                                            .small()
                                                            .color(palette.muted),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                    }
                                } else if let Some(branch) = check.branch_ahead() {
                                    ui.label(
                                        RichText::new(format!(
                                            "В ветке release есть v{branch}, но релиз ещё не опубликован. Как только он появится в GitHub Releases, тут будет доступна установка."
                                        ))
                                        .color(palette.warn),
                                    );
                                } else if check.release_error.is_some()
                                    && check.branch_error.is_some()
                                {
                                    ui.label(
                                        RichText::new(
                                            "Не удалось проверить обновления. Проверьте подключение к GitHub.",
                                        )
                                        .color(palette.danger),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("У вас последняя версия.")
                                            .color(palette.success),
                                    );
                                }

                                if let Some(error) = &check.release_error {
                                    ui.label(
                                        RichText::new(format!("GitHub Releases: {error}"))
                                            .small()
                                            .color(palette.muted),
                                    );
                                }
                                if let Some(error) = &check.branch_error {
                                    ui.label(
                                        RichText::new(format!("Ветка release: {error}"))
                                            .small()
                                            .color(palette.muted),
                                    );
                                }
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!(
                                        "Последняя проверка: {}",
                                        check.checked_at
                                    ))
                                    .small()
                                    .color(palette.muted),
                                );
                            } else {
                                ui.label(
                                    RichText::new("Жду первый ответ от GitHub…")
                                        .small()
                                        .color(palette.muted),
                                );
                            }
                            ui.add_space(8.0);
                            ui.separator();
                            ui.label(
                                RichText::new(
                                    "Как это работает: проверяется последний стабильный GitHub Release и файл VERSION в ветке release. Для установки скачивается файл blazar-x86_64-unknown-linux-gnu и сверяется с опубликованным SHA-256. Старый бинарник сохраняется как blazar.bak. Автопроверка не отправляет никаких ваших данных.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                        }
                        SettingsTab::Hotkeys => {
                            ui.label(
                                RichText::new("Горячие клавиши терминала")
                                    .size(design::scaled(15.0))
                                    .color(palette.text),
                            );
                            ui.add_space(4.0);
                            hotkey_table(
                                ui,
                                &palette,
                                &[
                                    ("Ctrl+C", "Прервать команду (SIGINT), не копирование"),
                                    ("Ctrl+Shift+C", "Копировать выделение"),
                                    ("Ctrl+V / Ctrl+Shift+V / Shift+Insert", "Вставить из буфера"),
                                    ("Delete / Backspace", "Удалить символ"),
                                    ("Home / End", "Начало / конец строки"),
                                    ("Ctrl+A / Ctrl+E", "Начало / конец строки (Emacs-режим)"),
                                    ("Ctrl+U / Ctrl+K", "Удалить до начала / до конца строки"),
                                    ("Ctrl+W", "Удалить предыдущее слово"),
                                    ("Ctrl+L", "Очистить экран"),
                                    ("Ctrl+R", "Поиск по истории команд"),
                                    ("Ctrl+D", "EOF / закрыть оболочку"),
                                    ("Ctrl+Z", "Приостановить задачу"),
                                    ("Alt+B / Alt+F", "Слово назад / вперёд"),
                                    ("Ctrl+Left / Ctrl+Right", "Перемещение по словам"),
                                ],
                            );
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new("Горячие клавиши Blazar")
                                    .size(design::scaled(15.0))
                                    .color(palette.text),
                            );
                            ui.add_space(4.0);
                            hotkey_table(
                                ui,
                                &palette,
                                &[
                                    ("Ctrl+P", "Палитра команд"),
                                    ("Ctrl+Shift+D", "Дашборд групп и хостов"),
                                    ("Ctrl+Shift+H", "Менеджер подключений"),
                                    ("Ctrl+Shift+K", "Ключи SSH"),
                                    ("Ctrl+Shift+S", "Сессии и история"),
                                    ("Ctrl+Shift+T", "Новая вкладка"),
                                    ("Ctrl+Shift+W", "Закрыть активную вкладку"),
                                    ("Ctrl+Shift+4", "Сетка 2×2"),
                                    ("Ctrl+Tab / Ctrl+Shift+Tab", "Следующая / предыдущая вкладка"),
                                    ("Ctrl+Shift+N", "Новое окно"),
                                    ("Ctrl+Shift+B", "Синхронный ввод во все панели"),
                                    ("Ctrl+Shift+E", "Экспорт доказательств"),
                                    ("Ctrl+Plus / Ctrl+Minus / Ctrl+0", "Размер шрифта / сброс"),
                                    ("Ctrl+,", "Настройки"),
                                    ("Esc", "Закрыть окно или меню"),
                                ],
                            );
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new("Что такое синхронный ввод?")
                                    .size(design::scaled(15.0))
                                    .color(palette.text),
                            );
                            ui.label(
                                RichText::new(
                                    "Синхронный ввод (broadcast) дублирует всё, что вы печатаете, во все панели активной вкладки. Удобно, когда нужно одновременно выполнить одинаковую команду на нескольких хостах. Ввод не отправляется в панели других вкладок.",
                                )
                                .color(palette.muted)
                                .small(),
                            );
                        }
                    });
                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        close = true;
                    }
                    let save_button = ui.add(
                        egui::Button::new(
                            RichText::new("Сохранить настройки").color(palette.on_accent()),
                        )
                        .fill(palette.accent),
                    );
                    if save_button.clicked() {
                        save = true;
                    }
                    if tab == SettingsTab::Updates {
                        ui.label(
                            RichText::new("Обновления проверяются и устанавливаются отдельно.")
                                .small()
                                .color(palette.muted),
                        );
                    }
                });
            });

        self.settings_tab = tab;
        self.settings_general = general.clone();
        self.settings_scripts = scripts.clone();
        self.settings_theme = theme.clone();
        self.settings_confirm_clear_logs = confirm_clear_logs;
        self.settings_notice = notice;
        if clear_logs {
            self.clear_recordings();
        }
        if let Some(release) = download_release {
            self.start_update_download(release);
        }
        if let Some(staged) = install_staged {
            self.install_staged_update(staged);
        }
        if check_now {
            self.request_update_check();
        }
        if save {
            self.apply_settings(general, scripts, &theme);
        }
        if close {
            self.request_settings_close();
        }
    }

    fn dashboard_history(&self, ui: &mut egui::Ui) {
        let palette = self.palette_colors;
        ui.add_space(16.0);
        ui.separator();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("История подключений")
                    .size(design::scaled(15.0))
                    .color(palette.text),
            );
            ui.label(
                RichText::new(format!("всего записей: {}", self.archive.len()))
                    .small()
                    .color(palette.muted),
            );
        });
        ui.label(
            RichText::new("Все хосты, новые записи сверху.")
                .small()
                .color(palette.muted),
        );
        ui.add_space(4.0);
        let mut history: Vec<&crate::session::EvidenceEntry> = self.archive.iter().collect();
        history.sort_by(|left, right| right.started.cmp(&left.started));
        if history.is_empty() {
            ui.label(
                RichText::new("История пока пуста.")
                    .small()
                    .color(palette.muted),
            );
            return;
        }
        for entry in history.iter().take(200) {
            egui::Frame::NONE
                .fill(palette.field)
                .corner_radius(6.0)
                .stroke(egui::Stroke::new(1.0, palette.border))
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(
                                entry
                                    .started
                                    .replace('T', " ")
                                    .chars()
                                    .take(19)
                                    .collect::<String>(),
                            )
                            .monospace()
                            .small()
                            .color(palette.muted),
                        );
                        ui.label(RichText::new(&entry.title).small().color(palette.text));
                        ui.label(RichText::new(&entry.host).small().color(palette.muted));
                        let status = if let Some(ended) = &entry.ended {
                            format!(
                                "завершено {}",
                                ended.replace('T', " ").chars().take(19).collect::<String>()
                            )
                        } else if entry.screen.is_some() {
                            "экран отсоединён".to_owned()
                        } else {
                            "без данных о завершении".to_owned()
                        };
                        ui.label(RichText::new(status).small().color(palette.muted));
                    });
                });
        }
        if history.len() > 200 {
            ui.label(
                RichText::new(format!(
                    "Показаны последние 200 из {} записей.",
                    history.len()
                ))
                .small()
                .color(palette.muted),
            );
        }
    }

    fn dashboard_window(&mut self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        if !self.show_dashboard {
            return;
        }
        let palette = self.palette_colors;
        let original_profiles = self.cfg.profiles.clone();
        let original_groups = self.cfg.groups.clone();
        let mut profiles = original_profiles.clone();
        let mut groups = original_groups.clone();
        let scripts = self.cfg.scripts.clone();
        let probes = self.host_probes.clone();
        let mut selected = self.dashboard_selected_hosts.clone();
        let mut selected_scripts = self.dashboard_selected_scripts.clone();
        let mut group_filter = self.dashboard_group_filter.clone();
        let mut status_filter = self.dashboard_status_filter;
        let mut search = self.dashboard_search.clone();
        let mut new_group = self.dashboard_new_group.clone();
        let mut renaming = self.dashboard_renaming_group.clone();
        let mut rename_text = self.dashboard_rename_text.clone();
        let mut notice = self.dashboard_notice.clone();
        let live_sessions = self.sessions.len();
        let show_latency = self.cfg.general.dashboard_show_latency;
        let show_sessions = self.cfg.general.dashboard_show_sessions;
        let show_cpu = self.cfg.general.dashboard_show_cpu;
        let show_ram = self.cfg.general.dashboard_show_ram;
        let show_memory = self.cfg.general.dashboard_show_memory;
        let mut live_by_host: HashMap<String, usize> = HashMap::new();
        for session in self.sessions.values() {
            *live_by_host
                .entry(session.profile_name.clone())
                .or_insert(0) += 1;
        }
        let mut saved_by_host: HashMap<String, usize> = HashMap::new();
        for entry in &self.archive {
            *saved_by_host.entry(entry.profile.clone()).or_insert(0) += 1;
        }
        let mut actions: Vec<DashboardAction> = Vec::new();
        let mut config_changed = false;
        let mut close = false;
        let mut pending_confirm: Option<ConfirmDialog> = None;

        ui.set_min_size(clamped_min_size(ui, 1120.0, 680.0));
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Дашборд")
                    .size(design::scaled(20.0))
                    .color(palette.text),
            );
            ui.label(
                RichText::new("мониторинг и централизованное управление")
                    .small()
                    .color(palette.muted),
            );
            ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                let close_button = design::icon_button(
                    ui,
                    &palette,
                    design::Icon::Close,
                    false,
                    "Закрыть дашборд",
                );
                if close_button.clicked() {
                    close = true;
                }
                if ui.button("Сессии").clicked() {
                    actions.push(DashboardAction::OpenSessions);
                }
                if ui.button("Скрипты").clicked() {
                    actions.push(DashboardAction::OpenScripts);
                }
                if ui.button("Подключения").clicked() {
                    actions.push(DashboardAction::OpenManager);
                }
            });
        });
        ui.label(
            RichText::new(format!(
                "Автообновление статусов: каждые {} с",
                self.cfg.general.dashboard_refresh_secs
            ))
            .small()
            .color(palette.muted),
        );
        if let Some(notice) = &notice {
            ui.label(RichText::new(&notice.text).small().color(if notice.error {
                palette.danger
            } else {
                palette.success
            }));
        }
        ui.add_space(8.0);

        let ssh_profiles: Vec<&Profile> = profiles
            .iter()
            .filter(|profile| profile.kind == ProfileKind::Ssh)
            .collect();
        let total = ssh_profiles.len();
        let online = ssh_profiles
            .iter()
            .filter(|profile| {
                probes
                    .get(&profile.name)
                    .is_some_and(|probe| matches!(probe.state, ProbeState::Online { .. }))
            })
            .count();
        let offline = ssh_profiles
            .iter()
            .filter(|profile| {
                probes
                    .get(&profile.name)
                    .is_some_and(|probe| matches!(probe.state, ProbeState::Offline(_)))
            })
            .count();
        let mut all_groups: Vec<String> = groups.clone();
        for profile in &profiles {
            if let Some(group) = profile.group.as_deref().filter(|group| !group.is_empty())
                && !all_groups.iter().any(|item| item == group)
            {
                all_groups.push(group.to_owned());
            }
        }
        ui.columns(5, |columns| {
            if stat_card(
                &mut columns[0],
                &palette,
                "SSH-хосты",
                total.to_string(),
                "без локальной оболочки",
                palette.text,
                status_filter == DashboardFilter::All,
            )
            .clicked()
            {
                status_filter = DashboardFilter::All;
            }
            if stat_card(
                &mut columns[1],
                &palette,
                "TCP доступен",
                online.to_string(),
                "порт отвечает",
                palette.success,
                status_filter == DashboardFilter::Online,
            )
            .clicked()
            {
                status_filter = DashboardFilter::Online;
            }
            if stat_card(
                &mut columns[2],
                &palette,
                "TCP недоступен",
                offline.to_string(),
                "порт не отвечает",
                if offline > 0 {
                    palette.danger
                } else {
                    palette.muted
                },
                status_filter == DashboardFilter::Offline,
            )
            .clicked()
            {
                status_filter = DashboardFilter::Offline;
            }
            if stat_card(
                &mut columns[3],
                &palette,
                "Группы",
                all_groups.len().to_string(),
                "хосты по группам",
                palette.accent,
                status_filter == DashboardFilter::Grouped,
            )
            .clicked()
            {
                status_filter = DashboardFilter::Grouped;
            }
            if stat_card(
                &mut columns[4],
                &palette,
                "Сессии",
                live_sessions.to_string(),
                &format!("активных · {} сохранённых", self.archive.len()),
                palette.warn,
                status_filter == DashboardFilter::WithSessions,
            )
            .clicked()
            {
                status_filter = DashboardFilter::WithSessions;
            }
        });
        ui.add_space(10.0);

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Поиск:").small().color(palette.muted));
            ui.add(
                egui::TextEdit::singleline(&mut search)
                    .hint_text("имя, хост, группа")
                    .desired_width(240.0),
            );
            ui.add_space(8.0);
            ui.label(RichText::new("Статус:").small().color(palette.muted));
            for filter in [
                DashboardFilter::All,
                DashboardFilter::Online,
                DashboardFilter::Offline,
                DashboardFilter::WithSessions,
                DashboardFilter::Grouped,
            ] {
                if ui
                    .selectable_label(status_filter == filter, filter.label())
                    .clicked()
                {
                    status_filter = filter;
                }
            }
            if (status_filter != DashboardFilter::All
                || group_filter.is_some()
                || !search.trim().is_empty())
                && ui.button("Сбросить фильтры").clicked()
            {
                status_filter = DashboardFilter::All;
                group_filter = None;
                search.clear();
            }
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Группа:").small().color(palette.muted));
            if ui.selectable_label(group_filter.is_none(), "Все").clicked() {
                group_filter = None;
            }
            for group in &all_groups {
                if ui
                    .selectable_label(group_filter.as_deref() == Some(group), group)
                    .clicked()
                {
                    group_filter = Some(group.clone());
                }
            }
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Скрипты:").small().color(palette.muted));
            if scripts.is_empty() {
                ui.label(
                    RichText::new("не настроены — добавьте в «Скрипты»")
                        .small()
                        .color(palette.muted),
                );
            }
            for (index, script) in scripts.iter().enumerate() {
                let mut checked = selected_scripts.contains(&index);
                if ui
                    .checkbox(&mut checked, script.name.as_str())
                    .on_hover_text(if script.description.trim().is_empty() {
                        script.command.clone()
                    } else {
                        format!("{} — {}", script.description, script.command)
                    })
                    .changed()
                {
                    if checked {
                        selected_scripts.insert(index);
                    } else {
                        selected_scripts.remove(&index);
                    }
                }
            }
            if ui.button("Настроить скрипты").clicked() {
                actions.push(DashboardAction::OpenScripts);
            }
        });
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            let selected_names: Vec<String> = profiles
                .iter()
                .filter(|profile| selected.contains(&profile.name))
                .map(|profile| profile.name.clone())
                .collect();
            ui.label(
                RichText::new(format!("Выбрано хостов: {}", selected_names.len()))
                    .small()
                    .color(if selected_names.is_empty() {
                        palette.muted
                    } else {
                        palette.accent
                    }),
            );
            let assign = |_ui: &mut egui::Ui,
                          profiles: &mut Vec<Profile>,
                          selected: &HashSet<String>,
                          groups: &mut Vec<String>,
                          name: Option<String>| {
                let mut changed = false;
                for profile in profiles.iter_mut() {
                    if selected.contains(&profile.name) {
                        profile.group = name.clone();
                        changed = true;
                    }
                }
                if let Some(name) = &name
                    && !groups.iter().any(|item| item == name)
                {
                    groups.push(name.clone());
                }
                changed
            };
            ui.menu_button("В группу", |ui| {
                if all_groups.is_empty() {
                    ui.label(RichText::new("Групп пока нет").small().color(palette.muted));
                }
                for group in &all_groups {
                    if ui.button(group).clicked() {
                        if assign(
                            ui,
                            &mut profiles,
                            &selected,
                            &mut groups,
                            Some(group.clone()),
                        ) {
                            config_changed = true;
                        }
                        egui::Popup::close_all(ui.ctx());
                    }
                }
            });
            if ui.button("Без группы").clicked()
                && assign(ui, &mut profiles, &selected, &mut groups, None)
            {
                config_changed = true;
            }
            if ui.button("Снять выделение").clicked() {
                selected.clear();
            }
            let run_selected = ui.add_enabled(
                !selected_names.is_empty() && !selected_scripts.is_empty(),
                egui::Button::new(format!("Запустить скрипты ({})", selected_scripts.len()))
                    .fill(palette.accent),
            );
            if run_selected
                .on_hover_text("Запустить выбранные скрипты на выбранных хостах")
                .clicked()
            {
                if selected_names.is_empty() {
                    notice = Some(Notice {
                        text: "Выберите хотя бы один хост.".into(),
                        error: true,
                    });
                } else if selected_scripts.is_empty() {
                    notice = Some(Notice {
                        text: "Выберите хотя бы один скрипт.".into(),
                        error: true,
                    });
                } else {
                    actions.push(DashboardAction::RunScripts {
                        hosts: selected_names.clone(),
                        scripts: {
                            let mut indices: Vec<usize> =
                                selected_scripts.iter().copied().collect();
                            indices.sort_unstable();
                            indices
                        },
                    });
                }
            }
        });
        ui.add_space(6.0);
        ui.separator();

        let filter = |group: Option<&str>| -> bool {
            match &group_filter {
                None => true,
                Some(filter) => group == Some(filter.as_str()),
            }
        };
        let needle = search.trim().to_lowercase();
        let matches = |profile: &Profile| -> bool {
            let status_ok = match status_filter {
                DashboardFilter::All => true,
                DashboardFilter::Online => {
                    profile.kind == ProfileKind::Ssh
                        && probes
                            .get(&profile.name)
                            .is_some_and(|probe| matches!(probe.state, ProbeState::Online { .. }))
                }
                DashboardFilter::Offline => {
                    profile.kind == ProfileKind::Ssh
                        && probes
                            .get(&profile.name)
                            .is_some_and(|probe| matches!(probe.state, ProbeState::Offline(_)))
                }
                DashboardFilter::WithSessions => {
                    live_by_host.get(&profile.name).copied().unwrap_or(0) > 0
                        || saved_by_host.get(&profile.name).copied().unwrap_or(0) > 0
                }
                DashboardFilter::Grouped => profile
                    .group
                    .as_deref()
                    .is_some_and(|group| !group.is_empty()),
            };
            let search_ok = needle.is_empty()
                || format!(
                    "{} {} {} {}",
                    profile.name,
                    profile.host,
                    profile.user.as_deref().unwrap_or(""),
                    profile.group.as_deref().unwrap_or("")
                )
                .to_lowercase()
                .contains(&needle);
            status_ok && search_ok
        };
        let mut sections: Vec<(Option<String>, Vec<Profile>)> = Vec::new();
        for group in &all_groups {
            if filter(Some(group)) {
                let hosts: Vec<Profile> = profiles
                    .iter()
                    .filter(|profile| {
                        profile.group.as_deref() == Some(group.as_str()) && matches(profile)
                    })
                    .cloned()
                    .collect();
                sections.push((Some(group.clone()), hosts));
            }
        }
        if filter(None) {
            let hosts: Vec<Profile> = profiles
                .iter()
                .filter(|profile| {
                    profile
                        .group
                        .as_deref()
                        .is_none_or(|group| group.is_empty())
                        && matches(profile)
                })
                .cloned()
                .collect();
            sections.push((None, hosts));
        }
        if status_filter != DashboardFilter::All || !needle.is_empty() {
            sections.retain(|(_, hosts)| !hosts.is_empty());
        }
        if sections.is_empty() {
            ui.label(RichText::new("Нет хостов по текущему фильтру.").color(palette.muted));
        }
        egui::ScrollArea::vertical()
                    .id_salt("blazar-dashboard-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (group, hosts) in &sections {
                            egui::Frame::NONE
                                .fill(palette.panel)
                                .corner_radius(10.0)
                                .stroke(egui::Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::same(12))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(group.as_deref().unwrap_or("Без группы"))
                                                .size(design::scaled(16.0))

                                                .color(palette.text),
                                        );
                                        ui.label(
                                            RichText::new(format!("{} хост(ов)", hosts.len()))
                                                .small()
                                                .color(palette.muted),
                                        );
                                        if let Some(group_name) = group {
                                            ui.with_layout(
                                                EguiLayout::right_to_left(Align::Center),
                                                |ui| {
                                                    if ui.button("Удалить группу").clicked() {
                                                        pending_confirm = Some(ConfirmDialog {
                                                            title: format!(
                                                                "Удалить группу «{group_name}»?"
                                                            ),
                                                            message: format!(
                                                                "Группа «{group_name}» будет удалена без возможности быстрого восстановления; {} хост(ов) останутся без группы. После подтверждения доступна отмена в уведомлении.",
                                                                hosts.len()
                                                            ),
                                                            confirm_label: "Удалить группу".into(),
                                                            action: ConfirmAction::DeleteGroup(
                                                                group_name.clone(),
                                                            ),
                                                        });
                                                    }
                                                    if ui.button("Выделить").clicked() {
                                                        for host in hosts {
                                                            selected.insert(host.name.clone());
                                                        }
                                                    }
                                                    if ui.button("Переименовать").clicked() {
                                                        renaming = Some(group_name.clone());
                                                        rename_text = group_name.clone();
                                                    }
                                                    ui.menu_button("Объединить", |ui| {
                                                        let targets: Vec<String> = groups
                                                            .iter()
                                                            .filter(|item| *item != group_name)
                                                            .cloned()
                                                            .collect();
                                                        if targets.is_empty() {
                                                            ui.label(
                                                                RichText::new("Других групп нет")
                                                                    .small()
                                                                    .color(palette.muted),
                                                            );
                                                        }
                                                        for target in targets {
                                                            if ui.button(format!("с «{target}»")).clicked() {
                                                                pending_confirm = Some(ConfirmDialog {
                                                                    title: format!(
                                                                        "Объединить «{group_name}» с «{target}»?"
                                                                    ),
                                                                    message: format!(
                                                                        "{} хост(ов) из «{group_name}» перейдут в «{target}», группа «{group_name}» исчезнет. Объединение необратимо, но доступна отмена в уведомлении.",
                                                                        hosts.len()
                                                                    ),
                                                                    confirm_label: "Объединить".into(),
                                                                    action: ConfirmAction::MergeGroups {
                                                                        from: group_name.clone(),
                                                                        to: target.clone(),
                                                                    },
                                                                });
                                                                egui::Popup::close_all(ui.ctx());
                                                            }
                                                        }
                                                    });
                                                    if ui.button("Запустить").clicked() {
                                                        let host_names: Vec<String> = profiles
                                                            .iter()
                                                            .filter(|profile| {
                                                                profile.group.as_deref()
                                                                    == Some(group_name.as_str())
                                                            })
                                                            .map(|profile| profile.name.clone())
                                                            .collect();
                                                        if host_names.is_empty() {
                                                            notice = Some(Notice {
                                                                text: "В группе нет хостов."
                                                                    .into(),
                                                                error: true,
                                                            });
                                                        } else if selected_scripts.is_empty() {
                                                            notice = Some(Notice {
                                                                text: "Выберите скрипты выше."
                                                                    .into(),
                                                                error: true,
                                                            });
                                                        } else {
                                                            actions.push(
                                                                DashboardAction::RunScripts {
                                                                    hosts: host_names,
                                                                    scripts: {
                                                                        let mut indices: Vec<usize> =
                                                                            selected_scripts
                                                                                .iter()
                                                                                .copied()
                                                                                .collect();
                                                                        indices.sort_unstable();
                                                                        indices
                                                                    },
                                                                },
                                                            );
                                                        }
                                                    }
                                                },
                                            );
                                        }
                                    });
                                    if let Some(group_name) = group
                                        && renaming.as_deref() == Some(group_name.as_str())
                                    {
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut rename_text)
                                                    .desired_width(240.0),
                                            );
                                            if ui.button("Сохранить").clicked() {
                                                let new_name = rename_text.trim().to_owned();
                                                if new_name.is_empty() {
                                                    notice = Some(Notice {
                                                        text: "Название группы не может быть пустым."
                                                            .into(),
                                                        error: true,
                                                    });
                                                } else if new_name != *group_name
                                                    && groups.iter().any(|item| item == &new_name)
                                                {
                                                    notice = Some(Notice {
                                                        text: "Такая группа уже существует."
                                                            .into(),
                                                        error: true,
                                                    });
                                                } else {
                                                    let old = group_name.clone();
                                                    if let Some(slot) =
                                                        groups.iter_mut().find(|item| **item == old)
                                                    {
                                                        *slot = new_name.clone();
                                                    }
                                                    for profile in profiles.iter_mut() {
                                                        if profile.group.as_deref()
                                                            == Some(old.as_str())
                                                        {
                                                            profile.group =
                                                                Some(new_name.clone());
                                                        }
                                                    }
                                                    if group_filter.as_deref() == Some(old.as_str())
                                                    {
                                                        group_filter = Some(new_name.clone());
                                                    }
                                                    renaming = None;
                                                    config_changed = true;
                                                    notice = Some(Notice {
                                                        text: format!(
                                                            "Группа переименована в «{new_name}»."
                                                        ),
                                                        error: false,
                                                    });
                                                }
                                            }
                                            if ui.button("Отмена").clicked() {
                                                renaming = None;
                                            }
                                        });
                                    }
                                    if hosts.is_empty() {
                                        ui.label(
                                            RichText::new("В группе пока нет хостов.")
                                                .small()
                                                .color(palette.muted),
                                        );
                                    } else {
                                        ui.add_space(6.0);
                                        ui.columns(2, |columns| {
                                            for (index, host) in hosts.iter().enumerate() {
                                                let ui = &mut columns[index % 2];
                                                ui.push_id(("dashboard-host", &host.name), |ui| {
                                                    let probe = probes.get(&host.name);
                                                    let (dot, status_text) =
                                                        match host.kind {
                                                            ProfileKind::Local => {
                                                                (palette.accent, "локально".to_owned())
                                                            }
                                                            ProfileKind::Ssh => match probe {
                                                                Some(probe) => {
                                                                    let color = match probe.state {
                                                                        ProbeState::Online { .. } => {
                                                                            palette.success
                                                                        }
                                                                        ProbeState::Offline(_) => {
                                                                            palette.danger
                                                                        }
                                                                        ProbeState::Checking => {
                                                                            palette.warn
                                                                        }
                                                                        ProbeState::Unknown => {
                                                                            palette.muted
                                                                        }
                                                                    };
                                                                    (color, probe.state.label())
                                                                }
                                                                None => (
                                                                    palette.muted,
                                                                    ProbeState::Unknown.label(),
                                                                ),
                                                            },
                                                        };
                                                    egui::Frame::NONE
                                                        .fill(palette.field)
                                                        .corner_radius(8.0)
                                                        .stroke(egui::Stroke::new(
                                                            1.0,
                                                            palette.border,
                                                        ))
                                                        .inner_margin(egui::Margin::same(9))
                                                        .show(ui, |ui| {
                                                            ui.horizontal(|ui| {
                                                                let mut checked =
                                                                    selected.contains(&host.name);
                                                                if ui
                                                                    .checkbox(&mut checked, "")
                                                                    .changed()
                                                                {
                                                                    if checked {
                                                                        selected.insert(
                                                                            host.name.clone(),
                                                                        );
                                                                    } else {
                                                                        selected.remove(
                                                                            &host.name,
                                                                        );
                                                                    }
                                                                }
                                                                ui.label(
                                                                    RichText::new(&host.name)

                                                                        .color(palette.text),
                                                                );
                                                            });
                                                            ui.label(
                                                                RichText::new(host.subtitle())
                                                                    .small()
                                                                    .color(palette.muted),
                                                            );
                                                            ui.horizontal(|ui| {
                                                                design::status_dot(ui, dot);
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(status_text)
                                                                            .small()
                                                                            .color(dot),
                                                                    )
                                                                    .truncate(),
                                                                )
                                                                .on_hover_text(
                                                                    probe
                                                                        .map(|probe| {
                                                                            probe.state.label()
                                                                        })
                                                                        .unwrap_or_else(|| {
                                                                            "локально".to_owned()
                                                                        }),
                                                                );
                                                            });
                                                            ui.horizontal_wrapped(|ui| {
                                                                if show_latency {
                                                                    if host.kind == ProfileKind::Local {
                                                                        ui.label(
                                                                            RichText::new("задержка: локально")
                                                                                .small()
                                                                                .color(palette.muted),
                                                                        );
                                                                    } else if let Some(ProbeState::Online { latency_ms }) = probe.map(|probe| &probe.state) {
                                                                        ui.label(
                                                                            RichText::new(format!("задержка: {latency_ms} мс"))
                                                                                .small()
                                                                                .color(palette.muted),
                                                                        );
                                                                    } else {
                                                                        ui.label(
                                                                            RichText::new("задержка: —")
                                                                                .small()
                                                                                .color(palette.muted),
                                                                        );
                                                                    }
                                                                }
                                                                if show_cpu {
                                                                    let cpu = probe
                                                                        .and_then(|probe| probe.metrics.as_ref())
                                                                        .and_then(|metrics| metrics.cpu_percent);
                                                                    ui.label(
                                                                        RichText::new(match cpu {
                                                                            Some(value) => format!("CPU: {value:.0}%"),
                                                                            None => "CPU: —".to_owned(),
                                                                        })
                                                                        .small()
                                                                        .color(palette.muted),
                                                                    );
                                                                }
                                                            });
                                                            if show_ram || show_memory {
                                                                if let Some(metrics) = probe
                                                                    .and_then(|probe| probe.metrics.as_ref())
                                                                {
                                                                    let total = metrics.mem_total_kb;
                                                                    let used = metrics.mem_used_kb();
                                                                    let available = metrics.mem_available_kb;
                                                                    let mut parts = Vec::new();
                                                                    if show_ram
                                                                        && let (Some(used), Some(total), Some(percent)) =
                                                                            (used, total, metrics.ram_percent())
                                                                    {
                                                                        parts.push(format!(
                                                                            "ОЗУ: {} из {} ({percent:.0}%)",
                                                                            format_kb(used),
                                                                            format_kb(total)
                                                                        ));
                                                                    }
                                                                    if show_memory
                                                                        && let (Some(available), Some(total)) =
                                                                            (available, total)
                                                                    {
                                                                        parts.push(format!(
                                                                            "свободно {} из {}",
                                                                            format_kb(available),
                                                                            format_kb(total)
                                                                        ));
                                                                    }
                                                                    if !parts.is_empty() {
                                                                        ui.label(
                                                                            RichText::new(parts.join(" · "))
                                                                                .small()
                                                                                .color(palette.muted),
                                                                        );
                                                                    }
                                                                } else if let Some(error) = probe
                                                                    .and_then(|probe| probe.metrics_error.as_deref())
                                                                {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new("CPU/ОЗУ: нет данных")
                                                                                .small()
                                                                                .color(palette.muted),
                                                                        )
                                                                        .truncate(),
                                                                    )
                                                                    .on_hover_text(error);
                                                                }
                                                            }
                                                            if show_sessions {
                                                                ui.label(
                                                                    RichText::new(format!(
                                                                        "сессии: {} активных · {} сохранённых",
                                                                        live_by_host
                                                                            .get(&host.name)
                                                                            .copied()
                                                                            .unwrap_or(0),
                                                                        saved_by_host
                                                                            .get(&host.name)
                                                                            .copied()
                                                                            .unwrap_or(0)
                                                                    ))
                                                                    .small()
                                                                    .color(palette.muted),
                                                                );
                                                            }
                                                            ui.add_space(4.0);
                                                            ui.horizontal(|ui| {
                                                                if ui.button("Открыть").clicked() {
                                                                    actions.push(
                                                                        DashboardAction::OpenHost(
                                                                            host.name.clone(),
                                                                        ),
                                                                    );
                                                                }
                                                                let can_run = ui.add_enabled(
                                                                    !selected_scripts.is_empty(),
                                                                    egui::Button::new("Скрипты"),
                                                                );
                                                                if can_run
                                                                    .on_hover_text(
                                                                        "Запустить выбранные скрипты на этом хосте",
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    actions.push(
                                                                        DashboardAction::RunScripts {
                                                                            hosts: vec![host
                                                                                .name
                                                                                .clone()],
                                                                            scripts: {
                                                                                let mut indices: Vec<usize> =
                                                                                    selected_scripts
                                                                                        .iter()
                                                                                        .copied()
                                                                                        .collect();
                                                                                indices.sort_unstable();
                                                                                indices
                                                                            },
                                                                        },
                                                                    );
                                                                }
                                                                if host.kind == ProfileKind::Ssh
                                                                    && ui
                                                                        .button("Проверить")
                                                                        .clicked()
                                                                {
                                                                    actions.push(
                                                                        DashboardAction::Probe(
                                                                            host.name.clone(),
                                                                        ),
                                                                    );
                                                                }
                                                            });
                                                        });
                                                    ui.add_space(8.0);
                                                });
                                            }
                                        });
                                    }
                                });
                            ui.add_space(10.0);
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut new_group)
                                    .hint_text("Название новой группы")
                                    .desired_width(260.0),
                            );
                            if ui.button("+ Создать группу").clicked() {
                                let name = new_group.trim().to_owned();
                                if name.is_empty() {
                                    notice = Some(Notice {
                                        text: "Укажите название группы.".into(),
                                        error: true,
                                    });
                                } else if groups.iter().any(|item| item == &name) {
                                    notice = Some(Notice {
                                        text: "Такая группа уже существует.".into(),
                                        error: true,
                                    });
                                } else {
                                    groups.push(name.clone());
                                    new_group.clear();
                                    config_changed = true;
                                    notice = Some(Notice {
                                        text: format!("Группа «{name}» создана."),
                                        error: false,
                                    });
                                }
                            }
                            ui.label(
                                RichText::new(
                                    "Группы можно объединять и разделять: выберите хосты и переместите их в нужную группу.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                        });
                        ui.add_space(14.0);
                        ui.separator();
                        ui.label(
                            RichText::new("Сохранённые вкладки")
                                .size(design::scaled(16.0))

                                .color(palette.text),
                        );
                        ui.label(
                            RichText::new(
                                "Правый клик по вкладке терминала → «Сохранить вкладку…». Открываются одним кликом с тем же составом панелей.",
                            )
                            .small()
                            .color(palette.muted),
                        );
                        if self.saved_tabs.is_empty() {
                            ui.label(
                                RichText::new("Сохранённых вкладок пока нет.")
                                    .small()
                                    .color(palette.muted),
                            );
                        } else {
                            for saved in &self.saved_tabs {
                                egui::Frame::NONE
                                    .fill(palette.field)
                                    .corner_radius(8.0)
                                    .stroke(egui::Stroke::new(1.0, palette.border))
                                    .inner_margin(egui::Margin::same(9))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(&saved.name)

                                                    .color(palette.text),
                                            );
                                            ui.label(
                                                RichText::new(saved.saved_at.clone())
                                                    .small()
                                                    .color(palette.muted),
                                            );
                                            ui.with_layout(
                                                EguiLayout::right_to_left(Align::Center),
                                                |ui| {
                                                    if ui
                                                        .button(
                                                            RichText::new("Удалить")
                                                                .color(palette.danger),
                                                        )
                                                        .clicked()
                                                    {
                                                        actions.push(
                                                            DashboardAction::DeleteSavedTab(saved.id),
                                                        );
                                                    }
                                                    if ui.button("Открыть").clicked() {
                                                        actions.push(
                                                            DashboardAction::OpenSavedTab(saved.id),
                                                        );
                                                    }
                                                },
                                            );
                                        });
                                    });
                                ui.add_space(4.0);
                            }
                        }
                        self.dashboard_history(ui);
                    });

        self.dashboard_selected_hosts = selected;
        self.dashboard_selected_scripts = selected_scripts;
        self.dashboard_group_filter = group_filter;
        self.dashboard_status_filter = status_filter;
        self.dashboard_search = search;
        self.dashboard_new_group = new_group;
        self.dashboard_renaming_group = renaming;
        self.dashboard_rename_text = rename_text;
        self.dashboard_notice = notice;
        if let Some(dialog) = pending_confirm {
            self.confirm_dialog = Some(dialog);
        }
        self.show_dashboard = !close;
        if close {
            self.cancel_dashboard_probes();
        }
        if config_changed {
            let mut new_cfg = self.cfg.clone();
            new_cfg.profiles = profiles;
            new_cfg.groups = groups;
            if let Err(err) = self.save_config_guarded(&new_cfg) {
                self.dashboard_notice = Some(Notice {
                    text: err,
                    error: true,
                });
            } else {
                self.cfg = new_cfg;
                self.rebuild_profiles();
                self.runtime
                    .events
                    .push("дашборд", Level::Info, "группы хостов обновлены");
            }
        }
        for action in actions {
            match action {
                DashboardAction::OpenHost(name) => {
                    if let Some(index) = self
                        .profiles
                        .iter()
                        .position(|profile| profile.name == name)
                    {
                        cmds.push(Cmd::NewTab(index));
                        self.show_dashboard = false;
                    }
                }
                DashboardAction::RunScripts { hosts, scripts } => {
                    if !hosts.is_empty() && !scripts.is_empty() {
                        cmds.push(Cmd::RunScripts { hosts, scripts });
                        self.show_dashboard = false;
                    }
                }
                DashboardAction::Probe(name) => {
                    if let Some(profile) = self
                        .cfg
                        .profiles
                        .iter()
                        .find(|profile| profile.name == name)
                    {
                        let profile = profile.clone();
                        self.start_probe(profile);
                    }
                }
                DashboardAction::OpenScripts => {
                    cmds.push(Cmd::OpenScripts);
                }
                DashboardAction::OpenManager => {
                    cmds.push(Cmd::OpenManager(ManagerTab::Connections));
                }
                DashboardAction::OpenSessions => {
                    cmds.push(Cmd::OpenSessions);
                }
                DashboardAction::OpenSavedTab(id) => {
                    if !self.open_saved_tab(id) {
                        self.dashboard_notice = Some(Notice {
                            text: "Не удалось открыть сохранённую вкладку: профиль не найден."
                                .into(),
                            error: true,
                        });
                    }
                }
                DashboardAction::DeleteSavedTab(id) => {
                    let name = self
                        .saved_tabs
                        .iter()
                        .find(|saved| saved.id == id)
                        .map(|saved| saved.name.clone())
                        .unwrap_or_else(|| "сохранённая вкладка".to_owned());
                    self.confirm_dialog = Some(ConfirmDialog {
                        title: "Удалить сохранённую вкладку?".into(),
                        message: format!(
                            "Раскладка «{name}» будет удалена из сохранённых. После подтверждения доступна отмена в уведомлении."
                        ),
                        confirm_label: "Удалить вкладку".into(),
                        action: ConfirmAction::DeleteSavedTab(id),
                    });
                }
            }
        }
        if close {
            self.focus_request = self.focused_session;
        }
    }

    fn sessions_window(&mut self, ctx: &egui::Context, cmds: &mut Vec<Cmd>) {
        if !self.show_sessions {
            return;
        }
        self.reconcile_archive_with_sessions();
        let palette = self.palette_colors;
        let mut active_sessions: Vec<SessionRow> = self
            .sessions
            .values()
            .map(|session| SessionRow {
                id: session.id,
                title: session.title(),
                profile: session.profile.subtitle(),
                status: match &*session
                    .status
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                {
                    SessionStatus::Running => "запущено".to_owned(),
                    SessionStatus::Exited { code, .. } => format!("завершено (код {code})"),
                },
                started: session.started_at.format("%Y-%m-%d %H:%M:%S").to_string(),
                recording: session.recording_path.clone(),
                screen: session.screen_name.clone(),
            })
            .collect();
        active_sessions.sort_by_key(|row| row.id);
        let live_ids: HashSet<u64> = self.sessions.keys().copied().collect();
        let mut history: Vec<EvidenceEntry> = self
            .archive
            .iter()
            .filter(|entry| !live_ids.contains(&entry.session_id))
            .cloned()
            .collect();
        history.sort_by(|left, right| right.started.cmp(&left.started));
        let profile_names: Vec<String> = self
            .profiles
            .iter()
            .map(|profile| profile.name.clone())
            .collect();
        let screen_available = crate::session::screen_available_pub();
        let live_screens: HashSet<String> = self
            .sessions
            .values()
            .filter_map(|session| session.screen_name.clone())
            .collect();
        let history_screen_exists: HashMap<String, bool> = history
            .iter()
            .filter_map(|entry| entry.screen.clone())
            .map(|screen| {
                let exists = crate::session::screen_session_exists_named(&screen);
                (screen, exists)
            })
            .collect();
        let mut notice = self.sessions_notice.clone();
        let mut close = false;
        let mut focus: Option<u64> = None;
        let mut close_session: Option<u64> = None;
        let mut detach_session: Option<u64> = None;
        let mut repeat_profile: Option<String> = None;
        let mut resume_screen: Option<(String, String)> = None;
        let mut open_dir: Option<PathBuf> = None;
        let mut copy_path: Option<String> = None;
        let mut clear_history = false;
        let mut export = false;

        egui::Modal::new(egui::Id::unique("blazar-sessions"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(20))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_size(clamped_min_size(ui, 920.0, 600.0));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Сессии").size(design::scaled(18.0)).color(palette.text));
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(format!("активных: {}", active_sessions.len()))
                            .color(palette.muted)
                            .small(),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        let close_button =
                            design::icon_button(ui, &palette, design::Icon::Close, false, "Закрыть");
                        if close_button.clicked() {
                            close = true;
                        }
                        if ui.button("Экспорт доказательств").clicked() {
                            export = true;
                        }
                    });
                });
                ui.label(
                    RichText::new(
                        "Сессия — это одна плитка терминала. Для каждой сессии Blazar пишет лог (имя — дата и время старта), поэтому к ней можно вернуться даже после закрытия окна. История хранится в sessions.json и попадает в экспорт доказательств.",
                    )
                    .small()
                    .color(palette.muted),
                );
                if let Some(notice) = &notice {
                    ui.label(
                        RichText::new(&notice.text)
                            .small()
                            .color(if notice.error {
                                palette.danger
                            } else {
                                palette.success
                            }),
                    );
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("blazar-sessions-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("Активные")
                                .size(design::scaled(15.0))
                                .color(palette.text),
                        );
                        if active_sessions.is_empty() {
                            ui.label(
                                RichText::new("Нет активных сессий.")
                                    .small()
                                    .color(palette.muted),
                            );
                        }
                        for row in &active_sessions {
                            egui::Frame::NONE
                                .fill(palette.panel)
                                .corner_radius(8.0)
                                .stroke(egui::Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::same(8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        design::status_dot(ui, palette.success);
                                        ui.label(
                                            RichText::new(&row.title)
                                                .color(palette.text),
                                        );
                                        ui.label(
                                            RichText::new(&row.profile)
                                                .small()
                                                .color(palette.muted),
                                        );
                                        ui.label(
                                            RichText::new(&row.status)
                                                .small()
                                                .color(palette.muted),
                                        );
                                        if row.screen.is_some() {
                                            ui.label(
                                                RichText::new("screen")
                                                    .small()
                                                    .color(palette.accent),
                                            );
                                        }
                                        ui.with_layout(
                                            EguiLayout::right_to_left(Align::Center),
                                            |ui| {
                                                if row.screen.is_some() {
                                                    if ui.button("Завершить").clicked() {
                                                        close_session = Some(row.id);
                                                    }
                                                    if ui.button("Отсоединить").clicked() {
                                                        detach_session = Some(row.id);
                                                    }
                                                } else if ui.button("Закрыть").clicked() {
                                                    close_session = Some(row.id);
                                                }
                                                if ui.button("Показать").clicked() {
                                                    focus = Some(row.id);
                                                }
                                                if let Some(path) = &row.recording {
                                                    if ui.button("Логи").clicked() {
                                                        open_dir = path.parent().map(PathBuf::from);
                                                    }
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new("Копировать путь")
                                                                    .small()
                                                                    .color(palette.muted),
                                                            )
                                                            .frame(false),
                                                        )
                                                        .clicked()
                                                    {
                                                        copy_path = Some(
                                                            path.display().to_string(),
                                                        );
                                                    }
                                                }
                                            },
                                        );
                                    });
                                    ui.label(
                                        RichText::new(&row.started)
                                            .monospace()
                                            .small()
                                            .color(palette.muted),
                                    );
                                });
                            ui.add_space(6.0);
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("История")
                                    .size(design::scaled(15.0))
                                    .color(palette.text),
                            );
                            ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                                if !history.is_empty() && ui.button("Очистить историю").clicked() {
                                    clear_history = true;
                                }
                            });
                        });
                        if history.is_empty() {
                            ui.label(
                                RichText::new("История пока пуста. Закрытые сессии появятся здесь.")
                                    .small()
                                    .color(palette.muted),
                            );
                        }
                        for entry in history.iter().take(200) {
                            egui::Frame::NONE
                                .fill(palette.panel)
                                .corner_radius(8.0)
                                .stroke(egui::Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::same(8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&entry.title)
                                                .color(palette.text),
                                        );
                                        ui.label(
                                            RichText::new(&entry.host)
                                                .small()
                                                .color(palette.muted),
                                        );
                                        if entry.screen.is_some() {
                                            ui.label(
                                                RichText::new("screen")
                                                    .small()
                                                    .color(palette.accent),
                                            );
                                        }
                                        ui.label(
                                            RichText::new(
                                                entry
                                                    .started
                                                    .replace('T', " ")
                                                    .chars()
                                                    .take(19)
                                                    .collect::<String>(),
                                            )
                                            .monospace()
                                            .small()
                                            .color(palette.muted),
                                        );
                                        if let Some(ended) = &entry.ended {
                                            let ended = ended
                                                .replace('T', " ")
                                                .chars()
                                                .take(19)
                                                .collect::<String>();
                                            ui.label(
                                                RichText::new(format!("→ {ended}"))
                                                    .monospace()
                                                    .small()
                                                    .color(palette.muted),
                                            );
                                        } else {
                                            ui.label(
                                                RichText::new(if entry.screen.is_some() {
                                                    "экран отсоединён"
                                                } else {
                                                    "без данных о завершении"
                                                })
                                                .small()
                                                .color(palette.warn),
                                            );
                                        }
                                        if let Some(status) = &entry.status {
                                            ui.label(
                                                RichText::new(status)
                                                    .small()
                                                    .color(if status.contains("прервано")
                                                        || status.contains("не найден")
                                                    {
                                                        palette.danger
                                                    } else {
                                                        palette.muted
                                                    }),
                                            );
                                        }
                                        ui.with_layout(
                                            EguiLayout::right_to_left(Align::Center),
                                            |ui| {
                                                if let Some(screen) = &entry.screen {
                                                    if live_screens.contains(screen) {
                                                        ui.label(
                                                            RichText::new("уже открыта")
                                                                .small()
                                                                .color(palette.muted),
                                                        );
                                                    } else if screen_available
                                                        && history_screen_exists
                                                            .get(screen)
                                                            .copied()
                                                            .unwrap_or(false)
                                                    {
                                                        if ui
                                                            .button("Продолжить")
                                                            .on_hover_text(
                                                                "Подключиться к той же сессии screen",
                                                            )
                                                            .clicked()
                                                        {
                                                            resume_screen = Some((
                                                                entry.profile.clone(),
                                                                screen.clone(),
                                                            ));
                                                        }
                                                    } else {
                                                        ui.label(
                                                            RichText::new("screen не найден")
                                                                .small()
                                                                .color(palette.danger),
                                                        );
                                                    }
                                                }
                                                if profile_names
                                                    .iter()
                                                    .any(|name| name == &entry.profile)
                                                    && ui.button("Открыть заново").clicked()
                                                {
                                                    repeat_profile =
                                                        Some(entry.profile.clone());
                                                }
                                                if let Some(path) = &entry.recording {
                                                    if ui.button("Логи").clicked() {
                                                        open_dir =
                                                            Some(PathBuf::from(path))
                                                                .and_then(|path| path.parent().map(PathBuf::from));
                                                    }
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new("Копировать путь")
                                                                    .small()
                                                                    .color(palette.muted),
                                                            )
                                                            .frame(false),
                                                        )
                                                        .clicked()
                                                    {
                                                        copy_path = Some(path.clone());
                                                    }
                                                }
                                            },
                                        );
                                    });
                                });
                            ui.add_space(6.0);
                        }
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(
                                "Опция «Сохранять сессии через screen» в настройках позволяет продолжить тот же процесс после закрытия Blazar; без неё сессия открывается заново с тем же профилем.",
                            )
                            .small()
                            .color(palette.muted),
                        );
                    });
            });

        self.sessions_notice = notice.take();
        if clear_history && self.confirm_dialog.is_none() {
            self.confirm_dialog = Some(ConfirmDialog {
                title: "Очистить историю сессий?".into(),
                message: format!(
                    "Из истории будет удалено записей: {}. Файлы записей и логи останутся на диске; активные сессии не затрагиваются.",
                    history.len()
                ),
                confirm_label: "Очистить историю".into(),
                action: ConfirmAction::ClearHistory,
            });
        }
        if let Some(path) = open_dir {
            let _ = std::process::Command::new("xdg-open")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        if let Some(path) = copy_path {
            ctx.copy_text(path);
        }
        if let Some(id) = focus {
            cmds.push(Cmd::FocusSession(id));
            self.show_sessions = false;
        }
        if let Some(id) = close_session {
            cmds.push(Cmd::ClosePane(id));
        }
        if let Some(id) = detach_session {
            self.shutdown_session_with_mode(id, true);
            self.sessions_notice = Some(Notice {
                text: "Сессия screen отсоединена, процесс продолжает работу.".into(),
                error: false,
            });
        }
        if let Some((profile_name, screen_name)) = resume_screen {
            match self.resume_screen_session(&profile_name, &screen_name) {
                Ok(_) => self.show_sessions = false,
                Err(err) => {
                    self.sessions_notice = Some(Notice {
                        text: err,
                        error: true,
                    });
                }
            }
        }
        if let Some(name) = repeat_profile
            && let Some(index) = self
                .profiles
                .iter()
                .position(|profile| profile.name == name)
        {
            cmds.push(Cmd::NewTab(index));
            self.show_sessions = false;
        }
        if export {
            cmds.push(Cmd::OpenExport);
        }
        if close {
            self.show_sessions = false;
            self.focus_request = self.focused_session;
        }
    }

    fn launch_key_deploy(&mut self, key: &SshKeyInfo, hosts: &[Profile], mode: DeployMode) {
        let mut commands: Vec<(String, String)> = Vec::new();
        for host in hosts {
            if let Some(command) = keys::ssh_copy_id_command(host, key) {
                commands.push((keys::ssh_target(host), command));
            }
        }
        if commands.is_empty() {
            self.deploy_notice = Some(Notice {
                text: "Не выбрано ни одного SSH-хоста.".into(),
                error: true,
            });
            return;
        }
        let names: Vec<&str> = commands.iter().map(|(name, _)| name.as_str()).collect();
        match mode {
            DeployMode::Queue => {
                let mut parts: Vec<String> = Vec::new();
                let total = commands.len();
                for (index, (target, command)) in commands.iter().enumerate() {
                    parts.push(format!(
                        "printf '\n=== %s ===\n' {}",
                        keys::shell_quote(target)
                    ));
                    parts.push(command.clone());
                    if index + 1 < total {
                        parts.push("printf 'Нажмите Enter для следующего хоста...\n'".to_owned());
                        parts.push("read -r _".to_owned());
                    }
                }
                let script = parts.join("; ");
                let profile = Profile {
                    name: format!("Развёртывание ключа {}", key.name),
                    kind: ProfileKind::Local,
                    on_connect: vec![script],
                    on_connect_delay_ms: Some(900),
                    record: Some(true),
                    ..Default::default()
                };
                let title = format!("Ключ {} → {} хост(ов)", key.name, commands.len());
                if self.create_tab_with_profile(&profile, &title).is_some() {
                    self.runtime.events.push(
                        "ключи",
                        Level::Info,
                        format!(
                            "запущено последовательное развёртывание ключа {} на {}",
                            key.name,
                            names.join(", ")
                        ),
                    );
                }
            }
            DeployMode::Tabs => {
                for (target, command) in &commands {
                    let profile = Profile {
                        name: format!("Ключ {} → {}", key.name, target),
                        kind: ProfileKind::Local,
                        on_connect: vec![command.clone()],
                        on_connect_delay_ms: Some(800),
                        record: Some(true),
                        ..Default::default()
                    };
                    self.create_tab_with_profile(&profile, &format!("Ключ → {target}"));
                }
                self.runtime.events.push(
                    "ключи",
                    Level::Info,
                    format!(
                        "запущено развёртывание ключа {} на {} (отдельные вкладки)",
                        key.name,
                        names.join(", ")
                    ),
                );
            }
            DeployMode::Copy => {}
        }
        self.show_deploy = false;
    }

    fn deploy_window(&mut self, ctx: &egui::Context) {
        if !self.show_deploy {
            return;
        }
        let palette = self.palette_colors;
        let Some(key_path) = self.deploy_key.clone() else {
            self.show_deploy = false;
            return;
        };
        let keys_list = if self.manager_keys.is_empty() {
            keys::scan_keys()
        } else {
            self.manager_keys.clone()
        };
        let Some(key) = keys_list.iter().find(|key| key.path == key_path).cloned() else {
            self.show_deploy = false;
            return;
        };
        let hosts: Vec<Profile> = self
            .cfg
            .profiles
            .iter()
            .filter(|profile| profile.kind == ProfileKind::Ssh)
            .cloned()
            .collect();
        let mut selected = self.deploy_hosts.clone();
        let mut mode = self.deploy_mode;
        let mut notice = self.deploy_notice.clone();
        let mut close = false;
        let mut deploy = false;

        egui::Modal::new(egui::Id::unique("blazar-deploy"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(20))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_size(clamped_min_size(ui, 820.0, 590.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Массовое развёртывание ключа")
                            .size(design::scaled(18.0))
                            .color(palette.text),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        let close_button =
                            design::icon_button(ui, &palette, design::Icon::Close, false, "Закрыть");
                        if close_button.clicked() {
                            close = true;
                        }
                    });
                });
                ui.label(
                    RichText::new(format!(
                        "Ключ: {} · {}",
                        key.name,
                        keys::short_path(&key.public_path)
                    ))
                    .small()
                    .color(palette.success),
                );
                ui.label(
                    RichText::new(
                        "На сервер копируется только публичная часть. Приватный ключ остаётся на этой машине.",
                    )
                    .small()
                    .color(palette.muted),
                );
                if let Some(notice) = &notice {
                    ui.label(
                        RichText::new(&notice.text)
                            .small()
                            .color(if notice.error {
                                palette.danger
                            } else {
                                palette.success
                            }),
                    );
                }
                ui.separator();
                let selected_hosts: Vec<Profile> = hosts
                    .iter()
                    .filter(|profile| selected.contains(&profile.name))
                    .cloned()
                    .collect();
                let mut commands: Vec<(String, String)> = Vec::new();
                for profile in &selected_hosts {
                    if let Some(command) = keys::ssh_copy_id_command(profile, &key) {
                        commands.push((keys::ssh_target(profile), command));
                    }
                }
                let preview = match mode {
                    DeployMode::Queue => {
                        let total = commands.len();
                        let mut parts: Vec<String> = Vec::new();
                        for (index, (target, command)) in commands.iter().enumerate() {
                            parts.push(format!(
                                "printf '\n=== %s ===\n' {}",
                                keys::shell_quote(target)
                            ));
                            parts.push(command.clone());
                            if index + 1 < total {
                                parts.push(
                                    "printf 'Нажмите Enter для следующего хоста...\n'"
                                        .to_owned(),
                                );
                                parts.push("read -r _".to_owned());
                            }
                        }
                        parts.join("; ")
                    }
                    _ => commands
                        .iter()
                        .map(|(_, command)| command.as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                };

                egui::ScrollArea::vertical()
                    .id_salt("blazar-deploy-scroll")
                    .max_height(320.0)
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("Хосты")
                                .size(design::scaled(15.0))
                                .color(palette.text),
                        );
                        if hosts.is_empty() {
                            ui.label(
                                RichText::new(
                                    "Нет SSH-подключений. Добавьте их в менеджере подключений.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Выбрать все").clicked() {
                                for profile in &hosts {
                                    selected.insert(profile.name.clone());
                                }
                            }
                            if ui.button("Снять все").clicked() {
                                selected.clear();
                            }
                        });
                        for profile in &hosts {
                            let mut checked = selected.contains(&profile.name);
                            let label = format!(
                                "{}  ·  {}{}",
                                profile.name,
                                profile.subtitle(),
                                profile
                                    .group
                                    .as_deref()
                                    .filter(|group| !group.is_empty())
                                    .map(|group| format!("  ·  группа: {group}"))
                                    .unwrap_or_default()
                            );
                            if ui.checkbox(&mut checked, label).changed() {
                                if checked {
                                    selected.insert(profile.name.clone());
                                } else {
                                    selected.remove(&profile.name);
                                }
                            }
                        }
                        ui.add_space(10.0);
                        ui.separator();
                        ui.label(
                            RichText::new("Способ развёртывания")
                                .size(design::scaled(15.0))
                                .color(palette.text),
                        );
                        ui.radio_value(
                            &mut mode,
                            DeployMode::Queue,
                            "Очередью в одной вкладке: ssh-copy-id спросит пароль по очереди, между хостами пауза",
                        );
                        ui.radio_value(
                            &mut mode,
                            DeployMode::Tabs,
                            "Отдельными вкладками: по одной вкладке на хост",
                        );
                        ui.radio_value(
                            &mut mode,
                            DeployMode::Copy,
                            "Только показать команды: скопировать и выполнить вручную",
                        );
                        ui.add_space(8.0);
                        if matches!(mode, DeployMode::Copy) {
                            ui.label(
                                RichText::new("Команды для ручного запуска")
                                    .small()
                                    .color(palette.muted),
                            );
                            design::readonly_field(ui, &palette, &preview, 180.0);
                        } else {
                            ui.label(
                                RichText::new(format!(
                                    "Будет задействовано хостов: {} · команд: {}",
                                    selected_hosts.len(),
                                    commands.len()
                                ))
                                .small()
                                .color(palette.muted),
                            );
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    if mode == DeployMode::Copy {
                        if ui
                            .add_enabled(!preview.is_empty(), egui::Button::new("Копировать команды"))
                            .clicked()
                        {
                            ui.ctx().copy_text(preview.clone());
                            notice = Some(Notice {
                                text: "Команды скопированы в буфер.".into(),
                                error: false,
                            });
                        }
                    } else if ui
                        .add_enabled(
                            !selected_hosts.is_empty(),
                            egui::Button::new("Развернуть")
                                .fill(palette.accent),
                        )
                        .clicked()
                    {
                        deploy = true;
                    }
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if ui.button("Закрыть").clicked() {
                            close = true;
                        }
                    });
                });
            });

        self.deploy_hosts = selected;
        self.deploy_mode = mode;
        self.deploy_notice = notice;
        if deploy {
            let hosts_selected: Vec<Profile> = hosts
                .into_iter()
                .filter(|profile| self.deploy_hosts.contains(&profile.name))
                .collect();
            let key = keys_list
                .iter()
                .find(|key| key.path == key_path)
                .cloned()
                .unwrap_or(key);
            self.launch_key_deploy(&key, &hosts_selected, mode);
        }
        if close {
            self.show_deploy = false;
            self.focus_request = self.focused_session;
        }
    }

    fn manager_window(&mut self, ctx: &egui::Context) {
        if !self.show_manager {
            return;
        }
        let palette = self.palette_colors;
        let host_rows: Vec<(usize, String, String)> = self
            .cfg
            .profiles
            .iter()
            .enumerate()
            .map(|(index, profile)| {
                let mut subtitle = profile.subtitle();
                if let Some(group) = profile.group.as_deref().filter(|group| !group.is_empty()) {
                    subtitle.push_str(" · ");
                    subtitle.push_str(group);
                }
                (index, profile.name.clone(), subtitle)
            })
            .collect();
        let keys = self.manager_keys.clone();
        let mut all_profiles = self.cfg.profiles.clone();
        let group_names = self.cfg.groups.clone();
        let mut draft = self.manager_draft.clone();
        let mut tab = self.manager_tab;
        let mut notice = self.manager_notice.clone();
        let mut filter = self.manager_filter.clone();
        let mut delete_confirm = self.manager_delete_confirm;
        let mut key_selected = self.manager_key_selected.clone();
        let mut reveal_private = self.manager_key_reveal_private;
        let mut keygen = self.keygen.clone();

        if key_selected
            .as_ref()
            .is_some_and(|path| !keys.iter().any(|key| &key.path == path))
        {
            key_selected = keys.first().map(|key| key.path.clone());
            reveal_private = false;
        } else if key_selected.is_none() {
            key_selected = keys.first().map(|key| key.path.clone());
        }

        let mut select_host: Option<Option<usize>> = None;
        let mut save_host = false;
        let mut delete_host = false;
        let mut reset_form = false;
        let mut generate_key = false;
        let mut refresh_keys = false;
        let mut close = false;
        let mut usage_changes: Vec<(String, Option<String>)> = Vec::new();
        let mut open_deploy: Option<SshKeyInfo> = None;
        let mut open_import = false;
        let mut register_alias: Option<String> = None;
        let aliases: Vec<String> = config::effective_ssh_config_path(&self.cfg.general)
            .map(|path| config::ssh_config_aliases_from(&path))
            .unwrap_or_default()
            .into_iter()
            .filter(|alias| {
                !self
                    .cfg
                    .profiles
                    .iter()
                    .any(|profile| profile.kind == ProfileKind::Ssh && profile.host == *alias)
            })
            .collect();

        egui::Modal::new(egui::Id::unique("blazar-manager"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(20))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_size(clamped_min_size(ui, 900.0, 600.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if draft.as_ref().is_some_and(HostDraft::is_dirty) {
                            "Подключения и ключи · не сохранено"
                        } else {
                            "Подключения и ключи"
                        })
                        .size(design::scaled(18.0))
                        .color(palette.text),
                    );
                    ui.add_space(16.0);
                    if ui
                        .selectable_label(tab == ManagerTab::Connections, "Подключения")
                        .clicked()
                    {
                        tab = ManagerTab::Connections;
                        delete_confirm = false;
                        notice = None;
                    }
                    if ui
                        .selectable_label(tab == ManagerTab::Keys, "Ключи SSH")
                        .clicked()
                    {
                        tab = ManagerTab::Keys;
                        delete_confirm = false;
                        notice = None;
                    }
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if design::icon_button(ui, &palette, design::Icon::Close, false, "Закрыть")
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
                ui.separator();
                if let Some(current) = &notice {
                    ui.label(
                        RichText::new(&current.text)
                            .color(if current.error {
                                palette.danger
                            } else {
                                palette.success
                            })
                            .small(),
                    );
                    ui.add_space(4.0);
                }

                let body = ui.available_rect_before_wrap();
                ui.allocate_rect(body, egui::Sense::hover());
                let left_width = 280.0;
                let gap = 16.0;
                let left_rect = egui::Rect::from_min_size(
                    body.min,
                    egui::vec2(left_width, body.height()),
                );
                let right_rect = egui::Rect::from_min_size(
                    egui::pos2(body.min.x + left_width + gap, body.min.y),
                    egui::vec2((body.width() - left_width - gap).max(300.0), body.height()),
                );
                ui.painter().line_segment(
                    [
                        egui::pos2(body.min.x + left_width + gap / 2.0, body.min.y),
                        egui::pos2(body.min.x + left_width + gap / 2.0, body.max.y),
                    ],
                    egui::Stroke::new(1.0, palette.border),
                );

                let mut left_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(left_rect)
                        .layout(EguiLayout::top_down(Align::Min))
                        .id_salt(("manager-left", tab == ManagerTab::Keys)),
                );
                let mut right_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(right_rect)
                        .layout(EguiLayout::top_down(Align::Min))
                        .id_salt(("manager-right", tab == ManagerTab::Keys)),
                );

                match tab {
                    ManagerTab::Connections => {
                        left_ui.label(
                            RichText::new("Подключения")
                                .size(design::scaled(15.0))
                                .color(palette.text),
                        );
                        left_ui.add(
                            egui::TextEdit::singleline(&mut filter)
                                .hint_text("Поиск по названию или хосту…")
                                .desired_width(f32::INFINITY),
                        );
                        left_ui.add_space(6.0);
                        let list_height = (left_rect.height() - 110.0).max(120.0);
                        egui::ScrollArea::vertical()
                            .id_salt("manager-host-list")
                            .max_height(list_height)
                            .auto_shrink([false, false])
                            .show(&mut left_ui, |ui| {
                                let needle = filter.trim().to_lowercase();
                                let mut found = false;
                                for (index, name, subtitle) in &host_rows {
                                    let haystack = format!("{name} {subtitle}").to_lowercase();
                                    if !needle.is_empty() && !haystack.contains(&needle) {
                                        continue;
                                    }
                                    found = true;
                                    let selected = draft
                                        .as_ref()
                                        .is_some_and(|draft| draft.index == Some(*index));
                                    if ui
                                        .add(
                                            egui::Button::selectable(
                                                selected,
                                                format!("{name}\n{subtitle}"),
                                            )
                                            .min_size(egui::vec2(ui.available_width(), 44.0)),
                                        )
                                        .clicked()
                                    {
                                        select_host = Some(Some(*index));
                                    }
                                }
                                if !found {
                                    ui.label(
                                        RichText::new("Ничего не найдено")
                                            .color(palette.muted)
                                            .small(),
                                    );
                                }
                            });
                        if left_ui
                            .add(
                                egui::Button::new("+ Добавить подключение")
                                    .min_size(egui::vec2(left_ui.available_width(), 32.0)),
                            )
                            .clicked()
                        {
                            select_host = Some(None);
                        }
                        if left_ui
                            .add(
                                egui::Button::new("Импорт профилей…")
                                    .min_size(egui::vec2(left_ui.available_width(), 28.0)),
                            )
                            .clicked()
                        {
                            open_import = true;
                        }
                        if !aliases.is_empty() {
                            left_ui.separator();
                            left_ui.label(
                                RichText::new("SSH-алиасы из ssh_config")
                                    .small()
                                    .color(palette.muted),
                            );
                            for alias in &aliases {
                                if left_ui
                                    .button(format!("Зарегистрировать {alias}"))
                                    .on_hover_text("Добавить алиас как обычный профиль")
                                    .clicked()
                                {
                                    register_alias = Some(alias.clone());
                                }
                            }
                        }

                        if let Some(draft) = draft.as_mut() {
                            let form_height = (right_rect.height() - 80.0).max(140.0);
                            egui::ScrollArea::vertical()
                                .id_salt("manager-host-form")
                                .max_height(form_height)
                                .auto_shrink([false, false])
                                .show(&mut right_ui, |ui| {
                                    manager_field(ui, "Название", &palette, |ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut draft.form.name)
                                                .desired_width(f32::INFINITY),
                                        );
                                    });
                                    ui.label(
                                        RichText::new("Тип").color(palette.muted).small(),
                                    );
                                    egui::ComboBox::from_id_salt("manager-kind")
                                        .selected_text(match draft.form.kind {
                                            ProfileKind::Ssh => "SSH",
                                            ProfileKind::Local => "Локальная оболочка",
                                        })
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut draft.form.kind,
                                                ProfileKind::Ssh,
                                                "SSH",
                                            );
                                            ui.selectable_value(
                                                &mut draft.form.kind,
                                                ProfileKind::Local,
                                                "Локальная оболочка",
                                            );
                                        });
                                    if draft.form.kind == ProfileKind::Ssh {
                                        manager_field(
                                            ui,
                                            "Группа (необязательно)",
                                            &palette,
                                            |ui| {
                                                ui.add(
                                                    egui::TextEdit::singleline(
                                                        &mut draft.form.group,
                                                    )
                                                    .hint_text("prod, test, staging")
                                                    .desired_width(f32::INFINITY),
                                                );
                                            },
                                        );
                                        if !group_names.is_empty() {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Существующие группы: {}",
                                                    group_names.join(", ")
                                                ))
                                                .small()
                                                .color(palette.muted),
                                            );
                                        }
                                    }
                                    ui.add_space(2.0);
                                    if draft.form.kind == ProfileKind::Ssh {
                                        manager_field(
                                            ui,
                                            "Хост или алиас из ~/.ssh/config",
                                            &palette,
                                            |ui| {
                                                ui.add(
                                                    egui::TextEdit::singleline(
                                                        &mut draft.form.host,
                                                    )
                                                    .hint_text("prod или 192.0.2.10")
                                                    .desired_width(f32::INFINITY),
                                                );
                                            },
                                        );
                                        ui.columns(2, |columns| {
                                            manager_field(
                                                &mut columns[0],
                                                "Пользователь",
                                                &palette,
                                                |ui| {
                                                    ui.add(
                                                        egui::TextEdit::singleline(
                                                            &mut draft.form.user,
                                                        )
                                                        .desired_width(f32::INFINITY),
                                                    );
                                                },
                                            );
                                            manager_field(
                                                &mut columns[1],
                                                "Порт",
                                                &palette,
                                                |ui| {
                                                    ui.add(
                                                        egui::TextEdit::singleline(
                                                            &mut draft.form.port,
                                                        )
                                                        .hint_text("22")
                                                        .desired_width(f32::INFINITY),
                                                    );
                                                },
                                            );
                                        });
                                        ui.label(
                                            RichText::new("Аутентификация")
                                                .color(palette.muted)
                                                .small(),
                                        );
                                        egui::ComboBox::from_id_salt("manager-auth")
                                            .selected_text(match draft.form.auth {
                                                AuthMode::Key => "Ключ / ssh-agent",
                                                AuthMode::Password => "Пароль",
                                            })
                                            .show_ui(ui, |ui| {
                                                ui.selectable_value(
                                                    &mut draft.form.auth,
                                                    AuthMode::Key,
                                                    "Ключ / ssh-agent",
                                                );
                                                ui.selectable_value(
                                                    &mut draft.form.auth,
                                                    AuthMode::Password,
                                                    "Пароль",
                                                );
                                            });
                                        if draft.form.auth == AuthMode::Key {
                                        manager_field(
                                            ui,
                                            "Путь к ключу SSH",
                                            &palette,
                                            |ui| {
                                                ui.add(
                                                    egui::TextEdit::singleline(
                                                        &mut draft.form.identity,
                                                    )
                                                    .hint_text("~/.ssh/id_ed25519")
                                                    .desired_width(f32::INFINITY),
                                                );
                                            },
                                        );
                                        if !keys.is_empty() {
                                            ui.label(
                                                RichText::new("Выбрать существующий ключ")
                                                    .color(palette.muted)
                                                    .small(),
                                            );
                                            let current = keys
                                                .iter()
                                                .find(|key| {
                                                    keys::short_path(&key.path)
                                                        == draft.form.identity
                                                })
                                                .map(|key| key.name.clone())
                                                .unwrap_or_else(|| {
                                                    if draft.form.identity.trim().is_empty() {
                                                        "Не выбран".into()
                                                    } else {
                                                        draft.form.identity.clone()
                                                    }
                                                });
                                            egui::ComboBox::from_id_salt("manager-identity")
                                                .selected_text(current)
                                                .show_ui(ui, |ui| {
                                                    if ui
                                                        .selectable_label(
                                                            draft
                                                                .form
                                                                .identity
                                                                .trim()
                                                                .is_empty(),
                                                            "Не использовать ключ",
                                                        )
                                                        .clicked()
                                                    {
                                                        draft.form.identity.clear();
                                                    }
                                                    for key in &keys {
                                                        let label = format!(
                                                            "{}  ·  {}",
                                                            key.name,
                                                            keys::short_path(&key.path)
                                                        );
                                                        if ui.selectable_label(false, label).clicked()
                                                        {
                                                            draft.form.identity =
                                                                keys::short_path(&key.path);
                                                        }
                                                    }
                                                });
                                            ui.label(
                                                RichText::new(
                                                    "Ключи можно посмотреть и создать на вкладке «Ключи SSH».",
                                                )
                                                .color(palette.muted)
                                                .small(),
                                            );
                                        }
                                        } else {
                                            manager_field(
                                                ui,
                                                "Пароль",
                                                &palette,
                                                |ui| {
                                                    ui.add(
                                                        egui::TextEdit::singleline(
                                                            &mut draft.form.password,
                                                        )
                                                        .password(true)
                                                        .hint_text("пусто — ssh спросит в терминале")
                                                        .desired_width(f32::INFINITY),
                                                    );
                                                },
                                            );
                                            ui.label(
                                                RichText::new(
                                                    "Пароль хранится локально в secrets.toml (chmod 600), не в config.toml и подаётся автоматически только для хостов, уже известных в known_hosts. Для нового хоста подтвердите host key и введите пароль в терминале. Пустое поле — ssh спросит пароль в терминале.",
                                                )
                                                .small()
                                                .color(palette.muted),
                                            );
                                        }
                                        manager_field(
                                            ui,
                                            "Доп. аргументы ssh (по одному на строку)",
                                            &palette,
                                            |ui| {
                                                ui.add(
                                                    egui::TextEdit::multiline(
                                                        &mut draft.form.extra_args,
                                                    )
                                                    .desired_rows(2)
                                                    .desired_width(f32::INFINITY),
                                                );
                                            },
                                        );
                                    } else {
                                        manager_field(ui, "Оболочка", &palette, |ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut draft.form.shell)
                                                    .hint_text("$SHELL или /bin/bash")
                                                    .desired_width(f32::INFINITY),
                                            );
                                        });
                                        manager_field(
                                            ui,
                                            "Рабочий каталог",
                                            &palette,
                                            |ui| {
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut draft.form.cwd)
                                                        .desired_width(f32::INFINITY),
                                                );
                                            },
                                        );
                                    }
                                    editor::code_field(
                                        ui,
                                        &palette,
                                        "manager-on-connect",
                                        "Команды при подключении (on_connect, по одной на строку)",
                                        "Shell / bash · подсветка синтаксиса и нумерация строк",
                                        &mut draft.form.on_connect,
                                        3,
                                        "cd /opt/app",
                                    );
                                    manager_field(
                                        ui,
                                        "Задержка on_connect, мс (пусто — как в настройках)",
                                        &palette,
                                        |ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut draft.form.on_connect_delay_ms,
                                                )
                                                .desired_width(f32::INFINITY),
                                            );
                                        },
                                    );
                                    ui.label(
                                        RichText::new("Запись сессии")
                                            .color(palette.muted)
                                            .small(),
                                    );
                                    egui::ComboBox::from_id_salt("manager-record")
                                        .selected_text(draft.form.record.label())
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut draft.form.record,
                                                RecordChoice::Default,
                                                "Как в настройках",
                                            );
                                            ui.selectable_value(
                                                &mut draft.form.record,
                                                RecordChoice::On,
                                                "Записывать",
                                            );
                                            ui.selectable_value(
                                                &mut draft.form.record,
                                                RecordChoice::Off,
                                                "Не записывать",
                                            );
                                        });
                                    ui.add_space(8.0);
                                    ui.separator();
                                    ui.label(
                                        RichText::new("Хуки")
                                            .size(design::scaled(15.0))
                                            .color(palette.text),
                                    );
                                    ui.label(
                                        RichText::new(
                                            "Выполняются локально; доступны переменные BLAZAR_*. Пусто — хук выключен.",
                                        )
                                        .color(palette.muted)
                                        .small(),
                                    );
                                    editor::code_field(
                                        ui,
                                        &palette,
                                        "manager-hook-pre-connect",
                                        "Перед подключением (pre_connect)",
                                        "Shell / bash · выполняется локально; доступны переменные BLAZAR_*",
                                        &mut draft.form.hooks.pre_connect,
                                        3,
                                        "echo подключаюсь",
                                    );
                                    editor::code_field(
                                        ui,
                                        &palette,
                                        "manager-hook-post-connect",
                                        "После подключения (post_connect)",
                                        "Shell / bash · выполняется локально; доступны переменные BLAZAR_*",
                                        &mut draft.form.hooks.post_connect,
                                        3,
                                        r#"notify-send Blazar "Подключено""#,
                                    );
                                    editor::code_field(
                                        ui,
                                        &palette,
                                        "manager-hook-pre-disconnect",
                                        "Перед отключением (pre_disconnect)",
                                        "Shell / bash · выполняется локально; доступны переменные BLAZAR_*",
                                        &mut draft.form.hooks.pre_disconnect,
                                        3,
                                        "echo закрываю",
                                    );
                                    editor::code_field(
                                        ui,
                                        &palette,
                                        "manager-hook-post-disconnect",
                                        "После отключения (post_disconnect)",
                                        "Shell / bash · выполняется локально; доступны переменные BLAZAR_*",
                                        &mut draft.form.hooks.post_disconnect,
                                        3,
                                        r#"echo "$BLAZAR_PROFILE завершён""#,
                                    );
                                });

                            let validation = draft.form.to_profile(&draft.base);
                            right_ui.add_space(4.0);
                            if let Err(err) = &validation {
                                right_ui.label(
                                    RichText::new(err).color(palette.danger).small(),
                                );
                            }
                            right_ui.separator();
                            right_ui.horizontal(|ui| {
                                if draft.index.is_some() {
                                    if delete_confirm {
                                        ui.label(
                                            RichText::new("Удалить подключение?")
                                                .color(palette.danger),
                                        );
                                        if ui
                                            .add(egui::Button::new(
                                                RichText::new("Удалить")
                                                    .color(palette.danger),
                                            ))
                                            .clicked()
                                        {
                                            delete_host = true;
                                        }
                                        if ui.button("Нет").clicked() {
                                            delete_confirm = false;
                                        }
                                    } else if ui
                                        .add(egui::Button::new(
                                            RichText::new("Удалить")
                                                .color(palette.danger),
                                        ))
                                        .clicked()
                                    {
                                        delete_confirm = true;
                                    }
                                }
                                ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                                    let can_save = validation.is_ok()
                                        && (draft.index.is_none() || draft.is_dirty());
                                    let save_button = egui::Button::new(
                                        RichText::new("Сохранить")
                                            .color(palette.on_accent()),
                                    )
                                    .fill(palette.accent);
                                    if ui.add_enabled(can_save, save_button).clicked() {
                                        save_host = true;
                                    }
                                    if ui.button("Отмена").clicked() {
                                        reset_form = true;
                                    }
                                });
                            });
                            if reset_form {
                                draft.form = HostForm::from_profile(&draft.base);
                                delete_confirm = false;
                            }
                        } else {
                            right_ui.vertical_centered(|ui| {
                                ui.add_space(120.0);
                                ui.label(
                                    RichText::new("Нет подключений")
                                        .size(design::scaled(15.0))
                                        .color(palette.text),
                                );
                                ui.label(
                                    RichText::new(
                                        "Добавьте SSH-хост или локальную оболочку.",
                                    )
                                    .color(palette.muted)
                                    .small(),
                                );
                                if ui.button("+ Добавить подключение").clicked() {
                                    select_host = Some(None);
                                }
                            });
                        }
                    }
                    ManagerTab::Keys => {
                        egui::ScrollArea::vertical()
                            .id_salt("manager-keys-left")
                            .max_height(left_rect.height())
                            .auto_shrink([false, false])
                            .show(&mut left_ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Ключи в ~/.ssh")
                                            .size(design::scaled(15.0))
                                            .color(palette.text),
                                    );
                                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                                        if ui.button("Обновить").clicked() {
                                            refresh_keys = true;
                                        }
                                    });
                                });
                                if keys.is_empty() {
                                    ui.label(
                                        RichText::new(
                                            "Ключей пока нет. Создайте первый ниже.",
                                        )
                                        .color(palette.muted)
                                        .small(),
                                    );
                                }
                                let selected_before = key_selected.clone();
                                for key in &keys {
                                    let selected = selected_before.as_ref() == Some(&key.path);
                                    let kind = key
                                        .public_key
                                        .as_deref()
                                        .and_then(|text| text.split_whitespace().next())
                                        .unwrap_or("ключ");
                                    let used = all_profiles
                                        .iter()
                                        .filter(|profile| keys::profile_uses_key(profile, key))
                                        .count();
                                    if ui
                                        .add(
                                            egui::Button::selectable(
                                                selected,
                                                format!(
                                                    "{}\n{} · подключений: {}",
                                                    key.name, kind, used
                                                ),
                                            )
                                            .min_size(egui::vec2(ui.available_width(), 40.0)),
                                        )
                                        .clicked()
                                    {
                                        key_selected = Some(key.path.clone());
                                        reveal_private = false;
                                    }
                                }
                                ui.add_space(8.0);
                                ui.separator();
                                ui.label(
                                    RichText::new("Новый ключ ed25519")
                                        .size(design::scaled(15.0))
                                        .color(palette.text),
                                );
                                manager_field(ui, "Имя файла", &palette, |ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut keygen.name)
                                            .hint_text("id_ed25519")
                                            .desired_width(f32::INFINITY),
                                    );
                                });
                                manager_field(ui, "Комментарий", &palette, |ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut keygen.comment)
                                            .desired_width(f32::INFINITY),
                                    );
                                });
                                manager_field(
                                    ui,
                                    "Парольная фраза (необязательно)",
                                    &palette,
                                    |ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut keygen.passphrase)
                                                .password(true)
                                                .desired_width(f32::INFINITY),
                                        );
                                    },
                                );
                                if ui.button("Создать ключ").clicked() {
                                    generate_key = true;
                                }
                                ui.label(
                                    RichText::new(
                                        "Файлы создаются в ~/.ssh; существующие не перезаписываются.",
                                    )
                                    .color(palette.muted)
                                    .small(),
                                );
                            });

                        egui::ScrollArea::vertical()
                            .id_salt("manager-key-details")
                            .max_height(right_rect.height())
                            .auto_shrink([false, false])
                            .show(&mut right_ui, |ui| {
                                let key = key_selected
                                    .as_ref()
                                    .and_then(|path| keys.iter().find(|key| &key.path == path));
                                let Some(key) = key else {
                                    ui.label(
                                        RichText::new(
                                            "Выберите ключ слева или создайте новый.",
                                        )
                                        .color(palette.muted),
                                    );
                                    return;
                                };
                                let kind = key
                                    .public_key
                                    .as_deref()
                                    .and_then(|text| text.split_whitespace().next())
                                    .unwrap_or("ключ");
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&key.name)
                                            .size(design::scaled(18.0))
                                            .color(palette.text),
                                    );
                                    ui.label(
                                        RichText::new(kind).color(palette.accent).small(),
                                    );
                                });
                                ui.label(
                                    RichText::new(keys::short_path(&key.path))
                                        .color(palette.muted)
                                        .small()
                                        .monospace(),
                                );
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new("Используется в подключениях")
                                        .size(design::scaled(15.0))
                                        .color(palette.text),
                                );
                                let used_names: Vec<String> = all_profiles
                                    .iter()
                                    .filter(|profile| keys::profile_uses_key(profile, key))
                                    .map(|profile| profile.name.clone())
                                    .collect();
                                if used_names.is_empty() {
                                    ui.label(
                                        RichText::new("Пока не используется ни в одном подключении.")
                                            .small()
                                            .color(palette.muted),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(format!("• {}", used_names.join("\n• ")))
                                            .small()
                                            .color(palette.text),
                                    );
                                }
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new("Публичный ключ")
                                        .size(design::scaled(15.0))
                                        .color(palette.text),
                                );
                                let public_key = key.public_key.clone().unwrap_or_else(|| {
                                    "Публичный ключ не найден".into()
                                });
                                design::readonly_field(ui, &palette, &public_key, 80.0);
                                if ui.button("Копировать публичный ключ").clicked() {
                                    ui.ctx().copy_text(public_key.clone());
                                    notice = Some(Notice {
                                        text: "Публичный ключ скопирован.".into(),
                                        error: false,
                                    });
                                }
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new("Приватный ключ")
                                        .size(design::scaled(15.0))
                                        .color(palette.text),
                                );
                                ui.label(
                                    RichText::new(
                                        "Приватный ключ — секрет. Не отправляйте его на сервер и не вставляйте в чаты.",
                                    )
                                    .color(palette.warn)
                                    .small(),
                                );
                                ui.checkbox(&mut reveal_private, "Показать приватный ключ");
                                let private_text = if reveal_private {
                                    keys::read_private_key(key)
                                } else {
                                    None
                                };
                                if let Some(text) = private_text {
                                    design::readonly_field(ui, &palette, &text, 140.0);
                                    if ui.button("Копировать приватный ключ").clicked() {
                                        ui.ctx().copy_text(text.clone());
                                        notice = Some(Notice {
                                            text: "Приватный ключ скопирован. Будьте осторожны."
                                                .into(),
                                            error: false,
                                        });
                                    }
                                }
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    let use_button = ui
                                        .add(egui::Button::new("Использовать в подключении"))
                                        .on_hover_text(
                                            "Отметьте галочками подключения, в которых использовать этот ключ",
                                        );
                                    egui::Popup::menu(&use_button)
                                        .close_behavior(
                                            egui::PopupCloseBehavior::CloseOnClickOutside,
                                        )
                                        .show(|ui| {
                                        ui.label(
                                            RichText::new("Галочки: подключения с этим ключом")
                                                .small()
                                                .color(palette.muted),
                                        );
                                        for profile in all_profiles
                                            .iter_mut()
                                            .filter(|profile| profile.kind == ProfileKind::Ssh)
                                        {
                                            let mut checked = keys::profile_uses_key(profile, key);
                                            if ui
                                                .checkbox(
                                                    &mut checked,
                                                    format!(
                                                        "{}  ·  {}",
                                                        profile.name,
                                                        profile.subtitle()
                                                    ),
                                                )
                                                .changed()
                                            {
                                                if checked {
                                                    profile.identity =
                                                        Some(keys::short_path(&key.path));
                                                } else if keys::profile_uses_key(profile, key) {
                                                    profile.identity = None;
                                                }
                                                usage_changes.push((
                                                    profile.name.clone(),
                                                    profile.identity.clone(),
                                                ));
                                            }
                                        }
                                    });
                                    if ui
                                        .button("Развернуть на хосты")
                                        .on_hover_text(
                                            "Массово скопировать публичный ключ на выбранные хосты",
                                        )
                                        .clicked()
                                    {
                                        open_deploy = Some(key.clone());
                                    }
                                });
                                let (user, host, port) = draft
                                    .as_ref()
                                    .map(|draft| {
                                        (
                                            draft.form.user.clone(),
                                            draft.form.host.clone(),
                                            draft.form.port.trim().parse::<u16>().ok(),
                                        )
                                    })
                                    .unwrap_or_default();
                                let instructions = keys::instructions(key, &user, &host, port);
                                ui.add_space(8.0);
                                egui::CollapsingHeader::new(
                                    RichText::new("Как настроить ключ")
                                        .size(design::scaled(15.0))
                                        .color(palette.text),
                                )
                                .default_open(true)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(
                                            "Текст ниже — read-only поле: строки можно выделять мышью и копировать.",
                                        )
                                        .small()
                                        .color(palette.muted),
                                    );
                                    design::readonly_field(ui, &palette, &instructions, 220.0);
                                    if ui.button("Копировать инструкцию").clicked() {
                                        ui.ctx().copy_text(instructions.clone());
                                        notice = Some(Notice {
                                            text: "Инструкция скопирована.".into(),
                                            error: false,
                                        });
                                    }
                                });
                            });
                    }
                }
            });

        self.manager_tab = tab;
        self.manager_filter = filter;
        self.manager_notice = notice;
        self.manager_delete_confirm = delete_confirm;
        self.manager_key_selected = key_selected;
        self.manager_key_reveal_private = reveal_private;
        self.keygen = keygen;
        if let Some(selection) = select_host {
            let dirty = draft.as_ref().is_some_and(HostDraft::is_dirty);
            let same = draft.as_ref().is_some_and(|item| item.index == selection);
            if dirty && !same {
                if let Some(current) = draft {
                    self.manager_draft = Some(current);
                }
                self.dirty_guard = Some(DirtyGuard {
                    title: "Подключения".into(),
                    message: "В форме подключения есть несохранённые изменения.".into(),
                    action: DirtyAction::ManagerSelect(selection),
                    can_save: true,
                });
            } else {
                self.select_manager_index(selection);
            }
        } else {
            self.manager_draft = draft;
        }
        if !usage_changes.is_empty() {
            let mut new_cfg = self.cfg.clone();
            for (profile_name, identity) in &usage_changes {
                if let Some(profile) = new_cfg
                    .profiles
                    .iter_mut()
                    .find(|profile| &profile.name == profile_name)
                {
                    profile.identity = identity.clone();
                }
            }
            match self.save_config_guarded(&new_cfg) {
                Ok(()) => {
                    self.cfg = new_cfg;
                    self.rebuild_profiles();
                    if let Some(draft) = self.manager_draft.as_mut()
                        && let Some((_, identity)) = usage_changes
                            .iter()
                            .find(|(name, _)| name == &draft.form.name)
                    {
                        draft.form.identity = identity.clone().unwrap_or_default();
                        draft.base.identity = identity.clone();
                    }
                    self.manager_notice = Some(Notice {
                        text: "Привязка ключей к подключениям обновлена.".into(),
                        error: false,
                    });
                    self.runtime.events.push(
                        "ключи",
                        Level::Info,
                        "обновлена привязка ключей к подключениям",
                    );
                }
                Err(err) => {
                    self.manager_notice = Some(Notice {
                        text: err,
                        error: true,
                    });
                }
            }
        }
        if let Some(key) = open_deploy {
            self.open_deploy_key(&key);
            return;
        }
        if open_import {
            self.import.open = true;
        }
        if let Some(alias) = register_alias {
            let mut new_cfg = self.cfg.clone();
            let mut profile = Profile::ssh_alias(&alias);
            profile.id = String::new();
            new_cfg.profiles.push(profile);
            config::ensure_profile_ids(&mut new_cfg);
            match self.save_config_guarded(&new_cfg) {
                Ok(()) => {
                    self.cfg = new_cfg;
                    self.rebuild_profiles();
                    self.manager_notice = Some(Notice {
                        text: format!("Алиас «{alias}» зарегистрирован как профиль."),
                        error: false,
                    });
                    self.runtime.events.push(
                        "конфиг",
                        Level::Info,
                        format!("зарегистрирован SSH-алиас {alias}"),
                    );
                }
                Err(err) => {
                    self.manager_notice = Some(Notice {
                        text: err,
                        error: true,
                    });
                }
            }
        }
        if generate_key {
            self.generate_manager_key();
        }
        if refresh_keys {
            self.refresh_manager_keys();
        }
        if save_host {
            self.manager_save();
        }
        if delete_host {
            self.manager_delete();
        }
        if close {
            self.request_manager_close();
        }
    }

    fn dir_is_nonempty(path: &std::path::Path) -> bool {
        std::fs::read_dir(path)
            .map(|entries| entries.flatten().next().is_some())
            .unwrap_or(false)
    }

    fn export_window(&mut self, ctx: &egui::Context, cmds: &mut Vec<Cmd>) {
        if !self.show_export {
            return;
        }
        let palette = self.palette_colors;
        let mut close = false;
        let mut export = false;
        let mut needs_focus = self.export_needs_focus;
        let existing_dir = config::expand_tilde(&self.export_dir);
        let nonempty = Self::dir_is_nonempty(&existing_dir);
        egui::Modal::new(egui::Id::unique("blazar-export"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(20))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_width(560.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Экспорт доказательств")
                            .size(design::scaled(18.0))
                            .color(palette.text),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if ui.button("Закрыть").clicked() {
                            close = true;
                        }
                    });
                });
                ui.add_space(6.0);
                ui.label(RichText::new("Каталог для экспорта:").color(palette.muted));
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.export_dir)
                        .desired_width(f32::INFINITY),
                );
                if needs_focus {
                    response.request_focus();
                    needs_focus = false;
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("В архиве сессий: {}.", self.archive.len()))
                        .small()
                        .color(palette.muted),
                );
                if nonempty {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "Каталог уже существует и не пуст. manifest.json и events.log в нём могут быть перезаписаны.",
                        )
                        .small()
                        .color(palette.warn),
                    );
                    ui.checkbox(
                        &mut self.export_ack_existing,
                        "Экспортировать в этот непустой каталог",
                    );
                }
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Записи терминала, снимки экрана и events.log могут содержать введённые секреты (пароли, токены, приватные данные). Проверьте пакет перед отправкой.",
                    )
                    .small()
                    .color(palette.danger),
                );
                ui.checkbox(
                    &mut self.export_ack_secrets,
                    "Я проверил(а), что в пакете нет лишних секретов и данных",
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "В экспорт попадут все события events-*.log из каталога данных и текущего окна, записи сессий из истории, живой снимок экрана и manifest.json с SHA-256.",
                    )
                    .small()
                    .color(palette.muted),
                );
                ui.add_space(8.0);
                let can_export =
                    self.export_ack_secrets && (!nonempty || self.export_ack_existing);
                ui.horizontal(|ui| {
                    let button = ui.add_enabled(
                        can_export,
                        egui::Button::new(
                            RichText::new("Экспортировать").color(palette.on_accent()),
                        )
                        .fill(palette.accent),
                    );
                    if button.clicked() {
                        export = true;
                    }
                    if !can_export {
                        ui.label(
                            RichText::new("Отметьте подтверждение, чтобы продолжить.")
                                .small()
                                .color(palette.muted),
                        );
                    }
                });
                if let Some(status) = &self.export_status {
                    ui.add_space(6.0);
                    ui.separator();
                    ui.label(RichText::new(status).small().color(palette.text));
                }
            });
        self.export_needs_focus = needs_focus;
        if close {
            self.show_export = false;
            self.focus_request = self.focused_session;
        }
        if export {
            cmds.push(Cmd::Export(self.export_dir.clone()));
        }
    }

    fn export_evidence(&mut self, dir: &str) -> String {
        let dir = config::expand_tilde(dir);
        self.refresh_archive();
        let screens: Vec<(u64, String)> = self
            .sessions
            .values()
            .map(|session| (session.id, session.screen_text()))
            .collect();
        let events = crate::events::collect_events(
            &self.data_dir.join("events"),
            &self.runtime.events.snapshot(),
        );
        match crate::evidence::export_evidence_with_marks(
            &dir,
            &self.archive,
            &screens,
            &events,
            &self.evidence_marks,
        ) {
            Ok(stats) => {
                let status = format!(
                    "Скопировано записей: {}, снимков экрана: {}. Записаны manifest.json и events.log в {}.",
                    stats.copied_recordings,
                    stats.screen_snapshots,
                    dir.display()
                );
                self.export_status = Some(status.clone());
                self.runtime.events.push(
                    "доказательства",
                    Level::Info,
                    format!(
                        "экспортировано записей: {} в {}",
                        stats.copied_recordings,
                        dir.display()
                    ),
                );
                status
            }
            Err(err) => {
                self.export_status = Some(err.clone());
                err
            }
        }
    }

    /// Send the selected scripts to an already running terminal pane.
    fn run_scripts_in_terminal(
        &mut self,
        target: Option<u64>,
        scripts: &[ScriptConfig],
        indices: &[usize],
    ) {
        let payload: Vec<ScriptConfig> = indices
            .iter()
            .filter_map(|index| scripts.get(*index))
            .filter(|script| !script.command.trim().is_empty())
            .cloned()
            .collect();
        if payload.is_empty() {
            let notice = "Не выбрано ни одного скрипта с командой.".to_owned();
            self.scripts_notice = Some(Notice {
                text: notice.clone(),
                error: true,
            });
            self.runtime.events.push("скрипты", Level::Warn, notice);
            return;
        }
        let Some(session_id) = target else {
            let notice = "Не выбран терминал для запуска.".to_owned();
            self.scripts_notice = Some(Notice {
                text: notice.clone(),
                error: true,
            });
            self.runtime.events.push("скрипты", Level::Warn, notice);
            return;
        };
        let combined = compose_script_commands(&payload);
        let names: Vec<String> = payload
            .iter()
            .map(|script| {
                let name = script.name.trim();
                if name.is_empty() {
                    "Скрипт".to_owned()
                } else {
                    name.to_owned()
                }
            })
            .collect();
        let session_info = {
            let Some(session) = self.sessions.get(&session_id) else {
                let notice = "Выбранный терминал не найден.".to_owned();
                self.scripts_notice = Some(Notice {
                    text: notice.clone(),
                    error: true,
                });
                self.runtime.events.push("скрипты", Level::Warn, notice);
                return;
            };
            if !session.is_running() {
                let notice = "Выбранный терминал уже завершён.".to_owned();
                self.scripts_notice = Some(Notice {
                    text: notice.clone(),
                    error: true,
                });
                self.runtime.events.push("скрипты", Level::Warn, notice);
                return;
            }
            let label = session.label.clone();
            let title = session.title();
            session.write(format!("{combined}\r").as_bytes());
            (label, title)
        };
        let (label, title) = session_info;
        self.runtime.events.push(
            &label,
            Level::Info,
            format!("скрипты: {}", names.join(", ")),
        );
        self.scripts_notice = Some(Notice {
            text: format!("Отправлено в терминал «{title}»: {}", names.join(", ")),
            error: false,
        });
    }

    fn run_scripts_on_hosts(&mut self, host_names: &[String], script_indices: &[usize]) {
        let mut script_indices: Vec<usize> = script_indices.to_vec();
        script_indices.sort_unstable();
        let scripts: Vec<ScriptConfig> = script_indices
            .iter()
            .filter_map(|index| self.cfg.scripts.get(*index).cloned())
            .filter(|script| !script.command.trim().is_empty())
            .collect();
        if scripts.is_empty() {
            let notice = "Не выбрано ни одного скрипта с командой.".to_owned();
            self.dashboard_notice = Some(Notice {
                text: notice.clone(),
                error: true,
            });
            self.runtime.events.push("скрипты", Level::Warn, notice);
            return;
        }
        self.script_runs.clear();
        self.run_queue.clear();
        let mut rows = Vec::new();
        for name in host_names {
            let Some(profile) = self
                .cfg
                .profiles
                .iter()
                .find(|profile| &profile.name == name)
                .cloned()
            else {
                continue;
            };
            for script in &scripts {
                let script_name = if script.name.trim().is_empty() {
                    "Скрипт".to_owned()
                } else {
                    script.name.trim().to_owned()
                };
                let index = rows.len();
                rows.push(ScriptRun {
                    id: self.next_run_id,
                    host: name.clone(),
                    script: script_name.clone(),
                    status: "в очереди".to_owned(),
                    exit_code: None,
                    duration_ms: None,
                    log: None,
                    error: None,
                    started: Local::now().format("%H:%M:%S").to_string(),
                });
                self.next_run_id += 1;
                self.run_queue.push_back((
                    index,
                    profile.clone(),
                    script_name,
                    script.command.clone(),
                ));
            }
        }
        if rows.is_empty() {
            self.dashboard_notice = Some(Notice {
                text: "Не удалось запустить скрипты: хосты не найдены.".into(),
                error: true,
            });
            return;
        }
        let total = rows.len();
        self.script_runs = rows;
        self.show_run_results = true;
        self.run_notice = Some(Notice {
            text: format!(
                "Групповой прогон: {total} задач(и). Результаты появятся по мере выполнения."
            ),
            error: false,
        });
        self.runtime.events.push(
            "скрипты",
            Level::Info,
            format!("групповой прогон запущен: {total} задач(и)"),
        );
        self.pump_script_runs();
    }

    fn pump_script_runs(&mut self) {
        const MAX_CONCURRENT_RUNS: usize = 8;
        while self.run_running < MAX_CONCURRENT_RUNS {
            let Some((index, profile, script_name, command)) = self.run_queue.pop_front() else {
                break;
            };
            self.run_running += 1;
            if let Some(row) = self.script_runs.get_mut(index) {
                row.status = "выполняется".to_owned();
            }
            let tx = self.run_tx.clone();
            let cfg = self.cfg.clone();
            let data_dir = self.data_dir.clone();
            let timeout = self.cfg.general.script_timeout_secs.max(1);
            thread::spawn(move || {
                let outcome = execute_group_script(
                    &profile,
                    &cfg,
                    &data_dir,
                    &script_name,
                    &command,
                    timeout,
                );
                let _ = tx.send((index, outcome));
            });
        }
    }

    fn poll_script_runs(&mut self) {
        while let Ok((index, outcome)) = self.run_rx.try_recv() {
            self.run_running = self.run_running.saturating_sub(1);
            if let Some(row) = self.script_runs.get_mut(index) {
                row.exit_code = outcome.exit_code;
                row.duration_ms = Some(outcome.duration_ms);
                row.log = outcome.log;
                row.error = outcome.error.clone();
                row.status = if outcome.timed_out {
                    "таймаут".to_owned()
                } else if outcome.error.is_some() {
                    "ошибка".to_owned()
                } else if outcome.exit_code == Some(0) {
                    "ok".to_owned()
                } else {
                    "fail".to_owned()
                };
            }
        }
        self.pump_script_runs();
    }

    fn run_results_window(&mut self, ctx: &egui::Context) {
        if !self.show_run_results {
            return;
        }
        let palette = self.palette_colors;
        let mut close = false;
        let mut export = false;
        let rows = self.script_runs.clone();
        let notice = self.run_notice.clone();
        let can_export = !rows.is_empty()
            && rows
                .iter()
                .all(|row| row.status != "в очереди" && row.status != "выполняется");
        egui::Modal::new(egui::Id::unique("blazar-run-results"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(20))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_size(clamped_min_size(ui, 820.0, 520.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Результаты группового прогона")
                            .size(design::scaled(18.0))
                            .color(palette.text),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        if ui.button("Закрыть").clicked() {
                            close = true;
                        }
                        let button =
                            ui.add_enabled(can_export, egui::Button::new("Сохранить JSON"));
                        if button.clicked() {
                            export = true;
                        }
                    });
                });
                if let Some(notice) = &notice {
                    ui.label(RichText::new(&notice.text).small().color(if notice.error {
                        palette.danger
                    } else {
                        palette.muted
                    }));
                }
                ui.separator();
                egui::ScrollArea::both()
                    .id_salt("blazar-run-results-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new("blazar-run-results-grid")
                            .num_columns(6)
                            .striped(true)
                            .spacing(egui::vec2(12.0, 6.0))
                            .show(ui, |ui| {
                                for title in ["Хост", "Скрипт", "Статус", "Код", "Время", "Лог"]
                                {
                                    ui.label(RichText::new(title).small().color(palette.muted));
                                }
                                ui.end_row();
                                for row in &rows {
                                    ui.label(RichText::new(&row.host).small().color(palette.text));
                                    ui.label(
                                        RichText::new(&row.script).small().color(palette.text),
                                    );
                                    let color = match row.status.as_str() {
                                        "ok" => palette.success,
                                        "fail" | "таймаут" | "ошибка" => {
                                            palette.danger
                                        }
                                        _ => palette.muted,
                                    };
                                    ui.label(RichText::new(&row.status).small().color(color));
                                    ui.label(
                                        RichText::new(
                                            row.exit_code
                                                .map(|code| code.to_string())
                                                .unwrap_or_else(|| "—".to_owned()),
                                        )
                                        .monospace()
                                        .small()
                                        .color(palette.text),
                                    );
                                    ui.label(
                                        RichText::new(
                                            row.duration_ms
                                                .map(|ms| format!("{:.1} с", ms as f64 / 1000.0))
                                                .unwrap_or_else(|| "—".to_owned()),
                                        )
                                        .monospace()
                                        .small()
                                        .color(palette.text),
                                    );
                                    if let Some(log) = &row.log {
                                        if ui.button("Открыть").clicked() {
                                            let _ = std::process::Command::new("xdg-open")
                                                .arg(log)
                                                .stdin(Stdio::null())
                                                .stdout(Stdio::null())
                                                .stderr(Stdio::null())
                                                .spawn();
                                        }
                                    } else if let Some(error) = &row.error {
                                        ui.label(
                                            RichText::new(error).small().color(palette.danger),
                                        )
                                        .on_hover_text(error);
                                    } else {
                                        ui.label(RichText::new("—").small().color(palette.muted));
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Параллелизм: до 8 задач, таймаут одного скрипта: {} с.",
                        self.cfg.general.script_timeout_secs
                    ))
                    .small()
                    .color(palette.muted),
                );
            });
        if close {
            self.show_run_results = false;
        }
        if export {
            self.save_run_results();
        }
    }

    fn save_run_results(&mut self) {
        let dir = self
            .data_dir
            .join("evidence")
            .join(format!("runs-{}", Local::now().format("%Y%m%d-%H%M%S")));
        let text = serde_json::to_string_pretty(&serde_json::json!({
            "app": "blazar",
            "version": env!("CARGO_PKG_VERSION"),
            "generated_at": Local::now().to_rfc3339(),
            "timeout_secs": self.cfg.general.script_timeout_secs,
            "runs": self.script_runs.iter().map(|row| serde_json::json!({
                "id": row.id,
                "host": row.host,
                "script": row.script,
                "status": row.status,
                "exit_code": row.exit_code,
                "duration_ms": row.duration_ms,
                "log": row.log.as_ref().map(|path| path.display().to_string()),
                "error": row.error,
                "started": row.started,
            })).collect::<Vec<_>>(),
        }))
        .unwrap_or_default();
        match config::write_private_atomic(&dir.join("script-runs.json"), &text) {
            Ok(()) => {
                self.run_notice = Some(Notice {
                    text: format!("Результаты сохранены: {}", dir.display()),
                    error: false,
                });
            }
            Err(err) => {
                self.run_notice = Some(Notice {
                    text: format!("Не удалось сохранить результаты: {err}"),
                    error: true,
                });
            }
        }
    }

    fn run_macro(&mut self, index: usize) {
        let Some(macro_config) = self.cfg.macros.get(index).cloned() else {
            return;
        };
        let targets: Vec<u64> = if self.broadcast {
            let mut targets = Vec::new();
            if let Some(tab) = self.tabs.get(self.active_tab) {
                tab.layout.leaves(&mut targets);
            }
            targets
        } else {
            self.active_session_id().into_iter().collect()
        };
        let mut running: Vec<MacroTarget> = Vec::new();
        for session_id in targets {
            if let Some(session) = self.sessions.get(&session_id)
                && session.is_running()
            {
                running.push((
                    session.label.clone(),
                    session.writer.clone(),
                    session.alive.clone(),
                ));
            }
        }
        if running.is_empty() {
            self.runtime.events.push(
                "макрос",
                Level::Warn,
                "нет запущенной сессии, куда отправить макрос",
            );
            return;
        }
        for (label, writer, alive) in running {
            let macro_config: MacroConfig = macro_config.clone();
            self.runtime.events.push(
                &label,
                Level::Info,
                format!("макрос «{}»", macro_config.name),
            );
            thread::spawn(move || {
                let delay = Duration::from_millis(macro_config.delay_ms.max(30));
                for raw in &macro_config.raw {
                    if !alive.load(Ordering::SeqCst) {
                        return;
                    }
                    let bytes = decode_escapes(raw);
                    if let Ok(mut writer) = writer.lock() {
                        let _ = writer.write_all(&bytes);
                        let _ = writer.flush();
                    }
                    thread::sleep(delay);
                }
                for command in &macro_config.commands {
                    if !alive.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Ok(mut writer) = writer.lock() {
                        let _ = writer.write_all(command.as_bytes());
                        let _ = writer.write_all(b"\r");
                        let _ = writer.flush();
                    }
                    thread::sleep(delay);
                }
            });
        }
    }

    fn dispatch_term_action(&mut self, action: TermAction) {
        match action {
            TermAction::Input { session_id, bytes } => {
                if self.broadcast {
                    let mut targets = Vec::new();
                    if let Some(tab) = self.tabs.get(self.active_tab) {
                        tab.layout.leaves(&mut targets);
                    }
                    for target in targets {
                        if let Some(session) = self.sessions.get(&target) {
                            session.write_user_input(&bytes);
                        }
                    }
                } else if let Some(session) = self.sessions.get(&session_id) {
                    session.write_user_input(&bytes);
                }
            }
            TermAction::Paste {
                session_id,
                bytes,
                multiline,
                lines,
            } => {
                if self.cfg.general.paste_guard && (multiline || self.broadcast) {
                    let preview: String = String::from_utf8_lossy(&bytes)
                        .replace("\u{1b}[200~", "")
                        .replace("\u{1b}[201~", "")
                        .chars()
                        .take(600)
                        .collect();
                    self.pending_paste = Some(PendingPaste {
                        session_id,
                        bytes,
                        lines,
                        preview,
                    });
                } else {
                    self.dispatch_input(session_id, &bytes);
                }
            }
            TermAction::Mouse { session_id, bytes } => {
                if let Some(session) = self.sessions.get(&session_id) {
                    session.write_user_input(&bytes);
                }
            }
            TermAction::Copy { session_id } => {
                if let Some(session) = self.sessions.get(&session_id)
                    && let Some(text) = session.selection_text()
                {
                    self.runtime.ctx.copy_text(text);
                }
            }
        }
    }

    /// Send bytes using the same broadcast rule as keyboard input.
    fn dispatch_input(&mut self, session_id: u64, bytes: &[u8]) {
        if self.broadcast {
            let mut targets = Vec::new();
            if let Some(tab) = self.tabs.get(self.active_tab) {
                tab.layout.leaves(&mut targets);
            }
            for target in targets {
                if let Some(session) = self.sessions.get(&target) {
                    session.write_user_input(bytes);
                }
            }
        } else if let Some(session) = self.sessions.get(&session_id) {
            session.write_user_input(bytes);
        }
    }

    fn apply_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::NewTab(index) => {
                self.show_dashboard = false;
                self.create_tab(index);
            }
            Cmd::NewPaneActive(index) => {
                self.show_dashboard = false;
                if let Some(tab) = self.tabs.get(self.active_tab) {
                    let tab_id = tab.id;
                    self.add_pane(tab_id, None, index, SplitDir::Horizontal);
                }
            }
            Cmd::SplitPane {
                target,
                profile,
                dir,
            } => {
                self.show_dashboard = false;
                if let Some(tab) = self.tabs.get(self.active_tab) {
                    let tab_id = tab.id;
                    self.add_pane(tab_id, target, profile, dir);
                }
            }
            Cmd::SwitchPaneProfile {
                session_id,
                profile,
            } => self.switch_pane_profile(session_id, profile),
            Cmd::CloseActiveTab => {
                if let Some(tab) = self.tabs.get(self.active_tab) {
                    let id = tab.id;
                    self.request_close_target(CloseTarget::Tab(id));
                }
            }
            Cmd::CloseActivePane => {
                if let Some(session_id) = self.active_session_id() {
                    self.request_close_target(CloseTarget::Pane(session_id));
                }
            }
            Cmd::ClosePane(session_id) => self.request_close_target(CloseTarget::Pane(session_id)),
            Cmd::CloseTab(tab_id) => self.request_close_target(CloseTarget::Tab(tab_id)),
            Cmd::SelectTab(tab_id) => {
                self.show_dashboard = false;
                self.select_tab(tab_id);
            }
            Cmd::MoveTab { tab_id, offset } => {
                if let Some(from) = self.tabs.iter().position(|tab| tab.id == tab_id) {
                    let to = (from as i32 + offset).clamp(0, self.tabs.len() as i32 - 1) as usize;
                    if to != from {
                        let active_id = self.tabs.get(self.active_tab).map(|tab| tab.id);
                        let tab = self.tabs.remove(from);
                        self.tabs.insert(to, tab);
                        if let Some(active_id) = active_id {
                            self.active_tab = self
                                .tabs
                                .iter()
                                .position(|tab| tab.id == active_id)
                                .unwrap_or(0);
                        }
                        self.refresh_tab_titles();
                    }
                }
            }
            Cmd::RenameTab(tab_id) => {
                if let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) {
                    let current = tab
                        .custom_title
                        .clone()
                        .unwrap_or_else(|| tab.title.clone());
                    self.tab_rename_dialog = Some((tab_id, current));
                }
            }
            Cmd::ResetTabTitle(tab_id) => {
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                    tab.custom_title = None;
                }
                self.refresh_tab_titles();
            }
            Cmd::SaveTab(tab_id) => {
                if let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) {
                    self.tab_save_dialog = Some((tab_id, self.tab_display_title(tab)));
                }
            }
            Cmd::FocusSession(session_id) => {
                self.show_dashboard = false;
                if self.sessions.contains_key(&session_id) {
                    if let Some(pos) = self
                        .tabs
                        .iter()
                        .position(|tab| tab.layout.contains(session_id))
                    {
                        self.active_tab = pos;
                    }
                    self.focus_request = Some(session_id);
                    self.focused_session = Some(session_id);
                }
            }
            Cmd::ToggleBroadcast => {
                self.broadcast = !self.broadcast;
                self.broadcast_tab = if self.broadcast {
                    self.tabs.get(self.active_tab).map(|tab| tab.id)
                } else {
                    None
                };
                self.runtime.events.push(
                    "ввод",
                    Level::Info,
                    if self.broadcast {
                        "синхронный ввод включён (все панели активной вкладки)"
                    } else {
                        "синхронный ввод выключен"
                    },
                );
            }
            Cmd::ToggleEvents => self.show_events = !self.show_events,
            Cmd::ToggleSidebar => {
                self.cfg.general.show_sidebar = !self.cfg.general.show_sidebar;
                let cfg = self.cfg.clone();
                if let Err(err) = self.save_config_guarded(&cfg) {
                    self.notify(
                        format!("Не удалось сохранить настройку панели: {err}"),
                        true,
                    );
                }
            }
            Cmd::ToggleHostInfo => {
                self.cfg.general.show_host_info = !self.cfg.general.show_host_info;
                let cfg = self.cfg.clone();
                if let Err(err) = self.save_config_guarded(&cfg) {
                    self.notify(
                        format!("Не удалось сохранить настройку панели: {err}"),
                        true,
                    );
                }
            }
            Cmd::RunQuickScript(index) => {
                let scripts = self.cfg.scripts.clone();
                let target = self.active_session_id();
                self.run_scripts_in_terminal(target, &scripts, &[index]);
            }
            Cmd::OpenPalette => self.open_palette(),
            Cmd::OpenExport => self.open_export_window(),
            Cmd::OpenMarkMoment => {
                self.mark_dialog = Some(String::new());
            }
            Cmd::OpenImportProfiles => {
                self.import.open = true;
            }
            Cmd::OpenSftp { profile } => self.open_sftp(profile),
            Cmd::OpenManager(tab) => self.open_manager(tab),
            Cmd::SaveUnsavedSession(id) => self.open_manager_for_unsaved(id),
            Cmd::OpenScripts => self.open_scripts(),
            Cmd::OpenQuickConnect => self.open_quick_connect(),
            Cmd::OpenDashboard => self.open_dashboard(),
            Cmd::OpenSessions => self.open_sessions(),
            Cmd::OpenRecording(path) => self.open_recording(&path),
            Cmd::OpenSettings(tab) => self.open_settings(tab),
            Cmd::SplitFour => self.split_active_to_four(),
            Cmd::TwoTopOneBottom => self.layout_two_top_one_bottom(),
            Cmd::NewWindow => self.open_new_window(),
            Cmd::ToggleTheme => self.toggle_theme(),
            Cmd::ClearEvents => self.runtime.events.clear(),
            Cmd::Export(dir) => {
                let _ = self.export_evidence(&dir);
            }
            Cmd::RunMacro(index) => self.run_macro(index),
            Cmd::RunScripts { hosts, scripts } => self.run_scripts_on_hosts(&hosts, &scripts),
            Cmd::Quit => {
                self.request_close_target(CloseTarget::Window);
            }
        }
    }

    fn ensure_tabs(&mut self) {
        self.session_font_sizes
            .retain(|id, _| self.sessions.contains_key(id));
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
        let focused_valid = self.focused_session.is_some_and(|id| {
            self.tabs
                .get(self.active_tab)
                .is_some_and(|tab| tab.layout.contains(id))
        });
        if !focused_valid {
            self.focused_session = self
                .tabs
                .get(self.active_tab)
                .and_then(|tab| tab.layout.first_leaf());
        }
    }
}

static RUN_LOG_ID: AtomicU64 = AtomicU64::new(1);

fn safe_run_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    if safe.is_empty() {
        "run".to_owned()
    } else {
        safe
    }
}

/// Run one script non-interactively on one host (SSH or local shell) with a
/// timeout and capture exit code/output. Used by the group run summary so the
/// user gets pass/fail per host instead of a wall of tabs.
fn execute_group_script(
    profile: &Profile,
    cfg: &AppConfig,
    data_dir: &std::path::Path,
    script_name: &str,
    command: &str,
    timeout_secs: u64,
) -> RunOutcome {
    let started = Instant::now();
    let (program, mut args) = match crate::session::command_spec(profile, cfg) {
        Ok(value) => value,
        Err(err) => {
            return RunOutcome {
                exit_code: None,
                duration_ms: 0,
                timed_out: false,
                error: Some(err),
                log: None,
            };
        }
    };
    let mut builder = std::process::Command::new(&program);
    let mut askpass: Option<PathBuf> = None;
    if profile.kind == ProfileKind::Ssh {
        let Some(host) = args.pop() else {
            return RunOutcome {
                exit_code: None,
                duration_ms: 0,
                timed_out: false,
                error: Some("не удалось определить хост ssh".into()),
                log: None,
            };
        };
        if profile.auth == AuthMode::Password {
            if !crate::session::host_key_known(profile) {
                return RunOutcome {
                    exit_code: None,
                    duration_ms: 0,
                    timed_out: false,
                    error: Some("новый SSH-хост: сначала подтвердите host key в терминале".into()),
                    log: None,
                };
            }
            match crate::session::ensure_askpass_helper(data_dir, 0, &profile.name) {
                Ok(path) => askpass = Some(path),
                Err(err) => {
                    return RunOutcome {
                        exit_code: None,
                        duration_ms: 0,
                        timed_out: false,
                        error: Some(err),
                        log: None,
                    };
                }
            }
        } else {
            args.extend(["-o".to_owned(), "BatchMode=yes".to_owned()]);
        }
        args.extend([
            "-o".to_owned(),
            "ConnectTimeout=10".to_owned(),
            "-o".to_owned(),
            "NumberOfPasswordPrompts=1".to_owned(),
        ]);
        args.push(host);
        args.push(command.to_owned());
    } else {
        args.push("-c".to_owned());
        args.push(command.to_owned());
    }
    builder
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = &askpass {
        builder.env("SSH_ASKPASS", path);
        builder.env("SSH_ASKPASS_REQUIRE", "force");
        if std::env::var_os("DISPLAY").is_none() {
            builder.env("DISPLAY", ":0");
        }
    }
    let mut child = match builder.spawn() {
        Ok(child) => child,
        Err(err) => {
            return RunOutcome {
                exit_code: None,
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: false,
                error: Some(format!("не удалось запустить {}: {err}", program)),
                log: None,
            };
        }
    };
    let stdout_handle = child.stdout.take();
    let stderr_handle = child.stderr.take();
    let stdout_thread = stdout_handle.map(|mut stdout| {
        thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            text
        })
    });
    let stderr_thread = stderr_handle.map(|mut stderr| {
        thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        })
    });
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut timed_out = false;
    let mut wait_error: Option<String> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                wait_error = Some(format!("ошибка ожидания процесса: {err}"));
                break None;
            }
        }
    };
    let stdout = stdout_thread
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_thread
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let duration_ms = started.elapsed().as_millis() as u64;
    let exit_code = if timed_out {
        None
    } else {
        status.and_then(|status| status.code())
    };
    let log_dir = data_dir.join("runs");
    let log_name = format!(
        "{}-{}-{}-{}.log",
        Local::now().format("%Y%m%d-%H%M%S"),
        safe_run_name(&profile.name),
        safe_run_name(script_name),
        RUN_LOG_ID.fetch_add(1, Ordering::Relaxed)
    );
    let log_path = log_dir.join(log_name);
    let log_text = format!(
        "host: {}\nscript: {}\ncommand: {}\nstatus: {}\n\n--- stdout ---\n{}\n--- stderr ---\n{}",
        profile.name,
        script_name,
        command,
        if timed_out {
            format!("таймаут ({} с)", timeout_secs)
        } else {
            format!("exit code: {:?}", exit_code)
        },
        stdout,
        stderr
    );
    let log = if config::write_private_atomic(&log_path, &log_text).is_ok() {
        Some(log_path)
    } else {
        None
    };
    let error = if timed_out {
        Some(format!("превышен таймаут {} с", timeout_secs))
    } else if let Some(err) = wait_error {
        Some(err)
    } else if exit_code.is_none() {
        Some("процесс завершён сигналом".to_owned())
    } else {
        None
    };
    RunOutcome {
        exit_code,
        duration_ms,
        timed_out,
        error,
        log,
    }
}

fn probe_profile(profile: &Profile) -> ProbeState {
    if profile.kind == ProfileKind::Local {
        return ProbeState::Online { latency_ms: 0 };
    }
    let host = profile.host.trim();
    if host.is_empty() {
        return ProbeState::Offline("не указан хост".into());
    }
    let (hostname, mut port) = crate::session::ssh_config_host_port(host);
    if let Some(explicit) = profile.port {
        port = explicit;
    }
    let started = Instant::now();
    let addrs = match (hostname.as_str(), port).to_socket_addrs() {
        Ok(addrs) => addrs.collect::<Vec<_>>(),
        Err(err) => {
            let detail: String = err.to_string();
            let hint = if detail.to_lowercase().contains("timed out")
                || detail.to_lowercase().contains("timeout")
            {
                "истекло время ожидания DNS"
            } else {
                "не удалось разрешить имя"
            };
            return ProbeState::Offline(format!("{hint}: {detail}"));
        }
    };
    if addrs.is_empty() {
        return ProbeState::Offline("адрес не найден".into());
    }
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(1200)) {
            Ok(_) => {
                let latency_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                return ProbeState::Online { latency_ms };
            }
            Err(_) => continue,
        }
    }
    ProbeState::Offline("нет соединения".into())
}

fn workspace_restore_allowed() -> bool {
    if std::env::var_os("BLAZAR_NO_RESTORE").is_some() {
        return false;
    }
    if std::env::var_os("BLAZAR_RESTORE").is_some() {
        return true;
    }
    if std::env::var_os("BLAZAR_SCREENSHOT").is_some() {
        return false;
    }
    !std::env::vars_os().any(|(key, _)| {
        key.to_str()
            .is_some_and(|key| key.starts_with("BLAZAR_DEMO_"))
    })
}

fn format_kb(kb: u64) -> String {
    let gb = kb as f64 / 1024.0 / 1024.0;
    if gb >= 1.0 {
        format!("{gb:.1} ГБ")
    } else {
        format!("{:.0} МБ", kb as f64 / 1024.0)
    }
}

fn stat_card(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    value: String,
    hint: &str,
    color: egui::Color32,
    selected: bool,
) -> egui::Response {
    let value_for_name = value.clone();
    let response = ui
        .scope(|ui| {
            let frame = egui::Frame::NONE
                .fill(if selected {
                    palette.selected
                } else {
                    palette.panel
                })
                .corner_radius(10.0)
                .stroke(egui::Stroke::new(
                    if selected { 2.0 } else { 1.0 },
                    if selected {
                        palette.border_control
                    } else {
                        palette.border
                    },
                ))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_height(62.0);
                    ui.label(RichText::new(label).small().color(palette.muted));
                    ui.label(RichText::new(value).size(design::scaled(24.0)).color(color));
                    ui.label(RichText::new(hint).small().color(palette.muted));
                });
            frame.response
        })
        .inner;
    let click = ui.interact(
        response.rect,
        ui.make_persistent_id(("blazar-stat", label)),
        egui::Sense::click(),
    );
    click.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::Button,
            true,
            selected,
            format!("{label}: {value_for_name}"),
        )
    });
    if click.has_focus() {
        design::focus_ring(ui, click.rect, palette);
    }
    if click.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    click
}

fn hotkey_table(ui: &mut egui::Ui, palette: &Palette, rows: &[(&str, &str)]) {
    egui::Grid::new(("blazar-hotkeys", rows.len()))
        .num_columns(2)
        .spacing(egui::vec2(24.0, 6.0))
        .striped(true)
        .show(ui, |ui| {
            for (keys, action) in rows {
                ui.label(
                    RichText::new(*keys)
                        .monospace()
                        .color(palette.accent)
                        .small(),
                );
                ui.label(RichText::new(*action).color(palette.text).small());
                ui.end_row();
            }
        });
}

fn pane_header(
    ui: &mut egui::Ui,
    session: &Session,
    palette: &Palette,
    profiles: &[Profile],
    active: bool,
    dragging: &mut Option<u64>,
    cmds: &mut Vec<Cmd>,
) {
    let registered = session.profile.kind == ProfileKind::Local
        || profiles.iter().any(|profile| {
            profile.kind == session.profile.kind
                && profile.host == session.profile.host
                && profile.user == session.profile.user
                && profile.port == session.profile.port
        });
    let header = egui::Frame::NONE
        .fill(palette.panel)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 32.0),
                EguiLayout::left_to_right(Align::Center),
                |ui| {
                    let running = session.is_running();
                    let status_color = if running {
                        palette.success
                    } else {
                        palette.muted
                    };
                    design::status_dot(ui, status_color);
                    ui.label(
                        RichText::new(if running { "запущено" } else { "завершено" })
                            .small()
                            .color(status_color),
                    );
                    let title = ui.add(
                        egui::Label::new(RichText::new(session.title()).small().color(if active {
                            palette.text
                        } else {
                            palette.muted
                        }))
                        .sense(egui::Sense::click_and_drag()),
                    );
                    if title.drag_started() {
                        *dragging = Some(session.id);
                    }
                    if title
                        .on_hover_text(
                            "Перетащите на другую панель или на вкладку, чтобы перенести терминал",
                        )
                        .on_hover_cursor(egui::CursorIcon::Grab)
                        .clicked()
                    {
                        cmds.push(Cmd::FocusSession(session.id));
                    }
                    ui.label(
                        RichText::new(session.profile.subtitle())
                            .small()
                            .color(palette.muted),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        let close = design::icon_button(
                            ui,
                            palette,
                            design::Icon::Close,
                            false,
                            "Закрыть панель",
                        );
                        if session.profile.kind == ProfileKind::Ssh
                            && design::icon_button(
                                ui,
                                palette,
                                design::Icon::Folder,
                                false,
                                "Открыть SFTP рядом с панелью",
                            )
                            .clicked()
                        {
                            cmds.push(Cmd::OpenSftp {
                                profile: Some(session.profile.name.clone()),
                            });
                        }
                        if close.clicked() {
                            cmds.push(Cmd::ClosePane(session.id));
                        }
                        let menu = design::icon_button(
                            ui,
                            palette,
                            design::Icon::ChevronDown,
                            false,
                            "Профиль панели",
                        );
                        egui::Popup::menu(&menu).show(|ui| {
                            ui.label(RichText::new("Профиль панели").color(palette.muted).small());
                            for (index, profile) in profiles.iter().enumerate() {
                                let selected = session.profile_name == profile.name;
                                let label = format!("{}  ·  {}", profile.name, profile.subtitle());
                                if ui.selectable_label(selected, label).clicked() {
                                    cmds.push(Cmd::SwitchPaneProfile {
                                        session_id: session.id,
                                        profile: index,
                                    });
                                    egui::Popup::close_all(ui.ctx());
                                }
                            }
                            ui.separator();
                            if ui.button("Закрыть панель").clicked() {
                                cmds.push(Cmd::ClosePane(session.id));
                                egui::Popup::close_all(ui.ctx());
                            }
                        });
                        if !registered {
                            let badge = ui.add(
                                egui::Button::new(
                                    RichText::new("!  не сохранён")
                                        .small()
                                        .color(palette.warn),
                                )
                                .frame(false),
                            );
                            if badge
                                .on_hover_text(
                                    "Хост не сохранён. Нажмите, чтобы сохранить: хост и пользователь будут подставлены, ключ или пароль нужно ввести заново.",
                                )
                                .clicked()
                            {
                                cmds.push(Cmd::SaveUnsavedSession(session.id));
                            }
                        }
                    });
                },
            );
        });
    if active {
        let rect = header.response.rect;
        ui.painter().line_segment(
            [
                egui::pos2(rect.min.x, rect.max.y),
                egui::pos2(rect.max.x, rect.max.y),
            ],
            egui::Stroke::new(2.0, palette.accent),
        );
    }
}

fn compose_script_commands(scripts: &[ScriptConfig]) -> String {
    let mut combined = String::new();
    for script in scripts {
        let command = script.command.trim();
        if command.is_empty() {
            continue;
        }
        if !combined.is_empty() {
            combined.push_str("; ");
        }
        combined.push_str(&format!(
            "printf '\\n[blazar] %s\\n' {}; {}",
            keys::shell_quote(&script.name),
            command
        ));
    }
    combined
}

/// Parse a human-readable shortcut such as "Ctrl+Shift+T" from config.
fn parse_shortcut(value: &str) -> Option<egui::KeyboardShortcut> {
    let mut modifiers = Modifiers::NONE;
    let mut key = None;
    for part in value.split('+').map(str::trim) {
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= Modifiers::CTRL,
            "shift" => modifiers |= Modifiers::SHIFT,
            "alt" | "option" => modifiers |= Modifiers::ALT,
            "super" | "cmd" | "command" | "meta" => modifiers |= Modifiers::COMMAND,
            other => {
                let name = match other {
                    "comma" => ",".to_owned(),
                    "plus" => "+".to_owned(),
                    "minus" => "-".to_owned(),
                    "enter" | "return" => "Enter".to_owned(),
                    "escape" | "esc" => "Escape".to_owned(),
                    "tab" => "Tab".to_owned(),
                    "space" => "Space".to_owned(),
                    "left" => "ArrowLeft".to_owned(),
                    "right" => "ArrowRight".to_owned(),
                    "up" => "ArrowUp".to_owned(),
                    "down" => "ArrowDown".to_owned(),
                    _ => other.to_owned(),
                };
                key = Some(Key::from_name(&name)?);
            }
        }
    }
    Some(egui::KeyboardShortcut::new(modifiers, key?))
}

fn entry_label(entry: &SftpEntry) -> String {
    let icon = if entry.is_dir { "📁" } else { "📄" };
    let size = if entry.is_dir {
        String::new()
    } else {
        entry
            .size
            .map(|size| {
                if size >= 1024 * 1024 {
                    format!("  {:.1} МБ", size as f64 / 1024.0 / 1024.0)
                } else if size >= 1024 {
                    format!("  {:.1} КБ", size as f64 / 1024.0)
                } else {
                    format!("  {size} Б")
                }
            })
            .unwrap_or_default()
    };
    format!("{icon} {}{size}", entry.name)
}

fn manager_field(
    ui: &mut egui::Ui,
    label: &str,
    palette: &Palette,
    add: impl FnOnce(&mut egui::Ui),
) {
    ui.label(RichText::new(label).color(palette.muted).small());
    add(ui);
    ui.add_space(2.0);
}

/// Clamp a modal's requested minimum size to the current window so that
/// footers and fields stay reachable on 960x600 and 1366x768 screens.
fn clamped_min_size(ui: &egui::Ui, width: f32, height: f32) -> egui::Vec2 {
    let screen = ui.ctx().content_rect().size();
    egui::vec2(
        width.min((screen.x - 48.0).max(320.0)),
        height.min((screen.y - 48.0).max(220.0)),
    )
}

impl eframe::App for BlazarApp {
    fn on_exit(&mut self) {
        self.save_workspace();
        for session in self.sessions.values() {
            if session.is_screen() && !self.terminate_screen_on_exit {
                // Keep screen-backed sessions alive for the next launch.
                session.detach_blocking();
            } else {
                session.shutdown_blocking();
            }
        }
        // The processes have finished (or screen was detached), so the final
        // exit code/end time is now available for the history.
        let entries: Vec<EvidenceEntry> = self
            .sessions
            .values()
            .map(|session| session.evidence_entry())
            .collect();
        for entry in entries {
            self.archive_upsert(entry);
        }
        crate::session::cleanup_askpass_helpers(&self.data_dir);
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!("окно закрыто (pid {})", std::process::id()),
        );
        self.save_archive();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.fullscreen_initialized {
            self.fullscreen_initialized = true;
            if self.cfg.general.start_maximized {
                // Maximized (not borderless fullscreen): the GNOME panel and
                // dock stay visible and the window can be moved by its title bar.
                ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
            }
        }
        // Intercept the window close button: ask before killing live sessions.
        if ctx.input(|input| input.viewport().close_requested())
            && !self.allow_close
            && self.screenshot_path.is_none()
        {
            let live = self.live_sessions_for(CloseTarget::Window);
            if !live.is_empty() && !self.skip_close_confirm {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.close_confirm = Some(CloseConfirm {
                    target: CloseTarget::Window,
                    sessions: live,
                    dont_ask: false,
                });
            } else {
                self.allow_close = true;
                self.skip_close_confirm = true;
            }
        }
        let window_focused = ctx.input(|input| input.focused);
        let focused_now = self.focused_session;
        for session in self.sessions.values() {
            session.active.store(
                window_focused && Some(session.id) == focused_now,
                Ordering::SeqCst,
            );
        }
        self.poll_updates();
        self.handle_shortcuts(&ctx);
        if self.broadcast && self.broadcast_tab != self.tabs.get(self.active_tab).map(|tab| tab.id)
        {
            self.broadcast = false;
            self.broadcast_tab = None;
            self.runtime.events.push(
                "ввод",
                Level::Info,
                "синхронный ввод выключен при смене вкладки",
            );
        }

        let mut cmds: Vec<Cmd> = Vec::new();
        let mut term_actions: Vec<TermAction> = Vec::new();

        self.top_bar(ui, &mut cmds);
        self.handle_tab_drag(&ctx);
        self.status_bar(ui, &mut cmds);
        self.quick_commands_bar(ui, &mut cmds);
        self.sidebar_panel(ui, &mut cmds);
        self.sftp_panel(ui);
        self.host_info_panel(ui);
        if self.show_events && !self.show_dashboard {
            self.events_panel(ui, &mut cmds);
        }
        let mut focus_request = self.focus_request.take();
        let mut focused_after: Option<u64> = None;
        let mut drag_started: Option<u64> = None;
        let mut drag_state = self.dragging_pane;
        let mut active_layout: Option<(u64, Layout)> = None;
        let mut font_adjust: Option<(u64, i32)> = None;
        if self.show_dashboard {
            egui::CentralPanel::no_frame().show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        self.dashboard_window(ui, &mut cmds);
                    });
            });
        } else {
            let input_enabled = !self.any_modal_open();
            let local_idx = self.local_profile_index();
            let output_highlighting = self.cfg.general.output_syntax_highlighting;
            let command_highlighting = self.cfg.general.terminal_syntax_highlighting;
            let terminal_search = &mut self.terminal_search;
            {
                let sessions = &self.sessions;
                let tabs = &self.tabs;
                let profiles = &self.profiles;
                let theme = &self.theme;
                let session_font_sizes = &self.session_font_sizes;
                let font_size = self.cfg.general.font_size;
                let active_tab = self.active_tab;
                let palette = self.palette_colors;
                let focused_session = self.focused_session;

                egui::CentralPanel::no_frame().show(ui, |ui| {
                let Some(tab) = tabs.get(active_tab) else {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new(
                                    "Нет вкладок. Откройте локальную оболочку или подключитесь к хосту.",
                                )
                                .color(palette.muted),
                            );
                            ui.add_space(8.0);
                            if let Some(index) = local_idx
                                && ui.button("Открыть локальную оболочку").clicked()
                            {
                                cmds.push(Cmd::NewTab(index));
                            }
                            if ui.button("Выбрать хост…").clicked() {
                                cmds.push(Cmd::OpenManager(ManagerTab::Connections));
                            }
                        });
                    });
                    return;
                };
                let area = ui.available_rect_before_wrap();
                let gap = 6.0;
                let mut layout = tab.layout.clone();

                // Resize handles.
                let dividers = collect_dividers_paths(&layout, area, gap);
                for divider in &dividers {
                    let id = ui.make_persistent_id((
                        "blazar-divider",
                        tab.id,
                        divider.path.clone(),
                    ));
                    let response = ui.interact(divider.rect, id, egui::Sense::drag());
                    if response.hovered() || response.dragged() {
                        ui.ctx().set_cursor_icon(match divider.dir {
                            SplitDir::Horizontal => egui::CursorIcon::ResizeHorizontal,
                            SplitDir::Vertical => egui::CursorIcon::ResizeVertical,
                        });
                    }
                    if response.dragged()
                        && let Some(pointer) = ui.ctx().input(|i| i.pointer.interact_pos())
                    {
                        let (position, usable) = match divider.dir {
                            SplitDir::Horizontal => (
                                pointer.x - divider.container.min.x,
                                (divider.container.width() - gap).max(1.0),
                            ),
                            SplitDir::Vertical => (
                                pointer.y - divider.container.min.y,
                                (divider.container.height() - gap).max(1.0),
                            ),
                        };
                        layout.set_ratio_at(&divider.path, position / usable);
                    }
                }

                let mut panes = Vec::new();
                collect_panes(&layout, area, gap, &mut panes);

                // Finish a pane drag: swap the dragged session with the pane
                // under the pointer.
                let pointer = ui.ctx().input(|i| i.pointer.interact_pos());
                if let Some(drag_id) = drag_state {
                    let target_id = pointer.and_then(|position| {
                        panes
                            .iter()
                            .find(|pane| {
                                pane.session_id != drag_id && pane.rect.contains(position)
                            })
                            .map(|pane| pane.session_id)
                    });
                    if ui.ctx().input(|i| i.pointer.any_released()) {
                        if let Some(target) = target_id
                            && layout.contains(drag_id)
                        {
                            layout.swap(drag_id, target);
                            ui.ctx().request_repaint();
                        }
                        drag_state = None;
                    }
                }

                for pane in &panes {
                    let session_id = pane.session_id;
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(pane.rect)
                            .layout(EguiLayout::top_down(Align::Min))
                            .id_salt(("blazar-pane", session_id)),
                    );
                    if let Some(session) = sessions.get(&session_id) {
                        pane_header(
                            &mut child,
                            session,
                            &palette,
                            profiles,
                            focused_session == Some(session_id),
                            &mut drag_started,
                            &mut cmds,
                        );
                        if child.rect_contains_pointer(pane.rect) {
                            let (ctrl, scroll) = ui.input(|input| {
                                (input.modifiers.ctrl, input.smooth_scroll_delta.y)
                            });
                            if ctrl && scroll.abs() > 0.1 {
                                font_adjust =
                                    Some((session_id, if scroll > 0.0 { 1 } else { -1 }));
                                ui.input_mut(|input| {
                                    input.smooth_scroll_delta = egui::Vec2::ZERO;
                                });
                            }
                        }
                        let pane_font_size = session_font_sizes
                            .get(&session_id)
                            .copied()
                            .unwrap_or(font_size);
                        if show_terminal(
                            &mut child,
                            session,
                            theme,
                            pane_font_size,
                            command_highlighting,
                            output_highlighting,
                            terminal_search.as_mut(),
                            &mut focus_request,
                            &mut term_actions,
                            input_enabled,
                        ) {
                            focused_after = Some(session_id);
                        }
                        if focused_session == Some(session_id) {
                            child.painter().rect_stroke(
                                child.max_rect(),
                                0.0,
                                egui::Stroke::new(2.0, palette.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                }

                // Dividers and drop target are painted above the terminals.
                let dividers_after = collect_dividers_paths(&layout, area, gap);
                for divider in &dividers_after {
                    let (start, end) = match divider.dir {
                        SplitDir::Horizontal => (
                            egui::pos2(divider.rect.center().x, divider.rect.min.y),
                            egui::pos2(divider.rect.center().x, divider.rect.max.y),
                        ),
                        SplitDir::Vertical => (
                            egui::pos2(divider.rect.min.x, divider.rect.center().y),
                            egui::pos2(divider.rect.max.x, divider.rect.center().y),
                        ),
                    };
                    ui.painter()
                        .line_segment([start, end], egui::Stroke::new(1.0, palette.border));
                }
                if let Some(drag_id) = drag_state
                    && let Some(position) = pointer
                {
                        if let Some(target) = panes.iter().find(|pane| {
                            pane.session_id != drag_id && pane.rect.contains(position)
                        }) {
                            ui.painter().rect_stroke(
                                target.rect.shrink(1.0),
                                8.0,
                                egui::Stroke::new(2.0, palette.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if let Some(session) = sessions.get(&drag_id) {
                            egui::Area::new(egui::Id::unique("blazar-pane-drag"))
                                .order(egui::Order::Foreground)
                                .fixed_pos(position + egui::vec2(14.0, 14.0))
                                .show(ui.ctx(), |ui| {
                                    egui::Frame::NONE
                                        .fill(palette.menu)
                                        .corner_radius(6.0)
                                        .stroke(egui::Stroke::new(1.0, palette.border))
                                        .inner_margin(egui::Margin::symmetric(8, 4))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Перенести: {}",
                                                    session.title()
                                                ))
                                                .small()
                                                .color(palette.text),
                                            );
                                        });
                                });
                        }
                }
                if let Some(id) = drag_started.take() {
                    drag_state = Some(id);
                }
                active_layout = Some((tab.id, layout));
            });
            }
            if let Some((tab_id, layout)) = active_layout
                && let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id)
            {
                tab.layout = layout;
            }
        }
        if let Some((session_id, delta)) = font_adjust {
            let current = self
                .session_font_sizes
                .get(&session_id)
                .copied()
                .unwrap_or(self.cfg.general.font_size);
            let next = (current + delta as f32).clamp(8.0, 32.0);
            self.session_font_sizes.insert(session_id, next);
        }
        self.dragging_pane = drag_state;
        self.focus_request = focus_request;
        if let Some(id) = focused_after {
            self.focused_session = Some(id);
        }
        self.terminal_focused = focused_after.is_some();

        self.palette_window(&ctx, &mut cmds);
        self.export_window(&ctx, &mut cmds);
        self.manager_window(&ctx);
        self.sessions_window(&ctx, &mut cmds);
        self.scripts_window(&ctx);
        self.quick_connect_window(&ctx);
        self.settings_window(&ctx);
        self.tab_dialogs(&ctx);
        self.deploy_window(&ctx);
        self.search_bar(&ctx);
        self.config_issue_modal(&ctx);
        self.config_conflict_modal(&ctx);
        self.confirm_dialog_modal(&ctx);
        self.close_confirm_modal(&ctx);
        self.dirty_guard_modal(&ctx);
        self.paste_confirm_modal(&ctx);
        self.sftp_prompt_modal(&ctx);
        self.mark_moment_modal(&ctx);
        self.import_modal(&ctx);
        self.run_results_window(&ctx);
        self.toast_bar(&ctx);

        let had_commands = !cmds.is_empty();
        for cmd in cmds {
            self.apply_cmd(cmd);
        }
        for action in term_actions {
            self.dispatch_term_action(action);
        }
        if had_commands {
            self.save_workspace();
        }

        self.poll_completed_sessions();
        self.poll_probes();
        self.poll_script_runs();
        self.sftp_poll();
        if self.show_dashboard {
            let jitter = Duration::from_millis((std::process::id() as u64 * 137) % 3000);
            let interval =
                Duration::from_secs(self.cfg.general.dashboard_refresh_secs.max(2)) + jitter;
            if self.dashboard_probe_at.elapsed() >= interval {
                self.dashboard_probe_at = Instant::now();
                self.probe_all_hosts();
            }
        }
        self.refresh_archive();
        self.refresh_tab_titles();
        self.ensure_tabs();

        if self.demo_macro
            && !self.demo_macro_done
            && self.started_at.elapsed() >= Duration::from_millis(700)
        {
            self.demo_macro_done = true;
            self.run_macro(0);
        }

        if let Some(path) = self.screenshot_path.clone() {
            let delay_ms: u64 = std::env::var("BLAZAR_SCREENSHOT_DELAY_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(1500);
            if !self.screenshot_requested
                && self.started_at.elapsed() < Duration::from_millis(delay_ms)
            {
                ctx.request_repaint_after(
                    Duration::from_millis(delay_ms).saturating_sub(self.started_at.elapsed()),
                );
            }
            if !self.screenshot_requested
                && self.started_at.elapsed() >= Duration::from_millis(delay_ms)
            {
                self.screenshot_requested = true;
                log::info!("requesting screenshot {}", path.display());
                let done = self.screenshot_done.clone();
                let repaint = ctx.clone();
                ctx.request_screenshot(move |image| {
                    let width = image.width() as u32;
                    let height = image.height() as u32;
                    let mut rgba = Vec::with_capacity(image.pixels().len() * 4);
                    for pixel in image.pixels() {
                        rgba.extend_from_slice(&pixel.to_array());
                    }
                    if let Some(buffer) = image::RgbaImage::from_raw(width, height, rgba) {
                        match buffer.save(&path) {
                            Ok(()) => log::info!("screenshot saved {}", path.display()),
                            Err(err) => log::error!("screenshot save failed: {err}"),
                        }
                    }
                    done.store(true, Ordering::SeqCst);
                    repaint.request_repaint();
                });
                ctx.request_repaint();
            }
            if self.screenshot_done.load(Ordering::SeqCst) {
                log::info!("closing after screenshot");
                ctx.send_viewport_cmd(ViewportCommand::Close);
            } else if self.screenshot_requested {
                ctx.request_repaint_after(Duration::from_millis(40));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_split_swap_and_remove() {
        let mut layout = Layout::leaf(1);
        assert!(layout.split_leaf(1, 2, SplitDir::Horizontal, false));
        let mut leaves = Vec::new();
        layout.leaves(&mut leaves);
        assert_eq!(leaves, vec![1, 2]);
        layout.swap(1, 2);
        let mut leaves = Vec::new();
        layout.leaves(&mut leaves);
        assert_eq!(leaves, vec![2, 1]);
        let (new_layout, removed) = layout.remove_leaf(1);
        assert!(removed);
        let new_layout = new_layout.expect("other leaf must survive");
        let mut leaves = Vec::new();
        new_layout.leaves(&mut leaves);
        assert_eq!(leaves, vec![2]);
    }

    #[test]
    fn layout_grid_and_ratio_clamp() {
        let layout = Layout::grid_four([1, 2, 3, 4]);
        let mut leaves = Vec::new();
        layout.leaves(&mut leaves);
        assert_eq!(leaves, vec![1, 2, 3, 4]);

        let mut layout = Layout::leaf(1);
        layout.split_leaf(1, 2, SplitDir::Vertical, false);
        assert!(layout.set_ratio_at(&[], 5.0));
        match &layout {
            Layout::Split { ratio, .. } => assert_eq!(*ratio, 0.92),
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn layout_two_top_one_bottom_shape() {
        let layout = Layout::Split {
            dir: SplitDir::Vertical,
            ratio: 0.62,
            first: Box::new(Layout::Split {
                dir: SplitDir::Horizontal,
                ratio: 0.5,
                first: Box::new(Layout::leaf(1)),
                second: Box::new(Layout::leaf(2)),
            }),
            second: Box::new(Layout::leaf(3)),
        };
        let mut leaves = Vec::new();
        layout.leaves(&mut leaves);
        assert_eq!(leaves, vec![1, 2, 3]);
        assert!(matches!(
            layout,
            Layout::Split {
                dir: SplitDir::Vertical,
                ..
            }
        ));
    }

    #[test]
    fn script_commands_are_single_line_and_skip_empty_commands() {
        let scripts = vec![
            ScriptConfig {
                name: "Проверка".into(),
                description: String::new(),
                command: "df -h".into(),
                pinned: false,
            },
            ScriptConfig {
                name: "Пусто".into(),
                description: String::new(),
                command: "  ".into(),
                pinned: false,
            },
            ScriptConfig {
                name: "Uptime".into(),
                description: String::new(),
                command: "uptime".into(),
                pinned: false,
            },
        ];
        let line = compose_script_commands(&scripts);
        assert!(!line.contains('\n'));
        assert!(line.contains("\\n[blazar]"));
        assert_eq!(line.matches("printf").count(), 2);
        assert!(line.contains("df -h"));
        assert!(line.contains("uptime"));
        assert!(!line.contains("Пусто"));
    }
}
