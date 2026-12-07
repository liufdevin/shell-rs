use std::{fs::File, io::Read as _, path::Path, time::SystemTime};

use crate::i18n::t;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Device {
    pub location: String,
    pub mode: String,
    pub serial: String,
}

pub(super) fn devices(output: &str) -> Result<Vec<Device>, String> {
    if !output.contains("List of rockusb connected(") {
        return Err(t!("rk_flashing.devices_invalid").to_string());
    }
    let mut devices = Vec::new();
    let mut current: Option<Device> = None;
    for token in output.split_whitespace().flat_map(|token| token.split(',')) {
        if let Some(location) = token.strip_prefix("LocationID=") {
            if let Some(device) = current.take() {
                devices.push(device);
            }
            let location = location.strip_prefix("0x").unwrap_or(location);
            if location.is_empty() || !location.chars().all(|digit| digit.is_ascii_hexdigit()) {
                return Err(t!("rk_flashing.devices_invalid").to_string());
            }
            current = Some(Device {
                location: location.to_string(),
                mode: String::new(),
                serial: String::new(),
            });
        } else if let Some(device) = &mut current {
            if let Some(mode) = token.strip_prefix("Mode=") {
                device.mode = mode.to_string();
            } else if let Some(serial) = token.strip_prefix("SerialNo=") {
                device.serial = serial.to_string();
            }
        }
    }
    if let Some(device) = current {
        devices.push(device);
    }
    let count = output
        .split_once("List of rockusb connected(")
        .and_then(|(_, rest)| rest.split_once(')'))
        .and_then(|(count, _)| count.parse::<usize>().ok());
    if count != Some(devices.len())
        || devices.iter().any(|device| {
            !device.mode.eq_ignore_ascii_case("loader")
                && !device.mode.eq_ignore_ascii_case("maskrom")
        })
    {
        return Err(t!("rk_flashing.devices_invalid").to_string());
    }
    Ok(devices)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FirmwareStamp {
    length: u64,
    modified: SystemTime,
}

pub(super) fn inspect_firmware(path: &Path) -> Result<FirmwareStamp, String> {
    let invalid = || t!("rk_flashing.invalid_firmware").to_string();
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("img"))
    {
        return Err(invalid());
    }
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    let mut magic = [0; 4];
    file.read_exact(&mut magic).map_err(|_| invalid())?;
    if !metadata.is_file() || metadata.len() < 32 || &magic != b"RKFW" {
        return Err(invalid());
    }
    Ok(FirmwareStamp {
        length: metadata.len(),
        modified: metadata.modified().map_err(|error| error.to_string())?,
    })
}

pub(super) fn percent(line: &str) -> Option<u8> {
    let before = line.split_once('%')?.0;
    let digits = before
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    digits.parse::<u8>().ok().filter(|value| *value <= 100)
}

#[cfg(test)]
mod tests {
    use super::{devices, inspect_firmware, percent};

    #[test]
    fn parses_windows_device_records_and_rejects_ambiguous_output() {
        assert!(
            devices("List of rockusb connected(0)\r\n")
                .unwrap()
                .is_empty()
        );
        let parsed = devices(
            "List of rockusb connected(2)\r\nDevNo=1 Vid=0x2207,Pid=0x350b,LocationID=100\r\nMode=Loader\r\nSerialNo=abc\r\nDevNo=2 Vid=0x2207,Pid=0x350b,LocationID=20a Mode=Maskrom",
        ).unwrap();
        assert_eq!(parsed[0].location, "100");
        assert_eq!(parsed[0].serial, "abc");
        assert_eq!(parsed[1].mode, "Maskrom");
        for output in [
            "driver unavailable",
            "List of rockusb connected(1)",
            "List of rockusb connected(1) LocationID=100 Mode=Unknown",
            "List of rockusb connected(1) LocationID=../../bad Mode=Loader",
        ] {
            assert!(devices(output).is_err(), "{output}");
        }
    }

    #[test]
    fn firmware_requires_a_rockchip_package_and_tracks_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("update.img");
        std::fs::write(&image, [0; 64]).unwrap();
        assert!(inspect_firmware(&image).is_err());
        let mut bytes = vec![0; 64];
        bytes[..4].copy_from_slice(b"RKFW");
        std::fs::write(&image, &bytes).unwrap();
        let stamp = inspect_firmware(&image).unwrap();
        bytes.push(0);
        std::fs::write(&image, bytes).unwrap();
        assert_ne!(stamp, inspect_firmware(&image).unwrap());
    }

    #[test]
    fn extracts_real_stage_percentages_without_inventing_overall_progress() {
        assert_eq!(percent("Download Image... (43%)"), Some(43));
        assert_eq!(percent("Check Image... (100%)"), Some(100));
        assert_eq!(percent("Upgrade firmware ok."), None);
        assert_eq!(percent("bad (101%)"), None);
    }
}
