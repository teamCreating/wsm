cmake_minimum_required(VERSION 3.16)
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
target_include_directories(dynarmic BEFORE PRIVATE "${WSM_DYNARMIC_OVERLAY}")
# Rebuild when the overlay changes even on MSVC installations where Ninja
# cannot decode the localized /showIncludes output.
string(SHA256 memory_overlay_hash "${memory_header}${memory_impl}")
target_compile_definitions(dynarmic PRIVATE "WSM_DYNARMIC_MEMORY_OVERLAY=${memory_overlay_hash}")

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
    "${DYNARMIC_ROOT}/src"
    "${CMAKE_CURRENT_SOURCE_DIR}/cpp"
)
if (MSVC)
    target_compile_options(wsm_dynarmic_bridge PRIVATE /EHsc /bigobj /DNOMINMAX)
endif()

install(TARGETS wsm_dynarmic_bridge ARCHIVE DESTINATION lib)
# Also install dynarmic and its bundled static libs into lib/
install(TARGETS dynarmic fmt mcl Zydis Zycore ARCHIVE DESTINATION lib)
