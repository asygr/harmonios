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

constexpr uint64_t kReclaimEmergencyRssMb = 2950;

// Use the actual interval between successful samples, including subsecond ticks.
constexpr uint64_t ReclaimMajorFaultsPerSec(int64_t previous, int64_t current,
    uint64_t previousMs, uint64_t nowMs) {
    if (current <= previous || nowMs <= previousMs) return 0;
    return static_cast<uint64_t>(current - previous) * 1000 / (nowMs - previousMs);
}

// Pure adaptive reclaim policy for HarmonyOS hosts where RSS_THRESHOLD_KILLER
// can terminate a foreground process around 3.6-3.8 GB total RSS.
// Reclaims only clean/flushed pager pages (MADV_PAGEOUT) without killing guest
// processes, keeping background apps and SpringBoard scene state intact.
struct HmReclaimPlan {
    bool skip = false;
    int pressure = 0;
    bool emergency = false;
    uint64_t budgetMb = 0;
    uint64_t idleThresholdSec = 4;
    uint64_t minRecIntervalSec = 20;
};

constexpr HmReclaimPlan EvaluateReclaimPlan(uint64_t vmRssMb, uint64_t pssMb, uint64_t memAvailMb,
    HmPagerReclaimMode mode, uint64_t cfgBudgetMb, uint64_t cfgColdIdleSec, uint64_t majFltPerSec = 0) {
    HmReclaimPlan plan;
    if (mode == HmPagerReclaimMode::None) { plan.skip = true; return plan; }
    plan.emergency = vmRssMb >= kReclaimEmergencyRssMb;
    if (mode != HmPagerReclaimMode::Adaptive) {
        plan.pressure = plan.emergency ? 2 : 1;
        plan.budgetMb = plan.emergency ? 768 : cfgBudgetMb;
        plan.idleThresholdSec = plan.emergency ? 0 : cfgColdIdleSec;
        plan.minRecIntervalSec = plan.emergency ? 1 : 20;
        return plan;
    }
    if (!plan.emergency && vmRssMb < 2050 && pssMb < 1200 && memAvailMb > 1100) {
        plan.skip = true;
        return plan;
    }
    if (plan.emergency) {
        plan.pressure = 2;
        plan.budgetMb = 768;
        plan.idleThresholdSec = 0;
        plan.minRecIntervalSec = 1;
    } else if (vmRssMb >= 2650 || pssMb >= 1700 || (memAvailMb <= 900 && vmRssMb >= 2000)) {
        plan.pressure = 2;
        plan.budgetMb = 384;
        plan.idleThresholdSec = 1;
        plan.minRecIntervalSec = 3;
    } else if (vmRssMb >= 2250 || pssMb >= 1400 || (memAvailMb <= 1300 && vmRssMb >= 1900)) {
        plan.pressure = 1;
        plan.budgetMb = cfgBudgetMb > 192 ? cfgBudgetMb : 192;
        plan.idleThresholdSec = 2;
        plan.minRecIntervalSec = 5;
    } else {
        plan.pressure = 0;
        plan.budgetMb = (cfgBudgetMb / 2) > 48 ? (cfgBudgetMb / 2) : 48;
        plan.idleThresholdSec = cfgColdIdleSec > 4 ? cfgColdIdleSec : 4;
        plan.minRecIntervalSec = 20;
    }
    // Only adaptive budgets respond to refault pressure. Fixed modes returned above.
    if (!plan.emergency && majFltPerSec > 2000) plan.budgetMb /= 2;
    return plan;
}

struct HmHotCluster {
    uint32_t mappingIdx = 0;
    uint32_t clusterStartPage = 0;
};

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
    static uint64_t CurrentVmRssMb(uint64_t *fileMb = nullptr);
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
    void SetTimeShared(bool enabled);
    bool IsTimeShared() const { return timeSharedMode_; }
    // Swap the shared VA slot's __DATA PTEs from `prev` (which may be nullptr)
    // to `this`. Caller MUST hold the slot's exclusive execution mutex so no
    // guest thread in this slot is executing.
    bool SwapInFrom(HmDataPager *prev);
    void WipeSlot();
    // Copy initial bytes of any ELF PF_W PT_LOAD segment not covered by
    // cache-data.pack into backingFd_ so it is isolated per process across swaps.
    bool RegisterExtraWritable(uint64_t offset, uint64_t size, int fd,
        uint64_t fileOffset, uint64_t filesz, uint32_t prot);
    static void GetTimeShareStats(uint64_t &swaps, uint64_t &totalUs, uint64_t &maps);
    bool IsAttached() const { return base_ != nullptr && index_ != nullptr; }
    static size_t RecordedHotClusterCount();
    static std::vector<HmHotCluster> SnapshotHotClusters(size_t maxCount = 512);
    static bool LoadHotClustersFromDisk(const std::string &path);
    static bool SaveHotClustersToDisk(const std::string &path);
    size_t PrewarmClusters(const std::vector<HmHotCluster> &clusters);
    bool Open(const char *path, uint8_t *base, uint64_t span, const uint8_t *uuid, Signer signer,
        uint64_t expectedPreferred = 0);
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
        bool backingTouched = false;
    };
    struct ReclaimRun {
        uint8_t *addr = nullptr;
        size_t len = 0;
        bool zeroRebaseRo = false;
    };
    Mapping *Find(uint64_t address, uint64_t size);
    bool Load(Mapping &mapping, uint64_t index);
    size_t ReclaimPagesBg(int advice, size_t maxBytes, bool allowSync, bool &completedSweep);
    static void RunReclaimTick(size_t &rrCursor, int64_t &prevMajFlt, uint64_t &prevTickMs);
    void WaitReclaimIdle();

    int fd_ = -1;
    int backingFd_ = -1;
    bool backingIsTempFile_ = false;
    bool backingSparse_ = false;
    bool sparseMprotect_ = true;
    uint64_t backingSize_ = 0;
    std::string backingPath_;

    uint8_t *base_ = nullptr;
    uint64_t span_ = 0, preferred_ = 0, pages_ = 0, clusterPages_ = 8, clusterPagesOverride_ = 0;
    bool ephemeralAnon_ = false;
    bool recordHotClusters_ = false;
    bool timeSharedMode_ = false;
    uint64_t sharedCleanClusters_ = 0, rebasedMemfdClusters_ = 0, anonFallbackClusters_ = 0;
    Signer signer_ = nullptr;
    std::shared_ptr<const HmDataIndex> index_;
    const char *error_ = "";
    struct ExtraWritable {
        uint64_t start = 0;
        uint64_t size = 0;
        uint32_t prot = 0;
    };
    std::vector<Mapping> mappings_;
    std::vector<ExtraWritable> extraWritables_;
    std::vector<std::pair<uint64_t, uint64_t>> execRanges_;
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
