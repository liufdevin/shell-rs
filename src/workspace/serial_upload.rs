use super::Workspace;
use crate::{
    adb::{AdbConnection, BoardIdentity},
    app::{
        CancelBoardProbe, CenterTab, ExplorerAction, ExplorerCommand, SelectBoardChannel, ToolKind,
    },
    explorer::{ExplorerId, TransferJob, format_size},
    host::{ConnectionState, HostLogin, MonitorChannel, MonitorSettings},
    i18n::t,
    monitor::MonitorConnector,
    serial::files::network_candidates,
    terminal::{ExecResult, RemoteTerminalId, TerminalLifecycle, TerminalPanel, TerminalView},
};
use gpui_kit::component::{
    Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogButtonProps,
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    tooltip::Tooltip,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const PROBE_LIMIT: Duration = Duration::from_secs(8);
const CONNECT_LIMIT: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_millis(50);

#[derive(Default)]
struct BoardInfo {
    identity: BoardIdentity,
    directory: Option<String>,
    description: String,
    address: Option<String>,
}

impl BoardInfo {
    fn read(output: &str) -> Self {
        let (identity, tail) = output
            .split_once("@@shelllf_drop_dir\n")
            .unwrap_or((output, ""));
        let directory = tail
            .strip_suffix("@@end_dir\n")
            .unwrap_or(tail)
            .strip_suffix('\n')
            .filter(|path| {
                path.starts_with('/')
                    && !path.chars().any(char::is_control)
                    && !path.contains('\u{fffd}')
            })
            .map(str::to_owned);
        let description = ["@@model\n", "@@chip\n", "@@os\n"]
            .into_iter()
            .filter_map(|marker| {
                let line = identity
                    .split_once(marker)?
                    .1
                    .lines()
                    .next()?
                    .trim()
                    .trim_matches('"');
                (!line.is_empty() && !line.starts_with("@@") && !line.chars().any(char::is_control))
                    .then(|| line.chars().take(96).collect::<String>())
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let network = identity
            .split_once("@@model\n")
            .map_or(identity, |(prefix, _)| prefix);
        let addresses = network_candidates(network).1;
        Self {
            identity: BoardIdentity::parse(network),
            address: addresses
                .iter()
                .copied()
                .find(|address| address.is_ipv4())
                .or_else(|| addresses.first().copied())
                .map(|address| address.to_string()),
            directory,
            description,
        }
    }

    fn same_boot(&self, next: &Self) -> bool {
        self.identity.boot_id.is_some() && self.identity.boot_id == next.identity.boot_id
    }
}

pub(super) enum Route {
    Adb(AdbConnection),
    Ssh(Box<HostLogin>, String),
}

impl Route {
    fn label(&self) -> String {
        match self {
            Self::Adb(device) => format!("ADB · {}", device.serial()),
            Self::Ssh(login, _) => format!("SSH · {}", login.endpoint()),
        }
    }

    fn accepts(&self, view: &TerminalView, cx: &App) -> bool {
        let channel = view.serial_service_channel();
        match self {
            Self::Adb(adb) => {
                matches!(channel, MonitorChannel::Auto | MonitorChannel::Adb)
                    && view
                        .serial_service_adb(cx)
                        .is_none_or(|selected| selected.same_assistant_target(adb))
            }
            Self::Ssh(login, _) => {
                matches!(channel, MonitorChannel::Auto | MonitorChannel::Ssh)
                    && view
                        .serial_service_ssh(cx)
                        .is_none_or(|selected| selected == **login)
            }
        }
    }
}

struct Connection {
    explorer: ExplorerId,
    generation: u64,
    route: Route,
}

struct Pending {
    cancel: Arc<AtomicBool>,
    revision: u64,
    channel: MonitorChannel,
    batches: Vec<Vec<PathBuf>>,
    connecting: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct SerialBoard {
    generation: u64,
    info: BoardInfo,
    connection: Option<Connection>,
    pending: Option<Pending>,
    recover: bool,
    last_revision: Option<u64>,
    next_check: Option<Instant>,
    retry: u32,
}

impl SerialBoard {
    fn pending_for(&self, token: &Arc<AtomicBool>) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.cancel, token))
    }

    fn take_batches(&mut self) -> Vec<Vec<PathBuf>> {
        self.pending
            .take()
            .map(|mut pending| std::mem::take(&mut pending.batches))
            .unwrap_or_default()
    }
}

struct Discovery {
    connector: Arc<dyn MonitorConnector>,
    settings: MonitorSettings,
    candidates: Vec<(String, HostLogin)>,
}

impl Discovery {
    fn detect(self, output: String, token: &AtomicBool) -> Option<Route> {
        let identity = output
            .split("@@shelllf_drop_dir\n")
            .next()
            .unwrap_or_default()
            .split("@@model\n")
            .next()
            .unwrap_or_default();
        let board = BoardIdentity::parse(identity);
        if board.is_empty() || token.load(Ordering::Acquire) {
            return None;
        }
        let channels = match self.settings.channel {
            MonitorChannel::Serial => return None,
            MonitorChannel::Ssh if board.boot_id.is_none() => return None,
            MonitorChannel::Auto if board.boot_id.is_none() => vec![MonitorChannel::Adb],
            MonitorChannel::Auto if !self.candidates.is_empty() => {
                vec![MonitorChannel::Adb, MonitorChannel::Ssh]
            }
            channel => vec![channel],
        };
        let (sender, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        for channel in channels {
            let mut settings = self.settings.clone();
            settings.channel = channel;
            let connector = self.connector.clone();
            let identity = identity.to_owned();
            let candidates = if channel == MonitorChannel::Adb {
                Vec::new()
            } else {
                self.candidates.clone()
            };
            let sender = sender.clone();
            let cancel = stop.clone();
            let board = board.clone();
            std::thread::spawn(move || {
                let Ok(Some(link)) = connector.connect(&identity, &settings, &candidates, &cancel)
                else {
                    return;
                };
                if let Some(device) = link.adb_connection()
                    && channel != MonitorChannel::Ssh
                    && board.matches(device.serial(), device.board_identity(), true)
                {
                    let _ = sender.send(Route::Adb(device));
                } else if let (Some(login), Some(boot)) = (link.ssh_login(), board.boot_id)
                    && channel != MonitorChannel::Adb
                {
                    let _ = sender.send(Route::Ssh(Box::new(login), boot));
                }
            });
        }
        drop(sender);
        let deadline = Instant::now() + PROBE_LIMIT;
        let result = loop {
            if token.load(Ordering::Acquire) || Instant::now() >= deadline {
                break None;
            }
            match receiver.recv_timeout(TICK) {
                Ok(route) => break Some(route),
                Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        stop.store(true, Ordering::Release);
        result
    }
}

async fn answer(reply: mpsc::Receiver<ExecResult>, cx: &mut AsyncApp) -> Option<String> {
    let deadline = Instant::now() + PROBE_LIMIT;
    loop {
        match reply.try_recv() {
            Ok(output) => return output.ok(),
            Err(mpsc::TryRecvError::Empty) if Instant::now() < deadline => {
                cx.background_executor().timer(TICK).await
            }
            _ => return None,
        }
    }
}

fn serial_seconds(files: &[PathBuf], baud: u32) -> Option<u64> {
    let mut bytes = 0u64;
    for path in files {
        let meta = path.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        bytes = bytes.saturating_add(meta.len());
    }
    Some(bytes.saturating_mul(10).div_ceil(u64::from(baud.max(1))))
}

impl Workspace {
    pub(super) fn refresh_board_directory(&mut self, id: RemoteTerminalId) {
        if let Some(board) = self.serial_boards.get_mut(&id) {
            board.last_revision = None;
        }
    }

    pub(super) fn track_board_files(
        &mut self,
        id: RemoteTerminalId,
        route: Route,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.file_sidebar(id).cloned() else {
            return;
        };
        let follow = self.directory_follow_setting(cx);
        let Some(board) = self.serial_boards.get_mut(&id) else {
            return;
        };
        if board.pending.is_some() {
            return;
        }
        let boot = match &route {
            Route::Ssh(_, boot) => Some(boot.clone()),
            Route::Adb(device) => device.boot_id().map(str::to_owned),
        };
        let Some(boot) = boot else { return };
        board.info = BoardInfo {
            identity: BoardIdentity::from_boot_id(Some(&boot)),
            ..Default::default()
        };
        board.last_revision = None;
        board.connection = Some(Connection {
            explorer: panel.read(cx).id(),
            generation: panel.read(cx).generation(),
            route,
        });
        panel.update(cx, |panel, cx| panel.set_follow(follow, cx));
    }

    pub(super) fn board_files_state_changed(&mut self, id: ExplorerId, cx: &mut Context<Self>) {
        let Some(terminal) = self.sidebar_terminal(id) else {
            return;
        };
        let Some(board) = self.serial_boards.get_mut(&terminal) else {
            return;
        };
        let Some(connection) = board
            .connection
            .as_mut()
            .filter(|connection| connection.explorer == id)
        else {
            return;
        };
        let Some(panel) = self.explorers.get(&id) else {
            return;
        };
        match panel.read(cx).connection_state() {
            ConnectionState::Disconnected => {
                board.recover = true;
                board.next_check = None;
            }
            ConnectionState::Connected => {
                board.recover = false;
                board.retry = 0;
                connection.generation = panel.read(cx).generation();
            }
            ConnectionState::Connecting => {}
        }
        cx.notify();
    }

    fn serial_discovery(&self, panel: &TerminalPanel, cx: &App) -> Option<Discovery> {
        let connector = self.tools.read(cx).monitor_connector()?;
        let view = panel.terminal().read(cx);
        let store = self.store.read(cx);
        let mut settings = store
            .host(panel.host_id())
            .unwrap_or_else(|| panel.host())
            .monitor
            .clone();
        if view.has_serial_services() {
            settings.channel = view.serial_service_channel();
        }
        let mut candidates: Vec<_> = store
            .hosts()
            .iter()
            .filter(|host| host.is_ssh())
            .filter_map(|host| {
                store
                    .login(host.id)
                    .map(|login| (host.public_id.as_str().to_owned(), login))
            })
            .filter(|(_, login)| !login.shell_only)
            .collect();
        if let Some(device) = view.serial_service_adb(cx) {
            settings.adb_serial = device.serial().to_owned();
        }
        if let Some(login) = view.serial_service_ssh(cx)
            && !login.shell_only
        {
            if settings.channel == MonitorChannel::Ssh || !settings.ssh_host.is_empty() {
                settings.ssh_host = "current".into();
                candidates = vec![("current".into(), login)];
            } else {
                candidates.retain(|(_, candidate)| *candidate != login);
                candidates.insert(0, ("current".into(), login));
            }
        }
        Some(Discovery {
            connector,
            settings,
            candidates,
        })
    }

    fn serial_view(&self, id: RemoteTerminalId, cx: &App) -> Option<Entity<TerminalView>> {
        let panel = self.terminals.get(&id)?.read(cx);
        if panel.is_external()
            || !panel.host().protocol.serial()?.linux_shell
            || panel.lifecycle(cx) != TerminalLifecycle::Running
        {
            return None;
        }
        Some(panel.terminal().clone())
    }

    fn cached_board_route(
        &self,
        id: RemoteTerminalId,
        view: &TerminalView,
        cx: &App,
    ) -> Option<ExplorerId> {
        let board = self.serial_boards.get(&id)?;
        let connection = board.connection.as_ref()?;
        let panel = self.file_sidebar(id)?.read(cx);
        (board.generation == view.generation(cx)
            && board.info.identity.boot_id.is_some()
            && connection.explorer == panel.id()
            && connection.generation == panel.generation()
            && panel.connection_state() == ConnectionState::Connected
            && connection.route.accepts(view, cx))
        .then_some(connection.explorer)
    }

    pub(super) fn start_serial_fast_drop(
        &mut self,
        id: RemoteTerminalId,
        panel: &Entity<TerminalPanel>,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(view) = self.serial_view(id, cx) else {
            return false;
        };
        let terminal = view.read(cx);
        let generation = terminal.generation(cx);
        let revision = terminal.serial_input_revision(cx);
        let channel = terminal.serial_service_channel();
        if !terminal.serial_drop_ready(cx) {
            window.push_notification(Notification::warning(t!("serial.shell.busy")), cx);
            return true;
        }
        let board = self.serial_boards.entry(id).or_default();
        if board.generation != generation {
            *board = SerialBoard {
                generation,
                ..Default::default()
            };
        }
        if let Some(pending) = &mut board.pending {
            if pending.revision == revision && pending.channel == channel {
                if !paths.is_empty() {
                    pending.batches.push(paths.to_vec());
                }
                cx.notify();
                return true;
            }
            if !board.take_batches().is_empty() {
                window.push_notification(Notification::warning(t!("board.changed")), cx);
            }
        }
        let cached = self.cached_board_route(id, view.read(cx), cx);
        let token = Arc::new(AtomicBool::new(false));
        let background = paths.is_empty();
        self.serial_boards.get_mut(&id).unwrap().pending = Some(Pending {
            cancel: token.clone(),
            revision,
            channel,
            batches: if background {
                Vec::new()
            } else {
                vec![paths.to_vec()]
            },
            connecting: false,
        });
        cx.notify();
        let discovery = cached
            .is_none()
            .then(|| self.serial_discovery(panel.read(cx), cx))
            .flatten();
        if channel == MonitorChannel::Serial
            || (cached.is_none()
                && discovery
                    .as_ref()
                    .is_none_or(|source| source.settings.channel == MonitorChannel::Serial))
        {
            self.slow_serial_drop(id, &token, window, cx);
            return true;
        }
        let Some(reply) = view
            .read(cx)
            .serial_board_probe(cached.is_none(), background, cx)
        else {
            self.abort_board_drop(id, &token, window, cx);
            return true;
        };
        cx.spawn_in(window, async move |this, cx| {
            let Some(output) = answer(reply, cx).await else {
                this.update_in(cx, |this, window, cx| {
                    if !background && this.board_drop_valid(id, &token, cx) {
                        if let Some(explorer) = cached
                            && this.cached_board_route(id, view.read(cx), cx) == Some(explorer)
                        {
                            this.finish_board_drop(id, explorer, window, cx);
                            return;
                        }
                        if let Some(device) = view.read(cx).serial_service_adb(cx) {
                            this.open_board_route(id, Route::Adb(device), token, window, cx);
                            return;
                        }
                        if let (Some(login), Some(boot)) = (
                            view.read(cx).serial_service_ssh(cx),
                            view.read(cx).serial_service_boot(cx),
                        ) && !login.shell_only
                        {
                            this.open_board_route(
                                id,
                                Route::Ssh(Box::new(login), boot),
                                token,
                                window,
                                cx,
                            );
                            return;
                        }
                        this.slow_serial_drop(id, &token, window, cx);
                        return;
                    }
                    this.abort_board_drop(id, &token, window, cx);
                })
                .ok();
                return;
            };
            if token.load(Ordering::Acquire) {
                return;
            }
            let info = BoardInfo::read(&output);
            if let Some(explorer) = cached {
                this.update_in(cx, |this, window, cx| {
                    if this.board_drop_valid(id, &token, cx)
                        && this.cached_board_route(id, view.read(cx), cx) == Some(explorer)
                        && this.serial_boards[&id].info.same_boot(&info)
                    {
                        let board = this.serial_boards.get_mut(&id).unwrap();
                        board.info.directory = info.directory;
                        board.info.address = info.address;
                        this.finish_board_drop(id, explorer, window, cx);
                    } else if this.board_drop_valid(id, &token, cx) {
                        this.abort_board_drop(id, &token, window, cx);
                        if let Some(board) = this
                            .serial_boards
                            .get_mut(&id)
                            .filter(|board| board.generation == generation)
                        {
                            board.connection = None;
                            board.recover = true;
                            board.next_check = None;
                        }
                    } else {
                        this.abort_board_drop(id, &token, window, cx);
                    }
                })
                .ok();
                return;
            }
            let cancel = token.clone();
            let route = cx
                .background_spawn(async move { discovery?.detect(output, &cancel) })
                .await;
            this.update_in(cx, |this, window, cx| {
                if !this.board_drop_valid(id, &token, cx) {
                    this.abort_board_drop(id, &token, window, cx);
                    return;
                }
                let board = this.serial_boards.get_mut(&id).unwrap();
                board.info = info;
                board.connection = None;
                if let Some(route) = route {
                    this.open_board_route(id, route, token, window, cx);
                } else {
                    this.slow_serial_drop(id, &token, window, cx);
                }
            })
            .ok();
        })
        .detach();
        true
    }

    fn board_drop_valid(&self, id: RemoteTerminalId, token: &Arc<AtomicBool>, cx: &App) -> bool {
        let Some(board) = self.serial_boards.get(&id) else {
            return false;
        };
        if !board.pending_for(token) {
            return false;
        }
        let pending = board.pending.as_ref().unwrap();
        self.serial_view(id, cx).is_some_and(|view| {
            let view = view.read(cx);
            view.generation(cx) == board.generation
                && view.serial_drop_ready(cx)
                && view.serial_service_channel() == pending.channel
                && view.serial_input_revision(cx) == pending.revision
        })
    }

    fn abort_board_drop(
        &mut self,
        id: RemoteTerminalId,
        token: &Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(board) = self
            .serial_boards
            .get_mut(&id)
            .filter(|board| board.pending_for(token))
        {
            if !board.take_batches().is_empty() {
                window.push_notification(Notification::warning(t!("board.changed")), cx);
            }
            cx.notify();
        }
    }

    fn open_board_route(
        &mut self,
        id: RemoteTerminalId,
        route: Route,
        token: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = self.file_sidebar(id) {
            let explorer = panel.read(cx);
            if explorer.is_transferring() || !self.editors_of(explorer.id(), cx).is_empty() {
                let board = self.serial_boards.get_mut(&id).unwrap();
                if !board.take_batches().is_empty() {
                    window.push_notification(Notification::warning(t!("board.occupied")), cx);
                }
                cx.notify();
                return;
            }
            self.close_file_sidebar(id, window, cx);
            self.file_sidebars.remove(&id);
        }
        match &route {
            Route::Adb(device) => self.install_serial_adb_files(id, device.clone(), window, cx),
            Route::Ssh(login, boot) => {
                self.install_serial_ssh_files(id, *login.clone(), Some(boot.clone()), window, cx)
            }
        }
        let Some(panel) = self.file_sidebar(id).cloned() else {
            self.slow_serial_drop(id, &token, window, cx);
            return;
        };
        let explorer = panel.read(cx).id();
        let board = self.serial_boards.get_mut(&id).unwrap();
        let pending = board.pending.as_mut().unwrap();
        pending.connecting = true;
        let show = !pending.batches.is_empty() && self.active_tab == Some(CenterTab::Terminal(id));
        let follow = self.directory_follow_setting(cx);
        panel.update(cx, |panel, cx| panel.set_follow(follow, cx));
        if show {
            self.show_terminal_files(id, window, cx);
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let deadline = Instant::now() + CONNECT_LIMIT;
            let mut route = Some(route);
            loop {
                let done = this
                    .update_in(cx, |this, window, cx| {
                        if !this.board_drop_valid(id, &token, cx) {
                            this.abort_board_drop(id, &token, window, cx);
                            return true;
                        }
                        let current = this.file_sidebar(id).map(|panel| panel.read(cx));
                        if current.is_some_and(|panel| panel.id() != explorer) {
                            this.abort_board_drop(id, &token, window, cx);
                            return true;
                        }
                        match current.map(|panel| panel.connection_state()) {
                            Some(ConnectionState::Connecting) if Instant::now() < deadline => {
                                return false;
                            }
                            Some(ConnectionState::Connected) => {
                                let generation = current.unwrap().generation();
                                let board = this.serial_boards.get_mut(&id).unwrap();
                                board.connection = Some(Connection {
                                    explorer,
                                    generation,
                                    route: route.take().unwrap(),
                                });
                                board.retry = 0;
                                board.recover = false;
                                this.finish_board_drop(id, explorer, window, cx);
                            }
                            _ => this.slow_serial_drop(id, &token, window, cx),
                        }
                        true
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
                cx.background_executor().timer(TICK).await;
            }
        })
        .detach();
    }

    fn finish_board_drop(
        &mut self,
        id: RemoteTerminalId,
        explorer: ExplorerId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let board = self.serial_boards.get_mut(&id).unwrap();
        let target = board.info.directory.clone();
        board.last_revision = board.pending.as_ref().map(|pending| pending.revision);
        let batches = board.take_batches();
        cx.notify();
        let Some(panel) = self.explorers.get(&explorer).cloned() else {
            return;
        };
        if let Some(target) = target {
            panel.update(cx, |panel, cx| {
                panel.follow_directory(target.clone(), window, cx)
            });
            for paths in batches {
                let command = ExplorerCommand::Enqueue(TransferJob::Upload {
                    paths,
                    target: target.clone(),
                });
                self.on_explorer_action(&ExplorerAction::new(explorer, command), window, cx);
            }
        } else if !batches.is_empty() {
            if window.has_active_dialog(cx) {
                window.push_notification(Notification::warning(t!("board.changed")), cx);
                return;
            }
            let command = ExplorerCommand::UploadPaths {
                paths: batches.into_iter().flatten().collect(),
                target: panel.read(cx).remote().read(cx).path(),
            };
            self.on_explorer_action(&ExplorerAction::new(explorer, command), window, cx);
        }
    }

    fn slow_serial_drop(
        &mut self,
        id: RemoteTerminalId,
        token: &Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.board_drop_valid(id, token, cx) {
            self.abort_board_drop(id, token, window, cx);
            return;
        }
        let board = self.serial_boards.get_mut(&id).unwrap();
        let files: Vec<_> = board.take_batches().into_iter().flatten().collect();
        let generation = board.generation;
        cx.notify();
        if files.is_empty() {
            return;
        }
        let panel = self.terminals[&id].read(cx);
        let baud = panel.host().protocol.serial().unwrap().baud;
        let revision = panel.terminal().read(cx).serial_input_revision(cx);
        let channel = panel.terminal().read(cx).serial_service_channel();
        let name = panel.host().address.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (files, seconds) = cx
                .background_spawn(async move {
                    let seconds = serial_seconds(&files, baud);
                    (files, seconds)
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                let Some(seconds) = seconds else {
                    window.push_notification(Notification::warning(t!("board.files_only")), cx);
                    return;
                };
                let valid = move |this: &Self, cx: &App| {
                    this.serial_view(id, cx).is_some_and(|view| {
                        let view = view.read(cx);
                        view.generation(cx) == generation
                            && view.serial_input_revision(cx) == revision
                            && view.serial_service_channel() == channel
                            && view.serial_drop_ready(cx)
                    })
                };
                if !valid(this, cx) || (seconds >= 60 && window.has_active_dialog(cx)) {
                    window.push_notification(Notification::warning(t!("board.changed")), cx);
                    return;
                }
                if seconds < 60 {
                    this.serial_drop_fallback(id, files, window, cx);
                    return;
                }
                let owner = cx.entity().downgrade();
                let description = t!(
                    "board.slow_detail",
                    name = name,
                    baud = baud,
                    minutes = seconds.div_ceil(60),
                    count = files.len()
                );
                let focus = window.focused(cx);
                window.open_alert_dialog(cx, move |dialog, _, _| {
                    let files = files.clone();
                    let owner = owner.clone();
                    let restore = {
                        let focus = focus.clone();
                        move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                            if let Some(focus) = &focus {
                                window.focus(focus, cx);
                            }
                            true
                        }
                    };
                    dialog
                        .title(t!("board.slow_title"))
                        .description(description.clone())
                        .button_props(
                            DialogButtonProps::default()
                                .ok_text(t!("board.send"))
                                .cancel_text(t!("common.cancel")),
                        )
                        .show_cancel(true)
                        .on_cancel(restore.clone())
                        .on_ok(move |event, window, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                if valid(this, cx) {
                                    this.serial_drop_fallback(id, files.clone(), window, cx);
                                } else {
                                    window.push_notification(
                                        Notification::warning(t!("board.changed")),
                                        cx,
                                    );
                                }
                            });
                            restore(event, window, cx)
                        })
                });
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn on_cancel_serial_transfer(
        &mut self,
        action: &crate::app::CancelSerialTransfer,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, generation) = action.0;
        if let Some(view) = self.serial_view(id, cx)
            && view.read(cx).generation(cx) == generation
        {
            view.read(cx).cancel_serial_transfer(cx);
        }
    }

    pub(super) fn on_cancel_board_probe(
        &mut self,
        action: &CancelBoardProbe,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(board) = self.serial_boards.get_mut(&action.0) {
            board.pending = None;
            board.recover = false;
            cx.notify();
        }
    }

    pub(super) fn on_select_board_channel(
        &mut self,
        action: &SelectBoardChannel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, channel) = action.0;
        let Some(view) = self.serial_view(id, cx) else {
            return;
        };
        if !view.read(cx).serial_drop_ready(cx) {
            window.push_notification(Notification::warning(t!("serial.shell.busy")), cx);
            return;
        }
        self.on_cancel_board_probe(&CancelBoardProbe(id), window, cx);
        view.update(cx, |view, cx| view.select_serial_service(channel, cx));
        if let Some(board) = self.serial_boards.get_mut(&id) {
            board.recover = board.connection.is_some() && channel != MonitorChannel::Serial;
            board.next_check = None;
        }
        cx.notify();
    }

    pub(super) fn watch_serial_board(
        &mut self,
        id: RemoteTerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.serial_view(id, cx) else {
            return;
        };
        let generation = view.read(cx).generation(cx);
        let recover = self
            .serial_boards
            .get(&id)
            .is_some_and(|board| board.connection.is_some() || board.recover);
        self.serial_boards.insert(
            id,
            SerialBoard {
                generation,
                recover,
                ..Default::default()
            },
        );
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(1500))
                    .await;
                let Ok(Some(probe)) = this.update_in(cx, |this, window, cx| {
                    let view = this.serial_view(id, cx)?;
                    let terminal = view.read(cx);
                    if terminal.generation(cx) != generation {
                        return None;
                    }
                    if this.active_tab != Some(CenterTab::Terminal(id))
                        || !terminal.serial_drop_ready(cx)
                        || terminal.serial_service_channel() == MonitorChannel::Serial
                    {
                        return Some(None);
                    }
                    let shown = this.tool_showing(cx);
                    let sidebar = this.file_sidebar(id).map(|panel| panel.read(cx));
                    let follows = sidebar.is_some_and(|panel| panel.follows())
                        && shown == Some(ToolKind::Files);
                    let inactive = sidebar.is_none_or(|panel| {
                        panel.connection_state() == ConnectionState::Disconnected
                    });
                    let revision = terminal.serial_input_revision(cx);
                    let board = this.serial_boards.get_mut(&id)?;
                    if board.pending.is_some()
                        || sidebar.is_some_and(|panel| panel.is_transferring())
                    {
                        return Some(None);
                    }
                    let due = board.next_check.is_none_or(|at| Instant::now() >= at);
                    if board.connection.is_some() && inactive && !board.recover {
                        board.recover = true;
                        board.next_check = None;
                    }
                    if board.recover {
                        if board.next_check.is_some_and(|at| Instant::now() < at) {
                            return Some(None);
                        }
                        board.retry = (board.retry + 1).min(5);
                        board.next_check =
                            Some(Instant::now() + Duration::from_secs(1 << board.retry));
                        let panel = this.terminals.get(&id)?.clone();
                        this.start_serial_fast_drop(id, &panel, &[], window, cx);
                        return Some(None);
                    }
                    if !follows
                        && shown.is_some_and(|tool| tool != ToolKind::Files && tool.runs_commands())
                    {
                        return Some(None);
                    }
                    if !due && (!follows || board.last_revision == Some(revision)) {
                        return Some(None);
                    }
                    if !follows && !board.info.identity.is_empty() && board.connection.is_none() {
                        return Some(None);
                    }
                    let full =
                        board.info.description.is_empty() || board.info.identity.boot_id.is_none();
                    board.next_check = Some(Instant::now() + Duration::from_secs(5));
                    let reply = terminal.serial_board_probe(full, true, cx);
                    Some(reply.map(|reply| (reply, revision, full)))
                }) else {
                    break;
                };
                let Some((reply, revision, full)) = probe else {
                    continue;
                };
                let Some(output) = answer(reply, cx).await else {
                    continue;
                };
                let info = BoardInfo::read(&output);
                if info.identity.is_empty() {
                    continue;
                }
                this.update_in(cx, |this, window, cx| {
                    let Some(view) = this.serial_view(id, cx) else {
                        return;
                    };
                    if view.read(cx).generation(cx) != generation
                        || view.read(cx).serial_input_revision(cx) != revision
                    {
                        return;
                    }
                    let Some(board) = this.serial_boards.get_mut(&id) else {
                        return;
                    };
                    if board.pending.is_some() {
                        return;
                    }
                    if board.info.identity.boot_id.is_some() && !board.info.same_boot(&info) {
                        board.recover = board.connection.take().is_some();
                        board.info = BoardInfo::default();
                        board.next_check = None;
                        cx.notify();
                        return;
                    }
                    let changed = board.info.directory != info.directory
                        || board.info.address != info.address
                        || board.last_revision.is_none();
                    if full {
                        board.info = info;
                    } else {
                        board.info.directory = info.directory;
                        board.info.address = info.address;
                    }
                    board.last_revision = Some(revision);
                    board.next_check = Some(Instant::now() + Duration::from_secs(15));
                    let directory = board.info.directory.clone();
                    if changed
                        && let Some(path) = directory
                        && this.cached_board_route(id, view.read(cx), cx).is_some()
                        && let Some(panel) = this.file_sidebar(id).cloned()
                    {
                        panel.update(cx, |panel, cx| panel.follow_directory(path, window, cx));
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    pub(super) fn board_status(&self, cx: &App) -> Option<AnyElement> {
        let CenterTab::Terminal(id) = self.active_tab? else {
            return None;
        };
        let view = self.serial_view(id, cx)?;
        let terminal = view.read(cx);
        let selected = terminal.serial_service_channel();
        let board = self.serial_boards.get(&id)?;
        let panel = self.file_sidebar(id).map(|panel| panel.read(cx));
        let route = board.connection.as_ref().filter(|connection| {
            panel.is_some_and(|panel| {
                panel.id() == connection.explorer
                    && panel.connection_state() == ConnectionState::Connected
            })
        });
        let transfer = panel.and_then(|panel| panel.current_transfer());
        let serial = terminal.serial_progress(cx);
        let pending = board
            .pending
            .as_ref()
            .filter(|pending| !pending.batches.is_empty());
        let label = if serial.is_some() {
            channel_label(MonitorChannel::Serial)
        } else if let Some(pending) = pending {
            if pending.connecting {
                t!("board.connecting")
            } else {
                t!("board.detecting")
            }
        } else if let Some(connection) =
            route.filter(|connection| transfer.is_some() || connection.route.accepts(terminal, cx))
        {
            connection.route.label().into()
        } else if board.recover && selected != MonitorChannel::Serial {
            t!("board.recovering")
        } else if let Some(device) = terminal.serial_service_adb(cx) {
            format!("ADB · {}", device.serial()).into()
        } else if let Some(login) = terminal.serial_service_ssh(cx) {
            format!("SSH · {}", login.endpoint()).into()
        } else {
            channel_label(selected)
        };
        let target = self.focus_handle.clone();
        let tooltip = [
            board.info.description.clone(),
            terminal.serial_service_label(cx),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        let button = Button::new("board-channel")
            .ghost()
            .xsmall()
            .label(label)
            .dropdown_caret(true)
            .tooltip(tooltip)
            .accessibility_label(t!("board.channel"))
            .dropdown_menu(move |mut menu, _, _| {
                for channel in MonitorChannel::ALL {
                    let target = target.clone();
                    menu = menu.item(
                        PopupMenuItem::new(channel_label(channel))
                            .checked(channel == selected)
                            .on_click(move |_, window, cx| {
                                target.dispatch_action(
                                    &SelectBoardChannel((id, channel)),
                                    window,
                                    cx,
                                )
                            }),
                    );
                }
                menu
            });
        let mut detail = Vec::new();
        if let Some(progress) = &serial {
            detail.push(progress.clone());
        } else if let Some(entry) = transfer {
            let source = entry
                .progress()
                .map(|progress| progress.current())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| entry.job().source_label());
            detail.push(
                source
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&source)
                    .to_owned(),
            );
            detail.push(entry.status());
            if let Some(progress) = entry.progress()
                && progress.bytes_per_second() > 0
            {
                detail.push(format!("{}/s", format_size(progress.bytes_per_second())));
                if let Some(remaining) = progress.remaining() {
                    detail.push(t!("board.remaining", seconds = remaining.as_secs()).to_string());
                }
            }
        } else {
            if let Some(address)=&board.info.address && !route.is_some_and(|connection|matches!(&connection.route,Route::Ssh(login,_) if &login.host==address)) {
                detail.push(address.clone());
            }
            detail.extend(board.info.directory.clone());
        }
        let detail = detail.join(" · ");
        let dispatch = self.focus_handle.clone();
        let cancel = if serial.is_some() {
            Some(Box::new(crate::app::CancelSerialTransfer((
                id,
                terminal.generation(cx),
            ))) as Box<dyn Action>)
        } else if pending.is_some() {
            Some(Box::new(CancelBoardProbe(id)) as Box<dyn Action>)
        } else if transfer.is_some_and(|entry| entry.state() == crate::explorer::QueueState::Active)
        {
            let panel = panel?;
            Some(Box::new(
                ExplorerAction::new(panel.id(), ExplorerCommand::CancelTransfer)
                    .with_generation(panel.generation()),
            ) as Box<dyn Action>)
        } else {
            None
        };
        Some(
            h_flex()
                .min_w_0()
                .gap_1()
                .child(button)
                .child(
                    div()
                        .id("board-detail")
                        .test_support()
                        .aria_label(detail.clone())
                        .min_w_0()
                        .truncate()
                        .child(detail.clone())
                        .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx)),
                )
                .when_some(cancel, |row, action| {
                    row.child(
                        Button::new("board-cancel")
                            .ghost()
                            .xsmall()
                            .label(t!("common.cancel"))
                            .on_click(move |_, window, cx| {
                                dispatch.dispatch_action(action.as_ref(), window, cx)
                            }),
                    )
                })
                .into_any_element(),
        )
    }
}

fn channel_label(channel: MonitorChannel) -> SharedString {
    match channel {
        MonitorChannel::Auto => t!("board.auto"),
        MonitorChannel::Serial => t!("board.serial"),
        MonitorChannel::Adb => "ADB".into(),
        MonitorChannel::Ssh => "SSH".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BoardInfo, Discovery, MonitorChannel, MonitorConnector, MonitorSettings, Route,
        serial_seconds,
    };
    use crate::{
        adb::AdbConnection,
        host::{HostLogin, LoginMethod},
        monitor::MonitorLink,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::time::Duration;

    const BOOT: &str = "00000000-0000-4000-8000-000000000001";

    #[test]
    fn board_records_keep_absolute_directories_and_reject_partial_or_multiline_paths() {
        let info = BoardInfo::read(&format!(
            "@@boot_id\n{BOOT}\n@@addresses\n192.0.2.3\n@@model\nboard\n@@chip\nchip\n@@os\n\"Linux\"\n@@shelllf_drop_dir\n/mnt/a b\n@@end_dir\n"
        ));
        assert_eq!(info.description, "board · chip · Linux");
        assert_eq!(info.directory.as_deref(), Some("/mnt/a b"));
        assert_eq!(info.address.as_deref(), Some("192.0.2.3"));
        assert!(!info.same_boot(&BoardInfo::default()));
        for invalid in [
            "relative\n",
            "/wrong\n/second\n",
            "/truncated",
            "/dir\t\n",
            "/\u{fffd}\n",
        ] {
            assert!(
                BoardInfo::read(&format!("@@shelllf_drop_dir\n{invalid}"))
                    .directory
                    .is_none()
            );
        }
    }

    #[test]
    fn a_board_address_update_keeps_the_same_boot_identity() {
        let read = |address: &str| {
            BoardInfo::read(&format!(
                "@@boot_id\n{BOOT}\n@@addresses\n2: eth0 inet {address}/24 brd 192.168.1.255 scope global eth0\n@@shelllf_drop_dir\n/mnt/work\n@@end_dir\n"
            ))
        };
        let before = read("192.168.1.151");
        let after = read("192.168.1.215");
        assert!(before.same_boot(&after));
        assert_eq!(before.address.as_deref(), Some("192.168.1.151"));
        assert_eq!(after.address.as_deref(), Some("192.168.1.215"));
    }

    #[test]
    fn fallback_estimate_includes_every_file_and_rejects_folders() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("program");
        std::fs::File::create(&file)
            .unwrap()
            .set_len(345600)
            .unwrap();
        assert_eq!(
            serial_seconds(&[file.clone(), file.clone()], 115200),
            Some(60)
        );
        assert_eq!(
            serial_seconds(&[file, folder.path().to_owned()], 115200),
            None
        );
    }

    struct ParallelProbe {
        started: mpsc::Sender<()>,
        ready: Mutex<mpsc::Receiver<()>>,
    }

    impl MonitorConnector for ParallelProbe {
        fn connect(
            &self,
            _: &str,
            settings: &MonitorSettings,
            _: &[(String, HostLogin)],
            cancel: &AtomicBool,
        ) -> Result<Option<Box<dyn MonitorLink>>, String> {
            match settings.channel {
                MonitorChannel::Ssh => {
                    self.started.send(()).unwrap();
                    for _ in 0..100 {
                        if cancel.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Ok(None)
                }
                MonitorChannel::Adb => {
                    self.ready
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                    Ok(Some(Box::new(AdbConnection::monitor_test_connection(
                        "usb-a",
                        Some(BOOT),
                    ))))
                }
                _ => panic!("expected independent channel probes"),
            }
        }
    }

    #[test]
    fn parallel_detection_accepts_only_a_matching_board() {
        for (identity, expected) in [
            (BOOT, true),
            ("00000000-0000-4000-8000-000000000002", false),
        ] {
            let (started, ready) = mpsc::channel();
            let discovery = Discovery {
                connector: Arc::new(ParallelProbe {
                    started,
                    ready: Mutex::new(ready),
                }),
                settings: MonitorSettings::default(),
                candidates: vec![(
                    "saved".into(),
                    HostLogin::new("192.0.2.3", 22, "root", LoginMethod::NoPassword),
                )],
            };
            let route =
                discovery.detect(format!("@@boot_id\n{identity}\n"), &AtomicBool::new(false));
            assert_eq!(matches!(route, Some(Route::Adb(_))), expected);
        }
    }
}
