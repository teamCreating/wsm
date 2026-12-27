//! One anonymous zero-filled section per boot. Every address space maps
//! its own read-only view and privately copies only the host pages it uses.
//! Mapping the entire section with FILE_MAP_COPY would charge the full
//! 256 MiB per worker against the Windows commit limit at map time.

use super::{GUEST_PAGE_SHIFT, GUEST_VA_MAX, PageTable, VmSpace};
use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{DuplicateHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READWRITE, PAGE_WRITECOPY,
    VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const BYTES: usize = (GUEST_VA_MAX as usize >> GUEST_PAGE_SHIFT) * size_of::<*mut c_void>();
const HOST_PAGE: usize = 4096; // Windows x64 normal pages
const SLOTS: usize = HOST_PAGE / size_of::<*mut c_void>();

pub(super) struct ZeroTable {
    section: Arc<OwnedHandle>,
    private: Box<[u64]>,
}

fn duplicate(section: &OwnedHandle, process: RawHandle) -> Option<RawHandle> {
    let mut copy = ptr::null_mut();
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            section.as_raw_handle(),
            process,
            &mut copy,
            FILE_MAP_READ,
            0,
            0,
        )
    };
    (ok != 0).then_some(copy)
}

impl ZeroTable {
    pub(super) fn create() -> Option<PageTable> {
        let raw = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                BYTES as u32,
                ptr::null(),
            )
        };
        if raw.is_null() {
            return None;
        }
        // Discard the original handle so no process retains write access
        // to the template. All actual entries contain process-local pointers.
        let section = unsafe { OwnedHandle::from_raw_handle(raw) };
        let read = duplicate(&section, unsafe { GetCurrentProcess() })?;
        drop(section);
        Self::map(Arc::new(unsafe { OwnedHandle::from_raw_handle(read) }))
    }

    fn map(section: Arc<OwnedHandle>) -> Option<PageTable> {
        let view = unsafe { MapViewOfFile(section.as_raw_handle(), FILE_MAP_READ, 0, 0, BYTES) };
        if view.Value.is_null() {
            return None;
        }
        Some(PageTable {
            base: view.Value.cast(),
            address_bits: GUEST_VA_MAX.ilog2() as usize,
            read_only: Default::default(),
            template: Some(Self {
                section,
                private: vec![0; BYTES / HOST_PAGE / 64].into_boxed_slice(),
            }),
        })
    }

    pub(super) fn writable(&mut self, vpn: usize, slot: *mut *mut c_void, clear: bool) -> bool {
        let page = vpn / SLOTS;
        let word = &mut self.private[page / 64];
        let mask = 1 << (page % 64);
        if *word & mask != 0 {
            return true;
        }
        // A never-written page has only null entries, so clearing is a
        // no-op. If committing a private page fails, leave those entries
        // null and let the VM callbacks handle them. Published entries are
        // always writable above, even during invalidation under pressure.
        if clear {
            return false;
        }
        let first = unsafe { slot.sub(vpn % SLOTS) };
        let mut old = 0;
        if unsafe { VirtualProtect(first.cast(), HOST_PAGE, PAGE_WRITECOPY, &mut old) } == 0 {
            return false;
        }
        *word |= mask;
        true
    }
}

impl VmSpace {
    pub(crate) fn duplicate_zero_table(&self, child: RawHandle) -> Option<usize> {
        let table = self.page_table.template.as_ref()?;
        duplicate(&table.section, child).map(|h| h as usize)
    }

    /// # Safety
    /// A supplied handle must be the owned read-only duplicate of the zero
    /// template created by the parent in this worker, never guest input.
    pub(crate) unsafe fn for_worker(handle: Option<usize>) -> Self {
        let table = handle
            .filter(|&raw| raw != 0 && raw <= u32::MAX as usize)
            .and_then(|raw| {
                ZeroTable::map(Arc::new(unsafe { OwnedHandle::from_raw_handle(raw as _) }))
            })
            .unwrap_or_else(PageTable::small);
        Self::with_page_table(table)
    }

    pub(crate) fn for_exec(&self) -> Self {
        let table = self
            .page_table
            .template
            .as_ref()
            .and_then(|template| ZeroTable::map(Arc::clone(&template.section)))
            .unwrap_or_else(PageTable::small);
        Self::with_page_table(table)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::{
        GUEST_PAGE_SIZE as PAGE, PAGE_TABLE_ADDR_BITS, PROT_NONE, PROT_READ, PROT_WRITE,
    };

    const RW: u32 = PROT_READ | PROT_WRITE;
    const HIGH: u64 = GUEST_VA_MAX - PAGE;

    fn entry(vm: &VmSpace, addr: u64) -> usize {
        let slot = vm.page_table.slot(addr >> GUEST_PAGE_SHIFT).unwrap();
        unsafe { (*slot).addr() }
    }

    fn private_pages(vm: &VmSpace) -> u32 {
        vm.page_table
            .template
            .as_ref()
            .unwrap()
            .private
            .iter()
            .map(|w| w.count_ones())
            .sum()
    }

    #[test]
    fn high_page_entries_are_private_across_spawn_and_exec() {
        let mut parent = VmSpace::with_page_table(ZeroTable::create().unwrap());
        assert_eq!(parent.page_table_address_bits(), 39);
        assert!(parent.page_table.slot(GUEST_VA_MAX / PAGE).is_none());
        assert_eq!(entry(&parent, HIGH), 0);
        parent.map_anon_fixed(HIGH, PAGE, PROT_NONE, RW).unwrap();
        assert_eq!(private_pages(&parent), 0);
        parent.protect(HIGH, PAGE, RW).unwrap();
        assert!(parent.write_u64(HIGH, 42));
        assert_ne!(entry(&parent, HIGH), 0);
        assert_eq!(private_pages(&parent), 1);

        let copy = parent
            .duplicate_zero_table(unsafe { GetCurrentProcess() })
            .unwrap();
        let mut child = unsafe { VmSpace::for_worker(Some(copy)) };
        assert_eq!(entry(&child, HIGH), 0);
        child.map_anon_fixed(HIGH - PAGE, PAGE * 2, RW, RW).unwrap();
        assert_eq!(private_pages(&child), 1);
        assert_ne!(entry(&child, HIGH), entry(&parent, HIGH));
        assert!(child.write_u64(HIGH, 99));
        assert_eq!(parent.read_u64(HIGH), Some(42));
        parent.unmap(HIGH, PAGE);
        assert_eq!(entry(&parent, HIGH), 0);
        assert_eq!(child.read_u64(HIGH), Some(99));
        drop(parent);

        let mut next = child.for_exec();
        assert_eq!(entry(&next, HIGH), 0);
        next.map_anon_fixed(HIGH, PAGE, PROT_READ, RW).unwrap();
        assert_eq!(private_pages(&next), 0);
        let mut bytes = [1; 8];
        assert!(next.jit_read_bytes(HIGH, &mut bytes));
        assert_eq!(bytes, [0; 8]);
        assert_eq!(entry(&next, HIGH) & 1, 1);
        assert!(!next.write_u64(HIGH, 1));
        next.protect(HIGH, PAGE, PROT_NONE).unwrap();
        assert_eq!(entry(&next, HIGH), 0);
        assert!(!next.jit_read_bytes(HIGH, &mut bytes));
        assert_eq!(child.read_u64(HIGH), Some(99));
    }

    #[test]
    fn missing_template_keeps_high_address_callbacks_and_permissions() {
        let mut vm = unsafe { VmSpace::for_worker(None) };
        assert_eq!(vm.page_table_address_bits(), PAGE_TABLE_ADDR_BITS);
        assert!(vm.page_table.slot(HIGH / PAGE).is_none());
        vm.map_anon_fixed(HIGH, PAGE, RW, RW).unwrap();
        assert!(vm.write_u64(HIGH, 42));
        vm.protect(HIGH, PAGE, PROT_READ).unwrap();
        assert!(!vm.write_u64(HIGH, 0));
        let mut bytes = [0; 8];
        assert!(vm.jit_read_bytes(HIGH, &mut bytes));
        assert_eq!(u64::from_le_bytes(bytes), 42);
        vm.unmap(HIGH, PAGE);
        assert!(!vm.jit_read_bytes(HIGH, &mut bytes));
    }
}
