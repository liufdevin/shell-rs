use std::{
    collections::{BTreeSet, VecDeque},
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant, SystemTime},
};

use gpui_kit::base::{SelectableText, TextSelection, TextSelectionEvent, TextSelectionHandle};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dock::{BasePanel, Panel, PanelEvent, TabGroup},
    h_flex,
    menu::PopupMenu,
    progress::Progress,
    radio::Radio,
    resizable::{ResizableState, h_resizable, resizable_panel},
    scroll::ScrollableElement as _,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{
    model,
    package::{self, Partition},
    process::{self, Run, RunEvent},
};
use crate::{
    app::{CatalogIcon, CenterTab, CloseRkFlashing, RkFlashingAction},
    i18n::t,
    settings::SettingsStore,
    shared::{ClosableTabTitle, close_tab_items},
    terminal::TerminalInteraction,
};

const DEFAULT_LOG_WIDTH: f32 = 380.;
const MIN_LOG_WIDTH: f32 = 260.;
const MAX_LOG_WIDTH: f32 = 760.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RkFlashingCommand {
    ChooseToolDirectory,
    OpenToolDirectory,
    ChooseFirmware,
    SelectFirmwarePath(PathBuf),
    Start,
    Stop,
    ClearLog,
    CopyLog,
    OpenLogDirectory,
    ResetLayout,
    SelectFullMode,
    SelectPartitionMode,
    TogglePartition(String),
    SelectAllPartitions,
    InvertPartitions,
    ClearPartitions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RkFlashingPanelEvent {
    Activated,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Ready,
    Waiting(usize),
    Preparing,
    Writing,
    Stopping,
    Stopped,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirmwareFormat {
    Rkfw,
    Invalid,
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FirmwareMeta {
    size: Option<u64>,
    modified: Option<SystemTime>,
    format: FirmwareFormat,
}

impl FirmwareMeta {
    fn inspect(path: &Path) -> Self {
        let Ok(mut file) = File::open(path) else {
            return Self {
                size: None,
                modified: None,
                format: FirmwareFormat::Missing,
            };
        };
        let metadata = file.metadata().ok();
        let size = metadata.as_ref().map(|meta| meta.len());
        let modified = metadata.as_ref().and_then(|meta| meta.modified().ok());
        let is_img = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("img"));
        let mut magic = [0; 4];
        let valid_rkfw = is_img
            && metadata
                .as_ref()
                .is_some_and(|meta| meta.is_file() && meta.len() >= 32)
            && file.read_exact(&mut magic).is_ok()
            && &magic == b"RKFW";
        Self {
            size,
            modified,
            format: if valid_rkfw {
                FirmwareFormat::Rkfw
            } else {
                FirmwareFormat::Invalid
            },
        }
    }
}

pub struct RkFlashingPanel {
    dispatch: FocusHandle,
    focus_handle: FocusHandle,
    settings: Entity<SettingsStore>,
    program: Option<PathBuf>,
    firmware: Option<PathBuf>,
    firmware_meta: Option<FirmwareMeta>,
    partitions: Vec<Partition>,
    partition_mode: bool,
    selected_partitions: BTreeSet<String>,
    partition_error: Option<String>,
    inspection: Option<Receiver<Result<package::Package, String>>>,
    phase: Phase,
    stage: String,
    partition_label: Option<String>,
    percent: Option<u8>,
    last_result: Option<bool>,
    device: String,
    started: Option<Instant>,
    elapsed: Duration,
    logs: VecDeque<String>,
    selection: TextSelectionHandle,
    pending_log_copy: bool,
    scroll: ScrollHandle,
    split: Entity<ResizableState>,
    run: Option<Run>,
    receiver: Option<Receiver<RunEvent>>,
    picking: bool,
    active: bool,
    unread: bool,
    tab_group: Option<WeakEntity<TabGroup>>,
    _ticks: Task<()>,
}

impl RkFlashingPanel {
    pub fn new(
        dispatch: FocusHandle,
        settings: Entity<SettingsStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let saved = settings.read(cx).settings();
        let program = process::tool_path(saved.rk_flashing_tool_directory.as_deref());
        let firmware = saved.rk_flashing_firmware_path.clone();
        let firmware_meta = firmware.as_deref().map(FirmwareMeta::inspect);
        let selected_partitions = saved.rk_flashing_selected_partitions.into_iter().collect();
        let selection = TextSelectionHandle::new(String::new(), cx);
        let panel_id = cx.entity_id();
        selection
            .subscribe(
                move |event, cx| {
                    if matches!(event, TextSelectionEvent::SelectionChanged(_)) {
                        cx.notify(panel_id);
                    }
                },
                cx,
            )
            .detach();
        let split = cx.new(|_| ResizableState::default());
        let mut panel = Self {
            dispatch,
            focus_handle: cx.focus_handle(),
            settings,
            program,
            firmware,
            firmware_meta,
            partitions: Vec::new(),
            partition_mode: saved.rk_flashing_partition_mode,
            selected_partitions,
            partition_error: None,
            inspection: None,
            phase: Phase::Ready,
            stage: String::new(),
            partition_label: None,
            percent: None,
            last_result: None,
            device: String::new(),
            started: None,
            elapsed: Duration::ZERO,
            logs: VecDeque::new(),
            selection,
            pending_log_copy: false,
            scroll: ScrollHandle::new(),
            split,
            run: None,
            receiver: None,
            picking: false,
            active: false,
            unread: false,
            tab_group: None,
            _ticks: Task::ready(()),
        };
        panel._ticks = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                if this
                    .update(cx, |panel, cx| {
                        let changed = panel.drain_inspection(cx) | panel.drain_events();
                        let second = panel.started.map(|started| started.elapsed().as_secs());
                        let tick = second.is_some_and(|second| second != panel.elapsed.as_secs());
                        if let Some(started) = panel.started {
                            panel.elapsed = started.elapsed();
                        }
                        if changed || tick {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        panel.inspect_partitions();
        panel
    }

    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active = true;
        self.unread = false;
        window.focus(&self.focus_handle, cx);
        cx.emit(RkFlashingPanelEvent::Activated);
        cx.notify();
    }

    pub fn tab_group(&self) -> Option<WeakEntity<TabGroup>> {
        self.tab_group.clone()
    }

    pub(crate) fn has_unread_output(&self) -> bool {
        self.unread
    }

    pub(crate) fn needs_confirmation(&mut self, cx: &mut Context<Self>) -> bool {
        if self.drain_events() {
            cx.notify();
        }
        self.run.is_some()
    }

    pub fn command(&mut self, command: RkFlashingCommand, cx: &mut Context<Self>) {
        match command {
            RkFlashingCommand::ChooseToolDirectory | RkFlashingCommand::ChooseFirmware => {
                if self.run.is_some() || self.picking {
                    return;
                }
                self.pick(command == RkFlashingCommand::ChooseToolDirectory, cx);
            }
            RkFlashingCommand::OpenToolDirectory => self.open_tool_directory(),
            RkFlashingCommand::OpenLogDirectory => self.open_log_directory(),
            RkFlashingCommand::SelectFirmwarePath(path) => {
                if self.run.is_some() || self.picking {
                    return;
                }
                self.select_firmware(path, cx);
            }
            RkFlashingCommand::Start => {
                if self.run.is_some() || self.picking {
                    return;
                }
                if self.partition_mode && self.inspection.is_some() {
                    return;
                }
                let Some(program) = &self.program else {
                    self.fail(t!("rk_flashing.tool_missing").to_string());
                    cx.notify();
                    return;
                };
                let Some(firmware) = &self.firmware else {
                    return;
                };
                if self.partition_mode && self.selected_partitions.is_empty() {
                    self.fail(self.partition_error.clone().unwrap_or_else(|| {
                        t!("rk_flashing.partitions.empty_selection").to_string()
                    }));
                    cx.notify();
                    return;
                }
                self.firmware_meta = Some(FirmwareMeta::inspect(firmware));
                let job = if self.partition_mode {
                    process::Job::Partitions(
                        self.partitions
                            .iter()
                            .filter(|part| self.selected_partitions.contains(&part.name))
                            .cloned()
                            .collect(),
                    )
                } else {
                    process::Job::Full
                };
                let (run, receiver) = process::start(program.clone(), firmware.clone(), job);
                self.phase = Phase::Waiting(0);
                self.last_result = None;
                self.percent = None;
                self.stage.clear();
                self.partition_label = None;
                self.device.clear();
                self.elapsed = Duration::ZERO;
                self.run = Some(run);
                self.receiver = Some(receiver);
                self.append(t!("rk_flashing.waiting").to_string());
            }
            RkFlashingCommand::Stop => {
                if let Some(run) = &self.run {
                    run.stop();
                    self.phase = Phase::Stopping;
                }
            }
            RkFlashingCommand::ClearLog => self.logs.clear(),
            RkFlashingCommand::CopyLog => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    self.logs.iter().cloned().collect::<Vec<_>>().join("\n"),
                ));
            }
            RkFlashingCommand::ResetLayout => {
                self.split = cx.new(|_| ResizableState::default());
            }
            RkFlashingCommand::SelectFullMode => {
                if self.run.is_none() {
                    self.partition_mode = false;
                    self.persist_partition_choice(cx);
                }
            }
            RkFlashingCommand::SelectPartitionMode => {
                if self.run.is_none() {
                    self.partition_mode = true;
                    self.persist_partition_choice(cx);
                }
            }
            RkFlashingCommand::TogglePartition(name) => {
                if self.run.is_none() && self.partitions.iter().any(|part| part.name == name) {
                    if !self.selected_partitions.remove(&name) {
                        self.selected_partitions.insert(name);
                    }
                    self.persist_partition_choice(cx);
                }
            }
            RkFlashingCommand::SelectAllPartitions => {
                if self.run.is_none() {
                    self.selected_partitions = self
                        .partitions
                        .iter()
                        .map(|part| part.name.clone())
                        .collect();
                    self.persist_partition_choice(cx);
                }
            }
            RkFlashingCommand::InvertPartitions => {
                if self.run.is_none() {
                    self.selected_partitions = self
                        .partitions
                        .iter()
                        .filter(|part| !self.selected_partitions.contains(&part.name))
                        .map(|part| part.name.clone())
                        .collect();
                    self.persist_partition_choice(cx);
                }
            }
            RkFlashingCommand::ClearPartitions => {
                if self.run.is_none() {
                    self.selected_partitions.clear();
                    self.persist_partition_choice(cx);
                }
            }
        }
        cx.notify();
    }

    fn persist_partition_choice(&self, cx: &mut Context<Self>) {
        let mode = self.partition_mode;
        let selected: Vec<String> = self.selected_partitions.iter().cloned().collect();
        self.settings.update(cx, |settings, cx| {
            settings.update(
                |settings| {
                    settings.rk_flashing_partition_mode = mode;
                    settings.rk_flashing_selected_partitions = selected;
                },
                cx,
            );
        });
    }

    fn start_unavailable(&self) -> bool {
        self.program.is_none()
            || self.firmware.is_none()
            || (self.partition_mode
                && (self.inspection.is_some()
                    || self.partition_error.is_some()
                    || self.selected_partitions.is_empty()))
    }

    fn inspect_partitions(&mut self) {
        self.partitions.clear();
        self.partition_error = None;
        self.inspection = self.firmware.clone().map(|path| {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = sender.send(package::inspect(&path));
            });
            receiver
        });
    }

    fn drain_inspection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(result) = self.inspection.as_ref().map(Receiver::try_recv) else {
            return false;
        };
        match result {
            Ok(Ok(package)) => {
                self.partitions = package.partitions;
                self.selected_partitions
                    .retain(|name| self.partitions.iter().any(|part| &part.name == name));
                self.inspection = None;
                self.persist_partition_choice(cx);
                true
            }
            Ok(Err(error)) => {
                self.partition_error = Some(error);
                self.partitions.clear();
                self.selected_partitions.clear();
                self.inspection = None;
                self.persist_partition_choice(cx);
                true
            }
            Err(TryRecvError::Disconnected) => {
                self.partition_error = Some(t!("rk_flashing.partitions.read_failed").to_string());
                self.inspection = None;
                true
            }
            Err(TryRecvError::Empty) => false,
        }
    }

    fn open_tool_directory(&mut self) {
        let Some(directory) = self.program.as_deref().and_then(Path::parent) else {
            return;
        };
        #[cfg(windows)]
        {
            if let Err(error) = std::process::Command::new("explorer")
                .arg(directory)
                .spawn()
            {
                self.append(
                    t!("rk_flashing.tool.open_failed", error = error.to_string()).to_string(),
                );
            }
        }
        #[cfg(not(windows))]
        {
            let _ = directory;
        }
    }

    fn open_log_directory(&mut self) {
        let dir = crate::app::flashing_logs_dir();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            self.append(t!("flashing.log.open_failed", error = error.to_string()).to_string());
            return;
        }
        if let Err(error) = crate::flashing::open_path_in_os(&dir) {
            self.append(t!("flashing.log.open_failed", error = error.to_string()).to_string());
        }
    }

    fn archive_burn_log(&mut self, success: bool) {
        if cfg!(test) {
            return;
        }
        let outcome = if success { "ok" } else { "failed" };
        let filename = format!(
            "rk-{}-{outcome}.log",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        );
        let dir = crate::app::flashing_logs_dir();
        let target = dir.join(&filename);
        let mut content = String::new();
        content.push_str("=== ShellLF RK Firmware Flash Log ===\n");
        content.push_str(&format!(
            "Finished At: {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        ));
        if let Some(firmware) = &self.firmware {
            content.push_str(&format!("Firmware: {}\n", firmware.display()));
        }
        if !self.device.is_empty() {
            content.push_str(&format!("Device: {}\n", self.device));
        }
        content.push_str(&format!(
            "Outcome: {} | Duration: {}ms\n\n--- Log Output ---\n",
            outcome,
            self.elapsed.as_millis()
        ));
        for line in &self.logs {
            content.push_str(line);
            content.push('\n');
        }
        let display = target.display().to_string();
        std::thread::spawn(move || {
            if let Err(error) = crate::flashing::write_archived_log(&dir, &filename, &content) {
                tracing::warn!(error = %error, "Failed to auto-archive RK burn log");
            }
        });
        self.append(t!("flashing.log.archived", path = display).to_string());
    }

    fn select_firmware(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.firmware_meta = Some(FirmwareMeta::inspect(&path));
        self.firmware = Some(path.clone());
        self.inspect_partitions();
        self.phase = Phase::Ready;
        self.last_result = None;
        self.percent = None;
        self.stage.clear();
        self.partition_label = None;
        self.settings.update(cx, |settings, cx| {
            settings.update(
                |settings| {
                    settings.rk_flashing_firmware_path = Some(path);
                },
                cx,
            );
        });
    }

    fn pick(&mut self, directory: bool, cx: &mut Context<Self>) {
        self.picking = true;
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: !directory,
            directories: directory,
            multiple: false,
            prompt: Some(if directory {
                t!("rk_flashing.choose_tool")
            } else {
                t!("rk_flashing.choose_firmware")
            }),
        });
        cx.spawn(async move |this, cx| {
            let result = picked.await;
            let _ = this.update(cx, |panel, cx| {
                panel.picking = false;
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            if directory {
                                if let Some(program) = process::tool_path(Some(&path)) {
                                    panel.program = Some(program);
                                    panel.phase = Phase::Ready;
                                    panel.settings.update(cx, |settings, cx| {
                                        settings.update(
                                            |settings| {
                                                settings.rk_flashing_tool_directory = Some(path);
                                            },
                                            cx,
                                        );
                                    });
                                } else {
                                    panel.fail(t!("rk_flashing.tool_missing").to_string());
                                }
                            } else {
                                panel.select_firmware(path, cx);
                            }
                        }
                    }
                    Ok(Err(error)) => panel.fail(error.to_string()),
                    Err(error) => panel.fail(error.to_string()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn append(&mut self, line: String) {
        self.logs.push_back(line);
        while self.logs.len() > 4000 {
            self.logs.pop_front();
        }
        if !self.active {
            self.unread = true;
        }
        self.scroll.scroll_to_bottom();
    }

    fn fail(&mut self, error: String) {
        self.append(error.clone());
        self.phase = Phase::Failed(error);
    }

    fn finish_timer(&mut self) {
        if let Some(started) = self.started.take() {
            self.elapsed = started.elapsed();
        }
    }

    fn drain_events(&mut self) -> bool {
        let mut changed = false;
        for _ in 0..256 {
            let event = self.receiver.as_ref().map(Receiver::try_recv);
            match event {
                Some(Ok(event)) => {
                    changed = true;
                    self.apply_event(event);
                }
                Some(Err(TryRecvError::Disconnected)) => {
                    self.finish_timer();
                    self.receiver = None;
                    self.run = None;
                    if !matches!(self.phase, Phase::Failed(_) | Phase::Stopped) {
                        self.fail(t!("rk_flashing.worker_ended").to_string());
                    }
                    return true;
                }
                _ => break,
            }
        }
        changed
    }

    fn apply_event(&mut self, event: RunEvent) {
        let stopping = self.phase == Phase::Stopping;
        match event {
            RunEvent::Preparing => {
                self.last_result = None;
                self.percent = None;
                self.partition_label = None;
                self.stage = t!("rk_flashing.partitions.preparing").to_string();
                if !stopping {
                    self.phase = Phase::Preparing;
                }
            }
            RunEvent::Waiting(count) => {
                if !stopping {
                    self.phase = Phase::Waiting(count);
                }
                if count > 1 {
                    self.append(t!("rk_flashing.multiple_devices", count = count).to_string());
                }
            }
            RunEvent::Writing(device) => {
                self.last_result = None;
                self.percent = None;
                self.stage.clear();
                self.partition_label = None;
                self.device = if device.serial.is_empty() {
                    format!("{} · {}", device.location, device.mode)
                } else {
                    format!("{} · {} · {}", device.location, device.mode, device.serial)
                };
                self.started = Some(Instant::now());
                self.elapsed = Duration::ZERO;
                if !stopping {
                    self.phase = Phase::Writing;
                }
                self.append(
                    t!("rk_flashing.writing_device", device = self.device.clone()).to_string(),
                );
            }
            RunEvent::Line(line) => {
                if let Some(percent) = model::percent(&line) {
                    self.percent = Some(percent);
                    self.stage = match &self.partition_label {
                        Some(label) => format!("{label} · {line}"),
                        None => line.clone(),
                    };
                }
                self.append(line);
            }
            RunEvent::Partition {
                name,
                number,
                total,
            } => {
                self.percent = None;
                self.stage = t!(
                    "rk_flashing.partitions.current",
                    name = name,
                    number = number,
                    total = total
                )
                .to_string();
                self.partition_label = Some(self.stage.clone());
                self.append(self.stage.clone());
            }
            RunEvent::Completed(success) => {
                self.finish_timer();
                self.last_result = Some(success);
                self.percent = None;
                if !stopping {
                    self.phase = Phase::Waiting(1);
                }
                self.append(if success {
                    t!("rk_flashing.success").to_string()
                } else {
                    t!("rk_flashing.failed").to_string()
                });
                self.archive_burn_log(success);
            }
            RunEvent::Failed(error) => {
                self.finish_timer();
                self.fail(error);
            }
            RunEvent::Exited => {
                self.finish_timer();
                self.receiver = None;
                self.run = None;
                if !matches!(self.phase, Phase::Failed(_)) {
                    self.phase = Phase::Stopped;
                    self.append(t!("rk_flashing.stopped").to_string());
                }
            }
        }
    }

    fn status(&self) -> SharedString {
        match &self.phase {
            Phase::Ready if self.firmware.is_some() => t!("rk_flashing.ready_selected"),
            Phase::Ready => t!("rk_flashing.ready"),
            Phase::Waiting(count) if *count > 1 => {
                t!("rk_flashing.multiple_devices", count = count)
            }
            Phase::Waiting(_) => t!("rk_flashing.waiting"),
            Phase::Preparing => t!("rk_flashing.progress.preparing"),
            Phase::Writing if self.partition_mode => t!("rk_flashing.partitions.writing"),
            Phase::Writing => t!("rk_flashing.writing"),
            Phase::Stopping => t!("rk_flashing.stopping"),
            Phase::Stopped => t!("rk_flashing.stopped"),
            Phase::Failed(error) => error.clone().into(),
        }
    }

    fn phase_label(&self) -> SharedString {
        match &self.phase {
            Phase::Ready => t!("rk_flashing.phase.ready"),
            Phase::Waiting(count) if *count > 1 => t!("rk_flashing.phase.multiple"),
            Phase::Waiting(_) => t!("rk_flashing.phase.waiting"),
            Phase::Preparing => t!("rk_flashing.progress.preparing"),
            Phase::Writing => t!("rk_flashing.phase.writing"),
            Phase::Stopping => t!("rk_flashing.phase.stopping"),
            Phase::Stopped => t!("rk_flashing.phase.stopped"),
            Phase::Failed(_) => t!("rk_flashing.phase.failed"),
        }
    }

    fn phase_color(&self, cx: &App) -> Hsla {
        match &self.phase {
            Phase::Ready => {
                if self.program.is_some() && self.firmware.is_some() {
                    cx.theme().primary
                } else {
                    cx.theme().muted_foreground
                }
            }
            Phase::Waiting(count) if *count > 1 => cx.theme().warning,
            Phase::Waiting(_) | Phase::Preparing | Phase::Writing => cx.theme().primary,
            Phase::Stopping => cx.theme().warning,
            Phase::Stopped => cx.theme().muted_foreground,
            Phase::Failed(_) => cx.theme().danger,
        }
    }

    fn command_button(
        &self,
        id: &'static str,
        label: SharedString,
        command: RkFlashingCommand,
        disabled: bool,
    ) -> Button {
        let dispatch = self.dispatch.clone();
        Button::new(id)
            .label(label)
            .disabled(disabled)
            .on_click(move |_, window, cx| {
                dispatch.dispatch_action(&RkFlashingAction(command.clone()), window, cx);
            })
    }

    fn progress_card(&self, writing: bool, cx: &App) -> impl IntoElement {
        let status = self.status();
        let phase_label = self.phase_label();
        let color = self.phase_color(cx);
        let is_failed = matches!(self.phase, Phase::Failed(_));
        let progress_text: SharedString = self
            .percent
            .map(|percent| format!("{percent}%").into())
            .unwrap_or_else(|| {
                if writing {
                    t!("rk_flashing.progress.preparing")
                } else {
                    "—".into()
                }
            });
        let show_elapsed = self.started.is_some() || !self.elapsed.is_zero();

        v_flex()
            .gap_2p5()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .id("rk-flashing-phase")
                            .test_support()
                            .aria_label(phase_label.clone())
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(color.opacity(0.14))
                            .text_color(color)
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(phase_label),
                    )
                    .child(
                        div()
                            .id("rk-flashing-status")
                            .test_support()
                            .role(Role::Status)
                            .aria_label(status.clone())
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(if is_failed {
                                cx.theme().danger
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(status),
                    )
                    .when(show_elapsed, |row| {
                        row.child(
                            div()
                                .ml_auto()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t!("rk_flashing.elapsed", seconds = self.elapsed.as_secs())),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(t!("rk_flashing.stage_progress")),
                    )
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color)
                            .child(progress_text),
                    ),
            )
            .child(
                Progress::new("rk-flashing-progress")
                    .accessibility_label(t!("rk_flashing.stage_progress"))
                    .rounded_full()
                    .color(color)
                    .loading(writing && self.percent.is_none())
                    .value(self.percent.map_or(0., f32::from)),
            )
            .when(!self.device.is_empty() || !self.stage.is_empty(), |card| {
                card.child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .flex_wrap()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .when(!self.device.is_empty(), |row| {
                            row.child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(cx.theme().muted)
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .child(
                                        Icon::new(CatalogIcon::Plug)
                                            .xsmall()
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .child(self.device.clone()),
                            )
                        })
                        .when(!self.stage.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(self.stage.clone()),
                            )
                        }),
                )
            })
            .child(
                div()
                    .id("rk-flashing-result")
                    .test_support()
                    .children(self.last_result.map(|success| {
                        let tone = if success {
                            cx.theme().success
                        } else {
                            cx.theme().danger
                        };
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(tone)
                            .child(
                                Icon::new(if success {
                                    CatalogIcon::CircleCheck
                                } else {
                                    CatalogIcon::CircleAlert
                                })
                                .small()
                                .text_color(tone),
                            )
                            .child(if success {
                                t!("rk_flashing.success")
                            } else {
                                t!("rk_flashing.failed")
                            })
                    })),
            )
    }

    fn firmware_card(&self, busy: bool, cx: &App) -> impl IntoElement {
        let firmware_display = self
            .firmware
            .as_ref()
            .map(|path| SharedString::from(path.display().to_string()))
            .unwrap_or_else(|| t!("rk_flashing.no_firmware"));
        let firmware_name = self
            .firmware
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| SharedString::from(name.to_string_lossy().into_owned()));
        let updated = self
            .firmware_meta
            .as_ref()
            .and_then(|meta| meta.modified)
            .map(|modified| {
                let local = chrono::DateTime::<chrono::Local>::from(modified);
                t!(
                    "rk_flashing.firmware_updated",
                    time = local.format("%Y-%m-%d %H:%M:%S")
                )
            });
        let size_label: SharedString = self
            .firmware_meta
            .as_ref()
            .and_then(|meta| meta.size)
            .map(format_bytes)
            .map(SharedString::from)
            .unwrap_or_else(|| SharedString::from("—"));
        let (format_label, format_tone) = match self.firmware_meta.as_ref().map(|meta| meta.format)
        {
            Some(FirmwareFormat::Rkfw) => (t!("rk_flashing.meta.format_rkfw"), cx.theme().success),
            Some(FirmwareFormat::Invalid) => {
                (t!("rk_flashing.meta.format_invalid"), cx.theme().warning)
            }
            Some(FirmwareFormat::Missing) => {
                (t!("rk_flashing.meta.format_missing"), cx.theme().danger)
            }
            None => (SharedString::from("—"), cx.theme().foreground),
        };
        let tile_border = cx.theme().border;
        let tile_bg = cx.theme().background;
        let tile_muted = cx.theme().muted_foreground;
        let stat_tile = move |title: SharedString, value: SharedString, value_color: Hsla| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(tile_border)
                .bg(tile_bg)
                .child(div().text_xs().text_color(tile_muted).child(title))
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(value_color)
                        .child(value),
                )
        };
        let running = self.run.is_some();

        v_flex()
            .flex_shrink_0()
            .gap_3()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .min_w_0()
                            .child(super::RkFlashingMark)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xl()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(
                                        firmware_name.unwrap_or_else(|| t!("rk_flashing.firmware")),
                                    ),
                            ),
                    )
                    .when_some(updated, |row, updated| {
                        row.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(updated),
                        )
                    }),
            )
            .child(
                div()
                    .id("rk-flashing-firmware-path")
                    .test_support()
                    .aria_label(firmware_display.clone())
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_sm()
                    .text_color(if self.firmware.is_some() {
                        cx.theme().foreground.opacity(0.88)
                    } else {
                        cx.theme().muted_foreground
                    })
                    .when(self.firmware.is_some(), |path| {
                        let full_path = firmware_display.clone();
                        path.tooltip(move |window, cx| {
                            Tooltip::new(full_path.clone()).build(window, cx)
                        })
                    })
                    .child(firmware_display),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(stat_tile(
                        t!("rk_flashing.meta.size"),
                        size_label,
                        cx.theme().foreground,
                    ))
                    .child(stat_tile(
                        t!("rk_flashing.meta.format"),
                        format_label,
                        format_tone,
                    ))
                    .child(stat_tile(
                        t!("rk_flashing.meta.mode"),
                        if self.partition_mode {
                            t!("rk_flashing.meta.mode_di")
                        } else {
                            t!("rk_flashing.meta.mode_uf")
                        },
                        cx.theme().foreground,
                    )),
            )
            .child(self.mode_card(running, cx))
            .when(self.partition_mode, |card| {
                card.child(self.partitions_card(running, cx))
            })
            .child(div().h(px(1.)).bg(cx.theme().border))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .child(
                        self.command_button(
                            "rk-flashing-firmware",
                            t!("rk_flashing.choose_firmware"),
                            RkFlashingCommand::ChooseFirmware,
                            busy,
                        )
                        .outline()
                        .icon(CatalogIcon::FolderRoot),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                self.command_button(
                                    "rk-flashing-start",
                                    t!("rk_flashing.start"),
                                    RkFlashingCommand::Start,
                                    busy || self.start_unavailable(),
                                )
                                .primary()
                                .icon(CatalogIcon::Play),
                            )
                            .child(
                                self.command_button(
                                    "rk-flashing-stop",
                                    t!("rk_flashing.stop"),
                                    RkFlashingCommand::Stop,
                                    !running || self.phase == Phase::Stopping,
                                )
                                .map(|button| {
                                    if running {
                                        button.danger()
                                    } else {
                                        button.outline()
                                    }
                                })
                                .icon(CatalogIcon::Square),
                            ),
                    ),
            )
    }

    fn mode_card(&self, running: bool, cx: &App) -> impl IntoElement {
        let tile = |full: bool, cx: &App| {
            let dispatch = self.dispatch.clone();
            let selected = self.partition_mode != full;
            let (id, label, desc, command) = if full {
                (
                    "rk-flashing-mode-full",
                    t!("rk_flashing.mode.full"),
                    t!("rk_flashing.mode.full_desc"),
                    RkFlashingCommand::SelectFullMode,
                )
            } else {
                (
                    "rk-flashing-mode-partitions",
                    t!("rk_flashing.mode.partitions"),
                    t!("rk_flashing.mode.partitions_desc"),
                    RkFlashingCommand::SelectPartitionMode,
                )
            };
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(if selected {
                    cx.theme().primary.opacity(0.65)
                } else {
                    cx.theme().border
                })
                .bg(if selected {
                    cx.theme().primary.opacity(0.08)
                } else {
                    cx.theme().background
                })
                .child(
                    Radio::new(id)
                        .label(label)
                        .checked(selected)
                        .disabled(running)
                        .on_click(move |_, window, cx| {
                            dispatch.dispatch_action(
                                &RkFlashingAction(command.clone()),
                                window,
                                cx,
                            );
                        }),
                )
                .child(
                    div()
                        .pl_5()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(desc),
                )
        };
        h_flex()
            .gap_2()
            .child(tile(true, cx))
            .child(tile(false, cx))
    }

    fn partitions_card(&self, running: bool, cx: &App) -> impl IntoElement {
        let dispatch = self.dispatch.clone();
        let total = self.partitions.len();
        let selected = self
            .partitions
            .iter()
            .filter(|part| self.selected_partitions.contains(&part.name))
            .count();
        let all_selected = total > 0 && selected == total;
        v_flex()
            .id("rk-flashing-partitions")
            .test_support()
            .gap_3()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(if selected == 0 && total > 0 {
                cx.theme().warning.opacity(0.55)
            } else {
                cx.theme().border
            })
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("rk_flashing.partitions.title")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if selected == 0 {
                                        cx.theme().warning
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(t!(
                                        "rk_flashing.partitions.selected",
                                        selected = selected,
                                        total = total
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                self.command_button(
                                    "rk-flashing-partitions-all",
                                    t!("rk_flashing.partitions.all"),
                                    RkFlashingCommand::SelectAllPartitions,
                                    running || total == 0 || all_selected,
                                )
                                .xsmall()
                                .ghost(),
                            )
                            .child(
                                self.command_button(
                                    "rk-flashing-partitions-invert",
                                    t!("rk_flashing.partitions.invert"),
                                    RkFlashingCommand::InvertPartitions,
                                    running || total == 0,
                                )
                                .xsmall()
                                .ghost(),
                            )
                            .child(
                                self.command_button(
                                    "rk-flashing-partitions-clear",
                                    t!("rk_flashing.partitions.clear"),
                                    RkFlashingCommand::ClearPartitions,
                                    running || selected == 0,
                                )
                                .xsmall()
                                .ghost(),
                            ),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("rk_flashing.partitions.hint")),
            )
            .child(if total == 0 {
                div()
                    .id("rk-flashing-partitions-empty")
                    .test_support()
                    .text_xs()
                    .text_color(cx.theme().warning)
                    .child(if self.inspection.is_some() {
                        t!("rk_flashing.partitions.reading").to_string()
                    } else {
                        self.partition_error
                            .clone()
                            .unwrap_or_else(|| t!("rk_flashing.partitions.unavailable").to_string())
                    })
                    .into_any_element()
            } else {
                v_flex()
                    .gap_2()
                    .children(self.partitions.iter().map(|part| {
                        let dispatch = dispatch.clone();
                        let name = part.name.clone();
                        let checked = self.selected_partitions.contains(&part.name);
                        Checkbox::new(SharedString::from(format!(
                            "rk-flashing-partition-{}",
                            part.index
                        )))
                        .label(format!("{}  ·  {}", part.name, format_bytes(part.size)))
                        .checked(checked)
                        .disabled(running)
                        .on_click(move |_, window, cx| {
                            dispatch.dispatch_action(
                                &RkFlashingAction(RkFlashingCommand::TogglePartition(name.clone())),
                                window,
                                cx,
                            );
                        })
                    }))
                    .into_any_element()
            })
    }

    fn guide_card(&self, cx: &App) -> impl IntoElement {
        v_flex()
            .flex_shrink_0()
            .gap_2()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Icon::new(IconName::Info)
                            .small()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("rk_flashing.guide.title")),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("rk_flashing.description")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("rk_flashing.connection_hint")),
            )
            .when(self.firmware.is_none(), |card| {
                card.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("rk_flashing.drop_hint")),
                )
            })
    }

    fn log_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let log_text = SharedString::from(self.logs.iter().cloned().collect::<Vec<_>>().join("\n"));
        let total_lines = self.logs.len();

        v_flex()
            .flex_1()
            .min_h_0()
            .gap_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Icon::new(CatalogIcon::FileText)
                                    .small()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("flashing.log.title")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!("flashing.log.lines", count = total_lines)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                self.command_button(
                                    "rk-flashing-open-log-dir",
                                    t!("flashing.log.open_dir"),
                                    RkFlashingCommand::OpenLogDirectory,
                                    false,
                                )
                                .xsmall()
                                .ghost()
                                .icon(CatalogIcon::ExternalLink),
                            )
                            .child(
                                self.command_button(
                                    "rk-flashing-copy-log",
                                    t!("rk_flashing.copy_log"),
                                    RkFlashingCommand::CopyLog,
                                    self.logs.is_empty(),
                                )
                                .xsmall()
                                .ghost()
                                .icon(CatalogIcon::ClipboardCopy),
                            )
                            .child(
                                self.command_button(
                                    "rk-flashing-clear-log",
                                    t!("flashing.log.clear"),
                                    RkFlashingCommand::ClearLog,
                                    self.logs.is_empty(),
                                )
                                .xsmall()
                                .ghost()
                                .icon(CatalogIcon::Trash),
                            ),
                    ),
            )
            .child(
                div()
                    .id("rk-flashing-log")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().muted)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .vertical_scrollbar(&self.scroll)
                    .capture_any_mouse_up(cx.listener(|panel, event: &MouseUpEvent, _, cx| {
                        if event.button != MouseButton::Left {
                            return;
                        }
                        panel.pending_log_copy = TerminalInteraction::current(cx).copy_on_select
                            && panel.selection.snapshot(cx).is_some_and(|snapshot| {
                                let log = Some(panel.selection.entity_id());
                                snapshot.anchor().entity_id() == log
                                    && snapshot.cursor().entity_id() == log
                                    && snapshot.anchor() != snapshot.cursor()
                            });
                        if panel.pending_log_copy {
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .w_full()
                            .cursor_text()
                            .text_color(cx.theme().foreground)
                            .child(SelectableText::with_handle(
                                "rk-flashing-log-text",
                                self.selection.clone(),
                                log_text,
                            )),
                    ),
            )
    }
}

impl EventEmitter<PanelEvent> for RkFlashingPanel {}
impl EventEmitter<RkFlashingPanelEvent> for RkFlashingPanel {}

impl Focusable for RkFlashingPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for RkFlashingPanel {
    fn panel_name(&self) -> &'static str {
        "RkFlashingPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if active {
            self.show(window, cx);
        }
    }

    fn on_added_to(&mut self, group: WeakEntity<TabGroup>, _: &mut Window, _: &mut Context<Self>) {
        self.tab_group = Some(group);
    }

    fn on_removed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.tab_group = None;
        if crate::shared::is_panel_transfer(cx.entity_id(), cx) {
            return;
        }
        self.run = None;
        self.receiver = None;
        self.inspection = None;
        self._ticks = Task::ready(());
        cx.emit(RkFlashingPanelEvent::Closed);
    }
}

impl Panel for RkFlashingPanel {
    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (group, panel) = (self.tab_group.clone(), cx.entity_id());
        ClosableTabTitle::new(
            "rk-flashing-tab",
            super::RkFlashingMark,
            t!("rk_flashing.title"),
        )
        .unread(self.unread)
        .closable("close-rk-flashing", Box::new(CloseRkFlashing))
        .context_menu(move |menu, _, cx| {
            close_tab_items(menu, CenterTab::RkFlashing, group.clone(), panel, cx)
        })
    }

    fn dropdown_menu(
        &mut self,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> PopupMenu {
        close_tab_items(
            menu,
            CenterTab::RkFlashing,
            self.tab_group.clone(),
            cx.entity_id(),
            cx,
        )
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}

impl Render for RkFlashingPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.pending_log_copy)
            && let Some(selection) = self.selection.snapshot(cx)
        {
            let log_selection = self.selection.clone();
            window.defer(cx, move |window, cx| {
                if log_selection.snapshot(cx) == Some(selection) && !selection.is_selecting() {
                    let text = TextSelection::selected_text(window, cx);
                    if !text.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
            });
        }
        let busy = self.run.is_some() || self.picking;
        let writing =
            self.run.as_ref().is_some_and(Run::is_writing) || self.phase == Phase::Writing;
        let tool_ready = self.program.is_some();
        let tool_state = if let Some(program) = &self.program {
            t!("rk_flashing.tool.ready", path = program.display())
        } else {
            t!("rk_flashing.tool_missing")
        };
        let drop_dispatch = self.dispatch.clone();

        v_flex()
            .id("rk-flashing")
            .test_support()
            .track_focus(&self.focus_handle)
            .size_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .drag_over::<ExternalPaths>(|style, _, _, cx| {
                style.border_2().border_color(cx.theme().primary)
            })
            .on_drop(move |paths: &ExternalPaths, window, cx| {
                if busy {
                    return;
                }
                if let Some(path) = paths.paths().iter().find(|path| {
                    path.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("img"))
                }) {
                    drop_dispatch.dispatch_action(
                        &RkFlashingAction(RkFlashingCommand::SelectFirmwarePath(path.clone())),
                        window,
                        cx,
                    );
                }
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .id("rk-flashing-tool-path")
                            .test_support()
                            .aria_label(tool_state.clone())
                            .flex_1()
                            .min_w_0()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(if tool_ready {
                                cx.theme().border
                            } else {
                                cx.theme().danger.opacity(0.45)
                            })
                            .bg(if tool_ready {
                                cx.theme().muted
                            } else {
                                cx.theme().danger.opacity(0.10)
                            })
                            .gap_1p5()
                            .items_center()
                            .when_some(self.program.clone(), |pill, program| {
                                let full = SharedString::from(program.display().to_string());
                                pill.tooltip(move |window, cx| {
                                    Tooltip::new(full.clone()).build(window, cx)
                                })
                            })
                            .child(
                                Icon::new(if tool_ready {
                                    CatalogIcon::CircleCheck
                                } else {
                                    CatalogIcon::CircleAlert
                                })
                                .xsmall()
                                .text_color(if tool_ready {
                                    cx.theme().success
                                } else {
                                    cx.theme().danger
                                }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(if tool_ready {
                                        cx.theme().muted_foreground
                                    } else {
                                        cx.theme().danger
                                    })
                                    .child(tool_state),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .when(tool_ready, |row| {
                                row.child(
                                    self.command_button(
                                        "rk-flashing-open-tool",
                                        t!("rk_flashing.tool.open"),
                                        RkFlashingCommand::OpenToolDirectory,
                                        false,
                                    )
                                    .xsmall()
                                    .ghost()
                                    .icon(CatalogIcon::ExternalLink),
                                )
                            })
                            .child(
                                self.command_button(
                                    "rk-flashing-tool",
                                    t!("rk_flashing.choose_tool"),
                                    RkFlashingCommand::ChooseToolDirectory,
                                    busy,
                                )
                                .xsmall()
                                .outline()
                                .icon(CatalogIcon::FolderRoot),
                            )
                            .child(
                                self.command_button(
                                    "rk-flashing-reset-layout",
                                    t!("flashing.layout.reset"),
                                    RkFlashingCommand::ResetLayout,
                                    false,
                                )
                                .xsmall()
                                .ghost()
                                .icon(CatalogIcon::RotateCcw),
                            ),
                    ),
            )
            .child(
                div().flex_1().min_h_0().min_w_0().child(
                    h_resizable("rk-flashing-split")
                        .with_state(&self.split)
                        .child(
                            resizable_panel().size_range(px(440.)..Pixels::MAX).child(
                                div()
                                    .size_full()
                                    .min_h_0()
                                    .min_w_0()
                                    .overflow_y_scrollbar()
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .min_h_full()
                                            .min_w_0()
                                            .pr_2()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .child(self.progress_card(writing, cx)),
                                            )
                                            .child(self.firmware_card(busy, cx))
                                            .child(self.guide_card(cx)),
                                    ),
                            ),
                        )
                        .child(
                            resizable_panel()
                                .size(px(DEFAULT_LOG_WIDTH))
                                .size_range(px(MIN_LOG_WIDTH)..px(MAX_LOG_WIDTH))
                                .child(
                                    v_flex()
                                        .size_full()
                                        .min_h_0()
                                        .min_w_0()
                                        .pl_2()
                                        .child(self.log_card(cx)),
                                ),
                        ),
                ),
            )
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}
