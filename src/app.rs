//! Blazar application shell: menu, tabs, panes, palette, events, evidence export.

use crate::config::{
    self, AppConfig, AuthMode, Hooks, MacroConfig, Profile, ProfileKind, ScriptConfig,
};
use crate::design::{self, Palette};
use crate::events::{EventLog, Level, Runtime};
use crate::keys::{self, GenerateKeyRequest, SshKeyInfo};
use crate::script::decode_escapes;
use crate::session::{EvidenceEntry, Session, SessionStatus};
use crate::terminal::{TermAction, Theme, show_terminal};
use crate::trigger::{CompiledTrigger, compile_triggers};
use crate::update::{self, InstallEvent, StagedUpdate, UpdateCheck, UpdateService};
use chrono::Local;
use eframe::egui;
use egui::{
    Align, Key, KeyboardShortcut, Layout as EguiLayout, Modifiers, RichText, ViewportCommand,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

struct Tab {
    id: u64,
    title: String,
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
    layout: WorkspaceLayout,
}

#[derive(Clone, Serialize, Deserialize)]
enum WorkspaceLayout {
    Leaf {
        profile: String,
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
                let (profile, screen) = sessions
                    .get(id)
                    .map(|session| (session.profile_name.clone(), session.screen_name.clone()))
                    .unwrap_or_else(|| ("Локальная оболочка".to_owned(), None));
                Self::Leaf { profile, screen }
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
    FocusSession(u64),
    ToggleBroadcast,
    ToggleEvents,
    OpenPalette,
    OpenExport,
    OpenManager(ManagerTab),
    OpenDashboard,
    OpenSessions,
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
    Updates,
    Hotkeys,
    Scripts,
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
            Self::Online { latency_ms } => format!("онлайн · {latency_ms} мс"),
            Self::Offline(reason) => format!("офлайн · {reason}"),
        }
    }
}

#[derive(Clone, Debug)]
struct HostProbe {
    state: ProbeState,
    checked_at: Option<String>,
}

impl Default for HostProbe {
    fn default() -> Self {
        Self {
            state: ProbeState::Unknown,
            checked_at: None,
        }
    }
}

enum DashboardAction {
    OpenHost(String),
    RunScripts {
        hosts: Vec<String>,
        scripts: Vec<usize>,
    },
    Probe(String),
    ProbeAll,
    OpenScripts,
    OpenManager,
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
    dashboard_new_group: String,
    dashboard_renaming_group: Option<String>,
    dashboard_rename_text: String,
    dashboard_notice: Option<Notice>,
    host_probes: HashMap<String, HostProbe>,
    probe_tx: Sender<(String, HostProbe)>,
    probe_rx: Receiver<(String, HostProbe)>,
    probing: HashSet<String>,
    show_settings: bool,
    settings_tab: SettingsTab,
    settings_general: config::General,
    settings_scripts: Vec<ScriptConfig>,
    settings_notice: Option<Notice>,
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
        let (mut cfg, warnings) = config::load_config(&config_dir);
        for warning in warnings {
            events.push("конфиг", Level::Warn, warning);
        }
        if !cfg
            .profiles
            .iter()
            .any(|profile| profile.kind == ProfileKind::Local)
        {
            cfg.profiles.insert(0, Profile::local_default(&cfg.general));
        }
        let palette_colors = Palette::for_theme(&cfg.theme.name);
        design::apply(&ctx, palette_colors.light);
        let profiles = config::selectable_profiles(&cfg);
        let (completed_tx, completed_rx) = mpsc::channel();
        let (probe_tx, probe_rx) = mpsc::channel();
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
        let keygen = GenerateKeyRequest {
            name: keys::unique_key_name_in(&keys::ssh_dir(), "id_ed25519"),
            comment: "blazar".into(),
            passphrase: String::new(),
        };
        let update_service = UpdateService::start(ctx.clone(), update::current_version());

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
            dashboard_new_group: String::new(),
            dashboard_renaming_group: None,
            dashboard_rename_text: String::new(),
            dashboard_notice: None,
            host_probes: HashMap::new(),
            probe_tx,
            probe_rx,
            probing: HashSet::new(),
            show_settings: false,
            settings_tab: SettingsTab::General,
            settings_general,
            settings_scripts,
            settings_notice: None,
            update_service,
            update_check: None,
            update_checking: true,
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
        };

        app.load_archive();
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
        if let Ok(value) = std::env::var("BLAZAR_DEMO_SETTINGS") {
            let tab = match value.as_str() {
                "updates" => SettingsTab::Updates,
                "hotkeys" => SettingsTab::Hotkeys,
                "scripts" => SettingsTab::Scripts,
                _ => SettingsTab::General,
            };
            app.open_settings(tab);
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
        app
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
                self.runtime.events.push(
                    &profile.name,
                    Level::Error,
                    format!("cannot start session: {err}"),
                );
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

    fn resume_screen_session(&mut self, profile_name: &str, screen_name: &str) -> Option<u64> {
        let mut profile = self
            .cfg
            .profiles
            .iter()
            .find(|profile| profile.name == profile_name)
            .cloned()?;
        profile.screen_session = Some(screen_name.to_owned());
        let mut cfg = self.cfg.clone();
        cfg.general.persistent_sessions = true;
        let session_id = self.spawn_profile_with_cfg(&profile, &cfg)?;
        let title = format!("{profile_name} (продолжено)");
        let tab_id = self.push_tab(&title, session_id)?;
        self.runtime.events.push(
            "сессия",
            Level::Info,
            format!("сессия screen «{screen_name}» продолжена"),
        );
        Some(tab_id)
    }

    fn push_tab(&mut self, title: &str, session_id: u64) -> Option<u64> {
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(Tab {
            id: tab_id,
            title: title.to_owned(),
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

    fn active_session_id(&self) -> Option<u64> {
        let tab = self.tabs.get(self.active_tab)?;
        self.focused_session
            .filter(|id| tab.layout.contains(*id))
            .or_else(|| tab.layout.first_leaf())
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
        if let Some(session) = self.sessions.remove(&session_id) {
            let entry = session.evidence_entry();
            self.archive_upsert(entry);
            // Keep the PTY master alive until pre_disconnect has run and the
            // child has exited, otherwise closing the master could race with
            // the hook and trigger post_disconnect too early.
            let sender = self.completed_tx.clone();
            let ctx = self.runtime.ctx.clone();
            std::thread::spawn(move || {
                session.shutdown_blocking();
                let _ = sender.send(session.evidence_entry());
                ctx.request_repaint();
            });
        }
    }

    fn close_session(&mut self, session_id: u64) {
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
        self.shutdown_session(session_id);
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

    fn close_tab(&mut self, tab_id: u64) {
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
            self.shutdown_session(session_id);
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
            WorkspaceLayout::Leaf { profile, screen } => {
                let mut profile = self
                    .cfg
                    .profiles
                    .iter()
                    .find(|item| item.name == *profile)
                    .cloned()
                    .or_else(|| {
                        self.cfg
                            .profiles
                            .iter()
                            .find(|item| item.kind == ProfileKind::Local)
                            .cloned()
                    })?;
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
        let Ok(text) = std::fs::read_to_string(&path) else {
            return false;
        };
        let Ok(snapshot) = serde_json::from_str::<WorkspaceSnapshot>(&text) else {
            self.runtime.events.push(
                "окно",
                Level::Warn,
                "не удалось разобрать workspace.json, открываю локальную вкладку",
            );
            return false;
        };
        let mut tabs = Vec::new();
        for workspace_tab in snapshot.tabs {
            if let Some(layout) = self.restore_layout(&workspace_tab.layout) {
                let id = self.next_tab_id;
                self.next_tab_id += 1;
                tabs.push(Tab {
                    id,
                    title: workspace_tab.title,
                    layout,
                });
            }
        }
        if tabs.is_empty() {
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
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(mut entries) = serde_json::from_str::<Vec<EvidenceEntry>>(&text)
        {
            entries.sort_by(|left, right| left.started.cmp(&right.started));
            self.next_session_id = self.next_session_id.max(
                entries
                    .iter()
                    .map(|entry| entry.session_id + 1)
                    .max()
                    .unwrap_or(1),
            );
            self.archive = entries;
        }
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

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let consume = |modifiers: Modifiers, key: Key| {
            ctx.input_mut(|input| input.consume_shortcut(&KeyboardShortcut::new(modifiers, key)))
        };

        // While a modal is open, keyboard shortcuts belong to that modal.
        if self.palette_open {
            if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::P)
                || consume(Modifiers::CTRL, Key::P)
            {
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
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                self.close_palette();
            }
            return;
        }
        if self.show_manager {
            if ctx.any_popup_open() {
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                if self.manager_delete_confirm {
                    self.manager_delete_confirm = false;
                } else {
                    self.show_manager = false;
                    self.focus_request = self.focused_session;
                }
            }
            return;
        }
        if self.show_export {
            if ctx.any_popup_open() {
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                self.show_export = false;
                self.focus_request = self.focused_session;
            }
            return;
        }
        if self.show_deploy {
            if ctx.any_popup_open() {
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                self.show_deploy = false;
                self.focus_request = self.focused_session;
            }
            return;
        }
        if self.show_dashboard {
            if ctx.any_popup_open() {
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                self.show_dashboard = false;
                self.focus_request = self.focused_session;
            }
            return;
        }
        if self.show_settings {
            if ctx.any_popup_open() {
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                self.show_settings = false;
                self.focus_request = self.focused_session;
            }
            return;
        }
        if self.show_sessions {
            if ctx.any_popup_open() {
                return;
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                self.show_sessions = false;
                self.focus_request = self.focused_session;
            }
            return;
        }

        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::T) {
            let profile = self.last_profile_idx;
            self.create_tab(profile);
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::W)
            && let Some(tab) = self.tabs.get(self.active_tab)
        {
            let id = tab.id;
            self.close_tab(id);
        }
        // Check the more specific shortcut first: egui ignores extra Shift/Alt
        // when matching Ctrl+Tab.
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab) && !self.tabs.is_empty() {
            self.active_tab = if self.active_tab == 0 {
                self.tabs.len() - 1
            } else {
                self.active_tab - 1
            };
            let tab = &self.tabs[self.active_tab];
            self.focus_request = tab.layout.first_leaf();
            self.focused_session = self.focus_request;
        }
        if consume(Modifiers::CTRL, Key::Tab) && !self.tabs.is_empty() {
            self.active_tab = (self.active_tab + 1) % self.tabs.len();
            let tab = &self.tabs[self.active_tab];
            self.focus_request = tab.layout.first_leaf();
            self.focused_session = self.focus_request;
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::P) || consume(Modifiers::CTRL, Key::P) {
            self.open_palette();
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::B) {
            self.broadcast = !self.broadcast;
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::E) {
            self.open_export_window();
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::N) {
            self.open_new_window();
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::H) {
            self.open_manager(ManagerTab::Connections);
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::K) {
            self.open_manager(ManagerTab::Keys);
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::Num4) {
            self.split_active_to_four();
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::D) {
            self.open_dashboard();
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::S) {
            self.open_sessions();
        }
        if consume(Modifiers::CTRL, Key::Comma) {
            self.open_settings(SettingsTab::General);
        }
        if consume(Modifiers::CTRL, Key::Plus) || consume(Modifiers::CTRL, Key::Equals) {
            self.cfg.general.font_size = (self.cfg.general.font_size + 1.0).min(32.0);
            self.runtime.ctx.request_repaint();
        }
        if consume(Modifiers::CTRL, Key::Minus) {
            self.cfg.general.font_size = (self.cfg.general.font_size - 1.0).max(8.0);
            self.runtime.ctx.request_repaint();
        }
        if consume(Modifiers::CTRL, Key::Num0) {
            self.cfg.general.font_size = 14.0;
            self.runtime.ctx.request_repaint();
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
            || self.show_dashboard
            || self.show_settings
            || self.show_sessions
            || self.show_deploy
    }

    fn close_floating_windows(&mut self) {
        self.palette_open = false;
        self.show_export = false;
        self.show_manager = false;
        self.show_dashboard = false;
        self.show_settings = false;
        self.show_sessions = false;
        self.show_deploy = false;
    }

    fn open_dashboard(&mut self) {
        self.close_floating_windows();
        self.show_dashboard = true;
        self.dashboard_notice = None;
        self.dashboard_group_filter = None;
        self.dashboard_selected_hosts.retain(|name| {
            self.cfg
                .profiles
                .iter()
                .any(|profile| &profile.name == name)
        });
        self.probe_all_hosts();
    }

    fn open_settings(&mut self, tab: SettingsTab) {
        self.close_floating_windows();
        self.show_settings = true;
        self.settings_tab = tab;
        self.settings_general = self.cfg.general.clone();
        self.settings_scripts = self.cfg.scripts.clone();
        self.settings_notice = None;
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
        if profile.kind != ProfileKind::Ssh || profile.host.trim().is_empty() {
            return;
        }
        let name = profile.name.clone();
        if self.probing.contains(&name) {
            return;
        }
        self.probing.insert(name.clone());
        self.host_probes.insert(
            name.clone(),
            HostProbe {
                state: ProbeState::Checking,
                checked_at: self
                    .host_probes
                    .get(&name)
                    .and_then(|probe| probe.checked_at.clone()),
            },
        );
        let tx = self.probe_tx.clone();
        std::thread::spawn(move || {
            let state = probe_profile(&profile);
            let _ = tx.send((
                name,
                HostProbe {
                    state,
                    checked_at: Some(Local::now().format("%H:%M:%S").to_string()),
                },
            ));
        });
    }

    fn poll_probes(&mut self) {
        while let Ok((name, probe)) = self.probe_rx.try_recv() {
            self.probing.remove(&name);
            self.host_probes.insert(name, probe);
        }
    }

    fn open_manager(&mut self, tab: ManagerTab) {
        self.show_manager = true;
        self.manager_tab = tab;
        self.palette_open = false;
        self.show_export = false;
        self.show_dashboard = false;
        self.show_settings = false;
        self.show_sessions = false;
        self.show_deploy = false;
        self.manager_delete_confirm = false;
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
        let result = std::process::Command::new(exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_remove("BLAZAR_SCREENSHOT")
            .env_remove("BLAZAR_SCREENSHOT_DELAY_MS")
            .env_remove("BLAZAR_DEMO_SPLIT")
            .env_remove("BLAZAR_DEMO_GRID")
            .env_remove("BLAZAR_DEMO_MACRO")
            .env_remove("BLAZAR_DEMO_PALETTE")
            .env_remove("BLAZAR_DEMO_MANAGER")
            .env("BLAZAR_NO_RESTORE", "1")
            .env("BLAZAR_NO_WORKSPACE", "1")
            .spawn();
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
        self.cfg.theme.name = if self.palette_colors.light {
            "dark".into()
        } else {
            "light".into()
        };
        self.palette_colors = Palette::for_theme(&self.cfg.theme.name);
        self.theme = Theme::by_name(&self.cfg.theme.name);
        design::apply(&self.runtime.ctx, self.palette_colors.light);
        if let Err(err) = config::save_config(&self.config_dir, &self.cfg) {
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
        match config::save_config(&self.config_dir, &new_cfg) {
            Ok(()) => {
                let saved = new_cfg.profiles[new_index].clone();
                self.cfg = new_cfg;
                self.rebuild_profiles();
                self.manager_draft = Some(HostDraft::from_profile(new_index, &saved));
                self.manager_delete_confirm = false;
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
        match config::save_config(&self.config_dir, &new_cfg) {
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

    fn top_bar(&self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        let palette = self.palette_colors;
        egui::Panel::top("blazar-top")
            .exact_size(44.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(10, 8)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.spacing_mut().interact_size.y = 28.0;
                let available = ui.available_width();
                let actions_width = 9.0 * 28.0 + 8.0 * 2.0;
                let left_width = (available - actions_width - 6.0).max(200.0);
                ui.horizontal_centered(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_width, 28.0),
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
                            design::brand_logo(ui, &palette);
                            ui.label(RichText::new("Blazar").size(14.0).color(palette.text));
                            ui.add_space(6.0);
                            let tabs_width = (ui.available_width() - 30.0).max(80.0);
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
                                        for (index, tab) in self.tabs.iter().enumerate() {
                                            let active = index == self.active_tab;
                                            let (selected, close) = design::tab_pill(
                                                ui,
                                                &palette,
                                                tab.id,
                                                &tab.title,
                                                active,
                                            );
                                            if close {
                                                cmds.push(Cmd::CloseTab(tab.id));
                                            } else if selected {
                                                cmds.push(Cmd::SelectTab(tab.id));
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
                        let settings = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Settings,
                            self.show_settings,
                            "Настройки и горячие клавиши (Ctrl+,)",
                        );
                        if settings.clicked() {
                            cmds.push(Cmd::OpenSettings(SettingsTab::General));
                        }
                        let update_tooltip = match self.update_available_version() {
                            Some(version) => format!(
                                "Доступно обновление v{version}. Открыть настройки обновлений"
                            ),
                            None => "Обновления".to_owned(),
                        };
                        let updates = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Refresh,
                            self.update_available_version().is_some(),
                            &update_tooltip,
                        );
                        if updates.clicked() {
                            cmds.push(Cmd::OpenSettings(SettingsTab::Updates));
                        }
                        let dashboard = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Dashboard,
                            self.show_dashboard,
                            "Дашборд групп и хостов (Ctrl+Shift+D)",
                        );
                        if dashboard.clicked() {
                            cmds.push(Cmd::OpenDashboard);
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
                        let theme = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Theme,
                            false,
                            if palette.light {
                                "Тёмная тема"
                            } else {
                                "Светлая тема"
                            },
                        );
                        if theme.clicked() {
                            cmds.push(Cmd::ToggleTheme);
                        }
                        let keys = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Key,
                            false,
                            "Ключи SSH и подключения (Ctrl+Shift+K)",
                        );
                        if keys.clicked() {
                            cmds.push(Cmd::OpenManager(ManagerTab::Keys));
                        }
                        let server = design::icon_button(
                            ui,
                            &palette,
                            design::Icon::Server,
                            false,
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
    }

    fn main_menu_items(&self, ui: &mut egui::Ui, cmds: &mut Vec<Cmd>) {
        if ui.button("Палитра команд (Ctrl+P)").clicked() {
            cmds.push(Cmd::OpenPalette);
            egui::Popup::close_all(ui.ctx());
        }
        ui.separator();
        ui.menu_button("Вкладка и панели", |ui| {
            ui.menu_button("Новая вкладка", |ui| {
                self.profile_menu_items(ui, cmds, true);
            });
            ui.menu_button("Разделить вправо", |ui| {
                self.profile_menu_items_split(ui, cmds, SplitDir::Horizontal);
            });
            ui.menu_button("Разделить вниз", |ui| {
                self.profile_menu_items_split(ui, cmds, SplitDir::Vertical);
            });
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
        ui.menu_button("Подключения", |ui| {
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
            if ui.button("Сессии (Ctrl+Shift+S)").clicked() {
                cmds.push(Cmd::OpenSessions);
                egui::Popup::close_all(ui.ctx());
            }
        });
        ui.menu_button("Инструменты", |ui| {
            if ui.button(self.update_menu_label()).clicked() {
                cmds.push(Cmd::OpenSettings(SettingsTab::Updates));
                egui::Popup::close_all(ui.ctx());
            }
            ui.separator();
            if ui.button("Настройки (Ctrl+,)").clicked() {
                cmds.push(Cmd::OpenSettings(SettingsTab::General));
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Горячие клавиши").clicked() {
                cmds.push(Cmd::OpenSettings(SettingsTab::Hotkeys));
                egui::Popup::close_all(ui.ctx());
            }
            if ui.button("Скрипты для хостов").clicked() {
                cmds.push(Cmd::OpenSettings(SettingsTab::Scripts));
                egui::Popup::close_all(ui.ctx());
            }
            ui.separator();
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
            ui.separator();
            if ui
                .button(if self.palette_colors.light {
                    "Тёмная тема"
                } else {
                    "Светлая тема"
                })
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
            .exact_size(28.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.spacing_mut().interact_size.y = 20.0;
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
                        let events_count = self.runtime.events.len();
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
                            ui.label(
                                RichText::new(format!(
                                    "запись {}",
                                    path.file_name().unwrap_or_default().to_string_lossy()
                                ))
                                .small()
                                .color(palette.muted),
                            )
                            .on_hover_text(path.display().to_string());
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
        let events = self.runtime.events.snapshot();
        let count = events.len();
        egui::Panel::right("blazar-events")
            .resizable(true)
            .default_size(380.0)
            .min_size(260.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(10, 8)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("События").size(15.0).color(palette.text));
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
                        for event in &events[start..] {
                            let (color, message_color) = match event.level {
                                Level::Error => (palette.danger, palette.danger),
                                Level::Warn => (palette.warn, palette.warn),
                                Level::Trigger => (palette.accent, palette.accent),
                                Level::Hook => (palette.muted, palette.text),
                                Level::Info => (palette.muted, palette.muted),
                            };
                            ui.horizontal(|ui| {
                                design::status_dot(ui, color);
                                ui.label(
                                    RichText::new(&event.time)
                                        .monospace()
                                        .small()
                                        .color(palette.muted),
                                );
                                let text = format!("{}: {}", event.session, event.text);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(text.clone()).small().color(message_color),
                                    )
                                    .wrap(),
                                )
                                .on_hover_text(format!(
                                    "[{}] {}",
                                    event.level.label(),
                                    text
                                ));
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
                label: "Настройки".into(),
                detail: "общие параметры и скрипты".into(),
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
            label: if self.palette_colors.light {
                "Тёмная тема".into()
            } else {
                "Светлая тема".into()
            },
            detail: "переключить без перезапуска".into(),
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
                ui.set_width(560.0);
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

    fn apply_settings(&mut self, general: config::General, scripts: Vec<ScriptConfig>) {
        let mut new_cfg = self.cfg.clone();
        new_cfg.general = general.clone();
        new_cfg.scripts = scripts.clone();
        match config::save_config(&self.config_dir, &new_cfg) {
            Ok(()) => {
                self.cfg = new_cfg;
                self.rebuild_profiles();
                self.settings_general = general;
                self.settings_scripts = scripts;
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

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let palette = self.palette_colors;
        let mut tab = self.settings_tab;
        let mut general = self.settings_general.clone();
        let mut scripts = self.settings_scripts.clone();
        let mut notice = self.settings_notice.clone();
        let update_check = self.update_check.clone();
        let update_checking = self.update_checking;
        let update_download = self.update_download.clone();
        let update_notice = self.update_notice.clone();
        let mut close = false;
        let mut save = false;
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
                ui.set_min_size(egui::vec2(820.0, 580.0));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Настройки").size(18.0).color(palette.text));
                    ui.add_space(16.0);
                    if ui
                        .selectable_label(tab == SettingsTab::General, "Общие")
                        .clicked()
                    {
                        tab = SettingsTab::General;
                        notice = None;
                    }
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
                    if ui
                        .selectable_label(tab == SettingsTab::Scripts, "Скрипты")
                        .clicked()
                    {
                        tab = SettingsTab::Scripts;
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
                    .auto_shrink([false, false])
                    .show(ui, |ui| match tab {
                        SettingsTab::General => {
                            ui.label(
                                RichText::new("Поведение Blazar")
                                    .size(15.0)
                                    .color(palette.text),
                            );
                            ui.add_space(4.0);
                            manager_field(ui, "Оболочка по умолчанию (пусто — $SHELL)", &palette, |ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut general.shell)
                                        .hint_text("/bin/bash")
                                        .desired_width(360.0),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Размер шрифта").color(palette.muted).small());
                                ui.add(
                                    egui::DragValue::new(&mut general.font_size)
                                        .range(8.0..=32.0)
                                        .speed(0.5),
                                );
                                ui.add_space(12.0);
                                ui.label(RichText::new("Scrollback, строк").color(palette.muted).small());
                                ui.add(
                                    egui::DragValue::new(&mut general.scrollback)
                                        .range(100..=200_000)
                                        .speed(100.0),
                                );
                            });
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
                            ui.add_space(6.0);
                            ui.checkbox(
                                &mut general.include_ssh_config,
                                "Добавлять Host-алиасы из ~/.ssh/config",
                            );
                            ui.checkbox(
                                &mut general.record_by_default,
                                "Записывать лог каждой сессии (имя — дата и время старта)",
                            );
                            ui.label(
                                RichText::new(
                                    "Логи пишутся в ~/.local/share/blazar/recordings. Отключать запись по умолчанию не рекомендуется.",
                                )
                                .small()
                                .color(palette.muted),
                            );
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
                            if ui.button("Сохранить настройки").clicked() {
                                save = true;
                            }
                        }
                        SettingsTab::Updates => {
                            ui.label(
                                RichText::new("Обновления Blazar")
                                    .size(15.0)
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
                                        .strong()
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
                                    .size(15.0)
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
                                    .size(15.0)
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
                                    .size(15.0)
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
                        SettingsTab::Scripts => {
                            ui.label(
                                RichText::new("Пользовательские скрипты для хостов")
                                    .size(15.0)
                                    .color(palette.text),
                            );
                            ui.label(
                                RichText::new(
                                    "Скрипт — shell-команда, которая открывается в новой вкладке на выбранном хосте (SSH или локальном). На дашборде можно выбрать сразу несколько скриптов и хостов/групп.",
                                )
                                .small()
                                .color(palette.muted),
                            );
                            ui.add_space(8.0);
                            let mut remove: Option<usize> = None;
                            for (index, script) in scripts.iter_mut().enumerate() {
                                egui::Frame::NONE
                                    .fill(palette.panel)
                                    .corner_radius(8.0)
                                    .stroke(egui::Stroke::new(1.0, palette.border))
                                    .inner_margin(egui::Margin::same(10))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(format!("Скрипт {}", index + 1))
                                                    .color(palette.muted)
                                                    .small(),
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
                                        });
                                        manager_field(ui, "Название", &palette, |ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut script.name)
                                                    .desired_width(f32::INFINITY),
                                            );
                                        });
                                        manager_field(ui, "Описание", &palette, |ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut script.description)
                                                    .desired_width(f32::INFINITY),
                                            );
                                        });
                                        manager_field(
                                            ui,
                                            "Команда (shell)",
                                            &palette,
                                            |ui| {
                                                ui.add(
                                                    egui::TextEdit::multiline(&mut script.command)
                                                        .desired_rows(2)
                                                        .desired_width(f32::INFINITY)
                                                        .code_editor(),
                                                );
                                            },
                                        );
                                    });
                                ui.add_space(8.0);
                            }
                            if let Some(index) = remove {
                                scripts.remove(index);
                                notice = Some(Notice {
                                    text: "Скрипт удалён из формы. Нажмите «Сохранить», чтобы применить."
                                        .into(),
                                    error: false,
                                });
                            }
                            if ui.button("+ Добавить скрипт").clicked() {
                                scripts.push(ScriptConfig {
                                    name: format!("Скрипт {}", scripts.len() + 1),
                                    description: String::new(),
                                    command: "uptime".into(),
                                });
                            }
                            ui.add_space(10.0);
                            ui.separator();
                            if ui.button("Сохранить скрипты").clicked() {
                                save = true;
                            }
                        }
                    });
            });

        self.settings_tab = tab;
        self.settings_general = general.clone();
        self.settings_scripts = scripts.clone();
        self.settings_notice = notice;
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
            self.apply_settings(general, scripts);
        }
        if close {
            self.show_settings = false;
            self.focus_request = self.focused_session;
        }
    }

    fn dashboard_window(&mut self, ctx: &egui::Context, cmds: &mut Vec<Cmd>) {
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
        let mut new_group = self.dashboard_new_group.clone();
        let mut renaming = self.dashboard_renaming_group.clone();
        let mut rename_text = self.dashboard_rename_text.clone();
        let mut notice = self.dashboard_notice.clone();
        let live_sessions = self.sessions.len();
        let mut actions: Vec<DashboardAction> = Vec::new();
        let mut config_changed = false;
        let mut close = false;

        egui::Modal::new(egui::Id::unique("blazar-dashboard"))
            .backdrop_color(palette.scrim)
            .frame(
                egui::Frame::NONE
                    .fill(palette.menu)
                    .corner_radius(12.0)
                    .inner_margin(egui::Margin::same(18))
                    .stroke(egui::Stroke::new(1.0, palette.border)),
            )
            .show(ctx, |ui| {
                ui.set_min_size(egui::vec2(1120.0, 680.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Дашборд")
                            .size(20.0)
                            .strong()
                            .color(palette.text),
                    );
                    ui.label(
                        RichText::new("группы хостов, статусы и скрипты")
                            .small()
                            .color(palette.muted),
                    );
                    ui.with_layout(EguiLayout::right_to_left(Align::Center), |ui| {
                        let close_button =
                            design::icon_button(ui, &palette, design::Icon::Close, false, "Закрыть");
                        if close_button.clicked() {
                            close = true;
                        }
                        if ui.button("Обновить статусы").clicked() {
                            actions.push(DashboardAction::ProbeAll);
                        }
                        if ui.button("Скрипты").clicked() {
                            actions.push(DashboardAction::OpenScripts);
                        }
                        if ui.button("Подключения").clicked() {
                            actions.push(DashboardAction::OpenManager);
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
                ui.add_space(8.0);

                let total = profiles.len();
                let online = profiles
                    .iter()
                    .filter(|profile| {
                        profile.kind == ProfileKind::Local
                            || probes
                                .get(&profile.name)
                                .is_some_and(|probe| {
                                    matches!(probe.state, ProbeState::Online { .. })
                                })
                    })
                    .count();
                let offline = profiles
                    .iter()
                    .filter(|profile| {
                        probes.get(&profile.name).is_some_and(|probe| {
                            matches!(probe.state, ProbeState::Offline(_))
                        })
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
                    stat_card(
                        &mut columns[0],
                        &palette,
                        "Хосты",
                        total.to_string(),
                        "все подключения",
                        palette.text,
                    );
                    stat_card(
                        &mut columns[1],
                        &palette,
                        "Онлайн",
                        online.to_string(),
                        "доступны по сети",
                        palette.success,
                    );
                    stat_card(
                        &mut columns[2],
                        &palette,
                        "Офлайн",
                        offline.to_string(),
                        "нет соединения",
                        if offline > 0 { palette.danger } else { palette.muted },
                    );
                    stat_card(
                        &mut columns[3],
                        &palette,
                        "Группы",
                        all_groups.len().to_string(),
                        "хосты по группам",
                        palette.accent,
                    );
                    stat_card(
                        &mut columns[4],
                        &palette,
                        "Сессии",
                        live_sessions.to_string(),
                        "активные плитки",
                        palette.warn,
                    );
                });
                ui.add_space(10.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Фильтр:").small().color(palette.muted));
                    if ui
                        .selectable_label(group_filter.is_none(), "Все")
                        .clicked()
                    {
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
                    ui.label(
                        RichText::new("Скрипты:")
                            .small()
                            .color(palette.muted),
                    );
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
                            ui.label(
                                RichText::new("Групп пока нет").small().color(palette.muted),
                            );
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
                        egui::Button::new(format!(
                            "Запустить скрипты ({})",
                            selected_scripts.len()
                        ))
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
                let mut sections: Vec<(Option<String>, Vec<Profile>)> = Vec::new();
                for group in &all_groups {
                    if filter(Some(group)) {
                        let hosts: Vec<Profile> = profiles
                            .iter()
                            .filter(|profile| profile.group.as_deref() == Some(group.as_str()))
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
                        })
                        .cloned()
                        .collect();
                    sections.push((None, hosts));
                }
                if sections.is_empty() {
                    ui.label(
                        RichText::new("Нет хостов в выбранной группе.")
                            .color(palette.muted),
                    );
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
                                                .size(16.0)
                                                .strong()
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
                                                        groups.retain(|item| item != group_name);
                                                        for profile in profiles.iter_mut() {
                                                            if profile.group.as_deref()
                                                                == Some(group_name.as_str())
                                                            {
                                                                profile.group = None;
                                                            }
                                                        }
                                                        if group_filter.as_deref()
                                                            == Some(group_name.as_str())
                                                        {
                                                            group_filter = None;
                                                        }
                                                        config_changed = true;
                                                        notice = Some(Notice {
                                                            text: format!(
                                                                "Группа «{group_name}» удалена, хосты остались без группы."
                                                            ),
                                                            error: false,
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
                                                                for profile in profiles.iter_mut() {
                                                                    if profile.group.as_deref()
                                                                        == Some(group_name.as_str())
                                                                    {
                                                                        profile.group =
                                                                            Some(target.clone());
                                                                    }
                                                                }
                                                                groups.retain(|item| {
                                                                    item != group_name
                                                                });
                                                                if group_filter.as_deref()
                                                                    == Some(group_name.as_str())
                                                                {
                                                                    group_filter =
                                                                        Some(target.clone());
                                                                }
                                                                config_changed = true;
                                                                notice = Some(Notice {
                                                                    text: format!(
                                                                        "Группа «{group_name}» объединена с «{target}»."
                                                                    ),
                                                                    error: false,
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
                                                    let probe = if host.kind == ProfileKind::Local
                                                    {
                                                        None
                                                    } else {
                                                        probes.get(&host.name)
                                                    };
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
                                                                        .strong()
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
                    });
            });

        self.dashboard_selected_hosts = selected;
        self.dashboard_selected_scripts = selected_scripts;
        self.dashboard_group_filter = group_filter;
        self.dashboard_new_group = new_group;
        self.dashboard_renaming_group = renaming;
        self.dashboard_rename_text = rename_text;
        self.dashboard_notice = notice;
        self.show_dashboard = !close;
        if config_changed {
            let mut new_cfg = self.cfg.clone();
            new_cfg.profiles = profiles;
            new_cfg.groups = groups;
            if let Err(err) = config::save_config(&self.config_dir, &new_cfg) {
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
                DashboardAction::ProbeAll => self.probe_all_hosts(),
                DashboardAction::OpenScripts => {
                    cmds.push(Cmd::OpenSettings(SettingsTab::Scripts));
                }
                DashboardAction::OpenManager => {
                    cmds.push(Cmd::OpenManager(ManagerTab::Connections));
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
        let mut notice = self.sessions_notice.clone();
        let mut close = false;
        let mut focus: Option<u64> = None;
        let mut close_session: Option<u64> = None;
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
                ui.set_min_size(egui::vec2(920.0, 600.0));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Сессии").size(18.0).color(palette.text));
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
                                .size(15.0)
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
                                                if ui.button("Закрыть").clicked() {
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
                                    .size(15.0)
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
                                        ui.with_layout(
                                            EguiLayout::right_to_left(Align::Center),
                                            |ui| {
                                                if screen_available
                                                    && let Some(screen) = &entry.screen
                                                    && ui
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
        if clear_history {
            self.archive
                .retain(|entry| live_ids.contains(&entry.session_id));
            self.save_archive_exact();
            self.sessions_notice = Some(Notice {
                text: "История сессий очищена.".into(),
                error: false,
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
        if let Some((profile_name, screen_name)) = resume_screen {
            if self
                .resume_screen_session(&profile_name, &screen_name)
                .is_some()
            {
                self.show_sessions = false;
            } else {
                self.sessions_notice = Some(Notice {
                    text: "Не удалось продолжить сессию: профиль не найден.".into(),
                    error: true,
                });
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
                ui.set_min_size(egui::vec2(820.0, 590.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Массовое развёртывание ключа")
                            .size(18.0)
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
                                .size(15.0)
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
                                .size(15.0)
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
                ui.set_min_size(egui::vec2(900.0, 600.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Подключения и ключи")
                            .size(18.0)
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
                        if ui.add(egui::Button::new("×").frame(false)).clicked() {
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
                                .size(15.0)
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
                                    manager_field(
                                        ui,
                                        "Команды при подключении (on_connect, по одной на строку)",
                                        &palette,
                                        |ui| {
                                            ui.add(
                                                egui::TextEdit::multiline(
                                                    &mut draft.form.on_connect,
                                                )
                                                .desired_rows(2)
                                                .desired_width(f32::INFINITY),
                                            );
                                        },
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
                                            .size(15.0)
                                            .color(palette.text),
                                    );
                                    ui.label(
                                        RichText::new(
                                            "Выполняются локально; доступны переменные BLAZAR_*. Пусто — хук выключен.",
                                        )
                                        .color(palette.muted)
                                        .small(),
                                    );
                                    manager_field(
                                        ui,
                                        "Перед подключением (pre_connect)",
                                        &palette,
                                        |ui| {
                                            ui.add(
                                                egui::TextEdit::multiline(
                                                    &mut draft.form.hooks.pre_connect,
                                                )
                                                .desired_rows(2)
                                                .desired_width(f32::INFINITY),
                                            );
                                        },
                                    );
                                    manager_field(
                                        ui,
                                        "После подключения (post_connect)",
                                        &palette,
                                        |ui| {
                                            ui.add(
                                                egui::TextEdit::multiline(
                                                    &mut draft.form.hooks.post_connect,
                                                )
                                                .desired_rows(2)
                                                .desired_width(f32::INFINITY),
                                            );
                                        },
                                    );
                                    manager_field(
                                        ui,
                                        "Перед отключением (pre_disconnect)",
                                        &palette,
                                        |ui| {
                                            ui.add(
                                                egui::TextEdit::multiline(
                                                    &mut draft.form.hooks.pre_disconnect,
                                                )
                                                .desired_rows(2)
                                                .desired_width(f32::INFINITY),
                                            );
                                        },
                                    );
                                    manager_field(
                                        ui,
                                        "После отключения (post_disconnect)",
                                        &palette,
                                        |ui| {
                                            ui.add(
                                                egui::TextEdit::multiline(
                                                    &mut draft.form.hooks.post_disconnect,
                                                )
                                                .desired_rows(2)
                                                .desired_width(f32::INFINITY),
                                            );
                                        },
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
                                        .size(15.0)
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
                                            .size(15.0)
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
                                        .size(15.0)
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
                                            .size(18.0)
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
                                        .size(15.0)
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
                                        .size(15.0)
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
                                        .size(15.0)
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
                                        .size(15.0)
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
            self.manager_draft = match selection {
                Some(index) => self
                    .cfg
                    .profiles
                    .get(index)
                    .map(|profile| HostDraft::from_profile(index, profile)),
                None => Some(HostDraft::new()),
            };
            self.manager_notice = None;
            self.manager_delete_confirm = false;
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
            match config::save_config(&self.config_dir, &new_cfg) {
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
            self.show_manager = false;
            self.focus_request = self.focused_session;
        }
    }

    fn export_window(&mut self, ctx: &egui::Context, cmds: &mut Vec<Cmd>) {
        if !self.show_export {
            return;
        }
        let mut open = true;
        let mut needs_focus = self.export_needs_focus;
        egui::Window::new("Экспорт доказательств")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(560.0)
            .show(ctx, |ui| {
                ui.label("Каталог для экспорта:");
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.export_dir).desired_width(f32::INFINITY),
                );
                if needs_focus {
                    response.request_focus();
                    needs_focus = false;
                }
                ui.label(
                    RichText::new(format!("В архиве сессий: {}.", self.archive.len()))
                        .weak()
                        .small(),
                );
                ui.add_space(6.0);
                if ui.button("Экспортировать").clicked() {
                    cmds.push(Cmd::Export(self.export_dir.clone()));
                }
                if let Some(status) = &self.export_status {
                    ui.separator();
                    ui.label(status);
                }
            });
        self.show_export = open;
        self.export_needs_focus = needs_focus;
        if !self.show_export {
            self.focus_request = self.focused_session;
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
        let events = self.runtime.events.snapshot();
        match crate::evidence::export_evidence(&dir, &self.archive, &screens, &events) {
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
        let mut combined = String::new();
        for script in &scripts {
            if !combined.is_empty() {
                combined.push_str("; ");
            }
            combined.push_str(&format!(
                "printf '\n[blazar] %s\n' {}; {}",
                keys::shell_quote(&script.name),
                script.command.trim()
            ));
        }
        let mut started = 0usize;
        for name in host_names {
            let Some(mut profile) = self
                .cfg
                .profiles
                .iter()
                .find(|profile| &profile.name == name)
                .cloned()
            else {
                continue;
            };
            let delay = profile
                .on_connect_delay_ms
                .unwrap_or(self.cfg.general.post_connect_delay_ms);
            profile.on_connect = vec![combined.clone()];
            profile.on_connect_delay_ms = Some(delay.max(600));
            let title = format!("Скрипты: {name}");
            if self.create_tab_with_profile(&profile, &title).is_some() {
                started += 1;
                self.runtime.events.push(
                    name,
                    Level::Info,
                    format!(
                        "запуск скриптов: {}",
                        scripts
                            .iter()
                            .map(|script| script.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
        }
        let text = if started == 0 {
            "Не удалось запустить скрипты: хосты не найдены.".to_owned()
        } else {
            format!("Скрипты запущены на {started} хост(ах).")
        };
        self.dashboard_notice = Some(Notice {
            text,
            error: started == 0,
        });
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
                            session.write(&bytes);
                        }
                    }
                } else if let Some(session) = self.sessions.get(&session_id) {
                    session.write(&bytes);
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

    fn apply_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::NewTab(index) => {
                self.create_tab(index);
            }
            Cmd::NewPaneActive(index) => {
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
                    self.close_tab(id);
                }
            }
            Cmd::CloseActivePane => {
                if let Some(session_id) = self.active_session_id() {
                    self.close_session(session_id);
                }
            }
            Cmd::ClosePane(session_id) => self.close_session(session_id),
            Cmd::CloseTab(tab_id) => self.close_tab(tab_id),
            Cmd::SelectTab(tab_id) => self.select_tab(tab_id),
            Cmd::FocusSession(session_id) => {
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
            Cmd::OpenPalette => self.open_palette(),
            Cmd::OpenExport => self.open_export_window(),
            Cmd::OpenManager(tab) => self.open_manager(tab),
            Cmd::OpenDashboard => self.open_dashboard(),
            Cmd::OpenSessions => self.open_sessions(),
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
                self.runtime.ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }

    fn ensure_tabs(&mut self) {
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

fn probe_profile(profile: &Profile) -> ProbeState {
    if profile.kind == ProfileKind::Local {
        return ProbeState::Online { latency_ms: 0 };
    }
    let host = profile.host.trim();
    if host.is_empty() {
        return ProbeState::Offline("не указан хост".into());
    }
    let mut hostname = host.to_owned();
    let mut port = profile.port.unwrap_or(22);
    // Resolve aliases/options from ~/.ssh/config without depending on the shell.
    if let Ok(output) = std::process::Command::new("ssh")
        .args(["-G", host])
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
    let started = Instant::now();
    let addrs = match (hostname.as_str(), port).to_socket_addrs() {
        Ok(addrs) => addrs.collect::<Vec<_>>(),
        Err(err) => return ProbeState::Offline(format!("DNS: {err}")),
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

fn stat_card(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    value: String,
    hint: &str,
    color: egui::Color32,
) {
    egui::Frame::NONE
        .fill(palette.panel)
        .corner_radius(10.0)
        .stroke(egui::Stroke::new(1.0, palette.border))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_height(62.0);
            ui.label(RichText::new(label).small().color(palette.muted));
            ui.label(RichText::new(value).size(24.0).strong().color(color));
            ui.label(RichText::new(hint).small().color(palette.muted));
        });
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
    let header = egui::Frame::NONE
        .fill(palette.panel)
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 22.0),
                EguiLayout::left_to_right(Align::Center),
                |ui| {
                    let running = session.is_running();
                    design::status_dot(
                        ui,
                        if running {
                            palette.success
                        } else {
                            palette.muted
                        },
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
                        .on_hover_text("Перетащите на другую панель, чтобы поменять их местами")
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
                        let close = ui.add(
                            egui::Button::new(RichText::new("×").size(14.0).color(palette.muted))
                                .frame(false)
                                .min_size(egui::vec2(20.0, 20.0)),
                        );
                        if close.on_hover_text("Закрыть панель").clicked() {
                            cmds.push(Cmd::ClosePane(session.id));
                        }
                        let menu = design::icon_button(
                            ui,
                            palette,
                            design::Icon::ChevronDown,
                            false,
                            "Подключить панель к профилю",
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

impl eframe::App for BlazarApp {
    fn on_exit(&mut self) {
        self.save_workspace();
        for session in self.sessions.values() {
            if session.is_screen() {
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
        self.runtime.events.push(
            "окно",
            Level::Info,
            format!("окно закрыто (pid {})", std::process::id()),
        );
        self.save_archive();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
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
        self.status_bar(ui, &mut cmds);
        if self.show_events {
            self.events_panel(ui, &mut cmds);
        }

        let mut focus_request = self.focus_request.take();
        let mut focused_after: Option<u64> = None;
        let mut drag_started: Option<u64> = None;
        let mut drag_state = self.dragging_pane;
        let mut active_layout: Option<(u64, Layout)> = None;
        let input_enabled = !self.any_modal_open();
        let local_idx = self.local_profile_index();
        {
            let sessions = &self.sessions;
            let tabs = &self.tabs;
            let profiles = &self.profiles;
            let theme = &self.theme;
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
                        if show_terminal(
                            &mut child,
                            session,
                            theme,
                            font_size,
                            &mut focus_request,
                            &mut term_actions,
                            input_enabled,
                        ) {
                            focused_after = Some(session_id);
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
        self.dragging_pane = drag_state;
        self.focus_request = focus_request;
        if let Some(id) = focused_after {
            self.focused_session = Some(id);
        }

        self.palette_window(&ctx, &mut cmds);
        self.export_window(&ctx, &mut cmds);
        self.manager_window(&ctx);
        self.sessions_window(&ctx, &mut cmds);
        self.settings_window(&ctx);
        self.dashboard_window(&ctx, &mut cmds);
        self.deploy_window(&ctx);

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
        self.refresh_archive();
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
}
