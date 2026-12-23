//! Allwinner Secure Storage binary format
//! and `sunxi_info` / `szbaijie_key` helpers.
//!
//! Layout on eMMC and UFS (matching Allwinner `secure_storage.c`):
//! - Start offset: `6 MiB` (sector `12288`, 4 KiB block `1536`)
//! - Block size: `4096` bytes (`8` sectors of `512` bytes)
//! - Two copies per item: primary at `1536 + 2 * id`, backup at `1536 + 2 * id + 1`
//! - Up to `32` items (`id = 0` is `secure_storage_map`, `id = 1..=31` are objects)
//! - Total physical span: `256 KiB` (sectors `12288..12800`)

/// eMMC logical sector size in bytes.
pub const EMMC_SECTOR_SIZE: u64 = 512;
/// First physical sector of Allwinner eMMC Secure Storage (`6 MiB / 512`).
pub const SECURE_STORAGE_START_SECTOR: u64 = 6 * 1024 * 1024 / EMMC_SECTOR_SIZE;
/// Size of one Secure Storage item copy in bytes (`4 KiB`).
pub const SECURE_STORAGE_BLOCK_SIZE: usize = 4096;
/// Size of one Secure Storage item copy in 512-byte sectors (`8`).
pub const SECURE_STORAGE_BLOCK_SECTORS: u64 = SECURE_STORAGE_BLOCK_SIZE as u64 / EMMC_SECTOR_SIZE;
/// Starting 4 KiB block index (`6 MiB / 4096 = 1536`).
pub const SECURE_STORAGE_START_BLOCK: u64 = 6 * 1024 * 1024 / SECURE_STORAGE_BLOCK_SIZE as u64;
/// Maximum number of items (index `0` is the map, `1..=31` are stored objects).
pub const SECURE_STORAGE_MAX_ITEMS: usize = 32;
/// Exclusive end physical sector (`12800`).
pub const SECURE_STORAGE_END_SECTOR: u64 = SECURE_STORAGE_START_SECTOR
    + 2 * SECURE_STORAGE_BLOCK_SECTORS * SECURE_STORAGE_MAX_ITEMS as u64;

/// Magic value stamped into both `map_info` and `store_object_t`.
pub const STORE_OBJECT_MAGIC: u32 = 0x1725_3948;
/// Flag indicating an object was re-encrypted by hardware.
pub const STORE_REENCRYPT_MAGIC: u32 = 0x8673_4716;
/// Flag indicating an object is write-protected.
pub const STORE_WRITE_PROTECT_MAGIC: u32 = 0x8ad3_820f;
/// Secure storage object format version.
pub const SUNXI_SECSTORE_VERSION: u32 = 1;
/// Maximum payload bytes inside `store_object_t::data` (`0xc00 = 3072`).
pub const MAX_STORE_LEN: usize = 0xc00;
/// Exact C `sizeof(store_object_t)` (`4+4+64+4+4+4+12+4+3072+4 = 3176`).
pub const STORE_OBJECT_SIZE: usize = 3176;
/// Default item name used for the board auth key.
pub const DEFAULT_KEY_NAME: &str = "szbaijie_key";
/// Expected length of the server-issued auth key.
pub const AUTH_KEY_LEN: usize = 136;

const MAP_DATA_LEN: usize = SECURE_STORAGE_BLOCK_SIZE - 8;
const MAP_MAGIC_OFFSET: usize = MAP_DATA_LEN;
const MAP_CRC_OFFSET: usize = MAP_DATA_LEN + 4;
const OBJ_NAME_OFFSET: usize = 8;
const OBJ_NAME_LEN: usize = 64;
const OBJ_REENCRYPT_OFFSET: usize = 72;
const OBJ_VERSION_OFFSET: usize = 76;
const OBJ_WRITE_PROTECT_OFFSET: usize = 80;
const OBJ_ACTUAL_LEN_OFFSET: usize = 96;
const OBJ_DATA_OFFSET: usize = 100;
const OBJ_CRC_OFFSET: usize = OBJ_DATA_OFFSET + MAX_STORE_LEN;

/// Parsed contents of `/sys/class/sunxi_info/sys_info`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SunxiSysInfo {
    pub platform_raw: Option<String>,
    pub platform_normalized: Option<String>,
    pub chipid: Option<String>,
    pub uid: Option<String>,
    pub secure: Option<String>,
    pub serial: Option<String>,
}

/// One partition entry reported under `/sys/block/<mmcblkX>/<mmcblkXp*>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmmcPartition {
    pub name: String,
    pub start: u64,
    pub sectors: u64,
}

/// One key entry registered in Secure Storage item 0 (`secure_storage_map`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapEntry {
    pub index: usize,
    pub name: String,
    pub length: usize,
}

/// Decoded Secure Storage item 0 (`map_info`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecureStorageMap {
    entries: Vec<MapEntry>,
}

/// Decoded `store_object_t` item from Secure Storage slots `1..=31`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreObject {
    pub name: String,
    pub re_encrypt: u32,
    pub version: u32,
    pub write_protect: u32,
    pub data: Vec<u8>,
}

impl StoreObject {
    /// Whether this object is marked write-protected (`STORE_WRITE_PROTECT_MAGIC`).
    pub fn is_write_protected(&self) -> bool {
        self.write_protect == STORE_WRITE_PROTECT_MAGIC
    }

    /// Payload decoded as UTF-8 text if valid (trailing NUL bytes trimmed).
    pub fn text(&self) -> Option<String> {
        let trimmed = match self.data.iter().position(|&b| b == 0) {
            Some(pos) => &self.data[..pos],
            None => &self.data,
        };
        std::str::from_utf8(trimmed).ok().map(str::to_owned)
    }
}

/// Return the starting 4 KiB block index of Secure Storage item `index` (copy 0).
/// Copy 1 immediately follows at `offset + 1`.
pub fn item_block_offset(index: usize) -> Result<u64, String> {
    if index >= SECURE_STORAGE_MAX_ITEMS {
        return Err(format!("secure storage item index {index} out of range"));
    }
    Ok(SECURE_STORAGE_START_BLOCK + 2 * (index as u64))
}

/// Normalize a platform string for the auth server (`a...` / `t...`, lowercase).
pub fn normalize_platform(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 63 {
        return None;
    }
    let first = trimmed.as_bytes()[0].to_ascii_lowercase();
    if first != b'a' && first != b't' {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Detect whether a stored or fetched key string is actually a known failure
/// placeholder (such as `"faile"` returned by an auth server error).
pub fn is_invalid_key_placeholder(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "faile" | "fail" | "failed" | "error" | "err" | "null" | "none" | "invalid"
    )
}

/// Conservatively extract a candidate `a...` / `t...` Allwinner SoC platform token
/// (for example `a133` from `"QUAD CORE A133 c4"` or `"A133-Board"`) when
/// `/sys/class/sunxi_info/sys_info` only exposes an internal kernel family name
/// such as `sun50iw10`.
///
/// Always surfaced to the user as an editable suggestion for confirmation rather
/// than silently trusted.
pub fn suggest_platform_from_model(model: &str) -> Option<String> {
    for raw in model.split(|ch: char| !ch.is_ascii_alphanumeric()) {
        if raw.len() < 3 || raw.len() > 16 {
            continue;
        }
        let bytes = raw.as_bytes();
        let first = bytes[0].to_ascii_lowercase();
        if (first == b'a' || first == b't')
            && bytes[1].is_ascii_digit()
            && bytes[1..].iter().any(u8::is_ascii_digit)
            && let Some(norm) = normalize_platform(raw)
        {
            return Some(norm);
        }
    }
    None
}

/// Convert a 32-hex-character `sunxi_chipid` into the byte-swapped UID expected
/// by the auth server (matching `chipid_to_uid` in `szbaijie_key.c`).
pub fn chipid_to_uid(chipid: &str) -> Option<String> {
    let trimmed = chipid.trim();
    if trimmed.len() != 32 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for word in 0..4 {
        let base = word * 8;
        for byte in 0..4 {
            let src = base + (3 - byte) * 2;
            let dst = base + byte * 2;
            out[dst] = bytes[src];
            out[dst + 1] = bytes[src + 1];
        }
    }
    std::str::from_utf8(&out).ok().map(str::to_owned)
}

/// Parse `/sys/class/sunxi_info/sys_info`.
pub fn parse_sys_info(text: &str) -> SunxiSysInfo {
    let mut info = SunxiSysInfo::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "sunxi_platform" => {
                info.platform_raw = Some(value.to_owned());
                info.platform_normalized = normalize_platform(value);
            }
            "sunxi_chipid" => {
                if let Some(uid) = chipid_to_uid(value) {
                    info.chipid = Some(value.to_owned());
                    info.uid = Some(uid);
                }
            }
            "sunxi_secure" => info.secure = Some(value.to_owned()),
            "sunxi_serial" => info.serial = Some(value.to_owned()),
            _ => {}
        }
    }
    info
}

/// Heuristic + `sunxi_info` check for whether a probed device is an Allwinner SoC.
pub fn is_allwinner_device(
    sys_info: &SunxiSysInfo,
    dt_compatible: &str,
    ro_hardware: &str,
    ro_board_platform: &str,
) -> bool {
    if sys_info.chipid.is_some() || sys_info.platform_raw.is_some() {
        return true;
    }
    let compatible = dt_compatible.to_ascii_lowercase();
    if compatible.contains("allwinner") || compatible.contains("sunxi") {
        return true;
    }
    for prop in [ro_hardware, ro_board_platform] {
        let lower = prop.trim().to_ascii_lowercase();
        if lower.contains("allwinner")
            || lower.contains("sunxi")
            || lower.starts_with("sun50i")
            || lower.starts_with("sun55i")
            || lower.starts_with("sun8i")
            || lower.starts_with("sun20i")
            || lower.starts_with("sun60i")
        {
            return true;
        }
    }
    false
}

/// Ensure no eMMC partition overlaps the `6 MiB .. 6.25 MiB` Secure Storage region.
pub fn verify_emmc_layout(partitions: &[EmmcPartition]) -> Result<(), String> {
    for part in partitions {
        let part_end = part.start.saturating_add(part.sectors);
        if part.start < SECURE_STORAGE_END_SECTOR && part_end > SECURE_STORAGE_START_SECTOR {
            return Err(format!(
                "eMMC partition {} (sectors {}..{}) overlaps Secure Storage ({}..{})",
                part.name,
                part.start,
                part_end,
                SECURE_STORAGE_START_SECTOR,
                SECURE_STORAGE_END_SECTOR
            ));
        }
    }
    Ok(())
}

impl SecureStorageMap {
    /// Empty map with no registered items.
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn decode_nand(block: &[u8]) -> Result<Self, String> {
        if block.len() != SECURE_STORAGE_BLOCK_SIZE {
            return Err("invalid NAND secure storage map size".into());
        }
        if is_uniform_byte(block, 0) || is_uniform_byte(block, 0xff) {
            return Ok(Self::empty());
        }
        match check_map_block(block) {
            MapCheck::Valid => parse_map_entries(&block[..MAP_DATA_LEN]),
            MapCheck::BadMagic if is_uniform_byte(&block[MAP_MAGIC_OFFSET..], 0) => {
                let legacy = parse_map_entries(&block[..MAP_DATA_LEN])?;
                if legacy.entries.is_empty() {
                    return Err("invalid NAND secure storage map".into());
                }
                Ok(legacy)
            }
            _ => Err("invalid NAND secure storage map".into()),
        }
    }

    /// Decode item 0 from its primary (`copy0`) and backup (`copy1`) 4 KiB blocks.
    pub fn decode_pair(copy0: &[u8], copy1: &[u8]) -> Result<Self, String> {
        if copy0.len() != SECURE_STORAGE_BLOCK_SIZE || copy1.len() != SECURE_STORAGE_BLOCK_SIZE {
            return Err(format!(
                "invalid secure storage map block size: {}/{}",
                copy0.len(),
                copy1.len()
            ));
        }
        if check_map_block(copy0) == MapCheck::Valid {
            return parse_map_entries(&copy0[..MAP_DATA_LEN]);
        }
        if check_map_block(copy1) == MapCheck::Valid {
            return parse_map_entries(&copy1[..MAP_DATA_LEN]);
        }
        // Uninitialized eMMC region: both copies are all 0x00 or all 0xff.
        if (is_uniform_byte(copy0, 0x00) && is_uniform_byte(copy1, 0x00))
            || (is_uniform_byte(copy0, 0xff) && is_uniform_byte(copy1, 0xff))
        {
            return Ok(Self::empty());
        }
        // Legacy format without magic/crc where both copies are identical NUL-terminated map text.
        if copy0 == copy1
            && let Ok(parsed) = parse_map_entries(&copy0[..MAP_DATA_LEN])
            && !parsed.entries.is_empty()
        {
            return Ok(parsed);
        }
        Err("unrecognized or corrupted secure storage map".into())
    }

    /// All entries currently present in the map.
    pub fn entries(&self) -> &[MapEntry] {
        &self.entries
    }

    /// Find an entry by exact name.
    pub fn find(&self, name: &str) -> Option<&MapEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    /// Insert or update `name` with `length`, returning its 1-based item slot index.
    pub fn upsert(&mut self, name: &str, length: usize) -> Result<usize, String> {
        if name.is_empty() || name.len() >= 64 || name.contains(':') || name.contains('\0') {
            return Err(format!("invalid secure storage item name: {name}"));
        }
        if let Some(existing) = self.entries.iter_mut().find(|entry| entry.name == name) {
            existing.length = length;
            return Ok(existing.index);
        }
        let next_index = self.entries.len() + 1;
        if next_index >= SECURE_STORAGE_MAX_ITEMS {
            return Err("secure storage map is full (max 31 items)".into());
        }
        self.entries.push(MapEntry {
            index: next_index,
            name: name.to_owned(),
            length,
        });
        Ok(next_index)
    }

    /// Serialize the map into a 4 KiB block with `STORE_OBJECT_MAGIC` and IEEE CRC32.
    pub fn encode(&self) -> Result<[u8; SECURE_STORAGE_BLOCK_SIZE], String> {
        let mut block = [0u8; SECURE_STORAGE_BLOCK_SIZE];
        let mut cursor = 0usize;
        for entry in &self.entries {
            let record = format!("{}:{}", entry.name, entry.length);
            let need = record.len() + 1;
            if cursor + need > MAP_DATA_LEN {
                return Err("secure storage map exceeds 4 KiB block capacity".into());
            }
            block[cursor..cursor + record.len()].copy_from_slice(record.as_bytes());
            block[cursor + record.len()] = 0;
            cursor += need;
        }
        block[MAP_MAGIC_OFFSET..MAP_CRC_OFFSET].copy_from_slice(&STORE_OBJECT_MAGIC.to_le_bytes());
        let crc = crc32fast::hash(&block[..MAP_CRC_OFFSET]);
        block[MAP_CRC_OFFSET..SECURE_STORAGE_BLOCK_SIZE].copy_from_slice(&crc.to_le_bytes());
        Ok(block)
    }
}

/// Encode `name` and `payload` into a 4 KiB `store_object_t` block matching `wrap_secure_object`.
pub fn encode_store_object_block(
    name: &str,
    payload: &[u8],
) -> Result<[u8; SECURE_STORAGE_BLOCK_SIZE], String> {
    if name.is_empty() || name.len() >= OBJ_NAME_LEN || name.contains('\0') {
        return Err(format!("invalid secure object name: {name}"));
    }
    if payload.is_empty() || payload.len() > MAX_STORE_LEN {
        return Err(format!(
            "invalid secure object payload length {} (expected 1..={MAX_STORE_LEN})",
            payload.len()
        ));
    }
    let mut block = [0u8; SECURE_STORAGE_BLOCK_SIZE];
    block[0..4].copy_from_slice(&STORE_OBJECT_MAGIC.to_le_bytes());
    // id = 0 (bytes 4..8)
    block[OBJ_NAME_OFFSET..OBJ_NAME_OFFSET + name.len()].copy_from_slice(name.as_bytes());
    // re_encrypt = 0 (bytes 72..76)
    block[OBJ_VERSION_OFFSET..OBJ_VERSION_OFFSET + 4]
        .copy_from_slice(&SUNXI_SECSTORE_VERSION.to_le_bytes());
    // write_protect = 0 (bytes 80..84), reserved = [0; 3] (bytes 84..96)
    block[OBJ_ACTUAL_LEN_OFFSET..OBJ_ACTUAL_LEN_OFFSET + 4]
        .copy_from_slice(&(payload.len() as u32).to_le_bytes());
    block[OBJ_DATA_OFFSET..OBJ_DATA_OFFSET + payload.len()].copy_from_slice(payload);
    let crc = crc32fast::hash(&block[..OBJ_CRC_OFFSET]);
    block[OBJ_CRC_OFFSET..STORE_OBJECT_SIZE].copy_from_slice(&crc.to_le_bytes());
    Ok(block)
}

/// Decode a `store_object_t` from its primary (`copy0`) and backup (`copy1`) 4 KiB blocks.
pub fn decode_store_object_pair(copy0: &[u8], copy1: &[u8]) -> Result<StoreObject, String> {
    if copy0.len() != SECURE_STORAGE_BLOCK_SIZE || copy1.len() != SECURE_STORAGE_BLOCK_SIZE {
        return Err(format!(
            "invalid secure storage object block size: {}/{}",
            copy0.len(),
            copy1.len()
        ));
    }
    decode_store_object_block(copy0).or_else(|_| decode_store_object_block(copy1))
}

pub fn decode_store_object_block(block: &[u8]) -> Result<StoreObject, String> {
    if block.len() < STORE_OBJECT_SIZE {
        return Err("secure object block is shorter than store_object_t".into());
    }
    let magic = u32::from_le_bytes(block[0..4].try_into().unwrap());
    if magic != STORE_OBJECT_MAGIC {
        return Err(format!("invalid secure object magic: 0x{magic:08x}"));
    }
    let stored_crc =
        u32::from_le_bytes(block[OBJ_CRC_OFFSET..STORE_OBJECT_SIZE].try_into().unwrap());
    let computed_crc = crc32fast::hash(&block[..OBJ_CRC_OFFSET]);
    if stored_crc != computed_crc {
        return Err(format!(
            "secure object crc mismatch: stored=0x{stored_crc:08x}, computed=0x{computed_crc:08x}"
        ));
    }
    let actual_len = u32::from_le_bytes(
        block[OBJ_ACTUAL_LEN_OFFSET..OBJ_ACTUAL_LEN_OFFSET + 4]
            .try_into()
            .unwrap(),
    ) as usize;
    if actual_len > MAX_STORE_LEN {
        return Err(format!(
            "secure object length {actual_len} exceeds {MAX_STORE_LEN}"
        ));
    }
    let name_bytes = &block[OBJ_NAME_OFFSET..OBJ_NAME_OFFSET + OBJ_NAME_LEN];
    let name_end = name_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(OBJ_NAME_LEN);
    let name = String::from_utf8_lossy(&name_bytes[..name_end]).into_owned();
    let re_encrypt = u32::from_le_bytes(
        block[OBJ_REENCRYPT_OFFSET..OBJ_REENCRYPT_OFFSET + 4]
            .try_into()
            .unwrap(),
    );
    let version = u32::from_le_bytes(
        block[OBJ_VERSION_OFFSET..OBJ_VERSION_OFFSET + 4]
            .try_into()
            .unwrap(),
    );
    let write_protect = u32::from_le_bytes(
        block[OBJ_WRITE_PROTECT_OFFSET..OBJ_WRITE_PROTECT_OFFSET + 4]
            .try_into()
            .unwrap(),
    );
    let data = block[OBJ_DATA_OFFSET..OBJ_DATA_OFFSET + actual_len].to_vec();
    Ok(StoreObject {
        name,
        re_encrypt,
        version,
        write_protect,
        data,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MapCheck {
    Valid,
    BadMagic,
    BadCrc,
}

fn check_map_block(block: &[u8]) -> MapCheck {
    let magic = u32::from_le_bytes(block[MAP_MAGIC_OFFSET..MAP_CRC_OFFSET].try_into().unwrap());
    if magic != STORE_OBJECT_MAGIC {
        return MapCheck::BadMagic;
    }
    let stored_crc = u32::from_le_bytes(
        block[MAP_CRC_OFFSET..SECURE_STORAGE_BLOCK_SIZE]
            .try_into()
            .unwrap(),
    );
    let computed_crc = crc32fast::hash(&block[..MAP_CRC_OFFSET]);
    if stored_crc != computed_crc {
        return MapCheck::BadCrc;
    }
    MapCheck::Valid
}

fn is_uniform_byte(bytes: &[u8], expected: u8) -> bool {
    bytes.iter().all(|&b| b == expected)
}

fn parse_map_entries(data: &[u8]) -> Result<SecureStorageMap, String> {
    let mut entries = Vec::new();
    let mut cursor = 0usize;
    let mut index = 1usize;
    while cursor < data.len() && data[cursor] != 0 {
        if index >= SECURE_STORAGE_MAX_ITEMS {
            return Err("secure storage map contains too many entries".into());
        }
        let end = data[cursor..]
            .iter()
            .position(|&b| b == 0)
            .map(|rel| cursor + rel)
            .ok_or_else(|| "unterminated entry in secure storage map".to_string())?;
        let text = std::str::from_utf8(&data[cursor..end])
            .map_err(|_| "non-utf8 entry in secure storage map".to_string())?;
        let (name, len_str) = text
            .split_once(':')
            .ok_or_else(|| format!("malformed map entry: {text}"))?;
        let len_token = len_str.split(' ').next().unwrap_or("");
        let length = len_token
            .parse::<usize>()
            .map_err(|_| format!("invalid length in map entry: {text}"))?;
        if name.is_empty() || name.len() >= OBJ_NAME_LEN {
            return Err(format!("invalid name in map entry: {text}"));
        }
        entries.push(MapEntry {
            index,
            name: name.to_owned(),
            length,
        });
        index += 1;
        cursor = end + 1;
    }
    Ok(SecureStorageMap { entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chipid_swaps_each_32bit_word_endianness() {
        let chipid = "0102030405060708a1b2c3d411223344";
        let uid = chipid_to_uid(chipid).expect("valid chipid");
        assert_eq!(uid, "0403020108070605d4c3b2a144332211");
        assert!(chipid_to_uid("1234").is_none());
        assert!(chipid_to_uid("zzzz030405060708a1b2c3d411223344").is_none());
    }

    #[test]
    fn parse_sys_info_extracts_platform_chipid_and_uid() {
        let sample = "\
sunxi_platform    : A133
sunxi_secure      : normal
sunxi_chipid      : 11223344556677889900aabbccddeeff
sunxi_serial      : abcdef0123456789
";
        let info = parse_sys_info(sample);
        assert_eq!(info.platform_raw.as_deref(), Some("A133"));
        assert_eq!(info.platform_normalized.as_deref(), Some("a133"));
        assert_eq!(
            info.chipid.as_deref(),
            Some("11223344556677889900aabbccddeeff")
        );
        assert_eq!(
            info.uid.as_deref(),
            Some("4433221188776655bbaa0099ffeeddcc")
        );
        assert_eq!(info.secure.as_deref(), Some("normal"));
        assert!(is_allwinner_device(&info, "", "", ""));
    }

    #[test]
    fn detects_non_allwinner_device() {
        let empty = SunxiSysInfo::default();
        assert!(!is_allwinner_device(
            &empty,
            "rockchip,rk3588",
            "rk30board",
            "rk3588"
        ));
        assert!(is_allwinner_device(&empty, "allwinner,sun50i-a133", "", ""));
        assert!(is_allwinner_device(&empty, "", "sun50iw10p1", ""));
    }

    #[test]
    fn rejects_faile_placeholders_and_suggests_platform_from_model() {
        assert!(is_invalid_key_placeholder(""));
        assert!(is_invalid_key_placeholder("faile"));
        assert!(is_invalid_key_placeholder("FAILE\n"));
        assert!(is_invalid_key_placeholder("fail"));
        assert!(is_invalid_key_placeholder("error"));
        assert!(!is_invalid_key_placeholder(&"a".repeat(AUTH_KEY_LEN)));

        assert_eq!(
            suggest_platform_from_model("QUAD CORE A133 c4").as_deref(),
            Some("a133")
        );
        assert_eq!(
            suggest_platform_from_model("T527-Demo").as_deref(),
            Some("t527")
        );
        assert_eq!(suggest_platform_from_model("sun50iw10"), None);
        assert_eq!(suggest_platform_from_model("Android Board"), None);
    }

    #[test]
    fn layout_check_rejects_partitions_overlapping_6mib_region() {
        let safe = vec![
            EmmcPartition {
                name: "mmcblk0p1".into(),
                start: 40960,
                sectors: 32768,
            },
            EmmcPartition {
                name: "mmcblk0p2".into(),
                start: 0,
                sectors: 12288,
            },
        ];
        assert!(verify_emmc_layout(&safe).is_ok());

        let overlapping = vec![EmmcPartition {
            name: "mmcblk0p1".into(),
            start: 12000,
            sectors: 500,
        }];
        assert!(verify_emmc_layout(&overlapping).is_err());
    }

    #[test]
    fn map_and_object_round_trip_with_backup_fallback() {
        // Fresh 0x00 or 0xff eMMC decodes as empty map.
        let zeros = [0u8; SECURE_STORAGE_BLOCK_SIZE];
        let ffs = [0xffu8; SECURE_STORAGE_BLOCK_SIZE];
        assert!(
            SecureStorageMap::decode_pair(&zeros, &zeros)
                .unwrap()
                .entries()
                .is_empty()
        );
        assert!(
            SecureStorageMap::decode_pair(&ffs, &ffs)
                .unwrap()
                .entries()
                .is_empty()
        );

        let mut map = SecureStorageMap::empty();
        assert_eq!(map.upsert("mac", STORE_OBJECT_SIZE).unwrap(), 1);
        assert_eq!(map.upsert(DEFAULT_KEY_NAME, STORE_OBJECT_SIZE).unwrap(), 2);
        assert_eq!(map.upsert(DEFAULT_KEY_NAME, STORE_OBJECT_SIZE).unwrap(), 2);
        let encoded_map = map.encode().unwrap();

        // Corrupt copy0, ensure copy1 succeeds.
        let mut bad = encoded_map;
        bad[0] ^= 0x55;
        let decoded_map = SecureStorageMap::decode_pair(&bad, &encoded_map).unwrap();
        assert_eq!(decoded_map.find(DEFAULT_KEY_NAME).unwrap().index, 2);
        assert_eq!(decoded_map.find("mac").unwrap().index, 1);

        let payload = "a".repeat(AUTH_KEY_LEN);
        let obj_block = encode_store_object_block(DEFAULT_KEY_NAME, payload.as_bytes()).unwrap();
        let mut bad_obj = obj_block;
        bad_obj[120] ^= 0xff;
        let decoded_obj = decode_store_object_pair(&bad_obj, &obj_block).unwrap();
        assert_eq!(decoded_obj.name, DEFAULT_KEY_NAME);
        assert_eq!(decoded_obj.text().as_deref(), Some(payload.as_str()));
        assert!(!decoded_obj.is_write_protected());
    }

    #[test]
    fn block_offsets_match_6mib_emmc_layout() {
        assert_eq!(SECURE_STORAGE_START_SECTOR, 12288);
        assert_eq!(SECURE_STORAGE_END_SECTOR, 12800);
        assert_eq!(item_block_offset(0).unwrap(), 1536);
        assert_eq!(item_block_offset(1).unwrap(), 1538);
        assert!(item_block_offset(32).is_err());
    }

    #[test]
    fn nand_map_uses_a_single_block_and_rejects_corrupt_data() {
        let mut map = SecureStorageMap::empty();
        map.upsert(DEFAULT_KEY_NAME, STORE_OBJECT_SIZE).unwrap();
        let block = map.encode().unwrap();
        let decoded = SecureStorageMap::decode_nand(&block).unwrap();
        assert_eq!(decoded.find(DEFAULT_KEY_NAME).unwrap().index, 1);
        assert!(
            SecureStorageMap::decode_nand(&[0u8; SECURE_STORAGE_BLOCK_SIZE])
                .unwrap()
                .entries()
                .is_empty()
        );
        assert!(
            SecureStorageMap::decode_nand(&[0xffu8; SECURE_STORAGE_BLOCK_SIZE])
                .unwrap()
                .entries()
                .is_empty()
        );
        let mut corrupt = block;
        corrupt[SECURE_STORAGE_BLOCK_SIZE - 8] ^= 0x55;
        assert!(SecureStorageMap::decode_nand(&corrupt).is_err());
    }
}
