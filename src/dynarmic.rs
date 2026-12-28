//! High-performance AArch64/arm64e CPU backend powered by `x86sim/dynarmic` (0BSD).

use std::cell::Cell;
use std::ffi::c_void;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use wsm_dynarmic_sys as ffi;

use crate::commpage::{APPLE_TIMEBASE_HZ, COMM_PAGE_APPROX_TIME_OFF, COMMPAGE_RW_BASE, HostClock};
use crate::vm::{VmFault, VmSpace};

type PointerMac = Hmac<Sha256>;
// macOS arm64e packed pointers (including Objective-C isa) reserve the low
// 47 bits for addresses even when WSM allocates a smaller guest VA range.
const PAC_SHIFT: u32 = 47;
const USER_ADDRESS_MASK: u64 = (1 << PAC_SHIFT) - 1;
const PAC_MASK: u64 = (1u64 << 55) - (1 << PAC_SHIFT);
const DATA_TOP_BYTE_MASK: u64 = 0xff << 56;

// Bit 55 selects the address range. libdispatch signs negative sentinel
// values as well as user addresses. Data pointers also retain their TBI tag.
fn canonical_pointer(pointer: u64, data: bool) -> u64 {
    let mask = USER_ADDRESS_MASK | if data { DATA_TOP_BYTE_MASK } else { 0 };
    if pointer & (1 << 55) != 0 {
        pointer | !mask
    } else {
        pointer & mask
    }
}

/// Pointer keys live with the guest address space across CPU recreation.
pub(crate) struct GuestPointerKeys {
    instructions: [PointerMac; 2],
    data: [PointerMac; 2],
    generic: PointerMac,
    signatures: Box<[Cell<Option<PointerSignature>>]>,
}

const SIGNATURE_BITS: u32 = 14;

#[derive(Clone, Copy)]
struct PointerSignature {
    address: u64,
    modifier: u64,
    key: u32,
    signed: u64,
}

impl GuestPointerKeys {
    pub(crate) fn initialize(vm: &mut VmSpace) -> Result<(), String> {
        if vm.pointer_auth_keys.is_none() {
            vm.pointer_auth_keys = Some(Self::new().map_err(|error| {
                format!("initialize guest pointer authentication keys: {error}")
            })?);
        }
        Ok(())
    }

    pub(crate) fn sign_cache_pointer(
        &self,
        target: u64,
        slot: u64,
        auth: wsm_fwprep::cache::dsc::CachePointerAuth,
    ) -> Option<u64> {
        use wsm_fwprep::cache::dsc::CachePointerKey;

        let operation = match auth.key {
            CachePointerKey::InstructionA => 0,
            CachePointerKey::InstructionB => 1,
            CachePointerKey::DataA => 4,
            CachePointerKey::DataB => 5,
        };
        let diversity = u64::from(auth.diversity);
        // arm64e blends a 16-bit discriminator into the high bits of the storage address.
        let modifier = if auth.address_diversity {
            (slot & 0x0000_ffff_ffff_ffff) | (diversity << 48)
        } else {
            diversity
        };
        self.apply(target, modifier, operation)
    }

    pub(crate) fn authenticate_function_pointer(&self, pointer: u64) -> Option<u64> {
        self.apply(pointer, 0, 2)
    }

    fn new() -> Result<Self, getrandom::Error> {
        fn new_key() -> Result<PointerMac, getrandom::Error> {
            let mut secret = [0u8; 32];
            getrandom::fill(&mut secret)?;
            let mut key = PointerMac::new_from_slice(&secret).expect("HMAC accepts a 32-byte key");
            key.update(b"WSM arm64e pointer\0");
            Ok(key)
        }

        Ok(Self {
            instructions: [new_key()?, new_key()?],
            data: [new_key()?, new_key()?],
            generic: new_key()?,
            signatures: vec![Cell::new(None); 1 << SIGNATURE_BITS].into_boxed_slice(),
        })
    }

    fn apply(&self, pointer: u64, modifier: u64, operation: u32) -> Option<u64> {
        match operation {
            8 => return Some(canonical_pointer(pointer, false)),
            9 => return Some(canonical_pointer(pointer, true)),
            10 => {
                let code = Self::digest(&self.generic, pointer, modifier);
                return Some(code & 0xffff_ffff_0000_0000);
            }
            _ => {}
        }

        let key_index = (operation & 1) as usize;
        let key = match operation {
            0..=3 => &self.instructions[key_index],
            4..=7 => &self.data[key_index],
            _ => return None,
        };
        let authenticate = (operation & 2) != 0;
        let address = canonical_pointer(pointer, operation >= 4);
        if !authenticate && address != pointer {
            return None;
        }

        // Repeated calls at the same stack depth commonly sign the same
        // return address. Cache the expected signature with the VM's keys,
        // and always compare the supplied pointer on authentication.
        let key_id = operation & !2;
        let hash = (address ^ modifier.rotate_left(23) ^ u64::from(key_id))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let slot = &self.signatures[(hash >> (64 - SIGNATURE_BITS)) as usize];
        let signed = match slot.get() {
            Some(entry)
                if entry.address == address && entry.modifier == modifier && entry.key == key_id =>
            {
                entry.signed
            }
            _ => {
                let value = Self::digest(key, address, modifier);
                let tag = (value % (PAC_MASK >> PAC_SHIFT) + 1) << PAC_SHIFT;
                let signed = address ^ tag;
                slot.set(Some(PointerSignature {
                    address,
                    modifier,
                    key: key_id,
                    signed,
                }));
                signed
            }
        };
        if authenticate {
            return bool::from(signed.ct_eq(&pointer)).then_some(address);
        }
        Some(signed)
    }

    fn digest(key: &PointerMac, value: u64, modifier: u64) -> u64 {
        let mut mac = key.clone();
        mac.update(&value.to_le_bytes());
        mac.update(&modifier.to_le_bytes());
        let digest = mac.finalize().into_bytes();
        u64::from_le_bytes(digest[..8].try_into().expect("SHA-256 digest prefix"))
    }
}

/// Complete EL0 AArch64/arm64e thread register state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadContext {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub nzcv: u32,
    pub v: [[u64; 2]; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
}

impl Default for ThreadContext {
    fn default() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            nzcv: 0,
            v: [[0; 2]; 32],
            fpcr: 0,
            fpsr: 0,
            tpidr_el0: 0,
            tpidrro_el0: 0,
        }
    }
}

/// Reason `DynarmicCpu::run_until_event` returned control to the WSM runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepExit {
    /// Guest executed `SVC #imm16` (PC already points to the instruction after `SVC`).
    Svc(u16),
    /// Precise memory fault at `pc` accessing `fault.addr`.
    MemFault { pc: u64, fault: VmFault },
    /// Undefined/unallocated instruction or breakpoint exception at `pc`.
    UndefinedInsn { pc: u64, code: u32 },
    /// Single-step or halt requested externally.
    Halted { reason: u32 },
}

/// Callback state shared between Rust and the `wsm-dynarmic-sys` C++ bridge.
struct CallbackBridge {
    jit: *mut ffi::WsmDynarmicJit,
    vm: *mut VmSpace,
    clock: *const HostClock,
    pending_exit: Option<StepExit>,
    exec_code: Option<Vec<(u64, u32)>>,
}

/// AArch64/arm64e execution engine backed by `x86sim/dynarmic`.
pub struct DynarmicCpu {
    jit: *mut ffi::WsmDynarmicJit,
    bridge: Box<CallbackBridge>,
    page_table: *mut *mut c_void,
    /// Heap-pinned TLS slots so Dynarmic's inline `MRS/MSR TPIDR*_EL0` pointers stay valid.
    tpidr_el0: Box<u64>,
    tpidrro_el0: Box<u64>,
}

impl DynarmicCpu {
    pub fn new(
        vm: &mut VmSpace,
        clock: &HostClock,
        interpret_threshold: usize,
    ) -> Result<Self, String> {
        GuestPointerKeys::initialize(vm)?;
        let mut tpidr_el0 = Box::new(0u64);
        let tpidrro_el0 = Box::new(0u64);

        let mut bridge = Box::new(CallbackBridge {
            jit: std::ptr::null_mut(),
            vm: vm as *mut VmSpace,
            clock: clock as *const HostClock,
            pending_exit: None,
            exec_code: None,
        });

        let bridge_ptr = (&mut *bridge as *mut CallbackBridge) as *mut c_void;
        let cfg = ffi::WsmDynarmicConfig {
            callbacks: ffi::WsmDynarmicCallbacks {
                user_data: bridge_ptr,
                memory_read_code: Some(cb_memory_read_code),
                memory_read_8: cb_memory_read_8,
                memory_read_16: cb_memory_read_16,
                memory_read_32: cb_memory_read_32,
                memory_read_64: cb_memory_read_64,
                memory_read_128: cb_memory_read_128,
                memory_write_8: cb_memory_write_8,
                memory_write_16: cb_memory_write_16,
                memory_write_32: cb_memory_write_32,
                memory_write_64: cb_memory_write_64,
                memory_write_128: cb_memory_write_128,
                call_svc: Some(cb_call_svc),
                pointer_auth: Some(cb_pointer_auth),
                exception_raised: Some(cb_exception_raised),
                ic_operation: Some(cb_ic_operation),
                get_cntpct: Some(cb_get_cntpct),
            },
            page_table: vm.page_table_ptr(),
            page_table_address_space_bits: vm.page_table_address_bits(),
            tpidr_el0_ptr: &mut *tpidr_el0 as *mut u64,
            tpidrro_el0_ptr: &*tpidrro_el0 as *const u64,
            cntfrq_el0: APPLE_TIMEBASE_HZ,
            interpret_threshold,
            // AppKit and SwiftUI can fill 128 MiB several times during login.
            // Dynarmic evicts the entire code cache on overflow. On Windows
            // this reserves address space and commits pages on demand.
            code_cache_size: if std::env::var_os("WSM_PHASE5").as_deref() == Some("1".as_ref()) {
                384 * 1024 * 1024
            } else {
                64 * 1024 * 1024
            },
            check_halt_on_memory_access: 1,
        };

        if let Some(cache) = crate::session::worker_cache() {
            // The worker pins its private view for the lifetime of the process.
            unsafe {
                ffi::wsm_dynarmic_set_block_cache(cache.page_ptr(0).cast(), cache.len() as u32);
            }
        }
        let jit = unsafe { ffi::wsm_dynarmic_create(&cfg) };
        if jit.is_null() {
            return Err("wsm_dynarmic_create returned null".into());
        }
        bridge.jit = jit;

        Ok(Self {
            jit,
            bridge,
            page_table: cfg.page_table,
            tpidr_el0,
            tpidrro_el0,
        })
    }

    // xpcproxy soon execs the service it was asked to launch. Retain the
    // instruction words seen by the translator for this one transition.
    pub(crate) fn new_for_proxy(vm: &mut VmSpace, clock: &HostClock) -> Result<Self, String> {
        let mut cpu = Self::new(vm, clock, 0)?;
        cpu.bridge.exec_code = Some(Vec::new());
        Ok(cpu)
    }

    pub(crate) fn reuse_after_exec(&mut self, vm: &mut VmSpace) -> Result<bool, String> {
        use crate::vm::{GUEST_PAGE_MASK, GUEST_PAGE_SIZE};
        let Some(words) = self.bridge.exec_code.take() else {
            return Ok(false);
        };
        if self.page_table.is_null() || self.page_table != vm.page_table_ptr() {
            return Ok(false);
        }
        GuestPointerKeys::initialize(vm)?;
        // Recheck every translated instruction, including execute permission.
        // A changed page also invalidates blocks that straddle its boundary.
        // This replaces the blanket invalidations queued by the new loader.
        let mut changed = std::collections::BTreeSet::new();
        for (pc, word) in words {
            if vm.fetch_code_u32(pc) != Some(word) {
                changed.insert(pc & !GUEST_PAGE_MASK);
            }
        }
        vm.take_icache_invalidations();
        for base in changed {
            self.invalidate_cache_range(base, GUEST_PAGE_SIZE);
        }
        self.clear_exclusive_state();
        Ok(true)
    }

    pub fn load_context(&mut self, ctx: &ThreadContext) {
        unsafe {
            ffi::wsm_dynarmic_set_regs(self.jit, ctx.x.as_ptr());
            ffi::wsm_dynarmic_set_sp(self.jit, ctx.sp);
            ffi::wsm_dynarmic_set_pc(self.jit, ctx.pc);
            ffi::wsm_dynarmic_set_pstate(self.jit, ctx.nzcv);
            ffi::wsm_dynarmic_set_fpcr(self.jit, ctx.fpcr);
            ffi::wsm_dynarmic_set_fpsr(self.jit, ctx.fpsr);
            ffi::wsm_dynarmic_set_vectors(self.jit, ctx.v.as_ptr().cast());
        }
        *self.tpidr_el0 = ctx.tpidr_el0;
        *self.tpidrro_el0 = ctx.tpidrro_el0;
    }

    pub fn store_context(&self, ctx: &mut ThreadContext) {
        unsafe {
            ffi::wsm_dynarmic_get_regs(self.jit, ctx.x.as_mut_ptr());
            ctx.sp = ffi::wsm_dynarmic_get_sp(self.jit);
            ctx.pc = ffi::wsm_dynarmic_get_pc(self.jit);
            ctx.nzcv = ffi::wsm_dynarmic_get_pstate(self.jit);
            ctx.fpcr = ffi::wsm_dynarmic_get_fpcr(self.jit);
            ctx.fpsr = ffi::wsm_dynarmic_get_fpsr(self.jit);
            ffi::wsm_dynarmic_get_vectors(self.jit, ctx.v.as_mut_ptr().cast());
        }
        ctx.tpidr_el0 = *self.tpidr_el0;
        ctx.tpidrro_el0 = *self.tpidrro_el0;
    }

    #[inline]
    pub fn set_tpidrro_el0(&mut self, val: u64) {
        *self.tpidrro_el0 = val;
    }

    #[inline]
    pub fn get_tpidrro_el0(&self) -> u64 {
        *self.tpidrro_el0
    }

    #[inline]
    pub fn set_tpidr_el0(&mut self, val: u64) {
        *self.tpidr_el0 = val;
    }

    #[inline]
    pub fn get_tpidr_el0(&self) -> u64 {
        *self.tpidr_el0
    }

    pub fn invalidate_cache_range(&mut self, vaddr: u64, size: u64) {
        if size > 0 {
            unsafe {
                ffi::wsm_dynarmic_invalidate_cache_range(self.jit, vaddr, size);
            }
        }
    }

    pub fn clear_cache(&mut self) {
        unsafe {
            ffi::wsm_dynarmic_clear_cache(self.jit);
        }
    }

    /// Flush any pending VM code invalidations and execute guest code until SVC, fault, or exception.
    pub fn run_until_event(
        &mut self,
        vm: &mut VmSpace,
        clock: &HostClock,
        ctx: &mut ThreadContext,
    ) -> StepExit {
        loop {
            match self.run_slice(vm, clock, ctx) {
                StepExit::Halted { reason: 0 } => continue,
                exit => return exit,
            }
        }
    }

    pub(crate) fn clear_exclusive_state(&mut self) {
        unsafe { ffi::wsm_dynarmic_clear_exclusive_state(self.jit) }
    }

    pub(crate) fn pretranslate(&mut self, vm: &mut VmSpace, clock: &HostClock, location: u64) {
        self.bridge.vm = vm;
        self.bridge.clock = clock;
        unsafe { ffi::wsm_dynarmic_pretranslate(self.jit, location) }
    }

    /// Return Halted(0) on quantum expiration so a task can rotate guest threads.
    pub(crate) fn run_slice(
        &mut self,
        vm: &mut VmSpace,
        clock: &HostClock,
        ctx: &mut ThreadContext,
    ) -> StepExit {
        // Re-bind live pointers in case caller moved VmSpace/HostClock on the stack.
        self.bridge.vm = vm as *mut VmSpace;
        self.bridge.clock = clock as *const HostClock;
        self.bridge.pending_exit = None;
        vm.last_fault = None;

        for (base, size) in vm.take_icache_invalidations() {
            self.invalidate_cache_range(base, size);
        }

        self.load_context(ctx);
        let reason = unsafe {
            ffi::wsm_dynarmic_clear_halt(
                self.jit,
                ffi::HALT_STEP
                    | ffi::HALT_MEMORY_ABORT
                    | ffi::HALT_USER_DEFINED_1
                    | ffi::HALT_USER_DEFINED_2,
            );
            // Dynarmic services IC IVAU/IALLU before returning. Resume at the
            // saved PC only for a pure invalidation, never swallow another event.
            loop {
                let reason = ffi::wsm_dynarmic_run(self.jit);
                if reason != ffi::HALT_CACHE_INVALIDATION
                    || self.bridge.pending_exit.is_some()
                    || vm.last_fault.is_some()
                {
                    break reason;
                }
            }
        };
        self.store_context(ctx);

        if let Some(exit) = self.bridge.pending_exit.take() {
            return exit;
        }
        if let Some(fault) = vm.last_fault.take() {
            return StepExit::MemFault { pc: ctx.pc, fault };
        }
        StepExit::Halted { reason }
    }

    /// Execute a single guest instruction via Dynarmic's Step() API.
    pub fn step_one(
        &mut self,
        vm: &mut VmSpace,
        clock: &HostClock,
        ctx: &mut ThreadContext,
    ) -> StepExit {
        self.bridge.vm = vm as *mut VmSpace;
        self.bridge.clock = clock as *const HostClock;
        self.bridge.pending_exit = None;
        vm.last_fault = None;

        for (base, size) in vm.take_icache_invalidations() {
            self.invalidate_cache_range(base, size);
        }

        self.load_context(ctx);
        let reason = unsafe {
            ffi::wsm_dynarmic_clear_halt(
                self.jit,
                ffi::HALT_STEP
                    | ffi::HALT_MEMORY_ABORT
                    | ffi::HALT_USER_DEFINED_1
                    | ffi::HALT_USER_DEFINED_2,
            );
            ffi::wsm_dynarmic_step(self.jit)
        };
        self.store_context(ctx);

        if let Some(exit) = self.bridge.pending_exit.take() {
            return exit;
        }
        if let Some(fault) = vm.last_fault.take() {
            return StepExit::MemFault { pc: ctx.pc, fault };
        }
        StepExit::Halted { reason }
    }
}

impl Drop for DynarmicCpu {
    fn drop(&mut self) {
        if !self.jit.is_null() {
            unsafe {
                ffi::wsm_dynarmic_destroy(self.jit);
            }
            self.jit = std::ptr::null_mut();
        }
    }
}

#[inline]
unsafe fn bridge_mut<'a>(user_data: *mut c_void) -> &'a mut CallbackBridge {
    unsafe { &mut *(user_data as *mut CallbackBridge) }
}

unsafe fn trigger_mem_abort(b: &mut CallbackBridge) {
    // Do NOT snapshot PC here — Dynarmic updates jit_state.pc to the exact faulting
    // instruction inside EmitCheckMemoryAbort right after this callback returns!
    // run_until_event() reads vm.last_fault and the precise post-abort ctx.pc.
    unsafe {
        ffi::wsm_dynarmic_halt(b.jit, ffi::HALT_MEMORY_ABORT);
    }
}

unsafe extern "C" fn cb_memory_read_code(
    user_data: *mut c_void,
    vaddr: u64,
    out_insn: *mut u32,
) -> u8 {
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &*b.vm };
    let instruction = vm.fetch_code_u32(vaddr);
    if let Some(words) = &mut b.exec_code {
        // Bound storage even for a proxy that never execs. A translated
        // fetch fault also requires a fresh CPU in the next image.
        if let Some(word) = instruction
            && words.len() < 262_144
        {
            words.push((vaddr, word));
        } else {
            b.exec_code = None;
        }
    }
    if let Some(word) = instruction {
        unsafe { *out_insn = word };
        1
    } else {
        0
    }
}

// Darwin EL0 enables Top Byte Ignore for data pointers. Tagged addresses
// fall through Dynarmic's bounded page table to these callbacks. Preserve
// bits 55:0 so malformed addresses still fault, and leave fetches unchanged.
#[inline]
fn data_addr(vaddr: u64) -> u64 {
    vaddr & 0x00ff_ffff_ffff_ffff
}

unsafe extern "C" fn cb_memory_read_8(user_data: *mut c_void, vaddr: u64) -> u8 {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    let mut buf = [0u8; 1];
    if vm.jit_read_bytes(vaddr, &mut buf) {
        buf[0]
    } else {
        unsafe { trigger_mem_abort(b) };
        0
    }
}

unsafe extern "C" fn cb_memory_read_16(user_data: *mut c_void, vaddr: u64) -> u16 {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    let mut buf = [0u8; 2];
    if vm.jit_read_bytes(vaddr, &mut buf) {
        u16::from_le_bytes(buf)
    } else {
        unsafe { trigger_mem_abort(b) };
        0
    }
}

unsafe extern "C" fn cb_memory_read_32(user_data: *mut c_void, vaddr: u64) -> u32 {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    let mut buf = [0u8; 4];
    if vm.jit_read_bytes(vaddr, &mut buf) {
        u32::from_le_bytes(buf)
    } else {
        unsafe { trigger_mem_abort(b) };
        0
    }
}

unsafe extern "C" fn cb_memory_read_64(user_data: *mut c_void, vaddr: u64) -> u64 {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    let mut buf = [0u8; 8];
    if vm.jit_read_bytes(vaddr, &mut buf) {
        // The commpage is guest read-only, so its loads go through this
        // callback. Keep time moving even in loops with no intervening SVC.
        if vaddr == COMMPAGE_RW_BASE + COMM_PAGE_APPROX_TIME_OFF as u64 {
            unsafe { &*b.clock }.now_ticks_24mhz()
        } else {
            u64::from_le_bytes(buf)
        }
    } else {
        unsafe { trigger_mem_abort(b) };
        0
    }
}

unsafe extern "C" fn cb_memory_read_128(
    user_data: *mut c_void,
    vaddr: u64,
    out_lo: *mut u64,
    out_hi: *mut u64,
) {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    let mut buf = [0u8; 16];
    if vm.jit_read_bytes(vaddr, &mut buf) {
        unsafe {
            *out_lo = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            *out_hi = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        }
    } else {
        unsafe {
            *out_lo = 0;
            *out_hi = 0;
            trigger_mem_abort(b);
        }
    }
}

unsafe extern "C" fn cb_memory_write_8(user_data: *mut c_void, vaddr: u64, value: u8) {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    if !vm.guest_write_bytes(vaddr, &[value]) {
        unsafe { trigger_mem_abort(b) };
    }
}

unsafe extern "C" fn cb_memory_write_16(user_data: *mut c_void, vaddr: u64, value: u16) {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    if !vm.guest_write_bytes(vaddr, &value.to_le_bytes()) {
        unsafe { trigger_mem_abort(b) };
    }
}

unsafe extern "C" fn cb_memory_write_32(user_data: *mut c_void, vaddr: u64, value: u32) {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    if !vm.guest_write_bytes(vaddr, &value.to_le_bytes()) {
        unsafe { trigger_mem_abort(b) };
    }
}

unsafe extern "C" fn cb_memory_write_64(user_data: *mut c_void, vaddr: u64, value: u64) {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    if !vm.guest_write_bytes(vaddr, &value.to_le_bytes()) {
        unsafe { trigger_mem_abort(b) };
    }
}

unsafe extern "C" fn cb_memory_write_128(user_data: *mut c_void, vaddr: u64, lo: u64, hi: u64) {
    let vaddr = data_addr(vaddr);
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &mut *b.vm };
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&lo.to_le_bytes());
    buf[8..16].copy_from_slice(&hi.to_le_bytes());
    if !vm.guest_write_bytes(vaddr, &buf) {
        unsafe { trigger_mem_abort(b) };
    }
}

unsafe extern "C" fn cb_call_svc(user_data: *mut c_void, swi: u32) {
    let b = unsafe { bridge_mut(user_data) };
    b.pending_exit = Some(StepExit::Svc(swi as u16));
    unsafe {
        ffi::wsm_dynarmic_halt(b.jit, ffi::HALT_USER_DEFINED_1);
    }
}

unsafe extern "C" fn cb_pointer_auth(
    user_data: *mut c_void,
    pointer: u64,
    modifier: u64,
    operation: u32,
    result: *mut u64,
) -> u8 {
    let b = unsafe { bridge_mut(user_data) };
    let vm = unsafe { &*b.vm };
    let Some(value) = vm
        .pointer_auth_keys
        .as_ref()
        .and_then(|keys| keys.apply(pointer, modifier, operation))
    else {
        return 0;
    };
    unsafe { result.write(value) };
    1
}

unsafe extern "C" fn cb_exception_raised(user_data: *mut c_void, pc: u64, code: u32) {
    let b = unsafe { bridge_mut(user_data) };
    if code == ffi::EXC_NO_EXECUTE_FAULT {
        b.pending_exit = Some(StepExit::MemFault {
            pc,
            fault: VmFault {
                addr: pc,
                is_write: false,
                is_exec: true,
            },
        });
    } else {
        b.pending_exit = Some(StepExit::UndefinedInsn { pc, code });
    }
    unsafe {
        ffi::wsm_dynarmic_halt(b.jit, ffi::HALT_USER_DEFINED_2);
    }
}

unsafe extern "C" fn cb_ic_operation(user_data: *mut c_void, op: u32, vaddr: u64) {
    let b = unsafe { bridge_mut(user_data) };
    unsafe {
        if op == 0 {
            // IC IVAU: invalidate 64-byte cache line
            ffi::wsm_dynarmic_invalidate_cache_range(b.jit, vaddr & !63, 64);
        } else {
            ffi::wsm_dynarmic_clear_cache(b.jit);
        }
    }
}

unsafe extern "C" fn cb_get_cntpct(user_data: *mut c_void) -> u64 {
    let b = unsafe { bridge_mut(user_data) };
    let clock = unsafe { &*b.clock };
    clock.now_ticks_24mhz()
}
