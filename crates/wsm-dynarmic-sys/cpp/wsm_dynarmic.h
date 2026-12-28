#pragma once

#include <cstdint>
#include <cstddef>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct WsmDynarmicJit WsmDynarmicJit;

typedef struct WsmDynarmicCallbacks {
    void* user_data;
    // Returns 1 and writes *out_insn on success, or 0 on NoExecuteFault.
    uint8_t (*memory_read_code)(void* user_data, uint64_t vaddr, uint32_t* out_insn);
    uint8_t (*memory_read_8)(void* user_data, uint64_t vaddr);
    uint16_t (*memory_read_16)(void* user_data, uint64_t vaddr);
    uint32_t (*memory_read_32)(void* user_data, uint64_t vaddr);
    uint64_t (*memory_read_64)(void* user_data, uint64_t vaddr);
    void (*memory_read_128)(void* user_data, uint64_t vaddr, uint64_t* out_lo, uint64_t* out_hi);

    void (*memory_write_8)(void* user_data, uint64_t vaddr, uint8_t value);
    void (*memory_write_16)(void* user_data, uint64_t vaddr, uint16_t value);
    void (*memory_write_32)(void* user_data, uint64_t vaddr, uint32_t value);
    void (*memory_write_64)(void* user_data, uint64_t vaddr, uint64_t value);
    void (*memory_write_128)(void* user_data, uint64_t vaddr, uint64_t lo, uint64_t hi);

    void (*call_svc)(void* user_data, uint32_t swi);
    uint8_t (*pointer_auth)(void* user_data, uint64_t pointer, uint64_t modifier, uint32_t operation, uint64_t* result);
    void (*exception_raised)(void* user_data, uint64_t pc, uint32_t exception_code);
    void (*ic_operation)(void* user_data, uint32_t op, uint64_t vaddr);
    uint64_t (*get_cntpct)(void* user_data);
} WsmDynarmicCallbacks;

typedef struct WsmDynarmicConfig {
    WsmDynarmicCallbacks callbacks;
    void** page_table;
    size_t page_table_address_space_bits;
    uint64_t* tpidr_el0_ptr;
    const uint64_t* tpidrro_el0_ptr;
    uint64_t cntfrq_el0;
    size_t interpret_threshold;
    size_t code_cache_size;
    uint8_t check_halt_on_memory_access;
} WsmDynarmicConfig;

void wsm_dynarmic_set_block_cache(void* base, uint32_t bytes);
uint32_t wsm_dynarmic_cache_hits();
size_t wsm_dynarmic_profile(void* base, uint64_t* out, size_t capacity);
void wsm_dynarmic_pretranslate(WsmDynarmicJit* jit, uint64_t location);
WsmDynarmicJit* wsm_dynarmic_create(const WsmDynarmicConfig* config);
void wsm_dynarmic_destroy(WsmDynarmicJit* jit);

uint32_t wsm_dynarmic_run(WsmDynarmicJit* jit);
uint32_t wsm_dynarmic_step(WsmDynarmicJit* jit);
void wsm_dynarmic_halt(WsmDynarmicJit* jit, uint32_t reason);
void wsm_dynarmic_clear_halt(WsmDynarmicJit* jit, uint32_t reason);
void wsm_dynarmic_invalidate_cache_range(WsmDynarmicJit* jit, uint64_t vaddr, uint64_t size);
void wsm_dynarmic_clear_cache(WsmDynarmicJit* jit);
void wsm_dynarmic_clear_exclusive_state(WsmDynarmicJit* jit);

uint64_t wsm_dynarmic_get_reg(const WsmDynarmicJit* jit, size_t index);
void wsm_dynarmic_set_reg(WsmDynarmicJit* jit, size_t index, uint64_t value);
void wsm_dynarmic_get_regs(const WsmDynarmicJit* jit, uint64_t out_regs[31]);
void wsm_dynarmic_set_regs(WsmDynarmicJit* jit, const uint64_t regs[31]);

uint64_t wsm_dynarmic_get_sp(const WsmDynarmicJit* jit);
void wsm_dynarmic_set_sp(WsmDynarmicJit* jit, uint64_t value);
uint64_t wsm_dynarmic_get_pc(const WsmDynarmicJit* jit);
void wsm_dynarmic_set_pc(WsmDynarmicJit* jit, uint64_t value);
uint32_t wsm_dynarmic_get_pstate(const WsmDynarmicJit* jit);
void wsm_dynarmic_set_pstate(WsmDynarmicJit* jit, uint32_t value);
uint32_t wsm_dynarmic_get_fpcr(const WsmDynarmicJit* jit);
void wsm_dynarmic_set_fpcr(WsmDynarmicJit* jit, uint32_t value);
uint32_t wsm_dynarmic_get_fpsr(const WsmDynarmicJit* jit);
void wsm_dynarmic_set_fpsr(WsmDynarmicJit* jit, uint32_t value);

void wsm_dynarmic_get_vec(const WsmDynarmicJit* jit, size_t index, uint64_t* out_lo, uint64_t* out_hi);
void wsm_dynarmic_set_vec(WsmDynarmicJit* jit, size_t index, uint64_t lo, uint64_t hi);
void wsm_dynarmic_get_vectors(WsmDynarmicJit* jit, uint64_t out[64]);
void wsm_dynarmic_set_vectors(WsmDynarmicJit* jit, const uint64_t vectors[64]);

#ifdef __cplusplus
}
#endif
