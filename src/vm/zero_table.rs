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
    // Only ordinary executable file mappings may be read by a background
    // translator. Keep the launcher's private pages, fixups and keys local.
    pub(crate) fn code_files(&self) -> Vec<(u64, u64, Arc<super::MappedFile>, u64)> {
        self.lazy_files
            .values()
            .filter_map(|file| {
                let region = self.regions.containing(file.base)?;
                if region.prot & super::PROT_EXEC == 0 || file.fixups.is_some() || file.cow {
                    return None;
                }
                Some((
                    file.base,
                    file.size.min(region.end() - file.base),
                    file.file.clone(),
                    file.file_offset,
                ))
            })
            .collect()
    }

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

    // The JIT embeds the address of the page table. Keep its address across
    // exec, but discard every entry from the old address space, including
    // cached read-only views of lazy mappings. Only private pages were ever
    // written. Rebuild writable entries and fault read-only ones in on use.
    pub(crate) fn replace_for_exec(&mut self, mut next: Self) {
        if let Some(template) = &self.page_table.template {
            for (index, &bits) in template.private.iter().enumerate() {
                let mut remaining = bits;
                while remaining != 0 {
                    let page = index * 64 + remaining.trailing_zeros() as usize;
                    // SAFETY: Each bit denotes a writable, private HOST_PAGE
                    // in this view. No translated code is running during exec.
                    unsafe {
                        self.page_table.base.add(page * SLOTS).write_bytes(0, SLOTS);
                    }
                    remaining &= remaining - 1;
                }
            }
            self.page_table.read_only.clear();
            for (&vpn, entry) in &next.pages {
                self.page_table.set(vpn, entry.fast_rw_ptr());
            }
            std::mem::swap(&mut self.page_table, &mut next.page_table);
        }
        *self = next;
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
    fn exec_rechecks_translated_words_and_rebuilds_inline_mappings() {
        use crate::commpage::HostClock;
        use crate::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
        use crate::vm::PROT_EXEC;

        const TEXT: u64 = 0x1_0000_0000;
        const DATA: u64 = TEXT + 4 * PAGE;
        const RX: u32 = PROT_READ | PROT_EXEC;
        let clock = HostClock::new();
        let load = |vm: &mut VmSpace, add: u32, value: u64| {
            vm.map_anon_fixed(TEXT, 3 * PAGE, RX, RX).unwrap();
            vm.map_anon_fixed(DATA, PAGE, RW, RW).unwrap();
            assert!(vm.write_u64(DATA, value));
            for (pc, word) in [
                (TEXT, 0xf940_0020),            // ldr x0, [x1]
                (TEXT + 4, 0xd400_1001),        // svc #0x80
                (TEXT + PAGE - 4, 0xd503_201f), // nop
                (TEXT + PAGE, add),
                (TEXT + PAGE + 4, 0xd400_1001),
                (TEXT + 2 * PAGE, 0xd400_1001),
            ] {
                assert!(vm.write_bytes_force(pc, &word.to_le_bytes()));
            }
        };
        let mut vm = VmSpace::with_page_table(ZeroTable::create().unwrap());
        load(&mut vm, 0x9100_0400, 42); // add x0, x0, #1
        vm.map_anon_fixed(HIGH, PAGE, PROT_READ, PROT_READ).unwrap();
        assert!(vm.jit_read_bytes(HIGH, &mut [0; 4]));
        assert_ne!(entry(&vm, HIGH), 0);
        let table = vm.page_table_ptr();
        let mut cpu = DynarmicCpu::new_for_proxy(&mut vm, &clock).unwrap();
        let run = |cpu: &mut DynarmicCpu, vm: &mut VmSpace, pc| {
            let mut ctx = ThreadContext {
                pc,
                ..Default::default()
            };
            ctx.x[1] = DATA;
            let exit = cpu.run_until_event(vm, &clock, &mut ctx);
            (exit, ctx.x[0])
        };
        let crossing = TEXT + PAGE - 4;
        let removed = TEXT + 2 * PAGE;
        assert_eq!(run(&mut cpu, &mut vm, TEXT), (StepExit::Svc(0x80), 42));
        assert_eq!(run(&mut cpu, &mut vm, crossing), (StepExit::Svc(0x80), 1));
        assert_eq!(run(&mut cpu, &mut vm, removed).0, StepExit::Svc(0x80));

        let mut next = vm.for_exec();
        load(&mut next, 0x9100_0800, 99); // add x0, x0, #2
        next.protect(removed, PAGE, PROT_READ).unwrap();
        vm.replace_for_exec(next);
        assert_eq!(vm.page_table_ptr(), table);
        assert_eq!(entry(&vm, HIGH), 0);
        assert!(cpu.reuse_after_exec(&mut vm).unwrap());
        assert_eq!(run(&mut cpu, &mut vm, TEXT), (StepExit::Svc(0x80), 99));
        assert_eq!(run(&mut cpu, &mut vm, crossing), (StepExit::Svc(0x80), 2));
        assert!(
            matches!(run(&mut cpu, &mut vm, removed).0, StepExit::MemFault { pc, .. } if pc == removed)
        );
        assert!(!cpu.reuse_after_exec(&mut vm).unwrap());
    }

    #[test]
    fn speculative_blocks_are_not_exported_until_demanded() {
        use crate::commpage::HostClock;
        use crate::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
        use crate::shared::SharedMapping;
        use crate::vm::PROT_EXEC;
        use wsm_dynarmic_sys as ffi;

        const BASE: u64 = 0x1_8000_0000;
        let cache = SharedMapping::create(20 << 20).unwrap();
        let ptr = cache.page_ptr(0).cast();
        let clock = HostClock::new();
        let mut vm = VmSpace::with_page_table(ZeroTable::create().unwrap());
        let rx = PROT_EXEC | PROT_READ;
        vm.map_anon_fixed(BASE, PAGE, rx, rx).unwrap();
        for (i, insn) in [0x9100_0400u32, 0x1400_0001, 0xd400_1001]
            .iter()
            .enumerate()
        {
            assert!(vm.write_bytes_force(BASE + 4 * i as u64, &insn.to_le_bytes()));
        }
        let mut profile = [0u64; 4];
        let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
        unsafe { ffi::wsm_dynarmic_set_block_cache(ptr, cache.len() as u32) };
        cpu.pretranslate(&mut vm, &clock, BASE);
        drop(cpu);
        let before = unsafe { ffi::wsm_dynarmic_profile(ptr, profile.as_mut_ptr(), profile.len()) };
        let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
        let mut ctx = ThreadContext {
            pc: BASE,
            ..Default::default()
        };
        let exit = cpu.run_until_event(&mut vm, &clock, &mut ctx);
        let hits = unsafe { ffi::wsm_dynarmic_cache_hits() };
        unsafe { ffi::wsm_dynarmic_set_block_cache(std::ptr::null_mut(), 0) };
        let after = unsafe { ffi::wsm_dynarmic_profile(ptr, profile.as_mut_ptr(), profile.len()) };
        assert_eq!(before, 0);
        assert_eq!(exit, StepExit::Svc(0x80));
        assert_eq!(ctx.x[0], 1);
        assert_eq!(hits, 1);
        assert!(profile[..after].contains(&BASE));
        assert_eq!(
            unsafe { ffi::wsm_dynarmic_profile(ptr, profile.as_mut_ptr(), 0) },
            0
        );
    }

    #[test]
    fn session_blocks_rebind_code_data_and_tls_and_recheck_cross_page_fetches() {
        use crate::commpage::HostClock;
        use crate::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
        use crate::shared::SharedMapping;
        use crate::vm::PROT_EXEC;
        use wsm_dynarmic_sys as ffi;

        const BASE: u64 = 0x1_8000_0000;
        const PC: u64 = BASE + PAGE - 8;
        const DATA: u64 = BASE + 2 * PAGE;
        let cache = SharedMapping::create(20 << 20).unwrap();
        let clock = HostClock::new();
        let run = |value, tls, add: u32, executable: bool| {
            let mut vm = VmSpace::with_page_table(ZeroTable::create().unwrap());
            let rx = PROT_EXEC | PROT_READ;
            vm.map_anon_fixed(BASE, PAGE * 2, rx, rx).unwrap();
            vm.map_anon_fixed(DATA, PAGE, RW, RW).unwrap();
            assert!(vm.write_u64(DATA, value));
            let program = [
                0xd53b_d042, // mrs x2, tpidr_el0
                0xf940_0020, // ldr x0, [x1]
                add,
                0x9400_0002, // bl +8
                0xd400_1001, // svc #0x80
                0x9100_0400, // add x0, x0, #1
                0xd65f_03c0, // ret
            ];
            for (i, word) in program.iter().enumerate() {
                assert!(vm.write_bytes_force(PC + i as u64 * 4, &word.to_le_bytes()));
            }
            if !executable {
                vm.protect(BASE + PAGE, PAGE, PROT_READ).unwrap();
            }
            let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
            let mut ctx = ThreadContext {
                pc: PC,
                tpidr_el0: tls,
                ..Default::default()
            };
            ctx.x[1] = DATA;
            unsafe {
                ffi::wsm_dynarmic_set_block_cache(cache.page_ptr(0).cast(), cache.len() as u32);
            }
            let exit = cpu.run_until_event(&mut vm, &clock, &mut ctx);
            let hits = unsafe { ffi::wsm_dynarmic_cache_hits() };
            unsafe { ffi::wsm_dynarmic_set_block_cache(std::ptr::null_mut(), 0) };
            (exit, ctx.x[0], hits)
        };
        let add = 0x8b02_0000; // add x0, x0, x2
        assert_eq!(run(10, 20, add, true), (StepExit::Svc(0x80), 31, 0));
        assert_eq!(run(33, 40, add, true), (StepExit::Svc(0x80), 74, 2));
        assert_eq!(run(33, 10, 0xcb02_0000, true), (StepExit::Svc(0x80), 24, 1));
        assert!(
            matches!(run(33, 10, add, false).0, StepExit::MemFault { pc, .. } if pc == BASE + PAGE)
        );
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
