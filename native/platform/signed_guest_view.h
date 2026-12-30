#pragma once
#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>
// Canonical x18 TSD byte offset for Shared-TEXT per-process `data_delta`
// (`private_data_base - nominal_data_base`). Audited on iOS 27.3: TSD slot 510
// (0x0ff0 = 4080), 8-byte aligned, within PTHREAD_KEYS_MAX=512 (0x1000) on all
// threads (main, workqueue, dynamic pthread), encodes in 1 ARM64 LDR insn.
constexpr uint16_t kSharedTextDataDeltaOffset = 0x0ff0;

struct HmLazyExecSegment {
    uint64_t offset = 0;
    uint64_t size = 0;
    uint64_t fileOffset = 0;
    int fd = -1;
};

// Coalesced per-process private __DATA slot for Shared-TEXT AOT images.
// Multiple virtual processes share ONE immutable __TEXT mapping and each
// receives a compact 16 KiB-aligned private __DATA slice from a pooled arena,
// keeping VMA count O(1) and lifting the 60-process 39-bit VA ceiling to 500+.
struct HmSharedTextDataSlot {
    void *base = nullptr;
    size_t size = 0;
    int32_t slotId = -1;
    int64_t dataDelta = 0;
};

struct HmSignedGuestView {
    void *base = reinterpret_cast<void *>(-1);
    size_t size = 0;
    int arenaSlot = -1;
    int timeSharedSlot = -1;
    size_t smallPoolLen = 0;
    bool sharedTextGlobal = false;
    HmSharedTextDataSlot sharedTextDataSlot {};
    void *entry = nullptr;
    void *originalEntry = nullptr;
    struct Range { uintptr_t start, end; uint32_t flags; };
    struct WritableSegment { uint64_t offset, size, fileOffset, filesz; uint32_t prot; int fd; };
    std::vector<Range> ranges;
    std::vector<HmLazyExecSegment> lazyExecSegments;
    std::vector<WritableSegment> timeSharedWritableSegments;
    void Clear() noexcept;
    uint8_t *Alias(const void *original,size_t count=1,uint32_t flags=4) const noexcept;
    void *originalBase=nullptr;
    bool Contains(uint64_t address, size_t count, uint32_t flags) const;
    ~HmSignedGuestView();
    HmSignedGuestView() = default;
    HmSignedGuestView(const HmSignedGuestView &) = delete;
    HmSignedGuestView &operator=(const HmSignedGuestView &) = delete;
    HmSignedGuestView(HmSignedGuestView &&other) noexcept;
    HmSignedGuestView &operator=(HmSignedGuestView &&other) noexcept;
};
// Owns file-backed PT_LOAD aliases of an already-loaded, platform-signed ELF.
// Only offline-packed Apple code may execute in a view: native ELF relocations,
// constructors and TLS are not replayed. The caller pins the original library
// while borrowing its immutable descriptors. This does not validate user ELF.
struct HmSignedGuestLimits {
    uint64_t maxSpan = 64ULL * 1024 * 1024;
    uint16_t maxSegments = 64;
    bool lazyExec = false;
    bool foregroundPriority = false;
};

struct HmSharedTextGlobalView {
    void *base = reinterpret_cast<void *>(-1);
    size_t size = 0;
    void *entry = nullptr;
    void *originalEntry = nullptr;
    void *originalBase = nullptr;
    std::vector<HmSignedGuestView::Range> ranges;
    std::vector<HmLazyExecSegment> lazyExecSegments;
};

struct HmResolvedIosCache;

std::string hm_map_signed_guest_view(const void *anchor,HmSignedGuestView &,
    uint64_t anchorAddend=0,HmSignedGuestLimits limits={});
std::string hm_attach_ios_cache_ext_segments(HmSignedGuestView &cacheView,
    const HmResolvedIosCache &cacheSyms);
// Maps ONE global immutable shared __TEXT (+ shareable read-only segments) view
// once per host process, and acquires a compact per-process private __DATA slot
// from SharedTextPrivateDataArena instead of consuming a 6.6 GiB CacheVaArena slot.
std::string hm_acquire_shared_text_global_view(const void *anchor,
    uint64_t anchorAddend, HmSignedGuestLimits limits,
    const HmSharedTextGlobalView *&out);
std::string hm_map_shared_text_guest_view(const void *anchor, HmSignedGuestView &alias,
    size_t privateDataBytes, uint64_t nominalDataBase,
    uint64_t anchorAddend = 0, HmSignedGuestLimits limits = {});
// Reuses an existing mapped view across `xpcproxy -> target` setexec by keeping
// its VA arena slot and read-only/executable segments intact while resetting
// any writable PT_LOAD segments back to clean file-backed MAP_PRIVATE pages.
std::string hm_reset_signed_guest_view_writable_segments(const void *anchor,
    HmSignedGuestView &alias, uint64_t anchorAddend = 0);

// Leave room for a foreground launch and its XPC dependencies.
inline constexpr size_t kArenaForegroundReserve = 4;

struct HmVaSlotCapacity {
    size_t legacyArenaSlots = 0;
    size_t legacyArenaUsed = 0;
    size_t sharedTextDataSlotsAllocated = 0;
    size_t sharedTextDataChunks = 0;
    size_t maxSlots = 0;
    bool sharedTextActive = false;
};

bool hm_acquire_shared_text_data_slot(size_t dataBytes, uint64_t nominalDataBase,
    HmSharedTextDataSlot &out) noexcept;
bool hm_acquire_shared_text_data_slots_batch(size_t count, size_t dataBytes,
    uint64_t nominalDataBase, HmSharedTextDataSlot *outSlots) noexcept;
void hm_release_shared_text_data_slot(HmSharedTextDataSlot &slot) noexcept;
void hm_release_shared_text_data_slots_batch(size_t count, HmSharedTextDataSlot *slots) noexcept;
HmVaSlotCapacity hm_query_va_slot_capacity() noexcept;

class HmDataPager;
// Same-VA Time-Shared Cache Slots: multiple low-frequency background daemons
// share one 6.6 GiB single-slide VA slot (__TEXT immutable & shared; per-process
// dirty __DATA pages swapped via HmDataPager::SwapInFrom on GuestWaitEnter).
size_t hm_timeshare_slot_count() noexcept;
void hm_timeshare_slot_acquire(int slot, void *session, HmDataPager *pager) noexcept;
void hm_timeshare_slot_release(int slot) noexcept;
void hm_timeshare_slot_bind_pager(int slot, void *session, HmDataPager *pager) noexcept;
void hm_timeshare_slot_detach(int slot, void *session, HmDataPager *pager) noexcept;
