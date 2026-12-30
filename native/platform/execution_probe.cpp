#include "execution_probe/internal.h"
#include "signed_guest_view.h"
#include "execution_probe/kit_bridges.h"
#include "../graphics/ca_layer_renderer.h"
#if defined(__aarch64__)
#include <sys/auxv.h>
#include <asm/hwcap.h>
#include "darwin_probes.h"
#include "packed_bootstrap.h"
#ifdef HM_HAS_AOT_TARGET
#include "target_image.h"
#endif
#endif
#include "code_signature.h"
#include "guest_files.h"
#include "guest_network.h"
#include "harmony_surface.h"
#include "objc_aot.h"
#if defined(__OHOS__)
#include <window_manager/oh_display_manager.h>
#endif

extern "C" void hm_vpm_apply_spawn_ports(HmProcess *process);
extern "C" void hm_vpm_wait_if_suspended(const HmProcess *process);
extern "C" bool hm_vpm_stash_exec_state(HmProcess *process);

using namespace hm::probe;

namespace hm::probe {
void ConfigureHostDisplay(HmProcess *process)
{
    uint32_t surfaceWidth = 0, surfaceHeight = 0;
    if (hm_harmony_surface_get_geometry(&surfaceWidth, &surfaceHeight)) {
        const float scale = static_cast<float>(CurrentSession().hostSurfacePixelRatio.load(std::memory_order_acquire));
        hm_process_set_display(process, surfaceWidth, surfaceHeight, scale, scale);
    }
#if defined(__OHOS__)
    // This API is present in the SDK but not in every device system image.
    // Keep it optional so a missing display service cannot prevent the native
    // compatibility module itself from loading.
    void *library = dlopen("libnative_display_manager.so", RTLD_NOW | RTLD_LOCAL);
    if (!library) return;
    using GetInt = NativeDisplayManager_ErrorCode (*)(int32_t *);
    using GetFloat = NativeDisplayManager_ErrorCode (*)(float *);
    using GetRate = NativeDisplayManager_ErrorCode (*)(uint32_t *);
    auto getWidth = reinterpret_cast<GetInt>(dlsym(library, "OH_NativeDisplayManager_GetDefaultDisplayWidth"));
    auto getHeight = reinterpret_cast<GetInt>(dlsym(library, "OH_NativeDisplayManager_GetDefaultDisplayHeight"));
    auto getScale = reinterpret_cast<GetFloat>(
        dlsym(library, "OH_NativeDisplayManager_GetDefaultDisplayVirtualPixelRatio"));
    auto getRate = reinterpret_cast<GetRate>(
        dlsym(library, "OH_NativeDisplayManager_GetDefaultDisplayRefreshRate"));
    uint32_t refreshRate = 0;
    if (getRate && getRate(&refreshRate) == DISPLAY_MANAGER_OK) {
        // LTPO panels often report 60Hz while idle at launch even though the
        // panel supports 120Hz when driven via OH_DisplaySoloist. Promote to
        // 120Hz when libnative_display_soloist.so is present so iOS CADisplay,
        // UIUpdateLink, and UIScrollView physics run at full 120Hz.
        if (refreshRate == 60) {
            if (void *solo = dlopen("libnative_display_soloist.so", RTLD_NOW | RTLD_LOCAL)) {
                dlclose(solo);
                refreshRate = 120;
            }
        }
        hm_process_set_display_refresh_rate(process, refreshRate);
    }
    int32_t width = 0, height = 0;
    float scale = 0.0f;
    if (getWidth && getHeight && getScale &&
        getWidth(&width) == DISPLAY_MANAGER_OK && getHeight(&height) == DISPLAY_MANAGER_OK &&
        getScale(&scale) == DISPLAY_MANAGER_OK && width > 0 && height > 0 && scale > 0.0f) {
        hm_process_set_display(process, static_cast<uint32_t>(width),
            static_cast<uint32_t>(height), scale, scale);
    }
    dlclose(library);
#endif
}
} // namespace hm::probe

HmProbeResult hm_start_cached_dyld(const void *appHeader,const std::string &executable,const std::string &sysroot)
{
    static std::mutex cacheMutex;
    std::lock_guard<std::mutex> lock(cacheMutex);
    auto cache=hm_prepare_cache_image();
    return hm_start_prepared_dyld(cache,appHeader,executable,sysroot,LegacySession());
}

HmProbeResult hm_start_prepared_dyld(HmCacheImage &cache,const void *appHeader,
    const std::string &executable,const std::string &sysroot,GuestSessionState &session)
{
    HmProbeResult result;
    result.mode="apple-dyld-bootstrap";
#if defined(__aarch64__)
    GuestSessionScope sessionScope(session);
    if (!cache.error.empty()) { result.status = cache.error; return result; }
#ifdef HM_HAS_AOT_TARGET
    HmTargetScope targetScope(cache.target.get());
#endif
#ifdef HM_HAS_AOT_TARGET
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios",
        "Target/cache UUID match: %{public}d", cache.base &&
        std::memcmp(cache.base + 88, HM_TARGET_OBJC_CACHE_UUID, 16) == 0 ? 1 : 0);
#endif
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Cached dyld image prepared; memoryContext=per-image-v1 targetContext=scoped-v1 executionSession=per-guest-v1 objcContext=per-image-v1");
    if (!cache.bootstrapBase) { result.status = "requires-standalone-dyld"; return result; }
    cache.sysroot = sysroot.c_str();
    if (session.timeSharedSlot >= 0) {
        hm_cache_set_data_time_shared(cache, true);
        hm_timeshare_slot_acquire(session.timeSharedSlot, &session, nullptr);
    }
    const auto cacheData = hm_prepare_cache_data(cache);
    if (session.timeSharedSlot >= 0) {
        if (cacheData.empty()) {
            session.timeSharedPager = hm_cache_data_pager(cache);
            hm_timeshare_slot_bind_pager(session.timeSharedSlot, &session, session.timeSharedPager);
        }
        hm_timeshare_slot_release(session.timeSharedSlot);
    }
    if (!cacheData.empty()) { result.status = cacheData; return result; }
    const auto dynamicData = hm_prepare_cache_dynamic_data(cache);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Cached dyld dynamic data prepared");
    if (!dynamicData.empty()) { result.status = dynamicData; return result; }
    const auto commpage = hm_prepare_commpage();
    if (!commpage.empty()) { result.status = commpage; return result; }
    constexpr size_t stackSize = 1024 * 1024, guardSize = 0x4000;
    auto *allocation = static_cast<uint8_t *>(mmap(nullptr, stackSize + 2 * guardSize, PROT_NONE,
        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    if (allocation == MAP_FAILED) { result.status = "dyld-stack-allocation-failed"; result.error = errno; return result; }
    auto *stack = allocation + guardSize;
    cache.stack = stack;
    cache.stackSize = stackSize;
    cache.executable = executable.c_str();
    cache.sysroot = sysroot.c_str();
    cache.fullSimulatorRoot = true;
    session.execReplaced = false;
    const auto signature = hm_prepare_code_signature(cache);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Cached dyld code signature prepared");
    if (!signature.empty()) { munmap(allocation, stackSize + 2 * guardSize); result.status = signature; return result; }
    uint64_t sp = 0;
    std::vector<const char *> argvPtrs;
    argvPtrs.reserve(session.customArgv.size());
    for (const auto &a : session.customArgv) argvPtrs.push_back(a.c_str());
    std::vector<const char *> envpPtrs;
    envpPtrs.reserve(session.customEnvp.size());
    for (const auto &e : session.customEnvp) envpPtrs.push_back(e.c_str());
    const int32_t stackBuildErr = (mprotect(stack, stackSize, PROT_READ | PROT_WRITE) != 0) ? -10 :
        hm_build_boot_stack_full(stack, stackSize, reinterpret_cast<uintptr_t>(appHeader),
            executable.c_str(),
            argvPtrs.empty() ? nullptr : argvPtrs.data(), argvPtrs.size(),
            envpPtrs.empty() ? nullptr : envpPtrs.data(), envpPtrs.size(),
            &sp);
    if (stackBuildErr != 0) {
        result.status = "dyld-stack-setup-failed";
        result.error = errno;
    } else {
        const uint32_t createPid = session.logicalPid
            ? static_cast<uint32_t>(session.logicalPid)
            : static_cast<uint32_t>(getpid());
        const uint32_t createPpid = session.parentLogicalPid;
        auto *process = hm_process_create(createPid, createPpid, gettid());
        if (!process) result.status = "process-create-failed";
        else {
            hm_process_set_executable(process, executable.c_str(), executable.size());
            hm_process_set_main_stack(process, reinterpret_cast<uintptr_t>(stack) + stackSize, stackSize);
            ConfigureHostDisplay(process);
            hm_process_set_vm_protect(process, hm_cache_vm_protect, &cache);
            hm_process_set_getentropy(process, hm_guest_getentropy);
            hm_process_set_memory(process, hm_guest_copy_in, hm_guest_copy_out, reinterpret_cast<uintptr_t>(cache.base));
            hm_process_set_clock(process, hm_guest_clock);
            hm_process_set_console(process, hm_guest_console);
            hm_process_set_vm_map(process, hm_guest_vm_map);
            hm_process_set_vm_reallocate(process, hm_guest_vm_reallocate);
            hm_process_set_vm_remap(process, hm_objc_aot_remap);
            hm_process_set_map_file(process, hm_guest_map_file);
            hm_process_set_aot_map_file(process, hm_objc_aot_map_file);
            hm_process_set_fcntl(process, hm_objc_aot_fcntl);
            hm_process_set_vm_deallocate(process, hm_guest_vm_deallocate);
            hm_process_set_files(process, hm_guest_open, hm_guest_close, hm_guest_duplicate);
            hm_process_set_network(process, hm_guest_net_socket_create,
                hm_guest_net_connect, hm_guest_net_send, hm_guest_net_receive,
                hm_guest_net_shutdown, hm_guest_net_fcntl);
            hm_process_set_network_readiness(process,
                hm_guest_net_socket_error, hm_guest_net_poll);
            hm_process_set_file_stat(process, hm_guest_file_stat);
            hm_process_set_file_io(process, hm_guest_file_read, hm_guest_file_seek);
            hm_process_set_file_read_into(process, hm_guest_file_read_into);
            hm_process_set_file_mutation(process, hm_guest_file_write, hm_guest_file_mutate, hm_guest_file_sync);
            hm_process_set_file_readlink(process, hm_guest_file_readlink);
            hm_process_set_file_truncate(process, hm_guest_file_truncate);
            hm_process_set_directory_reader(process, hm_guest_read_directory);
            hm_process_set_xattr(process, hm_guest_xattr);
            hm_process_set_code_signature(process, hm_guest_code_signature_blob);
            hm_process_set_resolve_file_id(process, hm_guest_resolve_file_id);
            hm_vpm_apply_spawn_ports(process);
            hm_vpm_wait_if_suspended(process);
            result.dyldEntered = true;
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios",
                "Entering Apple dyld entry=0x%{public}llx pid=%{public}u exe=%{public}s",
                (unsigned long long)cache.entry, createPid, executable.c_str());
            uint64_t dyldEntryNs = 0;
            hm_guest_clock(nullptr, 0, &dyldEntryNs);
            session.dyldEntryNs.store(dyldEntryNs, std::memory_order_release);
            Execute(cache.entry, result, 0, process, 0, reinterpret_cast<void *>(sp), appHeader, &cache, &session);
            result.selfRebaseWitness = hm_bootstrap_rebase_witness(cache);
            session.execReplaced = hm_vpm_stash_exec_state(process);
            hm_process_destroy(process);
            result.status = result.status == "diagnostic-timeout" ? "dyld-diagnostic-timeout" :
                result.status == "execution-cancelled" ? "dyld-execution-cancelled" :
                result.signal == SIGTRAP && static_cast<int32_t>(result.syscall) == 521 ? "dyld-aborted" :
                result.signal == SIGTRAP && unsupportedDarwinCall ? "dyld-needs-darwin-call" :
                result.signal ? "dyld-execution-fault" : "dyld-returned-unexpectedly";
        }
    }
    std::ostringstream detail;
    const bool inBootstrap = cache.bootstrapBase && result.faultPc >= reinterpret_cast<uintptr_t>(cache.bootstrapBase) &&
        result.faultPc - reinterpret_cast<uintptr_t>(cache.bootstrapBase) < cache.bootstrapSpan;
    detail << "iOS 27 " << (cache.bootstrapBase ? "standalone" : "cached") << " dyld; " << cache.rebases
        << " cache rebases; PAC=" << (hm_guest_pac_is_stripped() ? "strip" : "hardware")
        << ". PC " << (inBootstrap ? "bootstrap" : "cache") << "+0x"
        << std::hex << (result.faultPc ? result.faultPc - reinterpret_cast<uintptr_t>(inBootstrap ? cache.bootstrapBase : cache.base) : 0)
        << ", fault address 0x" << result.faultAddress << ", lr=0x" << faultLr << std::dec << ", x16=" << result.syscall
        << ". Args" << std::hex;
    for (auto argument : faultArguments) detail << " 0x" << argument;
    detail << ". x19..x30";
    for (auto value : faultRegisters) detail << " 0x" << value;
    if (dispatchFaultCall) {
        detail << ". faultDuringDispatch=" << dispatchFaultCall << " args";
        for (auto value : dispatchFaultArguments) detail << " 0x" << std::hex << value;
        if (dispatchFaultPath[0]) detail << ", dispatchPath=\"" << dispatchFaultPath << '"';
        detail << std::dec;
    }
    detail << ". x8..x18";
    for (auto value : faultVolatile) detail << " 0x" << value;
    detail << ". sp=0x" << faultSp;
    if (capturedFaultStack) {
        static constexpr char stackHex[] = "0123456789abcdef";
        detail << " stack@sp=";
        for (auto byte : faultStackBytes) {
            detail << stackHex[byte >> 4] << stackHex[byte & 15];
        }
    }
    if (capturedFaultPc) {
        static constexpr char pcHex[] = "0123456789abcdef";
        detail << " bytes@pc=";
        for (auto byte : faultPcBytes) {
            detail << pcHex[byte >> 4] << pcHex[byte & 15];
        }
    }
    if (faultFrameCount > 0) {
        const auto cacheStart = reinterpret_cast<uintptr_t>(cache.base);
        const auto appStart = reinterpret_cast<uintptr_t>(appHeader);
        detail << ". bt=";
        for (size_t i = 0; i < faultFrameCount; ++i) {
            if (i) detail << " <- ";
            const uint64_t addr = faultFrames[i];
            if (cacheStart && addr >= cacheStart && addr - cacheStart < 0x180000000ULL) {
                detail << "cache+0x" << std::hex << (addr - cacheStart);
            } else if (appStart && addr >= appStart && addr - appStart < 0x20000000ULL) {
                detail << "app+0x" << std::hex << (addr - appStart);
            } else {
                detail << "0x" << std::hex << addr;
            }
        }
    }
    detail << ". app header=0x" << reinterpret_cast<uintptr_t>(appHeader)
        << ", guest stack=0x" << reinterpret_cast<uintptr_t>(cache.stack) << "+0x" << cache.stackSize;
    if (capturedX17) {
        constexpr char hex[] = "0123456789abcdef";
        detail << ". bytes@x17=";
        for (auto byte : faultX17Bytes) detail << hex[byte >> 4] << hex[byte & 15];
    }
    if (faultString[0]) detail << ", x20 string \"" << faultString << '\"';
    if (faultFormat[0]) detail << ", x2 string \"" << faultFormat << '\"';
    if (capturedDiagnosticRegisters) {
        detail << ". diagnostic registers";
        for (size_t i = 0; i < std::size(diagnosticRegisters); ++i)
            detail << " x" << std::dec << i << "=0x" << std::hex << diagnosticRegisters[i];
    }
    detail << ". lazyDataPages=" << std::dec << hm_cache_data_pages(&cache);
    if (hm_cache_data_error(&cache)[0]) detail << ", dataPager=" << hm_cache_data_error(&cache);
    if (result.redToBlueVerified) {
        detail << ". Valid guest pixels verify a red-to-blue content update.";
    } else if (result.contentUpdateVerified) {
        detail << ". Distinct valid guest frames verify a content update.";
    } else if (result.validFrameGenerated) {
        detail << ". A valid guest frame was generated; a changed second frame is not verified.";
    } else if (result.sceneCreated) {
        detail << ". A guest scene exists; no valid guest frame was generated.";
    } else if (result.appExecuted) {
        detail << ". Original App code executed; scene creation is incomplete.";
    } else if (result.dyldEntered) {
        detail << ". Apple dyld was entered; original App code did not execute.";
    } else {
        detail << ". Apple dyld was not entered.";
    }
    result.detail = detail.str();
    munmap(allocation, stackSize + 2 * guardSize);
#else
    result.status = "unsupported-architecture";
#endif
    return result;
}

HmProbeResult hm_darwin_execution_probe()
{
    HmProbeResult result;
    result.mode = "darwin-arm64-syscall-bridge";
#if defined(__aarch64__)
    HmProcess *process = hm_process_create(getpid(), getppid(), gettid());
    if (!process) { result.status = "process-create-failed"; return result; }
    struct Fixture { const uint8_t *image; size_t codeSize; int expected; };
    const Fixture fixtures[] = {
        {hm_darwin_getpid_image, HM_DARWIN_GETPID_CODE_SIZE, getpid()},
        {hm_darwin_unix_error_image, HM_DARWIN_UNIX_ERROR_CODE_SIZE, 78},
        {hm_darwin_mach_self_image, HM_DARWIN_MACH_SELF_CODE_SIZE, 0x103},
        {hm_darwin_mach_error_image, HM_DARWIN_MACH_ERROR_CODE_SIZE, 46},
    };
    uint64_t traps = 0;
    for (const auto &fixture : fixtures) {
        const bool passed = Execute(const_cast<uint8_t *>(fixture.image) + 0x1000,
            result, fixture.expected, process, fixture.codeSize);
        traps += result.traps;
        if (!passed) break;
    }
    result.traps = traps;
    if (result.status == "passed" && traps != 4) result.status = "trap-count-mismatch";
    hm_process_destroy(process);
    result.detail = "Darwin getpid, BSD ENOSYS/carry, Mach task identity and unsupported Mach return crossed the signed AOT trap boundary. This is not App startup.";
#else
    result.status = "unsupported-architecture";
#endif
    return result;
}

#if defined(__aarch64__)
extern "C" const uint8_t hm_packaged_probe_image[4104];
extern "C" int hm_pac_probe_entry();
#endif

HmProbeResult hm_pac_execution_probe()
{
    HmProbeResult result;
    result.mode = "arm64e-hardware-pac";
#if defined(__aarch64__)
    Execute(reinterpret_cast<void *>(hm_pac_probe_entry), result);
    const unsigned long hwcap = getauxval(AT_HWCAP);
    std::ostringstream hardware;
    hardware << "AT_HWCAP=0x" << std::hex << hwcap;
#ifdef HWCAP_PACA
    hardware << "; PACA: " << ((hwcap & HWCAP_PACA) ? "yes" : "no");
#endif
#ifdef HWCAP_PACG
    hardware << "; PACG: " << ((hwcap & HWCAP_PACG) ? "yes" : "no");
#endif
    hardware << ". PACIBSP/AUTIBSP and PACIA/BLRAA used this HAP process's keys. Apple cache pointers still require rebasing and signing with these keys.";
    result.detail = hardware.str();
#else
    result.status = "unsupported-architecture";
#endif
    return result;
}

#if defined(__aarch64__)
static uint64_t SignChainedPointer(uint64_t value, uint64_t storage,
    uint16_t diversity, uint8_t key, uint8_t addressDiversity)
{
    const uint64_t modifier = addressDiversity ?
        ((storage & 0x0000ffffffffffffULL) | (static_cast<uint64_t>(diversity) << 48)) : diversity;
    return hm_hardware_pac_sign_pointer(value, modifier, key);
}
#endif

HmProbeResult hm_authenticated_rebase_probe()
{
    HmProbeResult result;
    result.mode = "arm64e-bootstrap-chained-rebase";
#if defined(__aarch64__)
    // This image is isolated test state; serialize the whole mutation/call/reset cycle.
    static std::mutex rebaseMutex;
    std::lock_guard<std::mutex> lock(rebaseMutex);
    auto *mapped = const_cast<uint8_t *>(hm_bootstrap_image);
    uint64_t rebased = 0;
    int status = hm_reset_bootstrap_data(hm_bootstrap_original, HM_BOOTSTRAP_ORIGINAL_SIZE,
        mapped, HM_BOOTSTRAP_SPAN);
    if (status == 0) status = hm_apply_bootstrap_rebases(hm_bootstrap_original,
        HM_BOOTSTRAP_ORIGINAL_SIZE, mapped, HM_BOOTSTRAP_SPAN, SignChainedPointer, &rebased);
    if (status == 0 && rebased == 1) {
        Execute(mapped + HM_BOOTSTRAP_ENTRY_OFFSET, result);
    } else {
        result.status = "bootstrap-relocation-failed"; result.error = status;
    }
    hm_reset_bootstrap_data(hm_bootstrap_original, HM_BOOTSTRAP_ORIGINAL_SIZE, mapped, HM_BOOTSTRAP_SPAN);
    result.detail = "A self-contained MH_DYLINKER rebase was relocated and signed using its actual slot address/key/diversity, then called through BLRAA. No Apple dyld or App entry was called.";
#else
    result.status = "unsupported-architecture";
#endif
    return result;
}

HmProbeResult hm_boot_stack_execution_probe(const void *appHeader)
{
    HmProbeResult result;
    result.mode = "darwin-initial-stack";
#if defined(__aarch64__)
    const size_t page = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    const size_t stackSize = 1024 * 1024;
    void *mapping = mmap(nullptr, stackSize + 2 * page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (mapping == MAP_FAILED) { result.status = "stack-allocation-failed"; result.error = errno; return result; }
    auto *stack = static_cast<uint8_t *>(mapping) + page;
    if (mprotect(stack, stackSize, PROT_READ | PROT_WRITE) != 0) {
        result.status = "stack-protection-failed"; result.error = errno;
    } else {
        uint64_t pointer = 0;
        const int status = hm_build_boot_stack(stack, stackSize, reinterpret_cast<uint64_t>(appHeader),
            "/apps/SwiftUIHelloWorld.app/SwiftUIHelloWorld", &pointer);
        if (status == 0) {
            Execute(reinterpret_cast<void *>(hm_boot_stack_probe_entry), result, 42, nullptr, 0,
                reinterpret_cast<void *>(pointer), appHeader);
        } else { result.status = "stack-build-failed"; result.error = status; }
    }
    munmap(mapping, stackSize + 2 * page);
    result.detail = "Entered an isolated RW guest stack with the target Mach-O header, argc/argv, envp and Apple executable_path arguments. Apple dyld has not been called.";
#else
    result.status = "unsupported-architecture";
#endif
    return result;
}

HmProbeResult hm_packaged_execution_probe()
{
    HmProbeResult result;
    result.mode = "mach-o-aot-elf";
#if defined(__aarch64__)
    HmProbePlan plan {};
    if (hm_probe_plan(hm_packaged_probe_image, sizeof(hm_packaged_probe_image), &plan) != 0) {
        result.status = "invalid-fixture";
        return result;
    }
    Execute(const_cast<uint8_t *>(hm_packaged_probe_image) + plan.entry_offset, result);
    result.detail = "Executed original Mach-O __TEXT bytes embedded unchanged in a HAP-signed ELF. This is the standalone probe, not SwiftUI.";
#else
    result.status = "unsupported-architecture";
    result.detail = "An ARM64 physical device is required.";
#endif
    return result;
}

HmProbeResult hm_run_probe(const std::string &path, bool macho)
{
    HmProbeResult result;
    result.mode = macho ? "mach-o-file-rx" : "raw-file-rx";
#if !defined(__aarch64__)
    result.status = "unsupported-architecture";
    result.detail = "An ARM64 physical device is required.";
    return result;
#else
    std::ifstream input(path, std::ios::binary | std::ios::ate);
    if (!input || input.tellg() < 0 || input.tellg() > 1024 * 1024) {
        result.status = "invalid-fixture";
        result.detail = "Missing or oversized probe fixture.";
        return result;
    }
    std::vector<uint8_t> bytes(static_cast<size_t>(input.tellg()));
    input.seekg(0);
    if (!input.read(reinterpret_cast<char *>(bytes.data()), bytes.size())) {
        result.status = "invalid-fixture";
        return result;
    }
    HmProbePlan plan {};
    if (macho) {
        const int status = hm_probe_plan(bytes.data(), bytes.size(), &plan);
        if (status != 0) {
            result.status = "invalid-fixture";
            result.detail = "Rust rejected the Mach-O probe: " + std::to_string(status);
            return result;
        }
    } else {
        const std::vector<uint8_t> expected {0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6};
        if (bytes != expected) { result.status = "invalid-fixture"; return result; }
    }
    const int fd = open(path.c_str(), O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        result.status = "open-failed"; result.error = errno; result.detail = strerror(errno);
        return result;
    }
    void *mapping = mmap(nullptr, bytes.size(), PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0);
    result.error = mapping == MAP_FAILED ? errno : 0;
    close(fd);
    if (mapping == MAP_FAILED) {
        result.status = "mapping-denied";
        result.detail = strerror(result.error);
        return result;
    }
    auto *entry = static_cast<char *>(mapping) + plan.slice_offset + plan.entry_offset;
    __builtin___clear_cache(entry, entry + 8);
    Execute(entry, result);
    munmap(mapping, bytes.size());
    result.detail = result.status == "passed" ? "Executed mov w0,#42; ret from a file-backed RX mapping." :
        "RX mapping succeeded but entering the audited ARM64 fixture failed.";
    return result;
#endif
}

uint64_t HmGuestObjcRuntimeSymbol(const char *name)
{
    return GuestObjcRuntimeSymbol(name);
}
