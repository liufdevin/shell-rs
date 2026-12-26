#[derive(Default)]
pub(super) struct Medium {
    pub(super) plain: Option<u64>,
    pub(super) secure: Option<u64>,
}

impl Medium {
    pub(super) fn offset(&self, secure: bool) -> Option<u64> {
        if secure {
            self.secure.or(self.plain)
        } else {
            self.plain
        }
    }
}

#[derive(Default)]
pub(super) struct Offsets {
    pub(super) mmc: Medium,
    pub(super) nor: Medium,
    pub(super) uboot: Option<u64>,
    pub(super) size_kib: Option<u64>,
}

pub(super) fn detect(firmware: &Firmware) -> Result<(Offsets, bool), String> {
    let mut secure = false;
    let mut dtb = firmware
        .device_tree()
        .map(|entry| firmware.read_entry(entry))
        .transpose()?;
    let uboot = firmware
        .entry("u-boot-efex.fex")
        .or_else(|| firmware.entry_by_subtype("12345678", "UBOOT_0000000000"))
        .or_else(|| firmware.find_subtype("UBOOT_0000000000"))
        .or_else(|| firmware.entry("u-boot.fex"))
        .or_else(|| firmware.entry("uboot.fex"))
        .or_else(|| firmware.entry("boot_package.fex"))
        .and_then(|entry| firmware.read_entry(entry).ok());
    if let Some(data) = uboot.as_ref() {
        if data.len() >= 1287 {
            secure = data[1286] != 0;
        }
        if dtb.is_none() {
            dtb = embedded_dtb(data);
        }
    }
    let offsets = dtb.as_deref().and_then(parse).unwrap_or_default();
    Ok((offsets, secure))
}

fn embedded_dtb(data: &[u8]) -> Option<Vec<u8>> {
    let mut cursor = data.len() & !3;
    while cursor >= 8 {
        cursor -= 4;
        if data[cursor..cursor + 4] != [0xd0, 0x0d, 0xfe, 0xed] {
            continue;
        }
        let size = u32::from_be_bytes(data[cursor + 4..cursor + 8].try_into().ok()?) as usize;
        if size >= 40
            && cursor
                .checked_add(size)
                .is_some_and(|end| end <= data.len())
        {
            let tree = &data[cursor..cursor + size];
            if u32::from_be_bytes(tree[..4].try_into().ok()?) == 0xd00d_feed
                && parse(tree).is_some()
            {
                return Some(tree.to_vec());
            }
        }
    }
    None
}

pub(super) fn parse(dtb: &[u8]) -> Option<Offsets> {
    let be = |at: usize| -> Option<usize> {
        Some(u32::from_be_bytes(dtb.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    if be(0)? != 0xd00d_feed || be(20)? != 17 {
        return None;
    }
    let struct_at = be(8)?;
    let strings_at = be(12)?;
    let struct_size = be(36)?;
    let strings_size = be(32)?;
    let strings = dtb.get(strings_at..strings_at.checked_add(strings_size)?)?;
    let nodes = dtb.get(struct_at..struct_at.checked_add(struct_size)?)?;
    let mut cursor = 0usize;
    let mut path: Vec<String> = Vec::new();
    while cursor + 4 <= nodes.len() {
        let token = u32::from_be_bytes(nodes[cursor..cursor + 4].try_into().ok()?);
        cursor += 4;
        match token {
            1 => {
                let end = nodes[cursor..].iter().position(|byte| *byte == 0)?;
                let name = std::str::from_utf8(&nodes[cursor..cursor + end]).ok()?;
                let parent = if path.is_empty() {
                    "/".to_string()
                } else {
                    format!("/{}", path.join("/"))
                };
                if !name.is_empty() {
                    path.push(name.to_string());
                }
                cursor += (end + 1).next_multiple_of(4);
                if parent == "/soc" && name == "sunxi_flashmap" {
                    return parse_flashmap(nodes, &mut cursor, strings);
                }
            }
            2 => {
                path.pop();
            }
            3 => {
                let len = be_at(nodes, cursor)?;
                cursor += 8 + len.next_multiple_of(4);
            }
            4 => cursor += 4,
            9 => return Some(Offsets::default()),
            _ => return None,
        }
    }
    None
}

fn be_at(data: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize)
}

fn parse_flashmap(nodes: &[u8], cursor: &mut usize, strings: &[u8]) -> Option<Offsets> {
    let mut offsets = Offsets::default();
    let mut current = String::new();
    let mut depth = 1usize;
    loop {
        let token = u32::from_be_bytes(nodes.get(*cursor..*cursor + 4)?.try_into().ok()?);
        *cursor += 4;
        match token {
            1 => {
                let end = nodes[*cursor..].iter().position(|byte| *byte == 0)?;
                let name = std::str::from_utf8(&nodes[*cursor..*cursor + end]).ok()?;
                current = name.to_string();
                depth += 1;
                *cursor += (end + 1).next_multiple_of(4);
            }
            2 => {
                if depth == 1 {
                    return Some(offsets);
                }
                depth -= 1;
                current.clear();
            }
            3 => {
                let len = be_at(nodes, *cursor)?;
                let name_at = be_at(nodes, *cursor + 4)?;
                let string = strings.get(name_at..)?.split(|byte| *byte == 0).next()?;
                let prop = std::str::from_utf8(string).ok()?;
                let value_at = *cursor + 8;
                let value = nodes.get(value_at..value_at + 4)?;
                let value = u64::from(u32::from_be_bytes(value.try_into().ok()?));
                *cursor = value_at + len.next_multiple_of(4);
                if depth == 2 && current == "sdmmc_map" {
                    match prop {
                        "logic_offset" => offsets.mmc.plain = Some(value),
                        "secure_logic_offset" => offsets.mmc.secure = Some(value),
                        _ => {}
                    }
                }
                if depth == 2 && current == "nor_map" {
                    match prop {
                        "logic_offset" => offsets.nor.plain = Some(value),
                        "secure_logic_offset" => offsets.nor.secure = Some(value),
                        "uboot_start" => offsets.uboot = Some(value),
                        "flash_size" => offsets.size_kib = Some(value),
                        _ => {}
                    }
                }
            }
            4 => {}
            9 => return Some(offsets),
            _ => return None,
        }
    }
}
use super::*;
