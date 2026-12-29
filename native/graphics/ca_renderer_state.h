#pragma once
#include <array>
#include <atomic>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <mutex>
#include <set>
#include <string>
#include <unordered_map>
#include <vector>

// These addresses belong to one Apple address space. Host GPU handles may
// retain shared backend objects, but their guest wrappers must never cross it.
namespace hm::graphics {
struct ObjcMethodDescription {
    void *name;
    const char *types;
};

struct RuntimeApi {
    void *(*objc_getClass)(const char *) = nullptr;
    void *(*objc_allocateClassPair)(void *, const char *, size_t) = nullptr;
    void (*objc_registerClassPair)(void *) = nullptr;
    bool (*class_addMethod)(void *, void *, void *, const char *) = nullptr;
    bool (*class_addProtocol)(void *, void *) = nullptr;
    bool (*class_conformsToProtocol)(void *, void *) = nullptr;
    void *(*object_getClass)(void *) = nullptr;
    const char *(*class_getName)(void *) = nullptr;
    void *(*class_getSuperclass)(void *) = nullptr;
    void *(*class_getInstanceMethod)(void *, void *) = nullptr;
    void *(*sel_registerName)(const char *) = nullptr;
    const char *(*sel_getName)(void *) = nullptr;
    void *(*class_getMethodImplementation)(void *, void *) = nullptr;
    bool (*class_respondsToSelector)(void *, void *) = nullptr;
    const char *(*method_getTypeEncoding)(void *) = nullptr;
    void *(*method_setImplementation)(void *, void *) = nullptr;
    void *(*objc_getProtocol)(const char *) = nullptr;
    void **(*objc_copyProtocolList)(unsigned *) = nullptr;
    const char *(*protocol_getName)(void *) = nullptr;
    ObjcMethodDescription (*protocol_getMethodDescription)(void *, void *, bool, bool) = nullptr;
    void (*guest_free)(void *) = nullptr;
    void *(*object_dispose)(void *) = nullptr;
    void *(*block_copy)(const void *) = nullptr;
    void (*block_release)(const void *) = nullptr;
    void *stackBlockClass = nullptr;
    void *(*dlopen)(const char *, int) = nullptr;
    void *(*dlsym)(void *, const char *) = nullptr;
};

struct CGPoint { double x, y; };
struct CGSize { double width, height; };
struct CGRect { CGPoint origin; CGSize size; };
struct CATransform3D { double m[16]; };

enum class FacadeKind {
    Device, Texture, Queue, CommandBuffer, Library, Function, Pipeline, Buffer, RenderEncoder,
    Sampler, BlitEncoder, DepthStencil, ComputePipeline, ComputeEncoder, Heap, Count
};
constexpr size_t kFacadeCount = static_cast<size_t>(FacadeKind::Count);

struct RenderGeometry {
    double scaleX = 1, scaleY = 1;
    uint32_t width = 0, height = 0;
};
struct HandleEntry {
    FacadeKind kind;
    uint64_t handle;
    uint64_t protectionOptions = 0;
    void *label = nullptr;
    void *parent = nullptr;
    std::vector<uint32_t> responsibleTaskIds {};
    RenderGeometry geometry {};
    uint64_t commitSequence = 0;
    bool committed = false, completionRetain = false;
    bool hasCompletionHandler = false;
    bool scheduledNotified = false, completedNotified = false;
    std::vector<void *> presentDrawables {};
    // Keep layout identical in every translation unit that owns a facade.
    uint64_t snapshotTarget = 0;
    bool snapshotPipeline = false;
    bool slot31Bound = false;
    std::array<void *, 3> auditVertexBuffers {};
    std::array<uint64_t, 3> auditVertexOffsets {};
    std::array<char, 128> auditPipelineName {};
    std::array<uint64_t, 32> auditFragmentTextures {};
    uint64_t auditTargetHandle = 0;
    uint64_t auditTargetWidth = 0, auditTargetHeight = 0;
    std::array<double, 6> originalViewport {0, 0, 0, 0, 0, 1};
    bool auditPositions = false;
    uint8_t glassId = 0;
    uint32_t iosurfaceId = 0;
    void *iosurface = nullptr;
    uint64_t iosurfacePlane = 0;
    void *parentBuffer = nullptr;
    uint64_t bufferOffset = 0;
    uint64_t bufferBytesPerRow = 0;
    // Live CPU backing pointer for MTLDevice newBufferWithBytesNoCopy:length:options:deallocator:
    // (and any linear MTLTexture / texture view created over it) so QuartzCore CABackingStore
    // double-buffered Shmem redraws (e.g. Clock Stopwatch digits) sync into the VkBuffer before GPU read.
    void *noCopyPtr = nullptr;
    uint64_t noCopyLen = 0;
    uint64_t noCopyBufHandle = 0;
    uint64_t noCopyCopyOffset = 0;
    uint64_t noCopyCopyLen = 0;
    void *parentTexture = nullptr;
    uint64_t parentRelativeLevel = 0;
    uint64_t parentRelativeSlice = 0;
    uint64_t computeDispatchType = 0;
    std::vector<uint32_t> writtenIosurfaceIds {};
};

struct EntryPoints {
    void *(*copyAllDevices)() = nullptr;
    void (*addDevice)(void *) = nullptr;
    void *(*createDefaultDevice)() = nullptr;
    void *(*createColor)(double, double, double, double) = nullptr;
    void (*releaseColor)(void *) = nullptr;
    void *(*dataProviderCreateWithData)(void *, const void *, size_t, void *) = nullptr;
    void (*dataProviderRelease)(void *) = nullptr;
    void *(*colorSpaceCreateDeviceRGB)() = nullptr;
    void (*colorSpaceRelease)(void *) = nullptr;
    void *(*imageCreate)(size_t, size_t, size_t, size_t, size_t, void *, uint32_t,
        void *, const double *, bool, int) = nullptr;
    void (*imageRelease)(void *) = nullptr;
    double (*currentMediaTime)() = nullptr;
    void *(*createGraphicsFontWithDataProvider)(void *) = nullptr;
    void *(*createFontWithGraphicsFont)(void *, double, const void *, void *) = nullptr;
    bool (*getGlyphsForCharacters)(void *, const uint16_t *, uint16_t *, int64_t) = nullptr;
    void (*releaseCF)(void *) = nullptr;
    void *rendererQueueKey = nullptr;
    void *nearestFilter = nullptr;
    void *ctFontAttributeName = nullptr;
    void *ctForegroundColorAttributeName = nullptr;
    void *(*createBitmapContext)(void *, size_t, size_t, size_t, size_t, void *, uint32_t) = nullptr;
    void (*contextSetFillColor)(void *, void *) = nullptr;
    void (*contextFillRect)(void *, CGRect) = nullptr;
    void (*contextSetTextDrawingMode)(void *, int32_t) = nullptr;
    void (*contextSetShouldAntialias)(void *, bool) = nullptr;
    void (*contextSetShouldSmoothFonts)(void *, bool) = nullptr;
    void (*contextSetTextPosition)(void *, double, double) = nullptr;
    void *(*createLineWithAttributedString)(void *) = nullptr;
    void (*lineDraw)(void *, void *) = nullptr;
    void *(*bitmapContextCreateImage)(void *) = nullptr;
    void (*notifyScheduled)(void *, void *, uint64_t, uint64_t, void *) = nullptr;
    void (*notifyCompleted)(void *, void *, uint64_t, uint64_t, void *) = nullptr;
    void (*addCompletedHandler)(void *, void *, void *) = nullptr;
};

// Used only on the guest render thread; atomics below expose read-only counters
// to host diagnostics. No host destructor may message these guest objects.
struct LayerRenderTarget {
    void *renderer = nullptr, *texture = nullptr, *textureAlt = nullptr, *queue = nullptr;
    void *root = nullptr, *context = nullptr;
    uint32_t width = 0, height = 0, pingPong = 0;
    double logicalWidth = 0, logicalHeight = 0;
    std::atomic<bool> busy {false}, poisoned {false};
    std::atomic<uint64_t> rendererCreates {0}, textureCreates {0}, frames {0};
    std::atomic<uint64_t> fencesCreated {0}, fencesReleased {0};
    // Fence of the frame that was rendered last. The next frame waits for
    // it, copies the finished image and only then renders the new frame,
    // so the guest main thread never waits for the GPU in the middle of a
    // frame. Zero when no frame is pending.
    uint64_t pendingFence = 0;
};

struct BackingRasterState {
    struct Target { void *context = nullptr; size_t width = 0, height = 0; uint64_t used = 0; };
    std::array<Target, 16> targets {};
    uint64_t epoch = 0, backingStoreType = 0;
    bool attempted = false, ready = false;
    void *colorSpace = nullptr;
    uint64_t (*typeID)(void *) = nullptr;
    void *(*describeType)(uint64_t) = nullptr;
    void (*release)(void *) = nullptr;
    void *(*createColorSpace)() = nullptr;
    void *(*createContext)(void *, size_t, size_t, size_t, size_t, void *, uint32_t) = nullptr;
    void *(*createImage)(void *) = nullptr;
    void *(*data)(void *) = nullptr;
    void (*save)(void *) = nullptr, (*restore)(void *) = nullptr;
    void (*clear)(void *, CGRect) = nullptr;
    void (*scale)(void *, double, double) = nullptr, (*translate)(void *, double, double) = nullptr;
    std::atomic<uint64_t> conversions {0}, contextCreates {0}, lastPixelHash {0};
};

struct RoundedTrackFrame {
    void *source = nullptr, *installed = nullptr;
    CGRect bounds {}, spriteFrame {};
    double scale = 0, radius = 0;
    uint64_t generation = 0;
};

struct MetalDrawableEntry {
    void *texture = nullptr;
    void *layer = nullptr;
    uint32_t width = 0, height = 0;
    uint64_t pixelFormat = 80;
    uint64_t drawableId = 0;
    bool presented = false;
    void *associatedSkiaSurface = nullptr;
    bool waitingForCompletion = false;
    double presentedTime = 0.0;
};

struct PendingMetalLayerFrame {
    void *layer = nullptr;
    std::vector<uint8_t> pixels;
    uint32_t width = 0, height = 0;
};

struct RendererSessionState {
    LayerRenderTarget layerTarget;
    BackingRasterState backingRaster;
    std::unordered_map<void *, RoundedTrackFrame> roundedTrackFrames;
    std::mutex metalLayerMutex;
    std::unordered_map<void *, MetalDrawableEntry> metalDrawables;
    std::unordered_map<void *, PendingMetalLayerFrame> pendingMetalFrames;
    struct MetalLayerTexturePool {
        uint32_t width = 0;
        uint32_t height = 0;
        uint64_t pixelFormat = 0;
        void *textures[4] {nullptr, nullptr, nullptr, nullptr};
        uint32_t nextIndex = 0;
    };
    std::unordered_map<void *, MetalLayerTexturePool> metalTexturePools;
    void *metalDrawableClass = nullptr;
    bool metalLayerBridgeReady = false;
    std::atomic<uint64_t> metalDrawableIdSeq {0};
    std::atomic<uint64_t> metalLayerPresentCount {0};
    uint64_t metalDirectQueue = 0;
    uint64_t lastOverlayReadbackNs = 0;
    void *(*cfDataCreate)(void *, const uint8_t *, int64_t) = nullptr;
    void *(*cgDataProviderCreateWithCFData)(void *) = nullptr;
    void (*cfRelease)(void *) = nullptr;
    std::atomic<uint64_t> imageOrientationConversions {0};
    bool walkCheckedPresentationModifiers = false;
    bool hasPresentationModifiers = true;
    RuntimeApi runtime;
    bool runtimeReady = false, facadesReady = false, entriesReady = false;
    bool defaultDeviceAdded = false;
    bool scene1Ready = false, scene3Ready = false;
    std::string runtimeError;
    std::mutex runtimeMutex, facadeMutex, selectorMutex, handleMutex;
    std::recursive_mutex cbDrainMutex;
    std::mutex cbCompleteMutex;
    std::condition_variable cbCompleteCv;
    uint64_t cbCompleteNotifySeq = 0;
    std::atomic<bool> cbCompleteThreadStarted {false};
    std::atomic<bool> cbCompleteThreadStop {false};
    std::set<std::string> seenSelectors;
    std::vector<std::string> unimplementedSelectors;
    std::array<void *, kFacadeCount> facadeClasses {};
    std::unordered_map<void *, HandleEntry> handles;
    EntryPoints entries;
    void *registeredDevice = nullptr, *defaultDevice = nullptr;
    uint64_t fallbackRenderPipeline = 0;
    uint64_t devicesBeforeRegistration = 0;
    std::atomic<uint64_t> commandBufferDisposals {0};
    std::atomic<uint64_t> commandBufferCommitSequence {0};
    std::atomic<uint64_t> scheduledNotifications {0}, completedNotifications {0};
    std::atomic<uint64_t> textureCreationAudits {0};
    std::atomic<uint64_t> resourceHeapQueries {0};
    std::atomic<uint64_t> completedHandlerRegistrations {0}, scheduledHandlerRegistrations {0};
    std::atomic<uint64_t> completedHandlerInvocations {0}, scheduledHandlerInvocations {0};
    std::atomic<uint64_t> completedHandlerDisposals {0}, scheduledHandlerDisposals {0};
    std::atomic<uint64_t> handlerAuditSelfTestsPassed {0};
    std::atomic<uint64_t> completedCallbacksWithoutHandle {0}, completedCallbacksWithCompletedHandle {0};
    std::atomic<uint64_t> textureSizeQueries {0}, textureSizeLast {0}, deviceSizeQueries {0}, deviceSizeLast {0};
};
} // namespace hm::graphics
