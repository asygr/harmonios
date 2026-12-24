#pragma once
#include "internal.h"

#if defined(__aarch64__)
namespace hm::probe {
struct GuestWorkers;
struct GuestWorkers {
    struct Worker {
        uint64_t allocation = 0, workloop = 0;
        uint64_t calls = 0, parks = 0, rootCalls = 0, rootParks = 0, pc = 0, lr = 0, address = 0;
        int signal = 0;
        int64_t syscall = 0;
        bool primaryFault = false;
        uint32_t startupFaults = 0;
        bool retired = false;
        std::string diagnostics;
        std::thread host;
    } workers[64];
    static constexpr uint32_t DynamicSlots = 96;
    static constexpr size_t DynamicHostCount = 96;
    std::thread dynamicHosts[DynamicHostCount];
    size_t activeWorkerCount = 16;
    size_t workersLaunched = 0;
    size_t workersBusy = 0;
    std::mutex workersMutex;
    size_t dynamicHostsLaunched = 0;
    size_t dynamicHostsBusy = 0;
    std::mutex dynamicMutex;
    uint64_t dynamicCalls = 0;
    bool dynamicPrimaryFault = false;
    uint32_t dynamicStartupFaults = 0;
    bool dynamicRetired = false;
    std::string dynamicDiagnostics;
    HmProcess *process;
    const HmCacheImage *cache;
    const uint8_t *app;
    GuestSessionState *session;
    std::atomic<bool> stopping {false};
    std::atomic<bool> timedOut {false};
    std::atomic<bool> managerPoisoned {false};
    std::mutex timerMutex;
    std::mutex anonymousEventMutex;
    std::condition_variable timerCondition;
    bool timerDone = false;
    std::thread timer;
    uint64_t sharedTimerId = 0;
    static constexpr size_t Guard = 0x4000, Stack = 512 * 1024, Pthread = 0x8000;
    static constexpr size_t Allocation = 2 * Guard + Stack + Pthread;

    GuestWorkers(HmProcess *p, const HmCacheImage *c, const uint8_t *a);
    bool Stop();
    void Run(Worker &worker, uint64_t id);
    void RunDynamic();
    bool Start();
    std::string Finish();
};
} // namespace hm::probe
#endif
