use std::{
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

use gpui_kit::base::{SelectableText, TextSelection, TextSelectionEvent, TextSelectionHandle};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonRounded, ButtonVariants as _},
    checkbox::Checkbox,
    dock::{BasePanel, Panel, PanelEvent, TabGroup},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
    progress::Progress,
    radio::Radio,
    resizable::{ResizablePanelEvent, ResizableState, h_resizable, resizable_panel},
    scroll::ScrollableElement as _,
    spinner::Spinner,
    toolbar::Toolbar,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::{CatalogIcon, CenterTab, CloseFlashing, FlashingAction};
use crate::i18n::t;
use crate::settings::SettingsStore;
use crate::shared::{ClosableTabTitle, RightClickMenu as _, close_tab_items};
use crate::terminal::TerminalInteraction;

use super::firmware::FirmwareCapabilities;
use super::model::{DeviceProgress, FirmwarePartition, FlashPostAction, PartitionStatus};
use super::process::{
    AdbDeviceCandidate, AdbReboot, FirmwareInfo, inspect_firmware, start_adb_reboot,
};
use super::source::{self, Observation, SourceState};
use super::{
    Completion, EraseMode, FlashProgress, ParsedLine, Phase, Run, RunEvent, start_wait, tool_dir,
};

const MAX_LOG_LINES: usize = 4000;
const DEVICE_CLAIM_NOTICE: Duration = Duration::from_secs(15);
const DEFAULT_LOG_WIDTH: f32 = 380.;
const MIN_LOG_WIDTH: f32 = 260.;
const MAX_LOG_WIDTH: f32 = 760.;

/// The page's commands. Buttons dispatch these to the workspace, which owns
/// the panel and gives them back to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlashingCommand {
    ChooseToolDirectory,
    OpenToolDirectory,
    ChooseFirmware,
    SelectFirmwarePath(PathBuf),
    ClearRecentFirmwares,
    StartViaAdb,
    StartViaAdbTarget(String),
    OpenKeyManager,
    Stop,
    ClearLog,
    SaveLog,
    ToggleFollow,
    ToggleLogErrorsOnly,
    SetMode(EraseMode),
    SelectPartitionMode,
    TogglePartition(u32),
    SelectAllPartitions,
    InvertPartitions,
    ClearPartitions,
    KillConflictingTools,
    ResetLayout,
    InspectFirmwareOffline,
    ExtractFirmware,
    ExtractSinglePartition(String),
    CompareFirmware,
    ToggleVerify,
    SetPostAction(FlashPostAction),
    ToggleAutoFlash,
    StartNativeFlash,
    RefreshNativePorts,
    ToggleTargetPort(String),
    SelectAllTargetPorts,
    FlashRawImage,
    ConvertFirmware(shellrs_aw::ConvertTarget),
    ReplacePartitionAndRepack(String),
}

enum NativeWorkEvent {
    Log(String, Tone),
    Progress(ParsedLine),
    Done(Result<(), String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NativePlan {
    path: PathBuf,
    revision: source::FileStamp,
    mode: shellrs_aw::Mode,
    ports: Vec<shellrs_aw::Port>,
    verify: bool,
    post_action: shellrs_aw::PostAction,
}

#[derive(Clone)]
enum NativeScanIntent {
    Burn(NativePlan),
    BurnRaw {
        path: PathBuf,
        raw_image: PathBuf,
        post_action: shellrs_aw::PostAction,
    },
    ListOnly,
}

#[derive(Clone)]
enum NativeWork {
    Inspect,
    Extract,
    ExtractPartition {
        partition: String,
        output: PathBuf,
    },
    Compare(PathBuf),
    Convert {
        target: shellrs_aw::ConvertTarget,
        output: PathBuf,
    },
    Repack {
        partition: String,
        replacement: PathBuf,
        output: PathBuf,
    },
    Burn(NativePlan),
    BurnRaw {
        raw_image: PathBuf,
        ports: Vec<shellrs_aw::Port>,
        post_action: shellrs_aw::PostAction,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    Normal,
    Muted,
    Success,
    Warning,
    Danger,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LogLine {
    at: Duration,
    text: String,
    tone: Tone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlashingPanelEvent {
    Activated,
    Closed,
    PickAdbDevice(Vec<AdbDeviceCandidate>),
    OpenKeyManager,
}

pub struct FlashingPanel {
    dispatch: FocusHandle,
    settings: Entity<SettingsStore>,
    focus_handle: FocusHandle,
    phoenix: bool,
    verify: bool,
    post_action: FlashPostAction,
    auto_flash: bool,
    firmware_encrypted: bool,
    tool_dir: Option<PathBuf>,
    firmware: Option<PathBuf>,
    mode: EraseMode,
    partition_mode: bool,
    partitions: Vec<FirmwarePartition>,
    selected_partitions: BTreeSet<u32>,
    partition_error: Option<String>,
    partition_search_input: Option<Entity<InputState>>,
    partition_filter: String,
    capabilities: Option<FirmwareCapabilities>,
    inspection: Option<Run>,
    inspection_receiver: Option<Receiver<Result<FirmwareInfo, String>>>,
    source: SourceState,
    source_probe: Option<Receiver<Observation>>,
    next_source_probe: Instant,
    source_reload_pending: bool,
    source_retry_at: Option<Instant>,
    source_partition_names: Option<BTreeSet<String>>,
    retiring: Option<Run>,
    phase: Phase,
    progress: FlashProgress,
    logs: VecDeque<LogLine>,
    log_selection: TextSelectionHandle,
    pending_log_copy: bool,
    log_search_input: Option<Entity<InputState>>,
    log_filter: String,
    log_errors_only: bool,
    conflicting_tools: Vec<String>,
    follow: bool,
    scroll: ScrollHandle,
    started: Instant,
    burn_started: Option<Instant>,
    burn_log_started: Option<Duration>,
    last_duration: Option<Duration>,
    run: Option<Run>,
    receiver: Option<Receiver<RunEvent>>,
    restart_at: Option<Instant>,
    picking: bool,
    listening: bool,
    wait_timed_out: bool,
    #[cfg(windows)]
    device_watch: Option<super::device_monitor::DeviceWatch>,
    fel_devices: BTreeSet<String>,
    device_lost_at: Option<Instant>,
    closed: bool,
    adb_run: Option<Run>,
    adb_trigger: Option<Receiver<Result<AdbReboot, String>>>,
    native_task: Option<Receiver<NativeWorkEvent>>,
    native_cancel: Option<Arc<AtomicBool>>,
    native_work: Option<NativeWork>,
    native_scanner: super::NativeScanner,
    native_scan: Option<Receiver<Result<Vec<shellrs_aw::Port>, String>>>,
    native_scan_intent: Option<NativeScanIntent>,
    detected_ports: Vec<shellrs_aw::Port>,
    excluded_ports: BTreeSet<String>,
    native_attempted: BTreeSet<String>,
    watch_devices: bool,
    last_result: Option<bool>,
    tab_active: bool,
    unread_output: bool,
    shown_second: u64,
    tab_group: Option<WeakEntity<TabGroup>>,
    split: Entity<ResizableState>,
    _split_subscription: Subscription,
    _input_subscriptions: Vec<Subscription>,
    _ticks: Task<()>,
}

impl FlashingPanel {
    pub fn new(
        dispatch: FocusHandle,
        settings: Entity<SettingsStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_scanner(dispatch, settings, super::system_scanner(), true, cx)
    }

    pub(crate) fn new_with_scanner(
        dispatch: FocusHandle,
        settings: Entity<SettingsStore>,
        native_scanner: super::NativeScanner,
        watch_devices: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let saved = settings.read(cx).settings();
        let mode = saved.flashing_erase_mode;
        let verify = saved.flashing_verify.unwrap_or(true);
        let post_action = saved.flashing_post_action;
        let auto_flash = saved.flashing_auto_flash.unwrap_or(true);
        let firmware = saved.flashing_firmware_path.clone();
        let phoenix = saved.flashing_phoenix_console;
        let tool_dir = if phoenix {
            tool_dir(saved.flashing_tool_directory.as_deref())
        } else {
            None
        };
        let phase = if firmware.is_some() && (!phoenix || tool_dir.is_some()) {
            Phase::ReadingFirmware
        } else {
            Phase::NoFirmware
        };
        let log_selection = TextSelectionHandle::new(String::new(), cx);
        let panel_id = cx.entity_id();
        log_selection
            .subscribe(
                move |event, cx| {
                    if matches!(event, TextSelectionEvent::SelectionChanged(_)) {
                        cx.notify(panel_id);
                    }
                },
                cx,
            )
            .detach();
        let (split, split_subscription) = Self::create_split(cx);
        let mut panel = Self {
            dispatch,
            settings,
            focus_handle,
            phoenix,
            verify,
            post_action,
            auto_flash,
            firmware_encrypted: false,
            tool_dir,
            firmware,
            mode,
            partition_mode: saved.flashing_partition_mode,
            partitions: Vec::new(),
            selected_partitions: BTreeSet::new(),
            partition_error: None,
            partition_search_input: None,
            partition_filter: String::new(),
            capabilities: None,
            inspection: None,
            inspection_receiver: None,
            source: SourceState::default(),
            source_probe: None,
            next_source_probe: Instant::now(),
            source_reload_pending: false,
            source_retry_at: None,
            source_partition_names: None,
            retiring: None,
            phase,
            progress: FlashProgress::default(),
            logs: VecDeque::new(),
            log_selection,
            pending_log_copy: false,
            log_search_input: None,
            log_filter: String::new(),
            log_errors_only: false,
            conflicting_tools: Vec::new(),
            follow: true,
            scroll: ScrollHandle::new(),
            started: Instant::now(),
            burn_started: None,
            burn_log_started: None,
            last_duration: None,
            run: None,
            receiver: None,
            restart_at: None,
            picking: false,
            listening: false,
            wait_timed_out: false,
            #[cfg(windows)]
            device_watch: None,
            fel_devices: BTreeSet::new(),
            device_lost_at: None,
            closed: false,
            adb_run: None,
            adb_trigger: None,
            native_task: None,
            native_cancel: None,
            native_work: None,
            native_scanner,
            native_scan: None,
            native_scan_intent: None,
            detected_ports: Vec::new(),
            excluded_ports: BTreeSet::new(),
            native_attempted: BTreeSet::new(),
            watch_devices,
            last_result: None,
            tab_active: false,
            unread_output: false,
            shown_second: 0,
            tab_group: None,
            split,
            _split_subscription: split_subscription,
            _input_subscriptions: Vec::new(),
            _ticks: Task::ready(()),
        };
        panel.append(
            if phoenix {
                t!("flashing.log.ready")
            } else {
                t!("flashing.native.ready")
            },
            Tone::Muted,
            Instant::now(),
        );
        if phoenix && panel.tool_dir.is_none() {
            panel.append(
                t!("flashing.log.tool_missing"),
                Tone::Danger,
                Instant::now(),
            );
        }
        panel._ticks = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                if this.update(cx, |panel, cx| panel.tick(cx)).is_err() {
                    break;
                }
            }
        });
        panel
    }

    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_active = true;
        self.unread_output = false;
        window.focus(&self.focus_handle, cx);
        cx.emit(FlashingPanelEvent::Activated);
        cx.notify();
    }

    pub fn tab_group(&self) -> Option<WeakEntity<TabGroup>> {
        self.tab_group.clone()
    }

    pub(crate) fn is_burning(&self) -> bool {
        self.phase.is_burning()
    }

    pub(crate) fn has_unread_output(&self) -> bool {
        self.unread_output
    }

    pub(crate) fn is_rebooting(&self) -> bool {
        self.adb_trigger.is_some()
    }

    fn running(&self) -> bool {
        self.phase.is_waiting()
            || self.is_burning()
            || self.native_task.is_some()
            || self.native_scan.is_some()
            || self.source_retry_at.is_some()
            || matches!(
                self.phase,
                Phase::Unclaimed | Phase::FirmwareMissing | Phase::FirmwareUpdating
            )
    }

    fn can_configure(&self) -> bool {
        !self.is_burning()
            && self.native_task.is_none()
            && self.native_scan.is_none()
            && self.inspection.is_none()
            && self.phase != Phase::ReadingFirmware
            && !self.is_rebooting()
            && !self.picking
    }

    fn can_choose_tool(&self) -> bool {
        self.phoenix
            && self.can_configure()
            && !self.running()
            && self.run.is_none()
            && self.retiring.is_none()
    }

    fn supports_mode(&self, mode: EraseMode) -> bool {
        if !self.phoenix {
            return true;
        }
        self.capabilities
            .as_ref()
            .is_none_or(|capabilities| match mode {
                EraseMode::KeepData | EraseMode::EraseLogical => true,
                EraseMode::EraseAll => capabilities.full_erase(),
            })
    }

    fn can_wait(&self) -> bool {
        self.can_configure()
            && !matches!(self.phase, Phase::FirmwareMissing | Phase::FirmwareUpdating)
            && !self.source_reload_pending
            && self.firmware.is_some()
            && self.partition_error.is_none()
            && (!self.partition_mode || !self.selected_partitions.is_empty())
    }

    fn can_reboot(&self) -> bool {
        if self.phoenix {
            self.listening && self.phase.is_waiting() && !self.is_rebooting()
        } else {
            !self.running() && !self.is_rebooting()
        }
    }

    pub(crate) fn conflicting_tools_summary(&self) -> String {
        self.conflicting_tools.join(", ")
    }

    pub fn command(&mut self, command: FlashingCommand, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        if self.drain_run_events() {
            cx.notify();
        }
        match command {
            FlashingCommand::ChooseToolDirectory
            | FlashingCommand::OpenToolDirectory
            | FlashingCommand::KillConflictingTools
                if !self.phoenix =>
            {
                return;
            }
            FlashingCommand::ChooseToolDirectory => self.choose_tool_directory(cx),
            FlashingCommand::OpenToolDirectory => self.open_tool_directory(),
            FlashingCommand::ChooseFirmware => self.choose_firmware(cx),
            FlashingCommand::SelectFirmwarePath(path)
                if (!self.phoenix || self.tool_dir.is_some()) && self.can_configure() =>
            {
                self.select_firmware(path, cx);
            }
            FlashingCommand::ClearRecentFirmwares => {
                self.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_recent_firmwares.clear(), cx);
                });
            }
            FlashingCommand::StartViaAdb => self.start_via_adb(None, cx),
            FlashingCommand::StartViaAdbTarget(serial) => self.start_via_adb(Some(serial), cx),
            FlashingCommand::OpenKeyManager => cx.emit(FlashingPanelEvent::OpenKeyManager),
            FlashingCommand::Stop => self.stop(cx),
            FlashingCommand::ClearLog => {
                self.logs.clear();
                self.append(t!("flashing.log.cleared"), Tone::Muted, Instant::now());
            }
            FlashingCommand::SaveLog => self.save_log(cx),
            FlashingCommand::ToggleFollow => {
                self.follow = !self.follow;
                if self.follow {
                    self.scroll.scroll_to_bottom();
                }
            }
            FlashingCommand::ToggleLogErrorsOnly => {
                self.log_errors_only = !self.log_errors_only;
            }
            FlashingCommand::SetMode(mode) => {
                if !self.can_configure() || !self.supports_mode(mode) {
                    return;
                }
                self.mode = mode;
                self.partition_mode = false;
                self.reset_native_auto();
                self.settings.update(cx, |store, cx| {
                    store.update(
                        |settings| {
                            settings.flashing_erase_mode = mode;
                            settings.flashing_partition_mode = false;
                        },
                        cx,
                    )
                });
                self.configure_wait();
            }
            FlashingCommand::SelectPartitionMode if self.can_configure() => {
                self.partition_mode = true;
                self.reset_native_auto();
                self.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_partition_mode = true, cx)
                });
                self.configure_wait();
            }
            FlashingCommand::TogglePartition(index) if self.can_configure() => {
                if self.partitions.iter().any(|part| part.index == index)
                    && !self.selected_partitions.remove(&index)
                {
                    self.selected_partitions.insert(index);
                }
                self.reset_native_auto();
                self.persist_selected_partitions(cx);
                self.configure_wait();
            }
            FlashingCommand::SelectAllPartitions if self.can_configure() => {
                if self.selected_partitions.len() == self.partitions.len() {
                    self.selected_partitions.clear();
                } else {
                    self.selected_partitions =
                        self.partitions.iter().map(|part| part.index).collect();
                }
                self.reset_native_auto();
                self.persist_selected_partitions(cx);
                self.configure_wait();
            }
            FlashingCommand::InvertPartitions if self.can_configure() => {
                let next: BTreeSet<_> = self
                    .partitions
                    .iter()
                    .map(|part| part.index)
                    .filter(|index| !self.selected_partitions.contains(index))
                    .collect();
                self.selected_partitions = next;
                self.reset_native_auto();
                self.persist_selected_partitions(cx);
                self.configure_wait();
            }
            FlashingCommand::ClearPartitions if self.can_configure() => {
                self.selected_partitions.clear();
                self.reset_native_auto();
                self.persist_selected_partitions(cx);
                self.configure_wait();
            }
            FlashingCommand::KillConflictingTools => self.kill_conflicting_tools(cx),
            FlashingCommand::ResetLayout => {
                self.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_log_width = None, cx);
                });
                let (split, subscription) = Self::create_split(cx);
                self.split = split;
                self._split_subscription = subscription;
            }
            FlashingCommand::InspectFirmwareOffline => {
                self.start_native_work(NativeWork::Inspect, cx)
            }
            FlashingCommand::ExtractFirmware => self.start_native_work(NativeWork::Extract, cx),
            FlashingCommand::ExtractSinglePartition(partition) => {
                self.extract_single_partition(partition, cx)
            }
            FlashingCommand::CompareFirmware => self.choose_comparison(cx),
            FlashingCommand::ToggleVerify if !self.phoenix && self.can_configure() => {
                self.verify = !self.verify;
                let verify = self.verify;
                self.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_verify = Some(verify), cx);
                });
            }
            FlashingCommand::SetPostAction(action) if !self.phoenix && self.can_configure() => {
                self.post_action = action;
                self.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_post_action = action, cx);
                });
            }
            FlashingCommand::ToggleAutoFlash if !self.phoenix && self.can_configure() => {
                self.auto_flash = !self.auto_flash;
                let auto_flash = self.auto_flash;
                self.settings.update(cx, |store, cx| {
                    store.update(
                        |settings| settings.flashing_auto_flash = Some(auto_flash),
                        cx,
                    );
                });
                if !self.auto_flash {
                    self.native_attempted.clear();
                }
            }
            FlashingCommand::StartNativeFlash => self.start_manual_native_burn(cx),
            FlashingCommand::RefreshNativePorts => self.refresh_native_ports(cx),
            FlashingCommand::ToggleTargetPort(label) if !self.phoenix && self.can_configure() => {
                if !self.excluded_ports.remove(&label) {
                    self.excluded_ports.insert(label);
                }
            }
            FlashingCommand::SelectAllTargetPorts if !self.phoenix && self.can_configure() => {
                self.excluded_ports.clear();
            }
            FlashingCommand::FlashRawImage => self.choose_raw_image(cx),
            FlashingCommand::ConvertFirmware(target) => self.choose_convert_output(target, cx),
            FlashingCommand::ReplacePartitionAndRepack(partition) => {
                self.choose_replace_and_repack(partition, cx)
            }
            FlashingCommand::SelectFirmwarePath(_)
            | FlashingCommand::SelectPartitionMode
            | FlashingCommand::TogglePartition(_)
            | FlashingCommand::SelectAllPartitions
            | FlashingCommand::InvertPartitions
            | FlashingCommand::ClearPartitions
            | FlashingCommand::ToggleVerify
            | FlashingCommand::SetPostAction(_)
            | FlashingCommand::ToggleAutoFlash
            | FlashingCommand::ToggleTargetPort(_)
            | FlashingCommand::SelectAllTargetPorts => {}
        }
        cx.notify();
    }

    fn choose_comparison(&mut self, cx: &mut Context<Self>) {
        if self.phoenix || !self.can_configure() || self.firmware.is_none() {
            return;
        }
        self.picking = true;
        let picked = super::picker::choose_firmware(self.firmware.clone(), cx);
        cx.spawn(async move |panel, cx| {
            let result = picked.await;
            let _ = panel.update(cx, |panel, cx| {
                panel.picking = false;
                match result {
                    Ok(Some(path)) => panel.start_native_work(NativeWork::Compare(path), cx),
                    Err(error) => panel.append(
                        t!("flashing.log.pick_failed", error = error),
                        Tone::Danger,
                        Instant::now(),
                    ),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn extract_single_partition(&mut self, partition: String, cx: &mut Context<Self>) {
        if self.phoenix || !self.can_configure() || !self.source.ready() {
            return;
        }
        let Some(firmware) = self.firmware.clone() else {
            return;
        };
        let parent = firmware
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .or_else(dirs::download_dir)
            .or_else(dirs::desktop_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let safe = sanitize_filename(&partition);
        let output = unique_output_file(&parent, &safe, "img");
        self.start_native_work(NativeWork::ExtractPartition { partition, output }, cx);
    }

    fn choose_raw_image(&mut self, cx: &mut Context<Self>) {
        if self.phoenix || !self.can_configure() || self.firmware.is_none() {
            return;
        }
        self.picking = true;
        let picked = super::picker::choose_any_image(
            t!("flashing.native.raw_flash_title"),
            self.firmware.clone(),
            cx,
        );
        cx.spawn(async move |panel, cx| {
            let result = picked.await;
            let _ = panel.update(cx, |panel, cx| {
                panel.picking = false;
                match result {
                    Ok(Some(raw_image)) => {
                        let Some(path) = panel.firmware.clone() else {
                            return;
                        };
                        let post_action = panel.post_action.to_aw();
                        panel.begin_native_scan(
                            NativeScanIntent::BurnRaw {
                                path,
                                raw_image,
                                post_action,
                            },
                            cx,
                        );
                    }
                    Err(error) => panel.append(
                        t!("flashing.log.pick_failed", error = error),
                        Tone::Danger,
                        Instant::now(),
                    ),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_convert_output(&mut self, target: shellrs_aw::ConvertTarget, cx: &mut Context<Self>) {
        if self.phoenix || !self.can_configure() || !self.source.ready() {
            return;
        }
        let Some(firmware) = self.firmware.clone() else {
            return;
        };
        let stem = firmware
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("firmware");
        let default_name = format!("{stem}_{}", target.file_suffix());
        let dir = firmware
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .or_else(dirs::download_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        self.picking = true;
        let picked = cx.prompt_for_new_path(&dir, Some(&default_name));
        cx.spawn(async move |panel, cx| {
            let result = picked.await;
            let _ = panel.update(cx, |panel, cx| {
                panel.picking = false;
                match result {
                    Ok(Ok(Some(output))) => {
                        panel.start_native_work(NativeWork::Convert { target, output }, cx);
                    }
                    Ok(Err(error)) => panel.append(
                        t!("flashing.log.pick_failed", error = error),
                        Tone::Danger,
                        Instant::now(),
                    ),
                    Err(error) => panel.append(
                        t!("flashing.log.pick_failed", error = error),
                        Tone::Danger,
                        Instant::now(),
                    ),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_replace_and_repack(&mut self, partition: String, cx: &mut Context<Self>) {
        if self.phoenix || !self.can_configure() || !self.source.ready() {
            return;
        }
        let Some(firmware) = self.firmware.clone() else {
            return;
        };
        self.picking = true;
        let picked = super::picker::choose_any_image(
            t!("flashing.native.replace_pick_title", partition = partition),
            self.firmware.clone(),
            cx,
        );
        cx.spawn(async move |panel, cx| {
            let result = picked.await;
            let _ = panel.update(cx, |panel, cx| {
                panel.picking = false;
                match result {
                    Ok(Some(replacement)) => {
                        let dir = firmware
                            .parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .map(PathBuf::from)
                            .or_else(dirs::download_dir)
                            .unwrap_or_else(|| PathBuf::from("."));
                        let stem = firmware
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("firmware");
                        let default_name =
                            format!("{stem}_{}_repacked.img", sanitize_filename(&partition));
                        panel.picking = true;
                        let save = cx.prompt_for_new_path(&dir, Some(&default_name));
                        cx.spawn(async move |panel, cx| {
                            let save_res = save.await;
                            let _ = panel.update(cx, |panel, cx| {
                                panel.picking = false;
                                match save_res {
                                    Ok(Ok(Some(output))) => {
                                        panel.start_native_work(
                                            NativeWork::Repack {
                                                partition,
                                                replacement,
                                                output,
                                            },
                                            cx,
                                        );
                                    }
                                    Ok(Err(error)) => panel.append(
                                        t!("flashing.log.pick_failed", error = error),
                                        Tone::Danger,
                                        Instant::now(),
                                    ),
                                    Err(error) => panel.append(
                                        t!("flashing.log.pick_failed", error = error),
                                        Tone::Danger,
                                        Instant::now(),
                                    ),
                                    _ => {}
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    }
                    Err(error) => panel.append(
                        t!("flashing.log.pick_failed", error = error),
                        Tone::Danger,
                        Instant::now(),
                    ),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn begin_native_scan(&mut self, intent: NativeScanIntent, cx: &mut Context<Self>) {
        if self.closed || self.phoenix || self.native_task.is_some() || self.native_scan.is_some() {
            return;
        }
        let scanner = self.native_scanner.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(scanner());
        });
        self.native_scan = Some(receiver);
        self.native_scan_intent = Some(intent);
        cx.notify();
    }

    fn start_manual_native_burn(&mut self, cx: &mut Context<Self>) {
        if self.closed
            || self.phoenix
            || self.picking
            || self.native_task.is_some()
            || self.native_scan.is_some()
            || crate::app_lock::is_locked(cx)
        {
            return;
        }
        let Some(plan) = self.native_plan() else {
            return;
        };
        self.native_attempted
            .extend(self.fel_devices.iter().cloned());
        self.begin_native_scan(NativeScanIntent::Burn(plan), cx);
    }

    fn refresh_native_ports(&mut self, cx: &mut Context<Self>) {
        self.begin_native_scan(NativeScanIntent::ListOnly, cx);
    }

    fn can_manual_native_flash(&self) -> bool {
        !self.phoenix && self.native_plan().is_some() && !self.fel_devices.is_empty()
    }

    fn native_plan(&self) -> Option<NativePlan> {
        if self.phoenix
            || !self.can_wait()
            || self.phase != Phase::Ready
            || self.capabilities.is_none()
            || self.run.is_some()
            || self.retiring.is_some()
            || !self.supports_mode(self.mode)
        {
            return None;
        }
        let mode = if self.partition_mode {
            let names: Vec<String> = self
                .partitions
                .iter()
                .filter(|part| self.selected_partitions.contains(&part.index))
                .map(|part| part.name.clone())
                .collect();
            if names.is_empty() || names.len() != self.selected_partitions.len() {
                return None;
            }
            shellrs_aw::Mode::Selected(names)
        } else {
            match self.mode {
                EraseMode::KeepData => shellrs_aw::Mode::KeepData,
                EraseMode::EraseLogical => shellrs_aw::Mode::EraseLogical,
                EraseMode::EraseAll => shellrs_aw::Mode::EraseAll,
            }
        };
        Some(NativePlan {
            path: self.firmware.clone()?,
            revision: self.source.revision()?.clone(),
            mode,
            ports: Vec::new(),
            verify: self.verify,
            post_action: self.post_action.to_aw(),
        })
    }

    fn reset_native_auto(&mut self) {
        self.native_attempted.clear();
        self.native_scan = None;
        self.native_scan_intent = None;
    }

    fn native_auto_ready(&self) -> bool {
        !self.phoenix
            && self.auto_flash
            && self.native_plan().is_some()
            && self
                .fel_devices
                .iter()
                .any(|instance| !self.native_attempted.contains(instance))
    }

    fn begin_auto_native_burn(&mut self, cx: &App) -> bool {
        if self.closed
            || self.phoenix
            || self.picking
            || self.native_task.is_some()
            || self.native_scan.is_some()
            || crate::app_lock::is_locked(cx)
            || !self.native_auto_ready()
        {
            return false;
        }
        let Some(plan) = self.native_plan() else {
            return false;
        };
        let scanner = self.native_scanner.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(scanner());
        });
        self.native_attempted
            .extend(self.fel_devices.iter().cloned());
        self.native_scan = Some(receiver);
        self.native_scan_intent = Some(NativeScanIntent::Burn(plan));
        true
    }

    fn poll_native_scan(&mut self, cx: &mut Context<Self>) -> bool {
        let result = {
            let Some(receiver) = &self.native_scan else {
                return false;
            };
            match receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    Err(t!("flashing.partitions.interrupted").to_string())
                }
            }
        };
        self.native_scan = None;
        let Some(intent) = self.native_scan_intent.take() else {
            return true;
        };
        if self.closed {
            return true;
        }
        match result {
            Ok(ports) => {
                self.detected_ports = ports.clone();
                let active_labels: BTreeSet<String> = ports.iter().map(port_label).collect();
                self.excluded_ports
                    .retain(|label| active_labels.contains(label));
                match intent {
                    NativeScanIntent::ListOnly => {}
                    NativeScanIntent::Burn(mut plan) => {
                        let current = self.native_plan().map(|current| NativePlan {
                            ports: plan.ports.clone(),
                            ..current
                        });
                        if current.as_ref() != Some(&plan) || self.fel_devices.is_empty() {
                            return true;
                        }
                        if ports.is_empty() {
                            self.append(
                                t!("flashing.native.log.no_device"),
                                Tone::Danger,
                                Instant::now(),
                            );
                        } else {
                            let selected: Vec<_> = ports
                                .into_iter()
                                .filter(|port| !self.excluded_ports.contains(&port_label(port)))
                                .collect();
                            if selected.is_empty() {
                                self.append(
                                    t!("flashing.native.log.no_selected_ports"),
                                    Tone::Warning,
                                    Instant::now(),
                                );
                            } else if selected.len() > super::model::MAX_DEVICES as usize {
                                self.append(
                                    t!("flashing.native.too_many"),
                                    Tone::Danger,
                                    Instant::now(),
                                );
                            } else {
                                plan.ports = selected;
                                self.start_native_work(NativeWork::Burn(plan), cx);
                            }
                        }
                    }
                    NativeScanIntent::BurnRaw {
                        path,
                        raw_image,
                        post_action,
                    } => {
                        if self.firmware.as_ref() != Some(&path) {
                            return true;
                        }
                        if ports.is_empty() {
                            self.append(
                                t!("flashing.native.log.no_device"),
                                Tone::Danger,
                                Instant::now(),
                            );
                        } else {
                            let selected: Vec<_> = ports
                                .into_iter()
                                .filter(|port| !self.excluded_ports.contains(&port_label(port)))
                                .collect();
                            if selected.is_empty() {
                                self.append(
                                    t!("flashing.native.log.no_selected_ports"),
                                    Tone::Warning,
                                    Instant::now(),
                                );
                            } else if selected.len() > super::model::MAX_DEVICES as usize {
                                self.append(
                                    t!("flashing.native.too_many"),
                                    Tone::Danger,
                                    Instant::now(),
                                );
                            } else {
                                self.start_native_work(
                                    NativeWork::BurnRaw {
                                        raw_image,
                                        ports: selected,
                                        post_action,
                                    },
                                    cx,
                                );
                            }
                        }
                    }
                }
            }
            Err(error) => self.append(
                t!("flashing.native.log.failed", error = error),
                Tone::Danger,
                Instant::now(),
            ),
        }
        true
    }

    fn start_native_work(&mut self, work: NativeWork, cx: &mut Context<Self>) {
        if self.closed
            || self.phoenix
            || !self.can_configure()
            || !self.source.ready()
            || self.source_reload_pending
        {
            return;
        }
        let Some(path) = self.firmware.clone() else {
            return;
        };
        if matches!(work, NativeWork::Burn(_) | NativeWork::BurnRaw { .. }) {
            self.begin_attempt(Instant::now());
            self.phase = Phase::Burning;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancel.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let tx = sender.clone();
        self.native_work = Some(work.clone());
        std::thread::spawn(move || {
            let emit = |text: String, tone: Tone| {
                let _ = tx.send(NativeWorkEvent::Log(text, tone));
            };
            let result = match work {
                NativeWork::Inspect => (|| -> Result<(), String> {
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    emit(
                        t!("flashing.native.log.inspect_start").to_string(),
                        Tone::Muted,
                    );
                    let firmware = shellrs_aw::Firmware::open(&path)?;
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    let parts = firmware.partitions()?;
                    let issues = firmware.verify();
                    if !issues.is_empty() {
                        return Err(issues.join("; "));
                    }
                    emit(
                        t!(
                            "flashing.native.log.inspect_ok",
                            version = format!("{:x}", firmware.version),
                            entries = firmware.entries().len(),
                            partitions = parts.len()
                        )
                        .to_string(),
                        Tone::Success,
                    );
                    for part in &parts {
                        if cancel_worker.load(Ordering::Acquire) {
                            return Err("cancelled".into());
                        }
                        emit(
                            t!(
                                "flashing.native.log.partition",
                                name = part.name,
                                offset = format_bytes(part.offset),
                                size = format_bytes(part.size)
                            )
                            .to_string(),
                            Tone::Muted,
                        );
                    }
                    Ok(())
                })(),
                NativeWork::Compare(other) => (|| -> Result<(), String> {
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    let firmware = shellrs_aw::Firmware::open(&path)?;
                    let other_firmware = shellrs_aw::Firmware::open(&other)?;
                    let differences =
                        firmware.compare_cancellable(&other_firmware, &cancel_worker)?;
                    emit(
                        t!(
                            "flashing.native.compared",
                            count = differences.len(),
                            path = other.display()
                        )
                        .to_string(),
                        Tone::Normal,
                    );
                    for change in differences {
                        emit(format_partition_change(&change), Tone::Muted);
                    }
                    Ok(())
                })(),
                NativeWork::Extract => (|| -> Result<(), String> {
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    let firmware = shellrs_aw::Firmware::open(&path)?;
                    let directory = create_extract_directory(&path)?;
                    emit(
                        t!(
                            "flashing.native.log.extract_start",
                            path = directory.display()
                        )
                        .to_string(),
                        Tone::Muted,
                    );
                    firmware.extract_all_cancellable(&directory.join("entries"), &cancel_worker)?;
                    let parts = firmware.partitions()?;
                    for part in &parts {
                        if cancel_worker.load(Ordering::Acquire) {
                            return Err("cancelled".into());
                        }
                        if part.entry.is_some() {
                            let safe: String = part
                                .name
                                .chars()
                                .map(|ch| {
                                    if ch.is_ascii_alphanumeric() || "._-".contains(ch) {
                                        ch
                                    } else {
                                        '_'
                                    }
                                })
                                .collect();
                            firmware.extract_partition_cancellable(
                                &part.name,
                                &directory.join("partitions").join(format!("{safe}.img")),
                                &cancel_worker,
                            )?;
                        }
                    }
                    emit(
                        t!("flashing.native.log.extract_ok", path = directory.display())
                            .to_string(),
                        Tone::Success,
                    );
                    Ok(())
                })(),
                NativeWork::ExtractPartition { partition, output } => (|| -> Result<(), String> {
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    emit(
                        t!(
                            "flashing.native.log.extract_partition_start",
                            partition = partition,
                            path = output.display()
                        )
                        .to_string(),
                        Tone::Muted,
                    );
                    let firmware = shellrs_aw::Firmware::open(&path)?;
                    let size = firmware.extract_partition_cancellable(
                        &partition,
                        &output,
                        &cancel_worker,
                    )?;
                    emit(
                        t!(
                            "flashing.native.log.extract_partition_ok",
                            partition = partition,
                            size = format_bytes(size),
                            path = output.display()
                        )
                        .to_string(),
                        Tone::Success,
                    );
                    Ok(())
                })(),
                NativeWork::Convert { target, output } => (|| -> Result<(), String> {
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    emit(
                        t!("flashing.native.log.convert_start", path = output.display())
                            .to_string(),
                        Tone::Muted,
                    );
                    let firmware = shellrs_aw::Firmware::open(&path)?;
                    let summary =
                        firmware.convert_to_raw(target, &output, &cancel_worker, &mut |_, _| {})?;
                    emit(
                        t!(
                            "flashing.native.log.convert_ok",
                            path = output.display(),
                            size = format_bytes(summary.output_size),
                            partitions = summary.partitions_written,
                            offset = summary.logic_offset_sectors
                        )
                        .to_string(),
                        Tone::Success,
                    );
                    Ok(())
                })(),
                NativeWork::Repack {
                    partition,
                    replacement,
                    output,
                } => (|| -> Result<(), String> {
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    emit(
                        t!(
                            "flashing.native.log.repack_start",
                            partition = partition,
                            path = output.display()
                        )
                        .to_string(),
                        Tone::Muted,
                    );
                    let firmware = shellrs_aw::Firmware::open(&path)?;
                    let summary = firmware.repack_with_replacements(
                        &[(partition, replacement)],
                        &output,
                        &cancel_worker,
                        &mut |_, _| {},
                    )?;
                    emit(
                        t!(
                            "flashing.native.log.repack_ok",
                            path = output.display(),
                            size = format_bytes(summary.output_size),
                            entries = summary.total_entries
                        )
                        .to_string(),
                        Tone::Success,
                    );
                    Ok(())
                })(),
                NativeWork::Burn(plan) => (|| -> Result<(), String> {
                    let _lease = super::process::ConsoleLease::acquire()?;
                    super::tool_conflict::check()?;
                    let firmware = shellrs_aw::Firmware::open_for_flash(&path)?;
                    let ports = plan.ports;
                    let live = shellrs_aw::scan()?;
                    if !ports.iter().all(|port| live.contains(port))
                        || source::check_revision(&path, &plan.revision).is_err()
                    {
                        return Err(t!("flashing.native.changed").to_string());
                    }
                    emit(
                        t!("flashing.native.log.burn_start", devices = ports.len()).to_string(),
                        Tone::Normal,
                    );
                    let options = shellrs_aw::Options {
                        mode: plan.mode,
                        verify: plan.verify,
                        post_action: plan.post_action,
                    };
                    let mut percentages = vec![None; ports.len()];
                    let mut last_emit: Vec<Option<Instant>> = vec![None; ports.len()];
                    let results = shellrs_aw::run_many(
                        ports.clone(),
                        &firmware,
                        &options,
                        &cancel_worker,
                        &mut |port, event| {
                            forward_aw_event(
                                &ports,
                                &port,
                                event,
                                &mut percentages,
                                &mut last_emit,
                                &tx,
                            );
                        },
                    );
                    let failures: Vec<String> = results
                        .into_iter()
                        .filter_map(|(port, result)| {
                            result
                                .err()
                                .map(|error| format!("{}: {error}", port_label(&port)))
                        })
                        .collect();
                    if failures.is_empty() {
                        Ok(())
                    } else {
                        Err(failures.join("; "))
                    }
                })(),
                NativeWork::BurnRaw {
                    raw_image,
                    ports,
                    post_action,
                } => (|| -> Result<(), String> {
                    let _lease = super::process::ConsoleLease::acquire()?;
                    super::tool_conflict::check()?;
                    let firmware = shellrs_aw::Firmware::open_for_flash(&path)?;
                    let live = shellrs_aw::scan()?;
                    if !ports.iter().all(|port| live.contains(port)) {
                        return Err(t!("flashing.native.changed").to_string());
                    }
                    emit(
                        t!(
                            "flashing.native.log.raw_start",
                            devices = ports.len(),
                            path = raw_image.display()
                        )
                        .to_string(),
                        Tone::Normal,
                    );
                    let options = shellrs_aw::RawOptions {
                        logic_offset: None,
                        command_mode: false,
                        post_action,
                    };
                    let mut percentages = vec![None; ports.len()];
                    let mut last_emit: Vec<Option<Instant>> = vec![None; ports.len()];
                    let results = shellrs_aw::run_raw_many(
                        ports.clone(),
                        &firmware,
                        &raw_image,
                        &options,
                        &cancel_worker,
                        &mut |port, event| {
                            forward_aw_event(
                                &ports,
                                &port,
                                event,
                                &mut percentages,
                                &mut last_emit,
                                &tx,
                            );
                        },
                    );
                    let failures: Vec<String> = results
                        .into_iter()
                        .filter_map(|(port, result)| {
                            result
                                .err()
                                .map(|error| format!("{}: {error}", port_label(&port)))
                        })
                        .collect();
                    if failures.is_empty() {
                        Ok(())
                    } else {
                        Err(failures.join("; "))
                    }
                })(),
            };
            let _ = sender.send(NativeWorkEvent::Done(result));
        });
        self.native_task = Some(receiver);
        self.native_cancel = Some(cancel);
        cx.notify();
    }

    fn poll_native_work(&mut self) -> bool {
        let mut changed = false;
        while let Some(receiver) = &self.native_task {
            let event = match receiver.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    NativeWorkEvent::Done(Err(t!("flashing.partitions.interrupted").to_string()))
                }
            };
            changed = true;
            match event {
                NativeWorkEvent::Progress(parsed) => self.progress.apply_at(parsed, Instant::now()),
                NativeWorkEvent::Log(text, tone) => {
                    self.append(text, tone, Instant::now());
                }
                NativeWorkEvent::Done(result) => {
                    self.native_task = None;
                    self.native_cancel = None;
                    let burning = matches!(
                        self.native_work.take(),
                        Some(NativeWork::Burn(_) | NativeWork::BurnRaw { .. })
                    );
                    if burning {
                        self.last_duration = self.burn_started.take().map(|start| start.elapsed());
                        self.last_result = Some(result.is_ok());
                        self.progress.interrupt_active(Instant::now());
                        self.phase = Phase::Ready;
                        self.mark_background_activity();
                    }
                    match result {
                        Ok(()) if burning => self.append(
                            t!("flashing.native.log.burn_ok").to_string(),
                            Tone::Success,
                            Instant::now(),
                        ),
                        Ok(()) => {}
                        Err(error) if error == "cancelled" => self.append(
                            t!("flashing.native.log.cancelled").to_string(),
                            Tone::Muted,
                            Instant::now(),
                        ),
                        Err(error) => self.append(
                            if burning {
                                t!("flashing.native.log.burn_failed", error = error).to_string()
                            } else {
                                t!("flashing.native.log.failed", error = error).to_string()
                            },
                            Tone::Danger,
                            Instant::now(),
                        ),
                    }
                }
            }
        }
        changed
    }

    fn native_toolbar(&self, cx: &App) -> impl IntoElement {
        let busy = self.native_task.is_some() || self.native_scan.is_some();
        let adb_ready = self.can_reboot();
        let device_count = self.fel_devices.len();
        let detected = !busy && device_count > 0;
        let status = if busy {
            t!("flashing.native.running")
        } else if device_count > 0 {
            t!("flashing.native.devices", count = device_count)
        } else {
            t!("flashing.native.hint")
        };
        h_flex()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_2()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h_6()
                    .px_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if busy {
                        cx.theme().info.opacity(0.35)
                    } else if detected {
                        cx.theme().success.opacity(0.45)
                    } else {
                        cx.theme().border
                    })
                    .bg(if busy {
                        cx.theme().info.opacity(0.08)
                    } else if detected {
                        cx.theme().success.opacity(0.08)
                    } else {
                        cx.theme().group_box
                    })
                    .items_center()
                    .gap_2()
                    .child(if busy {
                        Spinner::new().xsmall().into_any_element()
                    } else {
                        div()
                            .size_1p5()
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(if detected {
                                cx.theme().success
                            } else {
                                cx.theme().muted_foreground.opacity(0.6)
                            })
                            .into_any_element()
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("flashing.native.title")),
                    )
                    .child(div().h_3().w(px(1.)).flex_shrink_0().bg(cx.theme().border))
                    .child(
                        div()
                            .id("flashing-native-status")
                            .test_support()
                            .aria_label(status.clone())
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(if detected {
                                cx.theme().success
                            } else if busy {
                                cx.theme().foreground
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(status),
                    ),
            )
            .child(
                Toolbar::new("flashing-native-header-toolbar")
                    .small()
                    .flex_wrap()
                    .min_h_0()
                    .p_0()
                    .gap_1p5()
                    .when(busy, |bar| {
                        bar.content(
                            self.command_button(
                                "flashing-native-stop",
                                t!("flashing.native.stop"),
                                FlashingCommand::Stop,
                                false,
                            )
                            .small()
                            .danger()
                            .icon(CatalogIcon::Square),
                        )
                    })
                    .when(!self.auto_flash && !busy, |bar| {
                        bar.content(
                            self.command_button(
                                "flashing-native-start",
                                t!("flashing.native.start_burn"),
                                FlashingCommand::StartNativeFlash,
                                !self.can_manual_native_flash(),
                            )
                            .small()
                            .primary()
                            .icon(CatalogIcon::Play)
                            .tooltip(t!("flashing.native.start_burn_tooltip")),
                        )
                    })
                    .when(
                        !busy && (self.detected_ports.len() > 1 || (!self.auto_flash && device_count > 0)),
                        |bar| {
                            let ports = self.detected_ports.clone();
                            let excluded = self.excluded_ports.clone();
                            let total = ports.len().max(device_count);
                            let selected = if ports.is_empty() {
                                total
                            } else {
                                ports
                                    .iter()
                                    .filter(|p| !excluded.contains(&port_label(p)))
                                    .count()
                            };
                            let dispatch = self.dispatch.clone();
                            bar.content(
                                Button::new("flashing-native-ports")
                                    .small()
                                    .outline()
                                    .icon(CatalogIcon::Cpu)
                                    .label(t!(
                                        "flashing.native.ports",
                                        selected = selected,
                                        total = total
                                    ))
                                    .dropdown_menu(move |mut menu, _, _| {
                                        for port in &ports {
                                            let label = port_label(port);
                                            let checked = !excluded.contains(&label);
                                            let target = label.clone();
                                            let dispatch = dispatch.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(label)
                                                    .checked(checked)
                                                    .on_click(move |_, window, cx| {
                                                        dispatch.dispatch_action(
                                                            &FlashingAction(
                                                                FlashingCommand::ToggleTargetPort(
                                                                    target.clone(),
                                                                ),
                                                            ),
                                                            window,
                                                            cx,
                                                        );
                                                    }),
                                            );
                                        }
                                        if !ports.is_empty() {
                                            let dispatch_all = dispatch.clone();
                                            menu = menu.separator().item(
                                                PopupMenuItem::new(t!("flashing.native.ports_all"))
                                                    .on_click(move |_, window, cx| {
                                                        dispatch_all.dispatch_action(
                                                            &FlashingAction(
                                                                FlashingCommand::SelectAllTargetPorts,
                                                            ),
                                                            window,
                                                            cx,
                                                        );
                                                    }),
                                            );
                                        }
                                        let dispatch_refresh = dispatch.clone();
                                        menu.item(
                                            PopupMenuItem::new(t!("android.refresh"))
                                                .icon(CatalogIcon::RefreshCw)
                                                .on_click(move |_, window, cx| {
                                                    dispatch_refresh.dispatch_action(
                                                        &FlashingAction(
                                                            FlashingCommand::RefreshNativePorts,
                                                        ),
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                        )
                                    }),
                            )
                        },
                    )
                    .content(
                        self.command_button(
                            "flashing-native-adb",
                            t!("flashing.native.adb"),
                            FlashingCommand::StartViaAdb,
                            !adb_ready,
                        )
                        .small()
                        .outline()
                        .icon(CatalogIcon::Zap)
                        .tooltip(t!("flashing.native.adb_tooltip")),
                    )
                    .content(
                        self.command_button(
                            "flashing-native-key",
                            t!("flashing.key.button"),
                            FlashingCommand::OpenKeyManager,
                            false,
                        )
                        .small()
                        .outline()
                        .icon(CatalogIcon::KeyRound)
                        .tooltip(t!("flashing.key.button_tooltip")),
                    )
                    .content(div().h_3p5().w(px(1.)).mx_0p5().bg(cx.theme().border))
                    .content(self.reset_layout_button().small()),
            )
    }

    fn reset_layout_button(&self) -> Button {
        self.command_button(
            "flashing-reset-layout",
            t!("flashing.layout.reset"),
            FlashingCommand::ResetLayout,
            false,
        )
        .xsmall()
        .ghost()
        .icon(CatalogIcon::RotateCcw)
    }

    fn create_split(cx: &mut Context<Self>) -> (Entity<ResizableState>, Subscription) {
        let split = cx.new(|_| ResizableState::default());
        let subscription = cx.subscribe(&split, |this, state, event: &ResizablePanelEvent, cx| {
            if matches!(event, ResizablePanelEvent::Resized)
                && let Some(&log_width) = state.read(cx).sizes().get(1)
            {
                let width = f32::from(log_width).clamp(MIN_LOG_WIDTH, MAX_LOG_WIDTH);
                this.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_log_width = Some(width), cx);
                });
            }
        });
        (split, subscription)
    }

    fn persist_selected_partitions(&self, cx: &mut Context<Self>) {
        let names: Vec<String> = self
            .partitions
            .iter()
            .filter(|part| self.selected_partitions.contains(&part.index))
            .map(|part| part.name.clone())
            .collect();
        self.settings.update(cx, |store, cx| {
            store.update(|settings| settings.flashing_selected_partitions = names, cx);
        });
    }

    fn open_tool_directory(&mut self) {
        let Some(dir) = &self.tool_dir else {
            return;
        };
        #[cfg(windows)]
        {
            if let Err(error) = std::process::Command::new("explorer").arg(dir).spawn() {
                self.append(
                    t!("flashing.tool.open_failed", error = error.to_string()),
                    Tone::Danger,
                    Instant::now(),
                );
            }
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
        }
    }

    fn save_log(&mut self, cx: &mut Context<Self>) {
        let content = self.full_log_text();
        if content.trim().is_empty() {
            return;
        }
        let filename = format!(
            "flashing-{}.log",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        );
        let chosen = cx.prompt_for_new_path(
            &dirs::download_dir().unwrap_or_else(std::env::temp_dir),
            Some(&filename),
        );
        cx.spawn(async move |panel, cx| {
            let result = chosen.await;
            let message = match result {
                Ok(Ok(Some(path))) => {
                    let display = path.display().to_string();
                    match cx
                        .background_spawn(async move { std::fs::write(path, content) })
                        .await
                    {
                        Ok(()) => Some((t!("flashing.log.saved", path = display), Tone::Success)),
                        Err(error) => Some((
                            t!("flashing.log.save_failed", error = error.to_string()),
                            Tone::Danger,
                        )),
                    }
                }
                Ok(Err(error)) => Some((
                    t!("flashing.log.save_failed", error = error.to_string()),
                    Tone::Danger,
                )),
                _ => None,
            };
            if let Some((text, tone)) = message {
                let _ = panel.update(cx, |panel, cx| {
                    panel.append(text, tone, Instant::now());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn kill_conflicting_tools(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |panel, cx| {
            let result = cx
                .background_spawn(async { super::tool_conflict::terminate_conflicts() })
                .await;
            let _ = panel.update(cx, |panel, cx| {
                match result {
                    Ok(count) => {
                        panel.conflicting_tools.clear();
                        panel.append(
                            t!("flashing.tool.killed", count = count),
                            Tone::Success,
                            Instant::now(),
                        );
                        panel.partition_error = None;
                        panel.source_retry_at = None;
                        if panel.firmware.is_some() && panel.tool_dir.is_some() {
                            if panel.partitions.is_empty() {
                                panel.phase = Phase::ReadingFirmware;
                            } else {
                                panel.configure_wait();
                            }
                        }
                    }
                    Err(error) => {
                        panel.append(
                            t!("flashing.tool.kill_failed", error = error),
                            Tone::Danger,
                            Instant::now(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_conflicts(&mut self) {
        if let Ok(conflicts) = super::tool_conflict::conflict_names() {
            self.conflicting_tools = conflicts;
        }
    }

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.partition_search_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t!("flashing.partitions.search_placeholder"))
            });
            let sub = cx.subscribe_in(&input, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.partition_filter = state.read(cx).value().trim().to_lowercase();
                    cx.notify();
                }
            });
            self.partition_search_input = Some(input);
            self._input_subscriptions.push(sub);
        }
        if self.log_search_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder(t!("flashing.log.search_placeholder"))
            });
            let sub = cx.subscribe_in(&input, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.log_filter = state.read(cx).value().trim().to_lowercase();
                    cx.notify();
                }
            });
            self.log_search_input = Some(input);
            self._input_subscriptions.push(sub);
        }
    }

    fn choose_tool_directory(&mut self, cx: &mut Context<Self>) {
        if !self.can_choose_tool() {
            return;
        }
        self.picking = true;
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("flashing.tool.choose")),
        });
        cx.spawn(async move |panel, cx| {
            let result = picked.await;
            let _ = panel.update(cx, |panel, cx| {
                if !panel.picking {
                    return;
                }
                panel.picking = false;
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            panel.select_tool_directory(path, cx);
                        }
                    }
                    Ok(Err(error)) => panel.append(
                        t!("flashing.log.pick_failed", error = error.to_string()),
                        Tone::Danger,
                        Instant::now(),
                    ),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_tool_directory(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !super::process::is_tool_dir(&path) {
            self.append(
                t!("flashing.tool.invalid", path = path.display()),
                Tone::Danger,
                Instant::now(),
            );
            return;
        }
        self.tool_dir = Some(path.clone());
        self.partitions.clear();
        self.selected_partitions.clear();
        self.partition_error = None;
        self.capabilities = None;
        self.phase = if self.firmware.is_some() {
            Phase::ReadingFirmware
        } else {
            Phase::NoFirmware
        };
        self.append(
            t!("flashing.tool.ready", path = path.display()),
            Tone::Normal,
            Instant::now(),
        );
        self.settings.update(cx, |store, cx| {
            store.update(|settings| settings.flashing_tool_directory = Some(path), cx);
        });
    }

    fn choose_firmware(&mut self, cx: &mut Context<Self>) {
        if (self.phoenix && self.tool_dir.is_none()) || !self.can_configure() {
            return;
        }
        let was_waiting = self.phase.is_waiting();
        if was_waiting {
            self.retire_listener();
            self.phase = Phase::Ready;
        }
        self.picking = true;
        let picked = super::picker::choose_firmware(self.firmware.clone(), cx);
        cx.spawn(async move |panel, cx| {
            let result = picked.await;
            let _ = panel.update(cx, |panel, cx| {
                if !panel.picking {
                    return;
                }
                panel.picking = false;
                match result {
                    Ok(Some(path)) => panel.select_firmware(path, cx),
                    Err(error) => panel.append(
                        t!("flashing.log.pick_failed", error = error.to_string()),
                        Tone::Danger,
                        Instant::now(),
                    ),
                    _ => {}
                }
                if was_waiting && panel.phase == Phase::Ready {
                    panel.configure_wait();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_firmware(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("img"))
        {
            self.append(
                t!("flashing.log.firmware_missing", path = path.display()),
                Tone::Danger,
                Instant::now(),
            );
            return;
        }
        self.retire_listener();
        self.source = SourceState::default();
        self.source_probe = None;
        self.next_source_probe = Instant::now();
        self.source_reload_pending = false;
        self.source_retry_at = None;
        self.source_partition_names = None;
        self.reset_native_auto();
        self.firmware = Some(path.clone());
        self.settings.update(cx, |store, cx| {
            store.update(
                |settings| {
                    settings.flashing_firmware_path = Some(path.clone());
                    settings.flashing_recent_firmwares.insert(0, path.clone());
                },
                cx,
            );
        });
        self.partitions.clear();
        self.selected_partitions.clear();
        self.partition_error = None;
        self.capabilities = None;
        self.last_result = None;
        self.last_duration = None;
        self.burn_log_started = None;
        self.burn_started = None;
        self.progress.clear();
        self.append(
            t!("flashing.log.firmware_selected", path = path.display()),
            Tone::Normal,
            Instant::now(),
        );
        self.phase = Phase::ReadingFirmware;
        cx.notify();
    }

    fn retire_listener(&mut self) {
        self.stop_process();
        self.device_lost_at = None;
        self.receiver = None;
        if let Some(run) = self.run.take() {
            self.retiring = Some(run);
        }
    }

    fn configure_wait(&mut self) {
        if self.source_partition_names.is_some() {
            self.source_partition_names = Some(
                self.partitions
                    .iter()
                    .filter(|part| self.selected_partitions.contains(&part.index))
                    .map(|part| part.name.clone())
                    .collect(),
            );
        }
        self.retire_listener();
        self.progress.clear();
        self.last_result = None;
        self.last_duration = None;
        if self.firmware.is_none() {
            self.phase = Phase::NoFirmware;
        } else if self.phoenix && self.can_wait() {
            self.phase = Phase::Waiting;
            self.restart_at = Some(Instant::now());
        } else {
            self.phase = Phase::Ready;
        }
    }

    fn start_wait(&mut self, cx: &mut Context<Self>) {
        if !self.phoenix || !self.can_wait() || self.retiring.is_some() {
            return;
        }
        let Some(revision) = self.source.revision().cloned() else {
            return;
        };
        let Some(tool_dir) = self.tool_dir.clone() else {
            self.phase = Phase::Failed;
            self.append(
                t!("flashing.log.tool_missing"),
                Tone::Danger,
                Instant::now(),
            );
            cx.notify();
            return;
        };
        let Some(firmware) = self.firmware.clone() else {
            self.phase = Phase::NoFirmware;
            cx.notify();
            return;
        };
        if self.run.is_some() {
            return;
        }
        let rearming = self.phase.is_waiting();
        self.listening = false;
        self.wait_timed_out = false;
        self.phase = Phase::Waiting;
        self.burn_started = None;
        if !rearming {
            self.append(t!("flashing.log.waiting"), Tone::Muted, Instant::now());
        }
        let partitions = self
            .partition_mode
            .then(|| self.selected_partitions.iter().copied().collect());
        let (run, receiver) = start_wait(&tool_dir, &firmware, revision, self.mode, partitions);
        self.set_listener(run, receiver);
        cx.notify();
    }

    fn set_listener(&mut self, run: Run, receiver: Receiver<RunEvent>) {
        self.run = Some(run);
        self.receiver = Some(receiver);
        if !self.fel_devices.is_empty() {
            self.fel_arrived(Instant::now());
        }
    }

    fn firmware_ready(&mut self, info: FirmwareInfo, cx: &mut Context<Self>) {
        self.reset_native_auto();
        self.partitions = info.partitions;
        self.firmware_encrypted = info.encrypted;
        self.partition_error = None;
        self.conflicting_tools.clear();
        self.source_retry_at = None;
        if let Some(names) = self.source_partition_names.take() {
            let selected: BTreeSet<_> = self
                .partitions
                .iter()
                .filter(|part| names.contains(&part.name))
                .map(|part| part.index)
                .collect();
            if selected.len() == names.len() {
                self.selected_partitions = selected;
            } else {
                self.selected_partitions.clear();
                self.append(
                    t!("flashing.source.partitions_changed"),
                    Tone::Muted,
                    Instant::now(),
                );
            }
        } else {
            let saved_names = self
                .settings
                .read(cx)
                .settings()
                .flashing_selected_partitions
                .clone();
            if !saved_names.is_empty() {
                self.selected_partitions = self
                    .partitions
                    .iter()
                    .filter(|part| saved_names.iter().any(|name| name == &part.name))
                    .map(|part| part.index)
                    .collect();
            }
        }
        self.capabilities = Some(info.capabilities);
        if !self.supports_mode(self.mode) {
            self.mode = EraseMode::KeepData;
            self.settings.update(cx, |store, cx| {
                store.update(
                    |settings| settings.flashing_erase_mode = EraseMode::KeepData,
                    cx,
                )
            });
        }
        self.phase = Phase::Ready;
        self.configure_wait();
    }

    fn stop_process(&mut self) {
        if let Some(run) = &self.run {
            run.stop();
        }
        self.listening = false;
        self.restart_at = None;
    }

    fn stop_device_watch(&mut self) {
        #[cfg(windows)]
        {
            self.device_watch = None;
        }
        self.fel_devices.clear();
    }

    fn shutdown(&mut self) {
        self.closed = true;
        self.picking = false;
        self.phase = Phase::Stopped;
        self.stop_process();
        self.stop_device_watch();
        self.receiver = None;
        self.inspection_receiver = None;
        self.adb_trigger = None;
        if let Some(cancel) = self.native_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.native_task = None;
        self.native_work = None;
        self.native_scan = None;
        self.native_scan_intent = None;
        self.source_probe = None;
        self.source_reload_pending = false;
        self.source_retry_at = None;
        self.adb_run = None;
        self.run = None;
        self.inspection = None;
        self.retiring = None;
        self.burn_started = None;
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.native_cancel {
            cancel.store(true, Ordering::Release);
            self.append(t!("flashing.native.stop"), Tone::Muted, Instant::now());
            cx.notify();
            return;
        }
        if self.native_scan.take().is_some() {
            self.native_scan_intent = None;
            self.native_attempted
                .extend(self.fel_devices.iter().cloned());
            self.phase = Phase::Stopped;
            self.append(
                t!("flashing.native.log.cancelled"),
                Tone::Muted,
                Instant::now(),
            );
            cx.notify();
            return;
        }
        if !self.running() || self.is_rebooting() {
            return;
        }
        self.retire_listener();
        self.stop_device_watch();
        self.source_probe = None;
        self.source_retry_at = None;
        self.progress.interrupt_active(Instant::now());
        if let Some(started) = self.burn_started.take() {
            self.last_duration = Some(started.elapsed());
        }
        self.phase = Phase::Stopped;
        self.append(t!("flashing.log.stopped"), Tone::Muted, Instant::now());
        cx.notify();
    }

    fn start_via_adb(&mut self, target_serial: Option<String>, cx: &mut Context<Self>) {
        if self.drain_run_events() {
            cx.notify();
        }
        if !self.can_reboot() {
            return;
        }
        self.append(t!("flashing.log.adb_checking"), Tone::Muted, Instant::now());
        let (run, receiver) = start_adb_reboot(target_serial);
        self.adb_run = Some(run);
        self.adb_trigger = Some(receiver);
        cx.notify();
    }

    pub(crate) fn drain_run_events(&mut self) -> bool {
        let mut changed = false;
        for _ in 0..512 {
            let Some(receiver) = &self.receiver else {
                break;
            };
            match receiver.try_recv() {
                Ok(event) => self.handle_event(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.handle_event(RunEvent::Exited {
                    at: Instant::now(),
                    code: None,
                    stopped: false,
                }),
            }
            changed = true;
        }
        changed
    }

    fn update_source(&mut self, observation: Observation, at: Instant) -> bool {
        let initial = self.source.observation().is_none();
        if !self.source.update(observation, at) {
            return false;
        }
        if !initial || !self.source.ready() {
            if self.source_partition_names.is_none() {
                self.source_partition_names = Some(
                    self.partitions
                        .iter()
                        .filter(|part| self.selected_partitions.contains(&part.index))
                        .map(|part| part.name.clone())
                        .collect(),
                );
            }
            self.source_reload_pending = true;
        }
        true
    }

    fn poll_source(&mut self) -> bool {
        if self.phase == Phase::Stopped || self.picking {
            return false;
        }
        let mut changed = false;
        if let Some(receiver) = self.source_probe.take() {
            match receiver.try_recv() {
                Ok(observation) => changed = self.update_source(observation, Instant::now()),
                Err(TryRecvError::Empty) => self.source_probe = Some(receiver),
                Err(TryRecvError::Disconnected) => {
                    changed = self.update_source(
                        Observation::Unavailable(
                            t!("flashing.source.check_interrupted").to_string(),
                        ),
                        Instant::now(),
                    );
                }
            }
        }
        if self.source_probe.is_none()
            && Instant::now() >= self.next_source_probe
            && let Some(path) = &self.firmware
        {
            let may_acknowledge = self.run.is_none()
                && self.native_task.is_none()
                && self.inspection.is_none()
                && self.retiring.is_none()
                && !self.is_rebooting();
            self.source_probe = Some(source::probe(path.clone(), may_acknowledge));
            self.next_source_probe = Instant::now() + source::CHECK_INTERVAL;
        }
        changed
    }

    fn apply_source_reload(&mut self) -> bool {
        if !self.source_reload_pending
            || self.native_task.is_some()
            || self.progress.has_active()
            || self.is_rebooting()
            || self.phase == Phase::Stopped
        {
            return false;
        }
        let phase = if self.source.ready() {
            if !self.phoenix || self.tool_dir.is_some() {
                Phase::ReadingFirmware
            } else {
                Phase::NoFirmware
            }
        } else if matches!(
            self.source.observation(),
            Some(Observation::Missing | Observation::Unavailable(_))
        ) {
            Phase::FirmwareMissing
        } else {
            Phase::FirmwareUpdating
        };
        let changed = self.phase != phase;
        if self.source.ready() {
            self.source_reload_pending = false;
        }
        if changed || self.run.is_some() || self.inspection.is_some() {
            self.retire_listener();
            if let Some(inspection) = self.inspection.take() {
                inspection.stop();
                self.retiring = Some(inspection);
            }
            self.inspection_receiver = None;
            self.phase = phase;
            self.burn_started = None;
            self.source_retry_at = None;
            if changed {
                if let Some(message) = self.source_hint() {
                    self.append(message, Tone::Muted, Instant::now());
                } else {
                    self.append(t!("flashing.source.restored"), Tone::Muted, Instant::now());
                }
            }
        }
        changed
    }

    fn source_hint(&self) -> Option<SharedString> {
        match self.source.observation() {
            Some(Observation::Packing(_)) if self.progress.has_active() => {
                Some(t!("flashing.source.pack_after_burn"))
            }
            Some(Observation::Packing(Some(error))) => {
                Some(t!("flashing.source.pack_ack_failed", error = error))
            }
            Some(Observation::Packing(None)) => Some(t!("flashing.source.packing")),
            Some(Observation::Missing) => Some(t!("flashing.source.missing")),
            Some(Observation::Unavailable(error)) => {
                Some(t!("flashing.source.unavailable", error = error))
            }
            Some(Observation::Present(_)) if !self.source.ready() => {
                Some(t!("flashing.source.updating"))
            }
            _ if self.source_reload_pending => Some(t!("flashing.source.pending")),
            _ => None,
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let mut changed = self.drain_run_events();
        changed |= self.poll_native_work();
        changed |= self.poll_native_scan(cx);
        changed |= self.poll_source();
        changed |= self.apply_source_reload();
        #[cfg(windows)]
        if self.watch_devices
            && self.phase != Phase::Stopped
            && (!self.phoenix || (self.firmware.is_some() && self.tool_dir.is_some()))
        {
            let watch = self
                .device_watch
                .get_or_insert_with(super::device_monitor::DeviceWatch::start);
            let events: Vec<_> = watch.events().try_iter().take(512).collect();
            changed |= !events.is_empty();
            for event in events {
                self.handle_event(event);
            }
        }
        if matches!(self.phase, Phase::Preparing | Phase::Unclaimed)
            && self.fel_devices.is_empty()
            && self
                .device_lost_at
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(2))
        {
            self.phase = Phase::Waiting;
            self.burn_started = None;
            self.burn_log_started = None;
            self.device_lost_at = None;
            self.append(
                t!("flashing.log.device_removed"),
                Tone::Muted,
                Instant::now(),
            );
            changed = true;
        }
        if self.phase == Phase::Preparing
            && self
                .burn_started
                .is_some_and(|at| at.elapsed() >= DEVICE_CLAIM_NOTICE)
        {
            self.phase = Phase::Unclaimed;
            self.append(
                t!("flashing.log.device_unclaimed"),
                Tone::Muted,
                Instant::now(),
            );
            changed = true;
        }
        if self.retiring.as_ref().is_some_and(Run::is_finished) {
            self.retiring = None;
            if matches!(self.source.observation(), Some(Observation::Packing(_))) {
                self.next_source_probe = Instant::now();
            }
            changed = true;
        }
        if self.source_retry_at.is_some_and(|at| Instant::now() >= at)
            && self.source.ready()
            && !self.source_reload_pending
            && self.phase == Phase::Failed
        {
            self.source_retry_at = None;
            self.phase = Phase::ReadingFirmware;
            changed = true;
        }
        if self.phase == Phase::ReadingFirmware
            && self.inspection.is_none()
            && self.retiring.is_none()
            && self.source.ready()
            && self.source_probe.is_none()
            && self.native_task.is_none()
            && (!self.phoenix || self.tool_dir.is_some())
            && let Some(firmware) = &self.firmware
        {
            let (inspection, receiver) = inspect_firmware(self.tool_dir.as_deref(), firmware);
            self.inspection = Some(inspection);
            self.inspection_receiver = Some(receiver);
        }
        if let Some(receiver) = self.inspection_receiver.take() {
            match receiver.try_recv() {
                Ok(result) => {
                    self.inspection = None;
                    changed = true;
                    match result {
                        Ok(info) => self.firmware_ready(info, cx),
                        Err(error) => {
                            let repeated = self.partition_error.as_ref() == Some(&error);
                            self.partition_error = Some(error.clone());
                            if self.phoenix {
                                self.refresh_conflicts();
                            }
                            self.phase = Phase::Failed;
                            if self.phoenix {
                                self.source_retry_at =
                                    Some(Instant::now() + Duration::from_secs(5));
                            }
                            if !repeated {
                                self.append(
                                    if self.phoenix {
                                        t!("flashing.partitions.failed", error = error)
                                    } else {
                                        t!("flashing.native.log.failed", error = error)
                                    },
                                    Tone::Danger,
                                    Instant::now(),
                                );
                            }
                        }
                    }
                }
                Err(TryRecvError::Empty) => self.inspection_receiver = Some(receiver),
                Err(TryRecvError::Disconnected) => {
                    self.inspection = None;
                    self.partition_error = Some(t!("flashing.partitions.interrupted").to_string());
                    self.phase = Phase::Failed;
                    self.source_retry_at = Some(Instant::now() + Duration::from_secs(5));
                    changed = true;
                }
            }
        }
        if let Some(receiver) = self.adb_trigger.take() {
            match receiver.try_recv() {
                Ok(Ok(AdbReboot::Rebooted { serial, output })) => {
                    changed = true;
                    self.append(
                        t!("flashing.log.adb_reboot", serial = serial),
                        Tone::Muted,
                        Instant::now(),
                    );
                    if !output.is_empty() {
                        self.append(output, Tone::Normal, Instant::now());
                    }
                }
                Ok(Ok(AdbReboot::NoDevice)) => {
                    changed = true;
                    self.append(
                        t!("flashing.log.adb_no_device"),
                        Tone::Muted,
                        Instant::now(),
                    );
                }
                Ok(Ok(AdbReboot::MultipleDevices(devices))) => {
                    changed = true;
                    self.append(t!("flashing.adb.multiple"), Tone::Muted, Instant::now());
                    cx.emit(FlashingPanelEvent::PickAdbDevice(devices));
                }
                Ok(Err(error)) => {
                    changed = true;
                    self.append(
                        t!("flashing.log.adb_failed", error = error),
                        Tone::Danger,
                        Instant::now(),
                    );
                }
                Err(TryRecvError::Empty) => self.adb_trigger = Some(receiver),
                Err(TryRecvError::Disconnected) => changed = true,
            }
            if self.adb_trigger.is_none() {
                self.adb_run = None;
            }
        }
        if self.phoenix
            && let Some(at) = self.restart_at
            && Instant::now() >= at
            && self.retiring.is_none()
            && !self.picking
            && !self.is_rebooting()
        {
            self.restart_at = None;
            if self.firmware.is_some() && self.run.is_none() {
                self.start_wait(cx);
                changed = true;
            }
        }
        if self.burn_started.is_some() || self.progress.has_active() {
            let second = self.started.elapsed().as_secs();
            if second != self.shown_second {
                self.shown_second = second;
                changed = true;
            }
        }
        changed |= self.begin_auto_native_burn(cx);
        if changed {
            cx.notify();
        }
    }

    fn handle_event(&mut self, event: RunEvent) {
        match event {
            #[cfg(any(windows, test))]
            RunEvent::DevicesPresent { at, devices } => {
                let arrived = devices
                    .iter()
                    .any(|instance| !self.fel_devices.contains(instance));
                self.fel_devices = devices;
                self.native_attempted
                    .retain(|instance| self.fel_devices.contains(instance));
                if arrived {
                    self.fel_arrived(at);
                } else if self.fel_devices.is_empty()
                    && matches!(self.phase, Phase::Preparing | Phase::Unclaimed)
                {
                    self.device_lost_at = Some(at);
                }
            }
            #[cfg(any(windows, test))]
            RunEvent::DeviceChanged {
                at,
                instance,
                present,
            } => {
                if present {
                    if self.fel_devices.insert(instance) {
                        self.fel_arrived(at);
                    }
                } else {
                    let removed = self.fel_devices.remove(&instance);
                    self.native_attempted.remove(&instance);
                    if removed
                        && self.fel_devices.is_empty()
                        && matches!(self.phase, Phase::Preparing | Phase::Unclaimed)
                    {
                        self.device_lost_at = Some(at);
                    }
                }
            }
            #[cfg(windows)]
            RunEvent::DetectionUnavailable { at, error } => {
                self.append(
                    t!("flashing.log.device_monitor_unavailable", error = error),
                    Tone::Muted,
                    at,
                );
            }
            RunEvent::SourceChanged(observation) => {
                self.run = None;
                self.receiver = None;
                self.listening = false;
                self.source_probe = None;
                self.next_source_probe = Instant::now();
                self.update_source(observation, Instant::now());
            }
            RunEvent::Line { at, text: line } => {
                let parsed = super::parse_line(&line);
                match &parsed {
                    ParsedLine::Listening => {
                        if !self.phase.is_waiting() || self.listening {
                            return;
                        }
                        self.listening = true;
                    }
                    ParsedLine::NoDeviceTimeout if self.phase.is_waiting() => {
                        self.wait_timed_out = true;
                        return;
                    }
                    _ => {}
                }
                if line.contains("Device checkIn time is 30s") && self.phase.is_waiting() {
                    return;
                }
                if self.progress.is_activity(&parsed)
                    && (self.phase.is_waiting()
                        || matches!(self.phase, Phase::Preparing | Phase::Unclaimed))
                {
                    if self.phase.is_waiting() {
                        self.begin_attempt(at);
                    }
                    self.phase = Phase::Burning;
                    self.device_lost_at = None;
                    self.append(t!("flashing.log.device_found"), Tone::Success, at);
                }
                let finished = matches!(
                    parsed,
                    ParsedLine::RunFinished { .. }
                        | ParsedLine::DeviceFinished { .. }
                        | ParsedLine::DeviceMissing { .. }
                );
                self.progress.apply_at(parsed.clone(), at);
                let tone = match &parsed {
                    super::ParsedLine::DeviceFinished { success: true, .. } => Tone::Success,
                    super::ParsedLine::DeviceFinished { success: false, .. } => Tone::Danger,
                    super::ParsedLine::RunFinished { .. } => {
                        if self.progress.has_active() {
                            Tone::Muted
                        } else if self.progress.completion(Some(0), false) == Completion::Success {
                            Tone::Success
                        } else {
                            Tone::Danger
                        }
                    }
                    _ => Tone::Normal,
                };
                self.append(normalize_result_line(&line), tone, at);
                if finished
                    && self.progress.all_finished()
                    && self.last_result.is_none()
                    && self.phase == Phase::Burning
                {
                    self.finish_burn(
                        self.progress.completion(Some(0), false) == Completion::Success,
                        at,
                    );
                }
            }
            RunEvent::Failed { at, error } => {
                self.run = None;
                self.receiver = None;
                self.listening = false;
                self.restart_at = None;
                if self.phase == Phase::Stopped {
                    return;
                }
                let attempted_burn = self.phase == Phase::Burning
                    || (!self.progress.is_empty() && self.last_result.is_none());
                if attempted_burn {
                    self.progress.interrupt_active(at);
                    self.last_result = Some(false);
                    self.phase = Phase::Waiting;
                    self.restart_at = Some(at + Duration::from_millis(400));
                    self.mark_background_activity();
                } else {
                    self.phase = Phase::Failed;
                }
                if let Some(started) = self.burn_started.take() {
                    self.last_duration = Some(at.saturating_duration_since(started));
                }
                self.refresh_conflicts();
                self.append(
                    t!("flashing.log.start_failed", error = error),
                    Tone::Danger,
                    at,
                );
            }
            RunEvent::Exited { at, code, stopped } => {
                self.run = None;
                self.receiver = None;
                self.listening = false;
                if stopped || self.phase == Phase::Stopped {
                    self.progress.interrupt_active(at);
                    if self.phase != Phase::Stopped {
                        self.phase = Phase::Stopped;
                    }
                    return;
                }
                let completion = self
                    .progress
                    .completion(code, self.phase.is_waiting() && self.wait_timed_out);
                self.progress.interrupt_active(at);
                if completion == Completion::WaitAgain {
                    self.restart_at = Some(Instant::now() + Duration::from_millis(400));
                    return;
                }
                let success = completion == Completion::Success;
                if success {
                    if self.last_result != Some(true) {
                        self.finish_burn(true, at);
                    }
                    self.restart_at = Some(Instant::now() + Duration::from_millis(400));
                } else {
                    if self.last_result.is_some() {
                        self.phase = Phase::Waiting;
                        self.restart_at = Some(at + Duration::from_millis(400));
                        return;
                    }
                    let attempted_burn = self.phase == Phase::Burning || !self.progress.is_empty();
                    if !attempted_burn {
                        self.burn_started = None;
                        self.burn_log_started = None;
                        self.phase = Phase::Waiting;
                        self.restart_at = Some(at + Duration::from_millis(400));
                        return;
                    }
                    self.last_result = Some(false);
                    self.phase = Phase::Waiting;
                    self.restart_at = Some(at + Duration::from_millis(400));
                    self.mark_background_activity();
                    if let Some(started) = self.burn_started.take() {
                        self.last_duration = Some(at.saturating_duration_since(started));
                    }
                    self.append(
                        t!(
                            "flashing.log.failed",
                            code = code.map_or_else(|| "—".to_string(), |code| code.to_string())
                        ),
                        Tone::Danger,
                        at,
                    );
                }
            }
        }
    }

    fn begin_attempt(&mut self, at: Instant) {
        self.progress.clear();
        self.burn_started = Some(at);
        self.burn_log_started = Some(at.saturating_duration_since(self.started));
        self.last_duration = None;
        self.last_result = None;
        self.shown_second = 0;
        self.listening = false;
        self.wait_timed_out = false;
        self.device_lost_at = None;
        self.mark_background_activity();
    }

    fn fel_arrived(&mut self, at: Instant) {
        self.device_lost_at = None;
        if self.phase.is_waiting() && self.restart_at.is_none() {
            self.begin_attempt(at);
            self.phase = Phase::Preparing;
            self.append(t!("flashing.log.fel_found"), Tone::Success, at);
        }
    }

    fn finish_burn(&mut self, success: bool, at: Instant) {
        self.last_duration = self
            .burn_started
            .take()
            .map(|started| at.saturating_duration_since(started));
        self.last_result = Some(success);
        self.phase = Phase::Waiting;
        self.listening = true;
        self.wait_timed_out = false;
        self.device_lost_at = None;
        self.append(
            if success {
                t!("flashing.log.success")
            } else {
                t!("flashing.result.failed")
            },
            if success { Tone::Success } else { Tone::Danger },
            at,
        );
        self.append(t!("flashing.log.next_device"), Tone::Muted, at);
        self.mark_background_activity();
    }

    fn mark_background_activity(&mut self) {
        if !self.tab_active {
            self.unread_output = true;
        }
    }

    fn matches_log_filter(&self, line: &LogLine) -> bool {
        if self.log_errors_only
            && !matches!(line.tone, Tone::Danger | Tone::Warning | Tone::Success)
        {
            return false;
        }
        if !self.log_filter.is_empty() && !line.text.to_lowercase().contains(&self.log_filter) {
            return false;
        }
        true
    }

    fn filtered_log_count(&self) -> usize {
        self.logs
            .iter()
            .filter(|line| self.matches_log_filter(line))
            .count()
    }

    fn format_log_line(&self, line: &LogLine) -> String {
        let clock = self.log_clock(line.at);
        format!(
            "{:02}:{:02} {}\n",
            clock.as_secs() / 60,
            clock.as_secs() % 60,
            line.text
        )
    }

    fn full_log_text(&self) -> String {
        self.logs
            .iter()
            .map(|line| self.format_log_line(line))
            .collect()
    }

    fn log_text(&self) -> String {
        self.logs
            .iter()
            .filter(|line| self.matches_log_filter(line))
            .map(|line| self.format_log_line(line))
            .collect()
    }

    fn append(&mut self, text: impl ToString, tone: Tone, now: Instant) {
        let at = now.saturating_duration_since(self.started);
        self.logs.push_back(LogLine {
            at,
            text: text.to_string(),
            tone,
        });
        while self.logs.len() > MAX_LOG_LINES {
            self.logs.pop_front();
        }
        if self.follow {
            self.scroll.scroll_to_bottom();
        }
    }

    fn elapsed(&self) -> String {
        let seconds = self
            .burn_started
            .map(|started| started.elapsed())
            .or(self.last_duration)
            .unwrap_or_default()
            .as_secs();
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }

    fn log_clock(&self, at: Duration) -> Duration {
        self.burn_log_started
            .filter(|started| at >= *started)
            .map_or(at, |started| at - started)
    }

    fn phase_label(&self) -> SharedString {
        if self.fel_waiting_for_firmware() {
            return t!("flashing.phase.fel_waiting_for_firmware");
        }
        match self.phase {
            Phase::NoFirmware => t!("flashing.phase.no_firmware"),
            Phase::ReadingFirmware => t!("flashing.phase.reading"),
            Phase::FirmwareMissing => t!("flashing.phase.firmware_missing"),
            Phase::FirmwareUpdating => t!("flashing.phase.firmware_updating"),
            Phase::Ready => t!("flashing.phase.ready"),
            Phase::Waiting => t!("flashing.phase.waiting"),
            Phase::Preparing => t!("flashing.phase.preparing"),
            Phase::Unclaimed => t!("flashing.phase.unclaimed"),
            Phase::Burning => t!("flashing.phase.burning"),
            Phase::Failed => t!("flashing.phase.failed"),
            Phase::Stopped => t!("flashing.phase.stopped"),
        }
    }

    fn phase_hint(&self) -> SharedString {
        if self.native_auto_ready() {
            return t!("flashing.native.review");
        }
        if !self.phoenix && !self.auto_flash && self.phase == Phase::Ready {
            return t!("flashing.native.manual_hint");
        }
        if !self.phoenix
            && matches!(
                self.phase,
                Phase::Ready | Phase::NoFirmware | Phase::Stopped | Phase::Failed
            )
        {
            return t!("flashing.native.ready");
        }
        if self.fel_waiting_for_firmware()
            && !matches!(
                self.source.observation(),
                Some(Observation::Packing(Some(_)))
            )
        {
            return t!("flashing.hint.fel_waiting_for_firmware");
        }
        match self.phase {
            Phase::NoFirmware => t!("flashing.hint.no_firmware"),
            Phase::ReadingFirmware => t!("flashing.hint.reading"),
            Phase::FirmwareMissing => self
                .source_hint()
                .unwrap_or_else(|| t!("flashing.source.missing")),
            Phase::FirmwareUpdating => self
                .source_hint()
                .unwrap_or_else(|| t!("flashing.source.updating")),
            Phase::Ready => t!("flashing.partitions.hint"),
            Phase::Waiting if self.last_result == Some(true) => {
                t!("flashing.hint.waiting_after_success")
            }
            Phase::Waiting if self.last_result == Some(false) => {
                t!("flashing.hint.waiting_after_failure")
            }
            Phase::Waiting => t!("flashing.hint.waiting"),
            Phase::Preparing => t!("flashing.hint.preparing"),
            Phase::Unclaimed => t!("flashing.hint.unclaimed"),
            Phase::Burning => t!("flashing.hint.burning"),
            Phase::Failed => t!("flashing.hint.failed"),
            Phase::Stopped => t!("flashing.hint.stopped"),
        }
    }

    fn fel_waiting_for_firmware(&self) -> bool {
        self.phoenix
            && !self.fel_devices.is_empty()
            && (matches!(
                self.phase,
                Phase::ReadingFirmware | Phase::FirmwareMissing | Phase::FirmwareUpdating
            ) || self.source_retry_at.is_some())
    }

    fn phase_color(&self, cx: &App) -> Hsla {
        if self.fel_waiting_for_firmware() {
            return cx.theme().warning;
        }
        match self.phase {
            Phase::Burning => cx.theme().success,
            Phase::Failed => cx.theme().danger,
            Phase::Unclaimed | Phase::FirmwareMissing | Phase::FirmwareUpdating => {
                cx.theme().warning
            }
            Phase::Waiting | Phase::Preparing => cx.theme().primary,
            Phase::NoFirmware | Phase::Stopped | Phase::ReadingFirmware | Phase::Ready => {
                cx.theme().muted_foreground
            }
        }
    }

    fn command_button(
        &self,
        id: &'static str,
        label: SharedString,
        command: FlashingCommand,
        disabled: bool,
    ) -> Button {
        let dispatch = self.dispatch.clone();
        Button::new(id)
            .label(label)
            .disabled(disabled)
            .on_click(move |_, window, cx| {
                dispatch.dispatch_action(&FlashingAction(command.clone()), window, cx)
            })
    }

    fn firmware_actions(&self, recent_firmwares: Vec<PathBuf>, cx: &App) -> impl IntoElement {
        let adb_ready = self.can_reboot();
        let busy = self.running();
        let configurable = self.can_configure();
        let can_pick_firmware = (!self.phoenix || self.tool_dir.is_some()) && configurable;
        let native_tools_unavailable =
            !configurable || !self.source.ready() || self.source_reload_pending;
        let current_firmware = self.firmware.clone();
        let recent_dispatch = self.dispatch.clone();
        h_flex()
            .gap_3()
            .flex_wrap()
            .items_center()
            .when(self.phoenix, |row| row.justify_between())
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .child(
                        self.command_button(
                            "flashing-choose",
                            t!("flashing.choose"),
                            FlashingCommand::ChooseFirmware,
                            !can_pick_firmware,
                        )
                        .outline()
                        .icon(CatalogIcon::FolderRoot),
                    )
                    .when(!recent_firmwares.is_empty(), |row| {
                        let items = recent_firmwares;
                        let current = current_firmware;
                        let dispatch = recent_dispatch;
                        row.child(
                            Button::new("flashing-recent")
                                .outline()
                                .icon(CatalogIcon::RotateCcwClock)
                                .label(t!("flashing.recent"))
                                .disabled(!can_pick_firmware)
                                .dropdown_menu(move |mut menu, _, _| {
                                    menu = menu.scrollable(true);
                                    for path in &items {
                                        let label = path
                                            .file_name()
                                            .map(|name| name.to_string_lossy().into_owned())
                                            .unwrap_or_else(|| path.display().to_string());
                                        let full_path = recent_firmware_tooltip(path);
                                        let item_id = ElementId::Name(
                                            format!("flashing-recent-item:{full_path}").into(),
                                        );
                                        let selected = current.as_ref() == Some(path);
                                        let target = path.clone();
                                        let dispatch = dispatch.clone();
                                        menu = menu.item(
                                            PopupMenuItem::element(move |_, _| {
                                                let tooltip_path = full_path.clone();
                                                div()
                                                    .id(item_id.clone())
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .tooltip(move |window, cx| {
                                                        Tooltip::new(tooltip_path.clone())
                                                            .build(window, cx)
                                                    })
                                                    .child(label.clone())
                                            })
                                            .checked(selected)
                                            .on_click(move |_, window, cx| {
                                                dispatch.dispatch_action(
                                                    &FlashingAction(
                                                        FlashingCommand::SelectFirmwarePath(
                                                            target.clone(),
                                                        ),
                                                    ),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        );
                                    }
                                    let dispatch = dispatch.clone();
                                    menu.separator().item(
                                        PopupMenuItem::new(t!("flashing.recent_clear")).on_click(
                                            move |_, window, cx| {
                                                dispatch.dispatch_action(
                                                    &FlashingAction(
                                                        FlashingCommand::ClearRecentFirmwares,
                                                    ),
                                                    window,
                                                    cx,
                                                );
                                            },
                                        ),
                                    )
                                }),
                        )
                    }),
            )
            .when(!self.phoenix, |row| {
                let divider = || div().h_3p5().w(px(1.)).mx_0p5().bg(cx.theme().border);
                row.child(
                    Toolbar::new("flashing-firmware-tools")
                        .small()
                        .flex_wrap()
                        .min_h_8()
                        .px_1()
                        .py_0p5()
                        .gap_0p5()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().background)
                        .content(
                            self.command_button(
                                "flashing-native-inspect",
                                t!("flashing.native.inspect"),
                                FlashingCommand::InspectFirmwareOffline,
                                native_tools_unavailable,
                            )
                            .small()
                            .ghost()
                            .rounded(ButtonRounded::Small)
                            .icon(CatalogIcon::FileSearch)
                            .tooltip(t!("flashing.native.inspect_tooltip")),
                        )
                        .content(divider())
                        .content(
                            self.command_button(
                                "flashing-native-extract",
                                t!("flashing.native.extract"),
                                FlashingCommand::ExtractFirmware,
                                native_tools_unavailable,
                            )
                            .small()
                            .ghost()
                            .rounded(ButtonRounded::Small)
                            .icon(CatalogIcon::PackageOpen)
                            .tooltip(t!("flashing.native.extract_tooltip")),
                        )
                        .content(divider())
                        .content(
                            self.command_button(
                                "flashing-native-compare",
                                t!("flashing.native.compare"),
                                FlashingCommand::CompareFirmware,
                                native_tools_unavailable,
                            )
                            .small()
                            .ghost()
                            .rounded(ButtonRounded::Small)
                            .icon(CatalogIcon::FileDiff)
                            .tooltip(t!("flashing.native.compare_tooltip")),
                        )
                        .content(divider())
                        .content({
                            let dispatch = self.dispatch.clone();
                            let parts: Vec<String> =
                                self.partitions.iter().map(|p| p.name.clone()).collect();
                            Button::new("flashing-native-more-tools")
                                .small()
                                .ghost()
                                .rounded(ButtonRounded::Small)
                                .icon(CatalogIcon::Wrench)
                                .label(t!("flashing.native.more_tools"))
                                .disabled(native_tools_unavailable)
                                .tooltip(t!("flashing.native.more_tools_tooltip"))
                                .dropdown_menu(move |mut menu, window, cx| {
                                    let d_raw = dispatch.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(t!("flashing.native.raw_flash"))
                                            .icon(CatalogIcon::HardDrive)
                                            .on_click(move |_, window, cx| {
                                                d_raw.dispatch_action(
                                                    &FlashingAction(
                                                        FlashingCommand::FlashRawImage,
                                                    ),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                    );
                                    let d_conv = dispatch.clone();
                                    menu = menu.submenu_with_icon(
                                        Some(Icon::new(CatalogIcon::Layers)),
                                        t!("flashing.native.convert_menu"),
                                        window,
                                        cx,
                                        move |mut sub, _, _| {
                                            for (label_key, target) in [
                                                (
                                                    "flashing.native.convert.emmc",
                                                    shellrs_aw::ConvertTarget::Emmc,
                                                ),
                                                (
                                                    "flashing.native.convert.ufs",
                                                    shellrs_aw::ConvertTarget::Ufs,
                                                ),
                                                (
                                                    "flashing.native.convert.spinor16",
                                                    shellrs_aw::ConvertTarget::SpiNor {
                                                        size_mb: 16,
                                                    },
                                                ),
                                                (
                                                    "flashing.native.convert.spinor32",
                                                    shellrs_aw::ConvertTarget::SpiNor {
                                                        size_mb: 32,
                                                    },
                                                ),
                                            ] {
                                                let d = d_conv.clone();
                                                sub = sub.item(
                                                    PopupMenuItem::new(t!(label_key)).on_click(
                                                        move |_, window, cx| {
                                                            d.dispatch_action(
                                                                &FlashingAction(
                                                                    FlashingCommand::ConvertFirmware(
                                                                        target,
                                                                    ),
                                                                ),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ),
                                                );
                                            }
                                            sub
                                        },
                                    );
                                    if !parts.is_empty() {
                                        let parts_ext = parts.clone();
                                        let d_ext = dispatch.clone();
                                        menu = menu.separator().submenu_with_icon(
                                            Some(Icon::new(CatalogIcon::PackageOpen)),
                                            t!("flashing.native.extract_partition_menu"),
                                            window,
                                            cx,
                                            move |mut sub, _, _| {
                                                sub = sub.scrollable(true);
                                                for name in &parts_ext {
                                                    let target = name.clone();
                                                    let d = d_ext.clone();
                                                    sub = sub.item(
                                                        PopupMenuItem::new(name.clone()).on_click(
                                                            move |_, window, cx| {
                                                                d.dispatch_action(
                                                                    &FlashingAction(
                                                                        FlashingCommand::ExtractSinglePartition(
                                                                            target.clone(),
                                                                        ),
                                                                    ),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ),
                                                    );
                                                }
                                                sub
                                            },
                                        );
                                        let parts_rep = parts.clone();
                                        let d_rep = dispatch.clone();
                                        menu = menu.submenu_with_icon(
                                            Some(Icon::new(CatalogIcon::FilePenLine)),
                                            t!("flashing.native.replace_repack_menu"),
                                            window,
                                            cx,
                                            move |mut sub, _, _| {
                                                sub = sub.scrollable(true);
                                                for name in &parts_rep {
                                                    let target = name.clone();
                                                    let d = d_rep.clone();
                                                    sub = sub.item(
                                                        PopupMenuItem::new(name.clone()).on_click(
                                                            move |_, window, cx| {
                                                                d.dispatch_action(
                                                                    &FlashingAction(
                                                                        FlashingCommand::ReplacePartitionAndRepack(
                                                                            target.clone(),
                                                                        ),
                                                                    ),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ),
                                                    );
                                                }
                                                sub
                                            },
                                        );
                                    }
                                    menu
                                })
                        }),
                )
            })
            .when(self.phoenix, |row| {
                row.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            self.command_button(
                                "flashing-start",
                                t!("flashing.start"),
                                FlashingCommand::StartViaAdb,
                                !adb_ready,
                            )
                            .icon(CatalogIcon::Zap)
                            .map(|button| {
                                if adb_ready {
                                    button.primary()
                                } else {
                                    button.outline()
                                }
                            })
                            .tooltip(if adb_ready {
                                t!("flashing.start_tooltip")
                            } else {
                                t!("flashing.start_unavailable")
                            }),
                        )
                        .when(busy, |row| {
                            row.child(
                                self.command_button(
                                    "flashing-stop",
                                    t!("flashing.stop"),
                                    FlashingCommand::Stop,
                                    self.is_rebooting(),
                                )
                                .danger()
                                .icon(CatalogIcon::Square),
                            )
                        }),
                )
            })
    }

    fn mode_card(&self, cx: &App) -> impl IntoElement {
        let configurable = self.can_configure();
        let erase_tile = |mode: EraseMode| {
            let dispatch = self.dispatch.clone();
            let selected = !self.partition_mode && self.mode == mode;
            let supported = self.supports_mode(mode);
            let (label, desc) = match mode {
                EraseMode::KeepData => (t!("flashing.mode.keep"), t!("flashing.mode.keep_desc")),
                EraseMode::EraseLogical => (
                    t!("flashing.mode.logical"),
                    t!("flashing.mode.logical_desc"),
                ),
                EraseMode::EraseAll => (t!("flashing.mode.all"), t!("flashing.mode.all_desc")),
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
                    Radio::new(SharedString::from(format!("flashing-mode-{}", mode.flag())))
                        .label(label)
                        .checked(selected)
                        .disabled(!configurable || !supported)
                        .when(!supported, |button| {
                            button.tooltip(t!("flashing.mode.all_unavailable"))
                        })
                        .on_click(move |_, window, cx| {
                            dispatch.dispatch_action(
                                &FlashingAction(FlashingCommand::SetMode(mode)),
                                window,
                                cx,
                            )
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
        let partitions_dispatch = self.dispatch.clone();
        let partitions_tile = v_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(if self.partition_mode {
                cx.theme().primary.opacity(0.65)
            } else {
                cx.theme().border
            })
            .bg(if self.partition_mode {
                cx.theme().primary.opacity(0.08)
            } else {
                cx.theme().background
            })
            .child(
                Radio::new("flashing-mode-partitions")
                    .label(t!("flashing.mode.partitions"))
                    .checked(self.partition_mode)
                    .disabled(!configurable)
                    .on_click(move |_, window, cx| {
                        partitions_dispatch.dispatch_action(
                            &FlashingAction(FlashingCommand::SelectPartitionMode),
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
                    .child(t!("flashing.mode.partitions_desc")),
            );

        v_flex()
            .gap_2p5()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("flashing.mode.label")),
                    )
                    .when(!self.phoenix, |row| {
                        let d_auto = self.dispatch.clone();
                        let d_verify = self.dispatch.clone();
                        let d_post = self.dispatch.clone();
                        let current_post = self.post_action;
                        row.child(
                            h_flex()
                                .items_center()
                                .flex_wrap()
                                .gap_3()
                                .child(
                                    Checkbox::new("flashing-auto-flash")
                                        .small()
                                        .label(t!("flashing.options.auto_flash"))
                                        .checked(self.auto_flash)
                                        .disabled(!configurable)
                                        .tooltip(t!("flashing.options.auto_flash_tooltip"))
                                        .on_click(move |_, window, cx| {
                                            d_auto.dispatch_action(
                                                &FlashingAction(FlashingCommand::ToggleAutoFlash),
                                                window,
                                                cx,
                                            );
                                        }),
                                )
                                .child(
                                    Checkbox::new("flashing-verify")
                                        .small()
                                        .label(t!("flashing.options.verify"))
                                        .checked(self.verify)
                                        .disabled(!configurable)
                                        .tooltip(t!("flashing.options.verify_tooltip"))
                                        .on_click(move |_, window, cx| {
                                            d_verify.dispatch_action(
                                                &FlashingAction(FlashingCommand::ToggleVerify),
                                                window,
                                                cx,
                                            );
                                        }),
                                )
                                .child(
                                    Button::new("flashing-post-action")
                                        .xsmall()
                                        .outline()
                                        .disabled(!configurable)
                                        .label(t!(
                                            "flashing.options.post_action_label",
                                            action = post_action_label(current_post)
                                        ))
                                        .dropdown_menu(move |mut menu, _, _| {
                                            for action in FlashPostAction::ALL {
                                                let d = d_post.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(post_action_label(action))
                                                        .checked(action == current_post)
                                                        .on_click(move |_, window, cx| {
                                                            d.dispatch_action(
                                                                &FlashingAction(
                                                                    FlashingCommand::SetPostAction(
                                                                        action,
                                                                    ),
                                                                ),
                                                                window,
                                                                cx,
                                                            );
                                                        }),
                                                );
                                            }
                                            menu
                                        }),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2p5()
                    .child(erase_tile(EraseMode::KeepData))
                    .child(erase_tile(EraseMode::EraseLogical)),
            )
            .child(
                h_flex()
                    .gap_2p5()
                    .child(erase_tile(EraseMode::EraseAll))
                    .child(partitions_tile),
            )
    }

    fn partition_overview_card(&self, cx: &App) -> impl IntoElement {
        let configurable = self.can_configure();
        let switch_dispatch = self.dispatch.clone();
        v_flex()
            .flex_grow(1.)
            .flex_shrink_0()
            .gap_3()
            .p_4()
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
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(CatalogIcon::Layers)
                                    .small()
                                    .text_color(cx.theme().primary),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("flashing.partitions.overview_title")),
                            )
                            .when(!self.partitions.is_empty(), |row| {
                                row.child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(cx.theme().muted)
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t!(
                                            "flashing.firmware_parts_count",
                                            count = self.partitions.len()
                                        )),
                                )
                            })
                            .when_some(
                                self.progress.single_device_partition_counts(),
                                |row, (done, total)| {
                                    let complete = done >= total;
                                    let label = t!(
                                        "flashing.partition.done_count",
                                        done = done.min(total),
                                        total = total
                                    );
                                    row.child(
                                        div()
                                            .id("flashing-partition-done-count")
                                            .test_support()
                                            .aria_label(label.clone())
                                            .px_2()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(if complete {
                                                cx.theme().success.opacity(0.14)
                                            } else {
                                                cx.theme().primary.opacity(0.14)
                                            })
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if complete {
                                                cx.theme().success
                                            } else {
                                                cx.theme().primary
                                            })
                                            .child(label),
                                    )
                                },
                            ),
                    )
                    .when(!self.partitions.is_empty(), |row| {
                        row.child(
                            Button::new("flashing-switch-partitions")
                                .xsmall()
                                .outline()
                                .label(t!("flashing.partitions.switch_to_custom"))
                                .disabled(!configurable)
                                .on_click(move |_, window, cx| {
                                    switch_dispatch.dispatch_action(
                                        &FlashingAction(FlashingCommand::SelectPartitionMode),
                                        window,
                                        cx,
                                    );
                                }),
                        )
                    }),
            )
            .child(
                div()
                    .id("flashing-partition-overview")
                    .test_support()
                    .flex_grow(1.)
                    .child(if self.partitions.is_empty() {
                        v_flex()
                            .size_full()
                            .min_h_24()
                            .items_center()
                            .justify_center()
                            .gap_1p5()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().background)
                            .p_4()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(if self.phase == Phase::ReadingFirmware {
                                        t!("flashing.hint.reading")
                                    } else {
                                        t!("flashing.partitions.empty")
                                    }),
                            )
                            .when(self.firmware.is_none(), |box_el| {
                                box_el.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t!("flashing.drop_hint")),
                                )
                            })
                            .into_any_element()
                    } else {
                        let cols = partition_grid_columns(self.partitions.len());
                        v_flex()
                            .w_full()
                            .gap_2p5()
                            .children(self.partitions.chunks(cols).map(|chunk| {
                                let padding = cols - chunk.len();
                                h_flex()
                                    .w_full()
                                    .items_stretch()
                                    .min_h(px(44.))
                                    .gap_2p5()
                                    .children(chunk.iter().map(|part| {
                                        let status = self.progress.partition_status(&part.name);
                                        let (border_color, bg_color) = match status {
                                            Some(PartitionStatus::Writing) => (
                                                cx.theme().primary.opacity(0.65),
                                                cx.theme().primary.opacity(0.08),
                                            ),
                                            Some(PartitionStatus::Verifying) => (
                                                cx.theme().info.opacity(0.65),
                                                cx.theme().info.opacity(0.08),
                                            ),
                                            Some(PartitionStatus::Done) => (
                                                cx.theme().success.opacity(0.45),
                                                cx.theme().success.opacity(0.06),
                                            ),
                                            Some(PartitionStatus::Failed) => (
                                                cx.theme().danger.opacity(0.55),
                                                cx.theme().danger.opacity(0.08),
                                            ),
                                            None => (cx.theme().border, cx.theme().background),
                                        };
                                        let aria = partition_tile_aria(&part.name, status);
                                        let badge = match status {
                                            Some(PartitionStatus::Writing) => (
                                                t!("flashing.partition.badge.writing"),
                                                cx.theme().primary.opacity(0.14),
                                                cx.theme().primary,
                                                false,
                                            ),
                                            Some(PartitionStatus::Verifying) => (
                                                t!("flashing.partition.badge.verifying"),
                                                cx.theme().info.opacity(0.14),
                                                cx.theme().info,
                                                false,
                                            ),
                                            Some(PartitionStatus::Failed) => (
                                                t!("flashing.partition.badge.failed"),
                                                cx.theme().danger.opacity(0.14),
                                                cx.theme().danger,
                                                false,
                                            ),
                                            Some(PartitionStatus::Done) | None => (
                                                SharedString::from(format!("#{:02}", part.index)),
                                                cx.theme().muted,
                                                cx.theme().muted_foreground,
                                                true,
                                            ),
                                        };
                                        let tile_dispatch = self.dispatch.clone();
                                        let part_name_for_menu = part.name.clone();
                                        let allow_part_menu =
                                            !self.phoenix && configurable && self.source.ready();
                                        let size_text = part.size.map(format_bytes);
                                        let tile = h_flex()
                                            .id((
                                                "flashing-overview-partition",
                                                u64::from(part.index),
                                            ))
                                            .test_support()
                                            .aria_label(aria)
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .justify_between()
                                            .px_3p5()
                                            .py_2()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(border_color)
                                            .bg(bg_color)
                                            .child(
                                                h_flex()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .when_some(
                                                        partition_status_icon(status, cx),
                                                        |row, icon| row.child(icon),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_base()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .child(part.name.clone()),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .when(
                                                        status.is_none() && part.sparse,
                                                        |row| {
                                                            row.child(
                                                                div()
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .bg(cx.theme().info.opacity(0.12))
                                                                    .text_xs()
                                                                    .text_color(cx.theme().info)
                                                                    .child("sparse"),
                                                            )
                                                        },
                                                    )
                                                    .when_some(
                                                        size_text.filter(|_| status.is_none()),
                                                        |row, size| {
                                                            row.child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(
                                                                        cx.theme().muted_foreground,
                                                                    )
                                                                    .child(size),
                                                            )
                                                        },
                                                    )
                                                    .child(
                                                        div()
                                                            .px_2()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .bg(badge.1)
                                                            .when(badge.3, |el| {
                                                                el.font_family(
                                                                    cx.theme()
                                                                        .mono_font_family
                                                                        .clone(),
                                                                )
                                                            })
                                                            .text_xs()
                                                            .text_color(badge.2)
                                                            .child(badge.0),
                                                    ),
                                            );
                                        if allow_part_menu {
                                            tile.context_menu(move |menu, _, _| {
                                                let d_ext = tile_dispatch.clone();
                                                let n_ext = part_name_for_menu.clone();
                                                let d_rep = tile_dispatch.clone();
                                                let n_rep = part_name_for_menu.clone();
                                                menu.item(
                                                    PopupMenuItem::new(t!(
                                                        "flashing.native.extract_partition_action"
                                                    ))
                                                    .icon(CatalogIcon::PackageOpen)
                                                    .on_click(move |_, window, cx| {
                                                        d_ext.dispatch_action(
                                                            &FlashingAction(
                                                                FlashingCommand::ExtractSinglePartition(
                                                                    n_ext.clone(),
                                                                ),
                                                            ),
                                                            window,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .item(
                                                    PopupMenuItem::new(t!(
                                                        "flashing.native.replace_repack_action"
                                                    ))
                                                    .icon(CatalogIcon::FilePenLine)
                                                    .on_click(move |_, window, cx| {
                                                        d_rep.dispatch_action(
                                                            &FlashingAction(
                                                                FlashingCommand::ReplacePartitionAndRepack(
                                                                    n_rep.clone(),
                                                                ),
                                                            ),
                                                            window,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                            })
                                            .into_any_element()
                                        } else {
                                            tile.into_any_element()
                                        }
                                    }))
                                    .children((0..padding).map(|_| div().flex_1().min_w_0()))
                            }))
                            .into_any_element()
                    }),
            )
    }

    fn partitions_card(&self, cx: &App) -> impl IntoElement {
        let dispatch = self.dispatch.clone();
        let configurable = self.can_configure();
        let total = self.partitions.len();
        let selected_count = self.selected_partitions.len();
        let all_selected = total > 0 && selected_count == total;
        let visible_partitions: Vec<_> = self
            .partitions
            .iter()
            .filter(|part| {
                if self.partition_filter.is_empty() {
                    return true;
                }
                part.name.to_lowercase().contains(&self.partition_filter)
                    || part.index.to_string().contains(&self.partition_filter)
            })
            .collect();
        let count_color = if selected_count > 0 {
            cx.theme().primary
        } else {
            cx.theme().warning
        };

        v_flex()
            .flex_grow(1.)
            .flex_shrink_0()
            .gap_3()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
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
                                Icon::new(CatalogIcon::Layers)
                                    .small()
                                    .text_color(cx.theme().primary),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("flashing.partitions.title")),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(count_color.opacity(0.14))
                                    .text_color(count_color)
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(t!(
                                        "flashing.partitions.selected",
                                        selected = selected_count,
                                        total = total
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .items_center()
                            .when_some(self.partition_search_input.as_ref(), |row, input| {
                                row.child(
                                    div().w(px(168.)).child(
                                        Input::new(input).xsmall().cleanable(true).prefix(
                                            Icon::new(IconName::Search)
                                                .xsmall()
                                                .text_color(cx.theme().muted_foreground),
                                        ),
                                    ),
                                )
                            })
                            .child(
                                Checkbox::new("flashing-partitions-all")
                                    .small()
                                    .label(t!("flashing.partitions.all"))
                                    .checked(all_selected)
                                    .disabled(!configurable || total == 0)
                                    .on_click({
                                        let dispatch = dispatch.clone();
                                        move |_, window, cx| {
                                            dispatch.dispatch_action(
                                                &FlashingAction(
                                                    FlashingCommand::SelectAllPartitions,
                                                ),
                                                window,
                                                cx,
                                            );
                                        }
                                    }),
                            )
                            .child(
                                Button::new("flashing-partitions-invert")
                                    .xsmall()
                                    .ghost()
                                    .label(t!("flashing.partitions.invert"))
                                    .disabled(!configurable || total == 0)
                                    .on_click({
                                        let dispatch = dispatch.clone();
                                        move |_, window, cx| {
                                            dispatch.dispatch_action(
                                                &FlashingAction(FlashingCommand::InvertPartitions),
                                                window,
                                                cx,
                                            );
                                        }
                                    }),
                            )
                            .child(
                                Button::new("flashing-partitions-clear")
                                    .xsmall()
                                    .ghost()
                                    .label(t!("flashing.partitions.clear"))
                                    .disabled(!configurable || selected_count == 0)
                                    .on_click(move |_, window, cx| {
                                        dispatch.dispatch_action(
                                            &FlashingAction(FlashingCommand::ClearPartitions),
                                            window,
                                            cx,
                                        );
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .id("flashing-partitions")
                    .test_support()
                    .flex_grow(1.)
                    .child(if visible_partitions.is_empty() {
                        div()
                            .py_3()
                            .px_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(if self.phase == Phase::ReadingFirmware {
                                t!("flashing.hint.reading")
                            } else if total == 0 {
                                t!("flashing.partitions.empty")
                            } else {
                                t!("flashing.partitions.no_match")
                            })
                            .into_any_element()
                    } else {
                        let cols = partition_grid_columns(visible_partitions.len());
                        v_flex()
                            .w_full()
                            .gap_2p5()
                            .children(visible_partitions.chunks(cols).map(|chunk| {
                                let padding = cols - chunk.len();
                                h_flex()
                                    .w_full()
                                    .items_stretch()
                                    .min_h(px(46.))
                                    .gap_2p5()
                                    .children(chunk.iter().map(|partition| {
                                        let dispatch = self.dispatch.clone();
                                        let index = partition.index;
                                        let checked = self.selected_partitions.contains(&index);
                                        let status =
                                            self.progress.partition_status(&partition.name);
                                        let (border_color, bg_color) = match status {
                                            Some(PartitionStatus::Writing) => (
                                                cx.theme().primary.opacity(0.65),
                                                cx.theme().primary.opacity(0.10),
                                            ),
                                            Some(PartitionStatus::Verifying) => (
                                                cx.theme().info.opacity(0.65),
                                                cx.theme().info.opacity(0.10),
                                            ),
                                            Some(PartitionStatus::Done) => (
                                                cx.theme().success.opacity(0.45),
                                                cx.theme().success.opacity(0.08),
                                            ),
                                            Some(PartitionStatus::Failed) => (
                                                cx.theme().danger.opacity(0.55),
                                                cx.theme().danger.opacity(0.10),
                                            ),
                                            None if checked => (
                                                cx.theme().primary.opacity(0.65),
                                                cx.theme().primary.opacity(0.10),
                                            ),
                                            None => (cx.theme().border, cx.theme().background),
                                        };
                                        let badge = match status {
                                            Some(PartitionStatus::Writing) => (
                                                t!("flashing.partition.badge.writing"),
                                                cx.theme().primary.opacity(0.16),
                                                cx.theme().primary,
                                                false,
                                            ),
                                            Some(PartitionStatus::Verifying) => (
                                                t!("flashing.partition.badge.verifying"),
                                                cx.theme().info.opacity(0.16),
                                                cx.theme().info,
                                                false,
                                            ),
                                            Some(PartitionStatus::Failed) => (
                                                t!("flashing.partition.badge.failed"),
                                                cx.theme().danger.opacity(0.16),
                                                cx.theme().danger,
                                                false,
                                            ),
                                            Some(PartitionStatus::Done) => (
                                                SharedString::from(format!("#{:02}", index)),
                                                cx.theme().success.opacity(0.16),
                                                cx.theme().success,
                                                true,
                                            ),
                                            None => (
                                                SharedString::from(format!("#{:02}", index)),
                                                if checked {
                                                    cx.theme().primary.opacity(0.16)
                                                } else {
                                                    cx.theme().muted
                                                },
                                                if checked {
                                                    cx.theme().primary
                                                } else {
                                                    cx.theme().muted_foreground
                                                },
                                                true,
                                            ),
                                        };
                                        Checkbox::new(SharedString::from(format!(
                                            "flashing-partition-{index}"
                                        )))
                                        .flex_1()
                                        .min_w_0()
                                        .h_full()
                                        .items_center()
                                        .px_3p5()
                                        .py_2()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(border_color)
                                        .bg(bg_color)
                                        .when(configurable && !checked, |chip| {
                                            chip.hover(|style| {
                                                style.border_color(cx.theme().primary.opacity(0.4))
                                            })
                                        })
                                        .accessibility_label(partition.name.clone())
                                        .checked(checked)
                                        .disabled(!configurable)
                                        .on_click(move |_, window, cx| {
                                            dispatch.dispatch_action(
                                                &FlashingAction(FlashingCommand::TogglePartition(
                                                    index,
                                                )),
                                                window,
                                                cx,
                                            );
                                        })
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    h_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .when_some(
                                                            partition_status_icon(status, cx),
                                                            |row, icon| row.child(icon),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_color(
                                                                    if configurable
                                                                        || status.is_some()
                                                                    {
                                                                        cx.theme().foreground
                                                                    } else {
                                                                        cx.theme().muted_foreground
                                                                    },
                                                                )
                                                                .child(partition.name.clone()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_2()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(badge.1)
                                                        .when(badge.3, |el| {
                                                            el.font_family(
                                                                cx.theme().mono_font_family.clone(),
                                                            )
                                                        })
                                                        .text_xs()
                                                        .text_color(badge.2)
                                                        .child(badge.0),
                                                ),
                                        )
                                    }))
                                    .children((0..padding).map(|_| div().flex_1().min_w_0()))
                            }))
                            .into_any_element()
                    }),
            )
            .when(total > 0 && selected_count == 0, |card| {
                card.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().warning)
                        .child(if self.phoenix {
                            t!("flashing.partitions.hint")
                        } else {
                            t!("flashing.native.selection")
                        }),
                )
            })
    }

    fn progress_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let percent = self.progress.overall_percent();
        let device_count = self.progress.devices().count();
        let progress_label = if device_count == 1 {
            let (device, _) = self.progress.devices().next().unwrap();
            t!("flashing.device.progress", number = device)
        } else {
            t!("flashing.progress")
        };
        let progress_text: SharedString = percent
            .map(|percent| format!("{percent}%").into())
            .unwrap_or_else(|| {
                if self.phase == Phase::Unclaimed {
                    t!("flashing.progress.unclaimed")
                } else if self.is_burning() {
                    t!("flashing.progress.preparing")
                } else {
                    "—".into()
                }
            });
        let color = self.phase_color(cx);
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
                    .child(
                        div()
                            .id("flashing-phase")
                            .test_support()
                            .aria_label(self.phase_label())
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(color.opacity(0.14))
                            .text_color(color)
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.phase_label()),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.phase_hint()),
                    )
                    .when_some(
                        self.progress
                            .single_device()
                            .and_then(|d| d.storage_summary.clone()),
                        |row, summary| {
                            row.child(
                                div()
                                    .id("flashing-device-info")
                                    .test_support()
                                    .aria_label(summary.clone())
                                    .ml_auto()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(cx.theme().muted)
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(summary),
                            )
                        },
                    )
                    .child(
                        div()
                            .ml_auto()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .when(
                                device_count == 0
                                    && (self.burn_started.is_some()
                                        || self.last_duration.is_some()),
                                |label| {
                                    let text = if matches!(
                                        self.phase,
                                        Phase::Preparing | Phase::Unclaimed
                                    ) {
                                        t!("flashing.detected_elapsed", time = self.elapsed())
                                    } else if self.burn_started.is_some() {
                                        t!("flashing.elapsed", time = self.elapsed())
                                    } else {
                                        t!("flashing.last_elapsed", time = self.elapsed())
                                    };
                                    label.child(
                                        div()
                                            .id("flashing-elapsed")
                                            .test_support()
                                            .aria_label(text.clone())
                                            .child(text),
                                    )
                                },
                            ),
                    ),
            )
            .when(device_count <= 1, |card| {
                card.child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .child(
                            div()
                                .id("flashing-progress-label")
                                .test_support()
                                .aria_label(progress_label.clone())
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(progress_label.clone()),
                        )
                        .child(
                            div()
                                .id("flashing-progress-value")
                                .test_support()
                                .aria_label(progress_text.clone())
                                .text_lg()
                                .text_color(color)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(progress_text),
                        ),
                )
                .child(
                    div().id("flashing-primary-progress").test_support().child(
                        Progress::new("flashing-overall")
                            .accessibility_label(progress_label)
                            .rounded_full()
                            .color(color)
                            .loading(self.is_burning() && percent.is_none())
                            .value(percent.map_or(0., f32::from)),
                    ),
                )
                .children(self.progress.devices().map(|(device, state)| {
                    let stage_info = device_stage_text(state);
                    let transfer = format_transfer_metrics(state);
                    h_flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .flex_wrap()
                                .gap_2()
                                .child(self.device_info(*device, state, cx))
                                .when_some(transfer, |row, metrics| {
                                    row.child(
                                        div()
                                            .id("flashing-transfer-metrics")
                                            .test_support()
                                            .aria_label(metrics.clone())
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(metrics),
                                    )
                                }),
                        )
                        .when_some(stage_info, |row, (text, tone)| {
                            row.child(
                                div()
                                    .id("flashing-progress-stage")
                                    .test_support()
                                    .aria_label(text.clone())
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(if matches!(tone, Tone::Normal | Tone::Danger) {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(match tone {
                                        Tone::Danger => cx.theme().danger,
                                        Tone::Normal => cx.theme().foreground,
                                        _ => cx.theme().muted_foreground,
                                    })
                                    .child(text),
                            )
                        })
                }))
            })
            .when_some(
                self.progress
                    .stage()
                    .filter(|_| device_count == 0)
                    .map(str::to_string),
                |card, stage| {
                    let text = t!("flashing.stage", stage = stage);
                    card.child(
                        div()
                            .id("flashing-progress-stage")
                            .test_support()
                            .aria_label(text.clone())
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(text),
                    )
                },
            )
            .when(device_count > 1, |card| {
                card.child(v_flex().gap_1p5().children(self.progress.devices().map(
                    |(device, state)| {
                        let stage_info = device_stage_text(state);
                        h_flex()
                            .id(("flashing-device-progress", u64::from(*device)))
                            .test_support()
                            .gap_2()
                            .child(
                                div()
                                    .w_16()
                                    .text_xs()
                                    .child(t!("flashing.device", number = device)),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Progress::new(SharedString::from(format!(
                                        "flashing-device-{device}"
                                    )))
                                    .xsmall()
                                    .value(f32::from(state.percent))
                                    .color(
                                        if state.finished && !state.success {
                                            cx.theme().danger
                                        } else {
                                            cx.theme().success
                                        },
                                    ),
                                ),
                            )
                            .child(
                                div()
                                    .w_10()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{}%", state.percent)),
                            )
                            .child(self.device_info(*device, state, cx))
                            .child(
                                div()
                                    .max_w_48()
                                    .truncate()
                                    .text_xs()
                                    .text_color(match stage_info.as_ref().map(|(_, tone)| *tone) {
                                        Some(Tone::Danger) => cx.theme().danger,
                                        Some(Tone::Normal) => cx.theme().foreground,
                                        _ => cx.theme().muted_foreground,
                                    })
                                    .children(stage_info.map(|(text, _)| text)),
                            )
                    },
                )))
            })
            .when(
                self.last_result.is_some()
                    || self.progress.devices().any(|(_, state)| state.finished),
                |card| card.child(self.result_summary(cx)),
            )
    }

    fn device_info(&self, device: u32, state: &DeviceProgress, cx: &App) -> impl IntoElement {
        let status = if state.interrupted {
            t!("flashing.device.state.interrupted")
        } else if !state.finished {
            t!("flashing.phase.burning")
        } else if state.success {
            t!("flashing.device.state.success")
        } else {
            t!("flashing.device.state.failed")
        };
        let elapsed = state.elapsed(Instant::now()).as_secs();
        let elapsed = t!(
            "flashing.elapsed",
            time = format!("{:02}:{:02}", elapsed / 60, elapsed % 60)
        );
        h_flex()
            .gap_2()
            .text_xs()
            .child(
                div()
                    .id(("flashing-device-state", u64::from(device)))
                    .test_support()
                    .aria_label(status.clone())
                    .text_color(if !state.finished {
                        cx.theme().primary
                    } else if state.success {
                        cx.theme().success
                    } else {
                        cx.theme().danger
                    })
                    .child(status),
            )
            .child(
                div()
                    .id(("flashing-device-elapsed", u64::from(device)))
                    .test_support()
                    .aria_label(elapsed.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(elapsed),
            )
    }

    fn result_summary(&self, cx: &App) -> impl IntoElement {
        v_flex()
            .gap_1()
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .when_some(
                self.last_result.filter(|_| self.progress.is_empty()),
                |summary, success| {
                    let text = if success {
                        t!("flashing.result.success")
                    } else {
                        t!("flashing.result.failed")
                    };
                    summary.child(
                        div()
                            .id("flashing-result-summary")
                            .test_support()
                            .aria_label(text.clone())
                            .text_color(if success {
                                cx.theme().success
                            } else {
                                cx.theme().danger
                            })
                            .child(text),
                    )
                },
            )
            .children(
                self.progress
                    .devices()
                    .filter(|(_, state)| state.finished)
                    .map(|(device, state)| {
                        let device_success = state.success;
                        let text = if state.interrupted {
                            t!("flashing.device.interrupted", number = device)
                        } else if device_success {
                            t!("flashing.device.success", number = device)
                        } else {
                            t!("flashing.device.failed", number = device)
                        };
                        div()
                            .id(("flashing-result-device", u64::from(*device)))
                            .test_support()
                            .aria_label(text.clone())
                            .text_color(if device_success {
                                cx.theme().success
                            } else {
                                cx.theme().danger
                            })
                            .child(text)
                    }),
            )
    }

    fn log_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let dispatch = self.dispatch.clone();
        let log_text = self.log_text();
        let total_lines = self.logs.len();
        let filtered_lines = self.filtered_log_count();
        let is_filtered = self.log_errors_only || !self.log_filter.is_empty();
        let lines_label = if is_filtered {
            t!(
                "flashing.log.lines_filtered",
                shown = filtered_lines,
                total = total_lines
            )
        } else {
            t!("flashing.log.lines", count = total_lines)
        };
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
                                    .child(lines_label),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("flashing-save-log")
                                    .xsmall()
                                    .ghost()
                                    .icon(CatalogIcon::Save)
                                    .label(t!("flashing.log.save"))
                                    .disabled(total_lines == 0)
                                    .on_click({
                                        let dispatch = dispatch.clone();
                                        move |_, window, cx| {
                                            dispatch.dispatch_action(
                                                &FlashingAction(FlashingCommand::SaveLog),
                                                window,
                                                cx,
                                            )
                                        }
                                    }),
                            )
                            .child(
                                Button::new("flashing-clear-log")
                                    .xsmall()
                                    .ghost()
                                    .icon(CatalogIcon::Trash)
                                    .label(t!("flashing.log.clear"))
                                    .on_click({
                                        let dispatch = dispatch.clone();
                                        move |_, window, cx| {
                                            dispatch.dispatch_action(
                                                &FlashingAction(FlashingCommand::ClearLog),
                                                window,
                                                cx,
                                            )
                                        }
                                    }),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .flex_wrap()
                    .items_center()
                    .when_some(self.log_search_input.as_ref(), |row, input| {
                        row.child(
                            div().flex_1().min_w(px(120.)).child(
                                Input::new(input).xsmall().cleanable(true).prefix(
                                    Icon::new(IconName::Search)
                                        .xsmall()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                            ),
                        )
                    })
                    .child(
                        Button::new("flashing-log-errors-only")
                            .xsmall()
                            .icon(CatalogIcon::ListFilter)
                            .label(t!("flashing.log.errors_only"))
                            .map(|button| {
                                if self.log_errors_only {
                                    button.primary()
                                } else {
                                    button.ghost()
                                }
                            })
                            .on_click({
                                let dispatch = dispatch.clone();
                                move |_, window, cx| {
                                    dispatch.dispatch_action(
                                        &FlashingAction(FlashingCommand::ToggleLogErrorsOnly),
                                        window,
                                        cx,
                                    )
                                }
                            }),
                    )
                    .child(
                        Checkbox::new("flashing-follow")
                            .small()
                            .label(t!("flashing.log.follow"))
                            .checked(self.follow)
                            .on_click({
                                let dispatch = dispatch.clone();
                                move |_, window, cx| {
                                    dispatch.dispatch_action(
                                        &FlashingAction(FlashingCommand::ToggleFollow),
                                        window,
                                        cx,
                                    )
                                }
                            }),
                    ),
            )
            .child(
                div()
                    .id("flashing-log")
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
                    .capture_any_mouse_up(cx.listener(|panel, event: &MouseUpEvent, _, cx| {
                        if event.button != MouseButton::Left {
                            return;
                        }
                        panel.pending_log_copy = TerminalInteraction::current(cx).copy_on_select
                            && panel.log_selection.snapshot(cx).is_some_and(|snapshot| {
                                let log = Some(panel.log_selection.entity_id());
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
                            .id("flashing-log-text")
                            .test_support()
                            .w_full()
                            .cursor_text()
                            .text_color(cx.theme().foreground)
                            .child(SelectableText::with_handle(
                                "flashing-log-content",
                                self.log_selection.clone(),
                                log_text,
                            )),
                    ),
            )
    }
}

impl EventEmitter<PanelEvent> for FlashingPanel {}
impl EventEmitter<FlashingPanelEvent> for FlashingPanel {}

impl Drop for FlashingPanel {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Focusable for FlashingPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for FlashingPanel {
    fn panel_name(&self) -> &'static str {
        "FlashingPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_active = active;
        if active {
            self.unread_output = false;
            self.show(window, cx);
        } else if self.is_burning() {
            self.unread_output = true;
            cx.notify();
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
        self.shutdown();
        self._ticks = Task::ready(());
        cx.emit(FlashingPanelEvent::Closed);
    }
}

impl Panel for FlashingPanel {
    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (group, panel) = (self.tab_group.clone(), cx.entity_id());
        ClosableTabTitle::new("flashing-tab", super::FlashingMark, t!("flashing.title"))
            .unread(self.unread_output)
            .closable("close-flashing", Box::new(CloseFlashing))
            .context_menu(move |menu, _, cx| tab_menu(menu, group.clone(), panel, cx))
    }

    fn dropdown_menu(
        &mut self,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> PopupMenu {
        tab_menu(menu, self.tab_group.clone(), cx.entity_id(), cx)
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}

impl Render for FlashingPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_inputs(window, cx);
        if std::mem::take(&mut self.pending_log_copy)
            && let Some(selection) = self.log_selection.snapshot(cx)
        {
            let log_selection = self.log_selection.clone();
            window.defer(cx, move |window, cx| {
                if log_selection.snapshot(cx) == Some(selection) && !selection.is_selecting() {
                    let text = TextSelection::selected_text(window, cx);
                    if !text.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
            });
        }
        let tool_ready = self.tool_dir.is_some();
        let tool_state = if let Some(dir) = &self.tool_dir {
            t!("flashing.tool.ready", path = dir.display())
        } else {
            t!("flashing.tool.missing")
        };
        let firmware = self
            .firmware
            .as_ref()
            .map(|path| SharedString::from(path.display().to_string()))
            .unwrap_or_else(|| t!("flashing.no_firmware"));
        let firmware_name = self
            .firmware
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| SharedString::from(name.to_string_lossy().into_owned()));
        let firmware_size = self.source.file_size().map(format_bytes);
        let created = self.source.created_at().map(|created| {
            let local = chrono::DateTime::<chrono::Local>::from(created);
            t!(
                "flashing.firmware_created",
                time = local.format("%Y-%m-%d %H:%M:%S")
            )
        });
        let (recent_firmwares, saved_log_width) = {
            let settings = self.settings.read(cx).settings();
            (
                settings.flashing_recent_firmwares.clone(),
                settings.flashing_log_width,
            )
        };
        let log_width = saved_log_width.unwrap_or(DEFAULT_LOG_WIDTH);
        let can_pick_firmware = (!self.phoenix || tool_ready) && self.can_configure();
        let drop_dispatch = self.dispatch.clone();
        let conflicts_summary = self.conflicting_tools_summary();
        let has_conflicts = !self.conflicting_tools.is_empty();

        let firmware_status = if self.firmware.is_none() {
            t!("flashing.meta.none")
        } else if self.phase == Phase::ReadingFirmware {
            t!("flashing.meta.reading")
        } else if let Some(hint) = self.source_hint() {
            hint
        } else {
            t!("flashing.meta.ready")
        };
        let tile_border = cx.theme().border;
        let tile_bg = cx.theme().background;
        let tile_muted = cx.theme().muted_foreground;
        let stat_tile = move |title: SharedString, value: SharedString| {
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
                        .child(value),
                )
        };

        v_flex()
            .id("flashing")
            .test_support()
            .track_focus(&self.focus_handle)
            .size_full()
            .p_4()
            .gap_3()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .drag_over::<ExternalPaths>(|style, _, _, cx| {
                style.border_2().border_color(cx.theme().primary)
            })
            .on_drop(move |paths: &ExternalPaths, window, cx| {
                if !can_pick_firmware {
                    return;
                }
                if let Some(path) = paths.paths().iter().find(|path| {
                    path.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("img"))
                }) {
                    drop_dispatch.dispatch_action(
                        &FlashingAction(FlashingCommand::SelectFirmwarePath(path.clone())),
                        window,
                        cx,
                    );
                }
            })
            .when(!self.phoenix, |panel| panel.child(self.native_toolbar(cx)))
            .when(self.phoenix, |panel| panel.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .id("flashing-tool-directory")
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
                                        "flashing-open-tool",
                                        t!("flashing.tool.open"),
                                        FlashingCommand::OpenToolDirectory,
                                        false,
                                    )
                                    .xsmall()
                                    .ghost()
                                    .icon(CatalogIcon::ExternalLink),
                                )
                            })
                            .child(
                                self.command_button(
                                    "flashing-choose-tool",
                                    t!("flashing.tool.choose"),
                                    FlashingCommand::ChooseToolDirectory,
                                    !self.can_choose_tool(),
                                )
                                .xsmall()
                                .outline()
                                .icon(CatalogIcon::FolderRoot),
                            )
                            .child(
                                self.command_button(
                                    "flashing-native-key",
                                    t!("flashing.key.button"),
                                    FlashingCommand::OpenKeyManager,
                                    false,
                                )
                                .xsmall()
                                .outline()
                                .icon(CatalogIcon::KeyRound)
                                .tooltip(t!("flashing.key.button_tooltip")),
                            )
                            .child(self.reset_layout_button()),
                    ),
            ))
            .when(self.phoenix && has_conflicts, |panel| {
                panel.child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(cx.theme().danger.opacity(0.45))
                        .bg(cx.theme().danger.opacity(0.08))
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    Icon::new(CatalogIcon::CircleAlert)
                                        .small()
                                        .text_color(cx.theme().danger),
                                )
                                .child(div().text_xs().text_color(cx.theme().danger).child(t!(
                                    "flashing.tool.conflict",
                                    programs = conflicts_summary.clone()
                                ))),
                        )
                        .child(
                            self.command_button(
                                "flashing-kill-conflicts",
                                t!("flashing.tool.kill_button"),
                                FlashingCommand::KillConflictingTools,
                                false,
                            )
                            .xsmall()
                            .danger(),
                        ),
                )
            })
            .child(
                div().flex_1().min_h_0().min_w_0().child(
                    h_resizable("flashing-split")
                        .with_state(&self.split)
                        .child(
                            resizable_panel()
                                .size_range(px(460.)..Pixels::MAX)
                                .child(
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
                                            div().flex_shrink_0().child(self.progress_card(cx)),
                                        )
                                        .child(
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
                                                                .items_center()
                                                                .flex_wrap()
                                                                .gap_2()
                                                                .child(
                                                                    div()
                                                                        .id("flashing-firmware-label")
                                                                        .test_support()
                                                                        .text_xl()
                                                                        .font_weight(
                                                                            FontWeight::SEMIBOLD,
                                                                        )
                                                                        .child(
                                                                            firmware_name
                                                                                .unwrap_or_else(
                                                                                    || {
                                                                                        t!(
                                                                                            "flashing.firmware"
                                                                                        )
                                                                                    },
                                                                                ),
                                                                        ),
                                                                )
                                                                .when(
                                                                    !self.phoenix
                                                                        && self.firmware_encrypted,
                                                                    |row| {
                                                                        let label = t!(
                                                                            "flashing.native.encrypted_badge"
                                                                        );
                                                                        row.child(
                                                                            div()
                                                                                .id("flashing-firmware-encrypted")
                                                                                .test_support()
                                                                                .aria_label(
                                                                                    label.clone(),
                                                                                )
                                                                                .px_2()
                                                                                .py_0p5()
                                                                                .rounded_full()
                                                                                .bg(cx
                                                                                    .theme()
                                                                                    .info
                                                                                    .opacity(0.14))
                                                                                .text_xs()
                                                                                .text_color(
                                                                                    cx.theme().info,
                                                                                )
                                                                                .child(label),
                                                                        )
                                                                    },
                                                                ),
                                                        )
                                                        .when_some(created, |row, created| {
                                                            row.child(
                                                                div()
                                                                    .id("flashing-firmware-created")
                                                                    .test_support()
                                                                    .aria_label(created.clone())
                                                                    .text_base()
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(
                                                                        cx.theme().foreground,
                                                                    )
                                                                    .tooltip(|window, cx| {
                                                                        Tooltip::new(t!(
                                                                            "flashing.firmware_created_hint"
                                                                        ))
                                                                        .build(window, cx)
                                                                    })
                                                                    .child(created),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .id("flashing-firmware-path")
                                                        .test_support()
                                                        .aria_label(firmware.clone())
                                                        .w_full()
                                                        .min_w_0()
                                                        .truncate()
                                                        .px_3()
                                                        .py_2()
                                                        .rounded_md()
                                                        .border_1()
                                                        .border_color(cx.theme().border)
                                                        .bg(cx.theme().background)
                                                        .font_family(
                                                            cx.theme().mono_font_family.clone(),
                                                        )
                                                        .text_sm()
                                                        .text_color(
                                                            cx.theme().foreground.opacity(0.88),
                                                        )
                                                        .when(self.firmware.is_some(), |path| {
                                                            let full_path = firmware.clone();
                                                            path.tooltip(move |window, cx| {
                                                                Tooltip::new(full_path.clone())
                                                                    .build(window, cx)
                                                            })
                                                        })
                                                        .child(firmware),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .child(stat_tile(
                                                            t!("flashing.meta.size"),
                                                            firmware_size
                                                                .map(SharedString::from)
                                                                .unwrap_or_else(|| {
                                                                    SharedString::from("—")
                                                                }),
                                                        ))
                                                        .child(stat_tile(
                                                            t!("flashing.meta.partitions"),
                                                            if !self.partitions.is_empty() {
                                                                t!(
                                                                    "flashing.firmware_parts_count",
                                                                    count = self.partitions.len()
                                                                )
                                                            } else if self.phase
                                                                == Phase::ReadingFirmware
                                                            {
                                                                t!("flashing.meta.reading")
                                                            } else {
                                                                SharedString::from("—")
                                                            },
                                                        ))
                                                        .child(stat_tile(
                                                            t!("flashing.meta.status"),
                                                            firmware_status,
                                                        )),
                                                )
                                                .when_some(
                                                    self.source_hint()
                                                        .filter(|_| self.progress.has_active()),
                                                    |panel, hint| {
                                                        panel.child(
                                                            div()
                                                                .id("flashing-source-status")
                                                                .test_support()
                                                                .aria_label(hint.clone())
                                                                .text_xs()
                                                                .text_color(cx.theme().warning)
                                                                .child(hint),
                                                        )
                                                    },
                                                )
                                                .child(div().h(px(1.)).bg(cx.theme().border))
                                                .child(self.firmware_actions(recent_firmwares, cx)),
                                        )
                                        .child(
                                            div().flex_shrink_0().child(self.mode_card(cx)),
                                        )
                                        .child(if self.partition_mode {
                                            self.partitions_card(cx).into_any_element()
                                        } else {
                                            self.partition_overview_card(cx).into_any_element()
                                        }),
                                        ),
                                ),
                        )
                        .child(
                            resizable_panel()
                                .size(px(log_width))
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

fn forward_aw_event(
    ports: &[shellrs_aw::Port],
    port: &shellrs_aw::Port,
    event: shellrs_aw::Event,
    percentages: &mut [Option<u8>],
    last_emit: &mut [Option<Instant>],
    tx: &std::sync::mpsc::Sender<NativeWorkEvent>,
) {
    let Some(index) = ports.iter().position(|target| target == port) else {
        return;
    };
    let device = index as u32 + 1;
    let label = port_label(port);
    let (text, tone) = match event {
        shellrs_aw::Event::Stage(stage) => {
            let text = native_stage(stage).to_string();
            if stage == shellrs_aw::Stage::Verify {
                let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DeviceVerifying {
                    device,
                }));
            } else if matches!(
                stage,
                shellrs_aw::Stage::WriteBoot | shellrs_aw::Stage::Reboot | shellrs_aw::Stage::Done
            ) {
                let _ = tx.send(NativeWorkEvent::Progress(
                    ParsedLine::DevicePartitionsDone { device },
                ));
            }
            let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DeviceStage {
                device,
                stage: text.clone(),
            }));
            (text, Tone::Muted)
        }
        shellrs_aw::Event::DeviceInfo {
            storage,
            secure,
            capacity,
        } => {
            let summary = format!("{storage} · {secure} · {}", format_bytes(capacity));
            let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DeviceInfo {
                device,
                summary,
            }));
            return;
        }
        shellrs_aw::Event::PartitionPlan(names) => {
            let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DevicePartitionPlan {
                device,
                total: names.len(),
            }));
            return;
        }
        shellrs_aw::Event::Partition(name) => {
            let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DevicePartition {
                device,
                partition: name.clone(),
            }));
            (name, Tone::Normal)
        }
        shellrs_aw::Event::Progress { written, total } => {
            let percent = (written.saturating_mul(100) / total.max(1)).min(99) as u8;
            let now = Instant::now();
            let due = last_emit[index].is_none_or(|prev| {
                now.saturating_duration_since(prev) >= Duration::from_millis(150)
            });
            if percentages[index] != Some(percent) || due || written >= total {
                percentages[index] = Some(percent);
                last_emit[index] = Some(now);
                let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::ProgressBytes {
                    device,
                    written,
                    total,
                }));
            }
            return;
        }
        shellrs_aw::Event::Finished(success) => {
            if success {
                let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::Progress {
                    device,
                    percent: 100,
                }));
            }
            let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DeviceFinished {
                device,
                success,
            }));
            return;
        }
        shellrs_aw::Event::Info(text) => (text, Tone::Muted),
        shellrs_aw::Event::Warning(text) => (text, Tone::Warning),
        shellrs_aw::Event::Error(text) => (text, Tone::Danger),
    };
    let _ = tx.send(NativeWorkEvent::Log(
        t!("flashing.native.log.device", port = label, text = text).to_string(),
        tone,
    ));
}

fn post_action_label(action: FlashPostAction) -> SharedString {
    match action {
        FlashPostAction::Reboot => t!("flashing.options.post_action.reboot"),
        FlashPostAction::PowerOff => t!("flashing.options.post_action.poweroff"),
        FlashPostAction::KeepInFes => t!("flashing.options.post_action.keep_in_fes"),
    }
}

fn format_transfer_metrics(state: &DeviceProgress) -> Option<SharedString> {
    if state.total_bytes == 0 || state.finished {
        return None;
    }
    let mut parts = vec![
        t!(
            "flashing.transfer.metrics",
            written = format_bytes(state.written_bytes),
            total = format_bytes(state.total_bytes)
        )
        .to_string(),
    ];
    if let Some(speed) = state.speed_bps.filter(|&bps| bps > 0) {
        parts.push(t!("flashing.transfer.speed", speed = format_bytes(speed)).to_string());
    }
    if let Some(eta) = state.eta() {
        let secs = eta.as_secs();
        parts.push(
            t!(
                "flashing.transfer.eta",
                time = format!("{:02}:{:02}", secs / 60, secs % 60)
            )
            .to_string(),
        );
    }
    Some(SharedString::from(parts.join(" · ")))
}

fn sanitize_filename(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || "._-".contains(ch) {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() || safe == "." || safe == ".." {
        "partition".into()
    } else {
        safe
    }
}

fn unique_output_file(dir: &std::path::Path, stem: &str, ext: &str) -> PathBuf {
    for suffix in 0usize..1000 {
        let name = if suffix == 0 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}_{}.{ext}", suffix + 1)
        };
        let candidate = dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}.{ext}"))
}

fn device_stage_text(state: &DeviceProgress) -> Option<(SharedString, Tone)> {
    if state.finished {
        if !state.success
            && let Some(part) = &state.failed_partition
        {
            return Some((
                t!("flashing.partition.failed_at", partition = part),
                Tone::Danger,
            ));
        }
        return None;
    }
    if let Some(part) = &state.current_partition {
        let current = state.completed_partitions.len() + 1;
        let total = state.planned_partitions;
        let text = match (state.verifying_partition, total > 0) {
            (true, true) => t!(
                "flashing.partition.verifying_of",
                partition = part,
                current = current.min(total),
                total = total
            ),
            (true, false) => t!("flashing.partition.verifying", partition = part),
            (false, true) => t!(
                "flashing.partition.writing_of",
                partition = part,
                current = current.min(total),
                total = total
            ),
            (false, false) => t!("flashing.partition.writing", partition = part),
        };
        return Some((text, Tone::Normal));
    }
    state
        .stage
        .as_deref()
        .map(|stage| (t!("flashing.stage", stage = stage), Tone::Muted))
}

fn partition_status_icon(status: Option<PartitionStatus>, cx: &App) -> Option<AnyElement> {
    match status? {
        PartitionStatus::Writing | PartitionStatus::Verifying => {
            Some(Spinner::new().xsmall().into_any_element())
        }
        PartitionStatus::Done => Some(
            Icon::new(CatalogIcon::CircleCheck)
                .xsmall()
                .text_color(cx.theme().success)
                .into_any_element(),
        ),
        PartitionStatus::Failed => Some(
            Icon::new(CatalogIcon::CircleAlert)
                .xsmall()
                .text_color(cx.theme().danger)
                .into_any_element(),
        ),
    }
}

fn partition_tile_aria(name: &str, status: Option<PartitionStatus>) -> SharedString {
    match status {
        Some(PartitionStatus::Writing) => {
            format!("{name} · {}", t!("flashing.partition.badge.writing")).into()
        }
        Some(PartitionStatus::Verifying) => {
            format!("{name} · {}", t!("flashing.partition.badge.verifying")).into()
        }
        Some(PartitionStatus::Done) => {
            format!("{name} · {}", t!("flashing.device.state.success")).into()
        }
        Some(PartitionStatus::Failed) => {
            format!("{name} · {}", t!("flashing.partition.badge.failed")).into()
        }
        None => SharedString::from(name.to_owned()),
    }
}

fn partition_grid_columns(count: usize) -> usize {
    match count {
        0 | 1 => 1,
        2..=6 => 2,
        7..=12 => 3,
        _ => 4,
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

fn create_extract_directory(firmware: &std::path::Path) -> Result<PathBuf, String> {
    let stem = firmware
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("firmware");
    let primary_parent = firmware
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    match try_create_unique_extract_dir(primary_parent, stem) {
        Ok(dir) => Ok(dir),
        Err(primary_error) => {
            if let Some(fallback_parent) = dirs::download_dir().or_else(dirs::desktop_dir)
                && fallback_parent != primary_parent
                && let Ok(dir) = try_create_unique_extract_dir(&fallback_parent, stem)
            {
                return Ok(dir);
            }
            Err(primary_error)
        }
    }
}

fn try_create_unique_extract_dir(parent: &std::path::Path, stem: &str) -> Result<PathBuf, String> {
    for suffix in 1usize..=999 {
        let name = if suffix == 1 {
            format!("{stem}_unpacked")
        } else {
            format!("{stem}_unpacked_{suffix}")
        };
        let candidate = parent.join(name);
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("{}: {error}", candidate.display())),
        }
    }
    Err(format!(
        "{}: too many existing extract folders",
        parent.display()
    ))
}

fn short_hash(hash: &str) -> &str {
    if hash.len() > 12 { &hash[..12] } else { hash }
}

fn format_partition_summary((offset, size, hash): &(u64, u64, String)) -> String {
    format!(
        "{} / {} / {}",
        format_bytes(*offset),
        format_bytes(*size),
        short_hash(hash)
    )
}

fn format_partition_change(change: &shellrs_aw::PartitionChange) -> String {
    match (&change.before, &change.after) {
        (None, Some((offset, size, hash))) => t!(
            "flashing.native.log.compare_added",
            name = change.name,
            offset = format_bytes(*offset),
            size = format_bytes(*size),
            hash = short_hash(hash)
        )
        .to_string(),
        (Some((offset, size, hash)), None) => t!(
            "flashing.native.log.compare_removed",
            name = change.name,
            offset = format_bytes(*offset),
            size = format_bytes(*size),
            hash = short_hash(hash)
        )
        .to_string(),
        (Some(before), Some(after)) => t!(
            "flashing.native.log.compare_changed",
            name = change.name,
            before = format_partition_summary(before),
            after = format_partition_summary(after)
        )
        .to_string(),
        (None, None) => change.name.clone(),
    }
}

fn port_label(port: &shellrs_aw::Port) -> String {
    String::from_utf8_lossy(&port.path).into_owned()
}

fn native_stage(stage: shellrs_aw::Stage) -> SharedString {
    use shellrs_aw::Stage;
    match stage {
        Stage::Detect => t!("flashing.native.detect"),
        Stage::DramInit => t!("flashing.native.dram"),
        Stage::LoadUboot => t!("flashing.native.uboot"),
        Stage::WaitFes => t!("flashing.native.fes"),
        Stage::Query => t!("flashing.native.query"),
        Stage::Erase => t!("flashing.native.erase"),
        Stage::WriteMbr => t!("flashing.native.mbr"),
        Stage::WritePartitions => t!("flashing.native.partitions"),
        Stage::WriteBoot => t!("flashing.native.boot"),
        Stage::Verify => t!("flashing.native.verify"),
        Stage::Reboot => t!("flashing.native.reboot"),
        Stage::Done => t!("flashing.native.log.burn_ok"),
    }
}

fn tab_menu(
    menu: PopupMenu,
    group: Option<WeakEntity<TabGroup>>,
    panel: EntityId,
    cx: &App,
) -> PopupMenu {
    close_tab_items(menu, CenterTab::Flashing, group, panel, cx)
}

fn normalize_result_line(line: &str) -> String {
    let Some((before, result)) = line.split_once("device burn result=") else {
        return line.to_string();
    };
    let Some((index, digit)) = result
        .char_indices()
        .find(|(_, character)| character.is_ascii_digit())
    else {
        return line.to_string();
    };
    let suffix = &result[index + digit.len_utf8()..];
    if !suffix
        .chars()
        .any(|character| character.is_ascii_alphanumeric())
    {
        return line.to_string();
    }
    format!("{before}device burn result={digit}")
}

fn recent_firmware_tooltip(path: &std::path::Path) -> SharedString {
    if path.is_absolute() {
        path.display().to_string().into()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path).display().to_string().into()
    } else {
        path.display().to_string().into()
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, Window,
        component::dock::Panel as _,
    };
    use std::time::{Duration, Instant};

    use super::{FlashingPanel, Phase, RunEvent};

    struct FlashingTitle(Entity<FlashingPanel>);

    fn phoenix_settings(cx: &mut TestAppContext) -> Entity<crate::settings::SettingsStore> {
        cx.new(|_| {
            let mut store = crate::settings::SettingsStore::in_memory();
            store
                .update_unnotified(|settings| settings.flashing_phoenix_console = true)
                .unwrap()
                .unwrap();
            store
        })
    }

    impl Render for FlashingTitle {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.0
                .update(cx, |panel, cx| panel.title(window, cx).into_any_element())
        }
    }

    fn line_event(text: &str) -> RunEvent {
        RunEvent::Line {
            at: Instant::now(),
            text: text.into(),
        }
    }

    fn exited_event(code: Option<i32>) -> RunEvent {
        RunEvent::Exited {
            at: Instant::now(),
            code,
            stopped: false,
        }
    }

    fn usb_event(at: Instant, present: bool) -> RunEvent {
        RunEvent::DeviceChanged {
            at,
            instance: r"USB\VID_1F3A&PID_EFE8\BOARD".into(),
            present,
        }
    }

    #[test]
    fn corrupted_result_suffixes_are_removed_without_hiding_clean_chinese_text() {
        assert_eq!(
            super::normalize_result_line("line[2199], device burn result=21222222p..."),
            "line[2199], device burn result=2"
        );
        assert_eq!(
            super::normalize_result_line("line[2200], device burn result=1 烧录完成"),
            "line[2200], device burn result=1 烧录完成"
        );
    }

    #[gpui_kit::test]
    fn background_burn_marks_the_flashing_tab_until_it_is_opened(cx: &mut TestAppContext) {
        use gpui_kit::{component::Root, px, size, test::TestWindowExt as _};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        let (run, _stopped) = super::Run::test_run();
        panel.update(cx, |panel, _| {
            panel.phase = Phase::Waiting;
            panel.run = Some(run);
            panel.tab_active = false;
        });
        let title = cx.new(|_| FlashingTitle(panel.clone()));
        let handle = cx.open_window(size(px(360.), px(80.)), |window, cx| {
            Root::new(title, window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .within("flashing-tab")
                    .try_find("new-output")
                    .is_none()
            );
            panel.update(cx, |panel, cx| {
                panel.handle_event(line_event("device:[2] fes plugin"));
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.within("flashing-tab").find("new-output").visible());
            panel.update(cx, |panel, cx| panel.show(window, cx));
            window.render_frame(cx);
            assert!(
                window
                    .within("flashing-tab")
                    .try_find("new-output")
                    .is_none()
            );
            panel.update(cx, |panel, cx| {
                gpui_kit::base::dock::Panel::set_active(panel, false, window, cx);
                panel.handle_event(line_event("device:[2] burn finish, result=Success"));
                panel.handle_event(line_event("device burn result=2"));
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.within("flashing-tab").find("new-output").visible());
        })
        .unwrap();
        panel.update(cx, |panel, _| {
            assert!(panel.has_unread_output());
        });
    }

    #[gpui_kit::test]
    fn the_flash_log_can_be_selected_and_copied_without_a_copy_button(cx: &mut TestAppContext) {
        use gpui_kit::base::TextSelection;
        use gpui_kit::component::Root;
        use gpui_kit::{point, px, size, test::TestWindowExt as _};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| {
            panel.phase = Phase::Waiting;
            panel.handle_event(line_event("line[2180], device [2] progress = 86%"));
            panel.handle_event(line_event("line[2199], device burn result=2 烧录完成"));
        });
        let handle = cx.open_window(size(px(1000.), px(800.)), |window, cx| {
            Root::new(panel, window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("flashing-copy-log").is_none());
            let bounds = window.find("flashing-log-text").bounds();
            window.drag(
                point(bounds.left() + px(2.), bounds.top() + px(3.)),
                point(bounds.left() + px(4.), bounds.bottom() - px(3.)),
                cx,
            );
            window.render_frame(cx);
            let selected = TextSelection::selected_text(window, cx);
            assert!(selected.contains("device [2] progress = 86%"));
            window.press("secondary-c", cx);
        })
        .unwrap();
        let copied = cx.read_from_clipboard().unwrap().text().unwrap();
        assert!(copied.contains("device [2] progress = 86%"));
        assert!(copied.contains("device burn result=2 烧录完成"));
    }

    #[gpui_kit::test]
    fn the_flash_log_copies_only_the_selected_line_when_copy_on_select_is_enabled(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::component::Root;
        use gpui_kit::{ClipboardItem, point, px, size, test::TestWindowExt as _};

        cx.update(crate::init);
        let selected_line = "device [2] progress = 86%";
        let sentinel = "clipboard unchanged";
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| {
            panel.logs.clear();
            panel.append(selected_line, super::Tone::Normal, Instant::now());
            panel.append("第二行不应复制", super::Tone::Normal, Instant::now());
        });
        let handle = cx.open_window(size(px(1000.), px(800.)), |window, cx| {
            Root::new(panel, window, cx)
        });
        for enabled in [false, true] {
            cx.update(|cx| {
                cx.set_global(crate::terminal::TerminalInteraction {
                    copy_on_select: enabled,
                    ..Default::default()
                });
                cx.write_to_clipboard(ClipboardItem::new_string(sentinel.into()));
            });
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let bounds = window.find("flashing-log-text").bounds();
                let top_line = bounds.top() + px(3.);
                window.drag(
                    point(bounds.left() + px(1.), top_line),
                    point(bounds.right() - px(2.), top_line),
                    cx,
                );
                window.render_frame(cx);
            })
            .unwrap();
            let copied = cx.read_from_clipboard().unwrap().text().unwrap();
            if enabled {
                assert_eq!(copied.trim_end(), format!("00:00 {selected_line}"));
            } else {
                assert_eq!(copied, sentinel);
            }
        }

        cx.update_window(handle.into(), |_, window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(sentinel.into()));
            window.click_at("flashing-log-text", point(px(8.), px(3.)), cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), sentinel);
    }

    #[gpui_kit::test]
    fn missing_firmware_is_retained_and_recovers_while_the_tab_is_inactive(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::component::{Root, dock::BasePanel as _};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("firmware.img");
        std::fs::write(&path, b"first image").unwrap();
        let timestamp = |seconds| {
            let times = std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds));
            #[cfg(windows)]
            let times = {
                use std::os::windows::fs::FileTimesExt as _;
                times.set_created(std::time::UNIX_EPOCH + Duration::from_secs(seconds + 3600))
            };
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(times)
                .unwrap();
            std::fs::metadata(&path)
                .unwrap()
                .created()
                .ok()
                .map(|created| {
                    let local = chrono::DateTime::<chrono::Local>::from(created);
                    format!("固件生成时间：{}", local.format("%Y-%m-%d %H:%M:%S"))
                })
        };
        let first_timestamp = timestamp(1_700_000_000);
        let settings = phoenix_settings(cx);
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        let (run, stopped) = super::Run::test_run();
        let at = Instant::now();
        panel.update(cx, |panel, cx| {
            panel.select_firmware(path.clone(), cx);
            panel.tool_dir = Some(directory.path().to_path_buf());
            panel.update_source(super::source::observe(&path), at);
            panel.firmware_ready(
                super::FirmwareInfo {
                    partitions: vec![super::FirmwarePartition {
                        index: 1,
                        name: "ROOTFS".into(),
                        ..Default::default()
                    }],
                    capabilities: super::FirmwareCapabilities::default(),
                    encrypted: false,
                },
                cx,
            );
            panel.partition_mode = true;
            panel.selected_partitions.insert(1);
            panel.run = Some(run);
            panel.restart_at = None;
            panel.next_source_probe = at + Duration::from_secs(3600);
        });
        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let created = window.try_find("flashing-firmware-created");
            assert_eq!(
                created.as_ref().and_then(|created| created.label()),
                first_timestamp.as_deref()
            );
            if let Some(created) = created {
                let label = window.find("flashing-firmware-label");
                let path = window.find("flashing-firmware-path");
                assert!(created.visible());
                assert!(created.bounds().left() >= label.bounds().right());
                assert!(path.bounds().top() >= created.bounds().bottom());
                assert_eq!(created.bounds().right(), path.bounds().right());
            }
        })
        .unwrap();
        std::fs::remove_file(&path).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_active(false, window, cx);
                let (sender, receiver) = std::sync::mpsc::channel();
                sender.send(super::Observation::Missing).unwrap();
                panel.source_probe = Some(receiver);
                panel.tick(cx);
                assert_eq!(panel.phase, Phase::FirmwareMissing);
                assert!(panel.firmware.as_ref() == Some(&path));
                assert!(stopped.load(std::sync::atomic::Ordering::Relaxed));
                let count = panel.logs.len();
                panel.update_source(super::Observation::Missing, at + Duration::from_secs(300));
                panel.tick(cx);
                assert_eq!(panel.logs.len(), count);
            });
            window.render_frame(cx);
            assert_eq!(window.find("flashing-phase").label(), Some("文件不存在"));
            assert_eq!(window.find("flashing-firmware-path").label(), path.to_str());
            assert!(window.try_find("flashing-firmware-created").is_none());
        })
        .unwrap();
        std::fs::write(&path, b"second image with a new partition layout").unwrap();
        let second_timestamp = timestamp(1_700_086_400);
        let present = super::source::observe(&path);
        panel.update(cx, |panel, cx| {
            panel.update_source(present.clone(), at + Duration::from_secs(301));
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::FirmwareUpdating);
            panel.update_source(present, at + Duration::from_secs(306));
            panel.apply_source_reload();
            assert_eq!(panel.phase, Phase::ReadingFirmware);
            let (inspection, _) = super::Run::test_run();
            panel.inspection = Some(inspection);
            let (sender, receiver) = std::sync::mpsc::channel();
            sender
                .send(Ok(super::FirmwareInfo {
                    partitions: vec![super::FirmwarePartition {
                        index: 3,
                        name: "ROOTFS".into(),
                        ..Default::default()
                    }],
                    capabilities: super::FirmwareCapabilities::default(),
                    encrypted: false,
                }))
                .unwrap();
            panel.inspection_receiver = Some(receiver);
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.selected_partitions.contains(&3));
            assert!(!panel.selected_partitions.contains(&1));
            assert!(panel.restart_at.is_some());
            assert_eq!(
                settings.read(cx).settings().flashing_firmware_path.as_ref(),
                Some(&path)
            );
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let created = window.try_find("flashing-firmware-created");
            assert_eq!(
                created.as_ref().and_then(|created| created.label()),
                second_timestamp.as_deref()
            );
        })
        .unwrap();
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[gpui_kit::test]
    fn source_changes_do_not_kill_active_devices_and_stop_prevents_automatic_recovery(
        cx: &mut TestAppContext,
    ) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        let (run, stopped) = super::Run::test_run();
        panel.update(cx, |panel, cx| {
            panel.phase = Phase::Waiting;
            panel.run = Some(run);
            panel.handle_event(line_event("device:[2] fes plugin"));
            panel.handle_event(line_event("device [2] progress = 30%"));
            panel.update_source(super::Observation::Missing, Instant::now());
            assert!(!panel.apply_source_reload());
            assert_eq!(panel.phase, Phase::Burning);
            assert!(!stopped.load(std::sync::atomic::Ordering::Relaxed));
            assert!(panel.source_hint().is_some());
            panel.handle_event(line_event("device:[2] burn finish, result=Success"));
            panel.apply_source_reload();
            assert_eq!(panel.phase, Phase::FirmwareMissing);
            assert!(stopped.load(std::sync::atomic::Ordering::Relaxed));
            assert!(panel.progress.devices().next().unwrap().1.success);
            panel.stop(cx);
            assert_eq!(panel.phase, Phase::Stopped);
            panel.tick(cx);
            assert!(panel.source_probe.is_none());
            assert!(!panel.apply_source_reload());
            let (sender, receiver) = std::sync::mpsc::channel();
            panel.source_probe = Some(receiver);
            panel.shutdown();
            assert!(sender.send(super::Observation::Missing).is_err());
        });
    }

    #[gpui_kit::test]
    fn fel_waits_through_packaging_and_only_a_present_board_is_handed_off(cx: &mut TestAppContext) {
        use gpui_kit::component::Root;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let folder = tempfile::tempdir().unwrap();
        let firmware = folder.path().join("board.img");
        std::fs::write(&firmware, b"new image").unwrap();
        let settings = phoenix_settings(cx);
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            for stays_connected in [false, true] {
                let at = Instant::now();
                panel.update(cx, |panel, cx| {
                    panel.select_firmware(firmware.clone(), cx);
                    panel.tool_dir = Some(folder.path().to_path_buf());
                    panel.update_source(super::Observation::Packing(None), at);
                    panel.apply_source_reload();
                    panel.handle_event(usb_event(at, true));
                    assert_eq!(panel.phase, Phase::FirmwareUpdating);
                    assert!(!panel.can_wait());
                    assert!(panel.run.is_none());
                    cx.notify();
                });
                window.render_frame(cx);
                assert_eq!(
                    window.find("flashing-phase").label(),
                    Some("已检测到开发板，新固件尚未就绪")
                );

                if !stays_connected {
                    panel.update(cx, |panel, cx| {
                        panel.handle_event(usb_event(at, false));
                        cx.notify();
                    });
                    window.render_frame(cx);
                    assert_eq!(window.find("flashing-phase").label(), Some("等待固件就绪"));
                }

                panel.update(cx, |panel, cx| {
                    let published = super::source::observe(&firmware);
                    panel.update_source(published.clone(), at);
                    panel.update_source(published, at + super::source::STABLE_INTERVAL);
                    panel.apply_source_reload();
                    assert_eq!(panel.phase, Phase::ReadingFirmware);
                    assert_eq!(panel.fel_waiting_for_firmware(), stays_connected);
                    panel.firmware_ready(
                        super::FirmwareInfo {
                            partitions: vec![],
                            capabilities: super::FirmwareCapabilities::default(),
                            encrypted: false,
                        },
                        cx,
                    );
                    assert!(panel.restart_at.take().is_some());
                    assert!(panel.can_wait());
                    assert!(panel.source.revision().is_some());
                    let (run, _) = super::Run::test_run();
                    let (_sender, receiver) = std::sync::mpsc::channel();
                    panel.set_listener(run, receiver);
                    assert_eq!(
                        panel.phase,
                        if stays_connected {
                            Phase::Preparing
                        } else {
                            Phase::Waiting
                        }
                    );
                    panel.retire_listener();
                    panel.retiring = None;
                });
            }
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn rendered_status_changes_on_usb_arrival_before_the_first_percentage(cx: &mut TestAppContext) {
        use gpui_kit::component::Root;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| panel.phase = Phase::Waiting);
        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("flashing-phase").label(), Some("等待设备"));
            panel.update(cx, |panel, cx| {
                panel.handle_event(usb_event(Instant::now(), true));
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(window.find("flashing-phase").label(), Some("已检测设备"));
            assert_eq!(
                window.find("flashing-progress-value").label(),
                Some("准备写入…")
            );
            panel.update(cx, |panel, cx| {
                panel.burn_started = Some(Instant::now() - super::DEVICE_CLAIM_NOTICE);
                panel.tick(cx);
            });
            window.render_frame(cx);
            assert_eq!(window.find("flashing-phase").label(), Some("等待工具接管"));
            assert_eq!(
                window.find("flashing-progress-value").label(),
                Some("尚未确认写入")
            );
            panel.update(cx, |panel, cx| {
                assert!(panel.progress.overall_percent().is_none());
                panel.handle_event(line_event("device [3] progress = 1%"));
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(window.find("flashing-phase").label(), Some("正在烧录"));
            assert_eq!(window.find("flashing-progress-value").label(), Some("1%"));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn eight_device_ui_keeps_other_writes_running_after_success_failure_and_slot_reuse(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::component::Root;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        let start = Instant::now() - Duration::from_secs(20);
        let (run, stopped) = super::Run::test_run();
        panel.update(cx, |panel, _| {
            panel.phase = Phase::Waiting;
            panel.run = Some(run);
            for device in 1..=8 {
                panel.handle_event(RunEvent::Line {
                    at: start + Duration::from_secs(device as u64),
                    text: format!("device:[{device}] fes plugin"),
                });
                panel.handle_event(RunEvent::Line {
                    at: start + Duration::from_secs(9),
                    text: format!("device [{device}] progress = {}%", device * 5),
                });
            }
            assert_eq!(panel.progress.devices().count(), 8);
        });
        let handle = cx.open_window(size(px(1400.), px(900.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("flashing-primary-progress").is_none());
            for device in 1..=8_u64 {
                assert!(window.find(("flashing-device-progress", device)).visible());
                assert_eq!(
                    window.find(("flashing-device-state", device)).label(),
                    Some("正在烧录")
                );
                assert!(window.find(("flashing-device-elapsed", device)).visible());
            }
            panel.update(cx, |panel, cx| {
                panel.handle_event(RunEvent::Line {
                    at: start + Duration::from_secs(10),
                    text: "device:[1] burn finish, result=Success".into(),
                });
                panel.handle_event(line_event("device burn result=2"));
                panel.handle_event(RunEvent::Line {
                    at: start + Duration::from_secs(12),
                    text: "device:[2] burn finish, result=Failed".into(),
                });
                panel.handle_event(line_event("device [3] progress = 62%"));
                assert_eq!(panel.phase, Phase::Burning);
                assert!(panel.last_result.is_none());
                assert!(!panel.can_configure());
                assert!(panel.restart_at.is_none());
                assert!(!stopped.load(std::sync::atomic::Ordering::Relaxed));
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find(("flashing-device-elapsed", 1_u64)).label(),
                Some("已用时 00:09")
            );
            assert_eq!(
                window.find(("flashing-device-elapsed", 2_u64)).label(),
                Some("已用时 00:10")
            );
            assert_eq!(
                window.find(("flashing-result-device", 1_u64)).label(),
                Some("设备 1 烧录成功")
            );
            assert_eq!(
                window.find(("flashing-result-device", 2_u64)).label(),
                Some("设备 2 烧录失败")
            );
            assert_eq!(
                window.find(("flashing-device-state", 8_u64)).label(),
                Some("正在烧录")
            );
            panel.update(cx, |panel, cx| {
                let other = panel
                    .progress
                    .devices()
                    .find(|(device, _)| **device == 8)
                    .unwrap()
                    .1
                    .clone();
                panel.handle_event(line_event("device:[1] fes plugin"));
                panel.handle_event(line_event("device [1] progress = 1%"));
                assert_eq!(
                    panel
                        .progress
                        .devices()
                        .find(|(device, _)| **device == 8)
                        .unwrap()
                        .1,
                    &other
                );
                assert_eq!(panel.phase, Phase::Burning);
                assert!(panel.restart_at.is_none());
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find(("flashing-result-device", 1_u64)).is_none());
            assert_eq!(
                window.find(("flashing-device-state", 1_u64)).label(),
                Some("正在烧录")
            );
            assert_eq!(
                window.find(("flashing-device-elapsed", 2_u64)).label(),
                Some("已用时 00:10")
            );
            panel.update(cx, |panel, cx| {
                panel.handle_event(exited_event(Some(-1073741819)));
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find(("flashing-result-device", 2_u64)).label(),
                Some("设备 2 烧录失败")
            );
            assert_eq!(
                window.find(("flashing-device-state", 8_u64)).label(),
                Some("已中断")
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn progress_bars_follow_actual_device_count_and_results_name_each_device(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::component::Root;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| panel.phase = Phase::Waiting);
        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("flashing-progress-label").label(),
                Some("烧录进度")
            );
            panel.update(cx, |panel, cx| {
                panel.handle_event(line_event("device [2] progress = 40%"));
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.find("flashing-primary-progress").visible());
            assert_eq!(
                window.find("flashing-progress-label").label(),
                Some("设备 2 烧录进度")
            );
            assert_eq!(window.find("flashing-progress-value").label(), Some("40%"));
            assert!(
                window
                    .try_find(("flashing-device-progress", 2_u64))
                    .is_none()
            );
            panel.update(cx, |panel, cx| {
                panel.handle_event(line_event("device:[2] burn finish, result=Success"));
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find(("flashing-result-device", 2_u64)).label(),
                Some("设备 2 烧录成功")
            );
            assert!(window.try_find("flashing-result-summary").is_none());
            panel.update(cx, |panel, cx| {
                panel.handle_event(line_event("device:[2] fes plugin"));
                panel.handle_event(line_event("device [3] progress = 20%"));
                panel.handle_event(line_event("device:[2] burn finish, result=Success"));
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("flashing-primary-progress").is_none());
            assert!(window.try_find("flashing-progress-label").is_none());
            assert!(window.find(("flashing-device-progress", 2_u64)).visible());
            assert!(window.find(("flashing-device-progress", 3_u64)).visible());
            assert!(window.try_find(("flashing-result-device", 3_u64)).is_none());
            panel.update(cx, |panel, cx| {
                panel.handle_event(line_event("device:[3] burn finish, result=Failed"));
                panel.handle_event(line_event("device burn result=2"));
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find(("flashing-result-device", 2_u64)).label(),
                Some("设备 2 烧录成功")
            );
            assert_eq!(
                window.find(("flashing-result-device", 3_u64)).label(),
                Some("设备 3 烧录失败")
            );
            panel.update(cx, |panel, cx| {
                panel.handle_event(line_event("device:[5] fes plugin"));
                panel.handle_event(line_event("device [5] progress = 1%"));
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.find("flashing-primary-progress").visible());
            assert_eq!(
                window.find("flashing-progress-label").label(),
                Some("设备 5 烧录进度")
            );
            for device in [2_u64, 3_u64, 5_u64] {
                assert!(
                    window
                        .try_find(("flashing-device-progress", device))
                        .is_none()
                );
                assert!(
                    window
                        .try_find(("flashing-result-device", device))
                        .is_none()
                );
            }
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_detected_device_without_tool_confirmation_shows_recovery_without_restarting(
        cx: &mut TestAppContext,
    ) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, cx| {
            panel.phase = Phase::Waiting;
            let (run, stopped) = super::Run::test_run();
            panel.run = Some(run);
            let detected = Instant::now() - super::DEVICE_CLAIM_NOTICE - Duration::from_secs(1);
            panel.handle_event(usb_event(detected, true));
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Unclaimed);
            assert!(panel.can_configure());
            assert!(panel.running());
            assert!(!panel.is_burning());
            assert!(panel.last_result.is_none());
            assert!(panel.restart_at.is_none());
            assert!(!stopped.load(std::sync::atomic::Ordering::Relaxed));
            let count = panel.logs.len();
            panel.tick(cx);
            panel.handle_event(usb_event(Instant::now(), true));
            assert_eq!(panel.logs.len(), count);
            assert_eq!(panel.phase, Phase::Unclaimed);
            panel.handle_event(line_event("device [3] progress = 1%"));
            assert_eq!(panel.phase, Phase::Burning);
            assert_eq!(panel.burn_started, Some(detected));
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Burning);
        });
    }

    #[gpui_kit::test]
    fn preparation_exit_is_not_a_failed_burn_and_start_errors_do_not_override_last_success(
        cx: &mut TestAppContext,
    ) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, cx| {
            panel.phase = Phase::Waiting;
            panel.handle_event(usb_event(Instant::now() - Duration::from_secs(30), true));
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Unclaimed);
            panel.handle_event(line_event("device burn result=2"));
            assert_eq!(panel.phase, Phase::Unclaimed);
            assert!(panel.last_result.is_none());
            panel.handle_event(exited_event(Some(2)));
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.last_result.is_none());
            assert!(panel.burn_started.is_none());
            panel.last_result = Some(true);
            panel.progress.apply(super::ParsedLine::DeviceFinished {
                device: 3,
                success: true,
            });
            panel.handle_event(RunEvent::Failed {
                at: Instant::now(),
                error: "PhoenixSuit.exe is running".into(),
            });
            assert_eq!(panel.phase, Phase::Failed);
            assert_eq!(panel.last_result, Some(true));
            assert!(panel.restart_at.is_none());
        });
    }

    #[gpui_kit::test]
    fn fel_arrival_shows_activity_before_any_console_output_and_preserves_the_clock(
        cx: &mut TestAppContext,
    ) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| {
            panel.phase = Phase::Waiting;
            panel.last_result = Some(false);
            panel.progress.apply(super::ParsedLine::Progress {
                device: 3,
                percent: 83,
            });
            let detected_at = Instant::now() - Duration::from_secs(8);
            panel.handle_event(usb_event(detected_at, true));
            assert_eq!(panel.phase, Phase::Preparing);
            assert!(panel.is_burning());
            assert!(!panel.can_configure());
            assert_eq!(panel.burn_started, Some(detected_at));
            assert!(panel.last_result.is_none());
            assert!(panel.progress.overall_percent().is_none());
            assert!(panel.phase_hint().contains("FEL"));
            let count = panel.logs.len();
            panel.handle_event(usb_event(Instant::now(), true));
            assert_eq!(panel.logs.len(), count);
            panel.handle_event(usb_event(Instant::now(), false));
            panel.handle_event(usb_event(Instant::now(), true));
            assert_eq!(panel.burn_started, Some(detected_at));
            panel.handle_event(line_event("device:[3] fes plugin"));
            assert_eq!(panel.phase, Phase::Burning);
            assert_eq!(panel.burn_started, Some(detected_at));
            panel.handle_event(line_event("device [3] progress = 12%"));
            assert_eq!(panel.progress.overall_percent(), Some(12));
            panel.handle_event(line_event("device:[3] burn finish, result=Success"));
            panel.handle_event(line_event("device burn result=2"));
            assert_eq!(panel.last_result, Some(true));
            assert_eq!(panel.elapsed(), "00:08");
            let devices = panel.fel_devices.clone();
            panel.handle_event(RunEvent::DevicesPresent {
                at: Instant::now(),
                devices,
            });
            assert_eq!(panel.phase, Phase::Waiting);
            assert_eq!(panel.last_result, Some(true));
            panel.handle_event(usb_event(Instant::now(), false));
            panel.handle_event(usb_event(Instant::now(), true));
            assert_eq!(panel.phase, Phase::Preparing);
            assert!(panel.last_result.is_none());
            assert!(panel.progress.is_empty());
        });
    }

    #[gpui_kit::test]
    fn unplugging_before_writes_restores_waiting_but_usb_handover_does_not_interrupt_writes(
        cx: &mut TestAppContext,
    ) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, cx| {
            panel.phase = Phase::Waiting;
            panel.handle_event(usb_event(Instant::now(), true));
            panel.handle_event(usb_event(Instant::now() - Duration::from_secs(3), false));
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.can_configure());
            assert!(panel.last_result.is_none());
            assert!(panel.burn_started.is_none());
            panel.handle_event(usb_event(Instant::now(), true));
            panel.handle_event(line_event("device:[3] fes plugin"));
            panel.handle_event(usb_event(Instant::now() - Duration::from_secs(3), false));
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Burning);
            panel.stop(cx);
            panel.handle_event(usb_event(Instant::now(), true));
            assert_eq!(panel.phase, Phase::Stopped);
        });
    }

    #[gpui_kit::test]
    fn closing_cancels_every_owned_run_and_discards_pending_restart_events(
        cx: &mut TestAppContext,
    ) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, cx| {
            let (run, run_stopped) = super::Run::test_run();
            let (inspection, inspection_stopped) = super::Run::test_run();
            let (retiring, retiring_stopped) = super::Run::test_run();
            let (adb, adb_stopped) = super::Run::test_run();
            panel.run = Some(run);
            panel.inspection = Some(inspection);
            panel.retiring = Some(retiring);
            panel.adb_run = Some(adb);
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            sender.send(line_event("device:[1] fes plugin")).unwrap();
            panel.receiver = Some(receiver);
            let (inspection_sender, receiver) = std::sync::mpsc::channel();
            panel.inspection_receiver = Some(receiver);
            let (adb_sender, receiver) = std::sync::mpsc::channel();
            panel.adb_trigger = Some(receiver);
            panel.phase = Phase::Waiting;
            panel.picking = true;
            panel.listening = true;
            panel.restart_at = Some(Instant::now());

            panel.shutdown();
            for stopped in [
                run_stopped,
                inspection_stopped,
                retiring_stopped,
                adb_stopped,
            ] {
                assert!(stopped.load(std::sync::atomic::Ordering::Relaxed));
            }
            assert!(sender.send(line_event("device burn result=1")).is_err());
            assert!(inspection_sender.send(Err("late result".into())).is_err());
            assert!(adb_sender.send(Err("late ADB result".into())).is_err());
            assert!(!panel.picking);
            assert!(!panel.listening);
            assert!(panel.restart_at.is_none());
            assert!(panel.run.is_none());
            assert!(panel.inspection.is_none());
            assert!(panel.retiring.is_none());
            assert!(panel.adb_run.is_none());
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::EraseAll),
                cx,
            );
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Stopped);
            assert!(panel.restart_at.is_none());
        });
    }

    #[gpui_kit::test]
    fn releasing_the_panel_cancels_its_background_run(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        let (run, stopped) = super::Run::test_run();
        panel.update(cx, |panel, _| panel.run = Some(run));
        cx.update(|_| drop(panel));
        cx.run_until_parked();
        assert!(stopped.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[gpui_kit::test]
    fn completed_and_failed_burns_both_return_to_waiting(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| {
            panel.phase = Phase::Waiting;
            panel.handle_event(line_event("line[42], device:[1] fes plugin"));
            assert_eq!(panel.phase, Phase::Burning);
            panel.handle_event(line_event("line[43], device [1] progress = 45%"));
            assert_eq!(panel.progress.overall_percent(), Some(45));
            panel.handle_event(line_event("device:[1] burn finish, result=Success"));
            panel.handle_event(line_event("line[44], device burn result=1"));
            panel.handle_event(exited_event(Some(0)));
            assert_eq!(panel.phase, Phase::Waiting);
            assert_eq!(panel.last_result, Some(true));
            assert!(panel.restart_at.take().is_some());
            assert_eq!(panel.progress.overall_percent(), Some(100));

            panel.handle_event(line_event("line[42], device:[1] fes plugin"));
            panel.handle_event(line_event("line[44], device burn result=0"));
            panel.handle_event(exited_event(Some(0)));
            assert_eq!(panel.phase, Phase::Waiting);
            assert_eq!(panel.last_result, Some(false));
            assert!(panel.restart_at.take().is_some());

            panel.phase = Phase::Stopped;
            panel.handle_event(line_event("line[44], device burn result=1"));
            panel.handle_event(exited_event(Some(0)));
            assert_eq!(panel.phase, Phase::Stopped);
            assert!(panel.restart_at.is_none());
        });
    }

    #[gpui_kit::test]
    fn confirmed_device_success_survives_unused_slots_and_console_timeout(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| {
            panel.phase = Phase::Waiting;
            for line in [
                "line[2141], device:[3] fes plugin",
                "line[2153], device [3] progress = 83%",
                "line[2172], device:[3] burn finish, result=Success",
                "line[2192], device:[1]: None, device not plug in, result=No device",
                "line[2199], device burn result=2",
                "line[2235], Time out, result = 2",
            ] {
                panel.handle_event(line_event(line));
            }
            assert_eq!(panel.phase, Phase::Waiting);
            assert_eq!(panel.last_result, Some(true));
            assert_eq!(panel.progress.overall_percent(), Some(100));
            panel.handle_event(exited_event(Some(2)));
            assert_eq!(panel.last_result, Some(true));
            assert!(panel.restart_at.take().is_some());
            panel.handle_event(line_event("Detected 1 device, flashing..."));
            assert_eq!(panel.phase, Phase::Burning);
            assert!(panel.progress.is_empty());
            assert!(panel.last_result.is_none());
            assert!(panel.burn_started.is_some());
        });
    }

    #[gpui_kit::test]
    fn a_crashed_burn_keeps_its_failure_until_the_next_device_is_detected(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| {
            panel.phase = Phase::Waiting;
            panel.handle_event(line_event("device:[1] fes plugin"));
            panel.handle_event(line_event("device [1] progress = 68%"));
            panel.handle_event(exited_event(Some(-1073741819)));
            assert_eq!(panel.phase, Phase::Waiting);
            assert_eq!(panel.last_result, Some(false));
            assert_eq!(panel.progress.overall_percent(), Some(68));
            assert!(panel.restart_at.take().is_some());
            assert!(!panel.listening);

            panel.handle_event(line_event("device:[1] fes plugin"));
            assert_eq!(panel.phase, Phase::Burning);
            assert_eq!(panel.progress.overall_percent(), Some(0));
            assert!(panel.last_result.is_none());
            panel.handle_event(line_event("device [1] progress = 1%"));
            assert_eq!(panel.progress.overall_percent(), Some(1));
        });
    }

    #[gpui_kit::test]
    fn idle_listening_is_quiet_and_only_device_writes_start_the_timer(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, _| {
            panel.phase = Phase::Waiting;
            panel.logs.clear();
            for _ in 0..200 {
                panel.handle_event(line_event(
                    "line[1591], usbproproc service is ready, listening device...",
                ));
            }
            assert_eq!(panel.logs.len(), 1);
            assert!(panel.burn_started.is_none());
            panel.handle_event(line_event(
                "line[50], error: no device checkIn in 30 senconds, will end this process!",
            ));
            assert_eq!(panel.logs.len(), 1);
            panel.handle_event(exited_event(Some(1)));
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.restart_at.is_some());
            assert!(panel.last_result.is_none());

            panel.restart_at = None;
            panel.started = Instant::now() - Duration::from_secs(20);
            let detected_at = Instant::now() - Duration::from_secs(8);
            panel.handle_event(RunEvent::Line {
                at: detected_at,
                text: "device:[1] fes plugin".into(),
            });
            assert_eq!(panel.phase, Phase::Burning);
            assert!(panel.burn_started.is_some());
            assert_eq!(
                panel.log_clock(panel.logs.back().unwrap().at),
                Duration::ZERO
            );
            panel.handle_event(line_event("device [1] progress = 100%"));
            panel.handle_event(line_event("device:[1] burn finish, result=Success"));
            panel.handle_event(line_event("device burn result=1"));
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.burn_started.is_none());
            assert_eq!(panel.elapsed(), "00:08");
            assert!(panel.log_clock(panel.logs.back().unwrap().at) >= Duration::from_secs(8));
            assert_eq!(panel.last_result, Some(true));
            assert!(panel.restart_at.is_none());
            panel.handle_event(line_event("device:[1] fes plugin"));
            assert_eq!(panel.phase, Phase::Burning);
            assert!(panel.burn_started.is_some());
            assert_eq!(panel.progress.overall_percent(), Some(0));
            assert!(panel.last_result.is_none());
        });
    }

    #[gpui_kit::test]
    fn partitions_remain_editable_while_waiting_and_lock_only_during_writes(
        cx: &mut TestAppContext,
    ) {
        let settings = phoenix_settings(cx);
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, cx| {
            panel.partition_mode = true;
            panel.firmware = Some(std::path::PathBuf::from("firmware.img"));
            panel.partitions = vec![
                super::FirmwarePartition {
                    index: 1,
                    name: "BOOT".into(),
                    ..Default::default()
                },
                super::FirmwarePartition {
                    index: 2,
                    name: "ROOTFS".into(),
                    ..Default::default()
                },
            ];
            panel.phase = Phase::Ready;
            assert!(!panel.can_wait());
            panel.command(super::FlashingCommand::TogglePartition(88), cx);
            assert!(panel.selected_partitions.is_empty());
            panel.command(super::FlashingCommand::TogglePartition(1), cx);
            assert!(panel.can_wait());
            panel.command(super::FlashingCommand::SelectAllPartitions, cx);
            assert_eq!(
                panel
                    .selected_partitions
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                [1, 2]
            );
            panel.phase = Phase::Waiting;
            panel.command(super::FlashingCommand::TogglePartition(1), cx);
            assert_eq!(
                panel
                    .selected_partitions
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                [2]
            );
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.restart_at.is_some());
            panel.phase = Phase::Burning;
            panel.command(super::FlashingCommand::TogglePartition(2), cx);
            assert!(panel.selected_partitions.contains(&2));
            panel.phase = Phase::Ready;
            panel.command(super::FlashingCommand::SelectAllPartitions, cx);
            panel.command(super::FlashingCommand::SelectAllPartitions, cx);
            assert!(!panel.can_wait());
            assert_eq!(panel.phase, Phase::Ready);
            assert!(panel.restart_at.is_none());
        });
    }

    #[gpui_kit::test]
    fn waiting_allows_mode_changes_but_unsupported_erase_is_rejected(cx: &mut TestAppContext) {
        let settings = phoenix_settings(cx);
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.firmware = Some(std::path::PathBuf::from("firmware.img"));
            panel.phase = Phase::Waiting;
            panel.capabilities = Some(super::FirmwareCapabilities {
                plugin_product_version: None,
            });
            assert!(panel.can_configure());
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::EraseAll),
                cx,
            );
            assert_eq!(panel.mode, super::EraseMode::KeepData);
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::EraseLogical),
                cx,
            );
            assert_eq!(panel.mode, super::EraseMode::EraseLogical);
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.restart_at.is_some());
            assert!(panel.burn_started.is_none());
            assert_eq!(
                settings.read(cx).settings().flashing_erase_mode,
                super::EraseMode::EraseLogical
            );
            panel.stop(cx);
            assert_eq!(panel.phase, Phase::Stopped);
            assert!(panel.restart_at.is_none());
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::EraseLogical),
                cx,
            );
            assert_eq!(panel.phase, Phase::Waiting);
            panel.phase = Phase::Burning;
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::KeepData),
                cx,
            );
            assert_eq!(panel.mode, super::EraseMode::EraseLogical);
            assert!(!panel.can_configure());
        });
    }

    #[gpui_kit::test]
    fn changing_configuration_discards_old_events_and_drains_write_events_first(
        cx: &mut TestAppContext,
    ) {
        let settings = phoenix_settings(cx);
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, cx| {
            panel.phase = Phase::Waiting;
            panel.firmware = Some(std::path::PathBuf::from("firmware.img"));
            let (sender, receiver) = std::sync::mpsc::channel();
            panel.receiver = Some(receiver);
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::EraseLogical),
                cx,
            );
            assert!(
                sender
                    .send(RunEvent::Exited {
                        at: Instant::now(),
                        code: Some(1),
                        stopped: true
                    })
                    .is_err()
            );
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.restart_at.is_some());

            let (sender, receiver) = std::sync::mpsc::channel();
            panel.receiver = Some(receiver);
            sender.send(line_event("device:[1] fes plugin")).unwrap();
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::KeepData),
                cx,
            );
            assert_eq!(panel.phase, Phase::Burning);
            assert_eq!(panel.mode, super::EraseMode::EraseLogical);
        });
    }

    #[gpui_kit::test]
    fn replacing_firmware_clears_partitions_and_saves_a_compatible_erase_mode(
        cx: &mut TestAppContext,
    ) {
        let settings = phoenix_settings(cx);
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("replacement.img");
        std::fs::write(&path, b"fixture").unwrap();
        panel.update(cx, |panel, cx| {
            panel.phase = Phase::Waiting;
            panel.mode = super::EraseMode::EraseAll;
            panel.selected_partitions.insert(1);
            let (sender, receiver) = std::sync::mpsc::channel();
            panel.receiver = Some(receiver);
            panel.select_firmware(path.clone(), cx);
            assert_eq!(panel.firmware.as_ref(), Some(&path));
            assert_eq!(panel.phase, Phase::ReadingFirmware);
            assert!(!panel.can_configure());
            assert!(panel.selected_partitions.is_empty());
            assert!(sender.send(line_event("device:[1] fes plugin")).is_err());
            panel.firmware_ready(
                super::FirmwareInfo {
                    partitions: vec![],
                    capabilities: super::FirmwareCapabilities::default(),
                    encrypted: false,
                },
                cx,
            );
            assert_eq!(panel.mode, super::EraseMode::KeepData);
            assert_eq!(
                settings.read(cx).settings().flashing_erase_mode,
                super::EraseMode::KeepData
            );
            assert_eq!(panel.phase, Phase::Waiting);
            assert!(panel.can_configure());
            assert!(panel.burn_started.is_none());
        });
    }

    #[gpui_kit::test]
    fn selected_firmware_is_saved_and_restored_when_the_panel_is_recreated(
        cx: &mut TestAppContext,
    ) {
        let folder = tempfile::tempdir().unwrap();
        let firmware = folder.path().join("board.IMG");
        std::fs::write(&firmware, b"fixture").unwrap();
        let invalid = folder.path().join("board.txt");
        std::fs::write(&invalid, b"fixture").unwrap();
        let tools = folder.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        std::fs::write(tools.join("PhoenixConsole.exe"), []).unwrap();
        std::fs::write(tools.join("adb.exe"), []).unwrap();
        let settings = phoenix_settings(cx);
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.select_firmware(firmware.clone(), cx);
            panel.select_firmware(invalid, cx);
            assert_eq!(panel.firmware.as_ref(), Some(&firmware));
            assert_eq!(
                settings.read(cx).settings().flashing_firmware_path,
                Some(firmware.clone())
            );
            panel.select_tool_directory(tools.clone(), cx);
            assert_eq!(panel.firmware.as_ref(), Some(&firmware));
            assert_eq!(panel.phase, Phase::ReadingFirmware);
        });
        let reopened = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        reopened.read_with(cx, |panel, _| {
            assert_eq!(panel.firmware.as_ref(), Some(&firmware));
            assert_eq!(panel.tool_dir.as_ref(), Some(&tools));
            assert_eq!(panel.phase, Phase::ReadingFirmware);
            assert!(panel.inspection.is_none());
            assert!(panel.run.is_none());
            assert!(panel.burn_started.is_none());
        });
    }

    #[gpui_kit::test]
    fn recent_firmwares_follow_the_configured_limit_without_losing_the_current_image(
        cx: &mut TestAppContext,
    ) {
        let folder = tempfile::tempdir().unwrap();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        settings.update(cx, |store, cx| {
            store.update(|settings| settings.flashing_recent_limit = Some(10), cx);
        });
        panel.update(cx, |panel, cx| {
            for index in 0..11 {
                panel.select_firmware(folder.path().join(format!("{index}.img")), cx);
            }
            let recent = settings.read(cx).settings().flashing_recent_firmwares;
            assert_eq!(recent.len(), 10);
            assert_eq!(recent[0], folder.path().join("10.img"));
            assert_eq!(recent[9], folder.path().join("1.img"));
        });
        settings.update(cx, |store, cx| {
            store.update(|settings| settings.flashing_recent_limit = Some(0), cx);
        });
        panel.update(cx, |panel, cx| {
            let current = folder.path().join("current.img");
            panel.select_firmware(current.clone(), cx);
            let saved = settings.read(cx).settings();
            assert!(saved.flashing_recent_firmwares.is_empty());
            assert_eq!(saved.flashing_firmware_path, Some(current));
        });
    }

    #[gpui_kit::test]
    fn recent_firmwares_partition_selection_and_log_filters_work(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let fw_a = folder.path().join("a.img");
        let fw_b = folder.path().join("b.img");
        std::fs::write(&fw_a, b"a").unwrap();
        std::fs::write(&fw_b, b"b").unwrap();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.select_firmware(fw_a.clone(), cx);
            panel.select_firmware(fw_b.clone(), cx);
            panel.select_firmware(fw_a.clone(), cx);
            assert_eq!(
                settings.read(cx).settings().flashing_recent_firmwares,
                vec![fw_a.clone(), fw_b.clone()]
            );

            panel.firmware_ready(
                super::FirmwareInfo {
                    partitions: vec![
                        super::FirmwarePartition {
                            index: 0,
                            name: "boot".into(),
                            ..Default::default()
                        },
                        super::FirmwarePartition {
                            index: 1,
                            name: "rootfs".into(),
                            ..Default::default()
                        },
                        super::FirmwarePartition {
                            index: 2,
                            name: "env".into(),
                            ..Default::default()
                        },
                    ],
                    capabilities: super::FirmwareCapabilities::default(),
                    encrypted: false,
                },
                cx,
            );
            panel.command(super::FlashingCommand::TogglePartition(1), cx);
            assert_eq!(
                settings.read(cx).settings().flashing_selected_partitions,
                vec!["rootfs".to_string()]
            );
            panel.command(super::FlashingCommand::InvertPartitions, cx);
            assert_eq!(
                panel
                    .selected_partitions
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![0, 2]
            );
            panel.command(super::FlashingCommand::ClearPartitions, cx);
            assert!(panel.selected_partitions.is_empty());

            panel.command(super::FlashingCommand::TogglePartition(0), cx);
            panel.append("normal detail", super::Tone::Normal, Instant::now());
            panel.append("fatal write error", super::Tone::Danger, Instant::now());
            let total = panel.logs.len();
            panel.command(super::FlashingCommand::ToggleLogErrorsOnly, cx);
            assert!(panel.log_text().contains("fatal write error"));
            assert!(!panel.log_text().contains("normal detail"));
            assert_eq!(panel.logs.len(), total);

            panel.command(super::FlashingCommand::ClearRecentFirmwares, cx);
            assert!(
                settings
                    .read(cx)
                    .settings()
                    .flashing_recent_firmwares
                    .is_empty()
            );
        });

        let reopened = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        reopened.update(cx, |panel, cx| {
            panel.firmware_ready(
                super::FirmwareInfo {
                    partitions: vec![
                        super::FirmwarePartition {
                            index: 0,
                            name: "boot".into(),
                            ..Default::default()
                        },
                        super::FirmwarePartition {
                            index: 1,
                            name: "rootfs".into(),
                            ..Default::default()
                        },
                    ],
                    capabilities: super::FirmwareCapabilities::default(),
                    encrypted: false,
                },
                cx,
            );
            assert_eq!(
                panel
                    .selected_partitions
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![0]
            );
        });
    }

    #[gpui_kit::test]
    fn partition_checkboxes_progress_on_left_and_layout_reset_work(cx: &mut TestAppContext) {
        use gpui_kit::{component::Root, px, size, test::TestWindowExt as _};

        cx.update(gpui_kit::component::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        settings.update(cx, |store, cx| {
            store.update(|settings| settings.flashing_log_width = Some(500.), cx);
        });
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.partition_mode = true;
            panel.partitions = vec![
                super::FirmwarePartition {
                    index: 0,
                    name: "boot0".into(),
                    ..Default::default()
                },
                super::FirmwarePartition {
                    index: 1,
                    name: "uboot".into(),
                    ..Default::default()
                },
                super::FirmwarePartition {
                    index: 5,
                    name: "ROOTFS".into(),
                    ..Default::default()
                },
            ];
            panel.phase = Phase::Ready;
            cx.notify();
        });
        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let p0 = window.find("flashing-partition-0");
            let p5 = window.find("flashing-partition-5");
            assert!(p0.visible());
            assert!(p5.visible());
            assert!(p0.bounds().size.height >= px(46.));
            assert!(p5.bounds().size.height >= px(46.));

            let progress = window.find("flashing-primary-progress");
            let log = window.find("flashing-log");
            assert!(progress.bounds().right() <= log.bounds().left());
        })
        .unwrap();

        panel.update(cx, |panel, cx| {
            panel.command(super::FlashingCommand::ResetLayout, cx);
        });
        settings.read_with(cx, |store, _| {
            assert_eq!(store.settings().flashing_log_width, None);
        });
    }

    #[gpui_kit::test]
    fn eleven_partition_overview_does_not_clip_rows_on_short_windows(cx: &mut TestAppContext) {
        use gpui_kit::component::Root;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size};

        cx.update(gpui_kit::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.partition_mode = false;
            panel.partitions = (1..=11)
                .map(|index| super::FirmwarePartition {
                    index,
                    name: format!("PART_{index:02}"),
                    ..Default::default()
                })
                .collect();
            panel.phase = Phase::Ready;
            cx.notify();
        });
        let handle = cx.open_window(size(px(1280.), px(720.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let overview = window.find("flashing-partition-overview");
            // 11 partitions laid out in 3 columns = 4 rows * 44px + 3 * 10px gaps = 206px.
            assert!(
                overview.bounds().size.height >= px(206.),
                "expected partition overview to keep full 4-row height, got {:?}",
                overview.bounds().size.height
            );
        })
        .unwrap();
    }

    #[test]
    fn recent_firmware_tooltip_returns_absolute_path() {
        let folder = tempfile::tempdir().unwrap();
        let abs = folder.path().join("demo.img");
        assert_eq!(
            super::recent_firmware_tooltip(&abs).as_ref(),
            abs.display().to_string()
        );

        let rel = std::path::Path::new("demo.img");
        let resolved = super::recent_firmware_tooltip(rel);
        assert!(std::path::Path::new(resolved.as_ref()).is_absolute());
        assert!(resolved.ends_with("demo.img"));
    }

    #[gpui_kit::test]
    fn native_mode_allows_full_erase_without_usbtool_and_keeps_fel_passive(
        cx: &mut TestAppContext,
    ) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.firmware = Some(std::path::PathBuf::from("board.img"));
            panel.phase = Phase::Ready;
            panel.capabilities = Some(super::FirmwareCapabilities {
                plugin_product_version: None,
            });
            assert!(panel.supports_mode(super::EraseMode::EraseAll));
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::EraseAll),
                cx,
            );
            assert_eq!(panel.mode, super::EraseMode::EraseAll);
            // FEL arrival updates device count without switching native mode to Phoenix Preparing.
            panel.handle_event(usb_event(Instant::now(), true));
            assert_eq!(panel.fel_devices.len(), 1);
            assert_eq!(panel.phase, Phase::Ready);
            // Warnings stay visible under errors-only log filtering.
            panel.append(
                "unverified write warning",
                super::Tone::Warning,
                Instant::now(),
            );
            panel.command(super::FlashingCommand::ToggleLogErrorsOnly, cx);
            assert!(panel.log_text().contains("unverified write warning"));
        });
    }

    #[gpui_kit::test]
    fn native_mode_flashes_automatically_once_per_connection(cx: &mut TestAppContext) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("automatic.img");
        std::fs::write(&path, b"not a full image").unwrap();
        let scans = Arc::new(AtomicUsize::new(0));
        let counted = scans.clone();
        let scanner: crate::flashing::NativeScanner = Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(vec![shellrs_aw::Port {
                bus: 0,
                path: b"test-port".to_vec(),
            }])
        });
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(cx.focus_handle(), settings, scanner, false, cx)
        });
        let at = Instant::now();
        panel.update(cx, |panel, cx| {
            panel.firmware = Some(path);
            panel.phase = Phase::Ready;
            panel.capabilities = Some(super::FirmwareCapabilities {
                plugin_product_version: None,
            });
            panel.update_source(super::source::observe(panel.firmware.as_ref().unwrap()), at);
            panel.handle_event(usb_event(at, true));
            assert!(panel.native_auto_ready());
            assert_eq!(panel.phase_hint(), "检测到 FEL/FES 设备，即将自动烧录。");
            for _ in 0..200 {
                panel.tick(cx);
                if panel.native_task.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(scans.load(Ordering::SeqCst), 1);
            assert_eq!(panel.phase, Phase::Burning);
            assert!(panel.native_task.is_some());
            assert!(panel.burn_started.is_some());
            assert!(!panel.begin_auto_native_burn(cx));
            for _ in 0..200 {
                panel.tick(cx);
                if panel.native_task.is_none() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(panel.phase, Phase::Ready);
            assert_eq!(panel.last_result, Some(false));
            assert!(!panel.begin_auto_native_burn(cx));
            panel.tick(cx);
            assert_eq!(scans.load(Ordering::SeqCst), 1);

            panel.handle_event(usb_event(Instant::now(), false));
            panel.handle_event(usb_event(Instant::now(), true));
            for _ in 0..200 {
                panel.tick(cx);
                if panel.native_task.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(scans.load(Ordering::SeqCst), 2);
            assert_eq!(panel.phase, Phase::Burning);
            panel.stop(cx);
            assert!(!panel.begin_auto_native_burn(cx));
            assert_eq!(scans.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn extract_directory_auto_numbers_and_compare_formats_human_readable_diffs() {
        let folder = tempfile::tempdir().unwrap();
        let img = folder.path().join("a133.img");
        let first = super::create_extract_directory(&img).unwrap();
        let second = super::create_extract_directory(&img).unwrap();
        assert_eq!(first, folder.path().join("a133_unpacked"));
        assert_eq!(second, folder.path().join("a133_unpacked_2"));

        let added = super::format_partition_change(&shellrs_aw::PartitionChange {
            name: "boot".into(),
            before: None,
            after: Some((0, 1024, "abcdef0123456789".into())),
        });
        assert!(added.contains("boot"));
        assert!(added.contains("abcdef012345"));
        assert!(!added.contains("Some("));

        let changed = super::format_partition_change(&shellrs_aw::PartitionChange {
            name: "rootfs".into(),
            before: Some((1024, 4096, "111111111111aaaa".into())),
            after: Some((1024, 8192, "222222222222bbbb".into())),
        });
        assert!(changed.contains("rootfs"));
        assert!(changed.contains("111111111111"));
        assert!(changed.contains("222222222222"));
        assert!(!changed.contains("Some("));
    }

    #[gpui_kit::test]
    fn progress_card_and_partition_overview_reflect_live_partition_status(cx: &mut TestAppContext) {
        use super::ParsedLine;
        use gpui_kit::{component::Root, px, size, test::TestWindowExt as _};

        cx.update(gpui_kit::component::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.partition_mode = false;
            panel.partitions = vec![
                super::FirmwarePartition {
                    index: 0,
                    name: "boot".into(),
                    size: Some(32 * 1024 * 1024),
                    sparse: false,
                },
                super::FirmwarePartition {
                    index: 1,
                    name: "super".into(),
                    size: Some(1024 * 1024 * 1024),
                    sparse: true,
                },
                super::FirmwarePartition {
                    index: 2,
                    name: "recovery".into(),
                    size: Some(64 * 1024 * 1024),
                    sparse: false,
                },
            ];
            panel.phase = Phase::Burning;
            panel.progress.apply_at(
                ParsedLine::DevicePartitionPlan {
                    device: 1,
                    total: 3,
                },
                Instant::now(),
            );
            panel.progress.apply_at(
                ParsedLine::DevicePartition {
                    device: 1,
                    partition: "boot".into(),
                },
                Instant::now(),
            );
            panel.progress.apply_at(
                ParsedLine::DevicePartition {
                    device: 1,
                    partition: "super".into(),
                },
                Instant::now(),
            );
            panel
                .progress
                .apply_at(ParsedLine::DeviceVerifying { device: 1 }, Instant::now());
            panel.progress.apply_at(
                ParsedLine::Progress {
                    device: 1,
                    percent: 58,
                },
                Instant::now(),
            );
            cx.notify();
        });

        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("flashing-progress-stage").label(),
                Some("正在校验 super (2/3)")
            );
            assert_eq!(
                window.find("flashing-partition-done-count").label(),
                Some("已完成 1/3")
            );
            assert_eq!(
                window.find(("flashing-overview-partition", 0u64)).label(),
                Some("boot · 烧录成功")
            );
            assert_eq!(
                window.find(("flashing-overview-partition", 1u64)).label(),
                Some("super · 校验中")
            );
            assert_eq!(
                window.find(("flashing-overview-partition", 2u64)).label(),
                Some("recovery")
            );
        })
        .unwrap();

        panel.update(cx, |panel, cx| {
            panel.progress.apply_at(
                ParsedLine::DeviceFinished {
                    device: 1,
                    success: false,
                },
                Instant::now(),
            );
            panel.phase = Phase::Ready;
            panel.last_result = Some(false);
            cx.notify();
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("flashing-progress-stage").label(),
                Some("失败分区：super")
            );
            assert_eq!(
                window.find(("flashing-overview-partition", 1u64)).label(),
                Some("super · 失败")
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn native_options_transfer_metrics_and_manual_start_work(cx: &mut TestAppContext) {
        use super::{FlashPostAction, ParsedLine};
        use gpui_kit::{component::Root, px, size, test::TestWindowExt as _};

        cx.update(gpui_kit::component::init);
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));

        panel.update(cx, |panel, cx| {
            assert!(panel.verify);
            assert!(panel.auto_flash);
            assert_eq!(panel.post_action, FlashPostAction::Reboot);

            panel.command(super::FlashingCommand::ToggleVerify, cx);
            panel.command(
                super::FlashingCommand::SetPostAction(FlashPostAction::PowerOff),
                cx,
            );
            panel.command(super::FlashingCommand::ToggleAutoFlash, cx);
            assert!(!panel.verify);
            assert!(!panel.auto_flash);
            assert_eq!(panel.post_action, FlashPostAction::PowerOff);
        });
        settings.read_with(cx, |store, _| {
            assert_eq!(store.settings().flashing_verify, Some(false));
            assert_eq!(store.settings().flashing_auto_flash, Some(false));
            assert_eq!(
                store.settings().flashing_post_action,
                FlashPostAction::PowerOff
            );
        });

        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("flashing-native-start").visible());
            assert!(window.find("flashing-auto-flash").visible());
            assert!(window.find("flashing-verify").visible());
            assert!(window.find("flashing-post-action").visible());
            assert!(window.find("flashing-native-more-tools").visible());
        })
        .unwrap();

        let t0 = Instant::now();
        panel.update(cx, |panel, cx| {
            panel.phase = Phase::Burning;
            panel.progress.apply_at(
                ParsedLine::DeviceInfo {
                    device: 1,
                    summary: "eMMC · Normal · 14.56 GB".into(),
                },
                t0,
            );
            panel.progress.apply_at(
                ParsedLine::ProgressBytes {
                    device: 1,
                    written: 10 * 1024 * 1024,
                    total: 100 * 1024 * 1024,
                },
                t0,
            );
            panel.progress.apply_at(
                ParsedLine::ProgressBytes {
                    device: 1,
                    written: 30 * 1024 * 1024,
                    total: 100 * 1024 * 1024,
                },
                t0 + Duration::from_secs(2),
            );
            cx.notify();
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("flashing-device-info").label(),
                Some("eMMC · Normal · 14.56 GB")
            );
            let metrics = window
                .find("flashing-transfer-metrics")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(metrics.contains("30.0 MB / 100.0 MB"), "{metrics}");
            assert!(metrics.contains("MB/s"), "{metrics}");
            assert!(metrics.contains("约剩"), "{metrics}");
        })
        .unwrap();
    }
}
