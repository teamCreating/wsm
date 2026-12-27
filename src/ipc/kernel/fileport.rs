//! Keep one native handle per fileport until all task and queued send rights
//! are gone. The worker is identified from the authenticated loopback socket.
use super::*;
use std::net::{Ipv4Addr, TcpStream};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE},
    NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
    },
    Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType},
    System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE},
};

pub(super) struct Fileport {
    info: FdSnapshot,
    file: Option<OwnedHandle>,
}

pub(super) fn process(pid: u32) -> Option<OwnedHandle> {
    let p = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
    (!p.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(p) })
}

fn worker(stream: &TcpStream) -> Option<OwnedHandle> {
    // Concurrent worker launches can grow the TCP table between queries.
    const HEADROOM: u32 = 64 * size_of::<MIB_TCPROW_OWNER_PID>() as u32;
    let local = stream.local_addr().ok()?.port().to_be() as u32;
    let peer = stream.peer_addr().ok()?.port().to_be() as u32;
    let ip = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
    let mut size = size_of::<u32>() as u32 + HEADROOM;
    for _ in 0..4 {
        let mut table = vec![0u32; (size as usize).div_ceil(4)];
        let status = unsafe {
            GetExtendedTcpTable(
                table.as_mut_ptr().cast(),
                &mut size,
                0,
                2,
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            size = size.checked_add(HEADROOM)?;
            continue;
        }
        if status != 0 {
            break;
        }
        let (&count, data) = table.split_first()?;
        let stride = size_of::<MIB_TCPROW_OWNER_PID>() / size_of::<u32>();
        for row in data.chunks_exact(stride).take(count as usize) {
            let row = unsafe { row.as_ptr().cast::<MIB_TCPROW_OWNER_PID>().read_unaligned() };
            if row.dwLocalAddr == ip
                && row.dwRemoteAddr == ip
                && row.dwLocalPort == peer
                && row.dwRemotePort == local
            {
                return process(row.dwOwningPid);
            }
        }
        break;
    }
    None
}

fn duplicate(src: HANDLE, file: HANDLE, dst: HANDLE) -> Kr<HANDLE> {
    let mut handle = std::ptr::null_mut();
    let ok = unsafe { DuplicateHandle(src, file, dst, &mut handle, 0, 0, DUPLICATE_SAME_ACCESS) };
    (ok != 0).then_some(handle).ok_or(INVALID_RIGHT)
}

impl Kernel {
    pub(crate) fn attach_worker(
        &self,
        stream: &TcpStream,
        handles: [u8; 16],
    ) -> std::io::Result<(Id, std::fs::File, std::fs::File)> {
        use std::io::Error;
        let owner = worker(stream).ok_or_else(|| Error::other("unknown worker process"))?;
        let pipe = |bytes: &[u8]| {
            let raw = u64::from_le_bytes(bytes.try_into().unwrap()) as HANDLE;
            let handle = duplicate(owner.as_raw_handle(), raw, unsafe { GetCurrentProcess() })
                .map_err(|_| Error::last_os_error())?;
            // Only the kernel-created duplicate is owned by this process.
            let file = unsafe { std::fs::File::from_raw_handle(handle) };
            if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
                return Err(Error::other("invalid worker pipe"));
            }
            Ok(file)
        };
        let rx = pipe(&handles[..8])?;
        let tx = pipe(&handles[8..])?;
        Ok((self.attach_process(Some(owner)), rx, tx))
    }
}

impl State {
    // Keep a delete-on-close file per name in the session. Unlink drops
    // just that reference, so existing descriptors and views stay live.
    pub(super) fn shm_open(
        &mut self,
        t: Id,
        name: String,
        create: bool,
        exclusive: bool,
    ) -> Kr<Reply> {
        use std::collections::btree_map::Entry;
        let worker = self.worker(t)?;
        let file = match self.shm.entry(name) {
            Entry::Occupied(_) if create && exclusive => return Err(17),
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) if create => e.insert(tempfile::tempfile().map_err(|_| 23u32)?),
            Entry::Vacant(_) => return Err(2),
        };
        let handle = duplicate(unsafe { GetCurrentProcess() }, file.as_raw_handle(), worker)?;
        Ok(Reply::Shm(handle as usize))
    }

    fn worker(&self, t: Id) -> Kr<HANDLE> {
        self.tasks[&t]
            .worker
            .as_ref()
            .map(AsRawHandle::as_raw_handle)
            .ok_or(INVALID_RIGHT)
    }

    pub(super) fn make_fileport(&mut self, t: Id, info: FdSnapshot, raw: Option<usize>) -> Kr<u32> {
        let file = if let Some(raw) = raw {
            let h = duplicate(self.worker(t)?, raw as HANDLE, unsafe {
                GetCurrentProcess()
            })?;
            let file = unsafe { OwnedHandle::from_raw_handle(h) };
            if unsafe { GetFileType(h) } != FILE_TYPE_DISK {
                return Err(INVALID_RIGHT);
            }
            Some(file)
        } else {
            None
        };
        let id = self.port(Port::default());
        self.fileports.insert(id, Fileport { info, file });
        Ok(self.space(t).grant(Transfer { id, kind: 17 }))
    }

    pub(super) fn open_fileport(&self, t: Id, name: u32) -> Kr<Reply> {
        let Right::Port {
            object, sends: 1.., ..
        } = self.tasks[&t].space.get(name)?
        else {
            return Err(INVALID_RIGHT);
        };
        let fp = self.fileports.get(object).ok_or(INVALID_RIGHT)?;
        let handle = if let Some(file) = &fp.file {
            Some(duplicate(
                unsafe { GetCurrentProcess() },
                file.as_raw_handle(),
                self.worker(t)?,
            )? as usize)
        } else {
            None
        };
        Ok(Reply::File(fp.info.clone(), handle))
    }

    pub(super) fn collect_fileports(&mut self) {
        if self.fileports.is_empty()
            && self.audit_ports.is_empty()
            && self.memory_entries.is_empty()
            && self.io_ports.is_empty()
            && self.display.port_ids().next().is_none()
        {
            return;
        }
        let mut dead: BTreeSet<_> = self
            .fileports
            .keys()
            .chain(self.audit_ports.keys())
            .chain(self.memory_entries.keys())
            .chain(self.io_ports.iter())
            .chain(self.display.port_ids())
            .copied()
            .collect();
        for task in self.tasks.values() {
            for id in task.stashed() {
                dead.remove(id);
            }
            for id in task.space.names.values().filter_map(Right::object) {
                dead.remove(&id);
            }
            if dead.is_empty() {
                return;
            }
        }
        for msg in self.ports.values().flat_map(|p| &p.queue) {
            for (_, right) in &msg.transfers {
                dead.remove(&right.id);
            }
            if dead.is_empty() {
                return;
            }
        }
        self.kill(dead);
    }
}
