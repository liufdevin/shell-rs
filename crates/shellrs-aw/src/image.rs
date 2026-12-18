use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use sha2::{Digest, Sha256};

use crate::sparse;

const SECTOR: u64 = 512;
const MBR_SIZE: usize = 16 * 1024;
const MAX_ENTRIES: u32 = 4096;

fn word(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| "invalid IMAGEWTY field".to_string())
}

fn dword(bytes: &[u8], at: usize) -> Result<u64, String> {
    Ok(word(bytes, at)? as u64 | ((word(bytes, at + 4)? as u64) << 32))
}

fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("cancelled".into())
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub main_type: String,
    pub subtype: String,
    pub offset: u64,
    pub stored: u64,
    pub original: u64,
    pub checksum: u32,
    pub encrypted: bool,
    pub sparse: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    pub index: u32,
    pub name: String,
    pub download_file: Option<String>,
    pub start_sector: u64,
    pub sectors: u64,
    pub offset: u64,
    pub size: u64,
    pub expanded_size: Option<u64>,
    pub entry: Option<Entry>,
    pub keep_data: bool,
    pub ro: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionChange {
    pub name: String,
    pub before: Option<(u64, u64, String)>,
    pub after: Option<(u64, u64, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MbrPartition {
    pub name: String,
    pub start_sector: u64,
    pub sectors: u64,
    pub keydata: bool,
    pub ro: bool,
}

#[derive(Clone, Debug)]
pub struct Firmware {
    path: PathBuf,
    file: std::sync::Arc<File>,
    pub size: u64,
    pub version: u32,
    pub encrypted: bool,
    pub firmware_id: u32,
    pub hardware_id: u32,
    entries: Vec<Entry>,
}

impl Firmware {
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::from_file(path, File::open(path).map_err(|error| error.to_string())?)
    }

    pub fn open_for_flash(path: &Path) -> Result<Self, String> {
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
        }
        Self::from_file(path, options.open(path).map_err(|error| error.to_string())?)
    }

    fn from_file(path: &Path, file: File) -> Result<Self, String> {
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if size < 64 {
            return Err("firmware is too short for an IMAGEWTY header".into());
        }
        let mut header = [0u8; 64];
        read_exact_at(&file, &mut header, 0).map_err(|e| e.to_string())?;
        if &header[..8] != b"IMAGEWTY" {
            if header[..4].iter().any(|b| *b != 0) {
                return Err("firmware is encrypted or not an Allwinner IMAGEWTY image".into());
            }
            return Err("not an Allwinner IMAGEWTY image".into());
        }
        let version = word(&header, 8)?;
        let is_v1 = match version {
            0x100 | 0x200 => true,
            0x300 | 0x403 => false,
            _ => return Err(format!("unsupported IMAGEWTY version 0x{version:x}")),
        };
        let (stride_at, count_at) = if is_v1 { (28, 56) } else { (32, 60) };
        let stride = u64::from(word(&header, stride_at)?);
        let count = word(&header, count_at)?;
        if !(512..=4096).contains(&stride) || count > MAX_ENTRIES {
            return Err("invalid IMAGEWTY file table".into());
        }
        let table_end = stride
            .checked_mul(u64::from(count) + 1)
            .ok_or("file table overflow")?;
        if table_end > size {
            return Err("IMAGEWTY file table exceeds firmware size".into());
        }
        let mut entries = Vec::with_capacity(count as usize);
        let mut raw = vec![0u8; stride as usize];
        for index in 0..count {
            read_exact_at(&file, &mut raw, stride * (u64::from(index) + 1))
                .map_err(|e| e.to_string())?;
            let name_len = word(&raw, 0)? as usize;
            if name_len > 256 {
                return Err("invalid IMAGEWTY filename length".into());
            }
            let (name, stored, original, offset, checksum) = if is_v1 {
                let name = text(raw.get(52..308).ok_or("truncated IMAGEWTY entry")?);
                (
                    name,
                    u64::from(word(&raw, 36)?),
                    u64::from(word(&raw, 40)?),
                    u64::from(word(&raw, 44)?),
                    word(&raw, 48)?,
                )
            } else {
                let fixed_name = text(raw.get(36..292).ok_or("truncated IMAGEWTY entry")?);
                let name = if fixed_name.is_empty() {
                    text(
                        raw.get(36..36 + name_len)
                            .ok_or("truncated IMAGEWTY entry")?,
                    )
                } else {
                    fixed_name
                };
                (
                    name,
                    dword(&raw, 292)?,
                    dword(&raw, 300)?,
                    dword(&raw, 308)?,
                    word(&raw, 380)?,
                )
            };
            let main_type = text(raw.get(8..16).unwrap_or_default());
            let subtype = text(raw.get(16..32).unwrap_or_default());
            if offset.checked_add(stored).is_none_or(|end| end > size)
                || original > stored
                || (stored > 0 && offset < table_end)
            {
                return Err(format!("entry {name} exceeds firmware size"));
            }
            let sparse = is_sparse_at(&file, offset, original);
            entries.push(Entry {
                name,
                main_type,
                subtype,
                offset,
                stored,
                original,
                checksum,
                encrypted: false,
                sparse,
            });
        }
        let attr = word(&header, 20).unwrap_or(0);
        let (firmware_id, hardware_id) = if is_v1 {
            (
                word(&header, 44).unwrap_or(0),
                word(&header, 40).unwrap_or(0),
            )
        } else {
            (
                word(&header, 48).unwrap_or(0),
                word(&header, 44).unwrap_or(0),
            )
        };
        let firmware = Self {
            path: path.to_path_buf(),
            file: std::sync::Arc::new(file),
            size,
            version,
            encrypted: attr != 0 && entries.is_empty(),
            firmware_id,
            hardware_id,
            entries,
        };
        Ok(firmware)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    pub(crate) fn file(&self) -> Result<File, String> {
        File::open(&self.path).map_err(|error| error.to_string())
    }
    pub fn is_encrypted(&self) -> bool {
        self.encrypted || self.entries.is_empty()
    }

    pub fn entry(&self, name: &str) -> Option<&Entry> {
        let lower = name.to_ascii_lowercase();
        self.entries
            .iter()
            .find(|e| e.name.to_ascii_lowercase() == lower)
    }

    pub fn entry_by_subtype(&self, main_type: &str, subtype: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.main_type == main_type && e.subtype == subtype)
    }

    pub fn find_subtype(&self, subtype: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.subtype == subtype)
    }

    pub fn read_entry(&self, entry: &Entry) -> Result<Vec<u8>, String> {
        if entry.original > 32 * 1024 * 1024 {
            return Err("firmware metadata or boot image too large".into());
        }
        let length = usize::try_from(entry.original).map_err(|_| "firmware entry is too large")?;
        let mut data = vec![0u8; length];
        read_exact_at(&self.file, &mut data, entry.offset).map_err(|e| e.to_string())?;
        Ok(data)
    }

    pub fn read_entry_prefix(&self, entry: &Entry, length: usize) -> Result<Vec<u8>, String> {
        let length = usize::try_from(entry.stored.min(length as u64)).unwrap_or(0);
        let mut data = vec![0u8; length];
        read_exact_at(&self.file, &mut data, entry.offset).map_err(|e| e.to_string())?;
        Ok(data)
    }

    pub(crate) fn mbr(&self) -> Result<Vec<u8>, String> {
        let mbr_entry = self
            .entry("sunxi_mbr.fex")
            .or_else(|| self.entry("mbr.fex"))
            .or_else(|| self.find_subtype("1234567890___MBR"))
            .ok_or_else(|| "firmware has no partition table (MBR)".to_string())?;
        self.read_entry(mbr_entry)
    }

    pub fn partitions(&self) -> Result<Vec<Partition>, String> {
        let mbr = self.mbr()?;
        let raw_parts = parse_mbr(&mbr)?;
        let config = self.partition_config()?;
        let mut reader = self.file()?;
        let mut result = Vec::with_capacity(raw_parts.len());
        for (ix, raw_part) in raw_parts.into_iter().enumerate() {
            let info = config.get(&raw_part.name.to_ascii_lowercase());
            let download_file = info
                .and_then(|i| i.download_file.clone())
                .filter(|f| !f.is_empty());
            let keep_data = info.is_some_and(|info| info.keep_data)
                || raw_part.keydata
                || matches!(
                    raw_part.name.to_ascii_lowercase().as_str(),
                    "udisk"
                        | "private"
                        | "reserve"
                        | "data"
                        | "userdata"
                        | "user_data"
                        | "persist"
                        | "factory"
                        | "secure"
                        | "config"
                        | "misc"
                );
            let entry = download_file.as_deref().and_then(|file| {
                let subtype = download_subtype(file);
                self.entry_by_subtype("RFSFAT16", &subtype)
                    .or_else(|| self.entry_by_subtype("12345678", &subtype))
                    .or_else(|| self.entry(file))
            });
            let size = raw_part
                .sectors
                .checked_mul(SECTOR)
                .ok_or("partition size overflow")?;
            let offset = raw_part
                .start_sector
                .checked_mul(SECTOR)
                .ok_or("partition start overflow")?;
            offset.checked_add(size).ok_or("partition end overflow")?;
            let expanded_size = match entry {
                Some(entry) => sparse::expanded_size(&mut reader, entry.offset, entry.original)?,
                None => None,
            };
            result.push(Partition {
                index: ix as u32,
                name: raw_part.name,
                download_file,
                start_sector: raw_part.start_sector,
                sectors: raw_part.sectors,
                offset,
                size,
                expanded_size,
                entry: entry.cloned(),
                keep_data,
                ro: raw_part.ro,
            });
        }
        Ok(result)
    }

    fn partition_config(&self) -> Result<BTreeMap<String, PartitionConfig>, String> {
        let entry = self
            .entry("sys_partition.fex")
            .or_else(|| self.find_subtype("SYS_CONFIG000000"))
            .ok_or("missing sys_partition.fex")?;
        let bytes = self.read_entry(entry)?;
        let text = String::from_utf8_lossy(&bytes);
        let mut map = BTreeMap::new();
        let mut current: Option<PartitionConfig> = None;
        for line in text.lines() {
            let line = line
                .split(';')
                .next()
                .unwrap_or_default()
                .trim_matches(['\0', ' ', '\t', '\r']);
            if line.eq_ignore_ascii_case("[partition]") {
                if let Some(cfg) = current.take()
                    && !cfg.name.is_empty()
                {
                    map.insert(cfg.name.to_ascii_lowercase(), cfg);
                }
                current = Some(PartitionConfig::default());
                continue;
            }
            if line.starts_with('[') {
                if let Some(cfg) = current.take()
                    && !cfg.name.is_empty()
                {
                    map.insert(cfg.name.to_ascii_lowercase(), cfg);
                }
                continue;
            }
            let Some(cfg) = current.as_mut() else {
                continue;
            };
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches('"');
            match key.trim() {
                "name" => cfg.name = value.to_string(),
                "downloadfile" => cfg.download_file = Some(value.to_string()),
                "keydata" => cfg.keep_data = value != "0",
                _ => {}
            }
        }
        if let Some(cfg) = current
            && !cfg.name.is_empty()
        {
            map.insert(cfg.name.to_ascii_lowercase(), cfg);
        }
        if map.is_empty() {
            return Err("empty sys_partition.fex".into());
        }
        Ok(map)
    }

    pub fn verify(&self) -> Vec<String> {
        let mut issues = Vec::new();
        if self.is_encrypted() {
            issues.push("firmware is encrypted or has no readable entries".into());
        }
        let parts = match self.partitions() {
            Ok(parts) => parts,
            Err(error) => return vec![error],
        };
        if !parts.iter().any(|part| part.entry.is_some()) {
            issues.push("no writable partition images".into());
        }
        let mut ranges: Vec<(u64, u64, String)> = Vec::new();
        let mut names = HashSet::new();
        for (ix, part) in parts.iter().enumerate() {
            let is_last = ix + 1 == parts.len();
            if part.name.is_empty() || !names.insert(part.name.to_ascii_lowercase()) {
                issues.push(format!("duplicate or empty partition name: {}", part.name));
            }
            if let Some(file) = &part.download_file {
                match &part.entry {
                    None => issues.push(format!(
                        "{}: image {} is missing from firmware",
                        part.name, file
                    )),
                    Some(entry) => {
                        let data_size = part.expanded_size.unwrap_or(entry.original);
                        if data_size == 0 {
                            issues.push(format!("{}: image is empty", part.name));
                        } else if part.size > 0 && data_size > part.size {
                            issues.push(format!(
                                "{}: image ({data_size} bytes) exceeds partition capacity ({} bytes)",
                                part.name, part.size
                            ));
                        } else if part.size == 0 && !is_last {
                            issues.push(format!(
                                "{}: non-trailing partition has zero capacity",
                                part.name
                            ));
                        }
                    }
                }
            }
            if part.sectors > 0 {
                let end = part.offset.saturating_add(part.size);
                if let Some((start, end_old, name)) = ranges
                    .iter()
                    .find(|(start, end_old, _)| part.offset < *end_old && *start < end)
                {
                    issues.push(format!(
                        "{} overlaps {} ({start}..{end_old})",
                        part.name, name
                    ));
                }
                ranges.push((part.offset, end, part.name.clone()));
            } else if part.offset > 0
                && let Some((start, end_old, name)) = ranges
                    .iter()
                    .find(|(start, end_old, _)| part.offset >= *start && part.offset < *end_old)
            {
                issues.push(format!(
                    "{} starts inside {} ({start}..{end_old})",
                    part.name, name
                ));
            }
        }
        issues
    }

    pub fn extract_entry(&self, entry: &Entry, destination: &Path) -> Result<u64, String> {
        self.extract_entry_cancellable(entry, destination, &AtomicBool::new(false))
    }

    pub fn extract_entry_cancellable(
        &self,
        entry: &Entry,
        destination: &Path,
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        check_cancel(cancel)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut src = self.file()?;
        src.seek(SeekFrom::Start(entry.offset))
            .map_err(|e| e.to_string())?;
        let mut out = File::create_new(destination).map_err(|e| e.to_string())?;
        let mut left = entry.original;
        let mut buf = vec![0u8; 128 * 1024];
        while left > 0 {
            check_cancel(cancel)?;
            let take = left.min(buf.len() as u64) as usize;
            src.read_exact(&mut buf[..take])
                .map_err(|e| e.to_string())?;
            out.write_all(&buf[..take]).map_err(|e| e.to_string())?;
            left -= take as u64;
        }
        Ok(entry.original)
    }

    pub fn extract_all(&self, directory: &Path) -> Result<Vec<(String, u64)>, String> {
        self.extract_all_cancellable(directory, &AtomicBool::new(false))
    }

    pub fn extract_all_cancellable(
        &self,
        directory: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<(String, u64)>, String> {
        check_cancel(cancel)?;
        fs::create_dir_all(directory).map_err(|e| e.to_string())?;
        let mut result = Vec::new();
        let mut used = HashSet::new();
        for (ix, entry) in self.entries.iter().enumerate() {
            check_cancel(cancel)?;
            let safe: String = entry
                .name
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || "._-".contains(c) {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let base = if safe.is_empty() || safe == "." || safe == ".." {
                format!("entry_{ix}.bin")
            } else {
                safe
            };
            let name = unique_name(&base, &mut used);
            let written = self.extract_entry_cancellable(entry, &directory.join(&name), cancel)?;
            result.push((name, written));
        }
        Ok(result)
    }

    pub fn extract_partition(&self, name: &str, destination: &Path) -> Result<u64, String> {
        self.extract_partition_cancellable(name, destination, &AtomicBool::new(false))
    }

    pub fn extract_partition_cancellable(
        &self,
        name: &str,
        destination: &Path,
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        check_cancel(cancel)?;
        let parts = self.partitions()?;
        let part = parts
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("unknown partition {name}"))?;
        let entry = part
            .entry
            .as_ref()
            .ok_or_else(|| format!("{} has no image", part.name))?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = File::create_new(destination).map_err(|e| e.to_string())?;
        let mut src = self.file()?;
        let size = sparse::stream_expanded(&mut src, entry.offset, entry.original, |_, buf| {
            check_cancel(cancel)?;
            out.write_all(buf).map_err(|e| e.to_string())
        })?;
        Ok(size)
    }

    pub fn compare(&self, other: &Self) -> Result<Vec<PartitionChange>, String> {
        self.compare_cancellable(other, &AtomicBool::new(false))
    }

    pub fn compare_cancellable(
        &self,
        other: &Self,
        cancel: &AtomicBool,
    ) -> Result<Vec<PartitionChange>, String> {
        check_cancel(cancel)?;
        let a = self.partitions()?;
        let b = other.partitions()?;
        let mut names: Vec<String> = a
            .iter()
            .chain(&b)
            .map(|p| p.name.to_ascii_lowercase())
            .collect();
        names.sort();
        names.dedup();
        let mut changes = Vec::new();
        for name in names {
            check_cancel(cancel)?;
            let left = a.iter().find(|p| p.name.eq_ignore_ascii_case(&name));
            let right = b.iter().find(|p| p.name.eq_ignore_ascii_case(&name));
            let left_summary = left
                .map(|part| self.partition_summary(part, cancel))
                .transpose()?;
            let right_summary = right
                .map(|part| other.partition_summary(part, cancel))
                .transpose()?;
            if left_summary != right_summary {
                changes.push(PartitionChange {
                    name: left
                        .map(|p| p.name.clone())
                        .or_else(|| right.map(|p| p.name.clone()))
                        .unwrap_or(name),
                    before: left_summary,
                    after: right_summary,
                });
            }
        }
        Ok(changes)
    }

    fn partition_summary(
        &self,
        part: &Partition,
        cancel: &AtomicBool,
    ) -> Result<(u64, u64, String), String> {
        check_cancel(cancel)?;
        let Some(entry) = &part.entry else {
            return Ok((part.offset, part.size, "—".into()));
        };
        let mut hasher = Sha256::new();
        let mut src = self.file()?;
        sparse::stream_expanded(&mut src, entry.offset, entry.original, |_, buf| {
            check_cancel(cancel)?;
            hasher.update(buf);
            Ok(())
        })?;
        Ok((part.offset, part.size, format!("{:x}", hasher.finalize())))
    }
}

fn unique_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_ascii_lowercase()) {
        return base.to_string();
    }
    let (stem, ext) = match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (base, None),
    };
    let mut counter = 2usize;
    loop {
        let candidate = match ext {
            Some(ext) => format!("{stem}_{counter}.{ext}"),
            None => format!("{stem}_{counter}"),
        };
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        counter += 1;
    }
}

#[derive(Default)]
struct PartitionConfig {
    name: String,
    download_file: Option<String>,
    keep_data: bool,
}

pub(crate) fn parse_mbr(bytes: &[u8]) -> Result<Vec<MbrPartition>, String> {
    if bytes.len() < MBR_SIZE || &bytes[8..16] != b"softw411" {
        return Err("invalid Allwinner MBR".into());
    }
    let count = word(bytes, 24)? as usize;
    if count > 120 {
        return Err("MBR partition count exceeds 120".into());
    }
    let mut parts = Vec::with_capacity(count);
    for index in 0..count {
        let entry = 32 + index * 128;
        let part = bytes
            .get(entry..entry + 128)
            .ok_or("truncated MBR partition table")?;
        let start_sector = u64::from(word(part, 4)?) | (u64::from(word(part, 0)?) << 32);
        let sectors = u64::from(word(part, 12)?) | (u64::from(word(part, 8)?) << 32);
        let name = text(&part[32..48]);
        if name.is_empty() {
            return Err("MBR partition has no name".into());
        }
        let keydata = word(part, 52)? != 0;
        let ro = word(part, 56)? != 0;
        parts.push(MbrPartition {
            name,
            start_sector,
            sectors,
            keydata,
            ro,
        });
    }
    Ok(parts)
}

fn download_subtype(file: &str) -> String {
    let suffix: String = format!("{}0000000000", file.to_ascii_uppercase().replace('.', "_"));
    let mut subtype: String = suffix.chars().take(16).collect();
    while subtype.len() < 16 {
        subtype.push('0');
    }
    subtype
}

fn is_sparse_at(file: &File, offset: u64, length: u64) -> bool {
    if length < 4 {
        return false;
    }
    let mut magic = [0u8; 4];
    read_exact_at(file, &mut magic, offset).is_ok() && u32::from_le_bytes(magic) == 0xed26_ff3a
}

fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    let mut buf = buf;
    let mut offset = offset;
    while !buf.is_empty() {
        #[cfg(windows)]
        let read = {
            use std::os::windows::fs::FileExt as _;
            file.seek_read(buf, offset)?
        };
        #[cfg(unix)]
        let read = {
            use std::os::unix::fs::FileExt as _;
            file.read_at(buf, offset)?
        };
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected end of firmware",
            ));
        }
        offset += read as u64;
        buf = &mut buf[read..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn make_firmware(version: u32, parts: &[(&str, &[u8])]) -> NamedTempFile {
        let stride = 1024usize;
        let is_v1 = matches!(version, 0x100 | 0x200);
        let mut bytes = vec![0u8; stride * (parts.len() + 1)];
        bytes[..8].copy_from_slice(b"IMAGEWTY");
        bytes[8..12].copy_from_slice(&version.to_le_bytes());
        let (stride_at, count_at) = if is_v1 { (28, 56) } else { (32, 60) };
        bytes[stride_at..stride_at + 4].copy_from_slice(&(stride as u32).to_le_bytes());
        bytes[count_at..count_at + 4].copy_from_slice(&(parts.len() as u32).to_le_bytes());
        for (index, (name, data)) in parts.iter().enumerate() {
            let pos = bytes.len() as u64;
            bytes.extend_from_slice(data);
            while !bytes.len().is_multiple_of(1024) {
                bytes.push(0);
            }
            let entry = &mut bytes[(index + 1) * stride..(index + 2) * stride];
            entry[..4].copy_from_slice(&256u32.to_le_bytes());
            if is_v1 {
                entry[52..52 + name.len()].copy_from_slice(name.as_bytes());
                entry[36..40].copy_from_slice(&(data.len() as u32).to_le_bytes());
                entry[40..44].copy_from_slice(&(data.len() as u32).to_le_bytes());
                entry[44..48].copy_from_slice(&(pos as u32).to_le_bytes());
            } else {
                entry[36..36 + name.len()].copy_from_slice(name.as_bytes());
                entry[292..300].copy_from_slice(&(data.len() as u64).to_le_bytes());
                entry[300..308].copy_from_slice(&(data.len() as u64).to_le_bytes());
                entry[308..316].copy_from_slice(&pos.to_le_bytes());
            }
        }
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        file
    }

    #[test]
    fn parses_entries_across_all_imagewty_versions() {
        for version in [0x100u32, 0x200, 0x300, 0x403] {
            let file = make_firmware(
                version,
                &[("u-boot.fex", b"uboot"), ("rootfs.fex", b"rootfs")],
            );
            let firmware = Firmware::open(file.path()).unwrap();
            assert_eq!(firmware.version, version);
            assert_eq!(firmware.entries().len(), 2);
            assert_eq!(firmware.entry("u-boot.fex").unwrap().stored, 5);
            assert_eq!(
                firmware
                    .read_entry(firmware.entry("rootfs.fex").unwrap())
                    .unwrap(),
                b"rootfs"
            );
        }
    }

    #[test]
    fn rejects_bad_magic_and_truncated_entries() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"not an image").unwrap();
        assert!(Firmware::open(file.path()).is_err());
        let file = make_firmware(0x300, &[("a.fex", b"hello")]);
        let mut bytes = fs::read(file.path()).unwrap();
        bytes[1024 + 308..1024 + 316].copy_from_slice(&u64::MAX.to_le_bytes());
        let mut broken = NamedTempFile::new().unwrap();
        broken.write_all(&bytes).unwrap();
        assert!(Firmware::open(broken.path()).is_err());
    }

    #[test]
    fn ro_flag_is_not_keep_data_and_trailing_udisk_with_zero_size_verifies() {
        let mut mbr = vec![0u8; 16 * 1024];
        mbr[8..16].copy_from_slice(b"softw411");
        mbr[24..28].copy_from_slice(&2u32.to_le_bytes());
        // Partition 0: rootfs (ro = 1, keydata = 0)
        mbr[32 + 4..32 + 8].copy_from_slice(&0u32.to_le_bytes());
        mbr[32 + 12..32 + 16].copy_from_slice(&16u32.to_le_bytes());
        mbr[32 + 32..32 + 38].copy_from_slice(b"rootfs");
        mbr[32 + 56..32 + 60].copy_from_slice(&1u32.to_le_bytes());
        // Partition 1: UDISK (trailing auto-sized: sectors = 0)
        mbr[32 + 128 + 4..32 + 128 + 8].copy_from_slice(&16u32.to_le_bytes());
        mbr[32 + 128 + 12..32 + 128 + 16].copy_from_slice(&0u32.to_le_bytes());
        mbr[32 + 128 + 32..32 + 128 + 37].copy_from_slice(b"UDISK");

        let config = b"[partition]\nname = rootfs\ndownloadfile = rootfs.fex\n[partition]\nname = UDISK\ndownloadfile = udisk.fex\n";
        let file = make_firmware(
            0x300,
            &[
                ("sunxi_mbr.fex", &mbr),
                ("sys_partition.fex", config),
                ("rootfs.fex", b"ROOTFS"),
                ("udisk.fex", b"UDISKDATA"),
            ],
        );
        let firmware = Firmware::open(file.path()).unwrap();
        assert!(firmware.verify().is_empty(), "{:?}", firmware.verify());
        let parts = firmware.partitions().unwrap();
        assert_eq!(parts.len(), 2);
        assert!(parts[0].ro);
        assert!(!parts[0].keep_data);
        assert!(parts[1].keep_data);
    }

    #[test]
    fn extract_all_deduplicates_colliding_names_and_obeys_cancel() {
        let file = make_firmware(
            0x300,
            &[
                ("dup.fex", b"first"),
                ("DUP.fex", b"second"),
                ("a/b.fex", b"third"),
                ("a_b.fex", b"fourth"),
            ],
        );
        let firmware = Firmware::open(file.path()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let extracted = firmware.extract_all(dir.path()).unwrap();
        assert_eq!(extracted.len(), 4);
        assert_eq!(extracted[0].0, "dup.fex");
        assert_eq!(extracted[1].0, "DUP_2.fex");
        assert_eq!(extracted[2].0, "a_b.fex");
        assert_eq!(extracted[3].0, "a_b_2.fex");

        let cancelled_dir = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(true);
        assert_eq!(
            firmware
                .extract_all_cancellable(cancelled_dir.path(), &cancel)
                .unwrap_err(),
            "cancelled"
        );
    }

    #[test]
    fn parses_mbr_extracts_partitions_and_reports_differences() {
        let stride = 1024usize;
        let mut mbr = vec![0u8; 16 * 1024];
        mbr[8..16].copy_from_slice(b"softw411");
        mbr[24..28].copy_from_slice(&1u32.to_le_bytes());
        mbr[32 + 12..32 + 16].copy_from_slice(&16u32.to_le_bytes());
        mbr[32 + 32..32 + 36].copy_from_slice(b"boot");
        let config = b"[partition]\nname = boot\ndownloadfile = boot.fex\n";
        let make = |boot: &[u8]| {
            let entries: Vec<(&str, Vec<u8>)> = vec![
                ("sunxi_mbr.fex", mbr.clone()),
                ("sys_partition.fex", config.to_vec()),
                ("boot.fex", boot.to_vec()),
            ];
            let mut bytes = vec![0u8; stride * (entries.len() + 1)];
            bytes[..8].copy_from_slice(b"IMAGEWTY");
            bytes[8..12].copy_from_slice(&0x300u32.to_le_bytes());
            bytes[32..36].copy_from_slice(&(stride as u32).to_le_bytes());
            bytes[60..64].copy_from_slice(&(entries.len() as u32).to_le_bytes());
            for (ix, (name, data)) in entries.iter().enumerate() {
                let pos = bytes.len() as u64;
                bytes.extend_from_slice(data);
                while !bytes.len().is_multiple_of(1024) {
                    bytes.push(0);
                }
                let entry = &mut bytes[(ix + 1) * stride..(ix + 2) * stride];
                entry[..4].copy_from_slice(&256u32.to_le_bytes());
                entry[36..36 + name.len()].copy_from_slice(name.as_bytes());
                if name == &"boot.fex" {
                    entry[8..16].copy_from_slice(b"RFSFAT16");
                    entry[16..32].copy_from_slice(b"BOOT_FEX00000000");
                }
                entry[292..300].copy_from_slice(&(data.len() as u64).to_le_bytes());
                entry[300..308].copy_from_slice(&(data.len() as u64).to_le_bytes());
                entry[308..316].copy_from_slice(&pos.to_le_bytes());
            }
            let mut file = NamedTempFile::new().unwrap();
            file.write_all(&bytes).unwrap();
            let firmware = Firmware::open(file.path()).unwrap();
            (file, firmware)
        };
        let (_a, first) = make(b"BOOTDATA");
        let (_b, second) = make(b"BOOTDATB");
        let parts = first.partitions().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].name, "boot");
        assert_eq!(parts[0].entry.as_ref().unwrap().original, 8);
        assert!(first.verify().is_empty());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("boot.img");
        assert_eq!(first.extract_partition("boot", &out).unwrap(), 8);
        assert_eq!(fs::read(out).unwrap(), b"BOOTDATA");
        assert_eq!(first.compare(&second).unwrap().len(), 1);
        assert_eq!(
            first
                .compare_cancellable(&second, &AtomicBool::new(true))
                .unwrap_err(),
            "cancelled"
        );
    }
}
