use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use super::*;
use crate::image::ConvertSummary;

mod gpt;
mod map;

const SECTOR: u64 = 512;
const MIB: u64 = 1024 * 1024;
const SECTORS_PER_MIB: u64 = MIB / SECTOR;
const GPT_TAIL: u64 = 33;
const STAMP: u32 = 0x5f0a_6c39;

fn io_error(error: std::io::Error) -> String {
    error.to_string()
}

fn write_at(file: &mut File, offset: u64, data: &[u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    file.write_all(data).map_err(io_error)
}

impl ConvertTarget {
    pub fn parse_storage_size(self, text: &str) -> Result<Option<u64>, String> {
        let text = text.trim().to_ascii_lowercase();
        if text.is_empty() || text == "auto" {
            return Ok(None);
        }
        let split = text
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(text.len());
        let (number, unit) = text.split_at(split);
        let scale = match unit.trim() {
            "" | "b" => 1,
            "k" | "kb" | "kib" => 1024,
            "m" | "mb" | "mib" => MIB,
            "g" | "gb" | "gib" => 1024 * MIB,
            _ => return Err("unsupported size unit".into()),
        };
        let bytes = number
            .parse::<u64>()
            .ok()
            .and_then(|amount| amount.checked_mul(scale))
            .ok_or("invalid image size")?;
        self.validate_size(bytes)?;
        Ok(Some(bytes))
    }

    fn validate_size(self, bytes: u64) -> Result<(), String> {
        if bytes == 0 || !bytes.is_multiple_of(SECTOR) || bytes / SECTOR > u64::from(u32::MAX) {
            return Err("image size must be a positive multiple of 512 bytes below 2 TiB".into());
        }
        if self.is_nor() && bytes > 4096 * MIB {
            return Err("SPI NOR image exceeds 4 GiB".into());
        }
        Ok(())
    }

    fn is_nor(self) -> bool {
        matches!(self, Self::SpiNorAuto | Self::SpiNor { .. })
    }
}

impl Firmware {
    pub fn convert_to_raw(
        &self,
        target: ConvertTarget,
        output: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<ConvertSummary, String> {
        self.convert_to_raw_with_size(target, None, output, cancel, progress)
    }

    pub fn convert_to_raw_with_size(
        &self,
        target: ConvertTarget,
        storage_size: Option<u64>,
        output: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<ConvertSummary, String> {
        check_cancel(cancel)?;
        if output.exists()
            && (!output.is_file()
                || output.canonicalize().map_err(io_error)?
                    == self.path().canonicalize().map_err(io_error)?)
        {
            return Err("choose a different output file from the input firmware".into());
        }
        if let Some(bytes) = storage_size {
            target.validate_size(bytes)?;
        }
        let issues = self.verify();
        if !issues.is_empty() {
            return Err(issues.join("; "));
        }
        let mbr = self.mbr()?;
        let copies = if target.is_nor() { 1 } else { 4 };
        if mbr.len() != copies * MBR_SIZE {
            return Err(format!(
                "firmware MBR does not match {target:?} storage (expected {copies} copies)"
            ));
        }
        for copy in mbr.as_chunks::<MBR_SIZE>().0 {
            if crc32fast::hash(&copy[4..]) != word(copy, 0)
                || copy[8..16] != *b"softw411"
                || copy[24..15392] != mbr[24..15392]
            {
                return Err("invalid Sunxi MBR checksum or inconsistent copies".into());
            }
        }
        let parts = self.partition_slice()?;
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent).map_err(io_error)?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
        let file = temporary.as_file_mut();
        let (output_size, logic_offset_sectors) = if target == ConvertTarget::Ufs {
            let size = self.write_ufs(file, &mbr, storage_size, cancel, progress)?;
            (size, target.logic_offset_sectors())
        } else {
            let layout = Layout::new(self, target, storage_size)?;
            let mut device = ImageDevice::new(file, layout, parts, cancel)?;
            let options = Options {
                mode: Mode::EraseAll,
                verify: true,
                post_action: PostAction::KeepInFes,
            };
            run_with_wire(&mut device, self, &options, cancel, &mut |event| {
                if let Event::Progress { written, total } = event {
                    progress(written, total);
                }
            })?;
            (layout.sectors * SECTOR, layout.offset)
        };
        check_cancel(cancel)?;
        file.sync_all().map_err(io_error)?;
        check_cancel(cancel)?;
        temporary
            .persist(output)
            .map_err(|error| error.error.to_string())?;
        Ok(ConvertSummary {
            output_size,
            partitions_written: parts.iter().filter(|part| part.entry.is_some()).count(),
            logic_offset_sectors,
        })
    }

    fn write_ufs(
        &self,
        file: &mut File,
        mbr: &[u8],
        storage_size: Option<u64>,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<u64, String> {
        let offset = ConvertTarget::Ufs.logic_offset_sectors() * SECTOR;
        let parts = self.partition_slice()?;
        let mut required = offset + mbr.len() as u64;
        let mut total = 0u64;
        for part in parts.iter().filter(|part| part.entry.is_some()) {
            if part.offset < mbr.len() as u64 {
                return Err(format!("{} overlaps the UFS partition table", part.name));
            }
            let bytes = part.expanded_size.unwrap_or(part.transfer_bytes);
            total = total.checked_add(bytes).ok_or("payload size overflow")?;
            let end = offset
                .checked_add(part.offset)
                .and_then(|start| start.checked_add(bytes))
                .ok_or("UFS image size overflow")?;
            required = required.max(end);
        }
        let size = storage_size.unwrap_or(required);
        if size < required {
            return Err(format!("UFS image needs at least {required} bytes"));
        }
        file.set_len(size).map_err(io_error)?;
        if let Some(entry) = self
            .entry("boot0_ufs.fex")
            .or_else(|| self.entry("boot0_sdcard.fex"))
            .or_else(|| self.find_subtype("BOOT0_0000000000"))
        {
            let data = self.read_entry(entry)?;
            if data.len() as u64 > (24576 - 16) * SECTOR {
                return Err("UFS Boot0 overlaps U-Boot".into());
            }
            write_at(file, 16 * SECTOR, &data)?;
            if 16 * SECTOR + data.len() as u64 <= 256 * SECTOR {
                write_at(file, 256 * SECTOR, &data)?;
            }
        }
        if let Some(entry) = self
            .entry("boot_package.fex")
            .or_else(|| self.entry("toc1.fex"))
            .or_else(|| self.entry("u-boot.fex"))
            .or_else(|| self.find_subtype("UBOOT_0000000000"))
        {
            let data = self.read_entry(entry)?;
            if 32800 * SECTOR + data.len() as u64 > offset {
                return Err("UFS U-Boot overlaps partition table".into());
            }
            write_at(file, 32800 * SECTOR, &data)?;
            if 24576 * SECTOR + data.len() as u64 <= 32800 * SECTOR {
                write_at(file, 24576 * SECTOR, &data)?;
            }
        }
        write_at(file, offset, mbr)?;
        let mut written = 0;
        for part in parts {
            let Some(entry) = &part.entry else { continue };
            let mut reader = self.open_entry(entry)?;
            sparse::stream_expanded(&mut reader, 0, entry.original, |relative, data| {
                check_cancel(cancel)?;
                write_at(file, offset + part.offset + relative, data)?;
                written += data.len() as u64;
                progress(written, total);
                Ok(())
            })?;
        }
        Ok(size)
    }
}

#[derive(Clone, Copy)]
struct Layout {
    storage: u32,
    boot_mode: u32,
    sectors: u64,
    offset: u64,
    uboot_start: u64,
}

impl Layout {
    fn new(firmware: &Firmware, target: ConvertTarget, size: Option<u64>) -> Result<Self, String> {
        let storage = match target {
            ConvertTarget::SpiNorAuto | ConvertTarget::SpiNor { .. } => STORAGE_SPINOR,
            ConvertTarget::SdCard => STORAGE_SDCARD,
            ConvertTarget::Emmc | ConvertTarget::SdNand => STORAGE_EMMC,
            ConvertTarget::Ufs => return Err("UFS uses the legacy layout".into()),
        };
        let nor = target.is_nor();
        let (offsets, secure) = map::detect(firmware)?;
        let medium = if nor { offsets.nor } else { offsets.mmc };
        let offset = medium
            .offset(secure)
            .unwrap_or(target.logic_offset_sectors());
        let uboot_start = offsets.uboot.unwrap_or(128);
        if (nor && !(9..offset).contains(&uboot_start)) || (!nor && offset <= 32800) {
            return Err("invalid boot area in firmware flash map".into());
        }
        let package = if nor {
            firmware
                .find_subtype("BOOTPKG-NOR00000")
                .or_else(|| firmware.entry("boot_package_nor.fex"))
        } else {
            firmware
                .find_subtype("BOOTPKG-00000000")
                .or_else(|| firmware.entry("boot_package.fex"))
        };
        let boot_mode = if secure {
            BOOT_MODE_TOC
        } else if package.is_some() {
            BOOT_MODE_PKG
        } else {
            BOOT_MODE_NORMAL
        };
        let last = firmware
            .partition_slice()?
            .last()
            .ok_or("empty partition table")?;
        let payload = last
            .expanded_size
            .unwrap_or(last.transfer_bytes)
            .div_ceil(SECTOR);
        let length = if last.sectors != 0 {
            last.sectors
        } else {
            payload.max(8 * SECTORS_PER_MIB)
        };
        let required = offset
            .checked_add(last.start_sector)
            .and_then(|end| end.checked_add(length))
            .and_then(|end| end.checked_add(if nor { 0 } else { GPT_TAIL }))
            .filter(|end| *end <= u64::from(u32::MAX))
            .ok_or("partition layout exceeds FES addressing")?;
        let bytes = match (target, size) {
            (_, Some(bytes)) => bytes,
            (ConvertTarget::SpiNor { size_mb }, _) => u64::from(size_mb) * MIB,
            (ConvertTarget::SpiNorAuto, _) => offsets.size_kib.unwrap_or(16 * 1024) * 1024,
            _ => required.next_multiple_of(SECTORS_PER_MIB) * SECTOR,
        };
        target.validate_size(bytes)?;
        if bytes / SECTOR < required {
            return Err(format!("image needs at least {} bytes", required * SECTOR));
        }
        Ok(Self {
            storage,
            boot_mode,
            sectors: bytes / SECTOR,
            offset,
            uboot_start,
        })
    }
}

fn word(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn checked_boot(tag: u32, data: &[u8], secure: bool) -> Result<&[u8], String> {
    if data.len() < 64 {
        return Err("boot component is missing or only a placeholder".into());
    }
    let (length_at, checksum_at) = match tag {
        TAG_BOOT1 if word(data, 16) == 0x8911_9800 => (36, 20),
        TAG_BOOT1 if !secure && &data[4..12] == b"uboot\0\0\0" => return Ok(data),
        TAG_BOOT1 => return Err("invalid U-Boot or TOC1 header".into()),
        _ if secure && &data[..8] == b"TOC0.GLH" => (28, 12),
        _ if !secure && &data[4..12] == b"eGON.BT0" => (16, 12),
        _ => return Err("invalid Boot0 or Preboot header".into()),
    };
    let len = word(data, length_at) as usize;
    if len < 64 || len > data.len() || !len.is_multiple_of(4) {
        return Err("invalid boot component length".into());
    }
    let mut checksum = Checksum::default();
    checksum.update(&data[..len]);
    let expected = word(data, checksum_at);
    if checksum
        .finalize()
        .wrapping_sub(expected)
        .wrapping_add(STAMP)
        != expected
    {
        return Err("boot component checksum mismatch".into());
    }
    Ok(&data[..len])
}

struct ImageDevice<'a> {
    file: &'a mut File,
    layout: Layout,
    port: Port,
    parts: &'a [Partition],
    reserved: Vec<Range<u64>>,
    preboot: bool,
    component: Vec<u8>,
    cancel: &'a AtomicBool,
}

impl<'a> ImageDevice<'a> {
    fn new(
        file: &'a mut File,
        layout: Layout,
        parts: &'a [Partition],
        cancel: &'a AtomicBool,
    ) -> Result<Self, String> {
        let size = layout.sectors * SECTOR;
        if layout.storage == STORAGE_SPINOR {
            let erased = vec![0xff; MIB as usize];
            let mut remaining = size;
            while remaining != 0 {
                check_cancel(cancel)?;
                let count = remaining.min(MIB);
                file.write_all(&erased[..count as usize])
                    .map_err(io_error)?;
                remaining -= count;
            }
        } else {
            file.set_len(size).map_err(io_error)?;
        }
        Ok(Self {
            file,
            layout,
            parts,
            cancel,
            port: Port {
                bus: 0,
                path: b"image".to_vec(),
            },
            reserved: Vec::new(),
            preboot: false,
            component: Vec::new(),
        })
    }

    fn write_boot(&mut self, tag: u32, data: &[u8]) -> Result<(), String> {
        if tag == TAG_PREBOOT && data.len() < 64 {
            return Ok(());
        }
        let data = checked_boot(tag, data, self.layout.boot_mode == BOOT_MODE_TOC)?;
        let length = (data.len() as u64).div_ceil(SECTOR);
        let nor = self.layout.storage == STORAGE_SPINOR;
        let positions = if nor {
            let (start, end) = match tag {
                TAG_BOOT0 => (0, self.layout.uboot_start.saturating_sub(8)),
                TAG_BOOT1 => (self.layout.uboot_start, self.layout.offset),
                _ => return Err("SPI NOR does not support Preboot".into()),
            };
            if start + length > end {
                return Err("boot component exceeds SPI NOR boot area".into());
            }
            (start..=end - length)
                .step_by(length.next_multiple_of(128) as usize)
                .collect::<Vec<_>>()
        } else {
            match tag {
                TAG_PREBOOT => {
                    self.preboot = true;
                    vec![3088, 1040]
                }
                TAG_BOOT0 => vec![if self.preboot { 2064 } else { 256 }, 16],
                TAG_BOOT1 => vec![24576, 32800],
                _ => return Err("unknown boot component".into()),
            }
        };
        for start in positions {
            check_cancel(self.cancel)?;
            let end = start + length;
            if end > self.layout.offset
                || self
                    .reserved
                    .iter()
                    .any(|range| start < range.end && range.start < end)
            {
                return Err(format!("overlapping boot component at sector {start}"));
            }
            self.reserved.push(start..end);
            write_at(self.file, start * SECTOR, data)?;
        }
        Ok(())
    }
}

impl Wire for ImageDevice<'_> {
    fn is_image(&self) -> bool {
        true
    }
    fn port(&self) -> &Port {
        &self.port
    }
    fn mode(&mut self) -> Result<u32, String> {
        Ok(2)
    }
    fn fel_soc_id(&self) -> Option<u16> {
        None
    }
    fn fel_write(&mut self, _: u32, _: &[u8]) -> Result<(), String> {
        Err("image has no FEL transport".into())
    }
    fn fel_exec(&mut self, _: u32) -> Result<(), String> {
        Err("image has no FEL transport".into())
    }
    fn fel_read(&mut self, _: u32, _: usize) -> Result<Vec<u8>, String> {
        Err("image has no FEL transport".into())
    }
    fn reconnect_fes(&mut self, _: &Port, _: Duration, _: &AtomicBool) -> Result<(), String> {
        Err("image is already in FES".into())
    }

    fn fes_query(&mut self, cmd: u32, _: &[u8], _: usize) -> Result<Vec<u8>, String> {
        let value = match cmd {
            FES_QUERY_STORAGE => self.layout.storage,
            FES_QUERY_SECURE => self.layout.boot_mode,
            FES_FLASH_SIZE => self.layout.sectors as u32,
            FES_FLASH_SET_ON | FES_FLASH_SET_OFF => return Ok(Vec::new()),
            _ => return Err("unsupported image query".into()),
        };
        Ok(value.to_le_bytes().to_vec())
    }

    fn fes_chunk(&mut self, data: &[u8], addr: u32, tag: u32, finish: bool) -> Result<(), String> {
        if tag == TAG_FLASH {
            let start = u64::from(addr);
            let end = start + (data.len() as u64).div_ceil(SECTOR);
            let tail = if self.layout.storage == STORAGE_SPINOR {
                0
            } else {
                GPT_TAIL
            };
            let limit = self.layout.sectors - self.layout.offset - tail;
            if end > limit
                || !self.parts.iter().any(|part| {
                    start >= part.start_sector
                        && (part.sectors == 0 || end <= part.start_sector + part.sectors)
                })
            {
                return Err("image write outside partition".into());
            }
            return write_at(self.file, (self.layout.offset + start) * SECTOR, data);
        }
        if addr as usize != self.component.len() {
            return Err("non-contiguous boot component".into());
        }
        self.component.extend_from_slice(data);
        if !finish {
            return Ok(());
        }
        let component = std::mem::take(&mut self.component);
        match tag {
            TAG_ERASE => Ok(()),
            TAG_MBR => gpt::write(self.file, self.layout, self.parts),
            TAG_PREBOOT | TAG_BOOT0 | TAG_BOOT1 => self.write_boot(tag, &component),
            _ => Err("unsupported image write".into()),
        }
    }

    fn fes_verify(&mut self, addr: u32, len: u64) -> Result<VerifyResp, String> {
        let start = self.layout.offset + u64::from(addr);
        self.file
            .seek(SeekFrom::Start(start * SECTOR))
            .map_err(io_error)?;
        let mut remaining = len;
        let mut buffer = vec![0; FLASH_CHUNK_BYTES];
        let mut checksum = Checksum::default();
        while remaining > 0 {
            check_cancel(self.cancel)?;
            let count = remaining.min(buffer.len() as u64) as usize;
            self.file
                .read_exact(&mut buffer[..count])
                .map_err(io_error)?;
            checksum.update(&buffer[..count]);
            remaining -= count as u64;
        }
        Ok(VerifyResp {
            flag: CRC_VALID_FLAG,
            fes_crc: 0,
            media_crc: checksum.finalize(),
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
        Err("cannot reboot an image".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mbr(start: u64, sectors: u64, copies: usize, ro: bool) -> Vec<u8> {
        let mut one = vec![0u8; MBR_SIZE];
        one[8..16].copy_from_slice(b"softw411");
        one[24..28].copy_from_slice(&1u32.to_le_bytes());
        let entry = &mut one[32..160];
        entry[4..8].copy_from_slice(&(start as u32).to_le_bytes());
        entry[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
        entry[32..36].copy_from_slice(b"boot");
        entry[56..60].copy_from_slice(&u32::from(ro).to_le_bytes());
        let crc = crc32fast::hash(&one[4..]);
        one[..4].copy_from_slice(&crc.to_le_bytes());
        one.repeat(copies)
    }

    fn spl(len: usize, secure: bool) -> Vec<u8> {
        let mut data = vec![0u8; len];
        if secure {
            data[..8].copy_from_slice(b"TOC0.GLH");
            data[28..32].copy_from_slice(&(len as u32).to_le_bytes());
        } else {
            data[4..12].copy_from_slice(b"eGON.BT0");
            data[16..20].copy_from_slice(&(len as u32).to_le_bytes());
        }
        for (index, byte) in data.iter_mut().enumerate().skip(32) {
            *byte = index as u8;
        }
        let mut checksum = Checksum::default();
        checksum.update(&data);
        let sum = checksum.finalize().wrapping_add(STAMP);
        data[12..16].copy_from_slice(&sum.to_le_bytes());
        data
    }

    fn uboot() -> Vec<u8> {
        let mut data = vec![0u8; 512];
        data[4..12].copy_from_slice(b"uboot\0\0\0");
        data
    }

    fn image(entries: &[(&str, &str, &str, Vec<u8>)]) -> (tempfile::NamedTempFile, Firmware) {
        let mut bytes = vec![0u8; 1024 * (entries.len() + 1)];
        bytes[..8].copy_from_slice(b"IMAGEWTY");
        bytes[8..12].copy_from_slice(&0x300u32.to_le_bytes());
        bytes[32..36].copy_from_slice(&1024u32.to_le_bytes());
        bytes[60..64].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (index, (name, main_type, subtype, data)) in entries.iter().enumerate() {
            let offset = bytes.len() as u64;
            bytes.extend_from_slice(data);
            bytes.resize(bytes.len().next_multiple_of(1024), 0);
            let entry = &mut bytes[(index + 1) * 1024..(index + 2) * 1024];
            entry[..4].copy_from_slice(&256u32.to_le_bytes());
            entry[8..8 + main_type.len()].copy_from_slice(main_type.as_bytes());
            entry[16..16 + subtype.len()].copy_from_slice(subtype.as_bytes());
            entry[36..36 + name.len()].copy_from_slice(name.as_bytes());
            entry[292..300].copy_from_slice(&(data.len() as u64).to_le_bytes());
            entry[300..308].copy_from_slice(&(data.len() as u64).to_le_bytes());
            entry[308..316].copy_from_slice(&offset.to_le_bytes());
        }
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let firmware = Firmware::open(file.path()).unwrap();
        (file, firmware)
    }

    fn mmc_image(secure: bool) -> (tempfile::NamedTempFile, Firmware) {
        let partition = b"[partition]\nname=boot\ndownloadfile=boot.fex\n";
        let payload = b"PARTITION_DATA".to_vec();
        let boot0 = spl(512, secure);
        let mut uboot = uboot();
        if secure {
            uboot[4..12].copy_from_slice(b"TOC1\0\0\0\0");
            uboot[16..20].copy_from_slice(&0x8911_9800u32.to_le_bytes());
            uboot[20..24].copy_from_slice(&[0u8; 4]);
            uboot[36..40].copy_from_slice(&512u32.to_le_bytes());
            // patch_uboot recomputes the TOC1 checksum after changing the flags.
            let checksum = toc1_checksum(&uboot);
            uboot[20..24].copy_from_slice(&checksum.to_le_bytes());
        }
        let mut entries = vec![
            (
                "sunxi_mbr.fex",
                "12345678",
                "1234567890___MBR",
                mbr(128, 2048, 4, true),
            ),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                partition.to_vec(),
            ),
            (
                if secure {
                    "toc0_sdcard.fex"
                } else {
                    "boot0_sdcard.fex"
                },
                "12345678",
                if secure {
                    "TOC0_00000000000"
                } else {
                    "1234567890BOOT_0"
                },
                boot0,
            ),
            (
                if secure { "toc1.fex" } else { "u-boot.fex" },
                "12345678",
                if secure {
                    "TOC1_00000000000"
                } else {
                    "UBOOT_0000000000"
                },
                uboot,
            ),
            ("boot.fex", "RFSFAT16", "BOOT_FEX00000000", payload),
        ];
        if secure {
            let mut flags = vec![0u8; 2048];
            flags[4..12].copy_from_slice(b"uboot\0\0\0");
            flags[1286] = 1;
            entries.push(("u-boot-efex.fex", "12345678", "UBOOT_EFEX000000", flags));
        }
        image(&entries)
    }

    fn toc1_checksum(data: &[u8]) -> u32 {
        let mut checksum = Checksum::default();
        checksum.update(&data[..512]);
        checksum.finalize().wrapping_add(STAMP)
    }

    fn convert(
        fw: &Firmware,
        target: ConvertTarget,
        size: Option<u64>,
        output: &Path,
    ) -> Result<ConvertSummary, String> {
        fw.convert_to_raw_with_size(
            target,
            size,
            output,
            &AtomicBool::new(false),
            &mut |_, _| {},
        )
    }

    #[test]
    fn storage_size_accepts_units_and_rejects_invalid_values() {
        let target = ConvertTarget::SdCard;
        assert_eq!(target.parse_storage_size("auto"), Ok(None));
        assert_eq!(target.parse_storage_size("512MB"), Ok(Some(512 * MIB)));
        assert_eq!(target.parse_storage_size(" 1g "), Ok(Some(1024 * MIB)));
        assert_eq!(
            target.parse_storage_size("0"),
            Err("image size must be a positive multiple of 512 bytes below 2 TiB".into())
        );
        assert!(target.parse_storage_size("513").is_err());
        assert!(target.parse_storage_size("8TB").is_err());
    }

    #[test]
    fn flash_map_offsets_capacity_and_uboot_start_come_from_the_dtb() {
        let mut strings = Vec::new();
        let mut structure = Vec::new();
        let begin = |structure: &mut Vec<u8>, name: &str| {
            structure.extend_from_slice(&1u32.to_be_bytes());
            structure.extend_from_slice(name.as_bytes());
            structure.push(0);
            structure.resize(structure.len().next_multiple_of(4), 0);
        };
        let end = |structure: &mut Vec<u8>| structure.extend_from_slice(&2u32.to_be_bytes());
        let property = |structure: &mut Vec<u8>, strings: &mut Vec<u8>, name: &str, value: u32| {
            let at = strings.len() as u32;
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
            structure.extend_from_slice(&3u32.to_be_bytes());
            structure.extend_from_slice(&4u32.to_be_bytes());
            structure.extend_from_slice(&at.to_be_bytes());
            structure.extend_from_slice(&value.to_be_bytes());
        };
        begin(&mut structure, "");
        begin(&mut structure, "soc");
        begin(&mut structure, "sunxi_flashmap");
        begin(&mut structure, "sdmmc_map");
        property(&mut structure, &mut strings, "logic_offset", 40960);
        property(&mut structure, &mut strings, "secure_logic_offset", 41088);
        end(&mut structure);
        begin(&mut structure, "nor_map");
        property(&mut structure, &mut strings, "logic_offset", 6000);
        property(&mut structure, &mut strings, "secure_logic_offset", 6100);
        property(&mut structure, &mut strings, "uboot_start", 64);
        property(&mut structure, &mut strings, "flash_size", 8192);
        end(&mut structure);
        end(&mut structure);
        end(&mut structure);
        end(&mut structure);
        let total = 40 + structure.len() + strings.len();
        let mut dtb = Vec::new();
        for value in [
            0xd00d_feedu32,
            total as u32,
            40,
            (40 + structure.len()) as u32,
            0,
            17,
            16,
            0,
            strings.len() as u32,
            structure.len() as u32,
        ] {
            dtb.extend_from_slice(&value.to_be_bytes());
        }
        dtb.extend_from_slice(&structure);
        dtb.extend_from_slice(&strings);
        let offsets = super::map::parse(&dtb).unwrap();
        assert_eq!(offsets.mmc.plain, Some(40960));
        assert_eq!(offsets.mmc.secure, Some(41088));
        assert_eq!(offsets.nor.plain, Some(6000));
        assert_eq!(offsets.nor.secure, Some(6100));
        assert_eq!(offsets.uboot, Some(64));
        assert_eq!(offsets.size_kib, Some(8192));
    }

    #[test]
    fn mmc_and_sd_generate_primary_and_backup_gpt_and_write_boot_copies() {
        let dir = tempfile::tempdir().unwrap();
        for target in [
            ConvertTarget::Emmc,
            ConvertTarget::SdCard,
            ConvertTarget::SdNand,
        ] {
            let (_file, fw) = mmc_image(false);
            let output = dir.path().join(format!("{target:?}.img"));
            let summary = convert(&fw, target, None, &output).unwrap();
            assert_eq!(summary.logic_offset_sectors, 40960);
            assert_eq!(summary.output_size, 45056 * 512);
            let bytes = fs::read(&output).unwrap();
            let partition = ((40960 + 128) * 512) as usize;
            assert_eq!(&bytes[partition..partition + 14], b"PARTITION_DATA");
            assert_eq!(&bytes[(16 * 512) as usize..][..512], &spl(512, false));
            assert_eq!(&bytes[(256 * 512) as usize..][..512], &spl(512, false));
            assert_eq!(&bytes[(24576 * 512) as usize..][..512], &uboot());
            assert_eq!(&bytes[(32800 * 512) as usize..][..512], &uboot());
            let parsed =
                crate::image::parse_gpt(&bytes[..(8192 + 128) as usize], 40960, 45056).unwrap();
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].name, "boot");
            assert_eq!(parsed[0].start_sector, 128);
            assert_eq!(parsed[0].sectors, 45056 - 33 - (40960 + 128));
            assert_eq!(&bytes[(45056 * 512 - 512) as usize..][..8], b"EFI PART");
            assert_eq!(
                bytes[446..462],
                [
                    0, 0, 2, 0, 0xee, 0xff, 0xff, 0xff, 1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff
                ]
            );
        }
    }

    #[test]
    fn user_size_extends_udisk_and_too_small_or_wrong_storage_never_replaces_output() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("card.img");
        fs::write(&output, b"old image").unwrap();
        let (_file, fw) = mmc_image(false);
        assert!(convert(&fw, ConvertTarget::SdCard, Some(16 * MIB), &output).is_err());
        assert!(convert(&fw, ConvertTarget::SpiNorAuto, None, &output).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"old image");
        let summary = convert(&fw, ConvertTarget::SdCard, Some(64 * MIB), &output).unwrap();
        assert_eq!(summary.output_size, 64 * MIB);
        let bytes = fs::read(&output).unwrap();
        let parsed =
            crate::image::parse_gpt(&bytes[..(8192 + 128) as usize], 40960, (64 * MIB) / 512)
                .unwrap();
        assert_eq!(parsed[0].sectors, (64 * MIB) / 512 - 33 - (40960 + 128));
    }

    #[test]
    fn spi_nor_validates_components_repeats_them_and_omits_backup_gpt() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("nor.bin");
        let boot0 = spl(512, false);
        let (_file, fw) = image(&[
            (
                "sunxi_mbr.fex",
                "12345678",
                "1234567890___MBR",
                mbr(256, 0, 1, false),
            ),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                b"[partition]\nname=boot\ndownloadfile=boot.fex\n".to_vec(),
            ),
            (
                "boot0_spinor.fex",
                "12345678",
                "1234567890BNOR_0",
                boot0.clone(),
            ),
            ("u-boot.fex", "12345678", "UBOOT_0000000000", uboot()),
            (
                "boot.fex",
                "RFSFAT16",
                "BOOT_FEX00000000",
                b"NOR_DATA".to_vec(),
            ),
        ]);
        let summary = convert(&fw, ConvertTarget::SpiNorAuto, None, &output).unwrap();
        assert_eq!(summary.output_size, 16 * MIB);
        assert_eq!(summary.logic_offset_sectors, 2016);
        let bytes = fs::read(&output).unwrap();
        assert_eq!(&bytes[(150 * 512) as usize..][..4], &[0xff; 4]);
        assert_eq!(&bytes[(2016 * 512 + 510) as usize..][..2], &[0x55, 0xaa]);
        assert_eq!(&bytes[(2016 * 512 + 512) as usize..][..8], b"EFI PART");
        assert_eq!(&bytes[((2016 + 256) * 512) as usize..][..8], b"NOR_DATA");
        assert!(bytes.windows(512).any(|window| window == boot0.as_slice()));
        assert!(
            bytes
                .windows(512)
                .any(|window| window == uboot().as_slice())
        );
        let region = &bytes[2016 * 512..];
        let entry = &region[1024..1152];
        assert_eq!(u64::from_le_bytes(entry[32..40].try_into().unwrap()), 256);
        assert_eq!(
            u64::from_le_bytes(entry[40..48].try_into().unwrap()),
            (16 * MIB) / 512 - 2016 - 1
        );
    }

    #[test]
    fn bad_boot_checksum_or_cancellation_leaves_no_converted_file() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("bad.img");
        let (_file, fw) = mmc_image(false);
        let cancel = AtomicBool::new(true);
        assert!(
            fw.convert_to_raw(ConvertTarget::Emmc, &output, &cancel, &mut |_, _| {})
                .is_err()
        );
        assert!(!output.exists());
        let mut boot = spl(512, false);
        boot[12] ^= 1;
        let partition = b"[partition]\nname=boot\ndownloadfile=boot.fex\n";
        let (_file, invalid) = image(&[
            (
                "sunxi_mbr.fex",
                "12345678",
                "1234567890___MBR",
                mbr(128, 2048, 4, false),
            ),
            (
                "sys_partition.fex",
                "COMMON",
                "SYS_CONFIG000000",
                partition.to_vec(),
            ),
            ("boot0_sdcard.fex", "12345678", "1234567890BOOT_0", boot),
            ("u-boot.fex", "12345678", "UBOOT_0000000000", uboot()),
            ("boot.fex", "RFSFAT16", "BOOT_FEX00000000", b"DATA".to_vec()),
        ]);
        let error = convert(&invalid, ConvertTarget::Emmc, None, &output).unwrap_err();
        assert!(error.contains("checksum"), "{error}");
        assert!(!output.exists());
    }

    #[test]
    fn secure_firmware_uses_toc0_and_toc1_components() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("secure.img");
        let (_file, fw) = mmc_image(true);
        let summary = convert(&fw, ConvertTarget::Emmc, None, &output).unwrap();
        assert_eq!(summary.partitions_written, 1);
        let bytes = fs::read(output).unwrap();
        assert_eq!(&bytes[(16 * 512) as usize..][..8], b"TOC0.GLH");
        assert_eq!(&bytes[(32800 * 512 + 4) as usize..][..4], b"TOC1");
    }
}
