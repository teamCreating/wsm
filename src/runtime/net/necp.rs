//! Darwin network path queries for the same lo0 and en0 advertised by sysctl.
//! Each open file description owns its clients. No observers or host policy changes.
use super::*;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

type Id = [u8; 16];

// bsd/net/necp.h. Values in necp_tlv_header are packed, in guest byte order.
const ADD: u64 = 1;
const REMOVE: u64 = 2;
const COPY_PARAMETERS: u64 = 3;
const COPY_RESULT: u64 = 4;
const COPY_INTERFACE: u64 = 9;
const COPY_UPDATED_RESULT: u64 = 16;
const ADD_FLOW: u64 = 17;
const REMOVE_FLOW: u64 = 18;

fn new_id(flow: bool) -> Result<Id, i32> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| ENOMEM)?;
    id[6] = (id[6] & 15) | 64;
    id[8] = (id[8] & 63) | 128;
    // XNU reserves the low bit of byte nine for flow registrations.
    id[9] = (id[9] & !1) | u8::from(flow);
    Ok(id)
}

#[derive(Clone, Debug, Default)]
pub(in crate::runtime) struct Necp(Rc<RefCell<BTreeMap<Id, Client>>>);

#[derive(Debug)]
struct Client {
    flows: Vec<Id>,
    parameters: Vec<u8>,
    result: Vec<u8>,
    pending: bool,
}

fn tlv(out: &mut Vec<u8>, kind: u8, value: &[u8]) {
    out.push(kind);
    out.extend((value.len() as u32).to_le_bytes());
    out.extend(value);
}

fn path_result(id: &Id, mut parameters: &[u8]) -> Result<Vec<u8>, i32> {
    let mut local = false;
    let mut bound = None;
    while !parameters.is_empty() {
        let header = parameters.get(..5).ok_or(EINVAL)?;
        let len = u32::from_le_bytes(header[1..].try_into().unwrap()) as usize;
        let value = parameters.get(5..5 + len).ok_or(EINVAL)?;
        match header[0] {
            9 => bound = Some(value.strip_suffix(&[0]).unwrap_or(value)),
            201 => {
                local = match value.get(1) {
                    Some(2) => value.get(4) == Some(&127),
                    Some(30) => value.get(8..24) == Some(&Ipv6Addr::LOCALHOST.octets()),
                    _ => false,
                }
            }
            _ => (),
        }
        parameters = &parameters[5 + len..];
    }
    let mut out = Vec::new();
    let index = if local { 1 } else { EN_INDEX };
    let name = if local { b"lo0" } else { b"en0" };
    // Both interfaces have IPv4. lo0 also has IPv6 and a direct local route.
    const SATISFIED: u32 = 0x20;
    const IPV4: u32 = 4;
    const GLOBAL: u32 = 0x100000;
    const LOCAL_DIRECT_V6: u32 = 1 | 2 | 8;
    let mut flags = SATISFIED | IPV4 | if local { LOCAL_DIRECT_V6 } else { GLOBAL };
    if bound.is_some_and(|s| s != name) {
        flags = 0;
    }
    tlv(&mut out, 7, &flags.to_le_bytes());
    tlv(&mut out, 1, id);
    if flags != 0 {
        tlv(&mut out, 2, &1u32.to_le_bytes());
        tlv(&mut out, 5, &index.to_le_bytes());
        tlv(
            &mut out,
            8,
            &[1u32.to_le_bytes(), index.to_le_bytes()].concat(),
        );
        tlv(
            &mut out,
            10,
            &if local { 16384u32 } else { 1500 }.to_le_bytes(),
        );
    }
    Ok(out)
}

fn copy(vm: &mut VmSpace, p: u64, size: u64, data: &[u8]) -> Result<u64, i32> {
    if size < data.len() as u64 {
        return Err(EINVAL);
    }
    if !vm.guest_write_bytes(p, data) {
        return Err(EFAULT);
    }
    Ok(data.len() as u64)
}

impl Necp {
    pub(in crate::runtime) fn ready(&self) -> bool {
        self.0.borrow().values().any(|c| c.pending)
    }

    fn action(
        &self,
        vm: &mut VmSpace,
        [_, op, addr, len, buf, size]: [u64; 6],
    ) -> Result<u64, i32> {
        let mut clients = self.0.borrow_mut();
        let mut id = [0; 16];
        if op == COPY_INTERFACE {
            if len < 4 {
                return Err(EINVAL);
            }
            let index = vm.read_u32(addr).ok_or(EFAULT)?;
            let (name, kind, flags, mtu) = match index {
                1 => (b"lo0", 1, 0x3000, 16384),
                EN_INDEX => (b"en0", 2, 0x1600, 1500),
                _ => return Err(ENOENT),
            };
            // necp_interface_details begins with name[IFXNAMSIZ], then six
            // uint32_t fields. Leave signatures and hardware offload flags clear.
            let mut details = [0; 116];
            details[..3].copy_from_slice(name);
            for (slot, v) in details[24..]
                .chunks_exact_mut(4)
                .zip([index, 1, kind, 0, flags, mtu])
            {
                slot.copy_from_slice(&v.to_le_bytes());
            }
            copy(vm, buf, size, &details)?;
            return Ok(0);
        }
        if len != 16 {
            return Err(EINVAL);
        }
        if op == ADD {
            if !(1..=1024).contains(&size) || clients.len() >= 4096 {
                return Err(EINVAL);
            }
            let mut parameters = vec![0; size as usize];
            if !vm.guest_read_bytes(buf, &mut parameters) {
                return Err(EFAULT);
            }
            id = new_id(false)?;
            let result = path_result(&id, &parameters)?;
            copy(vm, addr, len, &id)?;
            clients.insert(
                id,
                Client {
                    parameters,
                    result,
                    pending: true,
                    flows: Vec::new(),
                },
            );
            return Ok(0);
        }
        if !vm.guest_read_bytes(addr, &mut id) {
            return Err(EFAULT);
        }
        if op == REMOVE {
            return clients.remove(&id).map(|_| 0).ok_or(ENOENT);
        }
        if op == REMOVE_FLOW {
            for c in clients.values_mut() {
                if let Some(i) = c.flows.iter().position(|f| *f == id) {
                    c.flows.swap_remove(i);
                    return Ok(0);
                }
            }
            return Err(ENOENT);
        }
        let c = if id == [0; 16] && matches!(op, COPY_RESULT | COPY_UPDATED_RESULT) {
            clients.values_mut().find(|c| c.pending)
        } else {
            clients.get_mut(&id)
        }
        .ok_or(ENOENT)?;
        match op {
            COPY_PARAMETERS => copy(vm, buf, size, &c.parameters),
            ADD_FLOW => {
                let mut request = [0; 36];
                if size < 36 || c.flows.len() >= 256 {
                    return Err(EINVAL);
                }
                if !vm.guest_read_bytes(buf, &mut request) {
                    return Err(EFAULT);
                }
                if request[..16] != [0; 16] {
                    return Err(ENOTSUP);
                }
                let flow = new_id(true)?;
                copy(vm, buf + 16, 16, &flow)?;
                c.flows.push(flow);
                Ok(0)
            }
            COPY_UPDATED_RESULT if !c.pending => Ok(0),
            COPY_RESULT | COPY_UPDATED_RESULT => {
                let n = copy(vm, buf, size, &c.result)?;
                c.pending = false;
                Ok(n)
            }
            _ => Err(ENOTSUP),
        }
    }
}

impl DarwinProcess {
    pub(in crate::runtime) fn necp_syscall(&mut self, num: u32, a: [u64; 6]) {
        let r = match num {
            501 if a[0] & !2 == 0 => Ok(self.alloc_fd(FdEntry {
                kind: FdKind::Necp(Necp::default()),
                flags: 2,
                cloexec: true,
            }) as u64),
            501 => Err(ENOTSUP),
            _ => match self.fds.get(&(a[0] as i32)).map(|e| &e.kind) {
                Some(FdKind::Necp(fd)) => fd.action(&mut self.vm, a),
                _ => Err(EBADF),
            },
        };
        match r {
            Ok(n) => self.set_bsd_ok(n),
            Err(e) => self.set_bsd_err(e),
        }
    }
}
