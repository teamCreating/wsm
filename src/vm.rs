//! Unified 16 KiB guest virtual memory manager for WSM.
//!
//! Decouples Apple Silicon's 16 KiB (`0x4000`) guest page granularity from Windows' 64 KiB
//! allocation granularity and maintains a demand-zero host page table for
//! `x86sim/dynarmic` inline fast-path accesses.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::c_void;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

#[cfg(all(windows, target_arch = "x86_64"))]
use crate::shared::SharedMapping;

#[cfg(all(windows, target_arch = "x86_64"))]
mod cache_fixups;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use cache_fixups::CacheFixups;
#[cfg(all(windows, target_arch = "x86_64"))]
mod zero_table;

pub const GUEST_PAGE_SHIFT: usize = 14;
pub const GUEST_PAGE_SIZE: u64 = 1 << GUEST_PAGE_SHIFT; // 16 KiB (0x4000)
pub const GUEST_PAGE_MASK: u64 = GUEST_PAGE_SIZE - 1;

// Keep the hot executable, dyld, stack and heap ranges in the inline lookup.
// Dynarmic checks this bound before indexing (silently_mirror_page_table=false).
// Higher VAs, including the commpage, use the regular checked memory callbacks.
pub const PAGE_TABLE_ADDR_BITS: usize = 35; // 32 GiB fast path
pub const PAGE_TABLE_ENTRIES: usize = 1 << (PAGE_TABLE_ADDR_BITS - GUEST_PAGE_SHIFT); // 2M entries
pub const PAGE_TABLE_BYTES: usize = PAGE_TABLE_ENTRIES * std::mem::size_of::<*mut c_void>(); // 16 MiB

pub const GUEST_VA_MIN: u64 = 0x1_0000_0000; // Above __PAGEZERO (4 GiB)
pub const GUEST_VA_MAX: u64 = 1 << 39; // arm64 macOS user VA, including XZM reservations

#[repr(align(16))]
struct ZeroPage([u8; GUEST_PAGE_SIZE as usize]);
static ZERO_PAGE: ZeroPage = ZeroPage([0; GUEST_PAGE_SIZE as usize]);
const HIGH_ALLOC_END: u64 = 0x30_0000_0000;

pub const DEFAULT_ALLOC_START: u64 = 0x3_1000_0000;
pub const DEFAULT_ALLOC_END: u64 = 0x4_0000_0000;
pub const HEAP_ALLOC_START: u64 = 0x5_0000_0000;
pub const HEAP_ALLOC_END: u64 = 0x7_8000_0000;
pub const COMMPAGE_WINDOW_START: u64 = 0xF_C000_0000;
pub const COMMPAGE_WINDOW_END: u64 = 0x10_0000_0000;
pub const HIGH_ALLOC_START: u64 = 0x10_0000_0000;

pub const MAIN_STACK_TOP: u64 = 0x1_7000_0000;
pub const MAIN_STACK_SIZE: u64 = 8 * 1024 * 1024; // 8 MiB
pub const MAIN_STACK_BASE: u64 = MAIN_STACK_TOP - MAIN_STACK_SIZE;
pub const MAIN_STACK_GUARD: u64 = MAIN_STACK_BASE - GUEST_PAGE_SIZE;

pub const SHARED_REGION_BASE_ARM64: u64 = 0x1_8000_0000;

pub const PROT_NONE: u32 = 0x0;
pub const PROT_READ: u32 = 0x1;
pub const PROT_WRITE: u32 = 0x2;
pub const PROT_EXEC: u32 = 0x4;
const VM_PROT_COPY: u32 = 0x10;
const PROT_ALL: u32 = PROT_READ | PROT_WRITE | PROT_EXEC;
const KERN_INVALID_ADDRESS: i32 = 1;
const KERN_PROTECTION_FAILURE: i32 = 2;
const KERN_NO_ACCESS: i32 = 8;
// Shared-cache mappings are large and mostly untouched during process startup.
// Keep their file backing as a region and create individual PageEntry values
// only when a guest access actually reaches a page.
const DEMAND_FILE_PAGE_THRESHOLD: u64 = 1 << 20;
const READ_LOOKUP_SLOTS: usize = 1024;

fn check_protection(prot: u32, max_prot: u32) -> Result<(), String> {
    if prot & !max_prot != 0 || max_prot & !PROT_ALL != 0 {
        return Err(format!(
            "invalid VM protections {prot:#x} (maximum {max_prot:#x})"
        ));
    }
    Ok(())
}

#[inline]
pub const fn align_down_16k(addr: u64) -> u64 {
    addr & !GUEST_PAGE_MASK
}

#[inline]
pub const fn align_up_16k(addr: u64) -> u64 {
    (addr + GUEST_PAGE_MASK) & !GUEST_PAGE_MASK
}

fn mapping_size(size: u64) -> Option<u64> {
    (size <= GUEST_VA_MAX - GUEST_VA_MIN).then(|| align_up_16k(size.max(GUEST_PAGE_SIZE)))
}

// Find the first address >= start with all masked bits clear, including
// non-contiguous masks. Carry out of the highest conflicting bit.
fn aligned_address(start: u64, mask: u64) -> Option<u64> {
    let mut addr = start;
    while addr & mask != 0 {
        let bit = 1u64 << (63 - (addr & mask).leading_zeros());
        addr = (addr & !(bit - 1)).checked_add(bit)?;
    }
    Some(addr)
}

/// Fault recorded when guest code accesses an unmapped or non-permitted page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmFault {
    pub addr: u64,
    pub is_write: bool,
    pub is_exec: bool,
}

/// One leaf of the guest map. Object IDs never contain host addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmRegion {
    pub base: u64,
    pub len: u64,
    pub prot: u32,
    pub max_prot: u32,
    pub offset: u64,
    pub object_id: u64,
    pub shared: bool,
    pub external_pager: bool,
}

impl VmRegion {
    fn end(self) -> u64 {
        self.base + self.len
    }

    fn slice(self, start: u64, end: u64) -> Self {
        debug_assert!(self.base <= start && start < end && end <= self.end());
        Self {
            base: start,
            len: end - start,
            offset: self.offset + (start - self.base),
            ..self
        }
    }
}

/// Object boundaries are independent of demand paging. Keep one entry per
/// mapping or protection run, including reservations without individual PTEs.
#[derive(Clone, Default)]
struct RegionMap {
    entries: BTreeMap<u64, VmRegion>,
    next_id: u64,
    #[cfg(all(windows, target_arch = "x86_64"))]
    sections: std::hash::RandomState,
}

impl RegionMap {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    fn section_id(&self, mapping: &SharedMapping) -> u64 {
        use std::hash::BuildHasher;
        // A section can be opened through multiple handles in this task.
        // Use a task-local opaque ID, separate from sequential private IDs.
        self.sections.hash_one(mapping.name()) | (1 << 63)
    }

    fn containing(&self, addr: u64) -> Option<VmRegion> {
        let (_, region) = self.entries.range(..=addr).next_back()?;
        (addr < region.end()).then_some(*region)
    }

    fn has_executable_pages(&self, start: u64, end: u64) -> bool {
        self.containing(start).is_some_and(|region| region.prot & PROT_EXEC != 0)
            || self.entries.range(start..end).any(|(_, region)| region.prot & PROT_EXEC != 0)
    }

    fn split(&mut self, addr: u64) {
        if let Some(region) = self.containing(addr)
            && addr != region.base
        {
            self.entries
                .insert(region.base, region.slice(region.base, addr));
            self.entries.insert(addr, region.slice(addr, region.end()));
        }
    }

    fn remove(&mut self, start: u64, end: u64) {
        self.split(start);
        self.split(end);
        while let Some((&base, _)) = self.entries.range(start..end).next() {
            self.entries.remove(&base);
        }
    }

    fn replace(&mut self, region: VmRegion) {
        self.remove(region.base, region.end());
        self.entries.insert(region.base, region);
    }

    fn new_region(&mut self, base: u64, len: u64, prot: u32, max_prot: u32) -> VmRegion {
        VmRegion {
            base,
            len,
            prot,
            max_prot,
            offset: 0,
            object_id: self.next_id(),
            shared: false,
            external_pager: false,
        }
    }

    fn edit(&mut self, start: u64, end: u64, mut change: impl FnMut(&mut VmRegion)) {
        self.split(start);
        self.split(end);
        for (_, region) in self.entries.range_mut(start..end) {
            change(region);
        }
        // Rejoin matching neighbours when a protection change is undone.
        let mut key = self
            .entries
            .range(..start)
            .next_back()
            .filter(|(_, region)| region.end() == start)
            .map_or(start, |(&k, _)| k);
        while key < end {
            let Some(&left) = self.entries.get(&key) else {
                break;
            };
            let Some(&right) = self.entries.get(&left.end()) else {
                break;
            };
            if left.object_id == right.object_id
                && left.offset + left.len == right.offset
                && left.prot == right.prot
                && left.max_prot == right.max_prot
                && left.shared == right.shared
                && left.external_pager == right.external_pager
            {
                self.entries.remove(&right.base);
                self.entries.get_mut(&key).unwrap().len += right.len;
            } else {
                key = right.base;
            }
        }
    }

    fn remap(&mut self, src: u64, dst: u64, size: u64, copy: bool, prot: Option<u32>) {
        // Snapshot all source runs first, including overlapping remaps.
        let mut views = Vec::new();
        let mut at = src;
        while at < src + size {
            let region = self.containing(at).expect("validated remap source");
            let mut view = region.slice(at, region.end().min(src + size));
            view.base = dst + (at - src);
            view.prot = prot.unwrap_or(view.prot);
            view.shared = !copy;
            if copy {
                view.object_id = self.next_id();
                view.offset = 0;
                view.external_pager = false;
            }
            views.push(view);
            at += view.len;
        }
        if !copy {
            self.edit(src, src + size, |region| region.shared = true);
        }
        self.remove(dst, dst + size);
        self.entries
            .extend(views.into_iter().map(|region| (region.base, region)));
    }
}

/// Read-only memory-mapped host file (e.g., `dyld_shared_cache_arm64e` subcaches) backed by
/// Win32 `CreateFileMappingW` + `MapViewOfFile` so multi-GiB caches use zero private RAM.
#[derive(Debug)]
pub struct MappedFile {
    ptr: *const u8,
    len: usize,
    #[cfg(windows)]
    mapping_handle: windows_sys::Win32::Foundation::HANDLE,
    _file: File,
}

unsafe impl Send for MappedFile {}
unsafe impl Sync for MappedFile {}

impl MappedFile {
    #[cfg(windows)]
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Arc<Self>, String> {
        let file = File::open(path.as_ref())
            .map_err(|e| format!("open '{}': {e}", path.as_ref().display()))?;
        Self::from_file(file, path)
    }

    #[cfg(windows)]
    pub(crate) fn from_file(file: File, path: impl AsRef<Path>) -> Result<Arc<Self>, String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY,
        };

        let len = file
            .metadata()
            .map_err(|e| format!("metadata '{}': {e}", path.as_ref().display()))?
            .len() as usize;
        if len == 0 {
            return Err(format!(
                "cannot mmap empty file '{}'",
                path.as_ref().display()
            ));
        }

        let raw_handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        let mapping = unsafe {
            CreateFileMappingW(
                raw_handle,
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        if mapping.is_null() || mapping == INVALID_HANDLE_VALUE {
            return Err(format!(
                "CreateFileMappingW failed for '{}'",
                path.as_ref().display()
            ));
        }

        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            unsafe { CloseHandle(mapping) };
            return Err(format!(
                "MapViewOfFile failed for '{}'",
                path.as_ref().display()
            ));
        }

        Ok(Arc::new(Self {
            ptr: view.Value as *const u8,
            len,
            mapping_handle: mapping,
            _file: file,
        }))
    }

    #[cfg(not(windows))]
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Arc<Self>, String> {
        Err(format!(
            "MappedFile requires Windows: {}",
            path.as_ref().display()
        ))
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr as *mut c_void,
            });
            CloseHandle(self.mapping_handle);
        }
    }
}

/// Shared backing store for one or more 16 KiB guest pages (supports shared dual-view aliases
/// and logical COW splitting).
#[derive(Clone)]
pub enum PageBacking {
    /// Demand-zero anonymous page (allocates no host memory until written).
    LazyZero,
    /// Owned private/shared mutable 16 KiB heap-aligned page (may be shared across aliases via `Arc`).
    Anon(Arc<AlignedPage16K>),
    /// Worker-local RAM owned by the device, including aliases of its BAR.
    Device(DevicePage),
    /// A page in a cross-process OOL section. Retain it until the last alias is gone.
    #[cfg(all(windows, target_arch = "x86_64"))]
    Shared {
        mapping: Arc<SharedMapping>,
        offset: usize,
    },
    /// Read-only view into a memory-mapped host file (offset is 16 KiB aligned or sub-file slice).
    FileView {
        file: Arc<MappedFile>,
        file_offset: usize,
        valid_len: usize,
    },
}

/// Only VmSpace can construct a page from the device's validated RAM range.
/// A worker-bound DLL need not be Send or Sync. Keep it alive in every view.
#[derive(Clone)]
pub struct DevicePage {
    ptr: std::ptr::NonNull<u8>,
    _owner: Arc<dyn std::any::Any>,
}

/// 16 KiB aligned mutable page buffer.
pub struct AlignedPage16K {
    ptr: *mut u8,
}

unsafe impl Send for AlignedPage16K {}
unsafe impl Sync for AlignedPage16K {}

impl AlignedPage16K {
    pub fn new_zeroed() -> Arc<Self> {
        let layout = std::alloc::Layout::from_size_align(GUEST_PAGE_SIZE as usize, 4096).unwrap();
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "OOM allocating 16 KiB guest page");
        Arc::new(Self { ptr })
    }

    pub fn from_slice(src: &[u8]) -> Arc<Self> {
        let page = Self::new_zeroed();
        let n = src.len().min(GUEST_PAGE_SIZE as usize);
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), page.ptr, n);
        }
        page
    }

    #[inline]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    #[inline]
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.ptr
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, GUEST_PAGE_SIZE as usize) }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, GUEST_PAGE_SIZE as usize) }
    }
}

impl Drop for AlignedPage16K {
    fn drop(&mut self) {
        let layout = std::alloc::Layout::from_size_align(GUEST_PAGE_SIZE as usize, 4096).unwrap();
        unsafe { std::alloc::dealloc(self.ptr, layout) };
    }
}

#[derive(Clone)]
pub struct PageEntry {
    pub prot: u32,
    pub max_prot: u32,
    pub cow: bool,
    pub backing: PageBacking,
}

#[derive(Clone)]
struct LazyFileMapping {
    base: u64,
    size: u64,
    file_len: u64,
    file: Arc<MappedFile>,
    file_offset: u64,
    cow: bool,
    #[cfg(all(windows, target_arch = "x86_64"))]
    fixups: Option<Arc<CacheFixups>>,
}

impl LazyFileMapping {
    fn end(&self) -> u64 {
        self.base + self.size
    }

    fn page_file_offset(&self, addr: u64) -> Option<usize> {
        let delta = addr - self.base;
        let offset = self.file_offset + delta;
        (delta < self.file_len && offset < self.file.len() as u64).then_some(offset as usize)
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    fn relocated_page(
        &self,
        addr: u64,
        keys: Option<&crate::dynarmic::GuestPointerKeys>,
    ) -> Result<Option<&Arc<AlignedPage16K>>, ()> {
        match &self.fixups {
            Some(fixups) => fixups
                .page(addr, &self.file, keys.ok_or(())?)
                .map_err(|_| ()),
            None => Ok(None),
        }
    }
}

impl PageEntry {
    /// Raw read pointer and number of bytes of valid storage in this page.
    #[inline]
    pub fn read_ptr(&self) -> Option<(*const u8, usize)> {
        match &self.backing {
            PageBacking::LazyZero => None,
            PageBacking::Anon(p) => Some((p.as_ptr(), GUEST_PAGE_SIZE as usize)),
            PageBacking::Device(p) => Some((p.ptr.as_ptr(), GUEST_PAGE_SIZE as usize)),
            #[cfg(all(windows, target_arch = "x86_64"))]
            PageBacking::Shared { mapping, offset } => {
                Some((mapping.page_ptr(*offset), GUEST_PAGE_SIZE as usize))
            }
            PageBacking::FileView {
                file,
                file_offset,
                valid_len,
            } => {
                if *file_offset >= file.len() {
                    return None;
                }
                let ptr = unsafe { file.as_slice().as_ptr().add(*file_offset) };
                Some((ptr, *valid_len))
            }
        }
    }

    /// Used after materialization. The caller must handle protection checks.
    fn writable_ptr(&self) -> *mut u8 {
        match &self.backing {
            PageBacking::Anon(p) => p.as_mut_ptr(),
            PageBacking::Device(p) => p.ptr.as_ptr(),
            #[cfg(all(windows, target_arch = "x86_64"))]
            PageBacking::Shared { mapping, offset } => mapping.page_ptr(*offset),
            _ => unreachable!("page has no writable backing"),
        }
    }

    /// Direct writable host pointer eligible for Dynarmic's inline `page_table` fast path.
    #[inline]
    pub fn fast_rw_ptr(&self) -> *mut c_void {
        if (self.prot & (PROT_READ | PROT_WRITE)) == (PROT_READ | PROT_WRITE)
            && !self.cow
            && !matches!(
                self.backing,
                PageBacking::LazyZero | PageBacking::FileView { .. }
            )
        {
            return self.writable_ptr().cast();
        }
        std::ptr::null_mut()
    }
}

// Dynarmic may read any in-range slot before checking for a null pointer.
// The full 39-bit table is a process-private view of a shared zero section.
struct PageTable {
    base: *mut *mut c_void,
    address_bits: usize,
    read_only: BTreeSet<u64>,
    #[cfg(all(windows, target_arch = "x86_64"))]
    template: Option<zero_table::ZeroTable>,
}

unsafe impl Send for PageTable {}

impl PageTable {
    fn new() -> Self {
        #[cfg(all(windows, target_arch = "x86_64"))]
        if crate::system_services_enabled()
            && let Some(table) = zero_table::ZeroTable::create()
        {
            return table;
        }
        Self::small()
    }

    // High addresses use the checked VM callbacks with this smaller table.
    // A null base disables inline lookups entirely if even this fails.
    fn small() -> Self {
        #[cfg(windows)]
        let base = unsafe {
            use windows_sys::Win32::System::Memory::{
                MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
            };
            VirtualAlloc(
                std::ptr::null(),
                PAGE_TABLE_BYTES,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
            .cast()
        };
        #[cfg(not(windows))]
        let base = std::ptr::null_mut();
        Self {
            base,
            address_bits: PAGE_TABLE_ADDR_BITS,
            read_only: BTreeSet::new(),
            #[cfg(all(windows, target_arch = "x86_64"))]
            template: None,
        }
    }

    fn slot(&self, vpn: u64) -> Option<*mut *mut c_void> {
        if vpn >= (1u64 << (self.address_bits - GUEST_PAGE_SHIFT)) || self.base.is_null() {
            return None;
        }
        // SAFETY: The entire table is committed, and vpn is in bounds.
        Some(unsafe { self.base.add(vpn as usize) })
    }

    fn store(&mut self, vpn: u64, entry: *mut c_void) -> bool {
        let Some(slot) = self.slot(vpn) else {
            return false;
        };
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Some(template) = &mut self.template
            && !template.writable(vpn as usize, slot, entry.is_null())
        {
            return false;
        }
        unsafe { *slot = entry };
        true
    }

    fn set(&mut self, vpn: u64, host_ptr: *mut c_void) {
        self.read_only.remove(&vpn);
        let host_ptr = if host_ptr.addr() & 1 == 0 {
            host_ptr
        } else {
            std::ptr::null_mut()
        };
        self.store(vpn, host_ptr);
    }

    fn clear_read_only(&mut self, range: std::ops::Range<u64>) {
        while let Some(vpn) = self.read_only.range(range.clone()).next().copied() {
            self.set(vpn, std::ptr::null_mut());
        }
    }
}

impl Drop for PageTable {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.base.is_null() {
            use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
            #[cfg(target_arch = "x86_64")]
            if self.template.is_some() {
                use windows_sys::Win32::System::Memory::{
                    MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile,
                };
                unsafe {
                    UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.base.cast(),
                    })
                };
                return;
            }
            unsafe { VirtualFree(self.base.cast(), 0, MEM_RELEASE) };
        }
    }
}

/// Unified 16 KiB guest virtual memory space.
pub struct VmSpace {
    pages: HashMap<u64, PageEntry>,
    regions: RegionMap,
    lazy_files: BTreeMap<u64, LazyFileMapping>,
    read_lookups: Box<[Cell<Option<ReadPage>>]>,
    // XZM reserves tens of GiB per process with current and maximum
    // protection NONE. Only subsequent fixed replacements need PTEs.
    guards: Vec<std::ops::Range<u64>>,
    page_table: PageTable,
    /// Optional dirty-code invalidation ranges accumulated for Dynarmic `InvalidateCacheRange`.
    pending_icache_invalidations: Vec<(u64, u64)>,
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) pointer_auth_keys: Option<crate::dynarmic::GuestPointerKeys>,
    pub last_fault: Option<VmFault>,
    next_default_hint: u64,
    next_heap_hint: u64,
    next_high_hint: u64,
}

#[derive(Clone, Copy)]
struct ReadPage {
    vpn: u64,
    prot: u32,
    ptr: *const u8,
    len: usize,
}

// A cached pointer is used only by the VmSpace that owns its backing.
unsafe impl Send for ReadPage {}

impl Default for VmSpace {
    fn default() -> Self {
        Self::new()
    }
}

impl VmSpace {
    pub fn new() -> Self {
        Self::with_page_table(PageTable::new())
    }

    fn with_page_table(page_table: PageTable) -> Self {
        Self {
            pages: HashMap::new(),
            regions: RegionMap::default(),
            lazy_files: BTreeMap::new(),
            read_lookups: vec![Cell::new(None); READ_LOOKUP_SLOTS].into_boxed_slice(),
            guards: Vec::new(),
            page_table,
            pending_icache_invalidations: Vec::new(),
            #[cfg(all(windows, target_arch = "x86_64"))]
            pointer_auth_keys: None,
            last_fault: None,
            next_default_hint: DEFAULT_ALLOC_START,
            next_heap_hint: HEAP_ALLOC_START,
            next_high_hint: HIGH_ALLOC_START,
        }
    }

    pub fn page_table_ptr(&self) -> *mut *mut c_void {
        self.page_table.base
    }

    /// Snapshot private guest pages while the caller is stopped at fork.
    /// Build the JIT page table on the new worker. Device pointers and
    /// cached translations must never cross the thread boundary.
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn fork_image(&self) -> Result<impl FnOnce() -> Self + Send + 'static, i32> {
        enum Backing {
            Zero,
            Private(Arc<AlignedPage16K>),
            File(Arc<MappedFile>, usize, usize),
            Shared(Arc<SharedMapping>, usize),
        }
        let mut copies = HashMap::new();
        let mut pages = Vec::with_capacity(self.pages.len());
        for (&vpn, page) in &self.pages {
            let backing = match &page.backing {
                PageBacking::LazyZero => Backing::Zero,
                PageBacking::Device(_) => return Err(45),
                PageBacking::Anon(p) => {
                    let copy = copies.entry(p.as_ptr()).or_insert_with(|| AlignedPage16K::from_slice(p.as_slice()));
                    Backing::Private(copy.clone())
                }
                PageBacking::FileView { file, file_offset, valid_len } => Backing::File(file.clone(), *file_offset, *valid_len),
                PageBacking::Shared { mapping, offset } => Backing::Shared(mapping.clone(), *offset),
            };
            pages.push((vpn, page.prot, page.max_prot, page.cow, backing));
        }
        let regions = self.regions.clone();
        let lazy_files = self.lazy_files.clone();
        let guards = self.guards.clone();
        let keys = self.pointer_auth_keys.clone();
        let hints = (self.next_default_hint, self.next_heap_hint, self.next_high_hint);
        Ok(move || {
            let mut vm = Self::new();
            vm.regions = regions;
            vm.lazy_files = lazy_files;
            vm.guards = guards;
            vm.pointer_auth_keys = keys;
            (vm.next_default_hint, vm.next_heap_hint, vm.next_high_hint) = hints;
            vm.pages.reserve(pages.len());
            for (vpn, prot, max_prot, cow, backing) in pages {
                let backing = match backing {
                    Backing::Zero => PageBacking::LazyZero,
                    Backing::Private(p) => PageBacking::Anon(p),
                    Backing::File(file, file_offset, valid_len) => PageBacking::FileView { file, file_offset, valid_len },
                    Backing::Shared(mapping, offset) => PageBacking::Shared { mapping, offset },
                };
                let page = PageEntry { prot, max_prot, cow, backing };
                let ptr = page.fast_rw_ptr();
                if !ptr.is_null() { vm.update_page_table_entry(vpn, ptr); }
                vm.pages.insert(vpn, page);
            }
            vm
        })
    }

    pub(crate) fn page_table_address_bits(&self) -> usize {
        self.page_table.address_bits
    }

    /// Mach VM enumeration returns the containing mapping or the first mapping
    /// beyond a hole. No lookup may materialize lazy or copy-on-write pages.
    pub fn region_at_or_after(&self, addr: u64) -> Option<VmRegion> {
        self.regions.containing(addr).or_else(|| {
            self.regions
                .entries
                .range(addr..)
                .next()
                .map(|(_, region)| *region)
        })
    }

    pub fn take_icache_invalidations(&mut self) -> Vec<(u64, u64)> {
        std::mem::take(&mut self.pending_icache_invalidations)
    }

    fn invalidate_code_when_remapping(&mut self, start: u64, end: u64, new_exec: bool) {
        // Data-only mapping changes do not affect translated instructions.
        // Include removed execute rights and newly executable pages, since
        // a cached block can end at a previous instruction-fetch fault.
        if new_exec || self.regions.has_executable_pages(start, end) {
            self.pending_icache_invalidations.push((start, end - start));
        }
    }

    fn update_page_table_entry(&mut self, vpn: u64, host_ptr: *mut c_void) {
        let slot = self.read_lookup_slot(vpn);
        if slot.get().is_some_and(|page| page.vpn == vpn) {
            slot.set(None);
        }
        self.page_table.set(vpn, host_ptr);
    }

    #[inline]
    fn read_lookup_slot(&self, vpn: u64) -> &Cell<Option<ReadPage>> {
        &self.read_lookups[vpn as usize % READ_LOOKUP_SLOTS]
    }

    fn invalidate_read_lookups(&mut self, start: u64, end: u64) {
        let range = (start >> GUEST_PAGE_SHIFT)..(end >> GUEST_PAGE_SHIFT);
        self.page_table.clear_read_only(range.clone());
        if range.end - range.start < READ_LOOKUP_SLOTS as u64 {
            for vpn in range {
                let slot = self.read_lookup_slot(vpn);
                if slot.get().is_some_and(|page| page.vpn == vpn) {
                    slot.set(None);
                }
            }
        } else {
            for slot in &mut self.read_lookups {
                if slot.get().is_some_and(|page| range.contains(&page.vpn)) {
                    slot.set(None);
                }
            }
        }
    }

    fn remove_guards(&mut self, start: u64, end: u64) {
        let mut tail = None;
        self.guards.retain_mut(|range| {
            if start >= range.end || end <= range.start {
                return true;
            }
            if start > range.start {
                if end < range.end {
                    tail = Some(end..range.end);
                }
                range.end = start;
                true
            } else {
                range.start = end;
                end < range.end
            }
        });
        self.guards.extend(tail);
    }

    /// Check if `[base, base + size)` is completely unmapped (and above `__PAGEZERO`).
    pub fn is_range_free(&self, base: u64, size: u64) -> bool {
        if base < GUEST_VA_MIN || base.checked_add(size).is_none_or(|e| e > GUEST_VA_MAX) {
            return false;
        }
        // Keep Commpage reserved window protected from arbitrary allocations.
        let end = base + size;
        if base < COMMPAGE_WINDOW_END && end > COMMPAGE_WINDOW_START {
            return false;
        }
        if self.guards.iter().any(|r| base < r.end && end > r.start) {
            return false;
        }
        if self
            .regions
            .entries
            .range(..end)
            .next_back()
            .is_some_and(|(_, region)| region.end() > base)
        {
            return false;
        }
        true
    }

    /// Find a free 16 KiB-aligned range of `size` bytes, optionally preferring the heap arena.
    pub fn find_free_range(&mut self, size: u64, hint: u64, is_heap: bool) -> Option<u64> {
        self.find_free_range_aligned(size, hint, 0, is_heap)
    }

    /// Find a free range of `size` bytes whose base satisfies `(base & mask) == 0` (at least 16 KiB aligned).
    pub fn find_free_range_aligned(
        &mut self,
        size: u64,
        hint: u64,
        mask: u64,
        is_heap: bool,
    ) -> Option<u64> {
        let size = mapping_size(size)?;
        let align_mask = mask | GUEST_PAGE_MASK;
        if hint >= GUEST_VA_MIN
            && let Some(aligned) = aligned_address(hint, align_mask)
            && self.is_range_free(aligned, size)
        {
            return Some(aligned);
        }

        let (start, end) = if is_heap {
            (self.next_heap_hint, HEAP_ALLOC_END)
        } else {
            (self.next_default_hint, DEFAULT_ALLOC_END)
        };
        if let Some(addr) = self.scan_free_window_aligned(start, end, size, align_mask) {
            if is_heap {
                self.next_heap_hint = addr + size;
            } else {
                self.next_default_hint = addr + size;
            }
            return Some(addr);
        }

        // Fallback to high overflow arena [64 GiB, 192 GiB)
        if let Some(addr) =
            self.scan_free_window_aligned(self.next_high_hint, HIGH_ALLOC_END, size, align_mask)
        {
            self.next_high_hint = addr + size;
            return Some(addr);
        }
        // Full wraparound scan in high arena
        self.scan_free_window_aligned(HIGH_ALLOC_START, HIGH_ALLOC_END, size, align_mask)
    }

    fn scan_free_window_aligned(
        &self,
        start: u64,
        end: u64,
        size: u64,
        align_mask: u64,
    ) -> Option<u64> {
        let align_up = |v| aligned_address(v, align_mask);
        let mut cur = align_up(start)?;
        while cur.checked_add(size).is_some_and(|e| e <= end) {
            // Skip Commpage reserved window if overlapping
            if cur < COMMPAGE_WINDOW_END && cur + size > COMMPAGE_WINDOW_START {
                cur = align_up(COMMPAGE_WINDOW_END)?;
                continue;
            }
            if let Some(guard) = self
                .guards
                .iter()
                .find(|r| cur < r.end && cur + size > r.start)
            {
                cur = align_up(guard.end)?;
                continue;
            }
            if let Some(region) = self.regions.containing(cur) {
                cur = align_up(region.end())?;
                continue;
            }
            if let Some((_, region)) = self.regions.entries.range(cur..).next()
                && region.base < cur + size
            {
                cur = align_up(region.end())?;
                continue;
            }
            return Some(cur);
        }
        None
    }

    /// Map anonymous zeroed 16 KiB-aligned memory at exact `base` (replacing any existing mappings).
    pub fn map_anon_fixed(
        &mut self,
        base: u64,
        size: u64,
        prot: u32,
        max_prot: u32,
    ) -> Result<u64, String> {
        check_protection(prot, max_prot)?;
        let base = align_down_16k(base);
        let size = mapping_size(size).ok_or("mapping exceeds guest address space")?;
        if base < GUEST_VA_MIN || base.checked_add(size).is_none_or(|e| e > GUEST_VA_MAX) {
            return Err(format!(
                "map_anon_fixed out of guest range: {base:#x} +{size:#x}"
            ));
        }
        let start_vpn = base >> GUEST_PAGE_SHIFT;
        let count = size >> GUEST_PAGE_SHIFT;
        self.invalidate_code_when_remapping(base, base + size, prot & PROT_EXEC != 0);
        self.remove_guards(base, base + size);
        self.remove_lazy_file_overlaps(base, base + size);
        self.remove_page_entries(base, base + size);
        let region = self.regions.new_region(base, size, prot, max_prot);
        self.regions.replace(region);
        if max_prot == PROT_NONE && count > 65536 {
            self.guards.push(base..base + size);
        }
        // Large reservations only need per-page entries after a page is used.
        if count > 64 {
            return Ok(base);
        }
        let lazy = prot == PROT_NONE;
        for i in 0..count {
            let vpn = start_vpn + i;
            let backing = if lazy {
                PageBacking::LazyZero
            } else {
                PageBacking::Anon(AlignedPage16K::new_zeroed())
            };
            let entry = PageEntry {
                prot,
                max_prot,
                cow: false,
                backing,
            };
            let fast_ptr = entry.fast_rw_ptr();
            self.pages.insert(vpn, entry);
            self.update_page_table_entry(vpn, fast_ptr);
        }
        Ok(base)
    }

    /// Map anonymous zeroed memory at any free address (or near `hint`).
    pub fn map_anon(
        &mut self,
        hint: u64,
        size: u64,
        prot: u32,
        is_heap: bool,
    ) -> Result<u64, String> {
        self.map_anon_aligned(
            hint,
            size,
            0,
            prot,
            PROT_READ | PROT_WRITE | PROT_EXEC,
            is_heap,
        )
    }

    /// Map anonymous zeroed memory with an explicit alignment `mask` and `max_prot`.
    pub fn map_anon_aligned(
        &mut self,
        hint: u64,
        size: u64,
        mask: u64,
        prot: u32,
        max_prot: u32,
        is_heap: bool,
    ) -> Result<u64, String> {
        let size = mapping_size(size).ok_or("mapping exceeds guest address space")?;
        check_protection(prot, max_prot)?;
        let base = self
            .find_free_range_aligned(size, hint, mask, is_heap)
            .ok_or_else(|| format!("out of guest virtual address space for {size:#x} bytes"))?;
        self.map_anon_fixed(base, size, prot, max_prot)
    }

    /// Install a page-aligned slice of worker-local device RAM into a
    /// PROT_NONE anonymous reservation. No partial page may expose adjacent
    /// device data. Validate all destination pages before modifying any PTE.
    ///
    /// # Safety
    /// The caller must supply a stable allocation of `len` initialized bytes
    /// at `ptr`, valid for ordinary reads and writes as long as `owner` lives.
    /// Synchronize host/device uses with all guest accesses, including aliases.
    /// Register MMIO with read/write side effects cannot use this interface.
    pub unsafe fn map_device_fixed<T: 'static>(
        &mut self,
        owner: Arc<T>,
        ptr: *mut u8,
        len: usize,
        base: u64,
        size: u64,
        offset: u64,
    ) -> Result<u64, String> {
        const RW: u32 = PROT_READ | PROT_WRITE;
        if size == 0
            || (base | size | offset) & GUEST_PAGE_MASK != 0
            || base < GUEST_VA_MIN
            || base.checked_add(size).is_none_or(|end| end > GUEST_VA_MAX)
            || (base < COMMPAGE_WINDOW_END && base + size > COMMPAGE_WINDOW_START)
            || ptr.is_null()
            || len > isize::MAX as usize
            || ptr.addr().checked_add(len).is_none()
            || offset.checked_add(size).is_none_or(|end| end > len as u64)
        {
            return Err("invalid device mapping range".into());
        }
        let start = base >> GUEST_PAGE_SHIFT;
        let end = start + (size >> GUEST_PAGE_SHIFT);
        for vpn in start..end {
            if !self.page_entry(vpn).is_some_and(|entry| {
                entry.prot == PROT_NONE
                    && entry.max_prot & RW == RW
                    && matches!(entry.backing, PageBacking::LazyZero)
            }) {
                return Err("device mapping requires a PROT_NONE anonymous reservation".into());
            }
        }
        let owner: Arc<dyn std::any::Any> = owner;
        let region = self.regions.new_region(base, size, RW, RW);
        self.regions.replace(VmRegion {
            offset,
            shared: true,
            external_pager: true,
            ..region
        });
        for vpn in start..end {
            let index = offset + ((vpn - start) << GUEST_PAGE_SHIFT);
            // SAFETY: every complete page is in the caller's allocation.
            let ptr = unsafe { std::ptr::NonNull::new_unchecked(ptr.add(index as usize)) };
            let entry = PageEntry {
                prot: RW,
                max_prot: RW,
                cow: false,
                backing: PageBacking::Device(DevicePage {
                    ptr,
                    _owner: owner.clone(),
                }),
            };
            let fast_ptr = entry.fast_rw_ptr();
            self.pages.insert(vpn, entry);
            self.update_page_table_entry(vpn, fast_ptr);
        }
        self.pending_icache_invalidations.push((base, size));
        Ok(base)
    }

    /// Map a read-only or COW slice of a `MappedFile` at exact 16 KiB-aligned `base`.
    pub fn map_file_fixed(
        &mut self,
        base: u64,
        size: u64,
        file: Arc<MappedFile>,
        file_offset: u64,
        prot: u32,
        max_prot: u32,
        cow: bool,
    ) -> Result<u64, String> {
        self.map_file_fixed_inner(
            base,
            size,
            file,
            file_offset,
            prot,
            max_prot,
            cow,
            #[cfg(all(windows, target_arch = "x86_64"))]
            None,
        )
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn map_authenticated_cache(
        &mut self,
        file: Arc<MappedFile>,
        mapping: &wsm_fwprep::cache::dsc::DyldCacheMappingAndSlide,
        fixups: CacheFixups,
    ) -> Result<u64, String> {
        if mapping.address & GUEST_PAGE_MASK != 0 {
            return Err("authenticated cache mapping is not guest-page aligned".into());
        }
        crate::dynarmic::GuestPointerKeys::initialize(self)?;
        self.map_file_fixed_inner(
            mapping.address,
            mapping.size,
            file,
            mapping.file_offset,
            mapping.init_prot,
            mapping.max_prot,
            false,
            Some(Arc::new(fixups)),
        )
    }

    fn map_file_fixed_inner(
        &mut self,
        base: u64,
        size: u64,
        file: Arc<MappedFile>,
        file_offset: u64,
        prot: u32,
        max_prot: u32,
        cow: bool,
        #[cfg(all(windows, target_arch = "x86_64"))] fixups: Option<Arc<CacheFixups>>,
    ) -> Result<u64, String> {
        check_protection(prot, max_prot)?;
        let base = align_down_16k(base);
        let size = mapping_size(size).ok_or("mapping exceeds guest address space")?;
        if base < GUEST_VA_MIN || base.checked_add(size).is_none_or(|e| e > GUEST_VA_MAX) {
            return Err(format!(
                "map_file_fixed out of guest range: {base:#x} +{size:#x}"
            ));
        }
        file_offset
            .checked_add(size)
            .ok_or("file mapping offset overflow")?;
        self.invalidate_code_when_remapping(base, base + size, prot & PROT_EXEC != 0);
        self.remove_guards(base, base + size);
        let file_len = align_up_16k((file.len() as u64).saturating_sub(file_offset).min(size));
        let demand_paged = size >= DEMAND_FILE_PAGE_THRESHOLD;
        #[cfg(all(windows, target_arch = "x86_64"))]
        let demand_paged = demand_paged || fixups.is_some();
        self.remove_lazy_file_overlaps(base, base + size);
        self.remove_page_entries(base, base + size);
        if file_len > 0 {
            let region = self.regions.new_region(base, file_len, prot, max_prot);
            self.regions.replace(VmRegion {
                offset: file_offset,
                external_pager: true,
                ..region
            });
        }
        if file_len < size {
            let bss = self
                .regions
                .new_region(base + file_len, size - file_len, prot, max_prot);
            self.regions.replace(bss);
        }
        if demand_paged {
            self.lazy_files.insert(
                base,
                LazyFileMapping {
                    base,
                    size,
                    file_len,
                    file,
                    file_offset,
                    cow: cow || (prot & PROT_WRITE) != 0,
                    #[cfg(all(windows, target_arch = "x86_64"))]
                    fixups,
                },
            );
            return Ok(base);
        }
        let start_vpn = base >> GUEST_PAGE_SHIFT;
        let count = size >> GUEST_PAGE_SHIFT;
        for i in 0..count {
            let vpn = start_vpn + i;
            let foff = file_offset as usize + (i as usize) * (GUEST_PAGE_SIZE as usize);
            let entry = if foff < file.len() {
                let valid_len = (file.len() - foff).min(GUEST_PAGE_SIZE as usize);
                PageEntry {
                    prot,
                    max_prot,
                    cow: cow || (prot & PROT_WRITE) != 0,
                    backing: PageBacking::FileView {
                        file: Arc::clone(&file),
                        file_offset: foff,
                        valid_len,
                    },
                }
            } else {
                // Past EOF: zero-filled anonymous BSS page
                PageEntry {
                    prot,
                    max_prot,
                    cow: false,
                    backing: PageBacking::Anon(AlignedPage16K::new_zeroed()),
                }
            };
            let fast_ptr = entry.fast_rw_ptr();
            self.pages.insert(vpn, entry);
            self.update_page_table_entry(vpn, fast_ptr);
        }
        Ok(base)
    }

    /// Map a slice of raw bytes at exact 16 KiB-aligned `base` (copies into 16 KiB `Anon` pages;
    /// supports logical COW if `cow == true`).
    pub fn map_bytes_fixed(
        &mut self,
        base: u64,
        size: u64,
        data: &[u8],
        prot: u32,
        max_prot: u32,
        cow: bool,
    ) -> Result<u64, String> {
        check_protection(prot, max_prot)?;
        let base = align_down_16k(base);
        let size = mapping_size(size).ok_or("mapping exceeds guest address space")?;
        if base < GUEST_VA_MIN || base.checked_add(size).is_none_or(|e| e > GUEST_VA_MAX) {
            return Err(format!(
                "map_bytes_fixed out of guest range: {base:#x} +{size:#x}"
            ));
        }
        self.invalidate_code_when_remapping(base, base + size, prot & PROT_EXEC != 0);
        self.remove_guards(base, base + size);
        self.remove_lazy_file_overlaps(base, base + size);
        self.remove_page_entries(base, base + size);
        let region = self.regions.new_region(base, size, prot, max_prot);
        self.regions.replace(region);
        let start_vpn = base >> GUEST_PAGE_SHIFT;
        let count = size >> GUEST_PAGE_SHIFT;
        for i in 0..count {
            let vpn = start_vpn + i;
            let off = (i as usize) * (GUEST_PAGE_SIZE as usize);
            let page = if off < data.len() {
                let end = (off + GUEST_PAGE_SIZE as usize).min(data.len());
                AlignedPage16K::from_slice(&data[off..end])
            } else {
                AlignedPage16K::new_zeroed()
            };
            let entry = PageEntry {
                prot,
                max_prot,
                cow,
                backing: PageBacking::Anon(page),
            };
            let fast_ptr = entry.fast_rw_ptr();
            self.pages.insert(vpn, entry);
            self.update_page_table_entry(vpn, fast_ptr);
        }
        Ok(base)
    }

    /// Create a shared alias of `[src_base, src_base + size)` at `dst_base` (for `mach_vm_remap`
    /// with `copy=false` or dual-view RW/RX JIT buffers). Both virtual addresses share the same
    /// underlying physical pages.
    pub fn map_shared_alias(
        &mut self,
        src_base: u64,
        dst_base: u64,
        size: u64,
        dst_prot: u32,
    ) -> Result<(), String> {
        self.remap_pages(
            align_down_16k(src_base),
            align_down_16k(dst_base),
            size.max(1),
            false,
            Some(dst_prot),
        )
        .map(|_| ())
        .map_err(|code| format!("map_shared_alias failed: {code}"))
    }

    /// Remap a page-aligned range. The caller selects the destination in accordance
    /// with the allocation flags. Report the intersection of the pages' protections.
    pub fn remap(&mut self, src: u64, dst: u64, size: u64, copy: bool) -> Result<(u32, u32), i32> {
        self.remap_pages(src, dst, size, copy, None)
    }

    fn remap_pages(
        &mut self,
        src_base: u64,
        dst_base: u64,
        size: u64,
        copy: bool,
        dst_prot: Option<u32>,
    ) -> Result<(u32, u32), i32> {
        if size == 0 || (src_base | dst_base) & GUEST_PAGE_MASK != 0 {
            return Err(4); // KERN_INVALID_ARGUMENT
        }
        let size = mapping_size(size).ok_or(KERN_INVALID_ADDRESS)?;
        if [src_base, dst_base].into_iter().any(|base| {
            base < GUEST_VA_MIN || base.checked_add(size).is_none_or(|end| end > GUEST_VA_MAX)
        }) {
            return Err(KERN_INVALID_ADDRESS);
        }
        if dst_base < COMMPAGE_WINDOW_END && dst_base + size > COMMPAGE_WINDOW_START {
            return Err(KERN_PROTECTION_FAILURE);
        }
        let (mut prot, mut max_prot) = (PROT_ALL, PROT_ALL);
        let count = size >> GUEST_PAGE_SHIFT;
        let src = src_base >> GUEST_PAGE_SHIFT;
        for vpn in src..src + count {
            let entry = self.page_entry(vpn).ok_or(KERN_INVALID_ADDRESS)?;
            let current = dst_prot.unwrap_or(entry.prot);
            if current & !entry.max_prot != 0 || (copy && entry.prot & PROT_READ == 0) {
                return Err(KERN_PROTECTION_FAILURE);
            }
            prot &= current;
            max_prot &= entry.max_prot;
        }
        // Materialize once before sharing. A cloned LazyZero or FileView would
        // otherwise give each view its own private page on the first write.
        // Snapshot all views before replacing potentially overlapping mappings.
        let mut aliases = Vec::with_capacity(count as usize);
        for vpn in src..src + count {
            if !self.pages.contains_key(&vpn) {
                let entry = self.lazy_page(vpn).ok_or(KERN_INVALID_ADDRESS)?;
                self.pages.insert(vpn, entry);
            }
            if !copy {
                self.materialize_page(vpn);
            }
            let mut alias = self.pages[&vpn].clone();
            if let Some(prot) = dst_prot {
                alias.prot = prot;
            }
            if copy && let Some((ptr, len)) = alias.read_ptr() {
                let page = AlignedPage16K::new_zeroed();
                unsafe { std::ptr::copy_nonoverlapping(ptr, page.as_mut_ptr(), len) };
                alias.backing = PageBacking::Anon(page);
                alias.cow = false;
            }
            aliases.push(alias);
        }
        self.invalidate_code_when_remapping(
            dst_base,
            dst_base + size,
            aliases.iter().any(|page| page.prot & PROT_EXEC != 0),
        );
        self.remove_guards(dst_base, dst_base + size);
        self.remove_lazy_file_overlaps(dst_base, dst_base + size);
        self.regions.remap(src_base, dst_base, size, copy, dst_prot);
        for (i, aliased) in aliases.into_iter().enumerate() {
            let dst_vpn = (dst_base >> GUEST_PAGE_SHIFT) + i as u64;
            let fast_ptr = aliased.fast_rw_ptr();
            self.pages.insert(dst_vpn, aliased);
            self.update_page_table_entry(dst_vpn, fast_ptr);
        }
        Ok((prot, max_prot))
    }

    /// Unmap `[base, base + size)` at 16 KiB page granularity.
    pub fn unmap(&mut self, base: u64, size: u64) {
        if size == 0 || base >= GUEST_VA_MAX {
            return;
        }
        let start = align_down_16k(base.max(GUEST_VA_MIN));
        let end = align_up_16k(base.saturating_add(size).min(GUEST_VA_MAX));
        if start >= end {
            return;
        }
        self.invalidate_code_when_remapping(start, end, false);
        self.remove_guards(start, end);
        self.remove_lazy_file_overlaps(start, end);
        self.regions.remove(start, end);
        self.remove_page_entries(start, end);
    }

    /// Darwin MADV_ZERO clears resident anonymous pages in place. In particular,
    /// keep aliases coherent and don't allocate backing for demand-zero pages.
    pub(crate) fn zero_pages(&mut self, base: u64, size: u64) -> Result<(), i32> {
        if size == 0 {
            return Ok(());
        }
        let end = base.checked_add(size).ok_or(KERN_INVALID_ADDRESS)?;
        if base < GUEST_VA_MIN || end > GUEST_VA_MAX {
            return Err(KERN_INVALID_ADDRESS);
        }
        let pages = (base >> GUEST_PAGE_SHIFT)..(align_up_16k(end) >> GUEST_PAGE_SHIFT);
        // Check the whole range before touching a single byte.
        for vpn in pages.clone() {
            let Some(entry) = self.pages.get(&vpn) else {
                if self.lazy_zero_region(vpn).is_some_and(|region| {
                    region.prot & (PROT_WRITE | PROT_EXEC) == PROT_WRITE
                }) {
                    continue;
                }
                return Err(
                    if self.regions.containing(vpn << GUEST_PAGE_SHIFT).is_some() {
                        KERN_PROTECTION_FAILURE
                    } else {
                        KERN_INVALID_ADDRESS
                    },
                );
            };
            if entry.prot & (PROT_WRITE | PROT_EXEC) != PROT_WRITE {
                return Err(KERN_PROTECTION_FAILURE);
            }
            if entry.cow {
                return Err(KERN_NO_ACCESS);
            }
            if matches!(
                entry.backing,
                PageBacking::FileView { .. } | PageBacking::Device(_)
            ) {
                return Err(KERN_PROTECTION_FAILURE);
            }
        }
        for vpn in pages {
            if let Some(entry) = self.pages.get(&vpn)
                && !matches!(entry.backing, PageBacking::LazyZero)
            {
                // SAFETY: preflight proved this is a full writable RAM page.
                unsafe { std::ptr::write_bytes(entry.writable_ptr(), 0, GUEST_PAGE_SIZE as usize) };
            }
        }
        Ok(())
    }

    /// Update page permissions for `[base, base + size)` at 16 KiB granularity.
    pub fn protect(&mut self, base: u64, size: u64, new_prot: u32) -> Result<(), String> {
        self.protect_with_maximum(base, size, new_prot, false)
            .map_err(|code| format!("protect({base:#x}, {size:#x}, {new_prot:#x}) failed: {code}"))
    }

    /// Mach protection changes validate the entire range before changing any PTE.
    /// Lowering the maximum can remove current permissions but never grants new ones.
    pub fn protect_with_maximum(
        &mut self,
        base: u64,
        size: u64,
        new_prot: u32,
        set_maximum: bool,
    ) -> Result<(), i32> {
        if size == 0 {
            return Ok(());
        }
        if base < GUEST_VA_MIN || base.checked_add(size).is_none_or(|end| end > GUEST_VA_MAX) {
            return Err(KERN_INVALID_ADDRESS);
        }
        let start = align_down_16k(base);
        let end = align_up_16k(base + size);
        let copy = new_prot & VM_PROT_COPY != 0;
        let new_prot = new_prot & !VM_PROT_COPY;
        if copy && (set_maximum || (start < COMMPAGE_WINDOW_END && end > COMMPAGE_WINDOW_START)) {
            return Err(KERN_PROTECTION_FAILURE);
        }
        // dyld uses VM_PROT_COPY to reopen its private DATA_CONST mappings.
        // File pages already split into private storage on the first write.
        let copy_write = if copy { PROT_WRITE } else { 0 };
        let mut cursor = start;
        while cursor < end {
            let region = self
                .regions
                .containing(cursor)
                .ok_or(KERN_INVALID_ADDRESS)?;
            if new_prot & !(region.max_prot | copy_write) != 0
                || (copy
                    && (region.shared || region.max_prot & (PROT_READ | PROT_EXEC) != PROT_READ))
            {
                return Err(KERN_PROTECTION_FAILURE);
            }
            cursor = region.end().min(end);
        }
        self.invalidate_code_when_remapping(start, end, new_prot & PROT_EXEC != 0);
        self.regions.edit(start, end, |region| {
            if set_maximum {
                region.max_prot = new_prot;
                region.prot &= new_prot;
            } else {
                region.prot = new_prot;
                region.max_prot |= copy_write;
            }
        });
        self.invalidate_read_lookups(start, end);
        let resident = self.resident_pages(start, end);
        for vpn in resident {
            let entry = self.pages.get_mut(&vpn).unwrap();
            if set_maximum {
                entry.max_prot = new_prot;
                entry.prot &= new_prot;
            } else {
                entry.prot = new_prot;
                entry.max_prot |= copy_write;
            }
            let fast_ptr = entry.fast_rw_ptr();
            self.update_page_table_entry(vpn, fast_ptr);
        }
        Ok(())
    }

    /// Resolve a present page to mutable storage. Guest callers check permissions first.
    fn materialize_page(&mut self, vpn: u64) {
        let entry = self.pages.get_mut(&vpn).unwrap();
        let new_page = match &entry.backing {
            PageBacking::LazyZero => AlignedPage16K::new_zeroed(),
            PageBacking::Anon(_) if !entry.cow => return,
            PageBacking::Device(_) => return,
            #[cfg(all(windows, target_arch = "x86_64"))]
            PageBacking::Shared { .. } => return,
            PageBacking::Anon(p) => AlignedPage16K::from_slice(p.as_slice()),
            PageBacking::FileView {
                file,
                file_offset,
                valid_len,
            } => {
                let slice = &file.as_slice()[*file_offset..*file_offset + *valid_len];
                AlignedPage16K::from_slice(slice)
            }
        };
        // Relocated cache pages also need a private copy on the first write.
        let start = vpn << GUEST_PAGE_SHIFT;
        if self.regions.containing(start).is_some_and(|r| r.external_pager) {
            self.regions
                .edit(start, start + GUEST_PAGE_SIZE, |r| r.external_pager = false);
        }
        entry.backing = PageBacking::Anon(new_page);
        entry.cow = false;
        let fast_ptr = entry.fast_rw_ptr();
        self.update_page_table_entry(vpn, fast_ptr);
    }

    fn resident_pages(&self, base: u64, end: u64) -> Vec<u64> {
        let start_vpn = base >> GUEST_PAGE_SHIFT;
        let end_vpn = end >> GUEST_PAGE_SHIFT;
        let range = start_vpn..end_vpn;
        if end_vpn - start_vpn < self.pages.len() as u64 {
            return range.filter(|vpn| self.pages.contains_key(vpn)).collect();
        }
        self
            .pages
            .keys()
            .copied()
            .filter(|vpn| range.contains(vpn))
            .collect()
    }

    fn remove_page_entries(&mut self, base: u64, end: u64) {
        self.invalidate_read_lookups(base, end);
        for vpn in self.resident_pages(base, end) {
            self.pages.remove(&vpn);
            self.update_page_table_entry(vpn, std::ptr::null_mut());
        }
    }

    fn remove_lazy_file_overlaps(&mut self, start: u64, end: u64) {
        let keys: Vec<_> = self
            .lazy_files
            .range(..end)
            .filter(|(_, mapping)| mapping.end() > start)
            .map(|(&base, _)| base)
            .collect();
        for key in keys {
            let Some(mapping) = self.lazy_files.remove(&key) else {
                continue;
            };
            if mapping.base < start {
                let mut left = mapping.clone();
                left.size = start - mapping.base;
                left.file_len = mapping.file_len.min(left.size);
                self.lazy_files.insert(left.base, left);
            }
            if mapping.end() > end {
                let delta = end.saturating_sub(mapping.base);
                let mut right = mapping;
                right.base = end;
                right.size = right.size.saturating_sub(delta);
                right.file_offset = right.file_offset.saturating_add(delta);
                right.file_len = right.file_len.saturating_sub(delta).min(right.size);
                self.lazy_files.insert(right.base, right);
            }
        }
    }

    fn lazy_file_at(&self, addr: u64) -> Option<&LazyFileMapping> {
        let (_, mapping) = self.lazy_files.range(..=addr).next_back()?;
        (addr < mapping.end()).then_some(mapping)
    }

    fn lazy_region(&self, vpn: u64) -> Option<(VmRegion, Option<&LazyFileMapping>)> {
        let addr = vpn << GUEST_PAGE_SHIFT;
        let region = self.regions.containing(addr)?;
        let mapping = self.lazy_file_at(addr);
        (mapping.is_some()
            || (!region.external_pager
                && !region.shared
                && !self.guards.iter().any(|guard| guard.contains(&addr))))
        .then_some((region, mapping))
    }

    fn lazy_zero_region(&self, vpn: u64) -> Option<VmRegion> {
        let (region, mapping) = self.lazy_region(vpn)?;
        mapping.is_none().then_some(region)
    }

    fn lazy_page(&self, vpn: u64) -> Option<PageEntry> {
        let addr = vpn << GUEST_PAGE_SHIFT;
        let (region, mapping) = self.lazy_region(vpn)?;
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Some(mapping) = mapping
            && let Some(page) = mapping
                .relocated_page(addr, self.pointer_auth_keys.as_ref())
                .ok()?
        {
            return Some(PageEntry {
                prot: region.prot,
                max_prot: region.max_prot,
                cow: true,
                backing: PageBacking::Anon(Arc::clone(page)),
            });
        }
        let file_backing = mapping.and_then(|mapping| {
            let file_offset = mapping.page_file_offset(addr)?;
            let valid_len = (mapping.file.len() - file_offset).min(GUEST_PAGE_SIZE as usize);
            Some(PageBacking::FileView {
                file: Arc::clone(&mapping.file),
                file_offset,
                valid_len,
            })
        });
        Some(PageEntry {
            prot: region.prot,
            max_prot: region.max_prot,
            cow: file_backing.is_some() && mapping.is_some_and(|mapping| mapping.cow),
            backing: file_backing.unwrap_or(PageBacking::LazyZero),
        })
    }

    fn page_entry(&self, vpn: u64) -> Option<PageEntry> {
        self.pages
            .get(&vpn)
            .cloned()
            .or_else(|| self.lazy_page(vpn))
    }

    /// Read a mapped page without cloning its backing. Missing storage denotes zero fill.
    fn page_read_view(&self, vpn: u64) -> Option<(u32, *const u8, usize)> {
        let slot = self.read_lookup_slot(vpn);
        if let Some(page) = slot.get()
            && page.vpn == vpn
        {
            return Some((page.prot, page.ptr, page.len));
        }
        let (prot, backing) = if let Some(entry) = self.pages.get(&vpn) {
            (entry.prot, entry.read_ptr())
        } else {
            let addr = vpn << GUEST_PAGE_SHIFT;
            let (region, mapping) = self.lazy_region(vpn)?;
            let backing = match mapping {
                Some(mapping) => {
                    #[cfg(all(windows, target_arch = "x86_64"))]
                    let relocated = mapping
                        .relocated_page(addr, self.pointer_auth_keys.as_ref())
                        .ok()?;
                    #[cfg(not(all(windows, target_arch = "x86_64")))]
                    let relocated: Option<&Arc<AlignedPage16K>> = None;
                    relocated
                        .map(|page| (page.as_ptr(), GUEST_PAGE_SIZE as usize))
                        .or_else(|| {
                            let offset = mapping.page_file_offset(addr)?;
                            let bytes = &mapping.file.as_slice()[offset..];
                            Some((bytes.as_ptr(), bytes.len().min(GUEST_PAGE_SIZE as usize)))
                        })
                }
                None => None,
            };
            (region.prot, backing)
        };
        let (ptr, len) = backing.unwrap_or((std::ptr::null(), 0));
        // The page table update invalidates resident views. Region protection
        // and removal also invalidate views of pages that have no PageEntry.
        slot.set(Some(ReadPage {
            vpn,
            prot,
            ptr,
            len,
        }));
        Some((prot, ptr, len))
    }

    fn materialize_lazy_page(&mut self, vpn: u64) -> bool {
        if self.pages.contains_key(&vpn) {
            self.materialize_page(vpn);
            return true;
        }
        let Some(entry) = self.lazy_page(vpn) else {
            return false;
        };
        self.pages.insert(vpn, entry);
        self.materialize_page(vpn);
        true
    }

    /// Fetch a 32-bit instruction word (requires `PROT_EXEC`).
    #[inline]
    pub fn fetch_code_u32(&self, vaddr: u64) -> Option<u32> {
        if (vaddr & 3) != 0 {
            return None;
        }
        let vpn = vaddr >> GUEST_PAGE_SHIFT;
        let off = (vaddr & GUEST_PAGE_MASK) as usize;
        let (prot, ptr, valid_len) = self.page_read_view(vpn)?;
        if (prot & PROT_EXEC) == 0 {
            return None;
        }
        if off + 4 <= valid_len {
            let mut bytes = [0u8; 4];
            unsafe {
                std::ptr::copy_nonoverlapping(ptr.add(off), bytes.as_mut_ptr(), 4);
            }
            Some(u32::from_le_bytes(bytes))
        } else {
            Some(0)
        }
    }

    /// Guest-permission-checked read (used by Dynarmic slow-path callbacks).
    pub fn guest_read_bytes(&mut self, vaddr: u64, dst: &mut [u8]) -> bool {
        if let Err(addr) = self.copy_read_bytes(vaddr, dst, PROT_READ) {
            self.last_fault = Some(VmFault {
                addr,
                is_write: false,
                is_exec: false,
            });
            return false;
        }
        true
    }

    pub(crate) fn jit_read_bytes(&mut self, vaddr: u64, dst: &mut [u8]) -> bool {
        let vpn = vaddr >> GUEST_PAGE_SHIFT;
        let off = (vaddr & GUEST_PAGE_MASK) as usize;
        let slot = self.page_table.slot(vpn);
        if let Some(slot) = slot
            && off + dst.len() <= GUEST_PAGE_SIZE as usize
        {
            // Inline translations and the callbacks use the same mappings.
            // A resident table slot always covers a readable, complete page.
            let backing = unsafe { *slot }.map_addr(|addr| addr & !1).cast::<u8>();
            if !backing.is_null() {
                unsafe {
                    std::ptr::copy_nonoverlapping(backing.add(off), dst.as_mut_ptr(), dst.len());
                }
                return true;
            }
        }
        if !self.guest_read_bytes(vaddr, dst) {
            return false;
        }
        // The commpage requires the clock callback, even with readable backing.
        if !(COMMPAGE_WINDOW_START..COMMPAGE_WINDOW_END).contains(&vaddr)
            && let Some(slot) = slot
            && unsafe { (*slot).is_null() }
            && let Some((prot, backing, len)) = self.page_read_view(vpn)
            && prot & PROT_READ != 0
            && backing.addr() & 1 == 0
            && (len == GUEST_PAGE_SIZE as usize || backing.is_null())
        {
            // An inline load may access any byte of a complete page. Store
            // checks and COW continue through the normal write callback.
            let backing = if backing.is_null() {
                ZERO_PAGE.0.as_ptr()
            } else {
                backing
            };
            let entry = backing
                .cast_mut()
                .cast::<c_void>()
                .map_addr(|addr| addr | 1);
            if self.page_table.store(vpn, entry) {
                self.page_table.read_only.insert(vpn);
            }
        }
        true
    }

    /// Guest-permission-checked write (handles COW splitting; faults on RO or unmapped pages).
    pub fn guest_write_bytes(&mut self, vaddr: u64, src: &[u8]) -> bool {
        let mut cur = vaddr;
        let mut pos = 0usize;
        while pos < src.len() {
            let vpn = cur >> GUEST_PAGE_SHIFT;
            let off = (cur & GUEST_PAGE_MASK) as usize;
            let step = (GUEST_PAGE_SIZE as usize - off).min(src.len() - pos);
            if let Some(slot) = self.page_table.slot(vpn) {
                let backing = unsafe { *slot };
                if !backing.is_null() && backing.addr() & 1 == 0 {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            src.as_ptr().add(pos),
                            backing.cast::<u8>().add(off),
                            step,
                        );
                    }
                    cur += step as u64;
                    pos += step;
                    continue;
                }
            }

            let needs_cow = match self.pages.get(&vpn) {
                None => {
                    let Some(region) = self.regions.containing(cur) else {
                        self.last_fault = Some(VmFault {
                            addr: cur,
                            is_write: true,
                            is_exec: false,
                        });
                        return false;
                    };
                    if region.prot & PROT_WRITE == 0 || !self.materialize_lazy_page(vpn) {
                        self.last_fault = Some(VmFault {
                            addr: cur,
                            is_write: true,
                            is_exec: false,
                        });
                        return false;
                    }
                    false
                }
                Some(e) if (e.prot & PROT_WRITE) == 0 => {
                    self.last_fault = Some(VmFault {
                        addr: cur,
                        is_write: true,
                        is_exec: false,
                    });
                    return false;
                }
                Some(e) => {
                    e.cow
                        || matches!(
                            e.backing,
                            PageBacking::FileView { .. } | PageBacking::LazyZero
                        )
                }
            };

            if needs_cow {
                self.materialize_page(vpn);
            }

            let ptr = self.pages[&vpn].writable_ptr();
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(pos), ptr.add(off), step);
            }
            cur += step as u64;
            pos += step;
        }
        true
    }

    /// Kernel/loader read (ignores guest permission fault tracking).
    pub fn read_bytes(&self, vaddr: u64, dst: &mut [u8]) -> bool {
        self.copy_read_bytes(vaddr, dst, 0).is_ok()
    }

    fn copy_read_bytes(&self, vaddr: u64, dst: &mut [u8], required: u32) -> Result<(), u64> {
        let mut cur = vaddr;
        let mut pos = 0usize;
        while pos < dst.len() {
            let vpn = cur >> GUEST_PAGE_SHIFT;
            let off = (cur & GUEST_PAGE_MASK) as usize;
            let step = (GUEST_PAGE_SIZE as usize - off).min(dst.len() - pos);
            let (prot, ptr, valid_len) = self.page_read_view(vpn).ok_or(cur)?;
            if prot & required != required {
                return Err(cur);
            }
            let avail = valid_len.saturating_sub(off).min(step);
            if avail != 0 {
                unsafe {
                    std::ptr::copy_nonoverlapping(ptr.add(off), dst.as_mut_ptr().add(pos), avail);
                }
            }
            dst[pos + avail..pos + step].fill(0);
            cur += step as u64;
            pos += step;
        }
        Ok(())
    }

    /// Kernel/loader write bypassing guest `PROT_WRITE` (used to update Commpage RW counters
    /// or load Mach-O segments into read-only pages). Splits `FileView` pages if needed.
    pub fn write_bytes_force(&mut self, vaddr: u64, src: &[u8]) -> bool {
        let mut cur = vaddr;
        let mut pos = 0usize;
        while pos < src.len() {
            let vpn = cur >> GUEST_PAGE_SHIFT;
            let off = (cur & GUEST_PAGE_MASK) as usize;
            let step = (GUEST_PAGE_SIZE as usize - off).min(src.len() - pos);
            if !self.pages.contains_key(&vpn) && !self.materialize_lazy_page(vpn) {
                return false;
            }
            self.materialize_page(vpn);
            let ptr = self.pages[&vpn].writable_ptr();
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(pos), ptr.add(off), step);
            }
            cur += step as u64;
            pos += step;
        }
        true
    }

    pub fn read_u32(&self, vaddr: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read_bytes(vaddr, &mut b)
            .then(|| u32::from_le_bytes(b))
    }

    pub fn read_u64(&self, vaddr: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read_bytes(vaddr, &mut b)
            .then(|| u64::from_le_bytes(b))
    }

    pub fn write_u32(&mut self, vaddr: u64, val: u32) -> bool {
        self.guest_write_bytes(vaddr, &val.to_le_bytes())
    }

    pub fn write_u64(&mut self, vaddr: u64, val: u64) -> bool {
        self.guest_write_bytes(vaddr, &val.to_le_bytes())
    }

    pub fn read_cstring(&self, vaddr: u64, max_len: usize) -> Option<String> {
        let mut out = Vec::new();
        'read: while out.len() < max_len {
            let cur = vaddr.checked_add(out.len() as u64)?;
            let off = (cur & GUEST_PAGE_MASK) as usize;
            let step = (GUEST_PAGE_SIZE as usize - off).min(max_len - out.len());
            let (_, ptr, valid_len) = self.page_read_view(cur >> GUEST_PAGE_SHIFT)?;
            let avail = valid_len.saturating_sub(off).min(step);
            if avail == 0 {
                break;
            }
            // The backing may be shared with a guest writer. Scan local
            // copies without borrowing a slice of guest memory.
            let mut chunk = [0u8; 64];
            for i in (0..avail).step_by(chunk.len()) {
                let size = chunk.len().min(avail - i);
                unsafe { std::ptr::copy_nonoverlapping(ptr.add(off + i), chunk.as_mut_ptr(), size) };
                let bytes = &chunk[..size];
                if let Some(nul) = bytes.iter().position(|&byte| byte == 0) {
                    out.extend_from_slice(&bytes[..nul]);
                    break 'read;
                }
                out.extend_from_slice(bytes);
            }
            if avail < step {
                break;
            }
        }
        Some(String::from_utf8(out).unwrap_or_else(|err| {
            String::from_utf8_lossy(err.as_bytes()).into_owned()
        }))
    }

    /// Query protection & region bounds for a guest address (for `mach_vm_region`).
    pub fn query_region(&self, addr: u64) -> Option<(u64, u64, u32, u32)> {
        self.region_at_or_after(addr)
            .map(|region| (region.base, region.len, region.prot, region.max_prot))
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl VmSpace {
    /// Intersect current permissions across a page-aligned memory entry.
    /// Unlike a region query, a hole must not advance to the next mapping.
    pub(crate) fn entry_protection(&self, addr: u64, size: u64) -> Option<u32> {
        let end = addr.checked_add(size)?;
        if size == 0 || end > GUEST_VA_MAX || (addr | size) & GUEST_PAGE_MASK != 0 {
            return None;
        }
        let mut cursor = addr;
        let mut mask = PROT_READ | PROT_WRITE;
        while cursor < end {
            let region = self.regions.containing(cursor)?;
            mask &= region.prot;
            cursor = region.end().min(end);
        }
        Some(mask)
    }

    /// True when every page in the page-aligned range is mapped readable and
    /// cannot become writable (maximum protection excludes `PROT_WRITE`).
    pub(crate) fn entry_is_immutable(&self, addr: u64, size: u64) -> bool {
        let Some(end) = addr.checked_add(size) else {
            return false;
        };
        if size == 0 || end > GUEST_VA_MAX || (addr | size) & GUEST_PAGE_MASK != 0 {
            return false;
        }
        let mut cursor = addr;
        while cursor < end {
            let Some(region) = self.regions.containing(cursor) else {
                return false;
            };
            if region.prot & PROT_READ == 0 || region.max_prot & PROT_WRITE != 0 {
                return false;
            }
            cursor = region.end().min(end);
        }
        true
    }

    /// Reuse a previous export only when the entire section still matches.
    /// In particular, do not expose pages outside a requested subrange.
    pub fn shared_mapping(&self, addr: u64, size: usize) -> Option<Arc<SharedMapping>> {
        if addr & GUEST_PAGE_MASK != 0 || size as u64 & GUEST_PAGE_MASK != 0 {
            return None;
        }
        let start = addr >> GUEST_PAGE_SHIFT;
        let PageBacking::Shared { mapping, .. } = &self.pages.get(&start)?.backing else {
            return None;
        };
        if mapping.len() != size {
            return None;
        }
        for offset in (0..size).step_by(GUEST_PAGE_SIZE as usize) {
            let entry = self
                .pages
                .get(&(start + (offset >> GUEST_PAGE_SHIFT) as u64))?;
            if entry.prot & (PROT_READ | PROT_WRITE) != (PROT_READ | PROT_WRITE)
                || !matches!(&entry.backing, PageBacking::Shared { mapping: m, offset: o }
                    if Arc::ptr_eq(m, mapping) && *o == offset)
            {
                return None;
            }
        }
        Some(mapping.clone())
    }

    /// Copy an OOL descriptor into a new section. Only whole writable pages can
    /// switch to shared backing. Unaligned OOL data is an exact byte snapshot.
    pub fn export_shared(
        &mut self,
        addr: u64,
        size: usize,
        mapping: Arc<SharedMapping>,
        share: bool,
    ) -> Result<(), String> {
        if size != mapping.len()
            || addr < GUEST_VA_MIN
            || addr
                .checked_add(size as u64)
                .is_none_or(|end| end > GUEST_VA_MAX)
        {
            return Err("invalid OOL range".into());
        }
        let start = addr >> GUEST_PAGE_SHIFT;
        let end = align_up_16k(addr + size as u64) >> GUEST_PAGE_SHIFT;
        let mut promote = share && (addr | size as u64) & GUEST_PAGE_MASK == 0;
        let mut aliases = HashMap::new();
        for vpn in start..end {
            let Some(entry) = self.pages.get(&vpn) else {
                let region = self.lazy_zero_region(vpn).ok_or("unmapped OOL source")?;
                if region.prot & PROT_READ == 0 {
                    return Err("unreadable OOL source".into());
                }
                promote &= region.prot & PROT_WRITE != 0;
                continue;
            };
            if entry.prot & PROT_READ == 0 {
                return Err("unreadable OOL source".into());
            }
            // Never detach an existing remote alias or grant writes to a read-only page.
            if entry.prot & PROT_WRITE == 0
                || matches!(
                    entry.backing,
                    PageBacking::Shared { .. } | PageBacking::Device(_)
                )
            {
                promote = false;
            }
            if promote
                && let PageBacking::Anon(page) = &entry.backing
                && Arc::strong_count(page) > 1
                && !entry.cow
                && aliases.insert(page.as_ptr(), vpn).is_some()
            {
                // Two different offsets in one section cannot alias each other.
                promote = false;
            }
        }

        let mut buffer = [0u8; GUEST_PAGE_SIZE as usize];
        for offset in (0..size).step_by(buffer.len()) {
            let len = (size - offset).min(buffer.len());
            if !self.read_bytes(addr + offset as u64, &mut buffer[..len]) {
                return Err("cannot copy OOL source".into());
            }
            buffer[len..].fill(0);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    buffer.as_ptr(),
                    mapping.page_ptr(offset),
                    buffer.len(),
                );
            }
        }
        if promote {
            // The preflight already verified that absent entries are anonymous.
            for vpn in start..end {
                if !self.pages.contains_key(&vpn) {
                    let entry = self.lazy_page(vpn).unwrap();
                    self.pages.insert(vpn, entry);
                }
            }
            let id = self.regions.section_id(&mapping);
            // An existing local remap must continue to see the same storage.
            if !aliases.is_empty() {
                let mut views = Vec::new();
                for (&vpn, entry) in &self.pages {
                    if let PageBacking::Anon(page) = &entry.backing
                        && !entry.cow
                        && !(start..end).contains(&vpn)
                        && let Some(&source) = aliases.get(&page.as_ptr())
                    {
                        views.push((vpn, source));
                    }
                }
                for (vpn, source) in views {
                    let base = vpn << GUEST_PAGE_SHIFT;
                    self.regions.edit(base, base + GUEST_PAGE_SIZE, |r| {
                        r.object_id = id;
                        r.offset = (source - start) << GUEST_PAGE_SHIFT;
                        r.shared = true;
                        r.external_pager = false;
                    });
                    self.share_page(vpn, &mapping, source - start);
                }
            }
            self.regions.edit(addr, addr + size as u64, |r| {
                r.object_id = id;
                r.offset = r.base - addr;
                r.shared = true;
                r.external_pager = false;
            });
            for vpn in start..end {
                self.share_page(vpn, &mapping, vpn - start);
            }
        }
        Ok(())
    }

    fn share_page(&mut self, vpn: u64, mapping: &Arc<SharedMapping>, index: u64) {
        let entry = self.pages.get_mut(&vpn).unwrap();
        entry.backing = PageBacking::Shared {
            mapping: mapping.clone(),
            offset: (index << GUEST_PAGE_SHIFT) as usize,
        };
        entry.cow = false;
        let ptr = entry.fast_rw_ptr();
        self.update_page_table_entry(vpn, ptr);
    }

    /// Install an OOL mapping at a fresh worker-local address, with no execute permission.
    pub fn import_shared(&mut self, mapping: Arc<SharedMapping>) -> Result<u64, String> {
        let size = align_up_16k(mapping.len() as u64);
        let base = self
            .find_free_range(size, 0, false)
            .ok_or("no space for OOL mapping")?;
        self.map_shared_fixed(
            mapping,
            base,
            size,
            0,
            PROT_READ | PROT_WRITE,
            PROT_READ | PROT_WRITE,
        )
    }

    pub(crate) fn map_shared_fixed(
        &mut self,
        mapping: Arc<SharedMapping>,
        base: u64,
        size: u64,
        offset: u64,
        prot: u32,
        max_prot: u32,
    ) -> Result<u64, String> {
        check_protection(prot, max_prot)?;
        let size = mapping_size(size).ok_or("invalid shared mapping size")?;
        if (base | offset) & GUEST_PAGE_MASK != 0
            || base < GUEST_VA_MIN
            || base.checked_add(size).is_none_or(|end| end > GUEST_VA_MAX)
            || offset
                .checked_add(size)
                .is_none_or(|end| end > align_up_16k(mapping.len() as u64))
        {
            return Err("invalid shared mapping range".into());
        }
        self.invalidate_code_when_remapping(base, base + size, prot & PROT_EXEC != 0);
        self.remove_guards(base, base + size);
        self.remove_lazy_file_overlaps(base, base + size);
        self.remove_page_entries(base, base + size);
        self.regions.replace(VmRegion {
            base,
            len: size,
            prot,
            max_prot,
            offset,
            object_id: self.regions.section_id(&mapping),
            shared: true,
            external_pager: false,
        });
        let start = base >> GUEST_PAGE_SHIFT;
        for index in 0..(size >> GUEST_PAGE_SHIFT) {
            let entry = PageEntry {
                prot,
                max_prot,
                cow: false,
                backing: PageBacking::Shared {
                    mapping: mapping.clone(),
                    offset: (offset + (index << GUEST_PAGE_SHIFT)) as usize,
                },
            };
            let ptr = entry.fast_rw_ptr();
            self.pages.insert(start + index, entry);
            self.update_page_table_entry(start + index, ptr);
        }
        Ok(base)
    }
}

#[cfg(test)]
mod region_tests {
    use super::*;
    const A: u64 = GUEST_VA_MIN;
    const P: u64 = GUEST_PAGE_SIZE;
    const B: u64 = A + 128 * P;
    const RW: u32 = PROT_READ | PROT_WRITE;

    #[test]
    fn zero_preserves_lazy_pages_and_aliases() {
        let mut vm = VmSpace::new();
        vm.map_anon_fixed(A, 65 * P, RW, RW).unwrap();
        vm.remap(A + P, B, P, false).unwrap();
        assert!(vm.write_u64(B, 42));
        let original = vm.region_at_or_after(A + P);
        vm.zero_pages(A + 1, 2 * P).unwrap();
        assert!(!vm.pages.contains_key(&(A / P)));
        assert_eq!(vm.region_at_or_after(A + P), original);
        assert_eq!(vm.read_u64(B), Some(0));
        assert!(vm.write_u64(A + P, 43));
        assert_eq!(vm.read_u64(B), Some(43));
    }

    #[test]
    #[cfg(all(windows, target_arch = "x86_64"))]
    fn fork_image_keeps_aliases_private_and_lazy_regions_intact() {
        let mut parent = VmSpace::new();
        parent.map_anon_fixed(A, 64 * P, RW, RW).unwrap();
        parent.map_shared_alias(A, B, P, RW).unwrap();
        assert!(parent.write_u64(A, 17));
        let image = parent.fork_image().unwrap();
        assert!(parent.write_u64(B, 23));
        std::thread::spawn(move || {
            let mut child = image();
            assert_eq!(child.read_u64(A), Some(17));
            assert!(child.write_u64(B, 30));
            assert_eq!(child.read_u64(A), Some(30));
            assert!(child.write_u64(A + 32 * P, 12));
        }).join().unwrap();
        assert_eq!(parent.read_u64(A), Some(23));
        assert_eq!(parent.read_u64(A + 32 * P), Some(0));
    }

    #[test]
    fn sparse_anonymous_pages_follow_protection_and_unmap() {
        let mut vm = VmSpace::new();
        vm.map_anon_fixed(A, 128 * P, PROT_NONE, RW).unwrap();
        let page = A + 80 * P;
        let mut bytes = [0xff; 8];
        assert!(vm.pages.is_empty());
        assert!(!vm.guest_read_bytes(page, &mut bytes));
        vm.protect(page, P, RW).unwrap();
        assert!(vm.guest_read_bytes(page, &mut bytes));
        assert_eq!(bytes, [0; 8]);
        assert!(vm.pages.is_empty());
        vm.unmap(page, P);
        assert!(!vm.guest_read_bytes(page, &mut bytes));
        assert!(!vm.guest_write_bytes(page, &[1]));
        vm.map_anon_fixed(page, P, RW, RW).unwrap();
        assert!(vm.guest_write_bytes(page, &[1]));
        assert_eq!(vm.read_u64(page), Some(1));
    }

    #[test]
    fn region_walk_tracks_protection_holes_and_replacement() {
        let mut vm = VmSpace::new();
        assert!(vm.region_at_or_after(0).is_none());
        vm.map_anon_fixed(A, 3 * P, RW, RW).unwrap();
        vm.map_anon_fixed(A + 3 * P, P, RW, RW).unwrap();
        let first = vm.region_at_or_after(0).unwrap();
        assert_eq!((first.base, first.len, first.offset), (A, 3 * P, 0));
        assert_ne!(first.object_id, 0);
        assert!(!first.shared && !first.external_pager);
        assert_eq!(vm.region_at_or_after(A + 3 * P - 1), Some(first));
        let next = vm.region_at_or_after(A + 3 * P).unwrap();
        assert_ne!(next.object_id, first.object_id);
        assert!(vm.region_at_or_after(A + 4 * P).is_none());
        assert!(vm.region_at_or_after(u64::MAX).is_none());
        assert!(vm.protect(A, 5 * P, PROT_READ).is_err());
        assert_eq!(vm.region_at_or_after(A), Some(first));
        vm.protect(A + P, P, PROT_READ).unwrap();
        let mid = vm.region_at_or_after(A + P + 1).unwrap();
        assert_eq!(
            (mid.base, mid.len, mid.prot, mid.max_prot),
            (A + P, P, PROT_READ, RW)
        );
        assert_eq!((mid.offset, mid.object_id), (P, first.object_id));
        vm.protect(A + P, P, RW).unwrap();
        assert_eq!(vm.region_at_or_after(A), Some(first));
        vm.unmap(A + P, P);
        let tail = vm.region_at_or_after(A + P).unwrap();
        assert_eq!((tail.base, tail.len, tail.offset), (A + 2 * P, P, 2 * P));
        vm.map_anon_fixed(A + P, P, RW, RW).unwrap();
        assert_ne!(
            vm.region_at_or_after(A + P).unwrap().object_id,
            first.object_id
        );
        assert_eq!(vm.region_at_or_after(A + 2 * P), Some(tail));
    }

    #[test]
    fn remap_identity_follows_aliases_but_not_copies() {
        let mut vm = VmSpace::new();
        vm.map_anon_fixed(A, 65 * P, RW, RW).unwrap();
        let original = vm.region_at_or_after(A).unwrap();
        assert!(vm.write_u32(A + P, 42));
        assert_eq!(vm.region_at_or_after(A + P), Some(original));
        vm.map_shared_alias(A + P, B, P, PROT_READ).unwrap();
        let alias = vm.region_at_or_after(B).unwrap();
        assert_eq!(
            (alias.object_id, alias.offset, alias.prot),
            (original.object_id, P, PROT_READ)
        );
        assert!(alias.shared && vm.region_at_or_after(A + P).unwrap().shared);
        vm.remap(B, B + P, P, true).unwrap();
        let private = vm.region_at_or_after(B + P).unwrap();
        assert_ne!(private.object_id, alias.object_id);
        assert!(!private.shared && !private.external_pager);
        vm.remap(A, A + P, 2 * P, false).unwrap();
        let moved = vm.region_at_or_after(A + 2 * P).unwrap();
        assert_eq!(moved.object_id, original.object_id);
        assert_eq!(moved.offset + (A + 2 * P - moved.base), P);
        assert_eq!(vm.read_u32(A + 2 * P), Some(42));
    }

    #[test]
    fn sparse_reservations_have_regions_without_materializing_pages() {
        let mut vm = VmSpace::new();
        let size = 131072 * P;
        vm.map_anon_fixed(A, size, 0, 0).unwrap();
        let guard = vm.region_at_or_after(A + size - 1).unwrap();
        assert_eq!((guard.base, guard.len, guard.max_prot), (A, size, 0));
        assert!(vm.pages.is_empty());
        vm.map_bytes_fixed(B, P, &[1, 2], RW, RW, false).unwrap();
        assert_eq!(vm.region_at_or_after(A).unwrap().len, B - A);
        let tail = vm.region_at_or_after(B + P).unwrap();
        assert_eq!((tail.object_id, tail.offset), (guard.object_id, B + P - A));
        assert_eq!(vm.pages.len(), 1);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn shared_sections_keep_identity_across_local_handles_and_offsets() {
        let mut vm = VmSpace::new();
        let len = (2 * P) as usize;
        let section = Arc::new(SharedMapping::create(len).unwrap());
        vm.map_anon_fixed(A, 2 * P, RW, RW).unwrap();
        vm.remap(A + P, B, P, false).unwrap();
        vm.export_shared(A, len, section.clone(), true).unwrap();
        let other = Arc::new(SharedMapping::open(section.name(), len).unwrap());
        vm.map_shared_fixed(other, B + P, P, P, PROT_READ, RW)
            .unwrap();
        let head = vm.region_at_or_after(A).unwrap();
        assert!(head.shared && !head.external_pager);
        for base in [B, B + P] {
            let alias = vm.region_at_or_after(base).unwrap();
            assert_eq!((alias.object_id, alias.offset), (head.object_id, P));
        }
    }

    #[cfg(windows)]
    #[test]
    fn file_offset_and_external_pager_stop_at_anonymous_pages() {
        let mut vm = VmSpace::new();
        let temp = tempfile::NamedTempFile::new().unwrap();
        temp.as_file().set_len(3 * P).unwrap();
        let file = MappedFile::open_readonly(temp.path()).unwrap();
        vm.map_file_fixed(A, 3 * P, file, P, RW, RW, true).unwrap();
        let view = vm.region_at_or_after(A).unwrap();
        assert_eq!((view.offset, view.len), (P, 2 * P));
        assert!(view.external_pager);
        let bss = vm.region_at_or_after(A + 2 * P).unwrap();
        assert!(!bss.external_pager);
        assert!(vm.write_u32(A, 7));
        assert!(!vm.region_at_or_after(A).unwrap().external_pager);
        assert!(vm.region_at_or_after(A + P).unwrap().external_pager);
    }

    #[cfg(windows)]
    #[test]
    fn copy_protect_reopens_private_cache_data_on_demand() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut temp, &[0x11]).unwrap();
        let size = DEMAND_FILE_PAGE_THRESHOLD;
        temp.as_file().set_len(size).unwrap();
        let file = MappedFile::open_readonly(temp.path()).unwrap();
        let mut vm = VmSpace::new();
        for base in [A, B] {
            vm.map_file_fixed(base, size, file.clone(), 0, PROT_READ, PROT_READ, false)
                .unwrap();
        }
        let mut byte = [0];
        assert!(vm.jit_read_bytes(A, &mut byte));
        assert_eq!(byte, [0x11]);
        assert_eq!(
            vm.protect_with_maximum(A, size, RW, false),
            Err(KERN_PROTECTION_FAILURE)
        );
        assert_eq!(
            vm.protect_with_maximum(A, size + P, RW | VM_PROT_COPY, false),
            Err(KERN_INVALID_ADDRESS)
        );
        assert_eq!(vm.query_region(A), Some((A, size, PROT_READ, PROT_READ)));

        vm.protect_with_maximum(A, size, RW | VM_PROT_COPY, false)
            .unwrap();
        assert_eq!(vm.query_region(A), Some((A, size, RW, RW)));
        assert!(vm.pages.is_empty());
        assert!(vm.guest_write_bytes(A, &[0x22]));
        assert_eq!(vm.read_u32(A), Some(0x22));
        assert_eq!(vm.read_u32(B), Some(0x11));
        assert_eq!(file.as_slice()[0], 0x11);

        vm.protect(A, size, PROT_READ).unwrap();
        assert!(!vm.guest_write_bytes(A, &[0x33]));
        assert_eq!(vm.read_u32(A), Some(0x22));
    }

    #[cfg(windows)]
    #[test]
    fn large_file_mapping_stays_sparse_until_accessed() {
        use std::io::{Seek, SeekFrom, Write};

        let mut temp = tempfile::NamedTempFile::new().unwrap();
        temp.as_file_mut().set_len(2 * 1024 * 1024).unwrap();
        temp.seek(SeekFrom::Start(0)).unwrap();
        temp.write_all(&0x11223344u32.to_le_bytes()).unwrap();
        temp.flush().unwrap();
        let file = MappedFile::open_readonly(temp.path()).unwrap();
        let size = 2 * 1024 * 1024;
        let mut vm = VmSpace::new();

        vm.map_file_fixed(A, size, file, 0, RW, RW, true).unwrap();
        assert!(vm.pages.is_empty());
        assert_eq!(vm.read_u32(A), Some(0x11223344));
        assert!(vm.pages.is_empty());
        assert_eq!(vm.query_region(A), Some((A, size, RW, RW)));

        let mut byte = [0];
        assert!(vm.guest_read_bytes(A + P, &mut byte));
        vm.protect(A + P, P, PROT_NONE).unwrap();
        assert!(!vm.guest_read_bytes(A + P, &mut byte));
        vm.protect(A + P, P, RW).unwrap();
        assert!(vm.guest_read_bytes(A + P, &mut byte));
        assert!(vm.write_bytes_force(A + P, &0xaabbccddu32.to_le_bytes()));
        assert_eq!(vm.pages.len(), 1);
        assert_eq!(vm.read_u32(A + P), Some(0xaabbccdd));
        assert_eq!(vm.read_u32(A), Some(0x11223344));
        vm.unmap(A, P);
        assert_eq!(vm.read_u32(A), None);
    }
}
