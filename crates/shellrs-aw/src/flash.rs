use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crate::image::{
    ConvertTarget, Entry, Firmware, GPT_READ_SIZE, MBR_SIZE, MbrPartition, Partition, RawImage,
    parse_gpt, parse_mbr,
};
use crate::sparse;

mod convert;

pub const CRC_VALID_FLAG: u32 = 0x6a61_7603;
const FES_UP: u32 = 0x0207;
const FES_QUERY_STORAGE: u32 = 0x0209;
const FES_QUERY_SECURE: u32 = 0x0230;
const FES_FLASH_SIZE: u32 = 0x020e;
const FES_FLASH_SET_ON: u32 = 0x020a;
const FES_FLASH_SET_OFF: u32 = 0x020b;
const TAG_MBR: u32 = 0x7f01;
const TAG_BOOT1: u32 = 0x7f02;
const TAG_BOOT0: u32 = 0x7f03;
const TAG_ERASE: u32 = 0x7f04;
const TAG_PREBOOT: u32 = 0x7f08;
const TAG_FLASH: u32 = 0x8000;
const FLASH_CHUNK_BYTES: usize = 64 * 1024;
const VERIFY_WINDOW_BYTES: u64 = 16 * 1024 * 1024;
const SPINOR_VERIFY_WINDOW_BYTES: u64 = 4 * 1024 * 1024;
const _: () = assert!(
    VERIFY_WINDOW_BYTES.is_multiple_of(FLASH_CHUNK_BYTES as u64)
        && SPINOR_VERIFY_WINDOW_BYTES.is_multiple_of(FLASH_CHUNK_BYTES as u64)
        && FLASH_CHUNK_BYTES.is_multiple_of(512)
);

fn verify_window_bytes(storage: u32) -> u64 {
    if storage == STORAGE_SPINOR {
        SPINOR_VERIFY_WINDOW_BYTES
    } else {
        VERIFY_WINDOW_BYTES
    }
}

const STORAGE_NAND: u32 = 0;
const STORAGE_SDCARD: u32 = 1;
const STORAGE_EMMC: u32 = 2;
const STORAGE_SPINOR: u32 = 3;
const STORAGE_EMMC3: u32 = 4;
const STORAGE_SPINAND: u32 = 5;
const STORAGE_SD1: u32 = 6;
const STORAGE_EMMC0: u32 = 7;
const STORAGE_UFS: u32 = 8;

const BOOT_MODE_NORMAL: u32 = 0;
const BOOT_MODE_TOC: u32 = 1;
const BOOT_MODE_PKG: u32 = 4;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Port {
    pub bus: u8,
    pub path: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    KeepData,
    EraseLogical,
    EraseAll,
    Selected(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceMode {
    Fel,
    Fes,
}

impl DeviceMode {
    pub(crate) fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Self::Fel),
            2 => Some(Self::Fes),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeTarget {
    pub port: Port,
    pub instance: String,
    pub mode: DeviceMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostAction {
    Reboot,
    PowerOff,
    KeepInFes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub verify: bool,
    pub post_action: PostAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawOptions {
    pub logic_offset: Option<u64>,
    pub command_mode: bool,
    pub verify: bool,
    pub post_action: PostAction,
    /// Explicit manual confirmation for this attempt only. Never permits a mismatch.
    pub allow_unknown_soc: bool,
}

impl Default for RawOptions {
    fn default() -> Self {
        Self {
            logic_offset: None,
            command_mode: false,
            verify: true,
            post_action: PostAction::Reboot,
            allow_unknown_soc: false,
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::KeepData,
            verify: true,
            post_action: PostAction::Reboot,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Detect,
    DramInit,
    LoadUboot,
    WaitFes,
    Query,
    Erase,
    WriteMbr,
    WritePartitions,
    WriteBoot,
    Verify,
    Reboot,
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Stage(Stage),
    Compatibility {
        firmware: Option<u16>,
        device: Option<u16>,
        allowed: bool,
    },
    DeviceInfo {
        storage: String,
        secure: String,
        capacity: u64,
    },
    PartitionPlan(Vec<String>),
    Partition(String),
    Progress {
        written: u64,
        total: u64,
    },
    VerifyProgress {
        verified: u64,
        total: u64,
    },
    Finished(bool),
    Info(String),
    Warning(String),
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifyResp {
    pub flag: u32,
    pub fes_crc: u32,
    pub media_crc: u32,
}

pub(crate) trait Wire {
    fn is_image(&self) -> bool {
        false
    }
    fn device_mode(&self) -> Option<DeviceMode> {
        None
    }
    fn port(&self) -> &Port;
    fn mode(&mut self) -> Result<u32, String>;
    fn fel_soc_id(&self) -> Option<u16>;
    fn fel_write(&mut self, addr: u32, data: &[u8]) -> Result<(), String>;
    fn fel_exec(&mut self, addr: u32) -> Result<(), String>;
    fn fel_read(&mut self, addr: u32, len: usize) -> Result<Vec<u8>, String>;
    fn reconnect_fes(
        &mut self,
        port: &Port,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<(), String>;
    fn fes_query(&mut self, cmd: u32, arg: &[u8], len: usize) -> Result<Vec<u8>, String>;
    fn fes_chunk(&mut self, data: &[u8], addr: u32, tag: u32, finish: bool) -> Result<(), String>;
    fn fes_verify(&mut self, addr: u32, len: u64) -> Result<VerifyResp, String>;
    fn fes_verify_status(&mut self, tag: u32) -> Result<VerifyResp, String>;
    fn fes_tool_mode(&mut self, tool: u32, next: u32) -> Result<(), String>;
}

pub fn scan() -> Result<Vec<Port>, String> {
    #[cfg(windows)]
    {
        crate::usb::scan()
    }
    #[cfg(not(windows))]
    {
        Err("native AW flashing is available on Windows only".into())
    }
}

pub fn run(
    port: Port,
    firmware: &Firmware,
    options: &Options,
    cancel: &Arc<AtomicBool>,
    emit: &mut dyn FnMut(Event),
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let mut wire = crate::usb::UsbWire::open(port, cancel.clone())?;
        run_with_wire(&mut wire, firmware, options, cancel, emit)
    }
    #[cfg(not(windows))]
    {
        let _ = (port, firmware, options, cancel, emit);
        Err("native AW flashing is available on Windows only".into())
    }
}

pub fn run_many(
    ports: Vec<Port>,
    firmware: &Firmware,
    options: &Options,
    cancel: &Arc<AtomicBool>,
    emit: &mut dyn FnMut(Port, Event),
) -> Vec<(Port, Result<(), String>)> {
    #[cfg(windows)]
    {
        let cancel_open = cancel.clone();
        run_many_with_policy(
            ports,
            firmware,
            options,
            cancel,
            false,
            move |port| {
                Ok(Box::new(crate::usb::UsbWire::open(
                    port,
                    cancel_open.clone(),
                )?))
            },
            emit,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (firmware, options, cancel, emit);
        ports
            .into_iter()
            .map(|port| {
                (
                    port,
                    Err("native AW flashing is available on Windows only".into()),
                )
            })
            .collect()
    }
}

/// Start an automatic batch only when the USB device still identifies as FEL.
/// A manual batch may start from FES and may transition to FES while writing.
pub fn run_many_requiring_fel(
    ports: Vec<Port>,
    firmware: &Firmware,
    options: &Options,
    cancel: &Arc<AtomicBool>,
    emit: &mut dyn FnMut(Port, Event),
) -> Vec<(Port, Result<(), String>)> {
    #[cfg(windows)]
    {
        let cancel_open = cancel.clone();
        run_many_with_policy(
            ports,
            firmware,
            options,
            cancel,
            true,
            move |port| {
                Ok(Box::new(crate::usb::UsbWire::open(
                    port,
                    cancel_open.clone(),
                )?))
            },
            emit,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (firmware, options, cancel, emit);
        ports
            .into_iter()
            .map(|port| {
                (
                    port,
                    Err("native AW flashing is available on Windows only".into()),
                )
            })
            .collect()
    }
}

/// Flash a standalone raw disk image block-by-block onto one or more devices
/// using `boot_firmware` (`IMAGEWTY`) for FEL DRAM init and U-Boot/FES boot,
/// matching OpenixCLI `raw` mode.
pub fn run_raw_many(
    ports: Vec<Port>,
    boot_firmware: &Firmware,
    raw_image: &RawImage,
    options: &RawOptions,
    cancel: &Arc<AtomicBool>,
    emit: &mut dyn FnMut(Port, Event),
) -> Vec<(Port, Result<(), String>)> {
    #[cfg(windows)]
    {
        let cancel_open = cancel.clone();
        run_raw_many_with(
            ports,
            boot_firmware,
            raw_image,
            options,
            cancel,
            move |port| {
                Ok(Box::new(crate::usb::UsbWire::open(
                    port,
                    cancel_open.clone(),
                )?))
            },
            emit,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (boot_firmware, raw_image, options, cancel, emit);
        ports
            .into_iter()
            .map(|port| {
                (
                    port,
                    Err("native AW flashing is available on Windows only".into()),
                )
            })
            .collect()
    }
}

pub(crate) fn run_raw_many_with<F>(
    ports: Vec<Port>,
    boot_firmware: &Firmware,
    raw_image: &RawImage,
    options: &RawOptions,
    cancel: &AtomicBool,
    open: F,
    emit: &mut dyn FnMut(Port, Event),
) -> Vec<(Port, Result<(), String>)>
where
    F: Fn(Port) -> Result<Box<dyn Wire>, String> + Sync,
{
    if ports.len() > 8
        || ports.is_empty()
        || ports.iter().any(|port| port.path.is_empty())
        || ports.iter().collect::<std::collections::HashSet<_>>().len() != ports.len()
    {
        return ports
            .into_iter()
            .map(|port| (port, Err("Invalid or duplicate USB target".into())))
            .collect();
    }
    let (sender, receiver) = mpsc::sync_channel::<(Port, Event)>(128);
    let mut results = Vec::new();
    thread::scope(|scope| {
        let handles: Vec<_> = ports
            .into_iter()
            .map(|port| {
                let sender = sender.clone();
                let open = &open;
                (
                    port.clone(),
                    scope.spawn(move || {
                        let result = check_cancel(cancel)
                            .and_then(|_| open(port.clone()))
                            .and_then(|mut wire| {
                                if wire.port() != &port {
                                    return Err("USB target changed".into());
                                }
                                run_raw_with_wire(
                                    wire.as_mut(),
                                    boot_firmware,
                                    raw_image,
                                    options,
                                    cancel,
                                    &mut |event| {
                                        let _ = sender.send((port.clone(), event));
                                    },
                                )
                            });
                        if let Err(error) = &result {
                            let _ = sender.send((port.clone(), Event::Error(error.clone())));
                        }
                        let _ = sender.send((port, Event::Finished(result.is_ok())));
                        result
                    }),
                )
            })
            .collect();
        drop(sender);
        while let Ok((port, event)) = receiver.recv() {
            emit(port, event);
        }
        for (port, handle) in handles {
            results.push((
                port,
                handle
                    .join()
                    .unwrap_or_else(|_| Err("device worker panicked".into())),
            ));
        }
    });
    results
}

#[cfg(test)]
pub(crate) fn run_many_with<F>(
    ports: Vec<Port>,
    firmware: &Firmware,
    options: &Options,
    cancel: &AtomicBool,
    open: F,
    emit: &mut dyn FnMut(Port, Event),
) -> Vec<(Port, Result<(), String>)>
where
    F: Fn(Port) -> Result<Box<dyn Wire>, String> + Sync,
{
    run_many_with_policy(ports, firmware, options, cancel, false, open, emit)
}

fn run_many_with_policy<F>(
    ports: Vec<Port>,
    firmware: &Firmware,
    options: &Options,
    cancel: &AtomicBool,
    require_fel: bool,
    open: F,
    emit: &mut dyn FnMut(Port, Event),
) -> Vec<(Port, Result<(), String>)>
where
    F: Fn(Port) -> Result<Box<dyn Wire>, String> + Sync,
{
    if ports.len() > 8
        || ports.is_empty()
        || ports.iter().any(|port| port.path.is_empty())
        || ports.iter().collect::<std::collections::HashSet<_>>().len() != ports.len()
    {
        return ports
            .into_iter()
            .map(|port| (port, Err("Invalid or duplicate USB target".into())))
            .collect();
    }
    let (sender, receiver) = mpsc::sync_channel::<(Port, Event)>(128);
    let mut results = Vec::new();
    thread::scope(|scope| {
        let handles: Vec<_> = ports
            .into_iter()
            .map(|port| {
                let sender = sender.clone();
                let open = &open;
                (
                    port.clone(),
                    scope.spawn(move || {
                        let result = check_cancel(cancel)
                            .and_then(|_| open(port.clone()))
                            .and_then(|mut wire| {
                                if wire.port() != &port {
                                    return Err("USB target changed".into());
                                }
                                if require_fel && wire.device_mode() != Some(DeviceMode::Fel) {
                                    return Err(
                                        "automatic flashing requires a device in FEL mode".into()
                                    );
                                }
                                run_with_wire(
                                    wire.as_mut(),
                                    firmware,
                                    options,
                                    cancel,
                                    &mut |event| {
                                        let _ = sender.send((port.clone(), event));
                                    },
                                )
                            });
                        if let Err(error) = &result {
                            let _ = sender.send((port.clone(), Event::Error(error.clone())));
                        }
                        let _ = sender.send((port, Event::Finished(result.is_ok())));
                        result
                    }),
                )
            })
            .collect();
        drop(sender);
        while let Ok((port, event)) = receiver.recv() {
            emit(port, event);
        }
        for (port, handle) in handles {
            results.push((
                port,
                handle
                    .join()
                    .unwrap_or_else(|_| Err("device worker panicked".into())),
            ));
        }
    });
    results
}

pub(crate) fn run_with_wire(
    wire: &mut dyn Wire,
    firmware: &Firmware,
    options: &Options,
    cancel: &AtomicBool,
    emit: &mut dyn FnMut(Event),
) -> Result<(), String> {
    emit(Event::Stage(Stage::Detect));
    let issues = firmware.verify();
    if !issues.is_empty() {
        return Err(format!("firmware check failed: {}", issues.join("; ")));
    }
    let parts = firmware.partition_slice()?;
    let selection = select_partitions(parts, firmware, options)?;
    let selected = selection.parts;
    let write_boot0 = selection.write_boot0;
    let write_boot1 = selection.write_boot1;
    let write_boot = write_boot0 || write_boot1;
    let is_selected = matches!(options.mode, Mode::Selected(_));
    let is_keep_data = matches!(options.mode, Mode::KeepData);
    let preserve_layout = is_selected || is_keep_data;
    if selected.is_empty() && !write_boot {
        return Err("no partition selected".into());
    }
    let mut plan =
        Vec::with_capacity(selected.len() + usize::from(write_boot0) + usize::from(write_boot1));
    if write_boot0 {
        plan.push("boot0".into());
    }
    if write_boot1 {
        plan.push("boot1".into());
    }
    plan.extend(selected.iter().map(|part| part.name.clone()));
    emit(Event::PartitionPlan(plan));
    let mbr = firmware.mbr()?;
    if !mbr.len().is_multiple_of(16384) || mbr.len() > 65536 {
        return Err("unsupported MBR size".into());
    }
    for copy in mbr.as_chunks::<16384>().0 {
        if crc32fast::hash(&copy[4..]) != u32::from_le_bytes(copy[..4].try_into().unwrap())
            || copy[8..16] != *b"softw411"
            || copy[24..15392] != mbr[24..15392]
        {
            return Err("invalid or inconsistent MBR copies".into());
        }
    }
    let mut total = 0u64;
    for part in &selected {
        check_cancel(cancel)?;
        part.entry.as_ref().ok_or("missing partition payload")?;
        if part.start_sector > u64::from(u32::MAX)
            || part
                .start_sector
                .checked_add(part.sectors)
                .is_none_or(|end| end > u64::from(u32::MAX))
        {
            return Err(format!(
                "{}: unsupported partition address or encoding",
                part.name
            ));
        }
        total = total.saturating_add(part.transfer_bytes);
    }
    enter_fes(wire, firmware, cancel, emit)?;
    emit(Event::Stage(Stage::Query));
    let storage = query_u32(wire, FES_QUERY_STORAGE, 4)?;
    let secure = query_u32(wire, FES_QUERY_SECURE, 4)?;
    let sectors = query_u32(wire, FES_FLASH_SIZE, 4)?;
    let capacity = u64::from(sectors).saturating_mul(512);
    emit(Event::DeviceInfo {
        storage: storage_name(storage).to_string(),
        secure: boot_mode_name(secure).to_string(),
        capacity,
    });
    emit(Event::Info(format!(
        "storage={} ({storage}) secure={} ({secure}) capacity={capacity} bytes",
        storage_name(storage),
        boot_mode_name(secure)
    )));
    validate_device(storage, secure)?;
    let max_end = parts
        .iter()
        .map(|part| {
            let payload_len = part
                .expanded_size
                .unwrap_or_else(|| part.entry.as_ref().map_or(0, |e| e.original));
            let needed = if part.size > 0 {
                part.size
            } else {
                payload_len
            };
            part.offset.saturating_add(needed)
        })
        .max()
        .unwrap_or_default();
    if capacity == 0 || max_end > capacity {
        return Err(format!(
            "firmware requires {max_end} bytes but device reports {capacity} bytes"
        ));
    }
    let boot_images = if write_boot {
        load_boot_images_filtered(
            firmware,
            storage,
            secure,
            write_boot0,
            write_boot1,
            wire.is_image(),
        )?
    } else {
        Vec::new()
    };
    let boot_bytes: u64 = boot_images.iter().map(|(_, data)| data.len() as u64).sum();
    total = total.checked_add(boot_bytes).ok_or("image size overflow")?;
    if !preserve_layout {
        emit(Event::Stage(Stage::Erase));
        let erase = match options.mode {
            Mode::EraseLogical => 1u32,
            Mode::EraseAll => 0x12,
            _ => return Err("invalid erase mode".into()),
        };
        let mut flag = [0u8; 16];
        flag[..4].copy_from_slice(&erase.to_le_bytes());
        write_tag(wire, &flag, TAG_ERASE, cancel)?;
        confirm_status(wire, TAG_ERASE, "erase flag", 100, cancel)?;
        emit(Event::Stage(Stage::WriteMbr));
        write_tag(wire, &mbr, TAG_MBR, cancel)?;
        confirm_status(wire, TAG_MBR, "MBR", 30, cancel)?;
    }
    check_cancel(cancel)?;
    let mut written = 0u64;
    let combined_partition_session = preserve_layout && !write_boot && !selected.is_empty();
    if preserve_layout && !selected.is_empty() && !combined_partition_session {
        let target = logical_fes_target(storage)?;
        wire.fes_query(FES_FLASH_SET_ON, &[0u8; 4], 0)?;
        let validation = read_live_layout(wire, target, sectors, emit)
            .and_then(|live| validate_live_layout(&live, parts, &selected, is_keep_data));
        let close = wire.fes_query(FES_FLASH_SET_OFF, &[0u8; 4], 0);
        validation?;
        close?;
    }
    if write_boot {
        emit(Event::Stage(Stage::WriteBoot));
        for (tag, data) in boot_images {
            if tag == TAG_BOOT1 {
                emit(Event::Partition("boot1".into()));
            } else if tag == TAG_BOOT0 {
                emit(Event::Partition("boot0".into()));
            }
            let len = data.len() as u64;
            write_tag(wire, &data, tag, cancel)?;
            confirm_status(wire, tag, "boot image", 30, cancel)?;
            written = written.saturating_add(len);
            if total > 0 {
                emit(Event::Progress { written, total });
            }
        }
    }
    if !selected.is_empty() {
        let live_target = if combined_partition_session {
            Some(logical_fes_target(storage)?)
        } else {
            None
        };
        wire.fes_query(FES_FLASH_SET_ON, &[0u8; 4], 0)?;
        let result = (|| -> Result<(), String> {
            if let Some(target) = live_target {
                let live = read_live_layout(wire, target, sectors, emit)?;
                validate_live_layout(&live, parts, &selected, is_keep_data)?;
            }
            emit(Event::Stage(Stage::WritePartitions));
            for part in &selected {
                check_cancel(cancel)?;
                emit(Event::Partition(part.name.clone()));
                let entry = part
                    .entry
                    .as_ref()
                    .ok_or_else(|| format!("{} has no image", part.name))?;
                let max_bytes = if part.size > 0 {
                    part.size
                } else {
                    capacity.saturating_sub(part.offset)
                };
                stream_partition(
                    wire,
                    firmware,
                    part,
                    entry,
                    max_bytes,
                    options.verify,
                    verify_window_bytes(storage),
                    &mut written,
                    total,
                    cancel,
                    emit,
                )?;
            }
            Ok(())
        })();
        let close = wire.fes_query(FES_FLASH_SET_OFF, &[0u8; 4], 0);
        result?;
        close?;
    }
    check_cancel(cancel)?;
    match options.post_action {
        PostAction::Reboot => {
            emit(Event::Stage(Stage::Reboot));
            wire.fes_tool_mode(1, 2)?;
        }
        PostAction::PowerOff => {
            emit(Event::Stage(Stage::Reboot));
            wire.fes_tool_mode(1, 3)?;
        }
        PostAction::KeepInFes => {}
    }
    emit(Event::Stage(Stage::Done));
    Ok(())
}

fn enter_fes(
    wire: &mut dyn Wire,
    firmware: &Firmware,
    cancel: &AtomicBool,
    emit: &mut dyn FnMut(Event),
) -> Result<(), String> {
    check_cancel(cancel)?;
    let port = wire.port().clone();
    let mode = wire.mode()?;
    if mode == 1 {
        emit(Event::Stage(Stage::DramInit));
        init_dram(wire, firmware, cancel)?;
        emit(Event::Stage(Stage::LoadUboot));
        load_uboot(wire, firmware, cancel)?;
        emit(Event::Stage(Stage::WaitFes));
        wire.reconnect_fes(&port, Duration::from_secs(45), cancel)?;
    } else if mode != 2 {
        return Err(format!("unsupported device mode {mode}"));
    }
    check_cancel(cancel)?;
    if wire.port() != &port || wire.mode()? != 2 {
        return Err("device did not enter FES mode".into());
    }
    Ok(())
}

fn run_raw_with_wire(
    wire: &mut dyn Wire,
    boot_firmware: &Firmware,
    raw_image: &RawImage,
    options: &RawOptions,
    cancel: &AtomicBool,
    emit: &mut dyn FnMut(Event),
) -> Result<(), String> {
    emit(Event::Stage(Stage::Detect));
    check_cancel(cancel)?;
    let raw_size = raw_image.size();
    let raw_sectors = raw_size.div_ceil(512);

    let target = boot_firmware.soc_id()?;
    let device = wire.fel_soc_id();
    let allowed = target
        .zip(device)
        .map_or(options.allow_unknown_soc, |(a, b)| a == b);
    emit(Event::Compatibility {
        firmware: target,
        device,
        allowed,
    });
    if !allowed {
        return Err(match (target, device) {
            (Some(a), Some(b)) => format!("firmware SoC 0x{a:04x} differs from FEL SoC 0x{b:04x}"),
            _ => "SoC compatibility unknown, manual confirmation required".into(),
        });
    }
    enter_fes(wire, boot_firmware, cancel, emit)?;
    emit(Event::Stage(Stage::Query));
    let storage = query_u32(wire, FES_QUERY_STORAGE, 4)?;
    let secure = query_u32(wire, FES_QUERY_SECURE, 4)?;
    let sectors = query_u32(wire, FES_FLASH_SIZE, 4)?;
    let capacity = u64::from(sectors).saturating_mul(512);
    emit(Event::DeviceInfo {
        storage: storage_name(storage).to_string(),
        secure: boot_mode_name(secure).to_string(),
        capacity,
    });
    emit(Event::Info(format!(
        "storage={} ({storage}) secure={} ({secure}) capacity={capacity} bytes",
        storage_name(storage),
        boot_mode_name(secure)
    )));
    validate_device(storage, secure)?;
    if capacity == 0 || raw_size > capacity {
        return Err(format!(
            "raw image requires {raw_size} bytes but device reports {capacity} bytes"
        ));
    }

    let logic_offset = if options.command_mode {
        0u64
    } else if let Some(offset) = options.logic_offset {
        offset
    } else if storage == STORAGE_SPINOR {
        2106
    } else {
        40960
    };
    if logic_offset.saturating_add(raw_sectors) > u64::from(u32::MAX) {
        return Err("raw partition exceeds the FES sector limit".into());
    }
    let virtual_mbr = build_virtual_sunxi_mbr(logic_offset, raw_sectors);

    emit(Event::Stage(Stage::Erase));
    let mut flag = [0u8; 16];
    flag[..4].copy_from_slice(&0x12u32.to_le_bytes());
    write_tag(wire, &flag, TAG_ERASE, cancel)?;
    confirm_status(wire, TAG_ERASE, "erase flag", 100, cancel)?;

    emit(Event::Stage(Stage::WriteMbr));
    write_tag(wire, &virtual_mbr, TAG_MBR, cancel)?;
    confirm_status(wire, TAG_MBR, "virtual MBR", 30, cancel)?;

    emit(Event::Stage(Stage::WritePartitions));
    emit(Event::PartitionPlan(vec!["raw".into()]));
    emit(Event::Partition("raw".into()));
    let verify_window = verify_window_bytes(storage);
    wire.fes_query(FES_FLASH_SET_ON, &[0u8; 4], 0)?;
    let write_result = (|| -> Result<(), String> {
        let mut buf = vec![0u8; FLASH_CHUNK_BYTES];
        let mut written = 0u64;
        let mut checksum = Checksum::default();
        let mut checksums = Vec::new();
        while written < raw_size {
            check_cancel(cancel)?;
            let got = (raw_size - written).min(buf.len() as u64) as usize;
            raw_image.read_at(written, &mut buf[..got])?;
            let padded = got.div_ceil(512) * 512;
            if padded > got {
                buf[got..padded].fill(0);
            }
            let sector = u32::try_from(written / 512).map_err(|_| "sector overflow")?;
            let finish = written + got as u64 >= raw_size;
            wire.fes_chunk(&buf[..padded], sector, TAG_FLASH, finish)?;
            written += got as u64;
            if options.verify {
                checksum.update(&buf[..padded]);
                if finish || written.is_multiple_of(verify_window) {
                    checksums.push(std::mem::take(&mut checksum).finalize());
                }
            }
            emit(Event::Progress {
                written,
                total: raw_size,
            });
        }
        if options.verify {
            emit(Event::Stage(Stage::Verify));
            let verify_total = raw_sectors * 512;
            let multi_segment = checksums.len() > 1;
            let mut offset = 0;
            for expected in checksums {
                check_cancel(cancel)?;
                let bytes = (verify_total - offset).min(verify_window);
                let sector = (offset / 512) as u32;
                let response = wire.fes_verify(sector, bytes)?;
                verify_response(response, expected, &format!("raw sector {sector}"))?;
                offset += bytes;
                if multi_segment {
                    emit(Event::VerifyProgress {
                        verified: offset,
                        total: verify_total,
                    });
                }
            }
        } else {
            emit(Event::Warning(
                "raw image written without verification".into(),
            ));
        }
        Ok(())
    })();
    let close = wire.fes_query(FES_FLASH_SET_OFF, &[0u8; 4], 0);
    write_result?;
    close?;

    check_cancel(cancel)?;
    match options.post_action {
        PostAction::Reboot => {
            emit(Event::Stage(Stage::Reboot));
            wire.fes_tool_mode(1, 2)?;
        }
        PostAction::PowerOff => {
            emit(Event::Stage(Stage::Reboot));
            wire.fes_tool_mode(1, 3)?;
        }
        PostAction::KeepInFes => {}
    }
    emit(Event::Stage(Stage::Done));
    Ok(())
}

/// Build a 4-copy 64 KiB virtual Sunxi MBR with one `"raw"` partition entry.
pub(crate) fn build_virtual_sunxi_mbr(start_sector: u64, sectors: u64) -> Vec<u8> {
    const MBR_COPY: usize = 16 * 1024;
    let mut mbr = vec![0u8; MBR_COPY * 4];
    for copy in 0..4usize {
        let slot = &mut mbr[copy * MBR_COPY..(copy + 1) * MBR_COPY];
        slot[4..8].copy_from_slice(&0x0000_0200u32.to_le_bytes()); // version
        slot[8..16].copy_from_slice(b"softw411");
        slot[16..20].copy_from_slice(&4u32.to_le_bytes()); // copy_count
        slot[20..24].copy_from_slice(&(copy as u32).to_le_bytes()); // index
        slot[24..28].copy_from_slice(&1u32.to_le_bytes()); // part_count = 1
        // Partition entry 0 at offset 32 (128 bytes each):
        let entry = &mut slot[32..32 + 128];
        entry[0..4].copy_from_slice(&((start_sector >> 32) as u32).to_le_bytes());
        entry[4..8].copy_from_slice(&(start_sector as u32).to_le_bytes());
        entry[8..12].copy_from_slice(&((sectors >> 32) as u32).to_le_bytes());
        entry[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
        entry[32..35].copy_from_slice(b"raw");
        let crc = crc32fast::hash(&slot[4..]);
        slot[0..4].copy_from_slice(&crc.to_le_bytes());
    }
    mbr
}

fn validate_device(storage: u32, secure: u32) -> Result<(), String> {
    if !matches!(
        storage,
        STORAGE_NAND
            | STORAGE_SDCARD
            | STORAGE_EMMC
            | STORAGE_SPINOR
            | STORAGE_EMMC3
            | STORAGE_SPINAND
            | STORAGE_SD1
            | STORAGE_EMMC0
            | STORAGE_UFS
    ) || !matches!(secure, BOOT_MODE_NORMAL | BOOT_MODE_TOC | BOOT_MODE_PKG)
    {
        return Err(format!(
            "unsupported storage or boot mode: {storage}/{secure}"
        ));
    }
    Ok(())
}

fn logical_fes_target(storage: u32) -> Result<ConvertTarget, String> {
    match storage {
        STORAGE_EMMC | STORAGE_EMMC3 | STORAGE_EMMC0 => Ok(ConvertTarget::Emmc),
        STORAGE_SDCARD | STORAGE_SD1 => Ok(ConvertTarget::SdCard),
        STORAGE_UFS => Ok(ConvertTarget::Ufs),
        _ => Err(format!(
            "live partition layout verification is not supported on {} storage",
            storage_name(storage)
        )),
    }
}

fn storage_name(storage: u32) -> &'static str {
    match storage {
        STORAGE_NAND => "NAND",
        STORAGE_SDCARD => "SD",
        STORAGE_EMMC => "eMMC",
        STORAGE_SPINOR => "SPI NOR",
        STORAGE_EMMC3 => "eMMC3",
        STORAGE_SPINAND => "SPI NAND",
        STORAGE_SD1 => "SD1",
        STORAGE_EMMC0 => "eMMC0",
        STORAGE_UFS => "UFS",
        _ => "Unknown",
    }
}

fn boot_mode_name(secure: u32) -> &'static str {
    match secure {
        BOOT_MODE_NORMAL => "Normal",
        BOOT_MODE_TOC => "TOC",
        BOOT_MODE_PKG => "BootPackage",
        _ => "Unknown",
    }
}

fn read_live_layout(
    wire: &mut dyn Wire,
    target: ConvertTarget,
    sectors: u32,
    emit: &mut dyn FnMut(Event),
) -> Result<Vec<MbrPartition>, String> {
    let mut args = [0u8; 12];
    args[4..8].copy_from_slice(&(GPT_READ_SIZE as u32).to_le_bytes());
    args[8..].copy_from_slice(&(TAG_FLASH | 0x10000).to_le_bytes());
    let live = wire.fes_query(FES_UP, &args, GPT_READ_SIZE)?;
    if live.len() != GPT_READ_SIZE {
        return Err(format!(
            "short device partition table read: {} bytes",
            live.len()
        ));
    }
    if &live[8..16] == b"softw411" {
        let mbr = &live[..MBR_SIZE];
        if crc32fast::hash(&mbr[4..]) != u32::from_le_bytes(mbr[..4].try_into().unwrap()) {
            return Err("device Sunxi MBR checksum mismatch".into());
        }
        let parts = parse_mbr(mbr)?;
        emit(Event::Info(format!(
            "device layout=Sunxi MBR partitions={}",
            parts.len()
        )));
        return Ok(parts);
    }
    if live.iter().all(|byte| *byte == 0) || live.iter().all(|byte| *byte == 0xff) {
        return Err(format!(
            "empty device partition table at FES sector 0 (all {:#04x})",
            live[0]
        ));
    }
    let offset = target.logic_offset_sectors();
    let parts = parse_gpt(&live, offset, u64::from(sectors))?;
    emit(Event::Info(format!(
        "device layout=GPT partitions={} logical_offset={offset} sectors",
        parts.len()
    )));
    Ok(parts)
}

fn validate_live_layout(
    live_parts: &[MbrPartition],
    firmware_parts: &[Partition],
    selected: &[&Partition],
    is_keep_data: bool,
) -> Result<(), String> {
    let mut names = std::collections::HashSet::new();
    for part in live_parts {
        if !names.insert(part.name.to_ascii_lowercase()) {
            return Err(format!("duplicate device partition name: {}", part.name));
        }
    }
    for part in selected {
        if is_keep_data && part.keep_data {
            return Err(format!(
                "refusing to overwrite protected partition {} in KeepData mode",
                part.name
            ));
        }
        let Some(live_part) = live_parts
            .iter()
            .find(|candidate| candidate.name.eq_ignore_ascii_case(&part.name))
        else {
            return Err(format!(
                "device partition layout is missing partition {}",
                part.name
            ));
        };
        if is_keep_data && live_part.keydata {
            return Err(format!("device marks partition {} as protected", part.name));
        }
        if live_part.start_sector != part.start_sector {
            return Err(format!(
                "device partition {} starts at sector {}, expected {}",
                part.name, live_part.start_sector, part.start_sector
            ));
        }
        let required_bytes = part
            .expanded_size
            .unwrap_or_else(|| part.entry.as_ref().map_or(0, |entry| entry.original));
        let write_sectors = required_bytes.div_ceil(512);
        if part.sectors > 0 && live_part.sectors != part.sectors {
            return Err(format!(
                "device partition {} has {} sectors, expected {}",
                part.name, live_part.sectors, part.sectors
            ));
        }
        let live_bytes = live_part.sectors.saturating_mul(512);
        if live_part.sectors == 0 || live_bytes < required_bytes {
            return Err(format!(
                "device partition {} capacity ({live_bytes} bytes) is smaller than image ({required_bytes} bytes)",
                part.name
            ));
        }
        let write_end = part
            .start_sector
            .checked_add(write_sectors)
            .ok_or("partition sector range overflow")?;
        for other in live_parts {
            if other.name.eq_ignore_ascii_case(&part.name) || other.sectors == 0 {
                continue;
            }
            let other_end = other.start_sector.saturating_add(other.sectors);
            if part.start_sector < other_end && other.start_sector < write_end {
                return Err(format!(
                    "write range for {} overlaps live partition {}",
                    part.name, other.name
                ));
            }
        }
    }
    if is_keep_data {
        for protected in firmware_parts.iter().filter(|part| part.keep_data) {
            if selected
                .iter()
                .any(|part| part.name.eq_ignore_ascii_case(&protected.name))
            {
                return Err(format!(
                    "protected partition {} cannot be written in KeepData mode",
                    protected.name
                ));
            }
        }
    }
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("cancelled".into())
    } else {
        Ok(())
    }
}

fn sleep_cancellable(duration: Duration, cancel: &AtomicBool) -> Result<(), String> {
    let deadline = Instant::now() + duration;
    loop {
        check_cancel(cancel)?;
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(());
        };
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

struct SelectedTargets<'a> {
    parts: Vec<&'a Partition>,
    write_boot0: bool,
    write_boot1: bool,
}

fn select_partitions<'a>(
    parts: &'a [Partition],
    firmware: &Firmware,
    options: &Options,
) -> Result<SelectedTargets<'a>, String> {
    match &options.mode {
        Mode::Selected(names) => {
            let boot_components = firmware.boot_components();
            let mut out = Vec::new();
            let mut write_boot0 = false;
            let mut write_boot1 = false;
            for name in names {
                if let Some(part) = parts.iter().find(|p| p.name.eq_ignore_ascii_case(name)) {
                    if part.entry.is_none() {
                        return Err(format!("{name} has no image in firmware"));
                    }
                    if !out
                        .iter()
                        .any(|p: &&Partition| p.name.eq_ignore_ascii_case(name))
                    {
                        out.push(part);
                    }
                } else if name.eq_ignore_ascii_case("boot0")
                    && boot_components.iter().any(|b| b.name == "boot0")
                {
                    write_boot0 = true;
                } else if name.eq_ignore_ascii_case("boot1")
                    && boot_components.iter().any(|b| b.name == "boot1")
                {
                    write_boot1 = true;
                } else {
                    return Err(format!("unknown partition {name}"));
                }
            }
            Ok(SelectedTargets {
                parts: out,
                write_boot0,
                write_boot1,
            })
        }
        Mode::KeepData => Ok(SelectedTargets {
            parts: parts
                .iter()
                .filter(|p| p.entry.is_some() && !p.keep_data)
                .collect(),
            write_boot0: true,
            write_boot1: true,
        }),
        Mode::EraseLogical | Mode::EraseAll => Ok(SelectedTargets {
            parts: parts.iter().filter(|p| p.entry.is_some()).collect(),
            write_boot0: true,
            write_boot1: true,
        }),
    }
}

fn query_u32(wire: &mut dyn Wire, cmd: u32, len: usize) -> Result<u32, String> {
    let data = wire.fes_query(cmd, &[], len)?;
    let bytes: [u8; 4] = data
        .get(..4)
        .ok_or_else(|| format!("short response to FES command 0x{cmd:04x}"))?
        .try_into()
        .unwrap();
    Ok(u32::from_le_bytes(bytes))
}

fn init_dram(wire: &mut dyn Wire, firmware: &Firmware, cancel: &AtomicBool) -> Result<(), String> {
    let fes_entry = firmware
        .entry("fes1.fex")
        .or_else(|| firmware.entry("fes.fex"))
        .or_else(|| firmware.entries().iter().find(|e| e.main_type == "FES"))
        .ok_or("firmware has no FES image for DRAM initialization")?;
    let fes = firmware.read_entry(fes_entry)?;
    if fes.len() < 36 || &fes[4..12] != b"eGON.BT0" {
        return Err("invalid FES boot0 header".into());
    }
    let ret_addr = u32::from_le_bytes(fes[28..32].try_into().unwrap());
    let run_addr = u32::from_le_bytes(fes[32..36].try_into().unwrap());
    wire.fel_write(ret_addr, &[0u8; 136])?;
    wire.fel_write(run_addr, &fes)?;
    wire.fel_exec(run_addr)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last_error = None;
    loop {
        check_cancel(cancel)?;
        match wire.fel_read(ret_addr, 136) {
            Ok(data) if data.len() >= 4 => {
                let flag = u32::from_le_bytes(data[..4].try_into().unwrap());
                if flag == 1 {
                    return Err("DRAM initialization failed".into());
                }
                if flag > 1 {
                    return Ok(());
                }
            }
            Ok(_) => {
                last_error = Some("short DRAM status read".to_string());
            }
            Err(error) => {
                if error == "cancelled" {
                    return Err(error);
                }
                last_error = Some(error);
            }
        }
        if Instant::now() >= deadline {
            return Err(match last_error {
                Some(error) => format!("DRAM initialization timed out ({error})"),
                None => "DRAM initialization timed out".into(),
            });
        }
        sleep_cancellable(Duration::from_millis(50), cancel)?;
    }
}

fn load_uboot(wire: &mut dyn Wire, firmware: &Firmware, cancel: &AtomicBool) -> Result<(), String> {
    let entry = firmware
        .entry("u-boot.fex")
        .or_else(|| firmware.entry("uboot.fex"))
        .or_else(|| firmware.find_subtype("UBOOT_0000000000"))
        .ok_or("firmware has no U-Boot for FEL loading")?;
    let mut uboot = firmware.read_entry(entry)?;
    if uboot.len() < 228 || &uboot[4..12] != b"uboot\0\0\0" {
        return Err("invalid U-Boot header".into());
    }
    let run = u32::from_le_bytes(uboot[44..48].try_into().unwrap());
    uboot[224..228].copy_from_slice(&0x10u32.to_le_bytes());
    let dtb = firmware
        .device_tree()
        .map(|e| firmware.read_entry(e))
        .transpose()?;
    let sys_entry = firmware
        .entry("sys_config_bin.fex")
        .or_else(|| firmware.entry("sys_config.bin"))
        .or_else(|| firmware.find_subtype("SYS_CONFIG_BIN00"))
        .ok_or("firmware has no sys_config_bin for FEL boot")?;
    let sys = firmware.read_entry(sys_entry)?;
    if sys.len() > 512 * 1024 || dtb.as_ref().is_some_and(|d| d.len() > 1024 * 1024) {
        return Err("U-Boot configuration exceeds memory slot".into());
    }
    if let Some(dtb) = dtb {
        wire.fel_write(
            run.checked_add(2 * 1024 * 1024).ok_or("address overflow")?,
            &dtb,
        )?;
    }
    wire.fel_write(
        run.checked_add(3 * 1024 * 1024).ok_or("address overflow")?,
        &sys,
    )?;
    let board = firmware
        .entry("board_config.fex")
        .or_else(|| firmware.find_subtype("BOARD_CONFIG_BIN"))
        .map(|e| firmware.read_entry(e))
        .transpose()?;
    if let Some(board) = board {
        if board.len() > 512 * 1024 {
            return Err("board config exceeds memory slot".into());
        }
        wire.fel_write(
            run.checked_add(3 * 1024 * 1024 + 512 * 1024)
                .ok_or("address overflow")?,
            &board,
        )?;
    }
    check_cancel(cancel)?;
    wire.fel_write(run, &uboot)?;
    wire.fel_exec(run)
}

fn write_tag(
    wire: &mut dyn Wire,
    data: &[u8],
    tag: u32,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut offset = 0u64;
    loop {
        check_cancel(cancel)?;
        let take = (data.len() as u64 - offset).min(64 * 1024) as usize;
        let finish = offset + take as u64 >= data.len() as u64;
        wire.fes_chunk(
            &data[offset as usize..offset as usize + take],
            offset as u32,
            tag,
            finish,
        )?;
        offset += take as u64;
        if finish {
            break;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VerifySegment {
    offset: u64,
    len: u64,
    expected: u32,
}

#[allow(clippy::too_many_arguments)]
fn stream_partition(
    wire: &mut dyn Wire,
    firmware: &Firmware,
    part: &Partition,
    entry: &Entry,
    max_bytes: u64,
    verify: bool,
    verify_window: u64,
    written: &mut u64,
    total: u64,
    cancel: &AtomicBool,
    emit: &mut dyn FnMut(Event),
) -> Result<(), String> {
    let base_sector =
        u32::try_from(part.start_sector).map_err(|_| "partition address exceeds FES limit")?;
    let mut reader = firmware.open_entry(entry)?;
    let mut pending: Vec<u8> = Vec::with_capacity(FLASH_CHUNK_BYTES);
    let mut chunk_start = 0u64;
    let mut stream_offset = 0u64;
    let mut window_start: Option<u64> = None;
    let mut window_bytes = 0u64;
    let mut window_checksum = Checksum::default();
    let mut verify_segments: Vec<VerifySegment> = Vec::new();

    let close_verify_window =
        |window_start: &mut Option<u64>,
         window_bytes: &mut u64,
         window_checksum: &mut Checksum,
         verify_segments: &mut Vec<VerifySegment>| {
            let expected = std::mem::take(window_checksum).finalize();
            let len = std::mem::take(window_bytes);
            if let Some(offset) = window_start.take()
                && len > 0
            {
                verify_segments.push(VerifySegment {
                    offset,
                    len,
                    expected,
                });
            }
        };

    let flush_pending = |wire: &mut dyn Wire,
                         pending: &mut Vec<u8>,
                         chunk_start: u64,
                         finish: bool,
                         window_start: &mut Option<u64>,
                         window_bytes: &mut u64,
                         window_checksum: &mut Checksum,
                         verify_segments: &mut Vec<VerifySegment>,
                         written: &mut u64,
                         emit: &mut dyn FnMut(Event)|
     -> Result<(), String> {
        if pending.is_empty() {
            return Ok(());
        }
        check_cancel(cancel)?;
        if chunk_start.saturating_add(pending.len() as u64) > max_bytes {
            return Err("write exceeds partition".into());
        }
        let addr = base_sector
            .checked_add(u32::try_from(chunk_start / 512).map_err(|_| "sector overflow")?)
            .ok_or("partition sector address overflow")?;
        wire.fes_chunk(pending, addr, TAG_FLASH, finish)?;
        if verify {
            if window_start.is_none() {
                *window_start = Some(chunk_start);
            }
            window_checksum.update(pending);
            *window_bytes += pending.len() as u64;
            if *window_bytes >= verify_window {
                close_verify_window(window_start, window_bytes, window_checksum, verify_segments);
            }
        }
        *written += pending.len() as u64;
        emit(Event::Progress {
            written: *written,
            total,
        });
        pending.clear();
        Ok(())
    };

    let finish_run = |wire: &mut dyn Wire,
                      pending: &mut Vec<u8>,
                      chunk_start: u64,
                      window_start: &mut Option<u64>,
                      window_bytes: &mut u64,
                      window_checksum: &mut Checksum,
                      verify_segments: &mut Vec<VerifySegment>,
                      written: &mut u64,
                      emit: &mut dyn FnMut(Event)|
     -> Result<(), String> {
        flush_pending(
            wire,
            pending,
            chunk_start,
            true,
            window_start,
            window_bytes,
            window_checksum,
            verify_segments,
            written,
            emit,
        )?;
        if verify {
            close_verify_window(window_start, window_bytes, window_checksum, verify_segments);
        }
        Ok(())
    };

    let logical_len =
        sparse::stream_segments(&mut reader, 0, entry.original, |segment| match segment {
            sparse::Segment::Data {
                offset: at,
                mut data,
            } => {
                check_cancel(cancel)?;
                if pending.is_empty() {
                    chunk_start = at;
                    stream_offset = at;
                }
                while !data.is_empty() {
                    if pending.len() == FLASH_CHUNK_BYTES {
                        flush_pending(
                            wire,
                            &mut pending,
                            chunk_start,
                            false,
                            &mut window_start,
                            &mut window_bytes,
                            &mut window_checksum,
                            &mut verify_segments,
                            written,
                            emit,
                        )?;
                        chunk_start = stream_offset;
                    }
                    let take = data.len().min(FLASH_CHUNK_BYTES - pending.len());
                    pending.extend_from_slice(&data[..take]);
                    stream_offset += take as u64;
                    data = &data[take..];
                }
                Ok(())
            }
            sparse::Segment::Skip { .. } => {
                check_cancel(cancel)?;
                finish_run(
                    wire,
                    &mut pending,
                    chunk_start,
                    &mut window_start,
                    &mut window_bytes,
                    &mut window_checksum,
                    &mut verify_segments,
                    written,
                    emit,
                )
            }
        })?;

    if logical_len == 0 {
        return Err(format!("{} is empty", part.name));
    }
    finish_run(
        wire,
        &mut pending,
        chunk_start,
        &mut window_start,
        &mut window_bytes,
        &mut window_checksum,
        &mut verify_segments,
        written,
        emit,
    )?;
    if verify {
        if !verify_segments.is_empty() {
            emit(Event::Stage(Stage::Verify));
            let verify_total: u64 = verify_segments.iter().map(|seg| seg.len).sum();
            let multi_segment = verify_segments.len() > 1;
            let mut verified = 0u64;
            for seg in verify_segments {
                check_cancel(cancel)?;
                let verify_sector = base_sector
                    .checked_add(u32::try_from(seg.offset / 512).map_err(|_| "sector overflow")?)
                    .ok_or("partition sector address overflow")?;
                let resp = wire.fes_verify(verify_sector, seg.len)?;
                if multi_segment {
                    verify_response(
                        resp,
                        seg.expected,
                        &format!("{} (sector {verify_sector})", part.name),
                    )?;
                } else {
                    verify_response(resp, seg.expected, &part.name)?;
                }
                verified = verified.saturating_add(seg.len);
                if multi_segment {
                    emit(Event::VerifyProgress {
                        verified,
                        total: verify_total,
                    });
                }
            }
        }
    } else {
        emit(Event::Warning(format!(
            "{} written without verification",
            part.name
        )));
    }
    Ok(())
}

#[derive(Default)]
struct Checksum {
    sum: u32,
    tail: Vec<u8>,
}

impl Checksum {
    fn update(&mut self, mut data: &[u8]) {
        if !self.tail.is_empty() {
            let need = 4 - self.tail.len();
            let take = data.len().min(need);
            self.tail.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.tail.len() == 4 {
                self.sum = self
                    .sum
                    .wrapping_add(u32::from_le_bytes(self.tail[..4].try_into().unwrap()));
                self.tail.clear();
            }
        }
        let aligned = data.len() & !3;
        for word in data[..aligned].as_chunks::<4>().0 {
            self.sum = self.sum.wrapping_add(u32::from_le_bytes(*word));
        }
        self.tail.extend_from_slice(&data[aligned..]);
    }
    fn finalize(mut self) -> u32 {
        if !self.tail.is_empty() {
            let mut tail = [0u8; 4];
            tail[..self.tail.len()].copy_from_slice(&self.tail);
            self.sum = self.sum.wrapping_add(u32::from_le_bytes(tail));
        }
        self.sum
    }
}

fn verify_response(resp: VerifyResp, expected: u32, name: &str) -> Result<(), String> {
    if resp.flag != CRC_VALID_FLAG {
        return Err(format!(
            "{name}: device did not report a valid checksum (flag=0x{:08x})",
            resp.flag
        ));
    }
    if resp.media_crc != expected {
        return Err(format!(
            "{name}: checksum mismatch (local=0x{expected:08x}, device=0x{:08x})",
            resp.media_crc
        ));
    }
    Ok(())
}

fn confirm_status(
    wire: &mut dyn Wire,
    tag: u32,
    name: &str,
    attempts: usize,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let (delay, max_attempts) = if cfg!(test) {
        (Duration::ZERO, attempts)
    } else {
        (Duration::from_millis(40), attempts.saturating_mul(3))
    };
    for _ in 0..max_attempts {
        check_cancel(cancel)?;
        let resp = wire.fes_verify_status(tag)?;
        if resp.flag == CRC_VALID_FLAG {
            if resp.media_crc == 0 {
                return Ok(());
            }
            return Err(format!(
                "{name}: device reported write error (status=0x{:08x})",
                resp.media_crc
            ));
        }
        if !delay.is_zero() {
            sleep_cancellable(delay, cancel)?;
        }
    }
    Err(format!("{name}: write verification not confirmed"))
}

#[cfg(test)]
fn load_boot_images(
    firmware: &Firmware,
    storage: u32,
    secure: u32,
) -> Result<Vec<(u32, Vec<u8>)>, String> {
    load_boot_images_filtered(firmware, storage, secure, true, true, false)
}

fn load_boot_images_filtered(
    firmware: &Firmware,
    storage: u32,
    secure: u32,
    include_boot0: bool,
    include_boot1: bool,
    image: bool,
) -> Result<Vec<(u32, Vec<u8>)>, String> {
    let preboot_subtype = match secure {
        BOOT_MODE_NORMAL | BOOT_MODE_PKG => Some("1234567890PREB_0"),
        BOOT_MODE_TOC => Some("TOC0_PREBOOT0000"),
        _ => None,
    };
    let boot1 = match secure {
        BOOT_MODE_NORMAL => ("12345678", "UBOOT_0000000000"),
        BOOT_MODE_TOC => ("12345678", "TOC1_00000000000"),
        BOOT_MODE_PKG if storage == STORAGE_SPINOR => ("12345678", "BOOTPKG-NOR00000"),
        BOOT_MODE_PKG => ("12345678", "BOOTPKG-00000000"),
        _ => return Err(format!("unsupported boot mode {secure}")),
    };
    let (boot0_primary, boot0_fallback) = if secure == BOOT_MODE_TOC {
        let primary = match storage {
            STORAGE_SDCARD | STORAGE_SD1 => ("12345678", "TOC0_SDCARD00000"),
            STORAGE_NAND | STORAGE_SPINAND => ("12345678", "TOC0_NAND0000000"),
            STORAGE_SPINOR => ("12345678", "TOC0_SPINOR00000"),
            STORAGE_UFS => ("12345678", "TOC0_UFS00000000"),
            _ => ("12345678", "TOC0_00000000000"),
        };
        (primary, ("12345678", "TOC0_00000000000"))
    } else {
        let primary = match storage {
            STORAGE_NAND | STORAGE_SPINAND => ("BOOT", "BOOT0_0000000000"),
            STORAGE_SPINOR => ("12345678", "1234567890BNOR_0"),
            STORAGE_UFS => ("12345678", "1234567890BUFS_0"),
            _ => ("12345678", "1234567890BOOT_0"),
        };
        (primary, ("12345678", "1234567890BOOT_0"))
    };

    let image_entry = |names: &[&str]| {
        if image {
            names.iter().find_map(|name| firmware.entry(name))
        } else {
            None
        }
    };
    let mut images = Vec::new();
    if include_boot1 {
        if let Some(subtype) = preboot_subtype
            && let Some(entry) = firmware.find_subtype(subtype)
        {
            let data = firmware.read_entry(entry)?;
            if data.is_empty() || (entry.encrypted && !image) {
                return Err(format!("invalid boot component: {subtype}"));
            }
            images.push((TAG_PREBOOT, data));
        }

        let boot1_entry = firmware
            .entry_by_subtype(boot1.0, boot1.1)
            .or_else(|| firmware.find_subtype(boot1.1))
            .or_else(|| {
                image_entry(match secure {
                    BOOT_MODE_TOC => &["toc1.fex"],
                    BOOT_MODE_PKG if storage == STORAGE_SPINOR => &["boot_package_nor.fex"],
                    BOOT_MODE_PKG => &["boot_package.fex"],
                    _ if storage == STORAGE_SPINOR => {
                        &["u-boot_spinor.fex", "u-boot.fex", "uboot.fex"]
                    }
                    _ => &["u-boot.fex", "uboot.fex"],
                })
            })
            .ok_or_else(|| format!("missing boot component: {}/{}", boot1.0, boot1.1))?;
        let boot1_data = firmware.read_entry(boot1_entry)?;
        if boot1_data.is_empty() || (boot1_entry.encrypted && !image) {
            return Err(format!("invalid boot component: {}", boot1.1));
        }
        images.push((TAG_BOOT1, boot1_data));
    }

    if include_boot0 {
        let boot0_entry = firmware
            .entry_by_subtype(boot0_primary.0, boot0_primary.1)
            .or_else(|| firmware.find_subtype(boot0_primary.1))
            .or_else(|| {
                image_entry(match (secure, storage) {
                    (BOOT_MODE_TOC, STORAGE_SPINOR) => &["toc0_spinor.fex", "toc0.fex"],
                    (BOOT_MODE_TOC, STORAGE_SDCARD) => &["toc0_sdcard.fex", "toc0.fex"],
                    (BOOT_MODE_TOC, _) => &["toc0.fex"],
                    (_, STORAGE_SPINOR) => &["boot0_spinor.fex"],
                    _ => &["boot0_sdcard.fex"],
                })
            })
            .or_else(|| {
                if image && storage == STORAGE_SPINOR && secure != BOOT_MODE_TOC {
                    return None;
                }
                firmware
                    .entry_by_subtype(boot0_fallback.0, boot0_fallback.1)
                    .or_else(|| firmware.find_subtype(boot0_fallback.1))
            })
            .ok_or_else(|| {
                format!(
                    "missing boot component: {}/{}",
                    boot0_primary.0, boot0_primary.1
                )
            })?;
        let boot0_data = firmware.read_entry(boot0_entry)?;
        if boot0_data.is_empty() || (boot0_entry.encrypted && !image) {
            return Err(format!("invalid boot component: {}", boot0_primary.1));
        }
        images.push((TAG_BOOT0, boot0_data));
    }

    images.sort_by_key(|(tag, _)| match *tag {
        TAG_PREBOOT => 0,
        TAG_BOOT0 => 1,
        TAG_BOOT1 => 2,
        _ => 3,
    });
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::Firmware;
    use std::{
        collections::{BTreeMap, VecDeque},
        io::Write,
        sync::{Arc, Mutex},
    };
    use tempfile::NamedTempFile;

    type WrittenChunks = Arc<Mutex<Vec<(u32, u32, Vec<u8>)>>>;

    fn test_mbr_entries(entries: &[(&str, u32, u32, u32, u32)]) -> Vec<u8> {
        let mut mbr = vec![0u8; 16 * 1024];
        mbr[8..16].copy_from_slice(b"softw411");
        mbr[24..28].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (ix, (name, start, sectors, keydata, ro)) in entries.iter().enumerate() {
            let base = 32 + ix * 128;
            mbr[base + 4..base + 8].copy_from_slice(&start.to_le_bytes());
            mbr[base + 12..base + 16].copy_from_slice(&sectors.to_le_bytes());
            mbr[base + 32..base + 32 + name.len()].copy_from_slice(name.as_bytes());
            mbr[base + 52..base + 56].copy_from_slice(&keydata.to_le_bytes());
            mbr[base + 56..base + 60].copy_from_slice(&ro.to_le_bytes());
        }
        let crc = crc32fast::hash(&mbr[4..]);
        mbr[..4].copy_from_slice(&crc.to_le_bytes());
        mbr
    }

    fn test_mbr(start: u32) -> Vec<u8> {
        test_mbr_entries(&[("boot", start, 16, 0, 0)])
    }

    const EMMC_SECTORS: u32 = 0xe90000;

    fn test_gpt(entries: &[(&str, u64, u64, u64)], count: u32) -> Vec<u8> {
        let mut disk = vec![0u8; 34 * 512];
        disk[450] = 0xee;
        disk[510..512].copy_from_slice(&[0x55, 0xaa]);
        let (prefix, table) = disk.split_at_mut(1024);
        let header = &mut prefix[512..604];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x10000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&1u64.to_le_bytes());
        let backup = u64::from(EMMC_SECTORS) - 1;
        header[32..40].copy_from_slice(&backup.to_le_bytes());
        header[40..48].copy_from_slice(&0xa080u64.to_le_bytes());
        header[48..56].copy_from_slice(&(backup - 33).to_le_bytes());
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&count.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        for (entry, &(name, start, length, attributes)) in
            table.as_chunks_mut::<128>().0.iter_mut().zip(entries)
        {
            entry[0] = 1;
            entry[32..40].copy_from_slice(&start.to_le_bytes());
            entry[40..48].copy_from_slice(&(start + length - 1).to_le_bytes());
            entry[48..56].copy_from_slice(&attributes.to_le_bytes());
            for (unit, slot) in name.encode_utf16().zip(entry[56..].as_chunks_mut::<2>().0) {
                slot.copy_from_slice(&unit.to_le_bytes());
            }
        }
        let table_crc = crc32fast::hash(&table[..count as usize * 128]);
        header[88..92].copy_from_slice(&table_crc.to_le_bytes());
        let header_crc = crc32fast::hash(header);
        header[16..20].copy_from_slice(&header_crc.to_le_bytes());
        disk
    }

    fn build_firmware_image(entries: &[(&str, &str, &str, Vec<u8>)]) -> (NamedTempFile, Firmware) {
        let stride = 1024usize;
        let mut bytes = vec![0u8; stride * (entries.len() + 1)];
        bytes[..8].copy_from_slice(b"IMAGEWTY");
        bytes[8..12].copy_from_slice(&0x300u32.to_le_bytes());
        bytes[32..36].copy_from_slice(&(stride as u32).to_le_bytes());
        bytes[60..64].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (ix, (name, main_type, subtype, data)) in entries.iter().enumerate() {
            let pos = bytes.len() as u64;
            bytes.extend_from_slice(data);
            while !bytes.len().is_multiple_of(1024) {
                bytes.push(0);
            }
            let entry = &mut bytes[(ix + 1) * stride..(ix + 2) * stride];
            entry[..4].copy_from_slice(&256u32.to_le_bytes());
            entry[8..8 + main_type.len()].copy_from_slice(main_type.as_bytes());
            entry[16..16 + subtype.len()].copy_from_slice(subtype.as_bytes());
            entry[36..36 + name.len()].copy_from_slice(name.as_bytes());
            entry[292..300].copy_from_slice(&(data.len() as u64).to_le_bytes());
            entry[300..308].copy_from_slice(&(data.len() as u64).to_le_bytes());
            entry[308..316].copy_from_slice(&pos.to_le_bytes());
        }
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let fw = Firmware::open(file.path()).unwrap();
        (file, fw)
    }

    fn firmware_file() -> (NamedTempFile, Firmware) {
        let mbr = test_mbr(128);
        let config = b"[partition]\nname = boot\ndownloadfile = boot.fex\n";
        build_firmware_image(&[
            ("sunxi_mbr.fex", "12345678", "1234567890___MBR", mbr),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                config.to_vec(),
            ),
            (
                "boot.fex",
                "RFSFAT16",
                "BOOT_FEX00000000",
                b"BOOTDATA".to_vec(),
            ),
        ])
    }

    fn sparse_with_hole() -> Vec<u8> {
        let mut bytes = vec![0u8; 28];
        bytes[..4].copy_from_slice(&0xed26_ff3au32.to_le_bytes());
        bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        bytes[8..10].copy_from_slice(&28u16.to_le_bytes());
        bytes[10..12].copy_from_slice(&12u16.to_le_bytes());
        bytes[12..16].copy_from_slice(&4096u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&4u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&3u32.to_le_bytes());
        let mut chunk = |kind: u16, blocks: u32, data: &[u8]| {
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&blocks.to_le_bytes());
            bytes.extend_from_slice(&((12 + data.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(data);
        };
        chunk(0xcac1, 1, &vec![0x11u8; 4096]);
        chunk(0xcac3, 2, &[]);
        chunk(0xcac2, 1, &0x2233_4455u32.to_le_bytes());
        bytes
    }

    struct Mock {
        port: Port,
        mode: u32,
        queries: BTreeMap<u32, u32>,
        live_mbr: Option<Vec<u8>>,
        written: WrittenChunks,
        verify_calls: Arc<Mutex<Vec<(u32, u64)>>>,
        query_log: Arc<Mutex<Vec<u32>>>,
        fel_reads: VecDeque<Result<Vec<u8>, String>>,
        fail_verify: bool,
        cancel_after_verify: Option<Arc<AtomicBool>>,
    }

    impl Wire for Mock {
        fn device_mode(&self) -> Option<DeviceMode> {
            DeviceMode::from_code(self.mode)
        }
        fn port(&self) -> &Port {
            &self.port
        }
        fn mode(&mut self) -> Result<u32, String> {
            Ok(self.mode)
        }
        fn fel_soc_id(&self) -> Option<u16> {
            (self.mode == 1).then_some(0x1855)
        }
        fn fel_write(&mut self, _: u32, _: &[u8]) -> Result<(), String> {
            Ok(())
        }
        fn fel_exec(&mut self, _: u32) -> Result<(), String> {
            Ok(())
        }
        fn fel_read(&mut self, _: u32, len: usize) -> Result<Vec<u8>, String> {
            if let Some(next) = self.fel_reads.pop_front() {
                return next;
            }
            let mut v = vec![0u8; len];
            v[..4].copy_from_slice(&2u32.to_le_bytes());
            Ok(v)
        }
        fn reconnect_fes(&mut self, _: &Port, _: Duration, _: &AtomicBool) -> Result<(), String> {
            self.mode = 2;
            Ok(())
        }
        fn fes_query(&mut self, cmd: u32, args: &[u8], len: usize) -> Result<Vec<u8>, String> {
            self.query_log.lock().unwrap().push(cmd);
            if cmd == 0x0207 {
                assert_eq!(&args[..4], &0u32.to_le_bytes());
                assert_eq!(&args[4..8], &(len as u32).to_le_bytes());
                assert_eq!(&args[8..], &(TAG_FLASH | 0x10000).to_le_bytes());
                let mut data = self
                    .live_mbr
                    .clone()
                    .unwrap_or_else(|| test_mbr(*self.queries.get(&cmd).unwrap_or(&128)));
                data.resize(len, 0);
                return Ok(data);
            }
            let value = *self.queries.get(&cmd).unwrap_or(&0);
            Ok((0..len)
                .map(|i| value.to_le_bytes().get(i).copied().unwrap_or(0))
                .collect())
        }
        fn fes_chunk(&mut self, data: &[u8], addr: u32, tag: u32, _: bool) -> Result<(), String> {
            self.written
                .lock()
                .unwrap()
                .push((tag, addr, data.to_vec()));
            Ok(())
        }
        fn fes_verify(&mut self, addr: u32, len: u64) -> Result<VerifyResp, String> {
            self.verify_calls.lock().unwrap().push((addr, len));
            let written = self.written.lock().unwrap();
            let mut sum = Checksum::default();
            let mut cursor = addr;
            let mut remaining = len;
            for (tag, chunk_addr, data) in written.iter() {
                if *tag == TAG_FLASH && *chunk_addr == cursor && remaining > 0 {
                    let take = (data.len() as u64).min(remaining) as usize;
                    sum.update(&data[..take]);
                    cursor = cursor.wrapping_add((take / 512) as u32);
                    remaining -= take as u64;
                }
            }
            let crc = sum.finalize();
            if let Some(cancel) = &self.cancel_after_verify {
                cancel.store(true, Ordering::Release);
            }
            Ok(VerifyResp {
                flag: CRC_VALID_FLAG,
                fes_crc: 0,
                media_crc: if self.fail_verify {
                    crc.wrapping_add(1)
                } else {
                    crc
                },
            })
        }
        fn fes_verify_status(&mut self, _: u32) -> Result<VerifyResp, String> {
            Ok(VerifyResp {
                flag: CRC_VALID_FLAG,
                fes_crc: 0,
                media_crc: 0,
            })
        }
        fn fes_tool_mode(&mut self, _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }
    }

    fn mock(fail_verify: bool) -> Mock {
        Mock {
            port: Port {
                bus: 1,
                path: vec![1, 2],
            },
            mode: 2,
            queries: BTreeMap::from([
                (FES_QUERY_STORAGE, STORAGE_EMMC),
                (FES_QUERY_SECURE, BOOT_MODE_NORMAL),
                (FES_FLASH_SIZE, 4096),
            ]),
            live_mbr: None,
            written: Arc::default(),
            verify_calls: Arc::default(),
            query_log: Arc::default(),
            fel_reads: VecDeque::new(),
            fail_verify,
            cancel_after_verify: None,
        }
    }

    #[test]
    fn only_raw_flashing_checks_the_boot_firmware_soc() {
        let cancel = AtomicBool::new(false);
        let mut device = mock(false);
        device.mode = 1;
        let (_file, firmware) = build_firmware_image(&[(
            "dtb.fex",
            "",
            "",
            crate::platform::test_dtb(b"allwinner,sun50i-h616\0"),
        )]);
        let mut events = Vec::new();
        let err = enter_fes(&mut device, &firmware, &cancel, &mut |event| {
            events.push(event)
        })
        .unwrap_err();
        assert!(err.contains("no FES image"));
        assert_eq!(events, [Event::Stage(Stage::DramInit)]);
        let disk = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        std::fs::write(&disk, [0; 512]).unwrap();
        let raw = RawImage::open(&disk).unwrap();
        for allow_unknown_soc in [false, true] {
            let err = run_raw_with_wire(
                &mut device,
                &firmware,
                &raw,
                &RawOptions {
                    allow_unknown_soc,
                    ..Default::default()
                },
                &cancel,
                &mut |_| {},
            )
            .unwrap_err();
            assert!(err.contains("0x1823") && err.contains("0x1855"));
        }
        device.mode = 2;
        assert!(
            run_raw_with_wire(
                &mut device,
                &firmware,
                &raw,
                &RawOptions::default(),
                &cancel,
                &mut |_| {}
            )
            .unwrap_err()
            .contains("unknown")
        );
        assert!(device.written.lock().unwrap().is_empty());
    }

    #[test]
    fn selected_mode_writes_only_selected_partition_and_verifies() {
        let (_file, fw) = firmware_file();
        assert!(fw.verify().is_empty(), "{:?}", fw.verify());
        let mut mock = mock(false);
        let mut events = Vec::new();
        run_with_wire(
            &mut mock,
            &fw,
            &Options {
                mode: Mode::Selected(vec!["boot".into()]),
                verify: true,
                post_action: PostAction::Reboot,
            },
            &AtomicBool::new(false),
            &mut |event| events.push(event),
        )
        .unwrap();
        let written = mock.written.lock().unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].0, TAG_FLASH);
        assert_eq!(written[0].1, 128);
        assert_eq!(written[0].2, b"BOOTDATA");
        assert!(!events.iter().any(|event| matches!(
            event,
            Event::Stage(Stage::Erase | Stage::WriteMbr | Stage::WriteBoot)
        )));
        let set_on_count = mock
            .query_log
            .lock()
            .unwrap()
            .iter()
            .filter(|&&cmd| cmd == FES_FLASH_SET_ON)
            .count();
        assert_eq!(
            set_on_count, 1,
            "partition-only flash should reuse one FES_FLASH_SET_ON session"
        );
    }

    #[test]
    fn selected_mode_verifies_emmc_gpt_and_writes_logical_sector() {
        let (_file, firmware) = firmware_file();
        for count in [2, 128] {
            let mut device = mock(false);
            device.queries.insert(FES_QUERY_SECURE, BOOT_MODE_PKG);
            device.queries.insert(FES_FLASH_SIZE, EMMC_SECTORS);
            device.live_mbr = Some(test_gpt(
                &[
                    ("boot", 0xa080, 16, 0x6000 << 48),
                    ("UDISK", 0xa090, 2048, 0),
                ],
                count,
            ));
            run_with_wire(
                &mut device,
                &firmware,
                &Options {
                    mode: Mode::Selected(vec!["boot".into()]),
                    ..Options::default()
                },
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap();
            assert_eq!(
                *device.written.lock().unwrap(),
                [(TAG_FLASH, 128, b"BOOTDATA".to_vec())]
            );
            assert_eq!(*device.verify_calls.lock().unwrap(), [(128, 8)]);
        }
    }

    #[test]
    fn selected_mode_rejects_corrupt_or_mismatched_live_tables_before_writing() {
        let (_file, firmware) = firmware_file();
        let mut bad_mbr = test_mbr(128);
        bad_mbr[0] ^= 1;
        let mut bad_header = test_gpt(&[("boot", 0xa080, 16, 0)], 1);
        let mut bad_entries = bad_header.clone();
        bad_header[512 + 16] ^= 1;
        bad_entries[1024 + 48] ^= 1;
        for (layout, reason) in [
            (bad_mbr, "MBR checksum"),
            (bad_header, "GPT header checksum"),
            (bad_entries, "GPT partition array checksum"),
            (vec![0; GPT_READ_SIZE], "empty device partition table"),
            (
                test_gpt(&[("boot", 0xa081, 16, 0)], 1),
                "starts at sector 129",
            ),
            (test_gpt(&[("boot", 0xa080, 15, 0)], 1), "has 15 sectors"),
            (
                test_gpt(&[("boot", 0xa080, 0xe90000, 0)], 1),
                "invalid device GPT range",
            ),
            (
                test_gpt(&[("boot", 0xa080, 16, 0), ("data", 0xa080, 1, 0)], 2),
                "overlaps",
            ),
        ] {
            let mut device = mock(false);
            device.queries.insert(FES_FLASH_SIZE, EMMC_SECTORS);
            device.live_mbr = Some(layout);
            let error = run_with_wire(
                &mut device,
                &firmware,
                &Options {
                    mode: Mode::Selected(vec!["boot".into()]),
                    verify: false,
                    ..Options::default()
                },
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert!(device.written.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn keep_data_accepts_board_resized_udisk_updates_ro_rootfs_and_boot_images() {
        // Firmware has bootloader at sector 0 (allowed!), ro rootfs, and auto-sized UDISK (sectors=0)
        let fw_mbr = test_mbr_entries(&[
            ("bootloader", 0, 16, 0, 0),
            ("rootfs", 16, 32, 0, 1),
            ("UDISK", 48, 0, 0, 0),
        ]);
        // Live board MBR has U-Boot-filled UDISK sectors (4000) and non-zero stamp!
        let mut live_mbr = test_mbr_entries(&[
            ("bootloader", 0, 16, 0, 0),
            ("rootfs", 16, 32, 0, 1),
            ("UDISK", 48, 4000, 0, 0),
        ]);
        live_mbr[28..32].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        let crc = crc32fast::hash(&live_mbr[4..]);
        live_mbr[..4].copy_from_slice(&crc.to_le_bytes());

        let config = b"[partition]\nname=bootloader\ndownloadfile=bootloader.fex\n\
                       [partition]\nname=rootfs\ndownloadfile=rootfs.fex\n\
                       [partition]\nname=UDISK\ndownloadfile=udisk.fex\n";
        let (_file, fw) = build_firmware_image(&[
            ("sunxi_mbr.fex", "12345678", "1234567890___MBR", fw_mbr),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                config.to_vec(),
            ),
            (
                "bootloader.fex",
                "RFSFAT16",
                "BOOTLOADER_FEX00",
                b"BLDR".to_vec(),
            ),
            (
                "rootfs.fex",
                "RFSFAT16",
                "ROOTFS_FEX000000",
                b"ROOTFS".to_vec(),
            ),
            (
                "udisk.fex",
                "RFSFAT16",
                "UDISK_FEX0000000",
                b"UDISK".to_vec(),
            ),
            (
                "u-boot.fex",
                "12345678",
                "UBOOT_0000000000",
                b"UBOOT".to_vec(),
            ),
            (
                "boot0.fex",
                "12345678",
                "1234567890BOOT_0",
                b"BOOT0".to_vec(),
            ),
        ]);

        let mut device = mock(false);
        device.live_mbr = Some(live_mbr);
        let mut events = Vec::new();
        run_with_wire(
            &mut device,
            &fw,
            &Options {
                mode: Mode::KeepData,
                verify: true,
                post_action: PostAction::Reboot,
            },
            &AtomicBool::new(false),
            &mut |event| events.push(event),
        )
        .unwrap();

        let mut plan = Vec::new();
        let mut seen = Vec::new();
        for event in events {
            match event {
                Event::PartitionPlan(names) => plan = names,
                Event::Partition(name) => seen.push(name),
                _ => {}
            }
        }
        assert_eq!(plan, ["boot0", "boot1", "bootloader", "rootfs"]);
        assert_eq!(seen, ["boot0", "boot1", "bootloader", "rootfs"]);
        let written = device.written.lock().unwrap();
        let flash_addrs: Vec<u32> = written
            .iter()
            .filter(|(tag, _, _)| *tag == TAG_FLASH)
            .map(|(_, addr, _)| *addr)
            .collect();
        // Both bootloader (sector 0) and ro rootfs (sector 16) were written; UDISK (sector 48) was skipped
        assert_eq!(flash_addrs, vec![0, 16]);
        let tags: Vec<_> = written.iter().map(|(tag, _, _)| *tag).collect();
        assert_eq!(
            tags,
            [TAG_BOOT0, TAG_BOOT1, TAG_FLASH, TAG_FLASH],
            "boot0 and boot1 are written before logical partitions"
        );
        assert!(
            !written
                .iter()
                .any(|(tag, _, _)| *tag == TAG_ERASE || *tag == TAG_MBR)
        );
    }

    #[test]
    fn sparse_partition_skips_dont_care_holes_and_verifies_each_written_run() {
        let fw_mbr = test_mbr_entries(&[("rootfs", 32, 64, 0, 0)]);
        let config = b"[partition]\nname=rootfs\ndownloadfile=rootfs.fex\n";
        let (_file, fw) = build_firmware_image(&[
            (
                "sunxi_mbr.fex",
                "12345678",
                "1234567890___MBR",
                fw_mbr.clone(),
            ),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                config.to_vec(),
            ),
            (
                "rootfs.fex",
                "RFSFAT16",
                "ROOTFS_FEX000000",
                sparse_with_hole(),
            ),
        ]);
        let mut device = mock(false);
        device.live_mbr = Some(fw_mbr);
        run_with_wire(
            &mut device,
            &fw,
            &Options {
                mode: Mode::Selected(vec!["rootfs".into()]),
                verify: true,
                post_action: PostAction::Reboot,
            },
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        let written = device.written.lock().unwrap();
        assert_eq!(written.len(), 2);
        // First run: sector 32, 4096 bytes
        assert_eq!(written[0].1, 32);
        assert_eq!(written[0].2.len(), 4096);
        // Skipped 8192 bytes (16 sectors) -> second run at sector 32 + 24 = 56
        assert_eq!(written[1].1, 56);
        assert_eq!(written[1].2.len(), 4096);
        assert_eq!(
            *device.verify_calls.lock().unwrap(),
            vec![(32, 4096), (56, 4096)]
        );
    }

    #[test]
    fn boot_image_selection_supports_nand_spinor_ufs_and_toc() {
        let (_f, fw) = build_firmware_image(&[
            (
                "preboot.fex",
                "12345678",
                "TOC0_PREBOOT0000",
                b"pre".to_vec(),
            ),
            ("toc1.fex", "12345678", "TOC1_00000000000", b"toc1".to_vec()),
            ("toc0.fex", "12345678", "TOC0_SPINOR00000", b"toc0".to_vec()),
            (
                "bootpkg_nor.fex",
                "12345678",
                "BOOTPKG-NOR00000",
                b"pkgnor".to_vec(),
            ),
            (
                "boot0_nor.fex",
                "12345678",
                "1234567890BNOR_0",
                b"bnor".to_vec(),
            ),
            (
                "boot0_nand.fex",
                "BOOT",
                "BOOT0_0000000000",
                b"bnand".to_vec(),
            ),
            (
                "uboot.fex",
                "12345678",
                "UBOOT_0000000000",
                b"uboot".to_vec(),
            ),
        ]);
        let toc = load_boot_images(&fw, STORAGE_SPINOR, BOOT_MODE_TOC).unwrap();
        assert_eq!(toc.len(), 3);
        assert_eq!(toc[0].0, TAG_PREBOOT);
        assert_eq!(toc[1].1, b"toc0");
        assert_eq!(toc[2].1, b"toc1");

        let pkg_nor = load_boot_images(&fw, STORAGE_SPINOR, BOOT_MODE_PKG).unwrap();
        assert_eq!(pkg_nor[0].1, b"bnor");
        assert_eq!(pkg_nor[1].1, b"pkgnor");

        let nand = load_boot_images(&fw, STORAGE_NAND, BOOT_MODE_NORMAL).unwrap();
        assert_eq!(nand[0].1, b"bnand");
        assert_eq!(nand[1].1, b"uboot");
    }

    #[test]
    fn init_dram_retries_transient_usb_read_errors() {
        let mut fes = vec![0u8; 64];
        fes[4..12].copy_from_slice(b"eGON.BT0");
        fes[28..32].copy_from_slice(&0x2000u32.to_le_bytes());
        fes[32..36].copy_from_slice(&0x1000u32.to_le_bytes());
        let (_f, fw) = build_firmware_image(&[("fes1.fex", "FES", "FES_1-0000000000", fes)]);
        let mut device = mock(false);
        let mut ready = vec![0u8; 136];
        ready[..4].copy_from_slice(&2u32.to_le_bytes());
        device.fel_reads.push_back(Err("temporary timeout".into()));
        device.fel_reads.push_back(Ok(ready));
        init_dram(&mut device, &fw, &AtomicBool::new(false)).unwrap();
    }

    #[test]
    fn refuses_unknown_capacity_changed_layout_and_missing_boot_before_writing() {
        let (_file, firmware) = firmware_file();
        for (mode, command, value) in [
            (Mode::KeepData, FES_FLASH_SIZE, 0),
            (Mode::Selected(vec!["boot".into()]), 0x0207, 256),
            (Mode::EraseAll, FES_QUERY_STORAGE, STORAGE_EMMC),
        ] {
            let mut device = mock(false);
            device.queries.insert(command, value);
            let result = run_with_wire(
                &mut device,
                &firmware,
                &Options {
                    mode,
                    ..Options::default()
                },
                &AtomicBool::new(false),
                &mut |_| {},
            );
            assert!(result.is_err());
            assert!(device.written.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn automatic_batch_accepts_only_a_fresh_fel_connection() {
        let (_file, fw) = firmware_file();
        for (mode, requires_fel) in [(2, false), (1, true)] {
            let port = mock(false).port;
            let written = Arc::new(Mutex::new(Vec::new()));
            let open_written = written.clone();
            let mut events = Vec::new();
            let results = run_many_with_policy(
                vec![port.clone()],
                &fw,
                &Options {
                    mode: Mode::Selected(vec!["boot".into()]),
                    ..Options::default()
                },
                &AtomicBool::new(false),
                true,
                move |port| {
                    let mut target = mock(false);
                    target.mode = mode;
                    target.port = port;
                    target.written = open_written.clone();
                    Ok(Box::new(target))
                },
                &mut |_, event| events.push(event),
            );
            let (returned, result) = results.into_iter().next().unwrap();
            assert_eq!(returned, port);
            if !requires_fel {
                assert!(
                    result
                        .unwrap_err()
                        .contains("requires a device in FEL mode")
                );
                assert!(written.lock().unwrap().is_empty());
                assert!(
                    events
                        .iter()
                        .all(|event| matches!(event, Event::Error(_) | Event::Finished(false))),
                    "FES must be rejected before any stage: {events:?}"
                );
            } else {
                assert!(
                    result
                        .as_ref()
                        .is_err_and(|error| !error.contains("requires a device in FEL mode"))
                );
                assert!(
                    events
                        .iter()
                        .any(|event| matches!(event, Event::Stage(Stage::Detect))),
                    "FEL should enter the flashing engine: {events:?}"
                );
            }
        }
    }

    #[test]
    fn verification_mismatch_is_a_failure() {
        let (_file, fw) = firmware_file();
        let mut mock = mock(true);
        let error = run_with_wire(
            &mut mock,
            &fw,
            &Options {
                mode: Mode::Selected(vec!["boot".into()]),
                verify: true,
                post_action: PostAction::Reboot,
            },
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(error.contains("checksum mismatch"), "{error}");
    }

    #[test]
    fn many_devices_write_only_their_own_port_and_obey_cancellation() {
        let (_file, fw) = firmware_file();
        let ports = vec![
            Port {
                bus: 0,
                path: b"port-a".to_vec(),
            },
            Port {
                bus: 0,
                path: b"port-b".to_vec(),
            },
        ];
        let written = Arc::new(Mutex::new(BTreeMap::<Port, WrittenChunks>::new()));
        let open_ports = written.clone();
        let results = run_many_with(
            ports.clone(),
            &fw,
            &Options {
                mode: Mode::Selected(vec!["boot".into()]),
                verify: true,
                post_action: PostAction::Reboot,
            },
            &AtomicBool::new(false),
            move |port| {
                let target = Arc::new(Mutex::new(Vec::new()));
                open_ports
                    .lock()
                    .unwrap()
                    .insert(port.clone(), target.clone());
                Ok(Box::new(Mock {
                    port: port.clone(),
                    mode: 2,
                    queries: BTreeMap::from([
                        (FES_QUERY_STORAGE, STORAGE_EMMC),
                        (FES_QUERY_SECURE, BOOT_MODE_NORMAL),
                        (FES_FLASH_SIZE, 4096),
                    ]),
                    live_mbr: None,
                    written: target,
                    verify_calls: Arc::default(),
                    query_log: Arc::default(),
                    fel_reads: VecDeque::new(),
                    fail_verify: false,
                    cancel_after_verify: None,
                }))
            },
            &mut |_, _| {},
        );
        assert_eq!(results.len(), 2);
        let mut seen = std::collections::BTreeSet::new();
        for (port, result) in results {
            result.unwrap();
            seen.insert(port);
        }
        assert_eq!(seen, ports.into_iter().collect());
        let written = written.lock().unwrap();
        for chunks in written.values() {
            let chunks = chunks.lock().unwrap();
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].2, b"BOOTDATA");
        }
        let mut saw_error_event = false;
        let cancelled = run_many_with(
            vec![Port {
                bus: 0,
                path: b"port-c".to_vec(),
            }],
            &fw,
            &Options::default(),
            &AtomicBool::new(true),
            |port| {
                Ok(Box::new(Mock {
                    port,
                    mode: 2,
                    queries: BTreeMap::new(),
                    live_mbr: None,
                    written: Arc::default(),
                    verify_calls: Arc::default(),
                    query_log: Arc::default(),
                    fel_reads: VecDeque::new(),
                    fail_verify: false,
                    cancel_after_verify: None,
                }))
            },
            &mut |_, event| {
                if matches!(event, Event::Error(ref msg) if msg == "cancelled") {
                    saw_error_event = true;
                }
            },
        );
        assert!(cancelled[0].1.as_ref().unwrap_err().contains("cancelled"));
        assert!(saw_error_event);
    }

    #[test]
    fn keep_data_rejects_live_protection_and_ambiguous_partition_names() {
        let (_file, firmware) = firmware_file();
        let parts = firmware.partitions().unwrap();
        let selected = [&parts[0]];
        let protected = test_mbr_entries(&[("boot", 128, 16, 1, 0)]);
        let protected = parse_mbr(&protected).unwrap();
        assert!(validate_live_layout(&protected, &parts, &selected, true).is_err());
        assert!(validate_live_layout(&protected, &parts, &selected, false).is_ok());
        let gpt = test_gpt(&[("boot", 0xa080, 16, 1 << 47)], 1);
        let protected_gpt = parse_gpt(&gpt, 40960, u64::from(EMMC_SECTORS)).unwrap();
        assert_eq!(protected_gpt, protected);
        assert!(validate_live_layout(&protected_gpt, &parts, &selected, true).is_err());
        let duplicate = test_mbr_entries(&[("boot", 128, 16, 0, 0), ("BOOT", 128, 16, 1, 0)]);
        let duplicate = parse_mbr(&duplicate).unwrap();
        assert!(validate_live_layout(&duplicate, &parts, &selected, false).is_err());
    }

    #[test]
    fn raw_mbr_round_trips_the_sector_range_in_every_copy() {
        let mbr = build_virtual_sunxi_mbr(40960, 12345);
        assert_eq!(mbr.len(), 4 * 16384);
        for copy in mbr.as_chunks::<16384>().0 {
            assert_eq!(
                crc32fast::hash(&copy[4..]),
                u32::from_le_bytes(copy[..4].try_into().unwrap())
            );
            let parts = parse_mbr(copy).unwrap();
            assert_eq!(parts[0].start_sector, 40960);
            assert_eq!(parts[0].sectors, 12345);
        }
    }

    #[test]
    fn raw_flash_checks_padded_sections_and_stops_before_reboot_on_mismatch() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("disk.raw");
        std::fs::write(&path, vec![0x5b; VERIFY_WINDOW_BYTES as usize + 513]).unwrap();
        let image = RawImage::open(&path).unwrap();
        let (_file, firmware) = firmware_file();
        let mut device = mock(false);
        device.queries.insert(FES_FLASH_SIZE, 200_000);
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        run_raw_with_wire(
            &mut device,
            &firmware,
            &image,
            &RawOptions {
                allow_unknown_soc: true,
                ..Default::default()
            },
            &cancel,
            &mut |event| events.push(event),
        )
        .unwrap();
        assert_eq!(
            *device.verify_calls.lock().unwrap(),
            vec![(0, VERIFY_WINDOW_BYTES), (32768, 1024)]
        );
        assert!(events.contains(&Event::Stage(Stage::Verify)));
        assert!(events.contains(&Event::Stage(Stage::Done)));
        drop(image);
        std::fs::write(&path, [0x5b; 513]).unwrap();
        let image = RawImage::open(&path).unwrap();
        for verify in [true, false] {
            let mut device = mock(true);
            device.queries.insert(FES_FLASH_SIZE, 200_000);
            events.clear();
            let result = run_raw_with_wire(
                &mut device,
                &firmware,
                &image,
                &RawOptions {
                    allow_unknown_soc: true,
                    verify,
                    ..Default::default()
                },
                &cancel,
                &mut |event| events.push(event),
            );
            assert_eq!(events.contains(&Event::Stage(Stage::Reboot)), !verify);
            assert_eq!(events.contains(&Event::Stage(Stage::Done)), !verify);
            if verify {
                assert!(result.unwrap_err().contains("checksum mismatch"));
            } else {
                result.unwrap();
                assert!(device.verify_calls.lock().unwrap().is_empty());
                assert!(
                    events
                        .iter()
                        .any(|event| matches!(event, Event::Warning(_)))
                );
            }
        }
    }

    #[test]
    fn raw_flash_rejects_invalid_inputs_and_unknown_devices_before_erasing() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("disk.img");
        for bytes in [Vec::new(), b"IMAGEWTY".to_vec(), sparse_with_hole()] {
            std::fs::write(&path, bytes).unwrap();
            assert!(RawImage::open(&path).is_err());
        }
        std::fs::write(&path, [1; 1024]).unwrap();
        let image = RawImage::open(&path).unwrap();
        let (_file, firmware) = firmware_file();
        for (query, value) in [
            (FES_QUERY_STORAGE, 99),
            (FES_QUERY_SECURE, 99),
            (FES_FLASH_SIZE, 1),
        ] {
            let mut device = mock(false);
            device.queries.insert(query, value);
            assert!(
                run_raw_with_wire(
                    &mut device,
                    &firmware,
                    &image,
                    &RawOptions {
                        allow_unknown_soc: true,
                        ..Default::default()
                    },
                    &AtomicBool::new(false),
                    &mut |_| {}
                )
                .is_err()
            );
            assert!(device.written.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn raw_flash_writes_virtual_mbr_and_streams_raw_image_and_emits_device_info() {
        let dir = tempfile::tempdir().unwrap();
        let (_fw_file, fw) = firmware_file();
        let raw_path = dir.path().join("disk.img");
        let raw_payload = vec![0x5Au8; 1024];
        std::fs::write(&raw_path, &raw_payload).unwrap();

        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut saw_device_info = false;
        let mut saw_reboot = false;
        let results = run_raw_many_with(
            vec![Port {
                bus: 1,
                path: b"raw-port".to_vec(),
            }],
            &fw,
            &RawImage::open(&raw_path).unwrap(),
            &RawOptions {
                allow_unknown_soc: true,
                post_action: PostAction::KeepInFes,
                ..RawOptions::default()
            },
            &AtomicBool::new(false),
            |port| {
                let mut queries = BTreeMap::new();
                queries.insert(FES_QUERY_STORAGE, STORAGE_EMMC);
                queries.insert(FES_QUERY_SECURE, BOOT_MODE_NORMAL);
                queries.insert(FES_FLASH_SIZE, 200_000);
                Ok(Box::new(Mock {
                    port,
                    mode: 2,
                    queries,
                    live_mbr: None,
                    written: written.clone(),
                    verify_calls: Arc::default(),
                    query_log: Arc::default(),
                    fel_reads: VecDeque::new(),
                    fail_verify: false,
                    cancel_after_verify: None,
                }))
            },
            &mut |_, event| match event {
                Event::DeviceInfo {
                    storage,
                    secure,
                    capacity,
                } => {
                    assert_eq!(storage, "eMMC");
                    assert_eq!(secure, "Normal");
                    assert_eq!(capacity, 200_000 * 512);
                    saw_device_info = true;
                }
                Event::Stage(Stage::Reboot) => saw_reboot = true,
                _ => {}
            },
        );
        assert!(results[0].1.is_ok(), "{:?}", results[0].1);
        assert!(saw_device_info);
        assert!(!saw_reboot, "KeepInFes must not send reboot stage");
        let chunks = written.lock().unwrap();
        assert!(
            chunks
                .iter()
                .any(|(tag, _, data)| *tag == TAG_MBR && data.len() == 65536)
        );
        assert!(
            chunks
                .iter()
                .any(|(tag, addr, data)| *tag == TAG_FLASH && *addr == 0 && data == &raw_payload)
        );
    }

    #[test]
    fn selected_mode_can_flash_boot1_alone_without_touching_mbr_or_boot0() {
        let mbr = test_mbr_entries(&[("boot", 100, 16, 0, 0)]);
        let cfg = "[partition]\nname=boot\ndownloadfile=\"boot.fex\"\n";
        let (_file, fw) = build_firmware_image(&[
            ("sunxi_mbr.fex", "12345678", "1234567890___MBR", mbr),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                cfg.as_bytes().to_vec(),
            ),
            ("boot.fex", "RFSFAT16", "BOOT_FEX00000000", vec![0x11; 512]),
            (
                "boot0_sdcard.fex",
                "12345678",
                "1234567890BOOT_0",
                b"BOOT0_DATA".to_vec(),
            ),
            (
                "u-boot.fex",
                "12345678",
                "UBOOT_0000000000",
                b"BOOT1_DATA".to_vec(),
            ),
        ]);

        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut plan = Vec::new();
        let mut seen = Vec::new();
        let results = run_many_with(
            vec![Port {
                bus: 1,
                path: b"boot1-only".to_vec(),
            }],
            &fw,
            &Options {
                mode: Mode::Selected(vec!["boot1".into()]),
                verify: true,
                post_action: PostAction::KeepInFes,
            },
            &AtomicBool::new(false),
            |port| {
                let mut queries = BTreeMap::new();
                queries.insert(FES_QUERY_STORAGE, STORAGE_EMMC);
                queries.insert(FES_QUERY_SECURE, BOOT_MODE_NORMAL);
                queries.insert(FES_FLASH_SIZE, 200_000);
                Ok(Box::new(Mock {
                    port,
                    mode: 2,
                    queries,
                    live_mbr: None,
                    written: written.clone(),
                    verify_calls: Arc::default(),
                    query_log: Arc::default(),
                    fel_reads: VecDeque::new(),
                    fail_verify: false,
                    cancel_after_verify: None,
                }))
            },
            &mut |_, event| match event {
                Event::PartitionPlan(p) => plan = p,
                Event::Partition(name) => seen.push(name),
                _ => {}
            },
        );
        assert!(results[0].1.is_ok(), "{:?}", results[0].1);
        assert_eq!(plan, vec!["boot1"]);
        assert_eq!(seen, vec!["boot1"]);
        let chunks = written.lock().unwrap();
        assert!(
            chunks
                .iter()
                .any(|(tag, _, data)| *tag == TAG_BOOT1 && data == b"BOOT1_DATA")
        );
        assert!(!chunks.iter().any(|(tag, _, _)| *tag == TAG_BOOT0));
        assert!(!chunks.iter().any(|(tag, _, _)| *tag == TAG_FLASH));
        assert!(!chunks.iter().any(|(tag, _, _)| *tag == TAG_MBR));
    }

    fn large_sparse_payload(run1_bytes: u64, hole_bytes: u64, run2_bytes: u64) -> Vec<u8> {
        let block = 4096u32;
        let run1_blocks = (run1_bytes / u64::from(block)) as u32;
        let hole_blocks = (hole_bytes / u64::from(block)) as u32;
        let run2_blocks = (run2_bytes / u64::from(block)) as u32;
        let total_blocks = run1_blocks + hole_blocks + run2_blocks;
        let mut bytes = vec![0u8; 28];
        bytes[..4].copy_from_slice(&0xed26_ff3au32.to_le_bytes());
        bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        bytes[8..10].copy_from_slice(&28u16.to_le_bytes());
        bytes[10..12].copy_from_slice(&12u16.to_le_bytes());
        bytes[12..16].copy_from_slice(&block.to_le_bytes());
        bytes[16..20].copy_from_slice(&total_blocks.to_le_bytes());
        bytes[20..24].copy_from_slice(&3u32.to_le_bytes());
        let mut chunk = |kind: u16, blocks: u32, data: &[u8]| {
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&blocks.to_le_bytes());
            bytes.extend_from_slice(&((12 + data.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(data);
        };
        chunk(0xcac2, run1_blocks, &0x1122_3344u32.to_le_bytes());
        chunk(0xcac3, hole_blocks, &[]);
        chunk(0xcac2, run2_blocks, &0x5566_7788u32.to_le_bytes());
        bytes
    }

    #[test]
    fn large_partition_verifies_in_bounded_windows_after_writing() {
        let payload_len = VERIFY_WINDOW_BYTES + 1024;
        let sectors = payload_len.div_ceil(512) as u32;
        let fw_mbr = test_mbr_entries(&[("rootfs", 128, sectors, 0, 0)]);
        let config = b"[partition]\nname=rootfs\ndownloadfile=rootfs.fex\n";
        let (_file, fw) = build_firmware_image(&[
            (
                "sunxi_mbr.fex",
                "12345678",
                "1234567890___MBR",
                fw_mbr.clone(),
            ),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                config.to_vec(),
            ),
            (
                "rootfs.fex",
                "RFSFAT16",
                "ROOTFS_FEX000000",
                vec![0x5a; payload_len as usize],
            ),
        ]);
        let mut device = mock(false);
        device.queries.insert(FES_FLASH_SIZE, 200_000);
        device.live_mbr = Some(fw_mbr.clone());
        let mut events = Vec::new();
        run_with_wire(
            &mut device,
            &fw,
            &Options {
                mode: Mode::Selected(vec!["rootfs".into()]),
                verify: true,
                post_action: PostAction::KeepInFes,
            },
            &AtomicBool::new(false),
            &mut |event| events.push(event),
        )
        .unwrap();

        let window_sectors = (VERIFY_WINDOW_BYTES / 512) as u32;
        assert_eq!(
            *device.verify_calls.lock().unwrap(),
            vec![(128, VERIFY_WINDOW_BYTES), (128 + window_sectors, 1024)]
        );
        let verify_stage_ix = events
            .iter()
            .position(|event| *event == Event::Stage(Stage::Verify))
            .expect("verify stage emitted");
        let last_write_progress_ix = events
            .iter()
            .rposition(|event| matches!(event, Event::Progress { .. }))
            .expect("write progress emitted");
        assert!(
            verify_stage_ix > last_write_progress_ix,
            "verification must begin after all chunks are flushed"
        );
        let verify_progress: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::VerifyProgress { verified, total } => Some((*verified, *total)),
                _ => None,
            })
            .collect();
        assert_eq!(
            verify_progress,
            vec![
                (VERIFY_WINDOW_BYTES, payload_len),
                (payload_len, payload_len),
            ]
        );

        let mut failing = mock(true);
        failing.queries.insert(FES_FLASH_SIZE, 200_000);
        failing.live_mbr = Some(fw_mbr);
        let err = run_with_wire(
            &mut failing,
            &fw,
            &Options {
                mode: Mode::Selected(vec!["rootfs".into()]),
                verify: true,
                post_action: PostAction::KeepInFes,
            },
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(
            err.contains("rootfs (sector 128)") && err.contains("checksum mismatch"),
            "{err}"
        );
    }

    #[test]
    fn spinor_uses_smaller_verify_windows_and_honors_cancel_between_windows() {
        let payload_len = SPINOR_VERIFY_WINDOW_BYTES + 4096;
        let sectors = payload_len.div_ceil(512) as u32;
        let fw_mbr = test_mbr_entries(&[("rootfs", 64, sectors, 0, 0)]);
        let config = b"[partition]\nname=rootfs\ndownloadfile=rootfs.fex\n";
        let (_file, fw) = build_firmware_image(&[
            ("sunxi_mbr.fex", "12345678", "1234567890___MBR", fw_mbr),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                config.to_vec(),
            ),
            (
                "boot0_nor.fex",
                "12345678",
                "1234567890BNOR_0",
                b"BOOT0".to_vec(),
            ),
            (
                "uboot.fex",
                "12345678",
                "UBOOT_0000000000",
                b"UBOOT".to_vec(),
            ),
            (
                "rootfs.fex",
                "RFSFAT16",
                "ROOTFS_FEX000000",
                vec![0x3c; payload_len as usize],
            ),
        ]);

        let mut device = mock(false);
        device.queries.insert(FES_QUERY_STORAGE, STORAGE_SPINOR);
        device.queries.insert(FES_FLASH_SIZE, 65_536);
        run_with_wire(
            &mut device,
            &fw,
            &Options {
                mode: Mode::EraseLogical,
                verify: true,
                post_action: PostAction::KeepInFes,
            },
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        let spinor_sectors = (SPINOR_VERIFY_WINDOW_BYTES / 512) as u32;
        assert_eq!(
            *device.verify_calls.lock().unwrap(),
            vec![
                (64, SPINOR_VERIFY_WINDOW_BYTES),
                (64 + spinor_sectors, 4096),
            ]
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let mut cancellable = mock(false);
        cancellable
            .queries
            .insert(FES_QUERY_STORAGE, STORAGE_SPINOR);
        cancellable.queries.insert(FES_FLASH_SIZE, 65_536);
        cancellable.cancel_after_verify = Some(cancel.clone());
        let err = run_with_wire(
            &mut cancellable,
            &fw,
            &Options {
                mode: Mode::EraseLogical,
                verify: true,
                post_action: PostAction::KeepInFes,
            },
            &cancel,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err, "cancelled");
        assert_eq!(cancellable.verify_calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn sparse_large_run_splits_verify_windows_and_verifies_once_after_all_runs() {
        let run1 = VERIFY_WINDOW_BYTES + 4096;
        let hole = 8192u64;
        let run2 = 4096u64;
        let total_sectors = (run1 + hole + run2).div_ceil(512) as u32;
        let fw_mbr = test_mbr_entries(&[("system", 32, total_sectors, 0, 0)]);
        let config = b"[partition]\nname=system\ndownloadfile=system.fex\n";
        let (_file, fw) = build_firmware_image(&[
            (
                "sunxi_mbr.fex",
                "12345678",
                "1234567890___MBR",
                fw_mbr.clone(),
            ),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                config.to_vec(),
            ),
            (
                "system.fex",
                "RFSFAT16",
                "SYSTEM_FEX000000",
                large_sparse_payload(run1, hole, run2),
            ),
        ]);
        let mut device = mock(false);
        device.queries.insert(FES_FLASH_SIZE, 200_000);
        device.live_mbr = Some(fw_mbr);
        let mut events = Vec::new();
        run_with_wire(
            &mut device,
            &fw,
            &Options {
                mode: Mode::Selected(vec!["system".into()]),
                verify: true,
                post_action: PostAction::KeepInFes,
            },
            &AtomicBool::new(false),
            &mut |event| events.push(event),
        )
        .unwrap();
        let window_sectors = (VERIFY_WINDOW_BYTES / 512) as u32;
        assert_eq!(
            *device.verify_calls.lock().unwrap(),
            vec![
                (32, VERIFY_WINDOW_BYTES),
                (32 + window_sectors, 4096),
                (32 + window_sectors + 8 + 16, 4096),
            ]
        );
        let verify_stages: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| **event == Event::Stage(Stage::Verify))
            .map(|(ix, _)| ix)
            .collect();
        let last_write_ix = events
            .iter()
            .rposition(|event| matches!(event, Event::Progress { .. }))
            .unwrap();
        assert_eq!(verify_stages.len(), 1);
        assert!(verify_stages[0] > last_write_ix);
    }
}
