#include "vpm_simulator_internal.h"
#include "execution_probe/jsvm_bridge.h"
#include "execution_probe/process_profile.h"
#include "execution_probe/webkit_bridge.h"
#include "../graphics/metal_objc_ffi.h"
#include "cache_image.h"
#include "entry_prologue.h"
#include "execution_probe.h"
#include "guest_files.h"
#include "guest_registry.h"
#include "harmonios.h"
#include "harmony_surface.h"
#include "hm_log.h"
#include "mem_probe.h"
#include "objc_aot.h"
#include "rootfs_pack.h"
#include "system_library_name.h"
#include "vpm_hardware_bridge.h"
#include "vpm_memory_pressure.h"
#include <algorithm>
#include <cmath>
#include <chrono>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <signal.h>
#include <sys/resource.h>
#include <sys/stat.h>
#if defined(__linux__) || defined(__OHOS__)
#include <sys/prctl.h>
#endif
#include <sys/syscall.h>
#include <thread>
#include <unistd.h>

namespace harmonios::vpm_sim {

SimulatorState &Sim()
{
    static auto *s = new SimulatorState();
    return *s;
}

std::atomic<uint64_t> g_activeProjectedWindowHandle {0};
std::mutex g_pendingOpenAppMutex;
std::string g_pendingOpenAppBundleId;
std::atomic<uint64_t> g_pendingOpenAppSeq {0};
std::atomic<uint64_t> g_handledOpenAppSeq {0};
std::atomic<uint64_t> g_pendingTouchDownNs {0};
std::mutex g_touchCoalesceMutex;
PendingTouchMove g_pendingMoves[5] {};
uint64_t g_lastMoveFlushNs = 0;

} // namespace harmonios::vpm_sim

using namespace harmonios::vpm_sim;

bool hm_ios_simulator_start(const HmIosSimulatorConfig &config, std::string &error)
{
    error.clear();
    if (config.iosRoot.empty()) {
        error = "simulator-ios-root-empty";
        return false;
    }
    HmIosSimulatorConfig cfg = config;
    while (cfg.iosRoot.size() > 1 && cfg.iosRoot.back() == '/') {
        cfg.iosRoot.pop_back();
    }
    auto &sim = Sim();
    {
        std::lock_guard<std::mutex> lock(sim.mutex);
        if (sim.running || sim.booting) {
            return true;
        }
        sim.config = cfg;
        sim.bootError.clear();
        sim.booting = true;
    }

    std::thread([cfg]() {
        // Reserve Darwin's fixed commpage addresses (0xfffffc000 / 0xfffff4000)
        // BEFORE V8 JSVM or CacheVaArena carves the 39-bit ARM64 VA space, so
        // pid=1 launchd never fails with darwin-commpage-address-unavailable.
        const std::string commpageErr = hm_prepare_commpage();
        if (!commpageErr.empty()) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSim",
                "Early hm_prepare_commpage warning: %{public}s", commpageErr.c_str());
        }
        // Reserve HarmonyOS V8 JSVM's 4 GiB Oilpan CagedHeap before VPM carves
        // the 39-bit ARM64 VA space into 8 GiB guest slots.
        hm::probe::PrewarmJsvmHostRuntime();
        auto &sim = Sim();
        std::string bootErr;
        if (!UnpackPendingIosRootTar(cfg.hostFilesDir, cfg.iosRoot, bootErr, &sim)) {
            std::lock_guard<std::mutex> lock(sim.mutex);
            sim.bootError = bootErr;
            sim.booting = false;
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                "Simulator unpack failed: %{public}s", bootErr.c_str());
            return;
        }

        SpawnJob launchdJob;
        std::string overlaySo;
        {
            std::lock_guard<std::mutex> lock(sim.mutex);
            if (sim.running) {
                sim.booting = false;
                return;
            }
            struct stat st {};
            if (stat(sim.config.iosRoot.c_str(), &st) != 0 || !S_ISDIR(st.st_mode)) {
                sim.bootError = "simulator-ios-root-not-found:" + sim.config.iosRoot;
                sim.booting = false;
                return;
            }
            EnsureCacheLinksInIosRoot(sim.config.iosRoot, sim.config.hostFilesDir);
            hm_vpm_hw_init();
            sim.targetByGuestPath.clear();
            if (!LoadSystemTargetManifestLocked(sim, bootErr)) {
                sim.bootError = bootErr;
                sim.booting = false;
                return;
            }
            uint32_t earlyPanelW = sim.config.width ? sim.config.width : 1284;
            uint32_t earlyPanelH = sim.config.height ? sim.config.height : 2778;
            const uint32_t earlyPanelPpi = sim.config.ppi ? sim.config.ppi : 458;
            const uint32_t earlyPanelHz = sim.config.refreshHz ? sim.config.refreshHz : 120;
            // Seed active panel geometry AND renderScale from features.json BEFORE
            // `hm_vpm_prune_uncompiled_launchd_jobs` runs `seed_simulator_boot_preferences`,
            // so `.mg_cache_mode_v1` reflects the actual scaled resolution and `@2x`/`@3x`
            // backing scale instead of defaulting to 1.0x @3x.
            float earlyRenderScale = 0.0f;
            {
                std::ifstream featCfg(sim.config.iosRoot + "/System/Library/Caches/harmonios/features.json");
                if (featCfg.is_open()) {
                    std::string raw((std::istreambuf_iterator<char>(featCfg)), std::istreambuf_iterator<char>());
                    earlyRenderScale = ParseJsonFloatField(raw, "renderScale", 0.0f);
                    const bool customResEnabled = ParseJsonBoolField(raw, "customResolutionEnabled", false);
                    if (customResEnabled) {
                        const uint32_t customW = ParseJsonUintField(raw, "customWidth", 0);
                        const uint32_t customH = ParseJsonUintField(raw, "customHeight", 0);
                        if (customW >= 320 && customW <= 4096 && customH >= 320 && customH <= 4096) {
                            earlyPanelW = customW;
                            earlyPanelH = customH;
                            earlyRenderScale = 1.0f;
                        }
                    }
                }
            }
            hm_iokit_set_root_and_panel(
                sim.config.iosRoot.c_str(),
                sim.config.iosRoot.size(),
                earlyPanelW,
                earlyPanelH,
                earlyPanelPpi,
                earlyPanelHz);
            if ((earlyPanelW <= 512 && earlyPanelH <= 512) ||
                (earlyPanelW == 1398 && earlyPanelH == 2034) ||
                (earlyPanelW == 2853 && earlyPanelH == 2007)) {
                earlyRenderScale = 1.0f;
            }
            hm_sim_set_display_render_scale(earlyRenderScale);
            const uint32_t prunedJobs = hm_vpm_prune_uncompiled_launchd_jobs(sim.config.iosRoot.c_str());
            if (prunedJobs > 0) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "Pruned %{public}u uncompiled LaunchDaemons from launchd.plist", prunedJobs);
            }
            DiscoverInstalledGuestAppsLocked(sim);
            if (!ResolveSpawnTargetLocked(sim, "/sbin/launchd",
                    launchdJob.guestExecutable, launchdJob.hostExecutable, launchdJob.targetSoname)) {
                sim.bootError = "simulator-launchd-binary-missing";
                sim.booting = false;
                return;
            }
            overlaySo = sim.overlaySoname;
            sim.bootError.clear();
            sim.running = true;
            sim.booting = false;
        }

        const std::string shmDir = (cfg.hostFilesDir.empty() ? cfg.iosRoot : cfg.hostFilesDir) + "/sim-shm";
        EnsureDirRecursive(shmDir);
        hm_set_shared_fd_dir(shmDir.c_str());

        const std::string probeDir = cfg.hostFilesDir.empty() ? cfg.iosRoot : cfg.hostFilesDir;
        HmDataPager::SetBackingDir(shmDir + "/pager_tmp");
        const std::string hotClustersPath = probeDir + "/hot_clusters.bin";
        HmDataPager::LoadHotClustersFromDisk(hotClustersPath);
        EnsurePrewarmThreadStarted(cfg.iosRoot, hotClustersPath);
        HmDataPager::LoadExperimentConfig(probeDir + "/pager_exp.cfg");
        // Clear any stale SpringBoard StatusBarOverrides.archive persisted by older
        // builds that injected a static domain-14 time override, so iOS's native
        // status bar clock updates live every minute.
        {
            const std::string staleSbOverride =
                cfg.iosRoot + "/private/var/mobile/Library/SpringBoard/StatusBarOverrides.archive";
            if (unlink(staleSbOverride.c_str()) == 0) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "Removed stale StatusBarOverrides.archive for live native clock");
            }
        }
        HmDataPager::StartReclaimThread();
        const std::string probeTrigger = probeDir + "/run_mem_probe";
        if (access(probeTrigger.c_str(), F_OK) == 0) {
            std::string mode;
            {
                std::ifstream pf(probeTrigger);
                if (pf.is_open()) {
                    std::getline(pf, mode);
                }
            }
            unlink(probeTrigger.c_str());
            size_t probeMb = 64;
            if (auto pos = mode.find("mb="); pos != std::string::npos) {
                const unsigned long parsed = std::strtoul(mode.c_str() + pos + 3, nullptr, 10);
                if (parsed >= 16 && parsed <= 128) probeMb = parsed;
            }
            const bool probeOnly = (mode.find("only") != std::string::npos);
            const std::string reportPath = probeDir + "/mem_probe_report.txt";
            std::thread([shmDir, reportPath, probeMb]() {
                hm::RunNativeMemoryProbe(shmDir, reportPath, probeMb);
            }).detach();
            if (probeOnly) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "Native Memory Probe triggered (probe-only mode, %{public}zuMB); skipping launchd boot",
                    probeMb);
                return;
            }
        }

        const std::string vkCacheDir = (cfg.hostFilesDir.empty() ? cfg.iosRoot : cfg.hostFilesDir) + "/vk_cache";
        EnsureDirRecursive(vkCacheDir);
        hm_vulkan_set_cache_dir(vkCacheDir.c_str());

        const std::string overlayPath = ResolveOverlayLibraryPath(overlaySo);
        if (!overlayPath.empty()) {
            hm_set_shared_cache_overlay_library(overlayPath.c_str());
        }

        uint32_t panelW = cfg.width ? cfg.width : 1284;
        uint32_t panelH = cfg.height ? cfg.height : 2778;
        const uint32_t panelPpi = cfg.ppi ? cfg.ppi : 458;
        const uint32_t panelHz = cfg.refreshHz ? cfg.refreshHz : 120;

        bool wallpaperEnabled = false;
        bool widgetsEnabled = false;
        bool customResEnabled = false;
        uint32_t customW = 0;
        uint32_t customH = 0;
        // Older profiles omit renderScale. Zero restores the runtime default
        // for this machine (native 1.0x for Duo / Watch, exact @2x 2/3 for
        // >=1080px phones), even after a previous override.
        float renderScale = 0.0f;
        {
            std::ifstream featCfg(cfg.iosRoot + "/System/Library/Caches/harmonios/features.json");
            if (featCfg.is_open()) {
                std::string raw((std::istreambuf_iterator<char>(featCfg)), std::istreambuf_iterator<char>());
                wallpaperEnabled = ParseJsonBoolField(raw, "wallpaperEnabled", false);
                widgetsEnabled = ParseJsonBoolField(raw, "widgetsEnabled", false);
                renderScale = ParseJsonFloatField(raw, "renderScale", 0.0f);
                customResEnabled = ParseJsonBoolField(raw, "customResolutionEnabled", false);
                if (customResEnabled) {
                    customW = ParseJsonUintField(raw, "customWidth", 0);
                    customH = ParseJsonUintField(raw, "customHeight", 0);
                    if (customW >= 320 && customW <= 4096 && customH >= 320 && customH <= 4096) {
                        panelW = customW;
                        panelH = customH;
                        renderScale = 1.0f;
                    } else {
                        customResEnabled = false;
                    }
                }
            }
        }

        hm_vpm_reset_for_boot();
        hm_iokit_set_root_and_panel(
            cfg.iosRoot.c_str(),
            cfg.iosRoot.size(),
            panelW,
            panelH,
            panelPpi,
            panelHz);
        hm_iokit_set_gpu_present_callback(&OnSimulatorPresentSurfaceGpu);
        hm_iokit_set_present_callback(&OnSimulatorPresentSurface);
        hm_harmony_vsync_start(panelHz, nullptr, nullptr);
        hm_vpm_set_c_full_spawner(&OnVpmFullSpawn);
        hm_vpm_set_c_kill_handler(&OnVpmKillProcess);

        launchdJob.pid = 1;
        launchdJob.ppid = 0;
        launchdJob.uid = 0;
        launchdJob.gid = 0;
        launchdJob.argv = {"/sbin/launchd"};
        const uint32_t heartbeatHz = sim.config.refreshHz ? sim.config.refreshHz : 120u;
        bool sileoBootEnabled = false;
        {
            std::ifstream jbCfg(cfg.iosRoot + "/System/Library/Caches/harmonios/jailbreak.json");
            if (jbCfg.is_open()) {
                std::string raw((std::istreambuf_iterator<char>(jbCfg)), std::istreambuf_iterator<char>());
                sileoBootEnabled = ParseJsonBoolField(raw, "sileoEnabled", false);
            }
        }
        if ((panelW <= 512 && panelH <= 512) ||
            (panelW == 1398 && panelH == 2034) ||
            (panelW == 2853 && panelH == 2007)) {
            renderScale = 1.0f;
        }
        hm_sim_set_display_render_scale(renderScale);
        renderScale = hm_sim_get_display_render_scale();
        sim.wallpaperEnabled = wallpaperEnabled;
        sim.widgetsEnabled = widgetsEnabled;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "SimFeatures: wallpaper=%{public}d widgets=%{public}d renderScale=%{public}.2f customRes=%{public}d (%{public}ux%{public}u)",
            wallpaperEnabled ? 1 : 0, widgetsEnabled ? 1 : 0, renderScale,
            customResEnabled ? 1 : 0, panelW, panelH);
        launchdJob.envp = {
            sileoBootEnabled
                ? "PATH=/var/jb/usr/bin:/var/jb/bin:/var/jb/usr/sbin:/var/jb/sbin:/usr/sbin:/sbin:/usr/bin:/bin"
                : "PATH=/usr/sbin:/sbin:/usr/bin:/bin",
            "HOME=/var/root",
            "USER=root",
            "LOGNAME=root",
            "CA_HEARTBEAT_RATE=" + std::to_string(heartbeatHz),
        };
        if (sileoBootEnabled) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                "Jailbreak rootless PATH enabled for /sbin/launchd (/var/jb)");
        }
        hm_vpm_register_process(1, 0, 0, 0, "/sbin/launchd");
        sim.totalSpawns.store(1, std::memory_order_relaxed);
        // Pre-initialize shared Vulkan device & internal shaders in parallel
        // with early launchd helpers so SpringBoard doesn't pay ~360 ms on its
        // main thread.
        std::thread([]() {
#if defined(__linux__) || defined(__OHOS__)
            prctl(PR_SET_NAME, "hm:vk_prewarm", 0, 0, 0);
#endif
            if (auto device = hm_metal_objc_device_create()) {
                hm_metal_objc_device_release(device);
            }
        }).detach();
        std::thread(RunVirtualProcessThread, std::move(launchdJob)).detach();
        std::thread([]() {
            (void)setpriority(PRIO_PROCESS, 0, 19);
#if defined(__linux__) || defined(__OHOS__)
            prctl(PR_SET_NAME, "hm:simmon", 0, 0, 0);
#endif
            hm::probe::InstallSampleSignalHandler();
            for (int round = 1;; ++round) {
                std::this_thread::sleep_for(std::chrono::seconds(8));
                auto &s = Sim();
                size_t liveCount = 0;
                {
                    std::lock_guard<std::mutex> lock(s.mutex);
                    if (!s.running) return;
                    liveCount = s.liveProcs.size();
                }
                // Never hold Sim().mutex while reading /proc/self/smaps_rollup or /proc/self/maps!
                if ((round <= 20 || (round % 4) == 0) && !HmDataPager::IsInInteractionQuietWindow()) {
                    HmDataPager::LogGlobalMemStats(round, liveCount);
                    char stats[320] {};
                    if (hm_metal_pipeline_report(stats, sizeof(stats))) {
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                            "SimPipeline %{public}s", stats);
                    }
                }

                // Generic VPM Lifecycle Manager sweep:
                // 1) Deduplicate redundant .appex instances & excess WebContent (>2)
                // 2) Reclaim WebKit extensions belonging to backgrounded/exited apps
                // 3) Under RSS/VMA/slot pressure, proactively reclaim idle extensions / bg apps
                {
                    uint64_t fileMb = 0;
                    const uint64_t rssMb = HmDataPager::CurrentVmRssMb(&fileMb);
                    const size_t vmas = HmDataPager::CachedSelfVmaCount(rssMb < 3400);
                    uint64_t availMb =
                        (rssMb >= 3400 || hm::vpm::FileDominatedRss(rssMb, fileMb, vmas))
                        ? HmDataPager::CurrentMemAvailMb() : 0;
                    uint64_t nowNs = 0;
                    hm_guest_clock(nullptr, 0, &nowNs);
                    constexpr uint64_t kGraceNs = 15ULL * 1000000000ULL;
                    constexpr uint64_t kPosterWidgetDupGraceNs = 90ULL * 1000000000ULL;
                    constexpr uint64_t kBgWebKitGraceNs = 12ULL * 1000000000ULL;
                    constexpr uint64_t kOrphanWebKitGraceNs = 5ULL * 1000000000ULL;
                    auto isPosterOrWidgetAppex = [](const std::string &exe) {
                        return exe.find("Poster.appex") != std::string::npos ||
                               exe.find("PosterExtension.appex") != std::string::npos ||
                               exe.find("PosterProvider.appex") != std::string::npos ||
                               exe.find("MercuryPoster") != std::string::npos ||
                               exe.find("CollectionsPoster") != std::string::npos ||
                               exe.find("Widget.appex") != std::string::npos ||
                               exe.find("WidgetExtension.appex") != std::string::npos;
                    };

                    struct Victim {
                        uint32_t pid;
                        const char *reason;
                        std::string exe;
                    };
                    std::vector<Victim> victims;
                    auto alreadyPicked = [&](uint32_t p) {
                        for (const auto &v : victims) if (v.pid == p) return true;
                        return false;
                    };
                    {
                        std::lock_guard<std::mutex> lock(s.mutex);
                        if (!s.running) return;
                        const uint32_t fgPid = s.foregroundAppPid;

                        // Pass A: Duplicate non-WebKit .appex deduplication & excess WebContent (>2).
                        std::unordered_map<std::string, std::vector<std::pair<uint64_t, uint32_t>>> appexByExe;
                        std::vector<std::pair<uint64_t, uint32_t>> webContents;
                        for (const auto &[pid, rec] : s.liveProcs) {
                            if (pid <= 25) continue;
                            if (rec.executable.find("com.apple.WebKit.WebContent") != std::string::npos) {
                                webContents.emplace_back(rec.startedNs, pid);
                            } else if (rec.executable.find(".appex/") != std::string::npos &&
                                       rec.executable.find("com.apple.WebKit.") == std::string::npos) {
                                appexByExe[rec.executable].emplace_back(rec.startedNs, pid);
                            }
                        }
                        for (auto &[exe, list] : appexByExe) {
                            // PosterBoard runs up to 2 concurrent MercuryPoster/CollectionsPoster
                            // instances during snapshotting; capping at 2 avoids host LMKD OOM.
                            const bool posterOrWidget = isPosterOrWidgetAppex(exe);
                            const size_t keepCount = posterOrWidget ? 2 : 1;
                            const uint64_t dupGraceNs = posterOrWidget ? kPosterWidgetDupGraceNs : kGraceNs;
                            if (list.size() <= keepCount) continue;
                            std::sort(list.begin(), list.end());
                            for (size_t i = 0; i + keepCount < list.size() && victims.size() < 4; ++i) {
                                const uint64_t age = nowNs > list[i].first ? (nowNs - list[i].first) : 0;
                                if (age >= dupGraceNs && !alreadyPicked(list[i].second)) {
                                    victims.push_back({list[i].second, "dup-appex", exe});
                                }
                            }
                        }
                        if (webContents.size() > 2) {
                            std::sort(webContents.begin(), webContents.end());
                            for (size_t i = 0; i + 2 < webContents.size() && victims.size() < 4; ++i) {
                                const uint64_t age = nowNs > webContents[i].first ? (nowNs - webContents[i].first) : 0;
                                if (age >= kGraceNs && !alreadyPicked(webContents[i].second)) {
                                    auto it = s.liveProcs.find(webContents[i].second);
                                    if (it != s.liveProcs.end()) {
                                        victims.push_back({webContents[i].second, "excess-webcontent", it->second.executable});
                                    }
                                }
                            }
                        }

                        // Pass B: Reclaim WebKit extensions owned by exited or backgrounded apps.
                        for (const auto &[pid, rec] : s.liveProcs) {
                            if (victims.size() >= 4) break;
                            if (pid <= 25 || alreadyPicked(pid)) continue;
                            if (rec.executable.find("com.apple.WebKit.") == std::string::npos) continue;
                            if (rec.ownerAppPid == 0) continue;
                            const bool ownerAlive = s.liveProcs.find(rec.ownerAppPid) != s.liveProcs.end();
                            const uint64_t age = nowNs > rec.startedNs ? (nowNs - rec.startedNs) : 0;
                            if (!ownerAlive && age >= kOrphanWebKitGraceNs) {
                                victims.push_back({pid, "orphan-webkit", rec.executable});
                            } else if (rec.ownerAppPid != fgPid && rec.backgroundedNs != 0 &&
                                       nowNs > rec.backgroundedNs &&
                                       (nowNs - rec.backgroundedNs) >= kBgWebKitGraceNs) {
                                victims.push_back({pid, "bg-app-webkit", rec.executable});
                            }
                        }

                        // Pass C: Proactive pressure reclaim (RSS >= 3400MB, VMAs >= 46000, or legacy VA slots >= 52).
                        // When Shared-TEXT AOT private data slots are active, the 60-slot 39-bit VA
                        // ceiling no longer applies and eviction is driven strictly by RSS/VMA pressure.
                        const auto vaCap = hm_query_va_slot_capacity();
                        const bool legacySlotPressure = !vaCap.sharedTextActive && s.liveProcs.size() >= 52;
                        const bool underPressure = (rssMb >= 3400 || vmas >= 46000 || legacySlotPressure);
                        if (underPressure && availMb == 0) {
                            availMb = HmDataPager::CurrentMemAvailMb();
                        }
                        const bool deferApps = hm::vpm::CanDeferAppReclaim(vaCap, legacySlotPressure, availMb);
                        if (underPressure && victims.size() < 2) {
                            std::vector<std::tuple<int, uint64_t, uint32_t, const char *, std::string>> cands;
                            for (const auto &[pid, rec] : s.liveProcs) {
                                if (pid <= 25 || pid == fgPid || alreadyPicked(pid)) continue;
                                const uint64_t age = nowNs > rec.startedNs ? (nowNs - rec.startedNs) : 0;
                                if (age < kGraceNs) continue;
                                if (rec.executable.find("AssistiveTouch") != std::string::npos) continue;
                                if (rec.executable.find("ClockFace.app/ClockFace") != std::string::npos) continue;
                                if (rec.executable.find("Carousel.app/Carousel") != std::string::npos || IsTvLauncher(rec.executable)) continue;
                                if (rec.executable.find(".appex/") != std::string::npos &&
                                    rec.executable.find("com.apple.WebKit.") == std::string::npos) {
                                    const bool isActivePosterOrWidget =
                                        rec.executable.find("MercuryPoster") != std::string::npos ||
                                        rec.executable.find("Widget.appex") != std::string::npos ||
                                        rec.executable.find("WidgetExtension.appex") != std::string::npos ||
                                        rec.executable.find("CalendarWidget.framework/PlugIns/IntentsExtension.appex") != std::string::npos ||
                                        rec.executable.find("WeatherIntents.appex") != std::string::npos;
                                    if (isActivePosterOrWidget && vmas < 50000 && availMb >= 768) {
                                        continue;
                                    }
                                    cands.emplace_back(0, rec.startedNs, pid, "pressure-appex", rec.executable);
                                } else if (rec.backgroundedNs != 0 &&
                                           (legacySlotPressure ||
                                            vmas >= 56000 ||
                                            (availMb > 0 && availMb < 512 && rssMb >= hm::vpm::kBackgroundRssMb)) &&
                                           rec.executable.find("com.apple.WebKit.") == std::string::npos) {
                                    // Defer normal app lifecycle scheduling to native iOS
                                    // (runningboardd / Jetsam) + HmDataPager; only reclaim
                                    // background apps here under genuine host emergency.
                                    if (deferApps && rec.executable.find(".app/") != std::string::npos) {
                                        continue;
                                    }
                                    cands.emplace_back(1, rec.backgroundedNs, pid, "pressure-bg-app", rec.executable);
                                } else if ((rssMb >= 3700 || vmas >= 50000) &&
                                           (rec.executable.find("Spotlight") != std::string::npos ||
                                            rec.executable.find("ClockAngel") != std::string::npos)) {
                                    // Never evict PosterBoard or WidgetRenderer_Default: they are
                                    // persistent Home/Lock Screen system hosts and killing them
                                    // aborts wallpaper snapshotting and leaves widgets blank.
                                    cands.emplace_back(2, rec.startedNs, pid, "pressure-cold-ui", rec.executable);
                                }
                            }
                            std::sort(cands.begin(), cands.end());
                            for (size_t i = 0; i < cands.size() && victims.size() < 2; ++i) {
                                victims.push_back({std::get<2>(cands[i]), std::get<3>(cands[i]), std::get<4>(cands[i])});
                            }
                        }
                        s.lifecycleEvictions += victims.size();
                    }

                    for (const auto &v : victims) {
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                            "VPM Lifecycle[r=%{public}d]: evicting pid=%{public}u reason=%{public}s exe=%{public}s (rss=%{public}lluMB vmas=%{public}zu procs=%{public}zu)",
                            round, v.pid, v.reason, v.exe.c_str(),
                            static_cast<unsigned long long>(rssMb), vmas, liveCount);
                        OnVpmKillProcess(v.pid, 9);
                    }
                }
                if (round > 20 && (round % 4) != 0) continue;
                std::lock_guard<std::mutex> lock(s.mutex);
                if (!s.running) return;
                for (const auto &[pid, rec] : s.liveProcs) {
                    const bool interesting =
                        (round > 20)
                            ? (rec.executable.find("SpringBoard") != std::string::npos ||
                               (rec.executable.find("Carousel") != std::string::npos || IsTvLauncher(rec.executable)) ||
                               rec.executable.find("backboardd") != std::string::npos ||
                               pid == s.foregroundAppPid)
                            : (rec.executable.find("/launchd") != std::string::npos ||
                               rec.executable.find("backboardd") != std::string::npos ||
                               rec.executable.find("SpringBoard") != std::string::npos ||
                               (rec.executable.find("Carousel") != std::string::npos || IsTvLauncher(rec.executable)) ||
                               rec.executable.find("PosterBoard") != std::string::npos ||
                               rec.executable.find("/dasd") != std::string::npos ||
                               rec.executable.find("/configd") != std::string::npos ||
                               rec.executable.find("/securityd") != std::string::npos ||
                               rec.executable.find("/assistantd") != std::string::npos ||
                               rec.executable.find("audiomxd") != std::string::npos ||
                               rec.executable.find("powerd") != std::string::npos ||
                               rec.executable.find("chronod") != std::string::npos ||
                               rec.executable.find("iconservicesagent") != std::string::npos ||
                               rec.executable.find("runningboardd") != std::string::npos ||
                               rec.executable.find("InputUI") != std::string::npos ||
                               rec.executable.find("Spotlight") != std::string::npos ||
                               rec.executable.find("/Applications/") != std::string::npos ||
                               rec.executable.find("com.apple.WebKit.") != std::string::npos ||
                               rec.executable.find("MobileGestaltHelper") != std::string::npos ||
                               rec.executable.find("/wifid") != std::string::npos ||
                               rec.executable.find("/bluetoothd") != std::string::npos ||
                               rec.executable.find("/lsd") != std::string::npos);
                    if (!interesting) continue;
                    auto oit = s.activeOwnersByPid.find(pid);
                    if (oit == s.activeOwnersByPid.end() || !oit->second) continue;
                    auto &sess = oit->second->session;
                    const uint64_t base = sess.g_guestBegin;
                    const int64_t sys = sess.activeRootSyscall.load(std::memory_order_acquire);
                    const uint64_t pc = sess.activeRootPc.load(std::memory_order_relaxed);
                    const uint64_t lr = sess.activeRootLr.load(std::memory_order_relaxed);
                    const uint64_t fp0 = sess.activeRootFp.load(std::memory_order_relaxed);
                    const uint64_t a0 = sess.activeRootArg0.load(std::memory_order_relaxed);
                    const uint64_t a1 = sess.activeRootArg1.load(std::memory_order_relaxed);
                    auto fmtOff = [base](uint64_t addr) -> std::string {
                        char buf[40];
                        if (base && addr >= base && addr - base < (1ULL << 34)) {
                            std::snprintf(buf, sizeof(buf), "c+0x%llx", (unsigned long long)(addr - base));
                        } else {
                            std::snprintf(buf, sizeof(buf), "0x%llx", (unsigned long long)addr);
                        }
                        return buf;
                    };
                    auto walkBt = [&](uint64_t fp) -> std::string {
                        std::string out;
                        const auto *guest = sess.g_activeGuest;
                        for (int f = 0; f < 10 && guest && fp && (fp & 15ULL) == 0; ++f) {
                            uint64_t recFp[2] {};
                            if (hm_guest_copy_in(guest, fp, reinterpret_cast<uint8_t *>(recFp), sizeof(recFp)) != 0) break;
                            const uint64_t ret = recFp[1] & 0x0000ffffffffffffULL;
                            const uint64_t nextFp = recFp[0] & 0x0000ffffffffffffULL;
                            if (!ret) break;
                            if (!out.empty()) out += " <- ";
                            out += fmtOff(ret);
                            if (nextFp <= fp || nextFp - fp > (1ULL << 20)) break;
                            fp = nextFp;
                        }
                        return out;
                    };
                    const std::string bt = walkBt(fp0);
                    const uint64_t gateTid = sess.guestGateOwnerTid.load(std::memory_order_acquire);
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                        "SimRootState#%{public}d pid=%{public}u exe=%{public}s sys=%{public}lld pc=%{public}s lr=%{public}s a0=0x%{public}llx a1=0x%{public}llx gateTid=%{public}llu bt=[%{public}s]",
                        round, pid, rec.executable.c_str(), (long long)sys,
                        fmtOff(pc).c_str(), fmtOff(lr).c_str(),
                        (unsigned long long)a0, (unsigned long long)a1,
                        (unsigned long long)gateTid, bt.c_str());
                    if (rec.executable.find("SpringBoard") != std::string::npos && round >= 6 && sys == 0) {
                        const uint64_t rtid = sess.rootTid.load(std::memory_order_acquire);
                        if (rtid > 0) {
                            (void)syscall(SYS_tgkill, getpid(), static_cast<pid_t>(rtid), SIGUSR2);
                        }
                    }
                    if ((round >= 1 && (rec.executable.find("/launchd") != std::string::npos ||
                                        rec.executable.find("SpringBoard") != std::string::npos)) ||
                        (round >= 2 && (rec.executable.find("backboardd") != std::string::npos ||
                                        rec.executable.find("chronod") != std::string::npos ||
                                        rec.executable.find("MobileGestaltHelper") != std::string::npos ||
                                        rec.executable.find("iconservicesagent") != std::string::npos ||
                                        rec.executable.find("/dasd") != std::string::npos ||
                                        rec.executable.find("/lsd") != std::string::npos ||
                                        rec.executable.find("/installd") != std::string::npos ||
                                        rec.executable.find("/containermanagerd") != std::string::npos ||
                                        rec.executable.find("/configd") != std::string::npos ||
                                        rec.executable.find("/securityd") != std::string::npos ||
                                        rec.executable.find("/assistantd") != std::string::npos ||
                                        rec.executable.find("/wifid") != std::string::npos ||
                                        rec.executable.find("/bluetoothd") != std::string::npos ||
                                        rec.executable.find("InputUI") != std::string::npos ||
                                        rec.executable.find("Spotlight") != std::string::npos ||
                                        rec.executable.find("PosterBoard") != std::string::npos ||
                                        rec.executable.find("com.apple.WebKit.") != std::string::npos ||
                                        (rec.executable.find(".app/") != std::string::npos &&
                                         rec.executable.find(".appex/") == std::string::npos)))) {
                        for (uint32_t wi = 0; wi < std::size(sess.activeWorkers); ++wi) {
                            const int64_t wsys = sess.activeWorkers[wi].syscall.load(std::memory_order_acquire);
                            const uint64_t wwl = sess.activeWorkers[wi].workloop.load(std::memory_order_acquire);
                            if (!wsys && !wwl) continue;
                            const uint64_t wpc = sess.activeWorkers[wi].pc.load(std::memory_order_relaxed);
                            const uint64_t wlr = sess.activeWorkers[wi].lr.load(std::memory_order_relaxed);
                            const uint64_t wfp = sess.activeWorkers[wi].fp.load(std::memory_order_relaxed);
                            const std::string wbt = walkBt(wfp);
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                                "SimWorkerState#%{public}d pid=%{public}u w=%{public}u wl=0x%{public}llx sys=%{public}lld pc=%{public}s lr=%{public}s bt=[%{public}s]",
                                round, pid, wi, (unsigned long long)wwl, (long long)wsys,
                                fmtOff(wpc).c_str(), fmtOff(wlr).c_str(), wbt.c_str());
                        }
                        for (uint32_t di = 0; di < 16; ++di) {
                            const int64_t dsys = sess.activeDynamic[di].syscall.load(std::memory_order_acquire);
                            if (!dsys) continue;
                            const uint64_t dport = sess.activeDynamic[di].workloop.load(std::memory_order_relaxed);
                            const uint64_t dpc = sess.activeDynamic[di].pc.load(std::memory_order_relaxed);
                            const uint64_t dlr = sess.activeDynamic[di].lr.load(std::memory_order_relaxed);
                            const uint64_t dfp = sess.activeDynamic[di].fp.load(std::memory_order_relaxed);
                            const std::string dbt = walkBt(dfp);
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                                "SimDynState#%{public}d pid=%{public}u d=%{public}u a5hi=0x%{public}llx sys=%{public}lld pc=%{public}s lr=%{public}s bt=[%{public}s]",
                                round, pid, di, (unsigned long long)dport, (long long)dsys,
                                fmtOff(dpc).c_str(), fmtOff(dlr).c_str(), dbt.c_str());
                        }
                    }
                }
            }
        }).detach();

        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "Started full iOS 27 simulator root=%{public}s panel=%{public}ux%{public}u@%{public}uHz/%{public}uppi overlay=%{public}s",
            cfg.iosRoot.c_str(), panelW, panelH, panelHz, panelPpi, overlayPath.c_str());
    }).detach();

    return true;
}

void hm_ios_simulator_stop()
{
    auto &sim = Sim();
    std::lock_guard<std::mutex> lock(sim.mutex);
    if (!sim.running) return;
    // Keep launchd + SpringBoard resident across surface detaches so switching back
    // to Simulator Mode resumes the live iOS desktop instantaneously.
}

void hm_ios_simulator_touch(uint32_t finger, uint32_t phase, float normX, float normY, uint64_t timeNs)
{
    uint64_t nowNs = 0;
    hm_guest_clock(nullptr, 0, &nowNs);
    uint64_t ts = nowNs;
    // Use the real HarmonyOS hardware touch timestamp (`TouchEvent.timestamp`,
    // CLOCK_MONOTONIC ns) when it is within 5s of `hm_guest_clock` so iOS
    // velocity estimation and scroll prediction stay jitter-free.
    if (timeNs != 0) {
        const uint64_t diff = timeNs > nowNs ? (timeNs - nowNs) : (nowNs - timeNs);
        if (diff < 5000000000ULL) {
            ts = timeNs;
        }
    }
    HmDataPager::NotifyUserInteraction(2500);
    if (phase == 0) {
        g_pendingTouchDownNs.store(nowNs, std::memory_order_release);
    }
    const float clampedX = std::max(0.0f, std::min(1.0f, normX));
    const float clampedY = std::max(0.0f, std::min(1.0f, normY));
    if (finger >= 5) {
        hm_iokit_hid_touch(finger, phase, clampedX, clampedY, ts);
        return;
    }
    if (phase == 0) {
        {
            std::lock_guard<std::mutex> lock(g_touchCoalesceMutex);
            g_pendingMoves[finger].pending = false;
            g_lastMoveFlushNs = 0;
        }
        hm_iokit_hid_touch(finger, 0, clampedX, clampedY, ts);
        return;
    }
    if (phase == 1) {
        PendingTouchMove batch[5] {};
        bool doFlush = false;
        uint32_t qh = 0, qt = 0;
        hm_iokit_hid_queue_state(&qh, &qt);
        const uint32_t unreadBytes = HidQueueUnreadBytes(qh, qt);
        {
            std::lock_guard<std::mutex> lock(g_touchCoalesceMutex);
            g_pendingMoves[finger] = PendingTouchMove {true, clampedX, clampedY, ts};
            const uint64_t vsyncNs = hm_harmony_vsync_get_period_ns();
            const uint64_t minGapNs = ((vsyncNs ? vsyncNs : 8333333ULL) * 75ULL) / 100ULL;
            const uint64_t elapsedNs = (g_lastMoveFlushNs == 0 || nowNs <= g_lastMoveFlushNs)
                ? minGapNs
                : (nowNs - g_lastMoveFlushNs);
            // Coalesce high-frequency host touch samples to display VSync cadence
            // (~120Hz) AND backpressure on backboardd's IOSharedDataQueue (at most
            // 1 unread event already in flight) so a slow render frame can never
            // build up a multi-second backlog of stale MOVE coordinates.
            if (elapsedNs >= minGapNs && unreadBytes <= 380u) {
                for (uint32_t f = 0; f < 5; ++f) {
                    if (g_pendingMoves[f].pending) {
                        batch[f] = g_pendingMoves[f];
                        g_pendingMoves[f].pending = false;
                        doFlush = true;
                    }
                }
                if (doFlush) {
                    g_lastMoveFlushNs = nowNs;
                }
            }
        }
        if (doFlush) {
            for (uint32_t f = 0; f < 5; ++f) {
                if (batch[f].pending) {
                    hm_iokit_hid_touch(f, 1, batch[f].x, batch[f].y, batch[f].ts);
                }
            }
        }
        return;
    }
    // phase == 2 (UP) or 3 (CANCEL): flush the latest coalesced MOVE first so
    // UIScrollView / UIPanGestureRecognizer sees the exact pre-lift velocity,
    // then deliver UP/CANCEL immediately with zero backlog.
    PendingTouchMove finalMove {};
    {
        std::lock_guard<std::mutex> lock(g_touchCoalesceMutex);
        finalMove = g_pendingMoves[finger];
        g_pendingMoves[finger].pending = false;
        g_lastMoveFlushNs = 0;
    }
    if (finalMove.pending &&
        (std::fabs(finalMove.x - clampedX) > 1e-4f ||
         std::fabs(finalMove.y - clampedY) > 1e-4f ||
         finalMove.ts < ts)) {
        hm_iokit_hid_touch(finger, 1, finalMove.x, finalMove.y, finalMove.ts);
    }
    hm_iokit_hid_touch(finger, phase, clampedX, clampedY, ts);
}

extern "C" void hm_ios_simulator_touch_c(uint32_t finger, uint32_t phase, float normX, float normY, uint64_t timeNs)
{
    hm_ios_simulator_touch(finger, phase, normX, normY, timeNs);
}

void hm_ios_simulator_button(uint32_t usagePage, uint32_t usage, bool down, uint64_t timeNs)
{
    uint64_t ts = timeNs;
    if (ts == 0) {
        hm_guest_clock(nullptr, 0, &ts);
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                 "SimHidButton page=0x%{public}x usage=0x%{public}x down=%{public}d",
                 usagePage, usage, down ? 1 : 0);
    hm_iokit_hid_button(usagePage, usage, down, ts);
}

void hm_ios_simulator_scroll(float dx, float dy, uint64_t timeNs)
{
    uint64_t ts = timeNs;
    if (ts == 0) {
        hm_guest_clock(nullptr, 0, &ts);
    }
    hm_iokit_hid_scroll(dx, dy, ts);
}

void hm_ios_simulator_orientation(uint32_t orientation, uint64_t timeNs)
{
    uint64_t ts = timeNs;
    if (ts == 0) {
        hm_guest_clock(nullptr, 0, &ts);
    }
    uint32_t qh = 0, qt = 0, qp = 0;
    int32_t status = hm_iokit_hid_orientation(orientation, ts, &qh, &qt, &qp);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                 "SimHidOrientation orient=%{public}u ts=%{public}llu status=%{public}d head=%{public}u tail=%{public}u pid=%{public}u",
                 orientation, static_cast<unsigned long long>(ts), status, qh, qt, qp);
}

void hm_ios_simulator_motion(double ax, double ay, double az, double gx, double gy, double gz, uint64_t timeNs)
{
    uint64_t ts = timeNs;
    if (ts == 0) {
        hm_guest_clock(nullptr, 0, &ts);
    }
    hm_iokit_hid_motion(ax, ay, az, gx, gy, gz, ts);
}

void hm_ios_simulator_set_battery(uint32_t percent, bool charging, bool external)
{
    hm_iokit_set_battery(percent, charging, external);
}

bool hm_ios_simulator_attach_app_window(uint32_t pid, uint64_t sessionHandle, const std::string &bundleId)
{
    if (pid == 0 || sessionHandle == 0) return false;
    return hm_vpm_attach_app_window(
        pid, sessionHandle, 0, bundleId.c_str(), &OnProjectedAppPresentSurface);
}

bool hm_ios_simulator_detach_app_window(uint32_t pid)
{
    return hm_vpm_detach_app_window(pid);
}

void hm_ios_simulator_set_active_projected_window(uint64_t sessionHandle)
{
    const uint64_t prev = g_activeProjectedWindowHandle.exchange(sessionHandle, std::memory_order_acq_rel);
    if (prev != sessionHandle) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "Active projected window handle %{public}llu -> %{public}llu",
            static_cast<unsigned long long>(prev),
            static_cast<unsigned long long>(sessionHandle));
    }
}

void hm_ios_simulator_clear_active_projected_window(uint64_t sessionHandle)
{
    if (sessionHandle == 0) return;
    uint64_t expected = sessionHandle;
    if (g_activeProjectedWindowHandle.compare_exchange_strong(
            expected, 0, std::memory_order_acq_rel, std::memory_order_acquire)) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "Cleared active projected window handle=%{public}llu",
            static_cast<unsigned long long>(sessionHandle));
    }
}

bool hm_ios_simulator_open_app(const std::string &bundleId)
{
    if (bundleId.empty()) return false;
    {
        std::lock_guard<std::mutex> lock(g_pendingOpenAppMutex);
        g_pendingOpenAppBundleId = bundleId;
    }
    const uint64_t seq = g_pendingOpenAppSeq.fetch_add(1, std::memory_order_acq_rel) + 1;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
        "Queued VPM open_app bundleId=%{public}s seq=%{public}llu",
        bundleId.c_str(), static_cast<unsigned long long>(seq));
    return true;
}

extern "C" bool hm_ios_simulator_open_app_c(const char *bundleId)
{
    if (!bundleId || bundleId[0] == '\0') return false;
    return hm_ios_simulator_open_app(std::string(bundleId));
}

bool hm_ios_simulator_has_pending_open_app()
{
    return g_pendingOpenAppSeq.load(std::memory_order_acquire) !=
        g_handledOpenAppSeq.load(std::memory_order_acquire);
}

bool hm_ios_simulator_take_pending_open_app(std::string &outBundleId)
{
    const uint64_t pending = g_pendingOpenAppSeq.load(std::memory_order_acquire);
    const uint64_t handled = g_handledOpenAppSeq.load(std::memory_order_acquire);
    if (pending == handled) return false;
    // Wait until SpringBoard has finished initial Home Screen bring-up before
    // requesting FrontBoard/LaunchServices to open the target app.
    if (!g_prewarmHomeReady.load(std::memory_order_acquire) &&
        Sim().presentedFrames.load(std::memory_order_acquire) < 30) {
        return false;
    }
    std::lock_guard<std::mutex> lock(g_pendingOpenAppMutex);
    if (g_pendingOpenAppBundleId.empty()) {
        g_handledOpenAppSeq.store(pending, std::memory_order_release);
        return false;
    }
    outBundleId = g_pendingOpenAppBundleId;
    g_handledOpenAppSeq.store(pending, std::memory_order_release);
    return true;
}

