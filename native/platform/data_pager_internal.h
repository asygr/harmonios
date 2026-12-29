#pragma once
#include "data_pager.h"
#include "hm_log.h"
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <mutex>
#include <string>
#include <vector>

#ifndef MADV_DONTNEED
#define MADV_DONTNEED 4
#endif
#ifndef MADV_COLD
#define MADV_COLD 20
#endif
#ifndef MADV_PAGEOUT
#define MADV_PAGEOUT 21
#endif

namespace harmonios::data_pager_internal {

constexpr uint64_t PAGE = 0x4000;
constexpr size_t kStagingPoolSlots = 16;
constexpr size_t kStagingSlotBytes = HmDataPager::kStagingChunkPages * PAGE; // 256 KiB
constexpr size_t kMaxRecordedHotClusters = 1024;

// Core configuration & active pager registry (defined in data_pager.cpp)
extern std::mutex gConfigMutex;
extern HmPagerGlobalConfig gPagerConfig;
extern std::string gBackingDir;
extern std::atomic<uint64_t> gBackingFileSeq;

extern std::mutex gPagersMutex;
extern std::vector<HmDataPager *> gActivePagers;

extern HmHotCluster gHotClusterBuf[kMaxRecordedHotClusters];
extern std::atomic<uint32_t> gHotClusterCount;

// Reclaim counters & quiet window (defined in data_pager_reclaim.cpp)
extern std::atomic<uint64_t> gBgReclaimedBytes;
extern std::atomic<uint64_t> gBgReclaimRounds;
extern std::atomic<uint64_t> gBgReclaimLastMs;
extern std::atomic<uint64_t> gExecTrimRuns;
extern std::atomic<uint64_t> gReclaimQuietUntilMs;

// Cluster & fault counters (defined in data_pager_stats.cpp)
extern std::atomic<uint64_t> gSharedCleanClusters;
extern std::atomic<uint64_t> gSharedCleanPages;
extern std::atomic<uint64_t> gRebasedMemfdClusters;
extern std::atomic<uint64_t> gRebasedMemfdPages;
extern std::atomic<uint64_t> gAnonFallbackClusters;
extern std::atomic<uint64_t> gAnonFallbackPages;
extern std::atomic<uint64_t> gLoadCalls;
extern std::atomic<uint64_t> gLoadTotalUs;
extern std::atomic<uint64_t> gSparseMprotMaps;
extern std::atomic<uint64_t> gSparseMprotHits;

// Shared helpers (defined in data_pager_stats.cpp)
uint64_t MonotonicMs();
uint64_t MonotonicSec();
uint64_t ParseBufKb(const char *buf, const char *key);
bool ReadProcFile(const char *path, char *buf, size_t cap);
uint64_t ParseProcKb(const char *path, const char *key);
size_t CountSelfVmas();
void LogSelfVmaBreakdown(const char *tag);
const char *BackingModeStr(HmPagerBackingMode m);
const char *ReclaimModeStr(HmPagerReclaimMode m);
void RecordClusterStats(bool sharedClean, bool backing, uint64_t clusterPages);

} // namespace harmonios::data_pager_internal
