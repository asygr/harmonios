#include "cache_image.h"
#include "shared_text_guards.h"
#include "rootfs_pack.h"
#include "guest_files.h"
#include "harmonios.h"
#include "hm_log.h"
#include "data_pager.h"
#include "objc_aot.h"
#include "signed_guest_view.h"
#include "target_image.h"
#include "ios_boot_loader.h"
#include <cstring>
#include <algorithm>
#include <vector>
#include <cerrno>
#include <sys/mman.h>
#include <unistd.h>
#include <time.h>
#include <array>
#include <atomic>
#include <mutex>
#include <unordered_map>
#include <sys/stat.h>
#include <sys/uio.h>
#if defined(__ANDROID__)
#include "android_wx_loader.h"
#endif
#if defined(__aarch64__)
#include <dlfcn.h>
#include <fcntl.h>
#if defined(__linux__)
#include <sys/auxv.h>
#ifndef HWCAP_PACA
#define HWCAP_PACA (1UL << 30)
#endif
#endif
#if defined(HM_HAS_SWIFTDATA_OVERLAY)
#include <elf.h>
extern "C" const uint8_t hm_swiftdata_overlay_begin[];
extern "C" const uint8_t hm_swiftdata_overlay_end[];
#endif
extern "C" uint64_t hm_pac_sign_pointer(uint64_t, uint64_t, uint32_t);
#endif
bool hm_guest_pac_is_stripped()
{
#if defined(__aarch64__)
    static std::atomic<int8_t> latched {-1};
    auto value = latched.load(std::memory_order_acquire);
    if (value < 0) {
#if defined(__linux__)
        // Never attempt hardware PAC instructions on ARMv8.2 CPUs without FEAT_PAuth.
        if ((getauxval(AT_HWCAP) & HWCAP_PACA) == 0) {
            value = 1;
        } else
#endif
        {
#if defined(__ANDROID__)
            HmAndroidIosCacheSymbols syms {};
            std::string err;
            value = (hm_android_resolve_ios_cache(syms, err) && syms.pacMode == 1) ? 1 : 0;
#else
            HmResolvedIosCache iosCache {};
            std::string err;
            value = (hm_resolve_ios_cache(iosCache, err) && iosCache.pacMode == 1) ? 1 : 0;
#endif
        }
        latched.store(value, std::memory_order_release);
    }
    return value == 1;
#else
    return false;
#endif
}
uint64_t hm_guest_sign_pointer(uint64_t value, uint64_t modifier, uint32_t key)
{
#if defined(__aarch64__)
    return hm_guest_pac_is_stripped() ? value : hm_pac_sign_pointer(value, modifier, key);
#else
    return value;
#endif
}
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
extern "C" uint64_t hm_pac_sign_pointer(uint64_t, uint64_t, uint32_t);
namespace {
uint64_t Quad(const uint8_t *p) { uint64_t n; std::memcpy(&n, p, 8); return n; }
struct Range {
    uint64_t start, size, protection;
    const uint8_t *original = nullptr;
    std::vector<uint8_t> pageProtection;
};
struct Relocation {
    uint64_t storage, target;
    uint16_t diversity;
    uint8_t key, flags, high;
};
struct CacheTemplate {
    uint64_t version, preferred, span, header, entry, count, rebaseCount;
    std::vector<Range> ranges;
    std::vector<Relocation> relocations;
};
std::shared_ptr<const CacheTemplate> ReadCacheTemplate(std::string &error)
{
    static std::once_flag once;
    static std::shared_ptr<const CacheTemplate> cached;
    static std::string failure;
    std::call_once(once, [] {
#if defined(__ANDROID__)
        HmAndroidIosCacheSymbols syms {};
        std::string resolveErr;
        if (!hm_android_resolve_ios_cache(syms, resolveErr)) {
            failure = resolveErr.empty() ? "ios-cache-not-found" : resolveErr;
            return;
        }
        const auto *meta = syms.descriptor;
        const size_t bytes = uintptr_t(syms.descriptorEnd) - uintptr_t(meta);
        const auto *cacheData = syms.data;
        const auto dataSize = uintptr_t(syms.dataEnd) - uintptr_t(cacheData);
#else
        HmResolvedIosCache iosCache {};
        std::string resolveErr;
        if (!hm_resolve_ios_cache(iosCache, resolveErr)) {
            failure = resolveErr.empty() ? "ios-cache-not-found" : resolveErr;
            return;
        }
        const auto *meta = iosCache.descriptor;
        const size_t bytes = uintptr_t(iosCache.descriptorEnd) - uintptr_t(meta);
        const auto *cacheData = iosCache.data;
        const auto dataSize = uintptr_t(iosCache.dataEnd) - uintptr_t(cacheData);
#endif
        if (bytes < 64 || std::memcmp(meta, "HMCACHE1", 8) ||
                (Quad(meta + 8) != 2 && Quad(meta + 8) != 3)) {
            failure = "invalid-cache-descriptor"; return;
        }
        auto parsed = std::make_shared<CacheTemplate>();
        parsed->version = Quad(meta + 8);
        parsed->preferred = Quad(meta + 16);
        parsed->span = Quad(meta + 24);
        parsed->header = Quad(meta + 32);
        parsed->entry = Quad(meta + 40);
        parsed->count = Quad(meta + 48);
        parsed->rebaseCount = Quad(meta + 56);
        const auto count = parsed->count, rebases = parsed->rebaseCount;
        if (count > 16384 || rebases > 100000000 || bytes != 64 + count * 32 + rebases * 24 ||
                parsed->span == 0 || parsed->span > (1ULL << 36) ||
                parsed->header >= parsed->span || parsed->entry >= parsed->span) {
            failure = "invalid-cache-layout"; return;
        }
        for (size_t i = 0; i < count; ++i) {
            const auto *p = meta + 64 + i * 32;
            Range range {Quad(p), Quad(p + 8), Quad(p + 16)};
            const auto source = Quad(p + 24);
            if (range.start >= parsed->span || range.size > parsed->span - range.start ||
                    !range.size || range.start % 0x4000 || range.size % 0x4000 ||
                    range.protection & ~7ULL || (range.protection & 6) == 6 ||
                    (i && parsed->ranges.back().start + parsed->ranges.back().size > range.start)) {
                failure = "invalid-cache-page-range"; return;
            }
            if (range.protection & 4) {
                if (source != UINT64_MAX) { failure = "executable-cache-data-blob"; return; }
            } else {
                if (source > dataSize || range.size > dataSize - source) {
                    failure = "invalid-cache-data-blob"; return;
                }
                range.original = cacheData + source;
            }
            parsed->ranges.push_back(range);
        }
        auto contains = [&](uint64_t at, uint64_t size, uint64_t protection) {
            const auto it = std::upper_bound(parsed->ranges.begin(), parsed->ranges.end(), at,
                [](uint64_t value, const Range &range) { return value < range.start; });
            if (it == parsed->ranges.begin()) return false;
            const auto &range = *std::prev(it);
            return at >= range.start && at - range.start <= range.size &&
                size <= range.size - (at - range.start) &&
                (range.protection & protection) == protection;
        };
        if (!contains(parsed->header, 32, 1) || !contains(parsed->entry, 4, 4)) {
            failure = "invalid-cache-dyld-header"; return;
        }
        const auto *records = meta + 64 + count * 32;
        for (size_t i = 0; i < rebases; ++i) {
            const auto *p = records + i * 24;
            if (!contains(Quad(p), 8, 2) || Quad(p + 8) >= parsed->span ||
                    p[18] > 3 || p[19] > 3 || p[21] || p[22] || p[23]) {
                failure = "invalid-cache-rebase-record"; return;
            }
            parsed->relocations.push_back({Quad(p), Quad(p + 8),
                uint16_t(p[16] | uint16_t(p[17]) << 8), p[18], p[19], p[20]});
        }
        cached = std::move(parsed);
    });
    if (!cached) error = failure;
    return cached;
}
constexpr char cachePath[] = "/System/Cryptexes/OS/System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e";
struct Anonymous {
    // PURGABLE allocations start nonvolatile; no pages may be discarded until
    // a supported state transition explicitly permits it.
    std::atomic<uint8_t *> base {nullptr};
    uint64_t size = 0;
    bool purgeable = false;
};
} // namespace
namespace {
std::mutex gSharedOverlayMutex;
std::string gSharedCacheOverlayLibrary;
} // namespace

void hm_set_shared_cache_overlay_library(const char *path)
{
    std::lock_guard<std::mutex> lock(gSharedOverlayMutex);
    gSharedCacheOverlayLibrary = path ? path : "";
}

struct HmCacheMemory {
    bool legacy = false;
    std::shared_ptr<const HmSharedTextLayout> sharedTextLayout;
    std::vector<Range> ranges, bootstrapRanges, targetRanges;
    std::unique_ptr<HmDataPager> dataPager = std::make_unique<HmDataPager>();
    struct LazyExecEntry {
        uint64_t start = 0;
        uint64_t size = 0;
        uint64_t fileOffset = 0;
        int fd = -1;
        std::atomic<uint8_t> mapped {0};
        LazyExecEntry() = default;
        LazyExecEntry(uint64_t s, uint64_t sz, uint64_t fo, int f)
            : start(s), size(sz), fileOffset(fo), fd(f), mapped(0) {}
        LazyExecEntry(const LazyExecEntry &o)
            : start(o.start), size(o.size), fileOffset(o.fileOffset), fd(o.fd),
              mapped(o.mapped.load(std::memory_order_relaxed)) {}
        LazyExecEntry &operator=(const LazyExecEntry &o) {
            start = o.start;
            size = o.size;
            fileOffset = o.fileOffset;
            fd = o.fd;
            mapped.store(o.mapped.load(std::memory_order_relaxed), std::memory_order_relaxed);
            return *this;
        }
    };
    mutable std::atomic_flag lazyExecLock = ATOMIC_FLAG_INIT;
    std::vector<LazyExecEntry> lazyExec;
    std::atomic<uint64_t> lazyExecFaults {0};

    bool FaultLazyExec(uint8_t *base, uint64_t span, uint64_t address) {
        if (!base || lazyExec.empty() || address < reinterpret_cast<uintptr_t>(base)) return false;
        const uint64_t offset = address - reinterpret_cast<uintptr_t>(base);
        if (offset >= span) return false;
        auto it = std::upper_bound(lazyExec.begin(), lazyExec.end(), offset,
            [](uint64_t value, const LazyExecEntry &entry) { return value < entry.start; });
        if (it == lazyExec.begin()) return false;
        auto &entry = *--it;
        if (offset < entry.start || offset - entry.start >= entry.size || entry.fd < 0) return false;
        static thread_local uint64_t tLastConcurrentRetryAddr = 0;
        const uint64_t entryAddr = reinterpret_cast<uintptr_t>(base) + entry.start;
        if (entry.mapped.load(std::memory_order_acquire) != 0) {
            if (tLastConcurrentRetryAddr != entryAddr) {
                tLastConcurrentRetryAddr = entryAddr;
                return true;
            }
            return false;
        }
        while (lazyExecLock.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
            asm volatile("yield" ::: "memory");
#endif
        }
        struct Unlock {
            std::atomic_flag &flag;
            ~Unlock() { flag.clear(std::memory_order_release); }
        } unlock {lazyExecLock};
        if (entry.mapped.load(std::memory_order_acquire) != 0) {
            if (tLastConcurrentRetryAddr != entryAddr) {
                tLastConcurrentRetryAddr = entryAddr;
                return true;
            }
            return false;
        }
        void *res = mmap(base + entry.start, static_cast<size_t>(entry.size),
            PROT_READ | PROT_EXEC, MAP_PRIVATE | MAP_FIXED, entry.fd,
            static_cast<off_t>(entry.fileOffset));
        if (res == MAP_FAILED) {
            return false;
        }
        entry.mapped.store(1, std::memory_order_release);
        tLastConcurrentRetryAddr = 0;
        lazyExecFaults.fetch_add(1, std::memory_order_relaxed);
        return true;
    }

    bool ContainsLazyExec(uint8_t *base, uint64_t span, uint64_t address, uint64_t size) const {
        if (!base || !size || lazyExec.empty()) return false;
        const uint64_t baseAddr = reinterpret_cast<uintptr_t>(base);
        if (address < baseAddr || address >= baseAddr + span || size > (baseAddr + span) - address) return false;
        const uint64_t startOff = address - baseAddr;
        const uint64_t endOff = startOff + size;
        auto it = std::upper_bound(lazyExec.begin(), lazyExec.end(), startOff,
            [](uint64_t value, const LazyExecEntry &entry) { return value < entry.start; });
        if (it == lazyExec.begin()) return false;
        --it;
        return startOff >= it->start && endOff <= it->start + it->size;
    }

    bool EnsureLazyExecRange(uint8_t *base, uint64_t span, uint64_t address, uint64_t size) {
        if (!base || !size || lazyExec.empty()) return true;
        const uint64_t baseAddr = reinterpret_cast<uintptr_t>(base);
        if (address >= baseAddr + span || address + size <= baseAddr) return true;
        const uint64_t startOff = address > baseAddr ? (address - baseAddr) : 0;
        const uint64_t endOff = std::min<uint64_t>(span, (address + size) - baseAddr);
        auto it = std::upper_bound(lazyExec.begin(), lazyExec.end(), startOff,
            [](uint64_t value, const LazyExecEntry &entry) { return value < entry.start; });
        if (it != lazyExec.begin()) --it;
        for (; it != lazyExec.end() && it->start < endOff; ++it) {
            if (it->start + it->size <= startOff) continue;
            if (it->mapped.load(std::memory_order_acquire) != 0) continue;
            while (lazyExecLock.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
                asm volatile("yield" ::: "memory");
#endif
            }
            struct Unlock {
                std::atomic_flag &flag;
                ~Unlock() { flag.clear(std::memory_order_release); }
            } unlock {lazyExecLock};
            if (it->mapped.load(std::memory_order_acquire) == 0) {
                if (it->fd < 0) return false;
                void *res = mmap(base + it->start, static_cast<size_t>(it->size),
                    PROT_READ | PROT_EXEC, MAP_PRIVATE | MAP_FIXED, it->fd,
                    static_cast<off_t>(it->fileOffset));
                if (res == MAP_FAILED) return false;
                it->mapped.store(1, std::memory_order_release);
                lazyExecFaults.fetch_add(1, std::memory_order_relaxed);
            }
        }
        return true;
    }
    // Compact hot metadata (24 B * 2048 = 48 KiB) + on-demand page permission
    // buffers (~32 KiB per process instead of 134 MiB eager 2048*64 KiB array,
    // saving 4+ GiB RAM across 30+ VPM processes). Retired buffers are retained
    // until ~HmCacheMemory() so lock-free FindMapping raw pointers never dangle.
    mutable std::mutex anonMutex;
    std::array<Anonymous, 2048> anonymousRegions;
    std::atomic<size_t> anonymousHighWater {0};
    struct PermBuf {
        std::atomic<uint8_t *> ptr {nullptr};
        size_t capacity = 0;
        std::unique_ptr<uint8_t[]> owned;
    };
    std::array<PermBuf, 2048> anonymousPermissions {};
    std::vector<std::unique_ptr<uint8_t[]>> retiredPermBuffers;

    uint8_t *EnsureSlotPermsLocked(size_t slot, size_t pages) {
        auto &pb = anonymousPermissions[slot];
        if (pages > pb.capacity) {
            const size_t allocCap = std::max<size_t>(pages, 64);
            auto next = std::make_unique<uint8_t[]>(allocCap);
            std::memset(next.get(), 0, allocCap);
            uint8_t *raw = next.get();
            if (pb.owned) retiredPermBuffers.push_back(std::move(pb.owned));
            pb.owned = std::move(next);
            pb.capacity = allocCap;
            pb.ptr.store(raw, std::memory_order_release);
            return raw;
        }
        return pb.ptr.load(std::memory_order_relaxed);
    }

    ~HmCacheMemory() {
        for (auto &region : anonymousRegions) {
            if (auto *p = region.base.load(std::memory_order_relaxed)) munmap(p, region.size);
        }
    }
};
namespace {
// The old default mapping retains its heap until the next serialized launch,
// matching the previous diagnostic lifetime. Private views have explicit owners.
std::shared_ptr<HmCacheMemory> legacyMemory;
struct MappingView {
    uint8_t *pages = nullptr;
    uint64_t protection = 0, offset = 0;
};
MappingView FindMapping(const HmCacheImage *cache, uint64_t address, uint64_t size) {
    if (!cache || !cache->memory || address > UINT64_MAX - size) return {};
    auto &ranges = cache->memory->ranges;
    auto &bootstrapRanges = cache->memory->bootstrapRanges;
    auto &anonymousRegions = cache->memory->anonymousRegions;
    auto &targetRanges = cache->memory->targetRanges;
    struct Part { const uint8_t *base; std::vector<Range> *regions; };
    const Part parts[] = {{cache->base, &ranges}, {cache->bootstrapBase, &bootstrapRanges}
        , {cache->targetBase, &targetRanges}
    };
    for (const auto &part : parts) {
        if (!part.base || address < reinterpret_cast<uintptr_t>(part.base)) continue;
        const auto offset = address - reinterpret_cast<uintptr_t>(part.base);
        for (auto &r : *part.regions) {
            if (offset >= r.start && size <= r.size && offset - r.start <= r.size - size)
                return {r.pageProtection.data(), r.protection, offset - r.start};
        }
    }
    // Fast thread-local 4-entry MRU cache for hot anonymous heap/stack regions
    // (validated against the slot's atomic base/size on every hit).
    struct AnonMruEntry {
        const HmCacheMemory *mem = nullptr;
        size_t slot = 0;
        uintptr_t base = 0;
        uint64_t size = 0;
    };
    static thread_local AnonMruEntry tMru[4] {};
    static thread_local unsigned tMruCursor = 0;
    const auto *memPtr = cache->memory.get();
    for (unsigned k = 0; k < 4; ++k) {
        const auto &m = tMru[k];
        if (m.mem == memPtr && address >= m.base && size <= m.size && address - m.base <= m.size - size) {
            auto &r = anonymousRegions[m.slot];
            auto *curBase = r.base.load(std::memory_order_acquire);
            if (reinterpret_cast<uintptr_t>(curBase) == m.base && r.size == m.size) {
                return {cache->memory->anonymousPermissions[m.slot].ptr.load(std::memory_order_acquire), 3, address - m.base};
            }
        }
    }
    const size_t hi = std::min<size_t>(
        cache->memory->anonymousHighWater.load(std::memory_order_acquire),
        anonymousRegions.size());
    for (size_t i = 0; i < hi; ++i) {
        auto &r = anonymousRegions[i];
        auto *ptr = r.base.load(std::memory_order_acquire);
        if (!ptr) continue;
        const auto base = reinterpret_cast<uintptr_t>(ptr);
        const auto rSize = r.size;
        if (address >= base && size <= rSize && address - base <= rSize - size) {
            tMru[tMruCursor & 3] = {memPtr, i, base, rSize};
            ++tMruCursor;
            return {cache->memory->anonymousPermissions[i].ptr.load(std::memory_order_acquire), 3, address - base};
        }
    }
    return {};
}
bool Contains(const std::vector<Range> &ranges, uint64_t offset, uint64_t size, uint64_t protection) {
    auto found = std::upper_bound(ranges.begin(), ranges.end(), offset,
        [](uint64_t value, const Range &range) { return value < range.start; });
    if (found == ranges.begin()) return false;
    const auto &r = *--found;
    return size <= r.size && offset - r.start <= r.size - size &&
        (r.protection & protection) == protection;
}
extern "C" bool hm_iosurface_range_accessible(uint64_t address, uint64_t size);

bool CanAccess(const HmCacheImage *cache, uint64_t address, uint64_t size, uint8_t protection) {
    if (!cache || !cache->memory || address > UINT64_MAX - size) return false;
    auto &dataPager = *cache->memory->dataPager;
    if (hm_objc_aot_access(cache,address, size, protection)) return true;
    if ((protection & 2) == 0 && cache->memory->ContainsLazyExec(cache->base, cache->span, address, size)) {
        return cache->memory->EnsureLazyExecRange(cache->base, cache->span, address, size);
    }
    if (dataPager.Contains(address, size)) return dataPager.Access(address, size, protection);
    const auto stack = reinterpret_cast<uintptr_t>(cache->stack);
    if (address >= stack && size <= cache->stackSize && address - stack <= cache->stackSize - size) return (protection & ~3U) == 0;
    const auto view = FindMapping(cache, address, size);
    if (!view.pages) {
        if ((protection & ~3U) == 0 && hm_iosurface_range_accessible(address, size)) {
            return true;
        }
        return false;
    }
    if (!size) return true;
    const size_t first = view.offset / 0x4000, last = (view.offset + size - 1) / 0x4000;
    for (size_t i = first; i <= last; ++i) if ((view.pages[i] & protection) != protection) return false;
    if ((protection & 2) == 0 && !cache->memory->EnsureLazyExecRange(cache->base, cache->span, address, size)) {
        return false;
    }
    return true;
}
}
#endif
static HmCacheImage PrepareCacheView([[maybe_unused]] uint8_t *base,
    [[maybe_unused]] uint8_t *bootstrap, [[maybe_unused]] const HmTargetDescriptor *target,
    [[maybe_unused]] const HmObjcAotMapping *objc, [[maybe_unused]] bool legacy,
    [[maybe_unused]] const HmLazyExecSegment *lazyExec = nullptr,
    [[maybe_unused]] size_t lazyExecCount = 0,
    [[maybe_unused]] const HmSharedTextDataSlot *sharedTextSlot = nullptr,
    [[maybe_unused]] const HmSharedTextLayout *sharedTextLayout = nullptr)
{
    HmCacheImage image;
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
#if defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    if (!bootstrap) { image.error = "private-bootstrap-mapping-required"; return image; }
#endif
#ifdef HM_HAS_AOT_TARGET
    if (!target) { image.error = "private-target-mapping-required"; return image; }
#endif
    if (target && !hm_target_descriptor_valid(target)) { image.error = "invalid-target-descriptor"; return image; }
    if (!base) { image.error = "cache-base-missing"; return image; }
    image.memory = std::make_shared<HmCacheMemory>();
    image.memory->legacy = legacy;
    const bool useSharedText = !legacy && sharedTextSlot && sharedTextSlot->base &&
        sharedTextSlot->size > 0 && sharedTextLayout && sharedTextLayout->enabled;
    if (useSharedText) {
        image.sharedTextMode = true;
        image.privateDataBase = static_cast<uint8_t *>(sharedTextSlot->base);
        image.privateDataSize = sharedTextSlot->size;
        image.nominalDataOffset = (sharedTextLayout->nominalDataBase >= sharedTextLayout->globalTextBase)
            ? (sharedTextLayout->nominalDataBase - sharedTextLayout->globalTextBase)
            : sharedTextLayout->nominalDataBase;
        image.dataDelta = sharedTextSlot->dataDelta;
        image.tlsDeltaX18Offset = sharedTextLayout->tlsDeltaX18Offset
            ? sharedTextLayout->tlsDeltaX18Offset : kSharedTextDataDeltaOffset;
        image.memory->sharedTextLayout = std::make_shared<HmSharedTextLayout>(*sharedTextLayout);
        hm_compute_shared_text_private_nominal_window(
            base, *sharedTextLayout,
            image.sharedTextPrivateNominalStart,
            image.sharedTextPrivateNominalSpan);
    }
    auto resolveSharedTextPrivateOffset = [&](uint64_t cacheOff, uint64_t &compactOff) -> bool {
        if (!useSharedText) return false;
        for (const auto &pr : sharedTextLayout->privateDataRanges) {
            if (cacheOff >= pr.start && cacheOff < pr.end) {
                if (pr.hasCompactOffset) {
                    compactOff = pr.compactOffset + (cacheOff - pr.start);
                } else if (cacheOff >= image.nominalDataOffset) {
                    compactOff = cacheOff - image.nominalDataOffset;
                } else {
                    compactOff = cacheOff - pr.start;
                }
                return compactOff < image.privateDataSize;
            }
        }
        return false;
    };
    auto &ranges = image.memory->ranges;
    auto &targetRanges = image.memory->targetRanges;
    if (target) {
        auto copied = std::make_shared<HmTargetDescriptor>();
        std::memcpy(copied.get(), target, std::min<size_t>(target->structSize, sizeof(HmTargetDescriptor)));
        image.target = copied;
        image.targetBase = const_cast<uint8_t *>(target->image);
    }
#if defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto &bootstrapRanges = image.memory->bootstrapRanges;
#endif
    const auto objcError=hm_prepare_objc_aot(image,objc,legacy);
    if (!objcError.empty()) { image.error=objcError;return image; }
    if (target) {
        const auto *segments=static_cast<const HmTargetSegment *>(target->segments);
        for (size_t index=0;index<target->segmentCount;++index) {
            const auto &segment=segments[index];
            Range range {segment.offset,segment.size,segment.protection,{}, {}};
            range.pageProtection.assign((range.size+0x3fff)/0x4000,range.protection);
            targetRanges.push_back(std::move(range));
        }
    }
    const auto cacheTemplate = ReadCacheTemplate(image.error);
    if (!cacheTemplate) return image;
    const auto span = cacheTemplate->span, header = cacheTemplate->header, entry = cacheTemplate->entry;
    image.dataPackRequired = cacheTemplate->version == 3;
    const auto rebases = cacheTemplate->rebaseCount;
    if (reinterpret_cast<uintptr_t>(base) > UINTPTR_MAX - span) {
        image.error = "cache-address-overflow"; return image;
    }
    ranges = cacheTemplate->ranges;
    for (auto &range : ranges)
        range.pageProtection.assign((range.size + 0x3fff) / 0x4000, range.protection);
    // OHOS musl initially maps an ELF's whole load span as a readable file
    // view. It overlays PT_LOADs but leaves their gaps readable. Revoke those
    // aliases in legacy (musl-loaded) mode. Private views (`!legacy`) already
    // start from a clean `PROT_NONE | MAP_NORESERVE` reservation in
    // `hm_map_signed_guest_view`, so gaps between PT_LOADs are already PROT_NONE.
    if (legacy) {
        uint64_t gap = 0;
        for (const auto &r : ranges) {
            if (r.start > gap && mprotect(base + gap, r.start - gap, PROT_NONE)) {
                image.error = "cache-gap-protection-failed"; return image;
            }
            gap = r.start + r.size;
        }
        if (gap < span && mprotect(base + gap, span - gap, PROT_NONE)) {
            image.error = "cache-gap-protection-failed"; return image;
        }
    }
#if defined(__ANDROID__)
    hm_android_fault_wx_cache(reinterpret_cast<uint64_t>(base + header));
#endif
    if (!legacy && lazyExec && lazyExecCount) {
        image.memory->lazyExec.reserve(lazyExecCount);
        for (size_t i = 0; i < lazyExecCount; ++i) {
            const auto &seg = lazyExec[i];
            if (seg.size == 0 || seg.fd < 0 || seg.offset >= span || seg.size > span - seg.offset) continue;
            image.memory->lazyExec.emplace_back(seg.offset, seg.size, seg.fileOffset, seg.fd);
        }
        std::sort(image.memory->lazyExec.begin(), image.memory->lazyExec.end(),
            [](const HmCacheMemory::LazyExecEntry &a, const HmCacheMemory::LazyExecEntry &b) {
                return a.start < b.start;
            });
    }
    image.memory->EnsureLazyExecRange(base, span, reinterpret_cast<uintptr_t>(base + header), 32);
    if (!Contains(ranges, header, 32, 1) || !Contains(ranges, entry, 4, 4) || Quad(base + header) != 0x0100000cfeedfacfULL) {
        image.error = "invalid-cache-dyld-header"; return image;
    }
    static std::atomic<bool> sLoggedTemplate {false};
    if (!sLoggedTemplate.exchange(true, std::memory_order_relaxed)) {
        size_t dataRanges = 0;
        for (const auto &r : ranges) {
            if (r.original) ++dataRanges;
        }
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
            "CacheTemplate ranges=%{public}zu dataRanges=%{public}zu legacy=%{public}d span=0x%{public}llx",
            ranges.size(), dataRanges, int(legacy), static_cast<unsigned long long>(span));
    }
    for (auto &r : ranges) {
        if (r.original) {
            uint64_t privCompactOff = 0;
            if (useSharedText && resolveSharedTextPrivateOffset(r.start, privCompactOff) &&
                r.size <= image.privateDataSize - privCompactOff) {
                uint8_t *dst = image.privateDataBase + privCompactOff;
                std::memcpy(dst, r.original, r.size);
                if (mprotect(dst, r.size, r.protection)) {
                    image.error = "cache-data-final-protection-failed"; return image;
                }
                std::fill(r.pageProtection.begin(), r.pageProtection.end(), r.protection);
                continue;
            }
            if (mmap(base + r.start, r.size, PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0) == MAP_FAILED) {
                image.error = "cache-data-reset-protection-failed"; return image;
            }
            std::memcpy(base + r.start, r.original, r.size);
        }
#if defined(__ANDROID__)
        // In lazy W^X mode (on-device IPSW import), keep unloaded executable code ranges
        // PROT_NONE so hm_android_fault_wx_cache faults in 64 KiB chunks on demand.
        HmAndroidIosCacheSymbols cacheSyms {};
        std::string ignoredErr;
        const bool skipLazyExecProtect = !r.original &&
            hm_android_resolve_ios_cache(cacheSyms, ignoredErr) && cacheSyms.isWxLazy;
        if (!skipLazyExecProtect && mprotect(base + r.start, r.size, r.protection)) {
            image.error = "cache-data-final-protection-failed"; return image;
        }
#else
        const bool skipLazyExecProtect = !legacy && !r.original && ((r.protection & 4) != 0);
        if (!skipLazyExecProtect && mprotect(base + r.start, r.size, r.protection)) {
            image.error = "cache-data-final-protection-failed"; return image;
        }
#endif
        std::fill(r.pageProtection.begin(), r.pageProtection.end(), r.protection);
    }
#ifdef HM_HAS_SWIFTDATA_OVERLAY
    {
        constexpr uint64_t kOverlayOffset = 0xce2d0000ULL;
        constexpr uint64_t kOverlaySize = 0x28000ULL;
        const size_t embeddedSize = static_cast<size_t>(
            reinterpret_cast<uintptr_t>(hm_swiftdata_overlay_end) -
            reinterpret_cast<uintptr_t>(hm_swiftdata_overlay_begin));
        if (embeddedSize >= kOverlaySize && kOverlayOffset + kOverlaySize <= span &&
            !Contains(ranges, kOverlayOffset, kOverlaySize, 5)) {
            Dl_info overlayInfo {};
            if (dladdr(reinterpret_cast<const void *>(hm_swiftdata_overlay_begin), &overlayInfo) &&
                overlayInfo.dli_fname && overlayInfo.dli_fbase) {
                const int overlayFd = open(overlayInfo.dli_fname, O_RDONLY | O_CLOEXEC);
                if (overlayFd >= 0) {
                    Elf64_Ehdr ehdr {};
                    const uintptr_t symVaddr =
                        reinterpret_cast<uintptr_t>(hm_swiftdata_overlay_begin) -
                        reinterpret_cast<uintptr_t>(overlayInfo.dli_fbase);
                    if (pread(overlayFd, &ehdr, sizeof(ehdr), 0) == sizeof(ehdr) &&
                        ehdr.e_phentsize == sizeof(Elf64_Phdr) && ehdr.e_phnum > 0 && ehdr.e_phnum <= 64) {
                        std::vector<Elf64_Phdr> phdrs(ehdr.e_phnum);
                        const ssize_t phBytes = static_cast<ssize_t>(phdrs.size() * sizeof(Elf64_Phdr));
                        if (pread(overlayFd, phdrs.data(), phBytes, ehdr.e_phoff) == phBytes) {
                            for (const auto &ph : phdrs) {
                                if (ph.p_type == PT_LOAD && (ph.p_flags & PF_X) &&
                                    symVaddr >= ph.p_vaddr &&
                                    symVaddr + kOverlaySize <= ph.p_vaddr + ph.p_filesz) {
                                    const off_t fileOff = static_cast<off_t>(ph.p_offset + (symVaddr - ph.p_vaddr));
                                    if (mmap(base + kOverlayOffset, kOverlaySize, PROT_READ | PROT_EXEC,
                                            MAP_PRIVATE | MAP_FIXED, overlayFd, fileOff) != MAP_FAILED) {
                                        Range overlayRange {kOverlayOffset, kOverlaySize, 5, nullptr, {}};
                                        overlayRange.pageProtection.assign((kOverlaySize + 0x3fff) / 0x4000, 5);
                                        auto it = std::lower_bound(ranges.begin(), ranges.end(), kOverlayOffset,
                                            [](const Range &r, uint64_t s) { return r.start < s; });
                                        ranges.insert(it, std::move(overlayRange));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    close(overlayFd);
                }
            }
        }
    }
#endif
    struct OverlayEntry {
        uint64_t cacheOffset;
        uint64_t fileOffset;
        uint64_t size;
    };
    struct OverlayHeader {
        uint32_t magic;
        uint32_t version;
        uint64_t count;
        OverlayEntry entries[1];
    };
    struct CachedOverlayTable {
        std::string filePath;
        int fd = -1;
        std::vector<OverlayEntry> entries;
    };
    static std::mutex sOverlayCacheMutex;
    static std::unordered_map<std::string, std::shared_ptr<const CachedOverlayTable>> sOverlayCache;

    auto applyOverlayLibrary = [&](const char *libPath, bool allowOverwriteExec) {
        if (!libPath || !libPath[0]) return;
        // In Shared-TEXT mode, `base` is the process-global immutable __TEXT view
        // containing AOT `<shared-text-adrp-stub>` chunks in VA gaps. Never allow
        // per-target or shared overlays (which are built without Shared-TEXT stub
        // awareness) to overwrite or partially overlap any existing executable
        // range or lazyExec segment.
        if (useSharedText) {
            allowOverwriteExec = false;
        }
        auto overlapsAnyExec = [&](uint64_t ovStart, uint64_t ovEnd) -> bool {
            for (const auto &r : ranges) {
                if ((r.protection & 4) == 0) continue;
                const uint64_t rEnd = r.start + r.size;
                if (r.start < ovEnd && rEnd > ovStart) return true;
            }
            for (const auto &ex : image.memory->lazyExec) {
                const uint64_t exEnd = ex.start + ex.size;
                if (ex.start < ovEnd && exEnd > ovStart) return true;
            }
            return false;
        };
        std::shared_ptr<const CachedOverlayTable> table;
        {
            std::lock_guard<std::mutex> lock(sOverlayCacheMutex);
            auto it = sOverlayCache.find(libPath);
            if (it != sOverlayCache.end()) {
                table = it->second;
            }
        }
        if (!table) {
            auto parsed = std::make_shared<CachedOverlayTable>();
            void *handle = dlopen(libPath, RTLD_LAZY | RTLD_LOCAL);
            const auto *ov = handle
                ? static_cast<const OverlayHeader *>(dlsym(handle, "hm_target_cache_overlays_v1"))
                : nullptr;
            if (ov && ov->magic == 0x484d4f56U && ov->version == 1 && ov->count > 0 && ov->count <= 8192) {
                Dl_info ovInfo {};
                const char *openPath = libPath;
                if (dladdr(ov, &ovInfo) && ovInfo.dli_fname && ovInfo.dli_fname[0]) {
                    openPath = ovInfo.dli_fname;
                }
                parsed->filePath = openPath;
                parsed->entries.assign(ov->entries, ov->entries + ov->count);
                int ovFd = open(openPath, O_RDONLY | O_CLOEXEC);
                if (ovFd < 0 && openPath[0] != '/') {
                    const std::string fullPath = std::string("/data/storage/el1/bundle/libs/arm64/") + openPath;
                    ovFd = open(fullPath.c_str(), O_RDONLY | O_CLOEXEC);
                }
                parsed->fd = ovFd;
            }
            // Keep `handle` resident when an overlay table exists, or close only if
            // we are outside concurrent `dlopen` (avoid racing musl refcount teardown).
            if (handle && parsed->entries.empty()) {
                dlclose(handle);
            }
            std::lock_guard<std::mutex> lock(sOverlayCacheMutex);
            auto [it, inserted] = sOverlayCache.emplace(libPath, std::move(parsed));
            table = it->second;
        }
        if (!table || table->entries.empty() || table->fd < 0) return;
        const int ovFd = table->fd;
        if (!legacy) {
            std::vector<OverlayEntry> accepted;
            accepted.reserve(table->entries.size());
            auto &lazyVec = image.memory->lazyExec;
            for (const auto &e : table->entries) {
                if (e.size == 0 || (e.cacheOffset & 0x3fffU) || (e.size & 0x3fffU) ||
                    (e.fileOffset & 0xfffU) || e.cacheOffset >= span || e.size > span - e.cacheOffset) {
                    continue;
                }
                if (!allowOverwriteExec && (Contains(ranges, e.cacheOffset, e.size, 5) ||
                    (useSharedText && overlapsAnyExec(e.cacheOffset, e.cacheOffset + e.size)))) continue;
                accepted.push_back(e);
            }
            if (accepted.empty()) return;
            for (const auto &e : accepted) {
                const uint64_t ovStart = e.cacheOffset;
                const uint64_t ovEnd = e.cacheOffset + e.size;
                if (allowOverwriteExec) {
                    // Trim/split any existing lazy entries overlapped by this override,
                    // and if the range was already eagerly mapped, remap it immediately.
                    bool hadEagerOverlap = Contains(ranges, ovStart, e.size, 5);
                    bool coveredByLazy = false;
                    std::vector<HmCacheMemory::LazyExecEntry> nextLazy;
                    nextLazy.reserve(lazyVec.size() + 2);
                    for (const auto &ex : lazyVec) {
                        const uint64_t exStart = ex.start;
                        const uint64_t exEnd = ex.start + ex.size;
                        if (exEnd <= ovStart || exStart >= ovEnd) {
                            nextLazy.push_back(ex);
                            continue;
                        }
                        if (exStart <= ovStart && exEnd >= ovEnd && ex.mapped.load(std::memory_order_relaxed) == 0) {
                            coveredByLazy = true;
                        }
                        if (exStart < ovStart) {
                            nextLazy.emplace_back(exStart, ovStart - exStart, ex.fileOffset, ex.fd);
                        }
                        if (exEnd > ovEnd) {
                            nextLazy.emplace_back(ovEnd, exEnd - ovEnd, ex.fileOffset + (ovEnd - exStart), ex.fd);
                        }
                    }
                    lazyVec = std::move(nextLazy);
                    if (hadEagerOverlap && !coveredByLazy) {
                        (void)mmap(base + ovStart, static_cast<size_t>(e.size), PROT_READ | PROT_EXEC,
                            MAP_PRIVATE | MAP_FIXED, ovFd, static_cast<off_t>(e.fileOffset));
                    } else {
                        lazyVec.emplace_back(ovStart, e.size, e.fileOffset, ovFd);
                    }
                } else {
                    lazyVec.emplace_back(ovStart, e.size, e.fileOffset, ovFd);
                }
            }
            std::sort(lazyVec.begin(), lazyVec.end(),
                [](const HmCacheMemory::LazyExecEntry &a, const HmCacheMemory::LazyExecEntry &b) {
                    return a.start < b.start;
                });
            // Merge all accepted overlay ranges into `ranges` in one sorted pass.
            std::sort(accepted.begin(), accepted.end(),
                [](const OverlayEntry &a, const OverlayEntry &b) { return a.cacheOffset < b.cacheOffset; });
            std::vector<Range> updated;
            updated.reserve(ranges.size() + accepted.size() * 2);
            size_t ai = 0;
            auto makeOvRange = [](const OverlayEntry &e) {
                Range r {e.cacheOffset, e.size, 5, nullptr, {}};
                r.pageProtection.assign((e.size + 0x3fff) / 0x4000, 5);
                return r;
            };
            for (auto &existing : ranges) {
                uint64_t curStart = existing.start;
                const uint64_t exEnd = existing.start + existing.size;
                while (ai < accepted.size() && accepted[ai].cacheOffset + accepted[ai].size <= curStart) {
                    updated.push_back(makeOvRange(accepted[ai++]));
                }
                while (ai < accepted.size() && accepted[ai].cacheOffset < exEnd) {
                    const auto &ov = accepted[ai];
                    const uint64_t ovStart = ov.cacheOffset;
                    const uint64_t ovEnd = ov.cacheOffset + ov.size;
                    if (curStart < ovStart) {
                        const uint8_t *leftOrig = existing.original
                            ? (existing.original + (curStart - existing.start)) : nullptr;
                        Range left {curStart, ovStart - curStart, existing.protection, leftOrig, {}};
                        left.pageProtection.assign((left.size + 0x3fff) / 0x4000, left.protection);
                        updated.push_back(std::move(left));
                    }
                    updated.push_back(makeOvRange(ov));
                    ++ai;
                    curStart = std::max(curStart, ovEnd);
                    if (curStart >= exEnd) break;
                }
                if (curStart < exEnd) {
                    if (curStart == existing.start) {
                        updated.push_back(std::move(existing));
                    } else {
                        const uint8_t *rightOrig = existing.original
                            ? (existing.original + (curStart - existing.start)) : nullptr;
                        Range right {curStart, exEnd - curStart, existing.protection, rightOrig, {}};
                        right.pageProtection.assign((right.size + 0x3fff) / 0x4000, right.protection);
                        updated.push_back(std::move(right));
                    }
                }
            }
            while (ai < accepted.size()) {
                updated.push_back(makeOvRange(accepted[ai++]));
            }
            ranges = std::move(updated);
            return;
        }
        for (const auto &e : table->entries) {
            if (e.size == 0 || (e.cacheOffset & 0x3fffU) || (e.size & 0x3fffU) ||
                (e.fileOffset & 0xfffU) || e.cacheOffset >= span || e.size > span - e.cacheOffset) {
                continue;
            }
            if (!allowOverwriteExec && (Contains(ranges, e.cacheOffset, e.size, 5) ||
                    (useSharedText && overlapsAnyExec(e.cacheOffset, e.cacheOffset + e.size)))) continue;
            if (mmap(base + e.cacheOffset, e.size, PROT_READ | PROT_EXEC,
                    MAP_PRIVATE | MAP_FIXED, ovFd, static_cast<off_t>(e.fileOffset)) != MAP_FAILED) {
                const uint64_t ovStart = e.cacheOffset;
                const uint64_t ovEnd = e.cacheOffset + e.size;
                std::vector<Range> updated;
                updated.reserve(ranges.size() + 2);
                bool inserted = false;
                auto makeOvRange = [&]() {
                    Range r {ovStart, e.size, 5, nullptr, {}};
                    r.pageProtection.assign((e.size + 0x3fff) / 0x4000, 5);
                    return r;
                };
                for (auto &existing : ranges) {
                    const uint64_t exStart = existing.start;
                    const uint64_t exEnd = existing.start + existing.size;
                    if (exEnd <= ovStart) {
                        updated.push_back(std::move(existing));
                        continue;
                    }
                    if (exStart >= ovEnd) {
                        if (!inserted) {
                            updated.push_back(makeOvRange());
                            inserted = true;
                        }
                        updated.push_back(std::move(existing));
                        continue;
                    }
                    if (exStart < ovStart) {
                        Range left {exStart, ovStart - exStart, existing.protection, existing.original, {}};
                        left.pageProtection.assign((left.size + 0x3fff) / 0x4000, left.protection);
                        updated.push_back(std::move(left));
                    }
                    if (!inserted) {
                        updated.push_back(makeOvRange());
                        inserted = true;
                    }
                    if (exEnd > ovEnd) {
                        const uint8_t *rightOrig = existing.original
                            ? (existing.original + (ovEnd - exStart)) : nullptr;
                        Range right {ovEnd, exEnd - ovEnd, existing.protection, rightOrig, {}};
                        right.pageProtection.assign((right.size + 0x3fff) / 0x4000, right.protection);
                        updated.push_back(std::move(right));
                    }
                }
                if (!inserted) updated.push_back(makeOvRange());
                ranges = std::move(updated);
            }
        }
    };
    std::string sharedOverlayPath;
    {
        std::lock_guard<std::mutex> lock(gSharedOverlayMutex);
        sharedOverlayPath = gSharedCacheOverlayLibrary;
    }
    if (!sharedOverlayPath.empty()) {
        applyOverlayLibrary(sharedOverlayPath.c_str(), false);
    }
    if (target && target->segments) {
        Dl_info targetInfo {};
        if (dladdr(target->segments, &targetInfo) && targetInfo.dli_fname && targetInfo.dli_fbase) {
            if (sharedOverlayPath.empty() || sharedOverlayPath != targetInfo.dli_fname) {
                const bool isBackboarddTarget =
                    std::strstr(targetInfo.dli_fname, "libhm_sys_backboardd.so") != nullptr;
                const char *forceSw = std::getenv("HM_BACKBOARDD_SW_RENDERER");
                const bool allowBackboarddSwPatch = forceSw && forceSw[0] == '1';
                if (isBackboarddTarget && !sharedOverlayPath.empty() && !allowBackboarddSwPatch) {
                    // `libhm_sys_backboardd.so`'s target overlay contains the legacy
                    // CPU-fallback QuartzCore patches (`AccelServer::renderer -> sw_renderer`
                    // and `CAMetalContextCreate -> return 0`). Skip applying them so
                    // backboardd uses the native Vulkan Metal compositor.
#ifdef __OHOS__
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosCache",
                        "Skipping legacy backboardd sw_renderer target overlay for Metal GPU compositing");
#endif
                } else {
                    applyOverlayLibrary(targetInfo.dli_fname, !sharedOverlayPath.empty());
                }
            }
        }
    }
    for (const auto &relocation : cacheTemplate->relocations) {
        uint64_t storageCompact = 0;
        const auto storage = (useSharedText && resolveSharedTextPrivateOffset(relocation.storage, storageCompact))
            ? (reinterpret_cast<uintptr_t>(image.privateDataBase) + storageCompact)
            : (reinterpret_cast<uintptr_t>(base) + relocation.storage);
        uint64_t targetCompact = 0;
        uint64_t value = (useSharedText && resolveSharedTextPrivateOffset(relocation.target, targetCompact))
            ? (reinterpret_cast<uintptr_t>(image.privateDataBase) + targetCompact)
            : (reinterpret_cast<uintptr_t>(base) + relocation.target);
        if (relocation.flags & 1) {
            const uint64_t modifier = (relocation.flags & 2) ?
                ((storage & 0x0000ffffffffffffULL) | (uint64_t(relocation.diversity) << 48)) :
                relocation.diversity;
            value = hm_guest_sign_pointer(value, modifier, relocation.key);
        } else value |= uint64_t(relocation.high) << 56;
        std::memcpy(reinterpret_cast<void *>(storage), &value, 8);
    }
    image.base = base; image.span = span; image.entry = base + entry; image.rebases = rebases;
#if defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    {
        std::string bootErr;
        const HmResolvedIosBoot *boot = hm_resolve_ios_boot(bootErr);
        if (!boot) {
            image.error = bootErr.empty() ? "bootstrap-unavailable" : bootErr;
            return image;
        }
        image.bootstrapBase = bootstrap;
        image.bootstrapSpan = boot->dyldSpan;
        if (bootstrapRanges.empty()) {
            for (const auto &s : boot->dyldSegments) {
                Range r {s.offset, s.size, s.protection, {}, {}};
                r.pageProtection.assign((r.size + 0x3fff) / 0x4000, r.protection);
                bootstrapRanges.push_back(std::move(r));
            }
        }
        for (auto &r : bootstrapRanges) if (r.protection & 2) {
            if (mprotect(image.bootstrapBase + r.start, r.size, r.protection)) {
                image.error = "bootstrap-data-reset-protection-failed"; return image;
            }
            std::fill(r.pageProtection.begin(), r.pageProtection.end(), r.protection);
        }
        if (hm_reset_bootstrap_data(boot->dyldOriginal, boot->dyldOriginalSize, image.bootstrapBase, image.bootstrapSpan)) {
            image.error = "bootstrap-data-reset-failed"; return image;
        }
        uint64_t bootEntry = 0;
        if (hm_validate_aot_image(boot->dyldOriginal, boot->dyldOriginalSize, image.bootstrapBase,
            image.bootstrapSpan, &bootEntry) || bootEntry != boot->dyldEntryOffset) {
            image.error = "bootstrap-aot-byte-validation-failed"; return image;
        }
        // The standalone Apple dyld, rather than our cache relocator, performs
        // its own bootstrap chained fixups before initializing libc/process info.
        image.entry = image.bootstrapBase + boot->dyldEntryOffset;
    }
#endif
#else
    image.error = "ios-cache-not-packaged";
#endif
    return image;
}

HmCacheImage hm_prepare_cache_image()
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    legacyMemory.reset();
    uint8_t *bootstrap = nullptr;
#if defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    {
        std::string bootErr;
        if (const HmResolvedIosBoot *boot = hm_resolve_ios_boot(bootErr)) {
            bootstrap = const_cast<uint8_t *>(boot->dyldImage);
        }
    }
#endif
    const HmTargetDescriptor *target=nullptr;
#ifdef HM_HAS_AOT_TARGET
    target=hm_target_descriptor();
#endif
#if defined(__ANDROID__)
    HmAndroidIosCacheSymbols syms {};
    std::string resolveErr;
    uint8_t *cacheBase = hm_android_resolve_ios_cache(syms, resolveErr)
        ? const_cast<uint8_t *>(syms.base) : nullptr;
    auto image = PrepareCacheView(cacheBase, bootstrap, target, nullptr, true);
#else
    HmResolvedIosCache iosCache {};
    std::string resolveErr;
    uint8_t *cacheBase = hm_resolve_ios_cache(iosCache, resolveErr)
        ? const_cast<uint8_t *>(iosCache.base) : nullptr;
    auto image = PrepareCacheView(cacheBase, bootstrap, target, nullptr, true);
#endif
    legacyMemory = image.memory;
    return image;
#else
    return PrepareCacheView(nullptr, nullptr, nullptr, nullptr, true);
#endif
}
HmCacheImage hm_prepare_cache_view(uint8_t *cacheBase, uint8_t *bootstrapBase, const HmTargetDescriptor *target,
    const HmObjcAotMapping *objc, const HmLazyExecSegment *lazyExec, size_t lazyExecCount)
{
    return PrepareCacheView(cacheBase, bootstrapBase, target, objc, false, lazyExec, lazyExecCount);
}

bool hm_try_load_shared_text_layout(const char *sysroot, HmSharedTextLayout &out)
{
    out = {};
    if (const char *envPath = std::getenv("HM_SHARED_TEXT_PACKAGE_JSON"); envPath && envPath[0]) {
        if (hm_load_shared_text_layout_json(envPath, out)) return true;
    }
    if (sysroot && sysroot[0]) {
        const std::string direct = std::string(sysroot) + "/package.json";
        if (hm_load_shared_text_layout_json(direct, out)) return true;
    }
    const char *envCacheMod = std::getenv("HM_IOSCACHE_MODULE");
    if (envCacheMod && envCacheMod[0] && std::string(envCacheMod) != "ioscache") {
        const std::string modPkg = std::string("/data/storage/el2/base/files/sysroot-") + envCacheMod + "/package.json";
        if (hm_load_shared_text_layout_json(modPkg, out)) return true;
    }
    return hm_load_shared_text_layout_json("/data/storage/el2/base/files/sysroot/package.json", out);
}

HmCacheImage hm_prepare_shared_text_cache_view(uint8_t *sharedTextBase,
    const HmSharedTextDataSlot &privateDataSlot,
    const HmSharedTextLayout &layout,
    uint8_t *bootstrapBase,
    const HmTargetDescriptor *target,
    const HmObjcAotMapping *objc,
    const HmLazyExecSegment *lazyExec,
    size_t lazyExecCount)
{
    return PrepareCacheView(sharedTextBase, bootstrapBase, target, objc, false,
        lazyExec, lazyExecCount, &privateDataSlot, &layout);
}

void hm_cache_set_data_cluster_pages(HmCacheImage &image, uint64_t pages)
{
    if (image.memory && image.memory->dataPager) {
        image.memory->dataPager->SetClusterPages(pages);
    }
}

void hm_cache_set_data_ephemeral_anon(HmCacheImage &image, bool ephemeral)
{
    if (image.memory && image.memory->dataPager) {
        image.memory->dataPager->SetEphemeralAnon(ephemeral);
    }
}

void hm_cache_set_data_foreground(HmCacheImage &image, bool foreground)
{
    if (image.memory && image.memory->dataPager) {
        image.memory->dataPager->SetForeground(foreground);
    }
}

void hm_cache_set_record_hot_clusters(HmCacheImage &image, bool record)
{
    if (image.memory && image.memory->dataPager) {
        image.memory->dataPager->SetRecordHotClusters(record);
    }
}

bool hm_cache_adopt_prewarmed_pager(HmCacheImage &image, std::unique_ptr<HmDataPager> pager)
{
    if (!image.memory || !pager || !pager->IsAttached()) return false;
    image.memory->dataPager = std::move(pager);
    return true;
}

std::unique_ptr<HmDataPager> hm_build_prewarmed_pager(
    uint8_t *cacheBase, const std::string &sysroot, bool fullSimulatorRoot,
    size_t maxClusters, size_t &outWarmedClusters)
{
    outWarmedClusters = 0;
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    if (!cacheBase || sysroot.empty()) return nullptr;
    std::string tmplErr;
    const auto cacheTemplate = ReadCacheTemplate(tmplErr);
    if (!cacheTemplate) return nullptr;
    const uint64_t span = cacheTemplate->span;
    std::string path = sysroot + "/cache-data.pack";
    if (fullSimulatorRoot) {
        std::string resolved;
        if (hm_sim_resolve_host_path(sysroot.c_str(), "/cache-data.pack", resolved)) {
            path = std::move(resolved);
        }
        struct stat st {};
        if (stat(path.c_str(), &st) != 0) {
            const char *envCacheMod = std::getenv("HM_IOSCACHE_MODULE");
            if (envCacheMod && envCacheMod[0] && std::string(envCacheMod) != "ioscache") {
                const std::string vmPack =
                    std::string("/data/storage/el2/base/files/sysroot-") + envCacheMod + "/cache-data.pack";
                if (stat(vmPack.c_str(), &st) == 0) {
                    path = vmPack;
                }
            } else if (sysroot.find("/vms/") != std::string::npos) {
                const size_t slash = sysroot.rfind('/');
                if (slash != std::string::npos) {
                    const std::string vmPack = sysroot.substr(0, slash) + "/sysroot/cache-data.pack";
                    if (stat(vmPack.c_str(), &st) == 0) {
                        path = vmPack;
                    }
                }
            } else {
                const std::string fallback = "/data/storage/el2/base/files/sysroot/cache-data.pack";
                if (stat(fallback.c_str(), &st) == 0) {
                    path = fallback;
                }
            }
        }
    }
    const char *error = "";
    auto index = HmDataPager::OpenIndex(path.c_str(), cacheBase, span,
        cacheBase + 88, Quad(cacheBase + 224), error);
    if (!index) return nullptr;
    auto pager = std::make_unique<HmDataPager>();
    pager->SetClusterPages(8);
    pager->SetEphemeralAnon(false);
    pager->SetForeground(true);
    if (!pager->Attach(std::move(index), cacheBase, span, hm_guest_sign_pointer)) {
        return nullptr;
    }
    for (const auto &range : cacheTemplate->ranges) {
        pager->MarkLoaded(range.start, range.size, range.protection);
    }
    if (!pager->ReserveUnloaded(/*legacy=*/false)) {
        return nullptr;
    }
    auto hot = HmDataPager::SnapshotHotClusters(maxClusters);
    if (!hot.empty()) {
        outWarmedClusters = pager->PrewarmClusters(hot);
    }
    return pager;
#else
    (void)cacheBase; (void)sysroot; (void)fullSimulatorRoot; (void)maxClusters;
    return nullptr;
#endif
}

std::string hm_prepare_cache_data(HmCacheImage &image)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    if (!image.memory || !image.memory->dataPager || !image.base || !image.sysroot) return "cache-data-context-missing";
    auto &dataPager = *image.memory->dataPager;
    if (dataPager.IsAttached()) {
        for (const auto &le : image.memory->lazyExec) {
            dataPager.MarkLoaded(le.start, le.size, 5);
            dataPager.RegisterExecRange(reinterpret_cast<uint64_t>(image.base) + le.start, le.size);
        }
        return {};
    }
    auto &ranges = image.memory->ranges;
    std::string path = std::string(image.sysroot) + "/cache-data.pack";
    if (image.fullSimulatorRoot) {
        std::string resolved;
        if (hm_sim_resolve_host_path(image.sysroot, "/cache-data.pack", resolved)) {
            path = std::move(resolved);
        }
        struct stat st {};
        if (stat(path.c_str(), &st) != 0) {
            const std::string rootStr(image.sysroot);
            const char *envCacheMod = std::getenv("HM_IOSCACHE_MODULE");
            if (envCacheMod && envCacheMod[0] && std::string(envCacheMod) != "ioscache") {
                const std::string vmPack =
                    std::string("/data/storage/el2/base/files/sysroot-") + envCacheMod + "/cache-data.pack";
                if (stat(vmPack.c_str(), &st) == 0) {
                    path = vmPack;
                }
            } else if (rootStr.find("/vms/") != std::string::npos) {
                const size_t slash = rootStr.rfind('/');
                if (slash != std::string::npos) {
                    const std::string vmPack = rootStr.substr(0, slash) + "/sysroot/cache-data.pack";
                    if (stat(vmPack.c_str(), &st) == 0) {
                        path = vmPack;
                    }
                }
            } else {
                const std::string fallback = "/data/storage/el2/base/files/sysroot/cache-data.pack";
                if (stat(fallback.c_str(), &st) == 0) {
                    path = fallback;
                }
            }
        }
    }
    const char *error = "";
    auto index = HmDataPager::OpenIndex(path.c_str(), image.base, image.span,
        image.base + 88, Quad(image.base + 224), error);
    if (!index || !dataPager.Attach(std::move(index), image.base, image.span, hm_guest_sign_pointer)) {
        const char *detail = dataPager.Error();
        if (error[0]) return error;
        return !image.dataPackRequired && std::strcmp(detail, "cache-data-not-staged") == 0 ? "" : detail;
    }
    if (image.sharedTextMode && image.privateDataBase && image.privateDataSize > 0 &&
        image.memory->sharedTextLayout && image.memory->sharedTextLayout->enabled) {
        HmSharedTextDomainConfig cfg {};
        cfg.sharedTextBase = image.base;
        cfg.privateDataBase = image.privateDataBase;
        cfg.privateDataSize = image.privateDataSize;
        cfg.nominalDataOffset = image.nominalDataOffset;
        cfg.privateDataRanges = image.memory->sharedTextLayout->privateDataRanges;
        cfg.shareableDataConstRanges = image.memory->sharedTextLayout->shareableDataConstRanges;
        if (!dataPager.ConfigureSharedText(cfg)) {
            return "cache-data-shared-text-config-failed";
        }
    }
    for (const auto &range : ranges)
        dataPager.MarkLoaded(range.start, range.size, range.protection);
    for (const auto &le : image.memory->lazyExec) {
        dataPager.MarkLoaded(le.start, le.size, 5);
        dataPager.RegisterExecRange(reinterpret_cast<uint64_t>(image.base) + le.start, le.size);
    }
    if (!dataPager.ReserveUnloaded(image.memory->legacy)) {
        return dataPager.Error()[0] ? dataPager.Error() : "cache-data-reserve-failed";
    }
#endif
    return {};
}

bool hm_cache_exec_fault(const HmCacheImage *image, uint64_t address)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    return image && image->memory && image->base &&
        image->memory->FaultLazyExec(image->base, image->span, address);
#else
    (void)image;
    (void)address;
    return false;
#endif
}

bool hm_cache_is_exec_addr(const HmCacheImage *image, uint64_t address)
{
    if (!image || !image->memory || !image->base) return false;
    const uint64_t baseAddr = reinterpret_cast<uintptr_t>(image->base);
    if (address < baseAddr || address + 4 > baseAddr + image->span) return false;
    if (image->memory->ContainsLazyExec(image->base, image->span, address, 4)) return true;
    const uint64_t off = address - baseAddr;
    for (const auto &r : image->memory->ranges) {
        if ((r.protection & 4u) != 0 && off >= r.start && off + 4 <= r.start + r.size) {
            return true;
        }
    }
    return false;
}

bool hm_cache_try_redirect_shared_text_shifted_pc(const HmCacheImage *image, uint64_t faultAddr, uint64_t &outTargetPc, const uint64_t *hintPtrs, size_t hintCount)
{
    if (!image || !image->base || !image->privateDataBase ||
        !image->memory || !image->memory->sharedTextLayout) {
        return false;
    }
    return hm_try_redirect_shared_text_shifted_pc(
        faultAddr,
        reinterpret_cast<uintptr_t>(image->base),
        image->span,
        reinterpret_cast<uintptr_t>(image->privateDataBase),
        image->nominalDataOffset,
        *image->memory->sharedTextLayout,
        [image](uint64_t cand) {
            return hm_cache_is_exec_addr(image, cand);
        },
        outTargetPc,
        hintPtrs,
        hintCount);
}

bool hm_cache_data_fault(const HmCacheImage *image, uint64_t address)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    if (image && image->memory && image->memory->dataPager && image->memory->dataPager->Fault(address)) {
        return true;
    }
#if defined(__ANDROID__)
    if (hm_android_fault_wx_cache(address)) {
        return true;
    }
#endif
    return false;
#else
    return false;
#endif
}

bool hm_cache_translate_shared_text_private_addr(const HmCacheImage *image, uint64_t nominalAddr, uint64_t &compactAddr)
{
    compactAddr = 0;
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    if (!image || !image->sharedTextMode || !image->base || !image->privateDataBase ||
        image->privateDataSize == 0 || !image->memory || !image->memory->sharedTextLayout) {
        return false;
    }
    const uintptr_t base = reinterpret_cast<uintptr_t>(image->base);
    if (nominalAddr < base || nominalAddr - base >= image->span) {
        return false;
    }
    const uint64_t cacheOff = nominalAddr - base;
    const auto &ranges = image->memory->sharedTextLayout->privateDataRanges;
    if (ranges.empty()) return false;
    auto it = std::upper_bound(ranges.begin(), ranges.end(), cacheOff,
        [](uint64_t value, const HmSharedTextRange &r) { return value < r.start; });
    if (it == ranges.begin()) return false;
    --it;
    if (cacheOff < it->start || cacheOff >= it->end) return false;
    uint64_t compactOff = 0;
    if (it->hasCompactOffset) {
        compactOff = it->compactOffset + (cacheOff - it->start);
    } else if (cacheOff >= image->nominalDataOffset) {
        compactOff = cacheOff - image->nominalDataOffset;
    } else {
        compactOff = cacheOff - it->start;
    }
    if (compactOff >= image->privateDataSize) return false;
    compactAddr = reinterpret_cast<uintptr_t>(image->privateDataBase) + compactOff;
    return true;
#else
    (void)image;
    (void)nominalAddr;
    return false;
#endif
}

extern "C" uint64_t hm_shared_text_translate_ptr(uint64_t nominalAddr, const HmCacheImage *cache) noexcept
{
    uint64_t compactAddr = nominalAddr;
    if (cache && hm_cache_translate_shared_text_private_addr(cache, nominalAddr, compactAddr)) {
        return compactAddr;
    }
    return nominalAddr;
}

extern "C" uint64_t hm_shared_text_compact_to_nominal_ptr(uint64_t compactAddr, const HmCacheImage *cache) noexcept
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    if (!cache || !cache->sharedTextMode || !cache->base || !cache->privateDataBase ||
        !cache->privateDataSize || !cache->memory || !cache->memory->sharedTextLayout) {
        return compactAddr;
    }
    const uint64_t privBase = reinterpret_cast<uintptr_t>(cache->privateDataBase);
    if (compactAddr < privBase || compactAddr - privBase >= cache->privateDataSize) {
        return compactAddr;
    }
    const uint64_t compactOff = compactAddr - privBase;
    const auto &ranges = cache->memory->sharedTextLayout->privateDataRanges;
    for (const auto &pr : ranges) {
        const uint64_t span = pr.end > pr.start ? (pr.end - pr.start) : 0;
        if (!span) continue;
        const uint64_t prCompact = pr.hasCompactOffset
            ? pr.compactOffset
            : (pr.start >= cache->nominalDataOffset ? (pr.start - cache->nominalDataOffset) : 0);
        if (compactOff >= prCompact && compactOff - prCompact < span) {
            return reinterpret_cast<uintptr_t>(cache->base) + pr.start + (compactOff - prCompact);
        }
    }
    return compactAddr;
#else
    (void)cache;
    return compactAddr;
#endif
}

uint64_t hm_cache_data_pages(const HmCacheImage *image)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    auto *memory = image ? image->memory.get() : legacyMemory.get();
    return (memory && memory->dataPager) ? memory->dataPager->Pages() : 0;
#else
    return 0;
#endif
}

const char *hm_cache_data_error(const HmCacheImage *image)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    auto *memory = image ? image->memory.get() : legacyMemory.get();
    return (memory && memory->dataPager) ? memory->dataPager->Error() : "";
#else
    return "";
#endif
}

bool hm_bootstrap_rebase_witness(const HmCacheImage &image)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE) && (defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT))
    std::string bootErr;
    const HmResolvedIosBoot *boot = hm_resolve_ios_boot(bootErr);
    if (!boot || !image.bootstrapBase) return false;
    const auto address = reinterpret_cast<uintptr_t>(image.bootstrapBase) + boot->dyldWitnessLocation;
    const auto view = FindMapping(&image, address, 8);
    if (!view.pages || !(view.pages[view.offset / 0x4000] & 1)) return false;
    return Quad(reinterpret_cast<const uint8_t *>(address)) ==
        reinterpret_cast<uintptr_t>(image.bootstrapBase) + boot->dyldWitnessTarget;
#else
    return false;
#endif
}

std::string hm_prepare_cache_dynamic_data(HmCacheImage &image)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    if (!image.memory) return "cache-memory-context-missing";
    auto &ranges = image.memory->ranges;
    // Apple SharedCacheRuntime creates this kernel-owned page separately from
    // the cache files. Match the v4 layout used by this bootstrap dyld, with
    // real backing-file IDs and no processor-specific function variants enabled.
    if (!image.base || !image.sysroot || !Contains(ranges, 0, 512, 1)) return "cache-dynamic-header-missing";
    const auto offset = Quad(image.base + 496), size = Quad(image.base + 504);
    if (size != 0x4000 || offset % 0x4000 || offset > image.span || size > image.span - offset)
        return "cache-dynamic-layout-invalid";
    for (const auto &r : ranges) if (offset < r.start + r.size && r.start < offset + size && r.start != offset)
        return "cache-dynamic-overlaps-file-pages";
    struct stat info {};
    std::string physicalPath = std::string(image.sysroot) + cachePath;
    std::string resolvedHostPath;
    if (hm_sim_resolve_host_path(image.sysroot, cachePath, resolvedHostPath)) {
        physicalPath = std::move(resolvedHostPath);
    }
    if (lstat(physicalPath.c_str(), &info) || !S_ISREG(info.st_mode)) {
        const std::string packFallback = std::string(image.sysroot) + "/cache-data.pack";
        if (lstat(packFallback.c_str(), &info) || !S_ISREG(info.st_mode)) {
            return "cache-backing-file-missing";
        }
    }
    image.cacheFileDevice = static_cast<uint32_t>(info.st_dev);
    image.cacheFileInode = info.st_ino;
    if (!image.cacheFileDevice || !static_cast<uint32_t>(image.cacheFileInode)) return "cache-file-id-unrepresentable";
    auto *page = static_cast<uint8_t *>(mmap(image.base + offset, size, PROT_READ | PROT_WRITE,
        MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    if (page == MAP_FAILED) return "cache-dynamic-map-failed";
    std::memcpy(page, "dyld_data    v4", 15);
    std::memcpy(page + 16, &image.cacheFileDevice, 8);
    std::memcpy(page + 24, &image.cacheFileInode, 8);
    const uint32_t pathOffset = 112, pathSize = sizeof(cachePath);
    std::memcpy(page + 36, &pathOffset, 4);
    std::memcpy(page + 92, &pathSize, 4);
    std::memcpy(page + pathOffset, cachePath, pathSize);
    // Roots bitmaps remain invalid until a real overlay scan is implemented.
    if (mprotect(page, size, PROT_READ)) return "cache-dynamic-protect-failed";
    const auto existing = std::find_if(ranges.begin(), ranges.end(), [offset](const Range &r) { return r.start == offset; });
    if (existing == ranges.end()) {
        const auto position = std::lower_bound(ranges.begin(), ranges.end(), offset,
            [](const Range &range, uint64_t value) { return range.start < value; });
        ranges.insert(position, {offset, size, 1, {}, {1}});
    }
    return {};
#else
    return "ios-cache-not-packaged";
#endif
}

extern "C" uint32_t hm_guest_resolve_file_id(const void *context, uint64_t device,
    uint64_t inode, uint8_t *path, size_t *size)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    const auto *image = static_cast<const HmCacheImage *>(context);
    if (!image || !path || !size) return 14;
    if (device != image->cacheFileDevice || inode != image->cacheFileInode) return 2;
    if (*size < sizeof(cachePath)) return 34;
    std::memcpy(path, cachePath, sizeof(cachePath));
    *size = sizeof(cachePath);
    return 0;
#else
    return 78;
#endif
}

extern "C" uint32_t hm_cache_vm_protect(const void *context, uint64_t address,
    uint64_t size, uint32_t setMaximum, uint32_t protection)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    const auto *cache = static_cast<const HmCacheImage *>(context);
    if (!cache || !cache->memory || !cache->memory->dataPager) return 46;
    auto &dataPager = *cache->memory->dataPager;
    if (protection & ~0x17U || (protection & 6) == 6) return 4;
    if (!size) return 0;
    if (address > UINT64_MAX - size) return 4;
    const uint64_t rawEnd = address + size;
    if (rawEnd > UINT64_MAX - 0x3fffULL) return 4;
    // Match XNU mach_vm_protect / vm_map_protect: truncate start down and round
    // end up to the 16 KiB Darwin page boundary (e.g. CoreGraphics copy_read_only).
    address &= ~0x3fffULL;
    size = ((rawEnd + 0x3fffULL) & ~0x3fffULL) - address;
    const auto aot = hm_objc_aot_protect(cache, address, size, protection & 7);
    if (aot >= 0) return static_cast<uint32_t>(aot);
    // When setMaximum != 0 (e.g. WTF::permanentlyFreezePages freezing config
    // pages to VM_PROT_READ), enforce subset-of-maximum and clamp current
    // protection to the new upper bound per XNU vm_map_protect semantics.
    if (dataPager.Contains(address, size)) return dataPager.Protect(address, size, protection & 7);
    const auto view = FindMapping(cache, address, size);
    if (!view.pages) {
        const uint32_t targetProt = protection & 7;
        if (!setMaximum && (targetProt & 4) == 0 && address <= UINT64_MAX - size) {
            std::lock_guard<std::mutex> anonLock(cache->memory->anonMutex);
            auto &anonymousRegions = cache->memory->anonymousRegions;
            auto &anonymousPerms = cache->memory->anonymousPermissions;
            const size_t hi = std::min<size_t>(
                cache->memory->anonymousHighWater.load(std::memory_order_acquire),
                anonymousRegions.size());
            const uint64_t end = address + size;
            uint64_t cursor = address;
            while (cursor < end) {
                bool advanced = false;
                for (size_t idx = 0; idx < hi; ++idx) {
                    const auto &r = anonymousRegions[idx];
                    auto *ptr = r.base.load(std::memory_order_acquire);
                    if (!ptr) continue;
                    const auto base = reinterpret_cast<uintptr_t>(ptr);
                    if (cursor >= base && cursor < base + r.size) {
                        cursor = std::min<uint64_t>(end, base + r.size);
                        advanced = true;
                        break;
                    }
                }
                if (!advanced) break;
            }
            if (cursor == end) {
                if (mprotect(reinterpret_cast<void *>(address), size, targetProt)) return 2;
                for (size_t idx = 0; idx < hi; ++idx) {
                    auto &r = anonymousRegions[idx];
                    auto *ptr = r.base.load(std::memory_order_acquire);
                    if (!ptr) continue;
                    const auto base = reinterpret_cast<uintptr_t>(ptr);
                    const uint64_t rEnd = base + r.size;
                    const uint64_t ovStart = std::max<uint64_t>(address, base);
                    const uint64_t ovEnd = std::min<uint64_t>(end, rEnd);
                    if (ovStart < ovEnd) {
                        const size_t first = (ovStart - base) / 0x4000;
                        const size_t count = (ovEnd - ovStart) / 0x4000;
                        auto &pb = anonymousPerms[idx];
                        uint8_t *perms = pb.ptr.load(std::memory_order_acquire);
                        if (perms && first + count <= pb.capacity) {
                            std::fill_n(perms + first, count, targetProt);
                        }
                    }
                }
                return 0;
            }
        }
        return 1; // KERN_INVALID_ADDRESS
    }
    if ((view.protection & (protection & 7)) != (protection & 7)) return 2;
    if (!cache->memory->EnsureLazyExecRange(cache->base, cache->span, address, size)) return 2;
    // VM_PROT_COPY asks for a private copy; ELF data mappings already use COW.
    const uint32_t targetProt = protection & 7;
    if (setMaximum) {
        const size_t first = view.offset / 0x4000;
        for (size_t i = 0; i < size / 0x4000; ++i) {
            const uint32_t clamped = view.pages[first + i] & targetProt;
            if (clamped != view.pages[first + i]) {
                if (mprotect(reinterpret_cast<void *>(address + i * 0x4000), 0x4000, clamped)) return 2;
                view.pages[first + i] = clamped;
            }
        }
        return 0;
    }
    if (mprotect(reinterpret_cast<void *>(address), size, targetProt)) return 2;
    const size_t first = view.offset / 0x4000;
    for (size_t i = first; i < first + size / 0x4000; ++i) view.pages[i] = targetProt;
    return 0;
#else
    return 46;
#endif
}

extern "C" uint32_t hm_guest_getentropy(const void *context, uint64_t address, uint64_t size)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    const auto *cache = static_cast<const HmCacheImage *>(context);
    if (size > 256) return 5; // Darwin EIO
    if (!size) return 0;
    if (!cache) return 14; // Darwin EFAULT
    if (!CanAccess(cache, address, size, 2)) return 14;
    if (getentropy(reinterpret_cast<void *>(address), size)) {
        const int err = errno;
        if (err == EFAULT) return 14;
        const int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
        if (fd >= 0) {
            size_t done = 0;
            auto *dst = reinterpret_cast<uint8_t *>(address);
            while (done < size) {
                const ssize_t n = read(fd, dst + done, size - done);
                if (n <= 0) break;
                done += static_cast<size_t>(n);
            }
            close(fd);
            if (done == size) return 0;
        }
        return 5;
    }
    return 0;
#else
    return 78;
#endif
}

extern "C" uint32_t hm_guest_copy_out(const void *context, uint64_t address, const uint8_t *bytes, size_t size)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    if (!CanAccess(static_cast<const HmCacheImage *>(context), address, size, 2)) return 14;
    if (size) std::memcpy(reinterpret_cast<void *>(address), bytes, size);
    return 0;
#else
    return 78;
#endif
}

namespace {
thread_local uint32_t gInSignalDepth = 0;
}

extern "C" void hm_set_in_signal_handler(bool enter)
{
    if (enter) {
        ++gInSignalDepth;
    } else if (gInSignalDepth > 0) {
        --gInSignalDepth;
    }
}

extern "C" uint32_t hm_guest_copy_in(const void *context, uint64_t address, uint8_t *bytes, size_t size)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    if (!CanAccess(static_cast<const HmCacheImage *>(context), address, size, 1)) return 14;
    if (!size) return 0;
    if (gInSignalDepth > 0) {
#if defined(__linux__)
        struct iovec local { bytes, size };
        struct iovec remote { reinterpret_cast<void *>(address), size };
        const ssize_t n = process_vm_readv(getpid(), &local, 1, &remote, 1, 0);
        return (n == static_cast<ssize_t>(size)) ? 0 : 14;
#endif
    }
    std::memcpy(bytes, reinterpret_cast<const void *>(address), size);
    return 0;
#else
    return 78;
#endif
}

extern "C" bool hm_guest_range_writable(const void *context, uint64_t address, uint64_t size)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    const auto *cache = static_cast<const HmCacheImage *>(context);
    if (!cache || !cache->memory) return false;
    if (!size) return true;
    return CanAccess(cache, address, size, 2);
#else
    (void)context;
    (void)address;
    (void)size;
    return false;
#endif
}

#if defined(__aarch64__)
extern "C" void hm_fast_svc_entry();
#endif

std::string hm_prepare_commpage()
{
#if defined(__aarch64__)
    // XNU arm/cpu_capabilities.h defines a mutable and a read-only commpage.
    // Keep optional CPU/time fast paths disabled until their host counterparts
    // are implemented; Darwin's own fallback calls then reach our trap boundary.
    static std::mutex commpageMutex;
    std::lock_guard<std::mutex> lock(commpageMutex);
    static bool ready = false;
    if (ready) return {};
    constexpr uintptr_t addresses[] = {0xfffffc000ULL, 0xfffff4000ULL};
    std::vector<void *> allocations;
    for (auto address : addresses) {
        auto *requested = reinterpret_cast<void *>(address);
        auto *page = static_cast<uint8_t *>(mmap(requested, 0x4000, PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
        if (page == MAP_FAILED || page != requested) {
            if (page != MAP_FAILED) munmap(page, 0x4000);
            for (auto *allocation : allocations) munmap(allocation, 0x4000);
            return "darwin-commpage-address-unavailable";
        }
        allocations.push_back(page);
        std::memcpy(page, "commpage 64-bit", 14);
        uint16_t version = 3; std::memcpy(page + 0x1e, &version, 2);
        // Emulate Darwin's 16 KiB guest VM granule, independently of host pages.
        page[0x24] = page[0x25] = page[0x37] = 14;
        const uint16_t cacheLine = 64;
        std::memcpy(page + 0x26, &cacheLine, 2);
        const auto cpus = static_cast<uint8_t>(std::min<long>(255, std::max<long>(1, sysconf(_SC_NPROCESSORS_ONLN))));
        // Populate _COMM_PAGE_CPU_CAPABILITIES64 (0x010) and _COMM_PAGE_CPU_CAPABILITIES (0x020).
        // Critical: bit 5 (0x20 = kCache64) is read by Accelerate/vImageBuffer_Init to compute
        // cache-line-aligned rowBytes; leaving 0x020 as 0 causes rowBytes=0 -> mmap(0) -> -21771!
        uint64_t caps = 0x20ULL /*kCache64*/ | 0x80ULL /*FastTLS*/ | 0x100ULL /*AdvSIMD*/
            | 0x400ULL /*Vfp*/ | 0x800ULL /*UCNormalMemory*/ | 0x1000ULL /*Event*/ | 0x2000ULL /*FMA*/;
        caps |= static_cast<uint64_t>(cpus) << 16;
        if (cpus == 1) caps |= 0x8000ULL;
        const uint32_t caps32 = static_cast<uint32_t>(caps);
        std::memcpy(page + 0x10, &caps, 8);
        std::memcpy(page + 0x20, &caps32, 4);
        page[0x22] = page[0x34] = page[0x35] = page[0x36] = cpus;
        page[0x2f] = 1; // clusters
        const uint64_t memSize = 6ULL * 1024ULL * 1024ULL * 1024ULL;
        std::memcpy(page + 0x38, &memSize, 8);
        const uint32_t cpuFamily = 0xda33d83du; // CPUFAMILY_ARM_BLIZZARD_AVALANCHE (A15)
        std::memcpy(page + 0x80, &cpuFamily, 4);
        // Populate _COMM_PAGE_BOOTTIME_USEC (0x0A0) so mach_boottime_usec() and
        // CoreTime/timed/Foundation wall-to-monotonic conversions do not read 0 (1970).
        timespec realNow {};
        timespec monoNow {};
        if (clock_gettime(CLOCK_REALTIME, &realNow) == 0 &&
            clock_gettime(CLOCK_MONOTONIC, &monoNow) == 0) {
            const uint64_t realUs = static_cast<uint64_t>(realNow.tv_sec) * 1000000ULL +
                                    static_cast<uint64_t>(realNow.tv_nsec) / 1000ULL;
            const uint64_t monoUs = static_cast<uint64_t>(monoNow.tv_sec) * 1000000ULL +
                                    static_cast<uint64_t>(monoNow.tv_nsec) / 1000ULL;
            const uint64_t bootUs = realUs > monoUs ? (realUs - monoUs) : 0ULL;
            std::memcpy(page + 0xA0, &bootUs, 8);
        }
        // Populate fixed commpage slot 0x0000_000F_FFFF_CFF0 (offset 0xFF0) with
        // &hm_fast_svc_entry so AOT-rewritten `svc #0x80` trampolines in
        // libhm_ioscache.so can jump directly into userspace without SIGTRAP.
        const uint64_t fastSvcEntry = reinterpret_cast<uintptr_t>(&hm_fast_svc_entry);
        std::memcpy(page + 0xFF0, &fastSvcEntry, 8);
    }
    for (auto *page : allocations) if (mprotect(page, 0x4000, PROT_READ)) {
        for (auto *allocation : allocations) munmap(allocation, 0x4000);
        return "darwin-commpage-protection-failed";
    }
    ready = true;
#endif
    return {};
}

extern "C" uint32_t hm_guest_clock(const void *, uint32_t mode, uint64_t *value)
{
    if (!value || mode > 2) return 4;
    // Keep mach_continuous_time (mode 1) identical to mach_absolute_time (mode 0,
    // CLOCK_MONOTONIC), matching commpage _COMM_PAGE_CONT_TIMEBASE == 0 and
    // EVFILT_TIMER / mk_timer / ulock deadline comparisons (all use mode 0).
    // Using CLOCK_BOOTTIME on a phone that has slept puts mach_continuous_time
    // hours ahead of CLOCK_MONOTONIC and makes Swift ContinuousClock timers hang.
    clockid_t clock = (mode == 2) ? CLOCK_REALTIME : CLOCK_MONOTONIC;
    timespec now {};
    if (clock_gettime(clock, &now)) return 5;
    // Internal host clock is nanoseconds; Darwin ABI traps convert to/from
    // Apple A15 24 MHz Mach ticks (125/3 ns/tick).
    *value = uint64_t(now.tv_sec) * 1000000000ULL + now.tv_nsec;
    return 0;
}

namespace {
constexpr uintptr_t kDarwinPageZeroEnd = 0x100000000ULL;

void *MmapAbovePageZero(uint64_t preferredHint, size_t length, int prot, int flags) noexcept {
    if (preferredHint != 0 && preferredHint < kDarwinPageZeroEnd) {
        preferredHint = 0;
    }
    void *raw = mmap(reinterpret_cast<void *>(preferredHint), length, prot, flags, -1, 0);
    if (raw == MAP_FAILED || reinterpret_cast<uintptr_t>(raw) >= kDarwinPageZeroEnd) {
        return raw;
    }
    static constexpr uintptr_t kHints[] = {
        0x6000000000ULL, 0x5000000000ULL, 0x4000000000ULL, 0x3000000000ULL,
        0x2000000000ULL, 0x1000000000ULL, 0x0400000000ULL, 0x0200000000ULL,
        0,
    };
    void *lowHolds[16] {};
    size_t holdCount = 0;
    lowHolds[holdCount++] = raw;
    void *result = MAP_FAILED;
    for (size_t attempt = 0; attempt < 16; ++attempt) {
        const uintptr_t hint = kHints[attempt % std::size(kHints)];
        void *candidate = mmap(reinterpret_cast<void *>(hint), length, prot, flags, -1, 0);
        if (candidate == MAP_FAILED) {
            break;
        }
        if (reinterpret_cast<uintptr_t>(candidate) >= kDarwinPageZeroEnd) {
            result = candidate;
            break;
        }
        if (holdCount < std::size(lowHolds)) {
            lowHolds[holdCount++] = candidate;
        } else {
            munmap(candidate, length);
            break;
        }
    }
    for (size_t i = 0; i < holdCount; ++i) {
        munmap(lowHolds[i], length);
    }
    return result;
}
} // namespace

extern "C" uint32_t hm_guest_vm_map(const void *context, uint64_t *addressPointer,
    uint64_t size, uint64_t mask, uint32_t flags, uint32_t protection)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    const auto *cache = static_cast<const HmCacheImage *>(context);
    if (!cache || !cache->memory || !addressPointer) return 4;
    auto &anonymousRegions = cache->memory->anonymousRegions;
    auto &anonymousPerms = cache->memory->anonymousPermissions;
    auto bumpHighWater = [&](size_t slotIdx) {
        size_t cur = cache->memory->anonymousHighWater.load(std::memory_order_relaxed);
        while (slotIdx + 1 > cur &&
               !cache->memory->anonymousHighWater.compare_exchange_weak(
                   cur, slotIdx + 1, std::memory_order_release, std::memory_order_relaxed)) {}
    };
    if (protection & ~3U) return 2; // Executable pages must come from signed AOT mappings.
    if (!size || size > (1ULL << 30) || mask > (1ULL << 30) - 1 || (mask & (mask + 1))) return 4;
    const uint64_t rounded = (size + 0x3fff) & ~0x3fffULL;
    const auto aotReservation = hm_objc_aot_reserve(cache,addressPointer, size, mask, flags, protection);
    if (aotReservation >= 0) return static_cast<uint32_t>(aotReservation);
    const auto userFlags = flags & 0x00ffffffU;
    if ((userFlags & ~0x80U) == 0x4000) {
        std::lock_guard<std::mutex> anonLock(cache->memory->anonMutex);
        const uint64_t address = *addressPointer;
        if (!address || address % 0x4000 || address > UINT64_MAX - rounded) return 4;
        const uint64_t end = address + rounded;
        const size_t hi = std::min<size_t>(
            cache->memory->anonymousHighWater.load(std::memory_order_acquire),
            anonymousRegions.size());
        uint64_t cursor = address;
        while (cursor < end) {
            bool advanced = false;
            for (size_t idx = 0; idx < hi; ++idx) {
                const auto &r = anonymousRegions[idx];
                auto *ptr = r.base.load(std::memory_order_acquire);
                if (!ptr) continue;
                const auto base = reinterpret_cast<uintptr_t>(ptr);
                if (cursor >= base && cursor < base + r.size) {
                    cursor = std::min<uint64_t>(end, base + r.size);
                    advanced = true;
                    break;
                }
            }
            if (!advanced) break;
        }
        if (cursor != end) {
            auto &dataPager = *cache->memory->dataPager;
            const auto cacheBase = reinterpret_cast<uintptr_t>(cache->base);
            if (cacheBase && address >= cacheBase && dataPager.Contains(address, rounded)) {
                auto *mapped = static_cast<uint8_t *>(mmap(reinterpret_cast<void *>(address), rounded,
                    protection, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0));
                if (mapped == MAP_FAILED || reinterpret_cast<uintptr_t>(mapped) != address) return 3;
                dataPager.MarkLoaded(address - cacheBase, rounded, static_cast<uint8_t>(protection));
                return 0;
            }
            return 1;
        }
        auto *mapped = static_cast<uint8_t *>(mmap(reinterpret_cast<void *>(address), rounded,
            protection, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0));
        if (mapped == MAP_FAILED || reinterpret_cast<uintptr_t>(mapped) != address) return 3;
        for (size_t idx = 0; idx < hi; ++idx) {
            auto &r = anonymousRegions[idx];
            auto *ptr = r.base.load(std::memory_order_acquire);
            if (!ptr) continue;
            const auto base = reinterpret_cast<uintptr_t>(ptr);
            const uint64_t rEnd = base + r.size;
            const uint64_t ovStart = std::max<uint64_t>(address, base);
            const uint64_t ovEnd = std::min<uint64_t>(end, rEnd);
            if (ovStart < ovEnd) {
                const auto startPage = (ovStart - base) / 0x4000;
                const auto pageCount = (ovEnd - ovStart) / 0x4000;
                auto &pb = anonymousPerms[idx];
                uint8_t *perms = pb.ptr.load(std::memory_order_acquire);
                if (perms && startPage + pageCount <= pb.capacity) {
                    std::fill_n(perms + startPage, pageCount, protection);
                }
                if (ovStart == base && ovEnd == rEnd) {
                    r.purgeable = false;
                }
            }
        }
        return 0;
    }
    const auto allocFlags = userFlags & ~0x88U;
    if (allocFlags != 1 && allocFlags != 3) return 46;
    const uint64_t alignment = std::max<uint64_t>(0x4000, mask + 1);
    const uint64_t hint = *addressPointer;
    const uint64_t allocationSize = rounded + alignment;
    auto *raw = static_cast<uint8_t *>(MmapAbovePageZero(hint, allocationSize,
        protection, MAP_PRIVATE | MAP_ANONYMOUS));
    if (raw == MAP_FAILED) return 3;
    const auto rawAddress = reinterpret_cast<uintptr_t>(raw);
    const uint64_t aligned = (rawAddress + alignment - 1) & ~(alignment - 1);
    const uint64_t prefix = aligned - rawAddress;
    const uint64_t suffix = allocationSize - prefix - rounded;
    if (prefix) munmap(raw, prefix);
    if (suffix) munmap(reinterpret_cast<void *>(aligned + rounded), suffix);
    {
        std::lock_guard<std::mutex> anonLock(cache->memory->anonMutex);
        size_t slotIndex = anonymousRegions.size();
        for (size_t i = 0; i < anonymousRegions.size(); ++i) {
            if (!anonymousRegions[i].base.load(std::memory_order_relaxed)) { slotIndex = i; break; }
        }
        if (slotIndex == anonymousRegions.size()) {
            munmap(reinterpret_cast<void *>(aligned), rounded);
            return 3;
        }
        const size_t pages = rounded / 0x4000;
        uint8_t *perms = cache->memory->EnsureSlotPermsLocked(slotIndex, pages);
        std::fill_n(perms, pages, protection);
        auto &slot = anonymousRegions[slotIndex];
        slot.size = rounded;
        slot.purgeable = (userFlags & 2) != 0;
        slot.base.store(reinterpret_cast<uint8_t *>(aligned), std::memory_order_release);
        bumpHighWater(slotIndex);
    }
    *addressPointer = aligned;
    return 0;
#else
    return 46;
#endif
}

extern "C" uint32_t hm_guest_map_file(const void *context, uint64_t *address,
    uint64_t size, uint32_t protection, uint32_t flags, int32_t descriptor, uint64_t offset)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    const auto *cache = static_cast<const HmCacheImage *>(context);
    if (!cache || !cache->memory || !address || descriptor < 0) return 22;
    auto &anonymousRegions = cache->memory->anonymousRegions;
    if (!size || size > (1ULL << 30) || offset > UINT64_MAX - size || offset % 0x4000) return 22;
    if (protection & ~3U) return 45; // Signed AOT images own executable mappings.
    if (flags != 1 && flags != 2) return 22;
    const uint64_t rounded = (size + 0x3fff) & ~0x3fffULL;
    const uint64_t hint = *address & ~0x3fffULL;
    constexpr uint64_t alignment = 0x4000;
    const uint64_t reservation = rounded + alignment;
    auto *raw = static_cast<uint8_t *>(MmapAbovePageZero(hint, reservation,
        PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS));
    if (raw == MAP_FAILED) return 12;
    const auto rawAddress = reinterpret_cast<uintptr_t>(raw);
    const uint64_t aligned = (rawAddress + alignment - 1) & ~(alignment - 1);
    const uint64_t prefix = aligned - rawAddress;
    const uint64_t suffix = reservation - prefix - rounded;
    if (prefix) munmap(raw, prefix);
    if (suffix) munmap(reinterpret_cast<void *>(aligned + rounded), suffix);
    const uint64_t hostPage = static_cast<uint64_t>(std::max<long>(4096L, sysconf(_SC_PAGESIZE)));
    int mapFd = descriptor;
    uint64_t mapFileOffset = offset;
    uint64_t fileMappedLen = rounded;
    bool erofsInlineMapped = false;
    if (hm_rootfs_pack_is_fd(descriptor)) {
        int backingFd = -1;
        uint64_t dataOff = 0, dataLen = 0;
        if (hm_rootfs_pack_get_extent(descriptor, &backingFd, &dataOff, &dataLen)) {
            // Standard EROFS flatplain blocks are 4 KiB-aligned -> direct zero-copy mmap!
            mapFd = backingFd;
            mapFileOffset = dataOff + offset;
            const uint64_t fileEnd = dataLen > offset ? (dataLen - offset) : 0ULL;
            fileMappedLen = std::min<uint64_t>(rounded, (fileEnd + hostPage - 1) & ~(hostPage - 1));
        } else {
            // Standard EROFS FLAT_INLINE small file (<= 4032 bytes): materialize into
            // anonymous pages, read via hm_rootfs_pack_read, then apply `protection`.
            void *anonMap = mmap(reinterpret_cast<void *>(aligned), rounded,
                PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
            if (anonMap == MAP_FAILED) {
                munmap(reinterpret_cast<void *>(aligned), rounded);
                return 12; // ENOMEM
            }
            size_t got = 0;
            const uint32_t readErr = hm_rootfs_pack_read(
                descriptor, reinterpret_cast<uint8_t *>(aligned), rounded,
                static_cast<int64_t>(offset), &got);
            if (readErr != 0) {
                munmap(reinterpret_cast<void *>(aligned), rounded);
                return readErr;
            }
            if (protection != (PROT_READ | PROT_WRITE)) {
                mprotect(reinterpret_cast<void *>(aligned), rounded, protection);
            }
            erofsInlineMapped = true;
            fileMappedLen = rounded;
        }
    } else {
        struct stat fdStat {};
        if (fstat(descriptor, &fdStat) == 0 && S_ISREG(fdStat.st_mode)) {
            const uint64_t fileSize = fdStat.st_size > 0 ? static_cast<uint64_t>(fdStat.st_size) : 0ULL;
            const uint64_t fileEnd = fileSize > offset ? (fileSize - offset) : 0ULL;
            fileMappedLen = std::min<uint64_t>(rounded, (fileEnd + hostPage - 1) & ~(hostPage - 1));
            if (flags == 1 && fileMappedLen < rounded) {
                // Match XNU memory-object rounding: grow writable MAP_SHARED objects
                // so the full 16 KiB Darwin page is backed instead of raising SIGBUS.
                if (ftruncate(descriptor, static_cast<off_t>(offset + rounded)) == 0) {
                    fileMappedLen = rounded;
                }
            }
        }
    }
    void *mapped = reinterpret_cast<void *>(aligned);
    if (!erofsInlineMapped && fileMappedLen > 0) {
        const int mapFlags = (hm_rootfs_pack_is_fd(descriptor) ? MAP_PRIVATE : (flags == 1 ? MAP_SHARED : MAP_PRIVATE)) | MAP_FIXED;
        void *fileMap = mmap(reinterpret_cast<void *>(aligned), fileMappedLen, protection,
            mapFlags, mapFd, static_cast<off_t>(mapFileOffset));
        if (fileMap == MAP_FAILED) {
            const int error = errno;
            munmap(reinterpret_cast<void *>(aligned), rounded);
            switch (error) {
                case ENOENT: return 2;
                case EBADF: return 9;
                case ENOMEM: return 12;
                case EACCES: return 13;
                case EINVAL: return 22;
                case EOVERFLOW: return 84;
                default: return 5;
            }
        }
    }
    if (!erofsInlineMapped && fileMappedLen < rounded) {
        // On a 4 KiB host kernel, tail subpages between ceil_4k(EOF) and the
        // 16 KiB Darwin page boundary would raise SIGBUS(BUS_OBJERR) on reads or
        // hm_guest_copy_in; back them with zero-filled anonymous pages.
        void *tailMap = mmap(reinterpret_cast<void *>(aligned + fileMappedLen),
            rounded - fileMappedLen, protection,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        if (tailMap == MAP_FAILED) {
            const int error = errno;
            munmap(reinterpret_cast<void *>(aligned), rounded);
            switch (error) {
                case ENOMEM: return 12;
                case EACCES: return 13;
                case EINVAL: return 22;
                default: return 5;
            }
        }
    }
    {
        std::lock_guard<std::mutex> anonLock(cache->memory->anonMutex);
        size_t slotIndex = anonymousRegions.size();
        for (size_t i = 0; i < anonymousRegions.size(); ++i) {
            if (!anonymousRegions[i].base.load(std::memory_order_relaxed)) { slotIndex = i; break; }
        }
        if (slotIndex == anonymousRegions.size()) {
            munmap(mapped, rounded);
            return 12;
        }
        const size_t pages = rounded / 0x4000;
        uint8_t *perms = cache->memory->EnsureSlotPermsLocked(slotIndex, pages);
        std::fill_n(perms, pages, protection);
        auto &slot = anonymousRegions[slotIndex];
        slot.size = rounded;
        slot.base.store(static_cast<uint8_t *>(mapped), std::memory_order_release);
        size_t curHi = cache->memory->anonymousHighWater.load(std::memory_order_relaxed);
        while (slotIndex + 1 > curHi &&
               !cache->memory->anonymousHighWater.compare_exchange_weak(
                   curHi, slotIndex + 1, std::memory_order_release, std::memory_order_relaxed)) {}
    }
    *address = reinterpret_cast<uintptr_t>(mapped);
    if (offset == 0 && protection == 1) {
        hm_objc_aot_note_mapped_fd(context, descriptor);
    }
    return 0;
#else
    return 46;
#endif
}
extern "C" uint32_t hm_guest_vm_deallocate(const void *context, uint64_t address, uint64_t size)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    const auto *cache = static_cast<const HmCacheImage *>(context);
    if (!cache || !cache->memory) return 4;
    auto &anonymousRegions = cache->memory->anonymousRegions;
    auto &anonymousPerms = cache->memory->anonymousPermissions;
    if (!size) return 0;
    if (address % 0x4000 || size > UINT64_MAX - 0x3fff) return 4;
    const auto rounded = (size + 0x3fff) & ~0x3fffULL;
    if (address > UINT64_MAX - rounded) return 4;
    const auto end = address + rounded;
    const auto aot = hm_objc_aot_deallocate(cache,address, rounded);
    if (aot >= 0) return static_cast<uint32_t>(aot);
    std::lock_guard<std::mutex> anonLock(cache->memory->anonMutex);
    const size_t hi = std::min<size_t>(
        cache->memory->anonymousHighWater.load(std::memory_order_acquire),
        anonymousRegions.size());
    for (size_t index = 0; index < hi; ++index) {
        auto &region = anonymousRegions[index];
        auto *ptr = region.base.load(std::memory_order_acquire);
        if (!ptr) continue;
        const auto regionStart = reinterpret_cast<uintptr_t>(ptr);
        const auto regionSize = region.size;
        if (address < regionStart || end > regionStart + regionSize) continue;
        const auto prefix = address - regionStart;
        const auto suffix = regionStart + regionSize - end;
        const auto startPage = prefix / 0x4000;
        const auto pageCount = rounded / 0x4000;
        const auto totalPages = regionSize / 0x4000;
        size_t suffixIndex = anonymousRegions.size();
        if (prefix && suffix) {
            for (size_t candidate = 0; candidate < anonymousRegions.size(); ++candidate) {
                if (!anonymousRegions[candidate].base.load(std::memory_order_relaxed)) {
                    suffixIndex = candidate;
                    break;
                }
            }
            if (suffixIndex == anonymousRegions.size()) return 3;
        }
        if (munmap(reinterpret_cast<void *>(address), rounded)) return 1;
        uint8_t *perms = anonymousPerms[index].ptr.load(std::memory_order_acquire);
        if (!prefix && !suffix) {
            region.base.store(nullptr, std::memory_order_release);
            region.purgeable = false;
            region.size = 0;
            if (perms) std::fill_n(perms, totalPages, 0);
        } else if (!prefix) {
            const auto suffixPages = suffix / 0x4000;
            if (perms) {
                std::memmove(perms, perms + pageCount, suffixPages);
                std::fill_n(perms + suffixPages, totalPages - suffixPages, 0);
            }
            region.size = suffix;
            region.base.store(reinterpret_cast<uint8_t *>(end), std::memory_order_release);
        } else if (!suffix) {
            const auto prefixPages = prefix / 0x4000;
            region.size = prefix;
            if (perms) std::fill_n(perms + prefixPages, totalPages - prefixPages, 0);
        } else {
            const auto suffixPages = suffix / 0x4000;
            const auto prefixPages = prefix / 0x4000;
            uint8_t *suffixPerms = cache->memory->EnsureSlotPermsLocked(suffixIndex, suffixPages);
            auto &suffixRegion = anonymousRegions[suffixIndex];
            if (perms) std::memcpy(suffixPerms, perms + startPage + pageCount, suffixPages);
            suffixRegion.purgeable = region.purgeable;
            suffixRegion.size = suffix;
            suffixRegion.base.store(reinterpret_cast<uint8_t *>(end), std::memory_order_release);
            size_t curHi = cache->memory->anonymousHighWater.load(std::memory_order_relaxed);
            while (suffixIndex + 1 > curHi &&
                   !cache->memory->anonymousHighWater.compare_exchange_weak(
                       curHi, suffixIndex + 1, std::memory_order_release, std::memory_order_relaxed)) {}
            region.size = prefix;
            if (perms) std::fill_n(perms + prefixPages, totalPages - prefixPages, 0);
        }
        return 0;
    }
    return 1;
#else
    return 46;
#endif
}

extern "C" uint32_t hm_guest_vm_reallocate(const void *context, uint64_t source,
    uint64_t sourceSize, uint64_t *destination, uint64_t destinationSize,
    uint64_t mask, uint32_t options, uint32_t flags)
{
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE)
    const auto *cache = static_cast<const HmCacheImage *>(context);
    if (!destination) return 4;
    if (options != 0 || (flags & 0x00ffffffU) != 1) return 46;
    if (!sourceSize || !destinationSize || source % 0x4000 ||
        sourceSize % 0x4000 || destinationSize % 0x4000 ||
        sourceSize > (1ULL << 30) || destinationSize > (1ULL << 30)) return 4;
    const auto sourceView = FindMapping(cache, source, sourceSize);
    if (!sourceView.pages) return 1;
    const size_t first = sourceView.offset / 0x4000;
    const size_t pages = sourceSize / 0x4000;
    const uint32_t protection = sourceView.pages[first] & 7;
    if (!(protection & 1)) return 2;
    for (size_t page = first; page < first + pages; ++page) {
        if ((sourceView.pages[page] & 7) != protection) return 2;
    }

    uint64_t replacement = *destination;
    if (const uint32_t error = hm_guest_vm_map(context, &replacement,
        destinationSize, mask, flags, protection)) return error;
    const auto discardReplacement = [&](uint32_t error) {
        // Every failure before the old mapping is released leaves it intact.
        hm_guest_vm_deallocate(context, replacement, destinationSize);
        return error;
    };
    if (!(protection & 2) && mprotect(reinterpret_cast<void *>(replacement),
        destinationSize, protection | 2)) return discardReplacement(2);
    std::memcpy(reinterpret_cast<void *>(replacement), reinterpret_cast<const void *>(source),
        static_cast<size_t>(std::min(sourceSize, destinationSize)));
    if (!(protection & 2) && mprotect(reinterpret_cast<void *>(replacement),
        destinationSize, protection)) return discardReplacement(2);
    if (const uint32_t error = hm_guest_vm_deallocate(context, source, sourceSize)) {
        return discardReplacement(error);
    }
    *destination = replacement;
    return 0;
#else
    return 46;
#endif
}
