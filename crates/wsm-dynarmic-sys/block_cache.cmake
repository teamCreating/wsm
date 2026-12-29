# Build overlays only. Fail at configure time if a pinned integration point moves.
function(wsm_replace var before after)
    string(FIND "${${var}}" "${before}" pos)
    if(pos EQUAL -1)
        message(FATAL_ERROR "Update the Dynarmic block cache hook: ${before}")
    endif()
    string(REPLACE "${before}" "${after}" result "${${var}}")
    set(${var} "${result}" PARENT_SCOPE)
endfunction()

set(backend "${DYNARMIC_ROOT}/src/dynarmic/backend/x64")
# The prelude's worst-case reservation would otherwise stay committed even
# in idle workers. Release only whole unused pages, then grow at the tail.
# The base and every generated instruction address stay fixed.
set(code_source "${backend}/block_of_code.cpp")
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${code_source}")
file(READ "${code_source}" code_impl)
wsm_replace(code_impl [=[    code_begin = getCurr();
    ClearCache();]=] [=[    code_begin = getCurr();
#ifdef _WIN32
    constexpr size_t chunk = 64 * 1024;
    const size_t keep = (size_ + chunk - 1) & ~(chunk - 1);
    if (keep < committed_size && VirtualFree(top_ + keep, committed_size - keep, MEM_DECOMMIT))
        committed_size = keep;
#endif
    ClearCache();]=])
wsm_replace(code_impl [=[        committed_size = std::min<size_t>(maxSize_, committed_size + codesize);
#    ifdef DYNARMIC_ENABLE_NO_EXECUTE_SUPPORT
        VirtualAlloc(top_, committed_size, MEM_COMMIT, PAGE_READWRITE);
#    else
        VirtualAlloc(top_, committed_size, MEM_COMMIT, PAGE_EXECUTE_READWRITE);
#    endif]=] [=[        constexpr size_t chunk = 1024 * 1024;
        const size_t end = std::min<size_t>(maxSize_, (size_ + codesize + chunk - 1) & ~(chunk - 1));
#    ifdef DYNARMIC_ENABLE_NO_EXECUTE_SUPPORT
        constexpr DWORD access = PAGE_READWRITE;
#    else
        constexpr DWORD access = PAGE_EXECUTE_READWRITE;
#    endif
        if (end > committed_size) {
            if (!VirtualAlloc(top_ + committed_size, end - committed_size, MEM_COMMIT, access))
                throw std::bad_alloc{};
            committed_size = end;
        }]=])
file(CONFIGURE OUTPUT "${WSM_DYNARMIC_OVERLAY}/block_of_code.cpp" CONTENT "${code_impl}" @ONLY)
set_source_files_properties("${code_source}" TARGET_DIRECTORY dynarmic PROPERTIES HEADER_FILE_ONLY ON)
target_sources(dynarmic PRIVATE "${WSM_DYNARMIC_OVERLAY}/block_of_code.cpp")
set(xbyak_dir "${DYNARMIC_ROOT}/externals/xbyak/xbyak")
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS
    "${xbyak_dir}/xbyak.h" "${backend}/a64_emit_x64.h" "${backend}/a64_interface.cpp")
file(READ "${xbyak_dir}/xbyak.h" assembler)
# Label branches stay inside their own block. Track external rel32 destinations
# at the point of encoding, without guessing which immediates are pointers.
wsm_replace(assembler "#define XBYAK_XBYAK_H_" [=[#define XBYAK_XBYAK_H_
#include "block_capture.h"]=])
wsm_replace(assembler "makeJmp(inner::VerifyInInt32(reinterpret_cast<const uint8_t*>(addr) - getCurr()), type, shortCode, longCode, longPref);" [=[const auto* start = getCurr();
            makeJmp(inner::VerifyInInt32(reinterpret_cast<const uint8_t*>(addr) - getCurr()), type, shortCode, longCode, longPref);
            if (auto* c = WsmBlocks::recording) c->branch(start, getCurr(), addr);]=])
wsm_replace(assembler "setModRM(0, reg, 5);" [=[setModRM(0, reg, 5);
            if (WsmBlocks::recording) WsmBlocks::recording->skip = true;]=])
file(GENERATE OUTPUT "${WSM_DYNARMIC_OVERLAY}/xbyak/xbyak.h" CONTENT "${assembler}")
configure_file("${xbyak_dir}/xbyak_mnemonic.h" "${WSM_DYNARMIC_OVERLAY}/xbyak/xbyak_mnemonic.h" COPYONLY)
configure_file(cpp/block_capture.h "${WSM_DYNARMIC_OVERLAY}/block_capture.h" COPYONLY)

wsm_replace(emit_header "u32& head = heads[target.Value()];" [=[if (auto* c = WsmBlocks::recording) c->link(site, target.Value(), kind);
            u32& head = heads[target.Value()];]=])
file(READ "${backend}/a64_emit_x64.h" emitter)
wsm_replace(emitter "BlockDescriptor Emit(IR::Block& block);" [=[BlockDescriptor Emit(IR::Block& block);
    CodePtr RestoreBlock(IR::LocationDescriptor location, const WsmBlocks::Entry& entry);
    size_t counted_link_cycles = 0;
    CodePtr pointer_auth_thunk = nullptr;
    CodePtr auth_fault_thunk = nullptr;]=])
file(GENERATE OUTPUT "${WSM_DYNARMIC_OVERLAY}/dynarmic/backend/x64/a64_emit_x64.h" CONTENT "${emitter}")

file(READ "${backend}/a64_interface.cpp" interface)
# The A64 pass forwards reads across a memory operation but keeps all writes
# preceding it in case the access aborts. Give trapping callbacks the same
# treatment. In particular, an AUT failure can leave the block before a later
# write to the same register. This keeps precise faults with the pass enabled.
set(get_set_source "${DYNARMIC_ROOT}/src/dynarmic/ir/opt/a64_get_set_elimination_pass.cpp")
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${get_set_source}")
file(READ "${get_set_source}" get_set)
wsm_replace(get_set "if (inst->IsMemoryReadOrWrite()) {"
    [=[if (inst->IsMemoryReadOrWrite() || inst->CausesCPUException() ||
            inst->GetOpcode() == IR::Opcode::A64DataCacheOperationRaised ||
            inst->GetOpcode() == IR::Opcode::A64InstructionCacheOperationRaised ||
            inst->GetOpcode() == IR::Opcode::CallHostFunction) {]=])
file(CONFIGURE OUTPUT "${WSM_DYNARMIC_OVERLAY}/a64_get_set_elimination_pass.cpp" CONTENT "${get_set}" @ONLY)
set_source_files_properties("${get_set_source}" TARGET_DIRECTORY dynarmic PROPERTIES HEADER_FILE_ONLY ON)
target_sources(dynarmic PRIVATE "${WSM_DYNARMIC_OVERLAY}/a64_get_set_elimination_pass.cpp")
wsm_replace(interface "if (conf.HasOptimization(OptimizationFlag::GetSetElimination) && !conf.check_halt_on_memory_access) {"
    "if (conf.HasOptimization(OptimizationFlag::GetSetElimination)) {")
wsm_replace(interface "namespace Dynarmic::A64 {" [=[#include "block_cache.inc"
namespace Dynarmic::A64 {]=])
wsm_replace(interface "timespec t0, c0{};" [=[WsmBlocks::Capture capture;
            if (const auto ep = WsmBlocks::Lookup(capture, current_location, emitter, block_of_code, conf, pretranslating)) return ep;
            timespec t0, c0{};]=])
wsm_replace(interface "const auto get_code = [this](u64 vaddr) { return conf.callbacks->MemoryReadCode(vaddr); };" [=[const auto get_code = [this, &capture](u64 vaddr) {
                const auto word = conf.callbacks->MemoryReadCode(vaddr);
                capture.fetch(vaddr, word);
                return word;
            };]=])
wsm_replace(interface "const CodePtr entrypoint = emitter.Emit(ir_block).entrypoint;" [=[capture.begin(block_of_code.getCurr(), block_of_code.GetCodeBegin());
            const auto compiled = emitter.Emit(ir_block);
            WsmBlocks::Publish(capture, compiled, ir_block, pretranslating);
            const CodePtr entrypoint = compiled.entrypoint;]=])
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/cpp/block_cache.inc")
file(SHA256 "${CMAKE_CURRENT_SOURCE_DIR}/cpp/block_cache.inc" cache_hash)
file(CONFIGURE OUTPUT "${WSM_DYNARMIC_OVERLAY}/a64_interface.cpp" CONTENT "// ${cache_hash}\n${interface}" @ONLY)
set_source_files_properties("${backend}/a64_interface.cpp" TARGET_DIRECTORY dynarmic PROPERTIES HEADER_FILE_ONLY ON)
target_sources(dynarmic PRIVATE "${WSM_DYNARMIC_OVERLAY}/a64_interface.cpp")
target_include_directories(dynarmic PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/cpp")

# Private emitters normally embed raw TLS pointers. The JIT state already
# carries both addresses, including after switches between guest threads.
file(READ "${backend}/a64_emit_x64.cpp" emit_impl)
# Keep each worker's callback addresses in the local prelude. These are the
# same Win64 virtual-call thunks used by DevirtualizeWindows. Both the normal
# callback and its failure path remain mandatory on every execution.
wsm_replace(emit_impl "    code.PreludeComplete();" [=[    const auto callback_thunk = [&](auto member) {
        const auto entry = code.getCurr();
        code.mov(code.ABI_PARAM1, reinterpret_cast<u64>(conf.callbacks));
        code.mov(rax, mcl::bit_cast<u64>(member));
        code.jmp(rax);
        return entry;
    };
    pointer_auth_thunk = callback_thunk(&A64::UserCallbacks::PointerAuth);
    auth_fault_thunk = callback_thunk(&A64::UserCallbacks::ExceptionRaised);
    code.PreludeComplete();]=])
wsm_replace(emit_impl "void A64EmitX64::EmitA64PointerAuth(A64EmitContext& ctx, IR::Inst* inst) {"
    [=[void A64EmitX64::EmitA64PointerAuth(A64EmitContext& ctx, IR::Inst* inst) {
    const bool previous_host_call = ctx.has_host_call;]=])
wsm_replace(emit_impl "Devirtualize<&A64::UserCallbacks::PointerAuth>(conf.callbacks).EmitCall(code);"
    "code.call(pointer_auth_thunk);")
wsm_replace(emit_impl [=[Devirtualize<&A64::UserCallbacks::ExceptionRaised>(conf.callbacks).EmitCall(code, [&](RegList param) {
        code.mov(param[0], pc);
        code.mov(param[1], static_cast<u32>(A64::Exception::PointerAuthenticationFailure));
    });]=] [=[code.mov(code.ABI_PARAM2, pc);
    code.mov(code.ABI_PARAM3, static_cast<u32>(A64::Exception::PointerAuthenticationFailure));
    code.call(auth_fault_thunk);
    ctx.has_host_call = previous_host_call;]=])
foreach(access IN ITEMS "result, qword[r15 + JSO(tpidr_el0_ptr)]"
        "result, qword[r15 + JSO(tpidrro_el0_ptr)]" "addr, qword[r15 + JSO(tpidr_el0_ptr)]")
    wsm_replace(emit_impl "if (conf.shared_translations) {\n        code.mov(${access});"
        "if (conf.shared_translations || WsmBlocks::recording) {\n        code.mov(${access});")
endforeach()
include(counted_links.cmake)
# Use Dynarmic's per-site return predictor for private blocks too. All data
# lives in the current r15 state. Only concurrent emitters have to compare
# generations, as the private invalidation path clears its RSB synchronously.
wsm_replace(emit_impl [=[    if (conf.shared_translations && conf.HasOptimization(OptimizationFlag::FastDispatch)) {
        if (block_sets_fpcr) {]=] [=[    if (conf.HasOptimization(OptimizationFlag::FastDispatch)) {
        if (block_sets_fpcr) {]=])
wsm_replace(emit_impl [=[        code.mov(rcx, qword[r15 + JSO(invalidate_gen_ptr)]);
        code.mov(rcx, qword[rcx]);
        code.cmp(rcx, qword[r15 + JSO(rsb_gen)]);
        code.jne(terminal_handler_pop_rsb_hint);  // resets the RSB, then dispatches]=]
    [=[        if (conf.shared_translations) {
            code.mov(rcx, qword[r15 + JSO(invalidate_gen_ptr)]);
            code.mov(rcx, qword[rcx]);
            code.cmp(rcx, qword[r15 + JSO(rsb_gen)]);
            code.jne(terminal_handler_pop_rsb_hint);
        }]=])
file(CONFIGURE OUTPUT "${WSM_DYNARMIC_OVERLAY}/a64_emit_x64.cpp" CONTENT "${emit_impl}" @ONLY)
set_source_files_properties("${backend}/a64_emit_x64.cpp" TARGET_DIRECTORY dynarmic PROPERTIES HEADER_FILE_ONLY ON)
target_sources(dynarmic PRIVATE "${WSM_DYNARMIC_OVERLAY}/a64_emit_x64.cpp")
