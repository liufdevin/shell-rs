use std::io::{Read, Seek, SeekFrom};

pub(crate) const MAGIC: u32 = 0xed26_ff3a;
const RAW: u16 = 0xcac1;
const FILL: u16 = 0xcac2;
const DONT_CARE: u16 = 0xcac3;
const CRC32: u16 = 0xcac4;
const MAX_BLOCK: u64 = 1024 * 1024;
const CHUNK_IO_BUF: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SparseInfo {
    pub block_size: u64,
    pub expanded_bytes: u64,
    pub written_bytes: u64,
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, String> {
    bytes
        .get(at..at + 2)
        .and_then(|b| b.try_into().ok())
        .map(u16::from_le_bytes)
        .ok_or("truncated sparse chunk".into())
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or("truncated sparse chunk".into())
}

pub fn expanded_size(
    reader: &mut (impl Read + Seek),
    offset: u64,
    length: u64,
) -> Result<Option<u64>, String> {
    if length < 28 {
        return Ok(None);
    }
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    let mut head = [0u8; 28];
    reader.read_exact(&mut head).map_err(|e| e.to_string())?;
    if u32::from_le_bytes(head[..4].try_into().unwrap()) != MAGIC {
        return Ok(None);
    }
    let block = u32_at(&head, 12)? as u64;
    let total = u32_at(&head, 16)? as u64;
    if block == 0 || block > MAX_BLOCK || !block.is_multiple_of(4) {
        return Err("invalid sparse block size".into());
    }
    block
        .checked_mul(total)
        .map(Some)
        .ok_or_else(|| "sparse image size overflows".into())
}

/// Validates the sparse header and all chunk headers by seeking across payloads
/// without reading gigabytes of raw image data.
pub fn inspect(
    reader: &mut (impl Read + Seek),
    offset: u64,
    length: u64,
) -> Result<Option<SparseInfo>, String> {
    if length < 28 {
        return Ok(None);
    }
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    let mut head = [0u8; 28];
    reader.read_exact(&mut head).map_err(|e| e.to_string())?;
    if u32::from_le_bytes(head[..4].try_into().unwrap()) != MAGIC {
        return Ok(None);
    }
    let file_header = u16_at(&head, 8)? as u64;
    let chunk_header = u16_at(&head, 10)? as u64;
    let block = u32_at(&head, 12)? as u64;
    let total = u32_at(&head, 16)? as u64;
    let chunks = u32_at(&head, 20)?;
    if u16_at(&head, 4)? != 1
        || file_header < 28
        || chunk_header < 12
        || block == 0
        || block > MAX_BLOCK
        || !block.is_multiple_of(4)
    {
        return Err("invalid sparse header".into());
    }
    let expected = block.checked_mul(total).ok_or("sparse image too large")?;
    let mut pos = offset + file_header;
    let end = offset.checked_add(length).ok_or("sparse range overflow")?;
    if pos > end {
        return Err("sparse header exceeds entry".into());
    }
    let mut logical = 0u64;
    let mut written_bytes = 0u64;
    let mut ch = vec![0u8; chunk_header as usize];
    let can_skip_holes = block.is_multiple_of(512);
    for _ in 0..chunks {
        if pos + chunk_header > end {
            return Err("truncated sparse chunk header".into());
        }
        reader
            .seek(SeekFrom::Start(pos))
            .map_err(|e| e.to_string())?;
        reader.read_exact(&mut ch).map_err(|e| e.to_string())?;
        let kind = u16_at(&ch, 0)?;
        let blocks = u32_at(&ch, 4)? as u64;
        let total_size = u32_at(&ch, 8)? as u64;
        if total_size < chunk_header || pos + total_size > end {
            return Err("invalid sparse chunk size".into());
        }
        let bytes = blocks.checked_mul(block).ok_or("sparse chunk too large")?;
        if logical
            .checked_add(bytes)
            .is_none_or(|next| next > expected)
        {
            return Err("sparse chunks exceed declared size".into());
        }
        let data_len = total_size - chunk_header;
        match kind {
            RAW => {
                if data_len != bytes {
                    return Err("sparse raw chunk length mismatch".into());
                }
                written_bytes = written_bytes
                    .checked_add(bytes)
                    .ok_or("sparse written size overflow")?;
            }
            FILL => {
                if data_len != 4 {
                    return Err("sparse fill pattern is not 4 bytes".into());
                }
                written_bytes = written_bytes
                    .checked_add(bytes)
                    .ok_or("sparse written size overflow")?;
            }
            DONT_CARE => {
                if data_len != 0 {
                    return Err("invalid sparse skip chunk".into());
                }
                if !can_skip_holes {
                    written_bytes = written_bytes
                        .checked_add(bytes)
                        .ok_or("sparse written size overflow")?;
                }
            }
            CRC32 => {
                if data_len != 4 || bytes != 0 {
                    return Err("invalid sparse crc chunk".into());
                }
            }
            _ => return Err(format!("unknown sparse chunk type 0x{kind:04x}")),
        }
        logical += bytes;
        pos += total_size;
    }
    if logical != expected || pos != end {
        return Err("sparse image ended before declared size".into());
    }
    Ok(Some(SparseInfo {
        block_size: block,
        expanded_bytes: expected,
        written_bytes,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment<'a> {
    Data { offset: u64, data: &'a [u8] },
    Skip { offset: u64, len: u64 },
}

/// Streams a raw or Android sparse entry, invoking `sink` with `Segment::Data`
/// for actual data chunks (`RAW` / `FILL`) and `Segment::Skip` for
/// 512-byte-aligned `DONT_CARE` holes so flashers can skip writing empty regions.
pub fn stream_segments(
    reader: &mut (impl Read + Seek),
    offset: u64,
    length: u64,
    mut sink: impl FnMut(Segment<'_>) -> Result<(), String>,
) -> Result<u64, String> {
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    if length < 28 {
        return stream_raw(reader, length, 0, &mut sink);
    }
    let mut head = [0u8; 28];
    reader.read_exact(&mut head).map_err(|e| e.to_string())?;
    if u32::from_le_bytes(head[..4].try_into().unwrap()) != MAGIC {
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        return stream_raw(reader, length, 0, &mut sink);
    }
    let file_header = u16_at(&head, 8)? as u64;
    let chunk_header = u16_at(&head, 10)? as u64;
    let block = u32_at(&head, 12)? as u64;
    let total = u32_at(&head, 16)? as u64;
    let chunks = u32_at(&head, 20)?;
    if u16_at(&head, 4)? != 1
        || file_header < 28
        || chunk_header < 12
        || block == 0
        || block > MAX_BLOCK
        || !block.is_multiple_of(4)
    {
        return Err("invalid sparse header".into());
    }
    let expected = block.checked_mul(total).ok_or("sparse image too large")?;
    let expected_crc = u32_at(&head, 24)?;
    let mut crc = crc32fast::Hasher::new();
    let mut pos = offset + file_header;
    let end = offset.checked_add(length).ok_or("sparse range overflow")?;
    if pos > end {
        return Err("sparse header exceeds entry".into());
    }
    let mut written = 0u64;
    let mut ch = vec![0u8; chunk_header as usize];
    let mut io_buf = vec![0u8; CHUNK_IO_BUF];
    let zero_buf = vec![0u8; 64 * 1024];
    let can_skip_holes = block.is_multiple_of(512);
    for _ in 0..chunks {
        if pos + chunk_header > end {
            return Err("truncated sparse chunk header".into());
        }
        reader
            .seek(SeekFrom::Start(pos))
            .map_err(|e| e.to_string())?;
        reader.read_exact(&mut ch).map_err(|e| e.to_string())?;
        let kind = u16_at(&ch, 0)?;
        let blocks = u32_at(&ch, 4)? as u64;
        let total_size = u32_at(&ch, 8)? as u64;
        if total_size < chunk_header || pos + total_size > end {
            return Err("invalid sparse chunk size".into());
        }
        let bytes = blocks.checked_mul(block).ok_or("sparse chunk too large")?;
        if written
            .checked_add(bytes)
            .is_none_or(|next| next > expected)
        {
            return Err("sparse chunks exceed declared size".into());
        }
        let data_len = total_size - chunk_header;
        match kind {
            RAW => {
                if data_len != bytes {
                    return Err("sparse raw chunk length mismatch".into());
                }
                let mut left = bytes;
                while left > 0 {
                    let take = left.min(io_buf.len() as u64) as usize;
                    reader
                        .read_exact(&mut io_buf[..take])
                        .map_err(|e| e.to_string())?;
                    crc.update(&io_buf[..take]);
                    sink(Segment::Data {
                        offset: written,
                        data: &io_buf[..take],
                    })?;
                    written += take as u64;
                    left -= take as u64;
                }
            }
            FILL => {
                if data_len != 4 {
                    return Err("sparse fill pattern is not 4 bytes".into());
                }
                let mut pattern = [0u8; 4];
                reader.read_exact(&mut pattern).map_err(|e| e.to_string())?;
                for part in io_buf.as_chunks_mut::<4>().0 {
                    *part = pattern;
                }
                let mut left = bytes;
                while left > 0 {
                    let take = left.min(io_buf.len() as u64) as usize;
                    crc.update(&io_buf[..take]);
                    sink(Segment::Data {
                        offset: written,
                        data: &io_buf[..take],
                    })?;
                    written += take as u64;
                    left -= take as u64;
                }
            }
            DONT_CARE => {
                if data_len != 0 {
                    return Err("invalid sparse skip chunk".into());
                }
                if can_skip_holes {
                    let mut left = bytes;
                    while left > 0 {
                        let take = left.min(zero_buf.len() as u64) as usize;
                        crc.update(&zero_buf[..take]);
                        left -= take as u64;
                    }
                    sink(Segment::Skip {
                        offset: written,
                        len: bytes,
                    })?;
                    written += bytes;
                } else {
                    let mut left = bytes;
                    while left > 0 {
                        let take = left.min(zero_buf.len() as u64) as usize;
                        crc.update(&zero_buf[..take]);
                        sink(Segment::Data {
                            offset: written,
                            data: &zero_buf[..take],
                        })?;
                        written += take as u64;
                        left -= take as u64;
                    }
                }
            }
            CRC32 => {
                if data_len != 4 || bytes != 0 {
                    return Err("invalid sparse crc chunk".into());
                }
                let mut chunk_crc = [0; 4];
                reader
                    .read_exact(&mut chunk_crc)
                    .map_err(|error| error.to_string())?;
                if u32::from_le_bytes(chunk_crc) != crc.clone().finalize() {
                    return Err("sparse chunk checksum mismatch".into());
                }
            }
            _ => return Err(format!("unknown sparse chunk type 0x{kind:04x}")),
        }
        pos += total_size;
    }
    if expected_crc != 0 && expected_crc != crc.finalize() {
        return Err("sparse checksum mismatch".into());
    }
    if written != expected || pos != end {
        return Err("sparse image ended before declared size".into());
    }
    Ok(written)
}

pub fn stream_expanded(
    reader: &mut (impl Read + Seek),
    offset: u64,
    length: u64,
    mut sink: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<u64, String> {
    let zero_buf = vec![0u8; 64 * 1024];
    stream_segments(reader, offset, length, |segment| match segment {
        Segment::Data { offset, data } => sink(offset, data),
        Segment::Skip {
            mut offset,
            len: mut left,
        } => {
            while left > 0 {
                let take = left.min(zero_buf.len() as u64) as usize;
                sink(offset, &zero_buf[..take])?;
                offset += take as u64;
                left -= take as u64;
            }
            Ok(())
        }
    })
}

fn stream_raw(
    reader: &mut (impl Read + Seek),
    length: u64,
    base: u64,
    sink: &mut impl FnMut(Segment<'_>) -> Result<(), String>,
) -> Result<u64, String> {
    let mut left = length;
    let mut written = 0u64;
    let mut buf = vec![0u8; CHUNK_IO_BUF];
    while left > 0 {
        let take = left.min(buf.len() as u64) as usize;
        reader
            .read_exact(&mut buf[..take])
            .map_err(|e| e.to_string())?;
        sink(Segment::Data {
            offset: base + written,
            data: &buf[..take],
        })?;
        written += take as u64;
        left -= take as u64;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sparse_bytes_with_block(block: u32, raw_data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; 28];
        bytes[..4].copy_from_slice(&MAGIC.to_le_bytes());
        bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        bytes[8..10].copy_from_slice(&28u16.to_le_bytes());
        bytes[10..12].copy_from_slice(&12u16.to_le_bytes());
        bytes[12..16].copy_from_slice(&block.to_le_bytes());
        bytes[16..20].copy_from_slice(&4u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&3u32.to_le_bytes());
        let mut chunk = |kind: u16, blocks: u32, data: &[u8]| {
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&blocks.to_le_bytes());
            bytes.extend_from_slice(&((12 + data.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(data);
        };
        chunk(RAW, 1, raw_data);
        chunk(DONT_CARE, 2, &[]);
        chunk(FILL, 1, &0x1234_5678u32.to_le_bytes());
        bytes
    }

    fn sparse_bytes() -> Vec<u8> {
        let mut bytes = vec![0u8; 28];
        bytes[..4].copy_from_slice(&MAGIC.to_le_bytes());
        bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        bytes[8..10].copy_from_slice(&28u16.to_le_bytes());
        bytes[10..12].copy_from_slice(&12u16.to_le_bytes());
        bytes[12..16].copy_from_slice(&4u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&4u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&3u32.to_le_bytes());
        let mut chunk = |kind: u16, blocks: u32, data: &[u8]| {
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&blocks.to_le_bytes());
            bytes.extend_from_slice(&((12 + data.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(data);
        };
        chunk(RAW, 1, b"ABCD");
        chunk(FILL, 2, &0x1234_5678u32.to_le_bytes());
        chunk(DONT_CARE, 1, &[]);
        bytes
    }

    #[test]
    fn sparse_images_expand_raw_fill_and_zero_chunks() {
        let bytes = sparse_bytes();
        let mut reader = Cursor::new(&bytes);
        assert_eq!(
            expanded_size(&mut reader, 0, bytes.len() as u64).unwrap(),
            Some(16)
        );
        let mut out = Vec::new();
        let n = stream_expanded(&mut reader, 0, bytes.len() as u64, |at, part| {
            assert_eq!(at as usize, out.len());
            out.extend_from_slice(part);
            Ok(())
        })
        .unwrap();
        assert_eq!(n, 16);
        assert_eq!(&out[..4], b"ABCD");
        assert_eq!(
            &out[4..12],
            &[0x78, 0x56, 0x34, 0x12, 0x78, 0x56, 0x34, 0x12]
        );
        assert_eq!(&out[12..], &[0; 4]);
    }

    #[test]
    fn sparse_segments_skip_sector_aligned_dont_care_holes_and_inspect_tracks_written_bytes() {
        let raw = vec![0xAAu8; 4096];
        let bytes = sparse_bytes_with_block(4096, &raw);
        let mut reader = Cursor::new(&bytes);
        let info = inspect(&mut reader, 0, bytes.len() as u64)
            .unwrap()
            .unwrap();
        assert_eq!(info.block_size, 4096);
        assert_eq!(info.expanded_bytes, 16384);
        assert_eq!(info.written_bytes, 8192);

        let mut data_ranges = Vec::new();
        let mut skips = Vec::new();
        let total = stream_segments(&mut reader, 0, bytes.len() as u64, |segment| {
            match segment {
                Segment::Data { offset, data } => data_ranges.push((offset, data.len())),
                Segment::Skip { offset, len } => skips.push((offset, len)),
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(total, 16384);
        assert_eq!(data_ranges, vec![(0, 4096), (12288, 4096)]);
        assert_eq!(skips, vec![(4096, 8192)]);
    }

    #[test]
    fn bad_sparse_sizes_are_rejected() {
        let mut bytes = sparse_bytes();
        bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
        let mut reader = Cursor::new(&bytes);
        assert!(inspect(&mut reader, 0, bytes.len() as u64).is_err());
        assert!(stream_expanded(&mut reader, 0, bytes.len() as u64, |_, _| Ok(())).is_err());
    }
}
