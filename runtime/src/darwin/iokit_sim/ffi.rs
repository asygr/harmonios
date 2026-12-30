//! C FFI entry points (`hm_iokit_*`, `hm_game_mode_*`, `hm_sim_*`, `hm_vpm_*`).

use super::*;

/// # Safety
/// When non-null, `root_ptr` must point to `root_len` valid readable bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_iokit_set_root_and_panel(
    root_ptr: *const c_char,
    root_len: usize,
    width: u32,
    height: u32,
    ppi: u32,
    refresh_hz: u32,
) {
    let root_opt = if !root_ptr.is_null() && root_len > 0 {
        let bytes = std::slice::from_raw_parts(root_ptr.cast::<u8>(), root_len);
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    } else {
        None
    };
    configure_root_and_panel(root_opt.as_deref(), width, height, ppi, refresh_hz);
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_present_callback(cb: Option<PresentSurfaceCallback>) {
    set_present_callback(cb);
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_gpu_present_callback(cb: Option<PresentGpuSurfaceCallback>) {
    set_gpu_present_callback(cb);
}

#[no_mangle]
pub extern "C" fn hm_sim_set_display_render_scale(scale_factor: f32) {
    set_display_render_scale(scale_factor);
}

#[no_mangle]
pub extern "C" fn hm_sim_get_display_render_scale() -> f32 {
    display_render_scale()
}

/// # Safety
/// Output pointers may be null; non-null pointers must be writable.
#[no_mangle]
pub unsafe extern "C" fn hm_sim_get_render_geometry(
    out_width: *mut u32,
    out_height: *mut u32,
    out_native_width: *mut u32,
    out_native_height: *mut u32,
) {
    let m = render_display_metrics();
    if !out_width.is_null() {
        unsafe { *out_width = m.render_width };
    }
    if !out_height.is_null() {
        unsafe { *out_height = m.render_height };
    }
    if !out_native_width.is_null() {
        unsafe { *out_native_width = m.native_width };
    }
    if !out_native_height.is_null() {
        unsafe { *out_native_height = m.native_height };
    }
}

#[no_mangle]
pub unsafe extern "C" fn hm_iokit_hid_queue_state(out_head: *mut u32, out_tail: *mut u32) {
    let hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
    let (mut h, mut t) = (0u32, 0u32);
    let want_display: u32 = if crate::darwin::sysctl::is_iphone_duo()
        && PANEL_WIDTH.load(Ordering::Acquire) > PANEL_HEIGHT.load(Ordering::Acquire)
    {
        3
    } else {
        1
    };
    let is_touch = |s: &&HidServiceBinding| {
        s.usage_page == USAGE_PAGE_DIGITIZER && s.usage == USAGE_TOUCH_SCREEN
    };
    if let Some(svc) = hid
        .services
        .iter()
        .filter(is_touch)
        .find(|s| s.display_id == want_display)
        .or_else(|| hid.services.iter().find(|s| is_touch(s)))
    {
        if !svc.host_queue.is_null() {
            h = (*(svc.host_queue.add(1) as *const AtomicU32)).load(Ordering::Acquire);
            t = (*(svc.host_queue.add(2) as *const AtomicU32)).load(Ordering::Acquire);
        }
    }
    if !out_head.is_null() {
        *out_head = h;
    }
    if !out_tail.is_null() {
        *out_tail = t;
    }
}

#[no_mangle]
pub extern "C" fn hm_iokit_on_vsync_tick(
    timestamp_ns: u64,
    period_ns: u64,
    seq: u64,
    hardware_backed: bool,
) {
    on_vsync_tick(timestamp_ns, period_ns, seq, hardware_backed);
}

/// # Safety
/// `out_ts_ns` may be null or point to writable `u64`.
#[no_mangle]
pub unsafe extern "C" fn hm_iokit_wait_next_vsync(timeout_ms: u64, out_ts_ns: *mut u64) -> u64 {
    let (seq, ts) = wait_next_vsync(timeout_ms);
    if !out_ts_ns.is_null() {
        unsafe { *out_ts_ns = ts };
    }
    seq
}

#[no_mangle]
pub extern "C" fn hm_game_mode_is_active() -> bool {
    is_game_mode_active()
}

#[no_mangle]
pub extern "C" fn hm_game_mode_set_foreground_pid(pid: u32) {
    set_foreground_game_pid(pid);
}

#[no_mangle]
pub extern "C" fn hm_game_mode_foreground_pid() -> u32 {
    foreground_game_pid()
}

#[no_mangle]
pub extern "C" fn hm_game_mode_set_overlay_count(count: u32) {
    set_system_overlay_count(count);
}

#[no_mangle]
pub extern "C" fn hm_game_mode_overlay_count() -> u32 {
    system_overlay_count()
}

/// # Safety
/// `exe_name` must be null or a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn hm_game_mode_should_throttle_daemon(
    exe_name: *const c_char,
    pid: u32,
) -> bool {
    if exe_name.is_null() {
        return false;
    }
    let Ok(name) = unsafe { std::ffi::CStr::from_ptr(exe_name) }.to_str() else {
        return false;
    };
    should_throttle_background_daemon(name, pid)
}

/// # Safety
/// `exe_name` must be null or a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn hm_game_mode_daemon_throttle_delay_ms(
    exe_name: *const c_char,
    pid: u32,
) -> u32 {
    if exe_name.is_null() {
        return 0;
    }
    let Ok(name) = unsafe { std::ffi::CStr::from_ptr(exe_name) }.to_str() else {
        return 0;
    };
    background_daemon_throttle_delay_ms(name, pid)
}

/// # Safety
/// Output pointers may be null; non-null pointers must be valid and writable.
#[no_mangle]
pub unsafe extern "C" fn hm_iokit_va_slot_capacity(
    out_shared_text: *mut bool,
    out_used: *mut u32,
    out_max: *mut u32,
) -> bool {
    let cap = va_slot_capacity_report();
    if !out_shared_text.is_null() {
        *out_shared_text = cap.shared_text_active;
    }
    if !out_used.is_null() {
        *out_used = cap.used_slots;
    }
    if !out_max.is_null() {
        *out_max = cap.max_slots;
    }
    cap.shared_text_active
}

#[no_mangle]
pub extern "C" fn hm_iokit_front_surface_id() -> u32 {
    front_surface_id()
}

#[no_mangle]
pub extern "C" fn hm_iokit_hid_touch(finger: u32, phase: u32, x: f32, y: f32, time_ns: u64) {
    inject_hid_touch(finger, phase, x, y, time_ns);
}

#[no_mangle]
pub extern "C" fn hm_iokit_hid_button(usage_page: u32, usage: u32, down: bool, time_ns: u64) {
    inject_hid_button(usage_page, usage, down, time_ns);
}

#[no_mangle]
pub extern "C" fn hm_iokit_hid_scroll(dx: f32, dy: f32, time_ns: u64) {
    inject_hid_scroll(dx, dy, time_ns);
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_duo_hinge(angle_deg: f32, posture: u32) {
    set_duo_hinge_state(angle_deg, posture);
    #[cfg(not(test))]
    {
        schedule_hinge_sample();
        schedule_duo_case_represent();
    }
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_duo_show_bezel(show: bool) {
    set_duo_show_bezel(show);
    #[cfg(not(test))]
    schedule_duo_case_represent();
}

#[no_mangle]
pub extern "C" fn hm_iokit_is_iphone_duo() -> bool {
    crate::darwin::sysctl::is_iphone_duo()
}

#[no_mangle]
pub extern "C" fn hm_iokit_get_duo_touch_rotation() -> u32 {
    DUO_TOUCH_ROT_DEG.load(Ordering::Acquire)
}

#[no_mangle]
pub unsafe extern "C" fn hm_iokit_get_duo_touch_rect(out_rect: *mut f32) -> bool {
    if out_rect.is_null() {
        return false;
    }
    if let Some(rect) = duo_touch_rect() {
        unsafe {
            *out_rect.add(0) = rect[0];
            *out_rect.add(1) = rect[1];
            *out_rect.add(2) = rect[2];
            *out_rect.add(3) = rect[3];
        }
        true
    } else {
        false
    }
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_duo_crease(x: f32, y: f32, w: f32, h: f32) {
    set_duo_crease_rect(x, y, w, h);
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_display_geometry(width_px: u32, height_px: u32, ppi: u32, hz: u32) {
    // This call comes from ArkUI. A live posture switch can block behind an
    // IOKit reader or Mach IPC. Serialize the work off the application's UI
    // thread, keeping the latest request if several arrive while it is busy.
    #[cfg(not(test))]
    {
        type Geometry = (u32, u32, u32, u32);
        static TX: std::sync::OnceLock<Option<std::sync::mpsc::Sender<Geometry>>> =
            std::sync::OnceLock::new();
        let tx = TX.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("hm-panel".into())
                .spawn(move || {
                    while let Ok(first) = rx.recv() {
                        let (w, h, p, rate) = rx.try_iter().last().unwrap_or(first);
                        set_display_geometry(w, h, p, rate);
                    }
                })
                .ok()
                .map(|_| tx)
        });
        if let Some(tx) = tx {
            let _ = tx.send((width_px, height_px, ppi, hz));
            return;
        }
    }
    set_display_geometry(width_px, height_px, ppi, hz);
}

#[no_mangle]
pub extern "C" fn hm_locationd_diag() -> u32 {
    crate::services::locationd::diag_bits()
}

#[no_mangle]
pub extern "C" fn hm_springboard_boot_flags() -> u32 {
    crate::services::locationd::springboard_boot_flags()
}

#[no_mangle]
pub extern "C" fn hm_iokit_hid_orientation(
    orientation: u32,
    time_ns: u64,
    head_out: *mut u32,
    tail_out: *mut u32,
    pid_out: *mut u32,
) -> i32 {
    let (status, h, t, p) = inject_hid_orientation(orientation, time_ns);
    if !head_out.is_null() {
        unsafe { *head_out = h };
    }
    if !tail_out.is_null() {
        unsafe { *tail_out = t };
    }
    if !pid_out.is_null() {
        unsafe { *pid_out = p };
    }
    status
}

#[no_mangle]
pub extern "C" fn hm_iokit_hid_motion(
    ax: f64,
    ay: f64,
    az: f64,
    gx: f64,
    gy: f64,
    gz: f64,
    time_ns: u64,
) {
    inject_hid_motion(ax, ay, az, gx, gy, gz, time_ns);
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_battery(percent: u32, charging: bool, external: bool) {
    BATTERY_ENV_LOADED.store(true, Ordering::Release);
    BATTERY_PERCENT.store(percent.clamp(1, 100), Ordering::Release);
    BATTERY_CHARGING.store(charging, Ordering::Release);
    BATTERY_EXTERNAL.store(external, Ordering::Release);
}

/// # Safety
/// `dev_name_ptr` must be null or a valid NUL-terminated C string; non-null output pointers must be writable.
#[no_mangle]
pub unsafe extern "C" fn hm_iokit_resolve_disk_node(
    dev_name_ptr: *const c_char,
    out_raw: *mut bool,
    out_rdev: *mut u32,
    out_image_buf: *mut u8,
    image_buf_cap: usize,
) -> bool {
    if dev_name_ptr.is_null() {
        return false;
    }
    let Ok(name) = std::ffi::CStr::from_ptr(dev_name_ptr).to_str() else {
        return false;
    };
    let Some((raw, rdev, img_opt)) = resolve_disk_node(name) else {
        return false;
    };
    if !out_raw.is_null() {
        *out_raw = raw;
    }
    if !out_rdev.is_null() {
        *out_rdev = rdev;
    }
    if !out_image_buf.is_null() && image_buf_cap > 0 {
        *out_image_buf = 0;
        if let Some(img) = img_opt {
            let s = img.to_string_lossy();
            let b = s.as_bytes();
            if b.len() < image_buf_cap {
                std::ptr::copy_nonoverlapping(b.as_ptr(), out_image_buf, b.len());
                *out_image_buf.add(b.len()) = 0;
            }
        }
    }
    true
}

/// Bind a standalone HarmonyOS `UIAbility` window (`window_id` + `swapchain_handle`) to a
/// virtual iOS PID inside the shared VPM session so its GPU `IOSurface` frames project directly
/// to that window.
///
/// # Safety
/// `bundle_id` must be null or a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_attach_app_window(
    pid: u32,
    window_id: u64,
    swapchain_handle: u64,
    bundle_id: *const c_char,
    cb: Option<PresentProjectedSurfaceCallback>,
) -> bool {
    let bid = if bundle_id.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(bundle_id) }
            .to_string_lossy()
            .into_owned()
    };
    attach_app_window(ProjectedWindow {
        pid,
        window_id,
        swapchain_handle,
        bundle_id: bid,
        present_cb: cb,
    })
}

/// Detach any standalone HarmonyOS window projection previously registered for `pid`.
#[no_mangle]
pub extern "C" fn hm_vpm_detach_app_window(pid: u32) -> bool {
    detach_app_window(pid)
}

/// Look up the projected HarmonyOS window binding for `pid`.
///
/// # Safety
/// Non-null output pointers must be aligned and writable.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_lookup_app_window(
    pid: u32,
    out_window_id: *mut u64,
    out_swapchain: *mut u64,
) -> bool {
    let Some(win) = lookup_app_window(pid) else {
        return false;
    };
    if !out_window_id.is_null() {
        unsafe { *out_window_id = win.window_id };
    }
    if !out_swapchain.is_null() {
        unsafe { *out_swapchain = win.swapchain_handle };
    }
    true
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_brightness_callback(cb: Option<SetBrightnessCallback>) {
    set_brightness_callback(cb);
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_display_brightness(brightness: f32) {
    set_display_brightness(brightness, true);
}

#[no_mangle]
pub extern "C" fn hm_iokit_get_display_brightness() -> f32 {
    display_brightness()
}

#[no_mangle]
pub extern "C" fn hm_iokit_brightness_seq() -> u64 {
    display_brightness_seq()
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_audio_callbacks(
    out_ctrl: Option<AudioOutputControlCallback>,
    out_write: Option<AudioOutputWriteCallback>,
    in_ctrl: Option<AudioInputControlCallback>,
    in_read: Option<AudioInputReadCallback>,
) {
    set_audio_callbacks(out_ctrl, out_write, in_ctrl, in_read);
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_mic_permission(granted: bool) {
    set_mic_permission(granted);
}

#[no_mangle]
pub extern "C" fn hm_iokit_is_mic_permission_granted() -> bool {
    is_mic_permission_granted()
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_audio_volume(volume: f32) {
    set_audio_volume(volume);
}

#[no_mangle]
pub extern "C" fn hm_iokit_get_audio_volume() -> f32 {
    audio_volume()
}

#[no_mangle]
pub extern "C" fn hm_iokit_audio_volume_seq() -> u64 {
    audio_volume_seq()
}

#[no_mangle]
pub extern "C" fn hm_iokit_get_wifi_enabled() -> bool {
    wifi_effective_enabled()
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_wifi_enabled(enabled: bool) {
    set_wifi_user_enabled(enabled);
}

#[no_mangle]
pub extern "C" fn hm_iokit_get_cellular_enabled() -> bool {
    cellular_effective_enabled()
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_cellular_enabled(enabled: bool) {
    set_cellular_user_enabled(enabled);
}

#[no_mangle]
pub extern "C" fn hm_iokit_get_bt_user_enabled() -> bool {
    bluetooth_effective_enabled()
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_bt_user_enabled(enabled: bool) {
    set_bt_user_enabled(enabled);
}

#[no_mangle]
pub extern "C" fn hm_iokit_get_airplane_mode() -> bool {
    airplane_mode_enabled()
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_airplane_mode(enabled: bool) {
    set_airplane_mode_enabled(enabled);
}

#[no_mangle]
pub extern "C" fn hm_iokit_external_network_allowed() -> bool {
    external_network_allowed()
}

/// # Safety
/// `pcm_ptr` must be valid for `byte_len` readable bytes when `byte_len > 0`.
#[no_mangle]
pub unsafe extern "C" fn hm_iokit_audio_output_write(
    pcm_ptr: *const u8,
    byte_len: usize,
    sample_rate: u32,
    channels: u32,
) -> i32 {
    if pcm_ptr.is_null() || byte_len == 0 {
        return 0;
    }
    let slice = unsafe { std::slice::from_raw_parts(pcm_ptr, byte_len) };
    audio_output_write(slice, sample_rate, channels)
}

/// # Safety
/// `out_ptr` must be valid for `cap_bytes` writable bytes when `cap_bytes > 0`.
#[no_mangle]
pub unsafe extern "C" fn hm_iokit_audio_input_read(out_ptr: *mut u8, cap_bytes: usize) -> i32 {
    if out_ptr.is_null() || cap_bytes == 0 {
        return 0;
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(out_ptr, cap_bytes) };
    audio_input_read(slice)
}

#[no_mangle]
pub extern "C" fn hm_iokit_set_bluetooth_state(cb_state: u32, powered_on: bool) {
    set_bluetooth_state(cb_state, powered_on);
}

#[no_mangle]
pub extern "C" fn hm_iokit_get_bluetooth_state() -> u32 {
    bluetooth_state()
}

/// Register a shared event for `(pid, port)` and write the final non-zero port
/// to `out_port` when non-null. Returns the kernel shared event ID.
///
/// # Safety
/// `out_port`, if non-null, must be valid for a single `u32` write.
#[no_mangle]
pub unsafe extern "C" fn hm_iokit_shared_event_register(
    pid: u32,
    port: u32,
    out_port: *mut u32,
) -> u64 {
    let (id, final_port) = register_shared_event(pid, port);
    if !out_port.is_null() {
        unsafe {
            *out_port = final_port;
        }
    }
    id
}

#[no_mangle]
pub extern "C" fn hm_iokit_shared_event_lookup(pid: u32, port: u32) -> u64 {
    lookup_shared_event(pid, port)
}

#[no_mangle]
pub extern "C" fn hm_iokit_shared_event_retain(event_id: u64, pid: u32, port: u32) -> bool {
    retain_shared_event(event_id, pid, port)
}

#[no_mangle]
pub extern "C" fn hm_iokit_shared_event_signal(event_id: u64, value: u64) -> u64 {
    signal_shared_event(event_id, value)
}

#[no_mangle]
pub extern "C" fn hm_iokit_shared_event_value(event_id: u64) -> u64 {
    shared_event_value(event_id)
}

#[no_mangle]
pub extern "C" fn hm_iokit_shared_event_wait(event_id: u64, value: u64, timeout_ms: u64) -> bool {
    wait_shared_event(event_id, value, timeout_ms)
}

#[no_mangle]
pub extern "C" fn hm_iokit_shared_event_unregister(pid: u32, port: u32, event_id: u64) {
    unregister_shared_event(pid, port, event_id);
}

#[no_mangle]
pub extern "C" fn hm_iokit_shared_event_signal_gen() -> u64 {
    SHARED_EVENT_SIGNAL_GEN.load(Ordering::Acquire)
}

