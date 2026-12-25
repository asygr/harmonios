#pragma once
#include <atomic>
#include <cstdint>
#include <memory>
#include <string>
#include <vector>

struct HmDataMapping {
    uint64_t start, size, dataOffset, maximum, slidePage, valueAdd;
    uint64_t startsOffset, startsCount, crcOffset;
    uint32_t initialProtection;
};

// Every session retains private permissions, loaded-page state and mappings.
struct HmDataIndex {
    std::string path;
    std::vector<HmDataMapping> mappings;
    uint64_t device = 0, inode = 0, fileBytes = 0, modifiedNs = 0;
    uint64_t preferred = 0;
    const uint8_t *mapped = nullptr;
    size_t mappedSize = 0;
    int packFd = -1;
    ~HmDataIndex();
};

enum class HmPagerBackingMode : uint8_t {
    Memfd = 0,
    TempFile = 1,
};

enum class HmPagerReclaimMode : uint8_t {
    None = 0,
    Cold = 1,
    Pageout = 2,
    Adaptive = 3,
};

struct HmPagerGlobalConfig {
    HmPagerBackingMode backingMode = HmPagerBackingMode::Memfd;
    HmPagerReclaimMode reclaimMode = HmPagerReclaimMode::Adaptive;
    uint64_t clusterPages = 8; // 8 * 16 KiB = 128 KiB (fast cold boot; bg daemons override to 16 = 256 KiB)
    uint64_t reclaimBudgetMb = 128;
    uint64_t coldIdleSec = 4;
    bool sparseMprotect = true;
};

struct HmHotCluster {
    uint32_t mappingIdx = 0;
    uint32_t clusterStartPage = 0;
};

struct HmSharedTextRange {
    uint64_t start = 0;         // Cache offset (or VA, normalized against preferred)
    uint64_t end = 0;           // Exclusive end
    uint64_t compactOffset = 0; // Offset inside compact per-process private data slot
    bool hasCompactOffset = false;
    bool isConstData = false;   // True for __DATA_CONST / __AUTH_CONST (read-only metadata)
};

struct HmSharedTextLayout {
    bool enabled = false;
    bool roConstMirrorRequired = false;
    uint64_t globalTextBase = 0;
    uint64_t nominalDataBase = 0;
    uint64_t privateDataSpan = 0;
    uint16_t tlsDeltaX18Offset = 0x0ff0;
    std::string stubMode;
    std::vector<HmSharedTextRange> privateDataRanges;
    std::vector<HmSharedTextRange> shareableDataConstRanges;
};

struct HmSharedTextDomainConfig {
    uint8_t *sharedTextBase = nullptr;  // Global immutable __TEXT (+ shareable __DATA_CONST) base
    uint8_t *privateDataBase = nullptr; // Per-process private __DATA slot base
    size_t privateDataSize = 0;         // Byte size of privateDataBase slot
    uint64_t nominalDataOffset = 0;     // Cache offset mapped to privateDataBase when !hasCompactOffset
    std::vector<HmSharedTextRange> privateDataRanges;
    std::vector<HmSharedTextRange> shareableDataConstRanges;
};

// Parses optional `sharedTextLayout` from `package.json`.
// Returns false cleanly when missing or invalid (legacy ioscache fallback).
bool hm_load_shared_text_layout_json(const std::string &packageJsonPath,
    HmSharedTextLayout &out);

// Only non-executable pages inside the signed ELF's cache reservation are
// admitted. Open/mark/reset run outside guest execution; fault/access/protect
// allocate no memory and take no host allocator locks.
class HmDataPager {
public:
    using Signer = uint64_t (*)(uint64_t, uint64_t, uint32_t);
    ~HmDataPager();
    static std::shared_ptr<const HmDataIndex> OpenIndex(const char *path, uint8_t *base,
        uint64_t span, const uint8_t *uuid, uint64_t expectedPreferred, const char *&error);
    bool Attach(std::shared_ptr<const HmDataIndex>, uint8_t *base, uint64_t span,
        Signer signer);
    HmDataPager() = default;
    HmDataPager(const HmDataPager &) = delete;
    HmDataPager &operator=(const HmDataPager &) = delete;

    static constexpr uint64_t kMaxClusterPages = 256;      // 4 MiB (256 * 16 KiB)
    static constexpr uint64_t kStagingChunkPages = 16;     // 256 KiB pooled chunk

    static void ConfigureGlobal(const HmPagerGlobalConfig &cfg);
    static HmPagerGlobalConfig GetGlobalConfig();
    static void LoadExperimentConfig(const std::string &cfgPath);
    static void SetBackingDir(const std::string &dir);
    static void StartReclaimThread();
    static void StopReclaimThread();

    static void LogGlobalMemStats(int round, size_t liveProcs);
    static uint64_t CurrentVmRssMb();
    static uint64_t CurrentPssMb();
    static uint64_t CurrentMemAvailMb();
    static size_t CachedSelfVmaCount(bool backgroundSweep = false);
    static void NotifyUserInteraction(uint64_t quietMs = 2500);
    static bool IsInInteractionQuietWindow();
    static void ReclaimGlobalIfNeeded(size_t targetVmaLimit = 36000, uint64_t targetVmRssMb = 1800);
    static uint64_t ReclaimRssEmergency(uint64_t targetVmRssMb = 3400);

    void SetClusterPages(uint64_t pages);
    void SetEphemeralAnon(bool ephemeral);
    void SetForeground(bool foreground);
    void SetRecordHotClusters(bool record);
    bool IsAttached() const { return base_ != nullptr && index_ != nullptr; }
    static size_t RecordedHotClusterCount();
    static std::vector<HmHotCluster> SnapshotHotClusters(size_t maxCount = 512);
    static bool LoadHotClustersFromDisk(const std::string &path);
    static bool SaveHotClustersToDisk(const std::string &path);
    size_t PrewarmClusters(const std::vector<HmHotCluster> &clusters);
    bool Open(const char *path, uint8_t *base, uint64_t span, const uint8_t *uuid, Signer signer,
        uint64_t expectedPreferred = 0);
    // Enables dual-domain Shared-TEXT / Private-DATA rebasing & mapping on an
    // attached pager. Rebases targeting PrivateData resolve to `privateDataBase`
    // (using compacted range offsets when provided); rebases targeting SharedText
    // resolve to `sharedTextBase`. Legacy caches simply never call this.
    bool ConfigureSharedText(const HmSharedTextDomainConfig &cfg);
    bool IsSharedTextMode() const { return sharedTextMode_; }
    bool IsPrivateDataOffset(uint64_t cacheOffset, uint64_t *outCompactOffset = nullptr) const noexcept;
    uint64_t ResolveRebaseTarget(uint64_t targetCacheOffset) const noexcept;
    uint8_t *SharedTextBase() const { return sharedTextBase_; }
    uint8_t *PrivateDataBase() const { return privateDataBase_; }
    void Reset();
    void MarkLoaded(uint64_t offset, uint64_t size, uint8_t protection);
    void RegisterExecRange(uint64_t addr, uint64_t size);
    bool ReserveUnloaded(bool legacy = true);
    bool Contains(uint64_t address, uint64_t size) const;
    bool Fault(uint64_t address);
    bool Access(uint64_t address, uint64_t size, uint8_t protection);
    uint32_t Protect(uint64_t address, uint64_t size, uint32_t protection);
    uint64_t Pages() const { return pages_; }
    uint64_t SharedCleanClusters() const { return sharedCleanClusters_; }
    uint64_t RebasedMemfdClusters() const { return rebasedMemfdClusters_; }
    uint64_t AnonFallbackClusters() const { return anonFallbackClusters_; }
    const char *Error() const { return error_; }
private:
    struct Mapping {
        uint64_t start, size, dataOffset, maximum, slidePage, valueAdd, startsOffset, startsCount, crcOffset;
        std::vector<uint8_t> permissions, loaded;
        bool sparseMemfdMapped = false;
        uint8_t *runtimeBase = nullptr;
        bool isPrivateData = false;
    };
    struct ReclaimRun {
        uint8_t *addr = nullptr;
        size_t len = 0;
        bool zeroRebaseRo = false;
    };
    uint8_t *MappingRuntimeBase(const Mapping &m) const noexcept {
        return sharedTextMode_ ? m.runtimeBase : (base_ + m.start);
    }
    void RecomputeSharedTextMappings();
    bool TryFaultSharedTextNominalConst(uint64_t address);
    Mapping *Find(uint64_t address, uint64_t size);
    bool Load(Mapping &mapping, uint64_t index);
    size_t ReclaimPagesBg(int advice, size_t maxBytes, bool allowSync, bool &completedSweep);
    static void RunReclaimTick(size_t &rrCursor, int64_t &prevMajFlt, uint64_t &prevTickSec);
    void WaitReclaimIdle();

    int fd_ = -1;
    int backingFd_ = -1;
    bool backingIsTempFile_ = false;
    bool backingSparse_ = false;
    uint64_t backingSize_ = 0;
    std::string backingPath_;

    uint8_t *base_ = nullptr;
    uint64_t span_ = 0, preferred_ = 0, pages_ = 0, clusterPages_ = 8, clusterPagesOverride_ = 0;
    bool ephemeralAnon_ = false;
    bool recordHotClusters_ = false;
    uint64_t sharedCleanClusters_ = 0, rebasedMemfdClusters_ = 0, anonFallbackClusters_ = 0;
    Signer signer_ = nullptr;
    std::shared_ptr<const HmDataIndex> index_;
    const char *error_ = "";
    std::vector<Mapping> mappings_;
    std::vector<std::pair<uintptr_t, size_t>> privateMappingIndex_;
    std::vector<std::pair<uint64_t, uint64_t>> execRanges_;
    bool sharedTextMode_ = false;
    uint8_t *sharedTextBase_ = nullptr;
    uint8_t *privateDataBase_ = nullptr;
    size_t privateDataSize_ = 0;
    uint64_t nominalDataOffset_ = 0;
    std::vector<HmSharedTextRange> privateDataRanges_;
    std::vector<HmSharedTextRange> shareableDataConstRanges_;
    std::atomic<uint64_t> lastExecTrimSec_ {0};

    std::atomic<bool> isForeground_ {false};
    std::atomic<uint64_t> lastFaultSec_ {0};
    std::atomic<uint64_t> lastReclaimedSec_ {0};
    std::atomic<bool> dirtySinceSync_ {false};
    std::atomic<bool> closing_ {false};
    std::atomic<int> inReclaim_ {0};
    size_t reclaimMappingCursor_ = 0;
    bool registered_ = false;
    std::atomic_flag lock_ = ATOMIC_FLAG_INIT;
};
