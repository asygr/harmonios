#include <napi/native_api.h>
#include <hilog/log.h>
#include <functional>
#include <string>
#include <utility>
#include <vector>

extern "C" {
void hm_ohos_inst_free_str(char *ptr);
char *hm_ohos_inst_init(const char *files_dir, const char *templates_dir);
char *hm_ohos_inst_get_snapshot();
char *hm_ohos_inst_connect_hdc(const char *addr);
char *hm_ohos_inst_start_huawei_sign();
char *hm_ohos_inst_cancel_huawei_sign();
char *hm_ohos_inst_cancel_job();
char *hm_ohos_inst_start_import_ipsw(const char *ipsw_path, const char *target_root_dir, const char *target_label);
char *hm_ohos_inst_start_update_runtime();
char *hm_ohos_inst_start_update_component(
    const char *component,
    const char *ipsw_path,
    const char *selected_paths_json);
char *hm_ohos_inst_list_rootfs_dirs(const char *ipsw_path, const char *rel_path);
char *hm_ohos_inst_close_rootfs_browser();
char *hm_ohos_inst_start_factory_reset();
char *hm_ohos_inst_start_install_ipa(const char *ipa_path, bool launch);
char *hm_ohos_inst_launch_app(const char *module_name, const char *ability_name, const char *bundle_id);
char *hm_ohos_inst_uninstall_app(const char *module_name, const char *bundle_id, const char *container_uuid);
char *hm_ohos_inst_export_recent_logs(const char *out_dir);
char *hm_ohos_inst_set_sileo_enabled(bool enabled);
char *hm_ohos_inst_set_tweaks_enabled(bool enabled);
char *hm_ohos_inst_import_sileo_deb(const char *deb_path);
char *hm_ohos_inst_set_feature_flags(bool wallpaper_enabled, bool widgets_enabled, const char *device_model, float render_scale, bool assistive_touch_enabled, bool reduce_transparency, bool custom_resolution_enabled, uint32_t custom_width, uint32_t custom_height);
char *hm_ohos_inst_set_active_vm(const char *root_dir, const char *os_type);
char *hm_ohos_inst_remove_vm_data(const char *root_dir);
}

namespace {

std::string ReadStringArg(napi_env env, napi_value val) {
    size_t len = 0;
    if (napi_get_value_string_utf8(env, val, nullptr, 0, &len) != napi_ok) {
        return "";
    }
    std::string out(len, '\0');
    if (len > 0) {
        napi_get_value_string_utf8(env, val, &out[0], len + 1, &len);
    }
    return out;
}

napi_value TakeRustString(napi_env env, char *ptr) {
    napi_value out = nullptr;
    if (!ptr) {
        napi_create_string_utf8(env, "{\"ok\":false,\"error\":\"null response\"}", NAPI_AUTO_LENGTH, &out);
        return out;
    }
    napi_create_string_utf8(env, ptr, NAPI_AUTO_LENGTH, &out);
    hm_ohos_inst_free_str(ptr);
    return out;
}

struct AsyncRustWork {
    napi_async_work work = nullptr;
    napi_deferred deferred = nullptr;
    std::function<char *()> fn;
    std::string result;
};

napi_value QueueAsyncRustString(napi_env env, const char *workName, std::function<char *()> fn) {
    auto *ctx = new AsyncRustWork();
    ctx->fn = std::move(fn);

    napi_value promise = nullptr;
    napi_create_promise(env, &ctx->deferred, &promise);
    napi_value name = nullptr;
    napi_create_string_utf8(env, workName, NAPI_AUTO_LENGTH, &name);
    napi_create_async_work(
        env,
        nullptr,
        name,
        [](napi_env, void *data) {
            auto *w = static_cast<AsyncRustWork *>(data);
            char *raw = w->fn();
            if (raw) {
                w->result.assign(raw);
                hm_ohos_inst_free_str(raw);
            } else {
                w->result = "{\"ok\":false,\"error\":\"null response\"}";
            }
        },
        [](napi_env env, napi_status, void *data) {
            auto *w = static_cast<AsyncRustWork *>(data);
            napi_value val = nullptr;
            napi_create_string_utf8(env, w->result.c_str(), w->result.size(), &val);
            napi_resolve_deferred(env, w->deferred, val);
            napi_delete_async_work(env, w->work);
            delete w;
        },
        ctx,
        &ctx->work);
    napi_queue_async_work(env, ctx->work);
    return promise;
}

napi_value NapiInit(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2] = {nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string filesDir = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    std::string templatesDir = argc >= 2 ? ReadStringArg(env, argv[1]) : "";
    return QueueAsyncRustString(env, "hm_inst_init", [filesDir, templatesDir]() {
        return hm_ohos_inst_init(filesDir.c_str(), templatesDir.c_str());
    });
}

napi_value NapiGetSnapshot(napi_env env, napi_callback_info) {
    return QueueAsyncRustString(env, "hm_inst_get_snapshot", []() {
        return hm_ohos_inst_get_snapshot();
    });
}

napi_value NapiConnectHdc(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1] = {nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string addr = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    return QueueAsyncRustString(env, "hm_inst_connect_hdc", [addr]() {
        return hm_ohos_inst_connect_hdc(addr.c_str());
    });
}

napi_value NapiStartHuaweiSign(napi_env env, napi_callback_info) {
    return TakeRustString(env, hm_ohos_inst_start_huawei_sign());
}

napi_value NapiCancelHuaweiSign(napi_env env, napi_callback_info) {
    return TakeRustString(env, hm_ohos_inst_cancel_huawei_sign());
}

napi_value NapiCancelJob(napi_env env, napi_callback_info) {
    return TakeRustString(env, hm_ohos_inst_cancel_job());
}

napi_value NapiStartImportIpsw(napi_env env, napi_callback_info info) {
    size_t argc = 3;
    napi_value argv[3] = {nullptr, nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string path = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    std::string rootDir = argc >= 2 ? ReadStringArg(env, argv[1]) : "";
    std::string label = argc >= 3 ? ReadStringArg(env, argv[2]) : "";
    return TakeRustString(env, hm_ohos_inst_start_import_ipsw(path.c_str(), rootDir.c_str(), label.c_str()));
}

napi_value NapiStartUpdateRuntime(napi_env env, napi_callback_info) {
    return TakeRustString(env, hm_ohos_inst_start_update_runtime());
}

napi_value NapiStartUpdateComponent(napi_env env, napi_callback_info info) {
    size_t argc = 3;
    napi_value argv[3] = {nullptr, nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string comp = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    std::string ipswPath = argc >= 2 ? ReadStringArg(env, argv[1]) : "";
    std::string selectedPathsJson = argc >= 3 ? ReadStringArg(env, argv[2]) : "";
    return TakeRustString(
        env,
        hm_ohos_inst_start_update_component(
            comp.c_str(),
            ipswPath.c_str(),
            selectedPathsJson.c_str()));
}

napi_value NapiListRootfsDirs(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2] = {nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string ipswPath = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    std::string relPath = argc >= 2 ? ReadStringArg(env, argv[1]) : "";
    return QueueAsyncRustString(env, "hm_inst_list_rootfs_dirs", [ipswPath, relPath]() {
        return hm_ohos_inst_list_rootfs_dirs(ipswPath.c_str(), relPath.c_str());
    });
}

napi_value NapiCloseRootfsBrowser(napi_env env, napi_callback_info) {
    return TakeRustString(env, hm_ohos_inst_close_rootfs_browser());
}

napi_value NapiStartFactoryReset(napi_env env, napi_callback_info) {
    return TakeRustString(env, hm_ohos_inst_start_factory_reset());
}

napi_value NapiStartInstallIpa(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2] = {nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string path = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    bool launch = true;
    if (argc >= 2) {
        napi_get_value_bool(env, argv[1], &launch);
    }
    return TakeRustString(env, hm_ohos_inst_start_install_ipa(path.c_str(), launch));
}

napi_value NapiLaunchApp(napi_env env, napi_callback_info info) {
    size_t argc = 3;
    napi_value argv[3] = {nullptr, nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string mod = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    std::string abil = argc >= 2 ? ReadStringArg(env, argv[1]) : "";
    std::string bundleId = argc >= 3 ? ReadStringArg(env, argv[2]) : "";
    return QueueAsyncRustString(env, "hm_inst_launch_app", [mod, abil, bundleId]() {
        return hm_ohos_inst_launch_app(mod.c_str(), abil.c_str(), bundleId.c_str());
    });
}

napi_value NapiUninstallApp(napi_env env, napi_callback_info info) {
    size_t argc = 3;
    napi_value argv[3] = {nullptr, nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string mod = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    std::string bundleId = argc >= 2 ? ReadStringArg(env, argv[1]) : "";
    std::string containerUuid = argc >= 3 ? ReadStringArg(env, argv[2]) : "";
    return QueueAsyncRustString(env, "hm_inst_uninstall_app", [mod, bundleId, containerUuid]() {
        return hm_ohos_inst_uninstall_app(mod.c_str(), bundleId.c_str(), containerUuid.c_str());
    });
}

napi_value NapiExportRecentLogs(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1] = {nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string outDir = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    return QueueAsyncRustString(env, "hm_inst_export_logs", [outDir]() {
        return hm_ohos_inst_export_recent_logs(outDir.c_str());
    });
}

napi_value NapiSetSileoEnabled(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1] = {nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    bool enabled = false;
    if (argc >= 1) {
        napi_get_value_bool(env, argv[0], &enabled);
    }
    return TakeRustString(env, hm_ohos_inst_set_sileo_enabled(enabled));
}

napi_value NapiSetTweaksEnabled(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1] = {nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    bool enabled = false;
    if (argc >= 1) {
        napi_get_value_bool(env, argv[0], &enabled);
    }
    return TakeRustString(env, hm_ohos_inst_set_tweaks_enabled(enabled));
}

napi_value NapiImportSileoDeb(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1] = {nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string path = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    return TakeRustString(env, hm_ohos_inst_import_sileo_deb(path.c_str()));
}

napi_value NapiSetFeatureFlags(napi_env env, napi_callback_info info) {
    size_t argc = 9;
    napi_value argv[9] = {nullptr, nullptr, nullptr, nullptr, nullptr, nullptr, nullptr, nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    bool wallpaperEnabled = false;
    bool widgetsEnabled = false;
    std::string deviceModel;
    double renderScale = 0.67;
    bool assistiveTouchEnabled = true;
    bool reduceTransparency = false;
    bool customResolutionEnabled = false;
    uint32_t customWidth = 0;
    uint32_t customHeight = 0;
    if (argc >= 1) {
        napi_get_value_bool(env, argv[0], &wallpaperEnabled);
    }
    if (argc >= 2) {
        napi_get_value_bool(env, argv[1], &widgetsEnabled);
    }
    if (argc >= 3) {
        deviceModel = ReadStringArg(env, argv[2]);
    }
    if (argc >= 4) {
        napi_get_value_double(env, argv[3], &renderScale);
    }
    if (argc >= 5) {
        napi_get_value_bool(env, argv[4], &assistiveTouchEnabled);
    }
    if (argc >= 6) {
        napi_get_value_bool(env, argv[5], &reduceTransparency);
    }
    if (argc >= 7) {
        napi_get_value_bool(env, argv[6], &customResolutionEnabled);
    }
    if (argc >= 8) {
        napi_get_value_uint32(env, argv[7], &customWidth);
    }
    if (argc >= 9) {
        napi_get_value_uint32(env, argv[8], &customHeight);
    }
    const float scaleF = static_cast<float>(renderScale);
    return QueueAsyncRustString(env, "hm_inst_set_feature_flags", [wallpaperEnabled, widgetsEnabled, deviceModel, scaleF, assistiveTouchEnabled, reduceTransparency, customResolutionEnabled, customWidth, customHeight]() {
        return hm_ohos_inst_set_feature_flags(wallpaperEnabled, widgetsEnabled, deviceModel.c_str(), scaleF, assistiveTouchEnabled, reduceTransparency, customResolutionEnabled, customWidth, customHeight);
    });
}

napi_value NapiSetActiveVm(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2] = {nullptr, nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string rootDir = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    std::string osType = argc >= 2 ? ReadStringArg(env, argv[1]) : "ios";
    return QueueAsyncRustString(env, "hm_inst_set_active_vm", [rootDir, osType]() {
        return hm_ohos_inst_set_active_vm(rootDir.c_str(), osType.c_str());
    });
}

napi_value NapiRemoveVmData(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1] = {nullptr};
    napi_get_cb_info(env, info, &argc, argv, nullptr, nullptr);
    std::string rootDir = argc >= 1 ? ReadStringArg(env, argv[0]) : "";
    return QueueAsyncRustString(env, "hm_inst_remove_vm_data", [rootDir]() {
        return hm_ohos_inst_remove_vm_data(rootDir.c_str());
    });
}

napi_value RegisterModule(napi_env env, napi_value exports) {
    napi_property_descriptor desc[] = {
        {"init", nullptr, NapiInit, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"getSnapshot", nullptr, NapiGetSnapshot, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"connectHdc", nullptr, NapiConnectHdc, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"startHuaweiSign", nullptr, NapiStartHuaweiSign, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"cancelHuaweiSign", nullptr, NapiCancelHuaweiSign, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"cancelJob", nullptr, NapiCancelJob, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"startImportIpsw", nullptr, NapiStartImportIpsw, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"startUpdateRuntime", nullptr, NapiStartUpdateRuntime, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"startUpdateComponent", nullptr, NapiStartUpdateComponent, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"listRootfsDirs", nullptr, NapiListRootfsDirs, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"closeRootfsBrowser", nullptr, NapiCloseRootfsBrowser, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"startFactoryReset", nullptr, NapiStartFactoryReset, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"startInstallIpa", nullptr, NapiStartInstallIpa, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"launchApp", nullptr, NapiLaunchApp, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"uninstallApp", nullptr, NapiUninstallApp, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"exportRecentLogs", nullptr, NapiExportRecentLogs, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"setSileoEnabled", nullptr, NapiSetSileoEnabled, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"setTweaksEnabled", nullptr, NapiSetTweaksEnabled, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"importSileoDeb", nullptr, NapiImportSileoDeb, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"setFeatureFlags", nullptr, NapiSetFeatureFlags, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"setActiveVm", nullptr, NapiSetActiveVm, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"removeVmData", nullptr, NapiRemoveVmData, nullptr, nullptr, nullptr, napi_default, nullptr},
    };
    napi_define_properties(env, exports, sizeof(desc) / sizeof(desc[0]), desc);
    return exports;
}

napi_module gInstallerModule = {
    1,
    0,
    nullptr,
    RegisterModule,
    "hm_installer",
    nullptr,
    {0},
};

} // namespace

extern "C" __attribute__((constructor)) void RegisterHmInstallerModule(void) {
    napi_module_register(&gInstallerModule);
}
