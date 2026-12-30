#include <dlfcn.h>
#if !defined(__APPLE__)
#include <elf.h>
#endif
#include <fcntl.h>
#include <sys/mman.h>
#ifndef MAP_NORESERVE
#define MAP_NORESERVE 0
#endif
#include <sys/stat.h>
#include <unistd.h>
#include <algorithm>
#include <cerrno>
#include <cstring>
#include <memory>
#include <mutex>
#include <sstream>
#include <string>
#include <unordered_map>
#include <vector>

#include "signed_guest_view.h"
#include "data_pager.h"
#include "ios_boot_loader.h"
#include "hm_log.h"
#include <pthread.h>
#include <cstdio>
#include <cstdlib>

namespace {
constexpr uintptr_t kDarwinPageZeroEnd = 0x100000000ULL;
constexpr size_t kArenaMinSpan = 1ULL << 30; // 1 GiB+ views (dyld_shared_cache)
constexpr size_t kArenaTargetSlots = 68;   // 68 * 6 GiB = 408 GiB, leaving ~100 GiB VA for heaps/stacks/Vulkan/targetViews
constexpr size_t kSmallPoolBytes = 512ULL << 20; // 512 MiB packed VA arena for runtimeView / targetView (< 64 MiB)
constexpr size_t kSmallPoolMaxView = 64ULL << 20;

struct SmallViewVaPool {
    std::mutex mutex;
    bool initialized = false;
    uintptr_t base = 0;
    size_t totalBytes = 0;
    struct Hole { uintptr_t start; size_t len; };
    std::vector<Hole> freeHoles;
    size_t liveAllocs = 0;
    size_t peakUsedBytes = 0;
    size_t usedBytes = 0;
};

SmallViewVaPool &SmallPool() {
    static SmallViewVaPool pool;
    return pool;
}

void *ReserveAbovePageZero(size_t length) noexcept;

void *AcquireSmallPoolRegion(size_t span, size_t alignment, size_t &outLen) noexcept {
    outLen = 0;
    if (span == 0 || span > kSmallPoolMaxView || alignment > (1ULL << 21)) return nullptr;
    const size_t align = std::max<size_t>(alignment, 0x4000);
    const size_t need = (span + align - 1) & ~(align - 1);
    auto &p = SmallPool();
    std::lock_guard<std::mutex> lock(p.mutex);
    if (!p.initialized) {
        p.initialized = true;
        void *raw = ReserveAbovePageZero(kSmallPoolBytes + align);
        if (raw != MAP_FAILED) {
            const auto rawAddr = reinterpret_cast<uintptr_t>(raw);
            const auto aligned = (rawAddr + align - 1) & ~(align - 1);
            const auto prefix = aligned - rawAddr;
            const auto suffix = (kSmallPoolBytes + align) - prefix - kSmallPoolBytes;
            if (prefix) munmap(raw, prefix);
            if (suffix) munmap(reinterpret_cast<void *>(aligned + kSmallPoolBytes), suffix);
            p.base = aligned;
            p.totalBytes = kSmallPoolBytes;
            p.freeHoles.push_back({aligned, kSmallPoolBytes});
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                "SmallViewVaPool initialized base=0x%{public}llx size=%{public}zuMB",
                static_cast<unsigned long long>(p.base), p.totalBytes >> 20);
        }
    }
    if (!p.base) return nullptr;
    // Best-fit VA hole packing with alignment preservation.
    size_t bestIdx = SIZE_MAX;
    size_t bestSlack = SIZE_MAX;
    uintptr_t bestAligned = 0;
    for (size_t i = 0; i < p.freeHoles.size(); ++i) {
        const auto &h = p.freeHoles[i];
        const uintptr_t aligned = (h.start + align - 1) & ~(align - 1);
        if (aligned < h.start || aligned >= h.start + h.len) continue;
        const size_t avail = (h.start + h.len) - aligned;
        if (avail < need) continue;
        const size_t slack = h.len - need;
        if (slack < bestSlack) {
            bestSlack = slack;
            bestIdx = i;
            bestAligned = aligned;
        }
    }
    if (bestIdx == SIZE_MAX) return nullptr;
    const auto hole = p.freeHoles[bestIdx];
    p.freeHoles.erase(p.freeHoles.begin() + static_cast<std::ptrdiff_t>(bestIdx));
    if (bestAligned > hole.start) {
        p.freeHoles.push_back({hole.start, bestAligned - hole.start});
    }
    const uintptr_t allocEnd = bestAligned + need;
    const uintptr_t holeEnd = hole.start + hole.len;
    if (holeEnd > allocEnd) {
        p.freeHoles.push_back({allocEnd, holeEnd - allocEnd});
    }
    ++p.liveAllocs;
    p.usedBytes += need;
    if (p.usedBytes > p.peakUsedBytes) p.peakUsedBytes = p.usedBytes;
    outLen = need;
    return reinterpret_cast<void *>(bestAligned);
}

void ReleaseSmallPoolRegion(void *addr, size_t len) noexcept {
    if (!addr || addr == MAP_FAILED || !len) return;
    const size_t need = len;
    auto &p = SmallPool();
    std::lock_guard<std::mutex> lock(p.mutex);
    const auto start = reinterpret_cast<uintptr_t>(addr);
    if (!p.base || start < p.base || start + need > p.base + p.totalBytes) return;
    // Re-park freed region as PROT_NONE | MAP_NORESERVE and coalesce adjacent holes.
    (void)mmap(addr, need, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0);
    p.freeHoles.push_back({start, need});
    std::sort(p.freeHoles.begin(), p.freeHoles.end(),
              [](const SmallViewVaPool::Hole &a, const SmallViewVaPool::Hole &b) { return a.start < b.start; });
    std::vector<SmallViewVaPool::Hole> merged;
    merged.reserve(p.freeHoles.size());
    for (const auto &h : p.freeHoles) {
        if (!merged.empty() && merged.back().start + merged.back().len == h.start) {
            merged.back().len += h.len;
        } else {
            merged.push_back(h);
        }
    }
    p.freeHoles = std::move(merged);
    if (p.liveAllocs > 0) --p.liveAllocs;
    p.usedBytes = (p.usedBytes >= need) ? (p.usedBytes - need) : 0;
}

struct TimeSharedSlotState {
    pthread_mutex_t slotGate = PTHREAD_MUTEX_INITIALIZER;
    uintptr_t base = 0;
    size_t stride = 0;
    size_t refCount = 0;
    bool baseMapped = false;
    void *entry = nullptr;
    void *originalEntry = nullptr;
    void *originalBase = nullptr;
    std::vector<HmSignedGuestView::Range> ranges;
    std::vector<HmLazyExecSegment> lazyExecSegments;
    std::vector<HmSignedGuestView::WritableSegment> writableSegments;
    void *activeSession = nullptr;
    HmDataPager *activePager = nullptr;
};

struct VaSlotArena {
    std::mutex mutex;
    bool initialized = false;
    size_t slotStride = 0;
    size_t dedicatedSlotCount = 0;
    bool timeShareAllBg = false;
    std::vector<uintptr_t> slotBases;
    std::vector<bool> used;
    std::vector<std::unique_ptr<TimeSharedSlotState>> timeShared;
};

void LoadTimeShareConfig(size_t &outSlots, bool &outAllBg) noexcept {
    // Default: 8 spillover time-shared slots (keeping ~47 dedicated zero-swap
    // hot slots for SpringBoard/backboardd/core daemons/foreground Apps while
    // lifting total concurrency from 56 to 180-300+ with zero pointer splitting).
    // Set HM_TIMESHARE_SLOTS=0 (or slots=0 in hm_timeshare.cfg) to disable.
    outSlots = 8;
    outAllBg = false;
    bool explicitSlots = false;
    if (const char *envSlots = std::getenv("HM_TIMESHARE_SLOTS")) {
        outSlots = static_cast<size_t>(std::max(0L, std::strtol(envSlots, nullptr, 10)));
        explicitSlots = true;
    }
    if (const char *envAllBg = std::getenv("HM_TIMESHARE_ALL_BG")) {
        outAllBg = (envAllBg[0] == '1');
    }
    if (!explicitSlots) {
        if (FILE *fp = std::fopen("/data/storage/el2/base/files/hm_timeshare.cfg", "r")) {
            char buf[256] {};
            if (std::fgets(buf, sizeof(buf), fp)) {
                if (const char *p = std::strstr(buf, "slots=")) {
                    outSlots = static_cast<size_t>(std::max(0L, std::strtol(p + 6, nullptr, 10)));
                }
                if (const char *p = std::strstr(buf, "all_bg=")) {
                    outAllBg = (p[7] == '1');
                }
            }
            std::fclose(fp);
        }
    }
}

VaSlotArena &Arena() {
    static VaSlotArena arena;
    return arena;
}

void *ReserveAbovePageZero(size_t length) noexcept;

enum class ArenaAcquireStatus {
    Ok,
    ReservedForForeground,
    Unavailable,
};

ArenaAcquireStatus AcquireArenaSlot(size_t span, size_t alignment, bool foregroundPriority,
                                    void *&outAddr, int &outSlot, int &outTimeSharedSlot) noexcept {
    outAddr = nullptr;
    outSlot = -1;
    outTimeSharedSlot = -1;
    if (span < kArenaMinSpan) return ArenaAcquireStatus::Unavailable;
    auto &a = Arena();
    std::lock_guard<std::mutex> lock(a.mutex);
    const size_t stride = (span + alignment - 1) & ~(alignment - 1);
    if (!a.initialized) {
        a.initialized = true;
        a.slotStride = stride;
        // Reserve up to kArenaTargetSlots in descending chunk sizes (16, 8, 4, 2, 1)
        // so fragmented 39-bit VA spaces still pack all available 6 GiB slots
        // cleanly without requiring one single 384 GiB contiguous hole.
        std::vector<uintptr_t> deferredCommpageUnmaps;
        static constexpr size_t kChunkSizes[] = {16, 8, 4, 2, 1};
        for (size_t chunk : kChunkSizes) {
            while (a.slotBases.size() + chunk <= kArenaTargetSlots) {
                const size_t totalBytes = chunk * stride + alignment;
                void *raw = ReserveAbovePageZero(totalBytes);
                if (raw == MAP_FAILED) break;
                const auto rawAddr = reinterpret_cast<uintptr_t>(raw);
                const auto aligned = (rawAddr + alignment - 1) & ~(alignment - 1);
                const auto prefix = aligned - rawAddr;
                const auto suffix = totalBytes - prefix - chunk * stride;
                if (prefix) munmap(raw, prefix);
                if (suffix) munmap(reinterpret_cast<void *>(aligned + chunk * stride), suffix);
                constexpr uintptr_t kDarwinCommpageStart = 0x0000000FFFFF0000ULL;
                constexpr uintptr_t kDarwinCommpageEnd   = 0x0000001000010000ULL;
                size_t added = 0;
                for (size_t k = 0; k < chunk; ++k) {
                    const uintptr_t sBase = aligned + k * stride;
                    if (sBase < kDarwinCommpageEnd && sBase + stride > kDarwinCommpageStart) {
                        // Never occupy the fixed Darwin commpage VA (0x0FFFFFC000).
                        // Defer munmap until after reservation finishes so the kernel
                        // doesn't immediately hand back the same overlapping hole in an
                        // infinite loop.
                        deferredCommpageUnmaps.push_back(sBase);
                        continue;
                    }
                    a.slotBases.push_back(sBase);
                    a.used.push_back(false);
                    ++added;
                }
                if (added == 0 && deferredCommpageUnmaps.size() >= 8) break;
            }
        }
        for (uintptr_t sBase : deferredCommpageUnmaps) {
            munmap(reinterpret_cast<void *>(sBase), stride);
        }
        // Keep >=26 GiB (4 slots) unreserved for Vulkan/Maleoon GPU driver mappings,
        // dynamic heaps, and thread stacks so MTLDevice never hits VK_ERROR_OUT_OF_HOST_MEMORY
        // in 39-bit ARM64 VA space (previously `size > 56` yielded 0 headroom when size == 56!).
        const size_t keepHeadroom = a.slotBases.size() > 44 ? 4 : (a.slotBases.size() > 32 ? 2 : 1);
        for (size_t k = 0; k < keepHeadroom && !a.slotBases.empty(); ++k) {
            munmap(reinterpret_cast<void *>(a.slotBases.back()), stride);
            a.slotBases.pop_back();
            a.used.pop_back();
        }
        size_t reqTsSlots = 0;
        bool reqAllBg = false;
        LoadTimeShareConfig(reqTsSlots, reqAllBg);
        const size_t maxTsSlots = a.slotBases.size() / 2;
        const size_t tsSlots = std::min(reqTsSlots, maxTsSlots);
        a.dedicatedSlotCount = a.slotBases.size() - tsSlots;
        a.timeShareAllBg = reqAllBg;
        for (size_t t = 0; t < tsSlots; ++t) {
            auto st = std::make_unique<TimeSharedSlotState>();
            st->base = a.slotBases[a.dedicatedSlotCount + t];
            st->stride = stride;
            a.timeShared.push_back(std::move(st));
        }
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
            "CacheVaArena reserved slots=%{public}zu (dedicated=%{public}zu timeShared=%{public}zu allBg=%{public}d fgReserve=%{public}zu) stride=%{public}zuMB total=%{public}zuGB",
            a.slotBases.size(), a.dedicatedSlotCount, a.timeShared.size(), int(a.timeShareAllBg),
            kArenaForegroundReserve, stride >> 20, (a.slotBases.size() * stride) >> 30);
    }
    if (a.slotBases.empty() || span > a.slotStride) {
        return ArenaAcquireStatus::Unavailable;
    }
    auto pickTimeShared = [&]() -> bool {
        if (a.timeShared.empty()) return false;
        size_t bestIdx = SIZE_MAX;
        size_t bestRefs = SIZE_MAX;
        for (size_t t = 0; t < a.timeShared.size(); ++t) {
            if ((a.timeShared[t]->base % alignment) != 0) continue;
            if (a.timeShared[t]->refCount < bestRefs) {
                bestRefs = a.timeShared[t]->refCount;
                bestIdx = t;
            }
        }
        if (bestIdx == SIZE_MAX) return false;
        a.timeShared[bestIdx]->refCount += 1;
        outTimeSharedSlot = static_cast<int>(bestIdx);
        outSlot = -1;
        outAddr = reinterpret_cast<void *>(a.timeShared[bestIdx]->base);
        return true;
    };
    if (!foregroundPriority && a.timeShareAllBg && pickTimeShared()) {
        return ArenaAcquireStatus::Ok;
    }
    size_t freeCount = 0;
    int firstFree = -1;
    for (size_t i = 0; i < a.dedicatedSlotCount; ++i) {
        if (!a.used[i] && (a.slotBases[i] % alignment) == 0) {
            if (firstFree < 0) firstFree = static_cast<int>(i);
            ++freeCount;
        }
    }
    if (firstFree < 0) {
        if (pickTimeShared()) return ArenaAcquireStatus::Ok;
        return ArenaAcquireStatus::Unavailable;
    }
    if (!foregroundPriority && freeCount <= kArenaForegroundReserve) {
        if (pickTimeShared()) return ArenaAcquireStatus::Ok;
        return ArenaAcquireStatus::ReservedForForeground;
    }
    a.used[static_cast<size_t>(firstFree)] = true;
    outSlot = firstFree;
    outAddr = reinterpret_cast<void *>(a.slotBases[static_cast<size_t>(firstFree)]);
    return ArenaAcquireStatus::Ok;
}

void ReleaseArenaSlot(int slot) noexcept {
    if (slot < 0) return;
    auto &a = Arena();
    std::lock_guard<std::mutex> lock(a.mutex);
    const auto idx = static_cast<size_t>(slot);
    if (idx < a.used.size()) {
        // Re-park the slot as PROT_NONE | MAP_NORESERVE instead of munmap so
        // small allocations (stacks/heaps/Vulkan) never fragment the 6 GiB hole.
        void *slotBase = reinterpret_cast<void *>(a.slotBases[idx]);
        (void)mmap(slotBase, a.slotStride, PROT_NONE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0);
        a.used[idx] = false;
    }
}

int AcquireSharedReadOnlyFd(const char *path) noexcept {
    if (!path || !path[0]) return -1;
    static std::mutex sFdMutex;
    static std::unordered_map<std::string, int> sSharedFds;
    std::lock_guard<std::mutex> lock(sFdMutex);
    auto it = sSharedFds.find(path);
    if (it != sSharedFds.end()) return it->second;
    const int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        sSharedFds.emplace(path, fd);
    }
    return fd;
}

void *ReserveAbovePageZero(size_t length) noexcept {
    void *reservation = mmap(nullptr, length, PROT_NONE,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (reservation == MAP_FAILED ||
        reinterpret_cast<uintptr_t>(reservation) >= kDarwinPageZeroEnd) {
        return reservation;
    }
    static constexpr uintptr_t kHints[] = {
        0x6000000000ULL, 0x5000000000ULL, 0x4000000000ULL, 0x3000000000ULL,
        0x2000000000ULL, 0x1000000000ULL, 0x0400000000ULL, 0x0200000000ULL,
        0,
    };
    std::vector<void *> lowHolds;
    lowHolds.reserve(16);
    lowHolds.push_back(reservation);
    void *result = MAP_FAILED;
    for (size_t attempt = 0; attempt < 16; ++attempt) {
        const uintptr_t hint = kHints[attempt % std::size(kHints)];
        void *candidate = mmap(reinterpret_cast<void *>(hint), length, PROT_NONE,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
        if (candidate == MAP_FAILED) {
            break;
        }
        if (reinterpret_cast<uintptr_t>(candidate) >= kDarwinPageZeroEnd) {
            result = candidate;
            break;
        }
        lowHolds.push_back(candidate);
    }
    for (void *low : lowHolds) {
        munmap(low, length);
    }
    return result;
}
} // namespace

void HmSignedGuestView::Clear() noexcept {
    if (sharedTextGlobal) {
        hm_release_shared_text_data_slot(sharedTextDataSlot);
        sharedTextGlobal = false;
    } else if (timeSharedSlot >= 0) {
        // Time-shared slot __TEXT remains mapped while other processes share it;
        // decrement the slot refCount now that this view no longer holds it.
        auto &a = Arena();
        std::lock_guard<std::mutex> lock(a.mutex);
        if (static_cast<size_t>(timeSharedSlot) < a.timeShared.size() &&
            a.timeShared[static_cast<size_t>(timeSharedSlot)]->refCount > 0) {
            a.timeShared[static_cast<size_t>(timeSharedSlot)]->refCount -= 1;
        }
        timeSharedSlot = -1;
    } else if (arenaSlot >= 0) {
        ReleaseArenaSlot(arenaSlot);
        arenaSlot = -1;
    } else if (smallPoolLen > 0 && base != MAP_FAILED) {
        ReleaseSmallPoolRegion(base, smallPoolLen);
        smallPoolLen = 0;
    } else if (base != MAP_FAILED) {
        munmap(base, size);
    }
    base = MAP_FAILED; size = 0; entry = originalEntry = originalBase = nullptr;
    arenaSlot = -1;
    timeSharedSlot = -1;
    smallPoolLen = 0;
    sharedTextGlobal = false;
    sharedTextDataSlot = {};
    ranges.clear(); lazyExecSegments.clear(); timeSharedWritableSegments.clear();
}
HmSignedGuestView::~HmSignedGuestView() { Clear(); }
uint8_t *HmSignedGuestView::Alias(const void *original,size_t count,uint32_t flags) const noexcept {
    const auto address=reinterpret_cast<uintptr_t>(original),begin=reinterpret_cast<uintptr_t>(originalBase);
    if(!originalBase || address<begin || address-begin>=size)return nullptr;
    auto *alias=static_cast<uint8_t *>(base)+(address-begin);
    return Contains(reinterpret_cast<uintptr_t>(alias),count,flags)?alias:nullptr;
}
bool HmSignedGuestView::Contains(uint64_t address, size_t count, uint32_t flags) const {
    if (!count) return true;
    for (const auto &range : ranges)
        if ((range.flags & flags) == flags && address >= range.start && address <= range.end && count <= range.end - address)
            return true;
    return false;
}
std::string hm_map_signed_guest_view(const void *anchor,HmSignedGuestView &alias,uint64_t anchorAddend,HmSignedGuestLimits limits) {
#if defined(__APPLE__)
    (void)anchor; (void)alias; (void)anchorAddend; (void)limits;
    return "elf-signed-guest-view-unsupported-on-macos";
#else
    const auto error=[](const char *stage){return std::string(stage);};
    if(!limits.maxSpan || limits.maxSpan>(1ULL<<36))return error("mapping-span-limit");
    if(!anchor || anchorAddend>UINTPTR_MAX-reinterpret_cast<uintptr_t>(anchor))return error("anchor-addend");
    auto original=reinterpret_cast<void *>(reinterpret_cast<uintptr_t>(anchor)+anchorAddend);
    Dl_info info {};
    if (!original || !dladdr(reinterpret_cast<void *>(original), &info) || !info.dli_fname || !info.dli_fbase)
        return error("locate-guest-image");
    const int fd = open(info.dli_fname, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return error("open-signed-guest-image");
    struct Close { int fd; ~Close() { close(fd); } } closer {fd};
    struct stat stat {};
    Elf64_Ehdr header {};
    if (fstat(fd, &stat) || pread(fd, &header, sizeof(header), 0) != sizeof(header) ||
        std::memcmp(header.e_ident, ELFMAG, SELFMAG) || header.e_ident[EI_CLASS] != ELFCLASS64 ||
        header.e_type != ET_DYN || header.e_machine != EM_AARCH64 ||
        header.e_ident[EI_DATA]!=ELFDATA2LSB || !S_ISREG(stat.st_mode) ||
        header.e_phentsize != sizeof(Elf64_Phdr) || header.e_phnum > limits.maxSegments || header.e_phnum == 0 ||
        header.e_phoff > static_cast<uint64_t>(stat.st_size) ||
        header.e_phnum * sizeof(Elf64_Phdr) > stat.st_size - header.e_phoff)
        return error("validate-guest-image-elf");
    std::vector<Elf64_Phdr> segments(header.e_phnum);
    const auto bytes = segments.size() * sizeof(Elf64_Phdr);
    if (pread(fd, segments.data(), bytes, header.e_phoff) != static_cast<ssize_t>(bytes))
        return error("read-segments");
    const uint64_t page = sysconf(_SC_PAGESIZE);
    if (!page || (page & (page - 1))) return error("page-size");
    const auto down = [page](uint64_t n) { return n & ~(page - 1); };
    const auto up = [page](uint64_t n) { return (n + page - 1) & ~(page - 1); };
    uint64_t span = 0, alignment=std::max<uint64_t>(page,0x4000);
    bool zeroBase = false;
    for (const auto &segment : segments) {
        if (segment.p_type != PT_LOAD) continue;
        if (segment.p_vaddr > limits.maxSpan || segment.p_memsz > limits.maxSpan - segment.p_vaddr ||
            segment.p_filesz > segment.p_memsz || segment.p_offset > static_cast<uint64_t>(stat.st_size) ||
            segment.p_filesz > stat.st_size - segment.p_offset ||
            segment.p_vaddr % page != segment.p_offset % page ||
            ((segment.p_flags & (PF_W | PF_X)) == (PF_W | PF_X)))
            return error("unsupported-segment");
        if (segment.p_align>1 && ((segment.p_align&(segment.p_align-1)) || segment.p_align>(1ULL<<21))) return error("segment-alignment");
        alignment=std::max<uint64_t>(alignment,segment.p_align);
        span = std::max(span, up(segment.p_vaddr + segment.p_memsz));
        zeroBase |= down(segment.p_vaddr) == 0;
    }
    const auto offset = reinterpret_cast<uintptr_t>(original) - reinterpret_cast<uintptr_t>(info.dli_fbase);
    if (!span || !zeroBase || offset >= span) return error("guest-image-span");
    bool executable = false;
    for (const auto &segment : segments)
        if (segment.p_type == PT_LOAD && (segment.p_flags & PF_X) &&
            offset >= segment.p_vaddr && offset + 4 <= segment.p_vaddr + segment.p_filesz) executable = true;
    if (!executable) return error("symbol-not-executable");
    alias.Clear();
    bool complete=false;
    struct Rollback { HmSignedGuestView &view;bool &complete;~Rollback(){if(!complete)view.Clear();} } rollback{alias,complete};
    alias.size = span;
    int slot = -1;
    int tsSlot = -1;
    void *arenaAddr = nullptr;
    const auto arenaSt = AcquireArenaSlot(span, alignment, limits.foregroundPriority, arenaAddr, slot, tsSlot);
    if (arenaSt == ArenaAcquireStatus::Ok && arenaAddr) {
        alias.base = arenaAddr;
        alias.arenaSlot = slot;
        alias.timeSharedSlot = tsSlot;
    } else if (arenaSt == ArenaAcquireStatus::ReservedForForeground) {
        alias.base = MAP_FAILED;
        return error("reserve-alias-fg-reserved");
    } else if (size_t packedLen = 0; void *packed = AcquireSmallPoolRegion(span, alignment, packedLen)) {
        alias.base = packed;
        alias.arenaSlot = -1;
        alias.smallPoolLen = packedLen;
    } else {
        void *reservation = ReserveAbovePageZero(span + alignment);
        if (reservation == MAP_FAILED) { alias.base = MAP_FAILED; return error("reserve-alias"); }
        const auto raw = reinterpret_cast<uintptr_t>(reservation);
        const auto aligned = (raw + alignment - 1) & ~(alignment - 1);
        const auto prefix = aligned - raw, suffix = span + alignment - prefix - span;
        if (prefix) munmap(reservation, prefix);
        if (suffix) munmap(reinterpret_cast<void *>(aligned + span), suffix);
        alias.base = reinterpret_cast<void *>(aligned);
        alias.arenaSlot = -1;
        alias.smallPoolLen = 0;
    }
    struct TsGateGuard {
        pthread_mutex_t *m = nullptr;
        void unlock() { if (m) { pthread_mutex_unlock(m); m = nullptr; } }
        ~TsGateGuard() { unlock(); }
    } tsGateGuard;
    if (tsSlot >= 0) {
        auto &a = Arena();
        TimeSharedSlotState *ts = a.timeShared[static_cast<size_t>(tsSlot)].get();
        pthread_mutex_lock(&ts->slotGate);
        tsGateGuard.m = &ts->slotGate;
        if (ts->baseMapped) {
            alias.entry = ts->entry;
            alias.originalEntry = ts->originalEntry;
            alias.originalBase = ts->originalBase;
            alias.ranges = ts->ranges;
            alias.lazyExecSegments = ts->lazyExecSegments;
            alias.timeSharedWritableSegments = ts->writableSegments;
            tsGateGuard.unlock();
            complete = true;
            return {};
        }
    }
    const int sharedFd = limits.lazyExec ? AcquireSharedReadOnlyFd(info.dli_fname) : -1;
    for (const auto &segment : segments) {
        if (segment.p_type != PT_LOAD || !segment.p_memsz) continue;
        const int protection = ((segment.p_flags & PF_R) ? PROT_READ : 0) |
            ((segment.p_flags & PF_W) ? PROT_WRITE : 0) | ((segment.p_flags & PF_X) ? PROT_EXEC : 0);
        alias.ranges.push_back({reinterpret_cast<uintptr_t>(alias.base) + segment.p_vaddr,
            reinterpret_cast<uintptr_t>(alias.base) + segment.p_vaddr + segment.p_memsz, segment.p_flags});
        const auto start = down(segment.p_vaddr);
        const auto fileEnd = up(segment.p_vaddr + segment.p_filesz);
        const auto memoryEnd = up(segment.p_vaddr + segment.p_memsz);
        const bool pureFileExec =
            (segment.p_flags & PF_X) != 0 &&
            (segment.p_flags & PF_W) == 0 &&
            segment.p_filesz > 0 &&
            memoryEnd == fileEnd;
        const bool containsHeaderOrAnchor =
            start < offset || (offset >= start && offset < fileEnd);
        if (limits.lazyExec && sharedFd >= 0 && pureFileExec && !containsHeaderOrAnchor) {
            alias.lazyExecSegments.push_back({
                start - offset,
                fileEnd - start,
                down(segment.p_offset),
                sharedFd,
            });
            continue;
        }
        if (tsSlot >= 0 && (segment.p_flags & PF_W)) {
            // Defer writable PT_LOAD segments to per-process HmDataPager backingFd_
            // so sibling processes in the same time-shared VA slot stay 100% isolated.
            const int roFd = AcquireSharedReadOnlyFd(info.dli_fname);
            alias.timeSharedWritableSegments.push_back({
                start - offset,
                memoryEnd - start,
                down(segment.p_offset),
                segment.p_filesz ? (fileEnd - start) : 0,
                static_cast<uint32_t>(protection),
                roFd,
            });
            continue;
        }
        if (segment.p_filesz && mmap(static_cast<char *>(alias.base) + start, fileEnd - start,
            protection, MAP_PRIVATE | MAP_FIXED, fd, down(segment.p_offset)) == MAP_FAILED)
            return error("map-signed-file-segment");
        if (memoryEnd > fileEnd && mmap(static_cast<char *>(alias.base) + fileEnd, memoryEnd - fileEnd,
            protection, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == MAP_FAILED)
            return error("map-private-bss");
        if (segment.p_memsz > segment.p_filesz && (segment.p_flags & PF_W)) {
            const auto end = std::min<uint64_t>(fileEnd, segment.p_vaddr + segment.p_memsz);
            std::memset(static_cast<char *>(alias.base) + segment.p_vaddr + segment.p_filesz, 0,
                end - segment.p_vaddr - segment.p_filesz);
        }
    }
    alias.entry=static_cast<char *>(alias.base)+offset;
    alias.originalEntry=original;alias.originalBase=info.dli_fbase;
    if (tsSlot >= 0) {
        auto &a = Arena();
        TimeSharedSlotState *ts = a.timeShared[static_cast<size_t>(tsSlot)].get();
        ts->entry = alias.entry;
        ts->originalEntry = alias.originalEntry;
        ts->originalBase = alias.originalBase;
        ts->ranges = alias.ranges;
        ts->lazyExecSegments = alias.lazyExecSegments;
        ts->writableSegments = alias.timeSharedWritableSegments;
        ts->baseMapped = true;
        tsGateGuard.unlock();
    }
    complete=true;return {};
#endif
}

std::string hm_attach_ios_cache_ext_segments(HmSignedGuestView &cacheView,
    const HmResolvedIosCache &cacheSyms) {
#if defined(__APPLE__)
    (void)cacheView; (void)cacheSyms;
    return "elf-signed-guest-view-unsupported-on-macos";
#else
    if (cacheSyms.extParts.empty()) return {};
    if (!cacheView.entry || cacheView.base == MAP_FAILED || !cacheView.size) {
        return "attach-ext-invalid-cache-view";
    }
    const uintptr_t entryAddr = reinterpret_cast<uintptr_t>(cacheView.entry);
    const uintptr_t viewEnd = reinterpret_cast<uintptr_t>(cacheView.base) + cacheView.size;
    if (entryAddr > viewEnd) {
        return "attach-ext-invalid-cache-entry";
    }
    const uint64_t maxCacheSpan = static_cast<uint64_t>(viewEnd - entryAddr);
    for (const auto &part : cacheSyms.extParts) {
        if (!part.header || part.fd < 0) {
            return "attach-ext-invalid-part";
        }
        cacheView.lazyExecSegments.reserve(
            cacheView.lazyExecSegments.size() + static_cast<size_t>(part.header->count));
        cacheView.ranges.reserve(
            cacheView.ranges.size() + static_cast<size_t>(part.header->count));
        for (uint64_t i = 0; i < part.header->count; ++i) {
            const auto &entry = part.header->entries[i];
            if (entry.size == 0) continue;
            if (entry.cacheOffset > maxCacheSpan || entry.size > maxCacheSpan - entry.cacheOffset) {
                return "attach-ext-out-of-bounds";
            }
            cacheView.lazyExecSegments.push_back({
                entry.cacheOffset,
                entry.size,
                entry.fileOffset,
                part.fd,
            });
            cacheView.ranges.push_back({
                entryAddr + static_cast<uintptr_t>(entry.cacheOffset),
                entryAddr + static_cast<uintptr_t>(entry.cacheOffset + entry.size),
                PF_R | PF_X,
            });
        }
    }
    std::sort(cacheView.lazyExecSegments.begin(), cacheView.lazyExecSegments.end(),
        [](const HmLazyExecSegment &a, const HmLazyExecSegment &b) {
            return a.offset < b.offset;
        });
    return {};
#endif
}

HmSignedGuestView::HmSignedGuestView(HmSignedGuestView &&other) noexcept
    : base(other.base),
      size(other.size),
      arenaSlot(other.arenaSlot),
      timeSharedSlot(other.timeSharedSlot),
      smallPoolLen(other.smallPoolLen),
      sharedTextGlobal(other.sharedTextGlobal),
      sharedTextDataSlot(other.sharedTextDataSlot),
      entry(other.entry),
      originalEntry(other.originalEntry),
      ranges(std::move(other.ranges)),
      lazyExecSegments(std::move(other.lazyExecSegments)),
      timeSharedWritableSegments(std::move(other.timeSharedWritableSegments)),
      originalBase(other.originalBase) {
    other.base = reinterpret_cast<void *>(-1);
    other.size = 0;
    other.arenaSlot = -1;
    other.timeSharedSlot = -1;
    other.smallPoolLen = 0;
    other.sharedTextGlobal = false;
    other.sharedTextDataSlot = {};
    other.entry = nullptr;
    other.originalEntry = nullptr;
    other.originalBase = nullptr;
}

HmSignedGuestView &HmSignedGuestView::operator=(HmSignedGuestView &&other) noexcept {
    if (this == &other) return *this;
    Clear();
    base = other.base;
    size = other.size;
    arenaSlot = other.arenaSlot;
    timeSharedSlot = other.timeSharedSlot;
    smallPoolLen = other.smallPoolLen;
    sharedTextGlobal = other.sharedTextGlobal;
    sharedTextDataSlot = other.sharedTextDataSlot;
    entry = other.entry;
    originalEntry = other.originalEntry;
    ranges = std::move(other.ranges);
    lazyExecSegments = std::move(other.lazyExecSegments);
    timeSharedWritableSegments = std::move(other.timeSharedWritableSegments);
    originalBase = other.originalBase;
    other.base = reinterpret_cast<void *>(-1);
    other.size = 0;
    other.arenaSlot = -1;
    other.timeSharedSlot = -1;
    other.smallPoolLen = 0;
    other.sharedTextGlobal = false;
    other.sharedTextDataSlot = {};
    other.entry = nullptr;
    other.originalEntry = nullptr;
    other.originalBase = nullptr;
    return *this;
}

std::string hm_acquire_shared_text_global_view(const void *anchor,
    uint64_t anchorAddend, HmSignedGuestLimits limits,
    const HmSharedTextGlobalView *&out) {
    out = nullptr;
#if defined(__APPLE__)
    (void)anchor; (void)anchorAddend; (void)limits;
    return "elf-signed-guest-view-unsupported-on-macos";
#else
    const auto error = [](const char *stage) { return std::string(stage); };
    if (!limits.maxSpan || limits.maxSpan > (1ULL << 36)) return error("mapping-span-limit");
    if (!anchor || anchorAddend > UINTPTR_MAX - reinterpret_cast<uintptr_t>(anchor)) return error("anchor-addend");
    auto original = reinterpret_cast<void *>(reinterpret_cast<uintptr_t>(anchor) + anchorAddend);

    static std::mutex sGlobalMutex;
    static std::unordered_map<const void *, std::unique_ptr<HmSharedTextGlobalView>> sGlobalViews;
    std::lock_guard<std::mutex> lock(sGlobalMutex);
    if (auto it = sGlobalViews.find(original); it != sGlobalViews.end() && it->second) {
        out = it->second.get();
        return {};
    }

    Dl_info info {};
    if (!original || !dladdr(original, &info) || !info.dli_fname || !info.dli_fbase)
        return error("locate-guest-image");
    const int fd = open(info.dli_fname, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return error("open-signed-guest-image");
    struct Close { int fd; ~Close() { close(fd); } } closer {fd};
    struct stat st {};
    Elf64_Ehdr header {};
    if (fstat(fd, &st) || pread(fd, &header, sizeof(header), 0) != sizeof(header) ||
        std::memcmp(header.e_ident, ELFMAG, SELFMAG) || header.e_ident[EI_CLASS] != ELFCLASS64 ||
        header.e_type != ET_DYN || header.e_machine != EM_AARCH64 ||
        header.e_ident[EI_DATA] != ELFDATA2LSB || !S_ISREG(st.st_mode) ||
        header.e_phentsize != sizeof(Elf64_Phdr) || header.e_phnum > limits.maxSegments || header.e_phnum == 0 ||
        header.e_phoff > static_cast<uint64_t>(st.st_size) ||
        header.e_phnum * sizeof(Elf64_Phdr) > st.st_size - header.e_phoff)
        return error("validate-guest-image-elf");
    std::vector<Elf64_Phdr> segments(header.e_phnum);
    const auto bytes = segments.size() * sizeof(Elf64_Phdr);
    if (pread(fd, segments.data(), bytes, header.e_phoff) != static_cast<ssize_t>(bytes))
        return error("read-segments");
    const uint64_t page = sysconf(_SC_PAGESIZE);
    if (!page || (page & (page - 1))) return error("page-size");
    const auto down = [page](uint64_t n) { return n & ~(page - 1); };
    const auto up = [page](uint64_t n) { return (n + page - 1) & ~(page - 1); };
    uint64_t span = 0, alignment = std::max<uint64_t>(page, 0x4000);
    bool zeroBase = false;
    for (const auto &segment : segments) {
        if (segment.p_type != PT_LOAD) continue;
        if (segment.p_vaddr > limits.maxSpan || segment.p_memsz > limits.maxSpan - segment.p_vaddr ||
            segment.p_filesz > segment.p_memsz || segment.p_offset > static_cast<uint64_t>(st.st_size) ||
            segment.p_filesz > st.st_size - segment.p_offset ||
            segment.p_vaddr % page != segment.p_offset % page ||
            ((segment.p_flags & (PF_W | PF_X)) == (PF_W | PF_X)))
            return error("unsupported-segment");
        if (segment.p_align > 1 && ((segment.p_align & (segment.p_align - 1)) || segment.p_align > (1ULL << 21)))
            return error("segment-alignment");
        alignment = std::max<uint64_t>(alignment, segment.p_align);
        span = std::max(span, up(segment.p_vaddr + segment.p_memsz));
        zeroBase |= down(segment.p_vaddr) == 0;
    }
    const auto offset = reinterpret_cast<uintptr_t>(original) - reinterpret_cast<uintptr_t>(info.dli_fbase);
    if (!span || !zeroBase || offset >= span) return error("guest-image-span");
    bool executable = false;
    for (const auto &segment : segments)
        if (segment.p_type == PT_LOAD && (segment.p_flags & PF_X) &&
            offset >= segment.p_vaddr && offset + 4 <= segment.p_vaddr + segment.p_filesz) executable = true;
    if (!executable) return error("symbol-not-executable");

    void *reservation = ReserveAbovePageZero(span + alignment);
    if (reservation == MAP_FAILED) return error("reserve-shared-text-global");
    const auto raw = reinterpret_cast<uintptr_t>(reservation);
    const auto aligned = (raw + alignment - 1) & ~(alignment - 1);
    const auto prefix = aligned - raw;
    const auto suffix = span + alignment - prefix - span;
    if (prefix) munmap(reservation, prefix);
    if (suffix) munmap(reinterpret_cast<void *>(aligned + span), suffix);

    auto view = std::make_unique<HmSharedTextGlobalView>();
    view->base = reinterpret_cast<void *>(aligned);
    view->size = span;
    const int sharedFd = limits.lazyExec ? AcquireSharedReadOnlyFd(info.dli_fname) : -1;
    for (const auto &segment : segments) {
        if (segment.p_type != PT_LOAD || !segment.p_memsz) continue;
        // Global Shared-TEXT view maps immutable read-only & executable segments once.
        // Writable segments remain PROT_NONE in the global view because each virtual
        // process owns its own private __DATA slot in SharedTextPrivateDataArena.
        if (segment.p_flags & PF_W) continue;
        const int protection = ((segment.p_flags & PF_R) ? PROT_READ : 0) |
            ((segment.p_flags & PF_X) ? PROT_EXEC : 0);
        view->ranges.push_back({reinterpret_cast<uintptr_t>(view->base) + segment.p_vaddr,
            reinterpret_cast<uintptr_t>(view->base) + segment.p_vaddr + segment.p_memsz, segment.p_flags});
        const auto start = down(segment.p_vaddr);
        const auto fileEnd = up(segment.p_vaddr + segment.p_filesz);
        const auto memoryEnd = up(segment.p_vaddr + segment.p_memsz);
        const bool pureFileExec =
            (segment.p_flags & PF_X) != 0 &&
            segment.p_filesz > 0 &&
            memoryEnd == fileEnd;
        const bool containsHeaderOrAnchor =
            start < offset || (offset >= start && offset < fileEnd);
        if (limits.lazyExec && sharedFd >= 0 && pureFileExec && !containsHeaderOrAnchor) {
            view->lazyExecSegments.push_back({
                start - offset,
                fileEnd - start,
                down(segment.p_offset),
                sharedFd,
            });
            continue;
        }
        if (segment.p_filesz && mmap(static_cast<char *>(view->base) + start, fileEnd - start,
            protection, MAP_PRIVATE | MAP_FIXED, fd, down(segment.p_offset)) == MAP_FAILED) {
            munmap(view->base, view->size);
            return error("map-shared-text-segment");
        }
        if (memoryEnd > fileEnd && mmap(static_cast<char *>(view->base) + fileEnd, memoryEnd - fileEnd,
            protection, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == MAP_FAILED) {
            munmap(view->base, view->size);
            return error("map-shared-text-bss");
        }
    }
    view->entry = static_cast<char *>(view->base) + offset;
    view->originalEntry = original;
    view->originalBase = info.dli_fbase;

    // Strip PROT_EXEC from the unused dlopen-loaded originalCache ELF segments
    // so any downward-shifted guest branch landing inside originalCache traps
    // deterministically into SharedText shifted-PC redirection instead of
    // executing stale originalCache code.
    if (info.dli_fbase && info.dli_fbase != view->base) {
        for (const auto &segment : segments) {
            if (segment.p_type != PT_LOAD || !(segment.p_flags & PF_X) || segment.p_memsz == 0) continue;
            const auto start = down(segment.p_vaddr);
            const auto memoryEnd = up(segment.p_vaddr + segment.p_memsz);
            if (memoryEnd > start) {
                (void)mprotect(static_cast<char *>(info.dli_fbase) + start,
                    memoryEnd - start, PROT_READ);
            }
        }
    }

    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
        "SharedTextGlobalView mapped once base=%{public}p span=%{public}zuMB lazyExec=%{public}zu",
        view->base, view->size >> 20, view->lazyExecSegments.size());
    out = view.get();
    sGlobalViews.emplace(original, std::move(view));
    return {};
#endif
}

std::string hm_map_shared_text_guest_view(const void *anchor, HmSignedGuestView &alias,
    size_t privateDataBytes, uint64_t nominalDataBase,
    uint64_t anchorAddend, HmSignedGuestLimits limits) {
    const HmSharedTextGlobalView *globalView = nullptr;
    std::string err = hm_acquire_shared_text_global_view(anchor, anchorAddend, limits, globalView);
    if (!err.empty() || !globalView) {
        return err.empty() ? "shared-text-global-view-missing" : err;
    }
    const uint64_t runtimeNominalDataBase =
        reinterpret_cast<uintptr_t>(globalView->entry) + nominalDataBase;
    HmSharedTextDataSlot slot {};
    if (!hm_acquire_shared_text_data_slot(privateDataBytes, runtimeNominalDataBase, slot)) {
        return "shared-text-private-data-slot-exhausted";
    }
    alias.Clear();
    alias.base = globalView->base;
    alias.size = globalView->size;
    alias.arenaSlot = -1;
    alias.smallPoolLen = 0;
    alias.sharedTextGlobal = true;
    alias.sharedTextDataSlot = slot;
    alias.entry = globalView->entry;
    alias.originalEntry = globalView->originalEntry;
    alias.originalBase = globalView->originalBase;
    alias.ranges = globalView->ranges;
    alias.lazyExecSegments = globalView->lazyExecSegments;
    return {};
}

std::string hm_reset_signed_guest_view_writable_segments(const void *anchor,
    HmSignedGuestView &alias, uint64_t anchorAddend) {
#if defined(__APPLE__)
    (void)anchor; (void)alias; (void)anchorAddend;
    return "elf-signed-guest-view-unsupported-on-macos";
#else
    if (!anchor || alias.base == MAP_FAILED || !alias.entry || !alias.size) {
        return "reuse-invalid-view";
    }
    if (alias.timeSharedSlot >= 0) {
        return {};
    }
    auto original = reinterpret_cast<void *>(reinterpret_cast<uintptr_t>(anchor) + anchorAddend);
    if (alias.originalEntry != original) {
        return "reuse-anchor-mismatch";
    }
    Dl_info info {};
    if (!dladdr(original, &info) || !info.dli_fname || !info.dli_fbase) {
        return "reuse-locate-guest-image";
    }
    const int fd = open(info.dli_fname, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return "reuse-open-signed-guest-image";
    struct Close { int fd; ~Close() { close(fd); } } closer {fd};
    Elf64_Ehdr header {};
    if (pread(fd, &header, sizeof(header), 0) != sizeof(header) ||
        std::memcmp(header.e_ident, ELFMAG, SELFMAG) || header.e_phnum == 0) {
        return "reuse-read-elf-header";
    }
    std::vector<Elf64_Phdr> segments(header.e_phnum);
    const auto bytes = segments.size() * sizeof(Elf64_Phdr);
    if (pread(fd, segments.data(), bytes, header.e_phoff) != static_cast<ssize_t>(bytes)) {
        return "reuse-read-segments";
    }
    const uint64_t page = sysconf(_SC_PAGESIZE);
    if (!page || (page & (page - 1))) return "reuse-page-size";
    const auto down = [page](uint64_t n) { return n & ~(page - 1); };
    const auto up = [page](uint64_t n) { return (n + page - 1) & ~(page - 1); };
    for (const auto &segment : segments) {
        if (segment.p_type != PT_LOAD || !segment.p_memsz || !(segment.p_flags & PF_W)) {
            continue;
        }
        const int protection = ((segment.p_flags & PF_R) ? PROT_READ : 0) | PROT_WRITE;
        const auto start = down(segment.p_vaddr);
        const auto fileEnd = up(segment.p_vaddr + segment.p_filesz);
        const auto memoryEnd = up(segment.p_vaddr + segment.p_memsz);
        if (segment.p_filesz && mmap(static_cast<char *>(alias.base) + start, fileEnd - start,
            protection, MAP_PRIVATE | MAP_FIXED, fd, down(segment.p_offset)) == MAP_FAILED) {
            return "reuse-map-writable-segment";
        }
        if (memoryEnd > fileEnd && mmap(static_cast<char *>(alias.base) + fileEnd, memoryEnd - fileEnd,
            protection, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == MAP_FAILED) {
            return "reuse-map-private-bss";
        }
        if (segment.p_memsz > segment.p_filesz) {
            const auto end = std::min<uint64_t>(fileEnd, segment.p_vaddr + segment.p_memsz);
            std::memset(static_cast<char *>(alias.base) + segment.p_vaddr + segment.p_filesz, 0,
                end - segment.p_vaddr - segment.p_filesz);
        }
    }
    return {};
#endif
}

namespace {
struct SharedTextPrivateDataArena {
    struct Chunk {
        void *base = nullptr;
        size_t bytes = 0;
        size_t stride = 0;
    };
    struct SlotMeta {
        void *addr = nullptr;
        size_t stride = 0;
        bool inUse = false;
    };

    std::mutex mutex;
    std::vector<Chunk> chunks;
    std::vector<SlotMeta> slots;
    // O(1) per-stride free lists (eliminates O(N^2) linear scan at 10k-20k procs).
    std::unordered_map<size_t, std::vector<int32_t>> freeByStride;
    size_t inUseCount = 0;
    bool everUsed = false;
};

SharedTextPrivateDataArena &SharedDataArena() {
    static SharedTextPrivateDataArena arena;
    return arena;
}
} // namespace

bool hm_acquire_shared_text_data_slot(size_t dataBytes, uint64_t nominalDataBase,
                                      HmSharedTextDataSlot &out) noexcept {
    out = {};
    if (dataBytes == 0) return false;
    // Align to 16 KiB (ARM64 Apple page / ADRP 4 KiB page super-alignment).
    constexpr size_t kAlign = 0x4000;
    const size_t need = (dataBytes + kAlign - 1) & ~(kAlign - 1);

    auto &a = SharedDataArena();
    std::lock_guard<std::mutex> lock(a.mutex);
    a.everUsed = true;

    int32_t slotIdx = -1;
    // 1. O(1) exact-stride free list pop.
    auto fit = a.freeByStride.find(need);
    if (fit != a.freeByStride.end() && !fit->second.empty()) {
        slotIdx = fit->second.back();
        fit->second.pop_back();
    }

    if (slotIdx < 0) {
        // Pack multiple private __DATA slots into a single mmap chunk so VMA
        // count scales O(N / slotsPerChunk) instead of O(N).
        const size_t slotsPerChunk = (need <= (64ULL << 10)) ? 256 :
                                     (need <= (1ULL << 20)) ? 64 :
                                     (need <= (8ULL << 20)) ? 16 : 4;
        const size_t chunkBytes = need * slotsPerChunk;
        void *mem = ReserveAbovePageZero(chunkBytes);
        if (mem == MAP_FAILED) return false;
        if (mprotect(mem, chunkBytes, PROT_READ | PROT_WRITE) != 0) {
            munmap(mem, chunkBytes);
            return false;
        }
        a.chunks.push_back({mem, chunkBytes, need});
        const int32_t firstIdx = static_cast<int32_t>(a.slots.size());
        auto *base = static_cast<uint8_t *>(mem);
        auto &fl = a.freeByStride[need];
        fl.reserve(fl.size() + slotsPerChunk);
        for (size_t k = 0; k < slotsPerChunk; ++k) {
            a.slots.push_back({base + k * need, need, false});
        }
        slotIdx = firstIdx;
        for (size_t k = slotsPerChunk - 1; k >= 1; --k) {
            fl.push_back(firstIdx + static_cast<int32_t>(k));
        }
    }

    auto &meta = a.slots[static_cast<size_t>(slotIdx)];
    meta.inUse = true;
    ++a.inUseCount;
    out.base = meta.addr;
    out.size = meta.stride;
    out.slotId = slotIdx;
    out.dataDelta = static_cast<int64_t>(reinterpret_cast<uintptr_t>(out.base)) -
                    static_cast<int64_t>(nominalDataBase);
    return true;
}

bool hm_acquire_shared_text_data_slots_batch(size_t count, size_t dataBytes,
                                             uint64_t nominalDataBase,
                                             HmSharedTextDataSlot *outSlots) noexcept {
    if (count == 0) return true;
    if (!outSlots || dataBytes == 0) return false;
    constexpr size_t kAlign = 0x4000;
    const size_t need = (dataBytes + kAlign - 1) & ~(kAlign - 1);

    auto &a = SharedDataArena();
    std::lock_guard<std::mutex> lock(a.mutex);
    a.everUsed = true;

    auto &fl = a.freeByStride[need];
    size_t allocated = 0;
    while (allocated < count) {
        if (fl.empty()) {
            const size_t minChunkSlots = (need <= (64ULL << 10)) ? 256 :
                                         (need <= (1ULL << 20)) ? 64 :
                                         (need <= (8ULL << 20)) ? 16 : 4;
            const size_t remaining = count - allocated;
            // Coalesce batch allocation into as few mmap chunks as possible (capped at 64 MiB/chunk).
            const size_t maxByBytes = std::max<size_t>(1, (64ULL << 20) / need);
            const size_t slotsPerChunk = std::min(maxByBytes, std::max(minChunkSlots, remaining));
            const size_t chunkBytes = need * slotsPerChunk;
            void *mem = ReserveAbovePageZero(chunkBytes);
            if (mem == MAP_FAILED) {
                for (size_t j = 0; j < allocated; ++j) {
                    const auto idx = static_cast<size_t>(outSlots[j].slotId);
                    a.slots[idx].inUse = false;
                    fl.push_back(outSlots[j].slotId);
                    outSlots[j] = {};
                }
                a.inUseCount -= allocated;
                return false;
            }
            if (mprotect(mem, chunkBytes, PROT_READ | PROT_WRITE) != 0) {
                munmap(mem, chunkBytes);
                for (size_t j = 0; j < allocated; ++j) {
                    const auto idx = static_cast<size_t>(outSlots[j].slotId);
                    a.slots[idx].inUse = false;
                    fl.push_back(outSlots[j].slotId);
                    outSlots[j] = {};
                }
                a.inUseCount -= allocated;
                return false;
            }
            a.chunks.push_back({mem, chunkBytes, need});
            const int32_t firstIdx = static_cast<int32_t>(a.slots.size());
            auto *base = static_cast<uint8_t *>(mem);
            a.slots.reserve(a.slots.size() + slotsPerChunk);
            fl.reserve(fl.size() + slotsPerChunk);
            for (size_t k = 0; k < slotsPerChunk; ++k) {
                a.slots.push_back({base + k * need, need, false});
            }
            for (size_t k = slotsPerChunk; k > 0; --k) {
                fl.push_back(firstIdx + static_cast<int32_t>(k - 1));
            }
        }
        const int32_t slotIdx = fl.back();
        fl.pop_back();
        auto &meta = a.slots[static_cast<size_t>(slotIdx)];
        meta.inUse = true;
        ++a.inUseCount;
        outSlots[allocated].base = meta.addr;
        outSlots[allocated].size = meta.stride;
        outSlots[allocated].slotId = slotIdx;
        outSlots[allocated].dataDelta =
            static_cast<int64_t>(reinterpret_cast<uintptr_t>(meta.addr)) -
            static_cast<int64_t>(nominalDataBase);
        ++allocated;
    }
    return true;
}

void hm_release_shared_text_data_slot(HmSharedTextDataSlot &slot) noexcept {
    if (slot.slotId < 0) {
        slot = {};
        return;
    }
    auto &a = SharedDataArena();
    std::lock_guard<std::mutex> lock(a.mutex);
    const auto idx = static_cast<size_t>(slot.slotId);
    if (idx < a.slots.size() && a.slots[idx].inUse) {
        // Reclaim all file/memfd/anon sub-VMAs and coalesce the slot back into
        // a single fresh RW anonymous reservation (0 physical pages, 1 VMA).
        if (mmap(a.slots[idx].addr, a.slots[idx].stride, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0) == MAP_FAILED) {
            (void)mprotect(a.slots[idx].addr, a.slots[idx].stride, PROT_READ | PROT_WRITE);
            (void)madvise(a.slots[idx].addr, a.slots[idx].stride, MADV_DONTNEED);
        }
        a.slots[idx].inUse = false;
        a.freeByStride[a.slots[idx].stride].push_back(slot.slotId);
        if (a.inUseCount > 0) --a.inUseCount;
    }
    slot = {};
}

void hm_release_shared_text_data_slots_batch(size_t count, HmSharedTextDataSlot *slots) noexcept {
    if (!slots || count == 0) return;
    auto &a = SharedDataArena();
    std::lock_guard<std::mutex> lock(a.mutex);
    for (size_t i = 0; i < count; ++i) {
        if (slots[i].slotId < 0) {
            slots[i] = {};
            continue;
        }
        const auto idx = static_cast<size_t>(slots[i].slotId);
        if (idx < a.slots.size() && a.slots[idx].inUse) {
            (void)mprotect(a.slots[idx].addr, a.slots[idx].stride, PROT_READ | PROT_WRITE);
            (void)madvise(a.slots[idx].addr, a.slots[idx].stride, MADV_DONTNEED);
            a.slots[idx].inUse = false;
            a.freeByStride[a.slots[idx].stride].push_back(slots[i].slotId);
            if (a.inUseCount > 0) --a.inUseCount;
        }
        slots[i] = {};
    }
}

HmVaSlotCapacity hm_query_va_slot_capacity() noexcept {
    HmVaSlotCapacity cap {};
    {
        auto &a = Arena();
        std::lock_guard<std::mutex> lock(a.mutex);
        cap.legacyArenaSlots = a.slotBases.size();
        for (bool u : a.used) {
            if (u) ++cap.legacyArenaUsed;
        }
    }
    {
        auto &s = SharedDataArena();
        std::lock_guard<std::mutex> lock(s.mutex);
        cap.sharedTextDataSlotsAllocated = s.inUseCount;
        cap.sharedTextDataChunks = s.chunks.size();
        cap.sharedTextActive = s.everUsed;
    }
    constexpr size_t kSharedTextMaxSlots = 512;
    const size_t tsCount = hm_timeshare_slot_count();
    if (cap.sharedTextActive || tsCount > 0) {
        cap.maxSlots = kSharedTextMaxSlots;
    } else {
        cap.maxSlots = cap.legacyArenaSlots;
    }
    return cap;
}

namespace {
thread_local int gHeldTsSlot = -1;
thread_local uint32_t gHeldTsDepth = 0;
} // namespace

size_t hm_timeshare_slot_count() noexcept {
    auto &a = Arena();
    std::lock_guard<std::mutex> lock(a.mutex);
    return a.timeShared.size();
}

void hm_timeshare_slot_acquire(int slot, void *session, HmDataPager *pager) noexcept {
    if (slot < 0) return;
    if (gHeldTsSlot == slot) {
        ++gHeldTsDepth;
        return;
    }
    TimeSharedSlotState *ts = nullptr;
    {
        auto &a = Arena();
        std::lock_guard<std::mutex> lock(a.mutex);
        if (static_cast<size_t>(slot) < a.timeShared.size()) {
            ts = a.timeShared[static_cast<size_t>(slot)].get();
        }
    }
    if (!ts) return;
    pthread_mutex_lock(&ts->slotGate);
    gHeldTsSlot = slot;
    gHeldTsDepth = 1;
    if (ts->activeSession != session) {
        if (pager != nullptr) {
            (void)pager->SwapInFrom(ts->activePager);
            ts->activeSession = session;
            ts->activePager = pager;
        } else {
            if (ts->activePager != nullptr) {
                ts->activePager->WipeSlot();
            }
            ts->activeSession = session;
            ts->activePager = nullptr;
        }
    }
}

void hm_timeshare_slot_release(int slot) noexcept {
    if (slot < 0 || gHeldTsSlot != slot || gHeldTsDepth == 0) return;
    if (--gHeldTsDepth > 0) return;
    gHeldTsSlot = -1;
    TimeSharedSlotState *ts = nullptr;
    {
        auto &a = Arena();
        std::lock_guard<std::mutex> lock(a.mutex);
        if (static_cast<size_t>(slot) < a.timeShared.size()) {
            ts = a.timeShared[static_cast<size_t>(slot)].get();
        }
    }
    if (ts) {
        pthread_mutex_unlock(&ts->slotGate);
    }
}

void hm_timeshare_slot_bind_pager(int slot, void *session, HmDataPager *pager) noexcept {
    if (slot < 0) return;
    TimeSharedSlotState *ts = nullptr;
    {
        auto &a = Arena();
        std::lock_guard<std::mutex> lock(a.mutex);
        if (static_cast<size_t>(slot) < a.timeShared.size()) {
            ts = a.timeShared[static_cast<size_t>(slot)].get();
        }
    }
    if (!ts) return;
    const bool alreadyHeld = (gHeldTsSlot == slot);
    if (!alreadyHeld) pthread_mutex_lock(&ts->slotGate);
    if (ts->activeSession == session) {
        ts->activePager = pager;
    }
    if (!alreadyHeld) pthread_mutex_unlock(&ts->slotGate);
}

void hm_timeshare_slot_detach(int slot, void *session, HmDataPager *pager) noexcept {
    if (slot < 0) return;
    TimeSharedSlotState *ts = nullptr;
    {
        auto &a = Arena();
        std::lock_guard<std::mutex> lock(a.mutex);
        if (static_cast<size_t>(slot) < a.timeShared.size()) {
            ts = a.timeShared[static_cast<size_t>(slot)].get();
        }
    }
    if (!ts) return;
    const bool alreadyHeld = (gHeldTsSlot == slot);
    if (!alreadyHeld) pthread_mutex_lock(&ts->slotGate);
    if (ts->activeSession == session || (pager && ts->activePager == pager)) {
        if (ts->activePager) {
            ts->activePager->WipeSlot();
        }
        ts->activeSession = nullptr;
        ts->activePager = nullptr;
    }
    if (!alreadyHeld) pthread_mutex_unlock(&ts->slotGate);
}
