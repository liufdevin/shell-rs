use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Placement, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, Panel, PanelControl, PanelEvent},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::{
    AutoSerialFiles, CatalogIcon, DownloadSerialFile, NewSavedTerminal, NewTerminalGroup,
    ToggleTool, ToolKind, UploadSerialFile,
};
use crate::assistant::AssistantPanel;
use crate::docker::{Container, DockerObject, DockerPanel, ObjectSummary};
use crate::explorer::ExplorerPanel;
use crate::gpu::GpuPanel;
use crate::history::HistoryPanel;
use crate::host::{ConnectionState, HostId, HostOs, HostStore, SavedTerminalId, SnippetCategoryId};
use crate::i18n::t;
use crate::kubernetes::{KubernetesCommand, KubernetesPanel};
use crate::monitor::{MonitorDetail, MonitorPanel};
use crate::netstat::NetstatPanel;
use crate::processes::{Process, ProcessDetails, ProcessPanel, ProcessSort};
use crate::project::ProjectPanel;
use crate::services::{Service, ServicePanel};
use crate::snippets::SnippetPanel;
use crate::terminal::{ExecTarget, LocalTerminalId, RemoteTerminalId, TerminalView};
use crate::tmux::{TmuxPanel, TmuxTable};

impl ToolKind {
    /// Whether the tool runs commands or SFTP on a channel of its own beside
    /// the terminal, which a terminal a bastion host opened cannot have.
    /// Command snippets only type into the terminal.
    /// AI 助手 runs commands too, but in the terminal itself where nothing
    /// else can: it is offered beside a bastion host's terminal.
    pub fn runs_commands(self) -> bool {
        !matches!(
            self,
            ToolKind::Snippets | ToolKind::Projects | ToolKind::Utilities | ToolKind::Assistant
        )
    }

    /// Whether the tool goes with local terminals rather than remote ones.
    pub fn is_local(self) -> bool {
        matches!(self, ToolKind::Projects | ToolKind::Utilities)
    }

    /// Whether the tool works on a host running `os`. A host not identified
    /// yet gets every tool, and is told if one cannot work there.
    pub fn works_on(self, os: Option<HostOs>) -> bool {
        match self {
            ToolKind::Services
            | ToolKind::Processes
            | ToolKind::Connections
            | ToolKind::Monitor
            | ToolKind::Logs
            | ToolKind::Gpu => os.is_none_or(HostOs::is_linux),
            ToolKind::Snippets
            | ToolKind::Files
            | ToolKind::Projects
            | ToolKind::Utilities
            | ToolKind::Assistant => true,
            // Wherever `sh` runs `docker`, `kubectl` or `tmux`: Linux, and a
            // Mac with Docker Desktop, kubectl or tmux; and bash's history
            // file wherever `sh` reads it.
            ToolKind::Docker | ToolKind::Kubernetes | ToolKind::Tmux | ToolKind::History => {
                os != Some(HostOs::Windows)
            }
        }
    }

    /// The id of the tool's button in the switch.
    fn button_id(self) -> &'static str {
        match self {
            ToolKind::Utilities => "tool-utilities",
            ToolKind::Snippets => "tool-snippets",
            ToolKind::History => "tool-history",
            ToolKind::Files => "tool-files",
            ToolKind::Assistant => "tool-assistant",
            ToolKind::Tmux => "tool-tmux",
            ToolKind::Docker => "tool-docker",
            ToolKind::Kubernetes => "tool-kubernetes",
            ToolKind::Services => "tool-services",
            ToolKind::Processes => "tool-processes",
            ToolKind::Connections => "tool-connections",
            ToolKind::Monitor => "tool-monitor",
            ToolKind::Logs => "tool-logs",
            ToolKind::Gpu => "tool-gpu",
            ToolKind::Projects => "tool-projects",
        }
    }
}

/// The SSH terminal the right sidebar works on, and its host as the
/// terminal took it.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ToolTerminal {
    pub id: RemoteTerminalId,
    pub host: HostId,
    pub name: SharedString,
    /// What the terminal's connections found the host runs.
    pub os: Option<HostOs>,
    /// Nothing runs beside the terminal: a link's, a Telnet host's or a
    /// serial host's.
    pub shell_only: bool,
    pub serial: bool,
    pub ssh: bool,
    pub monitor_settings: crate::host::MonitorSettings,
    pub device_logs: crate::host::DeviceLogSettings,
    /// Runs the tools' commands on the terminal's own connection.
    pub view: WeakEntity<TerminalView>,
}

/// The terminal the right sidebar goes with: an SSH terminal, whose tools
/// work on its host, or a local terminal, which has 项目 alone.
#[derive(Clone, PartialEq)]
pub enum SidebarTarget {
    Remote(ToolTerminal),
    Local(LocalTerminalId),
}

/// The right dock's one panel: the tool the switch at the window's edge
/// picked, working on the terminal in front. It is there only while one
/// is; the workspace hides it, switch and all, with any other tab.
///
/// One panel showing either tool, like the left dock's `Sidebar`, rather
/// than a panel per tool swapped in the dock: swapping takes the displaced
/// panel out of the dock and the focus with it, and two panels in one tab
/// group always draw a tab bar.
///
/// Each tool is a feature module's entity held here, alive while hidden so
/// it keeps its state, told which terminal is in front and whether it is on
/// screen.
pub struct ToolSidebar {
    store: Entity<HostStore>,
    monitor_connector: Option<std::sync::Arc<dyn crate::monitor::MonitorConnector>>,
    utilities: Entity<crate::utilities::UtilitiesPanel>,
    tool: ToolKind,
    /// The terminal in front; `None` while the sidebar is hidden for
    /// another kind of tab.
    target: Option<SidebarTarget>,
    /// Whether the right dock is open.
    shown: bool,
    status_system_info: bool,
    serial_transfer_status: Option<(RemoteTerminalId, u64, SharedString)>,
    serial_checks: HashSet<(RemoteTerminalId, u64)>,
    monitor: Entity<MonitorPanel>,
    logs: Entity<crate::device_logs::DeviceLogPanel>,
    snippets: Entity<SnippetPanel>,
    history: Entity<HistoryPanel>,
    /// The terminal in front's 文件, which the workspace owns: one per
    /// terminal, made the first time it is shown.
    files: Option<Entity<ExplorerPanel>>,
    files_observer: Option<Subscription>,
    tmux: Entity<TmuxPanel>,
    docker: Entity<DockerPanel>,
    /// Created only when Kubernetes is first selected; unused terminals
    /// do not allocate its inputs, subscriptions or query state.
    kubernetes: Option<Entity<KubernetesPanel>>,
    services: Entity<ServicePanel>,
    processes: Entity<ProcessPanel>,
    netstat: Entity<NetstatPanel>,
    dispatch: FocusHandle,
    gpu: Entity<GpuPanel>,
    projects: Entity<ProjectPanel>,
    /// AI 助手, which the workspace makes: its handlers reach it there.
    assistant: Entity<AssistantPanel>,
    focus_handle: FocusHandle,
    terminal_observer: Option<Subscription>,
    serial_route_target: Option<(RemoteTerminalId, ToolKind)>,
    serial_route_task: Option<Task<()>>,
}

impl ToolSidebar {
    /// `dispatch` is the workspace's focus handle, which the tools' buttons
    /// dispatch on.
    pub fn new(
        store: Entity<HostStore>,
        settings: Entity<crate::settings::SettingsStore>,
        assistant: Entity<AssistantPanel>,
        dispatch: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            store: store.clone(),
            monitor_connector: None,
            utilities: cx.new(|_| crate::utilities::UtilitiesPanel::new()),
            assistant,
            tool: ToolKind::default(),
            target: None,
            shown: false,
            status_system_info: false,
            serial_transfer_status: None,
            serial_checks: HashSet::new(),
            monitor: cx.new(|cx| MonitorPanel::new(dispatch.clone(), store.clone(), cx)),
            logs: cx.new(|cx| {
                crate::device_logs::DeviceLogPanel::new(
                    dispatch.clone(),
                    store.clone(),
                    settings,
                    window,
                    cx,
                )
            }),
            projects: cx.new(|cx| ProjectPanel::new(store.clone(), dispatch.clone(), cx)),
            snippets: cx.new(|cx| SnippetPanel::new(store, dispatch.clone(), window, cx)),
            history: cx.new(|cx| HistoryPanel::new(dispatch.clone(), window, cx)),
            files: None,
            files_observer: None,
            tmux: cx.new(|_| TmuxPanel::new(dispatch.clone())),
            docker: cx.new(|_| DockerPanel::new(dispatch.clone())),
            kubernetes: None,
            services: cx.new(|cx| ServicePanel::new(dispatch.clone(), window, cx)),
            processes: cx.new(|cx| ProcessPanel::new(dispatch.clone(), window, cx)),
            netstat: cx.new(|cx| NetstatPanel::new(dispatch.clone(), window, cx)),
            gpu: cx.new(|cx| GpuPanel::new(dispatch.clone(), cx)),
            dispatch,
            focus_handle: cx.focus_handle(),
            terminal_observer: None,
            serial_route_target: None,
            serial_route_task: None,
        }
    }

    pub fn tool(&self) -> ToolKind {
        self.tool
    }

    pub(super) fn monitor(&self) -> Entity<MonitorPanel> {
        self.monitor.clone()
    }

    pub(super) fn monitor_status(
        &self,
        terminal: RemoteTerminalId,
        cx: &App,
    ) -> Option<crate::monitor::MonitorStatus> {
        if !self.status_system_info || self.remote()?.id != terminal {
            return None;
        }
        self.monitor.read(cx).status(cx)
    }

    pub fn set_utilities_target(
        &mut self,
        view: Option<WeakEntity<TerminalView>>,
        cx: &mut Context<Self>,
    ) {
        self.utilities
            .update(cx, |utilities, cx| utilities.set_target(view, cx));
    }
    pub fn utilities_target(&self, cx: &App) -> Option<Entity<TerminalView>> {
        self.utilities.read(cx).target()
    }

    pub fn set_monitor_connector(
        &mut self,
        connector: std::sync::Arc<dyn crate::monitor::MonitorConnector>,
        cx: &mut Context<Self>,
    ) {
        self.monitor_connector = Some(connector.clone());
        self.logs
            .update(cx, |logs, cx| logs.set_connector(connector.clone(), cx));
        self.monitor
            .update(cx, |monitor, cx| monitor.set_connector(connector, cx));
    }

    pub fn monitor_connector(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::monitor::MonitorConnector>> {
        self.monitor_connector.clone()
    }

    pub fn assistant(&self) -> &Entity<AssistantPanel> {
        &self.assistant
    }

    pub fn disable_kubernetes(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.kubernetes.take() {
            panel.update(cx, |panel, cx| panel.set_target(None, false, cx));
            cx.notify();
        }
    }

    pub fn device_log_command(
        &mut self,
        command: &crate::device_logs::DeviceLogCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.logs
            .update(cx, |logs, cx| logs.command(command, window, cx));
    }

    pub(super) fn set_log_split(&mut self, split: bool, cx: &mut Context<Self>) {
        self.logs.update(cx, |logs, cx| logs.set_split(split, cx));
    }

    pub fn forget_log_terminal(&mut self, terminal: RemoteTerminalId, cx: &mut Context<Self>) {
        self.logs.update(cx, |logs, cx| logs.forget(terminal, cx));
    }

    pub fn kubernetes_command(
        &mut self,
        command: &KubernetesCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = &self.kubernetes {
            panel.update(cx, |panel, cx| panel.command(command, window, cx));
        }
    }

    /// Work on the terminal now in front, and say whether the dock is
    /// open: a tool reads the host only while it is on screen.
    pub fn set_target(
        &mut self,
        target: Option<SidebarTarget>,
        shown: bool,
        status_system_info: bool,
        cx: &mut Context<Self>,
    ) {
        if self.target != target
            || self.shown != shown
            || self.status_system_info != status_system_info
        {
            self.terminal_observer = match &target {
                Some(SidebarTarget::Remote(terminal)) => {
                    let serial = terminal.serial && !terminal.shell_only;
                    terminal.view.upgrade().map(|view| {
                        let mut generation = Some(view.read(cx).generation(cx));
                        cx.observe(&view, move |this, view, cx| {
                            if serial {
                                let view = view.read(cx);
                                if view.lifecycle(cx) != crate::terminal::TerminalLifecycle::Running
                                {
                                    generation = None;
                                } else if generation != Some(view.generation(cx)) {
                                    generation = Some(view.generation(cx));
                                    this.retry_serial_tools(cx);
                                }
                            }
                            cx.notify();
                        })
                    })
                }
                _ => None,
            };
            self.target = target;
            self.shown = shown;
            self.status_system_info = status_system_info;
            self.sync_tools(cx);
            cx.notify();
        }
    }

    /// The SSH terminal in front, when that is what the sidebar goes with.
    fn remote(&self) -> Option<&ToolTerminal> {
        match &self.target {
            Some(SidebarTarget::Remote(terminal)) => Some(terminal),
            _ => None,
        }
    }

    /// Which of 项目's terminals have their tab open, and which is in
    /// front.
    pub fn set_open_terminals(
        &mut self,
        open: HashSet<SavedTerminalId>,
        front: Option<SavedTerminalId>,
        cx: &mut Context<Self>,
    ) {
        self.projects
            .update(cx, |projects, cx| projects.set_open(open, front, cx));
    }

    /// The title the shell of one of 项目's open terminals gives it now.
    pub fn set_terminal_title(
        &mut self,
        id: SavedTerminalId,
        title: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.projects
            .update(cx, |projects, cx| projects.set_title(id, title, cx));
    }

    pub fn toggle_monitor_detail(&mut self, detail: MonitorDetail, cx: &mut Context<Self>) {
        self.monitor
            .update(cx, |monitor, cx| monitor.toggle(detail, cx));
    }

    pub fn toggle_monitor_channel(
        &mut self,
        terminal: RemoteTerminalId,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        self.monitor
            .update(cx, |monitor, cx| monitor.toggle_channel(terminal, name, cx));
    }

    /// 网络连接's 刷新.
    pub fn refresh_connections(&mut self, cx: &mut Context<Self>) {
        self.retry_serial_channel(cx);
        self.netstat.update(cx, |netstat, cx| netstat.refresh(cx));
    }

    fn retry_serial_channel(&self, cx: &App) {
        if let Some(view) = self
            .remote()
            .filter(|terminal| terminal.serial)
            .and_then(|terminal| terminal.view.upgrade())
        {
            view.read(cx).retry_serial_services(cx);
        }
    }

    pub(super) fn retry_serial_tools(&mut self, cx: &mut Context<Self>) {
        match self.tool {
            ToolKind::Services => self.refresh_services(cx),
            ToolKind::Processes => self.refresh_processes(cx),
            ToolKind::Connections => self.refresh_connections(cx),
            ToolKind::Monitor => {
                self.retry_serial_channel(cx);
                self.monitor.update(cx, |panel, cx| panel.refresh(cx));
            }
            _ => self.retry_serial_channel(cx),
        }
        cx.notify();
    }

    /// Fold a category of 命令片段 away, or unfold it.
    pub fn toggle_snippet_category(
        &mut self,
        id: Option<SnippetCategoryId>,
        cx: &mut Context<Self>,
    ) {
        self.snippets
            .update(cx, |snippets, cx| snippets.toggle_category(id, cx));
    }

    /// 历史命令's 刷新.
    pub fn refresh_history(&mut self, cx: &mut Context<Self>) {
        self.history.update(cx, |history, cx| history.refresh(cx));
    }

    /// tmux's 刷新, and after a command.
    pub fn refresh_tmux(&mut self, cx: &mut Context<Self>) {
        self.tmux.update(cx, |tmux, cx| tmux.refresh(cx));
    }

    /// Read tmux again a moment after a command was typed into the
    /// terminal.
    pub fn refresh_tmux_soon(&mut self, cx: &mut Context<Self>) {
        self.tmux.update(cx, |tmux, cx| tmux.refresh_soon(cx));
    }

    /// The tmux sessions of the host in front, as tmux last showed them.
    pub fn tmux_table(&self, cx: &App) -> Option<Rc<TmuxTable>> {
        self.tmux.read(cx).table()
    }

    /// Docker's 刷新, and after a command.
    pub fn refresh_docker(&mut self, cx: &mut Context<Self>) {
        self.docker.update(cx, |docker, cx| docker.refresh(cx));
    }

    /// Fold a compose project away, or unfold it.
    pub fn toggle_docker_project(&mut self, name: &str, cx: &mut Context<Self>) {
        self.docker
            .update(cx, |docker, cx| docker.toggle_project(name, cx));
    }

    /// A container of the host in front, as Docker last showed it.
    pub fn container(&self, id: &str, cx: &App) -> Option<Container> {
        self.docker.read(cx).container(id)
    }

    /// A volume, an image or a network of the host in front, as Docker
    /// last showed it.
    pub fn docker_summary(
        &self,
        object: DockerObject,
        id: &str,
        cx: &App,
    ) -> Option<ObjectSummary> {
        self.docker.read(cx).summary_of(object, id)
    }

    /// 系统服务's 刷新, and after a command.
    pub fn refresh_services(&mut self, cx: &mut Context<Self>) {
        self.retry_serial_channel(cx);
        self.services
            .update(cx, |services, cx| services.refresh(cx));
    }

    /// A service of the host in front, as 系统服务 last showed it.
    pub fn service(&self, name: &str, cx: &App) -> Option<Service> {
        self.services.read(cx).service(name)
    }

    /// 进程管理's 刷新.
    pub fn refresh_processes(&mut self, cx: &mut Context<Self>) {
        self.retry_serial_channel(cx);
        self.processes
            .update(cx, |processes, cx| processes.refresh(cx));
    }

    /// Read the processes again in a moment, once one was told to end:
    /// those of 进程管理, or of GPU/NPU when it is the one showing.
    pub fn refresh_processes_soon(&mut self, cx: &mut Context<Self>) {
        if self.tool == ToolKind::Gpu {
            self.gpu.update(cx, |gpu, cx| gpu.refresh_soon(cx));
        } else {
            self.processes
                .update(cx, |processes, cx| processes.refresh_soon(cx));
        }
    }

    /// GPU/NPU's 刷新.
    pub fn refresh_gpu(&mut self, cx: &mut Context<Self>) {
        self.gpu.update(cx, |gpu, cx| gpu.refresh(cx));
    }

    /// Unfold a device of GPU/NPU, or fold it away.
    pub fn toggle_gpu_device(&mut self, key: &str, cx: &mut Context<Self>) {
        self.gpu.update(cx, |gpu, cx| gpu.toggle(key, cx));
    }

    /// GPU/NPU's 全部展开 and 全部收起.
    pub fn toggle_all_gpu_devices(&mut self, cx: &mut Context<Self>) {
        self.gpu.update(cx, |gpu, cx| gpu.toggle_all(cx));
    }

    /// 进程管理's sort buttons.
    pub fn sort_processes(&mut self, by: ProcessSort, cx: &mut Context<Self>) {
        self.processes
            .update(cx, |processes, cx| processes.sort(by, cx));
    }

    /// A process of the host in front, as 进程管理 last showed it.
    pub fn process(&self, pid: u32, cx: &App) -> Option<Process> {
        self.processes.read(cx).process(pid)
    }

    /// The name and owner of a process of the host in front, for the
    /// question before ending it: as the tool showing listed it, 进程管理
    /// or GPU/NPU.
    pub fn process_label(&self, pid: u32, cx: &App) -> Option<(String, Option<String>)> {
        if self.tool == ToolKind::Gpu {
            return self.gpu.read(cx).process(pid);
        }
        let process = self.process(pid, cx)?;
        Some((process.name, process.user))
    }

    /// The same with its family, for its details.
    pub fn process_details(&self, pid: u32, cx: &App) -> Option<ProcessDetails> {
        self.processes.read(cx).details(pid)
    }

    /// Point each tool at the SSH terminal, running only the one on screen;
    /// at none beside a local terminal.
    fn sync_tools(&mut self, cx: &mut Context<Self>) {
        if let (Some(connector), Some(terminal)) = (
            self.monitor_connector.clone(),
            self.remote()
                .filter(|terminal| terminal.serial && !terminal.shell_only)
                .cloned(),
        ) && let Some(view) = terminal.view.upgrade()
        {
            let candidates = self
                .store
                .read(cx)
                .hosts()
                .iter()
                .filter(|host| host.is_ssh())
                .filter_map(|host| {
                    self.store
                        .read(cx)
                        .login(host.id)
                        .map(|login| (host.public_id.as_str().to_owned(), login))
                })
                .collect();
            view.update(cx, |view, cx| {
                view.configure_serial_services(connector, terminal.monitor_settings, candidates, cx)
            });
        }
        let serial_target = self
            .remote()
            .filter(|terminal| {
                terminal.serial && !terminal.shell_only && self.shown && self.tool.runs_commands()
            })
            .map(|terminal| (terminal.id, self.tool));
        if self.serial_route_target != serial_target {
            self.serial_route_target = serial_target;
            self.serial_route_task = None;
            if serial_target.is_some() {
                self.retry_serial_channel(cx);
                if let Some(view) = self.remote().map(|terminal| terminal.view.clone()) {
                    // Read worker snapshots on the UI executor. The worker must
                    // never wake GPUI directly, even while a countdown changes.
                    self.serial_route_task = Some(cx.spawn(async move |this, cx| {
                        let mut previous = None;
                        loop {
                            let Ok(problem) =
                                view.read_with(cx, |view, cx| view.serial_service_problem(cx))
                            else {
                                break;
                            };
                            if previous != problem {
                                previous = problem;
                                if this.update(cx, |_, cx| cx.notify()).is_err() {
                                    break;
                                }
                            }
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(500))
                                .await;
                        }
                    }));
                }
            }
        }
        let target = self.remote().map(|terminal| ExecTarget {
            terminal: terminal.id,
            view: terminal.view.clone(),
        });
        let showing = |tool| self.shown && self.tool == tool;
        let assistant = showing(ToolKind::Assistant);
        let remote = self.remote().cloned();
        self.assistant
            .update(cx, |panel, cx| panel.set_target(remote, assistant, cx));
        let kubernetes = showing(ToolKind::Kubernetes);
        if let Some(panel) = &self.kubernetes {
            panel.update(cx, |panel, cx| {
                panel.set_target(target.clone(), kubernetes, cx)
            });
        }
        let (monitor, netstat, processes, services, docker, history, gpu, tmux) = (
            showing(ToolKind::Monitor),
            showing(ToolKind::Connections),
            showing(ToolKind::Processes),
            showing(ToolKind::Services),
            showing(ToolKind::Docker),
            showing(ToolKind::History),
            showing(ToolKind::Gpu),
            showing(ToolKind::Tmux),
        );
        self.history.update(cx, |panel, cx| {
            panel.set_target(target.clone(), history, cx)
        });
        self.tmux
            .update(cx, |panel, cx| panel.set_target(target.clone(), tmux, cx));
        self.docker
            .update(cx, |panel, cx| panel.set_target(target.clone(), docker, cx));
        self.services.update(cx, |panel, cx| {
            panel.set_target(target.clone(), services, cx)
        });
        let serial = self
            .remote()
            .filter(|terminal| terminal.serial)
            .map(|terminal| (terminal.host, terminal.monitor_settings.clone()));
        let native_ssh = self.remote().is_some_and(|terminal| terminal.ssh);
        let monitor = monitor
            || (self.status_system_info
                && native_ssh
                && self.remote().is_some_and(|terminal| {
                    !terminal.shell_only && terminal.os.is_none_or(HostOs::is_linux)
                }));
        let activity = if showing(ToolKind::Monitor) {
            crate::monitor::MonitorActivity::Sidebar
        } else if monitor {
            crate::monitor::MonitorActivity::StatusBar
        } else {
            crate::monitor::MonitorActivity::Inactive
        };
        let log_target = self
            .remote()
            .filter(|terminal| terminal.device_logs.enabled)
            .map(|terminal| {
                crate::device_logs::LogTarget::new(
                    ExecTarget {
                        terminal: terminal.id,
                        view: terminal.view.clone(),
                    },
                    terminal.host,
                    terminal.device_logs.clone(),
                    terminal.serial.then(|| terminal.monitor_settings.clone()),
                )
            });
        let logs = showing(ToolKind::Logs);
        self.logs
            .update(cx, |panel, cx| panel.set_target(log_target, logs, cx));
        self.monitor.update(cx, |panel, cx| {
            panel.set_target(target.clone(), serial, native_ssh, activity, cx)
        });
        self.processes.update(cx, |panel, cx| {
            panel.set_target(target.clone(), processes, cx)
        });
        self.gpu
            .update(cx, |panel, cx| panel.set_target(target.clone(), gpu, cx));
        self.netstat
            .update(cx, |panel, cx| panel.set_target(target, netstat, cx));
    }

    /// Show another terminal's 文件, or none. A focus inside the one going
    /// away moves to the sidebar itself, as on `show`.
    pub fn set_files(
        &mut self,
        files: Option<Entity<ExplorerPanel>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.files == files {
            return;
        }
        if self.focus_handle.contains_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
        }
        self.files_observer = files
            .as_ref()
            .map(|files| cx.observe(files, |_, _, cx| cx.notify()));
        self.files = files;
        cx.notify();
    }

    /// Show another tool. A focus inside the one going away moves to the
    /// sidebar itself: left on an element no longer drawn, it would take
    /// every window-level shortcut's dispatch path with it.
    pub fn show(&mut self, tool: ToolKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.tool == tool && (tool != ToolKind::Kubernetes || self.kubernetes.is_some()) {
            return;
        }
        if self.focus_handle.contains_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
        }
        self.tool = tool;
        if tool == ToolKind::Kubernetes && self.kubernetes.is_none() {
            self.kubernetes =
                Some(cx.new(|cx| KubernetesPanel::new(self.dispatch.clone(), window, cx)));
        }
        self.sync_tools(cx);
        cx.notify();
    }
}

impl EventEmitter<PanelEvent> for ToolSidebar {}

impl Focusable for ToolSidebar {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for ToolSidebar {
    fn panel_name(&self) -> &'static str {
        "ToolSidebar"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }

    fn zoomable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for ToolSidebar {
    /// The tool, and the host it works on: with the center split, more than
    /// one SSH terminal may show.
    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let host = self.remote().map(|terminal| terminal.name.clone());
        let muted = cx.theme().muted_foreground;
        h_flex()
            .id("tool-sidebar-title")
            .test_support()
            .min_w_0()
            .gap_1()
            .child(self.tool.icon().small())
            .child(div().flex_shrink_0().child(self.tool.label()))
            .when_some(host, |title, host| {
                title
                    .aria_label(format!("{} · {host}", self.tool.label()))
                    .child(div().flex_shrink_0().text_color(muted).child("·"))
                    .child(
                        div()
                            .id("tool-sidebar-host")
                            .test_support()
                            .aria_label(host.clone())
                            .min_w_0()
                            .truncate()
                            .text_color(muted)
                            .child(host),
                    )
            })
    }

    /// 项目's 新建 buttons, beside the 「…」 menu as the host list's are.
    fn toolbar_buttons(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<Vec<Button>> {
        if self.tool != ToolKind::Projects || self.target.is_none() {
            return None;
        }
        let (terminal, group) = (self.dispatch.clone(), self.dispatch.clone());
        Some(vec![
            Button::new("new-project-terminal")
                .icon(IconName::Plus)
                .tooltip(t!("project.menu.new_terminal"))
                .on_click(move |_, window, cx| {
                    terminal.dispatch_action(&NewSavedTerminal(None), window, cx)
                }),
            Button::new("new-terminal-group")
                .icon(Icon::new(CatalogIcon::FolderPlus))
                .tooltip(t!("project.menu.new_group"))
                .on_click(move |_, window, cx| {
                    group.dispatch_action(&NewTerminalGroup, window, cx)
                }),
        ])
    }

    fn zoom_control(&self, _: &App) -> Option<PanelControl> {
        None
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}

impl Render for ToolSidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let deploy_terminal = self
            .remote()
            .filter(|terminal| terminal.serial && !terminal.shell_only)
            .map(|terminal| terminal.id);
        let serial_controls = serial_transfer_controls_visible(
            self.remote().is_some_and(|terminal| terminal.serial),
            self.files
                .as_ref()
                .map(|files| files.read(cx).connection_state()),
        );
        // Named after the terminal it works on.
        let id: ElementId = match &self.target {
            Some(SidebarTarget::Local(id)) => ("tool-sidebar-local", id.0).into(),
            Some(SidebarTarget::Remote(terminal)) => ("tool-sidebar", terminal.id.0).into(),
            None => ("tool-sidebar", 0_u64).into(),
        };
        let problem = self
            .serial_route_target
            .and_then(|_| self.remote())
            .and_then(|terminal| terminal.view.upgrade())
            .and_then(|view| view.read(cx).serial_service_problem(cx));
        let retry = self.dispatch.clone();
        v_flex()
            .id(id)
            .test_support()
            .aria_label(self.tool.label())
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            .when_some(problem, |sidebar, (message, detail)| {
                sidebar.child(
                    v_flex()
                        .id("serial-tool-retry")
                        .test_support()
                        .flex_shrink_0()
                        .p_3()
                        .gap_2()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .id("serial-tool-retry-status")
                                .test_support()
                                .role(Role::Status)
                                .aria_label(message.clone())
                                .text_sm()
                                .text_color(cx.theme().warning)
                                .child(message),
                        )
                        .child(
                            div()
                                .id("serial-tool-retry-detail")
                                .test_support()
                                .aria_label(detail.clone())
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(detail),
                        )
                        .child(
                            Button::new("serial-tool-retry-now")
                                .small()
                                .label(t!("monitor.route.retry_manual"))
                                .on_click(move |_, window, cx| {
                                    retry.dispatch_action(
                                        &crate::app::RetrySerialTools,
                                        window,
                                        cx,
                                    );
                                }),
                        ),
                )
            })
            .when(self.target.is_some(), |sidebar| {
                let panel = match self.tool {
                    ToolKind::Utilities => self.utilities.clone().into_any_element(),
                    ToolKind::Snippets => v_flex()
                        .size_full()
                        .when_some(
                            self.remote().and_then(|terminal| {
                                terminal.view.upgrade().map(|view| (terminal.id, view))
                            }),
                            |panel, (terminal, view)| {
                                panel.child(crate::snippets::command_group_controls(
                                    terminal,
                                    view.read(cx),
                                    self.dispatch.clone(),
                                    cx,
                                ))
                            },
                        )
                        .child(div().flex_1().min_h_0().child(self.snippets.clone()))
                        .into_any_element(),
                    ToolKind::History => self.history.clone().into_any_element(),
                    ToolKind::Files if serial_controls || deploy_terminal.is_some() => v_flex()
                        .size_full()
                        .when(serial_controls, |view| view.child(self.serial_files(cx)))
                        .when_some(deploy_terminal, |view, id| {
                            let dispatch = self.dispatch.clone();
                            view.child(
                                v_flex()
                                    .px_3()
                                    .pb_3()
                                    .when(!serial_controls, |row| row.pt_3())
                                    .child(
                                        Button::new("serial-files-deploy")
                                            .small()
                                            .label(t!("deploy.open"))
                                            .on_click(move |_, window, cx| {
                                                dispatch.dispatch_action(
                                                    &crate::app::DeploySerialProgram(id),
                                                    window,
                                                    cx,
                                                )
                                            }),
                                    ),
                            )
                        })
                        .when_some(self.files.clone(), |view, files| {
                            view.child(div().flex_1().min_h_0().child(files))
                        })
                        .into_any_element(),
                    ToolKind::Files => match &self.files {
                        Some(files) => files.clone().into_any_element(),
                        None => Empty.into_any_element(),
                    },
                    ToolKind::Assistant => self.assistant.clone().into_any_element(),
                    ToolKind::Tmux => self.tmux.clone().into_any_element(),
                    ToolKind::Docker => self.docker.clone().into_any_element(),
                    ToolKind::Kubernetes => self.kubernetes.as_ref().map_or_else(
                        || div().into_any_element(),
                        |panel| panel.clone().into_any_element(),
                    ),
                    ToolKind::Services => self.services.clone().into_any_element(),
                    ToolKind::Processes => self.processes.clone().into_any_element(),
                    ToolKind::Connections => self.netstat.clone().into_any_element(),
                    ToolKind::Monitor => self.monitor.clone().into_any_element(),
                    ToolKind::Logs => self.logs.clone().into_any_element(),
                    ToolKind::Gpu => self.gpu.clone().into_any_element(),
                    ToolKind::Projects => self.projects.clone().into_any_element(),
                };
                sidebar.child(div().flex_1().min_h_0().child(panel))
            })
    }
}

fn serial_transfer_controls_visible(serial: bool, state: Option<ConnectionState>) -> bool {
    serial && state != Some(ConnectionState::Connected)
}

impl ToolSidebar {
    pub fn serial_probe_needed(&self, id: RemoteTerminalId, generation: u64) -> bool {
        !self.serial_checks.contains(&(id, generation))
            && self
                .serial_transfer_status
                .as_ref()
                .is_none_or(|(owner, current, _)| *owner != id || *current != generation)
    }

    pub fn begin_serial_check(
        &mut self,
        id: RemoteTerminalId,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.serial_checks.insert((id, generation)) {
            return false;
        }
        self.serial_transfer_status = Some((id, generation, t!("serial.files.checking")));
        cx.notify();
        true
    }

    pub fn finish_serial_check(
        &mut self,
        id: RemoteTerminalId,
        generation: u64,
        status: SharedString,
        cx: &mut Context<Self>,
    ) {
        self.serial_checks.remove(&(id, generation));
        if self
            .serial_transfer_status
            .as_ref()
            .is_none_or(|(owner, current, _)| *owner != id || *current <= generation)
        {
            self.serial_transfer_status = Some((id, generation, status));
        }
        cx.notify();
    }

    fn serial_files(&self, cx: &App) -> impl IntoElement + use<> {
        let terminal = self
            .remote()
            .filter(|terminal| terminal.serial)
            .map(|terminal| terminal.id);
        let status = terminal
            .and_then(|id| {
                self.serial_transfer_status
                    .as_ref()
                    .filter(|(owner, generation, _)| {
                        *owner == id
                            && self
                                .remote()
                                .and_then(|terminal| terminal.view.upgrade())
                                .is_some_and(|view| view.read(cx).generation(cx) == *generation)
                    })
                    .map(|(_, _, status)| status.clone())
            })
            .unwrap_or_else(|| t!("serial.files.description"));
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        v_flex()
            .id("serial-files")
            .test_support()
            .p_3()
            .gap_3()
            .child(
                v_flex()
                    .w_full()
                    .p_3()
                    .gap_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.group_box)
                    .child(
                        h_flex()
                            .items_start()
                            .gap_2()
                            .child(
                                Icon::new(CatalogIcon::FolderTree)
                                    .small()
                                    .mt_0p5()
                                    .flex_shrink_0()
                                    .text_color(muted),
                            )
                            .child(div().flex_1().min_w_0().text_sm().child(status)),
                    )
                    .when_some(terminal, |view, id| {
                        let dispatch = self.dispatch.clone();
                        let adb = self.dispatch.clone();
                        view.child(
                            v_flex()
                                .w_full()
                                .gap_2()
                                .child(
                                    Button::new("serial-files-auto")
                                        .primary()
                                        .h_8()
                                        .w_full()
                                        .icon(CatalogIcon::RefreshCw)
                                        .label(t!("serial.files.auto"))
                                        .on_click(move |_, window, cx| {
                                            dispatch.dispatch_action(
                                                &AutoSerialFiles(id),
                                                window,
                                                cx,
                                            )
                                        }),
                                )
                                .child(
                                    Button::new("serial-files-adb")
                                        .outline()
                                        .h_8()
                                        .w_full()
                                        .icon(CatalogIcon::Smartphone)
                                        .label(t!("adb.choose"))
                                        .on_click(move |_, window, cx| {
                                            adb.dispatch_action(
                                                &crate::app::ChooseAdbDevice(id),
                                                window,
                                                cx,
                                            )
                                        }),
                                ),
                        )
                    }),
            )
            .when_some(terminal, |view, id| {
                let upload = self.dispatch.clone();
                let download = self.dispatch.clone();
                view.child(
                    v_flex()
                        .w_full()
                        .p_3()
                        .gap_2p5()
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.group_box)
                        .child(
                            div()
                                .w_full()
                                .grid()
                                .grid_cols(2)
                                .gap_2()
                                .child(
                                    Button::new("serial-files-upload")
                                        .outline()
                                        .h_8()
                                        .w_full()
                                        .icon(CatalogIcon::Upload)
                                        .label(t!("serial.files.upload"))
                                        .on_click(move |_, window, cx| {
                                            upload.dispatch_action(
                                                &UploadSerialFile(id),
                                                window,
                                                cx,
                                            )
                                        }),
                                )
                                .child(
                                    Button::new("serial-files-download")
                                        .outline()
                                        .h_8()
                                        .w_full()
                                        .icon(CatalogIcon::Download)
                                        .label(t!("serial.files.download"))
                                        .on_click(move |_, window, cx| {
                                            download.dispatch_action(
                                                &DownloadSerialFile(id),
                                                window,
                                                cx,
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted)
                                .child(t!("serial.files.requirements")),
                        ),
                )
            })
            .when(terminal.is_none(), |view| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(t!("serial.files.requirements")),
                )
            })
    }
}

/// The switch at the window's right edge: a button per tool `offered` for
/// the terminal in front, the one the sidebar is showing marked, none while it
/// is hidden.
///
/// The workspace draws it beside the dock area rather than in the right
/// dock, which goes off screen whole when it is hidden. The buttons do not
/// take the focus, so the terminal keeps the keyboard, and dispatch on
/// `target`, the workspace's focus handle, so they work whatever is focused.
pub fn render_tool_switch(
    showing: Option<ToolKind>,
    offered: &[ToolKind],
    target: &FocusHandle,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .id("tool-switch")
        .test_support()
        .flex_shrink_0()
        .items_center()
        .h_full()
        .px_1p5()
        .py_2()
        .gap_1p5()
        .bg(theme.sidebar)
        .border_l_1()
        .border_color(theme.sidebar_border)
        .children(offered.iter().map(|&tool| {
            let target = target.clone();
            let active = showing == Some(tool);
            Button::new(tool.button_id())
                .ghost()
                .size_8()
                .rounded(theme.radius)
                .icon(tool.icon())
                .selected(active)
                // A switch: assistive technology hears it as pressed.
                .toggled(active)
                .when(active, |button| {
                    button
                        .bg(theme.primary.opacity(0.14))
                        .text_color(theme.primary)
                        .border_1()
                        .border_color(theme.primary.opacity(0.35))
                })
                .tooltip(tool.label())
                // Toward the window, not off its edge.
                .tooltip_placement(Placement::Left)
                .accessibility_label(tool.label())
                .on_click(move |_, window, cx| {
                    target.dispatch_action(&ToggleTool(tool), window, cx)
                })
        }))
}

#[cfg(test)]
mod serial_files_tests {
    use super::serial_transfer_controls_visible;
    use crate::host::ConnectionState;

    #[test]
    fn a_connected_network_shows_only_files_and_a_disconnect_restores_serial_controls() {
        assert!(serial_transfer_controls_visible(true, None));
        assert!(serial_transfer_controls_visible(
            true,
            Some(ConnectionState::Connecting)
        ));
        assert!(!serial_transfer_controls_visible(
            true,
            Some(ConnectionState::Connected)
        ));
        assert!(serial_transfer_controls_visible(
            true,
            Some(ConnectionState::Disconnected)
        ));
        assert!(!serial_transfer_controls_visible(
            false,
            Some(ConnectionState::Disconnected)
        ));
    }
}
