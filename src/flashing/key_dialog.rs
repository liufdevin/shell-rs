//! Dialog for inspecting and writing Allwinner eMMC Secure Storage (`szbaijie_key`)
//! across ADB, Serial, and SSH targets.
//!
//! Reading/probing requires no password; writing requires verifying the operation
//! password once per application session.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputContentType, InputEvent, InputState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use zeroize::{Zeroize as _, Zeroizing};

use super::key_store::{
    COMMON_PLATFORMS, KeyChannel, KeyProbeReport, KeyStatus, KeyTarget, PlatformOrigin,
    SERIAL_BAUD_RATES, SerialHostHint, SharedKeyService, SshHostCandidate, TargetSpec,
    is_write_unlocked, valid_manual_key, verify_and_unlock_write,
};
use crate::app::CatalogIcon;
use crate::i18n::t;
use shellrs_aw::secure_storage::{AUTH_KEY_LEN, MAX_STORE_LEN, normalize_platform};

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteMode {
    AutoFetch,
    Manual,
}

enum ReviewError {
    DeviceChanged,
    FetchFailed,
}

#[derive(Clone)]
enum StatusBanner {
    Info(SharedString),
    Success(SharedString),
    Error(SharedString),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ReadState {
    Present,
    Protected,
    Invalid,
    Absent,
    Unsupported,
    Unavailable,
    Failed,
}

impl ReadState {
    fn from_report(report: &KeyProbeReport) -> Self {
        if !report.is_allwinner {
            return Self::Unsupported;
        }
        match &report.key_status {
            KeyStatus::Present {
                write_protected: true,
                ..
            } => Self::Protected,
            KeyStatus::Present { .. } => Self::Present,
            KeyStatus::Invalid { .. } => Self::Invalid,
            KeyStatus::Absent => Self::Absent,
            KeyStatus::Unavailable(_) => Self::Unavailable,
        }
    }

    fn label(self) -> SharedString {
        match self {
            Self::Present => t!("flash_keys.present"),
            Self::Protected => t!("flash_keys.protected"),
            Self::Invalid => t!("flash_keys.invalid"),
            Self::Absent => t!("flash_keys.absent"),
            Self::Unsupported => t!("flashing.key.badge_non_allwinner"),
            Self::Unavailable => t!("flashing.key.result_unavailable"),
            Self::Failed => t!("flash_keys.failed"),
        }
    }
}

// Only per-dialog opaque aliases and closed sets of results enter history.
// No target names, UIDs, key fingerprints, transport errors or free text.
#[derive(Debug)]
struct KeyRecord {
    at: chrono::DateTime<chrono::Local>,
    channel: KeyChannel,
    alias: u32,
    operation: KeyOperation,
}

#[derive(Debug)]
enum KeyOperation {
    Read(ReadState),
    Batch(ReadState),
    Unchanged,
    Rejected,
    Written,
    WriteFailed,
    Cancelled,
}

impl KeyOperation {
    fn label(&self) -> SharedString {
        match self {
            Self::Read(state) => t!("flash_keys.read_record", result = state.label()),
            Self::Batch(state) => t!("flash_keys.batch_record", result = state.label()),
            Self::Unchanged => t!("flash_keys.unchanged"),
            Self::Rejected => t!("flash_keys.rejected"),
            Self::Written => t!("flash_keys.written"),
            Self::WriteFailed => t!("flash_keys.failed_write"),
            Self::Cancelled => t!("flash_keys.cancelled"),
        }
    }
}

#[derive(Default)]
struct Batch {
    selected: HashSet<String>,
    results: HashMap<String, ReadState>,
    running: bool,
    stopping: bool,
}

// Fingerprints only support detecting cross-device reuse within this dialog.
// An unknown offline key cannot be authenticated by inspecting its text.
#[derive(Default)]
struct KeyBindings {
    salt: RandomState,
    owners: HashMap<u64, HashSet<u64>>,
}

impl KeyBindings {
    fn fingerprint(salt: &RandomState, report: &KeyProbeReport) -> Option<(u64, u64)> {
        let KeyStatus::Present { key, .. } = &report.key_status else {
            return None;
        };
        let uid = report.bound_uid()?;
        Some((
            salt.hash_one(key.trim()),
            salt.hash_one(uid.to_ascii_lowercase()),
        ))
    }

    fn observe(&mut self, fingerprint: Option<(u64, u64)>) {
        if let Some((key, owner)) = fingerprint {
            self.owners.entry(key).or_default().insert(owner);
        }
    }

    fn alias(&self, id: &str) -> u32 {
        self.salt.hash_one(("target", id)) as u32
    }

    fn conflicts(&self, key: &str, uid: &str) -> bool {
        self.owners
            .get(&self.salt.hash_one(key.trim()))
            .is_some_and(|owners| {
                owners.len() != 1 || !owners.contains(&self.salt.hash_one(uid.to_ascii_lowercase()))
            })
    }
}

struct KeyManagerView {
    service: SharedKeyService,
    ssh_hosts: Vec<SshHostCandidate>,
    serial_hints: Vec<SerialHostHint>,

    channel: KeyChannel,
    targets: Vec<KeyTarget>,
    selected_target_id: Option<String>,
    serial_baud: u32,
    discovering: bool,
    discover_error: Option<SharedString>,

    batch: Batch,
    history: VecDeque<KeyRecord>,
    history_open: bool,
    bindings: KeyBindings,
    probing: bool,
    report: Option<KeyProbeReport>,
    report_target: Option<KeyTarget>,
    reveal_full_key: bool,

    write_unlocked: bool,
    password_input: Entity<InputState>,
    password_error: Option<SharedString>,

    write_mode: WriteMode,
    platform_input: Entity<InputState>,
    platform_origin: Option<PlatformOrigin>,
    last_auto_platform: Option<String>,
    manual_key_input: Entity<InputState>,
    writing: bool,
    status: Option<StatusBanner>,

    _subscriptions: Vec<Subscription>,
}

/// Open the Allwinner device key management dialog.
pub fn open_key_manager_dialog(
    service: SharedKeyService,
    ssh_hosts: Vec<SshHostCandidate>,
    serial_hints: Vec<SerialHostHint>,
    window: &mut Window,
    cx: &mut App,
) {
    if window.has_active_dialog(cx) {
        return;
    }
    let view = cx.new(|cx| KeyManagerView::new(service, ssh_hosts, serial_hints, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(t!("flashing.key.title"))
            .width(px(580.))
            .child(view.clone())
            .footer(
                Button::new("flashing-key-close")
                    .outline()
                    .label(t!("flashing.key.close"))
                    .on_click(|_, window, cx| {
                        window.close_dialog(cx);
                    }),
            )
    });
}

impl KeyManagerView {
    fn new(
        service: SharedKeyService,
        ssh_hosts: Vec<SshHostCandidate>,
        serial_hints: Vec<SerialHostHint>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("flashing.key.password_placeholder"))
        });
        let platform_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("flashing.key.platform_placeholder"))
        });
        let manual_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("flashing.key.manual_placeholder"))
        });

        let pw_sub = cx.subscribe_in(&password_input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.unlock_write(window, cx);
            }
        });
        let platform_sub = cx.subscribe(&platform_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                let current = input.read(cx).value().trim().to_ascii_lowercase();
                if this.last_auto_platform.as_deref() != Some(current.as_str()) {
                    this.platform_origin = None;
                }
                cx.notify();
            }
        });

        let manual_sub = cx.subscribe(&manual_key_input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let mut this = Self {
            service,
            ssh_hosts,
            serial_hints,
            channel: KeyChannel::Adb,
            targets: Vec::new(),
            selected_target_id: None,
            serial_baud: 115_200,
            discovering: false,
            discover_error: None,
            batch: Batch::default(),
            history: VecDeque::new(),
            history_open: false,
            bindings: KeyBindings::default(),
            probing: false,
            report: None,
            report_target: None,
            reveal_full_key: false,
            write_unlocked: is_write_unlocked(),
            password_input,
            password_error: None,
            write_mode: WriteMode::AutoFetch,
            platform_input,
            platform_origin: None,
            last_auto_platform: None,
            manual_key_input,
            writing: false,
            status: None,
            _subscriptions: vec![pw_sub, platform_sub, manual_sub],
        };
        this.refresh_targets(window, cx);
        this
    }

    fn is_busy(&self) -> bool {
        self.discovering || self.probing || self.writing || self.batch.running
    }

    fn record(&mut self, target: &KeyTarget, operation: KeyOperation) {
        self.history.push_front(KeyRecord {
            at: chrono::Local::now(),
            channel: target.channel,
            alias: self.bindings.alias(&target.id),
            operation,
        });
        self.history.truncate(50);
    }

    fn reset_report(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.report = None;
        self.report_target = None;
        self.reveal_full_key = false;
        self.status = None;
        self.platform_origin = None;
        self.last_auto_platform = None;
        self.platform_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.manual_key_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn selected_target(&self) -> Option<KeyTarget> {
        let id = self.selected_target_id.as_deref()?;
        let mut target = self.targets.iter().find(|t| t.id == id)?.clone();
        if let TargetSpec::Serial { baud, .. } = &mut target.spec {
            *baud = self.serial_baud;
        }
        Some(target)
    }

    fn select_channel(&mut self, channel: KeyChannel, window: &mut Window, cx: &mut Context<Self>) {
        if self.channel == channel || self.is_busy() {
            return;
        }
        self.channel = channel;
        self.targets.clear();
        self.selected_target_id = None;
        self.refresh_targets(window, cx);
    }

    fn refresh_targets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.discovering = true;
        self.discover_error = None;
        self.reset_report(window, cx);
        self.batch = Batch::default();
        cx.notify();

        let service = self.service.clone();
        let channel = self.channel;
        let ssh_hosts = self.ssh_hosts.clone();
        let serial_hints = self.serial_hints.clone();
        let previous_id = self.selected_target_id.clone();

        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(
                    async move { service.discover(channel, &ssh_hosts, &serial_hints) },
                )
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.discovering = false;
                if this.channel != channel {
                    return;
                }
                match result {
                    Ok(targets) => {
                        let next_selected = previous_id
                            .filter(|id| targets.iter().any(|t| &t.id == id))
                            .or_else(|| {
                                // Prefer an Allwinner device when multiple ADB devices exist.
                                targets
                                    .iter()
                                    .find(|t| t.allwinner_hint == Some(true))
                                    .or_else(|| targets.first())
                                    .map(|t| t.id.clone())
                            });
                        if let Some(selected_id) = &next_selected
                            && let Some(TargetSpec::Serial { baud, .. }) = targets
                                .iter()
                                .find(|t| &t.id == selected_id)
                                .map(|t| &t.spec)
                        {
                            this.serial_baud = *baud;
                        }
                        this.targets = targets;
                        this.selected_target_id = next_selected;
                        this.discover_error = None;
                    }
                    Err(_) => {
                        this.targets.clear();
                        this.selected_target_id = None;
                        this.discover_error = Some(t!("flash_keys.discovery_failed"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn probe_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(target) = self.selected_target() else {
            self.status = Some(StatusBanner::Error(t!("flashing.key.no_target_selected")));
            cx.notify();
            return;
        };
        self.probing = true;
        self.reset_report(window, cx);
        self.batch.results.remove(&target.id);
        self.status = Some(StatusBanner::Info(t!("flashing.key.probing")));
        cx.notify();

        let service = self.service.clone();
        let probe_target = target.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.probe(&probe_target) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.probing = false;
                if !this
                    .selected_target()
                    .as_ref()
                    .is_some_and(|current| targets_match(current, &target))
                {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(report) => {
                        this.bindings
                            .observe(KeyBindings::fingerprint(&this.bindings.salt, &report));
                        this.record(&target, KeyOperation::Read(ReadState::from_report(&report)));
                        match report.suggested_platform() {
                            Some((suggested, origin)) => {
                                this.last_auto_platform = Some(suggested.clone());
                                this.platform_origin = Some(origin);
                                this.platform_input.update(cx, |input, cx| {
                                    input.set_value(suggested, window, cx);
                                });
                            }
                            None => {
                                this.last_auto_platform = None;
                                this.platform_origin = None;
                                this.platform_input.update(cx, |input, cx| {
                                    input.set_value("", window, cx);
                                });
                            }
                        }
                        this.status = None;
                        this.report = Some(report);
                        this.report_target = Some(target);
                    }
                    Err(_) => {
                        this.record(&target, KeyOperation::Read(ReadState::Failed));
                        this.status = Some(StatusBanner::Error(t!("flash_keys.read_failed")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn probe_batch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() || self.batch.selected.is_empty() {
            return;
        }
        let targets: Vec<_> = self
            .targets
            .iter()
            .filter(|target| self.batch.selected.contains(&target.id))
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }
        self.reset_report(window, cx);
        self.batch.results.clear();
        self.batch.running = true;
        self.batch.stopping = false;
        cx.notify();
        let service = self.service.clone();
        let salt = self.bindings.salt.clone();
        cx.spawn_in(window, async move |this, cx| {
            let total = targets.len();
            for (ix, target) in targets.into_iter().enumerate() {
                let service = service.clone();
                let salt = salt.clone();
                let (target, state, fingerprint) = cx
                    .background_spawn(async move {
                        // No raw keys or transport diagnostics cross into the batch UI.
                        match service.probe(&target) {
                            Ok(report) => (
                                target,
                                ReadState::from_report(&report),
                                KeyBindings::fingerprint(&salt, &report),
                            ),
                            Err(_) => (target, ReadState::Failed, None),
                        }
                    })
                    .await;
                let keep_going = this
                    .update_in(cx, |this, _, cx| {
                        this.bindings.observe(fingerprint);
                        this.record(&target, KeyOperation::Batch(state));
                        this.batch.results.insert(target.id, state);
                        this.batch.running = !this.batch.stopping && ix + 1 < total;
                        cx.notify();
                        this.batch.running
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn unlock_write(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entered = Zeroizing::new(self.password_input.read(cx).value().to_string());
        if entered.is_empty() {
            self.password_error = Some(t!("flashing.key.password_empty"));
            cx.notify();
            return;
        }
        if verify_and_unlock_write(&entered) {
            self.write_unlocked = true;
            self.password_error = None;
            self.password_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.set_masked(true, window, cx);
            });
            self.status = Some(StatusBanner::Success(t!("flashing.key.unlock_success")));
        } else {
            self.password_error = Some(t!("flashing.key.password_wrong"));
            self.password_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.set_masked(true, window, cx);
            });
        }
        cx.notify();
    }

    fn write_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        if !self.write_unlocked || !is_write_unlocked() {
            self.write_unlocked = false;
            self.password_error = Some(t!("flashing.key.unlock_required"));
            cx.notify();
            return;
        }
        let Some(target) = self.selected_target() else {
            self.status = Some(StatusBanner::Error(t!("flashing.key.no_target_selected")));
            cx.notify();
            return;
        };
        let Some(report) = &self.report else {
            self.status = Some(StatusBanner::Error(t!("flashing.key.probe_first")));
            cx.notify();
            return;
        };
        if !self
            .report_target
            .as_ref()
            .is_some_and(|probed| targets_match(probed, &target))
        {
            self.report = None;
            self.report_target = None;
            self.status = Some(StatusBanner::Error(t!("flashing.key.probe_first")));
            cx.notify();
            return;
        }
        let Some(uid) = report.bound_uid().filter(|_| report.can_write()) else {
            self.status = Some(StatusBanner::Error(t!("flash_keys.changed")));
            cx.notify();
            return;
        };
        let platform = normalize_platform(self.platform_input.read(cx).value().trim());
        let manual = match self.write_mode {
            WriteMode::AutoFetch if platform.is_none() => {
                self.status = Some(StatusBanner::Error(t!("flashing.key.platform_invalid")));
                cx.notify();
                return;
            }
            WriteMode::AutoFetch => None,
            WriteMode::Manual => {
                let key = Zeroizing::new(self.manual_key_input.read(cx).value().trim().to_owned());
                if !valid_manual_key(&key) {
                    self.status = Some(StatusBanner::Error(t!(
                        "flash_keys.invalid_manual",
                        max = MAX_STORE_LEN
                    )));
                    cx.notify();
                    return;
                }
                Some(key)
            }
        };
        let uid = uid.to_owned();
        let expected = report.clone();
        let service = self.service.clone();
        self.writing = true;
        self.reveal_full_key = false;
        self.status = Some(StatusBanner::Info(t!("flash_keys.comparing")));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let checked_target = target.clone();
            let candidate = cx
                .background_spawn(async move {
                    let current = service.probe(&checked_target).ok();
                    if !current
                        .as_ref()
                        .is_some_and(|current| expected.matches_snapshot(current))
                    {
                        return Err(ReviewError::DeviceChanged);
                    }
                    if let Some(key) = manual {
                        return Ok(key);
                    }
                    let key = service
                        .fetch_key(platform.as_deref().unwrap_or_default(), &uid)
                        .map(Zeroizing::new)
                        .map_err(|_| ReviewError::FetchFailed)?;
                    if key.len() != AUTH_KEY_LEN || !key.bytes().all(|b| b.is_ascii_graphic()) {
                        return Err(ReviewError::FetchFailed);
                    }
                    Ok(key)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.writing = false;
                this.status = None;
                match candidate {
                    Err(ReviewError::DeviceChanged) => {
                        this.reset_report(window, cx);
                        this.record(&target, KeyOperation::Rejected);
                        this.status = Some(StatusBanner::Error(t!("flash_keys.changed")));
                    }
                    Err(ReviewError::FetchFailed) => {
                        // Keep the verified device selection for an offline retry.
                        this.record(&target, KeyOperation::Rejected);
                        this.status = Some(StatusBanner::Error(t!("flash_keys.fetch_failed")));
                    }
                    Ok(key) => this.review_write(target, key, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn review_write(
        &mut self,
        target: KeyTarget,
        key: Zeroizing<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(report) = self.report.as_ref() else {
            return;
        };
        let Some(uid) = report.bound_uid() else {
            return;
        };
        if self.bindings.conflicts(&key, uid) {
            self.record(&target, KeyOperation::Rejected);
            self.status = Some(StatusBanner::Error(t!("flash_keys.conflict")));
            return;
        }
        let old = match &report.key_status {
            KeyStatus::Present { key: stored, .. } if stored == key.as_str() => {
                self.record(&target, KeyOperation::Unchanged);
                self.status = Some(StatusBanner::Success(t!("flash_keys.unchanged")));
                return;
            }
            KeyStatus::Present { key: stored, .. } => t!("flash_keys.bytes", len = stored.len()),
            KeyStatus::Invalid { .. } => t!("flash_keys.invalid"),
            KeyStatus::Absent => t!("flash_keys.absent"),
            KeyStatus::Unavailable(_) => return,
        };
        let overwrite = matches!(report.key_status, KeyStatus::Present { .. });
        let source = match self.write_mode {
            WriteMode::AutoFetch => t!(
                "flash_keys.online",
                platform = self.platform_input.read(cx).value().trim()
            ),
            WriteMode::Manual => t!("flash_keys.offline"),
        };
        let description = t!(
            "flash_keys.diff",
            uid = &uid[uid.len() - 6..],
            old = old,
            len = key.len(),
            source = source
        );
        let (title, verb) = if overwrite {
            (
                t!(
                    "flashing.key.overwrite_title",
                    target = target.label.clone()
                ),
                t!("flashing.key.overwrite_action"),
            )
        } else {
            (
                t!("flash_keys.create_title", target = target.label.clone()),
                t!("flashing.key.write_action"),
            )
        };
        let view = cx.entity();
        let cancel_view = view.clone();
        let cancelled = target.clone();
        let expected = report.clone();
        crate::shared::confirm_danger_with_cancel(
            title,
            Some(description),
            verb,
            std::rc::Rc::new(move |window, cx| {
                view.update(cx, |view, cx| {
                    if view.is_busy()
                        || !is_write_unlocked()
                        || view.report.as_ref() != Some(&expected)
                        || !view
                            .selected_target()
                            .is_some_and(|current| targets_match(&current, &target))
                    {
                        view.status = Some(StatusBanner::Error(t!("flash_keys.changed")));
                        cx.notify();
                        return;
                    }
                    view.perform_write(target.clone(), expected.clone(), key.clone(), window, cx)
                });
            }),
            std::rc::Rc::new(move |_, cx| {
                cancel_view.update(cx, |view, cx| {
                    view.record(&cancelled, KeyOperation::Cancelled);
                    cx.notify();
                });
            }),
            window,
            cx,
        );
    }

    fn perform_write(
        &mut self,
        target: KeyTarget,
        expected: KeyProbeReport,
        key: Zeroizing<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.writing = true;
        self.status = Some(StatusBanner::Info(t!("flashing.key.writing")));
        self.manual_key_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();

        let service = self.service.clone();
        let write_target = target.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move {
                let mut done = service.write_checked(&write_target, &expected, &key).ok()?;
                let matches = expected.same_device(&done.report)
                    && done.written_key == key.as_str()
                    && matches!(&done.report.key_status, KeyStatus::Present {key: stored, ..} if stored == key.as_str());
                done.written_key.zeroize();
                matches.then_some((done.report, key.len()))
            }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.writing = false;
                match result {
                    Some((report, len)) => {
                        this.bindings.observe(KeyBindings::fingerprint(&this.bindings.salt, &report));
                        this.record(&target, KeyOperation::Written);
                        this.report = Some(report);
                        this.report_target = Some(target);
                        this.status = Some(StatusBanner::Success(t!("flashing.key.write_success", len = len)));
                    }
                    None => {
                        this.reset_report(window, cx);
                        this.record(&target, KeyOperation::WriteFailed);
                        this.status = Some(StatusBanner::Error(t!("flash_keys.write_failed")));
                    }
                }
                cx.notify();
            });
        }).detach();
    }

    fn channel_button(
        &self,
        id: &'static str,
        channel: KeyChannel,
        label: SharedString,
        icon: CatalogIcon,
        cx: &mut Context<Self>,
    ) -> Button {
        let active = self.channel == channel;
        let btn = Button::new(id)
            .small()
            .icon(icon)
            .label(label)
            .disabled(self.is_busy())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_channel(channel, window, cx);
            }));
        if active { btn.primary() } else { btn.outline() }
    }

    fn render_history(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_1()
            .id("flashing-key-history")
            .test_support()
            .child(
                h_flex().child(
                    Button::new("flashing-key-toggle-history")
                        .small()
                        .ghost()
                        .label(if self.history_open {
                            t!("flash_keys.hide_history")
                        } else {
                            t!("flash_keys.history", count = self.history.len())
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.history_open = !this.history_open;
                            cx.notify();
                        })),
                ),
            )
            .when(self.history_open, |col| {
                col.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("flash_keys.history_hint")),
                )
                .children(self.history.iter().map(|entry| {
                    let channel = match entry.channel {
                        KeyChannel::Adb => t!("flashing.key.channel_adb"),
                        KeyChannel::Serial => t!("flashing.key.channel_serial"),
                        KeyChannel::Ssh => t!("flashing.key.channel_ssh"),
                    };
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(div().text_color(cx.theme().muted_foreground).child(format!(
                            "{} · {} #{:08X}",
                            entry.at.format("%H:%M:%S"),
                            channel,
                            entry.alias
                        )))
                        .child(entry.operation.label())
                }))
            })
    }

    fn render_target_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let selected_id = self.selected_target_id.clone();

        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(self.channel_button(
                                "flashing-key-channel-adb",
                                KeyChannel::Adb,
                                t!("flashing.key.channel_adb"),
                                CatalogIcon::Smartphone,
                                cx,
                            ))
                            .child(self.channel_button(
                                "flashing-key-channel-serial",
                                KeyChannel::Serial,
                                t!("flashing.key.channel_serial"),
                                CatalogIcon::Terminal,
                                cx,
                            ))
                            .child(self.channel_button(
                                "flashing-key-channel-ssh",
                                KeyChannel::Ssh,
                                t!("flashing.key.channel_ssh"),
                                CatalogIcon::Server,
                                cx,
                            )),
                    )
                    .child(
                        Button::new("flashing-key-refresh")
                            .small()
                            .outline()
                            .icon(CatalogIcon::RefreshCw)
                            .label(t!("flashing.key.refresh"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_targets(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().group_box)
                    .p_1p5()
                    .max_h(rems(9.5))
                    .overflow_y_scrollbar()
                    .child(if self.discovering {
                        div()
                            .px_2()
                            .py_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t!("flashing.key.discovering"))
                            .into_any_element()
                    } else if let Some(error) = &self.discover_error {
                        div()
                            .px_2()
                            .py_2()
                            .text_xs()
                            .text_color(cx.theme().danger)
                            .child(error.clone())
                            .into_any_element()
                    } else if self.targets.is_empty() {
                        div()
                            .px_2()
                            .py_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(match self.channel {
                                KeyChannel::Adb => t!("flashing.key.empty_adb"),
                                KeyChannel::Serial => t!("flashing.key.empty_serial"),
                                KeyChannel::Ssh => t!("flashing.key.empty_ssh"),
                            })
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1()
                            .children(self.targets.iter().map(|target| {
                                let is_selected =
                                    selected_id.as_deref() == Some(target.id.as_str());
                                let target_id = target.id.clone();
                                let serial_default_baud = match target.spec {
                                    TargetSpec::Serial { baud, .. } => Some(baud),
                                    _ => None,
                                };
                                let badge = match target.allwinner_hint {
                                    Some(true) => Some((
                                        t!("flashing.key.badge_allwinner"),
                                        cx.theme().success,
                                    )),
                                    Some(false) => Some((
                                        t!("flashing.key.badge_non_allwinner"),
                                        cx.theme().warning,
                                    )),
                                    None => None,
                                };
                                let batch_id = target.id.clone();
                                let result = self.batch.results.get(&target.id).copied();
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Checkbox::new(SharedString::from(format!(
                                            "flashing-key-select-{}",
                                            target.id
                                        )))
                                        .small()
                                        .accessibility_label(t!(
                                            "flash_keys.select",
                                            target = target.label.clone()
                                        ))
                                        .checked(self.batch.selected.contains(&target.id))
                                        .disabled(busy)
                                        .on_change(
                                            cx.listener(move |this, checked: &bool, _, cx| {
                                                if *checked {
                                                    this.batch.selected.insert(batch_id.clone());
                                                } else {
                                                    this.batch.selected.remove(&batch_id);
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .child(
                                        h_flex()
                                            .id(SharedString::from(format!(
                                                "flashing-key-target-{}",
                                                target.id
                                            )))
                                            .test_support()
                                            .min_w_0()
                                            .flex_1()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .px_2()
                                            .py_1p5()
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(if is_selected {
                                                cx.theme().primary
                                            } else {
                                                cx.theme().transparent
                                            })
                                            .bg(if is_selected {
                                                cx.theme().accent
                                            } else {
                                                cx.theme().transparent
                                            })
                                            .when(!busy, |row| {
                                                row.on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        if this.selected_target_id.as_deref()
                                                            != Some(target_id.as_str())
                                                        {
                                                            this.selected_target_id =
                                                                Some(target_id.clone());
                                                            if let Some(baud) = serial_default_baud
                                                            {
                                                                this.serial_baud = baud;
                                                            }
                                                            this.reset_report(window, cx);
                                                            cx.notify();
                                                        }
                                                    },
                                                ))
                                            })
                                            .child(
                                                v_flex()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_medium()
                                                            .truncate()
                                                            .text_color(cx.theme().foreground)
                                                            .child(target.label.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .truncate()
                                                            .text_color(cx.theme().muted_foreground)
                                                            .child(target.detail.clone()),
                                                    ),
                                            )
                                            .when(self.history_open, |row| {
                                                row.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(format!(
                                                            "#{:08X}",
                                                            self.bindings.alias(&target.id)
                                                        )),
                                                )
                                            })
                                            .when_some(result, |row, state| {
                                                row.child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "flashing-key-batch-result-{}",
                                                            target.id
                                                        )))
                                                        .test_support()
                                                        .text_xs()
                                                        .child(state.label()),
                                                )
                                            })
                                            .when_some(
                                                badge.filter(|_| result.is_none()),
                                                |row, (label, color)| {
                                                    row.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px_1p5()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .border_1()
                                                            .border_color(color)
                                                            .text_xs()
                                                            .text_color(color)
                                                            .child(label),
                                                    )
                                                },
                                            ),
                                    )
                            }))
                            .into_any_element()
                    }),
            )
            .when(self.channel == KeyChannel::Serial, |section| {
                section.child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .flex_wrap()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t!("flashing.key.baud_label")),
                        )
                        .children(SERIAL_BAUD_RATES.iter().map(|&baud| {
                            let active = self.serial_baud == baud;
                            let btn = Button::new(("flashing-key-baud", baud as usize))
                                .xsmall()
                                .label(baud.to_string())
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.serial_baud != baud {
                                        this.serial_baud = baud;
                                        if let Some(target) = this.targets.iter_mut().find(|t| {
                                            Some(&t.id) == this.selected_target_id.as_ref()
                                        }) && let TargetSpec::Serial { baud: saved, .. } =
                                            &mut target.spec
                                        {
                                            *saved = baud;
                                            target.detail =
                                                t!("flash_keys.baud", baud = baud).to_string();
                                            this.batch.results.remove(&target.id);
                                        }
                                        this.reset_report(window, cx);
                                    }
                                    cx.notify();
                                }));
                            if active { btn.primary() } else { btn.outline() }
                        })),
                )
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        if self.targets.len() > 1 || !self.batch.selected.is_empty() {
                            h_flex()
                                .gap_1p5()
                                .child(
                                    Button::new("flashing-key-select-all")
                                        .small()
                                        .ghost()
                                        .label(if self.batch.selected.len() == self.targets.len() {
                                            t!("flash_keys.clear")
                                        } else {
                                            t!("flash_keys.all")
                                        })
                                        .disabled(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.batch.selected.len() == this.targets.len() {
                                                this.batch.selected.clear();
                                            } else {
                                                this.batch.selected = this
                                                    .targets
                                                    .iter()
                                                    .map(|target| target.id.clone())
                                                    .collect();
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("flashing-key-batch")
                                        .small()
                                        .outline()
                                        .label(if self.batch.running {
                                            t!(
                                                "flash_keys.progress",
                                                done = self.batch.results.len(),
                                                total = self.batch.selected.len()
                                            )
                                        } else {
                                            t!(
                                                "flash_keys.batch",
                                                count = self.batch.selected.len()
                                            )
                                        })
                                        .disabled(busy || self.batch.selected.is_empty())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.probe_batch(window, cx)
                                        })),
                                )
                                .when(self.batch.running, |row| {
                                    row.child(
                                        Button::new("flashing-key-stop")
                                            .small()
                                            .ghost()
                                            .label(t!("flash_keys.stop"))
                                            .disabled(self.batch.stopping)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.batch.stopping = true;
                                                cx.notify();
                                            })),
                                    )
                                })
                                .into_any_element()
                        } else {
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t!("flashing.key.read_no_auth_hint"))
                                .into_any_element()
                        },
                    )
                    .child(
                        Button::new("flashing-key-probe")
                            .small()
                            .primary()
                            .icon(CatalogIcon::FileSearch)
                            .label(if self.probing {
                                t!("flashing.key.probing_short")
                            } else {
                                t!("flashing.key.probe")
                            })
                            .disabled(busy || self.selected_target_id.is_none())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.probe_selected(window, cx);
                            })),
                    ),
            )
    }

    fn render_report_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(report) = &self.report else {
            return div()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().group_box)
                .px_3()
                .py_2p5()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(if self.batch.running {
                    t!(
                        "flash_keys.progress",
                        done = self.batch.results.len(),
                        total = self.batch.selected.len()
                    )
                } else if !self.batch.results.is_empty() {
                    let present = self
                        .batch
                        .results
                        .values()
                        .filter(|state| matches!(state, ReadState::Present | ReadState::Protected))
                        .count();
                    let absent = self
                        .batch
                        .results
                        .values()
                        .filter(|state| matches!(state, ReadState::Absent | ReadState::Invalid))
                        .count();
                    t!(
                        "flash_keys.summary",
                        present = present,
                        absent = absent,
                        other = self.batch.results.len() - present - absent
                    )
                } else {
                    t!("flashing.key.probe_empty_hint")
                })
                .into_any_element();
        };

        let (icon, headline, accent) = if !report.is_allwinner {
            (
                CatalogIcon::ShieldAlert,
                t!("flashing.key.result_non_allwinner"),
                cx.theme().danger,
            )
        } else {
            match &report.key_status {
                KeyStatus::Present {
                    write_protected: true,
                    ..
                } => (
                    CatalogIcon::ShieldCheck,
                    t!("flashing.key.result_present_protected"),
                    cx.theme().success,
                ),
                KeyStatus::Present { .. } => (
                    CatalogIcon::ShieldCheck,
                    t!("flashing.key.result_present"),
                    cx.theme().success,
                ),
                KeyStatus::Invalid { .. } => (
                    CatalogIcon::CircleAlert,
                    t!("flashing.key.result_invalid"),
                    cx.theme().warning,
                ),
                KeyStatus::Absent => (
                    CatalogIcon::CircleAlert,
                    t!("flashing.key.result_absent"),
                    cx.theme().warning,
                ),
                KeyStatus::Unavailable(_) => (
                    CatalogIcon::CircleAlert,
                    t!("flashing.key.result_unavailable"),
                    cx.theme().danger,
                ),
            }
        };

        let platform_text = match (
            report.sys_info.platform_raw.as_deref(),
            report.sys_info.platform_normalized.as_deref(),
        ) {
            (Some(raw), Some(norm)) if !raw.eq_ignore_ascii_case(norm) => format!("{raw} ({norm})"),
            (Some(raw), _) => raw.to_owned(),
            (None, _) => report
                .board_platform
                .clone()
                .or_else(|| report.hardware.clone())
                .unwrap_or_else(|| "—".into()),
        };

        let emmc_text = match (&report.emmc_device, report.emmc_layout_ok) {
            (Some(dev), true) => t!("flash_keys.layout_ok", device = dev).to_string(),
            (Some(dev), false) => t!("flash_keys.layout_unknown", device = dev).to_string(),
            (None, _) => t!("flash_keys.no_disk").to_string(),
        };

        let key_detail = match &report.key_status {
            KeyStatus::Present {
                key,
                slot_index,
                write_protected,
            } => {
                let display = if self.reveal_full_key {
                    key.clone()
                } else {
                    t!("flash_keys.masked", len = key.len()).to_string()
                };

                Some(
                    v_flex()
                        .gap_1()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(if *write_protected {
                                            t!("flash_keys.slot_protected", slot = slot_index)
                                        } else {
                                            t!("flash_keys.slot", slot = slot_index)
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            Button::new("flashing-key-reveal")
                                                .xsmall()
                                                .ghost()
                                                .icon(if self.reveal_full_key {
                                                    CatalogIcon::EyeOff
                                                } else {
                                                    CatalogIcon::Eye
                                                })
                                                .label(if self.reveal_full_key {
                                                    t!("flashing.key.hide_key")
                                                } else {
                                                    t!("flashing.key.show_key")
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.reveal_full_key = !this.reveal_full_key;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("flashing-key-copy")
                                                .xsmall()
                                                .ghost()
                                                .icon(CatalogIcon::ClipboardCopy)
                                                .label(t!("flashing.key.copy_key"))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let Some(KeyStatus::Present { key, .. }) = this
                                                        .report
                                                        .as_ref()
                                                        .map(|report| &report.key_status)
                                                    else {
                                                        return;
                                                    };
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(key.clone()),
                                                    );
                                                    this.status = Some(StatusBanner::Info(t!(
                                                        "flashing.key.copied"
                                                    )));
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("flashing-key-value")
                                .test_support()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(cx.theme().background)
                                .border_1()
                                .border_color(cx.theme().border)
                                .child(display),
                        )
                        .into_any_element(),
                )
            }
            KeyStatus::Invalid {
                slot_index,
                write_protected,
                ..
            } => Some(
                v_flex()
                    .gap_1()
                    .pt_1p5()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .id("flashing-key-invalid")
                            .test_support()
                            .text_xs()
                            .text_color(cx.theme().warning)
                            .child(if *write_protected {
                                t!("flash_keys.slot_protected", slot = slot_index)
                            } else {
                                t!("flash_keys.slot", slot = slot_index)
                            }),
                    )
                    .into_any_element(),
            ),
            KeyStatus::Unavailable(_) => Some(
                div()
                    .text_xs()
                    .text_color(cx.theme().danger)
                    .child(t!("flash_keys.read_failed"))
                    .into_any_element(),
            ),
            KeyStatus::Absent => None,
        };

        v_flex()
            .id("flashing-key-report")
            .test_support()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .p_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(Icon::new(icon).small().text_color(accent))
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(accent)
                                    .child(headline),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(if report.is_allwinner {
                                t!("flashing.key.badge_allwinner")
                            } else {
                                t!("flashing.key.badge_non_allwinner")
                            }),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(meta_row(
                        t!("flashing.key.meta_platform"),
                        platform_text,
                        cx,
                    ))
                    .child(meta_row(t!("flashing.key.meta_emmc"), emmc_text, cx))
                    .when_some(report.sys_info.chipid.clone(), |col, chipid| {
                        col.child(meta_row(t!("flashing.key.meta_chipid"), chipid, cx))
                    })
                    .when_some(report.sys_info.uid.clone(), |col, uid| {
                        col.child(meta_row(t!("flashing.key.meta_uid"), uid, cx))
                    })
                    .when(!report.existing_items.is_empty(), |col| {
                        col.child(meta_row(
                            t!("flashing.key.meta_items"),
                            report.existing_items.join(", "),
                            cx,
                        ))
                    })
                    .when(report.is_allwinner && report.bound_uid().is_none(), |col| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().danger)
                                .child(t!("flash_keys.missing_identity")),
                        )
                    }),
            )
            .when_some(key_detail, |card, detail| card.child(detail))
            .into_any_element()
    }

    fn render_write_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let can_write = self.report.as_ref().is_some_and(KeyProbeReport::can_write);
        let raw_platform = self.platform_input.read(cx).value();
        let resolved_platform = normalize_platform(raw_platform.trim());
        let has_uid = self
            .report
            .as_ref()
            .is_some_and(|report| report.bound_uid().is_some());
        let auto_ready =
            self.write_mode != WriteMode::AutoFetch || (resolved_platform.is_some() && has_uid);
        let manual_ready = self.write_mode != WriteMode::Manual
            || valid_manual_key(self.manual_key_input.read(cx).value().trim());
        let write_ready = can_write && auto_ready && manual_ready;
        let already_present = self.report.as_ref().is_some_and(|r| {
            matches!(
                r.key_status,
                KeyStatus::Present {
                    write_protected: false,
                    ..
                }
            )
        });

        v_flex()
            .gap_2()
            .pt_2()
            .border_t_1()
            .border_color(cx.theme().border)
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
                                Icon::new(if self.write_unlocked {
                                    CatalogIcon::ShieldCheck
                                } else {
                                    CatalogIcon::Lock
                                })
                                .small()
                                .text_color(
                                    if self.write_unlocked {
                                        cx.theme().success
                                    } else {
                                        cx.theme().muted_foreground
                                    },
                                ),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(cx.theme().foreground)
                                    .child(t!("flashing.key.write_section")),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if self.write_unlocked {
                                cx.theme().success
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(if self.write_unlocked {
                                t!("flashing.key.state_unlocked")
                            } else {
                                t!("flashing.key.state_locked")
                            }),
                    ),
            )
            .child(if !self.write_unlocked {
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t!("flashing.key.password_hint")),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.password_input)
                                        .id("flashing-key-password")
                                        .small()
                                        .mask_toggle()
                                        .content_type(InputContentType::Password)
                                        .disabled(busy),
                                ),
                            )
                            .child(
                                Button::new("flashing-key-unlock")
                                    .small()
                                    .primary()
                                    .icon(CatalogIcon::KeyRound)
                                    .label(t!("flashing.key.unlock"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.unlock_write(window, cx);
                                    })),
                            ),
                    )
                    .when_some(self.password_error.clone(), |col, error| {
                        col.child(
                            div()
                                .id("flashing-key-password-error")
                                .test_support()
                                .text_xs()
                                .text_color(cx.theme().danger)
                                .child(error),
                        )
                    })
                    .into_any_element()
            } else {
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child({
                                let btn = Button::new("flashing-key-mode-auto")
                                    .xsmall()
                                    .label(t!("flashing.key.mode_auto"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.write_mode = WriteMode::AutoFetch;
                                        this.manual_key_input.update(cx, |input, cx| {
                                            input.set_value("", window, cx)
                                        });
                                        cx.notify();
                                    }));
                                if self.write_mode == WriteMode::AutoFetch {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            })
                            .child({
                                let btn = Button::new("flashing-key-mode-manual")
                                    .xsmall()
                                    .label(t!("flashing.key.mode_manual"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.write_mode = WriteMode::Manual;
                                        cx.notify();
                                    }));
                                if self.write_mode == WriteMode::Manual {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            })
                            .child(div().flex_1())
                            .child(
                                Button::new("flashing-key-write")
                                    .small()
                                    .outline()
                                    .icon(CatalogIcon::KeyRound)
                                    .label(if self.writing {
                                        t!("flash_keys.busy")
                                    } else {
                                        t!("flash_keys.review")
                                    })
                                    .disabled(busy || !write_ready)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.write_selected(window, cx);
                                    })),
                            ),
                    )
                    .child(match self.write_mode {
                        WriteMode::AutoFetch => {
                            let origin_badge = match self.platform_origin {
                                Some(PlatformOrigin::SysInfo) => (
                                    t!("flashing.key.platform_origin_sysinfo"),
                                    cx.theme().success,
                                ),
                                Some(PlatformOrigin::ModelHint) => {
                                    (t!("flashing.key.platform_origin_model"), cx.theme().warning)
                                }
                                None if resolved_platform.is_some() => (
                                    t!("flashing.key.platform_origin_custom"),
                                    cx.theme().muted_foreground,
                                ),
                                None => (
                                    t!("flashing.key.platform_origin_missing"),
                                    cx.theme().danger,
                                ),
                            };
                            let uid_preview = self
                                .report
                                .as_ref()
                                .and_then(|r| r.sys_info.uid.as_deref())
                                .unwrap_or("—");
                            v_flex()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t!("flashing.key.auto_hint")),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .flex_wrap()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_medium()
                                                        .text_color(cx.theme().foreground)
                                                        .child(t!("flashing.key.platform_label")),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(origin_badge.1)
                                                        .child(origin_badge.0),
                                                ),
                                        )
                                        .child(h_flex().items_center().gap_1().children(
                                            COMMON_PLATFORMS.iter().map(|&preset| {
                                                let active =
                                                    resolved_platform.as_deref() == Some(preset);
                                                let btn = Button::new(SharedString::from(format!(
                                                    "flashing-key-preset-{preset}"
                                                )))
                                                .xsmall()
                                                .label(preset)
                                                .disabled(busy)
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.platform_origin = None;
                                                        this.last_auto_platform = None;
                                                        this.platform_input.update(
                                                            cx,
                                                            |input, cx| {
                                                                input.set_value(preset, window, cx);
                                                            },
                                                        );
                                                        cx.notify();
                                                    },
                                                ));
                                                if active { btn.primary() } else { btn.outline() }
                                            }),
                                        )),
                                )
                                .child(
                                    Input::new(&self.platform_input)
                                        .id("flashing-key-platform")
                                        .small()
                                        .disabled(busy),
                                )
                                .child(
                                    div()
                                        .id("flashing-key-request-preview")
                                        .test_support()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_xs()
                                        .text_color(if resolved_platform.is_some() && has_uid {
                                            cx.theme().muted_foreground
                                        } else {
                                            cx.theme().warning
                                        })
                                        .child(match resolved_platform.as_deref() {
                                            Some(platform) if has_uid => t!(
                                                "flashing.key.request_preview",
                                                platform = platform,
                                                uid = uid_preview
                                            ),
                                            Some(_) => t!("flash_keys.missing_identity"),
                                            None => t!("flashing.key.platform_invalid"),
                                        }),
                                )
                                .into_any_element()
                        }
                        WriteMode::Manual => v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!("flash_keys.manual_hint")),
                            )
                            .child(
                                Input::new(&self.manual_key_input)
                                    .id("flashing-key-manual")
                                    .content_type(InputContentType::Password)
                                    .small()
                                    .disabled(busy),
                            )
                            .into_any_element(),
                    })
                    .child(
                        h_flex().items_center().justify_between().gap_2().child(
                            div()
                                .text_xs()
                                .text_color(if already_present {
                                    cx.theme().warning
                                } else {
                                    cx.theme().muted_foreground
                                })
                                .child(if self.report.is_none() {
                                    t!("flashing.key.probe_first")
                                } else if !can_write {
                                    t!("flashing.key.not_writable")
                                } else if !auto_ready {
                                    t!("flashing.key.platform_required")
                                } else if !manual_ready {
                                    t!("flash_keys.invalid_manual", max = MAX_STORE_LEN)
                                } else if already_present {
                                    t!("flashing.key.overwrite_warning")
                                } else {
                                    t!("flash_keys.review_hint")
                                }),
                        ),
                    )
                    .into_any_element()
            })
    }
}

fn targets_match(left: &KeyTarget, right: &KeyTarget) -> bool {
    if left.id != right.id || left.channel != right.channel {
        return false;
    }
    match (&left.spec, &right.spec) {
        (TargetSpec::Adb { serial: left }, TargetSpec::Adb { serial: right }) => left == right,
        (
            TargetSpec::Serial {
                port: left_port,
                baud: left_baud,
            },
            TargetSpec::Serial {
                port: right_port,
                baud: right_baud,
            },
        ) => left_port == right_port && left_baud == right_baud,
        (
            TargetSpec::Ssh {
                host_id: left,
                login: a,
            },
            TargetSpec::Ssh {
                host_id: right,
                login: b,
            },
        ) => left == right && a == b,
        _ => false,
    }
}

fn meta_row(label: SharedString, value: String, cx: &App) -> impl IntoElement {
    h_flex()
        .items_start()
        .gap_2()
        .child(
            div()
                .w_16()
                .flex_shrink_0()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(cx.theme().mono_font_family.clone())
                .text_xs()
                .text_color(cx.theme().foreground)
                .truncate()
                .child(value),
        )
}

impl Render for KeyManagerView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_3()
            .max_h(rems(34.))
            .overflow_y_scrollbar()
            .child(self.render_target_section(cx))
            .child(self.render_report_section(cx))
            .child(self.render_write_section(cx))
            .when_some(self.status.clone(), |body, status| {
                let (text, color) = match status {
                    StatusBanner::Info(msg) => (msg, cx.theme().muted_foreground),
                    StatusBanner::Success(msg) => (msg, cx.theme().success),
                    StatusBanner::Error(msg) => (msg, cx.theme().danger),
                };
                body.child(
                    div()
                        .id("flashing-key-status")
                        .test_support()
                        .rounded_sm()
                        .border_1()
                        .border_color(color)
                        .px_2p5()
                        .py_1p5()
                        .text_xs()
                        .text_color(color)
                        .child(text),
                )
            })
            .when(!self.history.is_empty(), |body| {
                body.child(self.render_history(cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        KeyBindings, KeyChannel, KeyOperation, KeyProbeReport, KeyRecord, KeyStatus, ReadState,
    };
    use shellrs_aw::secure_storage::parse_sys_info;

    fn report(chip: &str, status: KeyStatus) -> KeyProbeReport {
        KeyProbeReport {
            target_label: "private endpoint".into(),
            channel: KeyChannel::Serial,
            is_allwinner: true,
            model: None,
            hardware: None,
            board_platform: None,
            compatible: None,
            sys_info: parse_sys_info(&format!("sunxi_chipid : {chip}")),
            emmc_device: Some("/dev/block/mmcblk0".into()),
            emmc_layout_ok: true,
            emmc_error: None,
            existing_items: vec![],
            key_status: status,
        }
    }

    #[test]
    fn bindings_are_scoped_to_the_dialog_and_detect_reuse_across_boards() {
        let mut bindings = KeyBindings::default();
        let key = "test-only-value";
        let status = KeyStatus::Present {
            key: key.into(),
            slot_index: 1,
            write_protected: false,
        };
        let first = report("0102030405060708a1b2c3d411223344", status.clone());
        let second = report("0102030405060708a1b2c3d411225566", status);
        let owner = first.bound_uid().unwrap();
        let other = second.bound_uid().unwrap();
        bindings.observe(KeyBindings::fingerprint(&bindings.salt, &first));
        assert!(!bindings.conflicts(key, owner));
        assert!(!bindings.conflicts(key, &owner.to_ascii_uppercase()));
        assert!(bindings.conflicts(key, other));
        assert!(!bindings.conflicts("different", other));
        bindings.observe(KeyBindings::fingerprint(&bindings.salt, &second));
        assert!(bindings.conflicts(key, owner));
        assert!(bindings.conflicts(key, other));
        assert!(!KeyBindings::default().conflicts(key, other));
    }

    #[test]
    fn batch_summary_and_history_do_not_retain_transport_diagnostics() {
        let report = report(
            "0102030405060708a1b2c3d411223344",
            KeyStatus::Unavailable("private diagnostic".into()),
        );
        let bindings = KeyBindings::default();
        assert!(KeyBindings::fingerprint(&bindings.salt, &report).is_none());
        let state = ReadState::from_report(&report);
        assert_eq!(state, ReadState::Unavailable);
        let record = KeyRecord {
            at: chrono::Local::now(),
            channel: report.channel,
            alias: bindings.alias(&report.target_label),
            operation: KeyOperation::Batch(state),
        };
        let text = format!("{record:?} {}", record.operation.label());
        assert!(!text.contains("private"));
        assert!(!text.contains(report.bound_uid().unwrap()));
    }
}
