#include "data_pager_internal.h"
#include <algorithm>
#include <array>
#include <cerrno>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#if __has_include(<sys/syscall.h>)
#include <sys/syscall.h>
#endif
#include <unistd.h>

namespace harmonios::data_pager_internal {

std::mutex gConfigMutex;
HmPagerGlobalConfig gPagerConfig {};
std::string gBackingDir;
std::atomic<uint64_t> gBackingFileSeq {0};

std::mutex gPagersMutex;
std::vector<HmDataPager *> gActivePagers;

HmHotCluster gHotClusterBuf[kMaxRecordedHotClusters] {};
std::atomic<uint32_t> gHotClusterCount {0};

} // namespace harmonios::data_pager_internal

using namespace harmonios::data_pager_internal;

namespace {

// Lock-free pre-allocated staging buffer pool (16 * 256 KiB = 4 MiB total
// across all VPM processes, zero heap allocation inside SIGSEGV Fault()).
std::mutex gStagingPoolInitMutex;
uint8_t *gStagingPoolBase = nullptr;
std::atomic<uint32_t> gStagingPoolMask {0};

bool EnsureStagingPool() {
    if (__builtin_expect(gStagingPoolBase != nullptr, 1)) return true;
    std::lock_guard<std::mutex> lock(gStagingPoolInitMutex);
    if (gStagingPoolBase != nullptr) return true;
    const size_t totalBytes = kStagingPoolSlots * kStagingSlotBytes;
    void *mem = mmap(nullptr, totalBytes, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (mem == MAP_FAILED) return false;
    gStagingPoolBase = static_cast<uint8_t *>(mem);
    return true;
}

class StagingSlotGuard {
public:
    StagingSlotGuard() {
        if (!gStagingPoolBase) return;
        for (;;) {
            uint32_t mask = gStagingPoolMask.load(std::memory_order_acquire);
            for (uint32_t i = 0; i < kStagingPoolSlots; ++i) {
                const uint32_t bit = 1U << i;
                if ((mask & bit) == 0) {
                    if (gStagingPoolMask.compare_exchange_weak(
                            mask, mask | bit,
                            std::memory_order_acq_rel, std::memory_order_relaxed)) {
                        slot_ = static_cast<int>(i);
                        ptr_ = gStagingPoolBase + static_cast<size_t>(i) * kStagingSlotBytes;
                        return;
                    }
                    break;
                }
            }
#if defined(__aarch64__)
            asm volatile("yield" ::: "memory");
#endif
        }
    }
    ~StagingSlotGuard() {
        if (slot_ >= 0) {
            gStagingPoolMask.fetch_and(~(1U << static_cast<uint32_t>(slot_)),
                                       std::memory_order_release);
        }
    }
    uint8_t *get() const { return ptr_; }
private:
    int slot_ = -1;
    uint8_t *ptr_ = nullptr;
};

bool VerifyDataPageCrcEnabled() {
    static const bool enabled = []() {
        const char *v = std::getenv("HM_VERIFY_DATA_CRC");
        return v && v[0] == '1';
    }();
    return enabled;
}

bool LogVmaOnReserveEnabled() {
    static const bool enabled = []() {
        const char *v = std::getenv("HM_LOG_VMA");
        return v && v[0] == '1';
    }();
    return enabled;
}

uint64_t Q(const uint8_t *p) { uint64_t value; std::memcpy(&value, p, 8); return value; }
uint32_t W(const uint8_t *p) { uint32_t value; std::memcpy(&value, p, 4); return value; }

bool Read(int fd, uint64_t offset, void *out, size_t size) {
    auto *bytes = static_cast<uint8_t *>(out);
    while (size) {
        const auto n = pread(fd, bytes, size, static_cast<off_t>(offset));
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        bytes += n; offset += n; size -= n;
    }
    return true;
}

bool PwriteAll(int fd, const uint8_t *buf, size_t size, off_t offset) {
    while (size) {
        const ssize_t n = pwrite(fd, buf, size, offset);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        buf += n;
        offset += n;
        size -= static_cast<size_t>(n);
    }
    return true;
}

constexpr std::array<uint32_t, 256> CrcTable() {
    std::array<uint32_t, 256> table {};
    for (uint32_t i = 0; i < 256; ++i) {
        auto value = i;
        for (int bit = 0; bit < 8; ++bit) value = (value >> 1) ^ (0xedb88320U & (0U - (value & 1)));
        table[i] = value;
    }
    return table;
}
constexpr auto crcTable = CrcTable();

uint32_t Crc(const uint8_t *bytes, size_t size) {
    uint32_t value = ~0U;
    for (size_t i = 0; i < size; ++i) value = (value >> 8) ^ crcTable[(value ^ bytes[i]) & 255];
    return ~value;
}

int OpenFile(const char *path) { return open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW); }

uint64_t ModifiedNs(const struct stat &info) {
#if defined(__APPLE__)
    const auto &modified = info.st_mtimespec;
#else
    const auto &modified = info.st_mtim;
#endif
    return uint64_t(modified.tv_sec) * 1000000000ULL + modified.tv_nsec;
}

std::mutex indexMutex;
struct CachedIndex {
    std::string path;
    uint64_t device = 0, inode = 0, bytes = 0, modifiedNs = 0;
    std::shared_ptr<const HmDataIndex> index;
    uint64_t span = 0;
    std::array<uint8_t, 16> uuid {};

    bool MatchesGuest(uint64_t requestedSpan, const uint8_t *requestedUuid, uint64_t preferred) const {
        return span == requestedSpan && (!preferred || index->preferred == preferred) &&
            std::memcmp(uuid.data(), requestedUuid, uuid.size()) == 0;
    }
};
std::vector<CachedIndex> indexCache;

} // namespace

HmDataIndex::~HmDataIndex() {
    if (mapped && mappedSize) {
        munmap(const_cast<uint8_t *>(mapped), mappedSize);
        mapped = nullptr;
        mappedSize = 0;
    }
    if (packFd >= 0) {
        close(packFd);
        packFd = -1;
    }
}

HmDataPager::~HmDataPager() {
    Reset();
}

size_t HmDataPager::PrewarmClusters(const std::vector<HmHotCluster> &clusters) {
    if (!base_ || !index_ || clusters.empty()) return 0;
    size_t warmed = 0;
    while (lock_.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
        asm volatile("yield" ::: "memory");
#endif
    }
    for (const auto &c : clusters) {
        if (c.mappingIdx >= mappings_.size()) continue;
        auto &m = mappings_[c.mappingIdx];
        if (c.clusterStartPage >= m.loaded.size()) continue;
        if (!m.permissions[c.clusterStartPage]) continue;
        if (m.loaded[c.clusterStartPage]) continue;
        if (Load(m, c.clusterStartPage)) {
            ++warmed;
        }
    }
    lastFaultSec_.store(MonotonicSec(), std::memory_order_relaxed);
    lock_.clear(std::memory_order_release);
    return warmed;
}

void HmDataPager::Reset() {
    closing_.store(true, std::memory_order_release);
    if (registered_) {
        std::lock_guard<std::mutex> lock(gPagersMutex);
        gActivePagers.erase(std::remove(gActivePagers.begin(), gActivePagers.end(), this), gActivePagers.end());
        registered_ = false;
    }
    WaitReclaimIdle();
    if (!timeSharedMode_) {
        for (const auto &mapping : mappings_) {
            if (mapping.sparseMemfdMapped) {
                mmap(base_ + mapping.start, static_cast<size_t>(mapping.size),
                     PROT_NONE, MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
                continue;
            }
            const size_t total = mapping.loaded.size();
            size_t i = 0;
            while (i < total) {
                while (i < total && mapping.loaded[i] != 2) ++i;
                if (i >= total) break;
                const size_t runStart = i;
                while (i < total && mapping.loaded[i] == 2) ++i;
                mmap(base_ + mapping.start + runStart * PAGE, (i - runStart) * PAGE,
                     PROT_NONE, MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            }
        }
    }
    mappings_.clear();
    extraWritables_.clear();
    execRanges_.clear();
    lastExecTrimSec_.store(0, std::memory_order_relaxed);
    if (fd_ >= 0) close(fd_);
    if (backingFd_ >= 0) close(backingFd_);
    if (!backingPath_.empty()) {
        unlink(backingPath_.c_str());
        backingPath_.clear();
    }
    fd_ = -1; backingFd_ = -1; backingIsTempFile_ = false; backingSparse_ = false; backingSize_ = 0;
    base_ = nullptr; span_ = 0; preferred_ = 0; pages_ = 0; error_ = "";
    sharedCleanClusters_ = 0; rebasedMemfdClusters_ = 0; anonFallbackClusters_ = 0;
    signer_ = nullptr;
    index_.reset();
    lastFaultSec_.store(0, std::memory_order_relaxed);
    lastReclaimedSec_.store(0, std::memory_order_relaxed);
    reclaimMappingCursor_ = 0;
    dirtySinceSync_.store(false, std::memory_order_relaxed);
    closing_.store(false, std::memory_order_release);
}

std::shared_ptr<const HmDataIndex> HmDataPager::OpenIndex(const char *path, uint8_t *base,
    uint64_t span, const uint8_t *uuid, uint64_t expectedPreferred, const char *&error) {
    const int fd = OpenFile(path);
    if (fd < 0) {
        error = errno == ENOENT ? "cache-data-not-staged" : "cache-data-open-failed";
        return nullptr;
    }
    struct stat info {};
    if (fstat(fd, &info) || !S_ISREG(info.st_mode)) {
        close(fd); error = "cache-data-header-invalid"; return nullptr;
    }
    const uint64_t modifiedNs = ModifiedNs(info);
    const auto device = uint64_t(info.st_dev);
    {
        std::lock_guard<std::mutex> lock(indexMutex);
        for (auto &entry : indexCache) {
            if (entry.path == path && entry.device == device && entry.inode == info.st_ino &&
                    entry.bytes == uint64_t(info.st_size) && entry.modifiedNs == modifiedNs) {
                close(fd);
                if (!entry.MatchesGuest(span, uuid, expectedPreferred)) {
                    error = "cache-data-header-invalid";
                    return nullptr;
                }
                return entry.index;
            }
        }
    }
    std::array<uint8_t, 64> header {};
    if (!Read(fd, 0, header.data(), header.size()) || std::memcmp(header.data(), "HMDATA01", 8) ||
            std::memcmp(header.data() + 8, uuid, 16) || Q(header.data() + 32) != span ||
            (expectedPreferred && Q(header.data() + 24) != expectedPreferred) ||
            Q(header.data() + 48) != uint64_t(info.st_size)) {
        close(fd); error = "cache-data-header-invalid"; return nullptr;
    }
    const auto count = Q(header.data() + 40), metadataSize = uint64_t(W(header.data() + 56));
    if (!count || count > 16384 || metadataSize < 64 + count * 80 || metadataSize > 16 * 1024 * 1024 ||
            metadataSize > uint64_t(info.st_size) || metadataSize % PAGE) {
        close(fd); error = "cache-data-index-invalid"; return nullptr;
    }
    std::vector<uint8_t> metadata(metadataSize - 64);
    if (!Read(fd, 64, metadata.data(), metadata.size()) ||
            Crc(metadata.data(), metadata.size()) != W(header.data() + 60)) {
        close(fd); error = "cache-data-index-crc-mismatch"; return nullptr;
    }
    auto index = std::make_shared<HmDataIndex>();
    index->path = path;
    index->device = device;
    index->inode = info.st_ino;
    index->fileBytes = info.st_size;
    index->modifiedNs = modifiedNs;
    index->preferred = Q(header.data() + 24);
    for (size_t i = 0; i < count; ++i) {
        const auto *p = metadata.data() + i * 80;
        const auto protection = Q(p + 24), initial = (protection >> 8) & 7;
        HmDataMapping mapping {Q(p), Q(p + 8), Q(p + 16), protection & 7, Q(p + 32), Q(p + 40),
            Q(p + 48), Q(p + 56), Q(p + 64), uint32_t(initial)};
        const auto tableFits = [metadataSize](uint64_t at, uint64_t entries, uint64_t width) {
            return at >= 64 && at <= metadataSize && entries <= (metadataSize - at) / width;
        };
        if (!mapping.size || mapping.start % PAGE || mapping.size % PAGE ||
            mapping.start >= span || mapping.size > span - mapping.start ||
            (i && index->mappings.back().start + index->mappings.back().size > mapping.start) ||
            protection & ~0x303ULL || initial & ~mapping.maximum ||
            mapping.dataOffset < metadataSize || mapping.dataOffset % PAGE ||
            mapping.dataOffset > index->fileBytes || mapping.size > index->fileBytes - mapping.dataOffset ||
            !tableFits(mapping.crcOffset, mapping.size / PAGE, 4) || Q(p + 72) ||
            (mapping.slidePage != 0 && mapping.slidePage != 4096 && mapping.slidePage != PAGE) ||
            (mapping.slidePage && (mapping.startsCount > mapping.size / mapping.slidePage ||
                !tableFits(mapping.startsOffset, mapping.startsCount, 2))) ||
            (!mapping.slidePage && (mapping.startsCount || mapping.startsOffset || mapping.valueAdd))) {
            close(fd); error = "cache-data-mapping-invalid"; return nullptr;
        }
        index->mappings.push_back(mapping);
    }
    if (info.st_size > 0) {
        void *mapped = mmap(nullptr, static_cast<size_t>(info.st_size), PROT_READ, MAP_SHARED, fd, 0);
        if (mapped != MAP_FAILED) {
            index->mapped = static_cast<const uint8_t *>(mapped);
            index->mappedSize = static_cast<size_t>(info.st_size);
            (void)madvise(mapped, static_cast<size_t>(metadataSize), MADV_WILLNEED);
        }
    }
    index->packFd = fd;
    std::lock_guard<std::mutex> lock(indexMutex);
    for (auto &entry : indexCache) {
        if (entry.path == path && entry.device == device && entry.inode == info.st_ino &&
                entry.bytes == index->fileBytes && entry.modifiedNs == modifiedNs &&
                entry.MatchesGuest(span, uuid, expectedPreferred)) {
            return entry.index;
        }
    }
    indexCache.erase(std::remove_if(indexCache.begin(), indexCache.end(),
        [path](const CachedIndex &entry) { return entry.path == path; }), indexCache.end());
    CachedIndex entry {path, device, index->inode, index->fileBytes, modifiedNs, index, span};
    std::memcpy(entry.uuid.data(), header.data() + 8, entry.uuid.size());
    indexCache.push_back(std::move(entry));
    return index;
}

bool HmDataPager::Attach(std::shared_ptr<const HmDataIndex> index, uint8_t *base,
    uint64_t span, Signer signer) {
    Reset();
    if (!index || index->mappings.empty() || !base) return false;
    if (!EnsureStagingPool()) {
        error_ = "cache-data-staging-pool-failed";
        return false;
    }
    if (!index->mapped && index->packFd < 0) {
        fd_ = OpenFile(index->path.c_str());
        if (fd_ < 0) {
            error_ = errno == ENOENT ? "cache-data-not-staged" : "cache-data-open-failed";
            return false;
        }
        struct stat info {};
        if (fstat(fd_, &info) || !S_ISREG(info.st_mode) ||
                uint64_t(info.st_dev) != index->device || info.st_ino != index->inode ||
                uint64_t(info.st_size) != index->fileBytes || ModifiedNs(info) != index->modifiedNs) {
            error_ = "cache-data-file-changed";
            return false;
        }
    }
    std::vector<Mapping> mappings;
    for (const auto &source : index->mappings) {
        if (source.start >= span || source.size > span - source.start) {
            error_ = "cache-data-mapping-invalid"; return false;
        }
        Mapping mapping {source.start, source.size, source.dataOffset, source.maximum,
            source.slidePage, source.valueAdd, source.startsOffset, source.startsCount,
            source.crcOffset, {}, {}};
        mapping.permissions.assign(mapping.size / PAGE, source.initialProtection);
        mapping.loaded.assign(mapping.size / PAGE, 0);
        mappings.push_back(std::move(mapping));
    }
    base_ = base; span_ = span; preferred_ = index->preferred; signer_ = signer;
    index_ = std::move(index);
    mappings_ = std::move(mappings);

    const HmPagerGlobalConfig cfg = GetGlobalConfig();
    clusterPages_ = clusterPagesOverride_ ? clusterPagesOverride_ : cfg.clusterPages;
    sparseMprotect_ = cfg.sparseMprotect;

    std::string dirCopy;
    {
        std::lock_guard<std::mutex> lock(gConfigMutex);
        dirCopy = gBackingDir;
    }

    // Foreground & boot-critical processes use atomic in-memory `memfd_create`
    // (zero flash open/pwrite/unlink I/O, 100% atomic multi-thread PTE swap),
    // while background daemons stay on disk-backed `tmpfile` for low-RSS reclaim.
    if (!ephemeralAnon_ && !isForeground_.load(std::memory_order_relaxed) && cfg.backingMode == HmPagerBackingMode::TempFile && !dirCopy.empty()) {
        const uint64_t seq = gBackingFileSeq.fetch_add(1, std::memory_order_relaxed) + 1;
        char nameBuf[96];
        std::snprintf(nameBuf, sizeof(nameBuf), "/hm_pager_%d_%llu.bin",
                      static_cast<int>(getpid()), static_cast<unsigned long long>(seq));
        std::string path = dirCopy + nameBuf;
        int tfd = open(path.c_str(), O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
        if (tfd >= 0) {
            if (ftruncate(tfd, static_cast<off_t>(span_)) == 0) {
                backingFd_ = tfd;
                backingIsTempFile_ = true;
                backingSparse_ = true;
                backingSize_ = span_;
                backingPath_ = std::move(path);
            } else {
                close(tfd);
                unlink(path.c_str());
            }
        }
    }

#ifdef __NR_memfd_create
    if (!ephemeralAnon_ && backingFd_ < 0) {
        backingFd_ = static_cast<int>(syscall(__NR_memfd_create, "hm_cache_data", 1U /* MFD_CLOEXEC */));
        if (backingFd_ >= 0) {
            backingIsTempFile_ = false;
            if (ftruncate(backingFd_, static_cast<off_t>(span_)) == 0) {
                backingSparse_ = true;
                backingSize_ = span_;
            } else {
                backingSparse_ = false;
                backingSize_ = 0;
            }
        }
    }
#endif

    if (backingFd_ >= 0) {
        static std::atomic<uint32_t> sBackingLogs {0};
        if (sBackingLogs.fetch_add(1, std::memory_order_relaxed) < 2) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                "HmDataPager backing=%{public}s fd=%{public}d sparse=%{public}d span=0x%{public}llx cluster=%{public}lluKB",
                backingIsTempFile_ ? "tmpfile" : "memfd",
                backingFd_, int(backingSparse_),
                static_cast<unsigned long long>(span_),
                static_cast<unsigned long long>((clusterPages_ * PAGE) >> 10));
        }
    }

    lastFaultSec_.store(MonotonicSec(), std::memory_order_relaxed);
    {
        std::lock_guard<std::mutex> lock(gPagersMutex);
        gActivePagers.push_back(this);
        registered_ = true;
    }
    return true;
}

bool HmDataPager::Open(const char *path, uint8_t *base, uint64_t span, const uint8_t *uuid, Signer signer,
    uint64_t expectedPreferred) {
    Reset();
    const char *error = "";
    auto index = OpenIndex(path, base, span, uuid, expectedPreferred, error);
    if (index && Attach(std::move(index), base, span, signer)) return true;
    const char *attachError = Error();
    Reset();
    error_ = error[0] ? error : attachError[0] ? attachError : "cache-data-open-failed";
    return false;
}

HmDataPager::Mapping *HmDataPager::Find(uint64_t address, uint64_t size) {
    if (!base_ || address < reinterpret_cast<uintptr_t>(base_)) return nullptr;
    const auto offset = address - reinterpret_cast<uintptr_t>(base_);
    auto found = std::upper_bound(mappings_.begin(), mappings_.end(), offset,
        [](uint64_t value, const Mapping &mapping) { return value < mapping.start; });
    if (found == mappings_.begin()) return nullptr;
    auto &m = *--found;
    if (size <= m.size && offset - m.start <= m.size - size) return &m;
    return nullptr;
}

bool HmDataPager::Contains(uint64_t address, uint64_t size) const {
    auto *self = const_cast<HmDataPager *>(this);
    if (!size) return self->Find(address, 0) != nullptr;
    while (size) {
        auto *m = self->Find(address, 1);
        if (!m) return false;
        const auto offset = address - reinterpret_cast<uintptr_t>(base_);
        if (m->loaded[(offset - m->start) / PAGE] == 3) return false;
        const auto step = std::min(size, PAGE - offset % PAGE);
        address += step; size -= step;
    }
    return true;
}

void HmDataPager::RegisterExecRange(uint64_t addr, uint64_t size) {
    if (!addr || !size) return;
    while (lock_.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
        asm volatile("yield" ::: "memory");
#endif
    }
    execRanges_.emplace_back(addr, size);
    lock_.clear(std::memory_order_release);
}

void HmDataPager::MarkLoaded(uint64_t offset, uint64_t size, uint8_t protection) {
    if (offset % PAGE || size % PAGE || offset > span_ || size > span_ - offset) return;
    auto begin = std::lower_bound(mappings_.begin(), mappings_.end(), offset,
        [](const Mapping &mapping, uint64_t value) { return mapping.start + mapping.size <= value; });
    for (auto it = begin; it != mappings_.end() && it->start < offset + size; ++it) {
        auto &m = *it;
        const auto start = std::max(offset, m.start), end = std::min(offset + size, m.start + m.size);
        if (end <= start) continue;
        for (auto i = (start - m.start) / PAGE; i < (end - m.start) / PAGE; ++i) {
            m.loaded[i] = protection & 4 ? 3 : 1; m.permissions[i] = protection;
        }
    }
}

bool HmDataPager::ReserveUnloaded(bool legacy) {
    if (!base_) return false;
    size_t runs = 0;
    // Do NOT eagerly map all ~250 zero-rebase `packFd` mappings upfront:
    // on MRT-AL10 that created ~250 `pack` VMAs + ~250 `anonNone` split VMAs
    // (~500 VMAs per process = 27,000 VMAs at 54 procs) for regions that most
    // daemons never touch. Instead, let `Load()` demand-map only touched clean
    // clusters from `packFd` via Level-0 `MAP_PRIVATE | MAP_FIXED`.
    if (legacy) {
        for (const auto &m : mappings_) {
            const size_t totalPages = m.loaded.size();
            size_t i = 0;
            while (i < totalPages) {
                while (i < totalPages && m.loaded[i] != 0) ++i;
                if (i >= totalPages) break;
                const size_t runStart = i;
                while (i < totalPages && m.loaded[i] == 0) ++i;
                const size_t runBytes = (i - runStart) * PAGE;
                auto *runAddr = base_ + m.start + runStart * PAGE;
                ++runs;
                if (mmap(runAddr, runBytes, PROT_NONE,
                         MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0) == MAP_FAILED) {
                    const int err = errno;
                    static std::atomic<uint32_t> sReserveErrLogs {0};
                    if (sReserveErrLogs.fetch_add(1, std::memory_order_relaxed) < 4) {
                        const size_t vmas = CountSelfVmas();
                        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosPager",
                            "ReserveUnloaded failed errno=%{public}d vmas=%{public}zu addr=%{public}p len=%{public}zu runs=%{public}zu mappings=%{public}zu",
                            err, vmas, static_cast<void *>(runAddr), runBytes, runs, mappings_.size());
                        LogSelfVmaBreakdown("reserve-fail");
                    }
                    error_ = "cache-data-reserve-failed";
                    return false;
                }
            }
        }
    }
    if (LogVmaOnReserveEnabled()) {
        static std::atomic<uint32_t> sReserveOkLogs {0};
        const uint32_t okIdx = sReserveOkLogs.fetch_add(1, std::memory_order_relaxed);
        if (okIdx == 0 || okIdx == 15) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                "ReserveUnloaded ok #%{public}u legacy=%{public}d mappings=%{public}zu runs=%{public}zu",
                okIdx, int(legacy), mappings_.size(), runs);
            LogSelfVmaBreakdown(okIdx == 0 ? "reserve-first" : "reserve-16th");
        }
    }
    return true;
}

bool HmDataPager::Load(Mapping &m, uint64_t index) {
    if (m.loaded[index]) return true;
    const auto loadT0 = std::chrono::steady_clock::now();
    struct LoadTimerGuard {
        std::chrono::steady_clock::time_point t0;
        ~LoadTimerGuard() {
            const auto us = static_cast<uint64_t>(
                std::chrono::duration_cast<std::chrono::microseconds>(
                    std::chrono::steady_clock::now() - t0).count());
            gLoadCalls.fetch_add(1, std::memory_order_relaxed);
            gLoadTotalUs.fetch_add(us, std::memory_order_relaxed);
        }
    } loadTimer {loadT0};
    const uint64_t totalPages = m.loaded.size();
    const uint8_t targetPerm = m.permissions[index];
    const int packFd = (index_ && index_->packFd >= 0) ? index_->packFd : fd_;
    const bool verifyCrc = VerifyDataPageCrcEnabled();

    // Whole-mapping lazy load for zero-rebase pure read-only mappings:
    // Untouched mappings consume 0 VMAs; once touched, map the whole mapping in
    // ONE single `packFd` VMA with 0 disk writes and 4 KiB hardware demand paging.
    const bool allowImmutablePack = !timeSharedMode_ || ((m.maximum & PROT_WRITE) == 0);
    if (allowImmutablePack && m.slidePage == 0 && targetPerm == PROT_READ && packFd >= 0 && !verifyCrc) {
        bool allUnloadedRo = true;
        for (size_t i = 0; i < totalPages; ++i) {
            if (m.loaded[i] != 0 || m.permissions[i] != PROT_READ) {
                allUnloadedRo = false;
                break;
            }
        }
        if (allUnloadedRo) {
            void *mappedAddr = mmap(base_ + m.start, static_cast<size_t>(m.size),
                PROT_READ, MAP_PRIVATE | MAP_FIXED, packFd, static_cast<off_t>(m.dataOffset));
            if (mappedAddr != MAP_FAILED) {
                std::fill(m.loaded.begin(), m.loaded.end(), 2);
                ++sharedCleanClusters_;
                RecordClusterStats(true, false, totalPages);
                pages_ += totalPages;
                if (recordHotClusters_) {
                    const uint32_t cur = gHotClusterCount.load(std::memory_order_relaxed);
                    if (cur < kMaxRecordedHotClusters) {
                        const uint32_t slot = gHotClusterCount.fetch_add(1, std::memory_order_relaxed);
                        if (slot < kMaxRecordedHotClusters) {
                            gHotClusterBuf[slot] = {
                                static_cast<uint32_t>(&m - mappings_.data()),
                                0U
                            };
                        }
                    }
                }
                return true;
            }
        }
    }

    const uint64_t kClusterPages =
        (totalPages <= 32) ? 32ULL : std::clamp<uint64_t>(clusterPages_, 1, kMaxClusterPages);

    const uint64_t alignedStart = index & ~(kClusterPages - 1);
    const uint64_t alignedEnd = std::min<uint64_t>(alignedStart + kClusterPages, totalPages);
    uint64_t clusterStart = index;
    while (clusterStart > alignedStart &&
           m.loaded[clusterStart - 1] == 0 &&
           m.permissions[clusterStart - 1] == targetPerm) {
        --clusterStart;
    }
    uint64_t clusterEnd = index + 1;
    while (clusterEnd < alignedEnd &&
           m.loaded[clusterEnd] == 0 &&
           m.permissions[clusterEnd] == targetPerm) {
        ++clusterEnd;
    }
    const uint64_t clusterCount = clusterEnd - clusterStart;
    const uint64_t clusterBytes = clusterCount * PAGE;
    auto *clusterAddr = base_ + m.start + clusterStart * PAGE;

    const uint8_t *mapped = index_ ? index_->mapped : nullptr;

    auto rangeHasRebase = [&](uint64_t startIdx, uint64_t endIdx, bool &outRebased) -> bool {
        outRebased = false;
        if (!m.slidePage) return true;
        for (uint64_t pIdx = startIdx; pIdx < endIdx && !outRebased; ++pIdx) {
            for (uint64_t sub = 0; sub < PAGE; sub += m.slidePage) {
                const auto slideIndex = (pIdx * PAGE + sub) / m.slidePage;
                if (slideIndex >= m.startsCount) continue;
                uint16_t start = 0xffff;
                if (mapped) {
                    std::memcpy(&start, mapped + m.startsOffset + slideIndex * 2, 2);
                } else if (!Read(packFd, m.startsOffset + slideIndex * 2, &start, 2)) {
                    error_ = "cache-data-chain-read-failed";
                    return false;
                }
                if (start != 0xffff) {
                    outRebased = true;
                    break;
                }
            }
        }
        return true;
    };

    bool anyRebased = false;
    if (!rangeHasRebase(clusterStart, clusterEnd, anyRebased)) {
        return false;
    }

    // Level 0: Direct file-backed MAP_PRIVATE | MAP_FIXED mapping for clean clusters.
    // In time-shared mode, any mapping that can ever be written MUST go through
    // per-process `backingFd_` (`MAP_SHARED`) so writes persist across slot swaps.
    bool mappedSharedClean = false;
    if (allowImmutablePack && !anyRebased && packFd >= 0 && !verifyCrc) {
        const off_t packOff = static_cast<off_t>(m.dataOffset + clusterStart * PAGE);
        void *mappedAddr = mmap(clusterAddr, static_cast<size_t>(clusterBytes),
            targetPerm, MAP_PRIVATE | MAP_FIXED, packFd, packOff);
        if (mappedAddr != MAP_FAILED) {
            mappedSharedClean = true;
        } else {
            const int err = errno;
            static std::atomic<uint32_t> sCleanMapErrLogs {0};
            if (sCleanMapErrLogs.fetch_add(1, std::memory_order_relaxed) < 4) {
                const size_t vmas = CountSelfVmas();
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosPager",
                    "Level-0 shared-clean mmap failed errno=%{public}d vmas=%{public}zu; falling back",
                    err, vmas);
            }
        }
    }

    bool mappedViaBacking = false;
    if (!mappedSharedClean) {
        StagingSlotGuard stagingGuard;
        uint8_t *stagingBase = stagingGuard.get();
        if (!stagingBase) {
            error_ = "cache-data-staging-missing";
            return false;
        }

        auto prepareChunk = [&](uint64_t chunkStartPage, uint64_t chunkPages) -> bool {
            const uint64_t chunkBytes = chunkPages * PAGE;
            uint8_t crcBuf[4 * kStagingChunkPages];
            if (verifyCrc) {
                if (mapped) {
                    std::memcpy(crcBuf, mapped + m.crcOffset + chunkStartPage * 4, chunkPages * 4);
                } else if (!Read(packFd, m.crcOffset + chunkStartPage * 4, crcBuf, chunkPages * 4)) {
                    error_ = "cache-data-crc-read-failed";
                    return false;
                }
            }
            if (mapped) {
                std::memcpy(stagingBase, mapped + m.dataOffset + chunkStartPage * PAGE, chunkBytes);
            } else if (!Read(packFd, m.dataOffset + chunkStartPage * PAGE, stagingBase, chunkBytes)) {
                error_ = "cache-data-page-read-failed";
                return false;
            }
            for (uint64_t k = 0; k < chunkPages; ++k) {
                const uint64_t pIdx = chunkStartPage + k;
                auto *staging = stagingBase + k * PAGE;
                auto *page = base_ + m.start + pIdx * PAGE;
                if (verifyCrc && Crc(staging, PAGE) != W(crcBuf + k * 4)) {
                    error_ = "cache-data-page-crc-mismatch";
                    return false;
                }
                if (anyRebased && m.slidePage) {
                    for (uint64_t sub = 0; sub < PAGE; sub += m.slidePage) {
                        const auto slideIndex = (pIdx * PAGE + sub) / m.slidePage;
                        if (slideIndex >= m.startsCount) continue;
                        uint16_t start = 0xffff;
                        if (mapped) {
                            std::memcpy(&start, mapped + m.startsOffset + slideIndex * 2, 2);
                        } else if (!Read(packFd, m.startsOffset + slideIndex * 2, &start, 2)) {
                            error_ = "cache-data-chain-read-failed";
                            return false;
                        }
                        if (start == 0xffff) continue;
                        uint64_t at = start;
                        while (true) {
                            if (at % 8 || at + 8 > m.slidePage) {
                                error_ = "cache-data-chain-outside-page";
                                return false;
                            }
                            auto *slot = staging + sub + at;
                            const auto slotFinalAddr = reinterpret_cast<uintptr_t>(page) + sub + at;
                            const auto raw = Q(slot);
                            const auto target = raw & ((1ULL << 34) - 1);
                            const bool auth = raw >> 63;
                            if ((!auth && ((raw >> 42) & 0x3ff)) || m.valueAdd > UINT64_MAX - target ||
                                m.valueAdd + target < preferred_) {
                                error_ = "cache-data-rebase-invalid";
                                return false;
                            }
                            uint64_t value = reinterpret_cast<uintptr_t>(base_) + m.valueAdd + target - preferred_;
                            if (auth) {
                                if (!signer_) {
                                    error_ = "cache-data-pac-signer-missing";
                                    return false;
                                }
                                const auto diversity = (raw >> 34) & 0xffff;
                                const auto modifier = raw & (1ULL << 50) ?
                                    ((slotFinalAddr & 0x0000ffffffffffffULL) | (diversity << 48)) : diversity;
                                value = signer_(value, modifier, raw & (1ULL << 51) ? 2 : 0);
                            } else {
                                value |= ((raw >> 34) & 255) << 56;
                            }
                            std::memcpy(slot, &value, 8);
                            const auto next = ((raw >> 52) & 0x7ff) * 8;
                            if (!next) break;
                            at += next;
                        }
                    }
                }
            }
            return true;
        };

        // Level 1: Publish entire cluster atomically via sparse TempFile (or memfd)
        // + single mmap(MAP_SHARED | MAP_FIXED). Chunked pwrite keeps staging RAM
        // bounded at 256 KiB even for 1–4 MiB clusters.
        if (backingFd_ >= 0) {
            uint64_t fileOff = 0;
            bool prepOk = true;
            if (backingSparse_) {
                fileOff = m.start + clusterStart * PAGE;
            } else {
                fileOff = backingSize_;
                if (ftruncate(backingFd_, static_cast<off_t>(backingSize_ + clusterBytes)) != 0) {
                    prepOk = false;
                } else {
                    backingSize_ += clusterBytes;
                }
            }
            if (prepOk) {
                for (uint64_t offPages = 0; offPages < clusterCount; offPages += kStagingChunkPages) {
                    const uint64_t chunkPages = std::min<uint64_t>(kStagingChunkPages, clusterCount - offPages);
                    if (!prepareChunk(clusterStart + offPages, chunkPages)) {
                        return false;
                    }
                    if (!PwriteAll(backingFd_, stagingBase, static_cast<size_t>(chunkPages * PAGE),
                                   static_cast<off_t>(fileOff + offPages * PAGE))) {
                        const int err = errno;
                        static std::atomic<uint32_t> sPwriteErrLogs {0};
                        if (sPwriteErrLogs.fetch_add(1, std::memory_order_relaxed) < 4) {
                            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosPager",
                                "Level-1 backing pwrite failed errno=%{public}d len=%{public}llu; demoting to anon",
                                err, static_cast<unsigned long long>(chunkPages * PAGE));
                        }
                        prepOk = false;
                        break;
                    }
                }
            }
            if (prepOk) {
                const bool useSparseMprot = backingSparse_ && !backingIsTempFile_ && sparseMprotect_;
                if (useSparseMprot && !m.sparseMemfdMapped) {
                    bool anyLoaded = false;
                    for (uint8_t st : m.loaded) {
                        if (st != 0) { anyLoaded = true; break; }
                    }
                    if (!anyLoaded) {
                        void *whole = mmap(base_ + m.start, static_cast<size_t>(m.size),
                            PROT_NONE, MAP_SHARED | MAP_FIXED, backingFd_, static_cast<off_t>(m.start));
                        if (whole != MAP_FAILED) {
                            m.sparseMemfdMapped = true;
                            gSparseMprotMaps.fetch_add(1, std::memory_order_relaxed);
                        }
                    }
                }
                if (m.sparseMemfdMapped) {
                    if (mprotect(clusterAddr, static_cast<size_t>(clusterBytes), targetPerm) == 0) {
                        mappedViaBacking = true;
                        m.backingTouched = true;
                        dirtySinceSync_.store(true, std::memory_order_release);
                        gSparseMprotHits.fetch_add(1, std::memory_order_relaxed);
                    }
                } else {
                    void *mappedAddr = mmap(clusterAddr, static_cast<size_t>(clusterBytes),
                        targetPerm, MAP_SHARED | MAP_FIXED, backingFd_, static_cast<off_t>(fileOff));
                    if (mappedAddr != MAP_FAILED) {
                        mappedViaBacking = true;
                        m.backingTouched = true;
                        dirtySinceSync_.store(true, std::memory_order_release);
                    } else {
                        const int err = errno;
                        static std::atomic<uint32_t> sMapErrLogs {0};
                        if (sMapErrLogs.fetch_add(1, std::memory_order_relaxed) < 4) {
                            const size_t vmas = CountSelfVmas();
                            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosPager",
                                "Level-1 backing mmap failed errno=%{public}d vmas=%{public}zu; demoting to anon",
                                err, vmas);
                        }
                    }
                }
            }
            if (!mappedViaBacking) {
                close(backingFd_);
                backingFd_ = -1;
                if (!backingPath_.empty()) {
                    unlink(backingPath_.c_str());
                    backingPath_.clear();
                }
                backingIsTempFile_ = false;
                backingSparse_ = false;
                backingSize_ = 0;
            }
        }
        if (!mappedViaBacking) {
            bool publishedAtomically = false;
#if defined(__linux__) || defined(__OHOS__)
            // Populate and protect a private anonymous mapping BEFORE publishing
            // it at `clusterAddr` via atomic `mremap(MREMAP_FIXED)`. Doing
            // `mprotect(RW)` or `mmap(MAP_FIXED)` followed by `memcpy` exposes
            // zero-filled or half-copied pages to sibling threads in the same
            // process (causing intermittent SpringBoard SIGSEGV on demotion).
            void *tmp = mmap(nullptr, static_cast<size_t>(clusterBytes),
                PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (tmp != MAP_FAILED) {
                bool copiedOk = true;
                auto *tmpBytes = static_cast<uint8_t *>(tmp);
                for (uint64_t offPages = 0; offPages < clusterCount; offPages += kStagingChunkPages) {
                    const uint64_t chunkPages = std::min<uint64_t>(kStagingChunkPages, clusterCount - offPages);
                    if (!prepareChunk(clusterStart + offPages, chunkPages)) {
                        munmap(tmp, static_cast<size_t>(clusterBytes));
                        return false;
                    }
                    std::memcpy(tmpBytes + offPages * PAGE, stagingBase, chunkPages * PAGE);
                }
                if (targetPerm != (PROT_READ | PROT_WRITE) &&
                    mprotect(tmp, static_cast<size_t>(clusterBytes), targetPerm) != 0) {
                    copiedOk = false;
                }
                if (copiedOk) {
                    void *remapped = mremap(tmp, static_cast<size_t>(clusterBytes),
                        static_cast<size_t>(clusterBytes),
                        MREMAP_MAYMOVE | MREMAP_FIXED, clusterAddr);
                    if (remapped == clusterAddr) {
                        publishedAtomically = true;
                    } else {
                        munmap(tmp, static_cast<size_t>(clusterBytes));
                    }
                } else {
                    munmap(tmp, static_cast<size_t>(clusterBytes));
                }
            }
#endif
            if (!publishedAtomically) {
                if (m.sparseMemfdMapped) {
                    if (mmap(clusterAddr, clusterBytes, PROT_READ | PROT_WRITE,
                             MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == MAP_FAILED) {
                        const int err = errno;
                        static std::atomic<uint32_t> sMapErrLogs {0};
                        if (sMapErrLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
                            const size_t vmas = CountSelfVmas();
                            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosPager",
                                "Load anon mmap(RW) failed errno=%{public}d vmas=%{public}zu addr=%{public}p len=%{public}llu",
                                err, vmas, static_cast<void *>(clusterAddr), static_cast<unsigned long long>(clusterBytes));
                        }
                        error_ = "cache-data-page-map-failed";
                        return false;
                    }
                } else if (mprotect(clusterAddr, clusterBytes, PROT_READ | PROT_WRITE)) {
                    const int err = errno;
                    static std::atomic<uint32_t> sMapErrLogs {0};
                    if (sMapErrLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
                        const size_t vmas = CountSelfVmas();
                        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosPager",
                            "Load mprotect(RW) failed errno=%{public}d vmas=%{public}zu addr=%{public}p len=%{public}llu",
                            err, vmas, static_cast<void *>(clusterAddr), static_cast<unsigned long long>(clusterBytes));
                    }
                    error_ = "cache-data-page-map-failed";
                    return false;
                }
                for (uint64_t offPages = 0; offPages < clusterCount; offPages += kStagingChunkPages) {
                    const uint64_t chunkPages = std::min<uint64_t>(kStagingChunkPages, clusterCount - offPages);
                    if (!prepareChunk(clusterStart + offPages, chunkPages)) {
                        return false;
                    }
                    std::memcpy(clusterAddr + offPages * PAGE, stagingBase, chunkPages * PAGE);
                }
                if (targetPerm != (PROT_READ | PROT_WRITE) &&
                    mprotect(clusterAddr, clusterBytes, targetPerm)) {
                    error_ = "cache-data-page-protection-failed";
                    return false;
                }
            }
        }
    }

    if (mappedSharedClean) {
        ++sharedCleanClusters_;
    } else if (mappedViaBacking) {
        ++rebasedMemfdClusters_;
    } else {
        ++anonFallbackClusters_;
    }
    RecordClusterStats(mappedSharedClean, mappedViaBacking, clusterCount);
    for (uint64_t pIdx = clusterStart; pIdx < clusterEnd; ++pIdx) {
        m.loaded[pIdx] = 2;
    }
    pages_ += clusterCount;
    if (recordHotClusters_) {
        const uint32_t cur = gHotClusterCount.load(std::memory_order_relaxed);
        if (cur < kMaxRecordedHotClusters) {
            const uint32_t slot = gHotClusterCount.fetch_add(1, std::memory_order_relaxed);
            if (slot < kMaxRecordedHotClusters) {
                gHotClusterBuf[slot] = {
                    static_cast<uint32_t>(&m - mappings_.data()),
                    static_cast<uint32_t>(clusterStart)
                };
            }
        }
    }
    return true;
}

bool HmDataPager::Fault(uint64_t address) {
    struct SpinGuard {
        std::atomic_flag &flag;
        explicit SpinGuard(std::atomic_flag &f) : flag(f) {
            while (flag.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
                asm volatile("yield" ::: "memory");
#endif
            }
        }
        ~SpinGuard() { flag.clear(std::memory_order_release); }
    } guard(lock_);
    auto *m = Find(address, 1);
    if (!m) return false;
    const auto index = (address - reinterpret_cast<uintptr_t>(base_) - m->start) / PAGE;
    if (!m->permissions[index]) return false;
    static thread_local uint64_t lastConcurrentRetryPage = 0;
    const uint64_t pageAddr = reinterpret_cast<uintptr_t>(base_) + m->start + index * PAGE;
    if (m->loaded[index]) {
        if (lastConcurrentRetryPage != pageAddr) {
            lastConcurrentRetryPage = pageAddr;
            return true;
        }
        return false;
    }
    lastConcurrentRetryPage = 0;
    lastFaultSec_.store(MonotonicSec(), std::memory_order_relaxed);
    return Load(*m, index);
}

bool HmDataPager::Access(uint64_t address, uint64_t size, uint8_t protection) {
    while (lock_.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
        asm volatile("yield" ::: "memory");
#endif
    }
    struct Unlock {
        std::atomic_flag &flag;
        ~Unlock() { flag.clear(std::memory_order_release); }
    } unlock {lock_};
    if (!Contains(address, size)) return false;
    while (size) {
        auto *m = Find(address, 1);
        const auto index = (address - reinterpret_cast<uintptr_t>(base_) - m->start) / PAGE;
        if ((m->permissions[index] & protection) != protection || !Load(*m, index)) return false;
        const auto step = std::min(size, PAGE - (address - reinterpret_cast<uintptr_t>(base_)) % PAGE);
        address += step; size -= step;
    }
    return true;
}

uint32_t HmDataPager::Protect(uint64_t address, uint64_t size, uint32_t protection) {
    while (lock_.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
        asm volatile("yield" ::: "memory");
#endif
    }
    struct Unlock {
        std::atomic_flag &flag;
        ~Unlock() { flag.clear(std::memory_order_release); }
    } unlock {lock_};
    if (!Contains(address, size) || address % PAGE || size % PAGE) return 1;
    for (auto at = address; at < address + size; at += PAGE) if (protection & ~Find(at, 1)->maximum) return 2;
    for (auto at = address; at < address + size; ) {
        auto *m = Find(at, 1);
        const auto index = (at - reinterpret_cast<uintptr_t>(base_) - m->start) / PAGE;
        if (!m->loaded[index]) {
            m->permissions[index] = protection;
            at += PAGE;
            continue;
        }
        uint64_t runEnd = at + PAGE;
        while (runEnd < address + size) {
            auto *nm = Find(runEnd, 1);
            const auto nidx = (runEnd - reinterpret_cast<uintptr_t>(base_) - nm->start) / PAGE;
            if (!nm->loaded[nidx]) break;
            runEnd += PAGE;
        }
        if (mprotect(reinterpret_cast<void *>(at), static_cast<size_t>(runEnd - at), protection)) {
            const int err = errno;
            static std::atomic<uint32_t> sProtErrLogs {0};
            if (sProtErrLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
                const size_t vmas = CountSelfVmas();
                OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosPager",
                    "Protect mprotect failed errno=%{public}d vmas=%{public}zu addr=0x%{public}llx len=0x%{public}llx prot=%{public}u",
                    err, vmas, static_cast<unsigned long long>(at),
                    static_cast<unsigned long long>(runEnd - at), protection);
            }
            return 2;
        }
        for (auto p = at; p < runEnd; p += PAGE) {
            auto *pm = Find(p, 1);
            const auto pidx = (p - reinterpret_cast<uintptr_t>(base_) - pm->start) / PAGE;
            pm->permissions[pidx] = protection;
        }
        at = runEnd;
    }
    return 0;
}

namespace {
std::atomic<uint64_t> gTimeShareSwaps {0};
std::atomic<uint64_t> gTimeShareSwapUs {0};
std::atomic<uint64_t> gTimeShareSwapMaps {0};
} // namespace

void HmDataPager::SetTimeShared(bool enabled) {
    timeSharedMode_ = enabled;
    if (enabled) {
        ephemeralAnon_ = false;
    }
}

void HmDataPager::GetTimeShareStats(uint64_t &swaps, uint64_t &totalUs, uint64_t &maps) {
    swaps = gTimeShareSwaps.load(std::memory_order_relaxed);
    totalUs = gTimeShareSwapUs.load(std::memory_order_relaxed);
    maps = gTimeShareSwapMaps.load(std::memory_order_relaxed);
}

bool HmDataPager::RegisterExtraWritable(uint64_t offset, uint64_t size, int fd,
    uint64_t fileOffset, uint64_t filesz, uint32_t prot) {
    if (!base_ || backingFd_ < 0 || !backingSparse_ || size == 0 || offset + size > span_) return false;
    // Write initial bytes (file contents + zero BSS) into backingFd_ at `offset`.
    std::vector<uint8_t> buf(static_cast<size_t>(std::min<uint64_t>(size, 256 * 1024)), 0);
    uint64_t pos = 0;
    while (pos < size) {
        const size_t chunk = static_cast<size_t>(std::min<uint64_t>(buf.size(), size - pos));
        if (fd >= 0 && pos < filesz) {
            const size_t readLen = static_cast<size_t>(std::min<uint64_t>(chunk, filesz - pos));
            if (!Read(fd, fileOffset + pos, buf.data(), readLen)) return false;
            if (readLen < chunk) std::memset(buf.data() + readLen, 0, chunk - readLen);
        } else {
            std::memset(buf.data(), 0, chunk);
        }
        if (!PwriteAll(backingFd_, buf.data(), chunk, static_cast<off_t>(offset + pos))) return false;
        pos += chunk;
    }
    if (mmap(base_ + offset, static_cast<size_t>(size), static_cast<int>(prot),
             MAP_SHARED | MAP_FIXED, backingFd_, static_cast<off_t>(offset)) == MAP_FAILED) {
        return false;
    }
    extraWritables_.push_back({offset, size, prot});
    return true;
}

void HmDataPager::WipeSlot() {
    if (!base_) return;
    for (auto &m : mappings_) {
        bool anyLoaded = m.backingTouched || m.sparseMemfdMapped;
        if (!anyLoaded) {
            for (uint8_t st : m.loaded) {
                if (st == 2) { anyLoaded = true; break; }
            }
        }
        if (!anyLoaded) continue;
        (void)mmap(base_ + m.start, static_cast<size_t>(m.size), PROT_NONE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0);
        m.sparseMemfdMapped = false;
    }
    for (const auto &ew : extraWritables_) {
        (void)mmap(base_ + ew.start, static_cast<size_t>(ew.size), PROT_NONE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0);
    }
}

bool HmDataPager::SwapInFrom(HmDataPager *prev) {
    if (prev == this) return true;
    if (!base_ || backingFd_ < 0 || !backingSparse_) return false;
    const auto t0 = std::chrono::steady_clock::now();
    size_t mapOps = 0;
    const size_t n = mappings_.size();
    for (size_t i = 0; i < n; ++i) {
        auto &curM = mappings_[i];
        const bool curTouched = curM.backingTouched;
        const bool prevTouched = (prev && i < prev->mappings_.size()) ? prev->mappings_[i].backingTouched : false;
        if (!curTouched && !prevTouched) continue;
        if (curTouched) {
            void *addr = base_ + curM.start;
            if (mmap(addr, static_cast<size_t>(curM.size), PROT_NONE,
                     MAP_SHARED | MAP_FIXED, backingFd_, static_cast<off_t>(curM.start)) == MAP_FAILED) {
                return false;
            }
            curM.sparseMemfdMapped = true;
            ++mapOps;
            const size_t totalPages = curM.loaded.size();
            size_t p = 0;
            while (p < totalPages) {
                while (p < totalPages && curM.loaded[p] == 0) ++p;
                if (p >= totalPages) break;
                const uint8_t perm = curM.permissions[p];
                const size_t runStart = p;
                while (p < totalPages && curM.loaded[p] != 0 && curM.permissions[p] == perm) ++p;
                if (perm != PROT_NONE) {
                    if (mprotect(base_ + curM.start + runStart * PAGE,
                                 (p - runStart) * PAGE, perm) != 0) {
                        return false;
                    }
                    ++mapOps;
                }
            }
        } else {
            if (mmap(base_ + curM.start, static_cast<size_t>(curM.size), PROT_NONE,
                     MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0) == MAP_FAILED) {
                return false;
            }
            curM.sparseMemfdMapped = false;
            ++mapOps;
        }
    }
    for (const auto &ew : extraWritables_) {
        if (mmap(base_ + ew.start, static_cast<size_t>(ew.size), static_cast<int>(ew.prot),
                 MAP_SHARED | MAP_FIXED, backingFd_, static_cast<off_t>(ew.start)) == MAP_FAILED) {
            return false;
        }
        ++mapOps;
    }
    const auto us = static_cast<uint64_t>(
        std::chrono::duration_cast<std::chrono::microseconds>(
            std::chrono::steady_clock::now() - t0).count());
    const uint64_t count = gTimeShareSwaps.fetch_add(1, std::memory_order_relaxed) + 1;
    const uint64_t sumUs = gTimeShareSwapUs.fetch_add(us, std::memory_order_relaxed) + us;
    const uint64_t sumMaps = gTimeShareSwapMaps.fetch_add(mapOps, std::memory_order_relaxed) + mapOps;
    if (count == 1 || count == 10 || count == 100 || (count % 500) == 0) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
            "TimeShareSwap #%{public}llu curUs=%{public}llu avgUs=%{public}llu maps=%{public}zu avgMaps=%{public}llu",
            static_cast<unsigned long long>(count),
            static_cast<unsigned long long>(us),
            static_cast<unsigned long long>(sumUs / count),
            mapOps,
            static_cast<unsigned long long>(sumMaps / count));
    }
    return true;
}
