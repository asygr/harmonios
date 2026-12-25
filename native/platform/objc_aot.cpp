#include "objc_aot.h"
#include "cache_image.h"
#include "rootfs_pack.h"
#include <algorithm>
#include <array>
#include <atomic>
#include <cerrno>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <unordered_set>
#include "hm_log.h"
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
namespace {
std::atomic<HmLazyAotBundleResolver> gLazyBundleResolver{nullptr};
}
void hm_objc_aot_set_lazy_bundle_resolver(HmLazyAotBundleResolver resolver) noexcept
{
    gLazyBundleResolver.store(resolver, std::memory_order_release);
}
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
#include "ios_boot_loader.h"
struct HmEmbeddedDylibRuntime {
    HmEmbeddedDylibView view;
    HmSignedGuestView ownedAlias;
    bool reserved = false;
    std::vector<uint8_t> permissions;
    std::vector<uint8_t> maxPermissions;
};
struct HmObjcAotState {
    const HmResolvedIosBoot *boot = nullptr;
    bool pendingImage=false,imageReserved=false;
    const uint8_t *image=nullptr;
    std::vector<uint8_t *> pools;
    std::vector<uint8_t> imagePermissions;
    std::vector<bool> poolsReserved;
    std::vector<std::array<uint8_t,4>> poolPermissions;
    int pendingEmbedded = -1;
    std::vector<HmEmbeddedDylibRuntime> embedded;
    std::mutex lazyMutex;
    std::unordered_set<uint64_t> lazyMisses;
};
namespace {
constexpr size_t Page=0x4000;
HmObjcAotState *State(const void *context) {
    const auto *image=static_cast<const HmCacheImage *>(context);
    return image ? image->objc.get() : nullptr;
}

bool Contains(uint64_t base, uint64_t length, uint64_t address, uint64_t size)
{
    return address >= base && size <= length && address - base <= length - size;
}

bool IsLegacyRange(const HmResolvedIosBoot *boot, uint64_t address, uint64_t size) {
    const auto overlaps=[&](const void *base,uint64_t length) {
        const auto begin=reinterpret_cast<uintptr_t>(base);
        return address<begin+length && begin<address+size;
    };
    if (overlaps(boot->objcImage, boot->objcSpan)) return true;
    for (auto *pool : boot->objcPools) if (overlaps(pool, 4 * Page)) return true;
    return false;
}

bool StatFdWithPath(int fd, struct stat &info, std::string &path)
{
    path.clear();
    if (hm_rootfs_pack_is_fd(fd)) {
        return hm_rootfs_pack_fstat(fd, info, path) == 0 && S_ISREG(info.st_mode);
    }
    if (fstat(fd, &info) != 0 || !S_ISREG(info.st_mode)) return false;
    char procPath[64] {};
    std::snprintf(procPath, sizeof(procPath), "/proc/self/fd/%d", fd);
    char linkBuf[1024] {};
    const ssize_t linkLen = readlink(procPath, linkBuf, sizeof(linkBuf) - 1);
    if (linkLen > 0) {
        path.assign(linkBuf, static_cast<size_t>(linkLen));
    }
    return true;
}

bool PreadFdExact(int fd, void *buf, size_t len, uint64_t off)
{
    if (hm_rootfs_pack_is_fd(fd)) {
        size_t got = 0;
        return hm_rootfs_pack_read(fd, static_cast<uint8_t *>(buf), len, static_cast<int64_t>(off), &got) == 0 &&
               got == len;
    }
    return pread(fd, buf, len, static_cast<off_t>(off)) == static_cast<ssize_t>(len);
}

bool MatchesFile(const HmResolvedIosBoot *boot, int fd)
{
    if (!boot || !boot->objcSource || !boot->objcFileSize || fd < 0) return false;
    struct stat info {};
    std::string fdPath;
    if (!StatFdWithPath(fd, info, fdPath)) return false;
    const auto endsWithTrampolines = [](const std::string &p) {
        constexpr const char *kSuffix = "/usr/lib/libobjc-trampolines.dylib";
        const size_t n = std::strlen(kSuffix);
        return p.size() >= n && p.compare(p.size() - n, n, kSuffix) == 0;
    };
    if (uint64_t(info.st_size) != boot->objcFileSize) {
        if (endsWithTrampolines(fdPath)) {
            static std::atomic<bool> sLoggedMismatch {false};
            if (!sLoggedMismatch.exchange(true, std::memory_order_relaxed)) {
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "Harmonios",
                    "libobjc-trampolines.dylib size mismatch (rootfs=%{public}llu vs iosboot=%{public}llu); using signed iosboot trampoline image",
                    static_cast<unsigned long long>(info.st_size),
                    static_cast<unsigned long long>(boot->objcFileSize));
            }
            return true;
        }
        return false;
    }
    // Compare every source byte, including the CodeDirectory, with bytes in
    // this signed iOS boot ELF. No arbitrary file gains RX permission.
    uint8_t bytes[4096];
    for (size_t at = 0; at < boot->objcFileSize;) {
        const auto size = std::min(sizeof(bytes), size_t(boot->objcFileSize - at));
        if (!PreadFdExact(fd, bytes, size, at) || std::memcmp(bytes, boot->objcSource + at, size)) {
            return endsWithTrampolines(fdPath);
        }
        at += size;
    }
    return true;
}

int MatchEmbeddedFd(const HmObjcAotState *state, int fd)
{
    if (!state || state->embedded.empty() || fd < 0) return -1;
    struct stat info {};
    std::string fdPath;
    if (!StatFdWithPath(fd, info, fdPath)) return -1;
    const uint64_t fsize = static_cast<uint64_t>(info.st_size);
    for (size_t i = 0; i < state->embedded.size(); ++i) {
        const auto &e = state->embedded[i].view;
        if (e.fileSize != fsize || !e.image || !e.span) continue;
        if (!fdPath.empty() && !e.relativePath.empty()) {
            const size_t rlen = e.relativePath.size();
            if (fdPath.size() > rlen &&
                fdPath[fdPath.size() - rlen - 1] == '/' &&
                std::memcmp(fdPath.data() + fdPath.size() - rlen, e.relativePath.c_str(), rlen) == 0) {
                return static_cast<int>(i);
            }
        }
        uint8_t head[4096] {};
        const size_t checkLen = std::min<size_t>(sizeof(head), static_cast<size_t>(std::min<uint64_t>(e.span, fsize - e.sliceOffset)));
        if (checkLen >= 32 && PreadFdExact(fd, head, checkLen, e.sliceOffset) &&
            std::memcmp(head, e.image, checkLen) == 0) {
            return static_cast<int>(i);
        }
    }
    return -1;
}

int ResolveOrMatchEmbeddedFd(HmObjcAotState *state, int fd)
{
    if (!state || fd < 0) return -1;
    {
        const int existing = MatchEmbeddedFd(state, fd);
        if (existing >= 0) return existing;
    }
    const auto resolver = gLazyBundleResolver.load(std::memory_order_acquire);
    if (!resolver) return -1;
    struct stat info {};
    std::string fdPath;
    if (!StatFdWithPath(fd, info, fdPath) || info.st_size <= 0 || fdPath.empty()) return -1;
    const uint64_t fileKey = (static_cast<uint64_t>(info.st_dev) << 32) ^ static_cast<uint64_t>(info.st_ino);
    {
        std::lock_guard<std::mutex> lock(state->lazyMutex);
        const int existing = MatchEmbeddedFd(state, fd);
        if (existing >= 0) return existing;
        if (state->lazyMisses.find(fileKey) != state->lazyMisses.end()) return -1;
    }

    HmLazyAotBundleResult lazyRes {};
    if (!resolver(fdPath.c_str(), fd, lazyRes) || !lazyRes.view.image || !lazyRes.view.span ||
        (lazyRes.view.span % Page) != 0) {
        std::lock_guard<std::mutex> lock(state->lazyMutex);
        state->lazyMisses.insert(fileKey);
        return -1;
    }
    std::lock_guard<std::mutex> lock(state->lazyMutex);
    const int existing = MatchEmbeddedFd(state, fd);
    if (existing >= 0) return existing;
    HmEmbeddedDylibRuntime rt;
    rt.view = std::move(lazyRes.view);
    rt.ownedAlias = std::move(lazyRes.alias);
    const size_t pages = static_cast<size_t>(rt.view.span / Page);
    rt.permissions.assign(pages, 0);
    rt.maxPermissions.assign(pages, 0);
    for (const auto &s : rt.view.segments) {
        const size_t first = static_cast<size_t>(s.vmOffset / Page);
        const size_t count = static_cast<size_t>((s.vmSize + Page - 1) / Page);
        for (size_t p = first; p < first + count && p < pages; ++p) {
            rt.maxPermissions[p] = static_cast<uint8_t>(s.protection & 7U);
        }
    }
    const int newIdx = static_cast<int>(state->embedded.size());
    state->embedded.push_back(std::move(rt));
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios",
        "Lazy-loaded signed AOT bundle %{public}s at 0x%{public}llx (span=0x%{public}llx, idx=%{public}d)",
        state->embedded[newIdx].view.relativePath.c_str(),
        (unsigned long long)reinterpret_cast<uintptr_t>(state->embedded[newIdx].view.image),
        (unsigned long long)state->embedded[newIdx].view.span, newIdx);
    return newIdx;
}

struct View { uint64_t base, size; uint8_t *permissions; const uint8_t *maxPermissions; bool image; int embeddedIndex; };
View Find(HmObjcAotState *state, uint64_t address, uint64_t size)
{
    if (!state || !state->boot) return {};
    const auto span = state->boot->objcSpan;
    const auto base = reinterpret_cast<uintptr_t>(state->image);
    if (state->imageReserved && Contains(base, span, address, size))
        return {base, span, state->imagePermissions.data(), nullptr, true, -1};
    for (size_t i = 0; i < state->pools.size(); ++i) {
        const auto pool = reinterpret_cast<uintptr_t>(state->pools[i]);
        if (state->poolsReserved[i] && Contains(pool, 4 * Page, address, size))
            return {pool, 4 * Page, state->poolPermissions[i].data(), nullptr, false, -1};
    }
    for (size_t i = 0; i < state->embedded.size(); ++i) {
        auto &e = state->embedded[i];
        const auto ebase = reinterpret_cast<uintptr_t>(e.view.image);
        if (e.reserved && Contains(ebase, e.view.span, address, size))
            return {ebase, e.view.span, e.permissions.data(), e.maxPermissions.data(), false, static_cast<int>(i)};
    }
    return {};
}
}
#endif

std::string hm_prepare_objc_aot(HmCacheImage &image,const HmObjcAotMapping *mapping,bool legacy)
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    if (!legacy && !mapping) return "private-objc-mapping-required";
    std::string bootErr;
    const HmResolvedIosBoot *boot = hm_resolve_ios_boot(bootErr);
    if (!boot || !boot->objcImage || !boot->objcSpan || (boot->objcSpan % Page) != 0)
        return bootErr.empty() ? "objc-boot-unavailable" : bootErr;
    auto state=std::make_shared<HmObjcAotState>();
    state->boot = boot;
    const size_t poolCount = boot->objcPools.size();
    state->pools.resize(poolCount, nullptr);
    state->imagePermissions.assign(static_cast<size_t>(boot->objcSpan / Page), 0);
    state->poolsReserved.assign(poolCount, false);
    state->poolPermissions.assign(poolCount, {});
    state->image=mapping ? mapping->image : boot->objcImage;
    if (mapping && mapping->pools.size()!=poolCount) return "invalid-objc-pool-count";
    const auto code=reinterpret_cast<uintptr_t>(state->image);
    if (!code || code%Page || code>UINTPTR_MAX-boot->objcSpan ||
        (!legacy && IsLegacyRange(boot,code,boot->objcSpan))) return "invalid-objc-image-view";
    if (std::memcmp(state->image,boot->objcImage,static_cast<size_t>(boot->objcSpan))) return "objc-image-bytes-mismatch";
    for (size_t i=0;i<poolCount;++i) {
        auto *pool=mapping ? mapping->pools[i] : boot->objcPools[i];
        const auto at=reinterpret_cast<uintptr_t>(pool);
        if (!at || at%Page || at>UINTPTR_MAX-4*Page ||
            (!legacy && IsLegacyRange(boot,at,4*Page)) ||
            (at<code+boot->objcSpan && code<at+4*Page)) return "invalid-objc-pool-view";
        for (size_t j=0;j<i;++j) {
            const auto previous=reinterpret_cast<uintptr_t>(state->pools[j]);
            if (at<previous+4*Page && previous<at+4*Page) return "overlapping-objc-pools";
        }
        if (std::memcmp(pool+Page,boot->objcImage,static_cast<size_t>(boot->objcTextSize))) return "objc-pool-code-mismatch";
        state->pools[i]=pool;
    }
    // All immutable code was checked before modifying this guest's data pages.
    for (auto *pool:state->pools) std::memset(pool,0,Page);
    if (mapping && !mapping->embedded.empty()) {
        for (const auto &ev : mapping->embedded) {
            if (!ev.image || !ev.span || (ev.span % Page) != 0) continue;
            HmEmbeddedDylibRuntime rt;
            rt.view = ev;
            const size_t pages = static_cast<size_t>(ev.span / Page);
            rt.permissions.assign(pages, 0);
            rt.maxPermissions.assign(pages, 0);
            for (const auto &s : ev.segments) {
                const size_t first = static_cast<size_t>(s.vmOffset / Page);
                const size_t count = static_cast<size_t>((s.vmSize + Page - 1) / Page);
                for (size_t p = first; p < first + count && p < pages; ++p) {
                    rt.maxPermissions[p] = static_cast<uint8_t>(s.protection & 7U);
                }
            }
            state->embedded.push_back(std::move(rt));
        }
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios",
            "Prepared %{public}zu embedded AOT dylibs", state->embedded.size());
    }
    image.objc=std::move(state);
#else
    image.objc.reset();
#endif
    return {};
}

void hm_objc_aot_note_mapped_fd(const void *context, int32_t descriptor)
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto *state = State(context);
    if (!state) return;
    // Only match already-loaded embedded dylibs here; never trigger lazy
    // dlopen() from a read-only mmap(offset=0) scan (e.g. lsd indexing
    // bundles/plugins). Real dyld loads always pass through F_ADDFILESIGS /
    // hm_objc_aot_verify_signature or hm_objc_aot_map_file first.
    const int idx = MatchEmbeddedFd(state, descriptor);
    if (idx >= 0 && !state->embedded[idx].reserved) {
        state->pendingEmbedded = idx;
    }
#else
    (void)context; (void)descriptor;
#endif
}

int32_t hm_objc_aot_reserve(const void *context, uint64_t *address, uint64_t size, uint64_t mask,
    uint32_t flags, uint32_t protection)
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto *state=State(context); if (!state || !state->boot) return -1;
    if (!address || mask > Page - 1 || protection & ~3U) return -1;
    const uint32_t userFlags = flags & 0x00ffffffU;
    if ((userFlags & ~0x80U) == 0x4000) {
        // VM_FLAGS_OVERWRITE inside an already-reserved embedded AOT bundle
        // (e.g. dyld zero-fill MAP_FIXED|MAP_ANON for __bss / trailing pages).
        const uint64_t rounded = (size + Page - 1) & ~(Page - 1);
        const auto view = Find(state, *address, rounded);
        if (view.permissions && view.embeddedIndex >= 0 && (*address % Page) == 0) {
            if (protection & 2U) {
                std::memset(reinterpret_cast<void *>(*address), 0, static_cast<size_t>(rounded));
            }
            const int32_t rc = hm_objc_aot_protect(context, *address, rounded, protection);
            return rc < 0 ? 4 : rc;
        }
        return -1;
    }
    if (userFlags != 1) return -1;
    const auto tag = flags >> 24;
    if (state->pendingImage && !state->imageReserved && size == state->boot->objcSpan && (tag == 60 || tag == 0)) {
        *address = reinterpret_cast<uintptr_t>(state->image);
        state->imageReserved = true;
        state->pendingImage = false;
        std::fill(state->imagePermissions.begin(), state->imagePermissions.end(), 0);
        return 0;
    }
    if (state->pendingEmbedded >= 0 && static_cast<size_t>(state->pendingEmbedded) < state->embedded.size() &&
        (tag == 60 || tag == 0)) {
        auto &e = state->embedded[state->pendingEmbedded];
        const uint64_t rounded = (size + Page - 1) & ~(Page - 1);
        if (!e.reserved && rounded == e.view.span) {
            *address = reinterpret_cast<uintptr_t>(e.view.image);
            e.reserved = true;
            for (size_t p = 0; p < e.permissions.size(); ++p) {
                // Writable data/bss pages are already mapped RW by the host ELF PT_LOAD;
                // dyld's mmap() only covers filesize, leaving trailing __bss pages at 0
                // unless we reflect their RW protection here for CanAccess/getentropy.
                e.permissions[p] = (p < e.maxPermissions.size() && e.maxPermissions[p] == 3) ? 3 : 0;
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios",
                "Reserved embedded AOT dylib %{public}s at 0x%{public}llx (span=0x%{public}llx)",
                e.view.relativePath.c_str(), (unsigned long long)*address, (unsigned long long)e.view.span);
            state->pendingEmbedded = -1;
            return 0;
        }
    }
    // Apple's block IMP allocator reserves data + the entire TEXT segment.
    if (state->imageReserved && size == Page + state->boot->objcTextSize && tag == 41 && protection == 3) {
        for (size_t i = 0; i < state->pools.size(); ++i) {
            if (state->poolsReserved[i]) continue;
            state->poolsReserved[i] = true;
            state->poolPermissions[i].fill(0);
            state->poolPermissions[i][0] = 3;
            std::memset(state->pools[i], 0, Page);
            *address = reinterpret_cast<uintptr_t>(state->pools[i]);
            return 0;
        }
        return 3; // KERN_NO_SPACE: finite pre-signed code pool exhausted.
    }
#endif
    return -1;
}

bool hm_objc_aot_contains_code(const void *context, uintptr_t address) noexcept
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    const auto *state = State(context);
    if (!state) return false;
    for (const auto &e : state->embedded) {
        if (!e.reserved || !e.view.image || !e.view.span) continue;
        const auto base = reinterpret_cast<uintptr_t>(e.view.image);
        if (address < base || address - base >= e.view.span) continue;
        const auto offset = static_cast<uint64_t>(address - base);
        for (const auto &seg : e.view.segments) {
            if ((seg.protection & 4) && offset >= seg.vmOffset && offset - seg.vmOffset < seg.vmSize) {
                return true;
            }
        }
    }
#else
    (void)context;
    (void)address;
#endif
    return false;
}

bool hm_objc_aot_access(const void *context, uint64_t address, size_t size, uint32_t protection)
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto *state=State(context); if (!state) return false;
    const auto view = Find(state,address, size);
    if (!view.permissions) return false;
    if (!size) return true;
    const auto first = (address - view.base) / Page;
    const auto last = (address - view.base + size - 1) / Page;
    for (size_t i = first; i <= last; ++i)
        if ((view.permissions[i] & protection) != protection) return false;
    return true;
#else
    return false;
#endif
}

int32_t hm_objc_aot_protect(const void *context, uint64_t address, uint64_t size, uint32_t protection)
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto *state=State(context); if (!state) return -1;
    const auto view = Find(state,address, size);
    if (!view.permissions) return -1;
    if (address % Page || size % Page || protection & ~7U) return 4;
    const auto first = (address - view.base) / Page;
    for (size_t i = first; i < first + size / Page; ++i) {
        const uint32_t maximum = view.maxPermissions
            ? uint32_t(view.maxPermissions[i])
            : (view.image ? (i < 3 ? 5 : 1) : (i == 0 ? 3 : 5));
        if (protection & ~maximum) {
            if (view.embeddedIndex >= 0) {
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "Harmonios",
                    "hm_objc_aot_protect denied embedded idx=%{public}d page=%{public}zu prot=%{public}u max=%{public}u",
                    view.embeddedIndex, i, protection, maximum);
            }
            return 2;
        }
    }
    std::fill_n(view.permissions + first, size / Page, protection);
    return 0;
#else
    return -1;
#endif
}

int32_t hm_objc_aot_deallocate(const void *context, uint64_t address, uint64_t size)
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto *state=State(context); if (!state) return -1;
    const auto view = Find(state,address, size);
    if (!view.permissions) return -1;
    if (address != view.base || size != view.size) return 4;
    if (view.embeddedIndex >= 0) {
        auto &e = state->embedded[view.embeddedIndex];
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "Harmonios",
            "hm_objc_aot_deallocate embedded %{public}s at 0x%{public}llx (span=0x%{public}llx)",
            e.view.relativePath.c_str(), (unsigned long long)address, (unsigned long long)size);
        e.reserved = false;
        std::fill(e.permissions.begin(), e.permissions.end(), 0);
    } else if (view.image) {
        state->imageReserved = false;
        std::fill(state->imagePermissions.begin(), state->imagePermissions.end(), 0);
    } else {
        for (size_t i = 0; i < state->pools.size(); ++i) if (address == reinterpret_cast<uintptr_t>(state->pools[i])) {
            state->poolsReserved[i] = false;
            state->poolPermissions[i].fill(0);
            std::memset(state->pools[i], 0, Page);
        }
    }
    // Borrowed signed ELF pages remain owned by the host dynamic linker.
    return 0;
#else
    return -1;
#endif
}

extern "C" uint32_t hm_objc_aot_fcntl(const void *context, int32_t descriptor,
    uint32_t command, uint64_t argument)
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto *state=State(context); if (!state || !state->boot) return 45;
    if (command != 97 && command != 98) return 78;
    if (MatchesFile(state->boot, descriptor)) {
        if (command == 98) return 0; // The exact signed boot ELF image satisfies local library validation.
        uint64_t signature[3];
        if (hm_guest_copy_in(context, argument, reinterpret_cast<uint8_t *>(signature), sizeof(signature))) return 14;
        if (signature[0]) return 22;
        const uint64_t end = (signature[1] == state->boot->objcSignatureOffset &&
            signature[2] == state->boot->objcSignatureSize)
            ? state->boot->objcCodeEnd
            : (signature[1] ? signature[1] : state->boot->objcCodeEnd);
        if (hm_guest_copy_out(context, argument, reinterpret_cast<const uint8_t *>(&end), sizeof(end))) return 14;
        state->pendingImage = true;
        return 0;
    }
    const int idx = ResolveOrMatchEmbeddedFd(state, descriptor);
    if (idx < 0) {
#if defined(__ANDROID__)
        // On Android, embedded .framework/.dylib files inside any imported .ipa are
        // mapped dynamically via W^X anonymous mmap in hm_objc_aot_map_file.
        if (command == 98) return 0;
        uint64_t signature[3] {};
        if (hm_guest_copy_in(context, argument, reinterpret_cast<uint8_t *>(signature), sizeof(signature))) return 14;
        uint64_t end = signature[1];
        if (end == 0) {
            struct stat st {};
            if (fstat(descriptor, &st) == 0 && st.st_size > 0) end = static_cast<uint64_t>(st.st_size);
        }
        if (hm_guest_copy_out(context, argument, reinterpret_cast<const uint8_t *>(&end), sizeof(end))) return 14;
        return 0;
#else
        return 45;
#endif
    }
    if (command == 98) return 0;
    auto &e = state->embedded[idx];
    uint64_t signature[3] {};
    if (hm_guest_copy_in(context, argument, reinterpret_cast<uint8_t *>(signature), sizeof(signature))) return 14;
    if (signature[0] != e.view.sliceOffset) return 22;
    const uint64_t end = e.view.codeEnd;
    if (hm_guest_copy_out(context, argument, reinterpret_cast<const uint8_t *>(&end), sizeof(end))) return 14;
    state->pendingEmbedded = idx;
    return 0;
#else
    return 78;
#endif
}

extern "C" uint32_t hm_objc_aot_map_file(const void *context, uint64_t *address,
    uint64_t size, uint32_t protection, uint32_t flags, int32_t descriptor, uint64_t offset)
{
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto *state=State(context); if (!state || !state->boot) return 45;
    if (!address) return 45;
#if defined(__ANDROID__)
    const bool isFixed = (flags == 0x12 || flags == 0x40012);
    const bool isPrivateOnly = (flags == 0x02 || flags == 0x40002);
    if (!isFixed && !isPrivateOnly) return 45;
#else
    if ((flags & 0x12) != 0x12) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "Harmonios",
            "hm_objc_aot_map_file rejected flags=0x%{public}x prot=%{public}u size=0x%{public}llx off=0x%{public}llx",
            flags, protection, (unsigned long long)size, (unsigned long long)offset);
        return 45; // PRIVATE | FIXED
    }
#endif
    if (state->imageReserved && MatchesFile(state->boot, descriptor)) {
        const auto base = reinterpret_cast<uintptr_t>(state->image);
        const auto span = state->boot->objcSpan;
        if (!size || offset % Page || size % Page || offset > span || size > span - offset ||
            *address != base + offset) return 22;
        const auto result = hm_objc_aot_protect(context,*address, size, protection);
        return result < 0 ? 45 : static_cast<uint32_t>(result);
    }
    const int idx = ResolveOrMatchEmbeddedFd(state, descriptor);
    if (idx < 0 || !state->embedded[idx].reserved) {
#if defined(__ANDROID__)
        // Dynamic W^X loader for embedded .framework/.dylib Mach-O segments on Android.
        if (!size || size > (256ULL << 20)) return 22;
        if (isFixed && (!*address || (*address & 0xfffULL) != 0)) return 22;
        const uint64_t hostPage = static_cast<uint64_t>(sysconf(_SC_PAGESIZE));
        const uint64_t rounded = (size + hostPage - 1) & ~(hostPage - 1);
        const int mapFlags = MAP_PRIVATE | MAP_ANONYMOUS | (isFixed ? MAP_FIXED : 0);
        void *reqAddr = isFixed ? reinterpret_cast<void *>(*address) : nullptr;
        void *mapped = mmap(reqAddr, static_cast<size_t>(rounded),
            PROT_READ | PROT_WRITE, mapFlags, -1, 0);
        if (mapped == MAP_FAILED) return 12;
        auto *dst = static_cast<uint8_t *>(mapped);
        size_t done = 0;
        while (done < static_cast<size_t>(size)) {
            ssize_t n = pread(descriptor, dst + done, static_cast<size_t>(size) - done,
                static_cast<off_t>(offset + done));
            if (n <= 0) break;
            done += static_cast<size_t>(n);
        }
        const int hostProt = ((protection & 1) ? PROT_READ : 0) |
                             ((protection & 2) ? PROT_WRITE : 0) |
                             ((protection & 4) ? PROT_EXEC : 0);
        if (protection & 4) {
            __builtin___clear_cache(reinterpret_cast<char *>(dst), reinterpret_cast<char *>(dst + rounded));
        }
        if (mprotect(mapped, static_cast<size_t>(rounded), hostProt) != 0) return 13;
        *address = reinterpret_cast<uint64_t>(mapped);
        return 0;
#else
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "Harmonios",
            "hm_objc_aot_map_file unmatched fd=%{public}d idx=%{public}d addr=0x%{public}llx size=0x%{public}llx prot=%{public}u flags=0x%{public}x",
            descriptor, idx, (unsigned long long)*address, (unsigned long long)size, protection, flags);
        return 45;
#endif
    }
    auto &e = state->embedded[idx];
    const auto base = reinterpret_cast<uintptr_t>(e.view.image);
    const uint64_t rounded = (size + Page - 1) & ~(Page - 1);
    if (!size || *address < base || ((*address - base) % Page) != 0 ||
        (*address - base) > e.view.span || rounded > e.view.span - (*address - base)) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "Harmonios",
            "hm_objc_aot_map_file bounds failed %{public}s addr=0x%{public}llx base=0x%{public}llx span=0x%{public}llx size=0x%{public}llx off=0x%{public}llx prot=%{public}u",
            e.view.relativePath.c_str(), (unsigned long long)*address, (unsigned long long)base,
            (unsigned long long)e.view.span, (unsigned long long)size, (unsigned long long)offset, protection);
        return 22;
    }
    const auto result = hm_objc_aot_protect(context, *address, rounded, protection);
    if (result != 0) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "Harmonios",
            "hm_objc_aot_map_file protect failed %{public}s off=0x%{public}llx size=0x%{public}llx prot=%{public}u flags=0x%{public}x rc=%{public}d",
            e.view.relativePath.c_str(), (unsigned long long)(*address - base),
            (unsigned long long)rounded, protection, flags, result);
    }
    return result < 0 ? 45 : static_cast<uint32_t>(result);
#else
    return 45;
#endif
}

extern "C" uint32_t hm_objc_aot_remap(const void *context, uint64_t *address,
    uint64_t size, uint64_t mask, uint32_t flags, uint64_t source, uint32_t copy,
    uint32_t *current, uint32_t *maximum, uint32_t inheritance)
{
    if (!address || !current || !maximum || !size || !source) return 4;
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    auto *state = State(context);
    if (state && state->boot && state->imageReserved && source == reinterpret_cast<uintptr_t>(state->image) &&
            size == state->boot->objcTextSize && !mask && flags == 0x4000 && copy == 1 && inheritance == 0) {
        for (size_t i = 0; i < state->pools.size(); ++i) {
            if (!state->poolsReserved[i] || *address != reinterpret_cast<uintptr_t>(state->pools[i] + Page)) continue;
            // The copied instruction pages were already embedded and signed at
            // build time. Only the data page is mutable; no RX mapping or code
            // copying happens at runtime.
            if (std::memcmp(state->pools[i] + Page, state->image, static_cast<size_t>(state->boot->objcTextSize))) return 2;
            std::fill(state->poolPermissions[i].begin()+1, state->poolPermissions[i].end(), 5);
            *current = *maximum = 5;
            return 0;
        }
        return 1;
    }
#endif
    // General RW data mach_vm_remap (used by AttributeGraph AG::Data::table::grow_region
    // and other Apple frameworks to grow or relocate anonymous data buffers via
    // VM_FLAGS_OVERWRITE (0x4000) or VM_FLAGS_ANYWHERE (0x1)).
    if ((source & 0xfffULL) != 0 || (size & 0xfffULL) != 0 || size > (256ULL << 20)) return 4;
    if (flags & 0x1U /* VM_FLAGS_ANYWHERE */) {
        void *dst = mmap(nullptr, static_cast<size_t>(size), PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (dst == MAP_FAILED) return 3; // KERN_NO_SPACE
        *address = reinterpret_cast<uint64_t>(dst);
    } else {
        if (!*address || (*address & 0xfffULL) != 0) return 4;
    }
    bool isExecSource = false;
#if (defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)) && defined(__aarch64__)
    if (state) {
        for (size_t i = 0; i < state->embedded.size(); ++i) {
            if (!state->embedded[i].reserved) continue;
            const auto eBase = reinterpret_cast<uintptr_t>(state->embedded[i].view.image);
            if (source >= eBase && source < eBase + state->embedded[i].view.span) {
                isExecSource = true;
                break;
            }
        }
    }
#endif
    bool sharedOk = false;
    if (*address != source) {
        if (isExecSource) {
            // Remapping an executable template page (e.g. Dart FFI
            // FfiCallbackTrampolinePage from Flutter.framework): copy code into
            // dst without touching the read-only source image, then switch dst to RX.
            mprotect(reinterpret_cast<void *>(*address), static_cast<size_t>(size), PROT_READ | PROT_WRITE);
            std::memcpy(reinterpret_cast<void *>(*address),
                reinterpret_cast<const void *>(source), static_cast<size_t>(size));
            __builtin___clear_cache(
                reinterpret_cast<char *>(*address),
                reinterpret_cast<char *>(*address + size));
            const int rxRc = mprotect(reinterpret_cast<void *>(*address), static_cast<size_t>(size), PROT_READ | PROT_EXEC);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosRemap",
                "mach_vm_remap EXEC src=0x%{public}llx dst=0x%{public}llx size=0x%{public}llx rxRc=%{public}d",
                (unsigned long long)source, (unsigned long long)*address, (unsigned long long)size, rxRc);
            *current = 5; // VM_PROT_READ | VM_PROT_EXEC
            *maximum = 5;
            return 0;
        }
        if (copy == 0) {
            // Darwin mach_vm_remap(..., copy = FALSE) aliases the SAME physical pages
            // at both source and *address so live pointers into the old region
            // (e.g. AttributeGraph AG::Data::table::grow_region) observe mutations
            // made through the new region and vice versa.
            int fd = -1;
#ifdef __NR_memfd_create
            fd = static_cast<int>(syscall(__NR_memfd_create, "hm_vm_remap", 1U /* MFD_CLOEXEC */));
#endif
            if (fd >= 0) {
                if (ftruncate(fd, static_cast<off_t>(size)) == 0) {
                    void *staging = mmap(nullptr, static_cast<size_t>(size), PROT_READ | PROT_WRITE,
                        MAP_SHARED, fd, 0);
                    if (staging != MAP_FAILED) {
                        std::memcpy(staging, reinterpret_cast<const void *>(source), static_cast<size_t>(size));
                        munmap(staging, static_cast<size_t>(size));
                        void *mSrc = mmap(reinterpret_cast<void *>(source), static_cast<size_t>(size),
                            PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd, 0);
                        void *mDst = mmap(reinterpret_cast<void *>(*address), static_cast<size_t>(size),
                            PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd, 0);
                        sharedOk = (mSrc == reinterpret_cast<void *>(source) &&
                                    mDst == reinterpret_cast<void *>(*address));
                    }
                }
                close(fd);
            }
        }
        if (!sharedOk) {
            mprotect(reinterpret_cast<void *>(*address), static_cast<size_t>(size), PROT_READ | PROT_WRITE);
            std::memcpy(reinterpret_cast<void *>(*address),
                reinterpret_cast<const void *>(source), static_cast<size_t>(size));
        }
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosRemap",
        "mach_vm_remap src=0x%{public}llx dst=0x%{public}llx size=0x%{public}llx flags=0x%{public}x copy=%{public}u shared=%{public}d",
        (unsigned long long)source, (unsigned long long)*address, (unsigned long long)size,
        flags, copy, sharedOk ? 1 : 0);
    *current = 3; // VM_PROT_READ | VM_PROT_WRITE
    *maximum = 7; // VM_PROT_ALL
    return 0;
}
