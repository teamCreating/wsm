//! WSM's execution boundary: Phase 0 Interpreter & Baseline JIT alongside Phase 2
//! unified 16 KiB virtual memory, `x86sim/dynarmic` backend, and real Mach-O / `dyld` runtime.
mod arm;
pub mod commpage;
mod darwin;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod dynarmic;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod ipc;
#[cfg(all(windows, target_arch = "x86_64"))]
mod jit;
pub mod loader;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod runtime;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod session;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod shared;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod surface;
pub mod vfs;
pub mod vm;

pub use darwin::Darwin;

pub(crate) fn system_services_enabled() -> bool {
    std::env::var_os("WSM_SYSTEM_SERVICES")
        .or_else(|| std::env::var_os("WSM_PHASE5"))
        .as_deref()
        == Some(std::ffi::OsStr::new("1"))
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub nzcv: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Memory {
    base: u64,
    data: Vec<u8>,
}

impl Memory {
    pub fn new(base: u64, size: usize) -> Self {
        assert!(size == 0 || base.checked_add((size - 1) as u64).is_some());
        Self {
            base,
            data: vec![0; size],
        }
    }

    fn range(&self, addr: u64, len: usize) -> Option<std::ops::Range<usize>> {
        let start = usize::try_from(addr.checked_sub(self.base)?).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.data.len()).then_some(start..end)
    }

    pub fn read(&self, addr: u64, len: usize) -> Option<&[u8]> {
        Some(&self.data[self.range(addr, len)?])
    }

    pub fn write(&mut self, addr: u64, bytes: &[u8]) -> bool {
        let Some(range) = self.range(addr, bytes.len()) else {
            return false;
        };
        self.data[range].copy_from_slice(bytes);
        true
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Engine {
    Interpreter,
    #[cfg(all(windows, target_arch = "x86_64"))]
    Jit,
    #[cfg(all(windows, target_arch = "x86_64"))]
    Dynarmic,
}

pub struct Machine {
    pub cpu: Cpu,
    pub kernel: Darwin,
    pub memory: Memory,
    text: Box<[u32]>,
    entry: u64,
    #[cfg(all(windows, target_arch = "x86_64"))]
    cache: std::collections::HashMap<u64, jit::Block>,
}

impl Machine {
    pub fn new(entry: u64, words: &[u32], memory: Memory) -> Result<Self, String> {
        let end = entry
            .checked_add(std::mem::size_of_val(words) as u64)
            .ok_or("code address overflow")?;
        if words.is_empty() || !entry.is_multiple_of(4) {
            return Err("expected nonempty, aligned A64 text".into());
        }
        if !memory.data.is_empty()
            && memory.base < end
            && (entry as u128) < memory.base as u128 + memory.data.len() as u128
        {
            return Err("code and data overlap".into());
        }
        Ok(Self {
            cpu: Cpu {
                pc: entry,
                ..Cpu::default()
            },
            kernel: Darwin::default(),
            memory,
            text: words.into(),
            entry,
            #[cfg(all(windows, target_arch = "x86_64"))]
            cache: Default::default(),
        })
    }

    /// Execute at most 'budget' guest instructions. None means the timeslice ended.
    pub fn run(&mut self, engine: Engine, mut budget: u64) -> Result<Option<i32>, String> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        if matches!(engine, Engine::Dynarmic) {
            return self.run_with_dynarmic(budget);
        }
        while budget != 0 {
            let pc = self.cpu.pc;
            let words = pc
                .checked_sub(self.entry)
                .filter(|n| n % 4 == 0)
                .and_then(|n| usize::try_from(n / 4).ok())
                .and_then(|index| self.text.get(index..))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("invalid instruction fetch at {pc:#x}"))?;
            let svc = match engine {
                Engine::Interpreter => {
                    let op = arm::decode(words[0]).ok_or_else(|| unsupported(pc, words[0]))?;
                    budget -= 1;
                    arm::step(&mut self.cpu, &mut self.memory, op)?
                }
                #[cfg(all(windows, target_arch = "x86_64"))]
                Engine::Jit => {
                    use std::collections::hash_map::Entry;
                    // No links between blocks yet. Evict only between calls.
                    if self.cache.len() >= 4096 && !self.cache.contains_key(&pc) {
                        self.cache.clear();
                    }
                    let block = match self.cache.entry(pc) {
                        Entry::Occupied(slot) => slot.into_mut(),
                        Entry::Vacant(slot) => slot.insert(jit::Block::new(pc, words)?),
                    };
                    if block.len > budget {
                        // No branch or SVC before the final operation of a block.
                        // Avoid compiling a new prefix each time a slice ends.
                        for &word in &words[..budget as usize] {
                            let op = arm::decode(word).expect("decoded block prefix");
                            arm::step(&mut self.cpu, &mut self.memory, op)?;
                        }
                        return Ok(None);
                    } else {
                        block.run(&mut self.cpu, &mut self.memory, &mut budget, words)?
                    }
                }
                #[cfg(all(windows, target_arch = "x86_64"))]
                Engine::Dynarmic => unreachable!("handled by run_with_dynarmic"),
            };
            if let Some(imm) = svc
                && let Some(exit) = self.kernel.svc(&mut self.cpu, &mut self.memory, imm)?
            {
                return Ok(Some(exit));
            }
        }
        Ok(None)
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    fn run_with_dynarmic(&mut self, budget: u64) -> Result<Option<i32>, String> {
        use crate::commpage::HostClock;
        use crate::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
        use crate::vm::{PROT_EXEC, PROT_READ, PROT_WRITE, VmSpace, align_down_16k, align_up_16k};

        if budget == 0 {
            return Ok(None);
        }
        if self.entry + (self.text.len() * 4) as u64 > vm::GUEST_VA_MAX
            || (!self.memory.data.is_empty()
                && self
                    .memory
                    .base
                    .checked_add(self.memory.data.len() as u64)
                    .is_none_or(|end| end > vm::GUEST_VA_MAX))
        {
            return Err("Machine image exceeds Dynarmic address space".into());
        }
        let mut vm = VmSpace::new();
        let clock = HostClock::new();
        let data_base = self.memory.base;
        let text_bytes: Vec<u8> = self.text.iter().flat_map(|w| w.to_le_bytes()).collect();
        let text_start = align_down_16k(self.entry);
        let text_end = align_up_16k(self.entry + text_bytes.len() as u64);
        let rx = PROT_READ | PROT_EXEC;
        let rw = PROT_READ | PROT_WRITE;
        vm.map_anon_fixed(text_start, text_end - text_start, rx, rx | PROT_WRITE)?;

        // Machine permits disjoint byte ranges within one 16 KiB page. Map
        // each page once, combining permissions only on the shared edge.
        if !self.memory.data.is_empty() {
            let start = align_down_16k(data_base);
            let end = align_up_16k(data_base + self.memory.data.len() as u64);
            if start < text_start {
                vm.map_anon_fixed(start, end.min(text_start) - start, rw, rw)?;
            }
            if end > text_end {
                let tail = start.max(text_end);
                vm.map_anon_fixed(tail, end - tail, rw, rw)?;
            }
            let common = start.max(text_start);
            if common < end.min(text_end) {
                vm.protect(common, end.min(text_end) - common, rw | PROT_EXEC)?;
            }
            if !vm.write_bytes_force(data_base, &self.memory.data) {
                return Err("cannot initialize guest data".into());
            }
        }
        if !vm.write_bytes_force(self.entry, &text_bytes) {
            return Err("cannot initialize guest text".into());
        }

        let mut ctx = ThreadContext {
            x: self.cpu.x,
            sp: self.cpu.sp,
            pc: self.cpu.pc,
            nzcv: self.cpu.nzcv,
            ..ThreadContext::default()
        };

        let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0)?;
        // The differential harness has an exact instruction budget. The
        // full Darwin process uses run_until_event for block execution.
        for _ in 0..budget {
            let exit = cpu.step_one(&mut vm, &clock, &mut ctx);

            self.cpu.x = ctx.x;
            self.cpu.sp = ctx.sp;
            self.cpu.pc = ctx.pc;
            self.cpu.nzcv = ctx.nzcv;

            match exit {
                StepExit::Svc(imm) => {
                    // Sync data back to self.memory before invoking Phase 0 Darwin::svc
                    if !self.memory.data.is_empty() {
                        vm.read_bytes(data_base, &mut self.memory.data);
                    }
                    let res = self.kernel.svc(&mut self.cpu, &mut self.memory, imm)?;
                    // Sync any kernel writes back into VmSpace
                    if !self.memory.data.is_empty() {
                        vm.write_bytes_force(data_base, &self.memory.data);
                    }
                    ctx.x = self.cpu.x;
                    ctx.sp = self.cpu.sp;
                    ctx.pc = self.cpu.pc;
                    ctx.nzcv = self.cpu.nzcv;
                    if let Some(code) = res {
                        return Ok(Some(code));
                    }
                }
                StepExit::MemFault { pc, fault } => {
                    if !self.memory.data.is_empty() {
                        vm.read_bytes(data_base, &mut self.memory.data);
                    }
                    return Err(format!(
                        "memory fault at pc={pc:#x} addr={:#x} write={}",
                        fault.addr, fault.is_write
                    ));
                }
                StepExit::UndefinedInsn { pc, code } => {
                    return Err(format!("undefined instruction (exc={code}) at {pc:#x}"));
                }
                StepExit::Halted { reason } => {
                    use wsm_dynarmic_sys::{HALT_CACHE_INVALIDATION, HALT_STEP};
                    if reason & !(HALT_STEP | HALT_CACHE_INVALIDATION) != 0 {
                        return Err(format!("unexpected Dynarmic halt {reason:#x}"));
                    }
                }
            }
        }
        if !self.memory.data.is_empty() {
            vm.read_bytes(data_base, &mut self.memory.data);
        }
        Ok(None)
    }
}

fn unsupported(pc: u64, word: u32) -> String {
    format!("unsupported A64 instruction {word:#010x} at {pc:#x}")
}
