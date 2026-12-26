#pragma once
#include <cstddef>
#include <cstdint>
#include <string>
#include <memory>
#include <vector>
struct HmCacheMemory;
struct HmTargetDescriptor;
struct HmObjcAotState;
struct HmObjcAotMapping;
struct HmLazyExecSegment;
struct HmSharedTextDataSlot;
struct HmSharedTextLayout;
struct HmCacheImage {
    std::shared_ptr<HmCacheMemory> memory;
    std::shared_ptr<HmObjcAotState> objc;
    uint8_t *base = nullptr;
    size_t span = 0;
    void *entry = nullptr;
    uint8_t *bootstrapBase = nullptr;
    size_t bootstrapSpan = 0;
    uint8_t *targetBase = nullptr;
    std::shared_ptr<const HmTargetDescriptor> target;
    uint8_t *stack = nullptr;
    size_t stackSize = 0;
    const char *executable = nullptr;
    const char *sysroot = nullptr;
    std::string dataRoot;
    uint64_t rebases = 0;
    uint64_t cacheFileDevice = 0, cacheFileInode = 0;
    bool dataPackRequired = false;
    bool liquidGlassEnabled = false;
    bool fullSimulatorRoot = false;
    bool sharedTextMode = false;
    uint8_t *privateDataBase = nullptr;
    size_t privateDataSize = 0;
    uint64_t nominalDataOffset = 0;
    int64_t dataDelta = 0;
    uint16_t tlsDeltaX18Offset = 0x0ff0;
    uint64_t sharedTextPrivateNominalStart = UINT64_MAX;
    uint64_t sharedTextPrivateNominalSpan = 0;
    std::vector<uint8_t> entitlementsXml;
    std::vector<uint8_t> entitlementsDer;
    std::string error;
};
void hm_set_shared_cache_overlay_library(const char *path);
// Caller serializes preparation and execution. Each launch restores data before
// signing cache pointers with this host process's PAC keys.
HmCacheImage hm_prepare_cache_image();
// The caller owns the full signed cache mapping. Private preparation never
// resets the legacy ObjC state. A build with bootstrap/target support requires
// independently owned bootstrap/target mappings before it can use this API.
// An ObjC AOT build also requires its own signed image/pools mapping.
// Target metadata arrays are borrowed; their library must remain loaded.
HmCacheImage hm_prepare_cache_view(uint8_t *cacheBase, uint8_t *bootstrapBase = nullptr,
    const HmTargetDescriptor *target = nullptr, const HmObjcAotMapping *objc = nullptr,
    const HmLazyExecSegment *lazyExec = nullptr, size_t lazyExecCount = 0);
// Discovers optional `sharedTextLayout` metadata in `package.json`.
// Returns false cleanly when absent (legacy ioscache fallback).
bool hm_try_load_shared_text_layout(const char *sysroot, HmSharedTextLayout &out);
// Prepares a Shared-TEXT cache view using the global immutable `sharedTextBase`
// and this virtual process's compact `privateDataSlot`.
HmCacheImage hm_prepare_shared_text_cache_view(uint8_t *sharedTextBase,
    const HmSharedTextDataSlot &privateDataSlot,
    const HmSharedTextLayout &layout,
    uint8_t *bootstrapBase = nullptr,
    const HmTargetDescriptor *target = nullptr,
    const HmObjcAotMapping *objc = nullptr,
    const HmLazyExecSegment *lazyExec = nullptr,
    size_t lazyExecCount = 0);
bool hm_guest_pac_is_stripped();
uint64_t hm_guest_sign_pointer(uint64_t value, uint64_t modifier, uint32_t key);
void hm_cache_set_data_cluster_pages(HmCacheImage &image, uint64_t pages);
void hm_cache_set_data_ephemeral_anon(HmCacheImage &image, bool ephemeral);
void hm_cache_set_data_foreground(HmCacheImage &image, bool foreground);
void hm_cache_set_record_hot_clusters(HmCacheImage &image, bool record);
bool hm_cache_adopt_prewarmed_pager(HmCacheImage &image, std::unique_ptr<class HmDataPager> pager);
std::unique_ptr<class HmDataPager> hm_build_prewarmed_pager(
    uint8_t *cacheBase, const std::string &sysroot, bool fullSimulatorRoot,
    size_t maxClusters, size_t &outWarmedClusters);
std::string hm_prepare_cache_dynamic_data(HmCacheImage &image);
std::string hm_prepare_cache_data(HmCacheImage &image);
bool hm_cache_exec_fault(const HmCacheImage *image, uint64_t address);
bool hm_cache_is_exec_addr(const HmCacheImage *image, uint64_t address);
bool hm_cache_try_redirect_shared_text_shifted_pc(const HmCacheImage *image, uint64_t faultAddr, uint64_t &outTargetPc, const uint64_t *hintPtrs = nullptr, size_t hintCount = 0);
bool hm_cache_data_fault(const HmCacheImage *image, uint64_t address);
bool hm_cache_translate_shared_text_private_addr(const HmCacheImage *image, uint64_t nominalAddr, uint64_t &compactAddr);
extern "C" uint64_t hm_shared_text_translate_ptr(uint64_t nominalAddr, const HmCacheImage *cache) noexcept;
extern "C" uint64_t hm_shared_text_compact_to_nominal_ptr(uint64_t compactAddr, const HmCacheImage *cache) noexcept;
uint64_t hm_cache_data_pages(const HmCacheImage *image = nullptr);
const char *hm_cache_data_error(const HmCacheImage *image = nullptr);
extern "C" uint32_t hm_guest_resolve_file_id(const void *context, uint64_t device,
    uint64_t inode, uint8_t *path, size_t *size);
bool hm_bootstrap_rebase_witness(const HmCacheImage &image);
std::string hm_prepare_commpage();
extern "C" uint32_t hm_cache_vm_protect(const void *context, uint64_t address,
    uint64_t size, uint32_t setMaximum, uint32_t protection);
extern "C" uint32_t hm_guest_getentropy(const void *context, uint64_t address, uint64_t size);
extern "C" uint32_t hm_guest_copy_out(const void *context, uint64_t address, const uint8_t *bytes, size_t size);
extern "C" uint32_t hm_guest_copy_in(const void *context, uint64_t address, uint8_t *bytes, size_t size);
// Reports whether the guest range is writable in the current guest view.
extern "C" bool hm_guest_range_writable(const void *context, uint64_t address, uint64_t size);
extern "C" uint32_t hm_guest_clock(const void *context, uint32_t continuous, uint64_t *value);
extern "C" uint32_t hm_guest_vm_map(const void *context, uint64_t *addressPointer,
    uint64_t size, uint64_t mask, uint32_t flags, uint32_t protection);
extern "C" uint32_t hm_guest_map_file(const void *context, uint64_t *address, uint64_t size,
    uint32_t protection, uint32_t flags, int32_t descriptor, uint64_t offset);
extern "C" uint32_t hm_guest_vm_deallocate(const void *context, uint64_t address, uint64_t size);
extern "C" uint32_t hm_guest_vm_reallocate(const void *context, uint64_t source,
    uint64_t sourceSize, uint64_t *destination, uint64_t destinationSize,
    uint64_t mask, uint32_t options, uint32_t flags);
