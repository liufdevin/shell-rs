use super::*;
use crate::image::parse_gpt;
use std::fs::File;

const DISK_GUID: [u8; 16] = [
    0x88, 0x38, 0x6f, 0xab, 0x9a, 0x56, 0x26, 0x49, 0x96, 0x68, 0x80, 0x94, 0x1d, 0xcb, 0x40, 0xbc,
];
const PARTITION_GUID: [u8; 16] = [
    0x46, 0x55, 0x08, 0xa0, 0x66, 0x41, 0x4a, 0x74, 0xa3, 0x53, 0xfc, 0xa9, 0x27, 0x2b, 0x8e, 0x45,
];
const DATA_GUID: [u8; 16] = [
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
];

fn range(start: u64, end: u64, name: &str) -> Result<(), String> {
    if start == 0 || end < start {
        return Err(format!("invalid {name} GPT range"));
    }
    Ok(())
}

pub(super) fn write(file: &mut File, layout: Layout, parts: &[Partition]) -> Result<(), String> {
    let nor = layout.storage == STORAGE_SPINOR;
    let tail = if nor { 0 } else { GPT_TAIL };
    let base = if nor { 0 } else { layout.offset };
    let total = if nor {
        layout.sectors - layout.offset
    } else {
        layout.sectors
    };
    let first_usable = base + parts.first().ok_or("empty partition table")?.start_sector;
    let last_usable = total - tail - 1;
    let table_sectors = (2 * SECTOR + 128 * parts.len() as u64).div_ceil(SECTOR);
    if first_usable > last_usable || first_usable < 2 + table_sectors {
        return Err("partitions overlap the GPT area".into());
    }
    if !nor && table_sectors > 16 {
        return Err("too many partitions for the space before Boot0".into());
    }
    let entries_bytes = parts.len() * 128;
    let entries_start = (2 * SECTOR) as usize;
    let mut primary =
        vec![0u8; ((entries_start + entries_bytes).div_ceil(SECTOR as usize)) * SECTOR as usize];
    primary[446..462].copy_from_slice(&[
        0, 0, 2, 0, 0xee, 0xff, 0xff, 0xff, 1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff,
    ]);
    primary[510..512].copy_from_slice(&[0x55, 0xaa]);
    let mut previous = first_usable;
    for (index, part) in parts.iter().enumerate() {
        let start = base
            .checked_add(part.start_sector)
            .ok_or("partition offset overflow")?;
        let end = if index + 1 == parts.len() {
            last_usable + 1
        } else {
            start
                .checked_add(part.sectors)
                .ok_or("partition end overflow")?
        };
        range(start, end, &part.name)?;
        if start < previous || end > last_usable + 1 {
            return Err(format!(
                "partition {} overlaps or exceeds GPT usable range",
                part.name
            ));
        }
        previous = end;
        let offset = entries_start + index * 128;
        let entry = &mut primary[offset..offset + 128];
        let mut guid = PARTITION_GUID;
        guid[15] = guid[15].wrapping_add(index as u8);
        let attrs: u64 = if part.ro { 0x6000 << 48 } else { 0x8000 << 48 };
        entry[..16].copy_from_slice(&DATA_GUID);
        entry[16..32].copy_from_slice(&guid);
        entry[32..40].copy_from_slice(&start.to_le_bytes());
        entry[40..48].copy_from_slice(&(end - 1).to_le_bytes());
        entry[48..56].copy_from_slice(&attrs.to_le_bytes());
        for (slot, unit) in entry[56..]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(part.name.encode_utf16())
        {
            slot.copy_from_slice(&unit.to_le_bytes());
        }
    }
    let entry_crc = crc32fast::hash(&primary[entries_start..entries_start + entries_bytes]);
    let build_header = |my: u64, alt: u64, entries: u64| {
        let mut h = vec![0u8; 92];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alt.to_le_bytes());
        h[40..48].copy_from_slice(&first_usable.to_le_bytes());
        h[48..56].copy_from_slice(&last_usable.to_le_bytes());
        h[56..72].copy_from_slice(&DISK_GUID);
        h[72..80].copy_from_slice(&entries.to_le_bytes());
        h[80..84].copy_from_slice(&(parts.len() as u32).to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&entry_crc.to_le_bytes());
        let crc = crc32fast::hash(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };
    let header = build_header(1, total - 1, 2);
    primary[SECTOR as usize..SECTOR as usize + header.len()].copy_from_slice(&header);
    write_at(file, layout.offset * SECTOR, &primary)?;
    if !nor {
        write_at(file, 0, &primary)?;
        let backup_entries = last_usable + 1;
        let backup_header = total - 1;
        let backup = build_header(backup_header, 1, backup_entries);
        write_at(
            file,
            backup_entries * SECTOR,
            &primary[entries_start..entries_start + entries_bytes],
        )?;
        write_at(file, backup_header * SECTOR, &backup)?;
        check_gpt(file, layout, parts)?;
    }
    Ok(())
}

fn check_gpt(file: &mut File, layout: Layout, expected: &[Partition]) -> Result<(), String> {
    let mut bytes = vec![0u8; SECTOR as usize + 2048 + expected.len() * 128];
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    file.read_exact(&mut bytes).map_err(io_error)?;
    let parsed = parse_gpt(&bytes, layout.offset, layout.sectors)
        .map_err(|error| format!("generated GPT is invalid: {error}"))?;
    if parsed.len() != expected.len()
        || parsed.iter().zip(expected).any(|(actual, part)| {
            actual.name != part.name
                || actual.start_sector != part.start_sector
                || actual.ro != part.ro
        })
    {
        return Err("generated GPT does not match firmware partitions".into());
    }
    let mut backup = vec![0u8; (33 * SECTOR) as usize];
    file.seek(SeekFrom::Start((layout.sectors - 33) * SECTOR))
        .map_err(io_error)?;
    file.read_exact(&mut backup).map_err(io_error)?;
    let header = &backup[32 * SECTOR as usize..];
    if &header[..8] != b"EFI PART" {
        return Err("generated backup GPT is missing".into());
    }
    Ok(())
}
