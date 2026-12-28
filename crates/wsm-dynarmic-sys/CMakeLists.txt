cmake_minimum_required(VERSION 3.18)
project(wsm_dynarmic_bridge LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Provide header-only Boost::headers and Boost::boost IMPORTED targets so no external Boost is required.
add_library(Boost::headers INTERFACE IMPORTED)
set_target_properties(Boost::headers PROPERTIES
    INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_CURRENT_SOURCE_DIR}/boost_shim"
)
add_library(Boost::boost INTERFACE IMPORTED)
set_target_properties(Boost::boost PROPERTIES
    INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_CURRENT_SOURCE_DIR}/boost_shim"
)

set(DYNARMIC_FRONTENDS "A64" CACHE STRING "" FORCE)
set(DYNARMIC_TESTS OFF CACHE BOOL "" FORCE)
set(DYNARMIC_USE_BUNDLED_EXTERNALS ON CACHE BOOL "" FORCE)
set(DYNARMIC_WARNINGS_AS_ERRORS OFF CACHE BOOL "" FORCE)
set(DYNARMIC_USE_PRECOMPILED_HEADERS OFF CACHE BOOL "" FORCE)
set(DYNARMIC_USE_LLVM OFF CACHE BOOL "" FORCE)

set(DYNARMIC_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/../../vendor/dynarmic")
if(NOT EXISTS "${DYNARMIC_ROOT}/CMakeLists.txt" OR NOT EXISTS "${DYNARMIC_ROOT}/externals/mcl/CMakeLists.txt")
    message(FATAL_ERROR "Initialize the Dynarmic dependencies from the WSM repository root with git submodule update --init --recursive")
endif()
add_subdirectory("${DYNARMIC_ROOT}" "${CMAKE_CURRENT_BINARY_DIR}/dynarmic_build" EXCLUDE_FROM_ALL)
if (CMAKE_CXX_COMPILER_ID STREQUAL "MSVC")
    target_compile_options(dynarmic PRIVATE "$<$<CONFIG:Release>:/Ob3>")
endif()

# WSM enables Darwin's EL0 top-byte ignore for guest data accesses.
# Apply the same address calculation to inline page-table lookups and the
# Rust callbacks. Keep the vendored checkout usable by its own build.
set(WSM_DYNARMIC_OVERLAY "${CMAKE_CURRENT_BINARY_DIR}/wsm_dynarmic_include")
set(WSM_DYNARMIC_MEMORY_HEADER "dynarmic/backend/x64/emit_x64_memory.h")
configure_file(
    "${DYNARMIC_ROOT}/src/${WSM_DYNARMIC_MEMORY_HEADER}"
    "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_MEMORY_HEADER}.orig"
    COPYONLY
)
file(READ "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_MEMORY_HEADER}.orig" memory_header)
set(pagetable_lookup [=[
        ASSERT(valid_page_index_bits < 32);
        code.mov(tmp, vaddr);
        code.shr(tmp, int(page_bits));
]=])
string(FIND "${memory_header}" "${pagetable_lookup}" lookup_offset)
if (lookup_offset EQUAL -1)
    message(FATAL_ERROR "Update WSM's A64 page table lookup for this Dynarmic version")
endif()
string(REPLACE "${pagetable_lookup}" [=[
        ASSERT(valid_page_index_bits < 32);
        code.mov(tmp, vaddr);
        if (!ctx.conf.absolute_offset_page_table) {
            // TBI applies to the top byte only. Still reject addresses
            // with any remaining bits above the configured guest range.
            code.shl(tmp, 8);
            code.shr(tmp, int(page_bits + 8));
        } else {
            code.shr(tmp, int(page_bits));
        }
]=] memory_header "${memory_header}")
# In boundary-only mode an access crosses pages exactly when its starting
# offset exceeds the last legal offset. Reuse the offset needed by the load
# or store and avoid generating a separate alignment stub for every access.
set(a64_alignment [=[
    EmitDetectMisalignedVAddr(code, ctx, bitsize, abort, vaddr, tmp);

    if (unused_top_bits == 0) {
]=])
set(a64_offset [=[
    code.mov(tmp, vaddr);
    code.and_(tmp, static_cast<u32>(page_mask));
    return page + tmp;
]=])
string(FIND "${memory_header}" "${a64_alignment}" alignment_offset)
string(FIND "${memory_header}" "${a64_offset}" offset_lookup)
if (alignment_offset EQUAL -1 OR offset_lookup EQUAL -1)
    message(FATAL_ERROR "Update WSM's A64 page boundary check for this Dynarmic version")
endif()
string(REPLACE "${a64_alignment}" [=[
    const bool check_boundary = !ctx.conf.absolute_offset_page_table &&
        ctx.conf.only_detect_misalignment_via_page_table_on_page_boundary &&
        bitsize != 8 && (ctx.conf.detect_misaligned_access_via_page_table & bitsize) != 0;
    if (!check_boundary) {
        EmitDetectMisalignedVAddr(code, ctx, bitsize, abort, vaddr, tmp);
    }

    if (unused_top_bits == 0) {
]=] memory_header "${memory_header}")
string(REPLACE "${a64_offset}" [=[
    code.mov(tmp.cvt32(), vaddr.cvt32());
    code.and_(tmp.cvt32(), static_cast<u32>(page_mask));
    if (check_boundary) {
        code.cmp(tmp.cvt32(), static_cast<u32>(page_size - bitsize / 8));
        code.ja(abort, code.T_NEAR);
    }
    return page + tmp;
]=] memory_header "${memory_header}")
# WSM uses bit 0 of an aligned page pointer to mark a read-only entry.
# Reject stores and 128-bit ordered loads, which use a locked write cycle.
string(REPLACE
    "Xbyak::Reg64 vaddr);\n\ntemplate<>\n[[maybe_unused]] Xbyak::RegExp EmitVAddrLookup"
    "Xbyak::Reg64 vaddr, bool allow_read_only = false);\n\ntemplate<>\n[[maybe_unused]] Xbyak::RegExp EmitVAddrLookup"
    memory_header "${memory_header}")
string(REPLACE
    "Xbyak::Reg64 vaddr) {\n    const Xbyak::Reg64 page"
    "Xbyak::Reg64 vaddr, bool) {\n    const Xbyak::Reg64 page"
    memory_header "${memory_header}")
string(REPLACE
    "Xbyak::Reg64 vaddr) {\n    const size_t valid_page_index_bits"
    "Xbyak::Reg64 vaddr, bool allow_read_only) {\n    const size_t valid_page_index_bits"
    memory_header "${memory_header}")
string(REPLACE
    "code.mov(page, qword[r14 + tmp * sizeof(void*)]);"
    [=[code.mov(page, qword[r14 + tmp * sizeof(void*)]);
    if (ctx.conf.page_table_pointer_mask_bits == 1 && !allow_read_only) {
        code.test(page.cvt32(), 1);
        code.jnz(abort, code.T_NEAR);
    }]=]
    memory_header "${memory_header}")
file(GENERATE OUTPUT "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_MEMORY_HEADER}" CONTENT "${memory_header}")
set(WSM_DYNARMIC_MEMORY_IMPL "dynarmic/backend/x64/emit_x64_memory.cpp.inc")
configure_file(
    "${DYNARMIC_ROOT}/src/${WSM_DYNARMIC_MEMORY_IMPL}"
    "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_MEMORY_IMPL}.orig"
    COPYONLY
)
file(READ "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_MEMORY_IMPL}.orig" memory_impl)
string(REPLACE
    "const auto src_ptr = EmitVAddrLookup(code, ctx, bitsize, *abort, vaddr);"
    "const auto src_ptr = EmitVAddrLookup(code, ctx, bitsize, *abort, vaddr, !ordered || bitsize != 128);"
    memory_impl "${memory_impl}")
file(GENERATE OUTPUT "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_MEMORY_IMPL}" CONTENT "${memory_impl}")

# Only shared emitters have concurrent readers of the lock-free block map.
# Private emitters already have the complete block_descriptors table. Keep
# the static image lookup ahead of this map, including for the interpreter.
set(WSM_DYNARMIC_EMIT_HEADER "dynarmic/backend/x64/emit_x64.h")
set(WSM_DYNARMIC_A64_EMIT "${DYNARMIC_ROOT}/src/dynarmic/backend/x64/a64_emit_x64.cpp")
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${WSM_DYNARMIC_A64_EMIT}")
file(STRINGS "${WSM_DYNARMIC_A64_EMIT}" shared_assignment REGEX "atomic_patch_sites = conf[.]shared_translations;")
configure_file(
    "${DYNARMIC_ROOT}/src/${WSM_DYNARMIC_EMIT_HEADER}"
    "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_EMIT_HEADER}.orig"
    COPYONLY
)
file(READ "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_EMIT_HEADER}.orig" emit_header)
string(FIND "${emit_header}" "    } lf_map;" lf_map_offset)
if (NOT shared_assignment OR lf_map_offset EQUAL -1)
    message(FATAL_ERROR "Update WSM's shared block map check for this Dynarmic version")
endif()
string(REPLACE "    } lf_map;" [=[    };
    struct DispatchBlockMap {
        const EmitX64& owner;
        LockFreeBlockMap mirror;
        void Set(u64 k, CodePtr c) {
            if (owner.atomic_patch_sites) mirror.Set(k, c);
        }
        CodePtr Lookup(u64 k) const {
            if (owner.atomic_patch_sites) return mirror.Lookup(k);
            if (!k) return nullptr;
            const auto& blocks = owner.block_descriptors;
            const auto it = blocks.find(IR::LocationDescriptor{k});
            return it == blocks.end() ? nullptr : it->second.entrypoint;
        }
        void Clear() { if (owner.atomic_patch_sites) mirror.Clear(); }
        size_t MemoryBytes() const { return mirror.MemoryBytes(); }
    } lf_map{*this, {}};]=] emit_header "${emit_header}")
include(block_cache.cmake)
file(GENERATE OUTPUT "${WSM_DYNARMIC_OVERLAY}/${WSM_DYNARMIC_EMIT_HEADER}" CONTENT "${emit_header}")
target_include_directories(dynarmic BEFORE PRIVATE "${WSM_DYNARMIC_OVERLAY}")
# Rebuild when the overlay changes even on MSVC installations where Ninja
# cannot decode the localized /showIncludes output.
file(SHA256 "${CMAKE_CURRENT_SOURCE_DIR}/cpp/block_capture.h" capture_hash)
string(SHA256 overlay_hash "${memory_header}${memory_impl}${emit_header}${assembler}${emitter}${capture_hash}")
target_compile_definitions(dynarmic PRIVATE "WSM_DYNARMIC_OVERLAY=${overlay_hash}")

add_library(wsm_dynarmic_bridge STATIC
    cpp/wsm_dynarmic.cpp
)
target_link_libraries(wsm_dynarmic_bridge PRIVATE dynarmic Boost::headers)

# Keep ABI and decode table changes coherent even on MSVC installations
# where Ninja misses dependencies from localized /showIncludes output.
set(WSM_DYNARMIC_ABI_FILES
    "${DYNARMIC_ROOT}/src/dynarmic/interface/A64/config.h"
    "${DYNARMIC_ROOT}/src/dynarmic/ir/opcodes.inc"
    "${DYNARMIC_ROOT}/src/dynarmic/frontend/A64/decoder/a64.inc"
    "${CMAKE_CURRENT_SOURCE_DIR}/cpp/wsm_dynarmic.h"
)
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS ${WSM_DYNARMIC_ABI_FILES})
set(abi_hashes "")
foreach(abi_file IN LISTS WSM_DYNARMIC_ABI_FILES)
    file(SHA256 "${abi_file}" abi_hash)
    string(APPEND abi_hashes "${abi_hash}")
endforeach()
string(SHA256 dynarmic_abi_hash "${abi_hashes}")
target_compile_definitions(dynarmic PRIVATE "WSM_DYNARMIC_ABI_HASH=${dynarmic_abi_hash}")
target_compile_definitions(wsm_dynarmic_bridge PRIVATE "WSM_DYNARMIC_ABI_HASH=${dynarmic_abi_hash}")

target_include_directories(wsm_dynarmic_bridge PRIVATE
    "${MIMALLOC_INCLUDE_DIR}"
    "${DYNARMIC_ROOT}/src"
    "${CMAKE_CURRENT_SOURCE_DIR}/cpp"
)
if (MSVC)
    target_compile_options(wsm_dynarmic_bridge PRIVATE /EHsc /bigobj /DNOMINMAX)
endif()

install(TARGETS wsm_dynarmic_bridge ARCHIVE DESTINATION lib)
# Also install dynarmic and its bundled static libs into lib/
install(TARGETS dynarmic fmt mcl Zydis Zycore ARCHIVE DESTINATION lib)
