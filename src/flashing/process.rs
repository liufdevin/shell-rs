use std::{
    path::Path,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

use super::model::FirmwarePartition;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RunEvent {
    #[cfg(any(windows, test))]
    DevicesPresent {
        at: Instant,
        devices: std::collections::BTreeSet<String>,
    },
    #[cfg(any(windows, test))]
    DeviceChanged {
        at: Instant,
        instance: String,
        present: bool,
    },
    #[cfg(windows)]
    DetectionUnavailable { at: Instant, error: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbDeviceCandidate {
    pub serial: String,
    pub label: String,
}

pub(super) enum AdbReboot {
    NoDevice,
    MultipleDevices(Vec<AdbDeviceCandidate>),
    Rebooted { serial: String, output: String },
}

pub(super) struct ConsoleLease {
    #[cfg(windows)]
    _handle: std::os::windows::io::OwnedHandle,
}

impl ConsoleLease {
    pub(super) fn acquire() -> Result<Self, String> {
        #[cfg(windows)]
        {
            use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
            use windows_sys::Win32::{
                Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
                System::Threading::CreateMutexW,
            };
            let name: Vec<u16> = "Local\\ShellLF.AwFlashing\0".encode_utf16().collect();
            let raw = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
            if raw.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
            if exists {
                return Err("Another ShellLF firmware tool is already running".into());
            }
            Ok(Self { _handle: handle })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {})
        }
    }
}

pub(super) fn inspect_firmware(firmware: &Path) -> (Run, Receiver<Result<FirmwareInfo, String>>) {
    let stop = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let run = Run {
        stop: stop.clone(),
        finished: finished.clone(),
    };
    let firmware = firmware.to_path_buf();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _completion = RunCompletion(finished.clone());
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let checked = Arc::new(OnceLock::new());
        let mut loading = None;
        let result =
            shellrs_aw::FirmwareSnapshot::inspect_with_preview(&firmware, &stop, |image, soc| {
                let partitions = native_partitions(image)?;
                let image = loading.insert(Arc::new(image.clone()));
                sender
                    .send(Ok(FirmwareInfo {
                        partitions,
                        encrypted: image.is_encrypted(),
                        snapshot: Some(FirmwareCheck {
                            soc,
                            loading: Arc::downgrade(image),
                            checked: checked.clone(),
                            finished: finished.clone(),
                        }),
                    }))
                    .map_err(|_| "cancelled".to_string())
            });
        if loading.is_some() {
            let _ = checked.set(result.map(|(snapshot, _)| snapshot));
        } else if let Err(error) = result {
            let _ = sender.send(Err(error));
        }
    });
    (run, receiver)
}

fn native_partitions(image: &shellrs_aw::Firmware) -> Result<Vec<FirmwarePartition>, String> {
    let mbr_parts: Vec<_> = image
        .partitions()?
        .into_iter()
        .filter(|part| part.entry.is_some())
        .collect();
    let mut partitions = Vec::new();
    let mut next_index = 0u32;
    for boot in image.boot_components() {
        if mbr_parts
            .iter()
            .any(|part| part.name.eq_ignore_ascii_case(&boot.name))
        {
            continue;
        }
        partitions.push(FirmwarePartition {
            index: next_index,
            name: boot.name,
            size: Some(boot.entry.original),
            sparse: false,
        });
        next_index += 1;
    }
    for part in mbr_parts {
        let sparse = part.entry.as_ref().is_some_and(|entry| entry.sparse);
        let size = part
            .expanded_size
            .or_else(|| part.entry.as_ref().map(|entry| entry.original))
            .or((part.size > 0).then_some(part.size));
        partitions.push(FirmwarePartition {
            index: next_index,
            name: part.name,
            size,
            sparse,
        });
        next_index += 1;
    }
    Ok(partitions)
}

#[derive(Clone)]
pub(super) struct FirmwareCheck {
    soc: Option<u16>,
    loading: Weak<shellrs_aw::Firmware>,
    checked: Arc<OnceLock<Result<shellrs_aw::FirmwareSnapshot, String>>>,
    finished: Arc<AtomicBool>,
}

impl FirmwareCheck {
    pub fn soc_id(&self) -> Option<u16> {
        self.soc
    }

    pub fn sha256(&self) -> Option<&str> {
        self.checked
            .get()?
            .as_ref()
            .ok()
            .map(|snapshot| snapshot.sha256())
    }

    pub fn failure(&self) -> Option<String> {
        match self.checked.get() {
            Some(Ok(_)) => None,
            Some(Err(error)) => Some(error.clone()),
            None => Some(crate::i18n::t!("flashing.partitions.interrupted").to_string()),
        }
    }

    pub fn reopen(&self, path: &Path, cancel: &AtomicBool) -> Result<shellrs_aw::Firmware, String> {
        let loading = self.loading.upgrade();
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err("cancelled".into());
            }
            if let Some(result) = self.checked.get() {
                let snapshot = result.as_ref().map_err(Clone::clone)?;
                #[cfg(windows)]
                if let Some(image) = loading.as_ref().filter(|image| image.path() == path) {
                    return Ok((**image).clone());
                }
                return snapshot.reopen(path, cancel);
            }
            if (loading.is_none() || self.finished.load(Ordering::Acquire))
                && self.checked.get().is_none()
            {
                return Err(crate::i18n::t!("flashing.partitions.interrupted").to_string());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

pub(super) struct FirmwareInfo {
    pub partitions: Vec<FirmwarePartition>,
    pub encrypted: bool,
    pub snapshot: Option<FirmwareCheck>,
}

/// A cancellable background flashing/inspection/ADB operation owned by the flashing tab.
pub struct Run {
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

struct RunCompletion(Arc<AtomicBool>);

impl Drop for RunCompletion {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Run {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub(super) fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn test_run() -> (Self, Arc<AtomicBool>) {
        let stop = Arc::new(AtomicBool::new(false));
        (
            Self {
                stop: stop.clone(),
                finished: Arc::new(AtomicBool::new(false)),
            },
            stop,
        )
    }
}

pub(super) fn decode(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let (text, _, _) = encoding_rs::GBK.decode(bytes);
            text.into_owned()
        }
    }
}

/// The USB devices ADB currently sees as usable devices.
fn adb_devices(program: &Path, stop: &AtomicBool) -> Result<Vec<AdbDeviceCandidate>, String> {
    let output = crate::adb::run_usb_adb(program.to_path_buf(), &["devices", "-l"], &mut || {
        stop.load(Ordering::Relaxed)
    })
    .map_err(|error| error.to_string())?;
    let listing = decode(&output);
    let usb_devices = parse_usb_devices(&listing);
    if usb_devices.len() > 1 {
        return Ok(usb_devices);
    }
    if !listing
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some("device"))
    {
        return Ok(Vec::new());
    }
    match crate::adb::run_usb_adb(program.to_path_buf(), &["-d", "get-serialno"], &mut || {
        stop.load(Ordering::Relaxed)
    }) {
        Ok(serial) => {
            let serial = decode(&serial).trim().to_owned();
            Ok(listing
                .lines()
                .filter_map(|line| {
                    let mut fields = line.split_whitespace();
                    let candidate = fields.next()?;
                    if candidate == serial && fields.next() == Some("device") {
                        Some(build_candidate(candidate, fields))
                    } else {
                        None
                    }
                })
                .collect())
        }
        Err(error) if error.to_string().contains("more than one") => Err(error.to_string()),
        Err(_) => Ok(Vec::new()),
    }
}

fn build_candidate<'a>(serial: &str, fields: impl Iterator<Item = &'a str>) -> AdbDeviceCandidate {
    let mut model = None;
    let mut product = None;
    for field in fields {
        if let Some(value) = field.strip_prefix("model:") {
            model = Some(value);
        } else if let Some(value) = field.strip_prefix("product:") {
            product = Some(value);
        }
    }
    let detail = model.or(product);
    let label = match detail {
        Some(detail) if !detail.is_empty() && detail != serial => {
            format!("{serial} ({detail})")
        }
        _ => serial.to_string(),
    };
    AdbDeviceCandidate {
        serial: serial.to_string(),
        label,
    }
}

fn parse_usb_devices(output: &str) -> Vec<AdbDeviceCandidate> {
    let mut devices = Vec::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let Some(serial) = fields.next() else {
            continue;
        };
        if fields.next() == Some("device") && !serial.starts_with('-') {
            let rest: Vec<_> = fields.collect();
            if rest.iter().any(|field| field.starts_with("usb:")) {
                devices.push(build_candidate(serial, rest.into_iter()));
            }
        }
    }
    devices
}

/// Trigger `adb shell reboot efex` only on explicit user action.
pub(super) fn start_adb_reboot(
    target_serial: Option<String>,
) -> (Run, Receiver<Result<AdbReboot, String>>) {
    let stop = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let run = Run {
        stop: stop.clone(),
        finished: finished.clone(),
    };
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _completion = RunCompletion(finished);
        let _ = sender.send(reboot_to_efex(target_serial, &stop));
    });
    (run, receiver)
}

fn reboot_to_efex(target_serial: Option<String>, stop: &AtomicBool) -> Result<AdbReboot, String> {
    let program =
        crate::adb::find_adb().ok_or_else(|| crate::i18n::t!("adb.missing").to_string())?;
    let serial = match target_serial {
        Some(serial) => serial,
        None => {
            let devices = adb_devices(&program, stop)?;
            match devices.as_slice() {
                [] => return Ok(AdbReboot::NoDevice),
                [device] => device.serial.clone(),
                _ => return Ok(AdbReboot::MultipleDevices(devices)),
            }
        }
    };
    crate::adb::run_usb_adb(
        program,
        &["-s", &serial, "shell", "reboot", "efex"],
        &mut || stop.load(Ordering::Relaxed),
    )
    .map(|output| AdbReboot::Rebooted {
        serial,
        output: decode(&output).trim().to_string(),
    })
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{decode, parse_usb_devices};

    #[test]
    fn decodes_gbk_output_when_it_is_not_utf8() {
        let (bytes, _, _) = encoding_rs::GBK.encode("正在烧录");
        assert_eq!(decode(&bytes), "正在烧录");
    }

    #[test]
    fn only_authorized_usb_devices_are_reboot_candidates() {
        let devices = parse_usb_devices(
            "List of devices attached\nboard device usb:1-2 product:board model:T113\nremote:5555 device product:board\nother unauthorized usb:1-3\n",
        );
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].serial, "board");
        assert_eq!(devices[0].label, "board (T113)");
    }
}
