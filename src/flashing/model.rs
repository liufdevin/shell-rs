use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub(super) const MAX_DEVICES: u32 = 8;
pub const HISTORY_LIMIT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashOutcome {
    Success,
    Failed,
    Interrupted,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FlashRecord {
    pub id: String,
    pub batch_id: String,
    pub device: u32,
    pub port: String,
    pub firmware_path: String,
    pub fingerprint: String,
    pub mode: FlashMode,
    pub verify: bool,
    pub outcome: FlashOutcome,
    pub duration_ms: u64,
    pub finished_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_summary: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashMode {
    KeepData,
    EraseLogical,
    EraseAll,
    Selected,
    Raw,
    RawUnverified,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct FlashHistory {
    pub enabled: bool,
    pub records: Vec<FlashRecord>,
}

impl Default for FlashHistory {
    fn default() -> Self {
        Self {
            enabled: true,
            records: Vec::new(),
        }
    }
}

impl FlashHistory {
    pub fn record(&mut self, record: FlashRecord) {
        if !self.enabled {
            return;
        }
        self.records.insert(0, record);
        self.records.truncate(HISTORY_LIMIT);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FirmwarePartition {
    pub index: u32,
    pub name: String,
    pub size: Option<u64>,
    pub sparse: bool,
}

/// How much of the device's storage to erase before writing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EraseMode {
    /// Upgrade mode, keep user data.
    #[default]
    KeepData,
    /// Upgrade mode, erase every logical partition.
    EraseLogical,
    /// Upgrade mode, erase everything.
    EraseAll,
}

impl EraseMode {
    pub const ALL: [EraseMode; 3] = [
        EraseMode::KeepData,
        EraseMode::EraseLogical,
        EraseMode::EraseAll,
    ];

    pub fn flag(self) -> &'static str {
        match self {
            EraseMode::KeepData => "10",
            EraseMode::EraseLogical => "11",
            EraseMode::EraseAll => "12",
        }
    }
}

/// Action taken on the device after native AW flashing completes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashPostAction {
    #[default]
    Reboot,
    PowerOff,
    KeepInFes,
}

impl FlashPostAction {
    pub const ALL: [FlashPostAction; 3] = [
        FlashPostAction::Reboot,
        FlashPostAction::PowerOff,
        FlashPostAction::KeepInFes,
    ];

    pub fn to_aw(self) -> shellrs_aw::PostAction {
        match self {
            Self::Reboot => shellrs_aw::PostAction::Reboot,
            Self::PowerOff => shellrs_aw::PostAction::PowerOff,
            Self::KeepInFes => shellrs_aw::PostAction::KeepInFes,
        }
    }
}

/// Status of an individual partition during a flashing run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionStatus {
    Writing,
    Verifying,
    Done,
    Failed,
}

/// One device's progress in the current run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceProgress {
    pub percent: u8,
    pub written_bytes: u64,
    pub total_bytes: u64,
    pub target: Option<String>,
    pub speed_bps: Option<u64>,
    speed_sample: Option<(Instant, u64)>,
    last_write: Option<Instant>,
    pub storage_summary: Option<String>,
    pub compatibility: Option<String>,
    pub compatibility_blocked: bool,
    pub error: Option<String>,
    pub stage: Option<String>,
    pub current_partition: Option<String>,
    pub verifying_partition: bool,
    pub verify_percent: Option<u8>,
    pub completed_partitions: Vec<String>,
    pub failed_partition: Option<String>,
    pub planned_partitions: usize,
    pub finished: bool,
    pub success: bool,
    pub interrupted: bool,
    pub started_at: Option<Instant>,
    pub finished_at: Option<Instant>,
}

impl DeviceProgress {
    pub fn elapsed(&self, now: Instant) -> Duration {
        self.started_at.map_or(Duration::ZERO, |started| {
            self.finished_at
                .unwrap_or(now)
                .saturating_duration_since(started)
        })
    }

    pub fn current_speed(&self, now: Instant) -> Option<u64> {
        if self.finished
            || self.verifying_partition
            || self.written_bytes >= self.total_bytes
            || now.saturating_duration_since(self.last_write?) > Duration::from_secs(3)
        {
            return None;
        }
        self.speed_bps.filter(|&bps| bps > 0)
    }

    pub fn eta(&self, now: Instant) -> Option<Duration> {
        let speed = self.current_speed(now)?;
        let remaining = self.total_bytes.saturating_sub(self.written_bytes);
        Some(Duration::from_secs(remaining.div_ceil(speed)))
    }

    fn transfer(&mut self, written: u64, total: u64, at: Instant) {
        if written < self.written_bytes || total == 0 {
            return;
        }
        if written > self.written_bytes {
            if self.verifying_partition
                || self
                    .last_write
                    .is_some_and(|last| at.saturating_duration_since(last) > Duration::from_secs(3))
            {
                self.speed_sample = None;
                self.speed_bps = None;
            }
            self.verifying_partition = false;
            self.verify_percent = None;
            let (since, bytes) = *self.speed_sample.get_or_insert((at, written));
            let elapsed = at.saturating_duration_since(since);
            if elapsed >= Duration::from_millis(500) {
                let sample = ((written - bytes) as f64 / elapsed.as_secs_f64()) as u64;
                self.speed_bps = Some(
                    self.speed_bps
                        .map_or(sample, |previous| previous.midpoint(sample)),
                );
                self.speed_sample = Some((at, written));
            }
            self.last_write = Some(at);
        }
        self.written_bytes = written;
        self.total_bytes = total;
        self.percent = self
            .percent
            .max((written.saturating_mul(100) / total).min(99) as u8);
    }

    pub fn partition_status(&self, name: &str) -> Option<PartitionStatus> {
        if self
            .failed_partition
            .as_deref()
            .is_some_and(|part| part.eq_ignore_ascii_case(name))
        {
            return Some(PartitionStatus::Failed);
        }
        if self
            .current_partition
            .as_deref()
            .is_some_and(|part| part.eq_ignore_ascii_case(name))
        {
            return Some(if self.verifying_partition {
                PartitionStatus::Verifying
            } else {
                PartitionStatus::Writing
            });
        }
        if self
            .completed_partitions
            .iter()
            .any(|part| part.eq_ignore_ascii_case(name))
        {
            return Some(PartitionStatus::Done);
        }
        None
    }

    fn complete_current_partition(&mut self) {
        if let Some(previous) = self.current_partition.take()
            && !self
                .completed_partitions
                .iter()
                .any(|part| part.eq_ignore_ascii_case(&previous))
        {
            self.completed_partitions.push(previous);
        }
        self.verifying_partition = false;
        self.verify_percent = None;
    }
}

/// Progress update emitted during a native AW flashing run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedLine {
    Progress {
        device: u32,
        percent: u8,
    },
    ProgressBytes {
        device: u32,
        written: u64,
        total: u64,
    },
    DeviceInfo {
        device: u32,
        summary: String,
    },
    DeviceCompatibility {
        device: u32,
        summary: String,
        blocked: bool,
    },
    DeviceError {
        device: u32,
        error: String,
    },
    DeviceTarget {
        device: u32,
        target: String,
    },
    DeviceStage {
        device: u32,
        stage: String,
    },
    DevicePartitionPlan {
        device: u32,
        total: usize,
    },
    DevicePartition {
        device: u32,
        partition: String,
    },
    DeviceVerifying {
        device: u32,
    },
    DeviceVerifyProgress {
        device: u32,
        percent: u8,
    },
    DevicePartitionsDone {
        device: u32,
    },
    DeviceFinished {
        device: u32,
        success: bool,
    },
}

/// The progress of every device seen in one run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlashProgress {
    devices: BTreeMap<u32, DeviceProgress>,
}

impl FlashProgress {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn device(&self, device: u32) -> Option<&DeviceProgress> {
        self.devices.get(&device)
    }

    pub fn start_device(&mut self, device: u32, at: Instant) {
        self.devices.remove(&device);
        self.active_entry(device, at);
    }

    pub fn settle_device(&mut self, device: u32, interrupted: bool, at: Instant) {
        if let Some(state) = self.devices.get_mut(&device) {
            if !state.finished {
                state.finished = true;
                state.finished_at = Some(at);
                state.failed_partition = state.current_partition.take();
                state.verifying_partition = false;
                state.verify_percent = None;
            }
            state.interrupted = interrupted && !state.success;
        }
    }

    #[cfg(test)]
    pub fn apply(&mut self, parsed: ParsedLine) {
        self.apply_at(parsed, Instant::now());
    }

    pub fn apply_at(&mut self, parsed: ParsedLine, at: Instant) {
        match parsed {
            ParsedLine::Progress { device, percent } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.percent = entry.percent.max(percent.min(100));
                }
            }
            ParsedLine::ProgressBytes {
                device,
                written,
                total,
            } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.transfer(written, total, at);
                }
            }
            ParsedLine::DeviceInfo { device, summary } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.storage_summary = Some(summary);
                }
            }
            ParsedLine::DeviceCompatibility {
                device,
                summary,
                blocked,
            } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.compatibility = Some(summary);
                    entry.compatibility_blocked = blocked;
                }
            }
            ParsedLine::DeviceError { device, error } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.error = Some(error);
                }
            }
            ParsedLine::DeviceTarget { device, target } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.target = Some(target);
                }
            }
            ParsedLine::DeviceStage { device, stage } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.stage = Some(stage);
                }
            }
            ParsedLine::DevicePartitionPlan { device, total } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.planned_partitions = total;
                }
            }
            ParsedLine::DevicePartition { device, partition } => {
                if let Some(entry) = self.active_entry(device, at) {
                    if entry
                        .current_partition
                        .as_deref()
                        .is_none_or(|current| !current.eq_ignore_ascii_case(&partition))
                    {
                        entry.complete_current_partition();
                    }
                    entry.current_partition = Some(partition.clone());
                    entry.verifying_partition = false;
                    entry.verify_percent = None;
                    entry.stage = Some(partition);
                }
            }
            ParsedLine::DeviceVerifying { device } => {
                if let Some(entry) = self.active_entry(device, at)
                    && entry.current_partition.is_some()
                {
                    entry.verifying_partition = true;
                    entry.verify_percent = None;
                }
            }
            ParsedLine::DeviceVerifyProgress { device, percent } => {
                if let Some(entry) = self.active_entry(device, at)
                    && entry.verifying_partition
                {
                    entry.verify_percent = Some(percent.min(100));
                }
            }
            ParsedLine::DevicePartitionsDone { device } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.complete_current_partition();
                }
            }
            ParsedLine::DeviceFinished { device, success } => {
                if let Some(entry) = self.active_entry(device, at) {
                    entry.finished = true;
                    entry.success = success;
                    entry.finished_at = Some(at);
                    if success {
                        entry.complete_current_partition();
                        entry.percent = 100;
                    } else {
                        entry.failed_partition = entry.current_partition.take();
                        entry.verifying_partition = false;
                        entry.verify_percent = None;
                    }
                }
            }
        }
    }

    fn active_entry(&mut self, device: u32, at: Instant) -> Option<&mut DeviceProgress> {
        if device > MAX_DEVICES
            || (!self.devices.contains_key(&device) && self.devices.len() >= MAX_DEVICES as usize)
        {
            return None;
        }
        let entry = self
            .devices
            .entry(device)
            .or_insert_with(|| DeviceProgress {
                started_at: Some(at),
                ..Default::default()
            });
        (!entry.finished && entry.started_at.is_none_or(|started| at >= started)).then_some(entry)
    }

    pub fn has_active(&self) -> bool {
        self.devices.values().any(|state| !state.finished)
    }

    pub fn interrupt_active(&mut self, at: Instant) {
        for state in self.devices.values_mut().filter(|state| !state.finished) {
            state.finished = true;
            state.success = false;
            state.interrupted = true;
            state.current_partition = None;
            state.verifying_partition = false;
            state.verify_percent = None;
            state.finished_at = Some(at);
        }
    }

    pub fn devices(&self) -> impl Iterator<Item = (&u32, &DeviceProgress)> {
        self.devices.iter()
    }

    pub fn single_device(&self) -> Option<&DeviceProgress> {
        (self.devices.len() == 1)
            .then(|| self.devices.values().next())
            .flatten()
    }

    pub fn partition_status(&self, name: &str) -> Option<PartitionStatus> {
        self.single_device()
            .and_then(|device| device.partition_status(name))
    }

    pub fn single_device_partition_counts(&self) -> Option<(usize, usize)> {
        self.single_device()
            .filter(|device| device.planned_partitions > 0)
            .map(|device| (device.completed_partitions.len(), device.planned_partitions))
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    pub fn stage(&self) -> Option<&str> {
        self.single_device()
            .and_then(|device| device.stage.as_deref())
    }

    /// The average of the devices seen. A single device is exactly its own
    /// percentage; several devices move the bar by their mean.
    pub fn overall_percent(&self) -> Option<u8> {
        if self.devices.is_empty() {
            return None;
        }
        if self
            .devices
            .values()
            .all(|device| !device.finished && device.percent == 0 && device.written_bytes == 0)
        {
            return None;
        }
        let total: u32 = self
            .devices
            .values()
            .map(|device| u32::from(device.percent))
            .sum();
        Some((total / self.devices.len() as u32) as u8)
    }
}

/// The state of the page, from no firmware to a finished run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    NoFirmware,
    ReadingFirmware,
    FirmwareMissing,
    FirmwareUpdating,
    Ready,
    Burning,
    Failed,
    Stopped,
}

impl Phase {
    pub fn is_burning(self) -> bool {
        self == Phase::Burning
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EraseMode, FlashHistory, FlashMode, FlashOutcome, FlashProgress, FlashRecord,
        HISTORY_LIMIT, ParsedLine, Phase,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn transfer_speed_uses_recent_progress_and_expires_when_stalled() {
        let start = Instant::now();
        let mut progress = FlashProgress::default();
        let megabyte = 1024 * 1024;
        progress.apply_at(
            ParsedLine::ProgressBytes {
                device: 1,
                written: 10 * megabyte,
                total: 100 * megabyte,
            },
            start,
        );
        progress.apply_at(
            ParsedLine::ProgressBytes {
                device: 1,
                written: 30 * megabyte,
                total: 100 * megabyte,
            },
            start + Duration::from_secs(1),
        );
        let state = progress.device(1).unwrap();
        assert_eq!(
            state.current_speed(start + Duration::from_secs(1)),
            Some(20 * megabyte)
        );
        assert_eq!(
            state.eta(start + Duration::from_secs(1)),
            Some(Duration::from_secs(4))
        );
        progress.apply_at(
            ParsedLine::DevicePartition {
                device: 1,
                partition: "boot".into(),
            },
            start + Duration::from_secs(1),
        );
        progress.apply_at(
            ParsedLine::DeviceVerifying { device: 1 },
            start + Duration::from_secs(1),
        );
        assert_eq!(
            progress
                .device(1)
                .unwrap()
                .current_speed(start + Duration::from_secs(2)),
            None
        );
        progress.apply_at(
            ParsedLine::ProgressBytes {
                device: 1,
                written: 50 * megabyte,
                total: 100 * megabyte,
            },
            start + Duration::from_secs(2),
        );
        assert_eq!(
            progress
                .device(1)
                .unwrap()
                .current_speed(start + Duration::from_secs(2)),
            None
        );
        progress.apply_at(
            ParsedLine::ProgressBytes {
                device: 1,
                written: 70 * megabyte,
                total: 100 * megabyte,
            },
            start + Duration::from_secs(3),
        );
        assert_eq!(
            progress
                .device(1)
                .unwrap()
                .current_speed(start + Duration::from_secs(3)),
            Some(20 * megabyte)
        );
        assert_eq!(
            progress
                .device(1)
                .unwrap()
                .current_speed(start + Duration::from_secs(7)),
            None
        );
    }

    #[test]
    fn history_keeps_newest_records_and_respects_the_retention_switch() {
        let mut history = FlashHistory::default();
        assert!(history.enabled);
        for index in 0..HISTORY_LIMIT + 5 {
            history.record(FlashRecord {
                id: index.to_string(),
                batch_id: "batch".into(),
                device: 1,
                port: "port".into(),
                firmware_path: "board.img".into(),
                fingerprint: "a".repeat(64),
                mode: FlashMode::KeepData,
                verify: true,
                outcome: FlashOutcome::Success,
                duration_ms: 10,
                finished_at: "now".into(),
                log_path: None,
                failure_summary: None,
            });
        }
        assert_eq!(history.records.len(), HISTORY_LIMIT);
        assert_eq!(history.records[0].id, (HISTORY_LIMIT + 4).to_string());
        history.enabled = false;
        let before = history.records.len();
        history.record(FlashRecord {
            id: "ignored".into(),
            batch_id: "batch".into(),
            device: 1,
            port: "port".into(),
            firmware_path: "board.img".into(),
            fingerprint: "a".repeat(64),
            mode: FlashMode::Raw,
            verify: true,
            outcome: FlashOutcome::Failed,
            duration_ms: 0,
            finished_at: "now".into(),
            log_path: None,
            failure_summary: None,
        });
        assert_eq!(history.records.len(), before);
    }

    #[test]
    fn progress_never_goes_backwards_and_success_completes_it() {
        let mut progress = FlashProgress::default();
        progress.apply(ParsedLine::Progress {
            device: 1,
            percent: 45,
        });
        progress.apply(ParsedLine::Progress {
            device: 1,
            percent: 30,
        });
        assert_eq!(progress.overall_percent(), Some(45));
        progress.apply(ParsedLine::DeviceFinished {
            device: 1,
            success: true,
        });
        assert_eq!(progress.overall_percent(), Some(100));
        let device = progress.devices().next().unwrap().1;
        assert_eq!(device.percent, 100);
        assert!(device.finished && device.success);
        assert!(device.started_at.is_some() && device.finished_at.is_some());
    }

    #[test]
    fn several_devices_average_their_progress() {
        let mut progress = FlashProgress::default();
        for (device, percent) in [(1, 20), (2, 60)] {
            progress.apply(ParsedLine::Progress { device, percent });
        }
        assert_eq!(progress.overall_percent(), Some(40));
    }

    #[test]
    fn preparation_progress_is_indeterminate_before_first_write() {
        let mut progress = FlashProgress::default();
        progress.start_device(1, Instant::now());
        assert_eq!(progress.overall_percent(), None);
        progress.apply(ParsedLine::ProgressBytes {
            device: 1,
            written: 1,
            total: 1000,
        });
        assert_eq!(progress.overall_percent(), Some(0));
    }

    #[test]
    fn erase_modes_use_the_documented_flags() {
        assert_eq!(EraseMode::default(), EraseMode::KeepData);
        assert_eq!(EraseMode::KeepData.flag(), "10");
        assert_eq!(EraseMode::EraseLogical.flag(), "11");
        assert_eq!(EraseMode::EraseAll.flag(), "12");
    }

    #[test]
    fn phase_starts_without_firmware() {
        assert_eq!(Phase::default(), Phase::NoFirmware);
    }

    #[test]
    fn eight_devices_have_independent_progress_clocks_and_results() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut progress = FlashProgress::default();
        for device in 1..=8 {
            progress.apply_at(
                ParsedLine::Progress {
                    device,
                    percent: device as u8 * 10,
                },
                start + Duration::from_secs(device as u64),
            );
        }
        assert_eq!(progress.devices().count(), 8);
        progress.apply_at(
            ParsedLine::DeviceFinished {
                device: 1,
                success: true,
            },
            start + Duration::from_secs(30),
        );
        progress.apply_at(
            ParsedLine::DeviceFinished {
                device: 3,
                success: false,
            },
            start + Duration::from_secs(35),
        );
        let now = start + Duration::from_secs(40);
        assert_eq!(progress.devices[&1].elapsed(now), Duration::from_secs(29));
        assert_eq!(progress.devices[&2].elapsed(now), Duration::from_secs(38));
        assert_eq!(progress.devices[&3].elapsed(now), Duration::from_secs(32));
        assert_eq!(progress.devices[&2].percent, 20);
        assert!(!progress.devices[&2].finished);
        progress.apply_at(
            ParsedLine::Progress {
                device: 1,
                percent: 1,
            },
            now,
        );
        assert!(progress.devices[&1].success);
        progress.apply_at(
            ParsedLine::DeviceStage {
                device: 2,
                stage: "ROOTFS".into(),
            },
            now,
        );
        assert_eq!(progress.devices[&2].stage.as_deref(), Some("ROOTFS"));
        assert!(progress.devices[&4].stage.is_none());
        progress.apply_at(
            ParsedLine::DeviceFinished {
                device: 8,
                success: true,
            },
            now,
        );
        progress.interrupt_active(now + Duration::from_secs(20));
        assert!(progress.devices[&8].success && !progress.devices[&8].interrupted);
        assert!(!progress.devices[&3].success && !progress.devices[&3].interrupted);
        assert!(progress.devices[&2].interrupted);
        assert_eq!(
            progress.devices[&2].elapsed(now + Duration::from_secs(100)),
            Duration::from_secs(58)
        );
        assert!(!progress.has_active());
    }

    #[test]
    fn invalid_device_numbers_never_affect_other_devices() {
        let mut progress = FlashProgress::default();
        progress.apply(ParsedLine::Progress {
            device: 2,
            percent: 38,
        });
        progress.apply(ParsedLine::Progress {
            device: 3,
            percent: 10,
        });
        assert_eq!(progress.devices().count(), 2);
        progress.apply(ParsedLine::DeviceFinished {
            device: 2,
            success: false,
        });
        assert!(progress.devices[&2].finished && !progress.devices[&2].success);
        assert!(!progress.devices[&3].finished);
        for device in [9, u32::MAX] {
            progress.apply(ParsedLine::Progress {
                device,
                percent: 100,
            });
        }
        assert_eq!(progress.devices().count(), 2);
    }

    #[test]
    fn per_partition_progress_tracks_writing_verifying_done_and_failure() {
        use super::PartitionStatus;
        let mut progress = FlashProgress::default();
        progress.apply(ParsedLine::DeviceStage {
            device: 1,
            stage: "正在初始化 DRAM".into(),
        });
        assert_eq!(progress.stage(), Some("正在初始化 DRAM"));
        assert_eq!(progress.partition_status("boot"), None);

        progress.apply(ParsedLine::DevicePartitionPlan {
            device: 1,
            total: 2,
        });
        progress.apply(ParsedLine::DevicePartition {
            device: 1,
            partition: "boot".into(),
        });
        assert_eq!(
            progress.partition_status("BOOT"),
            Some(PartitionStatus::Writing)
        );
        assert_eq!(progress.single_device_partition_counts(), Some((0, 2)));

        progress.apply(ParsedLine::DeviceVerifying { device: 1 });
        assert_eq!(
            progress.partition_status("boot"),
            Some(PartitionStatus::Verifying)
        );
        assert_eq!(progress.device(1).unwrap().verify_percent, None);
        progress.apply(ParsedLine::DeviceVerifyProgress {
            device: 1,
            percent: 45,
        });
        assert_eq!(progress.device(1).unwrap().verify_percent, Some(45));
        progress.apply(ParsedLine::DeviceVerifyProgress {
            device: 1,
            percent: 150,
        });
        assert_eq!(progress.device(1).unwrap().verify_percent, Some(100));

        progress.apply(ParsedLine::DevicePartition {
            device: 1,
            partition: "super".into(),
        });
        assert_eq!(progress.device(1).unwrap().verify_percent, None);
        progress.apply(ParsedLine::DeviceVerifyProgress {
            device: 1,
            percent: 50,
        });
        assert_eq!(progress.device(1).unwrap().verify_percent, None);
        assert_eq!(
            progress.partition_status("boot"),
            Some(PartitionStatus::Done)
        );
        assert_eq!(
            progress.partition_status("super"),
            Some(PartitionStatus::Writing)
        );
        assert_eq!(progress.single_device_partition_counts(), Some((1, 2)));

        progress.apply(ParsedLine::DevicePartitionsDone { device: 1 });
        assert_eq!(
            progress.partition_status("super"),
            Some(PartitionStatus::Done)
        );
        assert_eq!(progress.single_device_partition_counts(), Some((2, 2)));

        let mut failed = FlashProgress::default();
        failed.apply(ParsedLine::DevicePartitionPlan {
            device: 1,
            total: 2,
        });
        failed.apply(ParsedLine::DevicePartition {
            device: 1,
            partition: "boot".into(),
        });
        failed.apply(ParsedLine::DeviceFinished {
            device: 1,
            success: false,
        });
        assert_eq!(
            failed.partition_status("boot"),
            Some(PartitionStatus::Failed)
        );
    }
}
