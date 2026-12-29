// Audio Kit — CoreAudio AudioUnit (RemoteIO) -> HarmonyOS OH_AudioRenderer bridge
// and Mach-O GOT patching for AudioUnit / AudioQueue.

#include "audio_kit_internal.h"

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
namespace hm::probe::kits::audio_internal {
namespace {

static void *const kSyntheticRemoteIoComponent = reinterpret_cast<void *>(static_cast<uintptr_t>(0x484d4143ULL));

struct HmAudioUnit {
    uint32_t magic = kCaUnitMagic;
    uint64_t guestBegin = 0;
    CaAudioStreamBasicDescription format {};
    CaRenderCallbackFn renderProc = nullptr;
    void *renderRefCon = nullptr;
    uint32_t maxFramesPerSlice = 4096;
    bool initialized = false;
    bool running = false;
    bool paused = false;
    std::atomic<bool> pumping {false};
    uint64_t sampleTime = 0;
    void *ohRenderer = nullptr;
    int32_t ohRate = 48000;
    int32_t ohChannels = 2;
    int16_t resamplePrev[2] {0, 0};
    double resampleFrac = 0.0;

    std::mutex ringMutex;
    std::condition_variable ioCv;
    std::atomic<bool> ioThreadRunning {false};
    std::atomic<bool> ioThreadStop {false};
    bool ioThreadExited = true;
    std::vector<int16_t> ring;
    size_t ringRead = 0;
    size_t ringWrite = 0;
    size_t ringCount = 0;
    uint64_t pumpedChunks = 0;
    uint64_t writeCallbacks = 0;
    uint64_t underruns = 0;
    size_t lastCallbackSamples = 0;

    HmAudioUnit()
    {
        format.mSampleRate = 44100.0;
        format.mFormatID = kCaAudioFormatLinearPCM;
        format.mFormatFlags = kCaFormatFlagIsSignedInt | kCaFormatFlagIsPacked;
        format.mFramesPerPacket = 1;
        format.mChannelsPerFrame = 2;
        format.mBitsPerChannel = 16;
        format.mBytesPerFrame = 4;
        format.mBytesPerPacket = 4;
        ring.resize(32768 * 2, 0);
    }
};

std::mutex gAudioUnitsMutex;
std::vector<HmAudioUnit *> gAudioUnits;

bool IsHmAudioUnit(void *ptr)
{
    if (!ptr) return false;
    std::lock_guard<std::mutex> lock(gAudioUnitsMutex);
    return std::find(gAudioUnits.begin(), gAudioUnits.end(), static_cast<HmAudioUnit *>(ptr)) != gAudioUnits.end();
}

int32_t OhAudioWriteDataCb(void *, void *userData, void *audioData, int32_t audioDataSize)
{
    auto *unit = static_cast<HmAudioUnit *>(userData);
    if (!unit || !audioData || audioDataSize <= 0) return 0;
    auto *dst = static_cast<int16_t *>(audioData);
    const size_t wantSamples = static_cast<size_t>(audioDataSize) / sizeof(int16_t);
    {
        std::lock_guard<std::mutex> lock(unit->ringMutex);
        ++unit->writeCallbacks;
        unit->lastCallbackSamples = wantSamples;
        const size_t cap = unit->ring.size();
        const size_t avail = std::min(wantSamples, unit->ringCount);
        for (size_t i = 0; i < avail; ++i) {
            dst[i] = unit->ring[unit->ringRead];
            unit->ringRead = (unit->ringRead + 1) % cap;
        }
        unit->ringCount -= avail;
        if (avail < wantSamples) {
            std::memset(dst + avail, 0, (wantSamples - avail) * sizeof(int16_t));
            ++unit->underruns;
        }
    }
    if (unit->ioThreadRunning.load(std::memory_order_acquire)) {
        unit->ioCv.notify_one();
    }
    return 0; // AUDIO_DATA_CALLBACK_RESULT_VALID
}

inline int16_t FloatToS16(float v)
{
    if (!(v == v)) return 0; // NaN guard
    if (v > 1.0f) v = 1.0f;
    else if (v < -1.0f) v = -1.0f;
    return static_cast<int16_t>(v * 32767.0f);
}

void PumpOneAudioUnit(HmAudioUnit *unit, int maxChunks)
{
    if (!unit || !unit->running || !unit->renderProc) return;
    if (unit->pumping.exchange(true, std::memory_order_acquire)) return;
    struct PumpGuard {
        std::atomic<bool> &flag;
        ~PumpGuard() { flag.store(false, std::memory_order_release); }
    } pumpGuard {unit->pumping};
    const uint32_t ch = (unit->format.mChannelsPerFrame == 1) ? 1U : 2U;
    const uint32_t guestRate = unit->format.mSampleRate >= 8000.0 ? static_cast<uint32_t>(unit->format.mSampleRate) : 44100U;
    const uint32_t ohRate = unit->ohRate >= 8000 ? static_cast<uint32_t>(unit->ohRate) : 48000U;
    size_t cbSamples = 0;
    {
        std::lock_guard<std::mutex> lock(unit->ringMutex);
        cbSamples = unit->lastCallbackSamples;
    }
    // Keep ~120ms buffered when driven by the dedicated CoreAudio IOProc guest
    // pthread (or ~140ms on main-thread fallback) at 48 kHz FAST mode (5ms callbacks)
    // so even Boehm GC stop-the-world pauses never underrun the ring buffer.
    const uint64_t targetMs = unit->ioThreadRunning.load(std::memory_order_acquire) ? 120ULL : 140ULL;
    const size_t minMsSamples = static_cast<size_t>((ohRate * targetMs) / 1000ULL) * ch;
    const size_t cbTargetSamples = cbSamples > 0 ? (cbSamples * 2 + 512U * ch) : minMsSamples;
    const size_t targetSamples = std::min<size_t>(
        16384U * ch, std::max<size_t>(minMsSamples, cbTargetSamples));
    // Match iOS RemoteIO ~10.67ms slice (256 frames @ 24kHz, 512 frames @ 44.1/48kHz).
    const uint32_t chunkFrames = (guestRate <= 24000U) ? 256U : 512U;
    const size_t maxOutSamples = static_cast<size_t>(
        (static_cast<uint64_t>(chunkFrames) * ohRate + guestRate - 1) / guestRate + 4) * ch;
    const bool isFloat = (unit->format.mFormatFlags & kCaFormatFlagIsFloat) != 0;
    const bool isNonInterleaved = (unit->format.mFormatFlags & kCaFormatFlagIsNonInterleaved) != 0;
    const uint32_t bits = unit->format.mBitsPerChannel ? unit->format.mBitsPerChannel : 16U;
    const uint32_t sampleBytes = std::max<uint32_t>(2U, bits / 8U);

    static thread_local std::vector<uint8_t> scratchA;
    static thread_local std::vector<uint8_t> scratchB;
    static thread_local std::vector<int16_t> converted;
    static thread_local std::vector<int16_t> resampled;

    for (int iter = 0; iter < maxChunks; ++iter) {
        {
            std::lock_guard<std::mutex> lock(unit->ringMutex);
            if (unit->ringCount >= targetSamples) break;
            if (unit->ring.size() - unit->ringCount < maxOutSamples) break;
        }
        CaAudioBufferList abl {};
        if (isNonInterleaved && ch == 2) {
            const uint32_t planeBytes = chunkFrames * sampleBytes;
            scratchA.assign(planeBytes, 0);
            scratchB.assign(planeBytes, 0);
            abl.mNumberBuffers = 2;
            abl.mBuffers[0] = {1, planeBytes, scratchA.data()};
            abl.mBuffers[1] = {1, planeBytes, scratchB.data()};
        } else {
            const uint32_t bufBytes = chunkFrames * ch * sampleBytes;
            scratchA.assign(bufBytes, 0);
            abl.mNumberBuffers = 1;
            abl.mBuffers[0] = {ch, bufBytes, scratchA.data()};
        }
        uint32_t actionFlags = 0;
        CaAudioTimeStamp ts {};
        ts.mSampleTime = static_cast<double>(unit->sampleTime);
        ts.mRateScalar = 1.0;
        ts.mFlags = 1U; // kAudioTimeStampSampleTimeValid
        const auto proc = reinterpret_cast<CaRenderCallbackFn>(
            hm_pac_strip_instruction(reinterpret_cast<uint64_t>(unit->renderProc)));
        SyncCurrentGuestX18();
        const int32_t status = proc(unit->renderRefCon, &actionFlags, &ts, 0, chunkFrames, &abl);
        unit->sampleTime += chunkFrames;
        if (status != 0) break;

        converted.resize(static_cast<size_t>(chunkFrames) * ch);
        if ((actionFlags & (1U << 4)) != 0) { // kAudioUnitRenderAction_OutputIsSilence
            std::fill(converted.begin(), converted.end(), int16_t(0));
        } else if (isFloat && bits == 32) {
            if (isNonInterleaved && ch == 2 && abl.mNumberBuffers >= 2 && abl.mBuffers[0].mData && abl.mBuffers[1].mData) {
                const auto *l = static_cast<const float *>(abl.mBuffers[0].mData);
                const auto *r = static_cast<const float *>(abl.mBuffers[1].mData);
                for (uint32_t f = 0; f < chunkFrames; ++f) {
                    converted[f * 2] = FloatToS16(l[f]);
                    converted[f * 2 + 1] = FloatToS16(r[f]);
                }
            } else if (abl.mBuffers[0].mData) {
                const auto *src = static_cast<const float *>(abl.mBuffers[0].mData);
                for (size_t i = 0; i < converted.size(); ++i) converted[i] = FloatToS16(src[i]);
            }
        } else if (bits == 16) {
            if (isNonInterleaved && ch == 2 && abl.mNumberBuffers >= 2 && abl.mBuffers[0].mData && abl.mBuffers[1].mData) {
                const auto *l = static_cast<const int16_t *>(abl.mBuffers[0].mData);
                const auto *r = static_cast<const int16_t *>(abl.mBuffers[1].mData);
                for (uint32_t f = 0; f < chunkFrames; ++f) {
                    converted[f * 2] = l[f];
                    converted[f * 2 + 1] = r[f];
                }
            } else if (abl.mBuffers[0].mData) {
                std::memcpy(converted.data(), abl.mBuffers[0].mData, converted.size() * sizeof(int16_t));
            }
        } else if (bits == 32 && !isFloat) {
            // 8.24 fixed-point (kAudioFormatFlagsCanonical) or signed 32-bit PCM
            const int shift = ((unit->format.mFormatFlags >> 7) & 0x3fU) == 24 ? 9 : 16;
            if (isNonInterleaved && ch == 2 && abl.mNumberBuffers >= 2 && abl.mBuffers[0].mData && abl.mBuffers[1].mData) {
                const auto *l = static_cast<const int32_t *>(abl.mBuffers[0].mData);
                const auto *r = static_cast<const int32_t *>(abl.mBuffers[1].mData);
                for (uint32_t f = 0; f < chunkFrames; ++f) {
                    converted[f * 2] = static_cast<int16_t>(std::clamp<int32_t>(l[f] >> shift, -32768, 32767));
                    converted[f * 2 + 1] = static_cast<int16_t>(std::clamp<int32_t>(r[f] >> shift, -32768, 32767));
                }
            } else if (abl.mBuffers[0].mData) {
                const auto *src = static_cast<const int32_t *>(abl.mBuffers[0].mData);
                for (size_t i = 0; i < converted.size(); ++i) {
                    converted[i] = static_cast<int16_t>(std::clamp<int32_t>(src[i] >> shift, -32768, 32767));
                }
            }
        } else {
            std::fill(converted.begin(), converted.end(), int16_t(0));
        }

        const std::vector<int16_t> *outBuf = &converted;
        if (guestRate != ohRate) {
            resampled.clear();
            const double step = static_cast<double>(guestRate) / static_cast<double>(ohRate);
            double pos = unit->resampleFrac;
            const double limit = static_cast<double>(chunkFrames);
            while (pos < limit) {
                const int64_t idx = static_cast<int64_t>(std::floor(pos));
                const double frac = pos - static_cast<double>(idx);
                for (uint32_t c = 0; c < ch; ++c) {
                    const int16_t s0 = (idx < 0)
                        ? unit->resamplePrev[c]
                        : converted[static_cast<size_t>(idx) * ch + c];
                    const int64_t idx1 = std::min<int64_t>(idx + 1, static_cast<int64_t>(chunkFrames) - 1);
                    const int16_t s1 = converted[static_cast<size_t>(idx1) * ch + c];
                    const double v = static_cast<double>(s0) * (1.0 - frac) + static_cast<double>(s1) * frac;
                    resampled.push_back(static_cast<int16_t>(std::clamp(std::lround(v), -32768L, 32767L)));
                }
                pos += step;
            }
            for (uint32_t c = 0; c < ch; ++c) {
                unit->resamplePrev[c] = converted[static_cast<size_t>(chunkFrames - 1) * ch + c];
            }
            unit->resampleFrac = pos - limit;
            outBuf = &resampled;
        }

        {
            std::lock_guard<std::mutex> lock(unit->ringMutex);
            const size_t cap = unit->ring.size();
            const size_t space = cap - unit->ringCount;
            const size_t pushN = std::min(space, outBuf->size());
            for (size_t i = 0; i < pushN; ++i) {
                unit->ring[unit->ringWrite] = (*outBuf)[i];
                unit->ringWrite = (unit->ringWrite + 1) % cap;
            }
            unit->ringCount += pushN;
            ++unit->pumpedChunks;
            if (unit->pumpedChunks == 1 || unit->pumpedChunks == 10 ||
                unit->pumpedChunks == 50 || unit->pumpedChunks == 200 ||
                (unit->pumpedChunks % 500 == 0)) {
                int16_t peak = 0;
                for (int16_t s : converted) {
                    int16_t a = s == INT16_MIN ? INT16_MAX : (s < 0 ? static_cast<int16_t>(-s) : s);
                    if (a > peak) peak = a;
                }
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
                    "AudioUnit pump chunks=%{public}llu writeCbs=%{public}llu underruns=%{public}llu cbSamples=%{public}zu peak=%{public}d",
                    (unsigned long long)unit->pumpedChunks, (unsigned long long)unit->writeCallbacks,
                    (unsigned long long)unit->underruns, unit->lastCallbackSamples, (int)peak);
            }
        }
    }
}

void *AudioUnitIoThreadMain(void *arg)
{
    GuestX18Guard guard;
    auto *unit = static_cast<HmAudioUnit *>(arg);
    if (!unit) return nullptr;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
        "AudioUnit IOProc guest pthread started unit=%{public}p", unit);
    while (unit->running && !unit->ioThreadStop.load(std::memory_order_acquire) &&
           !CurrentSession().stopRequested.load(std::memory_order_acquire)) {
        if (unit->paused) {
            std::unique_lock<std::mutex> lock(unit->ringMutex);
            unit->ioCv.wait_for(lock, std::chrono::milliseconds(50), [&]() {
                return !unit->paused || !unit->running ||
                       unit->ioThreadStop.load(std::memory_order_acquire);
            });
            continue;
        }
        const uint32_t ch = (unit->format.mChannelsPerFrame == 1) ? 1U : 2U;
        const uint32_t ohRate = unit->ohRate >= 8000 ? static_cast<uint32_t>(unit->ohRate) : 48000U;
        const size_t targetSamples = static_cast<size_t>((ohRate * 120ULL) / 1000ULL) * ch;
        bool needChunk = false;
        {
            std::unique_lock<std::mutex> lock(unit->ringMutex);
            unit->ioCv.wait_for(lock, std::chrono::milliseconds(10), [&]() {
                return !unit->running || unit->paused ||
                       unit->ioThreadStop.load(std::memory_order_acquire) ||
                       unit->ringCount < targetSamples;
            });
            needChunk = unit->running && !unit->paused &&
                        !unit->ioThreadStop.load(std::memory_order_acquire) &&
                        unit->ringCount < targetSamples;
        }
        if (needChunk) {
            // Pull exactly ONE ~10.67ms chunk per iteration so async guest mixer
            // threads (e.g. FMOD OutputCoreAudio) never have readPos overtake writePos.
            PumpOneAudioUnit(unit, 1);
            bool stillLow = false;
            {
                std::lock_guard<std::mutex> lock(unit->ringMutex);
                stillLow = unit->ringCount < targetSamples;
            }
            if (stillLow) {
                std::this_thread::sleep_for(std::chrono::milliseconds(4));
            }
        }
    }
    {
        std::lock_guard<std::mutex> lock(unit->ringMutex);
        unit->ioThreadRunning.store(false, std::memory_order_release);
        unit->ioThreadExited = true;
    }
    unit->ioCv.notify_all();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
        "AudioUnit IOProc guest pthread exited unit=%{public}p", unit);
    return nullptr;
}

void StopOhRendererForUnit(HmAudioUnit *unit)
{
    if (!unit) return;
    unit->running = false;
    unit->ioThreadStop.store(true, std::memory_order_release);
    unit->ioCv.notify_all();
    auto &b = AudioBackend();
    if (unit->ohRenderer) {
        if (b.audioRendererStop) b.audioRendererStop(unit->ohRenderer);
        if (b.audioRendererRelease) b.audioRendererRelease(unit->ohRenderer);
        unit->ohRenderer = nullptr;
    }
    {
        std::unique_lock<std::mutex> lock(unit->ringMutex);
        unit->ioCv.wait_for(lock, std::chrono::milliseconds(200), [&]() {
            return unit->ioThreadExited;
        });
        unit->ringRead = unit->ringWrite = unit->ringCount = 0;
    }
}

void *HookAudioComponentFindNext(void *inComponent, const CaAudioComponentDescription *inDesc)
{
    GuestX18Guard guard;
    if (!inComponent && inDesc && inDesc->componentType == kCaAudioUnitTypeOutput) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
            "AudioComponentFindNext matched output type=0x%{public}x sub=0x%{public}x",
            inDesc->componentType, inDesc->componentSubType);
        return kSyntheticRemoteIoComponent;
    }
    if (inComponent == kSyntheticRemoteIoComponent) return nullptr;
    if (auto orig = gAudioGuest.current().origAudioCompFindNext) {
        SyncCurrentGuestX18();
        return orig(inComponent, inDesc);
    }
    return nullptr;
}

int32_t HookAudioComponentInstanceNew(void *inComponent, void **outInstance)
{
    GuestX18Guard guard;
    if (inComponent == kSyntheticRemoteIoComponent) {
        if (!outInstance) return -50; // paramErr
        auto *unit = new HmAudioUnit();
        unit->guestBegin = CurrentSession().g_guestBegin;
        {
            std::lock_guard<std::mutex> lock(gAudioUnitsMutex);
            gAudioUnits.push_back(unit);
        }
        *outInstance = unit;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
            "AudioComponentInstanceNew created HmAudioUnit=%{public}p", unit);
        return 0;
    }
    if (auto orig = gAudioGuest.current().origAudioCompNew) {
        SyncCurrentGuestX18();
        return orig(inComponent, outInstance);
    }
    return -3000;
}

int32_t HookAudioComponentInstanceDispose(void *inInstance)
{
    GuestX18Guard guard;
    if (IsHmAudioUnit(inInstance)) {
        auto *unit = static_cast<HmAudioUnit *>(inInstance);
        StopOhRendererForUnit(unit);
        {
            std::lock_guard<std::mutex> lock(gAudioUnitsMutex);
            gAudioUnits.erase(std::remove(gAudioUnits.begin(), gAudioUnits.end(), unit), gAudioUnits.end());
        }
        delete unit;
        return 0;
    }
    if (auto orig = gAudioGuest.current().origAudioCompDispose) {
        SyncCurrentGuestX18();
        return orig(inInstance);
    }
    return 0;
}

int32_t HookAudioUnitSetProperty(void *inUnit, uint32_t inID, uint32_t inScope,
    uint32_t inElement, const void *inData, uint32_t inDataSize)
{
    GuestX18Guard guard;
    if (!IsHmAudioUnit(inUnit)) {
        if (auto orig = gAudioGuest.current().origAudioUnitSetProp) {
            SyncCurrentGuestX18();
            return orig(inUnit, inID, inScope, inElement, inData, inDataSize);
        }
        return 0;
    }
    auto *unit = static_cast<HmAudioUnit *>(inUnit);
    if (inID == 8 /* kAudioUnitProperty_StreamFormat */ && inData && inDataSize >= sizeof(CaAudioStreamBasicDescription)) {
        // Playback format is set on kAudioUnitScope_Input (1) bus 0 (or Output scope 2 bus 0).
        if (inElement == 0) {
            std::memcpy(&unit->format, inData, sizeof(CaAudioStreamBasicDescription));
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
                "AudioUnitSetProperty StreamFormat scope=%{public}u rate=%.0f ch=%{public}u bits=%{public}u flags=0x%{public}x",
                inScope, unit->format.mSampleRate, unit->format.mChannelsPerFrame,
                unit->format.mBitsPerChannel, unit->format.mFormatFlags);
        }
        return 0;
    }
    if (inID == 23 /* kAudioUnitProperty_SetRenderCallback */ && inData && inDataSize >= sizeof(CaAURenderCallbackStruct)) {
        const auto *cb = static_cast<const CaAURenderCallbackStruct *>(inData);
        unit->renderProc = cb->inputProc;
        unit->renderRefCon = cb->inputProcRefCon;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
            "AudioUnitSetProperty SetRenderCallback proc=%{public}p refCon=%{public}p",
            reinterpret_cast<void *>(unit->renderProc), unit->renderRefCon);
        return 0;
    }
    if (inID == 2 /* kAudioUnitProperty_SampleRate */ && inData && inDataSize >= sizeof(double)) {
        double sr = 44100.0;
        std::memcpy(&sr, inData, sizeof(double));
        if (sr >= 8000.0) unit->format.mSampleRate = sr;
        return 0;
    }
    if (inID == 14 /* kAudioUnitProperty_MaximumFramesPerSlice */ && inData && inDataSize >= sizeof(uint32_t)) {
        std::memcpy(&unit->maxFramesPerSlice, inData, sizeof(uint32_t));
        return 0;
    }
    return 0;
}

int32_t HookAudioUnitGetProperty(void *inUnit, uint32_t inID, uint32_t inScope,
    uint32_t inElement, void *outData, uint32_t *ioDataSize)
{
    GuestX18Guard guard;
    if (!IsHmAudioUnit(inUnit)) {
        if (auto orig = gAudioGuest.current().origAudioUnitGetProp) {
            SyncCurrentGuestX18();
            return orig(inUnit, inID, inScope, inElement, outData, ioDataSize);
        }
        return 0;
    }
    auto *unit = static_cast<HmAudioUnit *>(inUnit);
    if (!outData || !ioDataSize) return -50;
    if (inID == 8 /* kAudioUnitProperty_StreamFormat */) {
        if (*ioDataSize < sizeof(CaAudioStreamBasicDescription)) return -50;
        std::memcpy(outData, &unit->format, sizeof(CaAudioStreamBasicDescription));
        *ioDataSize = sizeof(CaAudioStreamBasicDescription);
        return 0;
    }
    if (inID == 2 /* kAudioUnitProperty_SampleRate */) {
        if (*ioDataSize < sizeof(double)) return -50;
        std::memcpy(outData, &unit->format.mSampleRate, sizeof(double));
        *ioDataSize = sizeof(double);
        return 0;
    }
    if (inID == 14 /* kAudioUnitProperty_MaximumFramesPerSlice */) {
        if (*ioDataSize < sizeof(uint32_t)) return -50;
        std::memcpy(outData, &unit->maxFramesPerSlice, sizeof(uint32_t));
        *ioDataSize = sizeof(uint32_t);
        return 0;
    }
    if (inID == 2001 /* kAudioOutputUnitProperty_IsRunning */) {
        if (*ioDataSize < sizeof(uint32_t)) return -50;
        uint32_t val = unit->running ? 1U : 0U;
        std::memcpy(outData, &val, sizeof(uint32_t));
        *ioDataSize = sizeof(uint32_t);
        return 0;
    }
    return 0;
}

int32_t HookAudioUnitGetPropertyInfo(void *inUnit, uint32_t inID, uint32_t inScope,
    uint32_t inElement, uint32_t *outDataSize, uint8_t *outWritable)
{
    GuestX18Guard guard;
    if (!IsHmAudioUnit(inUnit)) {
        if (auto orig = gAudioGuest.current().origAudioUnitGetPropInfo) {
            SyncCurrentGuestX18();
            return orig(inUnit, inID, inScope, inElement, outDataSize, outWritable);
        }
        return 0;
    }
    if (outWritable) *outWritable = 1;
    if (outDataSize) {
        if (inID == 8) *outDataSize = sizeof(CaAudioStreamBasicDescription);
        else if (inID == 2) *outDataSize = sizeof(double);
        else if (inID == 23) *outDataSize = sizeof(CaAURenderCallbackStruct);
        else *outDataSize = sizeof(uint32_t);
    }
    return 0;
}

int32_t HookAudioUnitAddPropertyListener(void *inUnit, uint32_t inID, void *inProc, void *inUserData)
{
    GuestX18Guard guard;
    if (IsHmAudioUnit(inUnit)) return 0;
    if (auto orig = gAudioGuest.current().origAudioUnitAddListener) {
        SyncCurrentGuestX18();
        return orig(inUnit, inID, inProc, inUserData);
    }
    return 0;
}

int32_t HookAudioUnitRemovePropertyListener(void *inUnit, uint32_t inID, void *inProc, void *inUserData)
{
    GuestX18Guard guard;
    if (IsHmAudioUnit(inUnit)) return 0;
    if (auto orig = gAudioGuest.current().origAudioUnitRemoveListener) {
        SyncCurrentGuestX18();
        return orig(inUnit, inID, inProc, inUserData);
    }
    return 0;
}

int32_t HookAudioUnitInitialize(void *inUnit)
{
    GuestX18Guard guard;
    if (IsHmAudioUnit(inUnit)) {
        static_cast<HmAudioUnit *>(inUnit)->initialized = true;
        return 0;
    }
    if (auto orig = gAudioGuest.current().origAudioUnitInit) {
        SyncCurrentGuestX18();
        return orig(inUnit);
    }
    return 0;
}

int32_t HookAudioUnitUninitialize(void *inUnit)
{
    GuestX18Guard guard;
    if (IsHmAudioUnit(inUnit)) {
        auto *unit = static_cast<HmAudioUnit *>(inUnit);
        StopOhRendererForUnit(unit);
        unit->initialized = false;
        return 0;
    }
    if (auto orig = gAudioGuest.current().origAudioUnitUninit) {
        SyncCurrentGuestX18();
        return orig(inUnit);
    }
    return 0;
}

int32_t HookAudioUnitReset(void *inUnit, uint32_t inScope, uint32_t inElement)
{
    GuestX18Guard guard;
    if (IsHmAudioUnit(inUnit)) {
        auto *unit = static_cast<HmAudioUnit *>(inUnit);
        std::lock_guard<std::mutex> lock(unit->ringMutex);
        unit->ringRead = unit->ringWrite = unit->ringCount = 0;
        return 0;
    }
    if (auto orig = gAudioGuest.current().origAudioUnitReset) {
        SyncCurrentGuestX18();
        return orig(inUnit, inScope, inElement);
    }
    return 0;
}

int32_t HookAudioOutputUnitStart(void *inUnit)
{
    GuestX18Guard guard;
    if (!IsHmAudioUnit(inUnit)) {
        if (auto orig = gAudioGuest.current().origAudioOutputStart) {
            SyncCurrentGuestX18();
            return orig(inUnit);
        }
        return 0;
    }
    auto *unit = static_cast<HmAudioUnit *>(inUnit);
    if (unit->running && unit->ohRenderer) return 0;
    auto &b = AudioBackend();
    b.EnsureLoaded();
    const int32_t guestRate = unit->format.mSampleRate >= 8000.0
        ? static_cast<int32_t>(unit->format.mSampleRate) : 44100;
    // Always open OH_AudioRenderer at 48 kHz so HarmonyOS grants
    // AUDIOSTREAM_LATENCY_MODE_FAST (~10ms callbacks instead of 93ms NORMAL mode).
    const int32_t ohRate = 48000;
    const int32_t ch = (unit->format.mChannelsPerFrame == 1) ? 1 : 2;
    unit->ohRate = ohRate;
    unit->ohChannels = ch;
    unit->resamplePrev[0] = 0;
    unit->resamplePrev[1] = 0;
    unit->resampleFrac = 0.0;
    {
        std::lock_guard<std::mutex> lock(unit->ringMutex);
        unit->ring.assign(32768U * static_cast<size_t>(ch), 0);
        unit->ringRead = unit->ringWrite = unit->ringCount = 0;
        unit->lastCallbackSamples = 0;
    }
    unit->running = true;
    unit->ioThreadStop.store(false, std::memory_order_release);

    // Spawn a dedicated Darwin guest pthread as the CoreAudio RemoteIO IOProc
    // thread so AudioUnit render callbacks run steadily every ~10.67ms even when
    // the guest main thread is busy loading scenes or running GC.
    bool spawnedIoThread = false;
    if (unit->ioThreadExited) {
        using DlsymFn = void *(*)(void *, const char *);
        using PthreadCreateFn = int (*)(void **, const void *, void *(*)(void *), void *);
        using PthreadDetachFn = int (*)(void *);
        if (const auto dlsymFn = reinterpret_cast<DlsymFn>(GuestObjcRuntimeSymbol("_dlsym"))) {
            void *const rtldDefault = reinterpret_cast<void *>(static_cast<intptr_t>(-2));
            const auto ptCreate = reinterpret_cast<PthreadCreateFn>(
                hm_pac_strip_instruction(reinterpret_cast<uint64_t>(dlsymFn(rtldDefault, "pthread_create"))));
            const auto ptDetach = reinterpret_cast<PthreadDetachFn>(
                hm_pac_strip_instruction(reinterpret_cast<uint64_t>(dlsymFn(rtldDefault, "pthread_detach"))));
            if (ptCreate) {
                {
                    std::lock_guard<std::mutex> lock(unit->ringMutex);
                    unit->ioThreadExited = false;
                    unit->ioThreadRunning.store(true, std::memory_order_release);
                }
                void *guestTid = nullptr;
                SyncCurrentGuestX18();
                if (ptCreate(&guestTid, nullptr, &AudioUnitIoThreadMain, unit) == 0) {
                    spawnedIoThread = true;
                    if (ptDetach && guestTid) {
                        SyncCurrentGuestX18();
                        ptDetach(guestTid);
                    }
                } else {
                    std::lock_guard<std::mutex> lock(unit->ringMutex);
                    unit->ioThreadRunning.store(false, std::memory_order_release);
                    unit->ioThreadExited = true;
                }
            }
        }
    }
    if (!spawnedIoThread) {
        // Main-thread fallback: prefill 1 chunk only (never burst-spin).
        PumpOneAudioUnit(unit, 1);
    }

    int32_t genRes = -1, startRes = -1;
    if (b.audioBuilderCreate && b.audioBuilderGenRenderer && b.audioRendererStart && b.audioBuilderSetWriteCb) {
        void *builder = nullptr;
        if (b.audioBuilderCreate(&builder, 1 /* AUDIOSTREAM_TYPE_RENDERER */) == 0 && builder) {
            if (b.audioBuilderSetRate) b.audioBuilderSetRate(builder, ohRate);
            if (b.audioBuilderSetChannels) b.audioBuilderSetChannels(builder, ch);
            if (b.audioBuilderSetFormat) b.audioBuilderSetFormat(builder, 1 /* AUDIOSTREAM_SAMPLE_S16LE */);
            if (b.audioBuilderSetRendererInfo) b.audioBuilderSetRendererInfo(builder, 11 /* AUDIOSTREAM_USAGE_GAME */);
            if (b.audioBuilderSetLatencyMode) b.audioBuilderSetLatencyMode(builder, 1 /* AUDIOSTREAM_LATENCY_MODE_FAST */);
            b.audioBuilderSetWriteCb(builder, OhAudioWriteDataCb, unit);
            void *renderer = nullptr;
            genRes = b.audioBuilderGenRenderer(builder, &renderer);
            if (b.audioBuilderDestroy) b.audioBuilderDestroy(builder);
            if (genRes == 0 && renderer) {
                unit->ohRenderer = renderer;
                startRes = b.audioRendererStart(renderer);
            }
        }
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
        "AudioOutputUnitStart unit=%{public}p guestRate=%{public}d ohRate=%{public}d ch=%{public}d bits=%{public}u flags=0x%{public}x gen=%{public}d start=%{public}d",
        unit, guestRate, ohRate, ch, unit->format.mBitsPerChannel, unit->format.mFormatFlags, genRes, startRes);
    return 0;
}

int32_t HookAudioOutputUnitStop(void *inUnit)
{
    GuestX18Guard guard;
    if (!IsHmAudioUnit(inUnit)) {
        if (auto orig = gAudioGuest.current().origAudioOutputStop) {
            SyncCurrentGuestX18();
            return orig(inUnit);
        }
        return 0;
    }
    auto *unit = static_cast<HmAudioUnit *>(inUnit);
    StopOhRendererForUnit(unit);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
        "AudioOutputUnitStop unit=%{public}p chunks=%{public}llu writeCbs=%{public}llu underruns=%{public}llu",
        unit, (unsigned long long)unit->pumpedChunks, (unsigned long long)unit->writeCallbacks,
        (unsigned long long)unit->underruns);
    return 0;
}

struct AudioMachHeader64 {
    uint32_t magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds, flags, reserved;
};
struct AudioLoadCommand {
    uint32_t cmd, cmdsize;
};
struct AudioSegmentCommand64 {
    uint32_t cmd, cmdsize;
    char segname[16];
    uint64_t vmaddr, vmsize, fileoff, filesize;
    uint32_t maxprot, initprot, nsects, flags;
};
struct AudioSection64 {
    char sectname[16];
    char segname[16];
    uint64_t addr, size;
    uint32_t offset, align, reloff, nreloc, flags, r1, r2, r3;
};

int PatchAudioGotInImage(const AudioMachHeader64 *hdr, intptr_t slide,
                         const std::unordered_map<uint64_t, void *> &patchMap)
{
    if (!hdr || hdr->magic != 0xfeedfacfU || patchMap.empty()) return 0;
    int patched = 0;
    const size_t pageSize = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    const uint8_t *cursor = reinterpret_cast<const uint8_t *>(hdr) + sizeof(AudioMachHeader64);
    for (uint32_t i = 0; i < hdr->ncmds; ++i) {
        const auto *lc = reinterpret_cast<const AudioLoadCommand *>(cursor);
        if (lc->cmd == 0x19 /* LC_SEGMENT_64 */) {
            const auto *seg = reinterpret_cast<const AudioSegmentCommand64 *>(cursor);
            if (std::strncmp(seg->segname, "__DATA", 6) == 0 ||
                std::strncmp(seg->segname, "__AUTH", 6) == 0) {
                const auto *sects = reinterpret_cast<const AudioSection64 *>(cursor + sizeof(AudioSegmentCommand64));
                for (uint32_t s = 0; s < seg->nsects; ++s) {
                    const auto &sec = sects[s];
                    if (std::strncmp(sec.sectname, "__got", 5) != 0 &&
                        std::strncmp(sec.sectname, "__la_symbol_ptr", 15) != 0 &&
                        std::strncmp(sec.sectname, "__auth_got", 10) != 0) {
                        continue;
                    }
                    auto *slots = reinterpret_cast<uint64_t *>(static_cast<uintptr_t>(sec.addr) + slide);
                    const size_t count = sec.size / sizeof(uint64_t);
                    for (size_t k = 0; k < count; ++k) {
                        const uint64_t stripped = hm_pac_strip_instruction(slots[k]);
                        auto it = patchMap.find(stripped);
                        if (it == patchMap.end()) continue;
                        const uintptr_t pageAddr = reinterpret_cast<uintptr_t>(&slots[k]) & ~(pageSize - 1);
                        mprotect(reinterpret_cast<void *>(pageAddr), pageSize, PROT_READ | PROT_WRITE);
                        slots[k] = reinterpret_cast<uint64_t>(it->second);
                        ++patched;
                    }
                }
            }
        }
        cursor += lc->cmdsize;
    }
    return patched;
}


} // namespace

void InstallAudioUnitGotHooks()
{
    auto &ag = gAudioGuest.current();
    if (ag.audioUnitGotPatched) return;
    using DlsymFn = void *(*)(void *, const char *);
    using ImageCountFn = uint32_t (*)();
    using ImageHeaderFn = const AudioMachHeader64 *(*)(uint32_t);
    using ImageSlideFn = intptr_t (*)(uint32_t);
    using ImageNameFn = const char *(*)(uint32_t);

    const auto dlsymFn = reinterpret_cast<DlsymFn>(GuestObjcRuntimeSymbol("_dlsym"));
    if (!dlsymFn) return;
    void *const rtldDefault = reinterpret_cast<void *>(static_cast<intptr_t>(-2));
    const auto imgCountFn = reinterpret_cast<ImageCountFn>(
        hm_pac_strip_instruction(reinterpret_cast<uint64_t>(dlsymFn(rtldDefault, "_dyld_image_count"))));
    const auto imgHdrFn = reinterpret_cast<ImageHeaderFn>(
        hm_pac_strip_instruction(reinterpret_cast<uint64_t>(dlsymFn(rtldDefault, "_dyld_get_image_header"))));
    const auto imgSlideFn = reinterpret_cast<ImageSlideFn>(
        hm_pac_strip_instruction(reinterpret_cast<uint64_t>(dlsymFn(rtldDefault, "_dyld_get_image_vmaddr_slide"))));
    const auto imgNameFn = reinterpret_cast<ImageNameFn>(
        hm_pac_strip_instruction(reinterpret_cast<uint64_t>(dlsymFn(rtldDefault, "_dyld_get_image_name"))));
    if (!imgCountFn || !imgHdrFn || !imgSlideFn || !imgNameFn) return;

    std::unordered_map<uint64_t, void *> patchMap;
    auto reg = [&](const char *sym, void *hook, auto &origOut) {
        if (void *p = dlsymFn(rtldDefault, sym)) {
            const uint64_t addr = hm_pac_strip_instruction(reinterpret_cast<uint64_t>(p));
            if (addr) {
                origOut = reinterpret_cast<std::remove_reference_t<decltype(origOut)>>(addr);
                patchMap[addr] = hook;
            }
        }
    };
    reg("AudioComponentFindNext", reinterpret_cast<void *>(&HookAudioComponentFindNext), ag.origAudioCompFindNext);
    reg("AudioComponentInstanceNew", reinterpret_cast<void *>(&HookAudioComponentInstanceNew), ag.origAudioCompNew);
    reg("AudioComponentInstanceDispose", reinterpret_cast<void *>(&HookAudioComponentInstanceDispose), ag.origAudioCompDispose);
    reg("AudioUnitSetProperty", reinterpret_cast<void *>(&HookAudioUnitSetProperty), ag.origAudioUnitSetProp);
    reg("AudioUnitGetProperty", reinterpret_cast<void *>(&HookAudioUnitGetProperty), ag.origAudioUnitGetProp);
    reg("AudioUnitGetPropertyInfo", reinterpret_cast<void *>(&HookAudioUnitGetPropertyInfo), ag.origAudioUnitGetPropInfo);
    reg("AudioUnitAddPropertyListener", reinterpret_cast<void *>(&HookAudioUnitAddPropertyListener), ag.origAudioUnitAddListener);
    reg("AudioUnitRemovePropertyListenerWithUserData", reinterpret_cast<void *>(&HookAudioUnitRemovePropertyListener), ag.origAudioUnitRemoveListener);
    reg("AudioUnitInitialize", reinterpret_cast<void *>(&HookAudioUnitInitialize), ag.origAudioUnitInit);
    reg("AudioUnitUninitialize", reinterpret_cast<void *>(&HookAudioUnitUninitialize), ag.origAudioUnitUninit);
    reg("AudioUnitReset", reinterpret_cast<void *>(&HookAudioUnitReset), ag.origAudioUnitReset);
    reg("AudioOutputUnitStart", reinterpret_cast<void *>(&HookAudioOutputUnitStart), ag.origAudioOutputStart);
    reg("AudioOutputUnitStop", reinterpret_cast<void *>(&HookAudioOutputUnitStop), ag.origAudioOutputStop);

    RegisterAudioQueueGotHooks(patchMap, dlsymFn, rtldDefault);

    if (patchMap.empty()) return;
    const uint32_t count = imgCountFn();
    for (uint32_t i = 0; i < count; ++i) {
        const char *name = imgNameFn(i);
        if (!name || std::strstr(name, ".app/") == nullptr) continue;
        const int n = PatchAudioGotInImage(imgHdrFn(i), imgSlideFn(i), patchMap);
        if (n > 0) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
                "Patched %{public}d AudioUnit GOT entries in %{public}s", n, name);
        }
    }
    ag.audioUnitGotPatched = true;
}

void PumpAudioUnitsForGuest(uint64_t base)
{
    std::vector<HmAudioUnit *> active;
    {
        std::lock_guard<std::mutex> lock(gAudioUnitsMutex);
        for (auto *u : gAudioUnits) {
            if (u && u->guestBegin == base && u->running && !u->paused && u->renderProc &&
                !u->ioThreadRunning.load(std::memory_order_acquire)) {
                active.push_back(u);
            }
        }
    }
    for (auto *u : active) {
        PumpOneAudioUnit(u, 8);
    }
}

size_t SetAudioUnitsPaused(uint64_t base, bool paused)
{
    auto &b = AudioBackend();
    std::vector<HmAudioUnit *> activeUnits;
    {
        std::lock_guard<std::mutex> lock(gAudioUnitsMutex);
        for (auto *u : gAudioUnits) {
            if (u && u->guestBegin == base && u->running && u->ohRenderer && u->paused != paused) {
                u->paused = paused;
                activeUnits.push_back(u);
            }
        }
    }
    for (auto *u : activeUnits) {
        u->ioCv.notify_all();
        if (paused) {
            if (b.audioRendererPause) b.audioRendererPause(u->ohRenderer);
            else if (b.audioRendererStop) b.audioRendererStop(u->ohRenderer);
        } else {
            if (b.audioRendererStart) b.audioRendererStart(u->ohRenderer);
        }
    }
    return activeUnits.size();
}

void ResetAudioUnitsForGuest(uint64_t base)
{
    std::vector<HmAudioUnit *> toDelete;
    {
        std::lock_guard<std::mutex> lock(gAudioUnitsMutex);
        auto it = gAudioUnits.begin();
        while (it != gAudioUnits.end()) {
            HmAudioUnit *u = *it;
            if (!base || !u || u->guestBegin == base) {
                if (u) toDelete.push_back(u);
                it = gAudioUnits.erase(it);
            } else {
                ++it;
            }
        }
    }
    for (auto *u : toDelete) {
        StopOhRendererForUnit(u);
        delete u;
    }
}

void OhAudioBackend::EnsureLoaded()
    {
        std::call_once(initOnce, [this]() {
#if defined(__ANDROID__)
            static struct AAudioShim {
                using CreateBuilderFn = aaudio_result_t (*)(AAudioStreamBuilder **);
                using DeleteBuilderFn = aaudio_result_t (*)(AAudioStreamBuilder *);
                using SetIntFn = void (*)(AAudioStreamBuilder *, int32_t);
                using SetDataCbFn = void (*)(AAudioStreamBuilder *, AAudioStream_dataCallback, void *);
                using OpenStreamFn = aaudio_result_t (*)(AAudioStreamBuilder *, AAudioStream **);
                using StreamCtrlFn = aaudio_result_t (*)(AAudioStream *);
                using GetIntFn = int32_t (*)(AAudioStream *);

                CreateBuilderFn createBuilder = nullptr;
                DeleteBuilderFn deleteBuilder = nullptr;
                SetIntFn setDirection = nullptr;
                SetIntFn setSampleRate = nullptr;
                SetIntFn setChannelCount = nullptr;
                SetIntFn setFormat = nullptr;
                SetIntFn setPerformanceMode = nullptr;
                SetIntFn setUsage = nullptr;
                SetDataCbFn setDataCb = nullptr;
                OpenStreamFn openStream = nullptr;
                StreamCtrlFn requestStart = nullptr;
                StreamCtrlFn requestPause = nullptr;
                StreamCtrlFn requestStop = nullptr;
                StreamCtrlFn closeStream = nullptr;
                GetIntFn getChannelCount = nullptr;

                struct BuilderState {
                    int32_t rate = 48000;
                    int32_t channels = 2;
                    AudioWriteDataCb cb = nullptr;
                    void *userData = nullptr;
                };
                struct StreamState {
                    AAudioStream *stream = nullptr;
                    AudioWriteDataCb cb = nullptr;
                    void *userData = nullptr;
                    int32_t channels = 2;
                };

                static aaudio_data_callback_result_t DataCallback(
                    AAudioStream *, void *userData, void *audioData, int32_t numFrames)
                {
                    auto *st = static_cast<StreamState *>(userData);
                    if (!st || !audioData || numFrames <= 0) {
                        return AAUDIO_CALLBACK_RESULT_CONTINUE;
                    }
                    const int32_t byteCount = numFrames * st->channels * 2; // PCM S16LE
                    if (st->cb) {
                        st->cb(st, st->userData, audioData, byteCount);
                    } else {
                        std::memset(audioData, 0, static_cast<size_t>(byteCount));
                    }
                    return AAUDIO_CALLBACK_RESULT_CONTINUE;
                }
            } sAAudio;

            if (void *h = dlopen("libaaudio.so", RTLD_LAZY | RTLD_LOCAL)) {
                sAAudio.createBuilder = reinterpret_cast<AAudioShim::CreateBuilderFn>(dlsym(h, "AAudio_createStreamBuilder"));
                sAAudio.deleteBuilder = reinterpret_cast<AAudioShim::DeleteBuilderFn>(dlsym(h, "AAudioStreamBuilder_delete"));
                sAAudio.setDirection = reinterpret_cast<AAudioShim::SetIntFn>(dlsym(h, "AAudioStreamBuilder_setDirection"));
                sAAudio.setSampleRate = reinterpret_cast<AAudioShim::SetIntFn>(dlsym(h, "AAudioStreamBuilder_setSampleRate"));
                sAAudio.setChannelCount = reinterpret_cast<AAudioShim::SetIntFn>(dlsym(h, "AAudioStreamBuilder_setChannelCount"));
                sAAudio.setFormat = reinterpret_cast<AAudioShim::SetIntFn>(dlsym(h, "AAudioStreamBuilder_setFormat"));
                sAAudio.setPerformanceMode = reinterpret_cast<AAudioShim::SetIntFn>(dlsym(h, "AAudioStreamBuilder_setPerformanceMode"));
                sAAudio.setUsage = reinterpret_cast<AAudioShim::SetIntFn>(dlsym(h, "AAudioStreamBuilder_setUsage"));
                sAAudio.setDataCb = reinterpret_cast<AAudioShim::SetDataCbFn>(dlsym(h, "AAudioStreamBuilder_setDataCallback"));
                sAAudio.openStream = reinterpret_cast<AAudioShim::OpenStreamFn>(dlsym(h, "AAudioStreamBuilder_openStream"));
                sAAudio.requestStart = reinterpret_cast<AAudioShim::StreamCtrlFn>(dlsym(h, "AAudioStream_requestStart"));
                sAAudio.requestPause = reinterpret_cast<AAudioShim::StreamCtrlFn>(dlsym(h, "AAudioStream_requestPause"));
                sAAudio.requestStop = reinterpret_cast<AAudioShim::StreamCtrlFn>(dlsym(h, "AAudioStream_requestStop"));
                sAAudio.closeStream = reinterpret_cast<AAudioShim::StreamCtrlFn>(dlsym(h, "AAudioStream_close"));
                sAAudio.getChannelCount = reinterpret_cast<AAudioShim::GetIntFn>(dlsym(h, "AAudioStream_getChannelCount"));

                if (sAAudio.createBuilder && sAAudio.openStream && sAAudio.requestStart && sAAudio.closeStream) {
                    audioBuilderCreate = [](void **out, int32_t) -> int32_t {
                        if (!out) return -1;
                        *out = new AAudioShim::BuilderState();
                        return 0;
                    };
                    audioBuilderDestroy = [](void *builder) -> int32_t {
                        delete static_cast<AAudioShim::BuilderState *>(builder);
                        return 0;
                    };
                    audioBuilderSetRate = [](void *builder, int32_t rate) -> int32_t {
                        if (builder && rate >= 8000) static_cast<AAudioShim::BuilderState *>(builder)->rate = rate;
                        return 0;
                    };
                    audioBuilderSetChannels = [](void *builder, int32_t ch) -> int32_t {
                        if (builder && ch >= 1) static_cast<AAudioShim::BuilderState *>(builder)->channels = ch;
                        return 0;
                    };
                    audioBuilderSetFormat = [](void *, int32_t) -> int32_t { return 0; };
                    audioBuilderSetRendererInfo = [](void *, int32_t) -> int32_t { return 0; };
                    audioBuilderSetLatencyMode = [](void *, int32_t) -> int32_t { return 0; };
                    audioBuilderSetWriteCb = [](void *builder, AudioWriteDataCb cb, void *userData) -> int32_t {
                        if (!builder) return -1;
                        auto *bs = static_cast<AAudioShim::BuilderState *>(builder);
                        bs->cb = cb;
                        bs->userData = userData;
                        return 0;
                    };
                    audioBuilderGenRenderer = [](void *builder, void **out) -> int32_t {
                        if (!builder || !out) return -1;
                        auto *bs = static_cast<AAudioShim::BuilderState *>(builder);
                        AAudioStreamBuilder *ab = nullptr;
                        if (sAAudio.createBuilder(&ab) != AAUDIO_OK || !ab) return -1;
                        auto *st = new AAudioShim::StreamState();
                        st->cb = bs->cb;
                        st->userData = bs->userData;
                        st->channels = bs->channels > 0 ? bs->channels : 2;
                        if (sAAudio.setDirection) sAAudio.setDirection(ab, AAUDIO_DIRECTION_OUTPUT);
                        if (sAAudio.setSampleRate) sAAudio.setSampleRate(ab, bs->rate);
                        if (sAAudio.setChannelCount) sAAudio.setChannelCount(ab, st->channels);
                        if (sAAudio.setFormat) sAAudio.setFormat(ab, AAUDIO_FORMAT_PCM_I16);
                        if (sAAudio.setPerformanceMode) sAAudio.setPerformanceMode(ab, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY);
                        if (sAAudio.setUsage) sAAudio.setUsage(ab, AAUDIO_USAGE_MEDIA);
                        if (sAAudio.setDataCb) sAAudio.setDataCb(ab, &AAudioShim::DataCallback, st);
                        AAudioStream *stream = nullptr;
                        const aaudio_result_t rc = sAAudio.openStream(ab, &stream);
                        if (sAAudio.deleteBuilder) sAAudio.deleteBuilder(ab);
                        if (rc != AAUDIO_OK || !stream) {
                            delete st;
                            return static_cast<int32_t>(rc);
                        }
                        if (sAAudio.getChannelCount) {
                            const int32_t actualCh = sAAudio.getChannelCount(stream);
                            if (actualCh >= 1) st->channels = actualCh;
                        }
                        st->stream = stream;
                        *out = st;
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
                            "AAudio output stream opened rate=%d ch=%d", bs->rate, st->channels);
                        return 0;
                    };
                    audioRendererStart = [](void *renderer) -> int32_t {
                        auto *st = static_cast<AAudioShim::StreamState *>(renderer);
                        return (st && st->stream && sAAudio.requestStart) ? static_cast<int32_t>(sAAudio.requestStart(st->stream)) : -1;
                    };
                    audioRendererPause = [](void *renderer) -> int32_t {
                        auto *st = static_cast<AAudioShim::StreamState *>(renderer);
                        return (st && st->stream && sAAudio.requestPause) ? static_cast<int32_t>(sAAudio.requestPause(st->stream)) : -1;
                    };
                    audioRendererStop = [](void *renderer) -> int32_t {
                        auto *st = static_cast<AAudioShim::StreamState *>(renderer);
                        return (st && st->stream && sAAudio.requestStop) ? static_cast<int32_t>(sAAudio.requestStop(st->stream)) : -1;
                    };
                    audioRendererRelease = [](void *renderer) -> int32_t {
                        auto *st = static_cast<AAudioShim::StreamState *>(renderer);
                        if (!st) return 0;
                        if (st->stream && sAAudio.closeStream) sAAudio.closeStream(st->stream);
                        delete st;
                        return 0;
                    };
                }
            }
#else
            if (void *h = dlopen("libohaudio.so", RTLD_LAZY | RTLD_LOCAL)) {
                getAudioSessionMgr = reinterpret_cast<GetAudioSessionMgrFn>(
                    dlsym(h, "OH_AudioManager_GetAudioSessionManager"));
                activateAudioSession = reinterpret_cast<ActivateAudioSessionFn>(
                    dlsym(h, "OH_AudioSessionManager_ActivateAudioSession"));
                deactivateAudioSession = reinterpret_cast<DeactivateAudioSessionFn>(
                    dlsym(h, "OH_AudioSessionManager_DeactivateAudioSession"));
                audioBuilderCreate = reinterpret_cast<AudioBuilderCreateFn>(
                    dlsym(h, "OH_AudioStreamBuilder_Create"));
                audioBuilderDestroy = reinterpret_cast<AudioBuilderDestroyFn>(
                    dlsym(h, "OH_AudioStreamBuilder_Destroy"));
                audioBuilderSetRate = reinterpret_cast<AudioBuilderSetIntFn>(
                    dlsym(h, "OH_AudioStreamBuilder_SetSamplingRate"));
                audioBuilderSetChannels = reinterpret_cast<AudioBuilderSetIntFn>(
                    dlsym(h, "OH_AudioStreamBuilder_SetChannelCount"));
                audioBuilderSetFormat = reinterpret_cast<AudioBuilderSetIntFn>(
                    dlsym(h, "OH_AudioStreamBuilder_SetSampleFormat"));
                audioBuilderSetRendererInfo = reinterpret_cast<AudioBuilderSetIntFn>(
                    dlsym(h, "OH_AudioStreamBuilder_SetRendererInfo"));
                audioBuilderSetLatencyMode = reinterpret_cast<AudioBuilderSetIntFn>(
                    dlsym(h, "OH_AudioStreamBuilder_SetLatencyMode"));
                audioBuilderSetWriteCb = reinterpret_cast<AudioBuilderSetWriteCbFn>(
                    dlsym(h, "OH_AudioStreamBuilder_SetRendererWriteDataCallback"));
                audioBuilderGenRenderer = reinterpret_cast<AudioBuilderGenRendererFn>(
                    dlsym(h, "OH_AudioStreamBuilder_GenerateRenderer"));
                audioRendererStart = reinterpret_cast<AudioRendererCtrlFn>(
                    dlsym(h, "OH_AudioRenderer_Start"));
                audioRendererStop = reinterpret_cast<AudioRendererCtrlFn>(
                    dlsym(h, "OH_AudioRenderer_Stop"));
                audioRendererPause = reinterpret_cast<AudioRendererCtrlFn>(
                    dlsym(h, "OH_AudioRenderer_Pause"));
                audioRendererRelease = reinterpret_cast<AudioRendererCtrlFn>(
                    dlsym(h, "OH_AudioRenderer_Release"));
            }
#endif
        });
    }

bool OhAudioBackend::SetAudioSessionActive(bool active)
    {
        EnsureLoaded();
        if (!getAudioSessionMgr || !activateAudioSession || !deactivateAudioSession) return true;
        if (!audioSessionMgr) {
            void *mgr = nullptr;
            if (getAudioSessionMgr(&mgr) == 0 && mgr) audioSessionMgr = mgr;
        }
        if (!audioSessionMgr) return true;
#if defined(__OHOS__)
        static bool sessionActivated = false;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
            "SetAudioSessionActive active=%{public}d was=%{public}d", active ? 1 : 0, sessionActivated ? 1 : 0);
        if (active) {
            if (!sessionActivated) {
                OH_AudioSession_Strategy strategy {};
                strategy.concurrencyMode = CONCURRENCY_MIX_WITH_OTHERS;
                activateAudioSession(audioSessionMgr, &strategy);
                sessionActivated = true;
            }
        } else if (sessionActivated) {
            deactivateAudioSession(audioSessionMgr);
            sessionActivated = false;
        }
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
            "SetAudioSessionActive done active=%{public}d", active ? 1 : 0);
#else
        (void)active;
#endif
        return true;
    }

OhAudioBackend &AudioBackend()
{
    static OhAudioBackend b;
    return b;
}

} // namespace hm::probe::kits::audio_internal
#endif
