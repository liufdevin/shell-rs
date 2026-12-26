mod crypto;
mod flash;
mod image;
mod platform;
pub mod secure_storage;
mod sparse;
#[cfg(windows)]
mod usb;

#[cfg(windows)]
pub use usb::{probe_targets, scan_targets};

#[cfg(not(windows))]
pub fn scan_targets() -> Result<Vec<(Port, String)>, String> {
    Err("native AW flashing is available on Windows only".into())
}

pub use flash::{
    DeviceMode, Event, Mode, Options, Port, PostAction, ProbeTarget, RawOptions, Stage, run,
    run_many, run_many_requiring_fel, run_raw_many, scan,
};
pub use image::{
    BootComponent, ConvertSummary, ConvertTarget, Entry, Firmware, FirmwareIndex, FirmwareSnapshot,
    Partition, PartitionChange, RawImage, RepackSummary,
};
