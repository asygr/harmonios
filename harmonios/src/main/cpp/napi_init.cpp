#include "napi/native_api.h"
#include "harmonios.h"
#include "execution_probe.h"
#include "guest_registry.h"
#include "vpm_daemons.h"
#include "vpm_simulator.h"
#include "vpm_hardware_bridge.h"
#include "entry_prologue.h"
#include "harmony_surface.h"
#include "frame_diagnostics.h"
extern "C" {
size_t hm_docpicker_poll_request(uint64_t handle, char *outJson, size_t capacity);
bool hm_docpicker_post_result(uint64_t handle, uint64_t requestId, bool cancelled, const char *pathsJson);
size_t hm_share_poll_request(uint64_t handle, char *outJson, size_t capacity);
bool hm_share_post_result(uint64_t handle, uint64_t requestId, bool completed);
bool hm_share_post_open_url(uint64_t handle, const char *url);
bool hm_share_poll_outbound_url(uint64_t handle, char *outUrl, size_t urlCap, char *outBundleId, size_t bidCap);
size_t hm_urlsession_poll_requests(uint64_t handle, char *outJson, size_t capacity);
bool hm_urlsession_post_response(
    uint64_t handle, uint64_t requestId, int32_t statusCode, const char *headersJson,
    const uint8_t *body, size_t bodyLen, int32_t errorCode, const char *errorMsg);
bool hm_gles_attach_surface(uint64_t handle, const char *surfaceId, uint32_t width, uint32_t height);
void hm_gles_detach_surface(uint64_t handle);
char *hm_scan_ios_root_apps(const char *ios_root, const char *icon_cache_dir);
int32_t hm_start_ios_app_bridge_server(const char *ios_root, const char *icon_cache_dir);
void hm_ios_apps_free_str(char *ptr);
int32_t hm_sim_take_hinge_angle();
__attribute__((weak)) void hm_iokit_set_duo_hinge(float angle_deg, uint32_t posture);
__attribute__((weak)) void hm_iokit_set_duo_show_bezel(bool show);
__attribute__((weak)) void hm_iokit_set_duo_crease(float x, float y, float w, float h);
__attribute__((weak)) void hm_iokit_set_display_geometry(
    uint32_t width_px, uint32_t height_px, uint32_t ppi, uint32_t hz);
__attribute__((weak)) void hm_sysctl_set_device_model_override(const char *model);
}
#include <hilog/log.h>
#include <memory>
#include <string>
#include <fstream>
#include <vector>
#include <mutex>
#include <atomic>
#include <cerrno>
#include <cstring>
#include <cmath>
#include <sstream>
#include <dlfcn.h>
#include <sys/stat.h>
#include <sys/mman.h>
#ifdef HM_HAS_AOT_TARGET
#include "target_image.h"
#endif

extern "C" int32_t hm_metal_probe_render_json(char *output, size_t outputLen);

namespace {
std::atomic<bool> diagnosticsRunning {false};

struct DiagnosticsWork {
    napi_async_work work = nullptr;
    napi_deferred deferred = nullptr;
    std::string directory, executable, sysroot, report;
    bool privateSession=false;
    HmProbeResult raw, macho, packaged;
    HmProbeResult target;
    HmProbeResult darwin;
    HmProbeResult pac;
    HmProbeResult bootStack;
    HmProbeResult rebase;
    HmProbeResult dyld;
};

napi_value Text(napi_env env, const std::string &text)
{
    napi_value value;
    napi_create_string_utf8(env, text.c_str(), text.size(), &value);
    return value;
}

void SetText(napi_env env, napi_value object, const char *name, const std::string &text)
{
    napi_set_named_property(env, object, name, Text(env, text));
}

void SetInt(napi_env env, napi_value object, const char *name, int number)
{
    napi_value value;
    napi_create_int32(env, number, &value);
    napi_set_named_property(env, object, name, value);
}

void SetCount(napi_env env, napi_value object, const char *name, uint64_t number)
{
    napi_value value;
    napi_create_double(env, static_cast<double>(number), &value);
    napi_set_named_property(env, object, name, value);
}

void SetBool(napi_env env, napi_value object, const char *name, bool state)
{
    napi_value value;
    napi_get_boolean(env, state, &value);
    napi_set_named_property(env, object, name, value);
}

napi_value ProbeObject(napi_env env, const HmProbeResult &probe)
{
    napi_value value;
    napi_create_object(env, &value);
    SetText(env, value, "mode", probe.mode);
    SetText(env, value, "status", probe.status);
    SetText(env, value, "detail", probe.detail);
    SetInt(env, value, "value", probe.value);
    SetInt(env, value, "errno", probe.error);
    SetInt(env, value, "signal", probe.signal);
    SetCount(env, value, "traps", probe.traps);
    SetCount(env, value, "trapFallbackCount", probe.trapFallbackCount);
    SetCount(env, value, "swiftVwtAddressBridges", probe.swiftVwtAddressBridges);
    SetCount(env, value, "directCallCount", probe.directCallCount);
    SetText(env, value, "cacheBase", std::to_string(probe.cacheBase));
    napi_value scene;
    napi_create_object(env, &scene);
    SetInt(env, scene, "stage", probe.sceneStage);
    SetInt(env, scene, "signal", probe.sceneSignal);
    SetBool(env, scene, "faulted", probe.sceneFaulted);
    SetBool(env, scene, "created", probe.sceneCreated);
    SetBool(env, scene, "windowCreated", probe.windowCreated);
    SetText(env, scene, "faultPc", std::to_string(probe.sceneFaultPc));
    SetText(env, scene, "window", std::to_string(probe.sceneWindow));
    SetText(env, scene, "rootViewController", std::to_string(probe.sceneRootController));
    SetText(env, scene, "rootView", std::to_string(probe.sceneRootView));
    napi_set_named_property(env, value, "scene", scene);
    SetText(env, value, "faultPc", std::to_string(probe.faultPc));
    SetText(env, value, "faultAddress", std::to_string(probe.faultAddress));
    SetText(env, value, "syscall", std::to_string(probe.syscall));
    SetText(env, value, "requestPath", probe.requestPath);
    SetText(env, value, "message", probe.message);
    SetText(env, value, "unsupportedCalls", probe.unsupportedCalls);
    SetBool(env, value, "selfRebaseWitness", probe.selfRebaseWitness);
    SetBool(env, value, "dyldEntered", probe.dyldEntered);
    SetCount(env, value, "entryWitnessTrapCount", probe.entryWitnessTrapCount);
    SetBool(env, value, "entryWitnessExecuted", probe.entryWitnessExecuted);
    SetBool(env, value, "appExecuted", probe.appExecuted);
    return value;
}

napi_value TargetImageObject(napi_env env, const HmProbeResult &probe)
{
    napi_value value = ProbeObject(env, probe);
#if defined(HM_HAS_AOT_TARGET)
    if (hm_target_descriptor()) {
        const auto instructionText = [](uint32_t instruction) {
            std::ostringstream text;
            text << "0x" << std::hex << instruction;
            return text.str();
        };
        SetCount(env, value, "entryOffset", HM_TARGET_ENTRY_OFFSET);
        SetText(env, value, "entryOriginalWord", instructionText(HM_TARGET_ENTRY_ORIGINAL_WORD));
        SetCount(env, value, "entryReplayKind", HM_TARGET_ENTRY_REPLAY_KIND);
        SetBool(env, value, "entryWitnessInstalled", HM_TARGET_ENTRY_WITNESS_INSTALLED != 0);
        SetText(env, value, "entryWitnessInstruction", instructionText(HM_TARGET_ENTRY_WITNESS_INSTRUCTION));
    }
#endif
    return value;
}

napi_value RuntimeVerificationObject(napi_env env, const DiagnosticsWork &state)
{
    napi_value value;
    napi_create_object(env, &value);
    const bool attempted = state.target.status == "mapped-awaiting-dyld" || !state.dyld.status.empty();
    // The legacy aggregate requires a valid frame and a clean, non-timeout
    // terminal state. Individual milestones remain visible after later faults.
    const bool terminalFailure = state.dyld.sceneFaulted || state.dyld.signal != 0 ||
        state.dyld.status == "dyld-execution-fault" || state.dyld.status == "dyld-aborted" ||
        state.dyld.status == "dyld-needs-darwin-call" ||
        state.dyld.status == "dyld-returned-unexpectedly" ||
        state.dyld.status == "dyld-execution-cancelled" ||
        state.dyld.status == "execution-fault" || state.dyld.status == "execution-cancelled";
    SetBool(env, value, "runtimeExecutionAttempted", attempted);
    SetBool(env, value, "dyldEntered", state.dyld.dyldEntered);
    SetBool(env, value, "runtimeExecutionVerified",
        state.dyld.validFrameGenerated && !state.dyld.diagnosticTimedOut && !terminalFailure);
    SetBool(env, value, "appExecuted", state.dyld.appExecuted);
    SetCount(env, value, "entryWitnessTrapCount", state.dyld.entryWitnessTrapCount);
    SetBool(env, value, "entryWitnessExecuted", state.dyld.entryWitnessExecuted);
    SetBool(env, value, "sceneInjectionEntered", state.dyld.sceneInjectionEntered);
    SetBool(env, value, "sceneCreated", state.dyld.sceneCreated);
    SetBool(env, value, "windowCreated", state.dyld.windowCreated);
    SetBool(env, value, "validFrameGenerated", state.dyld.validFrameGenerated);
    SetBool(env, value, "secondFrameVerified", state.dyld.secondFrameVerified);
    SetBool(env, value, "contentUpdateVerified", state.dyld.contentUpdateVerified);
    SetBool(env, value, "redToBlueVerified", state.dyld.redToBlueVerified);
    SetBool(env, value, "diagnosticTimedOut", state.dyld.diagnosticTimedOut);
    SetCount(env, value, "validFrameCount", state.dyld.validFrameCount);
    SetCount(env, value, "firstValidFrameSequence", state.dyld.firstValidFrameSequence);
    SetCount(env, value, "secondValidFrameSequence", state.dyld.secondValidFrameSequence);
    SetCount(env, value, "latestValidFrameSequence", state.dyld.latestValidFrameSequence);
    SetText(env, value, "firstValidFrameHash", "0x" + [&] {
        std::ostringstream text; text << std::hex << state.dyld.firstValidFrameHash; return text.str();
    }());
    SetText(env, value, "secondValidFrameHash", "0x" + [&] {
        std::ostringstream text; text << std::hex << state.dyld.secondValidFrameHash; return text.str();
    }());
    SetText(env, value, "latestValidFrameHash", "0x" + [&] {
        std::ostringstream text; text << std::hex << state.dyld.latestValidFrameHash; return text.str();
    }());
    const char *stage = state.dyld.redToBlueVerified ? "red-to-blue" :
        state.dyld.contentUpdateVerified ? "content-updated" :
        state.dyld.secondFrameVerified ? "second-frame" :
        state.dyld.validFrameGenerated ? "valid-frame" :
        state.dyld.sceneCreated ? "scene-created" :
        state.dyld.appExecuted ? "app-entered" :
        state.dyld.dyldEntered ? "dyld-entered" : "not-entered";
    SetText(env, value, "lifecycleStage", stage);
    SetText(env, value, "targetImageStatus", state.target.status);
    SetText(env, value, "runtimeStatus", state.dyld.status);
    SetCount(env, value, "traps", state.dyld.traps);
    SetCount(env, value, "trapFallbackCount", state.dyld.trapFallbackCount);
    SetCount(env, value, "directCallCount", state.dyld.directCallCount);
    SetInt(env, value, "signal", state.dyld.signal);
    SetText(env, value, "faultPc", std::to_string(state.dyld.faultPc));
    SetText(env, value, "faultAddress", std::to_string(state.dyld.faultAddress));
    return value;
}

uint32_t ReadU32(const uint8_t *bytes)
{
    uint32_t value = 0;
    std::memcpy(&value, bytes, sizeof(value));
    return value;
}

uint64_t ReadU64(const uint8_t *bytes)
{
    uint64_t value = 0;
    std::memcpy(&value, bytes, sizeof(value));
    return value;
}

int ValidateTargetAotImage(const std::vector<uint8_t> &original, const uint8_t *mapped,
    size_t span, uint64_t *entryOffset)
{
    if (original.size() < 32 || ReadU32(original.data()) != 0xfeedfacf ||
        ReadU32(original.data() + 4) != 0x100000c || ReadU32(original.data() + 12) != 2) {
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "Harmonios",
            "Target AOT invalid Mach-O header size=%{public}zu magic=%{public}x cpu=%{public}x type=%{public}x",
            original.size(), original.size() >= 4 ? ReadU32(original.data()) : 0,
            original.size() >= 8 ? ReadU32(original.data() + 4) : 0,
            original.size() >= 16 ? ReadU32(original.data() + 12) : 0);
        return -2;
    }
    const uint32_t commandCount = ReadU32(original.data() + 16);
    const uint32_t commandBytes = ReadU32(original.data() + 20);
    if (commandCount > commandBytes / 8 || 32ull + commandBytes > original.size()) return -2;
    struct Segment { uint64_t vm, vmSize, file, fileSize; uint32_t protection; std::string name; };
    std::vector<Segment> segments;
    uint64_t textVm = 0, mainEntry = 0;
    bool hasText = false, hasMain = false;
    size_t position = 32;
    const size_t end = 32 + commandBytes;
    for (uint32_t index = 0; index < commandCount; ++index) {
        if (position + 8 > end) return -2;
        const auto *command = original.data() + position;
        const uint32_t kind = ReadU32(command);
        const uint32_t length = ReadU32(command + 4);
        if (length < 8 || length % 8 || position + length > end) return -2;
        if (kind == 0x19) {
            if (length < 72) return -2;
            Segment segment {ReadU64(command + 24), ReadU64(command + 32), ReadU64(command + 40),
                ReadU64(command + 48), ReadU32(command + 60),
                std::string(reinterpret_cast<const char *>(command + 8), 16)};
            segment.name = segment.name.c_str();
            if (segment.fileSize > segment.vmSize || segment.file > original.size() ||
                segment.fileSize > original.size() - segment.file) {
                OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "Harmonios",
                    "Target AOT invalid segment=%{public}s file=%{public}llu fileSize=%{public}llu vmSize=%{public}llu original=%{public}zu",
                    segment.name.c_str(), static_cast<unsigned long long>(segment.file),
                    static_cast<unsigned long long>(segment.fileSize),
                    static_cast<unsigned long long>(segment.vmSize), original.size());
                return -5;
            }
            if (segment.name == "__TEXT" && !hasText) { textVm = segment.vm; hasText = true; }
            segments.push_back(segment);
        } else if (kind == 0x80000028) {
            if (length < 24 || hasMain) return -6;
            mainEntry = ReadU64(command + 8);
            hasMain = true;
        }
        position += length;
    }
    if (position != end || !hasText) return -3;
    for (const auto &segment : segments) {
        if (!segment.protection || !segment.vmSize) continue;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios",
            "Target AOT compare: %{public}s fileSize=%{public}llu",
            segment.name.c_str(), (unsigned long long)segment.fileSize);
        if (segment.vm < textVm || segment.vm - textVm > span ||
            segment.vmSize > span - (segment.vm - textVm)) {
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "Harmonios",
                "Target AOT segment outside image=%{public}s vm=%{public}llx text=%{public}llx size=%{public}llu span=%{public}zu",
                segment.name.c_str(), static_cast<unsigned long long>(segment.vm),
                static_cast<unsigned long long>(textVm), static_cast<unsigned long long>(segment.vmSize), span);
            return -4;
        }
        const size_t offset = static_cast<size_t>(segment.vm - textVm);
        if (std::memcmp(mapped + offset, original.data() + segment.file, segment.fileSize) != 0) {
            size_t mismatch = 0;
            while (mismatch < segment.fileSize && mapped[offset + mismatch] == original[segment.file + mismatch]) {
                ++mismatch;
            }
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "Harmonios",
                "Target AOT byte mismatch: segment=%{public}s offset=0x%{public}zx mismatch=0x%{public}zx expected=%{public}x actual=%{public}x fileSize=%{public}llu",
                segment.name.c_str(), offset, mismatch,
                original[segment.file + mismatch], mapped[offset + mismatch], (unsigned long long)segment.fileSize);
            return -5;
        }
    }
    if (!hasMain) return -6;
    *entryOffset = mainEntry;
    return 0;
}

void Execute(napi_env, void *data)
{
    static std::mutex diagnosticsMutex;
    std::lock_guard<std::mutex> lock(diagnosticsMutex);
    auto *state = static_cast<DiagnosticsWork *>(data);
    struct RunningGuard {
        ~RunningGuard() { diagnosticsRunning.store(false, std::memory_order_release); }
    } runningGuard;
    diagnosticsRunning.store(true, std::memory_order_release);
    // Establish the run boundary under the same serialized diagnostics path;
    // UI polling must never reset sequence numbers while this run is active.
    hm_frame_diagnostics_reset();
    hm_clear_ca_renderer_last_report();
    state->packaged = hm_packaged_execution_probe();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Packaged probe: %{public}s", state->packaged.status.c_str());
    state->darwin = hm_darwin_execution_probe();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Darwin probe: %{public}s traps=%{public}llu", state->darwin.status.c_str(), (unsigned long long)state->darwin.traps);
    state->pac = hm_pac_execution_probe();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "PAC probe: %{public}s", state->pac.status.c_str());
    if (state->pac.status == "passed") state->rebase = hm_authenticated_rebase_probe();
    else state->rebase.status = "requires-pac-support";
    state->raw = hm_run_probe(state->directory + "/execution_probe.bin", false);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Raw probe: %{public}s", state->raw.status.c_str());
    state->macho = hm_run_probe(state->directory + "/return42.macho", true);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Mach-O probe: %{public}s", state->macho.status.c_str());
    state->target.mode = "mach-o-aot-image";
#ifdef HM_HAS_AOT_TARGET
    if (!hm_target_descriptor()) {
        state->target.status = "target-not-installed";
        state->bootStack.status = "target-not-installed";
    } else {
    state->bootStack = hm_boot_stack_execution_probe(hm_target_image);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Boot stack probe: %{public}s", state->bootStack.status.c_str());
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Target data reset begin: %{public}s", state->executable.c_str());
    std::ifstream input(state->executable, std::ios::binary | std::ios::ate);
    if (input && input.tellg() > 0 && input.tellg() <= 512 * 1024 * 1024) {
        std::vector<uint8_t> original(static_cast<size_t>(input.tellg()));
        input.seekg(0);
        uint64_t entry = 0;
        if (input.read(reinterpret_cast<char *>(original.data()), original.size())) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Target original bytes read: %{public}zu", original.size());
            auto *mapped = const_cast<uint8_t *>(hm_target_image);
            bool writable = true;
            // dyld can make __DATA_CONST read-only after binding. Restore only
            // original writable segments, never signed executable pages.
            for (size_t segmentIndex = 0; segmentIndex < HM_TARGET_SEGMENT_COUNT; ++segmentIndex) {
                const auto &segment = HM_TARGET_SEGMENTS[segmentIndex];
                if (!(segment.protection & PROT_WRITE)) continue;
                if ((segment.protection & PROT_EXEC) || mprotect(mapped + segment.offset,
                    segment.size, segment.protection)) {
                    writable = false;
                    state->target.error = errno;
                    state->target.status = "app-data-reset-protection-failed";
                    break;
                }
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Target writable segments prepared: %{public}d", writable ? 1 : 0);
            static bool targetDataUsed = false;
            const bool resetRequired = targetDataUsed;
            targetDataUsed = true;
            const int reset = writable && resetRequired ? hm_reset_app_data(original.data(), original.size(), mapped, HM_TARGET_SPAN) : 0;
            OH_LOG_Print(LOG_APP, reset != 0 ? LOG_ERROR : LOG_INFO, 0x484d, "Harmonios",
                "AppDataReset: executable=%{public}s bytes=%{public}zu span=%{public}llu reset=%{public}d",
                state->executable.c_str(), original.size(), static_cast<unsigned long long>(HM_TARGET_SPAN), reset);
            auto expectedImage = original;
            bool transformsValid = original.size() >= 8;
            const char *transformError = transformsValid ? nullptr : "original-image-too-small";
            uint64_t previousPc = 0;
            for (size_t i = 0; transformsValid && i < HM_TARGET_SWIFT_VWT_ADDRESS_SITE_COUNT; ++i) {
                const auto &site = HM_TARGET_SWIFT_VWT_ADDRESS_SITES[i];
                if (site.pc <= previousPc || site.pc < 4 || site.pc > HM_TARGET_SPAN - 4 ||
                    site.fileOffset < 4 || site.fileOffset > original.size() - 4) {
                    transformsValid = false; transformError = "invalid-swift-vwt-site"; break;
                }
                uint32_t words[2] {};
                std::memcpy(words, original.data() + site.fileOffset - 4, sizeof(words));
                const auto table = site.metadataLoad & 31;
                const auto metadata = (site.metadataLoad >> 5) & 31;
                if (words[0] != site.metadataLoad || words[1] != site.operation ||
                    (site.metadataLoad & 0xffe00c00U) != 0xf8400000U ||
                    ((site.metadataLoad >> 12) & 0x1ff) != 0x1f8 ||
                    (site.operation & 0xffc00000U) != 0x91000000U ||
                    ((site.operation >> 10) & 0xfff) != 64 ||
                    ((site.operation >> 5) & 31) != table || table == 31 || metadata == 31 ||
                    metadata == table || (site.operation & 31) == 31) {
                    transformsValid = false; transformError = "swift-vwt-instruction-mismatch"; break;
                }
                const uint32_t replacement = HM_TARGET_SWIFT_VWT_ADDRESS_BRK;
                std::memcpy(expectedImage.data() + site.fileOffset, &replacement, sizeof(replacement));
                previousPc = site.pc;
            }
            if (transformsValid && HM_TARGET_ENTRY_OFFSET <= original.size() - 4) {
                uint32_t prologue = 0;
                std::memcpy(&prologue, original.data() + HM_TARGET_ENTRY_OFFSET, sizeof(prologue));
                if (prologue != HM_TARGET_ENTRY_ORIGINAL_WORD ||
                    HM_TARGET_ENTRY_REPLAY_KIND != HmEntryReplayKindForInstruction(prologue)) {
                    transformsValid = false;
                    transformError = "entry-prologue-mismatch";
                } else if (HM_TARGET_ENTRY_WITNESS_INSTALLED) {
                    if (!HmEntryPrologueSupported(prologue)) {
                        transformsValid = false;
                        transformError = "unsupported-entry-prologue";
                    } else {
                        const uint32_t entryWitness = HM_TARGET_ENTRY_WITNESS_INSTRUCTION;
                        std::memcpy(expectedImage.data() + HM_TARGET_ENTRY_OFFSET, &entryWitness, sizeof(entryWitness));
                    }
                }
            } else if (transformsValid) {
                transformsValid = false;
                transformError = "entry-offset-out-of-range";
            }
            OH_LOG_Print(LOG_APP, transformsValid ? LOG_INFO : LOG_ERROR, 0x484d, "Harmonios",
                "Target AOT transforms valid=%{public}d reason=%{public}s entry=%{public}llu bytes=%{public}zu",
                transformsValid ? 1 : 0, transformError ? transformError : "ok",
                static_cast<unsigned long long>(HM_TARGET_ENTRY_OFFSET), original.size());
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Target AOT validation begin");
            // Validate every mapped byte, including each approved AOT bridge.
            // No executable page is changed at runtime.
            const int code = reset == 0 && transformsValid ? ValidateTargetAotImage(expectedImage,
                hm_target_image, HM_TARGET_SPAN, &entry) : reset != 0 ? reset : -5;
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Target AOT validation result: %{public}d", code);
            if (writable) {
                state->target.status = reset != 0 ? "app-data-reset-failed" :
                    code == 0 ? "mapped-awaiting-dyld" : "layout-mismatch";
                if (code == 0 && state->pac.status == "passed") {
                    state->dyld = state->privateSession ?
                        hm_start_private_dyld(hm_target_descriptor(),expectedImage.data(),expectedImage.size(),state->executable,state->sysroot) :
                        hm_start_cached_dyld(hm_target_image, state->executable, state->sysroot);
                }
                state->target.error = code;
                state->target.detail = "Mach-O segments and audited Swift ABI bridges are packaged in signed ELF at original relative VM offsets; all bytes were validated.";
            }
        }
    }
    if (state->target.status.empty()) state->target.status = "invalid-input";
    }
#else
    state->target.status = "not-packaged-for-this-architecture";
    state->bootStack.status = "not-packaged-for-this-architecture";
#endif
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Target inspect begin");
    char *report = hm_inspect_json(state->executable.c_str(), state->sysroot.c_str());
    state->report = report ? report : "{\"status\":\"runtime-error\",\"appExecuted\":false}";
    hm_string_free(report);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Gate0 raw=%{public}s macho=%{public}s elf=%{public}s",
        state->raw.status.c_str(), state->macho.status.c_str(), state->packaged.status.c_str());
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Target AOT image=%{public}s", state->target.status.c_str());
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Darwin bridge=%{public}s traps=%{public}llu",
        state->darwin.status.c_str(), static_cast<unsigned long long>(state->darwin.traps));
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "ARM64e PAC=%{public}s signal=%{public}d",
        state->pac.status.c_str(), state->pac.signal);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Darwin initial stack=%{public}s", state->bootStack.status.c_str());
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Authenticated chained rebase=%{public}s", state->rebase.status.c_str());
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios", "Apple dyld=%{public}s %{public}s", state->dyld.status.c_str(), state->dyld.detail.c_str());
}

void Complete(napi_env env, napi_status status, void *data)
{
    std::unique_ptr<DiagnosticsWork> state(static_cast<DiagnosticsWork *>(data));
    if (status != napi_ok) {
        napi_value error;
        napi_create_error(env, nullptr, Text(env, "Native diagnostics failed"), &error);
        napi_reject_deferred(env, state->deferred, error);
    } else {
        napi_value result;
        napi_create_object(env, &result);
        SetText(env, result, "runtime", hm_runtime_greeting());
        SetText(env, result, "compatReport", state->report);
        napi_set_named_property(env, result, "rawProbe", ProbeObject(env, state->raw));
        napi_set_named_property(env, result, "machoProbe", ProbeObject(env, state->macho));
        napi_set_named_property(env, result, "packagedProbe", ProbeObject(env, state->packaged));
        napi_set_named_property(env, result, "targetImage", TargetImageObject(env, state->target));
        napi_set_named_property(env, result, "darwinProbe", ProbeObject(env, state->darwin));
        napi_set_named_property(env, result, "pacProbe", ProbeObject(env, state->pac));
        napi_set_named_property(env, result, "bootStackProbe", ProbeObject(env, state->bootStack));
        napi_set_named_property(env, result, "rebaseProbe", ProbeObject(env, state->rebase));
        napi_set_named_property(env, result, "dyldBootstrap", ProbeObject(env, state->dyld));
        napi_set_named_property(env, result, "runtimeVerification", RuntimeVerificationObject(env, *state));
        std::vector<char> caRendererReport(16384, 0);
        const int caRendererStatus = hm_ca_renderer_last_report(caRendererReport.data(), caRendererReport.size());
        SetText(env, result, "caRendererProbe", caRendererStatus == 0 ? caRendererReport.data() :
            "{\"success\":false,\"stage\":\"report\",\"error\":\"CARenderer report unavailable or too large\"}");
        SetText(env, result, "frameDiagnostics", hm_frame_diagnostics_to_json());
        napi_resolve_deferred(env, state->deferred, result);
    }
    napi_delete_async_work(env, state->work);
}

bool ReadString(napi_env env, napi_value arg, std::string &out, size_t maxLength = 8192)
{
    size_t length = 0;
    if (napi_get_value_string_utf8(env, arg, nullptr, 0, &length) != napi_ok || length > maxLength) return false;
    out.resize(length + 1);
    if (napi_get_value_string_utf8(env, arg, out.data(), out.size(), &length) != napi_ok) return false;
    out.resize(length);
    return out.find('\0') == std::string::npos;
}

napi_value RenderSurfaceObject(napi_env env, const HmRenderSurfaceResult &result,int attachment=-1)
{
    napi_value value;
    napi_create_object(env, &value);
    SetText(env, value, "status", result.status);
    napi_value success;
    napi_get_boolean(env, result.success, &success);
    napi_set_named_property(env, value, "success", success);
    napi_value attached;
    napi_get_boolean(env, attachment<0?hm_harmony_surface_is_attached():attachment!=0, &attached);
    napi_set_named_property(env, value, "attached", attached);
    return value;
}

napi_value AttachRenderSurface(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    std::string surfaceId;
    uint32_t width = 0, height = 0;
    double pixelRatio = 1;
    if (argc < 3 || !ReadString(env, args[0], surfaceId) ||
        napi_get_value_uint32(env, args[1], &width) != napi_ok ||
        napi_get_value_uint32(env, args[2], &height) != napi_ok ||
        (argc == 4 && napi_get_value_double(env, args[3], &pixelRatio) != napi_ok) ||
        !std::isfinite(pixelRatio) || pixelRatio <= 0) {
        napi_throw_type_error(env, nullptr, "Expected surface id, pixel width/height and optional pixel ratio");
        return nullptr;
    }
    auto result = hm_harmony_surface_attach(surfaceId.c_str(), width, height);
    if (result.success) hm_guest_surface_geometry_changed(pixelRatio);
    return RenderSurfaceObject(env, result);
}

napi_value DetachRenderSurface(napi_env env, napi_callback_info)
{
    hm_harmony_surface_detach();
    return RenderSurfaceObject(env, {true, "surface-detached"});
}

napi_value RenderSurfaceStatus(napi_env env, napi_callback_info)
{
    const bool attached = hm_harmony_surface_is_attached();
    return RenderSurfaceObject(env, {attached, attached ? "surface-attached" : "surface-not-attached"});
}

napi_value PresentTestPattern(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t patternId = 0;
    if (argc >= 1 && args[0] != nullptr) {
        napi_get_value_uint32(env, args[0], &patternId);
    }
    return RenderSurfaceObject(env, hm_harmony_surface_present_test_pattern(patternId));
}

napi_value GetFrameDiagnostics(napi_env env, napi_callback_info)
{
    return Text(env, hm_frame_diagnostics_to_json());
}

napi_value ResetFrameDiagnostics(napi_env env, napi_callback_info)
{
    if (diagnosticsRunning.load(std::memory_order_acquire)) {
        return Text(env, "diagnostics-running");
    }
    hm_frame_diagnostics_reset();
    return Text(env, "reset");
}

napi_value RunDiagnostics(napi_env env, napi_callback_info info)
{
    size_t argc = 3;
    napi_value args[3] {};
    void *mode=nullptr;
    napi_get_cb_info(env, info, &argc, args, nullptr, &mode);
    auto state = std::make_unique<DiagnosticsWork>();
    state->privateSession=mode!=nullptr;
    if (argc != 3 || !ReadString(env, args[0], state->directory) ||
        !ReadString(env, args[1], state->executable) || !ReadString(env, args[2], state->sysroot)) {
        napi_throw_type_error(env, nullptr, "Expected probe directory, executable path and sysroot path");
        return nullptr;
    }
    napi_value promise;
    if (napi_create_promise(env, &state->deferred, &promise) != napi_ok) return nullptr;
    napi_status status = napi_create_async_work(env, nullptr, Text(env, "Harmonios diagnostics"),
        Execute, Complete, state.get(), &state->work);
    if (status == napi_ok) status = napi_queue_async_work(env, state->work);
    if (status != napi_ok) {
        napi_value error;
        napi_create_error(env, nullptr, Text(env, "Cannot queue native diagnostics"), &error);
        napi_reject_deferred(env, state->deferred, error);
        if (state->work) napi_delete_async_work(env, state->work);
        return promise;
    }
    state.release();
    return promise;
}

napi_value SetGuestSafeArea(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    double insets[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 4) { napi_throw_type_error(env, nullptr, "Expected four safe-area insets"); return nullptr; }
    for (size_t i = 0; i < 4; ++i) {
        if (napi_get_value_double(env, args[i], &insets[i]) != napi_ok ||
            !std::isfinite(insets[i]) || insets[i] < 0) {
            napi_throw_type_error(env, nullptr, "Safe-area insets must be nonnegative numbers");
            return nullptr;
        }
    }
    hm_set_guest_safe_area(insets[0], insets[1], insets[2], insets[3]);
    napi_value result; napi_get_undefined(env, &result); return result;
}

napi_value DispatchTouchEvent(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc < 3) return nullptr;
    int32_t type = 0, pointerId = 0;
    double x = 0.0, y = 0.0;
    napi_get_value_int32(env, args[0], &type);
    napi_get_value_double(env, args[1], &x);
    napi_get_value_double(env, args[2], &y);
    if (argc >= 4) napi_get_value_int32(env, args[3], &pointerId);

    const bool handled = hm_dispatch_guest_touch_with_id(type, x, y, pointerId);
    napi_value result;
    napi_get_boolean(env, handled, &result);
    return result;
}

napi_value CancelDiagnostics(napi_env env, napi_callback_info)
{
    hm_cancel_execution_probe();
    napi_value result;
    napi_get_undefined(env, &result);
    return result;
}

napi_value VulkanPreflight(napi_env env, napi_callback_info)
{
    using GetProc = void *(*)(void *, const char *);
    using CreateInstance = int32_t (*)(const void *, const void *, void **);
    using EnumDevices = int32_t (*)(void *, uint32_t *, void **);
    using EnumDeviceExt = int32_t (*)(void *, const char *, uint32_t *, void *);
    using DestroyInstance = void (*)(void *, const void *);
    struct Extension { char name[256]; uint32_t spec; };
    struct AppInfo { uint32_t type; const void *next; const char *name; uint32_t appVersion; const char *engine; uint32_t engineVersion; uint32_t apiVersion; };
    struct InstanceInfo { uint32_t type; const void *next; uint32_t flags; const AppInfo *app; const char *const *layers; uint32_t layerCount; const char *const *extensions; uint32_t extensionCount; };
    std::ostringstream result;
    void *library = dlopen("libvulkan.so", RTLD_NOW);
    if (!library) {
        result << "{\"error\":\"" << dlerror() << "\"}";
        return Text(env, result.str());
    }
    auto get = reinterpret_cast<GetProc>(dlsym(library, "vkGetInstanceProcAddr"));
    if (!get) return Text(env, "{\"error\":\"vkGetInstanceProcAddr missing\"}");
    AppInfo app {1, nullptr, "hm-preflight", 1, "hm", 1, 1u << 22};
    InstanceInfo info {2, nullptr, 0, &app, nullptr, 0, nullptr, 0};
    auto create = reinterpret_cast<CreateInstance>(get(nullptr, "vkCreateInstance"));
    void *instance = nullptr;
    if (!create || create(&info, nullptr, &instance) != 0 || !instance) return Text(env, "{\"error\":\"vkCreateInstance failed\"}");
    auto enumDevices = reinterpret_cast<EnumDevices>(get(instance, "vkEnumeratePhysicalDevices"));
    uint32_t deviceCount = 0;
    if (enumDevices) enumDevices(instance, &deviceCount, nullptr);
    std::vector<void *> devices(deviceCount);
    if (deviceCount) enumDevices(instance, &deviceCount, devices.data());
    auto enumDeviceExt = reinterpret_cast<EnumDeviceExt>(get(instance, "vkEnumerateDeviceExtensionProperties"));
    bool timeline = false;
    for (void *device : devices) {
        uint32_t count = 0;
        if (enumDeviceExt) enumDeviceExt(device, nullptr, &count, nullptr);
        std::vector<Extension> extensions(count);
        if (count && enumDeviceExt) enumDeviceExt(device, nullptr, &count, extensions.data());
        for (const auto &extension : extensions) {
            if (!std::strcmp(extension.name, "VK_KHR_timeline_semaphore")) timeline = true;
        }
    }
    auto destroy = reinterpret_cast<DestroyInstance>(get(instance, "vkDestroyInstance"));
    if (destroy) destroy(instance, nullptr);
    result << "{\"physicalDevices\":" << deviceCount << ",\"timelineSemaphore\":" << (timeline ? "true" : "false") << "}";
    return Text(env, result.str());
}

napi_value MetalRenderProbe(napi_env env, napi_callback_info)
{
    mkdir("/data/storage/el2/base/cache", 0700);
    setenv("XDG_CACHE_HOME", "/data/storage/el2/base/cache", 1);
    std::vector<char> output(4096, 0);
    hm_metal_probe_render_json(output.data(), output.size());
    return Text(env, output.data());
}

napi_value CaRendererProbe(napi_env env, napi_callback_info)
{
    std::vector<char> output(16384, 0);
    hm_safe_ca_renderer_probe(output.data(), output.size());
    return Text(env, output.data());
}

struct GuestRegistryWork {
    napi_deferred deferred=nullptr;
    napi_async_work work=nullptr;
    const HmTargetDescriptor *target=nullptr;
    std::string targetSoName;
    std::string executable,sysroot,error;
    uint64_t handle=0;
    bool stop=false,stopped=false,hasSurface=false,byTargetSo=false;
    HmGuestSurfaceOptions surface;
};
void ExecuteGuestRegistry(napi_env,void *raw) {
    auto &work=*static_cast<GuestRegistryWork *>(raw);
    try {
        if(work.stop)work.stopped=hm_guest_registry_stop(work.handle);
        else if(work.byTargetSo)work.handle=hm_guest_registry_start_by_target_so(
            work.targetSoName,work.executable,work.sysroot,work.error,work.hasSurface?&work.surface:nullptr);
        else work.handle=hm_guest_registry_start(work.target,work.executable,work.sysroot,work.error,work.hasSurface?&work.surface:nullptr);
    } catch(...) {work.error="guest-registry-host-exception";}
}
void CompleteGuestRegistry(napi_env env,napi_status status,void *raw) {
    std::unique_ptr<GuestRegistryWork> work(static_cast<GuestRegistryWork *>(raw));
    napi_value value;
    if(status!=napi_ok||!work->error.empty()) {
        napi_create_error(env,nullptr,Text(env,work->error.empty()?"guest-registry-work-failed":work->error),&value);
        napi_reject_deferred(env,work->deferred,value);
    } else {
        if(work->stop)napi_get_boolean(env,work->stopped,&value);
        else napi_create_double(env,static_cast<double>(work->handle),&value);
        napi_resolve_deferred(env,work->deferred,value);
    }
    napi_delete_async_work(env,work->work);
}
bool ReadGuestHandle(napi_env env,napi_value value,uint64_t &handle) {
    double number=0;
    if(napi_get_value_double(env,value,&number)!=napi_ok||!std::isfinite(number)||number<1||number>9007199254740991.0||std::floor(number)!=number)return false;
    handle=static_cast<uint64_t>(number);return true;
}
bool ReadInterfaceStyle(napi_env env, napi_value value, int32_t &style)
{
    double number = 0;
    if (napi_get_value_double(env, value, &number) != napi_ok ||
        (number != 0 && number != 1 && number != 2)) return false;
    style = static_cast<int32_t>(number);
    return true;
}

static void ClearPendingNapiException(napi_env env);

static void SyncHostBatteryEnvFromHmruntime(napi_env env) {
    const char *hmPaths[2] = { "hmruntime", "hmruntime/Index" };
    for (int i = 0; i < 2; ++i) {
        napi_value hmMod = nullptr;
        if (napi_load_module_with_info(env, hmPaths[i], "fun.oboard.harmonios/hmruntime", &hmMod) == napi_ok && hmMod) {
            napi_value fn = nullptr;
            napi_valuetype t = napi_undefined;
            if (napi_get_named_property(env, hmMod, "getDeviceBatteryStatus", &fn) == napi_ok &&
                napi_typeof(env, fn, &t) == napi_ok && t == napi_function) {
                napi_value ret = nullptr;
                if (napi_call_function(env, hmMod, fn, 0, nullptr, &ret) == napi_ok && ret) {
                    std::string val;
                    if (ReadString(env, ret, val) && !val.empty()) {
                        size_t sep = val.find(':');
                        if (sep != std::string::npos) {
                            std::string soc = val.substr(0, sep);
                            std::string chg = val.substr(sep + 1);
                            if (!soc.empty()) setenv("HM_BATTERY_LEVEL", soc.c_str(), 1);
                            if (!chg.empty()) setenv("HM_BATTERY_CHARGING", chg.c_str(), 1);
                            ClearPendingNapiException(env);
                            return;
                        }
                    }
                }
                ClearPendingNapiException(env);
            }
        } else {
            ClearPendingNapiException(env);
        }
    }
}

napi_value GuestRegistryWorkEntry(napi_env env,napi_callback_info info) {
    size_t argc=4;napi_value args[4] {};void *mode=nullptr;
    napi_get_cb_info(env,info,&argc,args,nullptr,&mode);
    const uintptr_t workMode = reinterpret_cast<uintptr_t>(mode);
    auto work=std::make_unique<GuestRegistryWork>();
    work->stop = (workMode == 1);
    work->byTargetSo = (workMode == 2);
    if (!work->stop) {
        SyncHostBatteryEnvFromHmruntime(env);
    }
    void *target=nullptr;
    if(work->stop) {
        if(argc!=1||!ReadGuestHandle(env,args[0],work->handle)) {
            napi_throw_type_error(env,nullptr,"Expected guest handle for stop");return nullptr;
        }
    } else if(work->byTargetSo) {
        if((argc!=3&&argc!=4)||!ReadString(env,args[0],work->targetSoName)||
           !ReadString(env,args[1],work->executable)||!ReadString(env,args[2],work->sysroot)) {
            napi_throw_type_error(env,nullptr,"Expected targetSoName/executable/sysroot[/surface]");return nullptr;
        }
    } else {
        if((argc!=3&&argc!=4)||napi_get_value_external(env,args[0],&target)!=napi_ok||!target||
           !ReadString(env,args[1],work->executable)||!ReadString(env,args[2],work->sysroot)) {
            napi_throw_type_error(env,nullptr,"Expected native target/executable/sysroot");return nullptr;
        }
    }
    if(!work->stop&&argc==4) {
        auto getNumber=[&](const char *name,double &out) {napi_value value;return napi_get_named_property(env,args[3],name,&value)==napi_ok&&napi_get_value_double(env,value,&out)==napi_ok&&std::isfinite(out);};
        napi_value id,visible;double width=0,height=0;
        auto &surface=work->surface;
        if(napi_get_named_property(env,args[3],"id",&id)!=napi_ok||!ReadString(env,id,surface.id)||
           !getNumber("width",width)||!getNumber("height",height)||width<1||height<1||width>8192||height>8192||std::floor(width)!=width||std::floor(height)!=height||
           !getNumber("pixelRatio",surface.pixelRatio)||surface.pixelRatio<=0||!getNumber("top",surface.top)||
           !getNumber("left",surface.left)||!getNumber("bottom",surface.bottom)||!getNumber("right",surface.right)||
           napi_get_named_property(env,args[3],"visible",&visible)!=napi_ok||napi_get_value_bool(env,visible,&surface.visible)!=napi_ok) {
            napi_throw_type_error(env,nullptr,"Invalid guest surface options");return nullptr;
        }
        surface.width=static_cast<uint32_t>(width);surface.height=static_cast<uint32_t>(height);work->hasSurface=true;
        if (work->byTargetSo) {
            surface.hostedInSimulator = true;
        }
        bool hasHosted = false;
        napi_value hostedVal;
        if (napi_has_named_property(env, args[3], "hostedInSimulator", &hasHosted) == napi_ok && hasHosted &&
            napi_get_named_property(env, args[3], "hostedInSimulator", &hostedVal) == napi_ok) {
            bool hostedBool = false;
            if (napi_get_value_bool(env, hostedVal, &hostedBool) == napi_ok) {
                surface.hostedInSimulator = hostedBool;
            }
        }
        bool hasStyle = false;
        napi_value style;
        if (napi_has_named_property(env, args[3], "interfaceStyle", &hasStyle) != napi_ok ||
            (hasStyle && (napi_get_named_property(env, args[3], "interfaceStyle", &style) != napi_ok ||
                          !ReadInterfaceStyle(env, style, surface.interfaceStyle)))) {
            napi_throw_type_error(env, nullptr, "Invalid guest interface style");
            return nullptr;
        }
        bool hasDataRoot = false;
        napi_value dataRoot;
        if (napi_has_named_property(env, args[3], "dataRoot", &hasDataRoot) != napi_ok ||
            (hasDataRoot && (napi_get_named_property(env, args[3], "dataRoot", &dataRoot) != napi_ok ||
                !ReadString(env, dataRoot, surface.dataRoot)))) {
            napi_throw_type_error(env, nullptr, "Invalid guest data directory");
            return nullptr;
        }
    }
    work->target=static_cast<const HmTargetDescriptor *>(target);
    napi_value promise;napi_create_promise(env,&work->deferred,&promise);
    auto status=napi_create_async_work(env,nullptr,Text(env,"Harmonios guest registry"),ExecuteGuestRegistry,CompleteGuestRegistry,work.get(),&work->work);
    if(status==napi_ok)status=napi_queue_async_work(env,work->work);
    if(status!=napi_ok) {
        napi_value error;napi_create_error(env,nullptr,Text(env,"Cannot queue guest registry work"),&error);
        napi_reject_deferred(env,work->deferred,error);if(work->work)napi_delete_async_work(env,work->work);
    } else work.release();
    return promise;
}
napi_value GuestRegistryState(napi_env env,napi_callback_info info) {
    size_t argc=2;napi_value args[2];uint64_t handle=0;bool sample=false;void *mode=nullptr;napi_get_cb_info(env,info,&argc,args,nullptr,&mode);
    if(argc<1||argc>2||!ReadGuestHandle(env,args[0],handle)||(argc>1&&napi_get_value_bool(env,args[1],&sample)!=napi_ok)) {
        napi_throw_type_error(env,nullptr,"Expected guest handle and optional sampling flag");return nullptr;
    }
    return Text(env,mode?hm_guest_registry_frames(handle):hm_guest_registry_state(handle,sample));
}
napi_value GuestRegistryTouch(napi_env env,napi_callback_info info) {
    size_t argc=5;napi_value args[5],value;uint64_t handle=0;int32_t type=0,pointerId=0;double x=0,y=0;
    napi_get_cb_info(env,info,&argc,args,nullptr,nullptr);
    if((argc!=4&&argc!=5)||!ReadGuestHandle(env,args[0],handle)||napi_get_value_int32(env,args[1],&type)!=napi_ok||
            napi_get_value_double(env,args[2],&x)!=napi_ok||napi_get_value_double(env,args[3],&y)!=napi_ok||
            (argc==5&&napi_get_value_int32(env,args[4],&pointerId)!=napi_ok)) {
        napi_throw_type_error(env,nullptr,"Expected guest handle/type/x/y[/pointerId]");return nullptr;
    }
    napi_get_boolean(env,hm_guest_registry_touch(handle,type,x,y,pointerId),&value);return value;
}
napi_value SetGuestInterfaceStyle(napi_env env, napi_callback_info info)
{
    size_t argc = 2;
    napi_value args[2], result;
    void *mode = nullptr;
    int32_t style = 0;
    uint64_t handle = 0;
    napi_get_cb_info(env, info, &argc, args, nullptr, &mode);
    if ((mode ? argc != 2 || !ReadGuestHandle(env, args[0], handle) : argc != 1) ||
        !ReadInterfaceStyle(env, args[argc - 1], style)) {
        napi_throw_type_error(env, nullptr, "Expected guest interface style (0, 1 or 2)");
        return nullptr;
    }
    bool updated = true;
    if (mode) updated = hm_guest_registry_set_interface_style(handle, style);
    else hm_set_guest_interface_style(style);
    napi_get_boolean(env, updated, &result);
    return result;
}

napi_value GuestRegistrySurface(napi_env env,napi_callback_info info) {
    size_t argc=5;napi_value args[5];void *mode=nullptr;uint64_t handle=0;
    napi_get_cb_info(env,info,&argc,args,nullptr,&mode);
    const auto operation=reinterpret_cast<uintptr_t>(mode);
    if(argc<1||!ReadGuestHandle(env,args[0],handle)) {napi_throw_type_error(env,nullptr,"Expected guest surface handle");return nullptr;}
    HmRenderSurfaceResult result {false,"invalid-guest-surface-operation"};
    if(operation==1&&argc==2) {
        bool visible=false;if(napi_get_value_bool(env,args[1],&visible)!=napi_ok) {napi_throw_type_error(env,nullptr,"Expected visibility");return nullptr;}
        result=hm_guest_registry_set_visible(handle,visible);
    } else if(operation==2&&(argc==1||argc==2)) {
        bool preserve=false;
        if(argc==2)napi_get_value_bool(env,args[1],&preserve);
        result={hm_guest_registry_detach_surface(handle,preserve),"guest-surface-detached"};
    }
    else if(operation==3&&argc==5) {
        double values[4] {};
        for(size_t i=0;i<4;++i)if(napi_get_value_double(env,args[i+1],values+i)!=napi_ok||!std::isfinite(values[i])) {napi_throw_type_error(env,nullptr,"Expected guest safe area");return nullptr;}
        hm_guest_registry_safe_area(handle,values[0],values[1],values[2],values[3]);result={true,"guest-safe-area-updated"};
    } else if(operation==0&&argc==5) {
        HmGuestSurfaceOptions surface;
        if(!ReadString(env,args[1],surface.id)||napi_get_value_uint32(env,args[2],&surface.width)!=napi_ok||
           napi_get_value_uint32(env,args[3],&surface.height)!=napi_ok||napi_get_value_double(env,args[4],&surface.pixelRatio)!=napi_ok||
           !std::isfinite(surface.pixelRatio)||surface.pixelRatio<=0) {napi_throw_type_error(env,nullptr,"Invalid guest surface geometry");return nullptr;}
        result=hm_guest_registry_attach_surface(handle,surface);
    }
    return RenderSurfaceObject(env,result,hm_guest_registry_surface_attached(handle)?1:0);
}
napi_value PrivateDiagnosticState(napi_env env,napi_callback_info) {return Text(env,hm_private_guest_diagnostic_state());}

napi_value GuestTextFocus(napi_env env,napi_callback_info info) {
    size_t argc=1; napi_value args[1], result; uint64_t handle=0;
    napi_get_cb_info(env,info,&argc,args,nullptr,nullptr);
    if(argc!=1 || !ReadGuestHandle(env,args[0],handle)) {
        napi_throw_type_error(env,nullptr,"Expected guest handle");return nullptr;
    }
    napi_get_boolean(env,hm_guest_registry_text_focus(handle),&result);return result;
}
napi_value GuestTextInput(napi_env env,napi_callback_info info) {
    size_t argc=4; napi_value args[4], result; uint64_t handle=0; int32_t operation=0,count=0;
    std::string text;
    napi_get_cb_info(env,info,&argc,args,nullptr,nullptr);
    if(argc!=4 || !ReadGuestHandle(env,args[0],handle) ||
        napi_get_value_int32(env,args[1],&operation)!=napi_ok || !ReadString(env,args[2],text) ||
        napi_get_value_int32(env,args[3],&count)!=napi_ok) {
        napi_throw_type_error(env,nullptr,"Expected handle, operation, text and count");return nullptr;
    }
    napi_get_boolean(env,hm_guest_registry_text_input(handle,operation,text,count),&result);return result;
}
static bool ReadGuestHandleOrZero(napi_env env, napi_value value, uint64_t &handle) {
    double number = 0;
    if (napi_get_value_double(env, value, &number) != napi_ok || !std::isfinite(number) ||
        number < 0 || number > 9007199254740991.0 || std::floor(number) != number) {
        return false;
    }
    handle = static_cast<uint64_t>(number);
    return true;
}
napi_value GuestWebViewPoll(napi_env env, napi_callback_info info) {
    size_t argc = 1; napi_value args[1]; uint64_t handle = 0;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 1 || !ReadGuestHandleOrZero(env, args[0], handle)) {
        napi_throw_type_error(env, nullptr, "Expected guest handle");
        return nullptr;
    }
    return Text(env, hm_guest_registry_poll_webviews(handle));
}
napi_value GuestWebViewEvent(napi_env env, napi_callback_info info) {
    size_t argc = 8; napi_value args[8], result; uint64_t handle = 0;
    uint32_t webViewId = 0, evalId = 0, flags = 0;
    std::string type, arg1, arg2, arg3;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    constexpr size_t kMaxWebViewPayload = 32 * 1024 * 1024;
    if (argc != 8 || !ReadGuestHandleOrZero(env, args[0], handle) || !ReadString(env, args[1], type) ||
        napi_get_value_uint32(env, args[2], &webViewId) != napi_ok ||
        napi_get_value_uint32(env, args[3], &evalId) != napi_ok ||
        !ReadString(env, args[4], arg1, kMaxWebViewPayload) ||
        !ReadString(env, args[5], arg2, kMaxWebViewPayload) ||
        !ReadString(env, args[6], arg3, kMaxWebViewPayload) ||
        napi_get_value_uint32(env, args[7], &flags) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Expected handle, type, webViewId, evalId, arg1, arg2, arg3, flags");
        return nullptr;
    }
    napi_get_boolean(env, hm_guest_registry_webview_event(handle, type, webViewId, evalId, arg1, arg2, arg3, flags), &result);
    return result;
}
napi_value GuestDocPickerPoll(napi_env env, napi_callback_info info) {
    size_t argc = 1; napi_value args[1]; uint64_t handle = 0;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 1 || !ReadGuestHandle(env, args[0], handle)) {
        napi_throw_type_error(env, nullptr, "Expected guest handle");
        return nullptr;
    }
    char buf[2048] {};
    hm_docpicker_poll_request(handle, buf, sizeof(buf));
    return Text(env, buf);
}
napi_value GuestDocPickerResult(napi_env env, napi_callback_info info) {
    size_t argc = 4; napi_value args[4], result; uint64_t handle = 0;
    int64_t reqId = 0; bool cancelled = true; std::string pathsJson;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 4 || !ReadGuestHandle(env, args[0], handle) ||
        napi_get_value_int64(env, args[1], &reqId) != napi_ok ||
        napi_get_value_bool(env, args[2], &cancelled) != napi_ok ||
        !ReadString(env, args[3], pathsJson)) {
        napi_throw_type_error(env, nullptr, "Expected handle, requestId, cancelled, pathsJson");
        return nullptr;
    }
    napi_get_boolean(env, hm_docpicker_post_result(handle, static_cast<uint64_t>(reqId), cancelled, pathsJson.c_str()), &result);
    return result;
}
void ClearPendingNapiException(napi_env env) {
    bool hasExc = false;
    if (napi_is_exception_pending(env, &hasExc) == napi_ok && hasExc) {
        napi_value exc = nullptr;
        napi_get_and_clear_last_exception(env, &exc);
    }
}

void DispatchOutboundUrlOnArkThread(napi_env env, const char *url, const char *bundleId) {
    napi_value global = nullptr;
    if (napi_get_global(env, &global) != napi_ok || !global) return;

    napi_value getCtxFn = nullptr;
    napi_valuetype fnType = napi_undefined;
    if (napi_get_named_property(env, global, "getContext", &getCtxFn) != napi_ok ||
        napi_typeof(env, getCtxFn, &fnType) != napi_ok || fnType != napi_function) {
        ClearPendingNapiException(env);
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosUrlBridge", "global.getContext unavailable on N-API env");
        return;
    }

    napi_value ctxObj = nullptr;
    if (napi_call_function(env, global, getCtxFn, 0, nullptr, &ctxObj) != napi_ok || !ctxObj) {
        ClearPendingNapiException(env);
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosUrlBridge", "global.getContext() returned null/error");
        return;
    }
    napi_valuetype ctxType = napi_undefined;
    if (napi_typeof(env, ctxObj, &ctxType) != napi_ok || ctxType != napi_object) {
        ClearPendingNapiException(env);
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosUrlBridge", "global.getContext() non-object type=%{public}d", int(ctxType));
        return;
    }

    // 1. Primary path: invoke hmruntime HSP dispatchOutboundUrl(ctx, url, bundleId)
    const char *hmPaths[2] = { "hmruntime", "hmruntime/Index" };
    for (int i = 0; i < 2; ++i) {
        napi_value hmMod = nullptr;
        if (napi_load_module_with_info(env, hmPaths[i], "fun.oboard.harmonios/hmruntime", &hmMod) == napi_ok && hmMod) {
            napi_value dispatchFn = nullptr;
            napi_valuetype dispType = napi_undefined;
            if (napi_get_named_property(env, hmMod, "dispatchOutboundUrl", &dispatchFn) == napi_ok &&
                napi_typeof(env, dispatchFn, &dispType) == napi_ok && dispType == napi_function) {
                napi_value callArgs[3] = { ctxObj, Text(env, url ? url : ""), Text(env, bundleId ? bundleId : "") };
                napi_value ret = nullptr;
                if (napi_call_function(env, hmMod, dispatchFn, 3, callArgs, &ret) == napi_ok) {
                    ClearPendingNapiException(env);
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosUrlBridge",
                        "Dispatched outbound URL via %{public}s url=%{public}s bid=%{public}s",
                        hmPaths[i], url ? url : "", bundleId ? bundleId : "");
                    return;
                }
                ClearPendingNapiException(env);
            }
        } else {
            ClearPendingNapiException(env);
        }
    }

    // 2. Fallback path: call ctx.openLink(url, { appLinkingOnly: false }) directly via N-API
    if (url && url[0]) {
        napi_value openLinkFn = nullptr;
        napi_valuetype openLinkType = napi_undefined;
        if (napi_get_named_property(env, ctxObj, "openLink", &openLinkFn) == napi_ok &&
            napi_typeof(env, openLinkFn, &openLinkType) == napi_ok && openLinkType == napi_function) {
            napi_value opts = nullptr;
            napi_create_object(env, &opts);
            napi_value falseVal = nullptr;
            napi_get_boolean(env, false, &falseVal);
            napi_set_named_property(env, opts, "appLinkingOnly", falseVal);
            napi_value callArgs[2] = { Text(env, url), opts };
            napi_value promise = nullptr;
            napi_status st = napi_call_function(env, ctxObj, openLinkFn, 2, callArgs, &promise);
            ClearPendingNapiException(env);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosUrlBridge",
                "Fallback N-API ctx.openLink(%{public}s) status=%{public}d", url, int(st));
            if (st == napi_ok) return;
        }
        ClearPendingNapiException(env);

        // 3. Final fallback: ctx.startAbility({ action: 'ohos.want.action.viewData', entities: ['entity.system.browsable'], uri: url })
        napi_value startFn = nullptr;
        napi_valuetype startType = napi_undefined;
        if (napi_get_named_property(env, ctxObj, "startAbility", &startFn) == napi_ok &&
            napi_typeof(env, startFn, &startType) == napi_ok && startType == napi_function) {
            napi_value want = nullptr;
            napi_create_object(env, &want);
            napi_set_named_property(env, want, "action", Text(env, "ohos.want.action.viewData"));
            napi_set_named_property(env, want, "uri", Text(env, url));
            napi_value entities = nullptr;
            napi_create_array_with_length(env, 1, &entities);
            napi_set_element(env, entities, 0, Text(env, "entity.system.browsable"));
            napi_set_named_property(env, want, "entities", entities);
            napi_value promise = nullptr;
            napi_status st = napi_call_function(env, ctxObj, startFn, 1, &want, &promise);
            ClearPendingNapiException(env);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosUrlBridge",
                "Fallback N-API ctx.startAbility(viewData, %{public}s) status=%{public}d", url, int(st));
        }
        ClearPendingNapiException(env);
    }
}

napi_value GuestPollOutboundRoute(napi_env env, napi_callback_info info) {
    size_t argc = 1; napi_value args[1]; uint64_t handle = 0;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc >= 1 && !ReadGuestHandle(env, args[0], handle)) {
        handle = 0;
    }
    char outUrl[2048] {};
    char outBid[256] {};
    if (!hm_share_poll_outbound_url(handle, outUrl, sizeof(outUrl), outBid, sizeof(outBid))) {
        return Text(env, "");
    }
    auto esc = [](const char *s) {
        std::string r;
        if (!s) return r;
        for (const char *p = s; *p; ++p) {
            if (*p == '\\') r += "\\\\";
            else if (*p == '"') r += "\\\"";
            else if (*p == '\n') r += "\\n";
            else if (*p == '\r') r += "\\r";
            else if (static_cast<unsigned char>(*p) >= 0x20) r += *p;
        }
        return r;
    };
    std::string json = "{\"url\":\"" + esc(outUrl) + "\",\"bundleId\":\"" + esc(outBid) + "\"}";
    return Text(env, json);
}

napi_value GuestSharePoll(napi_env env, napi_callback_info info) {
    size_t argc = 1; napi_value args[1]; uint64_t handle = 0;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 1 || !ReadGuestHandle(env, args[0], handle)) {
        napi_throw_type_error(env, nullptr, "Expected guest handle");
        return nullptr;
    }
    char outUrl[2048] {};
    char outBid[256] {};
    if (hm_share_poll_outbound_url(handle, outUrl, sizeof(outUrl), outBid, sizeof(outBid))) {
        DispatchOutboundUrlOnArkThread(env, outUrl, outBid);
    }
    char buf[8192] {};
    hm_share_poll_request(handle, buf, sizeof(buf));
    return Text(env, buf);
}
napi_value GuestShareResult(napi_env env, napi_callback_info info) {
    size_t argc = 3; napi_value args[3], result; uint64_t handle = 0;
    int64_t reqId = 0; bool completed = false;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 3 || !ReadGuestHandle(env, args[0], handle) ||
        napi_get_value_int64(env, args[1], &reqId) != napi_ok ||
        napi_get_value_bool(env, args[2], &completed) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Expected handle, requestId, completed");
        return nullptr;
    }
    napi_get_boolean(env, hm_share_post_result(handle, static_cast<uint64_t>(reqId), completed), &result);
    return result;
}
napi_value GuestOpenUrl(napi_env env, napi_callback_info info) {
    size_t argc = 2; napi_value args[2], result; uint64_t handle = 0; std::string url;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 2 || !ReadGuestHandle(env, args[0], handle) || !ReadString(env, args[1], url)) {
        napi_throw_type_error(env, nullptr, "Expected handle, url");
        return nullptr;
    }
    napi_get_boolean(env, hm_share_post_open_url(handle, url.c_str()), &result);
    return result;
}
napi_value GuestHttpPoll(napi_env env, napi_callback_info info) {
    size_t argc = 1; napi_value args[1]; uint64_t handle = 0;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 1 || !ReadGuestHandleOrZero(env, args[0], handle)) {
        napi_throw_type_error(env, nullptr, "Expected guest handle");
        return nullptr;
    }
    thread_local std::vector<char> buf;
    if (buf.size() < 256 * 1024) {
        buf.resize(256 * 1024);
    }
    buf[0] = '\0';
    const size_t n = hm_urlsession_poll_requests(handle, buf.data(), buf.size());
    if (n == 0) {
        return Text(env, "");
    }
    return Text(env, buf.data());
}
napi_value GuestHttpResponse(napi_env env, napi_callback_info info) {
    size_t argc = 7; napi_value args[7], result; uint64_t handle = 0;
    int64_t reqId = 0; int32_t statusCode = 0; std::string headersJson;
    int32_t errorCode = 0; std::string errorMsg;
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    if (argc != 7 || !ReadGuestHandleOrZero(env, args[0], handle) ||
        napi_get_value_int64(env, args[1], &reqId) != napi_ok ||
        napi_get_value_int32(env, args[2], &statusCode) != napi_ok ||
        !ReadString(env, args[3], headersJson) ||
        napi_get_value_int32(env, args[5], &errorCode) != napi_ok ||
        !ReadString(env, args[6], errorMsg)) {
        napi_throw_type_error(env, nullptr, "Expected handle, reqId, status, headersJson, bodyBuf, errCode, errMsg");
        return nullptr;
    }
    void *bodyData = nullptr;
    size_t bodyLen = 0;
    bool isBuf = false;
    if (napi_is_arraybuffer(env, args[4], &isBuf) == napi_ok && isBuf) {
        napi_get_arraybuffer_info(env, args[4], &bodyData, &bodyLen);
    }
    const bool ok = hm_urlsession_post_response(
        handle, static_cast<uint64_t>(reqId), statusCode, headersJson.c_str(),
        reinterpret_cast<const uint8_t *>(bodyData), bodyLen, errorCode, errorMsg.c_str());
    napi_get_boolean(env, ok, &result);
    return result;
}

napi_value GuestGlesSurfaceAttach(napi_env env, napi_callback_info info) {
    size_t argc = 4; napi_value args[4];
    if (napi_get_cb_info(env, info, &argc, args, nullptr, nullptr) != napi_ok || argc < 4) {
        napi_throw_type_error(env, nullptr, "Expected handle, surfaceId, width, height");
        return nullptr;
    }
    int64_t handle = 0;
    std::string surfaceId;
    uint32_t width = 0, height = 0;
    if (napi_get_value_int64(env, args[0], &handle) != napi_ok ||
        !ReadString(env, args[1], surfaceId) ||
        napi_get_value_uint32(env, args[2], &width) != napi_ok ||
        napi_get_value_uint32(env, args[3], &height) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Invalid GLES surface arguments");
        return nullptr;
    }
    const bool ok = hm_gles_attach_surface(static_cast<uint64_t>(handle), surfaceId.c_str(), width, height);
    napi_value result;
    napi_get_boolean(env, ok, &result);
    return result;
}

napi_value GuestGlesSurfaceDetach(napi_env env, napi_callback_info info) {
    size_t argc = 1; napi_value args[1];
    int64_t handle = 0;
    if (napi_get_cb_info(env, info, &argc, args, nullptr, nullptr) == napi_ok && argc >= 1) {
        napi_get_value_int64(env, args[0], &handle);
    }
    hm_gles_detach_surface(static_cast<uint64_t>(handle));
    napi_value result;
    napi_get_undefined(env, &result);
    return result;
}

// Liquid Glass switch (host Settings tab). Default OFF; applies to the
// guest render path on the next frame without restarting the guest.
napi_value SetLiquidGlassEnabled(napi_env env,napi_callback_info info) {
    size_t argc=1; napi_value args[1];
    if(napi_get_cb_info(env,info,&argc,args,nullptr,nullptr)!=napi_ok||argc!=1) {
        napi_throw_type_error(env,nullptr,"Expected enabled boolean"); return nullptr;
    }
    bool enabled=false;
    if(napi_get_value_bool(env,args[0],&enabled)!=napi_ok) {
        napi_throw_type_error(env,nullptr,"Expected enabled boolean"); return nullptr;
    }
    hm_liquidGlassEnabled.store(enabled,std::memory_order_relaxed);
    napi_value result;
    napi_get_boolean(env,enabled,&result);
    return result;
}

napi_value RegisterVpmDaemon(napi_env env, napi_callback_info info)
{
    size_t argc = 6;
    napi_value args[6] {};
    if (napi_get_cb_info(env, info, &argc, args, nullptr, nullptr) != napi_ok || argc < 6) {
        napi_throw_type_error(env, nullptr, "Expected (label, servicesCsv, targetSo, execPath, sysroot, dataRoot)");
        return nullptr;
    }
    std::string label, servicesCsv, targetSo, execPath, sysroot, dataRoot;
    if (!ReadString(env, args[0], label) || !ReadString(env, args[1], servicesCsv) ||
        !ReadString(env, args[2], targetSo) || !ReadString(env, args[3], execPath) ||
        !ReadString(env, args[4], sysroot) || !ReadString(env, args[5], dataRoot)) {
        napi_throw_type_error(env, nullptr, "Invalid string argument to registerVpmDaemon");
        return nullptr;
    }
    std::vector<std::string> services;
    size_t start = 0;
    while (start <= servicesCsv.size()) {
        const size_t comma = servicesCsv.find(',', start);
        std::string item = comma == std::string::npos
            ? servicesCsv.substr(start) : servicesCsv.substr(start, comma - start);
        if (!item.empty()) services.push_back(std::move(item));
        if (comma == std::string::npos) break;
        start = comma + 1;
    }
    hm::vpm::hm_vpm_register_daemon(label, services, targetSo, execPath, sysroot, dataRoot);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value StartVpmDaemon(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    std::string labelOrService;
    if (napi_get_cb_info(env, info, &argc, args, nullptr, nullptr) != napi_ok || argc < 1 ||
        !ReadString(env, args[0], labelOrService)) {
        napi_throw_type_error(env, nullptr, "Expected daemon label or Mach service name");
        return nullptr;
    }
    std::string error;
    const uint64_t handle = hm::vpm::hm_vpm_start_daemon(labelOrService, error);
    napi_value result;
    napi_create_double(env, static_cast<double>(handle), &result);
    return result;
}

napi_value ListVpmDaemons(napi_env env, napi_callback_info)
{
    return Text(env, hm::vpm::hm_vpm_list_daemons_json());
}

napi_value StartIosSimulator(napi_env env, napi_callback_info info)
{
    size_t argc = 6;
    napi_value args[6] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    HmIosSimulatorConfig cfg;
    if (argc < 2 || !ReadString(env, args[0], cfg.iosRoot) || !ReadString(env, args[1], cfg.hostFilesDir)) {
        napi_throw_type_error(env, nullptr, "Expected iosRoot and hostFilesDir");
        return nullptr;
    }
    if (argc >= 3) (void)napi_get_value_uint32(env, args[2], &cfg.width);
    if (argc >= 4) (void)napi_get_value_uint32(env, args[3], &cfg.height);
    if (argc >= 5) (void)napi_get_value_uint32(env, args[4], &cfg.ppi);
    if (argc >= 6) (void)napi_get_value_uint32(env, args[5], &cfg.refreshHz);

    SyncHostBatteryEnvFromHmruntime(env);
    if (const char *bat = getenv("HM_BATTERY_LEVEL")) {
        const int pct = std::atoi(bat);
        const char *chg = getenv("HM_BATTERY_CHARGING");
        const bool isChg = chg && (chg[0] == '1' || chg[0] == 't');
        if (pct > 0) hm_ios_simulator_set_battery(static_cast<uint32_t>(pct), isChg, isChg);
    }

    std::string error;
    const bool ok = hm_ios_simulator_start(cfg, error);
    napi_value out;
    napi_create_object(env, &out);
    SetBool(env, out, "success", ok);
    SetText(env, out, "error", error);
    return out;
}

napi_value StopIosSimulator(napi_env env, napi_callback_info)
{
    hm_ios_simulator_stop();
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value DispatchIosSimulatorTouch(napi_env env, napi_callback_info info)
{
    size_t argc = 5;
    napi_value args[5] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t finger = 0, phase = 0;
    double normX = 0.0, normY = 0.0, timeNsD = 0.0;
    if (argc < 4 ||
        napi_get_value_uint32(env, args[0], &finger) != napi_ok ||
        napi_get_value_uint32(env, args[1], &phase) != napi_ok ||
        napi_get_value_double(env, args[2], &normX) != napi_ok ||
        napi_get_value_double(env, args[3], &normY) != napi_ok ||
        !std::isfinite(normX) || !std::isfinite(normY)) {
        napi_throw_type_error(env, nullptr, "Expected (finger, phase, normX, normY[, timeNs])");
        return nullptr;
    }
    uint64_t timeNs = 0;
    if (argc >= 5 && napi_get_value_double(env, args[4], &timeNsD) == napi_ok &&
        std::isfinite(timeNsD) && timeNsD > 0) {
        timeNs = static_cast<uint64_t>(timeNsD);
    }
    if (phase == 0 || phase == 2) {
        static std::atomic<uint32_t> sTouchLogs {0};
        if (sTouchLogs.fetch_add(1, std::memory_order_relaxed) < 16) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                "DispatchIosSimulatorTouch finger=%{public}u phase=%{public}u x=%{public}.3f y=%{public}.3f",
                finger, phase, normX, normY);
        }
    }
    hm_ios_simulator_touch(finger, phase, static_cast<float>(normX), static_cast<float>(normY), timeNs);
    napi_value undef = nullptr;
    napi_get_undefined(env, &undef);
    return undef;
}

napi_value DispatchIosSimulatorButton(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t usagePage = 0, usage = 0;
    bool down = false;
    double timeNsD = 0.0;
    if (argc < 3 ||
        napi_get_value_uint32(env, args[0], &usagePage) != napi_ok ||
        napi_get_value_uint32(env, args[1], &usage) != napi_ok ||
        napi_get_value_bool(env, args[2], &down) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Expected (usagePage, usage, down[, timeNs])");
        return nullptr;
    }
    uint64_t timeNs = 0;
    if (argc >= 4 && napi_get_value_double(env, args[3], &timeNsD) == napi_ok &&
        std::isfinite(timeNsD) && timeNsD > 0) {
        timeNs = static_cast<uint64_t>(timeNsD);
    }
    hm_ios_simulator_button(usagePage, usage, down, timeNs);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value DispatchIosSimulatorScroll(napi_env env, napi_callback_info info)
{
    size_t argc = 3;
    napi_value args[3] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    double dxD = 0.0, dyD = 0.0, timeNsD = 0.0;
    if (argc < 2 ||
        napi_get_value_double(env, args[0], &dxD) != napi_ok ||
        napi_get_value_double(env, args[1], &dyD) != napi_ok ||
        !std::isfinite(dxD) || !std::isfinite(dyD)) {
        napi_throw_type_error(env, nullptr, "Expected (dx, dy[, timeNs])");
        return nullptr;
    }
    uint64_t timeNs = 0;
    if (argc >= 3 && napi_get_value_double(env, args[2], &timeNsD) == napi_ok &&
        std::isfinite(timeNsD) && timeNsD > 0) {
        timeNs = static_cast<uint64_t>(timeNsD);
    }
    hm_ios_simulator_scroll(static_cast<float>(dxD), static_cast<float>(dyD), timeNs);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

using HmIokitSetDuoHingeFn = void (*)(float angleDeg, uint32_t posture);
using HmIokitSetDuoCreaseFn = void (*)(float x, float y, float w, float h);
using HmIokitSetDisplayGeometryFn = void (*)(
    uint32_t widthPx, uint32_t heightPx, uint32_t ppi, uint32_t hz);
using HmSysctlSetDeviceModelOverrideFn = void (*)(const char *model);

HmSysctlSetDeviceModelOverrideFn ResolveDeviceModelOverrideFn()
{
    static HmSysctlSetDeviceModelOverrideFn fn = hm_sysctl_set_device_model_override
        ? &hm_sysctl_set_device_model_override
        : reinterpret_cast<HmSysctlSetDeviceModelOverrideFn>(
              dlsym(RTLD_DEFAULT, "hm_sysctl_set_device_model_override"));
    return fn;
}

napi_value SetIosSimulatorDeviceModel(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    char buf[128] {};
    size_t len = 0;
    if (argc >= 1 && napi_get_value_string_utf8(env, args[0], buf, sizeof(buf), &len) == napi_ok) {
        if (auto fn = ResolveDeviceModelOverrideFn()) {
            fn(buf);
        }
    }
    napi_value result;
    napi_get_undefined(env, &result);
    return result;
}

HmIokitSetDuoHingeFn ResolveDuoHingeFn()
{
    static HmIokitSetDuoHingeFn fn = hm_iokit_set_duo_hinge
        ? &hm_iokit_set_duo_hinge
        : reinterpret_cast<HmIokitSetDuoHingeFn>(dlsym(RTLD_DEFAULT, "hm_iokit_set_duo_hinge"));
    return fn;
}

using HmIokitSetDuoShowBezelFn = void (*)(bool);
HmIokitSetDuoShowBezelFn ResolveDuoShowBezelFn()
{
    static HmIokitSetDuoShowBezelFn fn = hm_iokit_set_duo_show_bezel
        ? &hm_iokit_set_duo_show_bezel
        : reinterpret_cast<HmIokitSetDuoShowBezelFn>(dlsym(RTLD_DEFAULT, "hm_iokit_set_duo_show_bezel"));
    return fn;
}

napi_value SetIosSimulatorDuoShowBezel(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    bool show = true;
    if (argc >= 1 && napi_get_value_bool(env, args[0], &show) == napi_ok) {
        if (auto fn = ResolveDuoShowBezelFn()) {
            fn(show);
        }
    }
    napi_value result;
    napi_get_undefined(env, &result);
    return result;
}

HmIokitSetDuoCreaseFn ResolveDuoCreaseFn()
{
    static HmIokitSetDuoCreaseFn fn = hm_iokit_set_duo_crease
        ? &hm_iokit_set_duo_crease
        : reinterpret_cast<HmIokitSetDuoCreaseFn>(dlsym(RTLD_DEFAULT, "hm_iokit_set_duo_crease"));
    return fn;
}

HmIokitSetDisplayGeometryFn ResolveDisplayGeometryFn()
{
    static HmIokitSetDisplayGeometryFn fn = hm_iokit_set_display_geometry
        ? &hm_iokit_set_display_geometry
        : reinterpret_cast<HmIokitSetDisplayGeometryFn>(
            dlsym(RTLD_DEFAULT, "hm_iokit_set_display_geometry"));
    return fn;
}

napi_value DispatchIosSimulatorHinge(napi_env env, napi_callback_info info)
{
    size_t argc = 2;
    napi_value args[2] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    double angleDegD = 0.0;
    uint32_t posture = 0;
    if (argc < 2 ||
        napi_get_value_double(env, args[0], &angleDegD) != napi_ok ||
        !std::isfinite(angleDegD) ||
        napi_get_value_uint32(env, args[1], &posture) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Expected (angleDeg, posture)");
        return nullptr;
    }
    if (auto fn = ResolveDuoHingeFn()) {
        fn(static_cast<float>(angleDegD), posture);
    }
    napi_value result;
    napi_get_undefined(env, &result);
    return result;
}

napi_value SetIosSimulatorCreaseRegion(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    double xD = 0.0, yD = 0.0, wD = 0.0, hD = 0.0;
    if (argc < 4 ||
        napi_get_value_double(env, args[0], &xD) != napi_ok ||
        napi_get_value_double(env, args[1], &yD) != napi_ok ||
        napi_get_value_double(env, args[2], &wD) != napi_ok ||
        napi_get_value_double(env, args[3], &hD) != napi_ok ||
        !std::isfinite(xD) || !std::isfinite(yD) ||
        !std::isfinite(wD) || !std::isfinite(hD)) {
        napi_throw_type_error(env, nullptr, "Expected (x, y, w, h)");
        return nullptr;
    }
    if (auto fn = ResolveDuoCreaseFn()) {
        fn(static_cast<float>(xD), static_cast<float>(yD),
           static_cast<float>(wD), static_cast<float>(hD));
    }
    napi_value result;
    napi_get_undefined(env, &result);
    return result;
}

napi_value SetIosSimulatorDisplayGeometry(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t widthPx = 0, heightPx = 0, ppi = 0, hz = 0;
    if (argc < 4 ||
        napi_get_value_uint32(env, args[0], &widthPx) != napi_ok ||
        napi_get_value_uint32(env, args[1], &heightPx) != napi_ok ||
        napi_get_value_uint32(env, args[2], &ppi) != napi_ok ||
        napi_get_value_uint32(env, args[3], &hz) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Expected (widthPx, heightPx, ppi, hz)");
        return nullptr;
    }
    if (auto fn = ResolveDisplayGeometryFn()) {
        fn(widthPx, heightPx, ppi, hz);
    }
    napi_value result;
    napi_get_undefined(env, &result);
    return result;
}

napi_value DispatchIosSimulatorOrientation(napi_env env, napi_callback_info info)
{
    size_t argc = 2;
    napi_value args[2] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t orientation = 1;
    double timeNsD = 0.0;
    if (argc < 1 || napi_get_value_uint32(env, args[0], &orientation) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Expected (orientation[, timeNs])");
        return nullptr;
    }
    uint64_t timeNs = 0;
    if (argc >= 2 && napi_get_value_double(env, args[1], &timeNsD) == napi_ok &&
        std::isfinite(timeNsD) && timeNsD > 0) {
        timeNs = static_cast<uint64_t>(timeNsD);
    }
    hm_ios_simulator_orientation(orientation, timeNs);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value DispatchIosSimulatorMotion(napi_env env, napi_callback_info info)
{
    size_t argc = 7;
    napi_value args[7] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    double ax = 0, ay = -1, az = 0, gx = 0, gy = 0, gz = 0, timeNsD = 0;
    if (argc < 6 ||
        napi_get_value_double(env, args[0], &ax) != napi_ok ||
        napi_get_value_double(env, args[1], &ay) != napi_ok ||
        napi_get_value_double(env, args[2], &az) != napi_ok ||
        napi_get_value_double(env, args[3], &gx) != napi_ok ||
        napi_get_value_double(env, args[4], &gy) != napi_ok ||
        napi_get_value_double(env, args[5], &gz) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Expected (ax, ay, az, gx, gy, gz[, timeNs])");
        return nullptr;
    }
    uint64_t timeNs = 0;
    if (argc >= 7 && napi_get_value_double(env, args[6], &timeNsD) == napi_ok &&
        std::isfinite(timeNsD) && timeNsD > 0) {
        timeNs = static_cast<uint64_t>(timeNsD);
    }
    hm_ios_simulator_motion(ax, ay, az, gx, gy, gz, timeNs);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value GetIosSimulatorStatus(napi_env env, napi_callback_info)
{
    return Text(env, hm_ios_simulator_status_json());
}

napi_value GetIosSimulatorPerfSnapshot(napi_env env, napi_callback_info)
{
    return Text(env, hm_ios_simulator_perf_json());
}

napi_value GetIosSimulatorBrightness(napi_env env, napi_callback_info)
{
    uint64_t seq = 0;
    const float brightness = hm_vpm_hw_get_brightness(&seq);
    napi_value out;
    napi_create_object(env, &out);
    napi_value brVal, seqVal, landVal;
    napi_create_double(env, static_cast<double>(brightness), &brVal);
    napi_create_double(env, static_cast<double>(seq), &seqVal);
    napi_get_boolean(env, hm_ios_simulator_is_landscape(), &landVal);
    napi_set_named_property(env, out, "brightness", brVal);
    napi_set_named_property(env, out, "seq", seqVal);
    napi_set_named_property(env, out, "landscape", landVal);
    const int32_t angle = hm_sim_take_hinge_angle();
    if (angle >= 0) {
        napi_value request;
        napi_create_int32(env, angle, &request);
        napi_set_named_property(env, out, "hingeRequest", request);
    }
    return out;
}

napi_value SetIosSimulatorMicPermission(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    bool granted = false;
    if (argc >= 1) {
        (void)napi_get_value_bool(env, args[0], &granted);
    }
    hm_vpm_hw_set_mic_permission(granted);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value SetIosSimulatorCameraPermission(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    bool granted = false;
    if (argc >= 1) {
        (void)napi_get_value_bool(env, args[0], &granted);
    }
    hm_vpm_hw_set_camera_permission(granted);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

extern "C" void hm_ios_simulator_set_host_location(
    double latitude, double longitude, double altitude, double accuracy,
    double speed, double course, int64_t timestampMs,
    const char *city, const char *state, const char *country,
    const char *countryCode, const char *subLocality,
    const char *street, const char *postalCode);

napi_value SetIosSimulatorLocation(napi_env env, napi_callback_info info)
{
    size_t argc = 14;
    napi_value args[14] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    double lat = 0.0, lon = 0.0, alt = 0.0, acc = 15.0, spd = 0.0, crs = -1.0, tsMs = 0.0;
    if (argc < 2 ||
        napi_get_value_double(env, args[0], &lat) != napi_ok ||
        napi_get_value_double(env, args[1], &lon) != napi_ok) {
        napi_value result;
        napi_get_boolean(env, false, &result);
        return result;
    }
    if (argc >= 3) (void)napi_get_value_double(env, args[2], &alt);
    if (argc >= 4) (void)napi_get_value_double(env, args[3], &acc);
    if (argc >= 5) (void)napi_get_value_double(env, args[4], &spd);
    if (argc >= 6) (void)napi_get_value_double(env, args[5], &crs);
    if (argc >= 7) (void)napi_get_value_double(env, args[6], &tsMs);
    std::string city, state, country, countryCode, subLocality, street, postalCode;
    if (argc >= 8) ReadString(env, args[7], city);
    if (argc >= 9) ReadString(env, args[8], state);
    if (argc >= 10) ReadString(env, args[9], country);
    if (argc >= 11) ReadString(env, args[10], countryCode);
    if (argc >= 12) ReadString(env, args[11], subLocality);
    if (argc >= 13) ReadString(env, args[12], street);
    if (argc >= 14) ReadString(env, args[13], postalCode);
    hm_ios_simulator_set_host_location(
        lat, lon, alt, acc, spd, crs, static_cast<int64_t>(tsMs),
        city.c_str(), state.c_str(), country.c_str(), countryCode.c_str(),
        subLocality.c_str(), street.c_str(), postalCode.c_str());
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value SetIosSimulatorBluetoothState(napi_env env, napi_callback_info info)
{
    size_t argc = 2;
    napi_value args[2] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t cbState = 5;
    bool poweredOn = true;
    if (argc >= 1) {
        (void)napi_get_value_uint32(env, args[0], &cbState);
    }
    if (argc >= 2) {
        (void)napi_get_value_bool(env, args[1], &poweredOn);
    }
    hm_vpm_hw_set_bluetooth_state(cbState, poweredOn);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

static bool ParseMacHex6(const std::string &mac, uint8_t out[6])
{
    std::memset(out, 0, 6);
    if (mac.empty()) {
        return false;
    }
    unsigned int b[6] {};
    if (std::sscanf(mac.c_str(), "%x:%x:%x:%x:%x:%x",
                    &b[0], &b[1], &b[2], &b[3], &b[4], &b[5]) == 6) {
        for (int i = 0; i < 6; ++i) {
            out[i] = static_cast<uint8_t>(b[i] & 0xffu);
        }
        return true;
    }
    return false;
}

napi_value SetIosSimulatorWifiReport(napi_env env, napi_callback_info info)
{
    size_t argc = 8;
    napi_value args[8] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    bool powered = true;
    bool associated = false;
    int32_t rssi = -55;
    uint32_t frequency = 5180;
    uint32_t linkSpeed = 0;
    uint32_t security = 0;
    std::string ssid;
    std::string bssidStr;
    if (argc >= 1) (void)napi_get_value_bool(env, args[0], &powered);
    if (argc >= 2) (void)napi_get_value_bool(env, args[1], &associated);
    if (argc >= 3) (void)napi_get_value_int32(env, args[2], &rssi);
    if (argc >= 4) (void)napi_get_value_uint32(env, args[3], &frequency);
    if (argc >= 5) (void)napi_get_value_uint32(env, args[4], &linkSpeed);
    if (argc >= 6) (void)napi_get_value_uint32(env, args[5], &security);
    if (argc >= 7) (void)ReadString(env, args[6], ssid);
    if (argc >= 8) (void)ReadString(env, args[7], bssidStr);
    uint8_t bssid[6] {};
    ParseMacHex6(bssidStr, bssid);
    hm_vpm_hw_set_wifi_report(
        powered, associated, rssi, frequency, linkSpeed,
        static_cast<uint8_t>(security & 0xffu), ssid.c_str(), bssid);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value SetIosSimulatorBattery(napi_env env, napi_callback_info info)
{
    size_t argc = 3;
    napi_value args[3] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t percent = 100;
    bool charging = false;
    bool external = false;
    if (argc >= 1) (void)napi_get_value_uint32(env, args[0], &percent);
    if (argc >= 2) (void)napi_get_value_bool(env, args[1], &charging);
    if (argc >= 3) (void)napi_get_value_bool(env, args[2], &external);
    hm_vpm_hw_set_battery(percent, charging, external);
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value SetIosSimulatorCellular(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    bool inService = false;
    uint32_t bars = 0;
    uint32_t dataType = 0;
    std::string carrier;
    if (argc >= 1) (void)napi_get_value_bool(env, args[0], &inService);
    if (argc >= 2) (void)napi_get_value_uint32(env, args[1], &bars);
    if (argc >= 3) (void)napi_get_value_uint32(env, args[2], &dataType);
    if (argc >= 4) (void)ReadString(env, args[3], carrier);
    hm_vpm_hw_set_cellular(inService, bars, dataType, carrier.c_str());
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value SetIosSimulatorWifiScanLines(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    std::string lines;
    if (argc >= 1) {
        (void)ReadString(env, args[0], lines);
    }
    hm_vpm_hw_set_wifi_scan_lines(lines.c_str(), lines.size());
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value GetIosSimulatorWifiScanRequestSeq(napi_env env, napi_callback_info /*info*/)
{
    napi_value result;
    napi_create_int64(env, static_cast<int64_t>(hm_vpm_hw_wifi_scan_request_seq()), &result);
    return result;
}

napi_value AddIosSimulatorBtLeAdv(napi_env env, napi_callback_info info)
{
    size_t argc = 5;
    napi_value args[5] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    std::string addrStr;
    uint32_t addrType = 0;
    bool connectable = true;
    int32_t rssi = -60;
    if (argc >= 1) (void)ReadString(env, args[0], addrStr);
    if (argc >= 2) (void)napi_get_value_uint32(env, args[1], &addrType);
    if (argc >= 3) (void)napi_get_value_bool(env, args[2], &connectable);
    if (argc >= 4) (void)napi_get_value_int32(env, args[3], &rssi);
    uint8_t addr[6] {};
    if (ParseMacHex6(addrStr, addr)) {
        const uint8_t *dataPtr = nullptr;
        size_t dataLen = 0;
        void *abPtr = nullptr;
        if (argc >= 5 && napi_get_arraybuffer_info(env, args[4], &abPtr, &dataLen) == napi_ok) {
            dataPtr = static_cast<const uint8_t *>(abPtr);
        }
        hm_vpm_hw_bt_add_le_adv(
            addr, static_cast<uint8_t>(addrType & 1u), connectable, rssi, dataPtr, dataLen);
    }
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value AddIosSimulatorBtClassicDevice(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    std::string addrStr;
    uint32_t cod = 0;
    int32_t rssi = -60;
    std::string name;
    if (argc >= 1) (void)ReadString(env, args[0], addrStr);
    if (argc >= 2) (void)napi_get_value_uint32(env, args[1], &cod);
    if (argc >= 3) (void)napi_get_value_int32(env, args[2], &rssi);
    if (argc >= 4) (void)ReadString(env, args[3], name);
    uint8_t addr[6] {};
    if (ParseMacHex6(addrStr, addr) && !name.empty()) {
        hm_vpm_hw_bt_add_classic_device(addr, cod, rssi, name.c_str(), name.size());
    }
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value GetIosSimulatorBtScanWantState(napi_env env, napi_callback_info /*info*/)
{
    napi_value result;
    napi_create_uint32(env, hm_vpm_hw_bt_scan_want_state(), &result);
    return result;
}

napi_value AttachIosSimulatorAppWindow(napi_env env, napi_callback_info info)
{
    size_t argc = 3;
    napi_value args[3] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t pid = 0;
    int64_t handleSigned = 0;
    if (argc < 2 ||
        napi_get_value_uint32(env, args[0], &pid) != napi_ok ||
        napi_get_value_int64(env, args[1], &handleSigned) != napi_ok ||
        handleSigned <= 0) {
        napi_throw_type_error(env, nullptr, "Expected (pid, sessionHandle[, bundleId])");
        return nullptr;
    }
    std::string bundleId;
    if (argc >= 3) {
        (void)ReadString(env, args[2], bundleId);
    }
    const bool ok = hm_ios_simulator_attach_app_window(
        pid, static_cast<uint64_t>(handleSigned), bundleId);
    napi_value result;
    napi_get_boolean(env, ok, &result);
    return result;
}

napi_value DetachIosSimulatorAppWindow(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint32_t pid = 0;
    if (argc < 1 || napi_get_value_uint32(env, args[0], &pid) != napi_ok) {
        napi_throw_type_error(env, nullptr, "Expected (pid)");
        return nullptr;
    }
    const bool ok = hm_ios_simulator_detach_app_window(pid);
    napi_value result;
    napi_get_boolean(env, ok, &result);
    return result;
}

napi_value CreateProjectedWindow(napi_env env, napi_callback_info info)
{
    size_t argc = 4;
    napi_value args[4] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    HmGuestSurfaceOptions surface {};
    if (argc != 4 ||
        !ReadString(env, args[0], surface.id) ||
        napi_get_value_uint32(env, args[1], &surface.width) != napi_ok ||
        napi_get_value_uint32(env, args[2], &surface.height) != napi_ok ||
        napi_get_value_double(env, args[3], &surface.pixelRatio) != napi_ok ||
        !std::isfinite(surface.pixelRatio) ||
        surface.pixelRatio <= 0.0) {
        napi_throw_type_error(env, nullptr, "Expected (surfaceId, width, height, pixelRatio)");
        return nullptr;
    }
    const uint64_t handle = hm_guest_registry_create_projected_window(surface);
    napi_value result;
    napi_create_int64(env, static_cast<int64_t>(handle), &result);
    return result;
}

napi_value DestroyProjectedWindow(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    uint64_t handle = 0;
    if (argc != 1 || !ReadGuestHandle(env, args[0], handle)) {
        napi_throw_type_error(env, nullptr, "Expected projected window handle");
        return nullptr;
    }
    const bool ok = hm_guest_registry_destroy_projected_window(handle);
    napi_value result;
    napi_get_boolean(env, ok, &result);
    return result;
}

napi_value SetActiveProjectedWindow(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int64_t handleSigned = 0;
    if (argc != 1 || napi_get_value_int64(env, args[0], &handleSigned) != napi_ok || handleSigned < 0) {
        napi_throw_type_error(env, nullptr, "Expected non-negative projected window handle (0 to clear)");
        return nullptr;
    }
    hm_ios_simulator_set_active_projected_window(static_cast<uint64_t>(handleSigned));
    napi_value result;
    napi_get_boolean(env, true, &result);
    return result;
}

napi_value OpenIosSimulatorApp(napi_env env, napi_callback_info info)
{
    size_t argc = 1;
    napi_value args[1] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    std::string bundleId;
    if (argc != 1 || !ReadString(env, args[0], bundleId) || bundleId.empty()) {
        napi_throw_type_error(env, nullptr, "Expected non-empty bundleId");
        return nullptr;
    }
    const bool ok = hm_ios_simulator_open_app(bundleId);
    napi_value result;
    napi_get_boolean(env, ok, &result);
    return result;
}

napi_value ScanIosRootApps(napi_env env, napi_callback_info info)
{
    size_t argc = 2;
    napi_value args[2] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    std::string iosRoot, iconCacheDir;
    if (argc < 1 || !ReadString(env, args[0], iosRoot)) {
        napi_throw_type_error(env, nullptr, "Expected iosRoot path");
        return nullptr;
    }
    if (argc >= 2) {
        ReadString(env, args[1], iconCacheDir);
    }
    char *raw = hm_scan_ios_root_apps(
        iosRoot.c_str(),
        iconCacheDir.empty() ? nullptr : iconCacheDir.c_str());
    std::string out = raw ? std::string(raw) : "[]";
    hm_ios_apps_free_str(raw);
    return Text(env, out);
}

napi_value StartIosAppBridgeServer(napi_env env, napi_callback_info info)
{
    size_t argc = 2;
    napi_value args[2] {};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    std::string iosRoot, iconCacheDir;
    if (argc < 1 || !ReadString(env, args[0], iosRoot)) {
        napi_throw_type_error(env, nullptr, "Expected iosRoot path");
        return nullptr;
    }
    if (argc >= 2) {
        ReadString(env, args[1], iconCacheDir);
    }
    const bool ok = hm_start_ios_app_bridge_server(
        iosRoot.c_str(),
        iconCacheDir.empty() ? nullptr : iconCacheDir.c_str()) != 0;
    napi_value result;
    napi_get_boolean(env, ok, &result);
    return result;
}

napi_value Init(napi_env env, napi_value exports)
{
    napi_property_descriptor desc[] = {
        {"attachGuestSessionSurface",nullptr,GuestRegistrySurface,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setGuestSessionVisible",nullptr,GuestRegistrySurface,nullptr,nullptr,nullptr,napi_default,reinterpret_cast<void *>(1)},
        {"detachGuestSessionSurface",nullptr,GuestRegistrySurface,nullptr,nullptr,nullptr,napi_default,reinterpret_cast<void *>(2)},
        {"setGuestSessionInterfaceStyle",nullptr,SetGuestInterfaceStyle,nullptr,nullptr,nullptr,napi_default,reinterpret_cast<void *>(1)},
        {"setGuestInterfaceStyle",nullptr,SetGuestInterfaceStyle,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setGuestSessionSafeArea",nullptr,GuestRegistrySurface,nullptr,nullptr,nullptr,napi_default,reinterpret_cast<void *>(3)},
        {"startGuestSession",nullptr,GuestRegistryWorkEntry,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"startGuestSessionByTargetSo",nullptr,GuestRegistryWorkEntry,nullptr,nullptr,nullptr,napi_default,reinterpret_cast<void *>(2)},
        {"stopGuestSession",nullptr,GuestRegistryWorkEntry,nullptr,nullptr,nullptr,napi_default,reinterpret_cast<void *>(1)},
        {"getGuestSessionState",nullptr,GuestRegistryState,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"getGuestSessionFrames",nullptr,GuestRegistryState,nullptr,nullptr,nullptr,napi_default,reinterpret_cast<void *>(1)},
        {"dispatchGuestSessionTouch",nullptr,GuestRegistryTouch,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"getGuestSessionTextFocus",nullptr,GuestTextFocus,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"dispatchGuestSessionText",nullptr,GuestTextInput,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"pollGuestSessionWebViews",nullptr,GuestWebViewPoll,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"postGuestSessionWebViewEvent",nullptr,GuestWebViewEvent,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"pollGuestSessionDocumentPicker",nullptr,GuestDocPickerPoll,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"postGuestSessionDocumentPickerResult",nullptr,GuestDocPickerResult,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"pollGuestSessionShare",nullptr,GuestSharePoll,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"pollGuestSessionOutboundRoute",nullptr,GuestPollOutboundRoute,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"postGuestSessionShareResult",nullptr,GuestShareResult,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"postGuestSessionOpenUrl",nullptr,GuestOpenUrl,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"pollGuestSessionHttpRequests",nullptr,GuestHttpPoll,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"postGuestSessionHttpResponse",nullptr,GuestHttpResponse,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"attachGuestGlesSurface",nullptr,GuestGlesSurfaceAttach,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"detachGuestGlesSurface",nullptr,GuestGlesSurfaceDetach,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"runDiagnostics", nullptr, RunDiagnostics, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"runPrivateDiagnostics", nullptr, RunDiagnostics, nullptr, nullptr, nullptr, napi_default, reinterpret_cast<void *>(1)},
        {"getPrivateDiagnosticState",nullptr,PrivateDiagnosticState,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setLiquidGlassEnabled",nullptr,SetLiquidGlassEnabled,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"registerVpmDaemon",nullptr,RegisterVpmDaemon,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"startVpmDaemon",nullptr,StartVpmDaemon,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"listVpmDaemons",nullptr,ListVpmDaemons,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"startIosSimulator",nullptr,StartIosSimulator,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"stopIosSimulator",nullptr,StopIosSimulator,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"dispatchIosSimulatorTouch",nullptr,DispatchIosSimulatorTouch,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"dispatchIosSimulatorButton",nullptr,DispatchIosSimulatorButton,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"dispatchIosSimulatorScroll",nullptr,DispatchIosSimulatorScroll,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"dispatchIosSimulatorHinge",nullptr,DispatchIosSimulatorHinge,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorDuoShowBezel",nullptr,SetIosSimulatorDuoShowBezel,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorCreaseRegion",nullptr,SetIosSimulatorCreaseRegion,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorDisplayGeometry",nullptr,SetIosSimulatorDisplayGeometry,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorDeviceModel",nullptr,SetIosSimulatorDeviceModel,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"dispatchIosSimulatorOrientation",nullptr,DispatchIosSimulatorOrientation,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"dispatchIosSimulatorMotion",nullptr,DispatchIosSimulatorMotion,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"getIosSimulatorStatus",nullptr,GetIosSimulatorStatus,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"getIosSimulatorPerfSnapshot",nullptr,GetIosSimulatorPerfSnapshot,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"getIosSimulatorBrightness",nullptr,GetIosSimulatorBrightness,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorMicPermission",nullptr,SetIosSimulatorMicPermission,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorCameraPermission",nullptr,SetIosSimulatorCameraPermission,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorBluetoothState",nullptr,SetIosSimulatorBluetoothState,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorWifiReport",nullptr,SetIosSimulatorWifiReport,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorBattery",nullptr,SetIosSimulatorBattery,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorCellular",nullptr,SetIosSimulatorCellular,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorWifiScanLines",nullptr,SetIosSimulatorWifiScanLines,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"getIosSimulatorWifiScanRequestSeq",nullptr,GetIosSimulatorWifiScanRequestSeq,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"addIosSimulatorBtLeAdv",nullptr,AddIosSimulatorBtLeAdv,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"addIosSimulatorBtClassicDevice",nullptr,AddIosSimulatorBtClassicDevice,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"getIosSimulatorBtScanWantState",nullptr,GetIosSimulatorBtScanWantState,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setIosSimulatorLocation",nullptr,SetIosSimulatorLocation,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"attachIosSimulatorAppWindow",nullptr,AttachIosSimulatorAppWindow,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"detachIosSimulatorAppWindow",nullptr,DetachIosSimulatorAppWindow,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"createProjectedWindow",nullptr,CreateProjectedWindow,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"destroyProjectedWindow",nullptr,DestroyProjectedWindow,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"setActiveProjectedWindow",nullptr,SetActiveProjectedWindow,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"openIosSimulatorApp",nullptr,OpenIosSimulatorApp,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"scanIosRootApps",nullptr,ScanIosRootApps,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"startIosAppBridgeServer",nullptr,StartIosAppBridgeServer,nullptr,nullptr,nullptr,napi_default,nullptr},
        {"attachRenderSurface", nullptr, AttachRenderSurface, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"detachRenderSurface", nullptr, DetachRenderSurface, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"getRenderSurfaceStatus", nullptr, RenderSurfaceStatus, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"presentTestPattern", nullptr, PresentTestPattern, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"getFrameDiagnostics", nullptr, GetFrameDiagnostics, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"resetFrameDiagnostics", nullptr, ResetFrameDiagnostics, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"setGuestSafeArea", nullptr, SetGuestSafeArea, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"dispatchTouchEvent", nullptr, DispatchTouchEvent, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"cancelDiagnostics", nullptr, CancelDiagnostics, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"vulkanPreflight", nullptr, VulkanPreflight, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"metalRenderProbe", nullptr, MetalRenderProbe, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"caRendererProbe", nullptr, CaRendererProbe, nullptr, nullptr, nullptr, napi_default, nullptr}
    };
    napi_define_properties(env, exports, sizeof(desc) / sizeof(desc[0]), desc);
    // ArkTS imports HarmonyOS native modules through the default binding.
    // Export the same object there so both native-module conventions work.
    napi_set_named_property(env, exports, "default", exports);
    return exports;
}
}

static napi_module module = {
    .nm_version = 1, .nm_flags = 0, .nm_filename = nullptr,
    .nm_register_func = Init, .nm_modname = "harmonios", .nm_priv = nullptr, .reserved = {0}
};
extern "C" __attribute__((constructor)) void RegisterHarmoniosModule()
{
    napi_module_register(&module);
}
