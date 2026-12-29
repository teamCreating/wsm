//! Darwin ARM64 mach_msg_header_t and 4-byte-packed descriptor layout.
use super::*;

pub(super) fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
pub(super) fn put(bytes: &mut [u8], offset: usize, n: u32) {
    bytes[offset..offset + 4].copy_from_slice(&n.to_le_bytes())
}

pub(super) fn descriptors(bytes: &[u8]) -> Kr<Vec<usize>> {
    const BAD_TYPE: u32 = 0x1000000f;
    if !(24..=LIMIT).contains(&bytes.len()) || !bytes.len().is_multiple_of(4) {
        return Err(0x10000008);
    }
    if word(bytes, 0) & 0x80000000 == 0 {
        return Ok(vec![]);
    }
    if bytes.len() < 28 {
        return Err(0x10000008);
    }
    let mut off = 28;
    let mut ports = 0usize;
    let mut result = vec![];
    for _ in 0..word(bytes, 24) {
        let d = bytes.get(off..).ok_or(BAD_TYPE)?;
        if d.len() < 12 {
            return Err(BAD_TYPE);
        }
        result.push(off);
        off += match d[11] {
            0 => 12,
            2 if d.len() >= 16 && d[8] <= 1 && d[9] <= 1 => {
                // Bound the aggregate before allocating guest-controlled arrays.
                ports += word(d, 12) as usize;
                if ports > LIMIT / 4 {
                    return Err(0x1000000e);
                }
                16
            }
            1 | 3 if d.len() >= 16 && d[8] <= 1 && d[9] <= 1 => 16,
            _ => return Err(BAD_TYPE),
        };
    }
    Ok(result)
}

pub(super) fn open(packet: &Packet, offsets: &[usize]) -> Kr<Vec<SharedMapping>> {
    let mut names = packet.mappings.iter();
    let mut views = vec![];
    let mut ports = 0;
    for &off in offsets {
        if packet.bytes[off + 11] == 0 {
            continue;
        }
        let len = word(&packet.bytes, off + 12) as usize;
        if packet.bytes[off + 11] == 2 {
            ports += len;
        } else if len != 0 {
            let name = names.next().ok_or(SEND_INVALID_MEMORY)?;
            views.push(SharedMapping::open(name, len).map_err(|_| SEND_INVALID_MEMORY)?);
        }
    }
    if ports != packet.ports.len() || names.next().is_some() {
        return Err(SEND_INVALID_MEMORY);
    }
    Ok(views)
}

pub(super) fn copy_out(
    vm: &mut VmSpace,
    addr: u64,
    mut packet: Packet,
    trailer: Vec<u8>,
) -> Kr<()> {
    let offsets = descriptors(&packet.bytes)?;
    let mut views = open(&packet, &offsets)?.into_iter();
    let mut mapped = vec![];
    let mut ports = packet.ports.into_iter();
    let result = (|| {
        for off in offsets {
            if packet.bytes[off + 11] == 0 {
                continue;
            }
            let len = word(&packet.bytes, off + 12);
            if packet.bytes[off+11] == 2 {
                let base = if len == 0 {
                    0
                } else {
                    let bytes: Vec<u8> = ports.by_ref().take(len as usize).flat_map(u32::to_le_bytes).collect();
                    let base = vm.map_anon_aligned(0, bytes.len() as u64, 0, 3, 3, false).map_err(|_| RCV_INVALID_DATA)?;
                    mapped.push((base, len * 4));
                    if !vm.guest_write_bytes(base, &bytes) {
                        return Err(RCV_INVALID_DATA);
                    }
                    base
                };
                packet.bytes[off..off+8].copy_from_slice(&base.to_le_bytes());
                packet.bytes[off+8] = 1;
            } else if len != 0 {
                let view = views.next().ok_or(RCV_INVALID_DATA)?;
                let base = vm
                    .import_shared(Arc::new(view))
                    .map_err(|_| RCV_INVALID_DATA)?;
                mapped.push((base, len));
                packet.bytes[off..off + 8].copy_from_slice(&base.to_le_bytes());
                packet.bytes[off + 8] = 1;
            }
        }
        packet.bytes.extend(trailer);
        vm.guest_write_bytes(addr, &packet.bytes)
            .then_some(())
            .ok_or(RCV_INVALID_DATA)
    })();
    if result.is_err() {
        for (base, len) in mapped {
            vm.unmap(base, len as u64)
        }
    }
    result
}
