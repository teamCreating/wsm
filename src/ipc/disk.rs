//! One sparse memory disk per session. No host devices or paths are opened.
use super::{Client, Reply, Request};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) const CAPACITY: u32 = 512 * 1024 * 1024;
const PAGE: usize = 16384;
pub(crate) const MAX_IO: usize = 65536;

/// The session's single virtual APFS volume. The slot is zero-based in the
/// container, while the BSD slice number starts at one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Volume {
    pub uuid: [u8; 16],
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Container {
    pub uuid: String,
    pub volume: Option<Volume>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SpaceInfo {
    pub used: u64,
    pub max_volumes: u32,
    pub has_volume: bool,
}

/// Pending IOService matching registration, from device (1) to volume (6).
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Match {
    pub wake: u32,
    pub stage: u32,
    pub publish: bool,
    pub reference: Vec<u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Operation {
    Attach([u8; 16]),
    Publish,
    Status,
    Container,
    Space,
    CreateVolume(Volume),
    Read(u32, u32),
    Write(u32, Vec<u8>),
    Unmap(Vec<(u64, u64)>),
}

#[derive(Default)]
pub(super) struct RamDisk {
    uuid: Option<[u8; 16]>,
    published: bool,
    volume: Option<Volume>,
    pages: BTreeMap<usize, Box<[u8; PAGE]>>,
}

impl RamDisk {
    fn apfs_block(&self, index: u64) -> Option<&[u8]> {
        let off = usize::try_from(index).ok()?.checked_mul(4096)?;
        let page = self.pages.get(&(off / PAGE))?;
        page.get(off % PAGE..off % PAGE + 4096)
    }

    // Find the ephemeral space manager through the checkpoint map of the
    // guest's current NX superblock. Only contiguous descriptor rings and
    // a single physical store are supported by the session memory disk.
    fn apfs_space(&self) -> Option<SpaceInfo> {
        fn u32_at(b: &[u8], at: usize) -> u32 {
            u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
        }
        fn u64_at(b: &[u8], at: usize) -> u64 {
            u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
        }
        self.container()?;
        let nx = self.apfs_block(0)?;
        let total = u64_at(nx, 40);
        let xid = u64_at(nx, 16);
        let ring = u32_at(nx, 104);
        let start = u64_at(nx, 112);
        let first = u32_at(nx, 136);
        let count = u32_at(nx, 140);
        let oid = u64_at(nx, 152);
        let max_volumes = u32_at(nx, 180);
        if first >= ring
            || count > ring
            || start.checked_add(u64::from(ring))? > total
            || !(1..=100).contains(&max_volumes)
        {
            return None;
        }
        for i in 0..count {
            let block = start + u64::from((first + i) % ring);
            let map = self.apfs_block(block)?;
            if u32_at(map, 24) & 0xffff != 12 || u64_at(map, 16) != xid {
                continue;
            }
            let n = u32_at(map, 36) as usize;
            for entry in map.get(40..40 + 40 * n)?.chunks_exact(40) {
                if u32_at(entry, 0) & 0xffff != 5 || u64_at(entry, 24) != oid {
                    continue;
                }
                let address = u64_at(entry, 32);
                if address >= total || u32_at(entry, 8) < 80 {
                    return None;
                }
                let sm = self.apfs_block(address)?;
                if u32_at(sm, 24) & 0xffff != 5
                    || u64_at(sm, 8) != oid
                    || u64_at(sm, 16) != xid
                    || u32_at(sm, 32) != 4096
                    || u64_at(sm, 48) != total
                {
                    return None;
                }
                let used = total.checked_sub(u64_at(sm, 72))? * 4096;
                return Some(SpaceInfo {
                    used,
                    max_volumes,
                    has_volume: self.volume.is_some(),
                });
            }
        }
        None
    }

    fn container(&self) -> Option<[u8; 16]> {
        let block = self.pages.get(&0)?;
        // APFS NX superblock on the physical store, written by newfs_apfs.
        let size = u32::from_le_bytes(block[36..40].try_into().ok()?);
        let blocks = u64::from_le_bytes(block[40..48].try_into().ok()?);
        let uuid: [u8; 16] = block[72..88].try_into().ok()?;
        (&block[32..36] == b"NXSB"
            && size == 4096
            && blocks == u64::from(CAPACITY / size)
            && uuid != [0; 16])
            .then_some(uuid)
    }

    pub(super) fn stage(&self) -> u32 {
        if self.container().is_some() {
            return 5 + u32::from(self.volume.is_some());
        }
        u32::from(self.uuid.is_some()) + u32::from(self.published)
    }

    pub(super) fn execute(&mut self, op: Operation, uid: u32) -> Result<Reply, u32> {
        if matches!(op, Operation::Status) {
            return Ok(Reply::Value(Ok(self.stage())));
        }
        if matches!(op, Operation::Container) {
            let uuid = self.container().ok_or(6u32)?;
            return Ok(Reply::DiskContainer(Container {
                uuid: wsm_fwprep::cache::dsc::format_uuid(&uuid).to_ascii_uppercase(),
                volume: self.volume.clone(),
            }));
        }
        if matches!(op, Operation::Publish) && matches!(uid, 0 | 271) {
            self.uuid.ok_or(6u32)?;
            self.published = true;
            return Ok(Reply::Value(Ok(0)));
        }
        if uid != 0 {
            return Err(1);
        }
        if let Operation::Attach(uuid) = op {
            if self.uuid.is_some() {
                return Err(16);
            }
            self.uuid = Some(uuid);
            return Ok(Reply::Value(Ok(3)));
        }
        if !self.published {
            return Err(6);
        }
        if matches!(op, Operation::Space) {
            return Ok(Reply::DiskSpace(self.apfs_space().ok_or(6u32)?));
        }
        if let Operation::CreateVolume(volume) = op {
            let info = self.apfs_space().ok_or(6u32)?;
            if volume.uuid == [0; 16]
                || volume.name.is_empty()
                || volume.name.len() > 255
                || volume.name.contains(['/', '\0'])
                || self.container() == Some(volume.uuid)
            {
                return Err(22);
            }
            // Only the first slot of an empty, single-volume RAM container
            // is supported. Never replace an existing on-disk file system.
            if info.has_volume
                || info.max_volumes != 1
                || self.apfs_block(0).unwrap()[184..192] != [0; 8]
            {
                return Err(16);
            }
            if info.used >= u64::from(CAPACITY) {
                return Err(28);
            }
            self.volume = Some(volume);
            return Ok(Reply::Value(Ok(0)));
        }
        if let Operation::Unmap(extents) = op {
            if extents.len() > 1024
                || extents.iter().any(|&(off, len)| {
                    off.checked_add(len)
                        .is_none_or(|end| end > u64::from(CAPACITY))
                })
            {
                return Err(22);
            }
            for (off, len) in extents {
                if off < 4096 && len > 0 {
                    self.volume = None;
                }
                let mut start = off as usize;
                let end = start + len as usize;
                while start < end {
                    let index = start / PAGE;
                    let base = index * PAGE;
                    let next = end.min(base + PAGE);
                    if start == base && next == base + PAGE {
                        self.pages.remove(&index);
                    } else if let Some(page) = self.pages.get_mut(&index) {
                        page[start - base..next - base].fill(0);
                    }
                    start = next;
                }
            }
            return Ok(Reply::DiskData(Vec::new()));
        }
        let (offset, len) = match &op {
            Operation::Read(off, n) => (*off as usize, *n as usize),
            Operation::Write(off, bytes) => (*off as usize, bytes.len()),
            _ => unreachable!(),
        };
        if len > MAX_IO || offset + len > CAPACITY as usize {
            return Err(22);
        }
        if matches!(op, Operation::Write(..)) && offset < 4096 && len > 0 {
            self.volume = None;
        }
        let mut buf = match &op {
            Operation::Read(..) => vec![0; len],
            _ => Vec::new(),
        };
        let mut pos = 0;
        while pos < len {
            let index = (offset + pos) / PAGE;
            let within = (offset + pos) % PAGE;
            let n = (PAGE - within).min(len - pos);
            if let Operation::Write(_, src) = &op {
                let page = self
                    .pages
                    .entry(index)
                    .or_insert_with(|| Box::new([0; PAGE]));
                page[within..within + n].copy_from_slice(&src[pos..pos + n]);
            } else if let Some(page) = self.pages.get(&index) {
                buf[pos..pos + n].copy_from_slice(&page[within..within + n]);
            }
            pos += n;
        }
        Ok(Reply::DiskData(buf))
    }
}

impl Client {
    pub(crate) fn apfs_space(&mut self) -> Option<SpaceInfo> {
        match self.call(Request::Disk(Operation::Space)) {
            Reply::DiskSpace(info) => Some(info),
            _ => None,
        }
    }

    pub(crate) fn create_apfs_volume(&mut self, volume: Volume) -> Result<u32, u32> {
        self.value(Request::Disk(Operation::CreateVolume(volume)))
    }

    pub(crate) fn arm_disk_match(&mut self, iterator: u32, reg: &Match) -> Result<bool, u32> {
        self.value(Request::DiskMatch(iterator, reg.clone()))
            .map(|n| n != 0)
    }

    pub(crate) fn disk_stage(&mut self) -> u32 {
        self.value(Request::Disk(Operation::Status))
            .unwrap_or_default()
    }

    pub(crate) fn disk_container(&mut self) -> Option<Container> {
        match self.call(Request::Disk(Operation::Container)) {
            Reply::DiskContainer(info) => Some(info),
            _ => None,
        }
    }

    pub(crate) fn publish_disk(&mut self) -> Result<u32, u32> {
        self.value(Request::Disk(Operation::Publish))
    }

    pub(crate) fn attach_disk(&mut self, uuid: [u8; 16]) -> Result<u32, u32> {
        self.value(Request::Disk(Operation::Attach(uuid)))
    }

    pub(crate) fn disk_io(&mut self, op: Operation) -> Result<Vec<u8>, i32> {
        match self.call(Request::Disk(op)) {
            Reply::DiskData(buf) => Ok(buf),
            Reply::Value(Err(err)) => Err(err as i32),
            _ => Err(5),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Operation::*;
    use super::*;
    use crate::ipc::{Credentials, kernel::Kernel, message::word};
    use std::sync::Arc;

    #[test]
    fn sparse_disk_is_shared_bounded_and_session_local() {
        let kernel = Arc::new(Kernel::default());
        let mut controller = Client::local(kernel.clone());
        let mut io = Client::local(kernel.clone());
        let mut user = Client::local(kernel);
        user.credentials(Credentials {
            user: [501; 3],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(user.attach_disk([0; 16]), Err(1));
        assert_eq!(io.publish_disk(), Err(6));
        assert_eq!(controller.attach_disk([1; 16]), Ok(3));
        assert_eq!(controller.attach_disk([2; 16]), Err(16));
        assert_eq!(io.disk_io(Read(0, 1)), Err(6));
        assert_eq!(user.publish_disk(), Err(1));
        assert_eq!(controller.publish_disk(), Ok(0));
        assert_eq!(user.disk_io(Read(0, 1)), Err(1));
        assert_eq!(user.disk_io(Write(0, vec![1])), Err(1));
        let offset = PAGE as u32 - 1;
        io.disk_io(Write(offset, vec![1, 2, 3])).unwrap();
        assert_eq!(
            controller.disk_io(Read(offset - 1, 5)).unwrap(),
            [0, 1, 2, 3, 0]
        );
        let span = (u64::from(offset) + 1, 1);
        assert_eq!(io.disk_io(Unmap(vec![span, (u64::MAX, 1)])), Err(22));
        assert_eq!(controller.disk_io(Read(offset, 3)).unwrap(), [1, 2, 3]);
        io.disk_io(Unmap(vec![span])).unwrap();
        assert_eq!(controller.disk_io(Read(offset, 3)).unwrap(), [1, 0, 3]);
        io.disk_io(Unmap(vec![(0, u64::from(CAPACITY))])).unwrap();
        assert_eq!(controller.disk_io(Read(offset, 3)).unwrap(), [0; 3]);
        assert_eq!(io.disk_io(Read(CAPACITY - 2, 2)).unwrap(), [0; 2]);
        assert_eq!(io.disk_io(Write(CAPACITY - 1, vec![1, 2])), Err(22));
        assert_eq!(io.disk_io(Read(0, MAX_IO as u32 + 1)), Err(22));
        assert_eq!(Client::local(Arc::new(Kernel::default())).disk_stage(), 0);
    }

    #[test]
    fn apfs_container_follows_the_guest_superblock() {
        let mut disk = Client::local(Arc::new(Kernel::default()));
        disk.attach_disk([1; 16]).unwrap();
        disk.publish_disk().unwrap();
        let mut header = vec![0; 4096];
        header[32..36].copy_from_slice(b"NXSB");
        header[36..40].copy_from_slice(&4096u32.to_le_bytes());
        header[72..88].fill(0xab);
        disk.disk_io(Write(0, header.clone())).unwrap();
        assert_eq!(disk.disk_container(), None);
        header[40..48].copy_from_slice(&u64::from(CAPACITY / 4096).to_le_bytes());
        disk.disk_io(Write(0, header)).unwrap();
        assert_eq!(
            disk.disk_container().as_ref().map(|c| c.uuid.as_str()),
            Some("ABABABAB-ABAB-ABAB-ABAB-ABABABABABAB")
        );
        disk.disk_io(Unmap(vec![(0, 4096)])).unwrap();
        assert_eq!(disk.disk_stage(), 2);
        assert_eq!(disk.disk_container(), None);
    }

    #[test]
    fn apfs_checkpoint_space_and_volume_follow_the_current_store() {
        let kernel = Arc::new(Kernel::default());
        let mut disk = Client::local(kernel.clone());
        let mut peer = Client::local(kernel);
        disk.attach_disk([1; 16]).unwrap();
        disk.publish_disk().unwrap();
        let mut nx = vec![0; 4096];
        let total = u64::from(CAPACITY / 4096);
        let put32 =
            |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        let put64 =
            |b: &mut [u8], at: usize, v: u64| b[at..at + 8].copy_from_slice(&v.to_le_bytes());
        nx[32..36].copy_from_slice(b"NXSB");
        nx[72..88].fill(0xbb);
        put32(&mut nx, 36, 4096);
        put64(&mut nx, 40, total);
        put64(&mut nx, 16, 23);
        // Ring starts at block 1, wraps from block 2 to map at block 1.
        put32(&mut nx, 104, 2);
        put64(&mut nx, 112, 1);
        put32(&mut nx, 136, 1);
        put32(&mut nx, 140, 2);
        put64(&mut nx, 152, 77);
        put32(&mut nx, 180, 1);
        disk.disk_io(Write(0, nx)).unwrap();
        assert_eq!(disk.apfs_space(), None);
        let mut map = vec![0; 4096];
        put64(&mut map, 16, 23);
        put32(&mut map, 24, 12);
        put32(&mut map, 36, 1);
        put32(&mut map, 40, 5);
        put32(&mut map, 48, 4096);
        put64(&mut map, 64, 77);
        put64(&mut map, 72, 5);
        disk.disk_io(Write(4096, map)).unwrap();
        let mut sm = vec![0; 4096];
        put64(&mut sm, 8, 77);
        put64(&mut sm, 16, 22);
        put32(&mut sm, 24, 5);
        put32(&mut sm, 32, 4096);
        put64(&mut sm, 48, total);
        put64(&mut sm, 72, total - 430);
        disk.disk_io(Write(5 * 4096, sm)).unwrap();
        assert_eq!(disk.apfs_space(), None); // old transaction
        disk.disk_io(Write(5 * 4096 + 16, 23u64.to_le_bytes().to_vec()))
            .unwrap();
        assert_eq!(
            disk.apfs_space(),
            Some(SpaceInfo {
                used: 430 * 4096,
                max_volumes: 1,
                has_volume: false
            })
        );
        let volume = Volume {
            uuid: [2; 16],
            name: "Test".into(),
        };
        peer.credentials(Credentials {
            user: [501; 3],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(peer.create_apfs_volume(volume.clone()), Err(1));
        assert_eq!(disk.create_apfs_volume(volume.clone()), Ok(0));
        assert_eq!(disk.create_apfs_volume(volume.clone()), Err(16));
        assert_eq!(peer.disk_stage(), 6);
        assert_eq!(peer.disk_container().unwrap().volume, Some(volume));
        assert!(disk.apfs_space().unwrap().has_volume);
        disk.disk_io(Write(5 * 4096 + 72, (total + 1).to_le_bytes().to_vec()))
            .unwrap();
        assert_eq!(disk.apfs_space(), None);
        disk.disk_io(Unmap(vec![(0, 4096)])).unwrap();
        assert_eq!(peer.disk_stage(), 2);
        assert_eq!(peer.disk_container(), None);
    }

    #[test]
    fn matching_iterator_wakes_once_when_media_appears() {
        let kernel = Arc::new(Kernel::default());
        let mut disk = Client::local(kernel.clone());
        let mut listener = Client::local(kernel);
        let iterator = listener.io_port().unwrap();
        let wake = listener.allocate(1).unwrap();
        let reg = Match {
            stage: 2,
            wake,
            publish: false,
            reference: vec![0, 0x123456789, 42],
        };
        assert_eq!(listener.arm_disk_match(iterator, &reg), Ok(false));
        disk.attach_disk([1; 16]).unwrap();
        assert_eq!(listener.peek_port(wake), Ok(None));
        disk.credentials(Credentials {
            user: [271; 3],
            ..Default::default()
        })
        .unwrap();
        disk.publish_disk().unwrap();
        let Reply::Message(packet, _, true) =
            listener.call(Request::Receive(wake, 128, Some(0), 0))
        else {
            panic!("missing notification");
        };
        assert_eq!(word(&packet.bytes, 8), iterator);
        assert_eq!(word(&packet.bytes, 20), 53);
        assert_eq!(word(&packet.bytes, 28), 101);
        assert_eq!(&packet.bytes[40..48], &reg.reference[1].to_le_bytes());
        listener.call(Request::FinishReceive(true));
        assert_eq!(listener.refs(iterator, 0), Ok(2));
        listener.deallocate(iterator);
        assert_eq!(listener.arm_disk_match(iterator, &reg), Ok(true));
        assert_eq!(listener.peek_port(wake), Ok(None));
        assert_eq!(disk.disk_io(Read(0, 1)), Err(1));
    }
}
