//! C ABI exports for the HarmonyOS on-device Installer native NAPI bridge.

pub mod engine;
pub mod ios_root_apps;
pub mod jailbreak;

use engine::OhosInstallerEngine;
use serde_json::json;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::PathBuf;

fn cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
}

fn into_cstr(s: String) -> *mut c_char {
    let clean = s.replace('\0', " ");
    CString::new(clean)
        .unwrap_or_else(|_| CString::new("{}").unwrap())
        .into_raw()
}

fn ok_json(data: serde_json::Value) -> *mut c_char {
    into_cstr(json!({ "ok": true, "data": data }).to_string())
}

fn err_json(msg: impl Into<String>) -> *mut c_char {
    into_cstr(json!({ "ok": false, "error": msg.into() }).to_string())
}

/// Free a C string allocated by `hm_ohos_inst_*`.
///
/// # Safety
/// `ptr` must be null or a pointer previously returned by an `hm_ohos_inst_*`
/// function in this library and freed at most once.
#[no_mangle]
pub unsafe extern "C" fn hm_ohos_inst_free_str(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_init(
    files_dir: *const c_char,
    templates_dir: *const c_char,
) -> *mut c_char {
    let fd = PathBuf::from(cstr(files_dir));
    let td = PathBuf::from(cstr(templates_dir));
    match OhosInstallerEngine::init(fd, td) {
        Ok(eng) => ok_json(serde_json::to_value(eng.get_snapshot()).unwrap_or_default()),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_get_snapshot() -> *mut c_char {
    match OhosInstallerEngine::get() {
        Ok(eng) => ok_json(serde_json::to_value(eng.get_snapshot()).unwrap_or_default()),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_connect_hdc(addr: *const c_char) -> *mut c_char {
    let a = cstr(addr);
    match OhosInstallerEngine::get().and_then(|eng| eng.connect_device(&a)) {
        Ok(dev) => ok_json(serde_json::to_value(dev).unwrap_or_default()),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_start_huawei_sign() -> *mut c_char {
    match OhosInstallerEngine::get().and_then(|eng| eng.start_huawei_auto_sign()) {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_cancel_huawei_sign() -> *mut c_char {
    match OhosInstallerEngine::get() {
        Ok(eng) => {
            eng.cancel_huawei_auth();
            ok_json(json!({ "cancelled": true }))
        }
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_cancel_job() -> *mut c_char {
    match OhosInstallerEngine::get() {
        Ok(eng) => {
            eng.cancel_current_job();
            ok_json(json!({ "cancelled": true }))
        }
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_start_import_ipsw(
    ipsw_path: *const c_char,
    target_root_dir: *const c_char,
    target_label: *const c_char,
) -> *mut c_char {
    let path = cstr(ipsw_path);
    let root_dir = cstr(target_root_dir);
    let label = cstr(target_label);
    match OhosInstallerEngine::get()
        .and_then(|eng| eng.start_import_ipsw_and_install_env(path, root_dir, label))
    {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_start_update_runtime() -> *mut c_char {
    match OhosInstallerEngine::get().and_then(|eng| eng.start_update_runtime()) {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_start_update_component(
    component: *const c_char,
    ipsw_path: *const c_char,
    selected_paths_json: *const c_char,
) -> *mut c_char {
    let comp = cstr(component);
    let path = cstr(ipsw_path);
    let sel_raw = cstr(selected_paths_json);
    let selected_paths: Vec<String> = if sel_raw.trim().is_empty() {
        Vec::new()
    } else {
        match serde_json::from_str(&sel_raw) {
            Ok(v) => v,
            Err(e) => return err_json(format!("selectedPaths JSON 格式无效: {e}")),
        }
    };
    match OhosInstallerEngine::get()
        .and_then(|eng| eng.start_update_component(comp, path, selected_paths))
    {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_list_rootfs_dirs(
    ipsw_path: *const c_char,
    rel_path: *const c_char,
) -> *mut c_char {
    let path = cstr(ipsw_path);
    let rel = cstr(rel_path);
    match OhosInstallerEngine::get().and_then(|eng| eng.list_rootfs_dirs(&path, &rel)) {
        Ok(entries) => ok_json(serde_json::to_value(entries).unwrap_or_default()),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_close_rootfs_browser() -> *mut c_char {
    match OhosInstallerEngine::get() {
        Ok(eng) => {
            eng.close_rootfs_browser();
            ok_json(json!({ "closed": true }))
        }
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_start_factory_reset() -> *mut c_char {
    match OhosInstallerEngine::get().and_then(|eng| eng.start_factory_reset()) {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_start_install_ipa(
    ipa_path: *const c_char,
    launch: bool,
) -> *mut c_char {
    let path = cstr(ipa_path);
    match OhosInstallerEngine::get().and_then(|eng| eng.start_install_ipa(path, launch)) {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_launch_app(
    module_name: *const c_char,
    ability_name: *const c_char,
    bundle_id: *const c_char,
) -> *mut c_char {
    let m = cstr(module_name);
    let a = cstr(ability_name);
    let b = cstr(bundle_id);
    match OhosInstallerEngine::get().and_then(|eng| eng.launch_app(&m, &a, &b)) {
        Ok(out) => ok_json(json!({ "output": out })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_uninstall_app(
    module_name: *const c_char,
    bundle_id: *const c_char,
    container_uuid: *const c_char,
) -> *mut c_char {
    let m = cstr(module_name);
    let b = cstr(bundle_id);
    let u = cstr(container_uuid);
    match OhosInstallerEngine::get().and_then(|eng| eng.uninstall_app(&m, &b, &u)) {
        Ok(out) => ok_json(json!({ "output": out })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_export_recent_logs(out_dir: *const c_char) -> *mut c_char {
    let dir = PathBuf::from(cstr(out_dir));
    match OhosInstallerEngine::get().and_then(|eng| eng.export_recent_logs(&dir)) {
        Ok(info) => ok_json(serde_json::to_value(info).unwrap_or_default()),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_set_sileo_enabled(enabled: bool) -> *mut c_char {
    match OhosInstallerEngine::get().and_then(|eng| eng.start_set_sileo_enabled(enabled)) {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_set_tweaks_enabled(enabled: bool) -> *mut c_char {
    match OhosInstallerEngine::get().and_then(|eng| eng.start_set_tweaks_enabled(enabled)) {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_import_sileo_deb(deb_path: *const c_char) -> *mut c_char {
    let path = cstr(deb_path);
    match OhosInstallerEngine::get().and_then(|eng| eng.start_import_sileo_deb(path)) {
        Ok(()) => ok_json(json!({ "started": true })),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_set_feature_flags(
    wallpaper_enabled: bool,
    widgets_enabled: bool,
    device_model: *const c_char,
    render_scale: f32,
    assistive_touch_enabled: bool,
    reduce_transparency: bool,
    custom_resolution_enabled: bool,
    custom_width: u32,
    custom_height: u32,
) -> *mut c_char {
    let model = cstr(device_model);
    match OhosInstallerEngine::get().and_then(|eng| {
        eng.set_feature_flags(
            wallpaper_enabled,
            widgets_enabled,
            model,
            render_scale,
            assistive_touch_enabled,
            reduce_transparency,
            custom_resolution_enabled,
            custom_width,
            custom_height,
        )
    }) {
        Ok(flags) => ok_json(serde_json::to_value(flags).unwrap_or_default()),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_set_active_vm(
    root_dir: *const c_char,
    os_type: *const c_char,
) -> *mut c_char {
    let root = cstr(root_dir);
    let os = cstr(os_type);
    match OhosInstallerEngine::get().and_then(|eng| eng.set_active_vm(root, os)) {
        Ok(dev) => ok_json(serde_json::to_value(dev).unwrap_or_default()),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn hm_ohos_inst_remove_vm_data(root_dir: *const c_char) -> *mut c_char {
    let root = cstr(root_dir);
    match OhosInstallerEngine::get().and_then(|eng| eng.remove_vm_data(root)) {
        Ok(msg) => ok_json(json!({ "message": msg })),
        Err(e) => err_json(e),
    }
}
