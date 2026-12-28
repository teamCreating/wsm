//! Raw FFI bindings to WSM's bundled `x86sim/dynarmic` (0BSD) AArch64/arm64e JIT backend.

use libmimalloc_sys as _;
use std::ffi::c_void;

pub const HALT_STEP: u32 = 0x0000_0001;
pub const HALT_CACHE_INVALIDATION: u32 = 0x0000_0002;
pub const HALT_MEMORY_ABORT: u32 = 0x0000_0004;
pub const HALT_USER_DEFINED_1: u32 = 0x0100_0000;
pub const HALT_USER_DEFINED_2: u32 = 0x0200_0000;

pub const EXC_UNALLOCATED_ENCODING: u32 = 0;
pub const EXC_RESERVED_VALUE: u32 = 1;
pub const EXC_UNPREDICTABLE_INSTRUCTION: u32 = 2;
pub const EXC_WAIT_FOR_INTERRUPT: u32 = 3;
pub const EXC_WAIT_FOR_EVENT: u32 = 4;
pub const EXC_SEND_EVENT: u32 = 5;
pub const EXC_SEND_EVENT_LOCAL: u32 = 6;
pub const EXC_YIELD: u32 = 7;
pub const EXC_BREAKPOINT: u32 = 8;
pub const EXC_NO_EXECUTE_FAULT: u32 = 9;
pub const EXC_POINTER_AUTHENTICATION_FAILURE: u32 = 10;

#[repr(C)]
pub struct WsmDynarmicJit {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WsmDynarmicCallbacks {
    pub user_data: *mut c_void,
    pub memory_read_code: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32) -> u8>,
    pub memory_read_8: unsafe extern "C" fn(*mut c_void, u64) -> u8,
    pub memory_read_16: unsafe extern "C" fn(*mut c_void, u64) -> u16,
    pub memory_read_32: unsafe extern "C" fn(*mut c_void, u64) -> u32,
    pub memory_read_64: unsafe extern "C" fn(*mut c_void, u64) -> u64,
    pub memory_read_128: unsafe extern "C" fn(*mut c_void, u64, *mut u64, *mut u64),
    pub memory_write_8: unsafe extern "C" fn(*mut c_void, u64, u8),
    pub memory_write_16: unsafe extern "C" fn(*mut c_void, u64, u16),
    pub memory_write_32: unsafe extern "C" fn(*mut c_void, u64, u32),
    pub memory_write_64: unsafe extern "C" fn(*mut c_void, u64, u64),
    pub memory_write_128: unsafe extern "C" fn(*mut c_void, u64, u64, u64),
    pub call_svc: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub pointer_auth: Option<unsafe extern "C" fn(*mut c_void, u64, u64, u32, *mut u64) -> u8>,
    pub exception_raised: Option<unsafe extern "C" fn(*mut c_void, u64, u32)>,
    pub ic_operation: Option<unsafe extern "C" fn(*mut c_void, u32, u64)>,
    pub get_cntpct: Option<unsafe extern "C" fn(*mut c_void) -> u64>,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WsmDynarmicConfig {
    pub callbacks: WsmDynarmicCallbacks,
    pub page_table: *mut *mut c_void,
    pub page_table_address_space_bits: usize,
    pub tpidr_el0_ptr: *mut u64,
    pub tpidrro_el0_ptr: *const u64,
    pub cntfrq_el0: u64,
    pub interpret_threshold: usize,
    pub code_cache_size: usize,
    pub check_halt_on_memory_access: u8,
}

unsafe extern "C" {
    pub fn wsm_dynarmic_set_block_cache(base: *mut c_void, bytes: u32);
    pub fn wsm_dynarmic_cache_hits() -> u32;
    pub fn wsm_dynarmic_profile(base: *mut c_void, out: *mut u64, capacity: usize) -> usize;
    pub fn wsm_dynarmic_pretranslate(jit: *mut WsmDynarmicJit, location: u64);
    pub fn wsm_dynarmic_create(config: *const WsmDynarmicConfig) -> *mut WsmDynarmicJit;
    pub fn wsm_dynarmic_destroy(jit: *mut WsmDynarmicJit);
    pub fn wsm_dynarmic_run(jit: *mut WsmDynarmicJit) -> u32;
    pub fn wsm_dynarmic_step(jit: *mut WsmDynarmicJit) -> u32;
    pub fn wsm_dynarmic_halt(jit: *mut WsmDynarmicJit, reason: u32);
    pub fn wsm_dynarmic_clear_halt(jit: *mut WsmDynarmicJit, reason: u32);
    pub fn wsm_dynarmic_invalidate_cache_range(jit: *mut WsmDynarmicJit, vaddr: u64, size: u64);
    pub fn wsm_dynarmic_clear_cache(jit: *mut WsmDynarmicJit);
    pub fn wsm_dynarmic_clear_exclusive_state(jit: *mut WsmDynarmicJit);

    pub fn wsm_dynarmic_get_reg(jit: *const WsmDynarmicJit, index: usize) -> u64;
    pub fn wsm_dynarmic_set_reg(jit: *mut WsmDynarmicJit, index: usize, value: u64);
    pub fn wsm_dynarmic_get_regs(jit: *const WsmDynarmicJit, out_regs: *mut u64);
    pub fn wsm_dynarmic_set_regs(jit: *mut WsmDynarmicJit, regs: *const u64);

    pub fn wsm_dynarmic_get_sp(jit: *const WsmDynarmicJit) -> u64;
    pub fn wsm_dynarmic_set_sp(jit: *mut WsmDynarmicJit, value: u64);
    pub fn wsm_dynarmic_get_pc(jit: *const WsmDynarmicJit) -> u64;
    pub fn wsm_dynarmic_set_pc(jit: *mut WsmDynarmicJit, value: u64);
    pub fn wsm_dynarmic_get_pstate(jit: *const WsmDynarmicJit) -> u32;
    pub fn wsm_dynarmic_set_pstate(jit: *mut WsmDynarmicJit, value: u32);
    pub fn wsm_dynarmic_get_fpcr(jit: *const WsmDynarmicJit) -> u32;
    pub fn wsm_dynarmic_set_fpcr(jit: *mut WsmDynarmicJit, value: u32);
    pub fn wsm_dynarmic_get_fpsr(jit: *const WsmDynarmicJit) -> u32;
    pub fn wsm_dynarmic_set_fpsr(jit: *mut WsmDynarmicJit, value: u32);

    pub fn wsm_dynarmic_get_vec(
        jit: *const WsmDynarmicJit,
        index: usize,
        out_lo: *mut u64,
        out_hi: *mut u64,
    );
    pub fn wsm_dynarmic_set_vec(jit: *mut WsmDynarmicJit, index: usize, lo: u64, hi: u64);
    pub fn wsm_dynarmic_get_vectors(jit: *mut WsmDynarmicJit, out_vectors: *mut u64);
    pub fn wsm_dynarmic_set_vectors(jit: *mut WsmDynarmicJit, vectors: *const u64);
}
