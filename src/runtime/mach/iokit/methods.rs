//! LP64 io_connect_method and IOSurface user-client records.
use super::*;
use crate::surface::{BGRA, Plane, Surface, SurfaceDesc};
use plist::Dictionary;
use std::time::{Duration, Instant};

const TIMED_OUT: u32 = 49;

pub(super) struct PendingSwap {
    token: u32,
    waiting: Option<(u64, Instant)>,
}

impl PendingSwap {
    // Keep the deadline across SVC retries. The only thread capable of
    // copying pixels back and retiring the writer can be a guest sibling.
    fn wait(&mut self, thread: u64) -> Result<Reply, u32> {
        let (_, start) = self.waiting.get_or_insert_with(|| (thread, Instant::now()));
        if start.elapsed() >= Duration::from_secs(1) {
            return Err(TIMED_OUT);
        }
        Ok(Reply::WaitForGpu)
    }
}

fn prop(d: &Dictionary, key: &str, default: u32) -> Result<u32, u32> {
    match d.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_unsigned_integer()
            .and_then(|n| n.try_into().ok())
            .ok_or(BAD),
    }
}
fn layout(properties: &Dictionary) -> Result<SurfaceDesc, u32> {
    let format = prop(properties, "IOSurfacePixelFormat", BGRA)?;
    let mut planes = Vec::new();
    let list = properties
        .get("IOSurfacePlaneInfo")
        .map(|v| v.as_array().ok_or(BAD))
        .transpose()?;
    let count = list.map_or(1, Vec::len);
    if !(1..=8).contains(&count) {
        return Err(BAD);
    }
    let mut end = 0u32;
    for i in 0..count {
        let (prefix, d) = if let Some(arr) = list {
            ("IOSurfacePlane", arr[i].as_dictionary().ok_or(BAD)?)
        } else {
            ("IOSurface", properties)
        };
        let get = |k: &str, def: u32| prop(d, &format!("{prefix}{k}"), def);
        let width = get("Width", 0)?;
        let height = get("Height", 0)?;
        let bytes_per_element = get("BytesPerElement", if i == 0 { 4 } else { 1 })?;
        let min = width.checked_mul(bytes_per_element).ok_or(BAD)?;
        let stride = get("BytesPerRow", min.checked_next_multiple_of(64).ok_or(BAD)?)?;
        let offset = get("Offset", end.checked_next_multiple_of(64).ok_or(BAD)?)?;
        end = offset
            .checked_add(stride.checked_mul(height).ok_or(BAD)?)
            .ok_or(BAD)?;
        if width > 16384 || height > 16384 || bytes_per_element > 16 || stride > 262144 {
            return Err(BAD);
        }
        planes.push(Plane {
            width,
            height,
            bytes_per_element,
            stride,
            offset,
        });
    }
    let alloc_size = Some(prop(properties, "IOSurfaceAllocSize", end)?);
    let desc = SurfaceDesc {
        format,
        planes,
        alloc_size,
    };
    desc.allocation_size().ok_or(BAD)?;
    Ok(desc)
}
fn put32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_le_bytes());
}

impl DarwinProcess {
    fn map_surface(&mut self, s: Surface, cap: usize) -> Result<Vec<u8>, u32> {
        let id = s.id;
        let n = s.desc.planes.len();
        let mut out = vec![0; 0x88 + n * 0x98];
        if out.len() > cap {
            return Err(BAD);
        }
        let size = s.mapping.len() as u64;
        let l = match self.iokit.surfaces.entry(id) {
            std::collections::btree_map::Entry::Occupied(o) => {
                let l = o.into_mut();
                l.refs = l.refs.checked_add(1).ok_or(BAD)?;
                l
            }
            std::collections::btree_map::Entry::Vacant(v) => {
                let base = self.vm.import_shared(s.mapping).map_err(|_| BAD)?;
                let state = self.vm.import_shared(s.state).map_err(|_| {
                    self.vm.unmap(base, size);
                    BAD
                })?;
                v.insert(Local {
                    base,
                    state,
                    refs: 1,
                    size,
                })
            }
        };
        let p = s.desc.planes[0];
        for (pos, val) in [
            (0, l.base),
            (8, l.state),
            (16, l.state + 0x2000),
            (0x20, size),
            (0x78, 0x100001000 + id as u64),
        ] {
            put64(&mut out, pos, val)
        }
        for (pos, val) in [
            (0x18, id),
            (0x28, p.width),
            (0x30, p.height),
            (0x38, p.stride),
            (0x40, p.offset),
            (0x48, s.desc.format),
            (0x60, 0x01010000 | p.bytes_per_element),
        ] {
            put32(&mut out, pos, val)
        }
        if n > 1 {
            put32(&mut out, 0x58, n as u32);
            for (idx, p) in s.desc.planes.iter().enumerate() {
                let off = 0x88 + idx * 0x98;
                for (pos, val) in [
                    (0, p.width),
                    (8, p.height),
                    (0x18, p.offset),
                    (0x20, p.stride),
                    (0x28, p.stride * p.height),
                    (0x30, 0x01010000 | p.bytes_per_element),
                ] {
                    put32(&mut out, off + pos, val)
                }
            }
        }
        Ok(out)
    }

    pub(in crate::runtime) fn io_trap(&mut self) -> Result<u32, u32> {
        let x = self.ctx.x;
        let name = x[0] as u32;
        if !matches!(
            self.iokit.objects.get(&name),
            Some(Object::Connection(3, _))
        ) || self.ipc.refs(name, 0).unwrap_or_default() == 0
        {
            return Err(BAD);
        }
        let id = x[2] as u32;
        if self.iokit.accelerator.writing(id) && matches!(x[1], 2 | 3) {
            if x[1] == 3 || x[3] & 2 != 0 {
                return Err(0xe00002d5); // kIOReturnBusy
            }
            // The guest's completion thread copies its texture back and
            // retires the write. Give it the CPU before retrying this lock.
            self.yield_wait();
            return Ok(0);
        }
        let local = self.iokit.surfaces.get_mut(&id).ok_or(NOT_FOUND)?;
        match x[1] {
            0 | 1 => self.ipc.surface_use_count(id, x[1] == 0)?,
            2 | 3 => {
                let seed = if x[1] == 2 {
                    self.ipc
                        .lock_surface_seed(id, if x[3] & 2 != 0 { 0 } else { 1000 })?
                } else {
                    self.ipc.unlock_surface_seed(id, x[3] & 1 == 0)?
                };
                if x[4] != 0 && !self.vm.write_u32(x[4], seed) {
                    if x[1] == 2 {
                        let _ = self.ipc.unlock_surface_seed(id, false);
                    }
                    return Err(BAD);
                }
            }
            4 => {}
            9 => surface_ops::remove_bulk(&mut self.vm, local.state, x[3])?,
            5 => {
                self.ipc.release_surface(id)?;
                local.refs -= 1;
                if local.refs == 0 {
                    self.vm.unmap(local.base, local.size);
                    self.vm.unmap(local.state, 0x4000);
                    self.iokit.surfaces.remove(&id);
                }
            }
            _ => return Err(UNSUPPORTED),
        }
        Ok(0)
    }

    pub(super) fn io_method(
        &mut self,
        connection: u32,
        node: usize,
        kind: u32,
        mut r: Reader<'_>,
    ) -> Result<Reply, u32> {
        let selector = r.u32()?;
        let count = r.u32()?;
        if count > 16 {
            return Err(BAD);
        }
        let input = (0..count).map(|_| r.u64()).collect::<Result<Vec<_>, _>>()?;
        let scalar = || input.first().copied().ok_or(BAD).map(|v| v as u32);
        let mut data = r.blob()?;
        let (ptr, len) = (r.u64()?, r.u64()?);
        let (inline, n) = (r.u32()? as usize, r.u32()? as usize);
        let (dest, limit) = (r.u64()?, r.u64()? as usize);
        if len > 262144
            || inline > 4096
            || n > 16
            || limit > 262144
            || (limit != 0 && (dest == 0 || inline != 0))
        {
            return Err(BAD);
        }
        let mut extra = vec![0; len as usize];
        if len > 0 {
            if !data.is_empty() || !self.vm.guest_read_bytes(ptr, &mut extra) {
                return Err(BAD);
            }
            data = &extra;
        }
        let cap = inline.max(limit);
        if (node, kind, selector, count, n, cap) == (7, 0x52474658, 0x107, 1, 1, 0)
            && data.is_empty()
            && self.iokit.accelerator.wait_pending(connection, input[0])
        {
            self.remember_gpu_wait(connection, input[0]);
            return Ok(Reply::WaitForGpu);
        }
        let mut values = vec![0u64; n];
        let mut bytes = Vec::new();
        if self.trace_exec {
            if kind == 0x52474658 && selector == 0x105 && data.len() >= 24 {
                eprintln!(
                    "[wsm] RGFX command={:#x} size={}",
                    word(data, 0),
                    data.len()
                );
            }
            eprintln!(
                "[wsm] IOConnect pid={} class={} type={kind:#x} selector={selector:#x} in={count}/{} out={n}/{cap}",
                self.ipc.pid(),
                NODES[node],
                data.len()
            )
        }
        match (node, selector) {
            (KEY_STORE, 0) if count == 0 && n == 0 && cap == 0 && data.is_empty() => {}
            (KEY_STORE, 0x54) if n == 0 && data.is_empty() => {
                let [0x1a, 0, address, 10] = input.as_slice() else {
                    return Err(UNSUPPORTED);
                };
                let mut request = [0; 10];
                if !self.vm.guest_read_bytes(*address, &mut request)
                    || request != *b"\x30\x08\x04\x00\x04\x00\x04\x00\x04\x00"
                {
                    return Err(BAD);
                }
                // aks_fv_sidp_status: WSM has no hardware-provisioned SIDP state.
                // Both the transport and status use SEQUENCE { OCTET STRING }.
                bytes.extend_from_slice(b"\x30\x1b\x04\x19\x30\x17\x04\x15");
                bytes.resize(8 + 21, 0);
            }
            (KEY_STORE, 7) if count == 1 && n == 1 && cap == 0 && data.is_empty() => {
                // aks_get_lock_state: virtual keybag with no device passcode,
                // unlocked since boot. This is independent of login passwords.
                values[0] = 2 | 4;
            }
            (KEY_STORE, 17 | 35) if count == 1 && n == 0 && data.is_empty() => {
                // DER dictionary: sls = 3 (device passcode disabled).
                bytes.extend_from_slice(b"\x31\x0a\x30\x08\x0c\x03sls\x02\x01\x03");
                if cap < bytes.len() {
                    return Err(0xe00002db);
                }
            }
            // APFSVolumeListUUIDsOfUnlockRecords first requests the count,
            // then the UUIDs for the same zero-based volume slot. Model the
            // host-mounted Data directory as one virtual APFS disk user.
            // An empty list would start first-user SEP enrollment on 26C62.
            // Data is unencrypted. No user key, unlock or verification
            // operation is provided here; login is handled by opendirectoryd.
            (DATA_CONTAINER, 0x37)
                if kind == 0 && count == 0 && n == 0 && cap == 8 && data == [0; 4] =>
            {
                bytes.extend(1u64.to_le_bytes());
            }
            (DATA_CONTAINER, 0x0e)
                if kind == 0
                    && count == 0
                    && n == 0
                    && cap == 24
                    && data == [0, 0, 0, 0, 1, 0, 0, 0] =>
            {
                bytes.extend(1u64.to_le_bytes());
                bytes.extend(data_volume_uuid(&self.vfs.data_dir));
            }
            (APFS_CONTAINER, 0) if kind == 0 && count == 0 && n == 0 && cap == 4 => {
                // APFSVolumeCreate supplies a UUID, optional reserve/quota,
                // requested slot (-1 for automatic), flags, role and C name.
                if data.len() != 504
                    || data[16..32] != [0; 16]
                    || word(data, 48) != u32::MAX
                    || word(data, 52) & !4 != 0
                    || data[496..] != [0; 8]
                {
                    return Err(UNSUPPORTED);
                }
                let name = std::ffi::CStr::from_bytes_until_nul(&data[56..312])
                    .map_err(|_| BAD)?
                    .to_str()
                    .map_err(|_| BAD)?;
                let slot = self
                    .ipc
                    .create_apfs_volume(crate::ipc::disk::Volume {
                        uuid: data[..16].try_into().unwrap(),
                        name: name.to_owned(),
                    })
                    .map_err(|e| match e {
                        16 => 0xe00002d5u32,
                        28 => 0xe00002dbu32,
                        _ => BAD,
                    })?;
                bytes.extend(slot.to_le_bytes());
            }
            (DISK_DEVICE, 0) if kind == 0 && count == 0 && n == 0 && cap == 0 => {
                if data.len() != 1088
                    || word(data, 0) != 11
                    || u64::from_le_bytes(data[16..24].try_into().unwrap())
                        != u64::from(crate::ipc::disk::CAPACITY)
                    || !(0..=2).all(|i| self.iokit.disk_queues.contains_key(&(connection, i)))
                {
                    return Err(UNSUPPORTED);
                }
                self.ipc.publish_disk().map_err(|_| BAD)?;
            }
            (DISK_DEVICE, 2)
                if kind == 0
                    && count == 1
                    && n == 1
                    && cap == 0
                    && data.is_empty()
                    && (1..=128).contains(&input[0]) =>
            {
                values[0] = input[0].min(2);
            }
            (DISK_IMAGES, 0) if kind == 0 && count == 0 && n == 0 && cap == 12 => {
                if data.len() != 2112
                    || word(data, 0) != 11
                    || word(data, 16) != 512
                    || u64::from_le_bytes(data[8..16].try_into().unwrap())
                        != u64::from(crate::ipc::disk::CAPACITY / 512)
                    || !data[64..].starts_with(b"ram://512m\0")
                {
                    return Err(UNSUPPORTED);
                }
                let unit = self
                    .ipc
                    .attach_disk(data[40..56].try_into().unwrap())
                    .map_err(|e| if e == 16 { 0xe00002d5u32 } else { BAD })?;
                bytes.extend((0x1_0000_0000u64 + DISK_DEVICE as u64).to_le_bytes());
                bytes.extend(unit.to_le_bytes());
            }
            (TIME_SYNC, 0) if kind == 42 && data.is_empty() && cap == 0 => {
                match input.as_slice() {
                    &[0, pid] if n == 1 => {
                        let pid = u32::try_from(pid).map_err(|_| BAD)?;
                        self.ipc.image(pid).ok_or(NOT_FOUND)?;
                        self.iokit.clock_clients.entry(connection).or_default().insert(pid);
                        values[0] = u64::from(pid);
                    }
                    &[1, pid] if n == 0 => {
                        let pid = u32::try_from(pid).map_err(|_| BAD)?;
                        if !self.iokit.clock_clients.get_mut(&connection).is_some_and(|s| s.remove(&pid)) {
                            return Err(NOT_FOUND);
                        }
                    }
                    _ => return Err(UNSUPPORTED),
                }
            }
            (3, 0 | 4 | 34) => {
                let surface = match selector {
                    0 => {
                        let desc = layout(&codec::dictionary(data)?)?;
                        if desc.format != BGRA || self.trace_exec {
                            eprintln!(
                                "[wsm] IOSurface format={:#010x} planes={:?}",
                                desc.format, desc.planes
                            )
                        }
                        self.ipc.create_surface(desc)?
                    }
                    4 => self.ipc.lookup_surface(scalar()?)?,
                    _ => self.ipc.lookup_surface_port(scalar()?)?,
                };
                let id = surface.id;
                bytes = self.map_surface(surface, cap).inspect_err(|_| {
                    let _ = self.ipc.release_surface(id);
                })?;
            }
            (3, 35) if n > 0 => values[0] = self.ipc.surface_port(scalar()?)?.into(),
            // IOSurfaceClientSetImageOriginAndExtents passes seven u32s:
            // surface ID, image origin, size and hotspot in surface pixels.
            (3, 0x2e) => {
                if count != 0 || data.len() != 28 || n != 0 || cap != 0 {
                    return Err(BAD);
                }
                let id = word(data, 0);
                if !self.iokit.surfaces.contains_key(&id) {
                    return Err(NOT_FOUND);
                }
                let image = [4, 8, 12, 16, 20, 24].map(|at| word(data, at));
                self.ipc.set_surface_image(id, image).map_err(|_| BAD)?;
            }
            (3, 13) => {
                bytes.resize(40, 0);
                for (pos, val) in [(0, 63), (4, 63), (8, 262144), (16, 16384), (24, 16384)] {
                    put32(&mut bytes, pos, val)
                }
                bytes[0x22] = 1;
            }
            (3, _) => {
                bytes = surface_ops::method(
                    &mut self.vm,
                    &self.iokit.surfaces,
                    selector,
                    &input,
                    data,
                    &mut values,
                    cap,
                )?;
            }
            (4, 4) if n > 0 => {
                self.iokit.next_swap = self.iokit.next_swap.checked_add(1).ok_or(BAD)?;
                let token = self.iokit.next_swap;
                self.iokit.pending_swaps.insert(
                    connection,
                    PendingSwap {
                        token,
                        waiting: None,
                    },
                );
                values[0] = token.into();
            }
            (4, 5) if data.len() >= 0xac => {
                // macOS 27.3 expanded the timestamp section preceding the
                // token, surface array, rectangles, layer mask and event ports.
                let data = if data.len() >= 0x830 {
                    &data[0x40..]
                } else {
                    data
                };
                let swap = word(data, 0x98);
                let thread = self.thread_id();
                let pending = self.iokit.pending_swaps.get_mut(&connection).ok_or(BAD)?;
                if pending.token != swap
                    || pending.waiting.is_some_and(|(owner, _)| owner != thread)
                {
                    return Err(BAD);
                }
                // A nonzero Metal event port requires the shared-event driver.
                // Do not scan out an unfinished image or acknowledge an unsignalled fence.
                if data.len() >= 0x2d0 && data[0x2a8..0x2d0].iter().any(|&b| b != 0) {
                    return Err(UNSUPPORTED);
                }
                let mask = if data.len() >= 0x150 {
                    word(data, 0x14c)
                } else {
                    0
                };
                let desktop = word(data, 0x9c);
                let cursor = word(data, 0xa0);
                let present_desktop = mask != 2 && desktop != 0;
                let cursor_update = if mask & 2 != 0 {
                    let dst = [0x11c, 0x120, 0x124, 0x128].map(|at| word(data, at) as i32);
                    let visible = dst[2] > 0 && dst[3] > 0;
                    Some((if visible { cursor } else { 0 }, Some(dst)))
                } else {
                    (cursor != 0 && data.len() < 0x150).then_some((cursor, None))
                };
                // Check both local writers before publishing either plane.
                // A completion notification alone does not retire the write.
                if present_desktop && self.iokit.accelerator.writing(desktop)
                    || cursor_update
                        .is_some_and(|(id, _)| id != 0 && self.iokit.accelerator.writing(id))
                {
                    return pending.wait(thread);
                }
                if present_desktop {
                    match self.ipc.present(desktop) {
                        Err(TIMED_OUT) => return pending.wait(thread),
                        result => result?,
                    }
                }
                if let Some((id, dst)) = cursor_update {
                    match self.ipc.present_cursor(id, dst) {
                        Err(TIMED_OUT) if !present_desktop => return pending.wait(thread),
                        // Never replay an already published desktop or mark
                        // a partially failed two-plane swap as complete.
                        Err(e) => {
                            self.iokit.pending_swaps.remove(&connection);
                            return Err(e);
                        }
                        Ok(()) => {}
                    }
                }
                if self.trace_exec {
                    eprintln!(
                        "[wsm] SwapEnd token={swap} layers={mask:#x} desktop={desktop} cursor={cursor}"
                    );
                    if let Some((_, Some(dst))) = cursor_update {
                        eprintln!("[wsm] SwapEnd token={swap} cursor destination={dst:?}");
                    }
                }
                self.iokit.pending_swaps.remove(&connection);
                let history = self.iokit.completed_swaps.entry(connection).or_default();
                if history.len() >= 256 {
                    history.pop_front();
                }
                history.push_back(swap);
            }
            // IOMobileFramebufferSwapCancel passes one zero-extended token.
            // Cancelling a waiting swap also invalidates its next SVC retry.
            (4, 0x34) if count == 1 && n == 0 && data.is_empty() && cap == 0 => {
                let pending = self.iokit.pending_swaps.get(&connection).ok_or(BAD)?;
                if u64::from(pending.token) != input[0] {
                    return Err(BAD);
                }
                self.iokit.pending_swaps.remove(&connection);
            }
            (4, 6) if count == 3 && n == 0 && data.is_empty() && cap == 0 => {
                // SwapWait and SwapWaitWithTimeout pass a token, flags and
                // a timeout. The synchronous presenter has already waited
                // for its fence and copied both planes before publication.
                let token = u32::try_from(input[0]).map_err(|_| BAD)?;
                if !self
                    .iokit
                    .completed_swaps
                    .get(&connection)
                    .is_some_and(|h| h.contains(&token))
                {
                    if self.trace_exec {
                        eprintln!(
                            "[wsm] SwapWait unknown token={token} flags={} timeout={}",
                            input[1], input[2]
                        );
                    }
                    return Err(BAD);
                }
            }
            (4, 8) if n >= 2 => {
                let (width, height) = self.ipc.display_mode()?.pixels();
                values[..2].copy_from_slice(&[width.into(), height.into()]);
            }
            (4, 12) if count == 1 && n == 0 => {
                self.iokit.panel_on = input[0] != 0;
            }
            (4, 18) if n > 0 => values[0] = 1,
            (4, 25) if n > 0 => values[0] = self.iokit.panel_on.into(),
            // No hardware frame-timing data queues on this virtual panel.
            (4, 74) if input == [0] && n == 2 && cap == 64 => bytes.resize(64, 0),
            (4, 28) if n > 0 => values[0] = self.ipc.display_mode()?.ppi().into(),
            (4, 29) if cap >= 8 => {
                let [width, height] = self.ipc.display_mode()?.inches();
                for inches in [height, width] {
                    bytes.extend(inches.to_le_bytes());
                }
            }
            (7, _) if kind == 0x52474658 => {
                bytes = self.iokit.accelerator.method(
                    &mut self.vm,
                    &mut self.ipc,
                    &self.iokit.surfaces,
                    connection,
                    selector,
                    &input,
                    data,
                    &mut values,
                    cap,
                )?;
            }
            (5, 0) if kind == 0 && input == [4] => {
                self.ipc.hid_globals(connection, None)?;
            }
            (5, 1) if kind == 0 && input.len() == 1 => {
                self.ipc.hid_globals(connection, Some(input[0] != 0))?;
            }
            (5, 4) if kind == 0 && count == 0 && data.len() == 28 && n == 0 && cap == 0 => {
                // IOHIDSystem::SetFixedMouseLocData packs two timestamps,
                // signed 24.8 desktop coordinates and a PID.
                self.ipc.hid_set_mouse_location(
                    connection,
                    word(data, 16) as i32,
                    word(data, 20) as i32,
                )?;
            }
            (1 | 2, 0 | 1)
                if kind == 0x65737563 && count == 1 && n == 0 && cap == 0 && data.is_empty() =>
            {
                self.ipc.hid_open(connection, node == 2, selector == 0)?;
            }
            (7, 2) if kind == 5 && cap == 536 && count == 0 && n == 0 && data.is_empty() => {
                bytes.resize(536, 0)
            }
            (7, 0) if kind == 5 && cap == 64 && count == 0 && n == 0 && data.is_empty() => {
                bytes.resize(64, 0);
                put64(&mut bytes, 32, 1 << 30);
            }
            _ => return Err(UNSUPPORTED),
        }
        if bytes.len() > cap {
            return Err(BAD);
        }
        let mut out = Vec::new();
        let mut written = 0u64;
        if limit != 0 {
            if !self.vm.guest_write_bytes(dest, &bytes) {
                return Err(BAD);
            }
            written = bytes.len() as u64;
            bytes.clear();
        }
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend(bytes);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend((n as u32).to_le_bytes());
        out.extend(values.into_iter().flat_map(u64::to_le_bytes));
        out.extend(written.to_le_bytes());
        Ok(Reply::Data(out))
    }
}
