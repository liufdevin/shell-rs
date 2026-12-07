use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::i18n::t;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Partition {
    pub index: u32,
    pub name: String,
    pub size: u64,
    pub offset: u64,
    pub flash_offset: u64,
}

#[derive(Clone, Debug)]
pub(super) struct Package {
    pub partitions: Vec<Partition>,
    boot: Option<(u64, u64)>,
}

fn invalid() -> String {
    t!("rk_flashing.partitions.invalid").to_string()
}

fn number(bytes: &[u8], offset: usize) -> u64 {
    u64::from(u32::from_le_bytes(
        bytes[offset..offset + 4].try_into().unwrap(),
    ))
}

fn text(bytes: &[u8]) -> Result<&str, String> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).map_err(|_| invalid())
}

fn range(offset: u64, size: u64, end: u64) -> Result<(), String> {
    if offset.checked_add(size).is_none_or(|limit| limit > end) {
        return Err(invalid());
    }
    Ok(())
}

fn entry_size(allocation_sectors: u64, low: u64) -> Result<u64, String> {
    let allocation = allocation_sectors.checked_mul(2048).ok_or_else(invalid)?;
    let mut size = low;
    if allocation > 0 {
        if size <= allocation {
            size += ((allocation - size) / (1u64 << 32)) * (1u64 << 32);
        }
        if size > allocation || allocation - size >= 2048 {
            return Err(invalid());
        }
    }
    if size == 0 {
        return Err(invalid());
    }
    Ok(size)
}

pub(super) fn selectable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "parameter"
                | "package-file"
                | "bootloader"
                | "loader"
                | "idblock"
                | "gpt"
                | "backup"
                | "reserved"
                | "p"
                | "b"
                | "k"
                | "s"
                | "r"
                | "m"
                | "u"
                | "t"
                | "re"
        )
}

pub(super) fn inspect(path: &Path) -> Result<Package, String> {
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    let mut outer = [0; 102];
    file.read_exact(&mut outer).map_err(|_| invalid())?;
    if &outer[..4] != b"RKFW" {
        return Err(invalid());
    }
    let base = number(&outer, 0x21);
    let mut size = number(&outer, 0x25);
    if &outer[0x37..0x39] == b"HI" {
        size += number(&outer, 0x39) << 32;
    }
    if base < outer.len() as u64 || size < 2048 {
        return Err(invalid());
    }
    range(base, size, length)?;
    let boot_offset = number(&outer, 0x19);
    let boot_size = number(&outer, 0x1d);
    let boot = if boot_size > 0 {
        if boot_offset < outer.len() as u64 {
            return Err(invalid());
        }
        range(boot_offset, boot_size, base)?;
        Some((boot_offset, boot_size))
    } else {
        None
    };
    file.seek(SeekFrom::Start(base))
        .map_err(|error| error.to_string())?;
    let mut header = [0; 140];
    file.read_exact(&mut header).map_err(|_| invalid())?;
    if &header[..4] != b"RKAF" {
        return Err(invalid());
    }
    let count = number(&header, 136);
    if count == 0 || count > 256 {
        return Err(invalid());
    }
    let table_end = 140 + count * 112;
    range(0, table_end, size)?;
    let mut previous_end = table_end.max(2048);
    let mut members: Vec<(u64, String, u64, u64)> = Vec::new();
    let mut partitions = Vec::new();
    let mut names = HashSet::new();
    for index in 0..count {
        let mut entry = [0; 112];
        file.read_exact(&mut entry).map_err(|_| invalid())?;
        let name = text(&entry[..32])?.to_string();
        let source = text(&entry[32..92])?.to_string();
        let stored_offset = number(&entry, 96);
        let stored_size = number(&entry, 108);
        if source.starts_with("SELF") || stored_offset == 0 {
            continue;
        }
        let allocation = number(&entry, 104) * 2048;
        if allocation == 0 && stored_size == 0 {
            continue;
        }
        let entry_size = entry_size(number(&entry, 104), stored_size)?;
        let offset = if let Some(member) = members.iter().find(|member| {
            member.0 == stored_offset && member.1 == source && member.3 == entry_size
        }) {
            member.2
        } else {
            let mut offset = stored_offset;
            if offset < previous_end {
                offset += (previous_end - offset).div_ceil(1u64 << 32) * (1u64 << 32);
            }
            if offset < previous_end {
                return Err(invalid());
            }
            range(offset, entry_size.max(allocation), size)?;
            previous_end = offset + entry_size.max(allocation);
            members.push((stored_offset, source, offset, entry_size));
            offset
        };
        range(offset, entry_size, size)?;
        if selectable(&name) && entry_size > 0 {
            if !names.insert(name.clone()) {
                return Err(invalid());
            }
            partitions.push(Partition {
                index: index as u32,
                name,
                size: entry_size,
                offset: base + offset,
                flash_offset: number(&entry, 100),
            });
        }
    }
    Ok(Package { partitions, boot })
}

pub(super) struct Prepared {
    pub images: Vec<(Partition, PathBuf, u64)>,
    pub boot: Option<PathBuf>,
    _directory: tempfile::TempDir,
}

pub(super) fn prepare(
    path: &Path,
    selected: &[Partition],
    stop: &AtomicBool,
) -> Result<Prepared, String> {
    if selected.is_empty() {
        return Err(t!("rk_flashing.partitions.empty_selection").to_string());
    }
    let package = inspect(path)?;
    let mut seen = HashSet::new();
    if selected
        .iter()
        .any(|part| !seen.insert(part.index) || !package.partitions.contains(part))
    {
        return Err(t!("rk_flashing.source_changed").to_string());
    }
    let directory = tempfile::Builder::new()
        .prefix("shelllf-rk-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let mut source = File::open(path).map_err(|error| error.to_string())?;
    let mut images = Vec::new();
    for part in selected {
        let destination = directory
            .path()
            .join(format!("partition-{}.img", part.index));
        extract(&mut source, part.offset, part.size, &destination, stop)?;
        let expanded = expanded_size(&destination, part.size, stop)?;
        images.push((part.clone(), destination, expanded));
    }
    let boot = if let Some((offset, size)) = package.boot {
        let destination = directory.path().join("loader.bin");
        extract(&mut source, offset, size, &destination, stop)?;
        Some(destination)
    } else {
        None
    };
    Ok(Prepared {
        images,
        boot,
        _directory: directory,
    })
}

fn extract(
    source: &mut File,
    offset: u64,
    length: u64,
    destination: &Path,
    stop: &AtomicBool,
) -> Result<(), String> {
    source
        .seek(SeekFrom::Start(offset))
        .map_err(|error| error.to_string())?;
    let mut output = File::create(destination).map_err(|error| error.to_string())?;
    let mut remaining = length;
    let mut buffer = [0; 128 * 1024];
    while remaining > 0 {
        if stop.load(Ordering::Acquire) {
            return Err(t!("rk_flashing.command_interrupted").to_string());
        }
        let count = remaining.min(buffer.len() as u64) as usize;
        source
            .read_exact(&mut buffer[..count])
            .map_err(|error| error.to_string())?;
        output
            .write_all(&buffer[..count])
            .map_err(|error| error.to_string())?;
        remaining -= count as u64;
    }
    Ok(())
}

fn expanded_size(path: &Path, length: u64, stop: &AtomicBool) -> Result<u64, String> {
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let mut header = [0; 28];
    if length < 4 {
        return Ok(length);
    }
    file.read_exact(&mut header[..4]).map_err(|_| invalid())?;
    if &header[..4] != b"\x3a\xff\x26\xed" {
        return Ok(length);
    }
    file.read_exact(&mut header[4..]).map_err(|_| invalid())?;
    if u16::from_le_bytes(header[4..6].try_into().unwrap()) != 1 {
        return Err(invalid());
    }
    let block = number(&header, 12);
    if block == 0 || !block.is_multiple_of(4) {
        return Err(invalid());
    }
    let file_header = u64::from(u16::from_le_bytes(header[8..10].try_into().unwrap()));
    let chunk_header = u64::from(u16::from_le_bytes(header[10..12].try_into().unwrap()));
    let total_blocks = number(&header, 16);
    let chunks = number(&header, 20);
    if file_header < 28
        || file_header > length
        || chunk_header < 12
        || chunks == 0
        || chunks > (length - file_header) / chunk_header
    {
        return Err(invalid());
    }
    let mut position = file_header;
    let mut blocks = 0u64;
    for _ in 0..chunks {
        if stop.load(Ordering::Acquire) {
            return Err(t!("rk_flashing.command_interrupted").to_string());
        }
        file.seek(SeekFrom::Start(position))
            .map_err(|error| error.to_string())?;
        let mut chunk = [0; 12];
        file.read_exact(&mut chunk).map_err(|_| invalid())?;
        let kind = u16::from_le_bytes(chunk[..2].try_into().unwrap());
        let chunk_blocks = number(&chunk, 4);
        let chunk_size = number(&chunk, 8);
        let payload = match kind {
            0xcac1 => chunk_blocks.checked_mul(block).ok_or_else(invalid)?,
            0xcac2 => 4,
            0xcac3 => 0,
            0xcac4 if chunk_blocks == 0 => 4,
            _ => return Err(invalid()),
        };
        if chunk_size != chunk_header.checked_add(payload).ok_or_else(invalid)? {
            return Err(invalid());
        }
        range(position, chunk_size, length)?;
        position += chunk_size;
        blocks = blocks.checked_add(chunk_blocks).ok_or_else(invalid)?;
        if blocks > total_blocks {
            return Err(invalid());
        }
    }
    if blocks != total_blocks || position != length {
        return Err(invalid());
    }
    block
        .checked_mul(total_blocks)
        .filter(|size| *size > 0)
        .ok_or_else(invalid)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TargetPartition {
    pub name: String,
    pub offset: u64,
    pub sectors: u64,
}

pub(super) fn target_partitions(text: &str) -> Result<Vec<TargetPartition>, String> {
    if !text.contains("Partition Info(") {
        return Err(t!("rk_flashing.partitions.device_table").to_string());
    }
    let mut partitions = Vec::new();
    for line in text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() == 4 && fields[0].parse::<u32>().is_ok() {
            let offset = fields[1]
                .strip_prefix("0x")
                .and_then(|value| u64::from_str_radix(value, 16).ok());
            let sectors = fields[2]
                .strip_prefix("0x")
                .and_then(|value| u64::from_str_radix(value, 16).ok());
            if let (Some(offset), Some(sectors)) = (offset, sectors) {
                partitions.push(TargetPartition {
                    name: fields[3].into(),
                    offset,
                    sectors,
                });
            }
        }
    }
    if partitions.is_empty() {
        return Err(t!("rk_flashing.partitions.device_table").to_string());
    }
    Ok(partitions)
}

pub(super) fn validate_targets(
    images: &[(Partition, PathBuf, u64)],
    targets: &[TargetPartition],
) -> Result<(), String> {
    for (part, _, expanded) in images {
        let matching: Vec<_> = targets
            .iter()
            .filter(|target| target.name == part.name)
            .collect();
        if matching.len() != 1
            || matching[0].sectors == 0
            || *expanded > matching[0].sectors.saturating_mul(512)
        {
            return Err(t!(
                "rk_flashing.partitions.target_mismatch",
                name = part.name.clone()
            )
            .to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::{entry_size, inspect, prepare, selectable, target_partitions, validate_targets};
    use std::sync::atomic::AtomicBool;

    fn put32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn package_bytes() -> Vec<u8> {
        let boot = b"BOOT-DATA";
        let rootfs = b"ROOTFS-DATA!";
        let mut bytes = vec![0; 2048];
        bytes[..4].copy_from_slice(b"RKFW");
        put32(&mut bytes, 0x21, 2048);
        put32(&mut bytes, 0x25, 6144);
        bytes[0x37..0x39].copy_from_slice(b"HI");
        let parts: [(&str, &str, &[u8], u32); 3] = [
            ("boot", "boot.img", boot, 2048),
            ("rootfs", "rootfs.img", rootfs, 4096),
            ("parameter", "SELF", &[], 0),
        ];
        bytes.resize(2048 + 6144, 0);
        bytes[2048..2052].copy_from_slice(b"RKAF");
        put32(&mut bytes, 2048 + 4, 6144);
        put32(&mut bytes, 2048 + 136, parts.len() as u32);
        for (index, (name, path, data, data_offset)) in parts.iter().enumerate() {
            let entry = 2048 + 140 + index * 112;
            bytes[entry..entry + name.len()].copy_from_slice(name.as_bytes());
            bytes[entry + 32..entry + 32 + path.len()].copy_from_slice(path.as_bytes());
            put32(&mut bytes, entry + 96, *data_offset);
            put32(&mut bytes, entry + 100, 0);
            put32(&mut bytes, entry + 104, div_ceil(data.len() as u32, 2048));
            put32(&mut bytes, entry + 108, data.len() as u32);
            if !data.is_empty() {
                let start = 2048 + *data_offset as usize;
                bytes[start..start + data.len()].copy_from_slice(data);
            }
        }
        bytes
    }

    fn div_ceil(value: u32, unit: u32) -> u32 {
        value.div_ceil(unit)
    }

    #[test]
    fn reads_only_writable_partitions_from_an_rkfw_package() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("update.img");
        std::fs::write(&image, package_bytes()).unwrap();
        let package = inspect(&image).unwrap();
        assert_eq!(
            package
                .partitions
                .iter()
                .map(|part| part.name.as_str())
                .collect::<Vec<_>>(),
            ["boot", "rootfs"]
        );
        assert_eq!(package.partitions[0].size, 9);
        assert_eq!(package.partitions[0].offset, 4096);
    }

    #[test]
    fn extracts_selected_partitions_and_rejects_unknown_names() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("update.img");
        std::fs::write(&image, package_bytes()).unwrap();
        let package = inspect(&image).unwrap();
        let stop = AtomicBool::new(false);
        let prepared = prepare(&image, &package.partitions[..1], &stop).unwrap();
        assert_eq!(prepared.images.len(), 1);
        assert_eq!(
            std::fs::read(&prepared.images[0].1).unwrap()[..9],
            *b"BOOT-DATA"
        );
        let mut stale = package.partitions[0].clone();
        stale.name = "system".into();
        assert!(prepare(&image, &[stale], &stop).is_err());
    }

    #[test]
    fn device_table_names_and_capacity_are_checked_before_writing() {
        let output = "Partition Info(gpt):\nNO  LBA        Size       Name\n00  0x00000000 0x00004000 boot\n01  0x00004000 0x00008000 rootfs";
        let targets = target_partitions(output).unwrap();
        assert_eq!(targets[0].name, "boot");
        assert_eq!(targets[0].sectors, 0x4000);
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("update.img");
        std::fs::write(&image, package_bytes()).unwrap();
        let package = inspect(&image).unwrap();
        let stop = AtomicBool::new(false);
        let prepared = prepare(&image, &package.partitions, &stop).unwrap();
        validate_targets(&prepared.images, &targets).unwrap();
        assert!(target_partitions("Partition Info(gpt):\nnothing").is_err());
        let mut short = targets.clone();
        short[0].sectors = 0;
        assert!(validate_targets(&prepared.images[..1], &short).is_err());
        short[0].name = "other".into();
        assert!(validate_targets(&prepared.images[..1], &short).is_err());
    }

    #[test]
    fn packaging_entries_and_unsafe_names_are_not_flashable() {
        for name in ["parameter", "package-file", "boot", "rootfs", "boot_a"] {
            assert_eq!(
                selectable(name),
                !matches!(name, "parameter" | "package-file")
            );
        }
        for name in ["", "boot/../x", "a b", "-boot"] {
            assert!(!selectable(name), "{name}");
        }
    }

    #[test]
    fn sizes_wrap_at_four_gib_only_when_the_padded_allocation_requires_it() {
        assert_eq!(entry_size(1, 9).unwrap(), 9);
        assert_eq!(entry_size(0, 9).unwrap(), 9);
        let true_size = 4 * (1 << 30) + 512 * (1 << 20);
        assert_eq!(entry_size(0x24_0000, 512 * (1 << 20)).unwrap(), true_size);
        assert_eq!(
            entry_size(0x24_0001, 512 * (1 << 20) + 1).unwrap(),
            true_size + 1
        );
        assert!(entry_size(1, 5000).is_err());
        assert!(entry_size(1, 3000).is_err());
    }

    #[test]
    fn sparse_capacity_uses_expanded_blocks_and_rejects_inconsistent_chunks() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("sparse.img");
        let mut bytes = vec![0; 44];
        bytes[..4].copy_from_slice(b"\x3a\xff\x26\xed");
        bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        bytes[8..10].copy_from_slice(&28u16.to_le_bytes());
        bytes[10..12].copy_from_slice(&12u16.to_le_bytes());
        put32(&mut bytes, 12, 4096);
        put32(&mut bytes, 16, 32);
        put32(&mut bytes, 20, 1);
        bytes[28..30].copy_from_slice(&0xcac2u16.to_le_bytes());
        put32(&mut bytes, 32, 32);
        put32(&mut bytes, 36, 16);
        std::fs::write(&image, &bytes).unwrap();
        let stop = AtomicBool::new(false);
        assert_eq!(super::expanded_size(&image, 44, &stop).unwrap(), 32 * 4096);
        put32(&mut bytes, 16, 1);
        std::fs::write(&image, &bytes).unwrap();
        assert!(super::expanded_size(&image, 44, &stop).is_err());
        put32(&mut bytes, 16, 32);
        put32(&mut bytes, 36, 400);
        std::fs::write(&image, bytes).unwrap();
        assert!(super::expanded_size(&image, 44, &stop).is_err());
    }
}
