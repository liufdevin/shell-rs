use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use sha2::{Digest, Sha256};

use crate::crypto::{EntryCipher, ImageCrypto};
use crate::sparse;

const SECTOR: u64 = 512;
pub(crate) const MBR_SIZE: usize = 16 * 1024;
const GPT_ENTRIES_OFFSET: usize = 2 * SECTOR as usize;
const GPT_ENTRY_SIZE: usize = 128;
const GPT_MAX_ENTRIES: usize = 128;
pub(crate) const GPT_READ_SIZE: usize = GPT_ENTRIES_OFFSET + GPT_MAX_ENTRIES * GPT_ENTRY_SIZE;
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
pub struct BootComponent {
    pub name: String,
    pub entry: Entry,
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
    pub(crate) cipher: EntryCipher,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvertTarget {
    Emmc,
    SdCard,
    SdNand,
    Ufs,
    SpiNor { size_mb: u32 },
}

impl ConvertTarget {
    pub fn logic_offset_sectors(self) -> u64 {
        match self {
            Self::Emmc | Self::SdCard | Self::SdNand | Self::Ufs => 40960,
            Self::SpiNor { .. } => 2106,
        }
    }

    pub fn file_suffix(self) -> String {
        match self {
            Self::Emmc => "emmc_programmer.img".into(),
            Self::SdCard => "sdcard_programmer.img".into(),
            Self::SdNand => "sdnand_programmer.img".into(),
            Self::Ufs => "ufs_programmer.img".into(),
            Self::SpiNor { size_mb } => format!("spinor_{size_mb}m_full.bin"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertSummary {
    pub output_size: u64,
    pub partitions_written: usize,
    pub logic_offset_sectors: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepackSummary {
    pub output_size: u64,
    pub replaced: Vec<String>,
    pub total_entries: usize,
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
    pub(crate) transfer_bytes: u64,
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
    file: Arc<File>,
    index: Arc<FirmwareIndex>,
}

/// Parsed metadata shared by workers. No file handle survives in the index.
#[derive(Debug)]
#[non_exhaustive]
pub struct FirmwareIndex {
    pub size: u64,
    pub version: u32,
    pub encrypted: bool,
    pub firmware_id: u32,
    pub hardware_id: u32,
    stride: u64,
    raw_header: Vec<u8>,
    raw_entry_headers: Vec<Vec<u8>>,
    crypto: Option<Arc<ImageCrypto>>,
    entries: Vec<Entry>,
    partitions: OnceLock<Result<Vec<Partition>, String>>,
    issues: OnceLock<Vec<String>>,
    soc: OnceLock<Result<Option<u16>, String>>,
}

impl std::ops::Deref for Firmware {
    type Target = FirmwareIndex;

    fn deref(&self) -> &Self::Target {
        &self.index
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileIdentity {
    size: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(windows)]
    windows_id: Option<(u32, u64)>,
}

impl FileIdentity {
    fn of(file: &File) -> Result<Self, String> {
        let meta = file.metadata().map_err(|error| error.to_string())?;
        #[cfg(windows)]
        let windows_id = windows_file_id(file);
        Ok(Self {
            size: meta.len(),
            modified: meta.modified().ok(),
            created: meta.created().ok(),
            #[cfg(windows)]
            windows_id,
        })
    }
}

#[cfg(windows)]
fn windows_file_id(file: &File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return None;
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some((info.dwVolumeSerialNumber, index))
}

/// A single inspected image. A new read-only handle must prove it contains
/// the same bytes before the parsed metadata can be reused.
#[derive(Clone, Debug)]
pub struct FirmwareSnapshot {
    index: Arc<FirmwareIndex>,
    sha256: String,
    identity: FileIdentity,
    table_len: usize,
    table_sha256: [u8; 32],
}

impl FirmwareSnapshot {
    pub fn inspect(path: &Path, cancel: &AtomicBool) -> Result<(Self, Firmware), String> {
        Self::inspect_with_preview(path, cancel, |_| Ok(()))
    }

    /// Publish the verified layout before reading the payload for SHA-256.
    pub fn inspect_with_preview(
        path: &Path,
        cancel: &AtomicBool,
        preview: impl FnOnce(&Firmware) -> Result<(), String>,
    ) -> Result<(Self, Firmware), String> {
        check_cancel(cancel)?;
        let firmware = Firmware::open_for_flash(path)?;
        let issues = firmware.verify();
        if !issues.is_empty() {
            return Err(issues.join("; "));
        }
        check_cancel(cancel)?;
        preview(&firmware)?;
        let identity = FileIdentity::of(&firmware.file)?;
        let table_len = (firmware.stride as usize)
            .saturating_mul(firmware.entries.len().saturating_add(1))
            .min(firmware.size as usize);
        let table_sha256 = hash_prefix(&firmware.file, table_len)?;
        let snapshot = Self {
            index: firmware.index.clone(),
            sha256: hash_file(&firmware.file, firmware.size, cancel)?,
            identity,
            table_len,
            table_sha256,
        };
        Ok((snapshot, firmware))
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn reopen(&self, path: &Path, cancel: &AtomicBool) -> Result<Firmware, String> {
        check_cancel(cancel)?;
        let file = open_flash_file(path)?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if size != self.index.size || hash_file(&file, size, cancel)? != self.sha256 {
            return Err("firmware changed since inspection".into());
        }
        Ok(Firmware {
            path: path.to_owned(),
            file: Arc::new(file),
            index: self.index.clone(),
        })
    }

    /// Reopen an already-inspected firmware without re-hashing multi-GB payloads
    /// when file identity (size, timestamps, Windows volume/file index) and the
    /// IMAGEWTY header/entry table hash are unchanged. Falls back to full SHA-256
    /// verification whenever any metadata differs.
    pub fn reopen_fast(&self, path: &Path, cancel: &AtomicBool) -> Result<Firmware, String> {
        check_cancel(cancel)?;
        let file = open_flash_file(path)?;
        let current = FileIdentity::of(&file)?;
        if current.size != self.index.size {
            return Err("firmware changed since inspection".into());
        }
        let metadata_matches = current == self.identity && current.modified.is_some();
        if metadata_matches
            && self.table_len > 0
            && hash_prefix(&file, self.table_len)? == self.table_sha256
        {
            return Ok(Firmware {
                path: path.to_owned(),
                file: Arc::new(file),
                index: self.index.clone(),
            });
        }
        if hash_file(&file, current.size, cancel)? != self.sha256 {
            return Err("firmware changed since inspection".into());
        }
        Ok(Firmware {
            path: path.to_owned(),
            file: Arc::new(file),
            index: self.index.clone(),
        })
    }
}

/// Streaming reader over a single `IMAGEWTY` entry, transparently decrypting
/// 16-byte cipher blocks when the firmware is RC6/Twofish encrypted.
pub(crate) struct EntryReader {
    file: Arc<File>,
    base_offset: u64,
    stored: u64,
    original: u64,
    pos: u64,
    cipher: EntryCipher,
    crypto: Option<Arc<ImageCrypto>>,
}

impl EntryReader {
    fn new(file: Arc<File>, entry: &Entry, crypto: Option<Arc<ImageCrypto>>) -> Self {
        Self {
            file,
            base_offset: entry.offset,
            stored: entry.stored,
            original: entry.original,
            pos: 0,
            cipher: entry.cipher,
            crypto,
        }
    }
}

impl Read for EntryReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.original || buf.is_empty() {
            return Ok(0);
        }
        let avail = (self.original - self.pos).min(buf.len() as u64) as usize;
        if self.cipher == EntryCipher::None {
            read_exact_at(&self.file, &mut buf[..avail], self.base_offset + self.pos)?;
            self.pos += avail as u64;
            return Ok(avail);
        }
        let Some(crypto) = &self.crypto else {
            return Err(io::Error::other("missing IMAGEWTY cipher context"));
        };
        let aligned_start = self.pos & !15;
        let lead = (self.pos - aligned_start) as usize;
        let max_read = (64 * 1024usize).max(lead + 16);
        let want = avail.min(max_read - lead);
        let aligned_end = ((self.pos + want as u64).div_ceil(16) * 16).min(self.stored);
        let block_len = (aligned_end - aligned_start) as usize;
        let mut tmp = vec![0u8; block_len];
        read_exact_at(&self.file, &mut tmp, self.base_offset + aligned_start)?;
        crypto.decrypt_entry_blocks(self.cipher, &mut tmp);
        let copy_len = want.min(tmp.len().saturating_sub(lead));
        buf[..copy_len].copy_from_slice(&tmp[lead..lead + copy_len]);
        self.pos += copy_len as u64;
        Ok(copy_len)
    }
}

impl Seek for EntryReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::End(delta) => self.original as i128 + delta as i128,
            SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before start of IMAGEWTY entry",
            ));
        }
        self.pos = (next as u64).min(self.original);
        Ok(self.pos)
    }
}

fn open_flash_file(path: &Path) -> Result<File, String> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options
            .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN);
    }
    options.open(path).map_err(|error| error.to_string())
}

fn hash_prefix(file: &File, len: usize) -> Result<[u8; 32], String> {
    let mut buffer = vec![0u8; len];
    read_exact_at(file, &mut buffer, 0).map_err(|error| error.to_string())?;
    Ok(Sha256::digest(&buffer).into())
}

fn hash_file(file: &File, size: u64, cancel: &AtomicBool) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 4 * 1024 * 1024];
    let mut at = 0u64;
    while at < size {
        check_cancel(cancel)?;
        let take = (size - at).min(buffer.len() as u64) as usize;
        read_exact_at(file, &mut buffer[..take], at).map_err(|error| error.to_string())?;
        hasher.update(&buffer[..take]);
        at += take as u64;
    }
    check_cancel(cancel)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn decode_header(header: &mut [u8]) -> Result<Option<Arc<ImageCrypto>>, String> {
    if header.starts_with(b"IMAGEWTY") {
        return Ok(None);
    }
    if header.len() == 1024 {
        let crypto = ImageCrypto::allwinner();
        crypto.header.decrypt_ecb(header);
        if header.starts_with(b"IMAGEWTY") {
            return Ok(Some(Arc::new(crypto)));
        }
    }
    Err("not an Allwinner IMAGEWTY image".into())
}

pub struct RawImage {
    file: File,
    path: PathBuf,
    size: u64,
    sha256: String,
}

impl RawImage {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = open_flash_file(path)?;
        let size = file.metadata().map_err(|error| error.to_string())?.len();
        if size == 0 || size.div_ceil(SECTOR) > u64::from(u32::MAX) {
            return Err("raw image is empty or exceeds the FES sector limit".into());
        }
        let mut header = vec![0; size.min(1024) as usize];
        read_exact_at(&file, &mut header, 0).map_err(|error| error.to_string())?;
        if header.starts_with(&sparse::MAGIC.to_le_bytes()) || decode_header(&mut header).is_ok() {
            return Err(
                "expected a raw disk image, found an IMAGEWTY or Android sparse image".into(),
            );
        }
        let sha256 = hash_file(&file, size, &AtomicBool::new(false))?;
        Ok(Self {
            file,
            path: path.to_owned(),
            size,
            sha256,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), String> {
        read_exact_at(&self.file, buffer, offset).map_err(|error| error.to_string())
    }
}

impl Firmware {
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::from_file(path, File::open(path).map_err(|error| error.to_string())?)
    }

    pub fn open_for_flash(path: &Path) -> Result<Self, String> {
        Self::from_file(path, open_flash_file(path)?)
    }

    fn from_file(path: &Path, file: File) -> Result<Self, String> {
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if size < 64 {
            return Err("firmware is too short for an IMAGEWTY header".into());
        }
        let head_len = size.min(1024) as usize;
        let mut header = vec![0u8; head_len];
        read_exact_at(&file, &mut header, 0).map_err(|e| e.to_string())?;
        let crypto = decode_header(&mut header)?;
        let encrypted = crypto.is_some();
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
        let mut table = vec![0u8; table_end as usize];
        read_exact_at(&file, &mut table, 0).map_err(|e| e.to_string())?;
        let (raw_header, entries_data) = table.split_at_mut(stride as usize);
        if let Some(c) = &crypto {
            c.header.decrypt_ecb(raw_header);
        }

        let mut entries = Vec::with_capacity(count as usize);
        let mut raw_entry_headers = Vec::with_capacity(count as usize);
        for record in entries_data.chunks_exact(stride as usize) {
            let mut raw = record.to_vec();
            if let Some(c) = &crypto {
                c.table.decrypt_ecb(&mut raw);
            }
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
            let cipher = if !encrypted {
                EntryCipher::None
            } else if name.to_ascii_lowercase().ends_with(".fex")
                || main_type == "RFSFAT16"
                || main_type == "12345678"
            {
                EntryCipher::Rc6Content
            } else {
                EntryCipher::TwofishNonFex
            };
            let entry_stub = Entry {
                name: name.clone(),
                main_type: main_type.clone(),
                subtype: subtype.clone(),
                offset,
                stored,
                original,
                checksum,
                encrypted,
                sparse: false,
                cipher,
            };
            let sparse = is_sparse_entry(&file, &entry_stub, crypto.as_ref());
            entries.push(Entry {
                sparse,
                ..entry_stub
            });
            raw_entry_headers.push(raw);
        }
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
            file: Arc::new(file),
            index: Arc::new(FirmwareIndex {
                size,
                version,
                encrypted,
                firmware_id,
                hardware_id,
                stride,
                raw_header: raw_header.to_vec(),
                raw_entry_headers,
                crypto,
                entries,
                partitions: OnceLock::new(),
                issues: OnceLock::new(),
                soc: OnceLock::new(),
            }),
        };
        Ok(firmware)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    pub(crate) fn open_entry(&self, entry: &Entry) -> Result<EntryReader, String> {
        Ok(EntryReader::new(
            self.file.clone(),
            entry,
            self.crypto.clone(),
        ))
    }
    pub fn is_encrypted(&self) -> bool {
        self.encrypted
    }

    pub(crate) fn device_tree(&self) -> Option<&Entry> {
        self.entry("dtb.fex")
            .or_else(|| self.find_subtype("DTB_CONFIG000000"))
    }

    pub(crate) fn soc_id(&self) -> Result<Option<u16>, String> {
        self.index
            .soc
            .get_or_init(|| {
                let Some(entry) = self.device_tree() else {
                    return Ok(None);
                };
                crate::platform::target_soc(&self.read_entry(entry)?)
            })
            .clone()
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
        let mut reader = self.open_entry(entry)?;
        reader.read_exact(&mut data).map_err(|e| e.to_string())?;
        Ok(data)
    }

    pub fn read_entry_prefix(&self, entry: &Entry, length: usize) -> Result<Vec<u8>, String> {
        let length = usize::try_from(entry.original.min(length as u64)).unwrap_or(0);
        let mut data = vec![0u8; length];
        let mut reader = self.open_entry(entry)?;
        reader.read_exact(&mut data).map_err(|e| e.to_string())?;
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

    /// Return `boot0` and `boot1` boot components present in this firmware
    /// (matching PhoenixConsole's partition listing where `boot0` and `boot1`
    /// appear ahead of the MBR logical partitions).
    pub fn boot_components(&self) -> Vec<BootComponent> {
        let mut components = Vec::new();
        let boot0 = self
            .entry_by_subtype("12345678", "1234567890BOOT_0")
            .or_else(|| self.find_subtype("1234567890BOOT_0"))
            .or_else(|| self.entry("boot0_sdcard.fex"))
            .or_else(|| self.entry_by_subtype("BOOT", "BOOT0_0000000000"))
            .or_else(|| self.find_subtype("BOOT0_0000000000"))
            .or_else(|| self.entry("boot0_nand.fex"))
            .or_else(|| self.entry_by_subtype("12345678", "1234567890BNOR_0"))
            .or_else(|| self.find_subtype("1234567890BNOR_0"))
            .or_else(|| self.entry("boot0_spinor.fex"))
            .or_else(|| self.entry_by_subtype("12345678", "1234567890BUFS_0"))
            .or_else(|| self.find_subtype("1234567890BUFS_0"))
            .or_else(|| self.entry("boot0_ufs.fex"))
            .or_else(|| self.find_subtype("TOC0_00000000000"))
            .or_else(|| self.find_subtype("TOC0_SDCARD00000"))
            .or_else(|| self.find_subtype("TOC0_NAND0000000"))
            .or_else(|| self.find_subtype("TOC0_SPINOR00000"))
            .or_else(|| self.find_subtype("TOC0_UFS00000000"))
            .or_else(|| self.entry("toc0.fex"));
        if let Some(entry) = boot0
            && entry.original > 0
        {
            components.push(BootComponent {
                name: "boot0".into(),
                entry: entry.clone(),
            });
        }

        let boot1 = self
            .entry_by_subtype("12345678", "BOOTPKG-00000000")
            .or_else(|| self.find_subtype("BOOTPKG-00000000"))
            .or_else(|| self.entry("boot_package.fex"))
            .or_else(|| self.entry_by_subtype("12345678", "BOOTPKG-NOR00000"))
            .or_else(|| self.find_subtype("BOOTPKG-NOR00000"))
            .or_else(|| self.entry("boot_package_nor.fex"))
            .or_else(|| self.entry_by_subtype("12345678", "UBOOT_0000000000"))
            .or_else(|| self.find_subtype("UBOOT_0000000000"))
            .or_else(|| self.entry("u-boot.fex"))
            .or_else(|| self.entry("uboot.fex"))
            .or_else(|| self.entry_by_subtype("12345678", "TOC1_00000000000"))
            .or_else(|| self.find_subtype("TOC1_00000000000"))
            .or_else(|| self.entry("toc1.fex"));
        if let Some(entry) = boot1
            && entry.original > 0
        {
            components.push(BootComponent {
                name: "boot1".into(),
                entry: entry.clone(),
            });
        }
        components
    }

    pub fn partitions(&self) -> Result<Vec<Partition>, String> {
        self.partition_slice().map(<[Partition]>::to_vec)
    }

    pub(crate) fn partition_slice(&self) -> Result<&[Partition], String> {
        self.index
            .partitions
            .get_or_init(|| self.parse_partitions())
            .as_deref()
            .map_err(Clone::clone)
    }

    fn parse_partitions(&self) -> Result<Vec<Partition>, String> {
        let mbr = self.mbr()?;
        let raw_parts = parse_mbr(&mbr)?;
        let config = self.partition_config()?;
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
            let (expanded_size, transfer_bytes) = match entry {
                Some(entry) if entry.sparse => {
                    let mut reader = self.open_entry(entry)?;
                    let info = sparse::inspect(&mut reader, 0, entry.original)?
                        .ok_or_else(|| format!("{}: invalid sparse header", raw_part.name))?;
                    (Some(info.expanded_bytes), info.written_bytes)
                }
                Some(entry) => (None, entry.original),
                None => (None, 0),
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
                transfer_bytes,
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
        self.index
            .issues
            .get_or_init(|| self.verify_layout())
            .clone()
    }

    fn verify_layout(&self) -> Vec<String> {
        let mut issues = Vec::new();
        if self.entries.is_empty() {
            issues.push("firmware has no readable entries".into());
        }
        let parts = match self.partition_slice() {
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
        let mut src = self.open_entry(entry)?;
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
        let parts = self.partition_slice()?;
        let (entry, is_boot) =
            if let Some(part) = parts.iter().find(|p| p.name.eq_ignore_ascii_case(name)) {
                let entry = part
                    .entry
                    .as_ref()
                    .ok_or_else(|| format!("{} has no image", part.name))?
                    .clone();
                (entry, false)
            } else if let Some(boot) = self
                .boot_components()
                .into_iter()
                .find(|b| b.name.eq_ignore_ascii_case(name))
            {
                (boot.entry, true)
            } else {
                return Err(format!("unknown partition {name}"));
            };
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = File::create_new(destination).map_err(|e| e.to_string())?;
        let mut src = self.open_entry(&entry)?;
        if is_boot {
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                check_cancel(cancel)?;
                let n = src.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                total += n as u64;
            }
            Ok(total)
        } else {
            let size = sparse::stream_expanded(&mut src, 0, entry.original, |_, buf| {
                check_cancel(cancel)?;
                out.write_all(buf).map_err(|e| e.to_string())
            })?;
            Ok(size)
        }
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
        let mut src = self.open_entry(entry)?;
        sparse::stream_expanded(&mut src, 0, entry.original, |_, buf| {
            check_cancel(cancel)?;
            hasher.update(buf);
            Ok(())
        })?;
        Ok((part.offset, part.size, format!("{:x}", hasher.finalize())))
    }

    /// Convert this `IMAGEWTY` firmware into a raw programmer / card image for
    /// the given storage target (matching OpenixCLI `convert`).
    pub fn convert_to_raw(
        &self,
        target: ConvertTarget,
        output: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<ConvertSummary, String> {
        check_cancel(cancel)?;
        let issues = self.verify();
        if !issues.is_empty() {
            return Err(issues.join("; "));
        }
        let parts = self.partitions()?;
        let mbr = self.mbr()?;
        let logic_offset = target.logic_offset_sectors();
        let logic_bytes = logic_offset
            .checked_mul(SECTOR)
            .ok_or("logic offset overflow")?;

        let total_bytes: u64 = parts
            .iter()
            .filter_map(|p| {
                p.entry
                    .as_ref()
                    .map(|e| p.expanded_size.unwrap_or(e.original))
            })
            .sum();

        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = File::create(output).map_err(|e| e.to_string())?;
        let run = (|| -> Result<ConvertSummary, String> {
            let mut max_end = logic_bytes.saturating_add(MBR_SIZE as u64);

            // 1. Write boot0 & u-boot/toc1 into the target medium's boot area.
            match target {
                ConvertTarget::SpiNor { size_mb } => {
                    let limit = u64::from(size_mb)
                        .checked_mul(1024 * 1024)
                        .ok_or("SPI NOR size overflow")?;
                    if limit <= logic_bytes + MBR_SIZE as u64 {
                        return Err("SPI NOR size is too small for partition table".into());
                    }
                    let boot0 = self
                        .entry("boot0_spinor.fex")
                        .or_else(|| self.find_subtype("BOOT0_0000000000"))
                        .or_else(|| self.entry("boot0_sdcard.fex"));
                    let mut boot0_end = 0u64;
                    if let Some(entry) = boot0 {
                        let data = self.read_entry(entry)?;
                        write_at(&mut out, 0, &data)?;
                        boot0_end = data.len() as u64;
                    }
                    let uboot = self
                        .entry("boot_package_nor.fex")
                        .or_else(|| self.entry("u-boot_spinor.fex"))
                        .or_else(|| self.entry("boot_package.fex"))
                        .or_else(|| self.entry("u-boot.fex"))
                        .or_else(|| self.find_subtype("UBOOT_0000000000"));
                    if let Some(entry) = uboot {
                        let data = self.read_entry(entry)?;
                        let uboot_at = (128 * SECTOR).max(boot0_end.div_ceil(4096) * 4096);
                        if uboot_at + data.len() as u64 <= logic_bytes {
                            write_at(&mut out, uboot_at, &data)?;
                        }
                    }
                    write_at(&mut out, logic_bytes, &mbr[..MBR_SIZE.min(mbr.len())])?;
                    max_end = limit;
                }
                ConvertTarget::Emmc
                | ConvertTarget::SdCard
                | ConvertTarget::SdNand
                | ConvertTarget::Ufs => {
                    let boot0 = match target {
                        ConvertTarget::Ufs => self
                            .entry("boot0_ufs.fex")
                            .or_else(|| self.entry("boot0_sdcard.fex"))
                            .or_else(|| self.find_subtype("BOOT0_0000000000")),
                        _ => self
                            .entry("boot0_sdcard.fex")
                            .or_else(|| self.find_subtype("BOOT0_0000000000")),
                    };
                    if let Some(entry) = boot0 {
                        let data = self.read_entry(entry)?;
                        write_at(&mut out, 16 * SECTOR, &data)?;
                        if 16 * SECTOR + data.len() as u64 <= 256 * SECTOR {
                            write_at(&mut out, 256 * SECTOR, &data)?;
                        }
                    }
                    let uboot = self
                        .entry("boot_package.fex")
                        .or_else(|| self.entry("toc1.fex"))
                        .or_else(|| self.entry("u-boot.fex"))
                        .or_else(|| self.find_subtype("UBOOT_0000000000"));
                    if let Some(entry) = uboot {
                        let data = self.read_entry(entry)?;
                        let primary = 32800 * SECTOR;
                        if primary + data.len() as u64 <= logic_bytes {
                            write_at(&mut out, primary, &data)?;
                        }
                        let backup = 24576 * SECTOR;
                        if backup + data.len() as u64 <= primary {
                            write_at(&mut out, backup, &data)?;
                        }
                    }
                    // Write all 4 copies of sunxi MBR at logic_offset.
                    if mbr.len() >= MBR_SIZE * 4 {
                        write_at(&mut out, logic_bytes, &mbr[..MBR_SIZE * 4])?;
                    } else {
                        for copy in 0..4u64 {
                            write_at(
                                &mut out,
                                logic_bytes + copy * MBR_SIZE as u64,
                                &mbr[..MBR_SIZE.min(mbr.len())],
                            )?;
                        }
                    }
                }
            }

            // 2. Stream-expand every partition payload to logic_offset + part.offset.
            let mut written_total = 0u64;
            let mut partitions_written = 0usize;
            for part in &parts {
                check_cancel(cancel)?;
                let Some(entry) = &part.entry else {
                    continue;
                };
                let dst_base = logic_bytes
                    .checked_add(part.offset)
                    .ok_or("partition output offset overflow")?;
                let expected_size = part.expanded_size.unwrap_or(entry.original);
                let part_end = dst_base
                    .checked_add(expected_size)
                    .ok_or("partition output end overflow")?;
                if let ConvertTarget::SpiNor { size_mb } = target {
                    let limit = u64::from(size_mb) * 1024 * 1024;
                    if part_end > limit {
                        return Err(format!(
                            "{} exceeds {} MB SPI NOR image size",
                            part.name, size_mb
                        ));
                    }
                }
                let mut src = self.open_entry(entry)?;
                sparse::stream_expanded(&mut src, 0, entry.original, |rel_offset, chunk| {
                    check_cancel(cancel)?;
                    write_at(&mut out, dst_base + rel_offset, chunk)?;
                    written_total = written_total.saturating_add(chunk.len() as u64);
                    progress(written_total, total_bytes.max(1));
                    Ok(())
                })?;
                max_end = max_end.max(part_end);
                partitions_written += 1;
            }
            out.set_len(max_end).map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
            progress(total_bytes.max(1), total_bytes.max(1));
            Ok(ConvertSummary {
                output_size: max_end,
                partitions_written,
                logic_offset_sectors: logic_offset,
            })
        })();
        if run.is_err() {
            drop(out);
            let _ = fs::remove_file(output);
        }
        run
    }

    /// Repack this `IMAGEWTY` firmware into a new `.img` file with one or more
    /// partition or entry payloads replaced (matching OpenixIMG single-partition
    /// replacement workflows).
    pub fn repack_with_replacements(
        &self,
        replacements: &[(String, PathBuf)],
        output: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<RepackSummary, String> {
        check_cancel(cancel)?;
        if replacements.is_empty() {
            return Err("no replacement files specified".into());
        }
        if self.entries.is_empty() || self.raw_entry_headers.len() != self.entries.len() {
            return Err("firmware has no repackable entry table".into());
        }
        let parts = self.partitions().ok();
        let mut entry_overrides: HashMap<usize, (String, PathBuf, u64)> = HashMap::new();
        let mut replaced_names = Vec::new();
        for (target_name, source_path) in replacements {
            let meta =
                fs::metadata(source_path).map_err(|e| format!("{}: {e}", source_path.display()))?;
            let replacement_len = meta.len();
            if replacement_len == 0 {
                return Err(format!("{}: replacement file is empty", target_name));
            }
            // Prefer matching a partition name so we also validate against MBR capacity.
            let matched_index = if let Some(parts) = &parts
                && let Some(part) = parts
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(target_name))
            {
                let mut check_file = File::open(source_path).map_err(|e| e.to_string())?;
                let effective_len = sparse::expanded_size(&mut check_file, 0, replacement_len)?
                    .unwrap_or(replacement_len);
                if part.size > 0 && effective_len > part.size {
                    return Err(format!(
                        "{}: replacement ({effective_len} bytes) exceeds partition capacity ({} bytes)",
                        part.name, part.size
                    ));
                }
                let entry = part
                    .entry
                    .as_ref()
                    .ok_or_else(|| format!("{} has no image entry in firmware", part.name))?;
                self.entries
                    .iter()
                    .position(|candidate| {
                        candidate.offset == entry.offset && candidate.name == entry.name
                    })
                    .ok_or_else(|| format!("entry {} not found", entry.name))?
            } else if let Some(boot) = self
                .boot_components()
                .into_iter()
                .find(|b| b.name.eq_ignore_ascii_case(target_name))
            {
                self.entries
                    .iter()
                    .position(|candidate| {
                        candidate.offset == boot.entry.offset && candidate.name == boot.entry.name
                    })
                    .ok_or_else(|| format!("entry {} not found", boot.entry.name))?
            } else {
                self.entries
                    .iter()
                    .position(|e| e.name.eq_ignore_ascii_case(target_name))
                    .ok_or_else(|| format!("unknown partition or entry {target_name}"))?
            };
            if entry_overrides.contains_key(&matched_index) {
                return Err(format!("duplicate replacement for {target_name}"));
            }
            entry_overrides.insert(
                matched_index,
                (target_name.clone(), source_path.clone(), replacement_len),
            );
            replaced_names.push(target_name.clone());
        }

        let is_v1 = matches!(self.version, 0x100 | 0x200);
        let table_end = self
            .stride
            .checked_mul(self.entries.len() as u64 + 1)
            .ok_or("file table overflow")?;
        let mut next_offset = table_end.div_ceil(SECTOR) * SECTOR;
        let mut new_headers = self.raw_entry_headers.clone();
        let mut layout: Vec<(u64, u64, u64)> = Vec::with_capacity(self.entries.len());
        let mut total_copy_bytes = 0u64;

        for (ix, entry) in self.entries.iter().enumerate() {
            let original = entry_overrides
                .get(&ix)
                .map_or(entry.original, |(_, _, len)| *len);
            let stored = if original == 0 {
                0
            } else {
                original.div_ceil(SECTOR) * SECTOR
            };
            let offset = next_offset;
            if is_v1 && (offset > u64::from(u32::MAX) || stored > u64::from(u32::MAX)) {
                return Err("repacked IMAGEWTY v1 firmware exceeds 4 GiB limit".into());
            }
            let raw = &mut new_headers[ix];
            if is_v1 {
                put_u32(raw, 36, stored as u32)?;
                put_u32(raw, 40, original as u32)?;
                put_u32(raw, 44, offset as u32)?;
            } else {
                put_u64(raw, 292, stored)?;
                put_u64(raw, 300, original)?;
                put_u64(raw, 308, offset)?;
            }
            layout.push((offset, original, stored));
            next_offset = offset
                .checked_add(stored)
                .ok_or("repacked firmware size overflow")?;
            total_copy_bytes = total_copy_bytes.saturating_add(original);
        }

        let mut header = self.raw_header.clone();
        put_u32(&mut header, 16, next_offset.min(u64::from(u32::MAX)) as u32)?;
        put_u32(&mut header, 20, 0)?; // Clear encrypted flag in repacked output.

        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = File::create(output).map_err(|e| e.to_string())?;
        let run = (|| -> Result<RepackSummary, String> {
            out.write_all(&header).map_err(|e| e.to_string())?;
            for raw in &new_headers {
                out.write_all(raw).map_err(|e| e.to_string())?;
            }
            let mut copied = 0u64;
            let mut buf = vec![0u8; 128 * 1024];
            let zeros = [0u8; 512];
            for (ix, entry) in self.entries.iter().enumerate() {
                check_cancel(cancel)?;
                let (offset, original, stored) = layout[ix];
                out.seek(SeekFrom::Start(offset))
                    .map_err(|e| e.to_string())?;
                if let Some((_, source_path, _)) = entry_overrides.get(&ix) {
                    let mut src = File::open(source_path).map_err(|e| e.to_string())?;
                    copy_exact_cancellable(
                        &mut src,
                        &mut out,
                        original,
                        &mut buf,
                        cancel,
                        &mut |n| {
                            copied = copied.saturating_add(n);
                            progress(copied, total_copy_bytes.max(1));
                        },
                    )?;
                } else {
                    let mut src = self.open_entry(entry)?;
                    copy_exact_cancellable(
                        &mut src,
                        &mut out,
                        original,
                        &mut buf,
                        cancel,
                        &mut |n| {
                            copied = copied.saturating_add(n);
                            progress(copied, total_copy_bytes.max(1));
                        },
                    )?;
                }
                let pad = (stored - original) as usize;
                if pad > 0 {
                    out.write_all(&zeros[..pad]).map_err(|e| e.to_string())?;
                }
            }
            out.set_len(next_offset).map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
            drop(out);

            let check = Firmware::open(output)?;
            let issues = check.verify();
            if !issues.is_empty() {
                return Err(format!(
                    "repacked firmware check failed: {}",
                    issues.join("; ")
                ));
            }
            progress(total_copy_bytes.max(1), total_copy_bytes.max(1));
            Ok(RepackSummary {
                output_size: next_offset,
                replaced: replaced_names,
                total_entries: self.entries.len(),
            })
        })();
        if run.is_err() {
            let _ = fs::remove_file(output);
        }
        run
    }
}

fn write_at(file: &mut File, offset: u64, data: &[u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    file.write_all(data).map_err(|e| e.to_string())
}

fn put_u32(buf: &mut [u8], at: usize, value: u32) -> Result<(), String> {
    let slot = buf
        .get_mut(at..at + 4)
        .ok_or("IMAGEWTY header field out of range")?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn put_u64(buf: &mut [u8], at: usize, value: u64) -> Result<(), String> {
    put_u32(buf, at, value as u32)?;
    put_u32(buf, at + 4, (value >> 32) as u32)
}

fn copy_exact_cancellable(
    src: &mut impl Read,
    dst: &mut impl Write,
    mut left: u64,
    buf: &mut [u8],
    cancel: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<(), String> {
    while left > 0 {
        check_cancel(cancel)?;
        let take = left.min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..take])
            .map_err(|e| e.to_string())?;
        dst.write_all(&buf[..take]).map_err(|e| e.to_string())?;
        left -= take as u64;
        on_bytes(take as u64);
    }
    Ok(())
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

pub(crate) fn parse_gpt(
    bytes: &[u8],
    logical_offset: u64,
    device_sectors: u64,
) -> Result<Vec<MbrPartition>, String> {
    let header = bytes
        .get(SECTOR as usize..GPT_ENTRIES_OFFSET)
        .ok_or("truncated device GPT header")?;
    if &header[..8] != b"EFI PART" {
        return Err("device partition table at FES sector 0 is neither Sunxi MBR nor GPT".into());
    }
    let size = word(header, 12)? as usize;
    if !(92..=header.len()).contains(&size) {
        return Err("invalid device GPT header".into());
    }
    let mut crc = crc32fast::Hasher::new();
    crc.update(&header[..16]);
    crc.update(&[0; 4]);
    crc.update(&header[20..size]);
    if crc.finalize() != word(header, 16)? {
        return Err("device GPT header checksum mismatch".into());
    }
    let count = word(header, 80)? as usize;
    if dword(header, 24)? != 1
        || dword(header, 72)? != 2
        || !(1..=GPT_MAX_ENTRIES).contains(&count)
        || word(header, 84)? as usize != GPT_ENTRY_SIZE
    {
        return Err("unsupported device GPT partition table layout".into());
    }
    let entries = bytes
        .get(GPT_ENTRIES_OFFSET..GPT_ENTRIES_OFFSET + count * GPT_ENTRY_SIZE)
        .ok_or("truncated device GPT entries")?;
    if crc32fast::hash(entries) != word(header, 88)? {
        return Err("device GPT partition array checksum mismatch".into());
    }
    let first = dword(header, 40)?;
    let last = dword(header, 48)?;
    let backup = dword(header, 32)?;
    let table_sectors = (GPT_ENTRIES_OFFSET + entries.len()).div_ceil(SECTOR as usize) as u64;
    if first > last || last >= backup || backup >= device_sectors {
        return Err("device GPT usable range is outside device capacity".into());
    }
    let mut parts = Vec::with_capacity(count);
    for entry in entries.as_chunks::<GPT_ENTRY_SIZE>().0 {
        if entry[..16] == [0; 16] {
            continue;
        }
        let name_units = entry[56..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .take_while(|unit| *unit != 0);
        let name = char::decode_utf16(name_units)
            .collect::<Result<String, _>>()
            .map_err(|_| "invalid device GPT partition name")?;
        if name.is_empty() {
            return Err("device GPT partition has no name".into());
        }
        let start = dword(entry, 32)?;
        let end = dword(entry, 40)?;
        let start_sector = start
            .checked_sub(logical_offset)
            .filter(|sector| *sector >= table_sectors)
            .ok_or_else(|| {
                format!("device GPT partition {name} starts inside the reserved area")
            })?;
        if start < first || start > end || end > last {
            return Err(format!(
                "invalid device GPT range for {name}: {start}..={end}"
            ));
        }
        let attributes = dword(entry, 48)?;
        parts.push(MbrPartition {
            name,
            start_sector,
            sectors: end - start + 1,
            keydata: attributes & (1 << 47) != 0,
            ro: attributes & (1 << 46) != 0 || attributes >> 48 == 0x6000,
        });
    }
    Ok(parts)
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

fn is_sparse_entry(file: &File, entry: &Entry, crypto: Option<&Arc<ImageCrypto>>) -> bool {
    if entry.original < 4 {
        return false;
    }
    if entry.cipher == EntryCipher::None {
        let mut magic = [0u8; 4];
        return read_exact_at(file, &mut magic, entry.offset).is_ok()
            && u32::from_le_bytes(magic) == 0xed26_ff3a;
    }
    let Some(crypto) = crypto else {
        return false;
    };
    if entry.stored < 16 {
        return false;
    }
    let mut block = [0u8; 16];
    if read_exact_at(file, &mut block, entry.offset).is_err() {
        return false;
    }
    crypto.decrypt_entry_blocks(entry.cipher, &mut block);
    u32::from_le_bytes(block[..4].try_into().unwrap()) == 0xed26_ff3a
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
    #[ignore = "requires an IMAGEWTY file in SHELLLF_AW_TEST_IMAGE"]
    fn measure_firmware_preview_and_fingerprint() {
        let path = PathBuf::from(std::env::var_os("SHELLLF_AW_TEST_IMAGE").unwrap());
        let started = std::time::Instant::now();
        let (snapshot, _) =
            FirmwareSnapshot::inspect_with_preview(&path, &AtomicBool::new(false), |image| {
                let entries = image
                    .partitions()?
                    .iter()
                    .filter(|part| part.entry.is_some())
                    .count();
                eprintln!(
                    "preview {:?}, bytes {}, targets {}",
                    started.elapsed(),
                    image.size,
                    entries + image.boot_components().len()
                );
                Ok(())
            })
            .unwrap();
        eprintln!(
            "full inspection {:?}, SHA-256 {}",
            started.elapsed(),
            snapshot.sha256()
        );
    }

    #[test]
    fn snapshot_reuses_metadata_only_after_checking_the_open_file() {
        let mut mbr = vec![0; 16 * 1024];
        mbr[8..16].copy_from_slice(b"softw411");
        mbr[24..28].copy_from_slice(&1u32.to_le_bytes());
        mbr[44..48].copy_from_slice(&16u32.to_le_bytes());
        mbr[64..68].copy_from_slice(b"boot");
        let file = make_firmware(
            0x300,
            &[
                ("sunxi_mbr.fex", &mbr),
                (
                    "sys_partition.fex",
                    b"[partition]\nname=boot\ndownloadfile=boot.fex\n",
                ),
                ("boot.fex", b"image"),
                (
                    "dtb.fex",
                    &crate::platform::test_dtb(b"allwinner,a133\0allwinner,sun50i-h6\0"),
                ),
            ],
        )
        .into_temp_path();
        let cancel = AtomicBool::new(false);
        let interrupted = FirmwareSnapshot::inspect_with_preview(&file, &cancel, |image| {
            assert_eq!(image.partitions()?.len(), 1);
            cancel.store(true, Ordering::Release);
            Ok(())
        });
        assert_eq!(interrupted.unwrap_err(), "cancelled");
        cancel.store(false, Ordering::Release);
        let (snapshot, firmware) = FirmwareSnapshot::inspect(&file, &cancel).unwrap();
        assert!(firmware.index.soc.get().is_none());
        let reopened = snapshot.reopen(&file, &cancel).unwrap();
        assert!(std::ptr::eq(
            firmware.partition_slice().unwrap(),
            reopened.partition_slice().unwrap()
        ));
        let fast = snapshot.reopen_fast(&file, &cancel).unwrap();
        assert!(std::ptr::eq(
            firmware.partition_slice().unwrap(),
            fast.partition_slice().unwrap()
        ));
        assert_eq!(
            reopened
                .read_entry(reopened.entry("boot.fex").unwrap())
                .unwrap(),
            b"image"
        );
        drop((firmware, reopened, fast));
        let mut bytes = fs::read(&file).unwrap();
        assert_eq!(snapshot.sha256(), format!("{:x}", Sha256::digest(&bytes)));
        assert!(snapshot.reopen(&file, &AtomicBool::new(true)).is_err());
        assert!(snapshot.reopen_fast(&file, &AtomicBool::new(true)).is_err());
        bytes[0] ^= 1;
        fs::write(&file, bytes).unwrap();
        assert!(snapshot.reopen(&file, &cancel).is_err());
        assert!(snapshot.reopen_fast(&file, &cancel).is_err());
        fs::write(&file, b"truncated").unwrap();
        assert!(snapshot.reopen(&file, &cancel).is_err());
        assert!(snapshot.reopen_fast(&file, &cancel).is_err());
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

    #[test]
    fn encrypted_imagewty_decrypts_verifies_extracts_converts_and_repacks() {
        let crypto = ImageCrypto::allwinner();
        let mut mbr = vec![0u8; MBR_SIZE];
        mbr[8..16].copy_from_slice(b"softw411");
        mbr[24..28].copy_from_slice(&1u32.to_le_bytes());
        mbr[36..40].copy_from_slice(&128u32.to_le_bytes());
        mbr[44..48].copy_from_slice(&32u32.to_le_bytes());
        mbr[64..68].copy_from_slice(b"boot");
        let crc = crc32fast::hash(&mbr[4..]);
        mbr[..4].copy_from_slice(&crc.to_le_bytes());
        let cfg = b"[partition]\nname=boot\ndownloadfile=boot.fex\n";
        let boot0 = b"BOOT0_BIN_DATA!!";
        let uboot = b"UBOOT_BIN_DATA!!";
        let boot_payload = b"ORIGINAL_BOOT_IMG";

        let raw_entries: [(&str, &[u8]); 5] = [
            ("sunxi_mbr.fex", &mbr),
            ("sys_partition.fex", cfg),
            ("boot0_sdcard.fex", boot0),
            ("boot_package.fex", uboot),
            ("boot.fex", boot_payload),
        ];
        let stride = 1024usize;
        let table_end = stride * (raw_entries.len() + 1);
        let mut plain = vec![0u8; table_end];
        plain[..8].copy_from_slice(b"IMAGEWTY");
        plain[8..12].copy_from_slice(&0x300u32.to_le_bytes());
        plain[32..36].copy_from_slice(&(stride as u32).to_le_bytes());
        plain[60..64].copy_from_slice(&(raw_entries.len() as u32).to_le_bytes());

        let mut encrypted_bytes = vec![0u8; table_end];
        for (ix, (name, content)) in raw_entries.iter().enumerate() {
            let offset = plain.len() as u64;
            let stored = (content.len() as u64).div_ceil(16) * 16;
            let slot = &mut plain[(ix + 1) * stride..(ix + 2) * stride];
            slot[..4].copy_from_slice(&256u32.to_le_bytes());
            slot[8..16].copy_from_slice(b"RFSFAT16");
            slot[36..36 + name.len()].copy_from_slice(name.as_bytes());
            slot[292..300].copy_from_slice(&stored.to_le_bytes());
            slot[300..308].copy_from_slice(&(content.len() as u64).to_le_bytes());
            slot[308..316].copy_from_slice(&offset.to_le_bytes());

            let mut padded = vec![0u8; stored as usize];
            padded[..content.len()].copy_from_slice(content);
            plain.extend_from_slice(&padded);

            let mut enc_payload = padded;
            crypto.content.encrypt_ecb(&mut enc_payload);
            encrypted_bytes.extend_from_slice(&enc_payload);
        }
        // Encrypt header and entry table
        let mut enc_head = plain[..stride].to_vec();
        crypto.header.encrypt_ecb(&mut enc_head);
        encrypted_bytes[..stride].copy_from_slice(&enc_head);
        for ix in 0..raw_entries.len() {
            let mut enc_entry = plain[(ix + 1) * stride..(ix + 2) * stride].to_vec();
            crypto.table.encrypt_ecb(&mut enc_entry);
            encrypted_bytes[(ix + 1) * stride..(ix + 2) * stride].copy_from_slice(&enc_entry);
        }

        let dir = tempfile::tempdir().unwrap();
        let enc_path = dir.path().join("encrypted.img");
        fs::write(&enc_path, &encrypted_bytes).unwrap();

        assert!(RawImage::open(&enc_path).is_err());
        let fw = Firmware::open(&enc_path).unwrap();
        assert!(fw.is_encrypted());
        assert!(fw.verify().is_empty());
        let extracted = dir.path().join("boot_out.img");
        assert_eq!(
            fw.extract_partition("boot", &extracted).unwrap(),
            boot_payload.len() as u64
        );
        assert_eq!(fs::read(&extracted).unwrap(), boot_payload);

        // Convert to raw eMMC programmer image
        let emmc_path = dir.path().join("emmc.img");
        let conv = fw
            .convert_to_raw(
                ConvertTarget::Emmc,
                &emmc_path,
                &AtomicBool::new(false),
                &mut |_, _| {},
            )
            .unwrap();
        assert_eq!(conv.partitions_written, 1);
        assert_eq!(conv.logic_offset_sectors, 40960);
        let raw_emmc = fs::read(&emmc_path).unwrap();
        let part_at = ((40960 + 128) * 512) as usize;
        assert_eq!(
            &raw_emmc[part_at..part_at + boot_payload.len()],
            boot_payload
        );
        assert_eq!(
            &raw_emmc[(16 * 512) as usize..(16 * 512) as usize + boot0.len()],
            boot0
        );

        // Repack replacing `boot` partition
        let replacement = dir.path().join("new_boot.img");
        fs::write(&replacement, b"REPLACED_BOOT_IMAGE_V2").unwrap();
        let repacked_path = dir.path().join("repacked.img");
        let summary = fw
            .repack_with_replacements(
                &[("boot".into(), replacement)],
                &repacked_path,
                &AtomicBool::new(false),
                &mut |_, _| {},
            )
            .unwrap();
        assert_eq!(summary.replaced, vec!["boot"]);
        let repacked = Firmware::open(&repacked_path).unwrap();
        assert!(!repacked.is_encrypted());
        assert!(repacked.verify().is_empty());
        let repacked_boot = dir.path().join("repacked_boot.img");
        repacked.extract_partition("boot", &repacked_boot).unwrap();
        assert_eq!(fs::read(&repacked_boot).unwrap(), b"REPLACED_BOOT_IMAGE_V2");

        // Reject oversized replacement
        let huge = dir.path().join("huge.img");
        fs::write(&huge, vec![0xAAu8; 32 * 512 + 1]).unwrap();
        let err = repacked
            .repack_with_replacements(
                &[("boot".into(), huge)],
                &dir.path().join("should_fail.img"),
                &AtomicBool::new(false),
                &mut |_, _| {},
            )
            .unwrap_err();
        assert!(err.contains("exceeds partition capacity"));

        // boot0 and boot1 are surfaced as boot components and support extract & repack.
        let boot_names: Vec<_> = fw.boot_components().into_iter().map(|b| b.name).collect();
        assert_eq!(boot_names, vec!["boot0", "boot1"]);
        let extracted_boot1 = dir.path().join("extracted_boot1.bin");
        fw.extract_partition("boot1", &extracted_boot1).unwrap();
        assert_eq!(fs::read(&extracted_boot1).unwrap(), uboot);
        let new_boot1 = dir.path().join("new_boot1.bin");
        fs::write(&new_boot1, b"NEW_BOOT1_PAYLOAD").unwrap();
        let repacked_boot1_img = dir.path().join("repacked_boot1.img");
        let boot1_summary = fw
            .repack_with_replacements(
                &[("boot1".into(), new_boot1)],
                &repacked_boot1_img,
                &AtomicBool::new(false),
                &mut |_, _| {},
            )
            .unwrap();
        assert_eq!(boot1_summary.replaced, vec!["boot1"]);
        let reopened_boot1 = Firmware::open(&repacked_boot1_img).unwrap();
        let verify_boot1 = dir.path().join("verify_boot1.bin");
        reopened_boot1
            .extract_partition("boot1", &verify_boot1)
            .unwrap();
        assert_eq!(fs::read(&verify_boot1).unwrap(), b"NEW_BOOT1_PAYLOAD");
    }
}
