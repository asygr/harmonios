#pragma once
#include "vpm_simulator.h"
#include "data_pager.h"
#include "execution_probe.h"
#include "guest_session_owner.h"
#include "objc_aot.h"
#include "target_image.h"
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE) && (defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)) && defined(HM_HAS_AOT_TARGET)
#include "ios_boot_loader.h"
#endif
#include <atomic>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <unordered_map>
#include <vector>

namespace hm::probe {
void InstallSampleSignalHandler();
}

extern "C" {
using HmCFullSpawnCallback = int32_t (*)(
    uint32_t pid,
    uint32_t ppid,
    bool setexec,
    bool start_suspended,
    uint32_t uid,
    uint32_t gid,
    const char *executable,
    const char *container,
    const char *argv_json,
    const char *envp_json);

using HmPresentSurfaceCallback = void (*)(
    uint32_t swap_id,
    uint32_t surface_id,
    uint32_t width,
    uint32_t height,
    uint32_t bytes_per_row,
    uint32_t pixel_format,
    const uint8_t *pixels,
    size_t byte_len);

using HmCKillCallback = void (*)(uint32_t pid, int32_t sig);
typedef bool (*HmPresentProjectedSurfaceCallback)(
    uint64_t windowId,
    uint64_t swapchainHandle,
    uint32_t swapId,
    uint32_t surfaceId,
    bool directScanout);

void hm_vpm_reset_for_boot();
int32_t hm_pac_strip_macho_bytes(uint8_t *data, size_t len);
uint32_t hm_vpm_prune_uncompiled_launchd_jobs(const char *iosRoot);
void hm_vpm_register_process(uint32_t pid, uint32_t ppid, uint32_t uid, uint32_t gid, const char *executable);
void hm_vpm_mark_process_exited(uint32_t pid, int32_t status);
bool hm_vpm_is_service_promoted(const char *arg1, const char *exe);
void hm_vpm_set_c_full_spawner(HmCFullSpawnCallback cb);
void hm_vpm_set_c_kill_handler(HmCKillCallback cb);
void OnVpmKillProcess(uint32_t pid, int32_t sig);
bool hm_vpm_attach_app_window(
    uint32_t pid,
    uint64_t windowId,
    uint64_t swapchainHandle,
    const char *bundleId,
    HmPresentProjectedSurfaceCallback cb);
bool hm_vpm_detach_app_window(uint32_t pid);
bool hm_vpm_lookup_app_window(uint32_t pid, uint64_t *outWindowId, uint64_t *outSwapchain);
void hm_set_shared_fd_dir(const char *dir);

void hm_iokit_set_root_and_panel(
    const char *root_ptr,
    size_t root_len,
    uint32_t width,
    uint32_t height,
    uint32_t ppi,
    uint32_t refresh_hz);
typedef bool (*HmPresentGpuSurfaceCallback)(
    uint32_t swapId, uint32_t baseSurfaceId,
    const uint32_t *overlaySurfaceIds, size_t overlayCount,
    bool directScanout);
void hm_iokit_set_present_callback(HmPresentSurfaceCallback cb);
void hm_iokit_set_gpu_present_callback(HmPresentGpuSurfaceCallback cb);
uint32_t hm_iokit_front_surface_id();
void hm_iokit_hid_touch(uint32_t finger, uint32_t phase, float x, float y, uint64_t time_ns);
void hm_iokit_hid_button(uint32_t usage_page, uint32_t usage, bool down, uint64_t time_ns);
void hm_iokit_hid_scroll(float dx, float dy, uint64_t time_ns);
int32_t hm_iokit_hid_orientation(uint32_t orientation, uint64_t time_ns,
                                 uint32_t *head_out, uint32_t *tail_out, uint32_t *pid_out);
void hm_iokit_hid_motion(double ax, double ay, double az, double gx, double gy, double gz, uint64_t time_ns);
void hm_iokit_set_battery(uint32_t percent, bool charging, bool external);
bool hm_metal_objc_swapchain_is_landscape();

struct HmGpuTelemetry {
    uint32_t p50_us;
    uint32_t p95_us;
    uint32_t p99_us;
    uint32_t _pad;
    uint64_t total_draws;
    uint64_t total_passes;
    uint64_t total_glass_batches;
};
void hm_gpu_telemetry_snapshot(HmGpuTelemetry *out);
void hm_metal_objc_gpu_pid_stats_delta(char *buf, size_t cap);
void hm_metal_objc_gpu_hud_totals(
    uint64_t *outCommits, uint64_t *outPasses, uint64_t *outDraws, uint64_t *outWorkUs);
void hm_gpu_glass_clear_pid(uint32_t pid);
uint64_t hm_harmony_vsync_get_period_ns();
uint32_t hm_springboard_boot_flags(void);
void hm_iokit_hid_queue_state(uint32_t *out_head, uint32_t *out_tail);
void hm_sim_set_display_render_scale(float scale_factor);
float hm_sim_get_display_render_scale();

// Internal C-linkage callbacks defined across vpm_simulator_*.cpp
bool OnProjectedAppPresentSurface(
    uint64_t windowId,
    uint64_t swapchainHandle,
    uint32_t swapId,
    uint32_t surfaceId,
    bool directScanout);
bool OnSimulatorPresentSurfaceGpu(
    uint32_t swapId, uint32_t baseSurfaceId,
    const uint32_t *overlaySurfaceIds, size_t overlayCount,
    bool directScanout);
int32_t OnVpmFullSpawn(
    uint32_t pid,
    uint32_t ppid,
    bool setexec,
    bool startSuspended,
    uint32_t uid,
    uint32_t gid,
    const char *executable,
    const char *container,
    const char *argvJson,
    const char *envpJson);
}

namespace harmonios::vpm_sim {

inline bool IsTvLauncher(const std::string &name)
{
    return name.find("PineBoard") != std::string::npos ||
           name.find("BreadBoard") != std::string::npos;
}

struct SpawnJob {
    uint32_t pid = 0;
    uint32_t ppid = 0;
    uint32_t uid = 0;
    uint32_t gid = 0;
    bool startSuspended = false;
    std::string guestExecutable;
    std::string hostExecutable;
    std::string targetSoname;
    std::vector<std::string> argv;
    std::vector<std::string> envp;
};

struct LiveProcRecord {
    uint32_t pid = 0;
    uint32_t ppid = 0;
    std::string executable;
    std::string soname;
    uint64_t startedNs = 0;
    uint32_t ownerAppPid = 0;
    uint64_t backgroundedNs = 0;
};

struct ExitRecord {
    uint32_t pid = 0;
    std::string executable;
    std::string status;
    int signal = 0;
    int64_t syscall = 0;
};

struct SimulatorState {
    std::mutex mutex;
    bool running = false;
    bool booting = false;
    bool wallpaperEnabled = false;
    bool widgetsEnabled = false;
    std::atomic<bool> unpackingRoot {false};
    std::atomic<uint64_t> unpackBytesDone {0};
    std::atomic<uint64_t> unpackBytesTotal {0};
    std::atomic<uint64_t> unpackEntries {0};
    HmIosSimulatorConfig config;
    std::string overlaySoname;
    std::unordered_map<std::string, std::string> targetByGuestPath;
    std::unordered_map<uint32_t, SpawnJob> pendingExecByPid;
    std::unordered_map<uint32_t, HmGuestSessionOwner *> activeOwnersByPid;
    std::map<uint32_t, LiveProcRecord> liveProcs;
    uint32_t foregroundAppPid = 0;
    uint64_t lifecycleEvictions = 0;
    std::deque<ExitRecord> recentExits;
    std::deque<std::string> missingBinaries;

    std::atomic<uint64_t> presentedFrames {0};
    std::atomic<uint64_t> lastPresentNs {0};
    std::atomic<uint32_t> frameWidth {0};
    std::atomic<uint32_t> frameHeight {0};
    std::atomic<uint32_t> frontSurfaceId {0};
    std::atomic<uint64_t> totalSpawns {0};
    std::atomic<uint64_t> totalExecHandoffs {0};
    std::atomic<uint64_t> bootStartNs {0};
    std::string bootError;
};

struct PrewarmedFgSlot {
    HmSignedGuestView cacheView;        // declared first -> destroyed second
    std::unique_ptr<HmDataPager> pager; // declared second -> destroyed first
    size_t warmedClusters = 0;
};

struct PendingTouchMove {
    bool pending = false;
    float x = 0.0f;
    float y = 0.0f;
    uint64_t ts = 0;
};

inline uint32_t HidQueueUnreadBytes(uint32_t head, uint32_t tail)
{
    constexpr uint32_t kQueueCap = 65536u - 12u - 28u;
    if (tail >= head) return tail - head;
    return (kQueueCap - head) + tail;
}

// Core singleton & shared state (defined in vpm_simulator.cpp)
SimulatorState &Sim();
extern std::atomic<uint64_t> g_activeProjectedWindowHandle;
extern std::mutex g_pendingOpenAppMutex;
extern std::string g_pendingOpenAppBundleId;
extern std::atomic<uint64_t> g_pendingOpenAppSeq;
extern std::atomic<uint64_t> g_handledOpenAppSeq;
extern std::atomic<uint64_t> g_pendingTouchDownNs;
extern std::mutex g_touchCoalesceMutex;
extern PendingTouchMove g_pendingMoves[5];
extern uint64_t g_lastMoveFlushNs;

// Boot gate & prewarm pool state (defined in vpm_simulator_prewarm.cpp)
extern std::mutex g_bootGateMutex;
extern std::condition_variable g_bootGateCv;
extern std::atomic<bool> g_prewarmHomeReady;

// Prewarm, rootfs unpack, manifest & target discovery (vpm_simulator_prewarm.cpp)
std::vector<std::string> ParseJsonStringArray(const char *raw);
std::string ExtractJsonField(const std::string &json, const std::string &key, size_t startPos = 0, size_t endLimit = std::string::npos);
bool ParseJsonBoolField(const std::string &raw, const char *key, bool defaultVal);
float ParseJsonFloatField(const std::string &raw, const char *key, float defaultVal);
uint32_t ParseJsonUintField(const std::string &raw, const char *key, uint32_t defaultVal);
void EnsureDirRecursive(const std::string &dirPath);
bool UnpackPendingIosRootTar(
    const std::string &hostFilesDir,
    const std::string &iosRoot,
    std::string &error,
    SimulatorState *sim = nullptr);
void SyncGuestTimeZone(const std::string &iosRoot);
void EnsureCacheLinksInIosRoot(const std::string &iosRoot, const std::string &hostFilesDir);
bool LoadSystemTargetManifestLocked(SimulatorState &sim, std::string &error);
void DiscoverInstalledGuestAppsLocked(SimulatorState &sim);
std::string ExpectedTargetBytes(const HmTargetDescriptor &d, const std::string &hostPath, std::vector<uint8_t> &bytes);
bool ResolveSpawnTargetLocked(SimulatorState &sim, const std::string &rawGuestExe,
    std::string &outGuestExe, std::string &outHostExe, std::string &outSoname);
bool TryPopPrewarmedFgSlot(PrewarmedFgSlot &out);
void EnsurePrewarmThreadStarted(const std::string &iosRoot, const std::string &hotClustersPath = {});
void NotifyBootHomeScreenReady();

// Process launch, bundle loading & overlay resolution (vpm_simulator_launch.cpp)
const HmTargetDescriptor *OpenBundleDescriptor(const std::string &soname, int flags);
bool TryLazyLoadSystemAotBundle(const char *hostPath, int fd, HmLazyAotBundleResult &out);
void RunVirtualProcessThread(SpawnJob job);
std::string ResolveOverlayLibraryPath(const std::string &soname);

// Presentation & diagnostics (vpm_simulator_diag.cpp)
std::string JsonEscape(const std::string &input);
void OnSimulatorPresentSurface(
    uint32_t swapId,
    uint32_t surfaceId,
    uint32_t width,
    uint32_t height,
    uint32_t bytesPerRow,
    uint32_t pixelFormat,
    const uint8_t *pixels,
    size_t len);

} // namespace harmonios::vpm_sim
