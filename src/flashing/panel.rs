use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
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
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _,
    button::{Button, ButtonRounded, ButtonVariants as _},
    checkbox::Checkbox,
    dock::{BasePanel, Panel, PanelEvent, TabGroup},
    form::{Field, Form},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
    progress::Progress,
    radio::Radio,
    resizable::{ResizablePanelEvent, ResizableState, h_resizable, resizable_panel},
    scroll::ScrollableElement as _,
    select::{Select, SelectState},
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
use crate::shared::{
    ClosableTabTitle, RightClickMenu as _, close_tab_items, commit_footer, dismiss_form_error,
    form_error_notification,
};
use crate::terminal::TerminalInteraction;

use super::model::{
    DeviceProgress, FirmwarePartition, FlashHistory, FlashMode, FlashOutcome, FlashPostAction,
    FlashRecord, PartitionStatus,
};
use super::process::{
    AdbDeviceCandidate, AdbReboot, FirmwareInfo, inspect_firmware, start_adb_reboot,
};
use super::report::{BatchRow, Format};
use super::source::{self, Observation, SourceState};
use super::{EraseMode, FlashProgress, ParsedLine, Phase, Run, RunEvent};

const MAX_LOG_LINES: usize = 4000;
const FEL_STABLE_INTERVAL: Duration = Duration::from_millis(3500);
#[cfg(any(windows, test))]
const FEL_FAST_SETTLE_INTERVAL: Duration = Duration::from_millis(120);
const PANEL_INTERVAL: Duration = Duration::from_millis(80);
const SCAN_POLL_INTERVAL: Duration = Duration::from_millis(16);
const SCAN_POLL_WINDOW: Duration = Duration::from_millis(250);
#[cfg(any(windows, test))]
const FEL_ADB_FAST_WINDOW: Duration = Duration::from_secs(20);
const POST_REBOOT_COOLDOWN: Duration = Duration::from_secs(8);
#[cfg(any(windows, test))]
const DETECT_RETRY_INTERVAL: Duration = Duration::from_millis(400);
#[cfg(any(windows, test))]
const MAX_DETECT_ATTEMPTS: u8 = 5;
const DETECT_CACHE_TTL: Duration = Duration::from_secs(3);
const CONFIG_AUTO_FLASH_DELAY: Duration = Duration::from_millis(1500);
const DEFAULT_LOG_WIDTH: f32 = 380.;
const MIN_LOG_WIDTH: f32 = 260.;
const MAX_LOG_WIDTH: f32 = 760.;

/// The page's commands. Buttons dispatch these to the workspace, which owns
/// the panel and gives them back to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlashingCommand {
    ChooseFirmware,
    SelectFirmwarePath(PathBuf),
    ClearRecentFirmwares,
    StartViaAdb,
    StartViaAdbTarget(String),
    OpenKeyManager,
    Stop,
    ClearLog,
    SaveLog,
    ExportBatchCsv,
    ExportBatchJson,
    ToggleFollow,
    ToggleLogErrorsOnly,
    SetMode(EraseMode),
    SelectPartitionMode,
    TogglePartition(u32),
    SelectAllPartitions,
    InvertPartitions,
    ClearPartitions,
    ResetLayout,
    InspectFirmwareOffline,
    ExtractFirmware,
    ExtractSinglePartition(String),
    CompareFirmware,
    ToggleVerify,
    SetPostAction(FlashPostAction),
    ToggleAutoFlash,
    ToggleFastDetection,
    StartNativeFlash,
    RefreshNativePorts,
    ToggleTargetPort(String),
    SelectAllTargetPorts,
    FlashRawImage,
    ConvertFirmware(shellrs_aw::ConvertTarget),
    ReplacePartitionAndRepack(String),
    RetryFlashDevice(u32),
    ToggleFlashHistory,
    ClearFlashHistory,
    ToggleFlashHistoryRetention,
    ToggleSoundOnComplete,
    OpenLogDirectory,
    OpenArchivedLog(PathBuf),
    RecheckToolConflict,
    ToggleIgnoreToolConflict,
}

enum NativeWorkEvent {
    Log(String, Tone),
    Progress(ParsedLine),
    BurnStarted(Instant),
    TargetsGone(Vec<String>),
    Done(Result<(), String>),
}

#[derive(Clone, Copy, Debug)]
struct PendingDevice {
    arrived_at: Instant,
    deadline: Instant,
    attempts: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NativePlan {
    path: PathBuf,
    revision: source::FileStamp,
    mode: shellrs_aw::Mode,
    verify: bool,
    post_action: shellrs_aw::PostAction,
}

#[derive(Clone)]
struct RawPlan {
    path: PathBuf,
    revision: source::FileStamp,
    image: Arc<shellrs_aw::RawImage>,
    targets: super::NativeTargets,
    options: shellrs_aw::RawOptions,
    numbers: Vec<u32>,
    retrying: bool,
}

#[derive(Clone)]
enum NativeScanIntent {
    Detect(Instant),
    Burn(NativePlan, BTreeSet<String>, bool),
    BurnRaw(RawPlan),
    Retry(RetryPlan, u32),
    ListOnly,
}

#[derive(Clone)]
enum BurnImage {
    Firmware(shellrs_aw::Options),
    Raw(Arc<shellrs_aw::RawImage>, shellrs_aw::RawOptions),
}

const CONVERT_TARGETS: [shellrs_aw::ConvertTarget; 7] = [
    shellrs_aw::ConvertTarget::Emmc,
    shellrs_aw::ConvertTarget::SdCard,
    shellrs_aw::ConvertTarget::SdNand,
    shellrs_aw::ConvertTarget::Ufs,
    shellrs_aw::ConvertTarget::SpiNorAuto,
    shellrs_aw::ConvertTarget::SpiNor { size_mb: 16 },
    shellrs_aw::ConvertTarget::SpiNor { size_mb: 32 },
];

struct ConvertForm {
    target: Entity<SelectState<Vec<SharedString>>>,
    size: Entity<InputState>,
}

impl ConvertForm {
    fn new(
        initial: shellrs_aw::ConvertTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let labels = [
            t!("flashing.native.convert.target.emmc"),
            t!("flashing.native.convert.target.sdcard"),
            t!("flashing.native.convert.target.sdnand"),
            t!("flashing.native.convert.target.ufs"),
            t!("flashing.native.convert.target.spinor_auto"),
            t!("flashing.native.convert.target.spinor16"),
            t!("flashing.native.convert.target.spinor32"),
        ]
        .to_vec();
        let selected = CONVERT_TARGETS
            .iter()
            .position(|target| *target == initial)
            .unwrap_or(0);
        let target =
            cx.new(|cx| SelectState::new(labels, Some(IndexPath::new(selected)), window, cx));
        let size = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("flashing.native.convert.size_placeholder"))
        });
        Self { target, size }
    }

    fn selection(
        &self,
        cx: &App,
    ) -> Result<(shellrs_aw::ConvertTarget, Option<u64>), SharedString> {
        let target = self
            .target
            .read(cx)
            .selected_index(cx)
            .and_then(|index| CONVERT_TARGETS.get(index.row).copied())
            .unwrap_or(CONVERT_TARGETS[0]);
        let size = match target.parse_storage_size(self.size.read(cx).value().as_ref()) {
            Ok(size) => size,
            Err(_) => {
                return Err(t!("flashing.native.convert.size_invalid"));
            }
        };
        Ok((target, size))
    }
}

impl Render for ConvertForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_2()
            .child(
                Form::new()
                    .label_text_size(rems(0.9375))
                    .child(
                        Field::new()
                            .label(t!("flashing.native.convert.target"))
                            .child(
                                Select::new(&self.target)
                                    .id("convert-image-target")
                                    .h_9()
                                    .text_base(),
                            ),
                    )
                    .child(
                        Field::new()
                            .label(t!("flashing.native.convert.size"))
                            .child(
                                Input::new(&self.size)
                                    .id("convert-image-size")
                                    .h_9()
                                    .text_base(),
                            ),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("flashing.native.convert.size_hint")),
            )
    }
}

#[derive(Clone)]
struct RetryPlan {
    revision: source::FileStamp,
    fingerprint: String,
    image: BurnImage,
    mode: FlashMode,
    failed: BTreeMap<u32, (shellrs_aw::Port, String)>,
}

#[derive(Clone, Debug, Default)]
struct SessionStats {
    batches: u32,
    succeeded: u32,
    failed: u32,
    duration_ms: u64,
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
        storage_size: Option<u64>,
        output: PathBuf,
    },
    Repack {
        partition: String,
        replacement: PathBuf,
        output: PathBuf,
    },
    Burn {
        revision: source::FileStamp,
        targets: super::NativeTargets,
        image: BurnImage,
        fingerprint: String,
        mode: FlashMode,
        numbers: Vec<u32>,
        retrying: bool,
        require_fel: bool,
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
    ConfirmRaw,
    ConvertImage(shellrs_aw::ConvertTarget),
    OpenKeyManager,
    RecentFirmwareWarning(SharedString),
}

pub struct FlashingPanel {
    dispatch: FocusHandle,
    settings: Entity<SettingsStore>,
    focus_handle: FocusHandle,
    verify: bool,
    post_action: FlashPostAction,
    auto_flash: bool,
    fast_detection: bool,
    sound_on_complete: bool,
    firmware_encrypted: bool,
    firmware_snapshot: Option<super::process::FirmwareCheck>,
    fingerprinting: Option<Run>,
    firmware: Option<PathBuf>,
    mode: EraseMode,
    partition_mode: bool,
    partitions: Vec<FirmwarePartition>,
    selected_partitions: BTreeSet<u32>,
    partition_error: Option<String>,
    partition_search_input: Option<Entity<InputState>>,
    partition_filter: String,
    firmware_inspected: bool,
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
    follow: bool,
    scroll: ScrollHandle,
    started: Instant,
    burn_started: Option<Instant>,
    burn_log_started: Option<Duration>,
    last_duration: Option<Duration>,
    session_stats: SessionStats,
    batch_id: String,
    batch_rows: Vec<BatchRow>,
    exporting: bool,
    retry_plan: Option<RetryPlan>,
    history_open: bool,
    last_archived_log: Option<PathBuf>,
    external_tool_conflicts: Vec<String>,
    conflict_check: Option<Receiver<Result<Vec<String>, String>>>,
    next_conflict_check: Instant,
    ignore_tool_conflict: bool,
    conflict_standby_logged: bool,
    picking: bool,
    #[cfg(windows)]
    device_watch: Option<super::device_monitor::DeviceWatch>,
    fel_devices: BTreeSet<String>,
    native_auto_eligible: BTreeSet<String>,
    pending_devices: BTreeMap<String, PendingDevice>,
    adb_reboot_until: Option<Instant>,
    reboot_cooldowns: BTreeMap<String, Instant>,
    auto_flash_not_before: Option<Instant>,
    closed: bool,
    adb_run: Option<Run>,
    adb_trigger: Option<Receiver<Result<AdbReboot, String>>>,
    native_task: Option<Receiver<NativeWorkEvent>>,
    native_cancel: Option<Arc<AtomicBool>>,
    native_work: Option<NativeWork>,
    native_scanner: super::NativeScanner,
    native_scan: Option<Receiver<Result<super::ProbedTargets, String>>>,
    native_scan_intent: Option<NativeScanIntent>,
    pending_raw: Option<RawPlan>,
    detected_targets: super::NativeTargets,
    detected_targets_at: Option<Instant>,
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
        let fast_detection = saved.flashing_fast_detection.unwrap_or(true);
        let sound_on_complete = saved.flashing_sound_on_complete.unwrap_or(true);
        let firmware = saved.flashing_firmware_path.clone();
        let phase = if firmware.is_some() {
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
            verify,
            post_action,
            auto_flash,
            fast_detection,
            sound_on_complete,
            firmware_encrypted: false,
            firmware_snapshot: None,
            fingerprinting: None,
            firmware,
            mode,
            partition_mode: saved.flashing_partition_mode,
            partitions: Vec::new(),
            selected_partitions: BTreeSet::new(),
            partition_error: None,
            partition_search_input: None,
            partition_filter: String::new(),
            firmware_inspected: false,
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
            follow: true,
            scroll: ScrollHandle::new(),
            started: Instant::now(),
            burn_started: None,
            burn_log_started: None,
            last_duration: None,
            session_stats: SessionStats::default(),
            batch_id: String::new(),
            batch_rows: Vec::new(),
            exporting: false,
            retry_plan: None,
            history_open: false,
            last_archived_log: None,
            external_tool_conflicts: Vec::new(),
            conflict_check: None,
            next_conflict_check: Instant::now(),
            ignore_tool_conflict: false,
            conflict_standby_logged: false,
            picking: false,
            #[cfg(windows)]
            device_watch: None,
            fel_devices: BTreeSet::new(),
            native_auto_eligible: BTreeSet::new(),
            pending_devices: BTreeMap::new(),
            adb_reboot_until: None,
            reboot_cooldowns: BTreeMap::new(),
            auto_flash_not_before: None,
            closed: false,
            adb_run: None,
            adb_trigger: None,
            native_task: None,
            native_cancel: None,
            native_work: None,
            native_scanner,
            native_scan: None,
            native_scan_intent: None,
            pending_raw: None,
            detected_targets: Vec::new(),
            detected_targets_at: None,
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
        panel.append(t!("flashing.native.ready"), Tone::Muted, Instant::now());
        panel._ticks = cx.spawn(async move |this, cx| {
            let mut interval = PANEL_INTERVAL;
            loop {
                cx.background_executor().timer(interval).await;
                let Ok(next) = this.update(cx, |panel, cx| {
                    panel.tick(cx);
                    panel.next_tick_interval(Instant::now())
                }) else {
                    break;
                };
                interval = next;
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
        self.is_burning()
            || self.native_task.is_some()
            || self.native_scan.is_some()
            || self.source_retry_at.is_some()
            || matches!(self.phase, Phase::FirmwareMissing | Phase::FirmwareUpdating)
    }

    fn can_scan_devices(&self) -> bool {
        !self.closed
            && !self.is_burning()
            && self.pending_raw.is_none()
            && self.native_task.is_none()
            && self.native_scan.is_none()
            && !self.is_rebooting()
            && !self.picking
    }

    fn can_configure(&self) -> bool {
        self.can_scan_devices() && self.inspection.is_none() && self.phase != Phase::ReadingFirmware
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
        !self.running() && !self.is_rebooting() && self.pending_raw.is_none() && !self.picking
    }

    pub fn command(&mut self, command: FlashingCommand, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        match command {
            FlashingCommand::ChooseFirmware => self.choose_firmware(cx),
            FlashingCommand::SelectFirmwarePath(path) if self.can_configure() => {
                let recent = self.settings.read(cx).settings().flashing_recent_firmwares;
                if recent.contains(&path) {
                    self.select_recent_firmware(path, cx);
                } else {
                    self.select_firmware(path, cx);
                }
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
            FlashingCommand::ExportBatchCsv => self.export_batch(Format::Csv, cx),
            FlashingCommand::ExportBatchJson => self.export_batch(Format::Json, cx),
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
                if !self.can_configure() {
                    return;
                }
                self.mode = mode;
                self.partition_mode = false;
                self.reset_native_auto_after_config_change();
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
                self.reset_native_auto_after_config_change();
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
                self.reset_native_auto_after_config_change();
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
                self.reset_native_auto_after_config_change();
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
                self.reset_native_auto_after_config_change();
                self.persist_selected_partitions(cx);
                self.configure_wait();
            }
            FlashingCommand::ClearPartitions if self.can_configure() => {
                self.selected_partitions.clear();
                self.reset_native_auto_after_config_change();
                self.persist_selected_partitions(cx);
                self.configure_wait();
            }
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
            FlashingCommand::ToggleVerify if self.can_configure() => {
                self.verify = !self.verify;
                self.retry_plan = None;
                let verify = self.verify;
                self.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_verify = Some(verify), cx);
                });
            }
            FlashingCommand::SetPostAction(action) if self.can_configure() => {
                self.post_action = action;
                self.retry_plan = None;
                self.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_post_action = action, cx);
                });
            }
            FlashingCommand::ToggleAutoFlash if self.can_configure() => {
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
            FlashingCommand::ToggleFastDetection if self.can_configure() => {
                self.fast_detection = !self.fast_detection;
                let fast_detection = self.fast_detection;
                self.settings.update(cx, |store, cx| {
                    store.update(
                        |settings| settings.flashing_fast_detection = Some(fast_detection),
                        cx,
                    );
                });
                if !self.fast_detection {
                    for pending in self.pending_devices.values_mut() {
                        pending.deadline = pending
                            .deadline
                            .max(pending.arrived_at + FEL_STABLE_INTERVAL);
                    }
                } else {
                    self.append(
                        t!("flashing.log.fast_detection"),
                        Tone::Warning,
                        Instant::now(),
                    );
                }
            }
            FlashingCommand::StartNativeFlash => self.start_manual_native_burn(cx),
            FlashingCommand::RefreshNativePorts => self.refresh_native_ports(cx),
            FlashingCommand::ToggleTargetPort(label) if self.can_configure() => {
                if !self.excluded_ports.remove(&label) {
                    self.excluded_ports.insert(label);
                }
            }
            FlashingCommand::SelectAllTargetPorts if self.can_configure() => {
                self.excluded_ports.clear();
            }
            FlashingCommand::FlashRawImage => self.choose_raw_image(cx),
            FlashingCommand::ConvertFirmware(target)
                if self.can_configure() && self.source.ready() && self.firmware.is_some() =>
            {
                cx.emit(FlashingPanelEvent::ConvertImage(target))
            }
            FlashingCommand::ReplacePartitionAndRepack(partition) => {
                self.choose_replace_and_repack(partition, cx)
            }
            FlashingCommand::RetryFlashDevice(device) => self.retry_flash_device(device, cx),
            FlashingCommand::ToggleFlashHistory => self.history_open = !self.history_open,
            FlashingCommand::ClearFlashHistory => {
                self.settings.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_history.records.clear(), cx);
                });
            }
            FlashingCommand::ToggleFlashHistoryRetention => {
                self.settings.update(cx, |store, cx| {
                    store.update(
                        |settings| {
                            settings.flashing_history.enabled = !settings.flashing_history.enabled;
                        },
                        cx,
                    );
                });
            }
            FlashingCommand::ToggleSoundOnComplete if self.can_configure() => {
                self.sound_on_complete = !self.sound_on_complete;
                let enabled = self.sound_on_complete;
                self.settings.update(cx, |store, cx| {
                    store.update(
                        |settings| settings.flashing_sound_on_complete = Some(enabled),
                        cx,
                    );
                });
            }
            FlashingCommand::OpenLogDirectory => self.open_log_directory(),
            FlashingCommand::OpenArchivedLog(path) => self.open_archived_log(&path),
            FlashingCommand::RecheckToolConflict => self.recheck_tool_conflict(),
            FlashingCommand::ToggleIgnoreToolConflict => self.toggle_ignore_tool_conflict(),
            FlashingCommand::ToggleSoundOnComplete => {}
            FlashingCommand::SelectFirmwarePath(_)
            | FlashingCommand::SelectPartitionMode
            | FlashingCommand::TogglePartition(_)
            | FlashingCommand::SelectAllPartitions
            | FlashingCommand::InvertPartitions
            | FlashingCommand::ClearPartitions
            | FlashingCommand::ToggleVerify
            | FlashingCommand::SetPostAction(_)
            | FlashingCommand::ToggleAutoFlash
            | FlashingCommand::ToggleFastDetection
            | FlashingCommand::ConvertFirmware(_)
            | FlashingCommand::ToggleTargetPort(_)
            | FlashingCommand::SelectAllTargetPorts => {}
        }
        cx.notify();
    }

    fn choose_comparison(&mut self, cx: &mut Context<Self>) {
        if !self.can_configure() || self.firmware.is_none() {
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
        if !self.can_configure() || !self.source.ready() {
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
        if !self.can_configure()
            || !self.firmware_inspected
            || self.phase != Phase::Ready
            || self.source_reload_pending
        {
            return;
        }
        let (Some(path), Some(revision)) = (self.firmware.clone(), self.source.revision().cloned())
        else {
            return;
        };
        self.picking = true;
        let picked = super::picker::choose_any_image(
            t!("flashing.native.raw_flash_title"),
            self.firmware.clone(),
            cx,
        );
        cx.spawn(async move |panel, cx| {
            let result = match picked.await {
                Ok(Some(raw_path)) => {
                    cx.background_spawn(async move {
                        shellrs_aw::RawImage::open(&raw_path)
                            .map(Arc::new)
                            .map(Some)
                    })
                    .await
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            let _ = panel.update(cx, |panel, cx| {
                panel.picking = false;
                panel
                    .native_attempted
                    .extend(panel.fel_devices.iter().cloned());
                match result {
                    Ok(Some(image)) => {
                        panel.begin_native_scan(
                            NativeScanIntent::BurnRaw(RawPlan {
                                path,
                                revision,
                                image,
                                targets: Vec::new(),
                                options: shellrs_aw::RawOptions {
                                    verify: panel.verify,
                                    post_action: panel.post_action.to_aw(),
                                    ..Default::default()
                                },
                                numbers: Vec::new(),
                                retrying: false,
                            }),
                            cx,
                        );
                    }
                    Err(error) => panel.append(
                        t!("flashing.native.raw_invalid", error = error),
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

    pub(crate) fn open_convert_dialog(
        panel: Entity<Self>,
        initial: shellrs_aw::ConvertTarget,
        window: &mut Window,
        cx: &mut App,
    ) {
        use gpui_kit::component::WindowExt as _;

        if window.has_active_dialog(cx) || crate::app_lock::is_locked(cx) {
            return;
        }
        let form = cx.new(|cx| ConvertForm::new(initial, window, cx));
        window.open_dialog(cx, move |dialog, window, _| {
            let form = form.clone();
            let panel = panel.clone();
            dialog
                .title(t!("flashing.native.convert.dialog_title"))
                .w(rems(30.).to_pixels(window.rem_size()))
                .overlay_closable(false)
                .child(form.clone())
                .footer(commit_footer(
                    "convert-image-commit",
                    t!("flashing.native.convert.commit"),
                ))
                .on_ok(move |_, window, cx| {
                    use gpui_kit::component::WindowExt as _;
                    let (target, size) = match form.read(cx).selection(cx) {
                        Ok(selection) => selection,
                        Err(error) => {
                            window.push_notification(form_error_notification(error), cx);
                            return false;
                        }
                    };
                    window.close_dialog(cx);
                    panel.update(cx, |panel, cx| {
                        panel.choose_convert_output(target, size, cx)
                    });
                    true
                })
                .on_close(|_, window, cx| dismiss_form_error(window, cx))
        });
    }

    fn choose_convert_output(
        &mut self,
        target: shellrs_aw::ConvertTarget,
        storage_size: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if !self.can_configure() || !self.source.ready() {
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
                        panel.start_native_work(
                            NativeWork::Convert {
                                target,
                                storage_size,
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

    fn choose_replace_and_repack(&mut self, partition: String, cx: &mut Context<Self>) {
        if !self.can_configure() || !self.source.ready() {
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

    fn tool_conflict_active(&self) -> bool {
        !self.external_tool_conflicts.is_empty() && !self.ignore_tool_conflict
    }

    fn apply_tool_conflicts(&mut self, conflicts: Vec<String>, now: Instant) -> bool {
        if conflicts == self.external_tool_conflicts {
            return false;
        }
        if conflicts.is_empty() {
            self.external_tool_conflicts.clear();
            self.ignore_tool_conflict = false;
            if self.conflict_standby_logged {
                self.conflict_standby_logged = false;
                self.append(t!("flashing.tool.resumed"), Tone::Success, now);
            }
            return true;
        }
        let was_empty = self.external_tool_conflicts.is_empty();
        self.external_tool_conflicts = conflicts;
        if was_empty && !self.ignore_tool_conflict {
            self.conflict_standby_logged = true;
            self.append(
                t!(
                    "flashing.tool.standby_log",
                    programs = self.external_tool_conflicts.join(", ")
                ),
                Tone::Warning,
                now,
            );
        }
        true
    }

    fn recheck_tool_conflict(&mut self) {
        self.next_conflict_check = Instant::now();
        if self.conflict_check.is_none() {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = sender.send(super::tool_conflict::conflict_names());
            });
            self.conflict_check = Some(receiver);
        }
    }

    fn toggle_ignore_tool_conflict(&mut self) {
        if self.external_tool_conflicts.is_empty() {
            self.ignore_tool_conflict = false;
            return;
        }
        self.ignore_tool_conflict = !self.ignore_tool_conflict;
        let now = Instant::now();
        if self.ignore_tool_conflict {
            self.append(
                t!(
                    "flashing.tool.ignored_log",
                    programs = self.external_tool_conflicts.join(", ")
                ),
                Tone::Warning,
                now,
            );
        } else {
            self.conflict_standby_logged = true;
            self.append(
                t!(
                    "flashing.tool.standby_log",
                    programs = self.external_tool_conflicts.join(", ")
                ),
                Tone::Warning,
                now,
            );
        }
    }

    fn poll_tool_conflict(&mut self) -> bool {
        let mut changed = false;
        if let Some(receiver) = self.conflict_check.take() {
            match receiver.try_recv() {
                Ok(Ok(conflicts)) => {
                    changed |= self.apply_tool_conflicts(conflicts, Instant::now());
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {}
                Err(TryRecvError::Empty) => {
                    self.conflict_check = Some(receiver);
                }
            }
        }
        if self.watch_devices
            && !self.is_burning()
            && self.conflict_check.is_none()
            && Instant::now() >= self.next_conflict_check
        {
            self.next_conflict_check = Instant::now() + Duration::from_millis(1500);
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = sender.send(super::tool_conflict::conflict_names());
            });
            self.conflict_check = Some(receiver);
        }
        changed
    }

    fn begin_native_scan(&mut self, intent: NativeScanIntent, cx: &mut Context<Self>) {
        if self.tool_conflict_active() {
            return;
        }
        let allowed = match &intent {
            NativeScanIntent::Detect(_) | NativeScanIntent::ListOnly => self.can_scan_devices(),
            NativeScanIntent::Burn(..)
            | NativeScanIntent::BurnRaw(_)
            | NativeScanIntent::Retry(_, _) => self.can_configure(),
        };
        if !allowed {
            return;
        }
        #[cfg(windows)]
        let scanner = if self.ignore_tool_conflict && self.watch_devices {
            super::system_scanner_ignoring_conflict()
        } else {
            self.native_scanner.clone()
        };
        #[cfg(not(windows))]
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
            || !self.can_manual_native_flash()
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
        self.auto_flash_not_before = None;
        self.adb_reboot_until = None;
        self.native_attempted
            .extend(self.fel_devices.iter().cloned());
        if let Some(selected) = self.fresh_detected_targets(&self.fel_devices) {
            tracing::info!(
                trigger = "manual",
                cache_hit = true,
                targets = selected.len(),
                mode = ?plan.mode,
                "Starting AW firmware burn"
            );
            self.start_burn_from_plan(plan, selected, false, cx);
            return;
        }
        tracing::info!(
            trigger = "manual",
            cache_hit = false,
            mode = ?plan.mode,
            "Scanning USB targets before AW firmware burn"
        );
        self.begin_native_scan(
            NativeScanIntent::Burn(plan, self.fel_devices.clone(), false),
            cx,
        );
    }

    fn refresh_native_ports(&mut self, cx: &mut Context<Self>) {
        self.reboot_cooldowns.clear();
        tracing::info!("Manual AW USB port refresh requested");
        self.begin_native_scan(NativeScanIntent::ListOnly, cx);
    }

    fn next_tick_interval(&self, now: Instant) -> Duration {
        if let Some(NativeScanIntent::Detect(start)) = self.native_scan_intent
            && now.saturating_duration_since(start) < SCAN_POLL_WINDOW
        {
            return SCAN_POLL_INTERVAL;
        }
        self.pending_devices
            .values()
            .filter_map(|pending| pending.deadline.checked_duration_since(now))
            .min()
            .unwrap_or(PANEL_INTERVAL)
            .clamp(SCAN_POLL_INTERVAL, PANEL_INTERVAL)
    }

    fn detect_stable_devices(&mut self, now: Instant, cx: &mut Context<Self>) {
        if self.tool_conflict_active() || !self.can_scan_devices() {
            return;
        }
        if self
            .pending_devices
            .values()
            .any(|pending| pending.deadline <= now)
            && self.phase != Phase::Stopped
            && !crate::app_lock::is_locked(cx)
        {
            tracing::info!(
                pending = self.pending_devices.len(),
                "Probing stabilized AW USB device(s)"
            );
            self.begin_native_scan(NativeScanIntent::Detect(now), cx);
        }
    }

    fn can_manual_native_flash(&self) -> bool {
        !self.tool_conflict_active() && self.native_plan().is_some() && !self.fel_devices.is_empty()
    }

    fn native_plan(&self) -> Option<NativePlan> {
        if !self.can_wait()
            || self.phase != Phase::Ready
            || !self.firmware_inspected
            || self.retiring.is_some()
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
            verify: self.verify,
            post_action: self.post_action.to_aw(),
        })
    }

    fn reset_native_auto(&mut self) {
        self.native_attempted.clear();
        self.retry_plan = None;
        self.auto_flash_not_before = None;
        if matches!(
            self.native_scan_intent,
            Some(
                NativeScanIntent::Burn(..)
                    | NativeScanIntent::BurnRaw(_)
                    | NativeScanIntent::Retry(_, _)
            )
        ) {
            self.native_scan_intent = Some(NativeScanIntent::ListOnly);
        }
    }

    fn reset_native_auto_after_config_change(&mut self) {
        self.reset_native_auto();
        if !self.fel_devices.is_empty() {
            self.auto_flash_not_before = Some(Instant::now() + CONFIG_AUTO_FLASH_DELAY);
        }
    }

    fn fresh_detected_targets(&self, requested: &BTreeSet<String>) -> Option<super::NativeTargets> {
        let scanned_at = self.detected_targets_at?;
        if scanned_at.elapsed() > DETECT_CACHE_TTL {
            return None;
        }
        if !requested
            .iter()
            .all(|instance| self.detected_targets.iter().any(|(_, id)| id == instance))
        {
            return None;
        }
        let selected: super::NativeTargets = self
            .detected_targets
            .iter()
            .filter(|(port, instance)| {
                !self.excluded_ports.contains(&port_label(port))
                    && requested.contains(instance)
                    && self.fel_devices.contains(instance)
            })
            .cloned()
            .collect();
        if selected.is_empty() || selected.len() > super::model::MAX_DEVICES as usize {
            return None;
        }
        Some(selected)
    }

    fn start_burn_from_plan(
        &mut self,
        plan: NativePlan,
        selected: super::NativeTargets,
        require_fel: bool,
        cx: &mut Context<Self>,
    ) {
        let mode = native_history_mode(&plan.mode);
        self.start_native_work(
            NativeWork::Burn {
                revision: plan.revision,
                numbers: (1..=selected.len() as u32).collect(),
                targets: selected,
                image: BurnImage::Firmware(shellrs_aw::Options {
                    mode: plan.mode,
                    verify: plan.verify,
                    post_action: plan.post_action,
                }),
                fingerprint: self
                    .firmware_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.sha256().map(str::to_owned))
                    .unwrap_or_default(),
                mode,
                retrying: false,
                require_fel,
            },
            cx,
        );
    }

    fn native_auto_ready(&self) -> bool {
        self.auto_flash
            && self.native_plan().is_some()
            && self.fel_devices.iter().any(|instance| {
                self.native_auto_eligible.contains(instance)
                    && !self.native_attempted.contains(instance)
            })
    }

    fn manual_only_detected(&self) -> bool {
        !self.fel_devices.is_empty()
            && self
                .fel_devices
                .iter()
                .any(|instance| !self.native_auto_eligible.contains(instance))
    }

    fn begin_auto_native_burn(&mut self, cx: &mut Context<Self>) -> bool {
        if self.closed
            || self.picking
            || self.tool_conflict_active()
            || self.native_task.is_some()
            || self.native_scan.is_some()
            || crate::app_lock::is_locked(cx)
            || !self.native_auto_ready()
            || self
                .auto_flash_not_before
                .is_some_and(|not_before| Instant::now() < not_before)
        {
            return false;
        }
        let Some(plan) = self.native_plan() else {
            return false;
        };
        let arrivals: BTreeSet<String> = self
            .native_auto_eligible
            .difference(&self.native_attempted)
            .cloned()
            .collect();
        self.auto_flash_not_before = None;
        self.adb_reboot_until = None;
        self.native_attempted
            .extend(self.native_auto_eligible.iter().cloned());
        if let Some(selected) = self.fresh_detected_targets(&arrivals) {
            tracing::info!(
                trigger = "auto",
                cache_hit = true,
                targets = selected.len(),
                mode = ?plan.mode,
                "Starting AW firmware burn"
            );
            self.start_burn_from_plan(plan, selected, true, cx);
            return true;
        }
        tracing::info!(
            trigger = "auto",
            cache_hit = false,
            arrivals = arrivals.len(),
            mode = ?plan.mode,
            "Scanning USB targets before AW firmware burn"
        );
        self.begin_native_scan(NativeScanIntent::Burn(plan, arrivals, true), cx);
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
        let is_detect = matches!(intent, NativeScanIntent::Detect(_));
        if let NativeScanIntent::Detect(at) = &intent {
            let now = Instant::now();
            let mut next_pending = BTreeMap::new();
            for (instance, pending) in std::mem::take(&mut self.pending_devices) {
                if pending.deadline > *at {
                    next_pending.insert(instance, pending);
                    continue;
                }
                let found = result
                    .as_ref()
                    .ok()
                    .and_then(|targets| targets.iter().find(|target| target.instance == instance));
                if let Some(target) = found {
                    tracing::info!(
                        elapsed_ms = now
                            .saturating_duration_since(pending.arrived_at)
                            .as_millis() as u64,
                        attempts = pending.attempts + 1,
                        mode = ?target.mode,
                        "AW USB device confirmed"
                    );
                    self.fel_devices.insert(instance.clone());
                    if target.mode == shellrs_aw::DeviceMode::Fel {
                        self.native_auto_eligible.insert(instance);
                    } else {
                        self.native_auto_eligible.remove(&instance);
                    }
                } else if pending.attempts + 1 < MAX_DETECT_ATTEMPTS {
                    next_pending.insert(
                        instance,
                        PendingDevice {
                            deadline: (*at).max(now) + DETECT_RETRY_INTERVAL,
                            attempts: pending.attempts + 1,
                            ..pending
                        },
                    );
                }
            }
            self.pending_devices = next_pending;
        }
        match result {
            Ok(targets) => {
                tracing::info!(
                    is_detect,
                    found = targets.len(),
                    remaining_pending = self.pending_devices.len(),
                    "AW USB probe completed"
                );
                if matches!(intent, NativeScanIntent::ListOnly) {
                    for target in &targets {
                        self.pending_devices.remove(&target.instance);
                        self.fel_devices.insert(target.instance.clone());
                        if target.mode == shellrs_aw::DeviceMode::Fel {
                            self.native_auto_eligible.insert(target.instance.clone());
                        } else {
                            self.native_auto_eligible.remove(&target.instance);
                        }
                    }
                }
                self.fel_devices
                    .retain(|instance| targets.iter().any(|target| &target.instance == instance));
                self.native_auto_eligible.retain(|instance| {
                    targets.iter().any(|target| {
                        &target.instance == instance && target.mode == shellrs_aw::DeviceMode::Fel
                    })
                });
                self.detected_targets = targets
                    .iter()
                    .filter(|target| self.fel_devices.contains(&target.instance))
                    .map(|target| (target.port.clone(), target.instance.clone()))
                    .collect();
                self.detected_targets_at = (!self.detected_targets.is_empty()).then(Instant::now);
                let active_labels: BTreeSet<String> = targets
                    .iter()
                    .map(|target| port_label(&target.port))
                    .collect();
                self.excluded_ports
                    .retain(|label| active_labels.contains(label));
                if matches!(
                    intent,
                    NativeScanIntent::ListOnly | NativeScanIntent::Detect(_)
                ) {
                    return true;
                }
                let all_targets: super::NativeTargets = targets
                    .iter()
                    .map(|target| (target.port.clone(), target.instance.clone()))
                    .collect();
                let selected: Vec<_> = targets
                    .iter()
                    .filter(|target| match &intent {
                        NativeScanIntent::Burn(_, requested, require_fel) => {
                            !self.excluded_ports.contains(&port_label(&target.port))
                                && requested.contains(&target.instance)
                                && self.fel_devices.contains(&target.instance)
                                && (!*require_fel || target.mode == shellrs_aw::DeviceMode::Fel)
                        }
                        NativeScanIntent::Retry(plan, device) => plan
                            .failed
                            .get(device)
                            .is_some_and(|(target_port, target_instance)| {
                                target_port == &target.port && target_instance == &target.instance
                            }),
                        _ => !self.excluded_ports.contains(&port_label(&target.port)),
                    })
                    .map(|target| (target.port.clone(), target.instance.clone()))
                    .collect();
                if all_targets.is_empty() {
                    self.append(
                        t!("flashing.native.log.no_device"),
                        Tone::Danger,
                        Instant::now(),
                    );
                } else if selected.is_empty() {
                    self.append(
                        t!("flashing.native.log.no_selected_ports"),
                        Tone::Warning,
                        Instant::now(),
                    );
                } else if selected.len() > super::model::MAX_DEVICES as usize {
                    self.append(t!("flashing.native.too_many"), Tone::Danger, Instant::now());
                } else if crate::app_lock::is_locked(cx) {
                    return true;
                } else {
                    match intent {
                        NativeScanIntent::Burn(plan, _, require_fel)
                            if self.native_plan().as_ref() == Some(&plan) =>
                        {
                            self.start_burn_from_plan(plan, selected, require_fel, cx);
                        }
                        NativeScanIntent::BurnRaw(mut plan) if self.raw_plan_current(&plan) => {
                            plan.targets = selected;
                            plan.numbers = (1..=plan.targets.len() as u32).collect();
                            self.pending_raw = Some(plan);
                            cx.emit(FlashingPanelEvent::ConfirmRaw);
                        }
                        NativeScanIntent::Retry(plan, device)
                            if self.source.revision() == Some(&plan.revision)
                                && self.can_retry_device(device) =>
                        {
                            let Some((port, instance)) = plan.failed.get(&device).cloned() else {
                                return true;
                            };
                            let Some((port, instance)) =
                                all_targets.into_iter().find(|(live_port, live_instance)| {
                                    live_port == &port && live_instance == &instance
                                })
                            else {
                                self.append(
                                    t!("flashing.native.log.no_device"),
                                    Tone::Danger,
                                    Instant::now(),
                                );
                                return true;
                            };
                            if let BurnImage::Raw(image, options) = &plan.image {
                                self.pending_raw = Some(RawPlan {
                                    path: self.firmware.clone().unwrap_or_default(),
                                    revision: plan.revision,
                                    image: image.clone(),
                                    targets: vec![(port, instance)],
                                    options: *options,
                                    numbers: vec![device],
                                    retrying: true,
                                });
                                cx.emit(FlashingPanelEvent::ConfirmRaw);
                                return true;
                            }
                            self.start_native_work(
                                NativeWork::Burn {
                                    revision: plan.revision,
                                    targets: vec![(port, instance)],
                                    image: plan.image,
                                    fingerprint: plan.fingerprint,
                                    mode: plan.mode,
                                    numbers: vec![device],
                                    retrying: true,
                                    require_fel: false,
                                },
                                cx,
                            );
                        }
                        _ => self.append(
                            t!("flashing.native.changed"),
                            Tone::Warning,
                            Instant::now(),
                        ),
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    is_detect,
                    remaining_pending = self.pending_devices.len(),
                    error = %error,
                    "AW USB probe failed"
                );
                if !is_detect || self.pending_devices.is_empty() {
                    self.append(
                        t!("flashing.native.log.failed", error = error),
                        Tone::Danger,
                        Instant::now(),
                    );
                }
            }
        }
        true
    }

    fn raw_plan_current(&self, plan: &RawPlan) -> bool {
        !self.closed
            && self.can_configure()
            && self.phase == Phase::Ready
            && self.firmware_inspected
            && !self.source_reload_pending
            && self.firmware.as_ref() == Some(&plan.path)
            && self.source.revision() == Some(&plan.revision)
    }

    pub(crate) fn confirm_raw_flash(panel: &Entity<Self>, window: &mut Window, cx: &mut App) {
        use gpui_kit::component::WindowExt as _;
        use std::rc::Rc;

        let blocked = window.has_active_dialog(cx) || crate::app_lock::is_locked(cx);
        let Some(plan) = &panel.read(cx).pending_raw else {
            return;
        };
        if plan.targets.is_empty() || blocked {
            panel.update(cx, |panel, cx| panel.resolve_raw_flash(false, cx));
            return;
        }
        let ports = plan
            .targets
            .iter()
            .map(|(port, _)| port_label(port))
            .collect::<Vec<_>>()
            .join("\n");
        let verification = if plan.options.verify {
            t!("flashing.native.raw_verified")
        } else {
            t!("flashing.native.raw_unverified")
        };
        let confirm = panel.clone();
        let cancel = panel.clone();
        crate::shared::confirm_danger_with_cancel(
            t!("flashing.native.raw_confirm", count = plan.targets.len()),
            Some(t!(
                "flashing.native.raw_description",
                path = plan.image.path().display(),
                size = format_bytes(plan.image.size()),
                verification = verification,
                ports = ports
            )),
            t!("flashing.native.raw_commit"),
            Rc::new(move |_, cx| confirm.update(cx, |panel, cx| panel.resolve_raw_flash(true, cx))),
            Rc::new(move |_, cx| cancel.update(cx, |panel, cx| panel.resolve_raw_flash(false, cx))),
            window,
            cx,
        );
    }

    fn resolve_raw_flash(&mut self, confirmed: bool, cx: &mut Context<Self>) {
        let Some(plan) = self.pending_raw.take() else {
            return;
        };
        self.native_attempted
            .extend(self.fel_devices.iter().cloned());
        if !confirmed {
            self.append(
                t!("flashing.native.log.cancelled"),
                Tone::Muted,
                Instant::now(),
            );
        } else if !self.raw_plan_current(&plan)
            || plan.targets.is_empty()
            || crate::app_lock::is_locked(cx)
        {
            self.append(t!("flashing.native.changed"), Tone::Warning, Instant::now());
        } else {
            let mode = if plan.options.verify {
                FlashMode::Raw
            } else {
                FlashMode::RawUnverified
            };
            let fingerprint = plan.image.sha256().to_owned();
            let numbers = if plan.numbers.is_empty() {
                (1..=plan.targets.len() as u32).collect()
            } else {
                plan.numbers.clone()
            };
            self.start_native_work(
                NativeWork::Burn {
                    revision: plan.revision,
                    targets: plan.targets,
                    image: BurnImage::Raw(plan.image, plan.options),
                    fingerprint,
                    mode,
                    numbers,
                    retrying: plan.retrying,
                    require_fel: false,
                },
                cx,
            );
        }
        cx.notify();
    }

    fn retry_flash_device(&mut self, device: u32, cx: &mut Context<Self>) {
        if !self.can_retry_device(device) || self.source_reload_pending {
            return;
        }
        let Some(plan) = self.retry_plan.clone() else {
            return;
        };
        if !plan.failed.contains_key(&device) || self.firmware.is_none() {
            return;
        }
        if self.source.revision() != Some(&plan.revision) {
            self.retry_plan = None;
            self.append(t!("flashing.native.changed"), Tone::Warning, Instant::now());
            return;
        }
        self.native_attempted
            .extend(self.fel_devices.iter().cloned());
        self.begin_native_scan(NativeScanIntent::Retry(plan, device), cx);
    }

    fn start_burn_progress(&mut self, at: Instant) {
        self.begin_attempt(at);
        if let Some(NativeWork::Burn {
            retrying,
            numbers,
            targets,
            ..
        }) = &self.native_work
        {
            if !retrying {
                self.retry_plan = None;
            }
            for (number, (port, _)) in numbers.iter().zip(targets) {
                self.progress.start_device(*number, at);
                self.progress.apply_at(
                    ParsedLine::DeviceTarget {
                        device: *number,
                        target: port_label(port),
                    },
                    at,
                );
            }
        }
    }

    fn start_native_work(&mut self, work: NativeWork, cx: &mut Context<Self>) {
        if self.closed
            || !self.can_configure()
            || !self.source.ready()
            || self.source_reload_pending
        {
            return;
        }
        let Some(path) = self.firmware.clone() else {
            return;
        };
        let burning = matches!(&work, NativeWork::Burn { .. });
        if burning {
            self.phase = Phase::Burning;
            self.adb_reboot_until = None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancel.clone();
        let snapshot = self.firmware_snapshot.clone();
        let ignore_conflict = self.ignore_tool_conflict;
        let (sender, receiver) = std::sync::mpsc::channel();
        let tx = sender.clone();
        self.native_work = Some(work.clone());
        std::thread::spawn(move || {
            let emit = |text: String, tone: Tone| {
                let _ = tx.send(NativeWorkEvent::Log(text, tone));
            };
            let open_inspected = || {
                match &snapshot {
                    Some(snapshot) => snapshot.reopen(&path, &cancel_worker),
                    None if burning => Err(t!("flashing.native.changed").to_string()),
                    // Offline diagnostics can still inspect a failed image.
                    None => shellrs_aw::Firmware::open_for_flash(&path),
                }
            };
            let mut missing = Vec::new();
            let result = match work {
                NativeWork::Inspect => (|| -> Result<(), String> {
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    emit(
                        t!("flashing.native.log.inspect_start").to_string(),
                        Tone::Muted,
                    );
                    let firmware = open_inspected()?;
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
                    let firmware = open_inspected()?;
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
                    let firmware = open_inspected()?;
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
                    let firmware = open_inspected()?;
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
                NativeWork::Convert {
                    target,
                    storage_size,
                    output,
                } => (|| -> Result<(), String> {
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    emit(
                        t!("flashing.native.log.convert_start", path = output.display())
                            .to_string(),
                        Tone::Muted,
                    );
                    let firmware = open_inspected()?;
                    let summary = firmware.convert_to_raw_with_size(
                        target,
                        storage_size,
                        &output,
                        &cancel_worker,
                        &mut |_, _| {},
                    )?;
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
                    let firmware = open_inspected()?;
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
                NativeWork::Burn {
                    targets,
                    revision,
                    image,
                    fingerprint,
                    mode,
                    numbers,
                    require_fel,
                    ..
                } => (|| -> Result<(), String> {
                    let _lease = super::process::ConsoleLease::acquire()?;
                    if !ignore_conflict {
                        super::tool_conflict::check()?;
                    }
                    if snapshot.is_none() {
                        return Err(t!("flashing.native.changed").to_string());
                    }
                    if source::check_revision(&path, &revision).is_err() {
                        return Err(t!("flashing.native.changed").to_string());
                    }
                    let live = shellrs_aw::scan_targets()?;
                    missing = targets
                        .iter()
                        .filter(|target| !live.contains(target))
                        .map(|(_, instance)| instance.clone())
                        .collect();
                    if !missing.is_empty() {
                        return Ok(());
                    }
                    let reopen_started = Instant::now();
                    let firmware = open_inspected()?;
                    tracing::info!(
                        reopen_ms = reopen_started.elapsed().as_millis() as u64,
                        targets = targets.len(),
                        mode = ?mode,
                        path = %path.display(),
                        "AW firmware reopened for burn"
                    );
                    if matches!(&image, BurnImage::Firmware(_))
                        && snapshot
                            .as_ref()
                            .and_then(|check| check.sha256())
                            .is_none_or(|digest| !fingerprint.is_empty() && digest != fingerprint)
                    {
                        return Err(t!("flashing.native.changed").to_string());
                    }
                    if source::check_revision(&path, &revision).is_err() {
                        return Err(t!("flashing.native.changed").to_string());
                    }
                    let live = shellrs_aw::scan_targets()?;
                    missing = targets
                        .iter()
                        .filter(|target| !live.contains(target))
                        .map(|(_, instance)| instance.clone())
                        .collect();
                    if !missing.is_empty() {
                        return Ok(());
                    }
                    if cancel_worker.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    let _ = tx.send(NativeWorkEvent::BurnStarted(Instant::now()));
                    let ports: Vec<_> = targets.iter().map(|(port, _)| port.clone()).collect();
                    let mut percentages = vec![None; ports.len()];
                    let mut last_emit: Vec<Option<Instant>> = vec![None; ports.len()];
                    let mut forward = |port, event| {
                        forward_aw_event(
                            &ports,
                            &numbers,
                            &port,
                            event,
                            &mut percentages,
                            &mut last_emit,
                            &tx,
                        );
                    };
                    let results = match image {
                        BurnImage::Firmware(options) => {
                            emit(
                                t!("flashing.native.log.burn_start", devices = ports.len())
                                    .to_string(),
                                Tone::Normal,
                            );
                            if require_fel {
                                shellrs_aw::run_many_requiring_fel(
                                    ports.clone(),
                                    &firmware,
                                    &options,
                                    &cancel_worker,
                                    &mut forward,
                                )
                            } else {
                                shellrs_aw::run_many(
                                    ports.clone(),
                                    &firmware,
                                    &options,
                                    &cancel_worker,
                                    &mut forward,
                                )
                            }
                        }
                        BurnImage::Raw(image, mut options) => {
                            // Raw and raw retry always pass through the explicit erase dialog.
                            options.allow_unknown_soc = true;
                            emit(
                                t!(
                                    "flashing.native.log.raw_start",
                                    devices = ports.len(),
                                    path = image.path().display()
                                )
                                .to_string(),
                                Tone::Normal,
                            );
                            shellrs_aw::run_raw_many(
                                ports.clone(),
                                &firmware,
                                &image,
                                &options,
                                &cancel_worker,
                                &mut forward,
                            )
                        }
                    };
                    let _ = mode;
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
            let event = if missing.is_empty() {
                NativeWorkEvent::Done(result)
            } else {
                NativeWorkEvent::TargetsGone(missing)
            };
            let _ = sender.send(event);
        });
        self.native_task = Some(receiver);
        self.native_cancel = Some(cancel);
        cx.notify();
    }

    pub(crate) fn poll_native_work(&mut self, cx: &mut Context<Self>) -> bool {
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
                NativeWorkEvent::BurnStarted(at) => self.start_burn_progress(at),
                NativeWorkEvent::Progress(parsed) => self.progress.apply_at(parsed, Instant::now()),
                NativeWorkEvent::Log(text, tone) => {
                    self.append(text, tone, Instant::now());
                }
                NativeWorkEvent::TargetsGone(missing) => {
                    self.native_task = None;
                    self.native_cancel = None;
                    self.native_work = None;
                    for instance in missing {
                        self.fel_devices.remove(&instance);
                        self.native_auto_eligible.remove(&instance);
                        self.detected_targets.retain(|(_, id)| id != &instance);
                    }
                    if self.detected_targets.is_empty() {
                        self.detected_targets_at = None;
                    }
                    self.phase = Phase::Ready;
                    self.append(
                        t!("flashing.log.device_removed"),
                        Tone::Muted,
                        Instant::now(),
                    );
                }
                NativeWorkEvent::Done(result) => {
                    self.native_task = None;
                    let cancelled = self
                        .native_cancel
                        .take()
                        .is_some_and(|cancel| cancel.load(Ordering::Acquire));
                    let burning = matches!(&self.native_work, Some(NativeWork::Burn { .. }));
                    let now = Instant::now();
                    if burning && self.burn_started.is_none() {
                        self.start_burn_progress(now);
                    }
                    let work = self.native_work.take();
                    if burning {
                        self.last_duration = self
                            .burn_started
                            .take()
                            .map(|start| now.saturating_duration_since(start));
                        self.last_result = Some(result.is_ok());
                        self.finish_burn(work, &result, cancelled, now, cx);
                        self.phase = if self.partition_error.is_some() {
                            Phase::Failed
                        } else {
                            Phase::Ready
                        };
                        self.mark_background_activity();
                    }
                    match result {
                        Ok(()) if burning => self.append(
                            t!("flashing.native.log.burn_ok").to_string(),
                            Tone::Success,
                            now,
                        ),
                        Ok(()) => {}
                        Err(_) if burning && cancelled => self.append(
                            t!("flashing.native.log.cancelled").to_string(),
                            Tone::Muted,
                            now,
                        ),
                        Err(error) if error == "cancelled" => self.append(
                            t!("flashing.native.log.cancelled").to_string(),
                            Tone::Muted,
                            now,
                        ),
                        Err(error) => self.append(
                            if burning {
                                t!("flashing.native.log.burn_failed", error = error).to_string()
                            } else {
                                t!("flashing.native.log.failed", error = error).to_string()
                            },
                            Tone::Danger,
                            now,
                        ),
                    }
                }
            }
        }
        changed
    }

    fn finish_burn(
        &mut self,
        work: Option<NativeWork>,
        result: &Result<(), String>,
        cancelled: bool,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        let Some(NativeWork::Burn {
            revision,
            targets,
            image,
            fingerprint,
            mode,
            numbers,
            retrying,
            ..
        }) = work
        else {
            return;
        };
        let fallback_ms = self
            .last_duration
            .map_or(0, |duration| duration.as_millis() as u64);
        let previous = self.retry_plan.take();
        let mut failed_targets = if retrying {
            previous.map_or_else(BTreeMap::new, |plan| plan.failed)
        } else {
            BTreeMap::new()
        };
        let fingerprint = if fingerprint.is_empty() {
            self.firmware_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.sha256().map(str::to_owned))
                .unwrap_or_default()
        } else {
            fingerprint
        };
        let firmware_path = self
            .firmware
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let finished_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let (verify, raw_path) = match &image {
            BurnImage::Firmware(options) => (options.verify, None),
            BurnImage::Raw(image, options) => {
                (options.verify, Some(image.path().display().to_string()))
            }
        };
        let mut records = Vec::with_capacity(targets.len());
        let mut succeeded = 0u32;
        let mut failed = 0u32;
        let mut duration_total = 0u64;
        let reboots_device = match &image {
            BurnImage::Firmware(options) => options.post_action == shellrs_aw::PostAction::Reboot,
            BurnImage::Raw(_, options) => options.post_action == shellrs_aw::PostAction::Reboot,
        };
        self.adb_reboot_until = None;
        for (index, (port, instance)) in targets.iter().enumerate() {
            let device = numbers.get(index).copied().unwrap_or(index as u32 + 1);
            if !self
                .progress
                .device(device)
                .is_some_and(|state| state.success)
            {
                self.progress.settle_device(device, cancelled, now);
            }
            let state = self.progress.device(device);
            let success = state.is_some_and(|state| state.success);
            let duration_ms = state
                .map(|state| state.elapsed(now).as_millis() as u64)
                .unwrap_or(fallback_ms);
            duration_total = duration_total.saturating_add(duration_ms);
            let outcome = if success {
                succeeded += 1;
                failed_targets.remove(&device);
                if reboots_device {
                    self.reboot_cooldowns
                        .insert(instance.clone(), now + POST_REBOOT_COOLDOWN);
                }
                FlashOutcome::Success
            } else {
                failed += 1;
                failed_targets.insert(device, (port.clone(), instance.clone()));
                if cancelled {
                    FlashOutcome::Cancelled
                } else if result.is_err() && state.is_some_and(|state| state.interrupted) {
                    FlashOutcome::Interrupted
                } else {
                    FlashOutcome::Failed
                }
            };
            let id = format!("{:016x}-{device}", rand::random::<u64>());
            let failed_partition = state.and_then(|s| s.failed_partition.clone());
            let device_error = if success {
                None
            } else {
                state
                    .and_then(|s| s.error.clone())
                    .or_else(|| result.as_ref().err().cloned())
            };
            let failure_summary = match (&failed_partition, &device_error) {
                (Some(part), Some(err)) => Some(format!("{part}: {err}")),
                (None, Some(err)) => Some(err.clone()),
                (Some(part), None) => Some(part.clone()),
                (None, None) => None,
            };
            let record = FlashRecord {
                id,
                batch_id: self.batch_id.clone(),
                device,
                port: port_label(port),
                firmware_path: firmware_path.clone(),
                fingerprint: fingerprint.clone(),
                mode,
                verify,
                outcome,
                duration_ms,
                finished_at: finished_at.clone(),
                log_path: None,
                failure_summary,
            };
            self.batch_rows.push(BatchRow {
                record: record.clone(),
                raw_path: raw_path.clone(),
                boot_sha256: self
                    .firmware_snapshot
                    .as_ref()
                    .and_then(|check| check.sha256().map(str::to_owned)),
                compatibility: state.and_then(|s| s.compatibility.clone()),
                storage: state.and_then(|s| s.storage_summary.clone()),
                written_bytes: state.map_or(0, |s| s.written_bytes),
                failed_partition,
                error: device_error,
            });
            records.push(record);
        }
        let archived_path = if self.watch_devices && !records.is_empty() {
            let outcome_tag = if failed == 0 {
                "ok"
            } else if cancelled {
                "cancelled"
            } else {
                "failed"
            };
            let batch_short = &self.batch_id[..self.batch_id.len().min(8)];
            let filename = format!(
                "aw-{}-{}-{}.log",
                chrono::Local::now().format("%Y%m%d-%H%M%S"),
                batch_short,
                outcome_tag
            );
            let logs_dir = crate::app::flashing_logs_dir();
            let target_path = logs_dir.join(&filename);
            let content = self.format_burn_archive(&records, &self.batch_rows);
            let target_display = target_path.display().to_string();
            for record in &mut records {
                record.log_path = Some(target_display.clone());
            }
            for row in &mut self.batch_rows {
                row.record.log_path = Some(target_display.clone());
            }
            self.last_archived_log = Some(target_path.clone());
            cx.background_spawn(async move {
                if let Err(error) = write_archived_log(&logs_dir, &filename, &content) {
                    tracing::warn!(error = %error, "Failed to auto-archive AW burn log");
                }
            })
            .detach();
            Some(target_display)
        } else {
            None
        };
        self.session_stats.batches += 1;
        self.session_stats.succeeded += succeeded;
        self.session_stats.failed += failed;
        self.session_stats.duration_ms += duration_total;
        if failed == 0 {
            self.retry_plan = None;
        } else {
            self.retry_plan = Some(RetryPlan {
                revision,
                fingerprint,
                image,
                mode,
                failed: failed_targets,
            });
        }
        if !records.is_empty() {
            self.settings.update(cx, |store, cx| {
                store.update(
                    |settings| {
                        for record in records {
                            settings.flashing_history.record(record);
                        }
                    },
                    cx,
                );
            });
        }
        tracing::info!(
            succeeded,
            failed,
            cancelled,
            duration_ms = fallback_ms,
            reboots_device,
            error = ?result.as_ref().err(),
            "AW burn batch finished"
        );
        self.append(
            t!(
                "flashing.native.log.batch_summary",
                success = succeeded,
                failed = failed,
                time = format!("{:02}:{:02}", fallback_ms / 60_000, fallback_ms / 1000 % 60)
            )
            .to_string(),
            if failed == 0 {
                Tone::Success
            } else {
                Tone::Warning
            },
            now,
        );
        if let Some(path) = archived_path {
            self.append(t!("flashing.log.archived", path = path), Tone::Muted, now);
        }
        if self.sound_on_complete && self.watch_devices && !cancelled {
            play_completion_sound(failed == 0);
        }
    }

    fn native_toolbar(&self, cx: &App) -> impl IntoElement {
        let busy = self.native_task.is_some() || self.native_scan.is_some();
        let history = self.settings.read(cx).settings().flashing_history;
        let adb_ready = self.can_reboot();
        let conflict_standby = self.tool_conflict_active();
        let device_count = self.fel_devices.len();
        let detected = !busy && !conflict_standby && device_count > 0;
        let status = if conflict_standby {
            t!(
                "flashing.tool.standby_status",
                programs = self.external_tool_conflicts.join(", ")
            )
        } else if matches!(self.native_scan_intent, Some(NativeScanIntent::Detect(_)))
            || (!busy && device_count == 0 && !self.pending_devices.is_empty())
        {
            t!("flashing.native.checking_device")
        } else if busy {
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
                    .border_color(if conflict_standby {
                        cx.theme().warning.opacity(0.50)
                    } else if busy {
                        cx.theme().info.opacity(0.35)
                    } else if detected {
                        cx.theme().success.opacity(0.45)
                    } else {
                        cx.theme().border
                    })
                    .bg(if conflict_standby {
                        cx.theme().warning.opacity(0.10)
                    } else if busy {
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
                            .bg(if conflict_standby {
                                cx.theme().warning
                            } else if detected {
                                cx.theme().success
                            } else {
                                cx.theme().muted_foreground.opacity(0.6)
                            })
                            .into_any_element()
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_sm()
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
                            .text_sm()
                            .text_color(if conflict_standby {
                                cx.theme().warning
                            } else if detected {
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
                    .when(
                        !busy
                            && (!self.auto_flash
                                || (self.can_manual_native_flash()
                                    && (self.detected_targets.len() > 1
                                        || self.manual_only_detected()))),
                        |bar| {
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
                    },
                    )
                    .when(!busy && device_count == 0, |bar| {
                        let dispatch_refresh = self.dispatch.clone();
                        bar.content(
                            Button::new("flashing-native-refresh")
                                .small()
                                .ghost()
                                .icon(CatalogIcon::RefreshCw)
                                .disabled(!self.can_scan_devices())
                                .tooltip(t!("flashing.native.refresh_tooltip"))
                                .on_click(move |_, window, cx| {
                                    dispatch_refresh.dispatch_action(
                                        &FlashingAction(FlashingCommand::RefreshNativePorts),
                                        window,
                                        cx,
                                    );
                                }),
                        )
                    })
                    .when(!busy && (!history.records.is_empty() || self.history_open), |bar| {
                        bar.content(
                            self.command_button(
                                "flashing-native-history",
                                t!("flashing.history.button", count = history.records.len()),
                                FlashingCommand::ToggleFlashHistory,
                                false,
                            )
                            .small()
                            .ghost()
                            .icon(CatalogIcon::RotateCcwClock),
                        )
                    })
                    .when(
                        !busy && (self.detected_targets.len() > 1 || (!self.auto_flash && device_count > 0)),
                        |bar| {
                            let ports: Vec<_> = self.detected_targets.iter().map(|(port, _)| port.clone()).collect();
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

    fn export_batch(&mut self, format: Format, cx: &mut Context<Self>) {
        if self.batch_rows.is_empty() || self.exporting || self.is_burning() {
            return;
        }
        // Another automatic batch may start while the native picker is open.
        let rows = self.batch_rows.clone();
        let filename = format!("aw-{}.{}", self.batch_id, format.extension());
        let chosen = cx.prompt_for_new_path(
            &dirs::download_dir().unwrap_or_else(std::env::temp_dir),
            Some(&filename),
        );
        self.exporting = true;
        cx.spawn(async move |panel, cx| {
            let result = match chosen.await {
                Ok(Ok(Some(path))) => {
                    let display = path.display().to_string();
                    Some(
                        cx.background_spawn(async move {
                            format
                                .save(&path, &rows)
                                .map(|_| display)
                                .map_err(|error| error.to_string())
                        })
                        .await,
                    )
                }
                Ok(Err(error)) => Some(Err(error.to_string())),
                Err(error) => Some(Err(error.to_string())),
                Ok(Ok(None)) => None,
            };
            let _ = panel.update(cx, |panel, cx| {
                panel.exporting = false;
                match result {
                    Some(Ok(path)) => panel.append(
                        t!("flashing.batch.saved", path = path),
                        Tone::Success,
                        Instant::now(),
                    ),
                    Some(Err(error)) => panel.append(
                        t!("flashing.batch.failed", error = error),
                        Tone::Danger,
                        Instant::now(),
                    ),
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn format_burn_archive(&self, records: &[FlashRecord], batch_rows: &[BatchRow]) -> String {
        let mut out = String::new();
        out.push_str("=== ShellLF AW Firmware Flash Log ===\n");
        if let Some(first) = records.first() {
            out.push_str(&format!("Batch ID: {}\n", first.batch_id));
            out.push_str(&format!("Finished At: {}\n", first.finished_at));
            out.push_str(&format!("Firmware: {}\n", first.firmware_path));
            if !first.fingerprint.is_empty() {
                out.push_str(&format!("SHA-256: {}\n", first.fingerprint));
            }
            out.push_str(&format!(
                "Mode: {:?} | Verify: {}\n",
                first.mode, first.verify
            ));
        }
        out.push_str("\n--- Device Summary ---\n");
        for row in batch_rows {
            out.push_str(&format!(
                "Device #{} ({}) -> {:?}, duration={}ms, written={}B",
                row.record.device,
                row.record.port,
                row.record.outcome,
                row.record.duration_ms,
                row.written_bytes
            ));
            if let Some(storage) = &row.storage {
                out.push_str(&format!(", storage={storage}"));
            }
            if let Some(part) = &row.failed_partition {
                out.push_str(&format!(", failed_partition={part}"));
            }
            if let Some(err) = &row.error {
                out.push_str(&format!(", error={err}"));
            }
            out.push('\n');
        }
        out.push_str("\n--- Log Output ---\n");
        let start = self.burn_log_started;
        for line in &self.logs {
            if start.is_none_or(|since| line.at >= since) {
                out.push_str(&self.format_log_line(line));
            }
        }
        out
    }

    fn open_log_directory(&mut self) {
        let dir = crate::app::flashing_logs_dir();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            self.append(
                t!("flashing.log.open_failed", error = error.to_string()),
                Tone::Danger,
                Instant::now(),
            );
            return;
        }
        if let Err(error) = open_path_in_os(&dir) {
            self.append(
                t!("flashing.log.open_failed", error = error.to_string()),
                Tone::Danger,
                Instant::now(),
            );
        }
    }

    fn open_archived_log(&mut self, path: &std::path::Path) {
        if !path.exists() {
            self.append(
                t!("flashing.log.archive_missing", path = path.display()),
                Tone::Warning,
                Instant::now(),
            );
            return;
        }
        if let Err(error) = open_path_in_os(path) {
            self.append(
                t!("flashing.log.open_failed", error = error.to_string()),
                Tone::Danger,
                Instant::now(),
            );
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

    fn choose_firmware(&mut self, cx: &mut Context<Self>) {
        if !self.can_configure() {
            return;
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
                cx.notify();
            });
        })
        .detach();
    }

    fn select_recent_firmware(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.picking = true;
        cx.spawn(async move |panel, cx| {
            let (path, result) = cx
                .background_spawn(async move {
                    let result = std::fs::metadata(&path);
                    (path, result)
                })
                .await;
            let _ = panel.update(cx, |panel, cx| {
                if !panel.picking {
                    return;
                }
                panel.picking = false;
                let warning = match result {
                    Ok(metadata) if metadata.is_file() => return panel.select_firmware(path, cx),
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => t!(
                        "flashing.recent_unavailable",
                        path = path.display(),
                        error = error
                    ),
                    _ => {
                        panel.settings.update(cx, |store, cx| {
                            store.update(
                                |settings| {
                                    settings
                                        .flashing_recent_firmwares
                                        .retain(|item| item != &path);
                                },
                                cx,
                            );
                        });
                        t!("flashing.recent_missing", path = path.display())
                    }
                };
                panel.append(&warning, Tone::Warning, Instant::now());
                cx.emit(FlashingPanelEvent::RecentFirmwareWarning(warning));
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
        self.firmware_inspected = false;
        self.fingerprinting = None;
        self.firmware_snapshot = None;
        self.firmware_encrypted = false;
        self.last_result = None;
        self.last_duration = None;
        self.burn_log_started = None;
        self.burn_started = None;
        self.progress.clear();
        self.batch_rows.clear();
        self.append(
            t!("flashing.log.firmware_selected", path = path.display()),
            Tone::Normal,
            Instant::now(),
        );
        self.phase = Phase::ReadingFirmware;
        cx.notify();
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
        self.progress.clear();
        self.batch_rows.clear();
        self.last_result = None;
        self.last_duration = None;
        self.phase = if self.firmware.is_none() {
            Phase::NoFirmware
        } else {
            Phase::Ready
        };
    }

    fn firmware_ready(&mut self, info: FirmwareInfo, cx: &mut Context<Self>) {
        self.reset_native_auto();
        self.partitions = info.partitions;
        self.firmware_encrypted = info.encrypted;
        self.firmware_snapshot = info.snapshot;
        self.partition_error = None;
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
        self.firmware_inspected = true;
        self.phase = Phase::Ready;
        self.configure_wait();
    }

    fn stop_device_watch(&mut self) {
        #[cfg(windows)]
        {
            self.device_watch = None;
        }
        self.fel_devices.clear();
        self.native_auto_eligible.clear();
        self.pending_devices.clear();
        self.detected_targets.clear();
        self.detected_targets_at = None;
        self.adb_reboot_until = None;
        self.reboot_cooldowns.clear();
        self.auto_flash_not_before = None;
    }

    fn shutdown(&mut self) {
        self.closed = true;
        self.picking = false;
        self.phase = Phase::Stopped;
        self.stop_device_watch();
        self.inspection_receiver = None;
        self.adb_trigger = None;
        if let Some(cancel) = self.native_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.native_task = None;
        self.native_work = None;
        self.pending_raw = None;
        self.native_scan = None;
        self.native_scan_intent = None;
        self.source_probe = None;
        self.source_reload_pending = false;
        self.source_retry_at = None;
        self.adb_run = None;
        self.inspection = None;
        self.fingerprinting = None;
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
            self.auto_flash_not_before = None;
            self.phase = if self.firmware.is_none() {
                Phase::NoFirmware
            } else if self.partition_error.is_some() {
                Phase::Failed
            } else if self.firmware_inspected {
                Phase::Ready
            } else {
                Phase::ReadingFirmware
            };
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

    fn tool_conflict_banner(&self, cx: &App) -> impl IntoElement {
        let programs = self.external_tool_conflicts.join(", ");
        let ignored = self.ignore_tool_conflict;
        let dispatch_recheck = self.dispatch.clone();
        let dispatch_ignore = self.dispatch.clone();
        let title = if ignored {
            t!("flashing.tool.ignored_title", programs = programs.clone())
        } else {
            t!("flashing.tool.standby_title", programs = programs.clone())
        };
        let desc = if ignored {
            t!("flashing.tool.ignored_desc")
        } else {
            t!("flashing.tool.standby_desc")
        };
        h_flex()
            .id("flashing-tool-conflict-banner")
            .test_support()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_3()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(if ignored {
                cx.theme().danger.opacity(0.45)
            } else {
                cx.theme().warning.opacity(0.50)
            })
            .bg(if ignored {
                cx.theme().danger.opacity(0.08)
            } else {
                cx.theme().warning.opacity(0.10)
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_start()
                    .gap_2()
                    .child(
                        Icon::new(if ignored {
                            CatalogIcon::ShieldAlert
                        } else {
                            CatalogIcon::CircleAlert
                        })
                        .small()
                        .mt_0p5()
                        .text_color(if ignored {
                            cx.theme().danger
                        } else {
                            cx.theme().warning
                        }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if ignored {
                                        cx.theme().danger
                                    } else {
                                        cx.theme().warning
                                    })
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(desc),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Button::new("flashing-tool-recheck")
                            .xsmall()
                            .outline()
                            .icon(CatalogIcon::RefreshCw)
                            .label(t!("flashing.tool.recheck"))
                            .on_click(move |_, window, cx| {
                                dispatch_recheck.dispatch_action(
                                    &FlashingAction(FlashingCommand::RecheckToolConflict),
                                    window,
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new("flashing-tool-ignore")
                            .xsmall()
                            .ghost()
                            .label(if ignored {
                                t!("flashing.tool.restore_standby")
                            } else {
                                t!("flashing.tool.ignore_conflict")
                            })
                            .on_click(move |_, window, cx| {
                                dispatch_ignore.dispatch_action(
                                    &FlashingAction(FlashingCommand::ToggleIgnoreToolConflict),
                                    window,
                                    cx,
                                );
                            }),
                    ),
            )
    }

    fn start_via_adb(&mut self, target_serial: Option<String>, cx: &mut Context<Self>) {
        if !self.can_reboot() {
            return;
        }
        self.reboot_cooldowns.clear();
        self.append(t!("flashing.log.adb_checking"), Tone::Muted, Instant::now());
        let (run, receiver) = start_adb_reboot(target_serial);
        self.adb_run = Some(run);
        self.adb_trigger = Some(receiver);
        cx.notify();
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
            self.retry_plan = None;
            if let Some(plan) = &mut self.pending_raw {
                plan.targets.clear();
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
            let may_acknowledge = self.native_task.is_none()
                && self.inspection.is_none()
                && self.fingerprinting.is_none()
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
        if let Some(run) = self.fingerprinting.take() {
            run.stop();
            self.retiring = Some(run);
        }
        self.firmware_snapshot = None;
        self.firmware_inspected = false;
        self.firmware_encrypted = false;
        let phase = if self.source.ready() {
            Phase::ReadingFirmware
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
        if changed || self.inspection.is_some() {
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
        let mut changed = false;
        changed |= self.poll_tool_conflict();
        #[cfg(windows)]
        if self.watch_devices && self.phase != Phase::Stopped {
            let watch = self
                .device_watch
                .get_or_insert_with(super::device_monitor::DeviceWatch::start);
            let events: Vec<_> = watch.events().try_iter().take(512).collect();
            changed |= !events.is_empty();
            for event in events {
                self.handle_event(event);
            }
        }
        changed |= self.poll_native_work(cx);
        changed |= self.poll_source();
        changed |= self.apply_source_reload();
        changed |= self.poll_native_scan(cx);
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
            && let Some(firmware) = &self.firmware
        {
            let (inspection, receiver) = inspect_firmware(firmware);
            self.inspection = Some(inspection);
            self.inspection_receiver = Some(receiver);
        }
        if let Some(receiver) = self.inspection_receiver.take() {
            match receiver.try_recv() {
                Ok(result) => {
                    let run = self.inspection.take();
                    changed = true;
                    match result {
                        Ok(info) => {
                            if info.snapshot.is_some() {
                                self.fingerprinting = run;
                            }
                            self.firmware_ready(info, cx);
                        }
                        Err(error) => {
                            let repeated = self.partition_error.as_ref() == Some(&error);
                            self.partition_error = Some(error.clone());
                            self.phase = Phase::Failed;
                            if !repeated {
                                self.append(
                                    t!("flashing.native.log.failed", error = error),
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
        if self.fingerprinting.as_ref().is_some_and(Run::is_finished) {
            self.fingerprinting = None;
            changed = true;
            if let Some(error) = self
                .firmware_snapshot
                .as_ref()
                .and_then(|check| check.failure())
            {
                self.partition_error = Some(error.clone());
                self.firmware_inspected = false;
                if !self.is_burning() {
                    self.phase = Phase::Failed;
                }
                self.append(
                    t!("flashing.native.log.failed", error = error),
                    Tone::Danger,
                    Instant::now(),
                );
            }
        }
        if let Some(receiver) = self.adb_trigger.take() {
            match receiver.try_recv() {
                Ok(Ok(AdbReboot::Rebooted { serial, output })) => {
                    changed = true;
                    self.adb_reboot_until = Some(Instant::now() + FEL_ADB_FAST_WINDOW);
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
        if self.burn_started.is_some() || self.progress.has_active() {
            let second = self.started.elapsed().as_secs();
            if second != self.shown_second {
                self.shown_second = second;
                changed = true;
            }
        }
        self.detect_stable_devices(Instant::now(), cx);
        changed |= self.begin_auto_native_burn(cx);
        if changed {
            cx.notify();
        }
    }

    #[cfg(any(windows, test))]
    fn device_arrived(&mut self, instance: String, at: Instant) {
        if let Some(NativeWork::Burn { targets, .. }) = &self.native_work
            && targets.iter().any(|(_, id)| id == &instance)
        {
            self.pending_devices.remove(&instance);
            self.native_attempted.insert(instance);
            return;
        }
        if self.fel_devices.contains(&instance) || self.pending_devices.contains_key(&instance) {
            return;
        }
        self.reboot_cooldowns.retain(|_, until| *until > at);
        let (deadline, reason) = if let Some(&until) = self.reboot_cooldowns.get(&instance) {
            (until.max(at + FEL_STABLE_INTERVAL), "reboot_cooldown")
        } else if self.adb_reboot_until.is_some_and(|until| at <= until) {
            (at + FEL_FAST_SETTLE_INTERVAL, "adb_fast")
        } else if self.fast_detection {
            (at + FEL_FAST_SETTLE_INTERVAL, "fast")
        } else {
            (at + FEL_STABLE_INTERVAL, "normal")
        };
        tracing::info!(
            instance = %instance,
            reason,
            wait_ms = deadline.saturating_duration_since(at).as_millis() as u64,
            "AW USB device arrived"
        );
        self.pending_devices.insert(
            instance,
            PendingDevice {
                arrived_at: at,
                deadline,
                attempts: 0,
            },
        );
    }

    fn handle_event(&mut self, event: RunEvent) {
        match event {
            #[cfg(any(windows, test))]
            RunEvent::DevicesPresent { devices, at } => {
                self.fel_devices
                    .retain(|instance| devices.contains(instance));
                self.native_auto_eligible
                    .retain(|instance| devices.contains(instance));
                self.native_attempted
                    .retain(|instance| devices.contains(instance));
                self.pending_devices
                    .retain(|instance, _| devices.contains(instance));
                for instance in devices {
                    self.device_arrived(instance, at);
                }
            }
            #[cfg(any(windows, test))]
            RunEvent::DeviceChanged {
                instance,
                present,
                at,
            } => {
                if present {
                    self.device_arrived(instance, at);
                } else {
                    tracing::info!(instance = %instance, "AW USB device removed");
                    if let Some(plan) = &mut self.pending_raw
                        && plan.targets.iter().any(|(_, id)| id == &instance)
                    {
                        plan.targets.clear();
                    }
                    self.fel_devices.remove(&instance);
                    self.native_auto_eligible.remove(&instance);
                    self.pending_devices.remove(&instance);
                    self.detected_targets.retain(|(_, id)| id != &instance);
                    if self.detected_targets.is_empty() {
                        self.detected_targets_at = None;
                    }
                    self.native_attempted.remove(&instance);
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
        }
    }

    fn begin_attempt(&mut self, at: Instant) {
        self.progress.clear();
        self.batch_rows.clear();
        self.batch_id = format!("{:016x}", rand::random::<u64>());
        self.burn_started = Some(at);
        self.burn_log_started = Some(at.saturating_duration_since(self.started));
        self.last_duration = None;
        self.last_result = None;
        self.shown_second = 0;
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

    fn fel_waiting_for_firmware(&self) -> bool {
        !self.fel_devices.is_empty()
            && matches!(self.phase, Phase::FirmwareUpdating | Phase::ReadingFirmware)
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
            Phase::Burning => t!("flashing.phase.burning"),
            Phase::Failed => t!("flashing.phase.failed"),
            Phase::Stopped => t!("flashing.phase.stopped"),
        }
    }

    fn phase_hint(&self) -> SharedString {
        if self.partition_error.is_some() && self.phase == Phase::Failed {
            return t!("flashing.meta.invalid");
        }
        if self.phase == Phase::Burning && self.fingerprinting.is_some() {
            return t!("flashing.meta.verifying");
        }
        if self.native_auto_ready() {
            return t!("flashing.native.review");
        }
        if self.phase == Phase::Ready && self.firmware_inspected && self.manual_only_detected() {
            return t!("flashing.native.fes_detected");
        }
        if self.phase == Phase::Ready && self.firmware_inspected && self.source.ready() {
            return t!("flashing.hint.firmware_ready");
        }
        if !self.auto_flash && self.phase == Phase::Ready {
            return t!("flashing.native.manual_hint");
        }
        if matches!(
            self.phase,
            Phase::Ready | Phase::NoFirmware | Phase::Stopped | Phase::Failed
        ) {
            return t!("flashing.native.ready");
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
            Phase::Burning => t!("flashing.hint.burning"),
            Phase::Failed => t!("flashing.hint.failed"),
            Phase::Stopped => t!("flashing.hint.stopped"),
        }
    }

    fn phase_color(&self, cx: &App) -> Hsla {
        match self.phase {
            Phase::Burning => cx.theme().success,
            Phase::Failed => cx.theme().danger,
            Phase::FirmwareMissing | Phase::FirmwareUpdating => cx.theme().warning,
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

    fn can_retry_device(&self, device: u32) -> bool {
        self.can_configure()
            && self.phase == Phase::Ready
            && self.source.revision().is_some()
            && self
                .retry_plan
                .as_ref()
                .is_some_and(|plan| plan.failed.contains_key(&device))
    }

    fn retry_button(&self, device: u32) -> Button {
        let dispatch = self.dispatch.clone();
        Button::new(("flashing-retry-device", device))
            .label(t!("flashing.retry"))
            .disabled(!self.can_retry_device(device))
            .on_click(move |_, window, cx| {
                dispatch.dispatch_action(
                    &FlashingAction(FlashingCommand::RetryFlashDevice(device)),
                    window,
                    cx,
                )
            })
            .xsmall()
            .outline()
            .icon(CatalogIcon::RotateCcw)
    }

    fn firmware_actions(&self, recent_firmwares: Vec<PathBuf>, cx: &App) -> impl IntoElement {
        let configurable = self.can_configure();
        let can_pick_firmware = configurable;
        let native_tools_unavailable =
            !configurable || !self.source.ready() || self.source_reload_pending;
        let current_firmware = self.firmware.clone();
        let recent_dispatch = self.dispatch.clone();
        h_flex()
            .gap_3()
            .flex_wrap()
            .items_center()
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
            .child({
                let divider = || div().h_3p5().w(px(1.)).mx_0p5().bg(cx.theme().border);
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
                                                    "flashing.native.convert.sdcard",
                                                    shellrs_aw::ConvertTarget::SdCard,
                                                ),
                                                (
                                                    "flashing.native.convert.sdnand",
                                                    shellrs_aw::ConvertTarget::SdNand,
                                                ),
                                                (
                                                    "flashing.native.convert.ufs",
                                                    shellrs_aw::ConvertTarget::Ufs,
                                                ),
                                                (
                                                    "flashing.native.convert.spinor_auto",
                                                    shellrs_aw::ConvertTarget::SpiNorAuto,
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
                        })
            })
    }

    fn mode_card(&self, cx: &App) -> impl IntoElement {
        let configurable = self.can_configure();
        let erase_tile = |mode: EraseMode| {
            let dispatch = self.dispatch.clone();
            let selected = !self.partition_mode && self.mode == mode;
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
                        .disabled(!configurable)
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
                    .child({
                        let d_auto = self.dispatch.clone();
                        let d_fast = self.dispatch.clone();
                        let d_verify = self.dispatch.clone();
                        let d_sound = self.dispatch.clone();
                        let d_post = self.dispatch.clone();
                        let current_post = self.post_action;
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
                                Checkbox::new("flashing-fast-detection")
                                    .small()
                                    .label(t!("flashing.options.fast_detection"))
                                    .checked(self.fast_detection)
                                    .disabled(!configurable)
                                    .tooltip(t!("flashing.options.fast_detection_tooltip"))
                                    .on_click(move |_, window, cx| {
                                        d_fast.dispatch_action(
                                            &FlashingAction(FlashingCommand::ToggleFastDetection),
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
                                Checkbox::new("flashing-sound-on-complete")
                                    .small()
                                    .label(t!("flashing.options.sound"))
                                    .checked(self.sound_on_complete)
                                    .disabled(!configurable)
                                    .tooltip(t!("flashing.options.sound_tooltip"))
                                    .on_click(move |_, window, cx| {
                                        d_sound.dispatch_action(
                                            &FlashingAction(FlashingCommand::ToggleSoundOnComplete),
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
                                        let allow_part_menu = configurable && self.source.ready();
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
                        .child(t!("flashing.native.selection")),
                )
            })
    }

    fn progress_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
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
                if self.is_burning() {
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
                            .id("flashing-phase-hint")
                            .test_support()
                            .aria_label(self.phase_hint())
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
                                    let text = if self.burn_started.is_some() {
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
                    let transfer = format_transfer_metrics(state, now);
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
                        .when(self.can_retry_device(*device), |row| {
                            row.child(self.retry_button(*device))
                        })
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
                        let transfer = format_transfer_metrics(state, now);
                        v_flex()
                            .id(("flashing-device-progress", u64::from(*device)))
                            .test_support()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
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
                                            .loading(
                                                !state.finished
                                                    && state.percent == 0
                                                    && state.written_bytes == 0,
                                            )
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
                                            .text_color(
                                                match stage_info.as_ref().map(|(_, tone)| *tone) {
                                                    Some(Tone::Danger) => cx.theme().danger,
                                                    Some(Tone::Normal) => cx.theme().foreground,
                                                    _ => cx.theme().muted_foreground,
                                                },
                                            )
                                            .children(stage_info.map(|(text, _)| text)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .flex_wrap()
                                    .when_some(state.target.clone(), |row, target| {
                                        row.child(
                                            div()
                                                .id(("flashing-device-target", u64::from(*device)))
                                                .test_support()
                                                .max_w_56()
                                                .truncate()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(target),
                                        )
                                    })
                                    .when_some(transfer, |row, metrics| {
                                        row.child(
                                            div()
                                                .id((
                                                    "flashing-transfer-metrics",
                                                    u64::from(*device),
                                                ))
                                                .test_support()
                                                .aria_label(metrics.clone())
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(metrics),
                                        )
                                    })
                                    .when(self.can_retry_device(*device), |row| {
                                        row.child(self.retry_button(*device))
                                    }),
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
        let now = Instant::now();
        let has_history = !self
            .settings
            .read(cx)
            .settings()
            .flashing_history
            .records
            .is_empty();
        let finished: Vec<&DeviceProgress> = self
            .progress
            .devices()
            .map(|(_, state)| state)
            .filter(|state| state.finished)
            .collect();
        let success_count = finished.iter().filter(|state| state.success).count();
        let failed_count = finished.len().saturating_sub(success_count);
        let average_ms = if finished.is_empty() {
            0
        } else {
            finished
                .iter()
                .map(|state| state.elapsed(now).as_millis() as u64)
                .sum::<u64>()
                / finished.len() as u64
        };
        let session_avg_ms = if self.session_stats.succeeded + self.session_stats.failed == 0 {
            0
        } else {
            self.session_stats.duration_ms
                / u64::from(self.session_stats.succeeded + self.session_stats.failed)
        };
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
                            .when(state.compatibility_blocked, |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::NORMAL)
                                        .children(state.compatibility.clone()),
                                )
                            })
                    }),
            )
            .when(!finished.is_empty(), |summary| {
                let text = t!(
                    "flashing.stats.batch",
                    success = success_count,
                    failed = failed_count,
                    time = format_duration_ms(average_ms)
                );
                summary.child(
                    div()
                        .id("flashing-batch-stats")
                        .test_support()
                        .aria_label(text.clone())
                        .text_xs()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(cx.theme().muted_foreground)
                        .child(text),
                )
            })
            .when(!self.batch_rows.is_empty(), |summary| {
                summary.child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            self.command_button(
                                "flashing-export-batch-csv",
                                t!("flashing.batch.csv"),
                                FlashingCommand::ExportBatchCsv,
                                self.exporting,
                            )
                            .small()
                            .outline(),
                        )
                        .child(
                            self.command_button(
                                "flashing-export-batch-json",
                                t!("flashing.batch.json"),
                                FlashingCommand::ExportBatchJson,
                                self.exporting,
                            )
                            .small()
                            .ghost(),
                        )
                        .when(has_history, |actions| {
                            actions.child(
                                self.command_button(
                                    "flashing-clear-history",
                                    t!("flashing.batch.clear_history"),
                                    FlashingCommand::ClearFlashHistory,
                                    false,
                                )
                                .small()
                                .ghost()
                                .icon(CatalogIcon::Trash),
                            )
                        }),
                )
            })
            .when(self.session_stats.batches > 0, |summary| {
                let text = t!(
                    "flashing.stats.session",
                    batches = self.session_stats.batches,
                    success = self.session_stats.succeeded,
                    failed = self.session_stats.failed,
                    time = format_duration_ms(session_avg_ms)
                );
                summary.child(
                    div()
                        .id("flashing-session-stats")
                        .test_support()
                        .aria_label(text.clone())
                        .text_xs()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(cx.theme().muted_foreground)
                        .child(text),
                )
            })
    }

    fn history_card(&self, history: FlashHistory, cx: &App) -> impl IntoElement {
        let dispatch = self.dispatch.clone();
        let clear_dispatch = self.dispatch.clone();
        v_flex()
            .id("flashing-history")
            .test_support()
            .flex_shrink_0()
            .gap_2()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(CatalogIcon::RotateCcwClock)
                                    .small()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("flashing.history.title")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!(
                                        "flashing.history.count",
                                        count = history.records.len()
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Checkbox::new("flashing-history-enabled")
                                    .small()
                                    .label(t!("flashing.history.retain"))
                                    .checked(history.enabled)
                                    .on_click(move |_, window, cx| {
                                        dispatch.dispatch_action(
                                            &FlashingAction(
                                                FlashingCommand::ToggleFlashHistoryRetention,
                                            ),
                                            window,
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                Button::new("flashing-history-clear")
                                    .xsmall()
                                    .ghost()
                                    .icon(CatalogIcon::Trash)
                                    .label(t!("flashing.history.clear"))
                                    .disabled(history.records.is_empty())
                                    .on_click(move |_, window, cx| {
                                        clear_dispatch.dispatch_action(
                                            &FlashingAction(FlashingCommand::ClearFlashHistory),
                                            window,
                                            cx,
                                        );
                                    }),
                            ),
                    ),
            )
            .when(history.records.is_empty(), |card| {
                card.child(
                    div()
                        .id("flashing-history-empty")
                        .test_support()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("flashing.history.empty")),
                )
            })
            .children(history.records.iter().map(|record| {
                let outcome = history_outcome_label(record.outcome);
                let color = match record.outcome {
                    FlashOutcome::Success => cx.theme().success,
                    FlashOutcome::Failed => cx.theme().danger,
                    FlashOutcome::Cancelled | FlashOutcome::Interrupted => {
                        cx.theme().muted_foreground
                    }
                };
                let file_name = std::path::Path::new(&record.firmware_path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(&record.firmware_path)
                    .to_owned();
                let detail = format!(
                    "{file_name} · {} · {}",
                    history_mode_label(record.mode),
                    record.port
                );
                let failure_summary = record.failure_summary.clone();
                let log_path = record.log_path.clone();
                let row_id = record.id.clone();
                let open_log_dispatch = self.dispatch.clone();
                v_flex()
                    .id(SharedString::from(format!(
                        "flashing-history-row-{}",
                        record.id
                    )))
                    .test_support()
                    .gap_0p5()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .tooltip({
                        let mut full = format!(
                            "{}\n{}\nSHA-256: {}",
                            record.firmware_path, record.port, record.fingerprint
                        );
                        if let Some(summary) = &failure_summary {
                            full.push_str(&format!("\n{summary}"));
                        }
                        if let Some(path) = &log_path {
                            full.push_str(&format!("\nLog: {path}"));
                        }
                        move |window, cx| Tooltip::new(full.clone()).build(window, cx)
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(div().size_1p5().rounded_full().bg(color))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(color)
                                            .child(outcome),
                                    )
                                    .child(div().text_xs().text_color(cx.theme().foreground).child(
                                        t!("flashing.history.device", number = record.device),
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format_duration_ms(record.duration_ms)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .when_some(log_path, move |row, path| {
                                        let open_dispatch = open_log_dispatch.clone();
                                        let open_path = PathBuf::from(path);
                                        row.child(
                                            Button::new(SharedString::from(format!(
                                                "flashing-history-open-log-{row_id}"
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .icon(CatalogIcon::FileText)
                                            .label(t!("flashing.history.open_log"))
                                            .on_click(move |_, window, cx| {
                                                open_dispatch.dispatch_action(
                                                    &FlashingAction(
                                                        FlashingCommand::OpenArchivedLog(
                                                            open_path.clone(),
                                                        ),
                                                    ),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(record.finished_at.clone()),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(detail),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{}…", short_hash(&record.fingerprint))),
                            ),
                    )
                    .when_some(failure_summary, |row, summary| {
                        row.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(cx.theme().danger)
                                .child(summary),
                        )
                    })
            }))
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
                                Button::new("flashing-open-log-dir")
                                    .xsmall()
                                    .ghost()
                                    .icon(CatalogIcon::ExternalLink)
                                    .label(t!("flashing.log.open_dir"))
                                    .tooltip(t!("flashing.log.open_dir_tooltip"))
                                    .on_click({
                                        let dispatch = dispatch.clone();
                                        move |_, window, cx| {
                                            dispatch.dispatch_action(
                                                &FlashingAction(FlashingCommand::OpenLogDirectory),
                                                window,
                                                cx,
                                            )
                                        }
                                    }),
                            )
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
        let (recent_firmwares, saved_log_width, history) = {
            let settings = self.settings.read(cx).settings();
            (
                settings.flashing_recent_firmwares.clone(),
                settings.flashing_log_width,
                settings.flashing_history,
            )
        };
        let log_width = saved_log_width.unwrap_or(DEFAULT_LOG_WIDTH);
        let can_pick_firmware = self.can_configure();
        let drop_dispatch = self.dispatch.clone();

        let firmware_status = if self.firmware.is_none() {
            t!("flashing.meta.none")
        } else if self.phase == Phase::ReadingFirmware {
            t!("flashing.meta.reading")
        } else if self.partition_error.is_some() {
            t!("flashing.meta.invalid")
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
            .child(self.native_toolbar(cx))
            .when(!self.external_tool_conflicts.is_empty(), |panel| {
                panel.child(self.tool_conflict_banner(cx))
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
                                        .when(self.history_open, |column| {
                                            column.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .child(self.history_card(history, cx)),
                                            )
                                        })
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
                                                                    self.firmware_encrypted,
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
                                                        ))
                                                        .when(self.fingerprinting.is_some(), |row| {
                                                            row.child(stat_tile(t!("flashing.meta.sha256"), t!("flashing.meta.hashing")))
                                                        })
                                                        .when_some(
                                                            self.firmware_snapshot.as_ref().filter(|_| self.fingerprinting.is_none()).and_then(|check| check.sha256().map(str::to_owned)),
                                                            |row, sha| {
                                                                let short = format!(
                                                                    "{}…",
                                                                    short_hash(&sha)
                                                                );
                                                                let mono = cx
                                                                    .theme()
                                                                    .mono_font_family
                                                                    .clone();
                                                                row.child(
                                                                    v_flex()
                                                                        .id("flashing-firmware-fingerprint")
                                                                        .test_support()
                                                                        .aria_label(sha.clone())
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .gap_0p5()
                                                                        .px_3()
                                                                        .py_2()
                                                                        .rounded_md()
                                                                        .border_1()
                                                                        .border_color(tile_border)
                                                                        .bg(tile_bg)
                                                                        .tooltip(move |window, cx| {
                                                                            Tooltip::new(sha.clone())
                                                                                .build(window, cx)
                                                                        })
                                                                        .child(
                                                                            div()
                                                                                .text_xs()
                                                                                .text_color(tile_muted)
                                                                                .child(t!("flashing.meta.sha256")),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .truncate()
                                                                                .font_family(mono)
                                                                                .text_sm()
                                                                                .font_weight(
                                                                                    FontWeight::SEMIBOLD,
                                                                                )
                                                                                .child(short),
                                                                        ),
                                                                )
                                                            },
                                                        ),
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
    numbers: &[u32],
    port: &shellrs_aw::Port,
    event: shellrs_aw::Event,
    percentages: &mut [Option<u8>],
    last_emit: &mut [Option<Instant>],
    tx: &std::sync::mpsc::Sender<NativeWorkEvent>,
) {
    let Some(index) = ports.iter().position(|target| target == port) else {
        return;
    };
    let device = numbers.get(index).copied().unwrap_or(index as u32 + 1);
    let label = port_label(port);
    let (text, tone) = match event {
        shellrs_aw::Event::Stage(stage) => {
            let text = native_stage(stage).to_string();
            if stage == shellrs_aw::Stage::Detect {
                let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DeviceTarget {
                    device,
                    target: label.clone(),
                }));
            }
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
        shellrs_aw::Event::Compatibility {
            firmware,
            device: actual,
            allowed,
        } => {
            let (summary, tone) = match (firmware, actual) {
                (Some(a), Some(b)) if a == b => (
                    t!(
                        "flashing.compatibility.same_soc",
                        soc = format!("0x{a:04x}")
                    )
                    .to_string(),
                    Tone::Normal,
                ),
                (Some(a), Some(b)) => (
                    t!(
                        "flashing.compatibility.mismatch",
                        firmware = format!("0x{a:04x}"),
                        device = format!("0x{b:04x}")
                    )
                    .to_string(),
                    Tone::Danger,
                ),
                _ if allowed => (
                    t!("flashing.compatibility.confirmed").to_string(),
                    Tone::Warning,
                ),
                _ => (
                    t!("flashing.compatibility.blocked").to_string(),
                    Tone::Danger,
                ),
            };
            let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DeviceCompatibility {
                device,
                summary: summary.clone(),
                blocked: !allowed,
            }));
            (summary, tone)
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
        shellrs_aw::Event::VerifyProgress { verified, total } => {
            if let Some(percent) = verified.saturating_mul(100).checked_div(total) {
                let percent = percent.min(100) as u8;
                let _ = tx.send(NativeWorkEvent::Progress(
                    ParsedLine::DeviceVerifyProgress { device, percent },
                ));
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
        shellrs_aw::Event::Error(text) => {
            let _ = tx.send(NativeWorkEvent::Progress(ParsedLine::DeviceError {
                device,
                error: text.clone(),
            }));
            (text, Tone::Danger)
        }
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

fn format_transfer_metrics(state: &DeviceProgress, now: Instant) -> Option<SharedString> {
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
    if let Some(speed) = state.current_speed(now) {
        parts.push(t!("flashing.transfer.speed", speed = format_bytes(speed)).to_string());
    }
    if let Some(eta) = state.eta(now) {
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
        let base = match (state.verifying_partition, total > 0) {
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
        let text = match state.verify_percent.filter(|_| state.verifying_partition) {
            Some(percent) => SharedString::from(format!("{base} · {percent}%")),
            None => base,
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

fn native_history_mode(mode: &shellrs_aw::Mode) -> FlashMode {
    match mode {
        shellrs_aw::Mode::KeepData => FlashMode::KeepData,
        shellrs_aw::Mode::EraseLogical => FlashMode::EraseLogical,
        shellrs_aw::Mode::EraseAll => FlashMode::EraseAll,
        shellrs_aw::Mode::Selected(_) => FlashMode::Selected,
    }
}

fn history_mode_label(mode: FlashMode) -> SharedString {
    match mode {
        FlashMode::KeepData => t!("flashing.mode.keep"),
        FlashMode::EraseLogical => t!("flashing.mode.logical"),
        FlashMode::EraseAll => t!("flashing.mode.all"),
        FlashMode::Selected => t!("flashing.mode.partitions"),
        FlashMode::Raw | FlashMode::RawUnverified => t!("flashing.native.raw_short"),
    }
}

fn history_outcome_label(outcome: FlashOutcome) -> SharedString {
    match outcome {
        FlashOutcome::Success => t!("flashing.history.outcome.success"),
        FlashOutcome::Failed => t!("flashing.history.outcome.failed"),
        FlashOutcome::Cancelled => t!("flashing.history.outcome.cancelled"),
        FlashOutcome::Interrupted => t!("flashing.history.outcome.interrupted"),
    }
}

fn format_duration_ms(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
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

fn recent_firmware_tooltip(path: &std::path::Path) -> SharedString {
    if path.is_absolute() {
        path.display().to_string().into()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path).display().to_string().into()
    } else {
        path.display().to_string().into()
    }
}

pub(crate) fn write_archived_log(
    dir: &std::path::Path,
    filename: &str,
    content: &str,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(filename);
    std::fs::write(&path, content)?;
    Ok(path)
}

pub(crate) fn open_path_in_os(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
}

fn play_completion_sound(success: bool) {
    #[cfg(windows)]
    {
        const MB_OK: u32 = 0x0000_0000;
        const MB_ICONHAND: u32 = 0x0000_0010;
        unsafe extern "system" {
            fn MessageBeep(u_type: u32) -> i32;
        }
        unsafe {
            MessageBeep(if success { MB_OK } else { MB_ICONHAND });
        }
    }
    #[cfg(not(windows))]
    {
        let _ = success;
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};
    use std::time::{Duration, Instant};

    use super::{FlashingPanel, Phase, RunEvent};

    fn usb_event(at: Instant, present: bool) -> RunEvent {
        RunEvent::DeviceChanged {
            at,
            instance: r"USB\VID_1F3A&PID_EFE8\BOARD".into(),
            present,
        }
    }

    fn probed(
        port: shellrs_aw::Port,
        instance: impl Into<String>,
        mode: shellrs_aw::DeviceMode,
    ) -> shellrs_aw::ProbeTarget {
        shellrs_aw::ProbeTarget {
            port,
            instance: instance.into(),
            mode,
        }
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
            panel.phase = Phase::Ready;
            panel.append(
                "line[2180], device [2] progress = 86%",
                super::Tone::Normal,
                Instant::now(),
            );
            panel.append(
                "line[2199], device burn result=2 烧录完成",
                super::Tone::Normal,
                Instant::now(),
            );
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
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        let at = Instant::now();
        panel.update(cx, |panel, cx| {
            panel.select_firmware(path.clone(), cx);
            panel.update_source(super::source::observe(&path), at);
            panel.firmware_ready(
                super::FirmwareInfo {
                    partitions: vec![super::FirmwarePartition {
                        index: 1,
                        name: "ROOTFS".into(),
                        ..Default::default()
                    }],
                    encrypted: false,
                    snapshot: None,
                },
                cx,
            );
            panel.partition_mode = true;
            panel.selected_partitions.insert(1);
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
                    encrypted: false,
                    snapshot: None,
                }))
                .unwrap();
            panel.inspection_receiver = Some(receiver);
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Ready);
            assert!(panel.selected_partitions.contains(&3));
            assert!(!panel.selected_partitions.contains(&1));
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
    fn closing_cancels_every_owned_run_and_discards_pending_results(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, cx| {
            let (inspection, inspection_stopped) = super::Run::test_run();
            let (retiring, retiring_stopped) = super::Run::test_run();
            let (adb, adb_stopped) = super::Run::test_run();
            panel.inspection = Some(inspection);
            panel.retiring = Some(retiring);
            panel.adb_run = Some(adb);
            let (inspection_sender, receiver) = std::sync::mpsc::channel();
            panel.inspection_receiver = Some(receiver);
            let (adb_sender, receiver) = std::sync::mpsc::channel();
            panel.adb_trigger = Some(receiver);
            panel.phase = Phase::Ready;
            panel.picking = true;

            panel.shutdown();
            for stopped in [inspection_stopped, retiring_stopped, adb_stopped] {
                assert!(stopped.load(std::sync::atomic::Ordering::Relaxed));
            }
            assert!(inspection_sender.send(Err("late result".into())).is_err());
            assert!(adb_sender.send(Err("late ADB result".into())).is_err());
            assert!(!panel.picking);
            assert!(panel.inspection.is_none());
            assert!(panel.retiring.is_none());
            assert!(panel.adb_run.is_none());
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::EraseAll),
                cx,
            );
            panel.tick(cx);
            assert_eq!(panel.phase, Phase::Stopped);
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
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.select_firmware(firmware.clone(), cx);
            panel.select_firmware(invalid, cx);
            assert_eq!(panel.firmware.as_ref(), Some(&firmware));
            assert_eq!(
                settings.read(cx).settings().flashing_firmware_path,
                Some(firmware.clone())
            );
            assert_eq!(panel.phase, Phase::ReadingFirmware);
        });
        let reopened = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        reopened.read_with(cx, |panel, _| {
            assert_eq!(panel.firmware.as_ref(), Some(&firmware));
            assert_eq!(panel.phase, Phase::ReadingFirmware);
            assert!(panel.inspection.is_none());
            assert!(panel.burn_started.is_none());
        });
    }

    #[gpui_kit::test]
    fn removing_a_missing_recent_firmware_preserves_the_current_image_on_disk(
        cx: &mut TestAppContext,
    ) {
        use super::FlashingCommand::SelectFirmwarePath;
        use crate::settings::SettingsStore;

        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("settings.json");
        let current = folder.path().join("current.img");
        let missing = folder.path().join("removed.img");
        let other = folder.path().join("other.img");
        std::fs::write(&current, b"current").unwrap();
        std::fs::write(&other, b"other").unwrap();
        let settings = cx.new(|_| SettingsStore::load(file.clone()).0);
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.select_firmware(other.clone(), cx);
            panel.select_firmware(missing.clone(), cx);
            panel.select_firmware(current.clone(), cx);
            panel.phase = Phase::Ready;
            panel.command(SelectFirmwarePath(missing), cx);
        });
        cx.run_until_parked();
        let (saved, problem) = SettingsStore::load(file);
        assert!(problem.is_none());
        let saved = saved.settings();
        assert_eq!(saved.flashing_firmware_path, Some(current.clone()));
        assert_eq!(
            saved.flashing_recent_firmwares,
            [current.clone(), other.clone()]
        );
        panel.update(cx, |panel, cx| {
            assert_eq!(panel.firmware.as_ref(), Some(&current));
            assert_eq!(panel.phase, Phase::Ready);
            panel.command(SelectFirmwarePath(other.clone()), cx);
        });
        cx.run_until_parked();
        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.firmware.as_ref(), Some(&other));
            assert_eq!(panel.phase, Phase::ReadingFirmware);
            assert_eq!(
                settings.read(cx).settings().flashing_recent_firmwares,
                [other, current]
            );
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
                    encrypted: false,
                    snapshot: None,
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
                    encrypted: false,
                    snapshot: None,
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
    fn native_mode_allows_full_erase_and_keeps_fel_passive(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings.clone(), cx));
        panel.update(cx, |panel, cx| {
            panel.firmware = Some(std::path::PathBuf::from("board.img"));
            panel.phase = Phase::Ready;
            panel.firmware_inspected = true;
            panel.command(
                super::FlashingCommand::SetMode(super::EraseMode::EraseAll),
                cx,
            );
            assert_eq!(panel.mode, super::EraseMode::EraseAll);
            panel.handle_event(usb_event(Instant::now(), true));
            assert!(panel.fel_devices.is_empty());
            assert_eq!(panel.pending_devices.len(), 1);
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
    fn auto_flash_skips_existing_boards_and_fes_reenumeration(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("automatic.img");
        std::fs::write(&path, b"test firmware").unwrap();
        let targets: super::super::NativeTargets = ["first", "second"]
            .into_iter()
            .map(|id| {
                (
                    shellrs_aw::Port {
                        bus: 0,
                        path: id.as_bytes().to_vec(),
                    },
                    id.to_string(),
                )
            })
            .collect();
        let scan: Vec<_> = targets
            .iter()
            .map(|(port, id)| probed(port.clone(), id, shellrs_aw::DeviceMode::Fel))
            .collect();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings,
                std::sync::Arc::new(move || Ok(scan.clone())),
                false,
                cx,
            )
        });
        panel.update(cx, |panel, cx| {
            panel.update_source(super::source::observe(&path), Instant::now());
            panel.firmware = Some(path);
            panel.phase = Phase::Ready;
            panel.firmware_inspected = true;
            panel.fel_devices.extend(["first".into(), "second".into()]);
            panel
                .native_auto_eligible
                .extend(["first".into(), "second".into()]);
            panel.native_attempted.insert("first".into());
            assert!(panel.begin_auto_native_burn(cx));
            for _ in 0..200 {
                if panel.poll_native_scan(cx) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let Some(super::NativeWork::Burn {
                targets: selected,
                require_fel,
                ..
            }) = &panel.native_work
            else {
                panic!("second board should start");
            };
            assert_eq!(selected, &targets[1..]);
            assert!(*require_fel);
            for present in [false, true] {
                panel.handle_event(RunEvent::DeviceChanged {
                    at: Instant::now(),
                    instance: "second".into(),
                    present,
                });
            }
            assert!(panel.native_attempted.contains("second"));
            assert!(!panel.pending_devices.contains_key("second"));
        });
    }

    #[gpui_kit::test]
    fn raw_confirmation_blocks_automatic_writes_and_rejects_stale_targets(cx: &mut TestAppContext) {
        use gpui_kit::component::Root;
        use gpui_kit::{px, size, test::TestWindowExt as _};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("board.img");
        let raw_path = folder.path().join("disk.bin");
        std::fs::write(&path, b"test firmware").unwrap();
        std::fs::write(&raw_path, [0x42; 512]).unwrap();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings,
                crate::flashing::disabled_scanner(),
                false,
                cx,
            )
        });
        let handle = cx.open_window(size(px(1280.), px(720.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        let plan = panel.update(cx, |panel, _| {
            panel.update_source(super::source::observe(&path), Instant::now());
            panel.firmware = Some(path.clone());
            panel.phase = Phase::Ready;
            panel.firmware_inspected = true;
            panel.excluded_ports.insert("excluded".into());
            super::RawPlan {
                path,
                revision: panel.source.revision().unwrap().clone(),
                image: std::sync::Arc::new(shellrs_aw::RawImage::open(&raw_path).unwrap()),
                targets: Vec::new(),
                options: Default::default(),
                numbers: Vec::new(),
                retrying: false,
            }
        });
        for (confirmed, disconnected) in [(false, false), (true, true), (true, false)] {
            panel.update(cx, |panel, cx| {
                let (sender, receiver) = std::sync::mpsc::channel();
                let targets = ["included", "excluded"]
                    .into_iter()
                    .map(|id| {
                        probed(
                            shellrs_aw::Port {
                                bus: 0,
                                path: id.as_bytes().to_vec(),
                            },
                            id.to_string(),
                            shellrs_aw::DeviceMode::Fel,
                        )
                    })
                    .collect();
                sender.send(Ok(targets)).unwrap();
                panel.native_scan = Some(receiver);
                panel.native_scan_intent = Some(super::NativeScanIntent::BurnRaw(plan.clone()));
                assert!(panel.poll_native_scan(cx));
                let pending = panel.pending_raw.as_ref().unwrap();
                assert_eq!(pending.targets.len(), 1);
                assert_eq!(pending.targets[0].1, "included");
                panel.fel_devices.insert("included".into());
                assert!(!panel.begin_auto_native_burn(cx));
                assert!(panel.native_task.is_none());
                if disconnected {
                    panel.handle_event(RunEvent::DeviceChanged {
                        at: Instant::now(),
                        instance: "included".into(),
                        present: false,
                    });
                }
            });
            if disconnected {
                panel.update(cx, |panel, cx| panel.resolve_raw_flash(true, cx));
            } else {
                cx.update_window(handle.into(), |_, window, cx| {
                    window.render_frame(cx);
                    FlashingPanel::confirm_raw_flash(&panel, window, cx);
                })
                .unwrap();
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.render_frame(cx);
                    assert_eq!(window.find("ok").label(), Some("擦除并写入"));
                    if confirmed {
                        window.click("ok", cx);
                    } else {
                        window.press("escape", cx);
                    }
                })
                .unwrap();
                cx.run_until_parked();
            }
            panel.update(cx, |panel, cx| {
                assert!(panel.pending_raw.is_none());
                assert_eq!(panel.native_task.is_some(), confirmed && !disconnected);
                assert!(!panel.begin_auto_native_burn(cx));
            });
        }
    }

    #[gpui_kit::test]
    fn transient_usb_arrivals_and_stale_probes_do_not_start_a_batch(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings,
                crate::flashing::disabled_scanner(),
                false,
                cx,
            )
        });
        panel.update(cx, |panel, cx| {
            let start = Instant::now();
            let initial_stable = start + super::FEL_FAST_SETTLE_INTERVAL;
            let instance = r"USB\VID_1F3A&PID_EFE8\BOARD".to_string();
            panel.handle_event(RunEvent::DevicesPresent {
                at: start,
                devices: [instance.clone()].into(),
            });
            assert_eq!(panel.pending_devices[&instance].deadline, initial_stable);
            panel.detect_stable_devices(initial_stable - Duration::from_millis(1), cx);
            assert!(panel.native_scan.is_none());
            panel.handle_event(usb_event(initial_stable, false));
            panel.detect_stable_devices(initial_stable, cx);
            assert!(panel.native_scan.is_none());
            panel.handle_event(usb_event(initial_stable, true));
            let probe = initial_stable + super::FEL_FAST_SETTLE_INTERVAL;
            panel.detect_stable_devices(probe, cx);
            assert!(panel.native_scan.is_some());
            panel.handle_event(usb_event(probe, false));
            panel.handle_event(usb_event(probe, true));
            let (sender, receiver) = std::sync::mpsc::channel();
            sender
                .send(Ok(vec![probed(
                    shellrs_aw::Port {
                        bus: 0,
                        path: vec![1],
                    },
                    instance,
                    shellrs_aw::DeviceMode::Fel,
                )]))
                .unwrap();
            panel.native_scan = Some(receiver);
            assert!(panel.poll_native_scan(cx));
            assert!(panel.fel_devices.is_empty());
            assert_eq!(panel.pending_devices.len(), 1);
            let mut next_probe = probe + super::FEL_FAST_SETTLE_INTERVAL;
            for _ in 0..super::MAX_DETECT_ATTEMPTS {
                panel.detect_stable_devices(next_probe, cx);
                for _ in 0..200 {
                    if panel.poll_native_scan(cx) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                next_probe += super::DETECT_RETRY_INTERVAL + Duration::from_millis(10);
            }
            assert!(panel.pending_devices.is_empty());
            assert!(panel.fel_devices.is_empty());
            assert!(panel.native_task.is_none());
            assert_eq!(panel.session_stats.batches, 0);
        });
    }

    #[gpui_kit::test]
    fn disconnect_during_firmware_checks_keeps_the_previous_batch(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| FlashingPanel::new(cx.focus_handle(), settings, cx));
        panel.update(cx, |panel, cx| {
            let instance = "leaving".to_string();
            panel.fel_devices.insert(instance.clone());
            panel.phase = Phase::Burning;
            panel.last_result = Some(true);
            panel.session_stats.batches = 1;
            panel.batch_id = "previous".to_string();
            let (sender, receiver) = std::sync::mpsc::channel();
            panel.native_task = Some(receiver);
            sender
                .send(super::NativeWorkEvent::TargetsGone(vec![instance]))
                .unwrap();
            assert!(panel.poll_native_work(cx));
            assert_eq!(panel.phase, Phase::Ready);
            assert!(panel.native_task.is_none());
            assert!(panel.fel_devices.is_empty());
            assert_eq!(panel.batch_id, "previous");
            assert_eq!(panel.last_result, Some(true));
            assert_eq!(panel.session_stats.batches, 1);
            assert_eq!(panel.session_stats.failed, 0);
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
            Ok(vec![probed(
                shellrs_aw::Port {
                    bus: 0,
                    path: b"test-port".to_vec(),
                },
                r"USB\VID_1F3A&PID_EFE8\BOARD".to_owned(),
                shellrs_aw::DeviceMode::Fel,
            )])
        });
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(cx.focus_handle(), settings, scanner, false, cx)
        });
        let at = Instant::now();
        panel.update(cx, |panel, cx| {
            panel.firmware = Some(path);
            panel.phase = Phase::Ready;
            panel.firmware_inspected = true;
            panel.update_source(super::source::observe(panel.firmware.as_ref().unwrap()), at);
            panel.handle_event(usb_event(at, true));
            assert!(!panel.native_auto_ready());
            panel.detect_stable_devices(at + super::FEL_FAST_SETTLE_INTERVAL, cx);
            for _ in 0..200 {
                if panel.poll_native_scan(cx) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(panel.native_auto_ready());
            assert_eq!(panel.phase_hint(), "已确认 FEL 模式，即将自动烧录。");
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
            assert!(panel.burn_started.is_none());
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

            panel.handle_event(usb_event(Instant::now(), true));
            panel.tick(cx);
            assert!(panel.native_scan.is_none());
            assert!(panel.native_task.is_none());
            assert_eq!(scans.load(Ordering::SeqCst), 1);

            panel.handle_event(usb_event(Instant::now(), false));
            panel.handle_event(usb_event(Instant::now(), true));
            panel.detect_stable_devices(Instant::now() + super::FEL_STABLE_INTERVAL, cx);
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

    #[gpui_kit::test]
    fn transient_probe_failure_retries_and_adb_reboot_uses_fast_settle(cx: &mut TestAppContext) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let instance = r"USB\VID_1F3A&PID_EFE8\BOARD".to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let expected_id = instance.clone();
        let scanner: crate::flashing::NativeScanner = Arc::new(move || {
            let attempt = counted.fetch_add(1, Ordering::SeqCst);
            if attempt < 2 {
                Err("USB device is still initializing".into())
            } else {
                Ok(vec![probed(
                    shellrs_aw::Port {
                        bus: 0,
                        path: b"fast-port".to_vec(),
                    },
                    expected_id.clone(),
                    shellrs_aw::DeviceMode::Fel,
                )])
            }
        });
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(cx.focus_handle(), settings, scanner, false, cx)
        });
        panel.update(cx, |panel, cx| {
            let now = Instant::now();
            panel.phase = Phase::ReadingFirmware;
            panel.fast_detection = false;
            panel.adb_reboot_until = Some(now + super::FEL_ADB_FAST_WINDOW);
            panel.handle_event(usb_event(now, true));
            let mut probe_at = now + super::FEL_FAST_SETTLE_INTERVAL;
            for _ in 0..3 {
                panel.detect_stable_devices(probe_at, cx);
                assert!(panel.native_scan.is_some());
                for _ in 0..200 {
                    if panel.poll_native_scan(cx) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                probe_at += super::DETECT_RETRY_INTERVAL + Duration::from_millis(10);
            }
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            assert!(panel.fel_devices.contains(&instance));
            assert!(panel.pending_devices.is_empty());
            assert!(panel.fel_waiting_for_firmware());
        });
    }

    #[gpui_kit::test]
    fn fast_detection_only_shortens_new_arrivals_and_can_be_turned_off(cx: &mut TestAppContext) {
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings,
                crate::flashing::disabled_scanner(),
                false,
                cx,
            )
        });
        panel.update(cx, |panel, cx| {
            let first = r"USB\VID_1F3A&PID_EFE8\FIRST".to_string();
            let second = r"USB\VID_1F3A&PID_EFE8\SECOND".to_string();
            let start = Instant::now();
            assert!(panel.fast_detection);
            panel.command(super::FlashingCommand::ToggleFastDetection, cx);
            panel.handle_event(RunEvent::DevicesPresent {
                at: start,
                devices: [first.clone()].into(),
            });
            panel.command(super::FlashingCommand::ToggleFastDetection, cx);
            assert!(panel.fast_detection);
            assert_eq!(
                panel.pending_devices[&first].deadline,
                start + super::FEL_STABLE_INTERVAL
            );

            let arrived = start + Duration::from_secs(1);
            panel.handle_event(RunEvent::DeviceChanged {
                at: arrived,
                instance: second.clone(),
                present: true,
            });
            assert_eq!(
                panel.pending_devices[&second].deadline,
                arrived + super::FEL_FAST_SETTLE_INTERVAL
            );
            assert_eq!(panel.next_tick_interval(arrived), super::PANEL_INTERVAL);
            assert_eq!(
                panel.next_tick_interval(arrived + Duration::from_millis(80)),
                Duration::from_millis(40)
            );

            panel.command(super::FlashingCommand::ToggleFastDetection, cx);
            assert!(!panel.fast_detection);
            assert_eq!(
                panel.pending_devices[&second].deadline,
                arrived + super::FEL_STABLE_INTERVAL
            );
            assert_eq!(
                panel.pending_devices[&first].deadline,
                start + super::FEL_STABLE_INTERVAL
            );

            panel.fel_devices.insert(first.clone());
            panel.pending_devices.remove(&first);
            panel.handle_event(RunEvent::DeviceChanged {
                at: arrived + Duration::from_secs(1),
                instance: first.clone(),
                present: true,
            });
            assert!(!panel.pending_devices.contains_key(&first));
        });
    }

    #[gpui_kit::test]
    fn fes_detection_requires_manual_flash_and_never_auto_starts(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("board.img");
        std::fs::write(&path, b"fixture").unwrap();
        let instance = r"USB\VID_1F3A&PID_EFE8\BOARD".to_string();
        let expected_id = instance.clone();
        let scanner: crate::flashing::NativeScanner = std::sync::Arc::new(move || {
            Ok(vec![probed(
                shellrs_aw::Port {
                    bus: 0,
                    path: b"fes-port".to_vec(),
                },
                expected_id.clone(),
                shellrs_aw::DeviceMode::Fes,
            )])
        });
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(cx.focus_handle(), settings, scanner, false, cx)
        });
        panel.update(cx, |panel, cx| {
            let now = Instant::now();
            panel.update_source(super::source::observe(&path), now);
            panel.firmware = Some(path);
            panel.phase = Phase::Ready;
            panel.firmware_inspected = true;
            panel.handle_event(usb_event(now, true));
            panel.detect_stable_devices(now + super::FEL_FAST_SETTLE_INTERVAL, cx);
            for _ in 0..200 {
                if panel.poll_native_scan(cx) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(panel.fel_devices.contains(&instance));
            assert_eq!(panel.detected_targets.len(), 1);
            assert!(!panel.native_auto_eligible.contains(&instance));
            assert!(!panel.native_auto_ready());
            assert!(!panel.begin_auto_native_burn(cx));
            assert!(panel.manual_only_detected());
            assert_eq!(panel.phase_hint(), "检测到 FES 模式，请点击「开始烧录」");
            panel.start_manual_native_burn(cx);
            assert!(matches!(
                panel.native_work,
                Some(super::NativeWork::Burn {
                    require_fel: false,
                    ..
                })
            ));
            panel.stop(cx);
        });
    }

    #[gpui_kit::test]
    fn partition_toggling_debounces_auto_flash_while_manual_start_fires_immediately(
        cx: &mut TestAppContext,
    ) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("board.img");
        std::fs::write(&path, b"firmware").unwrap();
        let instance = r"USB\VID_1F3A&PID_EFE8\BOARD".to_string();
        let target_id = instance.clone();
        let scanner: crate::flashing::NativeScanner = std::sync::Arc::new(move || {
            Ok(vec![probed(
                shellrs_aw::Port {
                    bus: 0,
                    path: b"part-port".to_vec(),
                },
                target_id.clone(),
                shellrs_aw::DeviceMode::Fel,
            )])
        });
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(cx.focus_handle(), settings, scanner, false, cx)
        });
        panel.update(cx, |panel, cx| {
            let now = Instant::now();
            panel.firmware = Some(path.clone());
            panel.update_source(super::source::observe(&path), now);
            panel.firmware_inspected = true;
            panel.phase = Phase::Ready;
            panel.partitions = vec![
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
            ];
            // RefreshNativePorts (ListOnly) discovers the device and populates fel_devices.
            panel.command(super::FlashingCommand::RefreshNativePorts, cx);
            for _ in 0..200 {
                if panel.poll_native_scan(cx) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(panel.fel_devices.contains(&instance));
            assert_eq!(panel.detected_targets.len(), 1);

            // Switch to partition mode and check multiple partitions without immediate hijacking.
            panel.command(super::FlashingCommand::SelectPartitionMode, cx);
            panel.command(super::FlashingCommand::TogglePartition(0), cx);
            assert!(!panel.begin_auto_native_burn(cx));
            panel.command(super::FlashingCommand::TogglePartition(1), cx);
            assert!(!panel.begin_auto_native_burn(cx));
            assert!(panel.can_manual_native_flash());

            // Clicking StartNativeFlash starts immediately with both selected partitions.
            panel.command(super::FlashingCommand::StartNativeFlash, cx);
            assert_eq!(panel.phase, Phase::Burning);
            let Some(super::NativeWork::Burn {
                image: super::BurnImage::Firmware(options),
                ..
            }) = &panel.native_work
            else {
                panic!("manual start should launch burn immediately");
            };
            assert_eq!(
                options.mode,
                shellrs_aw::Mode::Selected(vec!["boot".into(), "rootfs".into()])
            );
            panel.stop(cx);
        });
    }

    #[gpui_kit::test]
    fn post_reboot_cooldown_prevents_immediate_retrigger_after_burn(cx: &mut TestAppContext) {
        use super::{BurnImage, FlashMode, NativeWork, ParsedLine};

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("board.img");
        std::fs::write(&path, b"firmware").unwrap();
        let instance = r"USB\VID_1F3A&PID_EFE8\BOARD".to_string();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings,
                crate::flashing::disabled_scanner(),
                false,
                cx,
            )
        });
        panel.update(cx, |panel, cx| {
            let now = Instant::now();
            panel.update_source(super::source::observe(&path), now);
            panel.firmware = Some(path.clone());
            panel.firmware_inspected = true;
            panel.phase = Phase::Ready;
            panel.adb_reboot_until = Some(now + super::FEL_ADB_FAST_WINDOW);
            panel.begin_attempt(now);
            panel.progress.start_device(1, now);
            panel.progress.apply_at(
                ParsedLine::DeviceFinished {
                    device: 1,
                    success: true,
                },
                now + Duration::from_secs(1),
            );
            let done_at = now + Duration::from_secs(1);
            panel.finish_burn(
                Some(NativeWork::Burn {
                    revision: panel.source.revision().unwrap().clone(),
                    targets: vec![(
                        shellrs_aw::Port {
                            bus: 0,
                            path: b"port-1".to_vec(),
                        },
                        instance.clone(),
                    )],
                    image: BurnImage::Firmware(shellrs_aw::Options {
                        post_action: shellrs_aw::PostAction::Reboot,
                        ..Default::default()
                    }),
                    fingerprint: "f".repeat(64),
                    mode: FlashMode::Selected,
                    numbers: vec![1],
                    retrying: false,
                    require_fel: false,
                }),
                &Ok(()),
                false,
                done_at,
                cx,
            );
            // One-shot ADB fast window is cleared and reboot cooldown is armed.
            assert!(panel.adb_reboot_until.is_none());
            assert!(panel.reboot_cooldowns.contains_key(&instance));

            // Device disconnects and briefly re-enumerates 2 seconds after reboot.
            let reboot_seen = done_at + Duration::from_secs(2);
            panel.handle_event(usb_event(reboot_seen, false));
            panel.handle_event(usb_event(reboot_seen, true));
            panel.apply_tool_conflicts(vec!["PhoenixSuit.exe".into()], reboot_seen);
            panel.apply_tool_conflicts(Vec::new(), reboot_seen + Duration::from_secs(1));
            assert_eq!(
                panel.pending_devices[&instance].deadline,
                done_at + super::POST_REBOOT_COOLDOWN
            );
            // Must NOT probe during normal FEL_STABLE_INTERVAL while inside reboot cooldown.
            panel.detect_stable_devices(reboot_seen + super::FEL_STABLE_INTERVAL, cx);
            assert!(panel.native_scan.is_none());
            // Board finishes booting and leaves USB before cooldown expires: no scan, no burn.
            panel.handle_event(usb_event(reboot_seen + Duration::from_secs(4), false));
            assert!(panel.pending_devices.is_empty());
            assert!(panel.fel_devices.is_empty());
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

    #[gpui_kit::test]
    fn preparation_is_indeterminate_and_completed_firmware_shows_ready(cx: &mut TestAppContext) {
        use super::ParsedLine;
        use gpui_kit::component::Root;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("board.img");
        std::fs::write(&path, b"fixture").unwrap();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings,
                crate::flashing::disabled_scanner(),
                false,
                cx,
            )
        });
        let now = Instant::now();
        panel.update(cx, |panel, cx| {
            panel.update_source(super::source::observe(&path), now);
            panel.firmware = Some(path);
            panel.firmware_inspected = true;
            panel.phase = Phase::Burning;
            panel.progress.start_device(1, now);
            cx.notify();
        });
        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("flashing-progress-value").label(),
                Some("准备写入…")
            );
            assert_eq!(window.find("flashing-phase").label(), Some("正在烧录"));
        })
        .unwrap();
        panel.update(cx, |panel, cx| {
            panel.progress.apply_at(
                ParsedLine::DeviceFinished {
                    device: 1,
                    success: true,
                },
                now + Duration::from_secs(1),
            );
            panel.phase = Phase::Ready;
            assert_eq!(panel.phase_hint(), "固件就绪");
            cx.notify();
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("flashing-progress-value").label(), Some("100%"));
            assert_eq!(window.find("flashing-phase").label(), Some("待开始"));
            assert_eq!(window.find("flashing-phase-hint").label(), Some("固件就绪"));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn completed_success_batch_can_export_and_clear_history(cx: &mut TestAppContext) {
        use super::{BurnImage, FlashMode, FlashingCommand, NativeWork, ParsedLine};
        use gpui_kit::component::Root;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size};

        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        cx.update(crate::init);
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("board.img");
        std::fs::write(&path, b"fixture").unwrap();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings.clone(),
                crate::flashing::disabled_scanner(),
                false,
                cx,
            )
        });
        let now = Instant::now();
        panel.update(cx, |panel, cx| {
            panel.update_source(super::source::observe(&path), now);
            panel.firmware = Some(path.clone());
            panel.firmware_inspected = true;
            panel.phase = Phase::Ready;
            panel.begin_attempt(now);
            panel.progress.start_device(1, now);
            panel.progress.apply_at(
                ParsedLine::DeviceFinished {
                    device: 1,
                    success: true,
                },
                now + Duration::from_secs(1),
            );
            panel.finish_burn(
                Some(NativeWork::Burn {
                    revision: panel.source.revision().unwrap().clone(),
                    targets: vec![(
                        shellrs_aw::Port {
                            bus: 0,
                            path: b"port-1".to_vec(),
                        },
                        "board".into(),
                    )],
                    image: BurnImage::Firmware(shellrs_aw::Options::default()),
                    fingerprint: "f".repeat(64),
                    mode: FlashMode::KeepData,
                    numbers: vec![1],
                    retrying: false,
                    require_fel: false,
                }),
                &Ok(()),
                false,
                now + Duration::from_secs(1),
                cx,
            );
            assert_eq!(
                settings.read(cx).settings().flashing_history.records.len(),
                1
            );
            cx.notify();
        });
        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            Root::new(panel.clone(), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("flashing-export-batch-csv").label(),
                Some("导出本批 CSV…")
            );
            assert_eq!(
                window.find("flashing-export-batch-json").label(),
                Some("导出本批 JSON…")
            );
            assert_eq!(
                window.find("flashing-clear-history").label(),
                Some("清空历史记录")
            );
        })
        .unwrap();
        panel.update(cx, |panel, cx| {
            panel.command(FlashingCommand::ClearFlashHistory, cx);
            assert!(
                settings
                    .read(cx)
                    .settings()
                    .flashing_history
                    .records
                    .is_empty()
            );
            assert_eq!(panel.batch_rows.len(), 1);
            cx.notify();
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("flashing-clear-history").is_none());
            assert!(window.try_find("flashing-export-batch-csv").is_some());
            assert!(window.try_find("flashing-export-batch-json").is_some());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn export_freezes_the_completed_batch_without_persistent_history(cx: &mut TestAppContext) {
        use super::{BurnImage, FlashMode, FlashingCommand, NativeWork, ParsedLine};
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("firmware.img");
        std::fs::write(&path, b"fixture").unwrap();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings.clone(),
                crate::flashing::disabled_scanner(),
                false,
                cx,
            )
        });
        panel.update(cx, |panel, cx| {
            panel.command(FlashingCommand::ToggleFlashHistoryRetention, cx);
            panel.command(FlashingCommand::ExportBatchCsv, cx);
        });
        assert!(!cx.did_prompt_for_new_path());
        let now = Instant::now();
        panel.update(cx, |panel, cx| {
            panel.update_source(super::source::observe(&path), now);
            panel.firmware = Some(path);
            panel.phase = Phase::Ready;
            panel.begin_attempt(now);
            panel.progress.start_device(3, now);
            panel.progress.apply_at(
                ParsedLine::DeviceError {
                    device: 3,
                    error: "error, \"board\"".into(),
                },
                now,
            );
            panel.finish_burn(
                Some(NativeWork::Burn {
                    revision: panel.source.revision().unwrap().clone(),
                    targets: vec![(
                        shellrs_aw::Port {
                            bus: 1,
                            path: b"port-3".to_vec(),
                        },
                        "private-instance".into(),
                    )],
                    image: BurnImage::Firmware(shellrs_aw::Options {
                        verify: false,
                        ..Default::default()
                    }),
                    fingerprint: "a".repeat(64),
                    mode: FlashMode::KeepData,
                    numbers: vec![3],
                    retrying: false,
                    require_fel: false,
                }),
                &Err("batch failed".into()),
                false,
                now + Duration::from_secs(2),
                cx,
            );
            panel.command(FlashingCommand::ExportBatchJson, cx);
        });
        assert!(settings.read_with(cx, |store, _| {
            store.settings().flashing_history.records.is_empty()
        }));
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| None);
        cx.run_until_parked();
        let csv = folder.path().join("batch.csv");
        panel.update(cx, |panel, cx| {
            panel.command(FlashingCommand::ExportBatchCsv, cx)
        });
        cx.simulate_new_path_selection(|_| Some(csv.clone()));
        cx.run_until_parked();
        let text = std::fs::read_to_string(csv).unwrap();
        assert!(text.contains("\"error, \"\"board\"\"\""));
        assert!(!text.contains("private-instance"));
        let json = folder.path().join("batch.json");
        panel.update(cx, |panel, cx| {
            panel.command(FlashingCommand::ExportBatchJson, cx);
            panel.begin_attempt(Instant::now());
            assert!(panel.batch_rows.is_empty());
        });
        cx.simulate_new_path_selection(|_| Some(json.clone()));
        cx.run_until_parked();
        let rows: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(json).unwrap()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["device"], 3);
        assert_eq!(rows[0]["verify"], false);
        assert_eq!(rows[0]["outcome"], "failed");
        assert_eq!(rows[0]["duration_ms"], 2000);
        assert_eq!(rows[0]["error"], "error, \"board\"");
    }

    #[gpui_kit::test]
    fn batch_summary_history_and_single_device_retry_merge(cx: &mut TestAppContext) {
        use super::{FlashMode, FlashOutcome, ParsedLine};
        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("board.img");
        std::fs::write(&path, b"firmware").unwrap();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings.clone(),
                crate::flashing::disabled_scanner(),
                false,
                cx,
            )
        });
        let targets: super::super::NativeTargets = ["port-one", "port-two"]
            .into_iter()
            .map(|id| {
                (
                    shellrs_aw::Port {
                        bus: 0,
                        path: id.as_bytes().to_vec(),
                    },
                    id.to_string(),
                )
            })
            .collect();
        let now = Instant::now();
        let work = |revision: super::source::FileStamp, retrying: bool, numbers: Vec<u32>| {
            super::NativeWork::Burn {
                revision,
                targets: if retrying {
                    vec![targets[1].clone()]
                } else {
                    targets.clone()
                },
                image: super::BurnImage::Firmware(shellrs_aw::Options {
                    mode: shellrs_aw::Mode::KeepData,
                    verify: true,
                    post_action: shellrs_aw::PostAction::KeepInFes,
                }),
                fingerprint: "f".repeat(64),
                mode: FlashMode::KeepData,
                numbers,
                retrying,
                require_fel: false,
            }
        };
        panel.update(cx, |panel, cx| {
            panel.update_source(super::source::observe(&path), now);
            panel.firmware = Some(path.clone());
            panel.phase = Phase::Ready;
            panel.firmware_inspected = true;
            panel.begin_attempt(now);
            panel.progress.start_device(1, now);
            panel.progress.start_device(2, now);
            panel.progress.apply_at(
                ParsedLine::DeviceFinished {
                    device: 1,
                    success: true,
                },
                now + Duration::from_secs(1),
            );
            panel.progress.apply_at(
                ParsedLine::DeviceFinished {
                    device: 2,
                    success: false,
                },
                now + Duration::from_secs(2),
            );
            panel.last_duration = Some(Duration::from_secs(2));
            let revision = panel.source.revision().unwrap().clone();
            panel.finish_burn(
                Some(work(revision.clone(), false, vec![1, 2])),
                &Err("port-two: checksum mismatch".into()),
                false,
                now + Duration::from_secs(2),
                cx,
            );
            assert_eq!(panel.session_stats.batches, 1);
            assert_eq!(panel.session_stats.succeeded, 1);
            assert_eq!(panel.session_stats.failed, 1);
            let retry = panel.retry_plan.as_ref().unwrap();
            assert_eq!(retry.failed.keys().copied().collect::<Vec<_>>(), vec![2]);
            assert!(panel.can_retry_device(2));
            assert!(!panel.can_retry_device(1));
            assert_eq!(panel.batch_rows.len(), 2);
            assert_eq!(panel.batch_rows[0].error, None);
            assert_eq!(panel.batch_rows[1].record.outcome, FlashOutcome::Failed);

            panel.begin_attempt(now + Duration::from_secs(3));
            panel.progress.start_device(2, now + Duration::from_secs(3));
            panel.progress.apply_at(
                ParsedLine::DeviceFinished {
                    device: 2,
                    success: false,
                },
                now + Duration::from_secs(4),
            );
            panel.last_duration = Some(Duration::from_secs(1));
            panel.finish_burn(
                Some(work(revision.clone(), true, vec![2])),
                &Err("port-two: still failing".into()),
                false,
                now + Duration::from_secs(4),
                cx,
            );
            assert_eq!(
                panel
                    .retry_plan
                    .as_ref()
                    .unwrap()
                    .failed
                    .keys()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![2]
            );
            panel.begin_attempt(now + Duration::from_secs(5));
            panel.progress.start_device(2, now + Duration::from_secs(5));
            panel.progress.apply_at(
                ParsedLine::DeviceFinished {
                    device: 2,
                    success: true,
                },
                now + Duration::from_secs(6),
            );
            panel.last_duration = Some(Duration::from_secs(1));
            panel.finish_burn(
                Some(work(revision, true, vec![2])),
                &Ok(()),
                false,
                now + Duration::from_secs(6),
                cx,
            );
            assert!(panel.retry_plan.is_none());
            assert_eq!(panel.batch_rows.len(), 1);
            assert_eq!(panel.batch_rows[0].record.device, 2);
            assert_eq!(panel.batch_rows[0].record.outcome, FlashOutcome::Success);
            assert_eq!(panel.session_stats.batches, 3);
            assert_eq!(panel.session_stats.succeeded, 2);
            assert_eq!(panel.session_stats.failed, 2);
        });
        settings.read_with(cx, |store, _| {
            let records = &store.settings().flashing_history.records;
            assert_eq!(records.len(), 4);
            assert_eq!(records[0].outcome, FlashOutcome::Success);
            assert_eq!(records[0].fingerprint, "f".repeat(64));
            assert_eq!(records[1].outcome, FlashOutcome::Failed);
            assert_eq!(records[3].outcome, FlashOutcome::Success);
            assert_eq!(records[3].mode, FlashMode::KeepData);
        });
    }

    #[gpui_kit::test]
    fn retrying_a_device_scans_only_its_original_port_and_number(cx: &mut TestAppContext) {
        use super::FlashMode;
        crate::i18n::isolate_thread();
        crate::i18n::set_locale("zh-CN");
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("board.img");
        std::fs::write(&path, b"not a valid image").unwrap();
        let targets: super::super::NativeTargets = ["first", "second"]
            .into_iter()
            .map(|id| {
                (
                    shellrs_aw::Port {
                        bus: 0,
                        path: id.as_bytes().to_vec(),
                    },
                    id.to_string(),
                )
            })
            .collect();
        let scan_targets: Vec<_> = targets
            .iter()
            .map(|(port, id)| probed(port.clone(), id, shellrs_aw::DeviceMode::Fel))
            .collect();
        let settings = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                settings,
                std::sync::Arc::new(move || Ok(scan_targets.clone())),
                false,
                cx,
            )
        });
        panel.update(cx, |panel, cx| {
            let now = Instant::now();
            panel.update_source(super::source::observe(&path), now);
            panel.firmware = Some(path.clone());
            panel.phase = Phase::Ready;
            panel.firmware_inspected = true;
            panel.retry_plan = Some(super::RetryPlan {
                revision: panel.source.revision().unwrap().clone(),
                fingerprint: "f".repeat(64),
                image: super::BurnImage::Firmware(shellrs_aw::Options {
                    mode: shellrs_aw::Mode::KeepData,
                    verify: true,
                    post_action: shellrs_aw::PostAction::KeepInFes,
                }),
                mode: FlashMode::KeepData,
                failed: std::collections::BTreeMap::from([(2, targets[1].clone())]),
            });
            panel.retry_flash_device(2, cx);
            for _ in 0..200 {
                if panel.poll_native_scan(cx) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let Some(super::NativeWork::Burn {
                targets: selected,
                numbers,
                retrying,
                ..
            }) = &panel.native_work
            else {
                panic!("retry should start a burn");
            };
            assert_eq!(selected, &targets[1..]);
            assert_eq!(numbers, &vec![2]);
            assert!(*retrying);
            panel.stop(cx);
        });
    }

    #[gpui_kit::test]
    fn external_tool_conflict_enters_standby_and_auto_recovers_on_exit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.img");
        std::fs::write(&path, b"firmware").unwrap();
        let store = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                store.clone(),
                super::super::disabled_scanner(),
                false,
                cx,
            )
        });
        panel.update(cx, |panel, cx| {
            let now = Instant::now();
            panel.update_source(super::source::observe(&path), now);
            panel.firmware = Some(path.clone());
            panel.phase = Phase::Ready;
            panel.firmware_inspected = true;
            panel.fel_devices.insert("USB\\VID_1F3A&PID_EFE8\\1".into());
            assert!(panel.can_manual_native_flash());

            assert!(panel.apply_tool_conflicts(vec!["PhoenixSuit.exe".into()], now));
            assert!(panel.tool_conflict_active());
            assert!(!panel.can_manual_native_flash());
            assert!(!panel.begin_auto_native_burn(cx));

            panel.toggle_ignore_tool_conflict();
            assert!(!panel.tool_conflict_active());
            assert!(panel.can_manual_native_flash());

            assert!(panel.apply_tool_conflicts(Vec::new(), now + Duration::from_secs(2)));
            assert!(!panel.tool_conflict_active());
            assert!(!panel.ignore_tool_conflict);
            assert!(panel.can_manual_native_flash());
        });
    }

    #[gpui_kit::test]
    fn sound_on_complete_setting_toggles_and_persists(cx: &mut TestAppContext) {
        let store = cx.new(|_| crate::settings::SettingsStore::in_memory());
        let panel = cx.new(|cx| {
            FlashingPanel::new_with_scanner(
                cx.focus_handle(),
                store.clone(),
                super::super::disabled_scanner(),
                false,
                cx,
            )
        });
        panel.update(cx, |panel, cx| {
            assert!(panel.sound_on_complete);
            panel.command(super::FlashingCommand::ToggleSoundOnComplete, cx);
            assert!(!panel.sound_on_complete);
        });
        assert_eq!(
            store.read_with(cx, |s, _| s.settings().flashing_sound_on_complete),
            Some(false)
        );
    }

    #[test]
    fn write_archived_log_creates_directory_and_persists_content() {
        let dir = tempfile::tempdir().unwrap();
        let logs_dir = dir.path().join("logs").join("flashing");
        let saved = super::write_archived_log(&logs_dir, "aw-test.log", "line1\nline2\n").unwrap();
        assert_eq!(saved, logs_dir.join("aw-test.log"));
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "line1\nline2\n");
    }
}
