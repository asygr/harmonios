#pragma once

// Internal shared declarations for the split Audio Kit (Session/Engine, AudioUnit, AVAudioPlayer/AudioQueue).
// Do NOT include outside native/platform/execution_probe/kits/audio/audio_kit*.cpp.

#include "audio_kit.h"
#include "cache_image.h"
#include "vpm_hardware_bridge.h"

#include <algorithm>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstddef>
#include <cstring>
#include <dlfcn.h>
#include <fcntl.h>
#include <mutex>
#include <sys/mman.h>
#include <sys/stat.h>
#include <thread>
#include <unistd.h>
#include <unordered_map>
#include <unordered_set>
#include <vector>
#if defined(__OHOS__)
#include <ohaudio/native_audio_session_manager.h>
#elif defined(__ANDROID__)
#include <aaudio/AAudio.h>
#endif

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)

namespace hm::probe::kits::audio_internal {

struct OhAudioBackend {
    std::once_flag initOnce;
    using GetAudioSessionMgrFn = int32_t (*)(void **mgr);
    using ActivateAudioSessionFn = int32_t (*)(void *mgr, const void *strategy);
    using DeactivateAudioSessionFn = int32_t (*)(void *mgr);
    using AudioBuilderCreateFn = int32_t (*)(void **builder, int32_t type);
    using AudioBuilderDestroyFn = int32_t (*)(void *builder);
    using AudioBuilderSetIntFn = int32_t (*)(void *builder, int32_t value);
    using AudioWriteDataCb = int32_t (*)(void *renderer, void *userData, void *audioData, int32_t audioDataSize);
    using AudioBuilderSetWriteCbFn = int32_t (*)(void *builder, AudioWriteDataCb callback, void *userData);
    using AudioBuilderGenRendererFn = int32_t (*)(void *builder, void **renderer);
    using AudioRendererCtrlFn = int32_t (*)(void *renderer);

    GetAudioSessionMgrFn getAudioSessionMgr = nullptr;
    ActivateAudioSessionFn activateAudioSession = nullptr;
    DeactivateAudioSessionFn deactivateAudioSession = nullptr;
    AudioBuilderCreateFn audioBuilderCreate = nullptr;
    AudioBuilderDestroyFn audioBuilderDestroy = nullptr;
    AudioBuilderSetIntFn audioBuilderSetRate = nullptr;
    AudioBuilderSetIntFn audioBuilderSetChannels = nullptr;
    AudioBuilderSetIntFn audioBuilderSetFormat = nullptr;
    AudioBuilderSetIntFn audioBuilderSetRendererInfo = nullptr;
    AudioBuilderSetIntFn audioBuilderSetLatencyMode = nullptr;
    AudioBuilderSetWriteCbFn audioBuilderSetWriteCb = nullptr;
    AudioBuilderGenRendererFn audioBuilderGenRenderer = nullptr;
    AudioRendererCtrlFn audioRendererStart = nullptr;
    AudioRendererCtrlFn audioRendererStop = nullptr;
    AudioRendererCtrlFn audioRendererPause = nullptr;
    AudioRendererCtrlFn audioRendererRelease = nullptr;
    void *audioSessionMgr = nullptr;

    void EnsureLoaded();
    bool SetAudioSessionActive(bool active);
};

OhAudioBackend &AudioBackend();

struct CaAudioComponentDescription {
    uint32_t componentType;
    uint32_t componentSubType;
    uint32_t componentManufacturer;
    uint32_t componentFlags;
    uint32_t componentFlagsMask;
};

struct CaAudioStreamBasicDescription {
    double mSampleRate;
    uint32_t mFormatID;
    uint32_t mFormatFlags;
    uint32_t mBytesPerPacket;
    uint32_t mFramesPerPacket;
    uint32_t mBytesPerFrame;
    uint32_t mChannelsPerFrame;
    uint32_t mBitsPerChannel;
    uint32_t mReserved;
};

struct CaSmpteTime {
    int16_t mSubframes;
    int16_t mSubframeDivisor;
    uint32_t mCounter;
    uint32_t mType;
    uint32_t mFlags;
    int16_t mHours;
    int16_t mMinutes;
    int16_t mSeconds;
    int16_t mFrames;
};

struct CaAudioTimeStamp {
    double mSampleTime;
    uint64_t mHostTime;
    double mRateScalar;
    uint64_t mWordClockTime;
    CaSmpteTime mSMPTETime;
    uint32_t mFlags;
    uint32_t mReserved;
};

struct CaAudioBuffer {
    uint32_t mNumberChannels;
    uint32_t mDataByteSize;
    void *mData;
};

struct CaAudioBufferList {
    uint32_t mNumberBuffers;
    CaAudioBuffer mBuffers[1];
};

using CaRenderCallbackFn = int32_t (*)(
    void *inRefCon, uint32_t *ioActionFlags, const CaAudioTimeStamp *inTimeStamp,
    uint32_t inBusNumber, uint32_t inNumberFrames, CaAudioBufferList *ioData);

struct CaAURenderCallbackStruct {
    CaRenderCallbackFn inputProc;
    void *inputProcRefCon;
};

inline constexpr uint32_t kCaAudioUnitTypeOutput = 0x61756f75U;        // 'auou'
inline constexpr uint32_t kCaAudioFormatLinearPCM = 0x6c70636dU;       // 'lpcm'
inline constexpr uint32_t kCaFormatFlagIsFloat = 1U << 0;
inline constexpr uint32_t kCaFormatFlagIsSignedInt = 1U << 2;
inline constexpr uint32_t kCaFormatFlagIsPacked = 1U << 3;
inline constexpr uint32_t kCaFormatFlagIsNonInterleaved = 1U << 5;
inline constexpr uint32_t kCaUnitMagic = 0x484d4155U;                  // 'HMAU'

using OrigFindNextFn = void *(*)(void *, const CaAudioComponentDescription *);
using OrigInstanceNewFn = int32_t (*)(void *, void **);
using OrigInstanceDisposeFn = int32_t (*)(void *);
using OrigSetPropFn = int32_t (*)(void *, uint32_t, uint32_t, uint32_t, const void *, uint32_t);
using OrigGetPropFn = int32_t (*)(void *, uint32_t, uint32_t, uint32_t, void *, uint32_t *);
using OrigGetPropInfoFn = int32_t (*)(void *, uint32_t, uint32_t, uint32_t, uint32_t *, uint8_t *);
using OrigAddListenerFn = int32_t (*)(void *, uint32_t, void *, void *);
using OrigRemoveListenerFn = int32_t (*)(void *, uint32_t, void *, void *);
using OrigUnitCtrlFn = int32_t (*)(void *);
using OrigUnitResetFn = int32_t (*)(void *, uint32_t, uint32_t);

struct AudioGuestState {
    bool sessionInstalled = false;
    bool engineInstalled = false;
    bool avAudioPlayerInstalled = false;
    bool audioUnitGotPatched = false;
    void *stubAudioSession = nullptr;
    void *stubAudioSessionDelegate = nullptr;
    void *stubAudioRoute = nullptr;
    void *stubAudioSpeakerOutputs = nullptr;
    void *cachedAudioFormat = nullptr;
    OrigFindNextFn origAudioCompFindNext = nullptr;
    OrigInstanceNewFn origAudioCompNew = nullptr;
    OrigInstanceDisposeFn origAudioCompDispose = nullptr;
    OrigSetPropFn origAudioUnitSetProp = nullptr;
    OrigGetPropFn origAudioUnitGetProp = nullptr;
    OrigGetPropInfoFn origAudioUnitGetPropInfo = nullptr;
    OrigAddListenerFn origAudioUnitAddListener = nullptr;
    OrigRemoveListenerFn origAudioUnitRemoveListener = nullptr;
    OrigUnitCtrlFn origAudioUnitInit = nullptr;
    OrigUnitCtrlFn origAudioUnitUninit = nullptr;
    OrigUnitResetFn origAudioUnitReset = nullptr;
    OrigUnitCtrlFn origAudioOutputStart = nullptr;
    OrigUnitCtrlFn origAudioOutputStop = nullptr;
};

extern PerGuestState<AudioGuestState> gAudioGuest;

// ---- audio_kit_unit.cpp ----
void InstallAudioUnitGotHooks();
void PumpAudioUnitsForGuest(uint64_t base);
size_t SetAudioUnitsPaused(uint64_t base, bool paused);
void ResetAudioUnitsForGuest(uint64_t base);

// ---- audio_kit_player.cpp ----
bool InstallAvAudioPlayerHooks(GuestSceneCalls &calls);
size_t SetAvAudioPlayersPaused(uint64_t base, bool paused);
void ResetAvAudioPlayersForGuest(uint64_t base);
void RegisterAudioQueueGotHooks(
    std::unordered_map<uint64_t, void *> &patchMap,
    void *(*dlsymFn)(void *, const char *),
    void *rtldDefault);

} // namespace hm::probe::kits::audio_internal

#endif // defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
