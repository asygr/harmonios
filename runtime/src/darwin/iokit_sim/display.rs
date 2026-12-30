//! Display geometry, scaling tiers, VSync, Game Mode, projected windows,
//! iPhone Duo hinge/posture state, and hardware status toggles.

use super::*;

/// Standalone HarmonyOS `UIAbility` window binding for a virtual iOS PID running
/// inside the shared VPM simulator.
#[derive(Clone, Debug)]
pub struct ProjectedWindow {
    pub pid: u32,
    pub window_id: u64,
    pub swapchain_handle: u64,
    pub bundle_id: String,
    pub present_cb: Option<PresentProjectedSurfaceCallback>,
}

pub(super) fn projected_windows_lock() -> &'static Mutex<HashMap<u32, ProjectedWindow>> {
    static PROJECTED_WINDOWS: OnceLock<Mutex<HashMap<u32, ProjectedWindow>>> = OnceLock::new();
    PROJECTED_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Bind a virtual iOS process (`pid`) to an independent HarmonyOS `UIAbility`
/// window (`window_id` + `swapchain_handle`) inside the shared VPM session.
pub fn attach_app_window(window: ProjectedWindow) -> bool {
    if window.pid == 0 {
        return false;
    }
    projected_windows_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(window.pid, window);
    true
}

/// Detach any standalone HarmonyOS window projection bound to `pid`.
pub fn detach_app_window(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    projected_windows_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&pid)
        .is_some()
}

/// Look up the projected HarmonyOS window binding for `pid`, if attached.
pub fn lookup_app_window(pid: u32) -> Option<ProjectedWindow> {
    projected_windows_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&pid)
        .cloned()
}

/// Route `surface_id` to a standalone HarmonyOS `UIAbility` swapchain when its
/// GPU `IOSurface` owner PID has an attached [`ProjectedWindow`].
pub fn try_present_projected_surface(
    swap_id: u32,
    surface_id: u32,
    direct_scanout: bool,
) -> bool {
    if surface_id == 0 {
        return false;
    }
    let Some(backing) = crate::iosurface::table().lookup_gpu_image(surface_id) else {
        return false;
    };
    if backing.owner_pid == 0 {
        return false;
    }
    let Some(win) = lookup_app_window(backing.owner_pid) else {
        return false;
    };
    let Some(cb) = win.present_cb else {
        return false;
    };
    cb(
        win.window_id,
        win.swapchain_handle,
        swap_id,
        surface_id,
        direct_scanout,
    )
}

pub(super) static PANEL_WIDTH: AtomicU32 = AtomicU32::new(1284);
pub(super) static PANEL_HEIGHT: AtomicU32 = AtomicU32::new(2778);
pub(super) static PANEL_PPI: AtomicU32 = AtomicU32::new(458);
pub(super) static PANEL_REFRESH_HZ: AtomicU32 = AtomicU32::new(120);

/// iPhone Duo (`iPhone19,4`) posture constants for lock-free hinge state.
pub const DUO_POSTURE_FOLDED: u32 = 0;
pub const DUO_POSTURE_HALF_FOLDED: u32 = 1;
pub const DUO_POSTURE_EXPANDED: u32 = 2;

pub(super) static DUO_HINGE_ANGLE_MILLIDEG: AtomicU32 = AtomicU32::new(0);
pub(super) static DUO_POSTURE: AtomicU32 = AtomicU32::new(DUO_POSTURE_FOLDED);
pub(super) static DUO_SHOW_BEZEL: AtomicBool = AtomicBool::new(true);
pub(super) static DUO_CREASE_RECT_BITS: [AtomicU32; 4] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];
/// Normalized screen rect `[u0, v0, u1, v1]` inside the full-stage Duo XComponent,
/// updated by `DuoFoldRenderer` on each frame so touch hits stay 1:1 pixel-accurate.
pub(super) static DUO_TOUCH_RECT_BITS: [AtomicU32; 4] = [
    AtomicU32::new(0),          // 0.0
    AtomicU32::new(0),          // 0.0
    AtomicU32::new(0x3f80_0000), // 1.0
    AtomicU32::new(0x3f80_0000), // 1.0
];
/// Clockwise-degree rotation (0/90/180/270) the renderer applies to the inner panel texture;
/// touch must apply the same UV transform to land in portrait digitizer space.
pub(super) static DUO_TOUCH_ROT_DEG: AtomicU32 = AtomicU32::new(0);
pub(super) static DUO_TOUCH_RECT_ACTIVE: AtomicBool = AtomicBool::new(false);
pub(super) static DUO_OUTER_SURFACE_ID: AtomicU32 = AtomicU32::new(0);
pub(super) static DUO_INNER_SURFACE_ID: AtomicU32 = AtomicU32::new(0);

/// True when the unfolded inner panel is the active main display (landscape-native
/// 2853x2007 / nativeRotation 270 on iPhone Duo).
pub fn duo_inner_is_main() -> bool {
    crate::darwin::sysctl::is_iphone_duo()
        && PANEL_WIDTH.load(Ordering::Acquire) > PANEL_HEIGHT.load(Ordering::Acquire)
}

pub fn set_duo_touch_rotation(deg: u32) {
    DUO_TOUCH_ROT_DEG.store(deg % 360, Ordering::Release);
}

pub fn set_duo_touch_rect(u0: f32, v0: f32, u1: f32, v1: f32) {
    if !(u0.is_finite() && v0.is_finite() && u1.is_finite() && v1.is_finite()) {
        return;
    }
    let u0 = u0.clamp(0.0, 1.0);
    let v0 = v0.clamp(0.0, 1.0);
    let u1 = u1.clamp(u0 + 0.01, 1.0);
    let v1 = v1.clamp(v0 + 0.01, 1.0);
    DUO_TOUCH_RECT_BITS[0].store(u0.to_bits(), Ordering::Relaxed);
    DUO_TOUCH_RECT_BITS[1].store(v0.to_bits(), Ordering::Relaxed);
    DUO_TOUCH_RECT_BITS[2].store(u1.to_bits(), Ordering::Relaxed);
    DUO_TOUCH_RECT_BITS[3].store(v1.to_bits(), Ordering::Relaxed);
    DUO_TOUCH_RECT_ACTIVE.store(true, Ordering::Release);
}

pub fn duo_touch_rect() -> Option<[f32; 4]> {
    if !DUO_TOUCH_RECT_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    Some([
        f32::from_bits(DUO_TOUCH_RECT_BITS[0].load(Ordering::Relaxed)),
        f32::from_bits(DUO_TOUCH_RECT_BITS[1].load(Ordering::Relaxed)),
        f32::from_bits(DUO_TOUCH_RECT_BITS[2].load(Ordering::Relaxed)),
        f32::from_bits(DUO_TOUCH_RECT_BITS[3].load(Ordering::Relaxed)),
    ])
}

pub fn record_duo_panel_surface(display: u8, layers: &[u32]) {
    if !crate::darwin::sysctl::is_iphone_duo() {
        return;
    }
    if let Some(&sid) = layers.iter().find(|&&id| id != 0) {
        let is_inner = (display == 0) == duo_inner_is_main();
        if is_inner {
            DUO_INNER_SURFACE_ID.store(sid, Ordering::Release);
        } else {
            DUO_OUTER_SURFACE_ID.store(sid, Ordering::Release);
        }
    }
}

/// Returns `(outer_surface_id, inner_surface_id)` cached from Duo display swaps.
pub fn duo_panel_surface_ids() -> (u32, u32) {
    (
        DUO_OUTER_SURFACE_ID.load(Ordering::Acquire),
        DUO_INNER_SURFACE_ID.load(Ordering::Acquire),
    )
}

#[cfg(not(test))]
pub(super) fn schedule_duo_case_represent() {
    if !crate::darwin::sysctl::is_iphone_duo() {
        return;
    }
    if PRESENT_GPU_CALLBACK.load(Ordering::Acquire) == 0 {
        return;
    }
    static WAKE: OnceLock<std::sync::Arc<(Mutex<bool>, Condvar)>> = OnceLock::new();
    let pair = WAKE.get_or_init(|| {
        let p = std::sync::Arc::new((Mutex::new(false), Condvar::new()));
        let bg = p.clone();
        let _ = std::thread::Builder::new()
            .name("hm-duo-case".into())
            .spawn(move || {
                let (lock, cv) = &*bg;
                loop {
                    {
                        let mut dirty = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !*dirty {
                            dirty = cv.wait(dirty).unwrap_or_else(|e| e.into_inner());
                        }
                        *dirty = false;
                    }
                    let raw_gpu_cb = PRESENT_GPU_CALLBACK.load(Ordering::Acquire);
                    if raw_gpu_cb == 0 {
                        continue;
                    }
                    let (outer_id, inner_id) = duo_panel_surface_ids();
                    let sid = if INNER_PANEL_ON.load(Ordering::Acquire) {
                        if inner_id != 0 {
                            inner_id
                        } else {
                            FRONT_SURFACE_ID.load(Ordering::Acquire)
                        }
                    } else if outer_id != 0 {
                        outer_id
                    } else {
                        FRONT_SURFACE_ID.load(Ordering::Acquire)
                    };
                    if sid != 0 {
                        let gpu_cb: PresentGpuSurfaceCallback =
                            unsafe { std::mem::transmute(raw_gpu_cb) };
                        let _ = gpu_cb(0, sid, std::ptr::null(), 0, false);
                    }
                }
            });
        p
    });
    let (lock, cv) = &**pair;
    if let Ok(mut dirty) = lock.lock() {
        *dirty = true;
        cv.notify_one();
    }
}

/// Update iPhone Duo hinge angle (`0.0..=180.0` deg) and posture (`0..=2`).
/// Lock-free and safe to call from NAPI or UI threads.
pub fn set_duo_hinge_state(angle_deg: f32, posture: u32) {
    let angle = if angle_deg.is_finite() {
        angle_deg.clamp(0.0, 180.0)
    } else {
        180.0
    };
    let millideg = (angle * 1000.0).round() as u32;
    DUO_HINGE_ANGLE_MILLIDEG.store(millideg, Ordering::Release);
    DUO_POSTURE.store(posture.clamp(DUO_POSTURE_FOLDED, DUO_POSTURE_EXPANDED), Ordering::Release);
}

/// Update whether the 3D titanium case/bezel is rendered around the iPhone Duo display.
pub fn set_duo_show_bezel(show: bool) {
    DUO_SHOW_BEZEL.store(show, Ordering::Release);
}

/// Returns whether the 3D titanium case/bezel should be rendered for iPhone Duo.
pub fn duo_show_bezel() -> bool {
    DUO_SHOW_BEZEL.load(Ordering::Acquire)
}

/// Update iPhone Duo hinge crease rect (`x, y, w, h` in guest pt).
/// Sanitizes NaN/Inf to `0.0` and negative width/height to `0.0`.
pub fn set_duo_crease_rect(x: f32, y: f32, w: f32, h: f32) {
    let sanitize_pos = |v: f32| if v.is_finite() { v } else { 0.0 };
    let sanitize_dim = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
    let vals = [
        sanitize_pos(x),
        sanitize_pos(y),
        sanitize_dim(w),
        sanitize_dim(h),
    ];
    for (slot, val) in DUO_CREASE_RECT_BITS.iter().zip(vals) {
        slot.store(val.to_bits(), Ordering::Release);
    }
}

/// Return `(angle_deg, posture, [x, y, w, h])` snapshot of iPhone Duo hinge state.
pub fn duo_state_snapshot() -> (f32, u32, [f32; 4]) {
    let angle_deg = DUO_HINGE_ANGLE_MILLIDEG.load(Ordering::Acquire) as f32 / 1000.0;
    let posture = DUO_POSTURE.load(Ordering::Acquire);
    let rect = [
        f32::from_bits(DUO_CREASE_RECT_BITS[0].load(Ordering::Acquire)),
        f32::from_bits(DUO_CREASE_RECT_BITS[1].load(Ordering::Acquire)),
        f32::from_bits(DUO_CREASE_RECT_BITS[2].load(Ordering::Acquire)),
        f32::from_bits(DUO_CREASE_RECT_BITS[3].load(Ordering::Acquire)),
    ];
    (angle_deg, posture, rect)
}

pub(super) static DUO_RECONFIG_EPOCH: AtomicU32 = AtomicU32::new(0);

/// Update active panel geometry atomically with range guards.
pub fn set_display_geometry(width_px: u32, height_px: u32, ppi: u32, hz: u32) {
    let prev_w = PANEL_WIDTH.load(Ordering::Acquire);
    let prev_h = PANEL_HEIGHT.load(Ordering::Acquire);
    if width_px >= 64 {
        PANEL_WIDTH.store(width_px, Ordering::Release);
    }
    if height_px >= 64 {
        PANEL_HEIGHT.store(height_px, Ordering::Release);
    }
    if (72..=1000).contains(&ppi) {
        PANEL_PPI.store(ppi, Ordering::Release);
    }
    if (24..=240).contains(&hz) {
        PANEL_REFRESH_HZ.store(hz, Ordering::Release);
    }
    let new_w = PANEL_WIDTH.load(Ordering::Acquire);
    let new_h = PANEL_HEIGHT.load(Ordering::Acquire);
    let is_duo = crate::darwin::sysctl::is_iphone_duo();
    if is_duo {
        let unfolded = new_w > new_h;
        PANEL_ON.store(!unfolded, Ordering::Release);
        INNER_PANEL_ON.store(unfolded, Ordering::Release);
    }
    let duo_panel_switched = is_duo
        && prev_w >= 64
        && prev_h >= 64
        && (prev_w <= prev_h) != (new_w <= new_h);
    let (loaded, ios_root_for_reconfig) = {
        // A reader overlapping the one-shot panel switch must not lose its timings.
        let mut reg = registry_lock().write().unwrap_or_else(|e| e.into_inner());
        if reg.loaded {
            sync_display_timing(&mut reg);
        }
        (reg.loaded, reg.ios_root.clone())
    };
    if duo_panel_switched {
        // Invalidate stale MobileGestalt cache so the next launch picks up the
        // new Duo panel geometry without killing live backboardd/SpringBoard
        // (launchd does not reliably respawn SpringBoard after runningboardd
        // kills it, which left the device stuck on a spinner forever).
        if let Some(root) = ios_root_for_reconfig {
            let mg_cache = root.join(
                "private/var/containers/Shared/SystemGroup/systemgroup.com.apple.mobilegestaltcache/Library/Caches/com.apple.MobileGestalt.plist",
            );
            let _ = std::fs::remove_file(&mg_cache);
            let _ = std::fs::remove_file(root.join("private/var/.mg_cache_mode_v1"));
        }
        let _ = DUO_RECONFIG_EPOCH.fetch_add(1, Ordering::AcqRel);
        if loaded {
            // A stationary host produces no sensor edge. Wake the existing subscriber
            // after releasing the registry lock (inject_hid_orientation reads it).
            // On iPhone Duo (`DisplayRotation = 270` when unfolded), the upright wide-fold
            // landscape layout is already native orientation `1` (Portrait); sending `3`
            // rotates AxisAlignableSplit2007 an extra 90° CW into the bottom-right corner.
            let orient = if is_duo { 1 } else if new_w > new_h { 3 } else { 1 };
            inject_hid_orientation(orient, 0);
        }
    }
}
pub(super) static INNER_PANEL_ON: AtomicBool = AtomicBool::new(true);
pub(super) static PANEL_ON: AtomicBool = AtomicBool::new(true);
pub(super) static RINGER_ON: AtomicBool = AtomicBool::new(true);
pub(super) static CURRENT_ORIENTATION: AtomicU32 = AtomicU32::new(1); // UIDeviceOrientationPortrait
pub(super) static FIRST_ORIENTATION_SENT: AtomicBool = AtomicBool::new(false);
pub(super) static SWAP_COUNTER: AtomicU32 = AtomicU32::new(0);
pub(super) static FRONT_SURFACE_ID: AtomicU32 = AtomicU32::new(0);

/// Render resolution scaling factor encoded as `f32::to_bits()`.
/// `0` means auto-select based on `HM_SIM_RENDER_SCALE` env var or 3K panel heuristic.
pub(super) static RENDER_SCALE_BITS: AtomicU32 = AtomicU32::new(0);
pub(super) static RENDER_SCALE_ENV_LOADED: AtomicBool = AtomicBool::new(false);

pub(super) static BATTERY_PERCENT: AtomicU32 = AtomicU32::new(85);
pub(super) static BATTERY_CHARGING: AtomicBool = AtomicBool::new(false);
pub(super) static BATTERY_EXTERNAL: AtomicBool = AtomicBool::new(false);
pub(super) static BATTERY_ENV_LOADED: AtomicBool = AtomicBool::new(false);

pub(super) static PRESENT_CALLBACK: AtomicUsize = AtomicUsize::new(0);
pub(super) static PRESENT_GPU_CALLBACK: AtomicUsize = AtomicUsize::new(0);

// Virtual backlight, audio, and radio state bridges live in `crate::darwin::devices`.
pub use crate::darwin::devices::audio::{
    input_control as audio_input_control, input_read as audio_input_read,
    is_mic_permission_granted, output_control as audio_output_control,
    output_write as audio_output_write, set_callbacks as set_audio_callbacks,
    set_mic_permission, set_volume as set_audio_volume, volume as audio_volume,
    volume_seq as audio_volume_seq,
};
pub use crate::darwin::devices::backlight::{
    brightness as display_brightness, sequence as display_brightness_seq,
    set_callback as set_brightness_callback,
};
pub use crate::darwin::devices::bluetooth::{
    airplane_mode_enabled, bluetooth_effective_enabled, bluetooth_powered_on, bluetooth_state,
    bt_user_enabled, cellular_effective_enabled, cellular_user_enabled, external_network_allowed,
    set_cellular_user_enabled, set_wifi_user_enabled, wifi_effective_enabled, wifi_user_enabled,
};

pub fn set_display_brightness(brightness: f32, notify_host: bool) {
    let clamped = crate::darwin::devices::backlight::set_brightness(brightness, notify_host);
    if let Ok(mut reg) = registry_lock().try_write() {
        if reg.loaded {
            sync_backlight_properties(&mut reg, clamped);
        }
    }
}

pub fn set_bluetooth_state(cb_state: u32, powered_on: bool) {
    crate::darwin::devices::bluetooth::set_bluetooth_state(cb_state, powered_on);
    if let Ok(mut reg) = registry_lock().try_write() {
        if reg.loaded {
            sync_bluetooth_properties(&mut reg, powered_on);
        }
    }
}

pub fn set_bt_user_enabled(enabled: bool) {
    crate::darwin::devices::bluetooth::set_bt_user_enabled(enabled);
    if let Ok(mut reg) = registry_lock().try_write() {
        if reg.loaded {
            sync_bluetooth_properties(&mut reg, bluetooth_effective_enabled());
        }
    }
}

pub fn set_airplane_mode_enabled(enabled: bool) {
    crate::darwin::devices::bluetooth::set_airplane_mode_enabled(enabled);
    if let Ok(mut reg) = registry_lock().try_write() {
        if reg.loaded {
            sync_bluetooth_properties(&mut reg, bluetooth_effective_enabled());
        }
    }
}

// Real 120Hz OH_NativeVSync pacing state (zero lock contention on read path)
pub(super) static VSYNC_LAST_TIMESTAMP_NS: AtomicU64 = AtomicU64::new(0);
pub(super) static VSYNC_PERIOD_NS: AtomicU64 = AtomicU64::new(8_333_333); // 120 Hz default
pub(super) static VSYNC_SEQ: AtomicU64 = AtomicU64::new(0);
pub(super) static VSYNC_HARDWARE_BACKED: AtomicBool = AtomicBool::new(false);
pub(super) static VSYNC_WAITER: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();

// VPM Game-Mode & Overlay state (lock-free atomics for hot scheduler / scanout paths)
pub(super) static GAME_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
pub(super) static FOREGROUND_GAME_PID: AtomicU32 = AtomicU32::new(0);
pub(super) static SYSTEM_OVERLAY_COUNT: AtomicU32 = AtomicU32::new(0);
pub(super) static GAME_MODE_THROTTLE_DELAY_MS: AtomicU32 = AtomicU32::new(50);

/// Named render resolution scaling tiers for beating mobile GPU (e.g. Maleoon 920C)
/// fill-rate bottlenecks on 3K panels while keeping linear GPU upscaling crisp.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RenderScaleTier {
    /// Full native `XComponent` panel resolution (`1.0x`).
    Native,
    /// Balanced ~1080p / `2.0x` tier (caps short edge at ~1080px on 3K panels).
    Balanced1080p,
    /// High-FPS performance tier (`0.65x` linear dimension -> ~42% pixel fill rate).
    Performance,
    /// Explicit custom scale factor clamped to `0.40..=1.00`.
    Custom(f32),
}

/// Effective virtual framebuffer dimensions reported by `IOMobileFramebufferShim`
/// after applying the active render resolution scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScaledDisplayMetrics {
    pub native_width: u32,
    pub native_height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub effective_ppi: u32,
    pub display_scale: u8,
    pub scale_factor: f32,
}

/// Hardware presentation path selected on `IOMobileFramebuffer` `SwapEnd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanoutMode {
    /// Fullscreen foreground GPU `IOSurface` with zero active overlays: direct
    /// `vkCmdCopyImage` / `vkCmdBlitImage` to `VK_OHOS_surface` Swapchain bypassing
    /// `backboardd` secondary composition and CPU staging.
    DirectScanout { surface_id: u32 },
    /// GPU base surface + active system overlay or multi-layer `SwapEnd`: composite
    /// all layers on Vulkan GPU onto Swapchain with zero CPU readback.
    GpuComposite {
        base_surface_id: u32,
        overlay_surface_ids: [u32; 4],
        overlay_count: usize,
    },
    /// Legacy CPU-only `IOSurface` with no `VkImage` registered yet.
    LegacyCpuFallback { surface_id: u32 },
}

/// Compute scaled framebuffer dimensions and proportional PPI for a target scale factor.
pub fn compute_scaled_framebuffer_dims(
    native_w: u32,
    native_h: u32,
    native_ppi: u32,
    scale_factor: f32,
) -> ScaledDisplayMetrics {
    let nw = native_w.max(320);
    let nh = native_h.max(320);
    let nppi = native_ppi.max(227);
    let clamped = if scale_factor.is_finite() {
        scale_factor.clamp(0.40, 1.0)
    } else {
        1.0
    };
    let round_even = |v: f32, max_v: u32| -> u32 {
        let raw = (v.round() as u32).clamp(320.min(max_v), max_v);
        (raw & !1).max(320.min(max_v))
    };
    let (rw, rh) = if clamped >= 0.995 || (nw <= 512 && nh <= 512) {
        (nw, nh)
    } else {
        (round_even(nw as f32 * clamped, nw), round_even(nh as f32 * clamped, nh))
    };
    let actual_scale = (rw as f32) / (nw as f32);
    let effective_ppi = ((nppi as f32 * actual_scale).round() as u32).max(160);
    let display_scale: u8 = if effective_ppi < 340 || actual_scale <= 0.72 || rw < 1125 {
        2
    } else {
        3
    };
    ScaledDisplayMetrics {
        native_width: nw,
        native_height: nh,
        render_width: rw,
        render_height: rh,
        effective_ppi,
        display_scale,
        scale_factor: actual_scale,
    }
}

/// Default scale factor for the host panel: on @3x phones (>=1080px short side),
/// step down to exact @2x (`2/3` per axis = -56% pixel count) so logical points
/// stay 1:1 intact while cutting CPU/GPU fillrate; keep 1.0x on @2x phones and Watch.
pub fn default_render_scale_for_panel(native_w: u32, native_h: u32) -> f32 {
    let short_side = native_w.min(native_h);
    if short_side >= 1080 {
        2.0 / 3.0
    } else {
        1.0
    }
}

/// Parse `HM_SIM_RENDER_SCALE` env string (`"quarter"`, `"1/4"`, `"native"`, `"balanced"`,
/// `"1080p"`, `"2x"`, `"performance"`, or a numeric float in `0.40..=1.00`).
pub fn parse_render_scale_spec(spec: &str, native_w: u32, native_h: u32) -> Option<f32> {
    let s = spec.trim().to_ascii_lowercase();
    if s.is_empty() || s == "auto" {
        return Some(default_render_scale_for_panel(native_w, native_h));
    }
    match s.as_str() {
        "quarter" | "1/4" | "0.5x" => Some(0.5),
        "native" | "full" | "1x" => Some(1.0),
        "balanced" | "1080p" => {
            let short_side = native_w.min(native_h).max(1);
            Some((1080.0 / short_side as f32).clamp(0.50, 1.0))
        }
        "2x" | "2.0x" => Some(0.667),
        "performance" | "perf" | "720p" => Some(0.65),
        _ => s
            .trim_end_matches('x')
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.clamp(0.40, 1.0)),
    }
}

pub(super) fn ensure_render_scale_from_env() {
    if RENDER_SCALE_ENV_LOADED.swap(true, Ordering::AcqRel) {
        return;
    }
    if RENDER_SCALE_BITS.load(Ordering::Acquire) != 0 {
        return;
    }
    if let Ok(raw) = std::env::var("HM_SIM_RENDER_SCALE") {
        let pw = PANEL_WIDTH.load(Ordering::Acquire);
        let ph = PANEL_HEIGHT.load(Ordering::Acquire);
        if let Some(scale) = parse_render_scale_spec(&raw, pw, ph) {
            RENDER_SCALE_BITS.store(scale.to_bits(), Ordering::Release);
        }
    }
}

/// Set the active render resolution scale factor (`0.40..=1.00`, or `<= 0.0` to reset to auto).
pub fn set_display_render_scale(scale_factor: f32) {
    RENDER_SCALE_ENV_LOADED.store(true, Ordering::Release);
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        RENDER_SCALE_BITS.store(0, Ordering::Release);
    } else {
        let clamped = scale_factor.clamp(0.40, 1.0);
        RENDER_SCALE_BITS.store(clamped.to_bits(), Ordering::Release);
    }
    let mut reg = registry_lock().write().unwrap_or_else(|e| e.into_inner());
    if reg.loaded {
        sync_display_timing(&mut reg);
    }
}

/// Set the active render resolution scale using a named [`RenderScaleTier`].
pub fn set_display_render_tier(tier: RenderScaleTier) {
    let pw = PANEL_WIDTH.load(Ordering::Acquire);
    let ph = PANEL_HEIGHT.load(Ordering::Acquire);
    let factor = match tier {
        RenderScaleTier::Native => 1.0,
        RenderScaleTier::Balanced1080p => {
            let short_side = pw.min(ph).max(1);
            (1080.0 / short_side as f32).clamp(0.50, 1.0)
        }
        RenderScaleTier::Performance => 0.65,
        RenderScaleTier::Custom(f) => f.clamp(0.40, 1.0),
    };
    set_display_render_scale(factor);
}

/// Query the active render resolution scale factor (`0.40..=1.00`).
pub fn display_render_scale() -> f32 {
    if crate::darwin::sysctl::tv_guest().is_some() {
        return 1.0;
    }
    ensure_render_scale_from_env();
    let bits = RENDER_SCALE_BITS.load(Ordering::Acquire);
    if bits != 0 {
        f32::from_bits(bits).clamp(0.40, 1.0)
    } else if crate::darwin::sysctl::is_iphone_duo() {
        // Both outer cover display (1398×2034 @3x -> 466×678 pt) and inner
        // unfolded display (2853×2007 @3x -> 951×669 pt) use native @3x so
        // MobileGestalt / SpringBoardHome match (artwork-device-subtype=2853,
        // artwork-scale-factor=3) and select the proper Duo inner layout.
        1.0
    } else {
        default_render_scale_for_panel(
            PANEL_WIDTH.load(Ordering::Acquire),
            PANEL_HEIGHT.load(Ordering::Acquire),
        )
    }
}

/// Compute the active [`ScaledDisplayMetrics`] for `IOMobileFramebufferShim`.
pub(crate) fn device_profile_for_machine(machine: &str) -> (&'static [u8], u32, Option<u32>, &'static [u8]) {
    match machine {
        // Outer 1398×2034 (466×678 pt @3x, 460 ppi, ArtworkDeviceSubType = 2034,
        // corners UL/LL=8pt hinge, UR/LR=59pt outer); inner 2007×2853 (669×951 pt @3x,
        // 460 ppi, nativeOrientation=270 -> 2853×2007 landscape, corner=55pt).
        // Verified against Xcode iPhone Duo.simdevicetype capabilities.plist.
        "iPhone19,4" => (b"iPhone Duo\0", 2034, Some(144), b"phone\0"),
        "iPhone18,2" => (b"iPhone 17 Pro Max\0", 2868, Some(144), b"phone\0"),
        "iPhone18,1" => (b"iPhone 17 Pro\0", 2622, Some(144), b"phone\0"),
        "iPhone17,2" => (b"iPhone 16 Pro Max\0", 2868, Some(144), b"phone\0"),
        "iPhone17,1" => (b"iPhone 16 Pro\0", 2622, Some(144), b"phone\0"),
        "iPhone17,4" => (b"iPhone 16 Plus\0", 2796, Some(144), b"phone\0"),
        "iPhone17,3" => (b"iPhone 16\0", 2556, Some(144), b"phone\0"),
        "iPhone16,2" => (b"iPhone 15 Pro Max\0", 2796, Some(144), b"phone\0"),
        "iPhone16,1" => (b"iPhone 15 Pro\0", 2556, Some(144), b"phone\0"),
        "iPhone15,5" => (b"iPhone 15 Plus\0", 2796, Some(144), b"phone\0"),
        "iPhone15,4" => (b"iPhone 15\0", 2556, Some(144), b"phone\0"),
        "iPhone15,3" => (b"iPhone 14 Pro Max\0", 2796, Some(144), b"phone\0"),
        "iPhone15,2" => (b"iPhone 14 Pro\0", 2556, Some(144), b"phone\0"),
        "iPhone14,8" => (b"iPhone 14 Plus\0", 2778, None, b"phone\0"),
        "iPhone14,7" => (b"iPhone 14\0", 2532, None, b"phone\0"),
        "iPhone14,3" => (b"iPhone 13 Pro Max\0", 2778, None, b"phone\0"),
        "iPhone14,2" => (b"iPhone 13 Pro\0", 2532, None, b"phone\0"),
        "iPhone14,5" => (b"iPhone 13\0", 2532, None, b"phone\0"),
        "iPhone14,4" => (b"iPhone 13 mini\0", 2340, None, b"phone\0"),
        "iPhone14,6" => (b"iPhone SE (3rd gen)\0", 1334, None, b"phone\0"),
        "iPhone13,4" => (b"iPhone 12 Pro Max\0", 2778, None, b"phone\0"),
        "iPhone13,2" => (b"iPhone 12\0", 2532, None, b"phone\0"),
        "iPhone12,5" => (b"iPhone 11 Pro Max\0", 2688, None, b"phone\0"),
        "iPhone12,1" => (b"iPhone 11\0", 1792, None, b"phone\0"),
        "iPad16,5" => (b"iPad Pro 13-inch (M4)\0", 2752, None, b"pad\0"),
        "iPad16,3" => (b"iPad Pro 11-inch (M4)\0", 2420, None, b"pad\0"),
        "iPad14,10" => (b"iPad Air 13-inch (M2)\0", 2732, None, b"pad\0"),
        "iPad14,8" => (b"iPad Air 11-inch (M2)\0", 2360, None, b"pad\0"),
        "iPad16,1" => (b"iPad mini (A17 Pro)\0", 2266, None, b"pad\0"),
        "iPad13,18" => (b"iPad (10th gen)\0", 2360, None, b"pad\0"),
        "AppleTV14,1" => (b"Apple TV 4K\0", 2160, None, b"tv\0"),
        "HomeAccessory17,1" => (b"Apple HomeView\0", 1088, None, b"home\0"),
        "Watch7,1" | "Watch7,3" => (b"Apple Watch Series 9\0", 430, None, b"watch\0"),
        "Watch7,2" | "Watch7,4" => (b"Apple Watch Series 9\0", 484, None, b"watch\0"),
        "Watch7,5" => (b"Apple Watch Ultra 2\0", 502, None, b"watch\0"),
        _ => (b"iPhone 14 Pro Max\0", 2796, Some(144), b"phone\0"),
    }
}

pub fn render_display_metrics() -> ScaledDisplayMetrics {
    let nw = PANEL_WIDTH.load(Ordering::Acquire);
    let nh = PANEL_HEIGHT.load(Ordering::Acquire);
    let nppi = PANEL_PPI.load(Ordering::Acquire);
    compute_scaled_framebuffer_dims(nw, nh, nppi, display_render_scale())
}

// ============================================================================
// Real 120Hz `OH_NativeVSync` Pacing & Waiter
// ============================================================================

/// Deliver a VSync tick from HarmonyOS `OH_NativeVSync` (or fallback timer).
pub fn on_vsync_tick(timestamp_ns: u64, period_ns: u64, seq: u64, hardware_backed: bool) {
    let ts = if timestamp_ns != 0 {
        timestamp_ns
    } else {
        monotonic_now_ns()
    };
    VSYNC_LAST_TIMESTAMP_NS.store(ts, Ordering::Release);
    if (2_000_000..=50_000_000).contains(&period_ns) {
        VSYNC_PERIOD_NS.store(period_ns, Ordering::Release);
        // Never downgrade PANEL_REFRESH_HZ below the configured target (e.g. 120Hz)
        // due to transient LTPO idle ticks during boot before DisplaySync locks 120Hz.
        let hz = ((1_000_000_000u64 + period_ns / 2) / period_ns) as u32;
        let cur = PANEL_REFRESH_HZ.load(Ordering::Acquire);
        if (30..=240).contains(&hz) && hz > cur {
            PANEL_REFRESH_HZ.store(hz, Ordering::Release);
        }
    }
    VSYNC_HARDWARE_BACKED.store(hardware_backed, Ordering::Release);
    let next_seq = if seq != 0 {
        VSYNC_SEQ.store(seq, Ordering::Release);
        seq
    } else {
        VSYNC_SEQ.fetch_add(1, Ordering::AcqRel) + 1
    };
    let (lock, cv) = VSYNC_WAITER.get_or_init(|| (Mutex::new(0), Condvar::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    *guard = next_seq;
    cv.notify_all();
}

/// Block until the next hardware VSync tick (or until `timeout_ms` elapses).
/// Returns `(seq, timestamp_ns)`.
pub fn wait_next_vsync(timeout_ms: u64) -> (u64, u64) {
    let start_seq = VSYNC_SEQ.load(Ordering::Acquire);
    let (lock, cv) = VSYNC_WAITER.get_or_init(|| (Mutex::new(0), Condvar::new()));
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard > start_seq {
        return (*guard, VSYNC_LAST_TIMESTAMP_NS.load(Ordering::Acquire));
    }
    let timeout = Duration::from_millis(timeout_ms.clamp(1, 250));
    let (guard, _) = cv
        .wait_timeout_while(guard, timeout, |cur| *cur <= start_seq)
        .unwrap_or_else(|e| e.into_inner());
    (*guard, VSYNC_LAST_TIMESTAMP_NS.load(Ordering::Acquire))
}

/// Snapshot of current VSync pacing telemetry: `(last_timestamp_ns, period_ns, seq, hardware_backed)`.
pub fn vsync_stats() -> (u64, u64, u64, bool) {
    (
        VSYNC_LAST_TIMESTAMP_NS.load(Ordering::Acquire),
        VSYNC_PERIOD_NS.load(Ordering::Acquire),
        VSYNC_SEQ.load(Ordering::Acquire),
        VSYNC_HARDWARE_BACKED.load(Ordering::Acquire),
    )
}

// ============================================================================
// VPM Game-Mode State & Lock-Free Background Daemon Throttling Policy
// ============================================================================

/// Non-critical iOS background daemons safe to throttle/suspend while a fullscreen
/// hardware-accelerated foreground app/game is active in VPM Game Mode.
pub(super) const THROTTLABLE_BACKGROUND_DAEMONS: &[&str] = &[
    "PerfPowerServices",
    "chronod",
    "dasd",
    "UserEventAgent",
    "photoanalysisd",
    "aonsensed",
    "hangtracerd",
    "duetexpertd",
    "suggestd",
    "biomeagent",
    "biomesyncd",
    "cloudd",
    "bird",
    "mediaanalysisd",
    "mlruntime",
    "proactiveeventtracker",
    "parsec-fbf",
    "triald",
    "symptomsd",
    "analyticsd",
    "searchpartyd",
    "remindd",
    "calaccessd",
    "spotlightknowledged",
    "corespotlightd",
    "backupd",
    "mobileassetd",
];

/// Returns `true` when VPM Game Mode is active (a fullscreen hardware-accelerated
/// foreground app/game owns the screen). Lock-free atomic read.
#[inline]
pub fn is_game_mode_active() -> bool {
    GAME_MODE_ACTIVE.load(Ordering::Acquire)
}

/// Returns the VPM PID of the active foreground game, or `0` when inactive.
#[inline]
pub fn foreground_game_pid() -> u32 {
    FOREGROUND_GAME_PID.load(Ordering::Acquire)
}

/// Set or clear the foreground fullscreen game PID. Setting `pid != 0` activates
/// VPM Game Mode; setting `pid == 0` deactivates it immediately.
pub fn set_foreground_game_pid(pid: u32) {
    FOREGROUND_GAME_PID.store(pid, Ordering::Release);
    GAME_MODE_ACTIVE.store(pid != 0, Ordering::Release);
}

/// Track the number of active system overlays (notification banners, Control Center,
/// app switcher). When `count == 0`, fullscreen GPU surfaces use HWC Direct-Scanout.
pub fn set_system_overlay_count(count: u32) {
    SYSTEM_OVERLAY_COUNT.store(count, Ordering::Release);
}

#[inline]
pub fn system_overlay_count() -> u32 {
    SYSTEM_OVERLAY_COUNT.load(Ordering::Acquire)
}

/// Returns `true` if `exe_name` (either full path or basename) names a non-critical
/// background daemon eligible for throttling during VPM Game Mode.
pub fn is_throttlable_background_daemon(exe_name: &str) -> bool {
    let base = exe_name.rsplit('/').next().unwrap_or(exe_name);
    if base.is_empty() {
        return false;
    }
    THROTTLABLE_BACKGROUND_DAEMONS.contains(&base)
}

/// Lock-free check for the VPM scheduler / kevent loop: returns `true` when the
/// daemon `exe_name` (running as `pid`) should be throttled/deprioritized.
///
/// - When Shared-TEXT mode is active (`vpm_proc::is_shared_text_active()`), background
///   daemon throttling is uncapped (`false`) to allow full 100–250+ process concurrency.
/// - On legacy 55-slot caches, non-critical background daemons are throttled while a
///   fullscreen foreground game is active or when the legacy VA arena is under slot
///   pressure (`>= 52 / 55` slots).
#[inline]
pub fn should_throttle_background_daemon(exe_name: &str, pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if crate::darwin::vpm_proc::is_shared_text_active() {
        return false;
    }
    let game_mode = is_game_mode_active();
    let legacy_slot_pressure = crate::darwin::vpm_proc::is_under_legacy_va_slot_pressure();
    if !game_mode && !legacy_slot_pressure {
        return false;
    }
    let fg = foreground_game_pid();
    if fg != 0 && pid == fg {
        return false;
    }
    is_throttlable_background_daemon(exe_name)
}

/// Snapshot of active VPM VA-slot capacity for diagnostics and scheduler policy.
#[inline]
pub fn va_slot_capacity_report() -> crate::darwin::vpm_proc::VaSlotCapacity {
    crate::darwin::vpm_proc::va_slot_capacity()
}

/// Returns the suggested scheduler yield/throttle interval in milliseconds (`0` if unthrottled).
#[inline]
pub fn background_daemon_throttle_delay_ms(exe_name: &str, pid: u32) -> u32 {
    if should_throttle_background_daemon(exe_name, pid) {
        GAME_MODE_THROTTLE_DELAY_MS.load(Ordering::Acquire)
    } else {
        0
    }
}

/// Configure the throttle delay (in ms, clamped `1..=500`) applied to throttled daemons.
pub fn set_game_mode_throttle_delay_ms(delay_ms: u32) {
    GAME_MODE_THROTTLE_DELAY_MS.store(delay_ms.clamp(1, 500), Ordering::Release);
}

/// Decide whether `IOMobileFramebuffer` `SwapEnd` should use:
/// - `ScanoutMode::DirectScanout` (fullscreen GPU `VkImage`, zero system overlays, single layer),
/// - `ScanoutMode::GpuComposite` (GPU base layer + system overlay or multi-layer GPU surfaces), or
/// - `ScanoutMode::LegacyCpuFallback` (surface has no GPU `VkImage` registered yet).
pub fn decide_scanout_mode(
    layers: &[u32],
    system_overlay_count: u32,
    panel_w: u32,
    panel_h: u32,
) -> Option<ScanoutMode> {
    let mut nonzero = [0u32; 4];
    let mut nonzero_count = 0usize;
    for &sid in layers.iter().take(4) {
        if sid != 0 && !nonzero[..nonzero_count].contains(&sid) {
            nonzero[nonzero_count] = sid;
            nonzero_count += 1;
        }
    }
    if nonzero_count == 0 {
        return None;
    }

    let snapshots = crate::iosurface::table().snapshot_layers(&nonzero, nonzero_count);
    let is_fullscreen_dims = |w: u64, h: u64| -> bool {
        w >= u64::from(panel_w) / 2 && h >= u64::from(panel_h) / 2
    };

    // Pick the primary base layer: prefer an explicit fullscreen GPU candidate,
    // else the first fullscreen-sized layer, else layer 0.
    let mut base_idx = None;
    for (i, _) in nonzero[..nonzero_count].iter().enumerate() {
        if let Some(gpu) = snapshots[i].0 {
            if gpu.is_fullscreen_candidate
                && is_fullscreen_dims(u64::from(gpu.width), u64::from(gpu.height))
            {
                base_idx = Some(i);
                break;
            }
        }
    }
    if base_idx.is_none() {
        for (i, _) in nonzero[..nonzero_count].iter().enumerate() {
            let full = snapshots[i]
                .0
                .map(|g| is_fullscreen_dims(u64::from(g.width), u64::from(g.height)))
                .or_else(|| {
                    snapshots[i]
                        .1
                        .map(|p| is_fullscreen_dims(p.width, p.height))
                })
                .unwrap_or(i == 0);
            if full {
                base_idx = Some(i);
                break;
            }
        }
    }
    let base_idx = base_idx.unwrap_or(0);
    let base_id = nonzero[base_idx];

    if snapshots[base_idx].0.is_none() {
        return Some(ScanoutMode::LegacyCpuFallback { surface_id: base_id });
    }

    let mut overlays = [0u32; 4];
    let mut overlay_count = 0usize;
    for (i, &sid) in nonzero[..nonzero_count].iter().enumerate() {
        if i == base_idx {
            continue;
        }
        if snapshots[i].0.is_some() {
            overlays[overlay_count] = sid;
            overlay_count += 1;
        }
    }

    if system_overlay_count == 0 && overlay_count == 0 {
        Some(ScanoutMode::DirectScanout { surface_id: base_id })
    } else {
        Some(ScanoutMode::GpuComposite {
            base_surface_id: base_id,
            overlay_surface_ids: overlays,
            overlay_count,
        })
    }
}

