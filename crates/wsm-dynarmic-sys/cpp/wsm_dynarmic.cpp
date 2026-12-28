#include "wsm_dynarmic.h"

#include <cstring>
#include <memory>

// The translator allocates many short-lived IR nodes and register lists.
// Define the C++ new/delete replacements in exactly one translation unit.
#include <mimalloc-new-delete.h>

#include <dynarmic/interface/A64/a64.h>
#include <dynarmic/interface/A64/config.h>
#include <dynarmic/interface/exclusive_monitor.h>
#include <dynarmic/interface/halt_reason.h>

namespace {

class BridgeCallbacks final : public Dynarmic::A64::UserCallbacks {
public:
    explicit BridgeCallbacks(const WsmDynarmicConfig& config)
        : cb_(config.callbacks),
          pages_(config.page_table),
          address_bits_(config.page_table_address_space_bits
                            ? config.page_table_address_space_bits
                            : 38) {}

    std::optional<std::uint32_t> MemoryReadCode(Dynarmic::A64::VAddr vaddr) override {
        uint32_t insn = 0;
        if (cb_.memory_read_code && cb_.memory_read_code(cb_.user_data, vaddr, &insn)) {
            return insn;
        }
        return std::nullopt;
    }

    std::uint8_t MemoryRead8(Dynarmic::A64::VAddr vaddr) override {
        return Load(vaddr, cb_.memory_read_8);
    }
    std::uint16_t MemoryRead16(Dynarmic::A64::VAddr vaddr) override {
        return Load(vaddr, cb_.memory_read_16);
    }
    std::uint32_t MemoryRead32(Dynarmic::A64::VAddr vaddr) override {
        return Load(vaddr, cb_.memory_read_32);
    }
    std::uint64_t MemoryRead64(Dynarmic::A64::VAddr vaddr) override {
        return Load(vaddr, cb_.memory_read_64);
    }
    Dynarmic::A64::Vector MemoryRead128(Dynarmic::A64::VAddr vaddr) override {
        uint64_t lo = 0, hi = 0;
        cb_.memory_read_128(cb_.user_data, vaddr, &lo, &hi);
        return Dynarmic::A64::Vector{lo, hi};
    }

    void MemoryWrite8(Dynarmic::A64::VAddr vaddr, std::uint8_t value) override {
        Store(vaddr, value, cb_.memory_write_8);
    }
    void MemoryWrite16(Dynarmic::A64::VAddr vaddr, std::uint16_t value) override {
        Store(vaddr, value, cb_.memory_write_16);
    }
    void MemoryWrite32(Dynarmic::A64::VAddr vaddr, std::uint32_t value) override {
        Store(vaddr, value, cb_.memory_write_32);
    }
    void MemoryWrite64(Dynarmic::A64::VAddr vaddr, std::uint64_t value) override {
        Store(vaddr, value, cb_.memory_write_64);
    }
    void MemoryWrite128(Dynarmic::A64::VAddr vaddr, Dynarmic::A64::Vector value) override {
        cb_.memory_write_128(cb_.user_data, vaddr, value[0], value[1]);
    }

    bool MemoryWriteExclusive8(Dynarmic::A64::VAddr vaddr, std::uint8_t value, std::uint8_t expected) override {
        if (MemoryRead8(vaddr) == expected) {
            MemoryWrite8(vaddr, value);
            return true;
        }
        return false;
    }
    bool MemoryWriteExclusive16(Dynarmic::A64::VAddr vaddr, std::uint16_t value, std::uint16_t expected) override {
        if (MemoryRead16(vaddr) == expected) {
            MemoryWrite16(vaddr, value);
            return true;
        }
        return false;
    }
    bool MemoryWriteExclusive32(Dynarmic::A64::VAddr vaddr, std::uint32_t value, std::uint32_t expected) override {
        if (MemoryRead32(vaddr) == expected) {
            MemoryWrite32(vaddr, value);
            return true;
        }
        return false;
    }
    bool MemoryWriteExclusive64(Dynarmic::A64::VAddr vaddr, std::uint64_t value, std::uint64_t expected) override {
        if (MemoryRead64(vaddr) == expected) {
            MemoryWrite64(vaddr, value);
            return true;
        }
        return false;
    }
    bool MemoryWriteExclusive128(Dynarmic::A64::VAddr vaddr, Dynarmic::A64::Vector value, Dynarmic::A64::Vector expected) override {
        auto cur = MemoryRead128(vaddr);
        if (cur[0] == expected[0] && cur[1] == expected[1]) {
            MemoryWrite128(vaddr, value);
            return true;
        }
        return false;
    }

    void InterpreterFallback(Dynarmic::A64::VAddr pc, size_t /*num_instructions*/) override {
        if (cb_.exception_raised) {
            cb_.exception_raised(cb_.user_data, pc, 0);
        }
    }

    void CallSVC(std::uint32_t swi) override {
        if (cb_.call_svc) {
            cb_.call_svc(cb_.user_data, swi);
        }
    }

    bool PointerAuth(std::uint64_t pointer, std::uint64_t modifier, Dynarmic::A64::PointerAuthOperation operation, std::uint64_t& result) override {
        return cb_.pointer_auth && cb_.pointer_auth(cb_.user_data, pointer, modifier, static_cast<std::uint32_t>(operation), &result);
    }

    void ExceptionRaised(Dynarmic::A64::VAddr pc, Dynarmic::A64::Exception exception) override {
        if (cb_.exception_raised) {
            cb_.exception_raised(cb_.user_data, pc, static_cast<uint32_t>(exception));
        }
    }

    void InstructionCacheOperationRaised(Dynarmic::A64::InstructionCacheOperation op, Dynarmic::A64::VAddr value) override {
        if (cb_.ic_operation) {
            cb_.ic_operation(cb_.user_data, static_cast<uint32_t>(op), value);
        }
    }

    void DataCacheOperationRaised(Dynarmic::A64::DataCacheOperation op, Dynarmic::A64::VAddr value) override {
        if (op == Dynarmic::A64::DataCacheOperation::ZeroByVA) {
            // DC ZVA: zero 64-byte cache line (dczid_el0 = 4 -> 4 << 4 = 64 bytes)
            const uint64_t aligned = value & ~uint64_t{63};
            for (uint64_t off = 0; off < 64; off += 8) {
                MemoryWrite64(aligned + off, 0);
            }
        }
    }

    void AddTicks(std::uint64_t /*ticks*/) override {}
    std::uint64_t GetTicksRemaining() override { return 1'000'000; }

    std::uint64_t GetCNTPCT() override {
        return cb_.get_cntpct ? cb_.get_cntpct(cb_.user_data) : 0;
    }

private:
    template <typename T, bool Write>
    void* PageAddress(std::uint64_t vaddr) const {
        constexpr unsigned page_bits = 14;
        constexpr std::uint64_t page_size = 1 << page_bits;
        vaddr &= 0x00ff'ffff'ffff'ffffULL;
        const auto offset = vaddr & (page_size - 1);
        if (!pages_ || address_bits_ >= 64 || (vaddr >> address_bits_) != 0 ||
            offset + sizeof(T) > page_size) {
            return nullptr;
        }
        const auto entry = reinterpret_cast<std::uintptr_t>(pages_[vaddr >> page_bits]);
        if (entry == 0 || (Write && (entry & 1) != 0)) {
            return nullptr;
        }
        return reinterpret_cast<void*>((entry & ~std::uintptr_t{1}) + offset);
    }

    // LSE and exclusive operations can enter the bridge even for resident
    // pages. Use their live table entries before crossing into the VM.
    template <typename T>
    T Load(std::uint64_t vaddr, T (*fallback)(void*, std::uint64_t)) const {
        T value;
        if (const auto address = PageAddress<T, false>(vaddr)) {
            std::memcpy(&value, address, sizeof(value));
            return value;
        }
        return fallback(cb_.user_data, vaddr);
    }

    template <typename T>
    void Store(std::uint64_t vaddr, T value, void (*fallback)(void*, std::uint64_t, T)) const {
        if (const auto address = PageAddress<T, true>(vaddr)) {
            std::memcpy(address, &value, sizeof(value));
        } else {
            fallback(cb_.user_data, vaddr, value);
        }
    }

    WsmDynarmicCallbacks cb_;
    void** pages_;
    size_t address_bits_;
};

}  // namespace

struct WsmDynarmicJit {
    std::unique_ptr<Dynarmic::ExclusiveMonitor> monitor;
    std::unique_ptr<BridgeCallbacks> callbacks;
    std::unique_ptr<Dynarmic::A64::Jit> jit;
};

extern "C" {

WsmDynarmicJit* wsm_dynarmic_create(const WsmDynarmicConfig* config) {
    if (!config) return nullptr;
    // This direct-mapped table is only a dispatch accelerator. A miss
    // still looks up the complete block map. Keep the eagerly zeroed
    // footprint to 512 KiB per worker, including short-lived daemons.
    static const bool dispatch_configured = [] {
        Dynarmic::A64::Jit::SetFastDispatchEntries(32768);
        return true;
    }();
    auto wrapper = std::make_unique<WsmDynarmicJit>();
    wrapper->monitor = std::make_unique<Dynarmic::ExclusiveMonitor>(1);
    wrapper->callbacks = std::make_unique<BridgeCallbacks>(*config);

    Dynarmic::A64::UserConfig uc;
    uc.callbacks = wrapper->callbacks.get();
    uc.global_monitor = wrapper->monitor.get();
    uc.processor_id = 0;
    uc.tpidr_el0 = config->tpidr_el0_ptr;
    uc.tpidrro_el0 = config->tpidrro_el0_ptr;
    uc.dczid_el0 = 4;  // 64-byte DC ZVA block (Apple Silicon)
    uc.ctr_el0 = 0x8444C004;
    uc.cntfrq_el0 = config->cntfrq_el0 ? config->cntfrq_el0 : 24'000'000ULL;
    uc.wall_clock_cntpct = true;
    uc.enable_pointer_authentication = config->callbacks.pointer_auth != nullptr;
    // GetTicksRemaining bounds a guest scheduling quantum, including code
    // that never executes a syscall (for instance a spin lock).
    uc.enable_cycle_counting = true;
    uc.check_halt_on_memory_access = config->check_halt_on_memory_access != 0;
    uc.define_unpredictable_behaviour = true;
    uc.hook_hint_instructions = false;
    uc.interpret_threshold = config->interpret_threshold;
    uc.code_cache_size = config->code_cache_size ? config->code_cache_size : (64 * 1024 * 1024);

    if (config->page_table != nullptr) {
        uc.page_table = config->page_table;
        uc.page_table_address_space_bits = config->page_table_address_space_bits ? config->page_table_address_space_bits : 38;
        uc.silently_mirror_page_table = false;
        uc.absolute_offset_page_table = false;
        uc.page_table_pointer_mask_bits = 1;
        uc.detect_misaligned_access_via_page_table = 16 | 32 | 64 | 128;
        uc.only_detect_misalignment_via_page_table_on_page_boundary = true;
    }

    wrapper->jit = std::make_unique<Dynarmic::A64::Jit>(uc);
    return wrapper.release();
}

void wsm_dynarmic_destroy(WsmDynarmicJit* jit) {
    delete jit;
}

void wsm_dynarmic_pretranslate(WsmDynarmicJit* jit, uint64_t location) {
    jit->jit->Pretranslate(location);
}

uint32_t wsm_dynarmic_run(WsmDynarmicJit* jit) {
    return static_cast<uint32_t>(jit->jit->Run());
}

uint32_t wsm_dynarmic_step(WsmDynarmicJit* jit) {
    return static_cast<uint32_t>(jit->jit->Step());
}

void wsm_dynarmic_halt(WsmDynarmicJit* jit, uint32_t reason) {
    jit->jit->HaltExecution(static_cast<Dynarmic::HaltReason>(reason));
}

void wsm_dynarmic_clear_halt(WsmDynarmicJit* jit, uint32_t reason) {
    jit->jit->ClearHalt(static_cast<Dynarmic::HaltReason>(reason));
}

void wsm_dynarmic_invalidate_cache_range(WsmDynarmicJit* jit, uint64_t vaddr, uint64_t size) {
    jit->jit->InvalidateCacheRange(vaddr, size);
}

void wsm_dynarmic_clear_cache(WsmDynarmicJit* jit) {
    jit->jit->ClearCache();
}

void wsm_dynarmic_clear_exclusive_state(WsmDynarmicJit* jit) {
    jit->jit->ClearExclusiveState();
}

uint64_t wsm_dynarmic_get_reg(const WsmDynarmicJit* jit, size_t index) {
    return jit->jit->GetRegister(index);
}

void wsm_dynarmic_set_reg(WsmDynarmicJit* jit, size_t index, uint64_t value) {
    jit->jit->SetRegister(index, value);
}

void wsm_dynarmic_get_regs(const WsmDynarmicJit* jit, uint64_t out_regs[31]) {
    const auto regs = jit->jit->GetRegisters();
    std::memcpy(out_regs, regs.data(), 31 * sizeof(uint64_t));
}

void wsm_dynarmic_set_regs(WsmDynarmicJit* jit, const uint64_t regs[31]) {
    std::array<std::uint64_t, 31> arr;
    std::memcpy(arr.data(), regs, 31 * sizeof(uint64_t));
    jit->jit->SetRegisters(arr);
}

uint64_t wsm_dynarmic_get_sp(const WsmDynarmicJit* jit) { return jit->jit->GetSP(); }
void wsm_dynarmic_set_sp(WsmDynarmicJit* jit, uint64_t value) { jit->jit->SetSP(value); }
uint64_t wsm_dynarmic_get_pc(const WsmDynarmicJit* jit) { return jit->jit->GetPC(); }
void wsm_dynarmic_set_pc(WsmDynarmicJit* jit, uint64_t value) { jit->jit->SetPC(value); }
uint32_t wsm_dynarmic_get_pstate(const WsmDynarmicJit* jit) { return jit->jit->GetPstate(); }
void wsm_dynarmic_set_pstate(WsmDynarmicJit* jit, uint32_t value) { jit->jit->SetPstate(value); }
uint32_t wsm_dynarmic_get_fpcr(const WsmDynarmicJit* jit) { return jit->jit->GetFpcr(); }
void wsm_dynarmic_set_fpcr(WsmDynarmicJit* jit, uint32_t value) { jit->jit->SetFpcr(value); }
uint32_t wsm_dynarmic_get_fpsr(const WsmDynarmicJit* jit) { return jit->jit->GetFpsr(); }
void wsm_dynarmic_set_fpsr(WsmDynarmicJit* jit, uint32_t value) { jit->jit->SetFpsr(value); }

void wsm_dynarmic_get_vec(const WsmDynarmicJit* jit, size_t index, uint64_t* out_lo, uint64_t* out_hi) {
    const auto v = jit->jit->GetVector(index);
    if (out_lo) *out_lo = v[0];
    if (out_hi) *out_hi = v[1];
}

void wsm_dynarmic_set_vec(WsmDynarmicJit* jit, size_t index, uint64_t lo, uint64_t hi) {
    jit->jit->SetVector(index, Dynarmic::A64::Vector{lo, hi});
}

void wsm_dynarmic_get_vectors(WsmDynarmicJit* jit, uint64_t out[64]) {
    std::memcpy(out, jit->jit->GetStatePointers().vec, 64 * sizeof(uint64_t));
}

void wsm_dynarmic_set_vectors(WsmDynarmicJit* jit, const uint64_t vectors[64]) {
    std::memcpy(jit->jit->GetStatePointers().vec, vectors, 64 * sizeof(uint64_t));
}

}  // extern "C"
