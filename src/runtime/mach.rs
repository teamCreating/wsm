//! ARM64 Mach traps and MIG request/reply layouts. The fast traps and the
//! corresponding MIG routines always operate on the same session objects.
use super::*;
use crate::vm::VmRegion;
mod iokit;
pub(super) use iokit::IoKit;

const MACH_NOTIFY_SEND_POSSIBLE: u32 = 66;
const MACH_NOTIFY_PORT_DESTROYED: u32 = 69;
const MACH_NOTIFY_NO_SENDERS: u32 = 70;
const MACH_NOTIFY_DEAD_NAME: u32 = 72;
const MACH_SEND_INVALID_DEST: u32 = 0x1000_0003;
const MACH_SEND_INVALID_RIGHT: u32 = 0x1000_000a;
const MACH_PORT_RECEIVE_STATUS: u32 = 2;
const MACH_PORT_LIMITS_INFO: u32 = 1;
const MACH_PORT_IMPORTANCE_RECEIVER: u32 = 5;
const MACH_PORT_DENAP_RECEIVER: u32 = 6;
const MAP_MEM_USE_DATA_ADDR: u32 = 0x100000;
const VM_FLAGS_RETURN_DATA_ADDR: u32 = 0x100000;
const MAP_MEM_VM_SHARE: u32 = 0x400000;
const MAP_MEM_VM_COPY: u32 = 0x200000;
const MAP_MEM_NAMED_CREATE: u32 = 0x20000;
const MAP_MEM_PURGABLE: u32 = 0x40000;
const VM_PROT_IS_MASK: u32 = 0x40;
const VM_REGION_BASIC_INFO_64: u32 = 9;
const VM_REGION_BASIC_INFO: u32 = 10;
const VM_REGION_BASIC_INFO_COUNT_64: u32 = 9;
const VM_INHERIT_DEFAULT: u32 = 1;
const VM_REGION_SUBMAP_SHORT: usize = 12;
const VM_REGION_SUBMAP_V0: usize = 16;
const VM_REGION_SUBMAP_V1: usize = 17;
const VM_REGION_SUBMAP_V2: usize = 19;

fn word(buf: &[u8], n: usize) -> u32 {
    u32::from_le_bytes(buf[n..n + 4].try_into().unwrap())
}

fn wide(buf: &[u8], n: usize) -> u64 {
    u64::from_le_bytes(buf[n..n + 8].try_into().unwrap())
}

impl DarwinProcess {
    fn port_attributes(&mut self, name: u32, flavor: u32, capacity: u32) -> Result<Vec<u32>, u32> {
        let status = self.ipc.status(name)?;
        match flavor {
            MACH_PORT_RECEIVE_STATUS if capacity >= 10 => Ok(status.to_vec()),
            MACH_PORT_LIMITS_INFO if capacity >= 1 => Ok(vec![status[3]]),
            _ => Err(KERN_INVALID_ARGUMENT as u32),
        }
    }

    fn new_port(
        &mut self,
        right: u32,
        flags: u32,
        limit: u32,
        context: u64,
        ptr: u64,
        service: Option<u32>,
    ) -> Result<u32, u32> {
        let port = if right == 1 {
            self.ipc.construct(flags, limit, context, service)?
        } else {
            self.ipc.allocate(right)?
        };
        if !self.vm.write_u32(ptr, port) {
            self.ipc.destroy(port);
            return Ok(KERN_INVALID_ADDRESS as u32);
        }
        Ok(0)
    }

    pub(super) fn port_trap(&mut self, trap: i32) -> Result<u32, u32> {
        let x = self.ctx.x;
        let name = x[1] as u32;
        let arg = x[2] as u32;
        let invalid_addr = KERN_INVALID_ADDRESS as u32;
        if trap == -70 {
            // host_create_mach_voucher still has no voucher payload.
            return self.new_port(1, 0x10, 0, 0, x[3], None);
        }
        if x[0] as u32 != MACH_PORT_TASK_SELF || self.ipc.refs(MACH_PORT_TASK_SELF, 0)? == 0 {
            return Err(KERN_INVALID_ARGUMENT as u32);
        }
        match trap {
            -16 => self.new_port(name, 0, 0, 0, x[2], None),
            -18 => Ok(self.ipc.deallocate(name)),
            -19 => Ok(self.ipc.modify(name, arg, x[3] as i32)),
            -20 | -22 | -23 => Ok(self.ipc.member(name, arg, trap)),
            -21 => Ok(self.ipc.insert(name, arg, x[3] as u32)),
            -24 => {
                let mut opts = [0u8; 8];
                if !self.vm.guest_read_bytes(x[1], &mut opts) {
                    return Err(invalid_addr);
                }
                let flags = word(&opts, 0);
                // MPO_CONNECTION_PORT carries a service send right at +8.
                let service = if flags & 0x1dc00 == 0x800 {
                    let name = self.vm.read_u32(x[1] + 8).ok_or(invalid_addr)?;
                    (name != u32::MAX - 1).then_some(name) // MPO_ANONYMOUS_SERVICE
                } else {
                    None
                };
                self.new_port(1, flags, word(&opts, 4), x[2], x[3], service)
            }
            -25 => self.ipc.destruct(name, arg as i32),
            -40 => {
                let mut capacity = [0; 4];
                if !self.vm.guest_read_bytes(x[4], &mut capacity) {
                    return Err(invalid_addr);
                }
                let status = self.port_attributes(name, arg, u32::from_le_bytes(capacity))?;
                let data: Vec<_> = status.iter().flat_map(|v| v.to_le_bytes()).collect();
                if !self.vm.guest_write_bytes(x[3], &data)
                    || !self.vm.write_u32(x[4], status.len() as u32)
                {
                    return Err(invalid_addr);
                }
                Ok(0)
            }
            -41 => Ok(self.ipc.guard_port(name, x[2], x[3] as u32 != 0)),
            -42 => Ok(self.ipc.unguard_port(name, x[2])),
            -76 => {
                let kind = self.ipc.port_type(name)?;
                self.vm
                    .write_u32(x[2], kind)
                    .then_some(0)
                    .ok_or(invalid_addr)
            }
            -77 => {
                let previous =
                    self.request_notification(name, arg, x[3] as u32, x[4] as u32, x[5] as u32)?;
                self.vm
                    .write_u32(x[6], previous)
                    .then_some(0)
                    .ok_or(invalid_addr)
            }
            _ => Err(KERN_INVALID_ARGUMENT as u32),
        }
    }

    fn request_notification(
        &mut self,
        name: u32,
        id: u32,
        sync: u32,
        notify: u32,
        disposition: u32,
    ) -> Result<u32, u32> {
        match id {
            MACH_NOTIFY_SEND_POSSIBLE => {
                self.ipc
                    .notify_send_possible(name, notify, disposition, sync != 0)
            }
            MACH_NOTIFY_PORT_DESTROYED => {
                self.ipc
                    .notify_port_destroyed(name, notify, disposition, sync)
            }
            MACH_NOTIFY_NO_SENDERS => self.ipc.notify_no_senders(name, notify, disposition, sync),
            MACH_NOTIFY_DEAD_NAME => {
                self.ipc
                    .notify_dead_name(name, notify, disposition, sync != 0)
            }
            _ => Err(KERN_INVALID_ARGUMENT as u32),
        }
    }

    pub(super) fn message_trap(&mut self, trap: i32) -> u32 {
        let x = self.ctx.x;
        let data = x[0];
        let (options, send_size, recv_size, recv_name, timeout) = if trap == -47 {
            (
                x[1],
                (x[2] >> 32) as u32,
                x[6] as u32,
                (x[5] >> 32) as u32,
                x[7] as u32,
            )
        } else {
            (
                x[1] & 0xffff_ffff,
                x[2] as u32,
                x[3] as u32,
                x[4] as u32,
                x[5] as u32,
            )
        };
        let (send, send_size, recv, recv_size) = if options & MACH64_MSG_VECTOR != 0 {
            // The first mach_msg_vector_t contains the message and optional
            // receive buffer. A zero receive address reuses msgv_data.
            let mut v = [0; 24];
            if !self.vm.guest_read_bytes(data, &mut v) {
                return MACH_SEND_INVALID_DATA as u32;
            }
            let send = wide(&v, 0);
            let recv = wide(&v, 8);
            (
                send,
                word(&v, 16),
                if recv != 0 { recv } else { send },
                word(&v, 20),
            )
        } else {
            (
                data,
                send_size,
                if trap == -32 && x[7] != 0 { x[7] } else { data },
                recv_size,
            )
        };
        // A user message may have the very same ID as a kernel RPC. Only
        // dispatch requests addressed to a live kernel send right here.
        let mut send_source = None;
        if options & 1 != 0 && send_size >= 24 {
            let mut header = [0; 24];
            if !self.vm.guest_read_bytes(send, &mut header) {
                return MACH_SEND_INVALID_DATA as u32;
            }
            let port = word(&header, 8);
            send_source = Some(crate::ipc::WaitSource::Send {
                name: port,
                disposition: header[0],
            });
            let id = word(&header, 20);
            if matches!(
                port,
                MACH_PORT_TASK_SELF
                    | MACH_PORT_THREAD_SELF
                    | MACH_PORT_HOST_SELF
                    | MACH_PORT_CLOCK_REALTIME
                    | MACH_PORT_CLOCK_CALENDAR
            ) || self.iokit.contains(port)
                || (matches!(id, 3605 | 3606 | 3612..=3614 | 3616..=3618) && self.thread_priority(port).is_some())
                || (matches!(id, 3405 | 4811) && self.ipc.task_pid(port).is_ok())
                || (id == 3458 && self.ipc.identity_pid(port).is_ok())
                || (matches!(id, 617200..=617206) && self.ipc.is_semaphore(port))
            {
                if self.ipc.refs(port, 0).unwrap_or(0) == 0 {
                    return MACH_SEND_INVALID_DEST;
                }
                if !matches!(header[0], 17 | 19) {
                    return MACH_SEND_INVALID_RIGHT;
                }
                return self.dispatch_mig_rpc(send, send_size, recv, recv_size, options) as u32;
            }
        }
        // Bound blocking calls while a sibling can still generate the message
        // or make room on the destination port. A completed send must never
        // be replayed after a receive timeout.
        let poll = self.has_pending_threads() || self.mach_wait_pending();
        let result = self.ipc.mach_msg(
            &mut self.vm,
            send,
            send_size,
            recv,
            recv_size,
            recv_name,
            if poll { options | 0x110 } else { options },
            if poll { 0 } else { timeout },
        );
        if self.trace_syscalls {
            eprintln!(
                "[wsm] msg pid={} opts={options:x} id={:x} dest={:x} recv={recv_name:x} size={send_size}/{recv_size} -> {result:x}",
                self.ipc.pid(),
                x[4] >> 32,
                x[3] as u32
            );
        }
        if poll {
            let timeout_flag = match result {
                0x10000004 => 0x10,
                0x10004003 => 0x100,
                _ => 0,
            };
            let deadline = (options & timeout_flag != 0)
                .then(|| std::time::Duration::from_millis(timeout as u64));
            if timeout_flag != 0 && self.poll_mach_wait(deadline) {
                if timeout_flag == 0x100 {
                    self.ctx.x[1] &= !1;
                    self.retry_on_source(crate::ipc::WaitSource::Receive(recv_name), deadline);
                } else if let Some(source) = send_source {
                    self.retry_on_source(source, deadline);
                } else {
                    self.yield_wait();
                }
                return 0;
            }
        }
        result
    }
}

// Mach MIG uses 4-byte packing even when addresses and offsets are 64-bit.
// Every accepted request must include all fields used by its handler.
fn request_size(id: u32, send_size: u32) -> usize {
    match id {
        3458 => 36,
        206 | 415 | 3201 | 3204..=3206 | 3228 | 3409 | 3614 => 36,
        200 | 3207 | 3212 | 3215 | 3226 | 3227 | 3240 | 3405 | 3418 | 3419 | 3612 | 617203..=617205 => 40,
        3208 | 3217 | 3229 | 3618 => 44,
        // thread_policy_set carries a variable inline policy array: 1 word
        // for extended/precedence policy (44B), 4 words for time constraint (56B).
        3617 if send_size == 44 => 44,
        3617 if send_size == 56 => 56,
        3617 => 44,
        // mach_port_set_attributes carries a variable array. A receiver
        // option has zero words, whereas a queue limit has one.
        3218 if send_size == 44 => 44,
        3218 | 3616 | 3802 | 4801 | 4804 | 4815 | 4816 => 48,
        3410 | 3214 | 3242 | 3801 | 4800 => 52,
        3803 | 4802 | 617206 => 56,
        3213 | 3613 => 60,
        3403 => 64,
        4817 => 68,
        3812 | 3826 | 4811 => 100,
        3814 | 4813 => 92,
        _ => 24,
    }
}

enum Reply {
    WaitForGpu,
    Data(Vec<u8>),
    Open(u32),
    Properties(u64, u32, Option<u64>),
    Code(u32),
    Value(u32),
    Time(u32, u32),
    Info(Vec<u32>),
    ThreadPolicy(Vec<u32>, bool),
    Address(u64),
    Remap(u64, u32, u32),
    Region(VmRegion),
    RegionRecurse(VmRegion, usize),
    MemoryEntry(u32, u64),
    Port(u32, u8),
    Ports([u32; 3]),
    ExceptionHandlers(Vec<threads::ExceptionPort>),
}

impl Reply {
    fn encode(self, id: u32, local: u32) -> Vec<u8> {
        let mut data = Vec::with_capacity(88);
        let mut bits = 18 << 8; // received send-once reply, local disposition
        if matches!(
            self,
            Reply::Port(..)
                | Reply::Ports(_)
                | Reply::ExceptionHandlers(_)
                | Reply::Region(_)
                | Reply::MemoryEntry(..)
                | Reply::Open(_)
                | Reply::Properties(..)
        ) {
            bits |= MACH_MSGH_BITS_COMPLEX;
        }
        for w in [bits, 0, 0, local, 0, id.wrapping_add(100)] {
            data.extend_from_slice(&w.to_le_bytes());
        }
        if let Self::Properties(addr, len, written) = self {
            data.extend(1u32.to_le_bytes());
            data.extend(addr.to_le_bytes());
            data.extend([1, 1, 0, 1]);
            data.extend(len.to_le_bytes());
            data.extend([0, 0, 0, 0, 1, 0, 0, 0]);
            if let Some(size) = written {
                data.extend(size.to_le_bytes());
            }
            data.extend(len.to_le_bytes());
        } else if let Self::Open(name) = self {
            data.extend_from_slice(&1u32.to_le_bytes());
            data.extend_from_slice(&name.to_le_bytes());
            data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 17, 0]);
            data.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
            data.extend_from_slice(&0u32.to_le_bytes());
        } else if let Self::ExceptionHandlers(handlers) = self {
            // MIG uses a fixed array of 32 exception-handler descriptors even
            // when no mask is installed. The three inline arrays share a count.
            data.extend_from_slice(&32u32.to_le_bytes());
            for i in 0..32 {
                data.extend(handlers.get(i).map_or(0, |h| h.handler).to_le_bytes());
                data.extend([0, 0, 0, 0, 0, 0, MACH_MSG_TYPE_MOVE_SEND, MACH_MSG_PORT_DESCRIPTOR]);
            }
            data.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
            data.extend((handlers.len() as u32).to_le_bytes());
            data.extend(handlers.iter().flat_map(|h| h.mask.to_le_bytes()));
            data.extend(handlers.iter().flat_map(|h| h.behavior.to_le_bytes()));
            data.extend(handlers.iter().flat_map(|h| h.flavor.to_le_bytes()));
        } else if let Self::Region(region) = self {
            // mach_vm_region returns a complex reply even when object_name
            // is MACH_PORT_NULL. The descriptor conveys no actual right.
            data.extend(1u32.to_le_bytes());
            data.extend(MACH_PORT_NULL.to_le_bytes());
            data.extend([
                0,
                0,
                0,
                0,
                0,
                0,
                MACH_MSG_TYPE_MOVE_SEND,
                MACH_MSG_PORT_DESCRIPTOR,
            ]);
            data.extend([0, 0, 0, 0, 1, 0, 0, 0]); // NDR
            data.extend(region.base.to_le_bytes());
            data.extend(region.len.to_le_bytes());
            data.extend(VM_REGION_BASIC_INFO_COUNT_64.to_le_bytes());
            data.extend(region.prot.to_le_bytes());
            data.extend(region.max_prot.to_le_bytes());
            data.extend(VM_INHERIT_DEFAULT.to_le_bytes());
            data.extend(u32::from(region.shared).to_le_bytes());
            data.extend(0u32.to_le_bytes()); // reserved
            data.extend(region.offset.to_le_bytes());
            data.extend([0; 8]); // behavior, user_wired_count, padding
        } else if let Self::MemoryEntry(port, size) = self {
            data.extend_from_slice(&1u32.to_le_bytes());
            data.extend_from_slice(&port.to_le_bytes());
            data.extend_from_slice(&[
                0,
                0,
                0,
                0,
                0,
                0,
                MACH_MSG_TYPE_MOVE_SEND,
                MACH_MSG_PORT_DESCRIPTOR,
            ]);
            data.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
            data.extend_from_slice(&size.to_le_bytes());
        } else if let Self::Ports(ports) = self {
            data.extend_from_slice(&3u32.to_le_bytes());
            for name in ports {
                data.extend_from_slice(&name.to_le_bytes());
                data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 17, 0]);
            }
        } else if let Self::Port(name, disposition) = self {
            data.extend_from_slice(&1u32.to_le_bytes());
            data.extend_from_slice(&name.to_le_bytes());
            data.extend_from_slice(&[0, 0, 0, 0, 0, 0, disposition, MACH_MSG_PORT_DESCRIPTOR]);
        } else {
            // NDR_record (little endian), followed by kern_return_t.
            data.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
            let kr = if let Self::Code(kr) = self { kr } else { 0 };
            data.extend_from_slice(&kr.to_le_bytes());
            match self {
                Self::Data(v) => data.extend_from_slice(&v),
                Self::Value(v) => data.extend_from_slice(&v.to_le_bytes()),
                Self::Time(sec, nsec) => {
                    data.extend_from_slice(&sec.to_le_bytes());
                    data.extend_from_slice(&nsec.to_le_bytes());
                }
                Self::Info(values) => {
                    data.extend_from_slice(&(values.len() as u32).to_le_bytes());
                    data.extend(values.into_iter().flat_map(u32::to_le_bytes));
                }
                Self::ThreadPolicy(values, get_default) => {
                    data.extend_from_slice(&(values.len() as u32).to_le_bytes());
                    data.extend(values.into_iter().flat_map(u32::to_le_bytes));
                    data.extend_from_slice(&u32::from(get_default).to_le_bytes());
                }
                Self::Address(addr) => data.extend_from_slice(&addr.to_le_bytes()),
                Self::RegionRecurse(region, count) => {
                    data.extend(region.base.to_le_bytes());
                    data.extend(region.len.to_le_bytes());
                    data.extend(0u32.to_le_bytes()); // flat guest map, nesting_depth = 0
                    data.extend((count as u32).to_le_bytes());
                    // vm_region_submap_short_info_64 omits the four page
                    // counters in the middle of the full structure. Leave
                    // untracked residency and reference counts unspecified.
                    let mut info = [0u32; VM_REGION_SUBMAP_V2];
                    info[0] = region.prot;
                    info[1] = region.max_prot;
                    info[2] = VM_INHERIT_DEFAULT;
                    info[3] = region.offset as u32;
                    info[4] = (region.offset >> 32) as u32;
                    let mode = if region.shared { 4 } else { 2 }; // SM_SHARED / SM_PRIVATE
                    let flags = if count == VM_REGION_SUBMAP_SHORT {
                        7
                    } else {
                        11
                    };
                    info[flags] = u32::from_le_bytes([0, 0, region.external_pager.into(), mode]);
                    // is_submap and behavior are both zero for leaves.
                    info[flags + 3] = region.object_id as u32;
                    info[17] = region.object_id as u32;
                    info[18] = (region.object_id >> 32) as u32;
                    data.extend(info.into_iter().take(count).flat_map(u32::to_le_bytes));
                }
                Self::Remap(addr, cur, max) => {
                    data.extend_from_slice(&addr.to_le_bytes());
                    data.extend_from_slice(&cur.to_le_bytes());
                    data.extend_from_slice(&max.to_le_bytes());
                }
                _ => (),
            }
        }
        let len = data.len() as u32;
        data[4..8].copy_from_slice(&len.to_le_bytes());
        data
    }
}

impl DarwinProcess {
    /// Dispatch a synchronous kernel request. The caller of this helper
    /// selects the kernel endpoint. The SVC path checks the send right first.
    pub fn dispatch_mig_rpc(
        &mut self,
        send_addr: u64,
        send_size: u32,
        rcv_addr: u64,
        rcv_size: u32,
        option64: u64,
    ) -> i32 {
        let mut request = [0u8; 100];
        if send_size < 24 || send_size & 3 != 0 {
            return MACH_SEND_MSG_TOO_SMALL;
        }
        if !self.vm.guest_read_bytes(send_addr, &mut request[..24]) {
            return MACH_SEND_INVALID_DATA;
        }
        let id = word(&request, 20);
        let required = request_size(id, send_size);
        if (send_size as usize) < required {
            return MACH_SEND_MSG_TOO_SMALL;
        }
        if required > 24
            && !self
                .vm
                .guest_read_bytes(send_addr + 24, &mut request[24..required])
        {
            return MACH_SEND_INVALID_DATA;
        }
        if self.trace_syscalls {
            eprintln!(
                "[wsm] MIG RPC id={id} send={send_addr:#x} rcv={rcv_addr:#x} rcv_size={rcv_size}"
            );
        }

        let result = if self.iokit.contains(word(&request, 8)) {
            if send_size > 8192 {
                return MACH_SEND_INVALID_DATA;
            }
            let mut bytes = vec![0; send_size as usize];
            if !self.vm.guest_read_bytes(send_addr, &mut bytes) {
                return MACH_SEND_INVALID_DATA;
            }
            self.io_call(&bytes, id)
        } else {
            self.mig_call(&request, id, send_size)
        };
        let reply = match result {
            // Leave the request in place. The current virtual CPU retries
            // this SVC once a sibling or the GPU can have made progress.
            Ok(Reply::WaitForGpu) => {
                self.yield_wait();
                return 0;
            }
            // A bad transferred send right fails during message copyin, before
            // the MIG server sees the request (notably repeated sem_destroy).
            Err(MACH_SEND_INVALID_RIGHT) | Ok(Reply::Code(MACH_SEND_INVALID_RIGHT)) => {
                return MACH_SEND_INVALID_RIGHT as i32;
            }
            Ok(r) => r,
            Err(kr) => Reply::Code(kr),
        };
        // The synchronous kernel path allocates OOL pages in the receiver's
        // map. Ownership passes to the caller only after successful copyout.
        let mapping = match &reply {
            Reply::Properties(addr, len, _) if *len != 0 => Some((*addr, u64::from(*len))),
            _ => None,
        };
        let send_only = option64 & 3 == 1;
        let copied_rights = match &reply {
            Reply::ExceptionHandlers(handlers) => handlers.iter().map(|h| h.handler).collect(),
            _ => Vec::new(),
        };
        let result = if send_only {
            0
        } else {
            let bytes = reply.encode(id, word(&request, 12));
            self.copy_mig_reply(bytes, rcv_addr, rcv_size, option64)
        };
        if send_only || result != 0 {
            if let Some((addr, size)) = mapping {
                self.vm.unmap(addr, size);
            }
            for name in copied_rights {
                self.ipc.deallocate(name);
            }
        }
        result
    }

    fn copy_mig_reply(
        &mut self,
        mut bytes: Vec<u8>,
        rcv_addr: u64,
        rcv_size: u32,
        option64: u64,
    ) -> i32 {
        if bytes.len() > rcv_size as usize {
            return MACH_RCV_TOO_LARGE;
        }
        // The trailer is not part of msgh_size.
        let trailer = crate::ipc::trailer(option64 as u32, 0, 0, 0);
        if bytes.len() + trailer.len() <= rcv_size as usize {
            bytes.extend(trailer);
        }
        if !self.vm.guest_write_bytes(rcv_addr, &bytes) {
            return MACH_RCV_INVALID_DATA;
        }
        0
    }

    fn mig_call(&mut self, request: &[u8], id: u32, send_size: u32) -> Result<Reply, u32> {
        use Reply::*;
        let w = |n| word(request, n);
        let d = |n| wide(request, n);
        let port = w(8);
        let invalid = KERN_INVALID_ARGUMENT as u32;
        let unknown = MIG_BAD_ID as u32;
        // Direct dispatch accepts an implicit destination. The trap path
        // only calls this routine after resolving a non-null send right.
        if port != 0 {
            let valid = match id {
                200..=299 | 400..=499 => port == MACH_PORT_HOST_SELF,
                1000 => matches!(port, MACH_PORT_CLOCK_REALTIME | MACH_PORT_CLOCK_CALENDAR),
                617200..=617206 => self.ipc.is_semaphore(port),
                3605 | 3606 | 3612..=3614 | 3616..=3618 => self.thread_priority(port).is_some(),
                3405 if w(32) == 15 => self.ipc.task_pid(port).is_ok(),
                4811 => self.ipc.task_pid(port).is_ok(),
                3458 => self.ipc.identity_pid(port).is_ok(),
                _ => port == MACH_PORT_TASK_SELF,
            };
            if !valid {
                return Err(unknown);
            }
            if matches!(
                id,
                3213 | 3214
                    | 3419
                    | 3812
                    | 3814
                    | 3826
                    | 4811
                    | 4813
                    | 4817
                    | 617203
                    | 617205
                    | 617206
            ) && (w(0) & MACH_MSGH_BITS_COMPLEX == 0
                || w(24) != 1
                || request[39] != MACH_MSG_PORT_DESCRIPTOR)
            {
                return Err((-304i32) as u32); // MIG_BAD_ARGUMENTS
            }
        }
        if matches!(id, 3403 | 3410 | 3613) {
            let count = if id == 3403 { 3 } else { 1 };
            if w(0) & MACH_MSGH_BITS_COMPLEX == 0
                || w(24) != count
                || (0..count as usize).any(|i| {
                    let at = 28 + i * 12;
                    request[at + 10] != 19 || request[at + 11] != MACH_MSG_PORT_DESCRIPTOR
                })
            {
                return Err((-304i32) as u32); // MIG_BAD_ARGUMENTS
            }
        }
        let counted = |v: Vec<u32>| {
            if w(36) as usize >= v.len() {
                Ok(Info(v))
            } else {
                Err(invalid)
            }
        };
        match id {
            // host_info(HOST_BASIC_INFO), host_page_size, host_get_clock_service.
            200 if w(32) == 1 => {
                counted(vec![1, 1, 0x8000_0000, 0x0100_000c, 2, 1, 1, 1, 1, 1, 0, 2])
            }
            // HOST_PRIORITY_INFO, in the order defined by XNU host_info.h.
            200 if w(32) == 5 => counted(vec![80, 80, 64, 31, 0, 0, 0, 79]),
            200 => Err(invalid),
            202 => Ok(Value(GUEST_PAGE_SIZE as u32)),
            205 if self.iokit.enabled => self.io_main(),
            206 => {
                let clock = match w(32) {
                    0 => MACH_PORT_CLOCK_REALTIME,
                    1 => MACH_PORT_CLOCK_CALENDAR,
                    _ => return Err(invalid),
                };
                Ok(Port(self.ipc.self_port(clock)?, MACH_MSG_TYPE_MOVE_SEND))
            }
            415 => Ok(ExceptionHandlers(Vec::new())),
            1000 if port == MACH_PORT_CLOCK_CALENDAR => {
                let (sec, usec) = self.clock.wall_time_sec_usec();
                Ok(Time(sec as u32, usec as u32 * 1000))
            }
            1000 => {
                let ticks = self.clock.now_ticks_24mhz();
                Ok(Time(
                    (ticks / 24_000_000) as u32,
                    ((ticks % 24_000_000) * 125 / 3) as u32,
                ))
            }
            3201 => self.ipc.port_type(w(32)).map(Value),
            3204 => self.ipc.allocate(w(32)).map(Value),
            3205 => Ok(Code(self.ipc.destroy(w(32)))),
            3206 => Ok(Code(self.ipc.deallocate(w(32)))),
            3207 => self.ipc.refs(w(32), w(36)).map(Value),
            3208 => Ok(Code(self.ipc.modify(w(32), w(36), w(40) as i32))),
            3212 | 3226 | 3227 => {
                let trap = match id {
                    3212 => -20,
                    3226 => -22,
                    _ => -23,
                };
                Ok(Code(self.ipc.member(w(32), w(36), trap)))
            }
            3213 => self
                .request_notification(w(48), w(52), w(56), w(28), request[38] as u32)
                .map(|p| Port(p, 18)),
            3214 => Ok(Code(self.ipc.insert(w(48), w(28), request[38] as u32))),
            3215 => self
                .ipc
                .extract(w(32), w(36))
                .map(|(extracted, kind)| Port(extracted, kind)),
            3228 => self.ipc.port_context(w(32)).map(Address),
            3229 => Ok(Code(self.ipc.set_context(w(32), d(36)))),
            3217 => self.port_attributes(w(32), w(36), w(40)).map(Info),
            // mach_port_is_connection_for_service returns a 64-bit filter policy.
            3240 => self
                .ipc
                .check_service(w(32), w(36))
                .map(|policy| Address(policy as u64)),
            // mach_port_assert_attributes(MACH_PORT_GUARD_INFO)
            3242 if w(36) == 8 && w(40) == 2 => Ok(Code(self.ipc.assert_guard(w(32), d(44)))),
            3242 => Err(invalid),
            3218 if send_size == 44
                && matches!(
                    w(36),
                    MACH_PORT_IMPORTANCE_RECEIVER | MACH_PORT_DENAP_RECEIVER
                )
                && w(40) == 0 =>
            {
                Ok(Code(self.ipc.enable_donation(w(32))))
            }
            3218 if send_size == 48 && w(36) == MACH_PORT_LIMITS_INFO && w(40) == 1 => {
                Ok(Code(self.ipc.set_qlimit(w(32), w(44))))
            }
            3218 => Err(invalid),
            3403 => Ok(Code(self.ipc.register_ports([w(28), w(40), w(52)]))),
            3404 => Ok(Ports([
                self.ipc.registered_port(0)?,
                self.ipc.registered_port(1)?,
                self.ipc.registered_port(2)?,
            ])),
            3405 => match w(32) {
                17 => {
                    let addr = self.loaded.dyld_all_image_infos;
                    let size = self.loaded.dyld_all_image_infos_size;
                    counted(vec![addr as u32, (addr >> 32) as u32, size as u32, (size >> 32) as u32, 1])
                }
                15 => {
                    let pid = if port == 0 {
                        self.ipc.pid()
                    } else {
                        self.ipc.task_pid(port)?
                    };
                    counted(
                        if pid == self.ipc.pid() {
                            self.credentials.token(pid)
                        } else {
                            self.ipc.task_audit(port)?
                        }
                        .to_vec(),
                    )
                }
                _ => Err(invalid),
            },
            3409 => Ok(Port(self.ipc.special_port(w(32))?, MACH_MSG_TYPE_MOVE_SEND)),
            3410 => Ok(Code(self.ipc.set_special_port(w(48), w(28))?)),
            3418 => self
                .ipc
                .semaphore_create(w(32) as i32, w(36) as i32)
                .map(|sem| Port(sem, MACH_MSG_TYPE_MOVE_SEND)),
            3419 => Ok(Code(self.ipc.semaphore_destroy(w(28)))),
            // Tokens identify a live task across IPC, independently of its
            // numeric PID. A name right never grants control over that task.
            3457 => Ok(Port(self.ipc.create_identity()?, MACH_MSG_TYPE_MOVE_SEND)),
            3458 => {
                let pid = self.ipc.identity_pid(port)?;
                let task = match w(32) {
                    3 => self.ipc.task_name(pid)?,
                    0 if pid == self.ipc.pid() || self.can_resolve_control_token() => {
                        self.ipc.resolve_identity(port)?
                    }
                    0..=2 => return Err(8),
                    _ => return Err(invalid),
                };
                Ok(Port(task, MACH_MSG_TYPE_MOVE_SEND))
            }
            3605 | 3606 => self.hold_thread(port, id == 3605).map(|_| Code(0)),
            3612 => counted(self.thread_info(port, w(32)).ok_or(invalid)?),
            // thread_set_exception_ports. WebKit installs EXCEPTION_STATE
            // for bad access on each JS thread. Registration belongs to the
            // guest thread only. Execution faults still use WSM's diagnostics.
            3613 => {
                let (handler, mask, behavior, flavor) = (w(28), w(48), w(52), w(56));
                if mask & !0x3ffe != 0 || (handler != 0 && !matches!(behavior & 0x1fff_ffff, 1..=5)) {
                    return Err(invalid);
                }
                if handler != 0 && self.ipc.refs(handler, 0).unwrap_or(0) == 0 {
                    return Err(MACH_SEND_INVALID_RIGHT);
                }
                let handlers = self.thread_exception_ports(port).ok_or(invalid)?;
                handlers.retain_mut(|old| {
                    old.mask &= !mask;
                    old.mask != 0
                });
                if handler != 0 && mask != 0 {
                    if let Some(old) = handlers.iter_mut().find(|h| {
                        h.handler == handler && h.behavior == behavior && h.flavor == flavor
                    }) {
                        old.mask |= mask;
                    } else {
                        handlers.push(threads::ExceptionPort { mask, handler, behavior, flavor });
                    }
                }
                Ok(Code(0))
            }
            3614 => {
                let mut handlers = self.thread_exception_ports(port).ok_or(invalid)?.clone();
                handlers.retain_mut(|h| {
                    h.mask &= w(32);
                    h.mask != 0 && self.ipc.extract(h.handler, 19).is_ok()
                });
                Ok(ExceptionHandlers(handlers))
            }
            // thread_policy: one priority word for timeshare, FIFO or RR.
            // The cooperative scheduler records the guest priority without
            // changing the Windows worker's scheduling class.
            3616 if matches!(w(32), 1 | 2 | 4) && w(36) == 1 && w(44) <= 1 => {
                *self.thread_priority(port).ok_or(invalid)? = w(40);
                Ok(Code(0))
            }
            3616 => Err(invalid),
            // thread_policy_set / thread_policy_get:
            //   1 = THREAD_EXTENDED_POLICY (1 word: timeshare)
            //   2 = THREAD_TIME_CONSTRAINT_POLICY (4 words: period, computation, constraint, preemptible)
            //   3 = THREAD_PRECEDENCE_POLICY (1 word: importance)
            3617 if w(32) == 1 && w(36) == 1 && send_size == 44 => {
                *self.thread_fixed_priority(port).ok_or(invalid)? = w(40) == 0;
                Ok(Code(0))
            }
            3617 if w(32) == 2 && w(36) == 4 && send_size == 56 => {
                *self.thread_time_constraint(port).ok_or(invalid)? = [w(40), w(44), w(48), w(52)];
                Ok(Code(0))
            }
            3617 if w(32) == 3 && w(36) == 1 && send_size == 44 => {
                *self.thread_precedence(port).ok_or(invalid)? = w(40) as i32;
                Ok(Code(0))
            }
            3618 if w(32) == 1 && w(36) >= 1 && w(40) <= 1 => {
                let want_default = w(40) != 0;
                let fixed = *self.thread_fixed_priority(port).ok_or(invalid)?;
                let timeshare = want_default || !fixed;
                let is_default = want_default || !fixed;
                Ok(ThreadPolicy(vec![timeshare.into()], is_default))
            }
            3618 if w(32) == 2 && w(36) >= 4 && w(40) <= 1 => {
                let want_default = w(40) != 0;
                let current = *self.thread_time_constraint(port).ok_or(invalid)?;
                let values = if want_default { [0; 4] } else { current };
                let is_default = want_default || current == [0; 4];
                Ok(ThreadPolicy(values.to_vec(), is_default))
            }
            3618 if w(32) == 3 && w(36) >= 1 && w(40) <= 1 => {
                let want_default = w(40) != 0;
                let current = *self.thread_precedence(port).ok_or(invalid)?;
                let value = if want_default { 0 } else { current };
                let is_default = want_default || current == 0;
                Ok(ThreadPolicy(vec![value as u32], is_default))
            }
            3617 | 3618 => Err(invalid),
            617200..=617206 => {
                let trap = [-33, -34, -36, -35, -38, -37, -39][(id - 617200) as usize];
                let args = match id {
                    617204 => [port, w(32), w(36), 0],
                    617206 => [port, w(28), w(48), w(52)],
                    _ => [port, w(28), 0, 0],
                };
                Ok(Code(self.ipc.semaphore(trap, &args.map(u64::from))))
            }
            // Phase 2 startup acknowledgements.
            3413 | 3414 | 3420 | 3444 | 8000 | 8001 => Ok(Code(0)),
            // XNU vm_map.defs (3800 = vm_region) and mach_vm.defs.
            3801 | 4800 => self
                .mach_vm_map(d(32), d(40), 0, w(48), PROT_READ | PROT_WRITE, VM_PROT_ALL)
                .map(Address)
                .map_err(|kr| kr as u32),
            3802 | 4801 => {
                self.trace_vm_event("mach_vm_deallocate-rpc", d(32), d(40), None);
                self.vm.unmap(d(32), d(40));
                Ok(Code(0))
            }
            3803 | 4802 => self
                .vm
                .protect_with_maximum(d(32), d(40), w(52), w(48) != 0)
                .map(|_| Code(0))
                .map_err(|kr| kr as u32),
            // Both LP64 vm_read and mach_vm_read use this MIG routine.
            // IOHID serializes the service list into an independent buffer
            // and transfers ownership in its next out-of-line message.
            4804 => {
                if send_size != 48 || w(0) & MACH_MSGH_BITS_COMPLEX != 0 {
                    return Err((-304i32) as u32);
                }
                let (src, size) = (d(32), d(40));
                let len = u32::try_from(size).map_err(|_| invalid)?;
                if len == 0 {
                    return Ok(Properties(0, 0, None));
                }
                let base = align_down_16k(src);
                let span = (src - base + size).next_multiple_of(GUEST_PAGE_SIZE);
                let prot = self
                    .vm
                    .entry_protection(base, span)
                    .ok_or(KERN_INVALID_ADDRESS as u32)?;
                if prot & PROT_READ == 0 {
                    return Err(KERN_PROTECTION_FAILURE as u32);
                }
                let copy = self
                    .vm
                    .map_anon(0, size, PROT_READ | PROT_WRITE, false)
                    .map_err(|_| KERN_NO_SPACE as u32)?;
                let mut buf = [0; GUEST_PAGE_SIZE as usize];
                for offset in (0..size).step_by(buf.len()) {
                    let n = (size - offset).min(GUEST_PAGE_SIZE) as usize;
                    if !self.vm.guest_read_bytes(src + offset, &mut buf[..n])
                        || !self.vm.guest_write_bytes(copy + offset, &buf[..n])
                    {
                        self.vm.unmap(copy, size);
                        return Err(KERN_INVALID_ADDRESS as u32);
                    }
                }
                Ok(Properties(copy, len, None))
            }
            4815 | 4816 => {
                if send_size != 48 || w(0) & MACH_MSGH_BITS_COMPLEX != 0 {
                    return Err((-304i32) as u32); // MIG_BAD_ARGUMENTS
                }
                let region = || {
                    self.vm
                        .region_at_or_after(d(32))
                        .ok_or(KERN_INVALID_ADDRESS as u32)
                };
                if id == 4816 {
                    // XNU converts legacy VM_REGION_BASIC_INFO to the
                    // 64-bit flavor before checking the caller's capacity.
                    if !matches!(w(40), VM_REGION_BASIC_INFO_64 | VM_REGION_BASIC_INFO)
                        || w(44) < VM_REGION_BASIC_INFO_COUNT_64
                    {
                        return Err(invalid);
                    }
                    return Ok(Region(region()?));
                }
                // mach_vm_region_recurse returns the newest complete
                // layout that fits. A leaf is at depth 0 for any input limit.
                let capacity = w(44) as usize;
                let count = [
                    VM_REGION_SUBMAP_V2,
                    VM_REGION_SUBMAP_V1,
                    VM_REGION_SUBMAP_V0,
                    VM_REGION_SUBMAP_SHORT,
                ]
                .into_iter()
                .find(|&n| n <= capacity)
                .ok_or(invalid)?;
                Ok(RegionRecurse(region()?, count))
            }
            4817 => {
                // Core Animation requests the data address even for aligned buffers.
                // Retain the byte displacement on the port across IPC.
                let addr = d(56);
                let data_offset = if w(64) & MAP_MEM_USE_DATA_ADDR != 0 {
                    addr - align_down_16k(addr)
                } else {
                    0
                };
                let addr = addr - data_offset;
                let size = d(48)
                    .checked_add(data_offset)
                    .and_then(|n| n.checked_next_multiple_of(GUEST_PAGE_SIZE))
                    .ok_or(invalid)?;
                let named = w(64) & MAP_MEM_NAMED_CREATE != 0;
                let snapshot = w(64) & MAP_MEM_VM_COPY != 0;
                let flags = if named {
                    MAP_MEM_NAMED_CREATE | MAP_MEM_PURGABLE
                } else if snapshot {
                    MAP_MEM_VM_COPY
                } else {
                    MAP_MEM_VM_SHARE | MAP_MEM_USE_DATA_ADDR
                };
                let prot = w(64) & !(flags | VM_PROT_IS_MASK);
                if self.trace_syscalls {
                    eprintln!(
                        "[wsm] memory entry addr={addr:x} size={size:x} prot={prot:x} raw={:x} parent={:x}",
                        w(64),
                        w(28)
                    );
                }
                if w(28) != MACH_PORT_NULL
                    || d(48) == 0
                    || (size | addr) & (GUEST_PAGE_SIZE - 1) != 0
                    || prot == 0
                    || prot & !(PROT_READ | PROT_WRITE) != 0
                {
                    return Err(invalid);
                }
                let len = size as usize;
                if named {
                    if addr != 0 {
                        return Err(invalid);
                    }
                    // Purgeable objects stay resident until the last reference
                    // disappears. No memory pressure eviction is advertised.
                    let mapping = crate::shared::SharedMapping::create(len)
                        .map_err(|_| KERN_NO_SPACE as u32)?;
                    return Ok(MemoryEntry(
                        self.ipc.make_memory_entry(&mapping, prot, 0)?,
                        size,
                    ));
                }
                let available = self
                    .vm
                    .entry_protection(addr, size)
                    .ok_or(KERN_INVALID_ADDRESS as u32)?;
                let prot = if w(64) & VM_PROT_IS_MASK != 0 {
                    prot & available
                } else {
                    prot
                };
                if prot & PROT_READ == 0 || prot & !available != 0 {
                    return Err(KERN_PROTECTION_FAILURE as u32);
                }
                if snapshot {
                    // A VM_COPY entry is detached even when both sides are
                    // writable. VM_PROT_IS_MASK limits the requested rights to
                    // those common to every page in the source range.
                    let mapping = std::sync::Arc::new(
                        crate::shared::SharedMapping::create(len)
                            .map_err(|_| KERN_NO_SPACE as u32)?,
                    );
                    self.vm
                        .export_shared(addr, len, mapping.clone(), false)
                        .map_err(|_| KERN_INVALID_ADDRESS as u32)?;
                    return Ok(MemoryEntry(
                        self.ipc.make_memory_entry(&mapping, prot, 0)?,
                        size,
                    ));
                }
                if prot == PROT_READ && self.vm.entry_is_immutable(addr, size) {
                    // Core Animation shares read-only image backings with
                    // MAP_MEM_VM_SHARE | MAP_MEM_USE_DATA_ADDR | PROT_READ once
                    // mach_vm_region reports max_protection == PROT_READ. No
                    // writer can mutate these pages, so a read-only section
                    // preserves exact sharing semantics even for file views or
                    // subranges without altering source PTEs.
                    let mapping = std::sync::Arc::new(
                        crate::shared::SharedMapping::create(len)
                            .map_err(|_| KERN_NO_SPACE as u32)?,
                    );
                    self.vm
                        .export_shared(addr, len, mapping.clone(), false)
                        .map_err(|_| KERN_INVALID_ADDRESS as u32)?;
                    return Ok(MemoryEntry(
                        self.ipc
                            .make_memory_entry(&mapping, PROT_READ, data_offset)?,
                        size - data_offset,
                    ));
                }
                let mapping = if let Some(mapping) = self.vm.shared_mapping(addr, len) {
                    mapping
                } else {
                    let mapping = crate::shared::SharedMapping::create(len)
                        .map_err(|_| KERN_NO_SPACE as u32)?;
                    self.vm
                        .export_shared(addr, len, mapping.into(), true)
                        .map_err(|_| KERN_INVALID_ADDRESS as u32)?;
                    // OOL descriptors may degrade to a snapshot. A memory
                    // entry must retain a live alias or fail the request.
                    self.vm
                        .shared_mapping(addr, len)
                        .ok_or(KERN_PROTECTION_FAILURE as u32)?
                };
                Ok(MemoryEntry(
                    self.ipc.make_memory_entry(&mapping, prot, data_offset)?,
                    size - data_offset,
                ))
            }
            3812 | 3826 | 4811 => {
                if port != 0 && port != MACH_PORT_TASK_SELF {
                    // Only live shared objects at fresh addresses. Fixed
                    // overwrites and private copies require other VM operations.
                    if w(28) == 0
                        || request[38] != 19
                        || d(48) != 0
                        || d(64) != 0
                        || w(72) != VM_FLAGS_ANYWHERE
                        || w(84) != 0
                        || w(96) != 2
                    {
                        return Err(invalid);
                    }
                    let range = crate::ipc::MapRange {
                        size: d(56)
                            .checked_next_multiple_of(GUEST_PAGE_SIZE)
                            .ok_or(invalid)?,
                        offset: d(76),
                        prot: w(88),
                        max: w(92),
                    };
                    let result = self.ipc.map_into(port, w(28), range);
                    if self.trace_syscalls {
                        eprintln!(
                            "[wsm] remote mach_vm_map task={port:x} size={:x} -> {result:x?}",
                            range.size
                        );
                    }
                    return result.map(Address);
                }
                // A null memory object requests an anonymous mapping.
                if w(28) != MACH_PORT_NULL {
                    let (mapping, allowed, data_offset) = self.ipc.open_memory_entry(w(28))?;
                    let displacement = if w(72) & VM_FLAGS_RETURN_DATA_ADDR != 0 {
                        data_offset
                    } else {
                        0
                    };
                    if d(56) == 0 {
                        return Err(invalid);
                    }
                    let (hint, size, mask, flags) = (
                        d(48),
                        d(56)
                            .checked_add(displacement)
                            .and_then(|n| n.checked_next_multiple_of(GUEST_PAGE_SIZE))
                            .ok_or(invalid)?,
                        d(64),
                        w(72),
                    );
                    let protection = |p| {
                        if p & VM_PROT_IS_MASK != 0 {
                            p & allowed
                        } else {
                            p
                        }
                    };
                    let (offset, copy, prot, max) =
                        (d(76), w(84), protection(w(88)), protection(w(92)));
                    if self.trace_syscalls {
                        eprintln!(
                            "[wsm] map memory entry size={size:x} offset={offset:x} copy={copy} prot={prot:x} max={max:x}"
                        );
                    }
                    if copy > 1
                        || offset & (GUEST_PAGE_SIZE - 1) != 0
                        || prot & !max != 0
                        || max & !VM_PROT_ALL != 0
                        || offset
                            .checked_add(size)
                            .is_none_or(|end| end > mapping.len() as u64)
                    {
                        return Err(invalid);
                    }
                    if max & !allowed != 0 {
                        return Err(KERN_PROTECTION_FAILURE as u32);
                    }
                    let base = if flags & VM_FLAGS_ANYWHERE != 0 {
                        self.vm
                            .find_free_range_aligned(size, hint, mask, false)
                            .ok_or(KERN_NO_SPACE as u32)?
                    } else {
                        let base = align_down_16k(hint);
                        if base & mask != 0
                            || (flags & VM_FLAGS_OVERWRITE == 0
                                && !self.vm.is_range_free(base, size))
                        {
                            return Err(KERN_NO_SPACE as u32);
                        }
                        base
                    };
                    // A private mapping of a memory entry must not share
                    // writes with its producer or any other consumer. Take
                    // the requested page range now instead of faulting it in.
                    let (mapping, offset) = if copy == 1 {
                        if allowed & PROT_READ == 0 {
                            return Err(KERN_PROTECTION_FAILURE as u32);
                        }
                        let private = crate::shared::SharedMapping::create(size as usize)
                            .map_err(|_| KERN_NO_SPACE as u32)?;
                        // Both sections are live, disjoint and range checked.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                mapping.page_ptr(offset as usize),
                                private.page_ptr(0),
                                size as usize,
                            );
                        }
                        (private, 0)
                    } else {
                        (mapping, offset)
                    };
                    let result = self
                        .vm
                        .map_shared_fixed(mapping.into(), base, size, offset, prot, max)
                        .map(|addr| Address(addr + displacement))
                        .map_err(|_| invalid);
                    self.trace_vm_event(
                        "mach_vm_map-memory-entry",
                        base,
                        size,
                        Some(result.as_ref().map(|_| base).map_err(|e| *e as i32)),
                    );
                    return result;
                }
                self.mach_vm_map(d(48), d(56), d(64), w(72), w(88), w(92))
                    .map(Address)
                    .map_err(|kr| kr as u32)
            }
            3814 | 4813 => {
                if w(28) != MACH_PORT_TASK_SELF || d(56) == 0 {
                    return Err(invalid);
                }
                let hint = d(48);
                let size = d(56);
                let mask = d(64);
                let flags = w(72);
                let src = align_down_16k(d(76));
                let addr = if flags & VM_FLAGS_ANYWHERE != 0 {
                    self.vm
                        .find_free_range_aligned(size, hint, mask, false)
                        .ok_or(KERN_NO_SPACE as u32)?
                } else {
                    let base = align_down_16k(hint);
                    if base & mask != 0
                        || (flags & VM_FLAGS_OVERWRITE == 0 && !self.vm.is_range_free(base, size))
                    {
                        return Err(KERN_NO_SPACE as u32);
                    }
                    base
                };
                let (cur, max) = self
                    .vm
                    .remap(src, addr, size, w(84) != 0)
                    .map_err(|kr| kr as u32)?;
                self.trace_vm_event("mach_vm_remap", addr, size, Some(Ok(addr)));
                Ok(Remap(addr, cur, max))
            }
            _ => Err(unknown),
        }
    }
}
