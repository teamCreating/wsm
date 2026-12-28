// Included by the Windows overlay of Dynarmic's A64 interface. Each worker
// still owns a normal private emitter and its ordinary invalidation tables.
namespace WsmBlocks {
using namespace Dynarmic;
using namespace Dynarmic::Backend::X64;

// Zero-filled, non-executable, session-private Win32 section. Published entries
// are immutable until every worker exits. A dead publisher can waste one slot,
// but cannot leave a lock held or expose a partially copied instruction.
constexpr uint32_t Slots = 1 << 22;
// Reserve the high bit for demand translations. Speculative pretranslation
// alone must never keep a cold descriptor in the next launch's profile.
constexpr uint32_t Requested = 1u << 31;
struct Index {
    uint32_t used;
    uint32_t slots[Slots];
};
struct Entry {
    uint64_t descriptor;
    uint32_t prelude;
    uint32_t size;
    uint32_t n_links, n_branches, n_words;
    uint32_t reserved;

    const Link* links() const { return reinterpret_cast<const Link*>(this + 1); }
    const Branch* branches() const { return reinterpret_cast<const Branch*>(links() + n_links); }
    const uint32_t* words() const { return reinterpret_cast<const uint32_t*>(branches() + n_branches); }
    const uint8_t* bytes() const { return reinterpret_cast<const uint8_t*>(words() + n_words); }
};
static_assert(std::atomic_ref<uint32_t>::is_always_lock_free);
static thread_local Index* index = nullptr;
static thread_local uint32_t limit = 0;
static thread_local unsigned hits = 0;
extern "C" void wsm_dynarmic_set_block_cache(void* base, uint32_t bytes) {
    // Block-count instrumentation embeds absolute addresses in the code.
    index = bytes >= sizeof(Index) && bytes < Requested && !std::getenv("X86SIM_A64_BLOCKCOUNT")
              ? static_cast<Index*>(base) : nullptr;
    limit = bytes;
    hits = 0;
}

extern "C" uint32_t wsm_dynarmic_cache_hits() { return hits; }

// Export descriptors only. Ignore publishers that died or are still copying.
extern "C" size_t wsm_dynarmic_profile(void* base, uint64_t* out, size_t capacity) {
    if (!base || !out || !capacity) return 0;
    size_t count = 0;
    for (auto& slot : static_cast<Index*>(base)->slots) {
        const auto value = std::atomic_ref(slot).load(std::memory_order_acquire);
        if (!(value & Requested)) continue;
        const auto offset = value & ~Requested;
        const auto* e = reinterpret_cast<const Entry*>(static_cast<uint8_t*>(base) + offset);
        out[count++] = e->descriptor;
        if (count == capacity) break;
    }
    return count;
}

static CodePtr Lookup(Capture& c, IR::LocationDescriptor location, A64EmitX64& emitter,
                      BlockOfCode& code, const A64::UserConfig& conf, bool speculative) {
    if (!index || !conf.page_table || conf.page_table_address_space_bits != 39 ||
        conf.shared_translations || conf.interpret_threshold || !conf.enable_cycle_counting ||
        !conf.check_halt_on_memory_access || !conf.enable_pointer_authentication ||
        conf.link_import_stubs || conf.fuse_svc_ret || code.SpaceRemaining() < (1 << 20)) return nullptr;
    const A64::LocationDescriptor desc{location};
    if (desc.SingleStepping()) return nullptr;
    c.pc = desc.PC();
    const auto key = location.Value();
    const uint32_t hash = uint32_t((key * 0x9e3779b97f4a7c15ULL) >> 32);
    for (unsigned probe = 0; probe < 4; ++probe) {
        auto& slot = index->slots[(hash + probe) & (Slots - 1)];
        const auto value = std::atomic_ref(slot).load(std::memory_order_acquire);
        const auto offset = value & ~Requested;
        if (!offset) {
            c.slot = &slot;
            c.prelude_size = uint32_t(static_cast<const uint8_t*>(code.GetCodeBegin()) - code.getCode());
            return nullptr;
        }
        if (offset == 1) return nullptr;
        const auto& e = *reinterpret_cast<const Entry*>(reinterpret_cast<uint8_t*>(index) + offset);
        if (e.descriptor != key) continue;
        if (e.prelude != static_cast<const uint8_t*>(code.GetCodeBegin()) - code.getCode()) return nullptr;
        for (uint32_t i = 0; i < e.n_words; ++i) {
            if (conf.callbacks->MemoryReadCode(c.pc + 4 * i) != e.words()[i]) return nullptr;
        }
        if (!speculative && !(value & Requested))
            std::atomic_ref(slot).fetch_or(Requested, std::memory_order_relaxed);
        ++hits;
        return emitter.RestoreBlock(location, e);
    }
    return nullptr;
}

static void Publish(Capture& c, EmitX64::BlockDescriptor block, IR::Block& ir, bool speculative) {
    recording = nullptr;
    if (!c.slot || !block.persistable || c.skip || !c.n_words || block.entrypoint != c.start ||
        block.size > 16384 || A64::LocationDescriptor{ir.EndLocation()}.PC() != c.pc + c.n_words * 4) return;
    std::atomic_ref slot(*c.slot);
    uint32_t empty = 0;
    if (!slot.compare_exchange_strong(empty, 1, std::memory_order_relaxed)) return;
    const uint32_t size = uint32_t(sizeof(Entry) + sizeof(Link) * c.n_links + sizeof(Branch) * c.n_branches +
                                   sizeof(uint32_t) * c.n_words + block.size + 7) & ~7u;
    constexpr uint32_t first = (sizeof(Index) + 7) & ~7u;
    std::atomic_ref used(index->used);
    auto pos = used.load(std::memory_order_relaxed);
    do {
        if (pos + first + size > limit) return;
    } while (!used.compare_exchange_weak(pos, pos + size, std::memory_order_relaxed));
    auto* dest = reinterpret_cast<uint8_t*>(index) + first + pos;
    const Entry e{ir.Location().Value(), c.prelude_size, block.size, c.n_links, c.n_branches, c.n_words, 0};
    auto append = [&](const void* src, size_t len) {
        std::memcpy(dest, src, len);
        dest += len;
    };
    append(&e, sizeof(e));
    append(c.links, c.n_links * sizeof(Link));
    append(c.branches, c.n_branches * sizeof(Branch));
    append(c.words, c.n_words * sizeof(uint32_t));
    append(c.start, block.size);
    slot.store((first + pos) | (speculative ? 0 : Requested), std::memory_order_release);
}
} // namespace WsmBlocks

namespace Dynarmic::Backend::X64 {
CodePtr A64EmitX64::RestoreBlock(IR::LocationDescriptor location, const WsmBlocks::Entry& e) {
    code.EnsureMemoryCommitted(1 << 20);
    code.EnableWriting();
    code.align(4);
    auto* start = const_cast<u8*>(code.getCurr());
    std::memcpy(start, e.bytes(), e.size);
    const auto* prelude = static_cast<const u8*>(code.GetCodeBegin());
    for (u32 i = 0; i < e.n_branches; ++i) {
        const auto b = e.branches()[i];
        const auto displacement = int32_t(prelude - b.distance - (start + b.offset));
        std::memcpy(start + b.offset - 4, &displacement, 4);
    }
    patching = true;
    for (u32 i = 0; i < e.n_links; ++i) {
        const auto& l = e.links()[i];
        const IR::LocationDescriptor target{l.target};
        const auto kind = static_cast<PatchInformation::Kind>(l.kind);
        const auto block = GetBasicBlock(target);
        patch_information.Add(target, kind, start + l.offset);
        PatchSite(kind, start + l.offset, target, block ? block->entrypoint : nullptr);
    }
    patching = false;
    code.SetCodePtr(start + e.size);
    const A64::LocationDescriptor desc{location};
    block_ranges.AddRange(boost::icl::discrete_interval<u64>::closed(desc.PC(), desc.PC() + e.n_words * 4 - 1), desc);
    RegisterBlock(location, start, e.size);
    code.DisableWriting();
    return start;
}
} // namespace Dynarmic::Backend::X64
