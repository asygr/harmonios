// Audio Kit — AVAudioPlayer -> OH_AVPlayer bridge & AudioQueue -> OH_AudioRenderer bridge.

#include "audio_kit_internal.h"

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
namespace hm::probe::kits::audio_internal {
namespace {

// ---------------------------------------------------------------------------
// AVAudioPlayer -> HarmonyOS OH_AVPlayer bridge (MP3/AAC/WAV/M4A/CAF BGM)
// ---------------------------------------------------------------------------

struct OhAvPlayerApi {
    std::once_flag initOnce;
    using CreateFn = void *(*)();
    using SetFdSourceFn = int32_t (*)(void *player, int32_t fd, int64_t offset, int64_t size);
    using PrepareFn = int32_t (*)(void *player);
    using PlayFn = int32_t (*)(void *player);
    using PauseFn = int32_t (*)(void *player);
    using StopFn = int32_t (*)(void *player);
    using ResetFn = int32_t (*)(void *player);
    using ReleaseFn = int32_t (*)(void *player);
    using SetVolumeFn = int32_t (*)(void *player, float left, float right);
    using SetLoopingFn = int32_t (*)(void *player, bool loop);
    using SeekFn = int32_t (*)(void *player, int32_t ms, int32_t mode);
    using OnInfoFn = void (*)(void *player, int32_t type, int32_t extra);
    using OnErrorFn = void (*)(void *player, int32_t errorCode, const char *errorMsg);
    struct Callback {
        OnInfoFn onInfo;
        OnErrorFn onError;
    };
    using SetCallbackFn = int32_t (*)(void *player, Callback cb);

    CreateFn create = nullptr;
    SetFdSourceFn setFdSource = nullptr;
    PrepareFn prepare = nullptr;
    PlayFn play = nullptr;
    PauseFn pause = nullptr;
    StopFn stop = nullptr;
    ResetFn reset = nullptr;
    ReleaseFn release = nullptr;
    SetVolumeFn setVolume = nullptr;
    SetLoopingFn setLooping = nullptr;
    SeekFn seek = nullptr;
    SetCallbackFn setCallback = nullptr;
    bool available = false;

    void EnsureLoaded()
    {
        std::call_once(initOnce, [this]() {
            void *h = dlopen("libavplayer.so", RTLD_LAZY | RTLD_LOCAL);
            if (!h) h = dlopen("libmedia_kit.so", RTLD_LAZY | RTLD_LOCAL);
            if (!h) {
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosAudio",
                    "OH_AVPlayer library not available");
                return;
            }
            create = reinterpret_cast<CreateFn>(dlsym(h, "OH_AVPlayer_Create"));
            setFdSource = reinterpret_cast<SetFdSourceFn>(dlsym(h, "OH_AVPlayer_SetFDSource"));
            prepare = reinterpret_cast<PrepareFn>(dlsym(h, "OH_AVPlayer_Prepare"));
            play = reinterpret_cast<PlayFn>(dlsym(h, "OH_AVPlayer_Play"));
            pause = reinterpret_cast<PauseFn>(dlsym(h, "OH_AVPlayer_Pause"));
            stop = reinterpret_cast<StopFn>(dlsym(h, "OH_AVPlayer_Stop"));
            reset = reinterpret_cast<ResetFn>(dlsym(h, "OH_AVPlayer_Reset"));
            release = reinterpret_cast<ReleaseFn>(dlsym(h, "OH_AVPlayer_Release"));
            setVolume = reinterpret_cast<SetVolumeFn>(dlsym(h, "OH_AVPlayer_SetVolume"));
            setLooping = reinterpret_cast<SetLoopingFn>(dlsym(h, "OH_AVPlayer_SetLooping"));
            seek = reinterpret_cast<SeekFn>(dlsym(h, "OH_AVPlayer_Seek"));
            setCallback = reinterpret_cast<SetCallbackFn>(dlsym(h, "OH_AVPlayer_SetPlayerCallback"));
            available = (create && setFdSource && prepare && play && pause && stop && release);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
                "OH_AVPlayer loaded available=%{public}d", available ? 1 : 0);
        });
    }
};

OhAvPlayerApi gOhAvPlayer;

struct HmAvAudioPlayer {
    uint64_t guestBegin = 0;
    void *ohPlayer = nullptr;
    int fd = -1;
    int32_t state = 0; // AVPlayerState: 0=IDLE, 1=INITIALIZED, 2=PREPARED, 3=PLAYING, 4=PAUSED, 5=STOPPED, 6=COMPLETED
    bool wantPlay = false;
    bool pausedByBackground = false;
    float volume = 1.0f;
    int64_t loops = 0;
    void *delegate = nullptr;
    std::string path;
};

std::mutex gAvPlayersMutex;
std::unordered_map<void *, HmAvAudioPlayer *> gAvPlayersByGuest;
std::unordered_map<void *, HmAvAudioPlayer *> gAvPlayersByOh;

void OnOhAvPlayerInfo(void *player, int32_t type, int32_t extra)
{
    if (type != 4 /* AV_INFO_TYPE_STATE_CHANGE */) return;
    bool shouldPlay = false;
    bool loop = false;
    float vol = 1.0f;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto it = gAvPlayersByOh.find(player);
        if (it == gAvPlayersByOh.end() || !it->second) return;
        HmAvAudioPlayer *st = it->second;
        st->state = extra;
        if (extra == 2 /* AV_PREPARED */) {
            shouldPlay = st->wantPlay && !st->pausedByBackground;
            loop = (st->loops != 0);
            vol = st->volume;
        }
    }
    if (extra == 2 /* AV_PREPARED */) {
        if (gOhAvPlayer.setLooping) gOhAvPlayer.setLooping(player, loop);
        if (gOhAvPlayer.setVolume) gOhAvPlayer.setVolume(player, vol, vol);
        if (shouldPlay && gOhAvPlayer.play) {
            const int32_t rc = gOhAvPlayer.play(player);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
                "OH_AVPlayer auto-play on PREPARED player=%{public}p rc=%{public}d", player, rc);
        }
    }
}

void OnOhAvPlayerError(void *player, int32_t errorCode, const char *errorMsg)
{
    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosAudio",
        "OH_AVPlayer error player=%{public}p code=%{public}d msg=%{public}s",
        player, errorCode, errorMsg ? errorMsg : "");
}

int OpenGuestAudioFd(GuestSceneCalls &calls, void *urlObj, void *dataObj, int64_t &outSize, std::string &outLabel)
{
    outSize = 0;
    if (urlObj) {
        if (void *pathObj = calls.callObject(urlObj, "path")) {
            std::string gpath = GuestStringToUtf8(calls, pathObj);
            outLabel = gpath;
            int fd = ::open(gpath.c_str(), O_RDONLY);
            if (fd >= 0) {
                struct stat st {};
                if (::fstat(fd, &st) == 0 && st.st_size > 0) {
                    outSize = st.st_size;
                    return fd;
                }
                ::close(fd);
            }
            // Fallback: read via guest NSData (handles virtual VFS paths) into memfd.
            if (!dataObj) {
                if (void *nsDataCls = calls.getClass("NSData")) {
                    dataObj = calls.callObjects(nsDataCls, "dataWithContentsOfURL:", urlObj);
                }
            }
        }
    }
    if (dataObj) {
        using LenFn = uint64_t (*)(void *, void *);
        using BytesFn = const void *(*)(void *, void *);
        auto lenImp = reinterpret_cast<LenFn>(calls.lookup(dataObj, "length"));
        auto bytesImp = reinterpret_cast<BytesFn>(calls.lookup(dataObj, "bytes"));
        if (lenImp && bytesImp) {
            const uint64_t len = lenImp(dataObj, calls.selector("length"));
            const void *bytes = bytesImp(dataObj, calls.selector("bytes"));
            if (bytes && len > 0 && len < 256ULL * 1024ULL * 1024ULL) {
                int mfd = memfd_create("hm_avaudioplayer", MFD_CLOEXEC);
                if (mfd >= 0) {
                    const uint8_t *p = static_cast<const uint8_t *>(bytes);
                    size_t remaining = static_cast<size_t>(len);
                    bool ok = true;
                    while (remaining > 0) {
                        ssize_t w = ::write(mfd, p, remaining);
                        if (w <= 0) { ok = false; break; }
                        p += w;
                        remaining -= static_cast<size_t>(w);
                    }
                    if (ok && ::lseek(mfd, 0, SEEK_SET) == 0) {
                        outSize = static_cast<int64_t>(len);
                        return mfd;
                    }
                    ::close(mfd);
                }
            }
        }
    }
    return -1;
}

void *InitAvAudioPlayerCommon(void *self, void *urlObj, void *dataObj, void **outError)
{
    if (!self) return nullptr;
    if (outError) *outError = nullptr;
    gOhAvPlayer.EnsureLoaded();
    if (!gOhAvPlayer.available) return self;

    GuestSceneCalls calls;
    int64_t fileSize = 0;
    std::string label;
    const int fd = OpenGuestAudioFd(calls, urlObj, dataObj, fileSize, label);
    if (fd < 0 || fileSize <= 0) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosAudio",
            "AVAudioPlayer failed to open audio source path=%{public}s", label.c_str());
        return self;
    }

    void *ohPlayer = gOhAvPlayer.create();
    if (!ohPlayer) {
        ::close(fd);
        return self;
    }

    auto *st = new HmAvAudioPlayer();
    st->guestBegin = CurrentSession().g_guestBegin;
    st->ohPlayer = ohPlayer;
    st->fd = fd;
    st->path = label;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto oldIt = gAvPlayersByGuest.find(self);
        if (oldIt != gAvPlayersByGuest.end() && oldIt->second) {
            HmAvAudioPlayer *old = oldIt->second;
            gAvPlayersByOh.erase(old->ohPlayer);
            if (old->ohPlayer && gOhAvPlayer.release) gOhAvPlayer.release(old->ohPlayer);
            if (old->fd >= 0) ::close(old->fd);
            delete old;
        }
        gAvPlayersByGuest[self] = st;
        gAvPlayersByOh[ohPlayer] = st;
    }

    if (gOhAvPlayer.setCallback) {
        OhAvPlayerApi::Callback cb {OnOhAvPlayerInfo, OnOhAvPlayerError};
        gOhAvPlayer.setCallback(ohPlayer, cb);
    }
    const int32_t fdRc = gOhAvPlayer.setFdSource(ohPlayer, fd, 0, fileSize);
    const int32_t prepRc = (fdRc == 0) ? gOhAvPlayer.prepare(ohPlayer) : fdRc;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
        "AVAudioPlayer bridged self=%{public}p oh=%{public}p size=%{public}lld fdRc=%{public}d prepRc=%{public}d path=%{public}s",
        self, ohPlayer, static_cast<long long>(fileSize), fdRc, prepRc, label.c_str());
    return self;
}

void *HookAvAudioPlayerInitWithUrl(void *self, void *, void *urlObj, void **outError)
{
    GuestX18Guard guard;
    return InitAvAudioPlayerCommon(self, urlObj, nullptr, outError);
}

void *HookAvAudioPlayerInitWithUrlHint(void *self, void *, void *urlObj, void *, void **outError)
{
    GuestX18Guard guard;
    return InitAvAudioPlayerCommon(self, urlObj, nullptr, outError);
}

void *HookAvAudioPlayerInitWithData(void *self, void *, void *dataObj, void **outError)
{
    GuestX18Guard guard;
    return InitAvAudioPlayerCommon(self, nullptr, dataObj, outError);
}

void *HookAvAudioPlayerInitWithDataHint(void *self, void *, void *dataObj, void *, void **outError)
{
    GuestX18Guard guard;
    return InitAvAudioPlayerCommon(self, nullptr, dataObj, outError);
}

bool HookAvAudioPlayerPrepareToPlay(void *, void *)
{
    GuestX18Guard guard;
    return true;
}

bool HookAvAudioPlayerPlay(void *self, void *)
{
    GuestX18Guard guard;
    void *ohPlayer = nullptr;
    int32_t state = 0;
    bool bgPaused = false;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto it = gAvPlayersByGuest.find(self);
        if (it == gAvPlayersByGuest.end() || !it->second) return true;
        it->second->wantPlay = true;
        bgPaused = it->second->pausedByBackground;
        ohPlayer = it->second->ohPlayer;
        state = it->second->state;
    }
    if (!bgPaused && ohPlayer && gOhAvPlayer.available) {
        if (state == 2 /* PREPARED */ || state == 4 /* PAUSED */ || state == 6 /* COMPLETED */) {
            gOhAvPlayer.play(ohPlayer);
        } else if (state == 5 /* STOPPED */) {
            gOhAvPlayer.prepare(ohPlayer);
        }
    }
    return true;
}

void HookAvAudioPlayerPause(void *self, void *)
{
    GuestX18Guard guard;
    void *ohPlayer = nullptr;
    int32_t state = 0;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto it = gAvPlayersByGuest.find(self);
        if (it == gAvPlayersByGuest.end() || !it->second) return;
        it->second->wantPlay = false;
        ohPlayer = it->second->ohPlayer;
        state = it->second->state;
    }
    if (ohPlayer && gOhAvPlayer.pause && state == 3 /* PLAYING */) {
        gOhAvPlayer.pause(ohPlayer);
    }
}

void HookAvAudioPlayerStop(void *self, void *)
{
    GuestX18Guard guard;
    void *ohPlayer = nullptr;
    int32_t state = 0;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto it = gAvPlayersByGuest.find(self);
        if (it == gAvPlayersByGuest.end() || !it->second) return;
        it->second->wantPlay = false;
        ohPlayer = it->second->ohPlayer;
        state = it->second->state;
    }
    if (ohPlayer && gOhAvPlayer.stop && (state == 2 || state == 3 || state == 4 || state == 6)) {
        gOhAvPlayer.stop(ohPlayer);
    }
}

bool HookAvAudioPlayerIsPlaying(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAvPlayersMutex);
    auto it = gAvPlayersByGuest.find(self);
    return it != gAvPlayersByGuest.end() && it->second && (it->second->state == 3 || it->second->wantPlay);
}

void HookAvAudioPlayerSetVolume(void *self, void *, float vol)
{
    GuestX18Guard guard;
    const float clamped = std::clamp(vol, 0.0f, 1.0f);
    void *ohPlayer = nullptr;
    int32_t state = 0;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto it = gAvPlayersByGuest.find(self);
        if (it == gAvPlayersByGuest.end() || !it->second) return;
        it->second->volume = clamped;
        ohPlayer = it->second->ohPlayer;
        state = it->second->state;
    }
    if (ohPlayer && gOhAvPlayer.setVolume && state >= 2 && state <= 6) {
        gOhAvPlayer.setVolume(ohPlayer, clamped, clamped);
    }
}

float HookAvAudioPlayerVolume(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAvPlayersMutex);
    auto it = gAvPlayersByGuest.find(self);
    return (it != gAvPlayersByGuest.end() && it->second) ? it->second->volume : 1.0f;
}

void HookAvAudioPlayerSetLoops(void *self, void *, int64_t loops)
{
    GuestX18Guard guard;
    void *ohPlayer = nullptr;
    int32_t state = 0;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto it = gAvPlayersByGuest.find(self);
        if (it == gAvPlayersByGuest.end() || !it->second) return;
        it->second->loops = loops;
        ohPlayer = it->second->ohPlayer;
        state = it->second->state;
    }
    if (ohPlayer && gOhAvPlayer.setLooping && state >= 2 && state <= 6) {
        gOhAvPlayer.setLooping(ohPlayer, loops != 0);
    }
}

int64_t HookAvAudioPlayerLoops(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAvPlayersMutex);
    auto it = gAvPlayersByGuest.find(self);
    return (it != gAvPlayersByGuest.end() && it->second) ? it->second->loops : 0;
}

void HookAvAudioPlayerSetDelegate(void *self, void *, void *delegate)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAvPlayersMutex);
    auto it = gAvPlayersByGuest.find(self);
    if (it != gAvPlayersByGuest.end() && it->second) it->second->delegate = delegate;
}

void *HookAvAudioPlayerDelegate(void *self, void *)
{
    GuestX18Guard guard;
    std::lock_guard<std::mutex> lock(gAvPlayersMutex);
    auto it = gAvPlayersByGuest.find(self);
    return (it != gAvPlayersByGuest.end() && it->second) ? it->second->delegate : nullptr;
}

void HookAvAudioPlayerSetCurrentTime(void *self, void *, double secs)
{
    GuestX18Guard guard;
    void *ohPlayer = nullptr;
    int32_t state = 0;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto it = gAvPlayersByGuest.find(self);
        if (it == gAvPlayersByGuest.end() || !it->second) return;
        ohPlayer = it->second->ohPlayer;
        state = it->second->state;
    }
    if (ohPlayer && gOhAvPlayer.seek && (state == 2 || state == 3 || state == 4 || state == 6)) {
        const int32_t ms = static_cast<int32_t>(std::max(0.0, secs * 1000.0));
        gOhAvPlayer.seek(ohPlayer, ms, 0);
    }
}

void HookAvAudioPlayerDealloc(void *self, void *)
{
    GuestX18Guard guard;
    HmAvAudioPlayer *st = nullptr;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        auto it = gAvPlayersByGuest.find(self);
        if (it != gAvPlayersByGuest.end()) {
            st = it->second;
            gAvPlayersByGuest.erase(it);
            if (st) gAvPlayersByOh.erase(st->ohPlayer);
        }
    }
    if (st) {
        if (st->ohPlayer && gOhAvPlayer.release) gOhAvPlayer.release(st->ohPlayer);
        if (st->fd >= 0) ::close(st->fd);
        delete st;
    }
    using FreeFn = void (*)(void *);
    if (const auto dispose = reinterpret_cast<FreeFn>(HmGuestObjcRuntimeSymbol("_object_dispose"))) {
        dispose(self);
    }
}


// ---------------------------------------------------------------------------
// AudioQueue output bridge (backed by OH_AudioRenderer)
// ---------------------------------------------------------------------------

struct CaAudioQueueBuffer {
    uint32_t mAudioDataBytesCapacity;
    uint32_t mPad0;
    void    *mAudioData;
    uint32_t mAudioDataByteSize;
    uint32_t mPad1;
    void    *mUserData;
    uint32_t mPacketDescriptionCapacity;
    uint32_t mPad2;
    void    *mPacketDescriptions;
    uint32_t mPacketDescriptionCount;
    uint32_t mPad3;
};
static_assert(offsetof(CaAudioQueueBuffer, mAudioData) == 8, "AQB mAudioData");
static_assert(offsetof(CaAudioQueueBuffer, mAudioDataByteSize) == 16, "AQB mAudioDataByteSize");
static_assert(offsetof(CaAudioQueueBuffer, mUserData) == 24, "AQB mUserData");

using CaAudioQueueOutputCb = void (*)(void *inUserData, void *inAQ, CaAudioQueueBuffer *inBuffer);

constexpr uint32_t kHmAudioQueueMagic = 0x484d4151U; // 'HMAQ'
constexpr uint32_t kAqPropIsRunning = 0x6171726eU;   // 'aqrn'
constexpr uint32_t kAqPropCurrentLevelMeter = 0x61716c6dU; // 'aqlm'
constexpr uint32_t kAqPropStreamDesc = 0x61716674U;  // 'aqft'

struct HmAudioQueue {
    uint32_t magic = kHmAudioQueueMagic;
    uint64_t guestBegin = 0;
    CaAudioStreamBasicDescription format {};
    CaAudioQueueOutputCb callback = nullptr;
    void *userData = nullptr;
    void *ohRenderer = nullptr;
    int32_t ohRate = 48000;
    int32_t ohChannels = 2;
    float volume = 1.0f;
    bool running = false;
    bool paused = false;
    std::atomic<bool> stopFlag {false};
    std::atomic<bool> cbThreadRunning {false};
    bool cbThreadExited = true;
    uint64_t playedGuestFrames = 0;
    double resampleFrac = 0.0;
    int16_t resamplePrev[2] {0, 0};

    std::mutex mtx;
    std::condition_variable cv;
    std::vector<CaAudioQueueBuffer *> queued;
    std::vector<CaAudioQueueBuffer *> completed;
    std::vector<CaAudioQueueBuffer *> ownedBuffers;
    std::vector<int16_t> pcmQueue;
    size_t pcmRead = 0;
};

std::mutex gAudioQueuesMutex;
std::unordered_set<HmAudioQueue *> gAudioQueues;

bool IsHmAudioQueue(void *aq)
{
    if (!aq) return false;
    std::lock_guard<std::mutex> lock(gAudioQueuesMutex);
    return gAudioQueues.count(static_cast<HmAudioQueue *>(aq)) > 0;
}

void AppendAqBufferPcmLocked(HmAudioQueue *q, const CaAudioQueueBuffer *buf)
{
    if (!buf || !buf->mAudioData || buf->mAudioDataByteSize == 0) return;
    if (q->format.mFormatID != kCaAudioFormatLinearPCM) return;
    const uint32_t srcCh = q->format.mChannelsPerFrame > 0 ? q->format.mChannelsPerFrame : 2;
    const uint32_t dstCh = static_cast<uint32_t>(q->ohChannels);
    const uint32_t bits = q->format.mBitsPerChannel;
    const bool isFloat = (q->format.mFormatFlags & kCaFormatFlagIsFloat) != 0;
    const bool isNonInterleaved = (q->format.mFormatFlags & kCaFormatFlagIsNonInterleaved) != 0;
    const uint32_t sampleBytes = (bits == 32) ? 4 : (bits == 16 ? 2 : 0);
    if (sampleBytes == 0 || isNonInterleaved) return;
    const size_t frameBytes = static_cast<size_t>(sampleBytes) * srcCh;
    const size_t frames = buf->mAudioDataByteSize / frameBytes;
    if (frames == 0) return;

    const uint8_t *raw = static_cast<const uint8_t *>(buf->mAudioData);
    auto readSample = [&](size_t frame, uint32_t ch) -> int16_t {
        const size_t idx = (frame * srcCh + std::min(ch, srcCh - 1)) * sampleBytes;
        if (isFloat && bits == 32) {
            float f = 0.0f;
            std::memcpy(&f, raw + idx, 4);
            f *= q->volume;
            if (f > 1.0f) f = 1.0f;
            if (f < -1.0f) f = -1.0f;
            return static_cast<int16_t>(f * 32767.0f);
        }
        if (!isFloat && bits == 16) {
            int16_t s = 0;
            std::memcpy(&s, raw + idx, 2);
            if (q->volume < 0.999f || q->volume > 1.001f) {
                float f = static_cast<float>(s) * q->volume;
                if (f > 32767.0f) f = 32767.0f;
                if (f < -32768.0f) f = -32768.0f;
                return static_cast<int16_t>(f);
            }
            return s;
        }
        return 0;
    };

    if (q->pcmRead > 0 && q->pcmRead >= q->pcmQueue.size()) {
        q->pcmQueue.clear();
        q->pcmRead = 0;
    } else if (q->pcmRead > 16384U) {
        q->pcmQueue.erase(q->pcmQueue.begin(), q->pcmQueue.begin() + static_cast<ptrdiff_t>(q->pcmRead));
        q->pcmRead = 0;
    }
    const double srcRate = q->format.mSampleRate >= 8000.0 ? q->format.mSampleRate : 44100.0;
    const double step = srcRate / static_cast<double>(q->ohRate);
    if (std::fabs(step - 1.0) < 0.001) {
        const size_t oldSz = q->pcmQueue.size();
        q->pcmQueue.resize(oldSz + frames * dstCh);
        for (size_t i = 0; i < frames; ++i) {
            for (uint32_t c = 0; c < dstCh; ++c) {
                q->pcmQueue[oldSz + i * dstCh + c] = readSample(i, c);
            }
        }
    } else {
        for (size_t i = 0; i < frames; ++i) {
            int16_t cur[2] { readSample(i, 0), readSample(i, dstCh > 1 ? 1 : 0) };
            while (q->resampleFrac < 1.0) {
                const float t = static_cast<float>(q->resampleFrac);
                for (uint32_t c = 0; c < dstCh; ++c) {
                    const float v = static_cast<float>(q->resamplePrev[c]) * (1.0f - t) +
                                    static_cast<float>(cur[c]) * t;
                    q->pcmQueue.push_back(static_cast<int16_t>(v));
                }
                q->resampleFrac += step;
            }
            q->resampleFrac -= 1.0;
            q->resamplePrev[0] = cur[0];
            q->resamplePrev[1] = cur[1];
        }
    }
    q->playedGuestFrames += frames;
}

int32_t OhAudioAqWriteDataCb(void *, void *userData, void *buffer, int32_t length)
{
    if (!userData || !buffer || length <= 0) return 0;
    auto *q = static_cast<HmAudioQueue *>(userData);
    int16_t *dst = static_cast<int16_t *>(buffer);
    const size_t wantSamples = static_cast<size_t>(length) / sizeof(int16_t);
    size_t written = 0;
    bool notify = false;
    {
        std::lock_guard<std::mutex> lock(q->mtx);
        while (written < wantSamples) {
            const size_t avail = q->pcmQueue.size() > q->pcmRead ? (q->pcmQueue.size() - q->pcmRead) : 0;
            if (avail > 0) {
                const size_t take = std::min(avail, wantSamples - written);
                std::memcpy(dst + written, q->pcmQueue.data() + q->pcmRead, take * sizeof(int16_t));
                q->pcmRead += take;
                written += take;
                if (q->pcmRead >= q->pcmQueue.size()) {
                    q->pcmQueue.clear();
                    q->pcmRead = 0;
                }
                continue;
            }
            if (!q->running || q->paused || q->queued.empty()) {
                break;
            }
            CaAudioQueueBuffer *nextBuf = q->queued.front();
            q->queued.erase(q->queued.begin());
            AppendAqBufferPcmLocked(q, nextBuf);
            q->completed.push_back(nextBuf);
            notify = true;
        }
    }
    if (written < wantSamples) {
        std::memset(dst + written, 0, (wantSamples - written) * sizeof(int16_t));
    }
    if (notify) q->cv.notify_all();
    return 0;
}

void *AudioQueueCbThreadMain(void *arg)
{
    auto *q = static_cast<HmAudioQueue *>(arg);
    if (!q) return nullptr;
    for (;;) {
        CaAudioQueueBuffer *buf = nullptr;
        CaAudioQueueOutputCb cb = nullptr;
        void *ud = nullptr;
        {
            std::unique_lock<std::mutex> lock(q->mtx);
            q->cv.wait_for(lock, std::chrono::milliseconds(50), [&] {
                return q->stopFlag.load(std::memory_order_acquire) || !q->completed.empty();
            });
            if (q->stopFlag.load(std::memory_order_acquire) && q->completed.empty()) {
                q->cbThreadRunning.store(false, std::memory_order_release);
                q->cbThreadExited = true;
                return nullptr;
            }
            if (!q->completed.empty()) {
                buf = q->completed.front();
                q->completed.erase(q->completed.begin());
                cb = q->callback;
                ud = q->userData;
            }
        }
        if (buf && cb) {
            cb(ud, q, buf);
        }
    }
}

int32_t HookAudioQueueNewOutput(
    const CaAudioStreamBasicDescription *inFormat,
    CaAudioQueueOutputCb inCallbackProc,
    void *inUserData,
    void *,
    void *,
    uint32_t,
    void **outAQ)
{
    GuestX18Guard guard;
    if (!inFormat || !outAQ) return -50;
    auto *q = new HmAudioQueue();
    q->guestBegin = CurrentSession().g_guestBegin;
    q->format = *inFormat;
    q->callback = inCallbackProc;
    q->userData = inUserData;
    q->ohChannels = (inFormat->mChannelsPerFrame == 1) ? 1 : 2;
    {
        std::lock_guard<std::mutex> lock(gAudioQueuesMutex);
        gAudioQueues.insert(q);
    }
    *outAQ = q;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
        "AudioQueueNewOutput aq=%{public}p fmt=0x%{public}x rate=%{public}.0f ch=%{public}u bits=%{public}u flags=0x%{public}x",
        q, inFormat->mFormatID, inFormat->mSampleRate, inFormat->mChannelsPerFrame,
        inFormat->mBitsPerChannel, inFormat->mFormatFlags);
    return 0;
}

int32_t HookAudioQueueAllocateBuffer(void *inAQ, uint32_t inBufferByteSize, CaAudioQueueBuffer **outBuffer)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ) || !outBuffer || inBufferByteSize == 0) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    auto *buf = new CaAudioQueueBuffer {};
    buf->mAudioDataBytesCapacity = inBufferByteSize;
    buf->mAudioData = std::calloc(1, inBufferByteSize);
    if (!buf->mAudioData) {
        delete buf;
        return -108;
    }
    {
        std::lock_guard<std::mutex> lock(q->mtx);
        q->ownedBuffers.push_back(buf);
    }
    *outBuffer = buf;
    return 0;
}

int32_t HookAudioQueueAllocateBufferWithPacketDescriptions(
    void *inAQ, uint32_t inBufferByteSize, uint32_t inNumberPacketDescriptions, CaAudioQueueBuffer **outBuffer)
{
    const int32_t rc = HookAudioQueueAllocateBuffer(inAQ, inBufferByteSize, outBuffer);
    if (rc == 0 && outBuffer && *outBuffer && inNumberPacketDescriptions > 0) {
        (*outBuffer)->mPacketDescriptionCapacity = inNumberPacketDescriptions;
        (*outBuffer)->mPacketDescriptions = std::calloc(inNumberPacketDescriptions, 16);
    }
    return rc;
}

int32_t HookAudioQueueFreeBuffer(void *inAQ, CaAudioQueueBuffer *inBuffer)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ) || !inBuffer) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    {
        std::lock_guard<std::mutex> lock(q->mtx);
        auto it = std::find(q->ownedBuffers.begin(), q->ownedBuffers.end(), inBuffer);
        if (it == q->ownedBuffers.end()) return 0;
        q->ownedBuffers.erase(it);
    }
    std::free(inBuffer->mAudioData);
    std::free(inBuffer->mPacketDescriptions);
    delete inBuffer;
    return 0;
}

int32_t HookAudioQueueEnqueueBuffer(
    void *inAQ, CaAudioQueueBuffer *inBuffer, uint32_t, const void *)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ) || !inBuffer) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    static std::atomic<uint32_t> enqLogs {0};
    if (enqLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
            "AudioQueueEnqueueBuffer aq=%{public}p buf=%{public}p bytes=%{public}u",
            q, inBuffer, inBuffer->mAudioDataByteSize);
    }
    {
        std::lock_guard<std::mutex> lock(q->mtx);
        q->queued.push_back(inBuffer);
    }
    q->cv.notify_all();
    return 0;
}

int32_t HookAudioQueueStart(void *inAQ, const CaAudioTimeStamp *)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ)) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    q->paused = false;
    q->running = true;
    q->stopFlag.store(false, std::memory_order_release);

    if (q->cbThreadExited && q->callback) {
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
                q->cbThreadExited = false;
                q->cbThreadRunning.store(true, std::memory_order_release);
                void *guestTid = nullptr;
                SyncCurrentGuestX18();
                if (ptCreate(&guestTid, nullptr, &AudioQueueCbThreadMain, q) == 0) {
                    if (ptDetach && guestTid) {
                        SyncCurrentGuestX18();
                        ptDetach(guestTid);
                    }
                } else {
                    q->cbThreadRunning.store(false, std::memory_order_release);
                    q->cbThreadExited = true;
                }
            }
        }
    }

    int32_t genRes = -1, startRes = -1;
    auto &b = AudioBackend();
    b.EnsureLoaded();
    if (!q->ohRenderer && b.audioBuilderCreate && b.audioBuilderGenRenderer &&
        b.audioRendererStart && b.audioBuilderSetWriteCb) {
        void *builder = nullptr;
        if (b.audioBuilderCreate(&builder, 1 /* AUDIOSTREAM_TYPE_RENDERER */) == 0 && builder) {
            if (b.audioBuilderSetRate) b.audioBuilderSetRate(builder, q->ohRate);
            if (b.audioBuilderSetChannels) b.audioBuilderSetChannels(builder, q->ohChannels);
            if (b.audioBuilderSetFormat) b.audioBuilderSetFormat(builder, 1 /* AUDIOSTREAM_SAMPLE_S16LE */);
            if (b.audioBuilderSetRendererInfo) b.audioBuilderSetRendererInfo(builder, 2 /* AUDIOSTREAM_USAGE_MUSIC */);
            if (b.audioBuilderSetLatencyMode) b.audioBuilderSetLatencyMode(builder, 1 /* AUDIOSTREAM_LATENCY_MODE_FAST */);
            b.audioBuilderSetWriteCb(builder, OhAudioAqWriteDataCb, q);
            void *renderer = nullptr;
            genRes = b.audioBuilderGenRenderer(builder, &renderer);
            if (b.audioBuilderDestroy) b.audioBuilderDestroy(builder);
            if (genRes == 0 && renderer) {
                q->ohRenderer = renderer;
                startRes = b.audioRendererStart(renderer);
            }
        }
    } else if (q->ohRenderer && b.audioRendererStart) {
        startRes = b.audioRendererStart(q->ohRenderer);
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
        "AudioQueueStart aq=%{public}p rate=%{public}.0f ohRate=%{public}d ch=%{public}d gen=%{public}d start=%{public}d",
        q, q->format.mSampleRate, q->ohRate, q->ohChannels, genRes, startRes);
    return 0;
}

int32_t HookAudioQueuePause(void *inAQ)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ)) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    q->paused = true;
    auto &b = AudioBackend();
    if (q->ohRenderer && b.audioRendererPause) b.audioRendererPause(q->ohRenderer);
    return 0;
}

int32_t HookAudioQueueStop(void *inAQ, uint8_t)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ)) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    q->running = false;
    q->paused = false;
    q->stopFlag.store(true, std::memory_order_release);
    auto &b = AudioBackend();
    if (q->ohRenderer && b.audioRendererStop) b.audioRendererStop(q->ohRenderer);
    {
        std::lock_guard<std::mutex> lock(q->mtx);
        q->pcmQueue.clear();
        q->pcmRead = 0;
        for (auto *buf : q->queued) q->completed.push_back(buf);
        q->queued.clear();
    }
    q->cv.notify_all();
    return 0;
}

int32_t HookAudioQueueFlush(void *) { return 0; }

int32_t HookAudioQueueReset(void *inAQ)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ)) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    {
        std::lock_guard<std::mutex> lock(q->mtx);
        q->pcmQueue.clear();
        q->pcmRead = 0;
        q->queued.clear();
        q->playedGuestFrames = 0;
    }
    return 0;
}

int32_t HookAudioQueueDispose(void *inAQ, uint8_t)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ)) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    HookAudioQueueStop(inAQ, 1);
    auto &b = AudioBackend();
    if (q->ohRenderer && b.audioRendererRelease) {
        b.audioRendererRelease(q->ohRenderer);
        q->ohRenderer = nullptr;
    }
    {
        std::lock_guard<std::mutex> lock(gAudioQueuesMutex);
        gAudioQueues.erase(q);
    }
    for (auto *buf : q->ownedBuffers) {
        std::free(buf->mAudioData);
        std::free(buf->mPacketDescriptions);
        delete buf;
    }
    q->ownedBuffers.clear();
    delete q;
    return 0;
}

int32_t HookAudioQueueGetCurrentTime(void *inAQ, void *, CaAudioTimeStamp *outTimeStamp, uint8_t *)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ) || !outTimeStamp) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    std::memset(outTimeStamp, 0, sizeof(*outTimeStamp));
    outTimeStamp->mSampleTime = static_cast<double>(q->playedGuestFrames);
    outTimeStamp->mFlags = 1U; // kAudioTimeStampSampleTimeValid
    return 0;
}

int32_t HookAudioQueueGetProperty(void *inAQ, uint32_t inID, void *outData, uint32_t *ioDataSize)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ) || !outData || !ioDataSize) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    if (inID == kAqPropIsRunning && *ioDataSize >= 4) {
        const uint32_t v = (q->running && !q->paused) ? 1U : 0U;
        std::memcpy(outData, &v, 4);
        *ioDataSize = 4;
        return 0;
    }
    if (inID == kAqPropStreamDesc && *ioDataSize >= sizeof(q->format)) {
        std::memcpy(outData, &q->format, sizeof(q->format));
        *ioDataSize = sizeof(q->format);
        return 0;
    }
    if (inID == kAqPropCurrentLevelMeter && *ioDataSize >= 8) {
        std::memset(outData, 0, *ioDataSize);
        return 0;
    }
    return 0;
}

int32_t HookAudioQueueSetProperty(void *, uint32_t, const void *, uint32_t) { return 0; }

int32_t HookAudioQueueGetParameter(void *inAQ, uint32_t inParamID, float *outValue)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ) || !outValue) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    *outValue = (inParamID == 1U) ? q->volume : 0.0f;
    return 0;
}

int32_t HookAudioQueueSetParameter(void *inAQ, uint32_t inParamID, float inValue)
{
    GuestX18Guard guard;
    if (!IsHmAudioQueue(inAQ)) return -50;
    auto *q = static_cast<HmAudioQueue *>(inAQ);
    if (inParamID == 1U) q->volume = std::max(0.0f, std::min(inValue, 2.0f));
    return 0;
}

int32_t HookAudioQueueAddPropertyListener(void *, uint32_t, void *, void *) { return 0; }
int32_t HookAudioQueueRemovePropertyListener(void *, uint32_t, void *, void *) { return 0; }


} // namespace

bool InstallAvAudioPlayerHooks(GuestSceneCalls &calls)
{
    auto &ag = gAudioGuest.current();
    if (ag.avAudioPlayerInstalled) return false;
    if (void *avpCls = calls.getClass("AVAudioPlayer")) {
            SwizzleInstanceMethod(calls, avpCls, "initWithContentsOfURL:error:",
                reinterpret_cast<void *>(HookAvAudioPlayerInitWithUrl));
            SwizzleInstanceMethod(calls, avpCls, "initWithContentsOfURL:fileTypeHint:error:",
                reinterpret_cast<void *>(HookAvAudioPlayerInitWithUrlHint));
            SwizzleInstanceMethod(calls, avpCls, "initWithData:error:",
                reinterpret_cast<void *>(HookAvAudioPlayerInitWithData));
            SwizzleInstanceMethod(calls, avpCls, "initWithData:fileTypeHint:error:",
                reinterpret_cast<void *>(HookAvAudioPlayerInitWithDataHint));
            SwizzleInstanceMethod(calls, avpCls, "prepareToPlay",
                reinterpret_cast<void *>(HookAvAudioPlayerPrepareToPlay));
            SwizzleInstanceMethod(calls, avpCls, "play",
                reinterpret_cast<void *>(HookAvAudioPlayerPlay));
            SwizzleInstanceMethod(calls, avpCls, "pause",
                reinterpret_cast<void *>(HookAvAudioPlayerPause));
            SwizzleInstanceMethod(calls, avpCls, "stop",
                reinterpret_cast<void *>(HookAvAudioPlayerStop));
            SwizzleInstanceMethod(calls, avpCls, "isPlaying",
                reinterpret_cast<void *>(HookAvAudioPlayerIsPlaying));
            SwizzleInstanceMethod(calls, avpCls, "setVolume:",
                reinterpret_cast<void *>(HookAvAudioPlayerSetVolume));
            SwizzleInstanceMethod(calls, avpCls, "volume",
                reinterpret_cast<void *>(HookAvAudioPlayerVolume));
            SwizzleInstanceMethod(calls, avpCls, "setNumberOfLoops:",
                reinterpret_cast<void *>(HookAvAudioPlayerSetLoops));
            SwizzleInstanceMethod(calls, avpCls, "numberOfLoops",
                reinterpret_cast<void *>(HookAvAudioPlayerLoops));
            SwizzleInstanceMethod(calls, avpCls, "setDelegate:",
                reinterpret_cast<void *>(HookAvAudioPlayerSetDelegate));
            SwizzleInstanceMethod(calls, avpCls, "delegate",
                reinterpret_cast<void *>(HookAvAudioPlayerDelegate));
            SwizzleInstanceMethod(calls, avpCls, "setCurrentTime:",
                reinterpret_cast<void *>(HookAvAudioPlayerSetCurrentTime));
            SwizzleInstanceMethod(calls, avpCls, "dealloc",
                reinterpret_cast<void *>(HookAvAudioPlayerDealloc));
            ag.avAudioPlayerInstalled = true;
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosAudio",
                "Installed AVAudioPlayer -> OH_AVPlayer bridge");
    }
    return ag.avAudioPlayerInstalled;
}

size_t SetAvAudioPlayersPaused(uint64_t base, bool paused)
{
    std::vector<std::pair<void *, bool>> avActions;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        for (auto &kv : gAvPlayersByGuest) {
            HmAvAudioPlayer *p = kv.second;
            if (!p || p->guestBegin != base || !p->ohPlayer) continue;
            if (paused) {
                if (!p->pausedByBackground) {
                    p->pausedByBackground = true;
                    if (p->state == 3 /* PLAYING */) {
                        avActions.emplace_back(p->ohPlayer, false);
                    }
                }
            } else {
                if (p->pausedByBackground) {
                    p->pausedByBackground = false;
                    if (p->wantPlay && (p->state == 2 /* PREPARED */ || p->state == 4 /* PAUSED */)) {
                        avActions.emplace_back(p->ohPlayer, true);
                    }
                }
            }
        }
    }
    for (const auto &act : avActions) {
        if (act.second) {
            if (gOhAvPlayer.play) gOhAvPlayer.play(act.first);
        } else {
            if (gOhAvPlayer.pause) gOhAvPlayer.pause(act.first);
        }
    }
    return avActions.size();
}

void ResetAvAudioPlayersForGuest(uint64_t base)
{
    std::vector<HmAvAudioPlayer *> avToDelete;
    {
        std::lock_guard<std::mutex> lock(gAvPlayersMutex);
        for (auto it = gAvPlayersByGuest.begin(); it != gAvPlayersByGuest.end(); ) {
            HmAvAudioPlayer *p = it->second;
            if (!base || !p || p->guestBegin == base) {
                if (p) {
                    gAvPlayersByOh.erase(p->ohPlayer);
                    avToDelete.push_back(p);
                }
                it = gAvPlayersByGuest.erase(it);
            } else {
                ++it;
            }
        }
    }
    for (auto *p : avToDelete) {
        if (p->ohPlayer && gOhAvPlayer.stop) gOhAvPlayer.stop(p->ohPlayer);
        if (p->ohPlayer && gOhAvPlayer.release) gOhAvPlayer.release(p->ohPlayer);
        if (p->fd >= 0) ::close(p->fd);
        delete p;
    }
}

void RegisterAudioQueueGotHooks(
    std::unordered_map<uint64_t, void *> &patchMap,
    void *(*dlsymFn)(void *, const char *),
    void *rtldDefault)
{
    auto regAq = [&](const char *sym, void *hook) {
        if (void *p = dlsymFn(rtldDefault, sym)) {
            const uint64_t addr = hm_pac_strip_instruction(reinterpret_cast<uint64_t>(p));
            if (addr) patchMap[addr] = hook;
        }
    };
    regAq("AudioQueueNewOutput", reinterpret_cast<void *>(&HookAudioQueueNewOutput));
    regAq("AudioQueueAllocateBuffer", reinterpret_cast<void *>(&HookAudioQueueAllocateBuffer));
    regAq("AudioQueueAllocateBufferWithPacketDescriptions", reinterpret_cast<void *>(&HookAudioQueueAllocateBufferWithPacketDescriptions));
    regAq("AudioQueueFreeBuffer", reinterpret_cast<void *>(&HookAudioQueueFreeBuffer));
    regAq("AudioQueueEnqueueBuffer", reinterpret_cast<void *>(&HookAudioQueueEnqueueBuffer));
    regAq("AudioQueueStart", reinterpret_cast<void *>(&HookAudioQueueStart));
    regAq("AudioQueuePause", reinterpret_cast<void *>(&HookAudioQueuePause));
    regAq("AudioQueueStop", reinterpret_cast<void *>(&HookAudioQueueStop));
    regAq("AudioQueueFlush", reinterpret_cast<void *>(&HookAudioQueueFlush));
    regAq("AudioQueueReset", reinterpret_cast<void *>(&HookAudioQueueReset));
    regAq("AudioQueueDispose", reinterpret_cast<void *>(&HookAudioQueueDispose));
    regAq("AudioQueueGetCurrentTime", reinterpret_cast<void *>(&HookAudioQueueGetCurrentTime));
    regAq("AudioQueueGetProperty", reinterpret_cast<void *>(&HookAudioQueueGetProperty));
    regAq("AudioQueueSetProperty", reinterpret_cast<void *>(&HookAudioQueueSetProperty));
    regAq("AudioQueueGetParameter", reinterpret_cast<void *>(&HookAudioQueueGetParameter));
    regAq("AudioQueueSetParameter", reinterpret_cast<void *>(&HookAudioQueueSetParameter));
    regAq("AudioQueueAddPropertyListener", reinterpret_cast<void *>(&HookAudioQueueAddPropertyListener));
    regAq("AudioQueueRemovePropertyListener", reinterpret_cast<void *>(&HookAudioQueueRemovePropertyListener));
}

} // namespace hm::probe::kits::audio_internal
#endif
