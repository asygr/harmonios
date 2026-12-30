// Audio Kit — OhAudioBackend, AVAudioSession, AVAudioEngine & Kit lifecycle entrypoints.

#include "audio_kit_internal.h"

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
namespace hm::probe::kits::audio_internal {

PerGuestState<AudioGuestState> gAudioGuest;

} // namespace hm::probe::kits::audio_internal

namespace hm::probe::kits {
namespace {

using namespace hm::probe::kits::audio_internal;

bool HookAudioSessionSetActive(void *, void *, bool active, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return AudioBackend().SetAudioSessionActive(active);
}

bool HookAudioSessionSetActiveOpts(void *, void *, bool active, uint64_t, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return AudioBackend().SetAudioSessionActive(active);
}

bool HookAudioSessionSetCategory1(void *, void *, void *, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

bool HookAudioSessionSetCategory2(void *, void *, void *, uint64_t, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

bool HookAudioSessionSetCategory3(void *, void *, void *, void *, uint64_t, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

bool HookAudioSessionSetCategory4(void *, void *, void *, void *, uint64_t, uint64_t, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

bool HookAudioSessionSetMode(void *, void *, void *, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

bool HookAudioSessionOverridePort(void *, void *, uint64_t, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

bool HookAudioSessionSetDoubleErr(void *, void *, double, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

bool HookAudioSessionSetIntErr(void *, void *, int64_t, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

bool HookAudioSessionSetBoolErr(void *, void *, bool, void **errorOut)
{
    GuestX18Guard guard;
    if (errorOut) *errorOut = nullptr;
    return true;
}

void *HookAudioSessionCategory(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return Utf8ToGuestString(calls, "AVAudioSessionCategoryPlayback");
}

void *HookAudioSessionMode(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return Utf8ToGuestString(calls, "AVAudioSessionModeDefault");
}

float HookAudioSessionVolume(void *, void *)
{
    GuestX18Guard guard;
    return 1.0f;
}

double HookAudioSessionSampleRate(void *, void *)
{
    GuestX18Guard guard;
    return 48000.0;
}

double HookAudioSessionBufferDuration(void *, void *)
{
    GuestX18Guard guard;
    return 0.005;
}

int64_t HookAudioSessionChannels(void *, void *)
{
    GuestX18Guard guard;
    return 2;
}

int64_t HookAudioSessionZeroInt(void *, void *)
{
    GuestX18Guard guard;
    return 0;
}

bool HookAudioSessionFalse(void *, void *)
{
    GuestX18Guard guard;
    return false;
}

void *HookAudioSessionEmptyArray(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return CreateGuestEmptyArray(calls);
}

void HookAudioSessionRequestPerm(void *, void *, void *block)
{
    GuestX18Guard guard;
    const bool granted = hm_vpm_hw_is_mic_permission_granted();
    if (block) {
        using PermBlock = void (*)(void *, bool);
        struct BlockLit { void *isa; int32_t flags; int32_t reserved; void *invoke; };
        auto *lit = reinterpret_cast<BlockLit *>(block);
        if (lit && lit->invoke) {
            reinterpret_cast<PermBlock>(hm_pac_strip_instruction(reinterpret_cast<uint64_t>(lit->invoke)))(block, granted);
        }
    }
}

int64_t HookAudioSessionRecordPermission(void *, void *)
{
    GuestX18Guard guard;
    // AVAudioSessionRecordPermissionGranted = 'grnt' (0x67726e74)
    // AVAudioSessionRecordPermissionDenied  = 'deny' (0x64656e79)
    return hm_vpm_hw_is_mic_permission_granted() ? 0x67726e74LL : 0x64656e79LL;
}

bool HookAudioSessionInputAvailable(void *, void *)
{
    GuestX18Guard guard;
    return hm_vpm_hw_is_mic_permission_granted();
}

int64_t HookAudioSessionInputChannels(void *, void *)
{
    GuestX18Guard guard;
    return hm_vpm_hw_is_mic_permission_granted() ? 1 : 0;
}

bool HookAudioSessionIsKindOfClass(void *, void *, void *cls)
{
    GuestX18Guard guard;
    if (!cls) return false;
    GuestSceneCalls calls;
    void *avCls = calls.getClass("AVAudioSession");
    void *nsCls = calls.getClass("NSObject");
    return cls == avCls || cls == nsCls;
}

void *HookAudioRouteEmptyArray(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return CreateGuestEmptyArray(calls);
}

void *HookAudioStubInit(void *self, void *)
{
    return self;
}

void *HookAudioPortSpeakerString(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return Utf8ToGuestString(calls, "Speaker");
}

bool HookAudioPortFalse(void *, void *)
{
    return false;
}

void *HookAudioPortNil(void *, void *)
{
    return nullptr;
}

void *EnsureStubSpeakerOutputs(GuestSceneCalls &calls)
{
    auto &ag = gAudioGuest.current();
    if (ag.stubAudioSpeakerOutputs) return ag.stubAudioSpeakerOutputs;
    void *cls = calls.getClass("HMStubAudioSessionPort");
    if (!cls) {
        using AllocClsFn = void *(*)(void *, const char *, size_t);
        using AddMethodFn = bool (*)(void *, void *, void *, const char *);
        using RegClsFn = void (*)(void *);
        const auto allocCls = reinterpret_cast<AllocClsFn>(GuestObjcRuntimeSymbol("_objc_allocateClassPair"));
        const auto addMethod = reinterpret_cast<AddMethodFn>(GuestObjcRuntimeSymbol("_class_addMethod"));
        const auto regCls = reinterpret_cast<RegClsFn>(GuestObjcRuntimeSymbol("_objc_registerClassPair"));
        if (!allocCls || !addMethod || !regCls) return CreateGuestEmptyArray(calls);
        void *portSuper = calls.getClass("AVAudioSessionPortDescription");
        if (!portSuper) portSuper = calls.getClass("NSObject");
        cls = allocCls(portSuper, "HMStubAudioSessionPort", 0);
        if (!cls) return CreateGuestEmptyArray(calls);
        addMethod(cls, calls.selector("init"), reinterpret_cast<void *>(&HookAudioStubInit), "@@:");
        addMethod(cls, calls.selector("portType"), reinterpret_cast<void *>(&HookAudioPortSpeakerString), "@@:");
        addMethod(cls, calls.selector("portName"), reinterpret_cast<void *>(&HookAudioPortSpeakerString), "@@:");
        addMethod(cls, calls.selector("UID"), reinterpret_cast<void *>(&HookAudioPortSpeakerString), "@@:");
        addMethod(cls, calls.selector("hasHardwareVoiceCallProcessing"), reinterpret_cast<void *>(&HookAudioPortFalse), "B@:");
        addMethod(cls, calls.selector("channels"), reinterpret_cast<void *>(&HookAudioRouteEmptyArray), "@@:");
        addMethod(cls, calls.selector("dataSources"), reinterpret_cast<void *>(&HookAudioRouteEmptyArray), "@@:");
        addMethod(cls, calls.selector("selectedDataSource"), reinterpret_cast<void *>(&HookAudioPortNil), "@@:");
        addMethod(cls, calls.selector("preferredDataSource"), reinterpret_cast<void *>(&HookAudioPortNil), "@@:");
        regCls(cls);
    }
    void *port = calls.callObject(calls.callObject(cls, "alloc"), "init");
    void *arrCls = calls.getClass("NSArray");
    void *arr = nullptr;
    if (port && arrCls) {
        if (void *imp = calls.lookup(arrCls, "arrayWithObject:")) {
            using ArrFn = void *(*)(void *, void *, void *);
            SyncCurrentGuestX18();
            arr = reinterpret_cast<ArrFn>(imp)(arrCls, calls.selector("arrayWithObject:"), port);
        }
    }
    if (!arr) return CreateGuestEmptyArray(calls);
    calls.callObject(arr, "retain");
    ag.stubAudioSpeakerOutputs = arr;
    return arr;
}

void *HookAudioRouteOutputs(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return EnsureStubSpeakerOutputs(calls);
}

void *EnsureStubAudioRoute(GuestSceneCalls &calls)
{
    auto &ag = gAudioGuest.current();
    if (ag.stubAudioRoute) return ag.stubAudioRoute;
    void *cls = calls.getClass("HMStubAudioSessionRoute");
    if (!cls) {
        using AllocClsFn = void *(*)(void *, const char *, size_t);
        using AddMethodFn = bool (*)(void *, void *, void *, const char *);
        using RegClsFn = void (*)(void *);
        const auto allocCls = reinterpret_cast<AllocClsFn>(GuestObjcRuntimeSymbol("_objc_allocateClassPair"));
        const auto addMethod = reinterpret_cast<AddMethodFn>(GuestObjcRuntimeSymbol("_class_addMethod"));
        const auto regCls = reinterpret_cast<RegClsFn>(GuestObjcRuntimeSymbol("_objc_registerClassPair"));
        if (!allocCls || !addMethod || !regCls) return nullptr;
        void *routeSuper = calls.getClass("AVAudioSessionRouteDescription");
        if (!routeSuper) routeSuper = calls.getClass("NSObject");
        cls = allocCls(routeSuper, "HMStubAudioSessionRoute", 0);
        if (!cls) return nullptr;
        addMethod(cls, calls.selector("init"), reinterpret_cast<void *>(&HookAudioStubInit), "@@:");
        addMethod(cls, calls.selector("inputs"), reinterpret_cast<void *>(&HookAudioRouteEmptyArray), "@@:");
        addMethod(cls, calls.selector("outputs"), reinterpret_cast<void *>(&HookAudioRouteOutputs), "@@:");
        regCls(cls);
    }
    void *obj = calls.callObject(calls.callObject(cls, "alloc"), "init");
    if (obj) calls.callObject(obj, "retain");
    ag.stubAudioRoute = obj;
    return obj;
}

void *HookAudioSessionCurrentRoute(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return EnsureStubAudioRoute(calls);
}

void HookAudioSessionSetDelegate(void *, void *, void *delegate)
{
    GuestX18Guard guard;
    gAudioGuest.current().stubAudioSessionDelegate = delegate;
}

void *HookAudioSessionDelegate(void *, void *)
{
    GuestX18Guard guard;
    return gAudioGuest.current().stubAudioSessionDelegate;
}

uint32_t HookAudioSessionOpaqueSessionID(void *, void *)
{
    return 1u;
}

bool HookAudioSessionTrue(void *, void *)
{
    return true;
}

float HookAudioSessionZeroFloat(void *, void *)
{
    return 0.0f;
}

void *HookAudioSessionSharedInstance(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    auto &ag = gAudioGuest.current();
    if (ag.stubAudioSession) return ag.stubAudioSession;
    EnsureStubAudioRoute(calls);
    void *cls = calls.getClass("HMStubAudioSession");
    if (!cls) {
        using AllocClsFn = void *(*)(void *, const char *, size_t);
        using AddMethodFn = bool (*)(void *, void *, void *, const char *);
        using RegClsFn = void (*)(void *);
        const auto allocCls = reinterpret_cast<AllocClsFn>(GuestObjcRuntimeSymbol("_objc_allocateClassPair"));
        const auto addMethod = reinterpret_cast<AddMethodFn>(GuestObjcRuntimeSymbol("_class_addMethod"));
        const auto regCls = reinterpret_cast<RegClsFn>(GuestObjcRuntimeSymbol("_objc_registerClassPair"));
        if (!allocCls || !addMethod || !regCls) return nullptr;
        void *sessionSuper = calls.getClass("AVAudioSession");
        if (!sessionSuper) sessionSuper = calls.getClass("NSObject");
        cls = allocCls(sessionSuper, "HMStubAudioSession", 0);
        if (!cls) return nullptr;
        addMethod(cls, calls.selector("init"), reinterpret_cast<void *>(&HookAudioStubInit), "@@:");
        addMethod(cls, calls.selector("isKindOfClass:"), reinterpret_cast<void *>(&HookAudioSessionIsKindOfClass), "B@:#");
        addMethod(cls, calls.selector("setActive:error:"), reinterpret_cast<void *>(&HookAudioSessionSetActive), "B@:B^@");
        addMethod(cls, calls.selector("setActive:withOptions:error:"), reinterpret_cast<void *>(&HookAudioSessionSetActiveOpts), "B@:BQ^@");
        addMethod(cls, calls.selector("setCategory:error:"), reinterpret_cast<void *>(&HookAudioSessionSetCategory1), "B@:@^@");
        addMethod(cls, calls.selector("setCategory:withOptions:error:"), reinterpret_cast<void *>(&HookAudioSessionSetCategory2), "B@:@Q^@");
        addMethod(cls, calls.selector("setCategory:mode:options:error:"), reinterpret_cast<void *>(&HookAudioSessionSetCategory3), "B@:@@Q^@");
        addMethod(cls, calls.selector("setCategory:mode:routeSharingPolicy:options:error:"), reinterpret_cast<void *>(&HookAudioSessionSetCategory4), "B@:@@QQ^@");
        addMethod(cls, calls.selector("setMode:error:"), reinterpret_cast<void *>(&HookAudioSessionSetMode), "B@:@^@");
        addMethod(cls, calls.selector("overrideOutputAudioPort:error:"), reinterpret_cast<void *>(&HookAudioSessionOverridePort), "B@:Q^@");
        addMethod(cls, calls.selector("setPreferredSampleRate:error:"), reinterpret_cast<void *>(&HookAudioSessionSetDoubleErr), "B@:d^@");
        addMethod(cls, calls.selector("setPreferredIOBufferDuration:error:"), reinterpret_cast<void *>(&HookAudioSessionSetDoubleErr), "B@:d^@");
        addMethod(cls, calls.selector("setPreferredOutputNumberOfChannels:error:"), reinterpret_cast<void *>(&HookAudioSessionSetIntErr), "B@:q^@");
        addMethod(cls, calls.selector("setPreferredInputNumberOfChannels:error:"), reinterpret_cast<void *>(&HookAudioSessionSetIntErr), "B@:q^@");
        addMethod(cls, calls.selector("setAllowHapticsAndSystemSoundsDuringRecording:error:"), reinterpret_cast<void *>(&HookAudioSessionSetBoolErr), "B@:B^@");
        addMethod(cls, calls.selector("setPrefersNoInterruptionsFromSystemAlerts:error:"), reinterpret_cast<void *>(&HookAudioSessionSetBoolErr), "B@:B^@");
        addMethod(cls, calls.selector("category"), reinterpret_cast<void *>(&HookAudioSessionCategory), "@@:");
        addMethod(cls, calls.selector("mode"), reinterpret_cast<void *>(&HookAudioSessionMode), "@@:");
        addMethod(cls, calls.selector("categoryOptions"), reinterpret_cast<void *>(&HookAudioSessionZeroInt), "Q@:");
        addMethod(cls, calls.selector("routeSharingPolicy"), reinterpret_cast<void *>(&HookAudioSessionZeroInt), "Q@:");
        addMethod(cls, calls.selector("recordPermission"), reinterpret_cast<void *>(&HookAudioSessionRecordPermission), "Q@:");
        addMethod(cls, calls.selector("outputVolume"), reinterpret_cast<void *>(&HookAudioSessionVolume), "f@:");
        addMethod(cls, calls.selector("sampleRate"), reinterpret_cast<void *>(&HookAudioSessionSampleRate), "d@:");
        addMethod(cls, calls.selector("preferredSampleRate"), reinterpret_cast<void *>(&HookAudioSessionSampleRate), "d@:");
        addMethod(cls, calls.selector("IOBufferDuration"), reinterpret_cast<void *>(&HookAudioSessionBufferDuration), "d@:");
        addMethod(cls, calls.selector("preferredIOBufferDuration"), reinterpret_cast<void *>(&HookAudioSessionBufferDuration), "d@:");
        addMethod(cls, calls.selector("outputLatency"), reinterpret_cast<void *>(&HookAudioSessionBufferDuration), "d@:");
        addMethod(cls, calls.selector("inputLatency"), reinterpret_cast<void *>(&HookAudioSessionBufferDuration), "d@:");
        addMethod(cls, calls.selector("outputNumberOfChannels"), reinterpret_cast<void *>(&HookAudioSessionChannels), "q@:");
        addMethod(cls, calls.selector("maximumOutputNumberOfChannels"), reinterpret_cast<void *>(&HookAudioSessionChannels), "q@:");
        addMethod(cls, calls.selector("preferredOutputNumberOfChannels"), reinterpret_cast<void *>(&HookAudioSessionChannels), "q@:");
        addMethod(cls, calls.selector("inputNumberOfChannels"), reinterpret_cast<void *>(&HookAudioSessionInputChannels), "q@:");
        addMethod(cls, calls.selector("maximumInputNumberOfChannels"), reinterpret_cast<void *>(&HookAudioSessionInputChannels), "q@:");
        addMethod(cls, calls.selector("isOtherAudioPlaying"), reinterpret_cast<void *>(&HookAudioSessionFalse), "B@:");
        addMethod(cls, calls.selector("secondaryAudioShouldBeSilencedHint"), reinterpret_cast<void *>(&HookAudioSessionFalse), "B@:");
        addMethod(cls, calls.selector("isInputAvailable"), reinterpret_cast<void *>(&HookAudioSessionInputAvailable), "B@:");
        addMethod(cls, calls.selector("availableCategories"), reinterpret_cast<void *>(&HookAudioSessionEmptyArray), "@@:");
        addMethod(cls, calls.selector("availableModes"), reinterpret_cast<void *>(&HookAudioSessionEmptyArray), "@@:");
        addMethod(cls, calls.selector("availableInputs"), reinterpret_cast<void *>(&HookAudioSessionEmptyArray), "@@:");
        addMethod(cls, calls.selector("currentRoute"), reinterpret_cast<void *>(&HookAudioSessionCurrentRoute), "@@:");
        addMethod(cls, calls.selector("requestRecordPermission:"), reinterpret_cast<void *>(&HookAudioSessionRequestPerm), "v@:@?");
        addMethod(cls, calls.selector("setDelegate:"), reinterpret_cast<void *>(&HookAudioSessionSetDelegate), "v@:@");
        addMethod(cls, calls.selector("delegate"), reinterpret_cast<void *>(&HookAudioSessionDelegate), "@@:");
        addMethod(cls, calls.selector("inputIsAvailable"), reinterpret_cast<void *>(&HookAudioSessionInputAvailable), "B@:");
        addMethod(cls, calls.selector("currentHardwareSampleRate"), reinterpret_cast<void *>(&HookAudioSessionSampleRate), "d@:");
        addMethod(cls, calls.selector("currentHardwareInputNumberOfChannels"), reinterpret_cast<void *>(&HookAudioSessionInputChannels), "q@:");
        addMethod(cls, calls.selector("currentHardwareOutputNumberOfChannels"), reinterpret_cast<void *>(&HookAudioSessionChannels), "q@:");
        addMethod(cls, calls.selector("opaqueSessionID"), reinterpret_cast<void *>(&HookAudioSessionOpaqueSessionID), "I@:");
        addMethod(cls, calls.selector("isActive"), reinterpret_cast<void *>(&HookAudioSessionTrue), "B@:");
        addMethod(cls, calls.selector("isAudioInputAvailable"), reinterpret_cast<void *>(&HookAudioSessionInputAvailable), "B@:");
        addMethod(cls, calls.selector("isInputGainSettable"), reinterpret_cast<void *>(&HookAudioSessionFalse), "B@:");
        addMethod(cls, calls.selector("inputGain"), reinterpret_cast<void *>(&HookAudioSessionZeroFloat), "f@:");
        addMethod(cls, calls.selector("promptStyle"), reinterpret_cast<void *>(&HookAudioSessionZeroInt), "Q@:");
        addMethod(cls, calls.selector("availableOutputs"), reinterpret_cast<void *>(&HookAudioSessionEmptyArray), "@@:");
        addMethod(cls, calls.selector("setAggregatedIOPreference:error:"), reinterpret_cast<void *>(&HookAudioSessionSetIntErr), "B@:Q^@");
        addMethod(cls, calls.selector("sessionCore"), reinterpret_cast<void *>(&HookAudioSessionZeroInt), "@@:");
        addMethod(cls, calls.selector("sessionIDs"), reinterpret_cast<void *>(&HookAudioSessionEmptyArray), "@@:");
        addMethod(cls, calls.selector("setActive:withFlags:error:"), reinterpret_cast<void *>(&HookAudioSessionSetActiveOpts), "B@:BQ^@");
        regCls(cls);
    }
    void *obj = calls.callObject(calls.callObject(cls, "alloc"), "init");
    if (obj) calls.callObject(obj, "retain");
    ag.stubAudioSession = obj;
    return obj;
}



struct AudioEngineBridgeState {
    void *ohRenderer = nullptr;
    void *mainMixer = nullptr;
    void *outputNode = nullptr;
    void *inputNode = nullptr;
    bool running = false;
};

struct AudioNodeBridgeState {
    void *engine = nullptr;
    bool playing = false;
    bool bypass = false;
    float rate = 1.0f;
    float pitch = 0.0f;
    float overlap = 8.0f;
    float globalGain = 0.0f;
    float outputVolume = 1.0f;
};

std::mutex gAudioEngineMutex;
std::unordered_map<void *, AudioEngineBridgeState> gAudioEngines;
std::unordered_map<void *, AudioNodeBridgeState> gAudioNodes;

void *EnsureDefaultAudioFormat(GuestSceneCalls &calls)
{
    auto &ag = gAudioGuest.current();
    if (ag.cachedAudioFormat) return ag.cachedAudioFormat;
    void *cls = calls.getClass("AVAudioFormat");
    if (!cls) return nullptr;
    void *obj = calls.callObject(cls, "alloc");
    if (!obj) return nullptr;
    void *imp = calls.lookup(cls, "initStandardFormatWithSampleRate:channels:");
    if (!imp) return nullptr;
    using Fn = void *(*)(void *, void *, double, uint32_t);
    void *fmt = reinterpret_cast<Fn>(imp)(obj, calls.selector("initStandardFormatWithSampleRate:channels:"), 44100.0, 2);
    if (fmt) {
        calls.callObject(fmt, "retain");
        ag.cachedAudioFormat = fmt;
    }
    return ag.cachedAudioFormat;
}

void *HookAudioEngineInit(void *self, void *)
{
    GuestX18Guard guard;
    if (!self) return nullptr;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioEngines[self] = AudioEngineBridgeState {};
    return self;
}

void HookAudioEngineDealloc(void *self, void *)
{
    GuestX18Guard guard;
    void *ohRenderer = nullptr;
    {
        std::lock_guard<std::mutex> lock(gAudioEngineMutex);
        auto it = gAudioEngines.find(self);
        if (it != gAudioEngines.end()) {
            ohRenderer = it->second.ohRenderer;
            gAudioEngines.erase(it);
        }
    }
    if (ohRenderer && AudioBackend().audioRendererRelease) {
        if (AudioBackend().audioRendererStop) AudioBackend().audioRendererStop(ohRenderer);
        AudioBackend().audioRendererRelease(ohRenderer);
    }
    CallNSObjectDealloc(self);
}

void *GetOrCreateEngineNode(void *engine, void *AudioEngineBridgeState::*member, const char *clsName)
{
    {
        std::lock_guard<std::mutex> lock(gAudioEngineMutex);
        auto &st = gAudioEngines[engine];
        if (st.*member) return st.*member;
    }
    GuestSceneCalls calls;
    void *cls = calls.getClass(clsName);
    if (!cls) return nullptr;
    void *node = calls.callObject(calls.callObject(cls, "alloc"), "init");
    if (!node) return nullptr;
    calls.callObject(node, "retain");
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioEngines[engine].*member = node;
    gAudioNodes[node].engine = engine;
    return node;
}

void *HookAudioEngineMainMixerNode(void *self, void *)
{
    GuestX18Guard guard;
    return GetOrCreateEngineNode(self, &AudioEngineBridgeState::mainMixer, "AVAudioMixerNode");
}

void *HookAudioEngineOutputNode(void *self, void *)
{
    GuestX18Guard guard;
    return GetOrCreateEngineNode(self, &AudioEngineBridgeState::outputNode, "AVAudioOutputNode");
}

void *HookAudioEngineInputNode(void *self, void *)
{
    GuestX18Guard guard;
    return GetOrCreateEngineNode(self, &AudioEngineBridgeState::inputNode, "AVAudioInputNode");
}

void HookAudioEngineAttachNode(void *self, void *, void *node)
{
    GuestX18Guard guard;
    if (!node) return;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[node].engine = self;
}

void HookAudioEngineDetachNode(void *, void *, void *node)
{
    GuestX18Guard guard;
    if (!node) return;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(node);
    if (it != gAudioNodes.end()) it->second.engine = nullptr;
}

void HookAudioEngineConnect(void *, void *, void *, void *, void *) {}
void HookAudioEngineConnectBuses(void *, void *, void *, void *, uint64_t, uint64_t, void *) {}
void HookAudioEngineDisconnect(void *, void *, void *) {}
void HookAudioEngineDisconnectBus(void *, void *, void *, uint64_t) {}

bool HookAudioEngineStart(void *self, void *, void **outError)
{
    GuestX18Guard guard;
    if (outError) *outError = nullptr;
    auto &backend = AudioBackend();
    backend.EnsureLoaded();
    void *renderer = nullptr;
    {
        std::lock_guard<std::mutex> lock(gAudioEngineMutex);
        auto &st = gAudioEngines[self];
        renderer = st.ohRenderer;
        st.running = true;
    }
    if (!renderer && backend.audioBuilderCreate && backend.audioBuilderGenRenderer) {
        void *builder = nullptr;
        if (backend.audioBuilderCreate(&builder, 1 /* AUDIOSTREAM_TYPE_RENDERER */) == 0 && builder) {
            if (backend.audioBuilderSetRate) backend.audioBuilderSetRate(builder, 44100);
            if (backend.audioBuilderSetChannels) backend.audioBuilderSetChannels(builder, 2);
            if (backend.audioBuilderSetFormat) backend.audioBuilderSetFormat(builder, 1 /* S16LE */);
            if (backend.audioBuilderGenRenderer(builder, &renderer) == 0 && renderer) {
                std::lock_guard<std::mutex> lock(gAudioEngineMutex);
                gAudioEngines[self].ohRenderer = renderer;
            }
            if (backend.audioBuilderDestroy) backend.audioBuilderDestroy(builder);
        }
    }
    if (renderer && backend.audioRendererStart) {
        backend.audioRendererStart(renderer);
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "AVAudioEngine startAndReturnError: engine=%{public}p ohRenderer=%{public}p", self, renderer);
    return true;
}

void HookAudioEnginePause(void *self, void *)
{
    GuestX18Guard guard;
    void *renderer = nullptr;
    {
        std::lock_guard<std::mutex> lock(gAudioEngineMutex);
        auto &st = gAudioEngines[self];
        st.running = false;
        renderer = st.ohRenderer;
    }
    if (renderer && AudioBackend().audioRendererPause) AudioBackend().audioRendererPause(renderer);
}

void HookAudioEngineStop(void *self, void *)
{
    GuestX18Guard guard;
    void *renderer = nullptr;
    {
        std::lock_guard<std::mutex> lock(gAudioEngineMutex);
        auto &st = gAudioEngines[self];
        st.running = false;
        renderer = st.ohRenderer;
    }
    if (renderer && AudioBackend().audioRendererStop) AudioBackend().audioRendererStop(renderer);
}

bool HookAudioEngineIsRunning(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioEngines.find(self);
    return it != gAudioEngines.end() && it->second.running;
}

void *HookAudioNodeInit(void *self, void *)
{
    GuestX18Guard guard;
    if (!self) return nullptr;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self] = AudioNodeBridgeState {};
    return self;
}

void *HookAudioNodeInit1(void *self, void *, uint64_t)
{
    return HookAudioNodeInit(self, nullptr);
}

void *HookAudioNodeInit2(void *self, void *, void *, void *)
{
    return HookAudioNodeInit(self, nullptr);
}

void HookAudioNodeDealloc(void *self, void *)
{
    GuestX18Guard guard;
    {
        std::lock_guard<std::mutex> lock(gAudioEngineMutex);
        gAudioNodes.erase(self);
    }
    CallNSObjectDealloc(self);
}

void *HookAudioNodeFormatForBus(void *, void *, uint64_t)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return EnsureDefaultAudioFormat(calls);
}

void *HookAudioNodeEngine(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(self);
    return it != gAudioNodes.end() ? it->second.engine : nullptr;
}

void HookAudioPlayerPlay(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self].playing = true;
}

void HookAudioPlayerStop(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self].playing = false;
}

bool HookAudioPlayerIsPlaying(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(self);
    return it != gAudioNodes.end() && it->second.playing;
}

void HookAudioPlayerSchedule2(void *, void *, void *, void *handler)
{
    GuestX18Guard guard;
    InvokeVoidBlock(handler);
}

void HookAudioPlayerSchedule3(void *, void *, void *, int64_t, void *handler)
{
    GuestX18Guard guard;
    InvokeVoidBlock(handler);
}

void HookAudioPlayerSchedule4(void *, void *, void *, void *, uint64_t, void *handler)
{
    GuestX18Guard guard;
    InvokeVoidBlock(handler);
}

float HookAudioTimePitchRate(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(self);
    return it != gAudioNodes.end() ? it->second.rate : 1.0f;
}

void HookAudioTimePitchSetRate(void *self, void *, float rate)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self].rate = rate;
}

float HookAudioTimePitchPitch(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(self);
    return it != gAudioNodes.end() ? it->second.pitch : 0.0f;
}

void HookAudioTimePitchSetPitch(void *self, void *, float pitch)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self].pitch = pitch;
}

float HookAudioTimePitchOverlap(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(self);
    return it != gAudioNodes.end() ? it->second.overlap : 8.0f;
}

void HookAudioTimePitchSetOverlap(void *self, void *, float overlap)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self].overlap = overlap;
}

bool HookAudioEffectBypass(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(self);
    return it != gAudioNodes.end() && it->second.bypass;
}

void HookAudioEffectSetBypass(void *self, void *, bool bypass)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self].bypass = bypass;
}

float HookAudioEQGlobalGain(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(self);
    return it != gAudioNodes.end() ? it->second.globalGain : 0.0f;
}

void HookAudioEQSetGlobalGain(void *self, void *, float gain)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self].globalGain = gain;
}

void *HookAudioEQBands(void *, void *)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    return CreateGuestEmptyArray(calls);
}

float HookAudioMixerOutputVolume(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    auto it = gAudioNodes.find(self);
    return it != gAudioNodes.end() ? it->second.outputVolume : 1.0f;
}

void HookAudioMixerSetOutputVolume(void *self, void *, float vol)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAudioEngineMutex);
    gAudioNodes[self].outputVolume = vol;
}




} // namespace

void PumpAudioUnits()
{
    const uint64_t base = CurrentSession().g_guestBegin;
    audio_internal::PumpAudioUnitsForGuest(base);
}

void SetAudioOutputPaused(bool paused)
{
    const uint64_t base = CurrentSession().g_guestBegin;
    const size_t unitCount = audio_internal::SetAudioUnitsPaused(base, paused);
    const size_t avCount = audio_internal::SetAvAudioPlayersPaused(base, paused);
    if (unitCount > 0 || avCount > 0) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
            "SetAudioOutputPaused paused=%{public}d units=%{public}zu avPlayers=%{public}zu",
            paused ? 1 : 0, unitCount, avCount);
    }
}

void ResetAudioKit()
{
    audio_internal::gAudioGuest.eraseCurrent();
    const uint64_t base = CurrentSession().g_guestBegin;
    audio_internal::ResetAudioUnitsForGuest(base);
    audio_internal::ResetAvAudioPlayersForGuest(base);
    // Note: gAudioEngines and gAudioNodes are keyed by guest ObjC object pointers
    // which are unique per guest address space; do not clear them globally when
    // another guest may still be active.
}

int InstallAudioKit(GuestSceneCalls &calls)
{
    AudioBackend().EnsureLoaded();
    auto &ag = gAudioGuest.current();
    int installed = 0;
    const bool camDiagFirst = !ag.sessionInstalled;
    if (!ag.sessionInstalled) {
        if (void *cls = calls.getClass("AVAudioSession")) {
            SwizzleClassMethod(calls, cls, "sharedInstance", reinterpret_cast<void *>(HookAudioSessionSharedInstance));
            SwizzleInstanceMethod(calls, cls, "setActive:error:", reinterpret_cast<void *>(HookAudioSessionSetActive));
            SwizzleInstanceMethod(calls, cls, "setActive:withOptions:error:", reinterpret_cast<void *>(HookAudioSessionSetActiveOpts));
            SwizzleInstanceMethod(calls, cls, "setCategory:error:", reinterpret_cast<void *>(HookAudioSessionSetCategory1));
            SwizzleInstanceMethod(calls, cls, "setCategory:withOptions:error:", reinterpret_cast<void *>(HookAudioSessionSetCategory2));
            SwizzleInstanceMethod(calls, cls, "setCategory:mode:options:error:", reinterpret_cast<void *>(HookAudioSessionSetCategory3));
            SwizzleInstanceMethod(calls, cls, "setCategory:mode:routeSharingPolicy:options:error:", reinterpret_cast<void *>(HookAudioSessionSetCategory4));
            SwizzleInstanceMethod(calls, cls, "setMode:error:", reinterpret_cast<void *>(HookAudioSessionSetMode));
            SwizzleInstanceMethod(calls, cls, "overrideOutputAudioPort:error:", reinterpret_cast<void *>(HookAudioSessionOverridePort));
            // MediaPlayer's MPVolumeView reads AVAudioSession.sharedInstance.sessionCore during init;
            // since user apps receive HMStubAudioSession (no AVAudioSessionCore _impl ivar), delegate
            // MPVolumeView init to UIView's initWithFrame: to avoid NULL dereference at cache+0x1f60687c.
            // MPVolumeView can inherit init from UIView. Mutating that Method would
            // skip initWithFrame: on unrelated UIKit subclasses and their Swift models.
            if (void *mvCls = calls.getClass("MPVolumeView")) {
                struct CgRect4 { double x, y, w, h; };
                auto initFn = +[](void *self, void *, CgRect4 frame, int64_t) -> void * {
                    GuestX18Guard guard;
                    GuestSceneCalls c;
                    if (void *uiView = c.getClass("UIView")) {
                        void *sel = c.selector("initWithFrame:");
                        using GetMethodFn = void *(*)(void *, void *);
                        using GetImpFn = void *(*)(void *);
                        const auto getMethod = reinterpret_cast<GetMethodFn>(GuestObjcRuntimeSymbol("_class_getInstanceMethod"));
                        const auto getImp = reinterpret_cast<GetImpFn>(GuestObjcRuntimeSymbol("_method_getImplementation"));
                        if (getMethod && getImp) {
                            if (void *m = getMethod(uiView, sel)) {
                                if (void *imp = getImp(m)) {
                                    using InitFrameFn = void *(*)(void *, void *, CgRect4);
                                    SyncCurrentGuestX18();
                                    return reinterpret_cast<InitFrameFn>(imp)(self, sel, frame);
                                }
                            }
                        }
                    }
                    return self;
                };
                OverrideInstanceMethod(calls, mvCls, "initWithFrame:style:", reinterpret_cast<void *>(initFn));
                OverrideInstanceMethod(calls, mvCls, "initWithFrame:", reinterpret_cast<void *>(+[](void *self, void *, CgRect4 frame) -> void * {
                    GuestX18Guard guard;
                    GuestSceneCalls c;
                    if (void *uiView = c.getClass("UIView")) {
                        void *sel = c.selector("initWithFrame:");
                        using GetMethodFn = void *(*)(void *, void *);
                        using GetImpFn = void *(*)(void *);
                        const auto getMethod = reinterpret_cast<GetMethodFn>(GuestObjcRuntimeSymbol("_class_getInstanceMethod"));
                        const auto getImp = reinterpret_cast<GetImpFn>(GuestObjcRuntimeSymbol("_method_getImplementation"));
                        if (getMethod && getImp) {
                            if (void *m = getMethod(uiView, sel)) {
                                if (void *imp = getImp(m)) {
                                    using InitFrameFn = void *(*)(void *, void *, CgRect4);
                                    SyncCurrentGuestX18();
                                    return reinterpret_cast<InitFrameFn>(imp)(self, sel, frame);
                                }
                            }
                        }
                    }
                    return self;
                }));
                OverrideInstanceMethod(calls, mvCls, "init", reinterpret_cast<void *>(+[](void *self, void *) -> void * {
                    GuestX18Guard guard;
                    GuestSceneCalls c;
                    if (void *uiView = c.getClass("UIView")) {
                        void *sel = c.selector("initWithFrame:");
                        using GetMethodFn = void *(*)(void *, void *);
                        using GetImpFn = void *(*)(void *);
                        const auto getMethod = reinterpret_cast<GetMethodFn>(GuestObjcRuntimeSymbol("_class_getInstanceMethod"));
                        const auto getImp = reinterpret_cast<GetImpFn>(GuestObjcRuntimeSymbol("_method_getImplementation"));
                        if (getMethod && getImp) {
                            if (void *m = getMethod(uiView, sel)) {
                                if (void *imp = getImp(m)) {
                                    using InitFrameFn = void *(*)(void *, void *, CgRect4);
                                    SyncCurrentGuestX18();
                                    return reinterpret_cast<InitFrameFn>(imp)(self, sel, CgRect4{0.0, 0.0, 0.0, 0.0});
                                }
                            }
                        }
                    }
                    return self;
                }));
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio", "MPVolumeView: isolated view initializers");
            }
            ag.sessionInstalled = true;
            ++installed;
        }
    }
    if (!ag.engineInstalled) {
        if (void *engCls = calls.getClass("AVAudioEngine")) {
            SwizzleInstanceMethod(calls, engCls, "init", reinterpret_cast<void *>(HookAudioEngineInit));
            SwizzleInstanceMethod(calls, engCls, "dealloc", reinterpret_cast<void *>(HookAudioEngineDealloc));
            SwizzleInstanceMethod(calls, engCls, "mainMixerNode", reinterpret_cast<void *>(HookAudioEngineMainMixerNode));
            SwizzleInstanceMethod(calls, engCls, "outputNode", reinterpret_cast<void *>(HookAudioEngineOutputNode));
            SwizzleInstanceMethod(calls, engCls, "inputNode", reinterpret_cast<void *>(HookAudioEngineInputNode));
            SwizzleInstanceMethod(calls, engCls, "attachNode:", reinterpret_cast<void *>(HookAudioEngineAttachNode));
            SwizzleInstanceMethod(calls, engCls, "detachNode:", reinterpret_cast<void *>(HookAudioEngineDetachNode));
            SwizzleInstanceMethod(calls, engCls, "connect:to:format:", reinterpret_cast<void *>(HookAudioEngineConnect));
            SwizzleInstanceMethod(calls, engCls, "connect:to:fromBus:toBus:format:", reinterpret_cast<void *>(HookAudioEngineConnectBuses));
            SwizzleInstanceMethod(calls, engCls, "connect:toConnectionPoints:fromBus:format:", reinterpret_cast<void *>(HookAudioEngineConnect));
            SwizzleInstanceMethod(calls, engCls, "disconnectNodeInput:", reinterpret_cast<void *>(HookAudioEngineDisconnect));
            SwizzleInstanceMethod(calls, engCls, "disconnectNodeInput:bus:", reinterpret_cast<void *>(HookAudioEngineDisconnectBus));
            SwizzleInstanceMethod(calls, engCls, "disconnectNodeOutput:", reinterpret_cast<void *>(HookAudioEngineDisconnect));
            SwizzleInstanceMethod(calls, engCls, "disconnectNodeOutput:bus:", reinterpret_cast<void *>(HookAudioEngineDisconnectBus));
            SwizzleInstanceMethod(calls, engCls, "prepare", reinterpret_cast<void *>(HookNoopVoid));
            SwizzleInstanceMethod(calls, engCls, "startAndReturnError:", reinterpret_cast<void *>(HookAudioEngineStart));
            SwizzleInstanceMethod(calls, engCls, "pause", reinterpret_cast<void *>(HookAudioEnginePause));
            SwizzleInstanceMethod(calls, engCls, "stop", reinterpret_cast<void *>(HookAudioEngineStop));
            SwizzleInstanceMethod(calls, engCls, "reset", reinterpret_cast<void *>(HookAudioEngineStop));
            SwizzleInstanceMethod(calls, engCls, "isRunning", reinterpret_cast<void *>(HookAudioEngineIsRunning));
            if (void *nodeCls = calls.getClass("AVAudioNode")) {
                SwizzleInstanceMethod(calls, nodeCls, "init", reinterpret_cast<void *>(HookAudioNodeInit));
                SwizzleInstanceMethod(calls, nodeCls, "dealloc", reinterpret_cast<void *>(HookAudioNodeDealloc));
                SwizzleInstanceMethod(calls, nodeCls, "outputFormatForBus:", reinterpret_cast<void *>(HookAudioNodeFormatForBus));
                SwizzleInstanceMethod(calls, nodeCls, "inputFormatForBus:", reinterpret_cast<void *>(HookAudioNodeFormatForBus));
                SwizzleInstanceMethod(calls, nodeCls, "engine", reinterpret_cast<void *>(HookAudioNodeEngine));
                SwizzleInstanceMethod(calls, nodeCls, "reset", reinterpret_cast<void *>(HookNoopVoid));
            }
            if (void *unitCls = calls.getClass("AVAudioUnit")) {
                SwizzleInstanceMethod(calls, unitCls, "init", reinterpret_cast<void *>(HookAudioNodeInit));
                SwizzleInstanceMethod(calls, unitCls, "dealloc", reinterpret_cast<void *>(HookAudioNodeDealloc));
            }
            if (void *effCls = calls.getClass("AVAudioUnitEffect")) {
                SwizzleInstanceMethod(calls, effCls, "bypass", reinterpret_cast<void *>(HookAudioEffectBypass));
                SwizzleInstanceMethod(calls, effCls, "setBypass:", reinterpret_cast<void *>(HookAudioEffectSetBypass));
            }
            if (void *tpCls = calls.getClass("AVAudioUnitTimePitch")) {
                SwizzleInstanceMethod(calls, tpCls, "init", reinterpret_cast<void *>(HookAudioNodeInit));
                SwizzleInstanceMethod(calls, tpCls, "rate", reinterpret_cast<void *>(HookAudioTimePitchRate));
                SwizzleInstanceMethod(calls, tpCls, "setRate:", reinterpret_cast<void *>(HookAudioTimePitchSetRate));
                SwizzleInstanceMethod(calls, tpCls, "pitch", reinterpret_cast<void *>(HookAudioTimePitchPitch));
                SwizzleInstanceMethod(calls, tpCls, "setPitch:", reinterpret_cast<void *>(HookAudioTimePitchSetPitch));
                SwizzleInstanceMethod(calls, tpCls, "overlap", reinterpret_cast<void *>(HookAudioTimePitchOverlap));
                SwizzleInstanceMethod(calls, tpCls, "setOverlap:", reinterpret_cast<void *>(HookAudioTimePitchSetOverlap));
                SwizzleInstanceMethod(calls, tpCls, "bypass", reinterpret_cast<void *>(HookAudioEffectBypass));
                SwizzleInstanceMethod(calls, tpCls, "setBypass:", reinterpret_cast<void *>(HookAudioEffectSetBypass));
            }
            if (void *eqCls = calls.getClass("AVAudioUnitEQ")) {
                SwizzleInstanceMethod(calls, eqCls, "init", reinterpret_cast<void *>(HookAudioNodeInit));
                SwizzleInstanceMethod(calls, eqCls, "initWithNumberOfBands:", reinterpret_cast<void *>(HookAudioNodeInit1));
                SwizzleInstanceMethod(calls, eqCls, "bands", reinterpret_cast<void *>(HookAudioEQBands));
                SwizzleInstanceMethod(calls, eqCls, "globalGain", reinterpret_cast<void *>(HookAudioEQGlobalGain));
                SwizzleInstanceMethod(calls, eqCls, "setGlobalGain:", reinterpret_cast<void *>(HookAudioEQSetGlobalGain));
                SwizzleInstanceMethod(calls, eqCls, "bypass", reinterpret_cast<void *>(HookAudioEffectBypass));
                SwizzleInstanceMethod(calls, eqCls, "setBypass:", reinterpret_cast<void *>(HookAudioEffectSetBypass));
            }
            if (void *plCls = calls.getClass("AVAudioPlayerNode")) {
                SwizzleInstanceMethod(calls, plCls, "init", reinterpret_cast<void *>(HookAudioNodeInit));
                SwizzleInstanceMethod(calls, plCls, "play", reinterpret_cast<void *>(HookAudioPlayerPlay));
                SwizzleInstanceMethod(calls, plCls, "pause", reinterpret_cast<void *>(HookAudioPlayerStop));
                SwizzleInstanceMethod(calls, plCls, "stop", reinterpret_cast<void *>(HookAudioPlayerStop));
                SwizzleInstanceMethod(calls, plCls, "isPlaying", reinterpret_cast<void *>(HookAudioPlayerIsPlaying));
                SwizzleInstanceMethod(calls, plCls, "scheduleBuffer:completionHandler:", reinterpret_cast<void *>(HookAudioPlayerSchedule2));
                SwizzleInstanceMethod(calls, plCls, "scheduleBuffer:completionCallbackType:completionHandler:", reinterpret_cast<void *>(HookAudioPlayerSchedule3));
                SwizzleInstanceMethod(calls, plCls, "scheduleBuffer:atTime:options:completionHandler:", reinterpret_cast<void *>(HookAudioPlayerSchedule4));
            }
            if (void *srcCls = calls.getClass("AVAudioSourceNode")) {
                SwizzleInstanceMethod(calls, srcCls, "initWithRenderBlock:", reinterpret_cast<void *>(HookAudioNodeInit1));
                SwizzleInstanceMethod(calls, srcCls, "initWithFormat:renderBlock:", reinterpret_cast<void *>(HookAudioNodeInit2));
            }
            if (void *mixCls = calls.getClass("AVAudioMixerNode")) {
                SwizzleInstanceMethod(calls, mixCls, "init", reinterpret_cast<void *>(HookAudioNodeInit));
                SwizzleInstanceMethod(calls, mixCls, "outputVolume", reinterpret_cast<void *>(HookAudioMixerOutputVolume));
                SwizzleInstanceMethod(calls, mixCls, "setOutputVolume:", reinterpret_cast<void *>(HookAudioMixerSetOutputVolume));
            }
            if (void *outCls = calls.getClass("AVAudioOutputNode")) {
                SwizzleInstanceMethod(calls, outCls, "init", reinterpret_cast<void *>(HookAudioNodeInit));
            }
            if (void *inCls = calls.getClass("AVAudioInputNode")) {
                SwizzleInstanceMethod(calls, inCls, "init", reinterpret_cast<void *>(HookAudioNodeInit));
            }
            ag.engineInstalled = true;
            ++installed;
        }
    }
    if (audio_internal::InstallAvAudioPlayerHooks(calls)) {
        ++installed;
    }
    audio_internal::InstallAudioUnitGotHooks();

    // Bind Camera.app's preview layer to the active CAImageQueue slot written
    // by cameracaptured whenever a capture session starts or reconfigures.
    if (camDiagFirst) {
        static void *sLastPreviewLayer = nullptr;
        if (void *sCls = calls.getClass("AVCaptureSession")) {
            static void (*origHandleNotif)(void *, void *, void *, void *) = nullptr;
            static GuestSceneCalls sNotifCalls{};
            sNotifCalls = calls;
            if (void *orig = SwizzleInstanceMethod(calls, sCls, "_handleNotification:payload:", reinterpret_cast<void *>(+[](void *self, void *sel, void *notif, void *payload) {
                using Utf8Fn = const char *(*)(void *, void *);
                const char *ns = nullptr;
                if (notif) {
                    if (auto fn = reinterpret_cast<Utf8Fn>(sNotifCalls.lookup(notif, "UTF8String")))
                        ns = fn(notif, sNotifCalls.selector("UTF8String"));
                }
                if (origHandleNotif) origHandleNotif(self, sel, notif, payload);
                if (ns && (strcmp(ns, "DidStartRunning") == 0 || strcmp(ns, "ConfigurationDidBecomeLive") == 0)) {
                    void *previewLayer = sLastPreviewLayer;
                    if (!previewLayer) {
                        using ArrFn = void *(*)(void *, void *);
                        using CountFn = unsigned long (*)(void *, void *);
                        using ObjAtFn = void *(*)(void *, void *, unsigned long);
                        using LayerFn = void *(*)(void *, void *);
                        if (auto cf = reinterpret_cast<ArrFn>(sNotifCalls.lookup(self, "connections"))) {
                            if (void *conns = cf(self, sNotifCalls.selector("connections"))) {
                                auto cntf = reinterpret_cast<CountFn>(sNotifCalls.lookup(conns, "count"));
                                auto objf = reinterpret_cast<ObjAtFn>(sNotifCalls.lookup(conns, "objectAtIndex:"));
                                if (cntf && objf) {
                                    unsigned long n = cntf(conns, sNotifCalls.selector("count"));
                                    for (unsigned long i = 0; i < n; ++i) {
                                        void *conn = objf(conns, sNotifCalls.selector("objectAtIndex:"), i);
                                        if (!conn) continue;
                                        if (auto lf = reinterpret_cast<LayerFn>(sNotifCalls.lookup(conn, "videoPreviewLayer"))) {
                                            if (void *pl = lf(conn, sNotifCalls.selector("videoPreviewLayer"))) {
                                                previewLayer = pl;
                                                sLastPreviewLayer = pl;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if (!previewLayer) return;
                    unsigned int slot = 0;
                    if (void *nsStrCls = sNotifCalls.getClass("NSString")) {
                        using StrWithUtf8Fn = void *(*)(void *, void *, const char *);
                        using StrFromFileFn = void *(*)(void *, void *, void *, uint64_t, void *);
                        using IntValFn = int64_t (*)(void *, void *);
                        void *path = nullptr;
                        if (auto sfn = reinterpret_cast<StrWithUtf8Fn>(sNotifCalls.lookup(nsStrCls, "stringWithUTF8String:"))) {
                            path = sfn(nsStrCls, sNotifCalls.selector("stringWithUTF8String:"), "/tmp/hm_cam_slot");
                        }
                        if (path) {
                            if (auto ffn = reinterpret_cast<StrFromFileFn>(sNotifCalls.lookup(nsStrCls, "stringWithContentsOfFile:encoding:error:"))) {
                                if (void *txt = ffn(nsStrCls, sNotifCalls.selector("stringWithContentsOfFile:encoding:error:"), path, 4, nullptr)) {
                                    if (auto ifn = reinterpret_cast<IntValFn>(sNotifCalls.lookup(txt, "longLongValue"))) {
                                        slot = static_cast<unsigned int>(ifn(txt, sNotifCalls.selector("longLongValue")));
                                    }
                                }
                            }
                        }
                    }
                    if (slot) {
                        struct HMSize { double w; double h; };
                        using UpdateFn = void (*)(void *, void *, unsigned int, void *, float, HMSize);
                        if (auto ufn = reinterpret_cast<UpdateFn>(sNotifCalls.lookup(previewLayer, "didUpdatePreviewImageQueueSlot:imageQueue:rotationDegrees:size:"))) {
                            ufn(previewLayer, sNotifCalls.selector("didUpdatePreviewImageQueueSlot:imageQueue:rotationDegrees:size:"), slot, nullptr, 90.0f, HMSize{1280.0, 720.0});
                        }
                        using DescFn = void *(*)(void *, void *);
                        using ObjForSlotFn = void *(*)(void *, void *, unsigned int);
                        using SetObjFn = void (*)(void *, void *, void *);
                        using VoidFn = void (*)(void *, void *);
                        using FirstObjFn = void *(*)(void *, void *);
                        void *slotObj = nullptr;
                        if (void *caCtxCls = sNotifCalls.getClass("CAContext")) {
                            if (auto osf = reinterpret_cast<ObjForSlotFn>(sNotifCalls.lookup(caCtxCls, "objectForSlot:"))) {
                                slotObj = osf(caCtxCls, sNotifCalls.selector("objectForSlot:"), slot);
                            }
                        }
                        void *sub0 = nullptr;
                        if (auto lfn = reinterpret_cast<DescFn>(sNotifCalls.lookup(previewLayer, "sublayers"))) {
                            if (void *arr = lfn(previewLayer, sNotifCalls.selector("sublayers"))) {
                                if (auto ff = reinterpret_cast<FirstObjFn>(sNotifCalls.lookup(arr, "firstObject"))) {
                                    sub0 = ff(arr, sNotifCalls.selector("firstObject"));
                                }
                            }
                        }
                        struct HMRect { double x, y, w, h; };
                        using RectFn = HMRect (*)(void *, void *);
                        using SetRectFn = void (*)(void *, void *, HMRect);
                        using StrWithUtf8Fn = void *(*)(void *, void *, const char *);
                        if (sub0 && slotObj) {
                            HMRect curSb{0, 0, 0, 0};
                            if (auto rf = reinterpret_cast<RectFn>(sNotifCalls.lookup(sub0, "bounds"))) {
                                curSb = rf(sub0, sNotifCalls.selector("bounds"));
                            }
                            if (curSb.w < 1.0 || curSb.h < 1.0) {
                                if (auto sbf = reinterpret_cast<SetRectFn>(sNotifCalls.lookup(sub0, "setBounds:"))) {
                                    sbf(sub0, sNotifCalls.selector("setBounds:"), HMRect{0.0, 0.0, 1280.0, 720.0});
                                }
                            }
                            if (void *nsStrCls = sNotifCalls.getClass("NSString")) {
                                if (auto sfn = reinterpret_cast<StrWithUtf8Fn>(sNotifCalls.lookup(nsStrCls, "stringWithUTF8String:"))) {
                                    void *grav = sfn(nsStrCls, sNotifCalls.selector("stringWithUTF8String:"), "resizeAspectFill");
                                    if (auto sg = reinterpret_cast<SetObjFn>(sNotifCalls.lookup(sub0, "setContentsGravity:"))) {
                                        sg(sub0, sNotifCalls.selector("setContentsGravity:"), grav);
                                    }
                                }
                            }
                            if (auto sc = reinterpret_cast<SetObjFn>(sNotifCalls.lookup(sub0, "setContents:"))) {
                                sc(sub0, sNotifCalls.selector("setContents:"), slotObj);
                            }
                            if (void *catCls = sNotifCalls.getClass("CATransaction")) {
                                if (auto fl = reinterpret_cast<VoidFn>(sNotifCalls.lookup(catCls, "flush"))) {
                                    fl(catCls, sNotifCalls.selector("flush"));
                                }
                            }
                        }
                    }
                }
            }))) origHandleNotif = reinterpret_cast<decltype(origHandleNotif)>(orig);
        }
        if (void *plCls = calls.getClass("AVCaptureVideoPreviewLayer")) {
            static void (*origDidBecomeVis)(void *, void *, bool) = nullptr;
            if (void *orig = SwizzleInstanceMethod(calls, plCls, "layerDidBecomeVisible:", reinterpret_cast<void *>(+[](void *self, void *sel, bool vis) {
                if (vis) sLastPreviewLayer = self;
                if (origDidBecomeVis) origDidBecomeVis(self, sel, vis);
            }))) origDidBecomeVis = reinterpret_cast<decltype(origDidBecomeVis)>(orig);
        }
    }
    return installed;
}


} // namespace hm::probe::kits
#endif
