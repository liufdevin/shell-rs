//! Only the root device tree compatible list describes the target SoC.
//! IMAGEWTY hardware/firmware IDs are packager values, not FEL SoC IDs.

// Linux Documentation/devicetree/bindings/arm/sunxi.yaml and
// https://github.com/linux-sunxi/sunxi-tools/blob/master/soc_info.c
fn soc_id(compatible: &[u8]) -> Option<u16> {
    Some(match compatible {
        b"allwinner,sun4i-a10" => 0x1623,
        b"allwinner,sun5i-a10s" | b"allwinner,sun5i-a13" => 0x1625,
        b"allwinner,sun6i-a31" => 0x1633,
        b"allwinner,sun7i-a20" => 0x1651,
        b"allwinner,sun8i-a23" => 0x1650,
        b"allwinner,sun8i-a33" => 0x1667,
        b"allwinner,sun8i-a83t" => 0x1673,
        b"allwinner,sun8i-h3" | b"allwinner,sun8i-h2-plus" => 0x1680,
        b"allwinner,sun8i-v3s" => 0x1681,
        b"allwinner,sun50i-a64" => 0x1689,
        b"allwinner,sun8i-r40" => 0x1701,
        b"allwinner,sun50i-h5" => 0x1718,
        b"allwinner,sun50i-h6" => 0x1728,
        b"allwinner,sun50i-h616" => 0x1823,
        b"allwinner,sun50i-a133" | b"allwinner,a133" | b"arm,sun50iw10p1" => 0x1855,
        b"allwinner,sun20i-d1" | b"allwinner,sun8i-t113s" => 0x1859,
        b"allwinner,sun55i-a523" => 0x1890,
        _ => return None,
    })
}

pub(crate) fn target_soc(dtb: &[u8]) -> Result<Option<u16>, String> {
    let Some(list) = root_compatible(dtb) else {
        return Ok(None);
    };
    let mut target = None;
    for id in list.split(|byte| *byte == 0).filter_map(soc_id) {
        if target.replace(id).is_some_and(|prior| prior != id) {
            return Err("conflicting SoC identifiers in firmware device tree".into());
        }
    }
    Ok(target)
}

// Read only root properties of a v17 flattened device tree. Never infer an
// identity from a filename, a child node (e.g. a compatible UART), or padding.
fn root_compatible(dtb: &[u8]) -> Option<&[u8]> {
    let word = |data: &[u8], at: usize| {
        Some(u32::from_be_bytes(data.get(at..)?.first_chunk::<4>().copied()?) as usize)
    };
    if word(dtb, 0)? != 0xd00d_feed || word(dtb, 20)? != 17 {
        return None;
    }
    let dtb = dtb.get(..word(dtb, 4)?)?;
    let start = word(dtb, 8)?;
    let names = word(dtb, 12)?;
    if start < 40 || !start.is_multiple_of(4) || start.checked_add(word(dtb, 36)?)? > names {
        return None;
    }
    let strings = dtb.get(names..)?.get(..word(dtb, 32)?)?;
    let tree = dtb.get(start..)?.get(..word(dtb, 36)?)?;
    if word(tree, 0)? != 1 || word(tree, 4)? != 0 {
        return None;
    }
    let mut cursor = 8;
    let mut compatible = None;
    loop {
        match word(tree, cursor)? {
            1 | 2 => return compatible, // first child or end of root
            4 => cursor += 4,           // FDT_NOP
            3 => {
                let len = word(tree, cursor + 4)?;
                let name = strings.get(word(tree, cursor + 8)?..)?;
                cursor += 12;
                let value = tree.get(cursor..)?.get(..len)?;
                if name.starts_with(b"compatible\0") {
                    if compatible.is_some() || !value.ends_with(&[0]) {
                        return None;
                    }
                    compatible = Some(value);
                }
                cursor += len.next_multiple_of(4);
            }
            _ => return None,
        }
    }
}

#[cfg(test)]
pub(crate) fn test_dtb(list: &[u8]) -> Vec<u8> {
    let mut tree = vec![0; 56];
    for n in [1u32, 0, 3, list.len() as u32, 0] {
        tree.extend(n.to_be_bytes());
    }
    tree.extend(list);
    tree.resize(tree.len().next_multiple_of(4), 0);
    tree.extend(2u32.to_be_bytes());
    tree.extend(9u32.to_be_bytes());
    let names = tree.len() as u32;
    tree.extend(b"compatible\0");
    for (ix, n) in [
        0xd00d_feed,
        tree.len() as u32,
        56,
        names,
        40,
        17,
        16,
        0,
        11,
        names - 56,
    ]
    .into_iter()
    .enumerate()
    {
        tree[ix * 4..][..4].copy_from_slice(&n.to_be_bytes());
    }
    tree
}

#[test]
fn only_root_soc_identifiers_count() {
    assert_eq!(
        target_soc(&test_dtb(b"allwinner,a133\0arm,sun50iw10p1\0")),
        Ok(Some(0x1855))
    );
    assert!(target_soc(&test_dtb(b"allwinner,a133\0allwinner,sun50i-h6\0")).is_err());
    let dtb = test_dtb(b"vendor,board\0allwinner,sun50i-a133\0");
    assert_eq!(target_soc(&dtb), Ok(Some(0x1855)));
    for prefix in 0..dtb.len() {
        assert_eq!(target_soc(&dtb[..prefix]), Ok(None));
    }
    let mut child = dtb;
    child[64..68].copy_from_slice(&1u32.to_be_bytes());
    assert_eq!(target_soc(&child), Ok(None));
    assert!(target_soc(&test_dtb(b"allwinner,sun50i-a133\0allwinner,sun50i-h6\0")).is_err());
    assert_eq!(target_soc(&test_dtb(b"board-a133\0")), Ok(None));
}
