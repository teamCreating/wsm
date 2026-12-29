#pragma once

#include <cstdint>
#include <optional>

namespace WsmBlocks {
// A private counted link contains only a near JG. The dispatch fallback
// following it is ordinary relocatable code, including its prelude jump.
inline constexpr unsigned CountedLinkBytes = 6;
struct Entry;
struct Capture;
inline thread_local Capture* recording = nullptr;

struct Link {
    uint64_t target;
    uint32_t offset;
    uint32_t kind;
};
struct Branch {
    uint32_t offset;
    uint32_t distance;
};

// One translation at a time on a worker. Unusual blocks take the ordinary JIT path.
struct Capture {
    uint32_t* slot = nullptr;
    uint64_t pc;
    uint32_t prelude_size;
    const uint8_t* start;
    const uint8_t* prelude_end;
    bool skip = false;
    uint32_t n_words = 0, n_links = 0, n_branches = 0;
    uint32_t words[64];
    Link links[4];
    Branch branches[48];

    void fetch(uint64_t addr, std::optional<uint32_t> word) {
        if (!slot) return;
        if (word && addr == pc + 4 * n_words && n_words < 64)
            words[n_words++] = *word;
        else
            slot = nullptr;
    }
    void begin(const uint8_t* cursor, const void* base) {
        if (!slot) return;
        start = reinterpret_cast<const uint8_t*>((uintptr_t(cursor) + 3) & ~uintptr_t(3));
        prelude_end = static_cast<const uint8_t*>(base);
        recording = this;
    }
    void link(const void* site, uint64_t target, uint32_t kind) {
        if (n_links == 4) { skip = true; return; }
        links[n_links++] = {target, uint32_t(static_cast<const uint8_t*>(site) - start), kind};
    }
    void branch(const uint8_t* at, const uint8_t* end, const void* target) {
        // RegisterBlock can patch older blocks while emitting this one.
        if (at < start || skip) return;
        if (n_links) {
            const auto& last = links[n_links - 1];
            constexpr unsigned lengths[] = {CountedLinkBytes, 23, 22, 10};
            if (at < start + last.offset + lengths[last.kind]) return;
        }
        const auto* dest = static_cast<const uint8_t*>(target);
        if (dest >= prelude_end || end - at < 5 || n_branches == 48) {
            skip = true;
            return;
        }
        branches[n_branches++] = {uint32_t(end - start), uint32_t(prelude_end - dest)};
    }
};
} // namespace WsmBlocks
