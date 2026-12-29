// Metal ObjC ABI bridge — MTLLibrary, MTLFunction, MTLBuffer, MTLTexture & Reflection.

#include "metal_objc_bridge_internal.h"

namespace hm::graphics::metal_bridge {

// ---- MTLRenderPipelineReflection / MTLArgument / MTLStructType / MTLStructMember / MTLArrayType ----
struct ReflArgData {
    std::string name;
    uint64_t bindingType = 0;
    uint64_t access = 0;
    uint64_t index = 0;
    bool isUsed = false;
    bool isArgument = false;
    bool isDepthTexture = false;
    uint64_t bufferAlignment = 0;
    uint64_t bufferDataSize = 0;
    uint64_t bufferDataType = 0;
    uint64_t textureType = 0;
    uint64_t textureDataType = 0;
    uint64_t arrayLength = 1;
    uint64_t tgAlignment = 0;
    uint64_t tgDataSize = 0;
    void *structTypeObj = nullptr;
};
struct ReflMemberData {
    std::string name;
    uint64_t offset = 0;
    uint64_t dataType = 0;
    uint64_t argumentIndex = 0;
    void *structTypeObj = nullptr;
    void *arrayTypeObj = nullptr;
};
struct ReflStructData {
    void *membersArray = nullptr;
    std::vector<std::pair<std::string, void *>> byName;
};
struct ReflArrayData {
    uint64_t elementType = 0;
    uint64_t arrayLength = 0;
    uint64_t stride = 0;
    void *elemStructObj = nullptr;
    void *elemArrayObj = nullptr;
};
struct ReflPipeData {
    void *vertexArgs = nullptr;
    void *fragmentArgs = nullptr;
    void *tileArgs = nullptr;
};

static std::mutex g_reflMutex;
static std::unordered_map<void *, ReflPipeData> g_reflPipes;
static std::unordered_map<void *, ReflArgData> g_reflArgs;
static std::unordered_map<void *, ReflStructData> g_reflStructs;
static std::unordered_map<void *, ReflMemberData> g_reflMembers;
static std::unordered_map<void *, ReflArrayData> g_reflArrays;

static void *BuildReflArrayObj(uint64_t arrHandle);
static void *BuildReflStructObj(uint64_t stHandle);

static void *MakeNsArray(const std::vector<void *> &items) {
    void *cls = Cls("NSArray");
    if (!cls) return nullptr;
    if (items.empty()) return Msg<void *>(cls, "array");
    return Msg<void *>(cls, "arrayWithObjects:count:", items.data(), static_cast<uint64_t>(items.size()));
}

static void *BuildReflArrayObj(uint64_t arrHandle) {
    if (!arrHandle) return nullptr;
    HmMetalArrayTypeInfo info {};
    const uint64_t ok = hm_metal_objc_array_type_info(arrHandle, &info);
    hm_metal_objc_array_type_release(arrHandle);
    if (!ok) return nullptr;
    void *cls = Cls("HMRealMetalArrayType");
    if (!cls) return nullptr;
    void *obj = Msg<void *>(cls, "alloc");
    if (!obj) return nullptr;
    ReflArrayData data {};
    data.elementType = info.element_type;
    data.arrayLength = info.array_length;
    data.stride = info.stride;
    data.elemStructObj = BuildReflStructObj(info.elem_struct_handle);
    data.elemArrayObj = BuildReflArrayObj(info.elem_array_handle);
    if (data.elemStructObj) Msg<void *>(data.elemStructObj, "retain");
    if (data.elemArrayObj) Msg<void *>(data.elemArrayObj, "retain");
    std::lock_guard<std::mutex> lock(g_reflMutex);
    g_reflArrays[obj] = data;
    return obj;
}

static void *BuildReflStructObj(uint64_t stHandle) {
    if (!stHandle) return nullptr;
    const uint64_t count = hm_metal_objc_struct_member_count(stHandle);
    void *mCls = Cls("HMRealMetalStructMember");
    void *sCls = Cls("HMRealMetalStructType");
    if (!mCls || !sCls) {
        hm_metal_objc_struct_type_release(stHandle);
        return nullptr;
    }
    std::vector<void *> memberObjs;
    std::vector<std::pair<std::string, void *>> byName;
    memberObjs.reserve(count);
    for (uint64_t i = 0; i < count; ++i) {
        HmMetalStructMemberInfo mi {};
        if (!hm_metal_objc_struct_member_info(stHandle, i, &mi)) continue;
        void *mObj = Msg<void *>(mCls, "alloc");
        if (!mObj) continue;
        ReflMemberData md {};
        if (mi.name_ptr && mi.name_len) md.name.assign(reinterpret_cast<const char *>(mi.name_ptr), mi.name_len);
        md.offset = mi.offset;
        md.dataType = mi.data_type;
        md.argumentIndex = mi.argument_index;
        md.structTypeObj = BuildReflStructObj(mi.struct_handle);
        md.arrayTypeObj = BuildReflArrayObj(mi.array_handle);
        if (md.structTypeObj) Msg<void *>(md.structTypeObj, "retain");
        if (md.arrayTypeObj) Msg<void *>(md.arrayTypeObj, "retain");
        {
            std::lock_guard<std::mutex> lock(g_reflMutex);
            g_reflMembers[mObj] = md;
        }
        byName.emplace_back(md.name, mObj);
        memberObjs.push_back(mObj);
    }
    hm_metal_objc_struct_type_release(stHandle);
    void *sObj = Msg<void *>(sCls, "alloc");
    if (!sObj) return nullptr;
    void *arr = MakeNsArray(memberObjs);
    if (arr) Msg<void *>(arr, "retain");
    for (void *mObj : memberObjs) (void)Msg<void *>(mObj, "release");
    std::lock_guard<std::mutex> lock(g_reflMutex);
    g_reflStructs[sObj] = ReflStructData { arr, std::move(byName) };
    return sObj;
}

static void *BuildReflStageArray(uint64_t reflHandle, uint32_t stage) {
    const uint64_t count = hm_metal_objc_reflection_binding_count(reflHandle, stage);
    void *aCls = Cls("HMRealMetalArgument");
    std::vector<void *> argObjs;
    if (aCls) {
        argObjs.reserve(count);
        for (uint64_t i = 0; i < count; ++i) {
            HmMetalBindingInfo bi {};
            if (!hm_metal_objc_reflection_binding_info(reflHandle, stage, i, &bi)) continue;
            void *aObj = Msg<void *>(aCls, "alloc");
            if (!aObj) continue;
            ReflArgData ad {};
            if (bi.name_ptr && bi.name_len) ad.name.assign(reinterpret_cast<const char *>(bi.name_ptr), bi.name_len);
            ad.bindingType = bi.binding_type;
            ad.access = bi.access;
            ad.index = bi.index;
            ad.isUsed = bi.is_used != 0;
            ad.isArgument = bi.is_argument != 0;
            ad.isDepthTexture = bi.is_depth_texture != 0;
            ad.bufferAlignment = bi.buffer_alignment;
            ad.bufferDataSize = bi.buffer_data_size;
            ad.bufferDataType = bi.buffer_data_type;
            ad.textureType = bi.texture_type;
            ad.textureDataType = bi.texture_data_type;
            ad.arrayLength = bi.array_length ? bi.array_length : 1;
            ad.tgAlignment = bi.tg_alignment;
            ad.tgDataSize = bi.tg_data_size;
            ad.structTypeObj = BuildReflStructObj(bi.struct_handle);
            if (ad.structTypeObj) Msg<void *>(ad.structTypeObj, "retain");
            {
                std::lock_guard<std::mutex> lock(g_reflMutex);
                g_reflArgs[aObj] = std::move(ad);
            }
            argObjs.push_back(aObj);
        }
    }
    void *arr = MakeNsArray(argObjs);
    if (arr) Msg<void *>(arr, "retain");
    for (void *aObj : argObjs) (void)Msg<void *>(aObj, "release");
    return arr;
}

void *BuildRenderPipelineReflectionObj(uint64_t pipeHandle) {
    if (!pipeHandle) return nullptr;
    const uint64_t reflH = hm_metal_objc_render_pipeline_compiled_reflection(pipeHandle);
    if (!reflH) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
            "compiled_reflection FAILED pid=%{public}u err=%{public}s",
            CurrentPid(), LastRustError().c_str());
        return nullptr;
    }
    void *rCls = Cls("HMRealMetalRenderPipelineReflection");
    if (!rCls) {
        hm_metal_objc_reflection_release(reflH);
        return nullptr;
    }
    void *obj = Msg<void *>(rCls, "alloc");
    if (!obj) {
        hm_metal_objc_reflection_release(reflH);
        return nullptr;
    }
    ReflPipeData pd {};
    pd.vertexArgs = BuildReflStageArray(reflH, 0);
    pd.fragmentArgs = BuildReflStageArray(reflH, 1);
    pd.tileArgs = BuildReflStageArray(reflH, 2);
    hm_metal_objc_reflection_release(reflH);
    {
        std::lock_guard<std::mutex> lock(g_reflMutex);
        g_reflPipes[obj] = pd;
    }
    return obj;
}

void *ReflPipeVertexArgs(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflPipes.find(self); return it != g_reflPipes.end() ? it->second.vertexArgs : MakeNsArray({}); }
void *ReflPipeFragmentArgs(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflPipes.find(self); return it != g_reflPipes.end() ? it->second.fragmentArgs : MakeNsArray({}); }
void *ReflPipeTileArgs(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflPipes.find(self); return it != g_reflPipes.end() ? it->second.tileArgs : MakeNsArray({}); }
void ReflPipeDealloc(void *self, void *) {
    ReflPipeData pd {};
    { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflPipes.find(self); if (it != g_reflPipes.end()) { pd = it->second; g_reflPipes.erase(it); } }
    if (pd.vertexArgs) (void)Msg<void *>(pd.vertexArgs, "release");
    if (pd.fragmentArgs) (void)Msg<void *>(pd.fragmentArgs, "release");
    if (pd.tileArgs) (void)Msg<void *>(pd.tileArgs, "release");
    if (R().runtime.object_dispose) R().runtime.object_dispose(self);
}
void *ReflArgName(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return NsString(it != g_reflArgs.end() ? it->second.name.c_str() : ""); }
uint64_t ReflArgType(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.bindingType : 0; }
uint64_t ReflArgAccess(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.access : 0; }
uint64_t ReflArgIndex(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.index : 0; }
bool ReflArgActive(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() && it->second.isUsed; }
bool ReflArgIsArg(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() && it->second.isArgument; }
uint64_t ReflArgBufAlign(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.bufferAlignment : 0; }
uint64_t ReflArgBufSize(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.bufferDataSize : 0; }
uint64_t ReflArgBufType(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.bufferDataType : 0; }
void *ReflArgBufStruct(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.structTypeObj : nullptr; }
uint64_t ReflArgTexType(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.textureType : 0; }
uint64_t ReflArgTexDataType(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.textureDataType : 0; }
bool ReflArgIsDepthTex(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() && it->second.isDepthTexture; }
uint64_t ReflArgArrayLen(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.arrayLength : 1; }
uint64_t ReflArgTgAlign(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.tgAlignment : 0; }
uint64_t ReflArgTgSize(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); return it != g_reflArgs.end() ? it->second.tgDataSize : 0; }
void ReflArgDealloc(void *self, void *) {
    void *stObj = nullptr;
    { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArgs.find(self); if (it != g_reflArgs.end()) { stObj = it->second.structTypeObj; g_reflArgs.erase(it); } }
    if (stObj) (void)Msg<void *>(stObj, "release");
    if (R().runtime.object_dispose) R().runtime.object_dispose(self);
}
void *ReflStructMembers(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflStructs.find(self); return it != g_reflStructs.end() ? it->second.membersArray : MakeNsArray({}); }
void *ReflStructMemberByName(void *self, void *, void *nameNs) {
    const std::string name = FromNsString(nameNs);
    std::lock_guard<std::mutex> l(g_reflMutex);
    auto it = g_reflStructs.find(self);
    if (it == g_reflStructs.end()) return nullptr;
    for (const auto &kv : it->second.byName) if (kv.first == name) return kv.second;
    return nullptr;
}
uint64_t ReflStructDataType(void *, void *) { return 1; } // MTLDataTypeStruct
void ReflStructDealloc(void *self, void *) {
    void *arr = nullptr;
    { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflStructs.find(self); if (it != g_reflStructs.end()) { arr = it->second.membersArray; g_reflStructs.erase(it); } }
    if (arr) (void)Msg<void *>(arr, "release");
    if (R().runtime.object_dispose) R().runtime.object_dispose(self);
}
void *ReflMemberName(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflMembers.find(self); return NsString(it != g_reflMembers.end() ? it->second.name.c_str() : ""); }
uint64_t ReflMemberOffset(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflMembers.find(self); return it != g_reflMembers.end() ? it->second.offset : 0; }
uint64_t ReflMemberDataType(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflMembers.find(self); return it != g_reflMembers.end() ? it->second.dataType : 0; }
uint64_t ReflMemberArgIdx(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflMembers.find(self); return it != g_reflMembers.end() ? it->second.argumentIndex : 0; }
void *ReflMemberStruct(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflMembers.find(self); return it != g_reflMembers.end() ? it->second.structTypeObj : nullptr; }
void *ReflMemberArray(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflMembers.find(self); return it != g_reflMembers.end() ? it->second.arrayTypeObj : nullptr; }
void ReflMemberDealloc(void *self, void *) {
    void *s = nullptr, *a = nullptr;
    { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflMembers.find(self); if (it != g_reflMembers.end()) { s = it->second.structTypeObj; a = it->second.arrayTypeObj; g_reflMembers.erase(it); } }
    if (s) (void)Msg<void *>(s, "release");
    if (a) (void)Msg<void *>(a, "release");
    if (R().runtime.object_dispose) R().runtime.object_dispose(self);
}
uint64_t ReflArrayElemType(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArrays.find(self); return it != g_reflArrays.end() ? it->second.elementType : 0; }
uint64_t ReflArrayLen(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArrays.find(self); return it != g_reflArrays.end() ? it->second.arrayLength : 0; }
uint64_t ReflArrayStride(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArrays.find(self); return it != g_reflArrays.end() ? it->second.stride : 0; }
void *ReflArrayElemStruct(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArrays.find(self); return it != g_reflArrays.end() ? it->second.elemStructObj : nullptr; }
void *ReflArrayElemArray(void *self, void *) { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArrays.find(self); return it != g_reflArrays.end() ? it->second.elemArrayObj : nullptr; }
uint64_t ReflArrayDataType(void *, void *) { return 2; } // MTLDataTypeArray
void ReflArrayDealloc(void *self, void *) {
    void *s = nullptr, *a = nullptr;
    { std::lock_guard<std::mutex> l(g_reflMutex); auto it = g_reflArrays.find(self); if (it != g_reflArrays.end()) { s = it->second.elemStructObj; a = it->second.elemArrayObj; g_reflArrays.erase(it); } }
    if (s) (void)Msg<void *>(s, "release");
    if (a) (void)Msg<void *>(a, "release");
    if (R().runtime.object_dispose) R().runtime.object_dispose(self);
}

// ============================================================================
// MTLLibrary & MTLFunction
// ============================================================================
void *LibraryFunctionNames(void *, void *) {
    void *arrCls = Cls("NSArray");
    return arrCls ? Msg<void *>(arrCls, "array") : nullptr;
}

int64_t LibraryType(void *, void *) { return 0; }

void *LibraryNewFunction(void *self, void *, void *nameNs) {
    const std::string name = FromNsString(nameNs);
    if (name.empty()) return nullptr;
    const uint64_t h = hm_metal_objc_library_new_function(HandleOf(self), name.c_str());
    if (!h) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
            "LibraryNewFunction FAILED pid=%{public}u name=%{public}s",
            CurrentPid(), name.c_str());
    }
    return MakeFacade(FacadeKind::Function, h, self);
}

// ---- Clean MTLFunctionConstantValues public-API recorder ----
struct RecordedConstant {
    bool useIndex = true;
    uint64_t index = 0;
    std::string name;
    uint64_t dataType = 0;
    std::vector<uint8_t> bytes;
};
struct ConstHookOrig {
    void (*setIdx)(void *, void *, const void *, uint64_t, uint64_t) = nullptr;
    void (*setRange)(void *, void *, const void *, uint64_t, NSRange) = nullptr;
    void (*setName)(void *, void *, const void *, uint64_t, void *) = nullptr;
    void (*reset)(void *, void *) = nullptr;
    void *(*copy)(void *, void *, void *) = nullptr;
    void (*dealloc)(void *, void *) = nullptr;
};
std::mutex gConstValsMutex;
std::unordered_map<void *, std::vector<RecordedConstant>> gConstValsMap;
std::unordered_map<uint32_t, ConstHookOrig> gConstHookOrigs;

ConstHookOrig GetConstOrig() {
    std::lock_guard<std::mutex> lock(gConstValsMutex);
    auto it = gConstHookOrigs.find(CurrentPid());
    return it != gConstHookOrigs.end() ? it->second : ConstHookOrig{};
}

size_t MtlDataTypeSize(uint64_t t) {
    switch (t) {
        case 53: case 45: case 49: return 1; // Bool, Char, UChar
        case 54: case 46: case 50: case 37: case 41: case 16: return 2; // *2(1B), Short, UShort, Half
        case 55: case 47: case 51: return 3; // *3(1B)
        case 56: case 48: case 52: case 38: case 42: case 17: case 29: case 33: case 3: return 4; // *4(1B), *2(2B), Int, UInt, Float
        case 39: case 43: case 18: return 6; // *3(2B)
        case 40: case 44: case 19: case 30: case 34: case 4: case 121: case 122: return 8; // *4(2B), *2(4B), Long, ULong
        case 31: case 35: case 5: return 12; // *3(4B)
        case 32: case 36: case 6: case 7: return 16; // *4(4B), Float2x2
        case 12: return 48; // Float3x3
        case 15: return 64; // Float4x4
        default: return 4;
    }
}

void RecordConstByIndex(void *self, const void *val, uint64_t type, uint64_t idx) {
    if (!self || !val) return;
    const size_t sz = MtlDataTypeSize(type);
    const auto *p = reinterpret_cast<const uint8_t *>(val);
    std::lock_guard<std::mutex> lock(gConstValsMutex);
    auto &vec = gConstValsMap[self];
    for (auto &c : vec) {
        if (c.useIndex && c.index == idx) {
            c.dataType = type;
            c.bytes.assign(p, p + sz);
            return;
        }
    }
    vec.push_back({true, idx, {}, type, std::vector<uint8_t>(p, p + sz)});
}

void HookSetConstIdx(void *self, void *sel, const void *val, uint64_t type, uint64_t idx) {
    RecordConstByIndex(self, val, type, idx);
    if (auto fn = GetConstOrig().setIdx) fn(self, sel, val, type, idx);
}
void HookSetConstRange(void *self, void *sel, const void *vals, uint64_t type, NSRange range) {
    if (vals && range.length > 0 && range.length < 256) {
        const size_t sz = MtlDataTypeSize(type);
        const auto *base = reinterpret_cast<const uint8_t *>(vals);
        for (uint64_t i = 0; i < range.length; ++i) {
            RecordConstByIndex(self, base + i * sz, type, range.location + i);
        }
    }
    if (auto fn = GetConstOrig().setRange) fn(self, sel, vals, type, range);
}
void HookSetConstName(void *self, void *sel, const void *val, uint64_t type, void *nameNs) {
    if (self && val && nameNs) {
        const std::string name = FromNsString(nameNs);
        const size_t sz = MtlDataTypeSize(type);
        const auto *p = reinterpret_cast<const uint8_t *>(val);
        std::lock_guard<std::mutex> lock(gConstValsMutex);
        auto &vec = gConstValsMap[self];
        bool updated = false;
        for (auto &c : vec) {
            if (!c.useIndex && c.name == name) {
                c.dataType = type;
                c.bytes.assign(p, p + sz);
                updated = true;
                break;
            }
        }
        if (!updated) vec.push_back({false, 0, name, type, std::vector<uint8_t>(p, p + sz)});
    }
    if (auto fn = GetConstOrig().setName) fn(self, sel, val, type, nameNs);
}
void HookConstReset(void *self, void *sel) {
    { std::lock_guard<std::mutex> lock(gConstValsMutex); gConstValsMap.erase(self); }
    if (auto fn = GetConstOrig().reset) fn(self, sel);
}
void *HookConstCopy(void *self, void *sel, void *zone) {
    auto fn = GetConstOrig().copy;
    void *copy = fn ? fn(self, sel, zone) : nullptr;
    if (copy) {
        std::lock_guard<std::mutex> lock(gConstValsMutex);
        if (auto it = gConstValsMap.find(self); it != gConstValsMap.end()) {
            gConstValsMap[copy] = it->second;
        }
    }
    return copy;
}
void HookConstDealloc(void *self, void *sel) {
    { std::lock_guard<std::mutex> lock(gConstValsMutex); gConstValsMap.erase(self); }
    if (auto fn = GetConstOrig().dealloc) fn(self, sel);
}

void InstallFunctionConstantValuesHooks() {
    const uint32_t pid = CurrentPid();
    {
        std::lock_guard<std::mutex> lock(gConstValsMutex);
        if (gConstHookOrigs.count(pid)) return;
    }
    void *cls = Cls("MTLFunctionConstantValuesInternal");
    if (!cls) cls = Cls("MTLFunctionConstantValues");
    if (!cls) return;
    ConstHookOrig orig {};
    auto swizzle = [&](const char *selName, void *newImp, void **origOut) {
        if (void *m = R().runtime.class_getInstanceMethod(cls, Sel(selName))) {
            *origOut = R().runtime.method_setImplementation(m, newImp);
        }
    };
    swizzle("setConstantValue:type:atIndex:", (void *)&HookSetConstIdx, (void **)&orig.setIdx);
    swizzle("setConstantValues:type:withRange:", (void *)&HookSetConstRange, (void **)&orig.setRange);
    swizzle("setConstantValue:type:withName:", (void *)&HookSetConstName, (void **)&orig.setName);
    swizzle("reset", (void *)&HookConstReset, (void **)&orig.reset);
    swizzle("copyWithZone:", (void *)&HookConstCopy, (void **)&orig.copy);
    swizzle("dealloc", (void *)&HookConstDealloc, (void **)&orig.dealloc);
    std::lock_guard<std::mutex> lock(gConstValsMutex);
    gConstHookOrigs[pid] = orig;
}

void ExtractConstantValues(void *constVals, std::vector<HmMetalFunctionConstantValue> &out,
    std::vector<std::vector<uint8_t>> &backing, std::vector<std::string> &names)
{
    if (!constVals) return;
    std::vector<RecordedConstant> snap;
    {
        std::lock_guard<std::mutex> lock(gConstValsMutex);
        if (auto it = gConstValsMap.find(constVals); it != gConstValsMap.end()) snap = it->second;
    }
    backing.reserve(snap.size());
    names.reserve(snap.size());
    out.reserve(snap.size());
    for (auto &c : snap) {
        backing.push_back(std::move(c.bytes));
        names.push_back(std::move(c.name));
        HmMetalFunctionConstantValue cv {};
        cv.use_index = c.useIndex ? 1 : 0;
        cv.index = c.index;
        cv.name = c.useIndex ? nullptr : names.back().c_str();
        cv.data_type = c.dataType;
        cv.bytes = backing.back().data();
        cv.byte_count = backing.back().size();
        out.push_back(cv);
    }
}

void *LibraryNewFunctionConstants(void *self, void *, void *nameNs, void *constVals, void **errOut) {
    const std::string name = FromNsString(nameNs);
    if (name.empty()) return nullptr;
    std::vector<HmMetalFunctionConstantValue> cvs;
    std::vector<std::vector<uint8_t>> backing;
    std::vector<std::string> names;
    ExtractConstantValues(constVals, cvs, backing, names);
    const uint64_t h = hm_metal_objc_library_new_function_descriptor(
        HandleOf(self), name.c_str(), 0, constVals ? 1 : 0, cvs.data(), cvs.size());
    if (!h) {
        const std::string err = LastRustError();
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosCARenderer",
            "LibraryNewFunctionConstants FAILED pid=%{public}u fn=%{public}s cvs=%{public}zu err=%{public}s",
            CurrentPid(), name.c_str(), cvs.size(), err.c_str());
        if (errOut) *errOut = MakeNSError(err);
        return nullptr;
    }
    return MakeFacade(FacadeKind::Function, h, self);
}

void *LibraryNewFunctionDescriptor(void *self, void *, void *desc, void *, void **errOut) {
    if (!desc) return nullptr;
    void *nameNs = Msg<void *>(desc, "name");
    void *constVals = Responds(desc, "constantValues") ? Msg<void *>(desc, "constantValues") : nullptr;
    return LibraryNewFunctionConstants(self, nullptr, nameNs, constVals, errOut);
}
void *LibraryNewFunctionDescriptorNoArch(void *self, void *, void *desc, void **errOut) {
    return LibraryNewFunctionDescriptor(self, nullptr, desc, nullptr, errOut);
}
void *LibraryNewFunctionConstantsPL(void *self, void *, void *n, void *c, void *, void **e) {
    return LibraryNewFunctionConstants(self, nullptr, n, c, e);
}
void *LibraryNewSpecializedInternal(void *self, void *, void *d, void *, void *, void **e) {
    return LibraryNewFunctionDescriptor(self, nullptr, d, nullptr, e);
}

void *FunctionName(void *self, void *) {
    char buf[256] {};
    if (hm_metal_objc_function_name(HandleOf(self), buf, sizeof(buf)) == 0 && buf[0]) {
        return NsString(buf);
    }
    return NsString("");
}
uint64_t FunctionType(void *self, void *) { return hm_metal_objc_function_type(HandleOf(self)); }
struct ReflVertexAttrData {
    std::string name;
    uint64_t attributeIndex = 0;
    uint64_t attributeType = 0;
    bool active = true;
    bool patchData = false;
    bool patchControlPointData = false;
};
static std::unordered_map<void *, ReflVertexAttrData> g_reflVertexAttrs;

static void *ReflVertexAttrName(void *self, void *) {
    std::lock_guard<std::mutex> lock(g_reflMutex);
    auto it = g_reflVertexAttrs.find(self);
    return NsString(it != g_reflVertexAttrs.end() ? it->second.name.c_str() : "");
}
static uint64_t ReflVertexAttrIndex(void *self, void *) {
    std::lock_guard<std::mutex> lock(g_reflMutex);
    auto it = g_reflVertexAttrs.find(self);
    return it != g_reflVertexAttrs.end() ? it->second.attributeIndex : 0;
}
static uint64_t ReflVertexAttrType(void *self, void *) {
    std::lock_guard<std::mutex> lock(g_reflMutex);
    auto it = g_reflVertexAttrs.find(self);
    return it != g_reflVertexAttrs.end() ? it->second.attributeType : 0;
}
static bool ReflVertexAttrActive(void *self, void *) {
    std::lock_guard<std::mutex> lock(g_reflMutex);
    auto it = g_reflVertexAttrs.find(self);
    return it != g_reflVertexAttrs.end() ? it->second.active : false;
}
static bool ReflVertexAttrPatchData(void *self, void *) {
    std::lock_guard<std::mutex> lock(g_reflMutex);
    auto it = g_reflVertexAttrs.find(self);
    return it != g_reflVertexAttrs.end() ? it->second.patchData : false;
}
static bool ReflVertexAttrPatchCP(void *self, void *) {
    std::lock_guard<std::mutex> lock(g_reflMutex);
    auto it = g_reflVertexAttrs.find(self);
    return it != g_reflVertexAttrs.end() ? it->second.patchControlPointData : false;
}
static void ReflVertexAttrDealloc(void *self, void *) {
    {
        std::lock_guard<std::mutex> lock(g_reflMutex);
        g_reflVertexAttrs.erase(self);
    }
    if (R().runtime.object_dispose) R().runtime.object_dispose(self);
}

void *FunctionVertexAttributes(void *self, void *) {
    const uint64_t fnHandle = HandleOf(self);
    if (!fnHandle) {
        void *arrCls = Cls("NSArray");
        return arrCls ? Msg<void *>(arrCls, "array") : nullptr;
    }
    HmMetalVertexAttrReflection raw[32] {};
    const size_t n = hm_metal_objc_function_vertex_attributes(fnHandle, raw, 32);
    const size_t count = n < 32 ? n : 32;
    void *vaCls = Cls("HMRealMetalVertexAttribute");
    std::vector<void *> objs;
    if (vaCls && count > 0) {
        objs.reserve(count);
        for (size_t i = 0; i < count; ++i) {
            void *obj = Msg<void *>(vaCls, "alloc");
            if (!obj) continue;
            ReflVertexAttrData d {};
            raw[i].name[sizeof(raw[i].name) - 1] = '\0';
            d.name = raw[i].name;
            d.attributeIndex = raw[i].attribute_index;
            d.attributeType = raw[i].attribute_type;
            d.active = raw[i].active != 0;
            d.patchData = raw[i].patch_data != 0;
            d.patchControlPointData = raw[i].patch_control_point_data != 0;
            {
                std::lock_guard<std::mutex> lock(g_reflMutex);
                g_reflVertexAttrs[obj] = std::move(d);
            }
            objs.push_back(obj);
        }
    }
    void *arr = MakeNsArray(objs);
    for (void *o : objs) (void)Msg<void *>(o, "release");
    return arr;
}


// ============================================================================
// MTLBuffer & MTLTexture
// ============================================================================
uint64_t BufferLength(void *self, void *) { return hm_metal_objc_buffer_length(HandleOf(self)); }
void *BufferContents(void *self, void *) { return hm_metal_objc_buffer_contents(HandleOf(self)); }
void BufferDidModifyRange(void *, void *, NSRange) {}

void CheckBufferGlassSentinel(uint64_t bufHandle, uint64_t texHandle, uint64_t w, uint64_t h, uint64_t offset, uint64_t bpr) {
    if (w != 2 || h != 2 || !bufHandle || !texHandle) return;
    const uint64_t blen = hm_metal_objc_buffer_length(bufHandle);
    const auto *base = reinterpret_cast<const uint8_t *>(hm_metal_objc_buffer_contents(bufHandle));
    if (!base || offset >= blen) return;
    const uint8_t gid = DetectGlassSentinelId(base + offset, blen - offset, w, h, bpr);
    if (gid != 0) {
        hm_gpu_texture_set_glass_id(texHandle, gid);
        static std::atomic<uint32_t> s_bufSentLogs {0};
        if (s_bufSentLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGlass",
                "Detected 2x2 glass sentinel id=%{public}u via BufferNewTexture tex=%{public}llu pid=%{public}u",
                (unsigned)gid, (unsigned long long)texHandle, CurrentPid());
        }
    } else {
        static std::atomic<uint32_t> s_rawBuf2x2 {0};
        if (s_rawBuf2x2.fetch_add(1, std::memory_order_relaxed) < 6) {
            const uint8_t *b = base + offset;
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGlass",
                "Raw 2x2 BufferNewTex pid=%{public}u bpr=%{public}llu px0=%{public}02x%{public}02x%{public}02x%{public}02x",
                CurrentPid(), (unsigned long long)bpr, b[0], b[1], b[2], b[3]);
        }
    }
}

void *BufferNewTexture(void *self, void *, void *desc, uint64_t offset, uint64_t bpr) {
    if (!desc) return nullptr;
    uint64_t w, h, d, mips, arr, samples, type, fmt, storage;
    uint32_t usage, swizzle;
    ReadTextureDescriptor(desc, w, h, d, mips, arr, samples, type, usage, fmt, storage, swizzle);
    const uint64_t bufH = HandleOf(self);
    const uint64_t handle = hm_metal_objc_buffer_new_texture(
        bufH, w, h, d, mips, arr, samples, type, usage, fmt, swizzle, offset, bpr, 0, 0);
    if (!handle) return nullptr;
    hm_gpu_texture_register(handle, 0, static_cast<uint32_t>(w), static_cast<uint32_t>(h), fmt);
    CheckBufferGlassSentinel(bufH, handle, w, h, offset, bpr);
    void *obj = MakeFacade(FacadeKind::Texture, handle, CommonParent(self, nullptr));
    if (obj) {
        void *retBuf = Msg<void *>(self, "retain");
        std::lock_guard<std::mutex> lock(R().handleMutex);
        auto bufIt = R().handles.find(self);
        auto dstIt = R().handles.find(obj);
        if (dstIt != R().handles.end()) {
            dstIt->second.parentBuffer = retBuf;
            dstIt->second.bufferOffset = offset;
            dstIt->second.bufferBytesPerRow = bpr;
            if (bufIt != R().handles.end() && bufIt->second.noCopyPtr && bufIt->second.noCopyLen > offset) {
                dstIt->second.noCopyPtr = bufIt->second.noCopyPtr;
                dstIt->second.noCopyLen = bufIt->second.noCopyLen;
                dstIt->second.noCopyBufHandle = bufH;
                dstIt->second.noCopyCopyOffset = offset;
                const uint64_t avail = bufIt->second.noCopyLen - offset;
                const uint64_t sliceBytes = (bpr > 0 && h > 0) ? (bpr * h) : avail;
                dstIt->second.noCopyCopyLen = std::min<uint64_t>(sliceBytes, avail);
                UpdateFastSlotNoCopy(obj, dstIt->second);
            }
        }
    }
    return obj;
}

void *BufferNewLinearTexture(void *self, void *, void *desc, uint64_t offset, uint64_t bpr, uint64_t bpi) {
    if (!desc) return nullptr;
    uint64_t w, h, d, mips, arr, samples, type, fmt, storage;
    uint32_t usage, swizzle;
    ReadTextureDescriptor(desc, w, h, d, mips, arr, samples, type, usage, fmt, storage, swizzle);
    const uint64_t bufH = HandleOf(self);
    const uint64_t handle = hm_metal_objc_buffer_new_texture(
        bufH, w, h, d, mips, arr, samples, type, usage, fmt, swizzle, offset, bpr, bpi, 1);
    if (!handle) return nullptr;
    hm_gpu_texture_register(handle, 0, static_cast<uint32_t>(w), static_cast<uint32_t>(h), fmt);
    CheckBufferGlassSentinel(bufH, handle, w, h, offset, bpr);
    void *obj = MakeFacade(FacadeKind::Texture, handle, CommonParent(self, nullptr));
    if (obj) {
        void *retBuf = Msg<void *>(self, "retain");
        std::lock_guard<std::mutex> lock(R().handleMutex);
        auto bufIt = R().handles.find(self);
        auto dstIt = R().handles.find(obj);
        if (dstIt != R().handles.end()) {
            dstIt->second.parentBuffer = retBuf;
            dstIt->second.bufferOffset = offset;
            dstIt->second.bufferBytesPerRow = bpr;
            if (bufIt != R().handles.end() && bufIt->second.noCopyPtr && bufIt->second.noCopyLen > offset) {
                dstIt->second.noCopyPtr = bufIt->second.noCopyPtr;
                dstIt->second.noCopyLen = bufIt->second.noCopyLen;
                dstIt->second.noCopyBufHandle = bufH;
                dstIt->second.noCopyCopyOffset = offset;
                const uint64_t avail = bufIt->second.noCopyLen - offset;
                const uint64_t sliceBytes = (bpr > 0 && h > 0) ? (bpr * h) : avail;
                dstIt->second.noCopyCopyLen = std::min<uint64_t>(sliceBytes, avail);
                UpdateFastSlotNoCopy(obj, dstIt->second);
            }
        }
    }
    return obj;
}

bool GetTexInfo(void *self, HmMetalTextureInfo &out) {
    return hm_metal_objc_texture_info(HandleOf(self), &out) == 0;
}

uint64_t TexWidth(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.width : 0; }
uint64_t TexHeight(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.height : 0; }
uint64_t TexDepth(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.depth : 1; }
uint64_t TexMipCount(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.mipmap_level_count : 1; }
uint64_t TexArrayLen(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.array_length : 1; }
uint64_t TexSamples(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.sample_count : 1; }
uint64_t TexType(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.texture_type : 2; }
uint64_t TexFormat(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.pixel_format : 0; }
uint64_t TexUsage(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.usage : 0; }
uint64_t TexStorage(void *s, void *) { HmMetalTextureInfo i {}; return GetTexInfo(s, i) ? i.storage_mode : 0; }
uint64_t TexPurgeable(void *, void *, uint64_t st) { return st == 1 ? 2 : st; }
void *TexIOSurface(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.iosurface : nullptr;
}
uint64_t TexIOSurfacePlane(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.iosurfacePlane : 0;
}
void *TexParentTexture(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.parentTexture : nullptr;
}
void *TexBuffer(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.parentBuffer : nullptr;
}
uint64_t TexBufferOffset(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.bufferOffset : 0;
}
uint64_t TexBufferBytesPerRow(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.bufferBytesPerRow : 0;
}
void *TexRootResource(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    if (it == R().handles.end()) return nullptr;
    if (it->second.parentTexture) return it->second.parentTexture;
    return it->second.parentBuffer;
}
MTLTextureSwizzleChannels TexSwizzle(void *self, void *) {
    const uint32_t s = hm_metal_objc_texture_swizzle(HandleOf(self));
    return {uint8_t(s & 0xFF), uint8_t((s >> 8) & 0xFF), uint8_t((s >> 16) & 0xFF), uint8_t((s >> 24) & 0xFF)};
}

void *WrapTexView(void *self, uint64_t viewHandle) {
    if (!viewHandle) return nullptr;
    const uint64_t parentHandle = HandleOf(self);
    hm_gpu_texture_inherit_view(parentHandle, viewHandle);
    void *obj = MakeFacade(FacadeKind::Texture, viewHandle, CommonParent(self, nullptr));
    if (obj) {
        void *retParent = Msg<void *>(self, "retain");
        std::lock_guard<std::mutex> lock(R().handleMutex);
        auto srcIt = R().handles.find(self);
        auto dstIt = R().handles.find(obj);
        if (srcIt != R().handles.end() && dstIt != R().handles.end()) {
            dstIt->second.parentTexture = retParent;
            dstIt->second.iosurfaceId = srcIt->second.iosurfaceId;
            dstIt->second.iosurface = srcIt->second.iosurface ? Msg<void *>(srcIt->second.iosurface, "retain") : nullptr;
            dstIt->second.iosurfacePlane = srcIt->second.iosurfacePlane;
            dstIt->second.noCopyPtr = srcIt->second.noCopyPtr;
            dstIt->second.noCopyLen = srcIt->second.noCopyLen;
            dstIt->second.noCopyBufHandle = srcIt->second.noCopyBufHandle;
            dstIt->second.noCopyCopyOffset = srcIt->second.noCopyCopyOffset;
            dstIt->second.noCopyCopyLen = srcIt->second.noCopyCopyLen;
            UpdateFastSlotNoCopy(obj, dstIt->second);
        }
    }
    return obj;
}

void *TexNewViewFmt(void *self, void *, uint64_t fmt) {
    return WrapTexView(self, hm_metal_objc_texture_new_view(HandleOf(self), fmt));
}
void *TexNewViewRange(void *self, void *, uint64_t fmt, uint64_t type, NSRange levels, NSRange slices) {
    return WrapTexView(self, hm_metal_objc_texture_new_view_range(
        HandleOf(self), fmt, type, levels.location, levels.length, slices.location, slices.length));
}
void *TexNewViewSwizzle(void *self, void *, uint64_t fmt, uint64_t type, NSRange levels, NSRange slices,
    MTLTextureSwizzleChannels swiz)
{
    return WrapTexView(self, hm_metal_objc_texture_new_view_swizzle(
        HandleOf(self), fmt, type, levels.location, levels.length, slices.location, slices.length, PackSwizzle(swiz)));
}

static size_t ComputeRegionByteLen(void *texObj, const MTLRegion &r, uint64_t bpr, uint64_t bpi) {
    uint64_t bw = 1, bh = 1, bpb = 4;
    const uint64_t fmt = TexFormat(texObj, nullptr);
    PixelFormatBlockInfo(fmt, bw, bh, bpb);
    const uint64_t depth = std::max<uint64_t>(1, r.size.depth);
    const bool isPvrtc = (fmt >= 160 && fmt <= 167);
    uint64_t bx = (std::max<uint64_t>(1, r.size.width) + bw - 1) / bw;
    uint64_t by = (std::max<uint64_t>(1, r.size.height) + bh - 1) / bh;
    if (isPvrtc) {
        bx = std::max<uint64_t>(2, bx);
        by = std::max<uint64_t>(2, by);
    }
    if (bpi > 0) {
        return static_cast<size_t>(std::max<uint64_t>(bpi * depth, bpr * by * depth));
    }
    if (bpr > 0) {
        return static_cast<size_t>(bpr * by * depth);
    }
    return static_cast<size_t>(bx * by * bpb * depth);
}

void TexReplaceRegionSlice(void *self, void *, MTLRegion r, uint64_t level, uint64_t slice,
    const void *bytes, uint64_t bpr, uint64_t bpi)
{
    if (!bytes) return;
    const uint64_t h = HandleOf(self);
    const size_t len = ComputeRegionByteLen(self, r, bpr, bpi);
    const uint8_t gid = DetectGlassSentinelId(reinterpret_cast<const uint8_t *>(bytes), len, r.size.width, r.size.height, bpr);
    if (gid != 0) {
        hm_gpu_texture_set_glass_id(h, gid);
        static std::atomic<uint32_t> s_sentLogs {0};
        if (s_sentLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGlass",
                "Detected 2x2 glass sentinel id=%{public}u via replaceRegion tex=%{public}llu pid=%{public}u",
                (unsigned)gid, (unsigned long long)h, CurrentPid());
        }
    } else if (r.size.width == 2 && r.size.height == 2) {
        static std::atomic<uint32_t> s_raw2x2 {0};
        if (s_raw2x2.fetch_add(1, std::memory_order_relaxed) < 6) {
            const auto *b = reinterpret_cast<const uint8_t *>(bytes);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGlass",
                "Raw 2x2 replaceRegion pid=%{public}u bpr=%{public}llu px0=%{public}02x%{public}02x%{public}02x%{public}02x px1=%{public}02x%{public}02x%{public}02x%{public}02x",
                CurrentPid(), (unsigned long long)bpr, b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]);
        }
    }
    HmMetalRegion reg {r.origin.x, r.origin.y, r.origin.z, r.size.width, r.size.height, r.size.depth};
    const int32_t rc = hm_metal_objc_texture_replace_region(h, bytes, len, bpr, bpi, &reg, level, slice);
    if (rc != 0) {
        static std::atomic<uint32_t> s_repFails {0};
        if (s_repFails.fetch_add(1, std::memory_order_relaxed) < 32) {
            const char *err = hm_metal_objc_last_error() ? hm_metal_objc_last_error() : "";
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
                "TexReplaceRegion FAILED pid=%{public}u fmt=%{public}llu size=%{public}llux%{public}llu lvl=%{public}llu bpr=%{public}llu bpi=%{public}llu len=%{public}zu err=%{public}s",
                CurrentPid(), (unsigned long long)TexFormat(self, nullptr),
                (unsigned long long)r.size.width, (unsigned long long)r.size.height,
                (unsigned long long)level, (unsigned long long)bpr, (unsigned long long)bpi,
                len, err);
        }
    }
}
void TexReplaceRegion(void *self, void *, MTLRegion r, uint64_t level, const void *bytes, uint64_t bpr) {
    TexReplaceRegionSlice(self, nullptr, r, level, 0, bytes, bpr, 0);
}

void TexGetBytesSlice(void *self, void *, void *out, uint64_t bpr, uint64_t bpi, MTLRegion r, uint64_t level, uint64_t slice) {
    if (!out) return;
    const size_t len = ComputeRegionByteLen(self, r, bpr, bpi);
    HmMetalRegion reg {r.origin.x, r.origin.y, r.origin.z, r.size.width, r.size.height, r.size.depth};
    hm_metal_objc_texture_get_bytes(HandleOf(self), out, len, bpr, bpi, &reg, level, slice);
}
void TexGetBytes(void *self, void *, void *out, uint64_t bpr, MTLRegion r, uint64_t level) {
    TexGetBytesSlice(self, nullptr, out, bpr, 0, r, level, 0);
}


void GetTextureMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry texM[] = {
        {"device", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"setLabel:", (void *)&CommonSetLabel, "v24@0:8@16"},
        {"width", (void *)&TexWidth, "Q16@0:8"},
        {"height", (void *)&TexHeight, "Q16@0:8"},
        {"depth", (void *)&TexDepth, "Q16@0:8"},
        {"mipmapLevelCount", (void *)&TexMipCount, "Q16@0:8"},
        {"arrayLength", (void *)&TexArrayLen, "Q16@0:8"},
        {"sampleCount", (void *)&TexSamples, "Q16@0:8"},
        {"textureType", (void *)&TexType, "Q16@0:8"},
        {"pixelFormat", (void *)&TexFormat, "Q16@0:8"},
        {"usage", (void *)&TexUsage, "Q16@0:8"},
        {"storageMode", (void *)&TexStorage, "Q16@0:8"},
        {"cpuCacheMode", (void *)&RetZeroU64, "Q16@0:8"},
        {"hazardTrackingMode", (void *)&RetZeroU64, "Q16@0:8"},
        {"resourceOptions", (void *)&RetZeroU64, "Q16@0:8"},
        {"setPurgeableState:", (void *)&TexPurgeable, "Q24@0:8Q16"},
        {"setResponsibleProcess:", (void *)&NoOpU64, "v20@0:8i16"},
        {"iosurface", (void *)&TexIOSurface, "^{__IOSurface=}16@0:8"},
        {"iosurfacePlane", (void *)&TexIOSurfacePlane, "Q16@0:8"},
        {"parentTexture", (void *)&TexParentTexture, "@16@0:8"},
        {"rootResource", (void *)&TexRootResource, "@16@0:8"},
        {"buffer", (void *)&TexBuffer, "@16@0:8"},
        {"bufferOffset", (void *)&TexBufferOffset, "Q16@0:8"},
        {"bufferBytesPerRow", (void *)&TexBufferBytesPerRow, "Q16@0:8"},
        {"parentRelativeLevel", (void *)&RetZeroU64, "Q16@0:8"},
        {"parentRelativeSlice", (void *)&RetZeroU64, "Q16@0:8"},
        {"isFramebufferOnly", (void *)&RetFalse, "B16@0:8"},
        {"isShareable", (void *)&RetTrue, "B16@0:8"},
        {"swizzle", (void *)&TexSwizzle, "{?=CCCC}16@0:8"},
        {"newTextureViewWithPixelFormat:", (void *)&TexNewViewFmt, "@24@0:8Q16"},
        {"newTextureViewWithPixelFormat:textureType:levels:slices:", (void *)&TexNewViewRange, "@64@0:8Q16Q24{_NSRange=QQ}32{_NSRange=QQ}48"},
        {"newTextureViewWithPixelFormat:textureType:levels:slices:swizzle:", (void *)&TexNewViewSwizzle, "@68@0:8Q16Q24{_NSRange=QQ}32{_NSRange=QQ}48{?=CCCC}64"},
        {"replaceRegion:mipmapLevel:slice:withBytes:bytesPerRow:bytesPerImage:", (void *)&TexReplaceRegionSlice, "v104@0:8{?={?=QQQ}{?=QQQ}}16Q64Q72r^v80Q88Q96"},
        {"replaceRegion:mipmapLevel:withBytes:bytesPerRow:", (void *)&TexReplaceRegion, "v88@0:8{?={?=QQQ}{?=QQQ}}16Q64r^v72Q80"},
        {"getBytes:bytesPerRow:bytesPerImage:fromRegion:mipmapLevel:slice:", (void *)&TexGetBytesSlice, "v104@0:8^v16Q24Q32{?={?=QQQ}{?=QQQ}}40Q88Q96"},
        {"getBytes:bytesPerRow:fromRegion:mipmapLevel:", (void *)&TexGetBytes, "v88@0:8^v16Q24{?={?=QQQ}{?=QQQ}}32Q80"},
        {"heap", (void *)&RetNil, "@16@0:8"},
    };

    outMethods = texM;
    outCount = std::size(texM);
}

void GetLibraryMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry libM[] = {
        {"device", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"setLabel:", (void *)&CommonSetLabel, "v24@0:8@16"},
        {"type", (void *)&LibraryType, "q16@0:8"},
        {"installName", (void *)&RetNil, "@16@0:8"},
        {"overrideTriple", (void *)&RetNil, "@16@0:8"},
        {"functionNames", (void *)&LibraryFunctionNames, "@16@0:8"},
        {"externFunctionNames", (void *)&LibraryFunctionNames, "@16@0:8"},
        {"libraryData", (void *)&RetNil, "^v16@0:8"},
        {"newFunctionWithName:", (void *)&LibraryNewFunction, "@24@0:8@16"},
        {"newFunctionWithNameInternal:", (void *)&LibraryNewFunction, "@24@0:8@16"},
        {"newFunctionWithName:constantValues:error:", (void *)&LibraryNewFunctionConstants, "@40@0:8@16@24^@32"},
        {"newFunctionWithName:constantValues:pipelineLibrary:error:", (void *)&LibraryNewFunctionConstantsPL, "@48@0:8@16@24@32^@40"},
        {"newFunctionWithName:constantValues:functionCache:error:", (void *)&LibraryNewFunctionConstantsPL, "@48@0:8@16@24@32^@40"},
        {"newFunctionWithDescriptor:error:", (void *)&LibraryNewFunctionDescriptorNoArch, "@32@0:8@16^@24"},
        {"newFunctionWithDescriptor:destinationArchive:error:", (void *)&LibraryNewFunctionDescriptor, "@40@0:8@16@24^@32"},
        {"newSpecializedFunctionWithDescriptorInternal:destinationArchive:functionCache:error:", (void *)&LibraryNewSpecializedInternal, "@48@0:8@16@24@32^@40"},
    };

    outMethods = libM;
    outCount = std::size(libM);
}

void GetFunctionMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry fnM[] = {
        {"name", (void *)&FunctionName, "@16@0:8"},
        {"functionType", (void *)&FunctionType, "Q16@0:8"},
        {"vertexAttributes", (void *)&FunctionVertexAttributes, "@16@0:8"},
        {"stageInputAttributes", (void *)&FunctionVertexAttributes, "@16@0:8"},
    };

    outMethods = fnM;
    outCount = std::size(fnM);
}

void GetPipelineMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry pipeM[] = {
        {"device", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
    };

    outMethods = pipeM;
    outCount = std::size(pipeM);
}

void GetBufferMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry bufM[] = {
        {"device", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"setLabel:", (void *)&CommonSetLabel, "v24@0:8@16"},
        {"length", (void *)&BufferLength, "Q16@0:8"},
        {"allocatedSize", (void *)&BufferLength, "Q16@0:8"},
        {"contents", (void *)&BufferContents, "^v16@0:8"},
        {"cpuCacheMode", (void *)&RetZeroU64, "Q16@0:8"},
        {"storageMode", (void *)&RetZeroU64, "Q16@0:8"},
        {"hazardTrackingMode", (void *)&RetZeroU64, "Q16@0:8"},
        {"resourceOptions", (void *)&RetZeroU64, "Q16@0:8"},
        {"setPurgeableState:", (void *)&TexPurgeable, "Q24@0:8Q16"},
        {"setResponsibleProcess:", (void *)&NoOpU64, "v20@0:8i16"},
        {"didModifyRange:", (void *)&BufferDidModifyRange, "v32@0:8{_NSRange=QQ}16"},
        {"heap", (void *)&RetNil, "@16@0:8"},
        {"newTextureWithDescriptor:offset:bytesPerRow:", (void *)&BufferNewTexture, "@40@0:8@16Q24Q32"},
        {"newLinearTextureWithDescriptor:offset:bytesPerRow:bytesPerImage:", (void *)&BufferNewLinearTexture, "@48@0:8@16Q24Q32Q40"},
    };

    outMethods = bufM;
    outCount = std::size(bufM);
}

void GetSamplerMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry sampM[] = {
        {"device", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
    };

    outMethods = sampM;
    outCount = std::size(sampM);
}

void GetDepthStencilMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry dsM[] = {
        {"device", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"readsDepth", (void *)&RetFalse, "B16@0:8"},
        {"readsStencil", (void *)&RetFalse, "B16@0:8"},
        {"writesDepth", (void *)&RetTrue, "B16@0:8"},
        {"writesStencil", (void *)&RetFalse, "B16@0:8"},
    };

    outMethods = dsM;
    outCount = std::size(dsM);
}

void RegisterReflectionClasses(RendererSessionState &r, void *nsobj) {
    auto regReflClass = [&](const char *name, const char *supName, const MethodEntry *ms, size_t n, const char *proto = nullptr) {
        if (Cls(name)) return;
        void *sup = supName ? Cls(supName) : nullptr;
        if (!sup) sup = nsobj;
        if (void *c = r.runtime.objc_allocateClassPair(sup, name, 0)) {
            for (size_t i = 0; i < n; ++i) r.runtime.class_addMethod(c, Sel(ms[i].sel), ms[i].imp, ms[i].types);
            if (proto) if (void *pr = r.runtime.objc_getProtocol(proto)) r.runtime.class_addProtocol(c, pr);
            r.runtime.objc_registerClassPair(c);
        }
    };
    const MethodEntry rpReflM[] = {
        {"vertexArguments", (void *)&ReflPipeVertexArgs, "@16@0:8"},
        {"vertexBindings", (void *)&ReflPipeVertexArgs, "@16@0:8"},
        {"fragmentArguments", (void *)&ReflPipeFragmentArgs, "@16@0:8"},
        {"fragmentBindings", (void *)&ReflPipeFragmentArgs, "@16@0:8"},
        {"tileArguments", (void *)&ReflPipeTileArgs, "@16@0:8"},
        {"tileBindings", (void *)&ReflPipeTileArgs, "@16@0:8"},
        {"dealloc", (void *)&ReflPipeDealloc, "v16@0:8"},
    };
    const MethodEntry argReflM[] = {
        {"name", (void *)&ReflArgName, "@16@0:8"},
        {"type", (void *)&ReflArgType, "Q16@0:8"},
        {"access", (void *)&ReflArgAccess, "Q16@0:8"},
        {"index", (void *)&ReflArgIndex, "Q16@0:8"},
        {"isActive", (void *)&ReflArgActive, "B16@0:8"},
        {"active", (void *)&ReflArgActive, "B16@0:8"},
        {"isUsed", (void *)&ReflArgActive, "B16@0:8"},
        {"used", (void *)&ReflArgActive, "B16@0:8"},
        {"isArgument", (void *)&ReflArgIsArg, "B16@0:8"},
        {"bufferAlignment", (void *)&ReflArgBufAlign, "Q16@0:8"},
        {"bufferDataSize", (void *)&ReflArgBufSize, "Q16@0:8"},
        {"bufferDataType", (void *)&ReflArgBufType, "Q16@0:8"},
        {"bufferStructType", (void *)&ReflArgBufStruct, "@16@0:8"},
        {"textureType", (void *)&ReflArgTexType, "Q16@0:8"},
        {"textureDataType", (void *)&ReflArgTexDataType, "Q16@0:8"},
        {"isDepthTexture", (void *)&ReflArgIsDepthTex, "B16@0:8"},
        {"arrayLength", (void *)&ReflArgArrayLen, "Q16@0:8"},
        {"threadgroupMemoryAlignment", (void *)&ReflArgTgAlign, "Q16@0:8"},
        {"threadgroupMemoryDataSize", (void *)&ReflArgTgSize, "Q16@0:8"},
        {"dealloc", (void *)&ReflArgDealloc, "v16@0:8"},
    };
    const MethodEntry stReflM[] = {
        {"members", (void *)&ReflStructMembers, "@16@0:8"},
        {"memberByName:", (void *)&ReflStructMemberByName, "@24@0:8@16"},
        {"dataType", (void *)&ReflStructDataType, "Q16@0:8"},
        {"dealloc", (void *)&ReflStructDealloc, "v16@0:8"},
    };
    const MethodEntry memReflM[] = {
        {"name", (void *)&ReflMemberName, "@16@0:8"},
        {"offset", (void *)&ReflMemberOffset, "Q16@0:8"},
        {"dataType", (void *)&ReflMemberDataType, "Q16@0:8"},
        {"argumentIndex", (void *)&ReflMemberArgIdx, "Q16@0:8"},
        {"structType", (void *)&ReflMemberStruct, "@16@0:8"},
        {"arrayType", (void *)&ReflMemberArray, "@16@0:8"},
        {"dealloc", (void *)&ReflMemberDealloc, "v16@0:8"},
    };
    const MethodEntry arrReflM[] = {
        {"elementType", (void *)&ReflArrayElemType, "Q16@0:8"},
        {"arrayLength", (void *)&ReflArrayLen, "Q16@0:8"},
        {"stride", (void *)&ReflArrayStride, "Q16@0:8"},
        {"elementStructType", (void *)&ReflArrayElemStruct, "@16@0:8"},
        {"elementArrayType", (void *)&ReflArrayElemArray, "@16@0:8"},
        {"dataType", (void *)&ReflArrayDataType, "Q16@0:8"},
        {"dealloc", (void *)&ReflArrayDealloc, "v16@0:8"},
    };
    const MethodEntry vaReflM[] = {
        {"name", (void *)&ReflVertexAttrName, "@16@0:8"},
        {"attributeIndex", (void *)&ReflVertexAttrIndex, "Q16@0:8"},
        {"attributeType", (void *)&ReflVertexAttrType, "Q16@0:8"},
        {"isActive", (void *)&ReflVertexAttrActive, "B16@0:8"},
        {"isPatchData", (void *)&ReflVertexAttrPatchData, "B16@0:8"},
        {"isPatchControlPointData", (void *)&ReflVertexAttrPatchCP, "B16@0:8"},
        {"dealloc", (void *)&ReflVertexAttrDealloc, "v16@0:8"},
    };
    regReflClass("HMRealMetalRenderPipelineReflection", "MTLRenderPipelineReflection", rpReflM, std::size(rpReflM));
    regReflClass("HMRealMetalArgument", "MTLArgument", argReflM, std::size(argReflM), "MTLBinding");
    regReflClass("HMRealMetalStructType", "MTLStructType", stReflM, std::size(stReflM));
    regReflClass("HMRealMetalStructMember", "MTLStructMember", memReflM, std::size(memReflM));
    regReflClass("HMRealMetalArrayType", "MTLArrayType", arrReflM, std::size(arrReflM));
    regReflClass("HMRealMetalVertexAttribute", "MTLVertexAttribute", vaReflM, std::size(vaReflM));
}

} // namespace hm::graphics::metal_bridge
