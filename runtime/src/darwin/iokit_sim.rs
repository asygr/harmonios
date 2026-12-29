//! Registry-backed IOKit, `IOMobileFramebufferShim`, `IOHIDEventService`, `AppleKeyStore`,
//! `IOPMrootDomain`, `AppleSMC`, `AppleAPFSContainer`, and `IOSurfaceRoot` kernel subsystem
//! for the iOS Simulator kernel.
//!
//! 100% Pure Rust. Zero Go, Zero Python.

use harmonios_format::iokit_registry::TvGuest;
use super::{Process, TrapFrame};
use crate::darwin::abi::{KernReturn, MachMsgReturn, ARM64_PAGE_MASK};
use crate::iokit_registry::{
    dict_set, parse_os_binary, parse_os_prop, serialize_os_binary, serialize_os_xml, OsValue,
    PLANE_IO_DEVICE_TREE, PLANE_IO_SERVICE,
};
use crate::iosurface::{create_shared_fd, host_mmap_shared_rw};
use crate::mig::ids::{IOKitRoutine, IOReturn};
use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, RwLock};
use std::time::Duration;

const NDR: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];

const K_IO_RETURN_SUCCESS: i32 = 0;
const K_IO_RETURN_NO_MEMORY: i32 = 0xe000_02bd_u32 as i32;
const K_IO_RETURN_NO_RESOURCES: i32 = 0xe000_02be_u32 as i32;
const K_IO_RETURN_IPC_ERROR: i32 = 0xe000_02bf_u32 as i32;
const K_IO_RETURN_NO_DEVICE: i32 = 0xe000_02c0_u32 as i32;
const K_IO_RETURN_BAD_ARGUMENT: i32 = 0xe000_02c2_u32 as i32;
const K_IO_RETURN_UNSUPPORTED: i32 = 0xe000_02c7_u32 as i32;
const K_IO_RETURN_NO_SPACE: i32 = 0xe000_02db_u32 as i32;
const K_IO_RETURN_NOT_FOUND: i32 = 0xe000_02f0_u32 as i32;
const K_IO_RETURN_NOT_PERMITTED: i32 = 0xe000_02e2_u32 as i32;

const BT_LOCAL_MAC_ADDR: [u8; 6] = [0x02, 0xd2, 0x7a, 0x00, 0x00, 0x02];
/// CoreBluetooth `CBManagerState` constants (matches Apple `CBManager.h`).
pub const CB_MANAGER_STATE_UNKNOWN: u32 = 0;
pub const CB_MANAGER_STATE_RESETTING: u32 = 1;
pub const CB_MANAGER_STATE_UNSUPPORTED: u32 = 2;
pub const CB_MANAGER_STATE_UNAUTHORIZED: u32 = 3;
pub const CB_MANAGER_STATE_POWERED_OFF: u32 = 4;
pub const CB_MANAGER_STATE_POWERED_ON: u32 = 5;

/// Host callback invoked when guest iOS (`AppleARMBacklight` / `IOMobileFramebuffer` /
/// `BacklightServices`) updates display brightness (`0.0..=1.0`).
pub type SetBrightnessCallback = extern "C" fn(brightness: f32);

/// Host callback invoked when virtual `IOAudioEngine` starts or stops audio output.
pub type AudioOutputControlCallback =
    extern "C" fn(start: bool, sample_rate: u32, channels: u32) -> i32;

/// Host callback invoked when virtual `IOAudioEngine` writes PCM S16LE output frames.
pub type AudioOutputWriteCallback =
    extern "C" fn(pcm_ptr: *const u8, byte_len: usize, sample_rate: u32, channels: u32) -> i32;

/// Host callback invoked when virtual `IOAudioEngineInput` starts or stops microphone capture.
pub type AudioInputControlCallback =
    extern "C" fn(start: bool, sample_rate: u32, channels: u32) -> i32;

/// Host callback invoked when virtual `IOAudioEngineInput` reads captured PCM S16LE frames.
pub type AudioInputReadCallback = extern "C" fn(out_ptr: *mut u8, cap_bytes: usize) -> i32;

const HID_EVENT_SERVICE_CLIENT_TYPE: u32 = 0x6573_7563; // 'esuc'
const HID_FAST_PATH_CLIENT_TYPE: u32 = 2;
const HID_QUEUE_BYTES: u64 = 0x10000;
const HID_QUEUE_SIZE: u32 = (HID_QUEUE_BYTES as u32) - 12 - 28;

const USAGE_PAGE_CONSUMER: u32 = 0x0C;
const USAGE_CONSUMER_CONTROL: u32 = 0x01;
const USAGE_PAGE_DIGITIZER: u32 = 0x0D;
const USAGE_TOUCH_SCREEN: u32 = 0x04;
const USAGE_PAGE_TELEPHONY: u32 = 0x0B;
const USAGE_TELEPHONY_PHONE: u32 = 0x01;
const USAGE_RINGER: u32 = 0x2E;

const USAGE_PAGE_APPLE_VENDOR: u32 = 0xFF00;
const USAGE_ACCEL: u32 = 0x03;
const USAGE_GYRO: u32 = 0x09;
const USAGE_PAGE_APPLE_VENDOR_MOTION: u32 = 0xFF0C;
const USAGE_DEVICE_MOTION: u32 = 0x05;
const USAGE_PAGE_SENSOR: u32 = 0x20;
const USAGE_DEVICE_ORIENTATION: u32 = 0x8A;

/// Legacy CPU-pixel host frame presentation callback invoked on `IOMobileFramebuffer` `SwapEnd`
/// when a surface has no shared Vulkan `VkImage` backing yet.
pub type PresentSurfaceCallback = extern "C" fn(
    swap_id: u32,
    surface_id: u32,
    width: u32,
    height: u32,
    bytes_per_row: u32,
    pixel_format: u32,
    pixels: *const u8,
    byte_len: usize,
);

/// Zero-copy Vulkan GPU presentation callback invoked on `IOMobileFramebuffer` `SwapEnd`
/// before any CPU fallback. Returns `true` when presented directly on GPU (either via
/// HWC Direct-Scanout bypass when `direct_scanout == true` or Vulkan multi-layer GPU
/// composition when overlays are active).
pub type PresentGpuSurfaceCallback = extern "C" fn(
    swap_id: u32,
    base_surface_id: u32,
    overlay_surface_ids: *const u32,
    overlay_count: usize,
    direct_scanout: bool,
) -> bool;

/// Callback invoked when a virtual iOS app's GPU `IOSurface` is projected onto its
/// own standalone HarmonyOS `UIAbility` `XComponent` / Vulkan swapchain instead of
/// compositing exclusively into the primary simulator display.
pub type PresentProjectedSurfaceCallback = extern "C" fn(
    window_id: u64,
    swapchain_handle: u64,
    swap_id: u32,
    surface_id: u32,
    direct_scanout: bool,
) -> bool;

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

fn projected_windows_lock() -> &'static Mutex<HashMap<u32, ProjectedWindow>> {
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

static PANEL_WIDTH: AtomicU32 = AtomicU32::new(1284);
static PANEL_HEIGHT: AtomicU32 = AtomicU32::new(2778);
static PANEL_PPI: AtomicU32 = AtomicU32::new(458);
static PANEL_REFRESH_HZ: AtomicU32 = AtomicU32::new(120);

/// iPhone Duo (`iPhone19,4`) posture constants for lock-free hinge state.
pub const DUO_POSTURE_FOLDED: u32 = 0;
pub const DUO_POSTURE_HALF_FOLDED: u32 = 1;
pub const DUO_POSTURE_EXPANDED: u32 = 2;

static DUO_HINGE_ANGLE_MILLIDEG: AtomicU32 = AtomicU32::new(180_000);
static DUO_POSTURE: AtomicU32 = AtomicU32::new(DUO_POSTURE_EXPANDED);
static DUO_CREASE_RECT_BITS: [AtomicU32; 4] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];
/// Normalized screen rect `[u0, v0, u1, v1]` inside the full-stage Duo XComponent,
/// updated by `DuoFoldRenderer` on each frame so touch hits stay 1:1 pixel-accurate.
static DUO_TOUCH_RECT_BITS: [AtomicU32; 4] = [
    AtomicU32::new(0),          // 0.0
    AtomicU32::new(0),          // 0.0
    AtomicU32::new(0x3f80_0000), // 1.0
    AtomicU32::new(0x3f80_0000), // 1.0
];
/// Clockwise-degree rotation (0/90/180/270) the renderer applies to the inner panel texture;
/// touch must apply the same UV transform to land in portrait digitizer space.
static DUO_TOUCH_ROT_DEG: AtomicU32 = AtomicU32::new(0);
static DUO_TOUCH_RECT_ACTIVE: AtomicBool = AtomicBool::new(false);
static DUO_OUTER_SURFACE_ID: AtomicU32 = AtomicU32::new(0);
static DUO_INNER_SURFACE_ID: AtomicU32 = AtomicU32::new(0);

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
fn schedule_duo_case_represent() {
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

static DUO_RECONFIG_EPOCH: AtomicU32 = AtomicU32::new(0);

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
static INNER_PANEL_ON: AtomicBool = AtomicBool::new(true);
static PANEL_ON: AtomicBool = AtomicBool::new(true);
static RINGER_ON: AtomicBool = AtomicBool::new(true);
static CURRENT_ORIENTATION: AtomicU32 = AtomicU32::new(1); // UIDeviceOrientationPortrait
static FIRST_ORIENTATION_SENT: AtomicBool = AtomicBool::new(false);
static SWAP_COUNTER: AtomicU32 = AtomicU32::new(0);
static FRONT_SURFACE_ID: AtomicU32 = AtomicU32::new(0);

/// Render resolution scaling factor encoded as `f32::to_bits()`.
/// `0` means auto-select based on `HM_SIM_RENDER_SCALE` env var or 3K panel heuristic.
static RENDER_SCALE_BITS: AtomicU32 = AtomicU32::new(0);
static RENDER_SCALE_ENV_LOADED: AtomicBool = AtomicBool::new(false);

static BATTERY_PERCENT: AtomicU32 = AtomicU32::new(85);
static BATTERY_CHARGING: AtomicBool = AtomicBool::new(false);
static BATTERY_EXTERNAL: AtomicBool = AtomicBool::new(false);
static BATTERY_ENV_LOADED: AtomicBool = AtomicBool::new(false);

static PRESENT_CALLBACK: AtomicUsize = AtomicUsize::new(0);
static PRESENT_GPU_CALLBACK: AtomicUsize = AtomicUsize::new(0);

// Virtual backlight, audio, and radio state bridges live in `super::devices`.
pub use super::devices::audio::{
    input_control as audio_input_control, input_read as audio_input_read,
    is_mic_permission_granted, output_control as audio_output_control,
    output_write as audio_output_write, set_callbacks as set_audio_callbacks,
    set_mic_permission, set_volume as set_audio_volume, volume as audio_volume,
    volume_seq as audio_volume_seq,
};
pub use super::devices::backlight::{
    brightness as display_brightness, sequence as display_brightness_seq,
    set_callback as set_brightness_callback,
};
pub use super::devices::bluetooth::{
    airplane_mode_enabled, bluetooth_effective_enabled, bluetooth_powered_on, bluetooth_state,
    bt_user_enabled, cellular_effective_enabled, cellular_user_enabled, external_network_allowed,
    set_cellular_user_enabled, set_wifi_user_enabled, wifi_effective_enabled, wifi_user_enabled,
};

pub fn set_display_brightness(brightness: f32, notify_host: bool) {
    let clamped = super::devices::backlight::set_brightness(brightness, notify_host);
    if let Ok(mut reg) = registry_lock().try_write() {
        if reg.loaded {
            sync_backlight_properties(&mut reg, clamped);
        }
    }
}

pub fn set_bluetooth_state(cb_state: u32, powered_on: bool) {
    super::devices::bluetooth::set_bluetooth_state(cb_state, powered_on);
    if let Ok(mut reg) = registry_lock().try_write() {
        if reg.loaded {
            sync_bluetooth_properties(&mut reg, powered_on);
        }
    }
}

pub fn set_bt_user_enabled(enabled: bool) {
    super::devices::bluetooth::set_bt_user_enabled(enabled);
    if let Ok(mut reg) = registry_lock().try_write() {
        if reg.loaded {
            sync_bluetooth_properties(&mut reg, bluetooth_effective_enabled());
        }
    }
}

pub fn set_airplane_mode_enabled(enabled: bool) {
    super::devices::bluetooth::set_airplane_mode_enabled(enabled);
    if let Ok(mut reg) = registry_lock().try_write() {
        if reg.loaded {
            sync_bluetooth_properties(&mut reg, bluetooth_effective_enabled());
        }
    }
}

// Real 120Hz OH_NativeVSync pacing state (zero lock contention on read path)
static VSYNC_LAST_TIMESTAMP_NS: AtomicU64 = AtomicU64::new(0);
static VSYNC_PERIOD_NS: AtomicU64 = AtomicU64::new(8_333_333); // 120 Hz default
static VSYNC_SEQ: AtomicU64 = AtomicU64::new(0);
static VSYNC_HARDWARE_BACKED: AtomicBool = AtomicBool::new(false);
static VSYNC_WAITER: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();

// VPM Game-Mode & Overlay state (lock-free atomics for hot scheduler / scanout paths)
static GAME_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static FOREGROUND_GAME_PID: AtomicU32 = AtomicU32::new(0);
static SYSTEM_OVERLAY_COUNT: AtomicU32 = AtomicU32::new(0);
static GAME_MODE_THROTTLE_DELAY_MS: AtomicU32 = AtomicU32::new(50);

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

fn ensure_render_scale_from_env() {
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
    if super::sysctl::tv_guest().is_some() {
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
const THROTTLABLE_BACKGROUND_DAEMONS: &[&str] = &[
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
    if super::vpm_proc::is_shared_text_active() {
        return false;
    }
    let game_mode = is_game_mode_active();
    let legacy_slot_pressure = super::vpm_proc::is_under_legacy_va_slot_pressure();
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
pub fn va_slot_capacity_report() -> super::vpm_proc::VaSlotCapacity {
    super::vpm_proc::va_slot_capacity()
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

/// Kernel-backed cross-process `MTLSharedEvent` table used to bridge
/// `HarmoniosMetalSharedEvent.eventPort` with `IOMobileFramebufferShim` `SwapEnd`
/// wait/signal slots (matching `QuartzCore` `CA::shared_event_submit` and
/// `IOMobileFramebuffer` `kern_SwapSetEventWait`/`kern_SwapSetEventSignal`).
struct SharedEventTable {
    next_id: u64,
    values: HashMap<u64, u64>,
    pid_port_to_id: HashMap<(u32, u32), u64>,
    port_to_id: HashMap<u32, u64>,
    refcounts: HashMap<u64, u32>,
}

impl Default for SharedEventTable {
    fn default() -> Self {
        Self {
            next_id: 1,
            values: HashMap::new(),
            pid_port_to_id: HashMap::new(),
            port_to_id: HashMap::new(),
            refcounts: HashMap::new(),
        }
    }
}

static SHARED_EVENT_TABLE: OnceLock<(Mutex<SharedEventTable>, Condvar)> = OnceLock::new();
static SHARED_EVENT_SIGNAL_GEN: AtomicU64 = AtomicU64::new(0);

fn shared_event_sync() -> &'static (Mutex<SharedEventTable>, Condvar) {
    SHARED_EVENT_TABLE.get_or_init(|| (Mutex::new(SharedEventTable::default()), Condvar::new()))
}

const MAX_SHARED_EVENTS: usize = 4096;

/// Register a shared event for `(pid, port)`. When `port == 0`, allocates a
/// non-zero fallback port (`0x7f00_0000 | id`). Returns `(event_id, final_port)`.
pub fn register_shared_event(pid: u32, port: u32) -> (u64, u32) {
    let (mtx, _) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    if table.values.len() >= MAX_SHARED_EVENTS {
        let mut ids: Vec<u64> = table.values.keys().copied().collect();
        ids.sort_unstable();
        let evict_count = ids.len() / 2;
        for stale_id in ids.into_iter().take(evict_count) {
            table.values.remove(&stale_id);
            table.refcounts.remove(&stale_id);
            table.pid_port_to_id.retain(|_, v| *v != stale_id);
            table.port_to_id.retain(|_, v| *v != stale_id);
        }
    }
    let id = table.next_id;
    table.next_id = table.next_id.wrapping_add(1).max(1);
    let final_port = if port != 0 {
        port
    } else {
        0x7f00_0000u32 | ((id as u32) & 0x00ff_ffff)
    };
    table.values.insert(id, 0);
    table.refcounts.insert(id, 1);
    table.pid_port_to_id.insert((pid, final_port), id);
    table.port_to_id.insert(final_port, id);
    (id, final_port)
}

fn cleanup_shared_events_for_pid(pid: u32) {
    let (mtx, cvar) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    let removed_ids: Vec<u64> = table
        .pid_port_to_id
        .iter()
        .filter_map(|(&(p, _), &id)| (p == pid).then_some(id))
        .collect();
    if removed_ids.is_empty() {
        return;
    }
    table.pid_port_to_id.retain(|&(p, _), _| p != pid);
    let mut dropped_any = false;
    for event_id in removed_ids {
        let remove_all = match table.refcounts.get_mut(&event_id) {
            Some(rc) if *rc > 1 => {
                *rc -= 1;
                false
            }
            _ => true,
        };
        if remove_all {
            table.refcounts.remove(&event_id);
            table.values.remove(&event_id);
            table.pid_port_to_id.retain(|_, v| *v != event_id);
            table.port_to_id.retain(|_, v| *v != event_id);
            dropped_any = true;
        }
    }
    if dropped_any {
        cvar.notify_all();
    }
}

/// Look up a shared event ID by `(pid, port)`, falling back to global `port`
/// lookup for cross-process port transfers.
pub fn lookup_shared_event(pid: u32, port: u32) -> u64 {
    if port == 0 {
        return 0;
    }
    let (mtx, _) = shared_event_sync();
    let table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    table
        .pid_port_to_id
        .get(&(pid, port))
        .copied()
        .or_else(|| table.port_to_id.get(&port).copied())
        .unwrap_or(0)
}

/// Bind an additional `(pid, port)` reference to an existing shared event ID.
pub fn retain_shared_event(event_id: u64, pid: u32, port: u32) -> bool {
    if event_id == 0 {
        return false;
    }
    let (mtx, _) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    if !table.values.contains_key(&event_id) {
        return false;
    }
    *table.refcounts.entry(event_id).or_insert(0) += 1;
    if port != 0 {
        table.pid_port_to_id.insert((pid, port), event_id);
        table.port_to_id.entry(port).or_insert(event_id);
    }
    true
}

/// Advance a shared event's signaled value monotonically and wake waiters.
pub fn signal_shared_event(event_id: u64, value: u64) -> u64 {
    if event_id == 0 {
        return 0;
    }
    let (mtx, cvar) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    let entry = table.values.entry(event_id).or_insert(0);
    if value > *entry {
        *entry = value;
        SHARED_EVENT_SIGNAL_GEN.fetch_add(1, Ordering::Release);
        cvar.notify_all();
    }
    *entry
}

/// Read the current signaled value of a shared event.
pub fn shared_event_value(event_id: u64) -> u64 {
    if event_id == 0 {
        return 0;
    }
    let (mtx, _) = shared_event_sync();
    let table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    table.values.get(&event_id).copied().unwrap_or(0)
}

/// Wait until a shared event reaches at least `value` or `timeout_ms` elapses.
pub fn wait_shared_event(event_id: u64, value: u64, timeout_ms: u64) -> bool {
    if event_id == 0 {
        return true;
    }
    let (mtx, cvar) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    if table.values.get(&event_id).copied().unwrap_or(0) >= value {
        return true;
    }
    if timeout_ms == 0 {
        return false;
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if table.values.get(&event_id).copied().unwrap_or(0) >= value {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let (next, res) = cvar
            .wait_timeout(table, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        table = next;
        if res.timed_out() {
            return table.values.get(&event_id).copied().unwrap_or(0) >= value;
        }
    }
}

/// Unregister a `(pid, port)` binding and drop the event when its last ref goes away.
pub fn unregister_shared_event(pid: u32, port: u32, event_id: u64) {
    let (mtx, cvar) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    if port != 0 && table.pid_port_to_id.get(&(pid, port)).copied() == Some(event_id) {
        table.pid_port_to_id.remove(&(pid, port));
    }
    if event_id == 0 {
        return;
    }
    let remove_all = match table.refcounts.get_mut(&event_id) {
        Some(rc) if *rc > 1 => {
            *rc -= 1;
            false
        }
        _ => true,
    };
    if remove_all {
        table.refcounts.remove(&event_id);
        table.values.remove(&event_id);
        table.pid_port_to_id.retain(|_, v| *v != event_id);
        table.port_to_id.retain(|_, v| *v != event_id);
        cvar.notify_all();
    }
}

/// Parse `IOMobileFramebuffer` `SwapEnd` (selector 5) wait and signal event slots.
/// Layout (matches iOS 27 `IOMobileFramebuffer.framework`:
/// - 5 slots, wait values at `0x50 + 8*slot` (`u64`), signal values at `0x78 + 8*slot` (`u64`)
/// - wait ports at `0x2a8 + 4*slot` (`u32`), signal ports at `0x2bc + 4*slot` (`u32`)
pub fn parse_swap_end_events(pid: u32, inband: &[u8]) -> (Vec<(u64, u64)>, Vec<(u64, u64)>) {
    let mut waits = Vec::new();
    let mut signals = Vec::new();
    let delta = tv_swap_delta(super::sysctl::tv_guest(), inband.len());
    if inband.len() < 0x2d0 + delta {
        return (waits, signals);
    }
    for slot in 0..5usize {
        let wait_port = u32::from_le_bytes(
            inband[0x2a8 + delta + 4 * slot..0x2a8 + delta + 4 * slot + 4]
                .try_into()
                .unwrap(),
        );
        let sig_port = u32::from_le_bytes(
            inband[0x2bc + delta + 4 * slot..0x2bc + delta + 4 * slot + 4]
                .try_into()
                .unwrap(),
        );
        let wait_val = u64::from_le_bytes(
            inband[0x50 + 8 * slot..0x50 + 8 * slot + 8]
                .try_into()
                .unwrap(),
        );
        let sig_val = u64::from_le_bytes(
            inband[0x78 + 8 * slot..0x78 + 8 * slot + 8]
                .try_into()
                .unwrap(),
        );
        if wait_port != 0 {
            let ev_id = lookup_shared_event(pid, wait_port);
            if ev_id != 0 {
                waits.push((ev_id, wait_val));
            }
        }
        if sig_port != 0 {
            let ev_id = lookup_shared_event(pid, sig_port);
            if ev_id != 0 {
                signals.push((ev_id, sig_val));
            }
        }
    }
    (waits, signals)
}

#[derive(Clone, Debug)]
pub struct RegNode {
    pub name: String,
    pub cls: String,
    pub chain: Vec<String>,
    pub id: u64,
    pub planes: u64,
    pub props: OsValue,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
}

#[derive(Default)]
pub struct SimRegistry {
    pub loaded: bool,
    pub ios_root: Option<PathBuf>,
    pub nodes: Vec<RegNode>,
    pub dt_root: Option<usize>,
    pub battery_node: Option<usize>,
    duo_panels: Option<[DuoPanel; 2]>,
}

static REGISTRY: OnceLock<RwLock<SimRegistry>> = OnceLock::new();

fn registry_lock() -> &'static RwLock<SimRegistry> {
    REGISTRY.get_or_init(|| RwLock::new(SimRegistry::default()))
}

#[derive(Clone, Debug)]
enum IoHandle {
    IoMain,
    Object {
        node: usize,
    },
    Iterator {
        items: Vec<usize>,
        pos: usize,
    },
    Connect {
        node: usize,
        connect_type: u32,
        home_button: bool,
        report_queue_addr: u64,
        fast_path_addr: u64,
    },
}

struct HidServiceBinding {
    node: usize,
    node_id: u64,
    usage_page: u32,
    usage: u32,
    shared_fd: i32,
    host_queue: *mut u32,
    guest_mappings: HashMap<u32, u64>,
    owner_pid: u32,
    notify_port: u32,
    input_time_ns: u64,
    /// IOMFB `DisplayID` this HID service is tagged with (Duo: 1 cover, 3 inner); 0 = untagged.
    display_id: u32,
}

unsafe impl Send for HidServiceBinding {}

impl Drop for HidServiceBinding {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            extern "C" {
                fn munmap(addr: *mut c_void, len: usize) -> i32;
                fn close(fd: i32) -> i32;
            }
            if !self.host_queue.is_null() {
                let _ = munmap(self.host_queue.cast(), HID_QUEUE_BYTES as usize);
                self.host_queue = std::ptr::null_mut();
            }
            if self.shared_fd >= 0 {
                let _ = close(self.shared_fd);
                self.shared_fd = -1;
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct FingerContact {
    down: bool,
    from_edge: bool,
    x: f32,
    y: f32,
}

struct HidRuntime {
    services: Vec<HidServiceBinding>,
    fingers: [FingerContact; 5],
    hid_sys_fd: i32,
    hid_sys_mappings: HashMap<u32, u64>,
}

impl Default for HidRuntime {
    fn default() -> Self {
        Self {
            services: Vec::new(),
            fingers: [FingerContact::default(); 5],
            hid_sys_fd: -1,
            hid_sys_mappings: HashMap::new(),
        }
    }
}

static PORT_HANDLES: OnceLock<Mutex<HashMap<(u32, u32), IoHandle>>> = OnceLock::new();
static HID_RUNTIME: OnceLock<Mutex<HidRuntime>> = OnceLock::new();

fn handles_lock() -> &'static Mutex<HashMap<(u32, u32), IoHandle>> {
    PORT_HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hid_lock() -> &'static Mutex<HidRuntime> {
    HID_RUNTIME.get_or_init(|| Mutex::new(HidRuntime::default()))
}

fn monotonic_now_ns() -> u64 {
    #[cfg(unix)]
    unsafe {
        #[repr(C)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }
        extern "C" {
            fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
        }
        #[cfg(target_os = "macos")]
        const CLOCK_MONOTONIC_ID: i32 = 6;
        #[cfg(not(target_os = "macos"))]
        const CLOCK_MONOTONIC_ID: i32 = 1;
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if clock_gettime(CLOCK_MONOTONIC_ID, &mut ts) == 0 {
            return (ts.tv_sec.max(0) as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec.max(0) as u64);
        }
    }
    0
}

fn mach_time_of(floor: &mut u64, host_ns: u64) -> u64 {
    let now = monotonic_now_ns();
    let mut at = now;
    if host_ns != 0 && host_ns <= now && now - host_ns < 250_000_000 {
        at = host_ns;
    }
    if at <= *floor {
        at = floor.saturating_add(1_000);
    }
    *floor = at;
    super::ns_to_mach_ticks(at)
}

fn ensure_battery_from_env() {
    if BATTERY_ENV_LOADED.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Ok(lvl) = std::env::var("HM_BATTERY_LEVEL") {
        if let Ok(pct) = lvl.trim().parse::<u32>() {
            BATTERY_PERCENT.store(pct.clamp(1, 100), Ordering::Release);
        }
    }
    if let Ok(chg) = std::env::var("HM_BATTERY_CHARGING") {
        let on = matches!(chg.trim(), "1" | "true" | "TRUE" | "yes");
        BATTERY_CHARGING.store(on, Ordering::Release);
        BATTERY_EXTERNAL.store(on, Ordering::Release);
    }
}

/// Return the currently configured Simulator `ios-root` directory (without trailing `/`),
/// or an empty string if none is configured.
pub fn current_ios_root() -> String {
    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
    reg.ios_root
        .as_ref()
        .map(|p| p.to_string_lossy().trim_end_matches('/').to_string())
        .unwrap_or_default()
}

/// Configure `ios-root` path and host `XComponent` panel dimensions/refresh rate.
pub fn configure_root_and_panel(
    ios_root: Option<&Path>,
    width: u32,
    height: u32,
    ppi: u32,
    refresh_hz: u32,
) {
    if width > 0 && height > 0 {
        PANEL_WIDTH.store(width, Ordering::Release);
        PANEL_HEIGHT.store(height, Ordering::Release);
    }
    if ppi > 0 {
        PANEL_PPI.store(ppi, Ordering::Release);
    }
    if refresh_hz > 0 {
        PANEL_REFRESH_HZ.store(refresh_hz, Ordering::Release);
    }
    let mut reg = registry_lock().write().unwrap_or_else(|e| e.into_inner());
    if let Some(root) = ios_root {
        let changed = reg.ios_root.as_deref() != Some(root);
        reg.ios_root = Some(root.to_path_buf());
        if changed {
            reg.loaded = false;
            reg.nodes.clear();
            reg.dt_root = None;
            reg.battery_node = None;
        }
    }
    if reg.loaded {
        sync_display_timing(&mut reg);
    }
    drop(reg);
    #[cfg(unix)]
    if let Some(root) = ios_root {
        super::sim_socket::reset_for_boot(root.to_string_lossy().trim_end_matches('/'));
    }
}

/// Load an already-constructed `OsValue` registry root (used by unit tests and custom setups).
pub fn load_registry_from_value(root: &OsValue) {
    let mut reg = registry_lock().write().unwrap_or_else(|e| e.into_inner());
    reg.nodes.clear();
    reg.dt_root = None;
    reg.battery_node = None;
    add_node_recursive(&mut reg, root, None);
    post_process_registry(&mut reg);
    reg.loaded = true;
}

pub fn set_present_callback(cb: Option<PresentSurfaceCallback>) {
    PRESENT_CALLBACK.store(cb.map(|f| f as usize).unwrap_or(0), Ordering::Release);
}

pub fn set_gpu_present_callback(cb: Option<PresentGpuSurfaceCallback>) {
    PRESENT_GPU_CALLBACK.store(cb.map(|f| f as usize).unwrap_or(0), Ordering::Release);
}

pub fn front_surface_id() -> u32 {
    FRONT_SURFACE_ID.load(Ordering::Acquire)
}

pub fn cleanup_process(pid: u32) {
    {
        let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|&(p, _), _| p != pid);
    }
    {
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        hid.hid_sys_mappings.remove(&pid);
        for svc in &mut hid.services {
            svc.guest_mappings.remove(&pid);
            if svc.owner_pid == pid {
                svc.owner_pid = 0;
                svc.notify_port = 0;
            }
        }
    }
    cleanup_shared_events_for_pid(pid);
    detach_app_window(pid);
}

fn ensure_registry_loaded() {
    {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        if reg.loaded {
            return;
        }
    }
    let mut reg = registry_lock().write().unwrap_or_else(|e| e.into_inner());
    if reg.loaded {
        return;
    }
    ensure_battery_from_env();
    reg.nodes.clear();
    reg.dt_root = None;
    reg.battery_node = None;

    let mut loaded_from_file = false;
    if let Some(root_dir) = reg.ios_root.clone() {
        super::aks::init_master_key(&root_dir);
        super::sysctl::load_identity_from_ios_root(&root_dir);
        let id_path = root_dir.join("System/Library/Caches/harmonios/identity");
        if let Ok(text) = std::fs::read_to_string(&id_path) {
            let mut id_w: Option<u32> = None;
            let mut id_h: Option<u32> = None;
            for line in text.lines() {
                if let Some(panel) = line.strip_prefix("panel=") {
                    let (wh, ppi_opt) = match panel.split_once('@') {
                        Some((a, b)) => (a, b.parse::<u32>().ok()),
                        None => (panel, None),
                    };
                    if let Some((ws, hs)) = wh.split_once('x') {
                        if let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                            if PANEL_WIDTH.load(Ordering::Acquire) == 0 {
                                PANEL_WIDTH.store(w, Ordering::Release);
                                PANEL_HEIGHT.store(h, Ordering::Release);
                            }
                        }
                    }
                    if let Some(p) = ppi_opt {
                        if PANEL_PPI.load(Ordering::Acquire) == 0 {
                            PANEL_PPI.store(p, Ordering::Release);
                        }
                    }
                } else if let Some(v) = line.strip_prefix("panel_width=") {
                    id_w = v.trim().parse::<u32>().ok();
                } else if let Some(v) = line.strip_prefix("panel_height=") {
                    id_h = v.trim().parse::<u32>().ok();
                } else if let Some(v) = line.strip_prefix("panel_ppi=") {
                    if let Ok(p) = v.trim().parse::<u32>() {
                        if PANEL_PPI.load(Ordering::Acquire) == 0 {
                            PANEL_PPI.store(p, Ordering::Release);
                        }
                    }
                }
            }
            if let (Some(w), Some(h)) = (id_w, id_h) {
                if PANEL_WIDTH.load(Ordering::Acquire) == 0 {
                    PANEL_WIDTH.store(w, Ordering::Release);
                    PANEL_HEIGHT.store(h, Ordering::Release);
                }
            }
        }
        let reg_path = root_dir.join("System/Library/Caches/harmonios/registry.bin");
        if let Ok(bytes) = std::fs::read(&reg_path) {
            if let Ok(val) = parse_os_binary(&bytes) {
                add_node_recursive(&mut reg, &val, None);
                loaded_from_file = true;
            }
        }
    }

    if !loaded_from_file {
        build_fallback_minimal_registry(&mut reg);
    }

    post_process_registry(&mut reg);
    if super::sysctl::tv_guest() == Some(TvGuest::HomeView) {
        if let Some(bytes) = reg.ios_root.as_ref().and_then(|root| std::fs::read(root.join(USER_VOLUME_LABEL)).ok()) {
            if let Some(label) = homeview_label(&bytes) {
                set_homeview_label(&mut reg, label);
            }
        }
    }
    reg.loaded = true;
}

const CHOSEN_DEMOTED_FUSE_PROPS: &[(&str, u32)] = &[
    ("certificate-production-status", 1),
    ("certificate-security-mode", 1),
    ("effective-production-status-ap", 0),
    ("effective-production-status-sep", 1),
    ("effective-security-mode-ap", 1),
    ("effective-security-mode-sep", 1),
];

fn ensure_chosen_demoted_fuses(props: &mut Vec<(String, OsValue)>) {
    for &(key, val) in CHOSEN_DEMOTED_FUSE_PROPS {
        dict_set(props, key, OsValue::data(val.to_le_bytes().to_vec()));
    }
    // Empty SysCfg v2 header ('SCfg', size=24, maxSize=24, version=0x00020002,
    // flags=0, count=0). Without it, MobileGestaltHelper falls back to
    // IOServiceAddMatchingNotification for AppleDiagnosticDataAccessReadOnly
    // and blocks SpringBoard when rebuilding com.apple.MobileGestalt.plist.
    if !props.iter().any(|(k, _)| k == "syscfg-v2-data") {
        dict_set(
            props,
            "syscfg-v2-data",
            OsValue::data(vec![
                b'g', b'f', b'C', b'S', 24, 0, 0, 0, 24, 0, 0, 0, 2, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0,
                0,
            ]),
        );
    }
}

fn make_hid_event_service_node(
    id: u64,
    parent: usize,
    name: &str,
    product: &str,
    usage_page: u32,
    usage: u32,
    display_integrated: bool,
) -> RegNode {
    let mut props = vec![
        ("IOClass", OsValue::str("IOHIDEventDriver")),
        ("IOProviderClass", OsValue::str("IOHIDInterface")),
        ("IOUserClientClass", OsValue::str("IOHIDEventServiceUserClient")),
        ("HIDServiceSupport", OsValue::Bool(true)),
        ("Built-In", OsValue::Bool(true)),
        ("Transport", OsValue::str("SPI")),
        ("Product", OsValue::str(product)),
        ("Manufacturer", OsValue::str("Apple Inc.")),
        ("VendorID", OsValue::num32(0x05AC)),
        ("ProductID", OsValue::num32(0)),
        ("LocationID", OsValue::num32(0)),
        ("PrimaryUsagePage", OsValue::num32(usage_page)),
        ("PrimaryUsage", OsValue::num32(usage)),
        (
            "DeviceUsagePairs",
            OsValue::Array(vec![OsValue::dict(vec![
                ("DeviceUsagePage", OsValue::num32(usage_page)),
                ("DeviceUsage", OsValue::num32(usage)),
            ])]),
        ),
        ("ReportInterval", OsValue::num32(8333)),
    ];
    if display_integrated {
        props.push(("DisplayIntegrated", OsValue::Bool(true)));
    }
    RegNode {
        name: name.to_string(),
        cls: "IOHIDEventDriver".to_string(),
        chain: vec![
            "IOHIDEventDriver".to_string(),
            "IOHIDEventService".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(props),
        parent: Some(parent),
        children: Vec::new(),
    }
}

fn has_hid_usage(reg: &SimRegistry, usage_page: u32, usage: u32) -> bool {
    reg.nodes.iter().any(|n| {
        node_conforms(n, "IOHIDEventService")
            && n.props.get("PrimaryUsagePage").and_then(|v| v.integer()) == Some(u64::from(usage_page))
            && n.props.get("PrimaryUsage").and_then(|v| v.integer()) == Some(u64::from(usage))
    })
}

fn build_fallback_minimal_registry(reg: &mut SimRegistry) {
    let w = PANEL_WIDTH.load(Ordering::Acquire).max(1170);
    let h = PANEL_HEIGHT.load(Ordering::Acquire).max(2532);
    let ppi = PANEL_PPI.load(Ordering::Acquire).max(458);
    let root = RegNode {
        name: "Root".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_0100,
        planes: PLANE_IO_SERVICE | PLANE_IO_DEVICE_TREE,
        props: OsValue::Dict(Vec::new()),
        parent: None,
        children: vec![1, 2],
    };
    let machine = crate::darwin::sysctl::current_machine();
    let board = crate::darwin::sysctl::current_board();
    let (marketing, subtype, island_loc, idiom) = device_profile_for_machine(&machine);
    let arm_pe = RegNode {
        name: board,
        cls: "AppleARMPE".to_string(),
        chain: vec![
            "AppleARMPE".to_string(),
            "IOPlatformExpertDevice".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0101,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![("IOClass", OsValue::str("AppleARMPE"))]),
        parent: Some(0),
        children: vec![3, 4, 5, 6, 7, 8, 9],
    };
    let dt_root = RegNode {
        name: "device-tree".to_string(),
        cls: "IOPlatformExpertDevice".to_string(),
        chain: vec![
            "IOPlatformExpertDevice".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0102,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::dict(vec![
            ("model", OsValue::data(b"iPhone17,1\0".to_vec())),
            (
                "compatible",
                OsValue::data(b"D93AP\0iPhone17,1\0AppleARM\0".to_vec()),
            ),
        ]),
        parent: Some(0),
        children: vec![10, 11, 12],
    };
    let io_res = RegNode {
        name: "IOResources".to_string(),
        cls: "IOResources".to_string(),
        chain: vec![
            "IOResources".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0103,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("IOResources")),
            ("IOKit", OsValue::str("IOKit")),
        ]),
        parent: Some(1),
        children: Vec::new(),
    };
    let surf_root = RegNode {
        name: "IOSurfaceRoot".to_string(),
        cls: "IOSurfaceRoot".to_string(),
        chain: vec![
            "IOSurfaceRoot".to_string(),
            "IOCoreSurfaceRoot".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0104,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("IOSurfaceRoot")),
            ("name", OsValue::data(b"IOCoreSurfaceRoot\0".to_vec())),
            (
                "compatible",
                OsValue::data(b"IOCoreSurfaceRoot\0IOSurfaceRoot\0".to_vec()),
            ),
        ]),
        parent: Some(1),
        children: Vec::new(),
    };
    let disp0 = RegNode {
        name: "IOMobileFramebuffer".to_string(),
        cls: "IOMobileFramebufferShim".to_string(),
        chain: vec![
            "IOMobileFramebufferShim".to_string(),
            "IOMobileFramebufferAP".to_string(),
            "IOMobileFramebuffer".to_string(),
            "IOFramebuffer".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0105,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("IOMobileFramebufferShim")),
            ("IOProviderClass", OsValue::str("AppleARMIODevice")),
            ("IOUserClientClass", OsValue::str("IOMobileFramebufferUserClient")),
            ("IOMFBDisplayExternal", OsValue::Bool(false)),
            ("IOMFBDisplayRefresh", iomfb_display_refresh_dict(120)),
            ("NormalModeHeight", OsValue::num32(h)),
            ("NormalModeWidth", OsValue::num32(w)),
            ("DotPitch", OsValue::num32(ppi)),
            ("IOFBTransform", OsValue::num32(if w > h { 0 } else { 3 })),
            (
                "TimingElements",
                OsValue::Array(vec![OsValue::dict(vec![
                    (
                        "HorizontalAttributes",
                        OsValue::dict(vec![
                            ("Active", OsValue::num32(w)),
                            ("Total", OsValue::num32(w + 80)),
                            ("SyncRate", OsValue::num32(120u32 << 16)),
                            ("PreciseSyncRate", OsValue::num32(120u32 << 16)),
                        ]),
                    ),
                    (
                        "VerticalAttributes",
                        OsValue::dict(vec![
                            ("Active", OsValue::num32(h)),
                            ("Total", OsValue::num32(h + 60)),
                            ("SyncRate", OsValue::num32(120u32 << 16)),
                            ("PreciseSyncRate", OsValue::num32(120u32 << 16)),
                        ]),
                    ),
                ])]),
            ),
        ]),
        parent: Some(1),
        children: Vec::new(),
    };
    let aks = RegNode {
        name: "AppleKeyStore".to_string(),
        cls: "AppleKeyStore".to_string(),
        chain: vec![
            "AppleKeyStore".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0106,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![("IOClass", OsValue::str("AppleKeyStore"))]),
        parent: Some(1),
        children: Vec::new(),
    };
    let pm = RegNode {
        name: "IOPMrootDomain".to_string(),
        cls: "IOPMrootDomain".to_string(),
        chain: vec![
            "IOPMrootDomain".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0107,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![("IOClass", OsValue::str("IOPMrootDomain"))]),
        parent: Some(1),
        children: Vec::new(),
    };
    let touch = make_hid_event_service_node(
        0x1_0000_0108,
        1,
        "touchscreen",
        "Touchscreen",
        USAGE_PAGE_DIGITIZER,
        USAGE_TOUCH_SCREEN,
        true,
    );
    let buttons = make_hid_event_service_node(
        0x1_0000_0109,
        1,
        "buttons",
        "Buttons",
        USAGE_PAGE_CONSUMER,
        USAGE_CONSUMER_CONTROL,
        false,
    );
    let orientation = make_hid_event_service_node(
        0x1_0000_010d,
        1,
        "orientation",
        "DeviceOrientation",
        USAGE_PAGE_SENSOR,
        USAGE_DEVICE_ORIENTATION,
        false,
    );
    let init_scale = u32::from(render_display_metrics().display_scale);
    let mut chosen_props = vec![(
        "display-scale".to_string(),
        OsValue::data(init_scale.to_le_bytes().to_vec()),
    )];
    ensure_chosen_demoted_fuses(&mut chosen_props);
    let chosen = RegNode {
        name: "chosen".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_010a,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::Dict(chosen_props),
        parent: Some(2),
        children: Vec::new(),
    };
    let mut product_props = vec![
        ("product-name", OsValue::data(b"iPhone\0".to_vec())),
        ("product-description", OsValue::data(b"iPhone\0".to_vec())),
        ("marketing-name", OsValue::data(marketing.to_vec())),
        ("artwork-device-idiom", OsValue::data(idiom.to_vec())),
        (
            "artwork-device-subtype",
            OsValue::data(subtype.to_le_bytes().to_vec()),
        ),
        (
            "artwork-scale-factor",
            OsValue::data(u32::from(render_display_metrics().display_scale).to_le_bytes().to_vec()),
        ),
        (
            "artwork-display-gamut",
            OsValue::data(0u32.to_le_bytes().to_vec()),
        ),
        (
            "artwork-dynamic-displaymode",
            OsValue::data(0u32.to_le_bytes().to_vec()),
        ),
        (
            "display-corner-radius",
            if crate::darwin::sysctl::is_iphone_duo() {
                // Outer cover display: 59 pt corner radius; inner unfolded display: 55 pt.
                let corner_pt = if PANEL_WIDTH.load(Ordering::Acquire)
                    <= PANEL_HEIGHT.load(Ordering::Acquire)
                {
                    59u32
                } else {
                    55u32
                };
                let scale = u32::from(render_display_metrics().display_scale);
                let mut v = (corner_pt * scale).to_le_bytes().to_vec();
                v.extend_from_slice(&scale.to_le_bytes());
                OsValue::data(v)
            } else {
                OsValue::data(0u32.to_le_bytes().to_vec())
            },
        ),
    ];
    if let Some(loc) = island_loc {
        product_props.push((
            "island-notch-location",
            OsValue::data(loc.to_le_bytes().to_vec()),
        ));
    }
    let product = RegNode {
        name: "product".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_010b,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::dict(product_props),
        parent: Some(2),
        children: Vec::new(),
    };
    let arm_io = RegNode {
        name: "arm-io".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_010c,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::dict(vec![("soc-generation", OsValue::data(b"H17\0".to_vec()))]),
        parent: Some(2),
        children: Vec::new(),
    };
    reg.dt_root = Some(2);
    reg.nodes = vec![
        root, arm_pe, dt_root, io_res, surf_root, disp0, aks, pm, touch, buttons, chosen, product,
        arm_io, orientation,
    ];
    let arm_io_idx = 12;
    reg.nodes[2].children.push(arm_io_idx);
    let dt_disp0_idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "disp0".to_string(),
        cls: "AppleARMIODevice".to_string(),
        chain: vec![
            "AppleARMIODevice".to_string(),
            "IOPlatformDevice".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_010e,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::dict(vec![
            ("name", OsValue::data(b"disp0\0".to_vec())),
            ("device_type", OsValue::data(b"display-subsystem\0".to_vec())),
            ("compatible", OsValue::data(b"disp0,t8140\0".to_vec())),
            ("IONameMatch", OsValue::str("IOMobileFramebuffer")),
        ]),
        parent: Some(arm_io_idx),
        children: Vec::new(),
    });
    reg.nodes[arm_io_idx].children.push(dt_disp0_idx);
    let orient_idx = 13;
    reg.nodes[1].children.push(orient_idx);
}

fn add_node_recursive(reg: &mut SimRegistry, v: &OsValue, parent: Option<usize>) -> usize {
    let idx = reg.nodes.len();
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let cls = v
        .get("class")
        .and_then(|x| x.as_str())
        .unwrap_or("IORegistryEntry")
        .to_string();
    let chain = v
        .get("chain")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let id = v.get("id").and_then(|x| x.integer()).unwrap_or(0);
    let planes = v.get("planes").and_then(|x| x.integer()).unwrap_or(0);
    let props = v
        .get("props")
        .cloned()
        .unwrap_or_else(|| OsValue::Dict(Vec::new()));

    reg.nodes.push(RegNode {
        name: name.clone(),
        cls,
        chain,
        id,
        planes,
        props,
        parent,
        children: Vec::new(),
    });
    if name == "device-tree" && reg.dt_root.is_none() {
        reg.dt_root = Some(idx);
    }
    if let Some(children) = v.get("children").and_then(|x| x.as_array()) {
        let mut child_indices = Vec::with_capacity(children.len());
        for ch in children {
            let ci = add_node_recursive(reg, ch, Some(idx));
            child_indices.push(ci);
        }
        reg.nodes[idx].children = child_indices;
    }
    idx
}

fn node_conforms(node: &RegNode, cls: &str) -> bool {
    node.cls == cls || node.chain.iter().any(|c| c == cls)
}

fn post_process_registry(reg: &mut SimRegistry) {
    let scale = render_display_metrics().display_scale;
    for n in &mut reg.nodes {
        if n.name == "chosen" {
            if let Some(d) = n.props.as_dict_mut() {
                dict_set(
                    d,
                    "display-scale",
                    OsValue::data(u32::from(scale).to_le_bytes().to_vec()),
                );
                ensure_chosen_demoted_fuses(d);
            }
        } else if n.name == "product" {
            if let Some(d) = n.props.as_dict_mut() {
                dict_set(
                    d,
                    "artwork-scale-factor",
                    OsValue::data(u32::from(scale).to_le_bytes().to_vec()),
                );
                let machine = crate::darwin::sysctl::current_machine();
                let (marketing, subtype, island_loc, idiom) =
                    device_profile_for_machine(&machine);
                dict_set(d, "artwork-device-idiom", OsValue::data(idiom.to_vec()));
                dict_set(
                    d,
                    "artwork-device-subtype",
                    OsValue::data(subtype.to_le_bytes().to_vec()),
                );
                if let Some(loc) = island_loc {
                    dict_set(
                        d,
                        "island-notch-location",
                        OsValue::data(loc.to_le_bytes().to_vec()),
                    );
                }
                let scale = u32::from(render_display_metrics().display_scale);
                dict_set(d, "artwork-scale-factor", OsValue::data(scale.to_le_bytes().to_vec()));
                if crate::darwin::sysctl::is_iphone_duo() {
                    let is_outer = PANEL_WIDTH.load(Ordering::Acquire)
                        <= PANEL_HEIGHT.load(Ordering::Acquire);
                    let corner_pt = if is_outer { 59u32 } else { 55u32 };
                    let subtype = if is_outer { 2034u32 } else { 2853u32 };
                    dict_set(
                        d,
                        "artwork-device-subtype",
                        OsValue::data(subtype.to_le_bytes().to_vec()),
                    );
                    let mut v = (corner_pt * scale).to_le_bytes().to_vec();
                    v.extend_from_slice(&scale.to_le_bytes());
                    dict_set(d, "display-corner-radius", OsValue::data(v));
                }
                dict_set(
                    d,
                    "marketing-name",
                    OsValue::data(marketing.to_vec()),
                );
            }
        } else if n.name == "device-tree" {
            if let Some(d) = n.props.as_dict_mut() {
                let machine = crate::darwin::sysctl::current_machine();
                let mut m_bytes = machine.as_bytes().to_vec();
                m_bytes.push(0);
                dict_set(d, "model", OsValue::data(m_bytes));
                if TvGuest::from_model(&machine).is_some() {
                    continue; // Keep the board list supplied by the device tree.
                }
                let mut compat = Vec::new();
                compat.extend_from_slice(machine.as_bytes());
                compat.push(0);
                compat.extend_from_slice(b"AppleARM\0");
                dict_set(d, "compatible", OsValue::data(compat));
            }
        }
    }
    if let Some(dt_root) = reg.dt_root {
        if entry_from_path(reg, "IODeviceTree:/product").is_none() {
            let machine = crate::darwin::sysctl::current_machine();
            let (marketing, subtype, island_loc, idiom) = device_profile_for_machine(&machine);
            let product: &[u8] = if TvGuest::from_model(&machine).is_some() {
                marketing
            } else {
                b"iPhone\0"
            };
            let mut prod_props = vec![
                ("product-name", OsValue::data(product.to_vec())),
                ("product-description", OsValue::data(product.to_vec())),
                ("marketing-name", OsValue::data(marketing.to_vec())),
                ("artwork-device-idiom", OsValue::data(idiom.to_vec())),
                (
                    "artwork-device-subtype",
                    OsValue::data(subtype.to_le_bytes().to_vec()),
                ),
                (
                    "artwork-scale-factor",
                    OsValue::data(u32::from(scale).to_le_bytes().to_vec()),
                ),
            ];
            if let Some(loc) = island_loc {
                prod_props.push((
                    "island-notch-location",
                    OsValue::data(loc.to_le_bytes().to_vec()),
                ));
            }
            let prod_idx = reg.nodes.len();
            reg.nodes.push(RegNode {
                name: "product".to_string(),
                cls: "IORegistryEntry".to_string(),
                chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
                id: 0x1_0000_010b,
                planes: PLANE_IO_DEVICE_TREE,
                props: OsValue::dict(prod_props),
                parent: Some(dt_root),
                children: Vec::new(),
            });
            reg.nodes[dt_root].children.push(prod_idx);
        }
    }
    reg.duo_panels = if crate::darwin::sysctl::is_iphone_duo()
        && std::env::var("HM_DUO_DUAL_DISPLAY").as_deref() != Ok("0")
    {
        attach_duo_panels(reg)
    } else {
        None
    };
    prune_unbacked_display_subsystems(reg);
    sync_display_timing(reg);
    size_disk(reg);
    add_virtual_services(reg);
    for (idx, n) in reg.nodes.iter().enumerate() {
        if node_conforms(n, "IOPMPowerSource") {
            reg.battery_node = Some(idx);
            break;
        }
    }
    for node in &mut reg.nodes {
        if node.cls == "AppleARMPE"
            && !node.chain.iter().any(|c| c == "IOPlatformExpertDevice")
        {
            node.chain.insert(1, "IOPlatformExpertDevice".to_string());
        }
    }
    add_network_stack(reg);
    add_backlight_service(reg);
    add_audio_services(reg);
    add_bluetooth_service(reg);
    ensure_credential_manager(reg);
    add_smc(reg);
    add_haptics(reg);
    add_camera_services(reg);
}

fn add_camera_services(reg: &mut SimRegistry) {
    let has_provider = reg
        .ios_root
        .as_ref()
        .is_some_and(|r| r.join("System/Library/MediaCapture/ISP.mediacapture").is_file());
    if !has_provider {
        return;
    }
    let Some(parent) = reg.nodes.iter().position(|n| n.cls == "AppleARMPE") else {
        return;
    };
    let mut next_id = max_entry_id(reg) + 1;
    if !reg.nodes.iter().any(|n| n.cls == "AppleM2ScalerCSCDriver") {
        let id = next_id;
        next_id += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "HarmoniosPreviewScaler".to_string(),
            cls: "AppleM2ScalerCSCDriver".to_string(),
            chain: vec![
                "AppleM2ScalerCSCDriver".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![(
                "IOSurfaceAcceleratorCapabilitiesDict",
                OsValue::dict(vec![
                    ("IOSurfaceAcceleratorFilterHorizontalTapsCount", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorFilterVerticalTapsCount", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorFilterHorizontalPhasesCount", OsValue::num64(256)),
                    ("IOSurfaceAcceleratorFilterVerticalPhasesCount", OsValue::num64(256)),
                    ("IOSurfaceAcceleratorFilterCoefficientsPrePointBits", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorFilterCoefficientsPostPointBits", OsValue::num64(8)),
                    ("IOSurfaceAcceleratorCapabilitiesSymmetricScaling", OsValue::Bool(false)),
                    ("IOSurfaceAcceleratorCapabilitiesMaxHUpscale", OsValue::num64(4)),
                    ("IOSurfaceAcceleratorCapabilitiesMaxVUpscale", OsValue::num64(4)),
                    ("IOSurfaceAcceleratorCapabilitiesMaxHDownscale", OsValue::num64(4)),
                    ("IOSurfaceAcceleratorCapabilitiesMaxVDownscale", OsValue::num64(4)),
                    ("IOSurfaceAcceleratorCapabilitiesMinSourceWidth", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorCapabilitiesMinSourceHeight", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorCapabilitiesMinDestWidth", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorCapabilitiesMinDestHeight", OsValue::num64(2)),
                ]),
            )]),
            parent: Some(parent),
            children: Vec::new(),
        });
        reg.nodes[parent].children.push(idx);
    }
    if !reg.nodes.iter().any(|n| n.cls == "AppleCamera") {
        let id = next_id;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "HarmoniosCamera".to_string(),
            cls: "AppleCamera".to_string(),
            chain: vec![
                "AppleCamera".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![("FirmwareLoaded", OsValue::Bool(true))]),
            parent: Some(parent),
            children: Vec::new(),
        });
        reg.nodes[parent].children.push(idx);
    }
}

#[derive(Clone, Copy, Debug)]
struct DuoPanel {
    node: usize,
    index: usize,
    width: u32,
    height: u32,
    rotation: u32,
}

fn dt_u32(node: &RegNode, key: &str) -> Option<u32> {
    match node.props.get(key)? {
        OsValue::Data(bytes) => Some(u32::from_le_bytes(bytes.as_slice().try_into().ok()?)),
        other => other.integer()?.try_into().ok(),
    }
}

// Upgrade existing single-shim registry.bin files in memory. The firmware
// owns display-index, native rotation and inner canvas. Keep both services
// stable across posture changes so existing IOConnect ports stay valid.
fn attach_duo_panels(reg: &mut SimRegistry) -> Option<[DuoPanel; 2]> {
    let subsystem = |name: &str| reg.nodes.iter().position(|n| {
        n.name == name && n.props.get("device_type").is_some_and(|v| {
            matches!(v, OsValue::Data(b) if b.strip_suffix(&[0]).unwrap_or(b) == b"display-subsystem")
        })
    });
    let outer = subsystem("disp0")?;
    let inner = subsystem("dispsec")?;
    let panel = |idx, parent: usize, defaults: (u32, u32)| {
        let display = reg.nodes.iter().find(|n| {
            dt_u32(n, "display-index") == Some(idx) && n.props.get("surface-type").is_some()
        })?;
        let rotation = dt_u32(display, "display-rotation")?;
        let width = dt_u32(&reg.nodes[parent], "canvas-width").unwrap_or(defaults.0);
        let height = dt_u32(&reg.nodes[parent], "canvas-height").unwrap_or(defaults.1);
        if !(64..=8192).contains(&width) || !(64..=8192).contains(&height) {
            return None;
        }
        Some(DuoPanel { node: parent, index: idx as usize, width, height, rotation })
    };
    let mut panels = [panel(0, outer, (1398, 2034))?, panel(1, inner, (2007, 2853))?];
    let shim = |parent: usize| reg.nodes[parent].children.iter().copied()
        .find(|&i| reg.nodes[i].cls == "IOMobileFramebufferShim");
    panels[0].node = shim(outer)?;
    panels[1].node = match shim(inner) {
        Some(existing) => existing,
        None => {
            let mut fb = reg.nodes[panels[0].node].clone();
            fb.name = reg.nodes[inner].name.clone();
            fb.parent = Some(inner);
            fb.id = reg.nodes.iter().map(|n| n.id).max()?.checked_add(1)?;
            fb.children.clear();
            let id = reg.nodes.len();
            reg.nodes.push(fb);
            reg.nodes[inner].children.push(id);
            id
        }
    };
    Some(panels)
}

/// Remove secondary/external `device_type = "display-subsystem"` or
/// `"ext-display-subsystem"` DeviceTree nodes (such as `dispsec` and `dispext0`
/// on `iPhone19,4` / iPhone Duo) that have no backing `IOMobileFramebufferShim`
/// child. Otherwise `IOMobileFramebuffer.framework` (`getDisplayListNumber` +
/// `iomfb_populate_all_display_infos`) counts `expect >= 2` and blocks 25s in
/// `backboardd` + 25s in `SpringBoard` (= 50s boot stall) waiting for
/// framebuffer services that never register.
fn prune_unbacked_display_subsystems(reg: &mut SimRegistry) {
    let mut to_prune = Vec::new();
    for (idx, node) in reg.nodes.iter().enumerate() {
        let is_display_subsystem = node.props.as_dict().is_some_and(|d| {
            d.iter().any(|(k, v)| {
                k == "device_type"
                    && matches!(
                        v,
                        OsValue::Data(b)
                            if matches!(
                                b.as_slice(),
                                b"display-subsystem\0"
                                    | b"display-subsystem"
                                    | b"ext-display-subsystem\0"
                                    | b"ext-display-subsystem"
                            )
                    )
            })
        });
        if !is_display_subsystem {
            continue;
        }
        let has_fb_child = node.children.iter().any(|&c| {
            reg.nodes
                .get(c)
                .is_some_and(|child| child.cls == "IOMobileFramebufferShim")
        });
        if !has_fb_child {
            to_prune.push(idx);
        }
    }
    for idx in to_prune {
        if let Some(parent_idx) = reg.nodes[idx].parent.take() {
            if let Some(parent) = reg.nodes.get_mut(parent_idx) {
                parent.children.retain(|&c| c != idx);
            }
        }
        reg.nodes[idx].planes = 0;
        reg.nodes[idx].children.clear();
        if let Some(d) = reg.nodes[idx].props.as_dict_mut() {
            d.retain(|(k, _)| k != "device_type");
        }
    }
}

fn iomfb_display_refresh_dict(hz: u32) -> OsValue {
    let rate = u64::from(hz.max(1));
    let fixed = (1u64 << 32) / rate;
    let ticks = 24_000_000u64 / rate;
    OsValue::dict(vec![
        ("displayMinRefreshInterval", OsValue::num64(fixed)),
        ("displayMaxRefreshInterval", OsValue::num64(fixed)),
        ("displayMinRefreshIntervalMachTime", OsValue::num64(ticks)),
        ("displayMaxRefreshIntervalMachTime", OsValue::num64(ticks)),
        ("displayRefreshStep", OsValue::num64(0)),
        ("displayRefreshStepMachTime", OsValue::num64(0)),
    ])
}

fn sync_display_timing(reg: &mut SimRegistry) {
    let metrics = render_display_metrics();
    let w = metrics.render_width;
    let h = metrics.render_height;
    let ppi = metrics.effective_ppi;
    let hz = PANEL_REFRESH_HZ.load(Ordering::Acquire);
    if w == 0 || h == 0 {
        return;
    }
    if crate::darwin::sysctl::is_iphone_duo() {
        // On iPhone Duo, DisplayExtendedProperties.DisplayRotation=270 already rotates
        // the 2007x2853 inner panel into wide-fold landscape at orientation=1 (Portrait).
        CURRENT_ORIENTATION.store(1u32, Ordering::Release);
    }
    let duo_inner_main = crate::darwin::sysctl::is_iphone_duo()
        && PANEL_WIDTH.load(Ordering::Acquire) > PANEL_HEIGHT.load(Ordering::Acquire);
    if let Some(ps) = reg.duo_panels.as_mut() {
        if duo_inner_main {
            ps[0].width = 2007;
            ps[0].height = 2853;
            ps[0].rotation = 0;
            ps[1].width = 1398;
            ps[1].height = 2034;
            ps[1].rotation = 0;
        } else {
            ps[0].width = 1398;
            ps[0].height = 2034;
            ps[0].rotation = 0;
            ps[1].width = 2007;
            ps[1].height = 2853;
            ps[1].rotation = 0;
        }
    }
    for (node, n) in reg.nodes.iter_mut().enumerate() {
        if crate::darwin::sysctl::is_iphone_duo() && n.props.get("surface-type").is_some() {
            if let Some(didx) = dt_u32(n, "display-index") {
                if didx <= 1 {
                    // Keep display-rotation = 0 so SpringBoard Home Screen and UIStatusBarWindow
                    // (AxisAlignableSplit2007) share the exact same native coordinate system:
                    // portrait 669x951 when upright, rotating to wide-fold 951x669 via host sensor.
                    let rot = 0u32;
                    if let Some(d) = n.props.as_dict_mut() {
                        let val = match d.iter().find(|(k, _)| k == "display-rotation").map(|(_, v)| v) {
                            Some(OsValue::Data(_)) => OsValue::data(rot.to_le_bytes().to_vec()),
                            _ => OsValue::num32(rot),
                        };
                        dict_set(d, "display-rotation", val);
                    }
                }
            }
        }
        if n.name == "chosen" {
            if let Some(d) = n.props.as_dict_mut() {
                dict_set(
                    d,
                    "display-scale",
                    OsValue::data(u32::from(metrics.display_scale).to_le_bytes().to_vec()),
                );
            }
            continue;
        }
        if n.name == "product" {
            if let Some(d) = n.props.as_dict_mut() {
                let scale = u32::from(metrics.display_scale);
                dict_set(
                    d,
                    "artwork-scale-factor",
                    OsValue::data(scale.to_le_bytes().to_vec()),
                );
                if crate::darwin::sysctl::is_iphone_duo() {
                    let is_outer = PANEL_WIDTH.load(Ordering::Acquire)
                        <= PANEL_HEIGHT.load(Ordering::Acquire);
                    let corner_pt = if is_outer { 59u32 } else { 55u32 };
                    let subtype = 2034u32;
                    let _ = is_outer;
                    dict_set(
                        d,
                        "artwork-device-subtype",
                        OsValue::data(subtype.to_le_bytes().to_vec()),
                    );
                    let mut v = (corner_pt * scale).to_le_bytes().to_vec();
                    v.extend_from_slice(&scale.to_le_bytes());
                    dict_set(d, "display-corner-radius", OsValue::data(v));
                }
            }
            continue;
        }
        if n.cls != "IOMobileFramebufferShim" {
            continue;
        }
        let Some(props) = n.props.as_dict_mut() else {
            continue;
        };
        let panel = reg.duo_panels.and_then(|ps| ps.into_iter().find(|p| p.node == node));
        let (w, h, transform) = if let Some(p) = panel {
            let uuid = if p.index == 0 {
                "00000000-0000-0000-0000-000000000001"
            } else {
                "00000000-0000-0000-0000-000000000002"
            };
            // Xcode iPhone Duo screenIDs: outer LCD = 1 (main), inner LCD-1 = 3.
            // ID 1 is the system main LCD, so it must belong to the outer panel.
            dict_set(props, "DisplayID", OsValue::num32(if p.index == 0 { 1 } else { 3 }));
            // Keep disp0 (p.index == 0) as the active main LCD (primary=false -> index 0)
            // so QuartzCore always treats it as AppleInternalDisplay and applies
            // DisplayExtendedProperties[0] (270 when unfolded -> 951x669 D77; 0 when folded -> 466x678 D76).
            dict_set(props, "IOMFBDisplayPrimary", OsValue::num32(u32::from(p.index == 0)));
            dict_set(props, "primary", OsValue::Bool(p.index != 0));
            dict_set(props, "external", OsValue::Bool(false));
            dict_set(props, "DisplayUUID", OsValue::String(uuid.to_string()));
            dict_set(props, "displayUUID", OsValue::String(uuid.to_string()));
            dict_set(props, "IOMFBUUID", OsValue::String(uuid.to_string()));
            dict_set(props, "unique-id", OsValue::String(uuid.to_string()));
            dict_set(props, "BuiltIn", OsValue::Bool(true));
            (p.width, p.height, p.rotation / 90)
        } else {
            (w, h, if w > h { 0 } else { 3 })
        };
        dict_set(props, "NormalModeWidth", OsValue::num32(w));
        dict_set(props, "NormalModeHeight", OsValue::num32(h));
        dict_set(props, "DotPitch", OsValue::num32(ppi));
        dict_set(
            props,
            "IOFBTransform",
            OsValue::num32(transform),
        );
        if hz > 0 {
            dict_set(props, "IOMFBDisplayRefresh", iomfb_display_refresh_dict(hz));
        }
        let mut has_timing_elements = false;
        for (k, v) in props.iter_mut() {
            if k == "TimingElements" {
                has_timing_elements = true;
                if let OsValue::Array(arr) = v {
                    if let Some(OsValue::Dict(elem)) = arr.first_mut() {
                        let rate16 = (hz as u64) << 16;
                        for (ek, ev) in elem.iter_mut() {
                            if ek == "HorizontalAttributes" {
                                if let Some(ha) = ev.as_dict_mut() {
                                    dict_set(ha, "Active", OsValue::num32(w));
                                    dict_set(ha, "Total", OsValue::num32(w + 80));
                                    if hz > 0 {
                                        dict_set(
                                            ha,
                                            "SyncRate",
                                            OsValue::Number {
                                                bits: 32,
                                                raw: rate16,
                                            },
                                        );
                                        dict_set(
                                            ha,
                                            "PreciseSyncRate",
                                            OsValue::Number {
                                                bits: 32,
                                                raw: rate16,
                                            },
                                        );
                                    }
                                }
                            } else if ek == "VerticalAttributes" {
                                if let Some(va) = ev.as_dict_mut() {
                                    dict_set(va, "Active", OsValue::num32(h));
                                    dict_set(va, "Total", OsValue::num32(h + 60));
                                    if hz > 0 {
                                        dict_set(
                                            va,
                                            "SyncRate",
                                            OsValue::Number {
                                                bits: 32,
                                                raw: rate16,
                                            },
                                        );
                                        dict_set(
                                            va,
                                            "PreciseSyncRate",
                                            OsValue::Number {
                                                bits: 32,
                                                raw: rate16,
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            } else if k == "DisplayAttributes" {
                if let Some(da) = v.as_dict_mut() {
                    for (dk, dv) in da.iter_mut() {
                        if dk == "ProductAttributes" {
                            if let Some(pa) = dv.as_dict_mut() {
                                let w_cm = ((w as u64) * 254 / (ppi as u64 * 100)).max(1) as u32;
                                let h_cm = ((h as u64) * 254 / (ppi as u64 * 100)).max(1) as u32;
                                dict_set(pa, "MaxHorizontalImageSize", OsValue::num32(w_cm));
                                dict_set(pa, "MaxVerticalImageSize", OsValue::num32(h_cm));
                            }
                        }
                    }
                }
            }
        }
        if !has_timing_elements {
            let rate16 = ((if hz > 0 { hz } else { 120 }) as u64) << 16;
            dict_set(
                props,
                "TimingElements",
                OsValue::Array(vec![OsValue::dict(vec![
                    (
                        "HorizontalAttributes",
                        OsValue::dict(vec![
                            ("Active", OsValue::num32(w)),
                            ("Total", OsValue::num32(w + 80)),
                            (
                                "SyncRate",
                                OsValue::Number {
                                    bits: 32,
                                    raw: rate16,
                                },
                            ),
                            (
                                "PreciseSyncRate",
                                OsValue::Number {
                                    bits: 32,
                                    raw: rate16,
                                },
                            ),
                        ]),
                    ),
                    (
                        "VerticalAttributes",
                        OsValue::dict(vec![
                            ("Active", OsValue::num32(h)),
                            ("Total", OsValue::num32(h + 60)),
                            (
                                "SyncRate",
                                OsValue::Number {
                                    bits: 32,
                                    raw: rate16,
                                },
                            ),
                            (
                                "PreciseSyncRate",
                                OsValue::Number {
                                    bits: 32,
                                    raw: rate16,
                                },
                            ),
                        ]),
                    ),
                ])]),
            );
        }
    }
}

fn size_disk(reg: &mut SimRegistry) {
    #[cfg(unix)]
    if let Some(ref root) = reg.ios_root {
        let var_dir = root.join("private/var");
        let target = if var_dir.exists() {
            var_dir
        } else {
            root.clone()
        };
        if let Ok(c_path) = std::ffi::CString::new(target.to_string_lossy().as_bytes()) {
            #[repr(C)]
            struct Statvfs {
                f_bsize: u64,
                f_frsize: u64,
                f_blocks: u64,
                _rest: [u64; 16],
            }
            extern "C" {
                fn statvfs(path: *const c_char, buf: *mut Statvfs) -> i32;
            }
            let mut sv: Statvfs = unsafe { std::mem::zeroed() };
            if unsafe { statvfs(c_path.as_ptr(), &mut sv) } == 0 && sv.f_blocks > 0 {
                let unit = if sv.f_frsize > 0 {
                    sv.f_frsize
                } else {
                    sv.f_bsize.max(4096)
                };
                let disk_bytes = sv.f_blocks.saturating_mul(unit);
                if disk_bytes > 0 {
                    for n in &mut reg.nodes {
                        if n.cls == "IOMedia" {
                            if let Some(d) = n.props.as_dict_mut() {
                                dict_set(d, "Size", OsValue::num64(disk_bytes));
                            }
                        }
                    }
                }
            }
        }
    }
}

fn max_entry_id(reg: &SimRegistry) -> u64 {
    reg.nodes
        .iter()
        .map(|n| n.id)
        .max()
        .unwrap_or(0x1_0000_0100)
}

fn add_virtual_services(reg: &mut SimRegistry) {
    let Some(platform) = reg.nodes.iter().position(|n| n.cls == "AppleARMPE") else {
        return;
    };
    let mut top = max_entry_id(reg);
    if !reg.nodes.iter().any(|n| n.cls == "IOHIDResource") {
        top += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "IOHIDResource".to_string(),
            cls: "IOHIDResource".to_string(),
            chain: vec![
                "IOHIDResource".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: top,
            planes: PLANE_IO_SERVICE,
            props: OsValue::Dict(Vec::new()),
            parent: Some(platform),
            children: Vec::new(),
        });
        reg.nodes[platform].children.push(idx);
    }
    if !reg
        .nodes
        .iter()
        .any(|n| node_conforms(n, "IOAcceleratorES"))
    {
        top += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "IOAccelerator".to_string(),
            cls: "IOAcceleratorES".to_string(),
            chain: vec![
                "IOAcceleratorES".to_string(),
                "IOGPU".to_string(),
                "IOGraphicsAccelerator2".to_string(),
                "IOAccelerator".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: top,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("IOAcceleratorES")),
                ("IOProviderClass", OsValue::str("IOResources")),
                ("IOMatchCategory", OsValue::str("IOAcceleratorES")),
            ]),
            parent: Some(platform),
            children: Vec::new(),
        });
        reg.nodes[platform].children.push(idx);
    }
    let tv = super::sysctl::tv_guest();
    if tv == Some(TvGuest::AppleTv) {
        // A fallback phone registry may already contain a digitizer.
        for node in &mut reg.nodes {
            if node.cls == "IOHIDEventDriver" && node.name == "touchscreen" {
                node.planes = 0;
                node.cls = "IOService".into();
                node.chain.clear();
            }
        }
        if !has_hid_usage(reg, 1, 6) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top, platform, "keyboard", "Keyboard", 1, 6, false,
            ));
            reg.nodes[platform].children.push(idx);
        }
    } else if !has_hid_usage(reg, USAGE_PAGE_DIGITIZER, USAGE_TOUCH_SCREEN) {
        top += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(make_hid_event_service_node(
            top,
            platform,
            "touchscreen",
            "Touchscreen",
            USAGE_PAGE_DIGITIZER,
            USAGE_TOUCH_SCREEN,
            true,
        ));
        reg.nodes[platform].children.push(idx);
    }
    if !has_hid_usage(reg, USAGE_PAGE_CONSUMER, USAGE_CONSUMER_CONTROL) {
        top += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(make_hid_event_service_node(
            top,
            platform,
            "buttons",
            "Buttons",
            USAGE_PAGE_CONSUMER,
            USAGE_CONSUMER_CONTROL,
            false,
        ));
        reg.nodes[platform].children.push(idx);
    }
    if reg.duo_panels.is_some() {
        // Xcode's Duo simulator publishes one touchscreen HID service per display, each
        // tagged with that display's ID/UUID (cover = 1, inner = 3). Events sent to the
        // service of the inactive display are dropped, so tag + clone ours and let
        // `inject_hid_touch` route to the active display's digitizer.
        let tag = |node: &mut RegNode, id: u32, uuid: &str| {
            if let Some(d) = node.props.as_dict_mut() {
                dict_set(d, "DisplayID", OsValue::num32(id));
                dict_set(d, "displayUUID", OsValue::String(uuid.to_string()));
                dict_set(d, "DisplayUUID", OsValue::String(uuid.to_string()));
                dict_set(d, "DisplayIntegrated", OsValue::Bool(true));
            }
        };
        let touch_idx = reg.nodes.iter().position(|n| {
            node_conforms(n, "IOHIDEventService")
                && n.props.get("PrimaryUsagePage").and_then(|v| v.integer())
                    == Some(u64::from(USAGE_PAGE_DIGITIZER))
                && n.props.get("PrimaryUsage").and_then(|v| v.integer())
                    == Some(u64::from(USAGE_TOUCH_SCREEN))
                && n.props.get("DisplayID").is_none()
        });
        if let Some(ti) = touch_idx {
            top += 1;
            let mut inner = reg.nodes[ti].clone();
            inner.id = top;
            inner.name = "touchscreen".to_string();
            inner.children.clear();
            tag(&mut inner, 3, "00000000-0000-0000-0000-000000000002");
            reg.nodes[ti].name = "mainTouchscreen".to_string();
            tag(&mut reg.nodes[ti], 1, "00000000-0000-0000-0000-000000000001");
            let parent = inner.parent.unwrap_or(platform);
            let idx = reg.nodes.len();
            reg.nodes.push(inner);
            reg.nodes[parent].children.push(idx);
        }
    }
    if tv.is_some() || super::sysctl::is_watchos() {
        // Strip phone-only motion HID services from pre-built watchOS registries
        const WATCH_DROP_HID_NAMES: &[&str] = &[
            "orientation",
            "accel",
            "gyro",
            "compass",
            "devicemotion",
        ];
        for node in &mut reg.nodes {
            if node.cls == "IOHIDEventDriver"
                && WATCH_DROP_HID_NAMES.contains(&node.name.as_str())
            {
                node.planes = 0;
                node.cls = "IOService".to_string();
                node.chain.clear();
            }
        }
    } else {
        let hinge = hid::hinge::USAGE;
        if reg.duo_panels.is_some() && !has_hid_usage(reg, hinge.page, hinge.usage) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top, platform, "hinge", "HingeAngle", hinge.page, hinge.usage, false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_SENSOR, USAGE_DEVICE_ORIENTATION) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top,
                platform,
                "orientation",
                "DeviceOrientation",
                USAGE_PAGE_SENSOR,
                USAGE_DEVICE_ORIENTATION,
                false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_APPLE_VENDOR, USAGE_ACCEL) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top,
                platform,
                "accel",
                "Accelerometer",
                USAGE_PAGE_APPLE_VENDOR,
                USAGE_ACCEL,
                false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_APPLE_VENDOR, USAGE_GYRO) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top,
                platform,
                "gyro",
                "Gyro",
                USAGE_PAGE_APPLE_VENDOR,
                USAGE_GYRO,
                false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_APPLE_VENDOR, 0x0A) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top,
                platform,
                "compass",
                "Compass",
                USAGE_PAGE_APPLE_VENDOR,
                0x0A,
                false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_APPLE_VENDOR_MOTION, USAGE_DEVICE_MOTION) {
            top += 1;
            let idx = reg.nodes.len();
            let mut dm = make_hid_event_service_node(
                top,
                platform,
                "devicemotion",
                "Device Motion",
                USAGE_PAGE_APPLE_VENDOR_MOTION,
                USAGE_DEVICE_MOTION,
                false,
            );
            if let OsValue::Dict(ref mut entries) = dm.props {
                entries.push((
                    "IOCFPlugInTypes".to_string(),
                    OsValue::dict(vec![(
                        "0B842ADD-C395-4352-95F6-6585EB515623",
                        OsValue::str("IOHIDFamily.kext/PlugIns/IOHIDLib.plugin"),
                    )]),
                ));
            }
            reg.nodes.push(dm);
            reg.nodes[platform].children.push(idx);
        }
    }
}

fn add_network_stack(reg: &mut SimRegistry) {
    let have_stack = reg.nodes.iter().any(|n| n.cls == "IONetworkStack");
    let have_iface = reg
        .nodes
        .iter()
        .any(|n| node_conforms(n, "IONetworkInterface"));
    let resources = reg.nodes.iter().position(|n| n.cls == "IOResources");
    let platform = reg.nodes.iter().position(|n| n.cls == "AppleARMPE");
    let mut top = max_entry_id(reg);

    if !have_stack {
        if let Some(res_idx) = resources {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(RegNode {
                name: "IONetworkStack".to_string(),
                cls: "IONetworkStack".to_string(),
                chain: vec![
                    "IONetworkStack".to_string(),
                    "IOService".to_string(),
                    "IORegistryEntry".to_string(),
                    "OSObject".to_string(),
                ],
                id: top,
                planes: PLANE_IO_SERVICE,
                props: OsValue::dict(vec![
                    ("IOClass", OsValue::str("IONetworkStack")),
                    ("IOProviderClass", OsValue::str("IOResources")),
                    ("IOMatchCategory", OsValue::str("IONetworkStack")),
                    ("IOUserClientClass", OsValue::str("IONetworkStackUserClient")),
                ]),
                parent: Some(res_idx),
                children: Vec::new(),
            });
            reg.nodes[res_idx].children.push(idx);
        }
    }

    if !have_iface {
        if let Some(plat_idx) = platform {
            const EN0_MAC: [u8; 6] = [0x02, 0xd2, 0x7a, 0x00, 0x00, 0x01];
            if super::wifi::control::is_enabled() {
                if entry_from_path(reg, "IODeviceTree:/wlan").is_none() {
                    if let Some(dt_root) = reg
                        .nodes
                        .iter()
                        .position(|n| (n.planes & PLANE_IO_DEVICE_TREE) != 0 && n.parent.is_none())
                    {
                        top += 1;
                        let dt_idx = reg.nodes.len();
                        reg.nodes.push(RegNode {
                            name: "wlan".to_string(),
                            cls: "IOPlatformDevice".to_string(),
                            chain: vec![
                                "IOPlatformDevice".to_string(),
                                "IOService".to_string(),
                                "IORegistryEntry".to_string(),
                                "OSObject".to_string(),
                            ],
                            id: top,
                            planes: PLANE_IO_DEVICE_TREE,
                            props: OsValue::dict(vec![
                                ("name", OsValue::data(b"wlan\0".to_vec())),
                                ("compatible", OsValue::data(b"wlan\0".to_vec())),
                                ("device_type", OsValue::data(b"network\0".to_vec())),
                                ("mac-address-wifi0", OsValue::data(EN0_MAC.to_vec())),
                            ]),
                            parent: Some(dt_root),
                            children: Vec::new(),
                        });
                        reg.nodes[dt_root].children.push(dt_idx);
                    }
                }
                top += 1;
                let bus_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "wlan".to_string(),
                    cls: "AppleARMIODevice".to_string(),
                    chain: vec![
                        "AppleARMIODevice".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("name", OsValue::str("wlan")),
                        ("IOClass", OsValue::str("AppleARMIODevice")),
                    ]),
                    parent: Some(plat_idx),
                    children: Vec::new(),
                });
                reg.nodes[plat_idx].children.push(bus_idx);

                top += 1;
                let ctl_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "HarmoniosWLANController".to_string(),
                    cls: "IO80211Controller".to_string(),
                    chain: vec![
                        "IO80211Controller".to_string(),
                        "IOEthernetController".to_string(),
                        "IONetworkController".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("IOClass", OsValue::str("IO80211Controller")),
                        ("IOProviderClass", OsValue::str("AppleARMIODevice")),
                        ("IOMACAddress", OsValue::data(EN0_MAC.to_vec())),
                        ("IOBuiltin", OsValue::Bool(true)),
                        ("WiFiHardwareHealthy", OsValue::Bool(true)),
                    ]),
                    parent: Some(bus_idx),
                    children: Vec::new(),
                });
                reg.nodes[bus_idx].children.push(ctl_idx);

                top += 1;
                let if_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "en0".to_string(),
                    cls: "IO80211Interface".to_string(),
                    chain: vec![
                        "IO80211Interface".to_string(),
                        "IOEthernetInterface".to_string(),
                        "IONetworkInterface".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("IOClass", OsValue::str("IO80211Interface")),
                        ("IOProviderClass", OsValue::str("IO80211Controller")),
                        ("IOInterfaceName", OsValue::str("en0")),
                        ("BSD Name", OsValue::str("en0")),
                        ("IOInterfaceNamePrefix", OsValue::str("en")),
                        ("IOInterfaceUnit", OsValue::num32(0)),
                        ("IOInterfaceType", OsValue::num32(6)),
                        ("IOBuiltin", OsValue::Bool(true)),
                        ("IOPrimaryInterface", OsValue::Bool(true)),
                        ("IO80211InterfaceRole", OsValue::str("Infrastructure")),
                        ("IOMACAddress", OsValue::data(EN0_MAC.to_vec())),
                        ("WiFiHardwareHealthy", OsValue::Bool(true)),
                    ]),
                    parent: Some(ctl_idx),
                    children: Vec::new(),
                });
                reg.nodes[ctl_idx].children.push(if_idx);
            } else {
                top += 1;
                let bus_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "harmonios-net".to_string(),
                    cls: "IOService".to_string(),
                    chain: vec![
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![("name", OsValue::str("ethernet"))]),
                    parent: Some(plat_idx),
                    children: Vec::new(),
                });
                reg.nodes[plat_idx].children.push(bus_idx);

                top += 1;
                let ctl_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "IOEthernetController".to_string(),
                    cls: "IOEthernetController".to_string(),
                    chain: vec![
                        "IOEthernetController".to_string(),
                        "IONetworkController".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("IOClass", OsValue::str("IOEthernetController")),
                        ("IOProviderClass", OsValue::str("IOService")),
                        ("IOMACAddress", OsValue::data(EN0_MAC.to_vec())),
                        ("IOBuiltin", OsValue::Bool(true)),
                    ]),
                    parent: Some(bus_idx),
                    children: Vec::new(),
                });
                reg.nodes[bus_idx].children.push(ctl_idx);

                top += 1;
                let if_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "en0".to_string(),
                    cls: "IOEthernetInterface".to_string(),
                    chain: vec![
                        "IOEthernetInterface".to_string(),
                        "IONetworkInterface".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("IOClass", OsValue::str("IOEthernetInterface")),
                        ("IOProviderClass", OsValue::str("IOEthernetController")),
                        ("BSD Name", OsValue::str("en0")),
                        ("IOInterfaceNamePrefix", OsValue::str("en")),
                        ("IOInterfaceUnit", OsValue::num32(0)),
                        ("IOInterfaceType", OsValue::num32(6)),
                        ("IOBuiltin", OsValue::Bool(true)),
                        ("IOPrimaryInterface", OsValue::Bool(true)),
                        ("IOMACAddress", OsValue::data(EN0_MAC.to_vec())),
                    ]),
                    parent: Some(ctl_idx),
                    children: Vec::new(),
                });
                reg.nodes[ctl_idx].children.push(if_idx);
            }
        }
    }
}

fn add_backlight_service(reg: &mut SimRegistry) {
    // watchOS uses OLED + BacklightServices directly
    // rather than an LCD `AppleARMBacklight` service node.
    if super::sysctl::is_watchos() {
        return;
    }
    if reg.nodes.iter().any(|n| n.cls == "AppleARMBacklight") {
        return;
    }
    let backlight_idx = reg.nodes.iter().position(|n| n.name == "backlight");
    let Some(parent_idx) = backlight_idx.or_else(|| reg.nodes.iter().position(|n| n.cls == "AppleARMPE")) else {
        return;
    };
    let fixed_prop = |name: &str| -> Option<u64> {
        let idx = backlight_idx?;
        match reg.nodes[idx].props.get(name)? {
            OsValue::Data(d) if d.len() == 4 => {
                Some(u64::from(u32::from_le_bytes(d[..4].try_into().ok()?)))
            }
            _ => None,
        }
    };
    let most = fixed_prop("LmaxProduct").unwrap_or(800u64 << 16);
    let mid = fixed_prop("LmidProduct").unwrap_or(400u64 << 16);
    let least = fixed_prop("LminProduct").unwrap_or(2u64 << 16);
    let max_cur = fixed_prop("calibratedMaxCurrent").unwrap_or(25u64 << 16);
    let mid_cur = fixed_prop("calibratedMidCurrent").unwrap_or(12u64 << 16);
    let milli = |f: u64| -> u64 { f.saturating_mul(1000) >> 16 };
    let level = |min: u64, max: u64, val: u64| -> OsValue {
        OsValue::dict(vec![
            ("min", OsValue::num64(min)),
            ("max", OsValue::num64(max)),
            ("value", OsValue::num64(val)),
        ])
    };
    let id = max_entry_id(reg) + 1;
    let idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "AppleARMBacklight".to_string(),
        cls: "AppleARMBacklight".to_string(),
        chain: vec![
            "AppleARMBacklight".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("AppleARMBacklight")),
            ("IOProviderClass", OsValue::str("AppleARMIODevice")),
            ("backlight-control", OsValue::Bool(true)),
            (
                "IODisplayParameters",
                OsValue::dict(vec![
                    ("brightness", level(0, 0x10000, 0x8000)),
                    (
                        "BrightnessMilliNits",
                        level(milli(least), milli(most), milli(mid)),
                    ),
                    (
                        "BrightnessMicroAmps",
                        level(0, milli(max_cur), milli(mid_cur)),
                    ),
                ]),
            ),
            (
                "backlight-calibration-parameters",
                OsValue::dict(vec![
                    ("lMaxProduct", OsValue::num64(most)),
                    ("lMidProduct", OsValue::num64(mid)),
                    ("lMinProduct", OsValue::num64(least)),
                    ("lMaxPanel", OsValue::num64(most)),
                    ("lMidPanel", OsValue::num64(mid)),
                    ("lMinPanel", OsValue::num64(least)),
                    ("milliAmps2NitsScaleFactor", OsValue::num64(1 << 16)),
                    (
                        "NitsToUserBrightnessTable",
                        OsValue::Array(vec![
                            OsValue::num64(least),
                            OsValue::num64(mid),
                            OsValue::num64(most),
                        ]),
                    ),
                ]),
            ),
            (
                "backlight-marketing-table",
                OsValue::data(
                    [least as u32, mid as u32, most as u32]
                        .into_iter()
                        .flat_map(u32::to_le_bytes)
                        .collect::<Vec<u8>>(),
                ),
            ),
        ]),
        parent: Some(parent_idx),
        children: Vec::new(),
    });
    reg.nodes[parent_idx].children.push(idx);
    sync_backlight_properties(reg, display_brightness());
}

fn sync_backlight_properties(reg: &mut SimRegistry, norm: f32) {
    let clamped = norm.clamp(0.0, 1.0);
    let fixed = (clamped * 65536.0).round() as u64;
    let milli_nits = (2_000.0 + clamped * 798_000.0).round() as u64;
    let micro_amps = (clamped * 25_000.0).round() as u64;
    let level = |min: u64, max: u64, val: u64| -> OsValue {
        OsValue::dict(vec![
            ("min", OsValue::num64(min)),
            ("max", OsValue::num64(max)),
            ("value", OsValue::num64(val)),
        ])
    };
    for node in &mut reg.nodes {
        if node.cls == "AppleARMBacklight" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(
                    props,
                    "IODisplayParameters",
                    OsValue::dict(vec![
                        ("brightness", level(0, 0x10000, fixed)),
                        ("BrightnessMilliNits", level(2_000, 800_000, milli_nits)),
                        ("BrightnessMicroAmps", level(0, 25_000, micro_amps)),
                    ]),
                );
                dict_set(props, "DisplayBrightness", OsValue::num64(fixed));
            }
        } else if node.cls == "IOMobileFramebufferShim" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(props, "DisplayBrightness", OsValue::num64(fixed));
            }
        }
    }
}

fn add_audio_services(reg: &mut SimRegistry) {
    let Some(parent_idx) = reg.nodes.iter().position(|n| n.cls == "AppleARMPE") else {
        return;
    };
    if !reg.nodes.iter().any(|n| n.cls == "IOAudioEngine") {
        let id = max_entry_id(reg) + 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "speaker".to_string(),
            cls: "IOAudioEngine".to_string(),
            chain: vec![
                "IOAudioEngine".to_string(),
                "IOAudio2Device".to_string(),
                "AppleHDA".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("IOAudioEngine")),
                ("IOProviderClass", OsValue::str("AppleARMIODevice")),
                ("IOAudioEngineDescription", OsValue::str("Harmonios Speaker")),
                ("IOAudio2DeviceUID", OsValue::str("Speaker")),
                ("IOAudioEngineState", OsValue::num32(1)),
                ("IOAudioEngineSampleRate", OsValue::num32(48_000)),
                ("IOAudioEngineNumSampleFramesPerBuffer", OsValue::num32(480)),
                ("IOAudioEngineOutputChannelLayout", OsValue::num32(2)),
                ("IOAudioDeviceTransportType", OsValue::num32(0x626c_746e)), // 'bltn'
            ]),
            parent: Some(parent_idx),
            children: Vec::new(),
        });
        reg.nodes[parent_idx].children.push(idx);
    }

    if !reg.nodes.iter().any(|n| n.cls == "IOAudioEngineInput") {
        let id = max_entry_id(reg) + 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "microphone".to_string(),
            cls: "IOAudioEngineInput".to_string(),
            chain: vec![
                "IOAudioEngineInput".to_string(),
                "IOAudioEngine".to_string(),
                "IOAudio2Device".to_string(),
                "AppleHDA".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("IOAudioEngineInput")),
                ("IOProviderClass", OsValue::str("AppleARMIODevice")),
                ("IOAudioEngineDescription", OsValue::str("Harmonios Microphone")),
                ("IOAudio2DeviceUID", OsValue::str("BuiltInMicrophone")),
                ("IOAudioEngineState", OsValue::num32(1)),
                ("IOAudioEngineSampleRate", OsValue::num32(48_000)),
                ("IOAudioEngineNumSampleFramesPerBuffer", OsValue::num32(480)),
                ("IOAudioEngineInputChannelLayout", OsValue::num32(1)),
                ("IOAudioDeviceTransportType", OsValue::num32(0x626c_746e)), // 'bltn'
            ]),
            parent: Some(parent_idx),
            children: Vec::new(),
        });
        reg.nodes[parent_idx].children.push(idx);
    }
}

fn parse_bt_firmware_filename(name: &str) -> Option<(u32, String, String, String)> {
    let stem = name.strip_suffix(".bin")?;
    let rest = stem.strip_prefix("BCM")?;
    if rest.len() < 6 || !rest[..4].bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let chip = u32::from_str_radix(&rest[..4], 16).ok()?;
    let after_chip = &rest[4..];
    let step_end = after_chip.find('_')?;
    let step = &after_chip[..step_end];
    if step.is_empty() {
        return None;
    }
    let parts: Vec<&str> = stem.split('_').collect();
    let pcie_idx = parts.iter().position(|&p| p.eq_ignore_ascii_case("PCIE"))?;
    let project = *parts.get(pcie_idx + 1)?;
    if project.is_empty() {
        return None;
    }
    let vendor = parts
        .iter()
        .skip(pcie_idx + 2)
        .find(|p| matches!(p.to_ascii_uppercase().as_str(), "USI" | "MUR" | "AMK" | "WCN"))
        .copied()
        .unwrap_or("USI");
    Some((chip, step.to_string(), project.to_string(), vendor.to_string()))
}

fn detect_bt_hw_identifiers(ios_root: Option<&Path>) -> (u32, String, String, String) {
    if let Some(root) = ios_root {
        let fw_dir = root.join("usr/share/firmware/bluetooth");
        if let Ok(entries) = std::fs::read_dir(&fw_dir) {
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            names.sort();
            for name in names {
                if let Some(parsed) = parse_bt_firmware_filename(&name) {
                    return parsed;
                }
            }
        }
    }
    (0x4387, "C2".to_string(), "Oakley".to_string(), "USI".to_string())
}

fn ensure_credential_manager(reg: &mut SimRegistry) {
    if reg.nodes.iter().any(|n| n.cls == "AppleCredentialManager") {
        return;
    }
    let parent_idx = reg
        .nodes
        .iter()
        .position(|n| n.name == "IOService" || n.parent.is_none())
        .unwrap_or(0);
    let acm_id = max_entry_id(reg) + 1;
    let acm_idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "AppleCredentialManager".to_string(),
        cls: "AppleCredentialManager".to_string(),
        chain: vec![
            "AppleCredentialManager".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: acm_id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![("IOClass", OsValue::str("AppleCredentialManager"))]),
        parent: Some(parent_idx),
        children: Vec::new(),
    });
    reg.nodes[parent_idx].children.push(acm_idx);
}

fn add_bluetooth_service(reg: &mut SimRegistry) {
    // Ensure IODeviceTree:/chosen (and any existing bluetooth nodes) carry a non-zero
    // mac-address-bluetooth0 so bluetoothd does not abort with "Not a valid MAC address (all 00s)".
    for node in &mut reg.nodes {
        if node.name == "chosen" || node.name.contains("bluetooth") || node.name == "bt" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(
                    props,
                    "mac-address-bluetooth0",
                    OsValue::Data(BT_LOCAL_MAC_ADDR.to_vec()),
                );
                if node.name.contains("bluetooth") || node.name == "bt" {
                    dict_set(
                        props,
                        "local-mac-address",
                        OsValue::Data(BT_LOCAL_MAC_ADDR.to_vec()),
                    );
                    dict_set(
                        props,
                        "transport-encoding",
                        OsValue::Data(7u32.to_le_bytes().to_vec()),
                    );
                }
            }
        }
    }

    // Publish the three services bluetoothd matches for VIRT transport.
    let root_idx = reg.nodes.iter().position(|n| n.parent.is_none()).unwrap_or(0);
    if !reg.nodes.iter().any(|n| n.cls == "AppleOLYHAL") {
        let (chip, step, project, vendor) = detect_bt_hw_identifiers(reg.ios_root.as_deref());
        let oid = max_entry_id(reg) + 1;
        let oidx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "AppleOLYHAL".to_string(),
            cls: "AppleOLYHAL".to_string(),
            chain: vec![
                "AppleOLYHAL".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: oid,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("AppleOLYHAL")),
                (
                    "HWIdentifiers",
                    OsValue::dict(vec![
                        ("C", OsValue::num32(chip)),
                        ("s", OsValue::str(&step)),
                        ("P", OsValue::str(&project)),
                        ("V", OsValue::str(&vendor)),
                    ]),
                ),
            ]),
            parent: Some(root_idx),
            children: Vec::new(),
        });
        reg.nodes[root_idx].children.push(oidx);
    }
    if !reg.nodes.iter().any(|n| n.cls == "AppleBluetoothModule") {
        let mid = max_entry_id(reg) + 1;
        let midx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "AppleBluetoothModule".to_string(),
            cls: "AppleBluetoothModule".to_string(),
            chain: vec![
                "AppleBluetoothModule".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: mid,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("AppleBluetoothModule")),
            ]),
            parent: Some(root_idx),
            children: Vec::new(),
        });
        reg.nodes[root_idx].children.push(midx);
    }
    if !reg.nodes.iter().any(|n| n.cls == "AppleConvergedIPCOLYBTControl") {
        let cid = max_entry_id(reg) + 1;
        let cidx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "AppleConvergedIPCOLYBTControl".to_string(),
            cls: "AppleConvergedIPCOLYBTControl".to_string(),
            chain: vec![
                "AppleConvergedIPCOLYBTControl".to_string(),
                "AppleConvergedIPCControl".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: cid,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("AppleConvergedIPCOLYBTControl")),
                ("IOProviderClass", OsValue::str("AppleOLYHAL")),
            ]),
            parent: Some(root_idx),
            children: Vec::new(),
        });
        reg.nodes[root_idx].children.push(cidx);
    }

    if reg.nodes.iter().any(|n| n.cls == "IOBluetoothHCIController") {
        return;
    }
    let parent_idx = reg
        .nodes
        .iter()
        .position(|n| n.name == "bluetooth" || n.name == "bt")
        .or_else(|| reg.nodes.iter().position(|n| n.cls == "AppleARMPE"));
    let Some(parent_idx) = parent_idx else {
        return;
    };
    let powered = bluetooth_powered_on();
    let id = max_entry_id(reg) + 1;
    let idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "IOBluetoothHCIController".to_string(),
        cls: "IOBluetoothHCIController".to_string(),
        chain: vec![
            "IOBluetoothHCIController".to_string(),
            "AppleBluetoothModule".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("IOBluetoothHCIController")),
            ("IOProviderClass", OsValue::str("AppleARMIODevice")),
            ("Transport", OsValue::str("UART")),
            ("BluetoothTransportType", OsValue::num32(4)),
            ("BluetoothPowerState", OsValue::num32(u32::from(powered))),
            ("HCIControllerPowerState", OsValue::num32(u32::from(powered))),
            ("BluetoothAddress", OsValue::Data(BT_LOCAL_MAC_ADDR.to_vec())),
            ("local-mac-address", OsValue::Data(BT_LOCAL_MAC_ADDR.to_vec())),
        ]),
        parent: Some(parent_idx),
        children: Vec::new(),
    });
    reg.nodes[parent_idx].children.push(idx);
}

fn sync_bluetooth_properties(reg: &mut SimRegistry, powered_on: bool) {
    for node in &mut reg.nodes {
        if node.cls == "IOBluetoothHCIController" || node.cls == "AppleBluetoothModule" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(props, "BluetoothPowerState", OsValue::num32(u32::from(powered_on)));
                dict_set(
                    props,
                    "HCIControllerPowerState",
                    OsValue::num32(u32::from(powered_on)),
                );
            }
        }
    }
}

fn extract_brightness_from_os_value(val: &OsValue) -> Option<f32> {
    let norm_from_u64 = |raw: u64, key: &str| -> f32 {
        if key.eq_ignore_ascii_case("BrightnessMilliNits") {
            ((raw as f32 - 2_000.0) / 798_000.0).clamp(0.0, 1.0)
        } else if raw <= 100 && key.to_ascii_lowercase().contains("percent") {
            (raw as f32 / 100.0).clamp(0.0, 1.0)
        } else if raw <= 0x10000 {
            (raw as f32 / 65536.0).clamp(0.0, 1.0)
        } else {
            // Possibly IEEE-754 f32 bit pattern passed as u32/u64.
            let as_f32 = f32::from_bits(raw as u32);
            if as_f32.is_finite() && (0.0..=1.0).contains(&as_f32) {
                as_f32
            } else {
                1.0
            }
        }
    };
    let read_entry = |key: &str, v: &OsValue| -> Option<f32> {
        match v {
            OsValue::Number { raw, .. } => Some(norm_from_u64(*raw, key)),
            OsValue::Data(bytes) if bytes.len() == 4 => {
                let f = f32::from_le_bytes(bytes[..4].try_into().ok()?);
                if f.is_finite() && (0.0..=1.0).contains(&f) {
                    Some(f)
                } else {
                    let u = u32::from_le_bytes(bytes[..4].try_into().ok()?);
                    Some(norm_from_u64(u64::from(u), key))
                }
            }
            OsValue::Dict(_) => {
                if let Some(inner) = v.get("value") {
                    match inner {
                        OsValue::Number { raw, .. } => Some(norm_from_u64(*raw, key)),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    for key in [
        "brightness",
        "DisplayBrightness",
        "DisplayBrightnessFactor",
        "backlight-brightness",
        "BrightnessMilliNits",
    ] {
        if let Some(v) = val.get(key) {
            if let Some(norm) = read_entry(key, v) {
                return Some(norm);
            }
        }
    }
    if let Some(params) = val.get("IODisplayParameters") {
        for key in ["brightness", "BrightnessMilliNits"] {
            if let Some(v) = params.get(key) {
                if let Some(norm) = read_entry(key, v) {
                    return Some(norm);
                }
            }
        }
    }
    None
}

fn add_smc(reg: &mut SimRegistry) {
    if reg.nodes.iter().any(|n| node_conforms(n, "AppleSMC")) {
        return;
    }
    let Some(parent) = reg.nodes.iter().position(|n| n.cls == "IOResources") else {
        return;
    };
    let id = max_entry_id(reg) + 1;
    let idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "AppleSMCKeysEndpoint".to_string(),
        cls: "AppleSMCKeysEndpoint".to_string(),
        chain: vec![
            "AppleSMCKeysEndpoint".to_string(),
            "AppleSMC".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("AppleSMCKeysEndpoint")),
            ("IOProviderClass", OsValue::str("IOResources")),
            ("IOUserClientClass", OsValue::str("AppleSMCClient")),
        ]),
        parent: Some(parent),
        children: Vec::new(),
    });
    reg.nodes[parent].children.push(idx);
}

fn add_haptics(reg: &mut SimRegistry) {
    if reg.nodes.iter().any(|n| n.cls == "AHSFirmwareReadyNotifier") {
        return;
    }
    let Some(parent) = reg
        .nodes
        .iter()
        .position(|n| n.name == "haptics-support-interface")
    else {
        return;
    };
    let id = max_entry_id(reg) + 1;
    let idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "AHSFirmwareReadyNotifier".to_string(),
        cls: "AHSFirmwareReadyNotifier".to_string(),
        chain: vec![
            "AHSFirmwareReadyNotifier".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![(
            "IOClass",
            OsValue::str("AHSFirmwareReadyNotifier"),
        )]),
        parent: Some(parent),
        children: Vec::new(),
    });
    reg.nodes[parent].children.push(idx);
}

fn overlay_live_battery(props: &OsValue) -> OsValue {
    let mut snap = props.clone();
    let pct = BATTERY_PERCENT.load(Ordering::Acquire).clamp(1, 100) as u64;
    let charging = BATTERY_CHARGING.load(Ordering::Acquire);
    let external = BATTERY_EXTERNAL.load(Ordering::Acquire) || charging;
    let full: u64 = 4325;
    let left: u64 = full * pct / 100;

    if let Some(d) = snap.as_dict_mut() {
        dict_set(d, "BatteryInstalled", OsValue::Bool(true));
        dict_set(d, "ExternalConnected", OsValue::Bool(external));
        dict_set(d, "AppleRawExternalConnected", OsValue::Bool(external));
        dict_set(d, "ExternalChargeCapable", OsValue::Bool(external));
        dict_set(d, "IsCharging", OsValue::Bool(charging));
        dict_set(d, "FullyCharged", OsValue::Bool(pct >= 100 && external));
        dict_set(d, "AtCriticalLevel", OsValue::Bool(pct <= 1));
        dict_set(d, "CurrentCapacity", OsValue::num64(pct));
        dict_set(d, "AppleRawCurrentCapacity", OsValue::num64(left));
        for (k, v) in d.iter_mut() {
            if k == "BatteryData" {
                if let Some(bd) = v.as_dict_mut() {
                    dict_set(bd, "AppleRawCurrentCapacity", OsValue::num64(left));
                    dict_set(bd, "StateOfCharge", OsValue::num64(pct));
                }
            }
        }
    }
    snap
}

// In the extended TV SwapEnd payload the layer IDs and event ports
// move together. The 64-bit event values stay in the fixed prefix.
fn tv_swap_delta(tv: Option<TvGuest>, len: usize) -> usize {
    if tv.is_some() && len >= 0xec { 0x40 } else { 0 }
}

fn homeview_label(bytes: &[u8]) -> Option<&str> {
    if bytes.len() != 36 || !bytes.iter().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) { *b == b'-' } else { b.is_ascii_hexdigit() }
    }) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

const USER_VOLUME_LABEL: &str = "private/var/db/.harmonios-user-volume";

fn set_homeview_label(reg: &mut SimRegistry, label: &str) {
    for node in &mut reg.nodes {
        if node.cls == "AppleAPFSVolume" && node.name == "Guest" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(props, "FullName", OsValue::str(label));
            }
        }
    }
}

// HomeView has one directory-backed user. Serialize creation with the registry
// lock and retain the name under this VM's writable Data directory.
fn create_homeview_volume(reg: &mut SimRegistry, request: &[u8]) -> Result<u32, i32> {
    if request.len() != 504 || !request.starts_with(b"apfsuuid") || request[92] != 0 {
        return Err(K_IO_RETURN_BAD_ARGUMENT);
    }
    let label = homeview_label(&request[56..92]).ok_or(K_IO_RETURN_BAD_ARGUMENT)?;
    let path = reg.ios_root.as_ref().ok_or(K_IO_RETURN_NOT_FOUND)?.join(USER_VOLUME_LABEL);
    match std::fs::read(&path) {
        Ok(old) if old == label.as_bytes() => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path.parent().unwrap()).map_err(|_| K_IO_RETURN_NO_SPACE)?;
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, label).and_then(|_| std::fs::rename(tmp, path))
                .map_err(|_| K_IO_RETURN_NO_SPACE)?;
        }
        _ => return Err(K_IO_RETURN_NO_SPACE),
    }
    set_homeview_label(reg, label);
    Ok(7)
}

fn node_props_snapshot(reg: &SimRegistry, idx: usize) -> OsValue {
    if reg.battery_node == Some(idx) {
        overlay_live_battery(&reg.nodes[idx].props)
    } else {
        reg.nodes[idx].props.clone()
    }
}

fn plane_bit(plane: &str) -> u64 {
    if plane == "IODeviceTree" {
        PLANE_IO_DEVICE_TREE
    } else {
        PLANE_IO_SERVICE
    }
}

fn children_in(reg: &SimRegistry, idx: usize, bit: u64) -> Vec<usize> {
    reg.nodes[idx]
        .children
        .iter()
        .copied()
        .filter(|&c| (reg.nodes[c].planes & bit) != 0)
        .collect()
}

fn name_matches(node: &RegNode, want: &str) -> bool {
    if node.name == want {
        return true;
    }
    if let Some((prefix, _)) = want.split_once('@') {
        if node.name == prefix {
            return true;
        }
    }
    if let Some(compat) = node.props.get("compatible").and_then(|v| v.as_bytes()) {
        for part in compat.split(|&b| b == 0) {
            if !part.is_empty() && part == want.as_bytes() {
                return true;
            }
        }
    }
    if let Some(nm) = node.props.get("name").and_then(|v| v.as_bytes()) {
        let mut trimmed = nm;
        while trimmed.last() == Some(&0) {
            trimmed = &trimmed[..trimmed.len() - 1];
        }
        if trimmed == want.as_bytes() {
            return true;
        }
    }
    false
}

fn entry_from_path(reg: &SimRegistry, path: &str) -> Option<usize> {
    let (plane, rest_raw) = match path.split_once(':') {
        Some((p, r)) => (p, r),
        None => ("IOService", path),
    };
    if plane == "IOPower" {
        let last = rest_raw.rsplit('/').next().unwrap_or(rest_raw);
        return reg
            .nodes
            .iter()
            .position(|n| (n.planes & PLANE_IO_SERVICE) != 0 && (n.name == last || n.cls == last));
    }
    let bit = plane_bit(plane);
    let mut cur = if bit == PLANE_IO_DEVICE_TREE {
        reg.dt_root?
    } else {
        0usize
    };
    if cur >= reg.nodes.len() {
        return None;
    }
    let rest_owned;
    let rest = if bit == PLANE_IO_DEVICE_TREE && !rest_raw.is_empty() && !rest_raw.starts_with('/') {
        // Resolve DeviceTree aliases when present (e.g. `IODeviceTree:chosen`).
        rest_owned = format!("/{rest_raw}");
        rest_owned.as_str()
    } else {
        rest_raw
    };
    for comp in rest.split('/') {
        if comp.is_empty() {
            continue;
        }
        let found = children_in(reg, cur, bit)
            .into_iter()
            .find(|&c| name_matches(&reg.nodes[c], comp) || reg.nodes[c].cls == comp)?;
        cur = found;
    }
    Some(cur)
}

fn path_of_entry(reg: &SimRegistry, idx: usize, plane: &str) -> String {
    let bit = plane_bit(plane);
    let stop = if bit == PLANE_IO_DEVICE_TREE {
        reg.dt_root
    } else {
        Some(0)
    };
    let mut comps = Vec::new();
    let mut cur = Some(idx);
    while let Some(c) = cur {
        if Some(c) == stop {
            break;
        }
        comps.push(reg.nodes[c].name.as_str());
        cur = reg.nodes[c].parent;
    }
    if comps.is_empty() {
        format!("{plane}:/")
    } else {
        comps.reverse();
        format!("{plane}:/{}", comps.join("/"))
    }
}

fn prop_dict_match(props: &OsValue, want: &OsValue) -> bool {
    let Some(entries) = want.as_dict() else {
        return false;
    };
    entries
        .iter()
        .all(|(k, v)| props.get(k).is_some_and(|have| have.os_equal(v)))
}

fn entry_matches(reg: &SimRegistry, idx: usize, m: &OsValue) -> bool {
    let node = &reg.nodes[idx];
    if let Some(v) = m.get("IOProviderClass").and_then(|x| x.as_str()) {
        if !node_conforms(node, v) {
            return false;
        }
    }
    if let Some(v) = m.get("IOClass").and_then(|x| x.as_str()) {
        if !node_conforms(node, v) {
            return false;
        }
    }
    if let Some(v) = m.get("IONameMatch") {
        let mut any = false;
        if let Some(s) = v.as_str() {
            any = name_matches(node, s);
        } else if let Some(arr) = v.as_array() {
            any = arr
                .iter()
                .any(|x| x.as_str().is_some_and(|s| name_matches(node, s)));
        }
        if !any {
            return false;
        }
    }
    let props = node_props_snapshot(reg, idx);
    if let Some(v) = m.get("IOPropertyMatch") {
        if v.as_dict().is_some() {
            if !prop_dict_match(&props, v) {
                return false;
            }
        } else if let Some(arr) = v.as_array() {
            if !arr.iter().any(|x| prop_dict_match(&props, x)) {
                return false;
            }
        }
    }
    if let Some(s) = m.get("IOPropertyExistsMatch").and_then(|x| x.as_str()) {
        if props.get(s).is_none() {
            return false;
        }
    }
    if let Some(s) = m.get("IOPathMatch").and_then(|x| x.as_str()) {
        if entry_from_path(reg, s) != Some(idx) {
            return false;
        }
    }
    if let Some(want_id) = m.get("IORegistryEntryID").and_then(|x| x.integer()) {
        if want_id != node.id {
            return false;
        }
    }
    if let Some(parent_m) = m.get("IOParentMatch") {
        let Some(p_idx) = node.parent else {
            return false;
        };
        if !entry_matches(reg, p_idx, parent_m) {
            return false;
        }
    }
    if let Some(res_key) = m.get("IOResourceMatch").and_then(|x| x.as_str()) {
        let Some(res_idx) = reg.nodes.iter().position(|n| n.cls == "IOResources") else {
            return false;
        };
        if reg.nodes[res_idx].props.get(res_key).is_none() {
            return false;
        }
    }

    const SPECIAL_KEYS: &[&str] = &[
        "IOProviderClass",
        "IOClass",
        "IONameMatch",
        "IOPropertyMatch",
        "IOPropertyExistsMatch",
        "IOPathMatch",
        "IORegistryEntryID",
        "IOParentMatch",
        "IOResourceMatch",
        "IOMatchCategory",
        "IOProbeScore",
        "IOKitDebug",
        "IOUserClientClass",
        "IOMatchedPersonality",
        "IONameMatched",
        "IOMatchedAtBoot",
        "IOServiceMatchDeferred",
    ];
    if let Some(entries) = m.as_dict() {
        for (k, v) in entries {
            if SPECIAL_KEYS.contains(&k.as_str()) {
                continue;
            }
            if k == "IOLocationMatch" {
                return false;
            }
            let prop_key = if k == "IOBSDName" {
                "BSD Name"
            } else {
                k.as_str()
            };
            if !props.get(prop_key).is_some_and(|have| have.os_equal(v)) {
                return false;
            }
        }
    }
    true
}

fn match_all(reg: &SimRegistry, m: &OsValue) -> Vec<usize> {
    (0..reg.nodes.len())
        .filter(|&i| entry_matches(reg, i, m))
        .collect()
}

/// Resolve `/dev/disk*` or `/dev/rdisk*` against `IOMedia` entries in `registry.bin`.
/// Returns `(is_raw, darwin_rdev, optional_disk_image_path)`.
pub fn resolve_disk_node(dev_name: &str) -> Option<(bool, u32, Option<PathBuf>)> {
    let (raw, base) = match dev_name.strip_prefix('r') {
        Some(rest) => (true, rest),
        None => (false, dev_name),
    };
    if !base.starts_with("disk") {
        return None;
    }
    ensure_registry_loaded();
    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
    for n in &reg.nodes {
        let Some(bsd) = n.props.get("BSD Name").and_then(|v| v.as_str()) else {
            continue;
        };
        if bsd != base {
            continue;
        }
        let Some(major) = n.props.get("BSD Major").and_then(|v| v.integer()) else {
            continue;
        };
        let Some(minor) = n.props.get("BSD Minor").and_then(|v| v.integer()) else {
            continue;
        };
        let rdev = ((major as u32) << 24) | (minor as u32);
        let img = reg.ios_root.as_ref().and_then(|root| {
            root.parent()
                .map(|parent| parent.join("disks").join(base))
        });
        return Some((raw, rdev, img));
    }
    None
}

fn alloc_handle_port(process: &Process, handle: IoHandle) -> u32 {
    let Some(port) = process.ports.construct_send() else {
        return 0;
    };
    process.mach_hub.unbind_deallocated_port(process.pid, port);
    // Keep one kernel send ref so subsequent calls or duplicate lookups remain valid,
    // while `MOVE_SEND` in the MIG reply hands the caller its own send right.
    let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
    map.insert((process.pid, port), handle);
    port
}

fn alloc_object_port(process: &Process, node: Option<usize>) -> u32 {
    match node {
        Some(idx) => alloc_handle_port(process, IoHandle::Object { node: idx }),
        None => 0,
    }
}

fn alloc_iterator_port(process: &Process, items: Vec<usize>) -> u32 {
    alloc_handle_port(process, IoHandle::Iterator { items, pos: 0 })
}

fn lookup_handle(process: &Process, port: u32) -> Option<IoHandle> {
    if port == 0 {
        return None;
    }
    {
        let map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = map.get(&(process.pid, port)) {
            return Some(h.clone());
        }
    }
    if port == process.io_main_port.load(Ordering::Acquire) {
        return Some(IoHandle::IoMain);
    }
    if port == process.io_registry_port.load(Ordering::Acquire) {
        return Some(IoHandle::Object { node: 0 });
    }
    if port == process.io_display_service_port.load(Ordering::Acquire) {
        ensure_registry_loaded();
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        let active_idx = usize::from(
            crate::darwin::sysctl::is_iphone_duo()
                && PANEL_WIDTH.load(Ordering::Acquire) > PANEL_HEIGHT.load(Ordering::Acquire),
        );
        let idx = reg
            .duo_panels
            .and_then(|ps| ps.into_iter().find(|p| p.index == active_idx).map(|p| p.node))
            .or_else(|| reg.nodes.iter().position(|n| n.cls == "IOMobileFramebufferShim"))
            .unwrap_or(0);
        return Some(IoHandle::Object { node: idx });
    }
    None
}

pub(crate) fn remove_port(pid: u32, port: u32) {
    if port == 0 {
        return;
    }
    let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(&(pid, port));
}

pub(crate) fn is_iokit_port(process: &Process, port: u32) -> bool {
    lookup_handle(process, port).is_some()
}

/// Fast-path `iokit_user_client_trap` (`-100`).
pub(crate) fn user_client_trap(
    process: &Process,
    connect_port: u32,
    index: u32,
    args: &[u64; 6],
) -> u64 {
    ensure_registry_loaded();
    let Some(IoHandle::Connect { node, .. }) = lookup_handle(process, connect_port) else {
        return K_IO_RETURN_BAD_ARGUMENT as u32 as u64;
    };
    let is_iosurface = {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        reg.nodes
            .get(node)
            .is_some_and(|n| n.cls == "IOSurfaceRoot" || node_conforms(n, "IOCoreSurfaceRoot"))
    };
    if is_iosurface {
        return crate::iosurface::table().trap(process, index, args);
    }
    K_IO_RETURN_UNSUPPORTED as u32 as u64
}

use super::hid::{
    self, HidDeviceMotionEvent, HidDigitizerElement, HidDigitizerEventData, HidEventHeader,
    HidKeyboardElement, HidKeyboardEventData,
    HidWirePacket,
};

// ---- HidEvent wire structures (`IOHIDEventCreateWithBytes`) live in `super::hid` ----

fn ensure_hid_service_locked<'a>(
    hid: &'a mut HidRuntime,
    reg: &SimRegistry,
    node: usize,
) -> &'a mut HidServiceBinding {
    if let Some(pos) = hid.services.iter().position(|s| s.node == node) {
        return &mut hid.services[pos];
    }
    let props = &reg.nodes[node].props;
    let usage_page = props
        .get("PrimaryUsagePage")
        .and_then(|v| v.integer())
        .unwrap_or(0) as u32;
    let usage = props
        .get("PrimaryUsage")
        .and_then(|v| v.integer())
        .unwrap_or(0) as u32;
    let node_id = reg.nodes[node].id;
    hid.services.push(HidServiceBinding {
        node,
        node_id,
        usage_page,
        usage,
        shared_fd: -1,
        host_queue: std::ptr::null_mut(),
        guest_mappings: HashMap::new(),
        owner_pid: 0,
        notify_port: 0,
        input_time_ns: 0,
        display_id: props.get("DisplayID").and_then(|v| v.integer()).unwrap_or(0) as u32,
    });
    hid.services.last_mut().unwrap()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn hid_log_maps_for_addr(addr: usize, queue_base: usize, fd: i32, len: usize) {
    let end = addr.saturating_add(len);
    let q_end = queue_base.saturating_add(HID_QUEUE_BYTES as usize);
    let mut matches = String::new();
    if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
        for line in maps.lines() {
            let Some((range, _)) = line.split_once(' ') else {
                continue;
            };
            let Some((s, e)) = range.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(stop)) = (usize::from_str_radix(s, 16), usize::from_str_radix(e, 16))
            else {
                continue;
            };
            let hits_dst = start < end && stop > addr;
            let hits_q = start < q_end && stop > queue_base;
            if hits_dst || hits_q {
                if !matches.is_empty() {
                    matches.push_str(" | ");
                }
                matches.push_str(line);
                if matches.len() > 700 {
                    break;
                }
            }
        }
    }
    eprintln!(
        "SimHidQueueFault: dst={:#x}..{:#x} len={} queue={:#x}..{:#x} fd={} maps=[{}]",
        addr, end, len, queue_base, q_end, fd, matches
    );
}

/// Write `data` to `dst` in `svc.host_queue`.
///
/// Uses `process_vm_writev` on Linux/HarmonyOS so an unexpected `SEGV_ACCERR`
/// on the shared queue page logs `/proc/self/maps` and drops the sample
/// instead of crashing the entire host process from `SensorAgentProxy`.
#[inline]
unsafe fn hid_queue_write_bytes(
    dst: *mut u8,
    src: &[u8],
    queue_base: *mut u32,
    fd: i32,
) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        #[repr(C)]
        struct IoVec {
            iov_base: *mut c_void,
            iov_len: usize,
        }
        extern "C" {
            fn getpid() -> i32;
            fn process_vm_writev(
                pid: i32,
                local_iov: *const IoVec,
                liovcnt: usize,
                remote_iov: *const IoVec,
                riovcnt: usize,
                flags: usize,
            ) -> isize;
        }
        let local = IoVec {
            iov_base: src.as_ptr() as *mut c_void,
            iov_len: src.len(),
        };
        let remote = IoVec {
            iov_base: dst as *mut c_void,
            iov_len: src.len(),
        };
        let written = process_vm_writev(getpid(), &local, 1, &remote, 1, 0);
        if written == src.len() as isize {
            return true;
        }
        let err = if written < 0 {
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        } else {
            0
        };
        // EFAULT (14): page is unmapped or non-writable; log and drop instead of crashing.
        if err == 14 || (written >= 0 && written != src.len() as isize) {
            static FAULT_LOGS: AtomicU32 = AtomicU32::new(0);
            if FAULT_LOGS.fetch_add(1, Ordering::Relaxed) < 8 {
                hid_log_maps_for_addr(dst as usize, queue_base as usize, fd, src.len());
            }
            return false;
        }
        // Fallback if process_vm_writev is blocked by seccomp/kernel (ENOSYS/EPERM).
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
        return true;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (queue_base, fd);
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
        true
    }
}

fn hid_enqueue_bytes(
    svc: &mut HidServiceBinding,
    data: &[u8],
    force_notify: bool,
) -> Option<(u32, u32, Vec<u8>)> {
    if svc.host_queue.is_null() || svc.notify_port == 0 || svc.owner_pid == 0 {
        return None;
    }
    let size = u32::try_from(data.len()).ok()?;
    let entry = size.checked_add(4)?;
    if entry == 0 || entry >= HID_QUEUE_SIZE {
        return None;
    }
    unsafe {
        let head_atom = &*(svc.host_queue.add(1) as *const AtomicU32);
        let tail_atom = &*(svc.host_queue.add(2) as *const AtomicU32);
        let head = head_atom.load(Ordering::Acquire);
        let tail = tail_atom.load(Ordering::Acquire);
        if head > HID_QUEUE_SIZE || tail > HID_QUEUE_SIZE {
            return None;
        }
        let entries_base = svc.host_queue.add(3) as *mut u8;
        let size_bytes = size.to_le_bytes();
        let q_base = svc.host_queue;
        let q_fd = svc.shared_fd;

        let new_tail = if tail >= head {
            if tail.checked_add(entry).is_some_and(|end| end <= HID_QUEUE_SIZE) {
                if !hid_queue_write_bytes(entries_base.add(tail as usize), &size_bytes, q_base, q_fd)
                    || !hid_queue_write_bytes(entries_base.add(tail as usize + 4), data, q_base, q_fd)
                {
                    return None;
                }
                tail + entry
            } else if head > entry {
                if !hid_queue_write_bytes(entries_base, &size_bytes, q_base, q_fd) {
                    return None;
                }
                if HID_QUEUE_SIZE - tail >= 4 {
                    if !hid_queue_write_bytes(entries_base.add(tail as usize), &size_bytes, q_base, q_fd) {
                        return None;
                    }
                }
                if !hid_queue_write_bytes(entries_base.add(4), data, q_base, q_fd) {
                    return None;
                }
                entry
            } else {
                return None;
            }
        } else if head - tail > entry {
            if !hid_queue_write_bytes(entries_base.add(tail as usize), &size_bytes, q_base, q_fd)
                || !hid_queue_write_bytes(entries_base.add(tail as usize + 4), data, q_base, q_fd)
            {
                return None;
            }
            tail + entry
        } else {
            return None;
        };

        tail_atom.store(new_tail, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        if force_notify || tail == head_atom.load(Ordering::SeqCst) {
            // Queue transitioned empty -> non-empty (or forced for Down/Up/Cancel so
            // an interactive touch can never be stranded by an ARM64 store/load race).
            let mut msg = vec![0u8; 24];
            msg[0..4].copy_from_slice(&0x1100u32.to_le_bytes()); // MOVE_SEND local
            msg[4..8].copy_from_slice(&24u32.to_le_bytes());
            msg[12..16].copy_from_slice(&svc.notify_port.to_le_bytes());
            return Some((svc.owner_pid, svc.notify_port, msg));
        }
    }
    None
}

/// Inject a multi-touch contact (`finger` 0..4, `phase` 0=Down, 1=Move, 2=Up, 3=Cancel,
/// `x`/`y` normalized `0.0..=1.0`, `time_ns` host monotonic ns or `0`).
pub fn inject_hid_touch(finger: u32, phase: u32, x: f32, y: f32, time_ns: u64) {
    if finger >= 5 || phase > 3 {
        return;
    }
    ensure_registry_loaded();
    let (pending_notify, orient_notify) = {
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let orient_notify = if phase == 0 && !FIRST_ORIENTATION_SENT.swap(true, Ordering::AcqRel) {
            if let Some(o_idx) = hid.services.iter().position(|s| {
                s.usage_page == USAGE_PAGE_SENSOR && s.usage == USAGE_DEVICE_ORIENTATION
            }) {
                let orient = CURRENT_ORIENTATION.load(Ordering::Acquire).clamp(1, 6);
                let o_node_id = hid.services[o_idx].node_id;
                let o_ts = mach_time_of(&mut hid.services[o_idx].input_time_ns, time_ns);
                let pkt = hid::orientation::build_host_packet(o_ts, o_node_id, orient);
                hid_enqueue_bytes(&mut hid.services[o_idx], pkt.as_wire_bytes(), true)
            } else {
                None
            }
        } else {
            None
        };
        let is_touch = |s: &HidServiceBinding| {
            s.usage_page == USAGE_PAGE_DIGITIZER && s.usage == USAGE_TOUCH_SCREEN
        };
        // iPhone Duo: disp0 (DisplayID = 1, mainTouchscreen) is always the active
        // primary display in both folded and unfolded postures.
        let active_display_id: u32 = 1;
        let routed = hid
            .services
            .iter()
            .position(|s| is_touch(s) && s.display_id == active_display_id)
            .or_else(|| hid.services.iter().position(|s| is_touch(s) && s.display_id == 0));
        let Some(svc_idx) = routed.or_else(|| hid.services.iter().position(|s| is_touch(s)))
        else {
            if let Some((owner_pid, notify_port, msg)) = orient_notify {
                drop(hid);
                let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
                    owner_pid,
                    notify_port,
                    msg,
                );
            }
            return;
        };
        let node_id = hid.services[svc_idx].node_id;

        let f_idx = finger as usize;
        // Synthesize lift/cancel if duplicate Down, or ignore orphan Move/Up.
        if phase == 0 && hid.fingers[f_idx].down {
            hid.fingers[f_idx].down = false;
        } else if phase != 0 && !hid.fingers[f_idx].down {
            return;
        }

        let cx = x.clamp(0.0, 1.0);
        let cy = y.clamp(0.0, 1.0);
        hid.fingers[f_idx].x = cx;
        hid.fingers[f_idx].y = cy;
        hid.fingers[f_idx].down = phase < 2;

        const K_RANGE: u32 = 1;
        const K_TOUCH: u32 = 2;
        const K_POSITION: u32 = 4;
        const K_CANCEL: u32 = 1 << 7;
        const K_FROM_EDGE_TIP: u32 = 1 << 11;
        const K_OPT_ABSOLUTE: u32 = 1;
        const K_OPT_RANGE: u32 = 1 << 16;
        const K_OPT_TOUCH: u32 = 1 << 17;
        const K_OPT_DISPLAY_INTEGRATED: u32 = 1 << 19;
        const K_DIGITIZER: u32 = 11;
        const K_HAND: u32 = 3;
        const K_FINGER: u32 = 2;

        let pw = PANEL_WIDTH.load(Ordering::Acquire).max(1) as f32;
        let ph = PANEL_HEIGHT.load(Ordering::Acquire).max(1) as f32;
        let ppi = PANEL_PPI.load(Ordering::Acquire).max(227) as f32;
        // Edge-tip rim threshold so top-right Control Center swipe (~50pt status bar)
        // and bottom-edge Home swipe reliably set `kIOHIDDigitizerEventFromEdgeTip`
        // even when starting slightly below HarmonyOS's own `SCBGestureTopBar`.
        let rim_x = ((2.5 / 25.4) * ppi / pw).max(0.035);
        let rim_y = ((2.5 / 25.4) * ppi / ph).max(0.06);
        if phase == 0 {
            hid.fingers[f_idx].from_edge =
                cx < rim_x || cx > 1.0 - rim_x || cy < rim_y || cy > 1.0 - rim_y;
        }
        let mut change = if phase == 1 {
            K_POSITION
        } else {
            K_RANGE | K_TOUCH
        };
        if phase == 3 {
            change |= K_CANCEL;
        }
        if hid.fingers[f_idx].from_edge {
            change |= K_FROM_EDGE_TIP;
        }
        let any_down = hid.fingers.iter().any(|g| g.down);
        let ts = mach_time_of(&mut hid.services[svc_idx].input_time_ns, time_ns);

        let mut elements = [HidDigitizerElement::default(); 6];
        let head_opts = K_OPT_ABSOLUTE | if any_down { K_OPT_RANGE | K_OPT_TOUCH } else { 0 };
        let head = HidEventHeader {
            timestamp: ts,
            sender: node_id,
            options: head_opts,
            attribute_length: 0,
            event_count: 0,
        };
        let mut hand = HidDigitizerEventData {
            size: std::mem::size_of::<HidDigitizerEventData>() as u32,
            event_type: K_DIGITIZER,
            options: head_opts | K_OPT_DISPLAY_INTEGRATED,
            x: cx as f64,
            y: cy as f64,
            transducer_type: K_HAND,
            event_mask: change & !K_FROM_EDGE_TIP,
            ..Default::default()
        };

        let mut count = 1usize;
        for k in 0..5usize {
            let g = hid.fingers[k];
            let changed = k == f_idx;
            if !g.down && !changed {
                continue;
            }
            let e_opts = K_OPT_ABSOLUTE | if g.down { K_OPT_RANGE | K_OPT_TOUCH } else { 0 };
            let e_mask = if changed { change } else { 0 };
            let finger_ev = HidDigitizerEventData {
                size: std::mem::size_of::<HidDigitizerEventData>() as u32,
                event_type: K_DIGITIZER,
                options: e_opts,
                depth: 1,
                x: g.x as f64,
                y: g.y as f64,
                transducer_index: (k + 1) as u32,
                transducer_type: K_FINGER,
                identity: (k + 2) as u32,
                event_mask: e_mask,
                orientation_type: 2,
                quality: 1.0,
                density: 1.0,
                irregularity: 1.0,
                major_radius: 5.0,
                minor_radius: 5.0,
                ..Default::default()
            };
            hand.child_event_mask |= e_mask;
            elements[count].h = HidEventHeader {
                options: e_opts,
                ..head
            };
            elements[count].e = finger_ev;
            count += 1;
        }
        elements[0].h = head;
        elements[0].e = hand;
        for elem in elements.iter_mut().take(count) {
            elem.h.event_count = count as u32;
        }

        let byte_len = count * std::mem::size_of::<HidDigitizerElement>();
        let raw_bytes =
            unsafe { std::slice::from_raw_parts(elements.as_ptr().cast::<u8>(), byte_len) };
        (
            hid_enqueue_bytes(&mut hid.services[svc_idx], raw_bytes, true),
            orient_notify,
        )
    };
    if let Some((owner_pid, notify_port, msg)) = orient_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
    if let Some((owner_pid, notify_port, msg)) = pending_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
}

/// Inject a hardware button event (e.g. `usage_page=0x0C, usage=0x40` for Home,
/// `0x30` for Lock/Power, `0xE9`/`0xEA` for Volume Up/Down).
pub fn inject_hid_button(usage_page: u32, usage: u32, down: bool, time_ns: u64) {
    ensure_registry_loaded();
    let pending_notify = {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        if usage_page == USAGE_PAGE_TELEPHONY && usage == USAGE_RINGER {
            RINGER_ON.store(down, Ordering::Release);
        }
        let target_pair = if usage_page == 0x07 && super::sysctl::tv_guest() == Some(TvGuest::AppleTv) {
            (1, 6) // Generic Desktop / Keyboard
        } else if usage_page == USAGE_PAGE_TELEPHONY && usage == USAGE_RINGER {
            (USAGE_PAGE_TELEPHONY, USAGE_TELEPHONY_PHONE)
        } else {
            (USAGE_PAGE_CONSUMER, USAGE_CONSUMER_CONTROL)
        };
        let Some(svc_idx) = hid
            .services
            .iter()
            .position(|s| (s.usage_page, s.usage) == target_pair)
        else {
            return;
        };
        let node_id = reg
            .nodes
            .get(hid.services[svc_idx].node)
            .map(|n| n.id)
            .unwrap_or(0x1_0000_0109);
        let ts = mach_time_of(&mut hid.services[svc_idx].input_time_ns, time_ns);
        let elem = hid::keyboard::build_element(ts, node_id, usage_page, usage, down);
        hid_enqueue_bytes(&mut hid.services[svc_idx], elem.as_wire_bytes(), true)
    };
    if let Some((owner_pid, notify_port, msg)) = pending_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
}

// Neither the ArkUI slider nor a guest IOConnect callback should wait for
// Mach IPC. Coalesce bursts by reading the latest angle on the worker.
fn schedule_hinge_sample() {
    static TX: OnceLock<Option<std::sync::mpsc::SyncSender<()>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("hm-hinge".into())
            .spawn(move || {
                let mut previous: Option<(u64, f64)> = None;
                while rx.recv().is_ok() {
                    let angle = f64::from(DUO_HINGE_ANGLE_MILLIDEG.load(Ordering::Acquire)) / 1000.;
                    let pending = {
                        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
                        let Some(svc) = hid.services.iter_mut().find(|s| {
                            hid::hinge::USAGE.matches(s.usage_page, s.usage)
                        }) else { continue };
                        let ts = mach_time_of(&mut svc.input_time_ns, 0);
                        let now = svc.input_time_ns;
                        let speed = previous.map_or(0., |(t, a)| {
                            let dt = now.saturating_sub(t);
                            if (1_000_000..=250_000_000).contains(&dt) && angle > 0. && angle < 180. {
                                (angle - a) * 1e9 / dt as f64
                            } else { 0. }
                        });
                        previous = Some((now, angle));
                        let pkt = hid::hinge::sample(ts, svc.node_id, angle, speed);
                        hid_enqueue_bytes(svc, pkt.as_wire_bytes(), true)
                    };
                    if let Some((pid, port, msg)) = pending {
                        let _ = crate::mach_hub::MachHub::global()
                            .send_kernel_notification(pid, port, msg);
                    }
                }
            }).ok().map(|_| tx)
    });
    if let Some(tx) = tx {
        let _ = tx.try_send(());
    }
}

/// Inject a scroll wheel / Apple Watch Digital Crown event (`kIOHIDEventTypeScroll = 6`).
pub fn inject_hid_scroll(dx: f32, dy: f32, time_ns: u64) {
    if !(dx.is_finite() && dy.is_finite() && dx.abs() < 4096.0 && dy.abs() < 4096.0) {
        return;
    }
    ensure_registry_loaded();
    let pending_notify = {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let Some(svc_idx) = hid
            .services
            .iter()
            .position(|s| (s.usage_page, s.usage) == (USAGE_PAGE_CONSUMER, USAGE_CONSUMER_CONTROL))
        else {
            return;
        };
        let node_id = reg
            .nodes
            .get(hid.services[svc_idx].node)
            .map(|n| n.id)
            .unwrap_or(0x1_0000_0109);
        let ts = mach_time_of(&mut hid.services[svc_idx].input_time_ns, time_ns);
        let elem = hid::scroll::build_element(ts, node_id, dx, dy);
        hid_enqueue_bytes(&mut hid.services[svc_idx], elem.as_wire_bytes(), true)
    };
    if let Some((owner_pid, notify_port, msg)) = pending_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
}

/// Inject a device orientation event (`1`=portrait, `2`=portrait upside down,
/// `3`=landscape right, `4`=landscape left, `5`=face up, `6`=face down) into
/// the registered `orientation` HID event service (`USAGE_PAGE_SENSOR / 0x8A`).
fn panel_orientation(raw: u32, duo_inner: bool, previous: u32) -> u32 {
    let clamped = raw.clamp(1, 6);
    if duo_inner && matches!(clamped, 5 | 6) {
        // A flat host has no in-plane gravity vector; retain the last active
        // orientation (defaulting to Portrait=1, which is upright wide-fold
        // under DisplayExtendedProperties.DisplayRotation=270).
        return if matches!(previous, 1..=4) {
            previous
        } else {
            1
        };
    }
    clamped
}

pub fn inject_hid_orientation(orientation: u32, time_ns: u64) -> (i32, u32, u32, u32) {
    ensure_registry_loaded();
    let orient = panel_orientation(
        orientation,
        crate::darwin::sysctl::is_iphone_duo()
            && PANEL_WIDTH.load(Ordering::Acquire) > PANEL_HEIGHT.load(Ordering::Acquire),
        CURRENT_ORIENTATION.load(Ordering::Acquire),
    );
    CURRENT_ORIENTATION.store(orient, Ordering::Release);
    // Native `locationd` replacement: publish the device orientation to UIKit clients.
    let _ = crate::services::locationd::publish_device_orientation(orient);
    let (pending_notify, q_head, q_tail, q_pid) = {
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let Some(o_idx) = hid
            .services
            .iter()
            .position(|s| s.usage_page == USAGE_PAGE_SENSOR && s.usage == USAGE_DEVICE_ORIENTATION)
        else {
            return (0, 0, 0, 0);
        };
        let o_node = hid.services[o_idx].node_id;
        let o_ts = mach_time_of(&mut hid.services[o_idx].input_time_ns, time_ns);
        let pkt = hid::orientation::build_host_packet(o_ts, o_node, orient);
        let notify = hid_enqueue_bytes(&mut hid.services[o_idx], pkt.as_wire_bytes(), true);
        let svc = &hid.services[o_idx];
        let (qh, qt) = if !svc.host_queue.is_null() {
            unsafe {
                let h = (&*(svc.host_queue.add(1) as *const AtomicU32)).load(Ordering::Acquire);
                let t = (&*(svc.host_queue.add(2) as *const AtomicU32)).load(Ordering::Acquire);
                (h, t)
            }
        } else {
            (0, 0)
        };
        (notify, qh, qt, svc.owner_pid)
    };
    if let Some((owner_pid, notify_port, msg)) = pending_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
        (2, q_head, q_tail, q_pid)
    } else {
        (1, q_head, q_tail, q_pid)
    }
}

/// Update live accelerometer (g) & gyroscope (rad/s) motion sample from host sensors
/// and enqueue real `IOHIDMotionEventData` packets into `accel` / `gyro` / `devicemotion`
/// HID services (plus the shared latest `DeviceMotion` snapshot for FastPath clients).
pub fn inject_hid_motion(ax: f64, ay: f64, az: f64, gx: f64, gy: f64, gz: f64, time_ns: u64) {
    static MOTION_SEQ: AtomicU32 = AtomicU32::new(0);
    hid::device_motion::record_sample((ax, ay, az, gx, gy, gz, time_ns));
    ensure_registry_loaded();
    let seq = MOTION_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let attitude = hid::device_motion::quat_from_gravity(ax, ay, az);
    let sample_ns = if time_ns != 0 {
        time_ns
    } else {
        monotonic_now_ns()
    };
    let mut dm_ev_for_fast_path: Option<HidDeviceMotionEvent> = None;
    let notifications = {
        let mut hid_state = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(3);
        if let Some(a_idx) = hid_state
            .services
            .iter()
            .position(|s| hid::accelerometer::USAGE.matches(s.usage_page, s.usage))
        {
            let svc = &mut hid_state.services[a_idx];
            let ts = mach_time_of(&mut svc.input_time_ns, time_ns);
            let pkt = hid::accelerometer::build_element(ts, svc.node_id, seq, ax, ay, az);
            if let Some(n) = hid_enqueue_bytes(svc, pkt.as_wire_bytes(), false) {
                out.push(n);
            }
        }
        if let Some(g_idx) = hid_state
            .services
            .iter()
            .position(|s| hid::gyroscope::USAGE.matches(s.usage_page, s.usage))
        {
            let svc = &mut hid_state.services[g_idx];
            let ts = mach_time_of(&mut svc.input_time_ns, time_ns);
            let pkt = hid::gyroscope::build_element(ts, svc.node_id, seq, gx, gy, gz);
            if let Some(n) = hid_enqueue_bytes(svc, pkt.as_wire_bytes(), false) {
                out.push(n);
            }
        }
        if let Some(d_idx) = hid_state
            .services
            .iter()
            .position(|s| hid::device_motion::USAGE.matches(s.usage_page, s.usage))
        {
            let svc = &mut hid_state.services[d_idx];
            let ts = mach_time_of(&mut svc.input_time_ns, time_ns);
            let dm = hid::device_motion::build_event(ts, svc.node_id, attitude, gx, gy, gz);
            dm_ev_for_fast_path = Some(dm);
            if let Some(n) = hid_enqueue_bytes(svc, dm.as_wire_bytes(), false) {
                out.push(n);
            }
        }
        out
    };
    if let Some(dm) = dm_ev_for_fast_path {
        hid::device_motion::record_latest_event(sample_ns, dm);
    }
    for (owner_pid, notify_port, msg) in notifications {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
}

// ---- MIG Request & Reply Wire Helpers ----

#[inline]
fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

#[inline]
fn read_u64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

struct ParsedMigRequest<'a> {
    id: u32,
    remote: u32,
    local: u32,
    ports: [u32; 8],
    nports: usize,
    ool_addr: u64,
    ool_size: u32,
    has_ool: bool,
    data: &'a [u8],
}

impl<'a> ParsedMigRequest<'a> {
    fn parse(raw: &'a [u8]) -> Option<Self> {
        if raw.len() < 24 {
            return None;
        }
        let bits = read_u32(raw, 0)?;
        let remote = read_u32(raw, 8)?;
        let local = read_u32(raw, 12)?;
        let id = read_u32(raw, 20)?;
        let mut pos = 24usize;
        let mut ports = [0u32; 8];
        let mut nports = 0usize;
        let mut ool_addr = 0u64;
        let mut ool_size = 0u32;
        let mut has_ool = false;

        if (bits & 0x8000_0000) != 0 {
            let count = read_u32(raw, pos)? as usize;
            pos += 4;
            if count > 64 {
                return None;
            }
            for _ in 0..count {
                if pos + 12 > raw.len() {
                    return None;
                }
                let dtype = raw[pos + 11];
                if dtype == 0 {
                    // MACH_MSG_PORT_DESCRIPTOR (12 bytes)
                    if nports < ports.len() {
                        ports[nports] = read_u32(raw, pos)?;
                        nports += 1;
                    }
                    pos += 12;
                } else {
                    // OOL / OOL_PORTS / GUARDED_PORT (16 bytes)
                    if pos + 16 > raw.len() {
                        return None;
                    }
                    if dtype == 1 && !has_ool {
                        ool_addr = read_u64(raw, pos)?;
                        ool_size = read_u32(raw, pos + 12)?;
                        has_ool = true;
                    }
                    pos += 16;
                }
            }
        }
        let data = if raw.len() >= pos + 8 {
            &raw[pos + 8..]
        } else {
            &raw[raw.len()..]
        };
        Some(Self {
            id,
            remote,
            local,
            ports,
            nports,
            ool_addr,
            ool_size,
            has_ool,
            data,
        })
    }
}

struct InlineReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> InlineReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn u32(&mut self) -> Option<u32> {
        let v = read_u32(self.buf, self.pos)?;
        self.pos += 4;
        Some(v)
    }

    fn u64(&mut self) -> Option<u64> {
        let v = read_u64(self.buf, self.pos)?;
        self.pos += 8;
        Some(v)
    }

    fn cstr(&mut self) -> Option<String> {
        let _offset = self.u32()?;
        let n = self.u32()? as usize;
        let padded = (n.checked_add(3)?) & !3;
        let slice = self.buf.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos = self.pos.checked_add(padded)?;
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        Some(String::from_utf8_lossy(&slice[..end]).into_owned())
    }

    fn inband(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        let padded = (n.checked_add(3)?) & !3;
        let slice = self.buf.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos = self.pos.checked_add(padded)?;
        Some(slice.to_vec())
    }

    fn scalars(&mut self) -> Option<Vec<u64>> {
        let n = self.u32()? as usize;
        if n > 64 {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.u64()?);
        }
        Some(out)
    }

    fn interest(&mut self, wide: bool) -> Option<(String, [u64; 8])> {
        let offset = self.u32()?;
        let size = self.u32()? as usize;
        if offset != 0 || size == 0 {
            return None;
        }
        let padded = (size.checked_add(3)?) & !3;
        let slice = self.buf.get(self.pos..self.pos.checked_add(size)?)?;
        if slice.last() != Some(&0) {
            return None;
        }
        self.pos = self.pos.checked_add(padded)?;
        let kind = String::from_utf8_lossy(&slice[..size - 1]).into_owned();
        let count = self.u32()? as usize;
        if count > 8 {
            return None;
        }
        let mut refs = [0u64; 8];
        for slot in refs.iter_mut().take(count) {
            *slot = if wide {
                self.u64()?
            } else {
                self.u32()? as u64
            };
        }
        Some((kind, refs))
    }
}

struct ReplySpec {
    ret: i32,
    ports: Vec<u32>,
    port_disposition: u32,
    has_ool: bool,
    ool_bytes: Vec<u8>,
    payload: Vec<u8>,
}

impl Default for ReplySpec {
    fn default() -> Self {
        Self {
            ret: K_IO_RETURN_SUCCESS,
            ports: Vec::new(),
            port_disposition: 17, // MACH_MSG_TYPE_MOVE_SEND
            has_ool: false,
            ool_bytes: Vec::new(),
            payload: Vec::new(),
        }
    }
}

impl ReplySpec {
    fn push_u32(&mut self, v: u32) {
        self.payload.extend_from_slice(&v.to_le_bytes());
    }

    fn push_u64(&mut self, v: u64) {
        self.payload.extend_from_slice(&v.to_le_bytes());
    }

    fn pad4(&mut self) {
        while (self.payload.len() & 3) != 0 {
            self.payload.push(0);
        }
    }

    fn push_cstr(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let n = bytes.len() + 1;
        self.push_u32(0);
        self.push_u32(n as u32);
        self.payload.extend_from_slice(bytes);
        self.payload.push(0);
        self.pad4();
    }

    fn push_inband(&mut self, bytes: &[u8]) {
        self.push_u32(bytes.len() as u32);
        self.payload.extend_from_slice(bytes);
        self.pad4();
    }

    fn set_ool(&mut self, bytes: Vec<u8>) {
        self.has_ool = true;
        self.ool_bytes = bytes;
    }

    fn encode(self, process: &Process, id: u32, local_reply_port: u32, trailer_len: usize) -> Result<Vec<u8>, u32> {
        let complex = self.ret == 0 && (!self.ports.is_empty() || self.has_ool);
        let mut out = Vec::with_capacity(128 + self.payload.len() + trailer_len);
        let bits: u32 = (18u32 << 8) | if complex { 0x8000_0000 } else { 0 };
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // patched below
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&local_reply_port.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(id + 100).to_le_bytes());

        if !complex {
            out.extend_from_slice(&NDR);
            out.extend_from_slice(&(self.ret as u32).to_le_bytes());
            out.extend_from_slice(&self.payload);
        } else {
            let desc_count = self.ports.len() as u32 + u32::from(self.has_ool);
            out.extend_from_slice(&desc_count.to_le_bytes());
            for port_name in self.ports {
                out.extend_from_slice(&port_name.to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                let desc_bits = self.port_disposition << 16;
                out.extend_from_slice(&desc_bits.to_le_bytes());
            }
            if self.has_ool {
                let ool_len = self.ool_bytes.len() as u32;
                let mut guest_addr = 0u64;
                if ool_len > 0 {
                    let Some(vm_map) = process.vm_map else {
                        return Err(MachMsgReturn::RcvInvalidData.code());
                    };
                    let Some(write_cb) = process.copy_out else {
                        return Err(MachMsgReturn::RcvInvalidData.code());
                    };
                    let rounded = ((ool_len as u64) + 0x3fff) & !0x3fff;
                    let kr = unsafe {
                        vm_map(
                            process.host_context,
                            &mut guest_addr,
                            rounded,
                            ARM64_PAGE_MASK,
                            1, // VM_FLAGS_ANYWHERE
                            3, // PROT_READ | PROT_WRITE
                        )
                    };
                    if kr != KernReturn::Success.code() || guest_addr == 0 {
                        return Err(MachMsgReturn::RcvInvalidData.code());
                    }
                    if unsafe {
                        write_cb(
                            process.host_context,
                            guest_addr,
                            self.ool_bytes.as_ptr(),
                            self.ool_bytes.len(),
                        )
                    } != 0
                    {
                        if let Some(dealloc) = process.vm_deallocate {
                            unsafe {
                                let _ = dealloc(process.host_context, guest_addr, rounded);
                            }
                        }
                        return Err(MachMsgReturn::RcvInvalidData.code());
                    }
                }
                let mut d = [0u8; 16];
                d[0..8].copy_from_slice(&guest_addr.to_le_bytes());
                d[8] = 1; // deallocate = true (receiver owns VM copy)
                d[9] = 0; // physical/virtual copy
                d[11] = 1; // MACH_MSG_OOL_DESCRIPTOR
                d[12..16].copy_from_slice(&ool_len.to_le_bytes());
                out.extend_from_slice(&d);
            }
            if !self.payload.is_empty() {
                out.extend_from_slice(&NDR);
                out.extend_from_slice(&self.payload);
            }
        }

        let msg_size = out.len() as u32;
        out[4..8].copy_from_slice(&msg_size.to_le_bytes());

        // Append requested Mach receive trailer (`format 0`, kernel sender `{0, 1}`).
        let t_len = trailer_len.max(8);
        let base = out.len();
        out.resize(base + t_len, 0);
        out[base + 4..base + 8].copy_from_slice(&(t_len as u32).to_le_bytes());
        if t_len >= 20 {
            out[base + 16..base + 20].copy_from_slice(&1u32.to_le_bytes());
        }
        if t_len >= 60 && local_reply_port != 0 {
            if let Ok(ctx) = process.ports.get_context(local_reply_port) {
                out[base + 52..base + 60].copy_from_slice(&ctx.to_le_bytes());
            }
        }
        Ok(out)
    }
}

fn requested_trailer_len(options: u64) -> usize {
    match (options >> 24) & 0xff {
        0 => 8,
        1 => 12,
        2 => 20,
        3 => 52,
        4 => 60,
        5..=7 => 68,
        _ => 8,
    }
}

fn prop_raw_bytes(v: &OsValue) -> Option<Vec<u8>> {
    match v {
        OsValue::Data(b) => Some(b.clone()),
        OsValue::String(s) => {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            Some(b)
        }
        OsValue::Number { bits, raw } => {
            if *bits <= 32 {
                Some((*raw as u32).to_le_bytes().to_vec())
            } else {
                Some(raw.to_le_bytes().to_vec())
            }
        }
        OsValue::Bool(flag) => {
            if *flag {
                Some(b"Yes\0".to_vec())
            } else {
                Some(b"No\0".to_vec())
            }
        }
        _ => None,
    }
}

fn accepting_user_client(cls: &str) -> bool {
    matches!(
        cls,
        "AppleMobileFileIntegrity"
            | "IOKitDiagnostics"
            | "AppleSEPManager"
            | "AppleKeyStore"
            | "AppleCredentialManager"
            | "IOPMrootDomain"
            | "IOMobileFramebufferShim"
            | "IOHIDSystem"
            | "IONetworkStack"
            | "AppleARMBacklight"
            | "IOAudioEngine"
            | "IOAudioEngineInput"
            | "IOAudio2Device"
            | "AppleHDA"
            | "IOBluetoothHCIController"
            | "AppleBluetoothModule"
    )
}

fn handle_home_button_method(
    process: &Process,
    connect_port: u32,
    selector: u32,
    scalars: &[u64],
    inband: &[u8],
) -> i32 {
    const HOME_REPORT_DESC: [u8; 25] = [
        0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x40, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95,
        0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x01, 0xc0,
    ];
    match selector {
        0 => {
            let Ok(props) = parse_os_prop(inband) else {
                return K_IO_RETURN_BAD_ARGUMENT;
            };
            let Some(OsValue::Data(desc)) = props.get("ReportDescriptor") else {
                return K_IO_RETURN_UNSUPPORTED;
            };
            if desc.as_slice() != HOME_REPORT_DESC {
                return K_IO_RETURN_UNSUPPORTED;
            }
            let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(IoHandle::Connect { home_button, .. }) =
                map.get_mut(&(process.pid, connect_port))
            {
                *home_button = true;
            }
            0
        }
        1 => {
            let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(IoHandle::Connect { home_button, .. }) =
                map.get_mut(&(process.pid, connect_port))
            {
                *home_button = false;
            }
            0
        }
        2 => {
            let is_hb = {
                let map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                matches!(
                    map.get(&(process.pid, connect_port)),
                    Some(IoHandle::Connect {
                        home_button: true,
                        ..
                    })
                )
            };
            if !is_hb {
                return K_IO_RETURN_NO_DEVICE;
            }
            if inband.len() != 1 || scalars.len() != 1 {
                return K_IO_RETURN_BAD_ARGUMENT;
            }
            inject_hid_button(
                USAGE_PAGE_CONSUMER,
                0x40,
                (inband[0] & 1) != 0,
                scalars[0],
            );
            0
        }
        4 => {
            let is_hb = {
                let map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                matches!(
                    map.get(&(process.pid, connect_port)),
                    Some(IoHandle::Connect {
                        home_button: true,
                        ..
                    })
                )
            };
            if is_hb {
                0
            } else {
                K_IO_RETURN_NO_DEVICE
            }
        }
        _ => K_IO_RETURN_UNSUPPORTED,
    }
}

fn boost_thread_qos_interactive() {
    #[cfg(target_os = "linux")]
    {
        extern "C" {
            fn dlopen(filename: *const std::ffi::c_char, flags: std::ffi::c_int) -> *mut std::ffi::c_void;
            fn dlsym(handle: *mut std::ffi::c_void, symbol: *const std::ffi::c_char) -> *mut std::ffi::c_void;
        }
        thread_local! {
            static BOOSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        BOOSTED.with(|b| {
            if b.get() {
                return;
            }
            b.set(true);
            type SetQosFn = unsafe extern "C" fn(i32) -> i32;
            static QOS_FN: OnceLock<Option<SetQosFn>> = OnceLock::new();
            let func = *QOS_FN.get_or_init(|| unsafe {
                let lib = dlopen(
                    b"libqos.so\0".as_ptr() as *const std::ffi::c_char,
                    2, // RTLD_NOW | RTLD_LOCAL
                );
                if lib.is_null() {
                    return None;
                }
                let sym = dlsym(
                    lib,
                    b"OH_QoS_SetThreadQoS\0".as_ptr() as *const std::ffi::c_char,
                );
                if sym.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<*mut std::ffi::c_void, SetQosFn>(sym))
                }
            });
            if let Some(set_qos) = func {
                unsafe {
                    let _ = set_qos(5); // QOS_USER_INTERACTIVE
                }
            }
        });
    }
}

struct PendingAsyncSwap {
    swap_id: u32,
    display: u8,
    rotation_deg: u16,
    layers: [u32; 4],
    waits: Vec<(u64, u64)>,
    signals: Vec<(u64, u64)>,
    panel_w: u32,
    panel_h: u32,
}

#[inline]
fn is_active_duo_display(display: u8) -> bool {
    if !crate::darwin::sysctl::is_iphone_duo() {
        return true;
    }
    display == 0
}

static ASYNC_SWAP_QUEUE: OnceLock<(Mutex<std::collections::VecDeque<PendingAsyncSwap>>, Condvar)> = OnceLock::new();

fn enqueue_async_swap(swap: PendingAsyncSwap) {
    let pair = ASYNC_SWAP_QUEUE.get_or_init(|| {
        let q = (
            Mutex::new(std::collections::VecDeque::<PendingAsyncSwap>::with_capacity(4)),
            Condvar::new(),
        );
        let _ = std::thread::Builder::new()
            .name("hm-swap-worker".to_string())
            .spawn(|| {
                boost_thread_qos_interactive();
                let (lock, cv) = ASYNC_SWAP_QUEUE.get().expect("swap queue initialized");
                loop {
                    let item = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.is_empty() {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        let popped = guard.pop_front().unwrap();
                        cv.notify_all();
                        popped
                    };
                    // On the unified FIFO Vulkan queue (`SHARED_QUEUE`), `OhosSwapchain`
                    // encodes a GPU-side copy(target -> staging[slot]) strictly ordered
                    // after `backboardd`'s render CB before returning, so CPU-waiting in
                    // `wait_shared_event` creates an unnecessary GPU->CPU->GPU pipeline
                    // bubble. Only wait on CPU when using the legacy CPU fallback path.
                    if PRESENT_GPU_CALLBACK.load(Ordering::Acquire) == 0 {
                        for (ev_id, wait_val) in &item.waits {
                            let _ = wait_shared_event(*ev_id, *wait_val, 1000);
                        }
                    }
                    record_duo_panel_surface(item.display, &item.layers);
                    if is_active_duo_display(item.display) {
                        #[cfg(all(feature = "metal-renderer", not(windows)))]
                        crate::ohos_swapchain::set_source_rotation_deg(u32::from(item.rotation_deg));
                        present_iosurface_layers(
                            None,
                            item.swap_id,
                            &item.layers,
                            item.panel_w,
                            item.panel_h,
                        );
                    }
                    for (ev_id, sig_val) in &item.signals {
                        let _ = signal_shared_event(*ev_id, *sig_val);
                    }
                }
            });
        q
    });
    let (lock, cv) = pair;
    let mut dropped_signals: Vec<(u64, u64)> = Vec::new();
    {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        // Apply brief backpressure when `hm-swap-worker` is still submitting an
        // earlier frame so `backboardd` does not pile dozens of unpresented
        // 25-pass render CBs onto the single FIFO Vulkan queue (which starved
        // `sync_cmd.wait_until_scheduled()` up to 12.4 ms and wasted ~46% GPU
        // bandwidth on frames popped & discarded here during folder open).
        if !guard.is_empty() {
            let (g, _) = cv
                .wait_timeout_while(guard, std::time::Duration::from_millis(8), |q| {
                    !q.is_empty()
                })
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        while guard.len() >= 2 {
            if let Some(old) = guard.pop_front() {
                dropped_signals.extend(old.signals);
            }
        }
        guard.push_back(swap);
        cv.notify_one();
    }
    for (ev_id, sig_val) in dropped_signals {
        let _ = signal_shared_event(ev_id, sig_val);
    }
}

fn present_iosurface_layers(
    process: Option<&Process>,
    swap_id: u32,
    layers: &[u32],
    panel_w: u32,
    panel_h: u32,
) {
    let Some(mode) = decide_scanout_mode(
        layers,
        SYSTEM_OVERLAY_COUNT.load(Ordering::Acquire),
        panel_w,
        panel_h,
    ) else {
        return;
    };

    let base_surface_id = match mode {
        ScanoutMode::DirectScanout { surface_id } => surface_id,
        ScanoutMode::GpuComposite {
            base_surface_id, ..
        } => base_surface_id,
        ScanoutMode::LegacyCpuFallback { surface_id } => surface_id,
    };
    FRONT_SURFACE_ID.store(base_surface_id, Ordering::Release);

    static SCANOUT_MODE_LOGS: AtomicU32 = AtomicU32::new(0);
    static LAST_SCANOUT_MODE_KIND: AtomicU32 = AtomicU32::new(0);
    let mode_kind = match mode {
        ScanoutMode::DirectScanout { .. } => 1,
        ScanoutMode::GpuComposite { .. } => 2,
        ScanoutMode::LegacyCpuFallback { .. } => 3,
    };
    let prev_kind = LAST_SCANOUT_MODE_KIND.swap(mode_kind, Ordering::AcqRel);
    if prev_kind != mode_kind || SCANOUT_MODE_LOGS.fetch_add(1, Ordering::Relaxed) < 8 {
        let tag = match mode {
            ScanoutMode::DirectScanout { .. } => "DirectScanout",
            ScanoutMode::GpuComposite { .. } => "GpuComposite",
            ScanoutMode::LegacyCpuFallback { .. } => "LegacyCpuFallback",
        };
        if let Some(proc_ref) = process {
            super::xpc::console_line(
                proc_ref,
                format_args!(
                    "SimFB ScanoutMode: swap={swap_id} mode={tag} base_sid={base_surface_id} layers={layers:?} gpu_cb={}",
                    PRESENT_GPU_CALLBACK.load(Ordering::Relaxed) != 0
                ),
            );
        }
    }

    let direct_scanout = matches!(mode, ScanoutMode::DirectScanout { .. });
    if try_present_projected_surface(swap_id, base_surface_id, direct_scanout) {
        return;
    }

    // Zero-copy Vulkan GPU path first (Direct-Scanout bypass or GPU multi-layer composite).
    let raw_gpu_cb = PRESENT_GPU_CALLBACK.load(Ordering::Acquire);
    if raw_gpu_cb != 0 {
        let gpu_cb: PresentGpuSurfaceCallback = unsafe { std::mem::transmute(raw_gpu_cb) };
        match mode {
            ScanoutMode::DirectScanout { surface_id } => {
                if gpu_cb(swap_id, surface_id, std::ptr::null(), 0, true) {
                    return;
                }
            }
            ScanoutMode::GpuComposite {
                base_surface_id,
                overlay_surface_ids,
                overlay_count,
            } => {
                let ptr = if overlay_count > 0 {
                    overlay_surface_ids.as_ptr()
                } else {
                    std::ptr::null()
                };
                if gpu_cb(swap_id, base_surface_id, ptr, overlay_count, false) {
                    return;
                }
            }
            ScanoutMode::LegacyCpuFallback { .. } => {}
        }
    }

    present_iosurface_swap(swap_id, base_surface_id);
}

fn present_iosurface_swap(swap_id: u32, surface_id: u32) {
    if surface_id == 0 {
        return;
    }
    FRONT_SURFACE_ID.store(surface_id, Ordering::Release);
    let raw_cb = PRESENT_CALLBACK.load(Ordering::Acquire);
    if raw_cb == 0 {
        return;
    }
    let cb: PresentSurfaceCallback = unsafe { std::mem::transmute(raw_cb) };
    let _ = crate::iosurface::table().with_surface_pixels(surface_id, |props, pixels| {
        #[cfg(all(feature = "metal-renderer", not(windows)))]
        crate::ohos_swapchain::record_source_orientation(props.width > props.height);
        cb(
            swap_id,
            surface_id,
            props.width as u32,
            props.height as u32,
            props.bytes_per_row as u32,
            props.pixel_format,
            pixels.as_ptr(),
            pixels.len(),
        );
    });
}

fn serve_iokit_request(
    process: &Process,
    handle: IoHandle,
    rq: &ParsedMigRequest<'_>,
) -> Option<ReplySpec> {
    ensure_registry_loaded();
    let mut rd = InlineReader::new(rq.data);
    let mut out = ReplySpec::default();
    let node_opt = match handle {
        IoHandle::Object { node } => Some(node),
        IoHandle::IoMain => Some(0),
        _ => None,
    };

    match rq.id {
        2877 => {
            // io_server_version
            out.push_u64(0x0000_0000_1348_0000);
            Some(out)
        }
        2830 => {
            // io_object_get_retain_count
            out.push_u32(1);
            Some(out)
        }
        2800 => {
            // io_object_get_class
            match handle {
                IoHandle::Iterator { .. } => out.push_cstr("IOUserIterator"),
                IoHandle::Connect { .. } => out.push_cstr("IOUserClient"),
                IoHandle::Object { .. } | IoHandle::IoMain if node_opt.is_some() => {
                    let idx = match handle {
                        IoHandle::Object { node } => node,
                        _ => 0,
                    };
                    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                    if let Some(n) = reg.nodes.get(idx) {
                        out.push_cstr(&n.cls);
                    } else {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    }
                }
                _ => out.ret = K_IO_RETURN_BAD_ARGUMENT,
            }
            Some(out)
        }
        2801 => {
            // io_object_conforms_to
            let cls = rd.cstr()?;
            let ok = if let Some(idx) = node_opt {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                reg.nodes.get(idx).is_some_and(|n| node_conforms(n, &cls))
            } else {
                false
            };
            out.push_u32(u32::from(ok));
            Some(out)
        }
        2860 => {
            // io_object_get_superclass
            let cls = rd.cstr()?;
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let mut sup = None;
            for nd in &reg.nodes {
                for w in nd.chain.windows(2) {
                    if w[0] == cls {
                        sup = Some(w[1].clone());
                        break;
                    }
                }
                if sup.is_some() {
                    break;
                }
            }
            if let Some(s) = sup {
                out.push_cstr(&s);
            } else {
                out.ret = K_IO_RETURN_NOT_FOUND;
            }
            Some(out)
        }
        2861 => {
            // io_object_get_bundle_identifier
            let _cls = rd.cstr()?;
            out.push_cstr("com.apple.kernel.iokit");
            Some(out)
        }
        2802 => {
            // io_iterator_next
            let mut next_node = None;
            {
                let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(IoHandle::Iterator { items, pos }) =
                    map.get_mut(&(process.pid, rq.remote))
                {
                    if *pos < items.len() {
                        next_node = Some(items[*pos]);
                        *pos += 1;
                    }
                }
            }
            #[cfg(target_os = "linux")]
            {
                let exe = super::vpm_proc::executable_of(process.pid);
                if exe.ends_with("/wifid") {
                    extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                    if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_ITER] pid={} next={next_node:?}", process.pid)) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            out.ports.push(alloc_object_port(process, next_node));
            Some(out)
        }
        2803 => {
            // io_iterator_reset
            let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(IoHandle::Iterator { pos, .. }) = map.get_mut(&(process.pid, rq.remote)) {
                *pos = 0;
            }
            Some(out)
        }
        2834 => {
            // io_iterator_is_valid
            out.push_u32(1);
            Some(out)
        }
        2844 | 2882 | 2858 => {
            // io_service_match_property_table(_bin, _ool)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let raw_match = if rq.id == 2844 {
                rd.cstr()?.into_bytes()
            } else if rq.id == 2882 {
                rd.inband()?
            } else {
                if !rq.has_ool || rq.ool_addr == 0 || rq.ool_size > 1_048_576 {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let read_cb = process.copy_in?;
                let mut b = vec![0u8; rq.ool_size as usize];
                if unsafe {
                    read_cb(
                        process.host_context,
                        rq.ool_addr,
                        b.as_mut_ptr(),
                        b.len(),
                    )
                } != 0
                {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                b
            };
            let Ok(m) = parse_os_prop(&raw_match) else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let matched = reg.nodes.get(idx).is_some() && entry_matches(&reg, idx, &m);
            if rq.id == 2858 {
                out.push_u32(0); // result = KERN_SUCCESS
            }
            out.push_u32(u32::from(matched));
            Some(out)
        }
        2873 | 2804 | 2880 | 2881 | 2874 | 2857 => {
            // io_service_get_matching_service(s)(_bin, _ool)
            let raw_match = if rq.id == 2873 || rq.id == 2804 {
                rd.cstr()?.into_bytes()
            } else if rq.id == 2880 || rq.id == 2881 {
                rd.inband()?
            } else {
                if !rq.has_ool || rq.ool_addr == 0 || rq.ool_size > 1_048_576 {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let read_cb = process.copy_in?;
                let mut b = vec![0u8; rq.ool_size as usize];
                if unsafe {
                    read_cb(
                        process.host_context,
                        rq.ool_addr,
                        b.as_mut_ptr(),
                        b.len(),
                    )
                } != 0
                {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                b
            };
            let Ok(m) = parse_os_prop(&raw_match) else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let found = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let mut found = match_all(&reg, &m);
                // backboardd treats the first framebuffer returned as the main
                // LCD, so always list the outer panel (DisplayID 1) first.
                if crate::darwin::sysctl::is_iphone_duo()
                    && found.len() >= 2
                    && found.iter().all(|&i| reg.nodes[i].cls == "IOMobileFramebufferShim")
                {
                    found.sort_by_key(|&i| dt_u32(&reg.nodes[i], "DisplayID").unwrap_or(u32::MAX));
                }
                found
            };
            if m.get("IOProviderClass").and_then(|v| v.as_str()).is_some_and(|s| s.contains("Framebuffer")) {
                super::xpc::console_line(process, format_args!("SimFB match pid={} id={} {m:?} {found:?}", process.pid, rq.id));
            }
            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                eprintln!(
                    "[iokit_sim] matching pid={} id={} query={m:?} -> count={}",
                    process.pid,
                    rq.id,
                    found.len()
                );
            }
            const IO_SERVICE_GET_MATCHING_SERVICE: u32 =
                crate::mig::ids::IOKitRoutine::ServiceGetMatchingService.raw();
            const IO_SERVICE_GET_MATCHING_SERVICE_BIN: u32 =
                crate::mig::ids::IOKitRoutine::ServiceGetMatchingServiceBin.raw();
            const IO_SERVICE_GET_MATCHING_SERVICE_OOL: u32 =
                crate::mig::ids::IOKitRoutine::ServiceGetMatchingServiceOol.raw();
            const IO_SERVICE_GET_MATCHING_SERVICES_OOL: u32 =
                crate::mig::ids::IOKitRoutine::ServiceGetMatchingServicesOol.raw();
            if matches!(
                rq.id,
                IO_SERVICE_GET_MATCHING_SERVICE
                    | IO_SERVICE_GET_MATCHING_SERVICE_BIN
                    | IO_SERVICE_GET_MATCHING_SERVICE_OOL
            ) {
                out.ports
                    .push(alloc_object_port(process, found.first().copied()));
                if rq.id == IO_SERVICE_GET_MATCHING_SERVICE_OOL {
                    out.push_u32(0); // result
                }
            } else {
                out.ports.push(alloc_iterator_port(process, found));
                if rq.id == IO_SERVICE_GET_MATCHING_SERVICES_OOL {
                    out.push_u32(0); // result
                }
            }
            Some(out)
        }
        2883 | 2884 | 2849 | 2868 | 2859 | 2870 => {
            // io_service_add_notification(_bin, _64, _ool)
            let notif_type = rd.cstr()?;
            let raw_match = if rq.id == 2849 || rq.id == 2868 {
                rd.cstr()?.into_bytes()
            } else if rq.id == 2883 || rq.id == 2884 {
                rd.inband()?
            } else {
                if rq.has_ool && rq.ool_addr != 0 && rq.ool_size <= 1_048_576 {
                    let read_cb = process.copy_in?;
                    let mut b = vec![0u8; rq.ool_size as usize];
                    if unsafe {
                        read_cb(
                            process.host_context,
                            rq.ool_addr,
                            b.as_mut_ptr(),
                            b.len(),
                        )
                    } == 0
                    {
                        b
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            };
            let found = if matches!(
                notif_type.as_str(),
                "IOServiceFirstPublish"
                    | "IOServicePublish"
                    | "IOServiceFirstMatch"
                    | "IOServiceMatched"
            ) {
                if let Ok(m) = parse_os_prop(&raw_match) {
                    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                    let matches = match_all(&reg, &m);
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        eprintln!(
                            "[iokit_sim] notif pid={} id={} type={notif_type} query={m:?} -> count={}",
                            process.pid,
                            rq.id,
                            matches.len()
                        );
                    }
                    let hid_count = matches
                        .iter()
                        .filter(|&&idx| {
                            reg.nodes
                                .get(idx)
                                .is_some_and(|n| node_conforms(n, "IOHIDEventService"))
                        })
                        .count();
                    if hid_count > 0 {
                        super::xpc::console_line(
                            process,
                            format_args!(
                                "SimHidMatchNotif: pid={} type={} total={} hid={}",
                                process.pid,
                                notif_type,
                                matches.len(),
                                hid_count
                            ),
                        );
                    }
                    #[cfg(target_os = "linux")]
                    {
                        let m_xml = serialize_os_xml(&m);
                        let low = m_xml.to_ascii_lowercase();
                        if low.contains("blue") || low.contains("oly") || low.contains("wifi") || low.contains("80211") || low.contains("wlan") || low.contains("marconi") || low.contains("centauri") || low.contains("bt") || process.pid == 61 || process.pid == 62 {
                            extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                            let short = if m_xml.len() > 220 { &m_xml[..220] } else { &m_xml };
                            let clean: String = short.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
                            if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_NOTIF] pid={} type={notif_type} found={} match={clean}", process.pid, matches.len())) {
                                unsafe { hm_hw_log_str(cs.as_ptr()); }
                            }
                        }
                    }
                    matches
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            out.ports.push(alloc_iterator_port(process, found));
            const IO_SERVICE_ADD_NOTIFICATION_OOL_LEGACY: u32 = 2859;
            const IO_SERVICE_ADD_NOTIFICATION_OOL: u32 =
                crate::mig::ids::IOKitRoutine::ServiceAddNotificationOol.raw();
            if matches!(
                rq.id,
                IO_SERVICE_ADD_NOTIFICATION_OOL_LEGACY | IO_SERVICE_ADD_NOTIFICATION_OOL
            ) {
                out.push_u32(0);
            }
            Some(out)
        }
        2850 | 2869 => {
            // io_service_add_interest_notification(_64)
            if rq.nports != 1 || rd.interest(rq.id == 2869).is_none() {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            }
            out.ports.push(alloc_iterator_port(process, Vec::new()));
            Some(out)
        }
        2809 | 2886 => {
            // io_registry_entry_from_path(_ool)
            let path = if rq.id == 2809 {
                rd.cstr()?
            } else {
                let inline = rd.cstr().unwrap_or_default();
                if !inline.is_empty() {
                    inline
                } else if rq.has_ool && rq.ool_addr != 0 && rq.ool_size <= 65536 {
                    let read_cb = process.copy_in?;
                    let mut b = vec![0u8; rq.ool_size as usize];
                    if unsafe {
                        read_cb(
                            process.host_context,
                            rq.ool_addr,
                            b.as_mut_ptr(),
                            b.len(),
                        )
                    } != 0
                    {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                        return Some(out);
                    }
                    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                    String::from_utf8_lossy(&b[..end]).into_owned()
                } else {
                    String::new()
                }
            };
            let found = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                entry_from_path(&reg, &path)
            };
            #[cfg(target_os = "linux")]
            {
                let low = path.to_ascii_lowercase();
                if low.contains("wlan") || low.contains("wifi") || low.contains("blue") || low.contains("bt") || low.contains("chosen") || low.contains("oly") {
                    extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                    if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_PATH] pid={} path={path} found={found:?}", process.pid)) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            out.ports.push(alloc_object_port(process, found));
            if rq.id == 2886 {
                out.push_u32(0);
            }
            Some(out)
        }
        2827 => {
            // io_registry_get_root_entry
            out.ports.push(alloc_object_port(process, Some(0)));
            Some(out)
        }
        2887 => {
            // io_device_tree_entry_exists_with_name
            let nm = rd.cstr()?;
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let exists = reg
                .nodes
                .iter()
                .any(|n| (n.planes & PLANE_IO_DEVICE_TREE) != 0 && n.name == nm);
            #[cfg(target_os = "linux")]
            {
                let low = nm.to_ascii_lowercase();
                if low.contains("wlan") || low.contains("wifi") || low.contains("blue") || low.contains("bt") || low.contains("oly") || low.contains("centauri") || low.contains("marconi") {
                    extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                    if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_DT_EXISTS] pid={} name={nm} exists={exists}", process.pid)) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            out.push_u32(u32::from(exists));
            Some(out)
        }
        2810 | 2843 => {
            // io_registry_entry_get_name(_in_plane)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = reg.nodes.get(idx) {
                out.push_cstr(&n.name);
            } else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
            }
            Some(out)
        }
        2854 => {
            // io_registry_entry_get_location_in_plane
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let plane = rd.cstr()?;
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let Some(parent) = reg.nodes.get(idx).and_then(|n| n.parent) else {
                out.ret = K_IO_RETURN_NOT_FOUND;
                return Some(out);
            };
            let sibs = children_in(&reg, parent, plane_bit(&plane));
            let pos = sibs.iter().position(|&s| s == idx).unwrap_or(0);
            out.push_cstr(&format!("{}", pos + 1));
            Some(out)
        }
        2826 | 2885 => {
            // io_registry_entry_get_path(_ool)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let plane = rd.cstr()?;
            let p = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if idx >= reg.nodes.len() {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                path_of_entry(&reg, idx, &plane)
            };
            if rq.id == 2885 {
                let mut bytes = p.into_bytes();
                bytes.push(0);
                out.push_cstr("");
                out.set_ool(bytes);
            } else {
                out.push_cstr(&p);
            }
            Some(out)
        }
        2829 => {
            // io_registry_entry_in_plane
            let plane = rd.cstr()?;
            let in_p = if let Some(idx) = node_opt {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                reg.nodes
                    .get(idx)
                    .is_some_and(|n| (n.planes & plane_bit(&plane)) != 0)
            } else {
                false
            };
            out.push_u32(u32::from(in_p));
            Some(out)
        }
        2871 => {
            // io_registry_entry_get_registry_entry_id
            let entry_id = if let Some(idx) = node_opt {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                reg.nodes.get(idx).map(|n| n.id).unwrap_or(0)
            } else {
                0
            };
            out.push_u64(entry_id);
            Some(out)
        }
        2813 | 2814 | 2833 | 2806 => {
            // child/parent/entry/registry create_iterator
            let plane = rd.cstr()?;
            let bit = plane_bit(&plane);
            let items = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let mut res = Vec::new();
                if rq.id == 2813 {
                    if let Some(idx) = node_opt {
                        if idx < reg.nodes.len() {
                            res = children_in(&reg, idx, bit);
                        }
                    }
                } else if rq.id == 2814 {
                    if let Some(idx) = node_opt {
                        if let Some(p) = reg.nodes.get(idx).and_then(|n| n.parent) {
                            res.push(p);
                        }
                    }
                } else {
                    let options = rd.u32().unwrap_or(0);
                    let start_opt = if rq.id == 2806 {
                        if bit == PLANE_IO_DEVICE_TREE {
                            reg.dt_root
                        } else {
                            Some(0)
                        }
                    } else {
                        node_opt
                    };
                    if let Some(start) = start_opt {
                        if start < reg.nodes.len() {
                            let mut queue = std::collections::VecDeque::from(children_in(
                                &reg, start, bit,
                            ));
                            while let Some(c) = queue.pop_front() {
                                res.push(c);
                                if (options & 1) != 0 {
                                    for k in children_in(&reg, c, bit) {
                                        queue.push_back(k);
                                    }
                                }
                            }
                        }
                    }
                }
                res
            };
            out.ports.push(alloc_iterator_port(process, items));
            Some(out)
        }
        2812 => {
            // io_registry_entry_get_property_bytes
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let nm = rd.cstr()?;
            let cap = rd.u32()? as usize;
            let prop_opt = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if idx >= reg.nodes.len() {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let snap = node_props_snapshot(&reg, idx);
                snap.get(&nm).cloned()
            };
            let mut bytes_val = None;
            if let Some(val) = prop_opt {
                bytes_val = Some(val);
            }
            #[cfg(target_os = "linux")]
            {
                if process.pid >= 60 {
                    static B_CNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if B_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 80 {
                        extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                        if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_BYTES] pid={} idx={idx} key={nm} hit={}", process.pid, bytes_val.is_some())) {
                            unsafe { hm_hw_log_str(cs.as_ptr()); }
                        }
                    }
                }
            }
            let Some(val) = bytes_val else {
                #[cfg(target_os = "linux")]
                {
                    let low = nm.to_ascii_lowercase();
                    if low.contains("mac") || low.contains("bluetooth") || low.contains("bt") || low.contains("wifi") || low.contains("80211") || low.contains("oly") {
                        extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                        if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_MISS] bytes idx={idx} key={nm}")) {
                            unsafe { hm_hw_log_str(cs.as_ptr()); }
                        }
                    }
                }
                out.ret = K_IO_RETURN_NO_RESOURCES;
                return Some(out);
            };
            let Some(bytes) = prop_raw_bytes(&val) else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            if bytes.len() > cap {
                out.ret = K_IO_RETURN_IPC_ERROR;
                return Some(out);
            }
            out.push_inband(&bytes);
            Some(out)
        }
        2805 | 2879 | 2889 | 2855 => {
            // get_property (XML/bin/bin_buf/recursively)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let (_plane, nm, options) = if rq.id == 2805 {
                (String::new(), rd.cstr()?, 0u32)
            } else {
                (rd.cstr()?, rd.cstr()?, rd.u32()?)
            };
            let found_val = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if idx >= reg.nodes.len() {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let mut cur = Some(idx);
                let mut got = None;
                while let Some(c) = cur {
                    let snap = node_props_snapshot(&reg, c);
                    if let Some(v) = snap.get(&nm) {
                        got = Some(v.clone());
                        break;
                    }
                    cur = if (options & 2) != 0 {
                        reg.nodes[c].parent
                    } else {
                        None
                    };
                }
                got
            };
            #[cfg(target_os = "linux")]
            {
                let low = nm.to_ascii_lowercase();
                if process.pid >= 60 || low.contains("mac") || low.contains("bluetooth") || low.contains("bt-") || low.contains("wifi") || low.contains("80211") || low.contains("hwident") {
                    static P_CNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if P_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 120 {
                        extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                        if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_PROP] pid={} id={} idx={idx} key={nm} found={}", process.pid, rq.id, found_val.is_some())) {
                            unsafe { hm_hw_log_str(cs.as_ptr()); }
                        }
                    }
                }
            }
            if nm.starts_with("IOMFBDisplay") || nm == "primary" || nm == "DisplayID" {
                static QUERIES: AtomicU32 = AtomicU32::new(0);
                if QUERIES.fetch_add(1, Ordering::Relaxed) < 70 {
                    super::xpc::console_line(process, format_args!(
                        "SimFB property pid={} node={idx} key={nm} found={}",
                        process.pid, found_val.is_some()));
                }
            }
            let Some(val) = found_val else {
                out.ret = K_IO_RETURN_NOT_FOUND;
                return Some(out);
            };
            let bytes = if rq.id == 2805 || rq.id == 2855 {
                let mut x = serialize_os_xml(&val).into_bytes();
                x.push(0);
                x
            } else {
                serialize_os_binary(&val)
            };
            if rq.id == 2889 {
                let buf = rd.u64()?;
                let bufsize = rd.u64()? as usize;
                if buf != 0 && bufsize >= bytes.len() {
                    let write_cb = process.copy_out?;
                    if unsafe {
                        write_cb(process.host_context, buf, bytes.as_ptr(), bytes.len())
                    } != 0
                    {
                        out.ret = K_IO_RETURN_IPC_ERROR;
                        return Some(out);
                    }
                    out.set_ool(Vec::new());
                    out.push_u64(bytes.len() as u64);
                    out.push_u32(0);
                    return Some(out);
                }
                let len = bytes.len() as u32;
                out.set_ool(bytes);
                out.push_u64(0);
                out.push_u32(len);
                return Some(out);
            }
            let len = bytes.len() as u32;
            out.set_ool(bytes);
            out.push_u32(len);
            Some(out)
        }
        2811 | 2878 | 2888 => {
            // get_properties (XML / _bin / _bin_buf)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let all = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if idx >= reg.nodes.len() {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let snap = node_props_snapshot(&reg, idx);
                if snap.as_dict().is_some() {
                    snap
                } else {
                    OsValue::Dict(Vec::new())
                }
            };
            #[cfg(target_os = "linux")]
            {
                if process.pid >= 60 {
                    extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                    if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_PROPS] pid={} id={} idx={idx}", process.pid, rq.id)) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            let bytes = if rq.id == 2811 {
                let mut x = serialize_os_xml(&all).into_bytes();
                x.push(0);
                x
            } else {
                serialize_os_binary(&all)
            };
            if rq.id == 2888 {
                let buf = rd.u64()?;
                let bufsize = rd.u64()? as usize;
                if buf != 0 && bufsize >= bytes.len() {
                    let write_cb = process.copy_out?;
                    if unsafe {
                        write_cb(process.host_context, buf, bytes.as_ptr(), bytes.len())
                    } != 0
                    {
                        out.ret = K_IO_RETURN_IPC_ERROR;
                        return Some(out);
                    }
                    out.set_ool(Vec::new());
                    out.push_u64(bytes.len() as u64);
                    out.push_u32(0);
                    return Some(out);
                }
                let len = bytes.len() as u32;
                out.set_ool(bytes);
                out.push_u64(0);
                out.push_u32(len);
                return Some(out);
            }
            let len = bytes.len() as u32;
            out.set_ool(bytes);
            out.push_u32(len);
            Some(out)
        }
        2862 => {
            // io_service_open_extended(owningTask, connect_type, ndr, properties)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let connect_type = rd.u32()?;
            let (is_hid_event, is_motion) = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let Some(n) = reg.nodes.get(idx) else {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                };
                let is_ev = node_conforms(n, "IOHIDEventService");
                let page = n
                    .props
                    .get("PrimaryUsagePage")
                    .and_then(|v| v.integer())
                    .unwrap_or(0) as u32;
                let usage = n
                    .props
                    .get("PrimaryUsage")
                    .and_then(|v| v.integer())
                    .unwrap_or(0) as u32;
                (
                    is_ev,
                    page == USAGE_PAGE_APPLE_VENDOR_MOTION && usage == USAGE_DEVICE_MOTION,
                )
            };
            {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if reg.nodes.get(idx).is_some_and(|n| {
                    node_conforms(n, "IO80211Controller") || node_conforms(n, "IO80211Interface")
                }) {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
            }
            if is_hid_event {
                if connect_type == HID_FAST_PATH_CLIENT_TYPE {
                    if !is_motion {
                        out.ret = K_IO_RETURN_UNSUPPORTED;
                        return Some(out);
                    }
                } else if connect_type != HID_EVENT_SERVICE_CLIENT_TYPE {
                    {
                        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                        if let Some(n) = reg.nodes.get(idx) {
                            super::xpc::console_line(
                                process,
                                format_args!(
                                    "SimIOServiceOpenErr: pid={} cls={} name={} type=0x{connect_type:x} -> UNSUPPORTED",
                                    process.pid, n.cls, n.name
                                ),
                            );
                        }
                    }
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                } else {
                    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                    let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
                    let _ = ensure_hid_service_locked(&mut hid, &reg, idx);
                }
            }
            let conn_port = alloc_handle_port(
                process,
                IoHandle::Connect {
                    node: idx,
                    connect_type,
                    home_button: false,
                    report_queue_addr: 0,
                    fast_path_addr: 0,
                },
            );
            {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if let Some(n) = reg.nodes.get(idx) {
                    super::xpc::console_line(
                        process,
                        format_args!(
                            "SimIOServiceOpen: pid={} cls={} name={} type=0x{connect_type:x} -> port=0x{conn_port:x}",
                            process.pid, n.cls, n.name
                        ),
                    );
                }
            }
            out.ports.push(conn_port);
            out.push_u32(0); // result = KERN_SUCCESS
            Some(out)
        }
        2863 => {
            // io_connect_map_memory_into_task(memory_type, task, address, size, flags)
            let IoHandle::Connect {
                node,
                connect_type,
                home_button,
                mut report_queue_addr,
                mut fast_path_addr,
            } = handle
            else {
                out.ret = K_IO_RETURN_UNSUPPORTED;
                return Some(out);
            };
            let mtype = rd.u32()?;
            let (conforms_hid_sys, conforms_hid_ev) = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let Some(n) = reg.nodes.get(node) else {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                };
                (
                    node_conforms(n, "IOHIDSystem"),
                    node_conforms(n, "IOHIDEventService"),
                )
            };

            if connect_type == HID_FAST_PATH_CLIENT_TYPE {
                if mtype != 0 {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
                if fast_path_addr == 0 {
                    let Some(vm_map) = process.vm_map else {
                        out.ret = K_IO_RETURN_NO_MEMORY;
                        return Some(out);
                    };
                    let mut addr = 0u64;
                    let kr = unsafe {
                        vm_map(
                            process.host_context,
                            &mut addr,
                            HID_QUEUE_BYTES,
                            ARM64_PAGE_MASK,
                            1,
                            3,
                        )
                    };
                    if kr != 0 || addr == 0 {
                        out.ret = K_IO_RETURN_NO_MEMORY;
                        return Some(out);
                    }
                    fast_path_addr = addr;
                    let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(IoHandle::Connect {
                        fast_path_addr: fp,
                        ..
                    }) = map.get_mut(&(process.pid, rq.remote))
                    {
                        *fp = addr;
                    }
                }
                out.push_u64(fast_path_addr);
                out.push_u64(HID_QUEUE_BYTES);
                return Some(out);
            }

            if conforms_hid_sys {
                // Shared `EvGlobals` 64 KiB page for WindowServer `IOHIDCreateSharedMemory`.
                let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(&existing) = hid.hid_sys_mappings.get(&process.pid) {
                    out.push_u64(existing);
                    out.push_u64(HID_QUEUE_BYTES);
                    return Some(out);
                }
                if hid.hid_sys_fd < 0 {
                    if let Some(fd) = create_shared_fd(HID_QUEUE_BYTES) {
                        hid.hid_sys_fd = fd;
                    }
                }
                let addr = if hid.hid_sys_fd >= 0 {
                    if let Some(map_file) = process.map_file {
                        let mut a = 0u64;
                        let kr = unsafe {
                            map_file(
                                process.host_context,
                                &mut a,
                                HID_QUEUE_BYTES,
                                3, // PROT_READ | PROT_WRITE
                                1, // MAP_SHARED
                                hid.hid_sys_fd,
                                0,
                            )
                        };
                        if kr == 0 {
                            a
                        } else {
                            0
                        }
                    } else {
                        0
                    }
                } else {
                    0
                };
                let final_addr = if addr != 0 {
                    addr
                } else if let Some(vm_map) = process.vm_map {
                    let mut a = 0u64;
                    let kr = unsafe {
                        vm_map(
                            process.host_context,
                            &mut a,
                            HID_QUEUE_BYTES,
                            ARM64_PAGE_MASK,
                            1,
                            3,
                        )
                    };
                    if kr == 0 {
                        a
                    } else {
                        0
                    }
                } else {
                    0
                };
                if final_addr == 0 {
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                }
                hid.hid_sys_mappings.insert(process.pid, final_addr);
                out.push_u64(final_addr);
                out.push_u64(HID_QUEUE_BYTES);
                return Some(out);
            }

            if mtype != 0 {
                out.ret = K_IO_RETURN_UNSUPPORTED;
                return Some(out);
            }

            if home_button {
                if report_queue_addr == 0 {
                    let Some(vm_map) = process.vm_map else {
                        out.ret = K_IO_RETURN_NO_MEMORY;
                        return Some(out);
                    };
                    let mut addr = 0u64;
                    let kr = unsafe {
                        vm_map(
                            process.host_context,
                            &mut addr,
                            HID_QUEUE_BYTES,
                            ARM64_PAGE_MASK,
                            1,
                            3,
                        )
                    };
                    if kr != 0 || addr == 0 {
                        out.ret = K_IO_RETURN_NO_MEMORY;
                        return Some(out);
                    }
                    if let Some(write_cb) = process.copy_out {
                        unsafe {
                            let _ = write_cb(
                                process.host_context,
                                addr,
                                HID_QUEUE_SIZE.to_le_bytes().as_ptr(),
                                4,
                            );
                        }
                    }
                    report_queue_addr = addr;
                    let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(IoHandle::Connect {
                        report_queue_addr: rq_a,
                        ..
                    }) = map.get_mut(&(process.pid, rq.remote))
                    {
                        *rq_a = addr;
                    }
                }
                out.push_u64(report_queue_addr);
                out.push_u64(HID_QUEUE_BYTES);
                return Some(out);
            }

            if !conforms_hid_ev {
                out.ret = K_IO_RETURN_UNSUPPORTED;
                return Some(out);
            }

            // Map `IOSharedDataQueue` (`MAP_SHARED`) into both host and `backboardd`!
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
            let svc = ensure_hid_service_locked(&mut hid, &reg, node);
            if let Some(&existing) = svc.guest_mappings.get(&process.pid) {
                out.push_u64(existing);
                out.push_u64(HID_QUEUE_BYTES);
                return Some(out);
            }
            if svc.shared_fd < 0 {
                let Some(fd) = create_shared_fd(HID_QUEUE_BYTES) else {
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                };
                let Some(host_ptr) = (unsafe { host_mmap_shared_rw(fd, HID_QUEUE_BYTES as usize) })
                else {
                    #[cfg(unix)]
                    unsafe {
                        extern "C" {
                            fn close(fd: i32) -> i32;
                        }
                        let _ = close(fd);
                    }
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                };
                let q_ptr = host_ptr.cast::<u32>();
                unsafe {
                    *q_ptr = HID_QUEUE_SIZE;
                }
                svc.shared_fd = fd;
                svc.host_queue = q_ptr;
                crate::darwin::xpc::console_line(
                    process,
                    format_args!(
                        "SimHidQueueMap: pid={} node={} usage={:#x}/{:#x} fd={} notify={:#x} owner={}",
                        process.pid,
                        node,
                        svc.usage_page,
                        svc.usage,
                        fd,
                        svc.notify_port,
                        svc.owner_pid
                    ),
                );
            }
            let mut guest_addr = 0u64;
            if let Some(map_file) = process.map_file {
                let kr = unsafe {
                    map_file(
                        process.host_context,
                        &mut guest_addr,
                        HID_QUEUE_BYTES,
                        3, // PROT_READ | PROT_WRITE
                        1, // MAP_SHARED
                        svc.shared_fd,
                        0,
                    )
                };
                if kr != 0 || guest_addr == 0 {
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                }
            } else if let Some(vm_map) = process.vm_map {
                // Unit-test fallback when `map_file` callback isn't wired.
                let kr = unsafe {
                    vm_map(
                        process.host_context,
                        &mut guest_addr,
                        HID_QUEUE_BYTES,
                        ARM64_PAGE_MASK,
                        1,
                        3,
                    )
                };
                if kr != 0 || guest_addr == 0 {
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                }
                if let Some(write_cb) = process.copy_out {
                    unsafe {
                        let _ = write_cb(
                            process.host_context,
                            guest_addr,
                            HID_QUEUE_SIZE.to_le_bytes().as_ptr(),
                            4,
                        );
                    }
                }
            } else {
                out.ret = K_IO_RETURN_NO_MEMORY;
                return Some(out);
            }
            svc.guest_mappings.insert(process.pid, guest_addr);
            if hid::hinge::USAGE.matches(svc.usage_page, svc.usage) && svc.notify_port != 0 {
                schedule_hinge_sample();
            }
            out.push_u64(guest_addr);
            out.push_u64(HID_QUEUE_BYTES);
            Some(out)
        }
        2864 => {
            // io_connect_unmap_memory_from_task
            let mut fp_to_free = 0u64;
            {
                let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(IoHandle::Connect { fast_path_addr, .. }) =
                    map.get_mut(&(process.pid, rq.remote))
                {
                    fp_to_free = *fast_path_addr;
                    *fast_path_addr = 0;
                }
            }
            if fp_to_free != 0 {
                if let Some(dealloc) = process.vm_deallocate {
                    unsafe {
                        let _ = dealloc(process.host_context, fp_to_free, HID_QUEUE_BYTES);
                    }
                }
            }
            Some(out)
        }
        2818 | 2867 => {
            // io_connect_set_notification_port(_64)
            if let IoHandle::Connect { node, .. } = handle {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if let Some(n) = reg
                    .nodes
                    .get(node)
                    .filter(|n| node_conforms(n, "IOHIDEventService"))
                {
                    let port = if rq.nports > 0 { rq.ports[0] } else { 0 };
                    {
                        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
                        let svc = ensure_hid_service_locked(&mut hid, &reg, node);
                        svc.owner_pid = process.pid;
                        svc.notify_port = port;
                        if hid::hinge::USAGE.matches(svc.usage_page, svc.usage) && port != 0
                            && !svc.host_queue.is_null()
                        {
                            schedule_hinge_sample();
                        }
                    }
                    super::xpc::console_line(
                        process,
                        format_args!(
                            "SimHidNotifyPort: pid={} cls={} name={} port=0x{:x}",
                            process.pid, n.cls, n.name, port
                        ),
                    );
                }
            }
            Some(out)
        }
        2828 | 2821 | 2816 | 2832 | 2890 | 2851 => {
            // set_properties, connect_set_properties, service_close, wait_quiet, acknowledge_notification
            if rq.id == 2816 {
                let mut rq_to_free = 0u64;
                let mut fp_to_free = 0u64;
                {
                    let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(IoHandle::Connect {
                        home_button,
                        report_queue_addr,
                        fast_path_addr,
                        ..
                    }) = map.get_mut(&(process.pid, rq.remote))
                    {
                        rq_to_free = *report_queue_addr;
                        fp_to_free = *fast_path_addr;
                        *report_queue_addr = 0;
                        *fast_path_addr = 0;
                        *home_button = false;
                    }
                }
                if let Some(dealloc) = process.vm_deallocate {
                    if rq_to_free != 0 {
                        unsafe {
                            let _ = dealloc(process.host_context, rq_to_free, HID_QUEUE_BYTES);
                        }
                    }
                    if fp_to_free != 0 {
                        unsafe {
                            let _ = dealloc(process.host_context, fp_to_free, HID_QUEUE_BYTES);
                        }
                    }
                }
            }
            if rq.id == 2828 || rq.id == 2821 {
                let target_node = match handle {
                    IoHandle::Object { node } => Some(node),
                    IoHandle::Connect { node, .. } => Some(node),
                    _ => None,
                };
                if let Some(node_idx) = target_node {
                    if rq.has_ool && rq.ool_addr != 0 && rq.ool_size > 0 && rq.ool_size <= 65536 {
                        if let Some(read_cb) = process.copy_in {
                            let mut prop_bytes = vec![0u8; rq.ool_size as usize];
                            if unsafe {
                                read_cb(
                                    process.host_context,
                                    rq.ool_addr,
                                    prop_bytes.as_mut_ptr(),
                                    prop_bytes.len(),
                                )
                            } == 0
                            {
                                if let Ok(props) = parse_os_prop(&prop_bytes) {
                                    let node_cls = {
                                        let reg = registry_lock()
                                            .read()
                                            .unwrap_or_else(|e| e.into_inner());
                                        reg.nodes.get(node_idx).map(|n| n.cls.clone())
                                    };
                                    match node_cls.as_deref() {
                                        Some("AppleARMBacklight" | "IOMobileFramebufferShim") => {
                                            if let Some(norm) =
                                                extract_brightness_from_os_value(&props)
                                            {
                                                set_display_brightness(norm, true);
                                            }
                                        }
                                        Some("IOBluetoothHCIController" | "AppleBluetoothModule") => {
                                            for key in [
                                                "BluetoothPowerState",
                                                "HCIControllerPowerState",
                                            ] {
                                                if let Some(OsValue::Number { raw, .. }) =
                                                    props.get(key)
                                                {
                                                    let on = *raw != 0;
                                                    let cb_st = if on {
                                                        CB_MANAGER_STATE_POWERED_ON
                                                    } else {
                                                        CB_MANAGER_STATE_POWERED_OFF
                                                    };
                                                    set_bluetooth_state(cb_st, on);
                                                    break;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
                out.push_u32(0); // result
            }
            Some(out)
        }
        2831 => {
            // io_service_get_busy_state
            out.push_u32(0);
            Some(out)
        }
        2856 => {
            // io_service_get_state
            out.push_u64(0x3); // kIOServiceRegisteredState | kIOServiceMatchedState
            out.push_u32(0);
            out.push_u64(0);
            Some(out)
        }
        2820 => {
            // io_connect_add_client
            out.ret = K_IO_RETURN_BAD_ARGUMENT;
            Some(out)
        }
        2817 => {
            // io_connect_get_service
            if let IoHandle::Connect { node, .. } = handle {
                out.ports.push(alloc_object_port(process, Some(node)));
            } else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
            }
            Some(out)
        }
        2865 | 2866 | 2872 => {
            // io_connect_method, io_connect_async_method, io_connect_method_var_output
            let IoHandle::Connect {
                node,
                connect_type,
                fast_path_addr,
                ..
            } = handle
            else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let is_async = rq.id == 2866;
            let is_var_output = rq.id == 2872;
            if is_async {
                let nref = rd.u32()?;
                for _ in 0..nref.min(8) {
                    let _ = rd.u64()?;
                }
            }
            let selector = rd.u32()?;
            let scalars = rd.scalars()?;
            let mut inband = rd.inband()?;
            let ool_in = rd.u64()?;
            let ool_in_size = rd.u64()?;
            if ool_in != 0 && ool_in_size != 0 && ool_in_size <= (64 << 20) {
                let read_cb = process.copy_in?;
                let mut buf = vec![0u8; ool_in_size as usize];
                if unsafe {
                    read_cb(
                        process.host_context,
                        ool_in,
                        buf.as_mut_ptr(),
                        buf.len(),
                    )
                } != 0
                {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                inband = buf;
            }
            let mut inband_out = rd.u32()? as usize;
            let scalar_out = (rd.u32()? as usize).min(16);
            let (ool_out_addr, ool_out_cap) = if is_var_output {
                (0u64, 0u64)
            } else {
                (rd.u64()?, rd.u64()?)
            };

            let (cls, conforms_smc, conforms_hid_ev, primary_page, primary_usage, node_id, fb_panel) = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let Some(n) = reg.nodes.get(node) else {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                };
                let page = n
                    .props
                    .get("PrimaryUsagePage")
                    .and_then(|v| v.integer())
                    .unwrap_or(0) as u32;
                let usage = n
                    .props
                    .get("PrimaryUsage")
                    .and_then(|v| v.integer())
                    .unwrap_or(0) as u32;
                (
                    n.cls.clone(),
                    node_conforms(n, "AppleSMC"),
                    node_conforms(n, "IOHIDEventService"),
                    page,
                    usage,
                    n.id,
                    reg.duo_panels.and_then(|ps| ps.into_iter().find(|p| p.node == node)),
                )
            };

            if !is_var_output && inband_out > 4096 {
                inband_out = 4096;
            }
            struct InbandReply {
                stack: [u8; 512],
                stack_len: usize,
                heap: Option<Vec<u8>>,
            }
            impl InbandReply {
                fn with_len(len: usize) -> Self {
                    if len <= 512 {
                        Self {
                            stack: [0u8; 512],
                            stack_len: len,
                            heap: None,
                        }
                    } else {
                        Self {
                            stack: [0u8; 512],
                            stack_len: 0,
                            heap: Some(vec![0u8; len]),
                        }
                    }
                }
                fn clear(&mut self) {
                    self.stack_len = 0;
                    if let Some(v) = &mut self.heap {
                        v.clear();
                    }
                }
                fn resize(&mut self, len: usize, val: u8) {
                    if let Some(v) = &mut self.heap {
                        v.resize(len, val);
                    } else if len <= 512 {
                        if len > self.stack_len {
                            self.stack[self.stack_len..len].fill(val);
                        }
                        self.stack_len = len;
                    } else {
                        let mut v = Vec::with_capacity(len);
                        v.extend_from_slice(&self.stack[..self.stack_len]);
                        v.resize(len, val);
                        self.stack_len = 0;
                        self.heap = Some(v);
                    }
                }
                fn truncate(&mut self, len: usize) {
                    if let Some(v) = &mut self.heap {
                        v.truncate(len);
                    } else {
                        self.stack_len = self.stack_len.min(len);
                    }
                }
                fn set_from_vec(&mut self, data: Vec<u8>) {
                    if data.len() <= 512 {
                        self.stack[..data.len()].copy_from_slice(&data);
                        self.stack_len = data.len();
                        self.heap = None;
                    } else {
                        self.stack_len = 0;
                        self.heap = Some(data);
                    }
                }
                fn set_from_slice(&mut self, data: &[u8]) {
                    if data.len() <= 512 {
                        self.stack[..data.len()].copy_from_slice(data);
                        self.stack_len = data.len();
                        self.heap = None;
                    } else {
                        self.stack_len = 0;
                        self.heap = Some(data.to_vec());
                    }
                }
            }
            impl std::ops::Deref for InbandReply {
                type Target = [u8];
                fn deref(&self) -> &[u8] {
                    match &self.heap {
                        Some(v) => v,
                        None => &self.stack[..self.stack_len],
                    }
                }
            }
            impl std::ops::DerefMut for InbandReply {
                fn deref_mut(&mut self) -> &mut [u8] {
                    match &mut self.heap {
                        Some(v) => v,
                        None => &mut self.stack[..self.stack_len],
                    }
                }
            }
            let mut obytes = InbandReply::with_len(inband_out.min(4096));
            let mut oscal_buf = [0u64; 16];
            let oscal = &mut oscal_buf[..scalar_out];
            let mut ool_written = 0u64;
            let mut var_ool_reply: Option<Vec<u8>> = None;

            if cls == "IOHIDResource" {
                out.ret = if is_async {
                    K_IO_RETURN_UNSUPPORTED
                } else {
                    handle_home_button_method(process, rq.remote, selector, &scalars, &inband)
                };
                if out.ret != 0 {
                    return Some(out);
                }
            } else if cls == "AppleAPFSContainer" && selector == 0 && inband_out == 4
                && super::sysctl::tv_guest() == Some(TvGuest::HomeView)
            {
                let mut reg = registry_lock().write().unwrap_or_else(|e| e.into_inner());
                match create_homeview_volume(&mut reg, &inband) {
                    Ok(index) => obytes[..4].copy_from_slice(&index.to_le_bytes()),
                    Err(code) => {
                        out.ret = code;
                        return Some(out);
                    }
                }
            } else if cls == "AppleAPFSContainer"
                && selector == 9
                && inband.len() >= 4
                && inband_out >= 2
            {
                let idx = u32::from_le_bytes(inband[0..4].try_into().unwrap()) as usize;
                const ROLES: [u16; 8] = [0x1, 0x40, 0x10, 0x8, 0xC0, 0x100, 0x140, 2];
                if idx >= ROLES.len() || (idx == 7 && super::sysctl::tv_guest() != Some(TvGuest::HomeView)) {
                    out.ret = K_IO_RETURN_NOT_FOUND;
                    return Some(out);
                }
                obytes[0..2].copy_from_slice(&ROLES[idx].to_le_bytes());
            } else if connect_type == HID_FAST_PATH_CLIENT_TYPE {
                if selector > 2 {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
                if selector == 2 && fast_path_addr != 0 {
                    if let Some(write_cb) = process.copy_out {
                        let now_ns = monotonic_now_ns();
                        let latest = hid::device_motion::latest_event();
                        unsafe {
                            if latest.0 != 0 && now_ns.saturating_sub(latest.0) < 250_000_000 {
                                let ev_bytes = latest.1.as_wire_bytes();
                                let _ = write_cb(
                                    process.host_context,
                                    fast_path_addr + 4,
                                    ev_bytes.as_ptr(),
                                    ev_bytes.len(),
                                );
                                let sz_bytes = (ev_bytes.len() as u32).to_le_bytes();
                                let _ = write_cb(
                                    process.host_context,
                                    fast_path_addr,
                                    sz_bytes.as_ptr(),
                                    4,
                                );
                            } else {
                                let zero = 0u32.to_le_bytes();
                                let _ = write_cb(
                                    process.host_context,
                                    fast_path_addr,
                                    zero.as_ptr(),
                                    4,
                                );
                            }
                        }
                    }
                }
            } else if (cls == "IOSurfaceRoot" || cls == "IOCoreSurfaceRoot") && is_async {
                // Async surface notifications accepted silently.
            } else if cls == "IOSurfaceRoot" || cls == "IOCoreSurfaceRoot" {
                let (r, ret_scalars, mut so) =
                    crate::iosurface::table().method(process, selector, &scalars, &inband);
                if r != 0 {
                    out.ret = r;
                    return Some(out);
                }
                for (i, &val) in ret_scalars.iter().enumerate() {
                    if i < oscal.len() {
                        oscal[i] = val;
                    }
                }
                if is_var_output && so.len() > 4096 {
                    var_ool_reply = Some(so);
                    inband_out = 0;
                    obytes.clear();
                } else if ool_out_addr != 0 && ool_out_cap > 0 {
                    if (so.len() as u64) > ool_out_cap {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                        return Some(out);
                    }
                    if !so.is_empty() {
                        let write_cb = process.copy_out?;
                        if unsafe {
                            write_cb(process.host_context, ool_out_addr, so.as_ptr(), so.len())
                        } != 0
                        {
                            out.ret = K_IO_RETURN_BAD_ARGUMENT;
                            return Some(out);
                        }
                    }
                    ool_written = so.len() as u64;
                    inband_out = 0;
                    obytes.clear();
                } else {
                    if so.len() > inband_out {
                        so.truncate(inband_out);
                    }
                    const IOSURFACE_SEL_CREATE: u32 = 0;
                    const IOSURFACE_SEL_LOOKUP_BY_ID: u32 = 4;
                    const IOSURFACE_SEL_GET_LIMITS: u32 = 13;
                    const IOSURFACE_SEL_LOOKUP_FROM_MACH_PORT: u32 = 34;
                    if !so.is_empty()
                        || matches!(
                            selector,
                            IOSURFACE_SEL_CREATE
                                | IOSURFACE_SEL_LOOKUP_BY_ID
                                | IOSURFACE_SEL_GET_LIMITS
                                | IOSURFACE_SEL_LOOKUP_FROM_MACH_PORT
                        )
                    {
                        inband_out = so.len();
                        obytes.set_from_vec(so);
                    }
                }
            } else if cls == "IOMobileFramebufferShim" {
                static FB_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
                if selector != 4
                    && selector != 5
                    && selector != 6
                    && FB_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 32
                {
                    super::xpc::console_line(
                        process,
                        format_args!(
                            "SimFB method: pid={} sel={} in_s={} in_b={} out_s={} out_b={}",
                            process.pid,
                            selector,
                            scalars.len(),
                            inband.len(),
                            scalar_out,
                            inband_out
                        ),
                    );
                }
                let metrics = render_display_metrics();
                let (pw, ph) = fb_panel.map(|p| (p.width, p.height))
                    .unwrap_or((metrics.render_width, metrics.render_height));
                let display = fb_panel.map(|p| p.index).unwrap_or(0);
                let rotation_deg = fb_panel.map(|p| p.rotation as u16).unwrap_or(0);
                let panel_on = if display == 1 { &INNER_PANEL_ON } else { &PANEL_ON };
                if fb_panel.is_some() && matches!(selector, 8 | 12 | 25) {
                    super::xpc::console_line(process, format_args!(
                        "SimFB panel pid={} display={display} {pw}x{ph} selector={selector} input={:?}",
                        process.pid, scalars.first()));
                }
                let ppi = metrics.effective_ppi;
                if selector == 8 && scalar_out >= 2 {
                    oscal[0] = pw as u64;
                    oscal[1] = ph as u64;
                } else if selector == 28 && scalar_out >= 1 {
                    oscal[0] = ppi as u64;
                } else if selector == 29 && inband_out >= 8 {
                    let w_mm = (pw as f32) * 25.4 / (ppi as f32);
                    let h_mm = (ph as f32) * 25.4 / (ppi as f32);
                    obytes[0..4].copy_from_slice(&w_mm.to_le_bytes());
                    obytes[4..8].copy_from_slice(&h_mm.to_le_bytes());
                } else if selector == 12 && !scalars.is_empty() {
                    panel_on.store(scalars[0] != 0, Ordering::Release);
                } else if selector == 18 && scalar_out >= 1 {
                    oscal[0] = 1;
                } else if selector == 19 && scalar_out >= 1 {
                    // Wait/query real 120Hz OH_NativeVSync timestamp (24 MHz Mach ticks).
                    // Release guestGate across the VSync wait so backboardd's HID touch
                    // thread is never blocked while CARenderServer waits for VSync.
                    let (_, ts) = if let (Some(leave), Some(enter)) =
                        (process.wait_leave, process.wait_enter)
                    {
                        unsafe { leave() };
                        let r = wait_next_vsync(20);
                        unsafe { enter() };
                        r
                    } else {
                        wait_next_vsync(20)
                    };
                    let ts_ns = if ts != 0 { ts } else { monotonic_now_ns() };
                    oscal[0] = super::ns_to_mach_ticks(ts_ns);
                    if scalar_out >= 2 {
                        oscal[1] = super::ns_to_mach_ticks(VSYNC_PERIOD_NS.load(Ordering::Acquire));
                    }
                } else if selector == 20 && scalar_out >= 1 {
                    oscal[0] = super::ns_to_mach_ticks(VSYNC_PERIOD_NS.load(Ordering::Acquire));
                } else if selector == 25 && scalar_out >= 1 {
                    oscal[0] = u64::from(panel_on.load(Ordering::Acquire));
                } else if selector == 4 && scalar_out >= 1 {
                    let sid = SWAP_COUNTER
                        .fetch_add(1, Ordering::Relaxed)
                        .wrapping_add(1);
                    if sid <= 5 {
                        super::xpc::console_line(
                            process,
                            format_args!("SimFB SwapBegin: pid={} sid={sid}", process.pid),
                        );
                    }
                    oscal[0] = sid as u64;
                } else if selector == 5 {
                    static SWAP_END_LOGS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
                    if inband.len() >= 0xac {
                        let mut base_off = 0x98 + tv_swap_delta(super::sysctl::tv_guest(), inband.len());
                        let mut swap_id =
                            u32::from_le_bytes(inband[base_off..base_off + 4].try_into().unwrap());
                        let mut layers = [0u32; 4];
                        for (idx, layer) in (1..=4usize).enumerate() {
                            let off = base_off + layer * 4;
                            layers[idx] =
                                u32::from_le_bytes(inband[off..off + 4].try_into().unwrap());
                        }
                        // iOS 27.3 (24C69) shifts IOMobileFramebuffer SwapEnd swap_id/layers
                        // by +0x40 (from 0x98 to 0xd8) inside the 2096-byte struct.
                        if base_off == 0x98 && swap_id == 0 && layers == [0; 4] && inband.len() >= 0xec {
                            let alt_off = 0xd8usize;
                            let alt_swap_id = u32::from_le_bytes(
                                inband[alt_off..alt_off + 4].try_into().unwrap(),
                            );
                            let mut alt_layers = [0u32; 4];
                            for (idx, layer) in (1..=4usize).enumerate() {
                                let off = alt_off + layer * 4;
                                alt_layers[idx] =
                                    u32::from_le_bytes(inband[off..off + 4].try_into().unwrap());
                            }
                            if alt_swap_id != 0 || alt_layers != [0; 4] {
                                base_off = alt_off;
                                swap_id = alt_swap_id;
                                layers = alt_layers;
                            }
                        }
                        let (waits, signals) = parse_swap_end_events(process.pid, &inband);
                        if SWAP_END_LOGS[display].fetch_add(1, Ordering::Relaxed) < 8 {
                            let mode_dbg = decide_scanout_mode(
                                &layers,
                                SYSTEM_OVERLAY_COUNT.load(Ordering::Acquire),
                                pw,
                                ph,
                            );
                            let mode_str = match mode_dbg {
                                Some(ScanoutMode::DirectScanout { surface_id }) => {
                                    format!("Direct({surface_id})")
                                }
                                Some(ScanoutMode::GpuComposite {
                                    base_surface_id,
                                    overlay_count,
                                    ..
                                }) => format!("GpuComp({base_surface_id}+{overlay_count})"),
                                Some(ScanoutMode::LegacyCpuFallback { surface_id }) => {
                                    format!("CpuFallback({surface_id})")
                                }
                                None => "None".to_string(),
                            };
                            super::xpc::console_line(
                                process,
                                format_args!(
                                    "SimFB SwapEnd: pid={} display={display} swap={swap_id} off={base_off:#x} in_b={} layers={:?} mode={mode_str} waits={} signals={}",
                                    process.pid,
                                    inband.len(),
                                    layers,
                                    waits.len(),
                                    signals.len(),
                                ),
                            );
                        }
                        boost_thread_qos_interactive();
                        if PRESENT_GPU_CALLBACK.load(Ordering::Acquire) != 0 {
                            enqueue_async_swap(PendingAsyncSwap {
                                swap_id,
                                display: display as u8,
                                rotation_deg,
                                layers,
                                waits,
                                signals,
                                panel_w: pw,
                                panel_h: ph,
                            });
                        } else {
                            for (ev_id, wait_val) in waits {
                                let _ = wait_shared_event(ev_id, wait_val, 1000);
                            }
                            if is_active_duo_display(display as u8) {
                                #[cfg(all(feature = "metal-renderer", not(windows)))]
                                crate::ohos_swapchain::set_source_rotation_deg(u32::from(rotation_deg));
                                present_iosurface_layers(Some(process), swap_id, &layers, pw, ph);
                            }
                            for (ev_id, sig_val) in signals {
                                let _ = signal_shared_event(ev_id, sig_val);
                            }
                        }
                    } else if SWAP_END_LOGS[display].fetch_add(1, Ordering::Relaxed) < 8 {
                        super::xpc::console_line(
                            process,
                            format_args!(
                                "SimFB SwapEnd short: pid={} in_b={} in_s={}",
                                process.pid,
                                inband.len(),
                                scalars.len()
                            ),
                        );
                    }
                }
            } else if cls == "AppleARMBacklight" {
                match selector {
                    0 => {
                        // Set display brightness via scalar (0..=0x10000 or f32 bits) or 4-byte f32 inband
                        let norm = if !scalars.is_empty() {
                            let raw = scalars[0];
                            if raw <= 0x10000 {
                                (raw as f32 / 65536.0).clamp(0.0, 1.0)
                            } else {
                                let f = f32::from_bits(raw as u32);
                                if f.is_finite() {
                                    f.clamp(0.0, 1.0)
                                } else {
                                    0.5
                                }
                            }
                        } else if inband.len() >= 4 {
                            let f = f32::from_le_bytes(inband[..4].try_into().unwrap());
                            if f.is_finite() {
                                f.clamp(0.0, 1.0)
                            } else {
                                0.5
                            }
                        } else {
                            display_brightness()
                        };
                        set_display_brightness(norm, true);
                    }
                    1 => {
                        // Get display brightness
                        let b = display_brightness();
                        if scalar_out >= 1 {
                            oscal[0] = (b * 65536.0).round() as u64;
                        }
                        if scalar_out >= 2 {
                            oscal[1] = u64::from(b.to_bits());
                        }
                    }
                    _ => {}
                }
            } else if matches!(
                cls.as_str(),
                "IOAudioEngine" | "IOAudioEngineInput" | "IOAudio2Device" | "AppleHDA"
            ) {
                let is_input = cls == "IOAudioEngineInput";
                match selector {
                    0 => {
                        // Start audio output or microphone input
                        let rate = scalars.first().copied().unwrap_or(48_000) as u32;
                        let ch = scalars
                            .get(1)
                            .copied()
                            .unwrap_or(if is_input { 1 } else { 2 })
                            as u32;
                        let ret = if is_input {
                            audio_input_control(true, rate, ch)
                        } else {
                            audio_output_control(true, rate, ch)
                        };
                        if ret != 0 {
                            out.ret = ret;
                            return Some(out);
                        }
                    }
                    1 => {
                        // Stop audio output or microphone input
                        let rate = super::devices::audio::sample_rate();
                        let ch = if is_input {
                            super::devices::audio::input_channels()
                        } else {
                            super::devices::audio::output_channels()
                        };
                        let _ = if is_input {
                            audio_input_control(false, rate, ch)
                        } else {
                            audio_output_control(false, rate, ch)
                        };
                    }
                    2 => {
                        // Write PCM S16LE output samples
                        let rate = scalars
                            .first()
                            .copied()
                            .unwrap_or(u64::from(super::devices::audio::sample_rate()))
                            as u32;
                        let ch = scalars
                            .get(1)
                            .copied()
                            .unwrap_or(u64::from(super::devices::audio::output_channels()))
                            as u32;
                        let written = audio_output_write(&inband, rate, ch);
                        if written < 0 {
                            out.ret = written;
                            return Some(out);
                        }
                        if scalar_out >= 1 {
                            oscal[0] = written as u64;
                        }
                    }
                    3 => {
                        // Read captured microphone PCM S16LE samples
                        if !is_mic_permission_granted() {
                            out.ret = K_IO_RETURN_NOT_PERMITTED;
                            return Some(out);
                        }
                        if ool_out_addr != 0 && ool_out_cap > 0 {
                            let cap = (ool_out_cap as usize).min(65536);
                            let mut buf = vec![0u8; cap];
                            let n = audio_input_read(&mut buf);
                            if n < 0 {
                                out.ret = n;
                                return Some(out);
                            }
                            let n_usize = (n as usize).min(cap);
                            if n_usize > 0 {
                                let write_cb = process.copy_out?;
                                if unsafe {
                                    write_cb(
                                        process.host_context,
                                        ool_out_addr,
                                        buf.as_ptr(),
                                        n_usize,
                                    )
                                } != 0
                                {
                                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                                    return Some(out);
                                }
                            }
                            ool_written = n_usize as u64;
                            inband_out = 0;
                            obytes.clear();
                            if scalar_out >= 1 {
                                oscal[0] = ool_written;
                            }
                        } else {
                            let n = audio_input_read(&mut obytes);
                            if n < 0 {
                                out.ret = n;
                                return Some(out);
                            }
                            inband_out = (n as usize).min(obytes.len());
                            if scalar_out >= 1 {
                                oscal[0] = inband_out as u64;
                            }
                        }
                    }
                    4 => {
                        // Set/get output volume
                        if let Some(&raw) = scalars.first() {
                            let vol = if raw <= 0x10000 {
                                (raw as f32 / 65536.0).clamp(0.0, 1.0)
                            } else {
                                f32::from_bits(raw as u32).clamp(0.0, 1.0)
                            };
                            set_audio_volume(vol);
                        }
                        if scalar_out >= 1 {
                            oscal[0] = (audio_volume() * 65536.0).round() as u64;
                        }
                    }
                    5 => {
                        // Query audio engine status
                        let running = if is_input {
                            super::devices::audio::input_running()
                        } else {
                            super::devices::audio::output_running()
                        };
                        if scalar_out >= 1 {
                            oscal[0] = u64::from(running);
                        }
                        if scalar_out >= 2 {
                            oscal[1] = u64::from(super::devices::audio::sample_rate());
                        }
                        if scalar_out >= 3 {
                            oscal[2] = u64::from(if is_input {
                                super::devices::audio::input_channels()
                            } else {
                                super::devices::audio::output_channels()
                            });
                        }
                        if scalar_out >= 4 {
                            oscal[3] = u64::from(is_mic_permission_granted());
                        }
                    }
                    _ => {}
                }
            } else if cls == "IOBluetoothHCIController" || cls == "AppleBluetoothModule" {
                match selector {
                    0 => {
                        // Query CoreBluetooth CBManagerState & powered_on
                        if scalar_out >= 1 {
                            oscal[0] = u64::from(bluetooth_state());
                        }
                        if scalar_out >= 2 {
                            oscal[1] = u64::from(bluetooth_powered_on());
                        }
                    }
                    1 => {
                        // Set Bluetooth power state
                        let on = scalars.first().copied().unwrap_or(1) != 0;
                        let st = if on {
                            CB_MANAGER_STATE_POWERED_ON
                        } else {
                            CB_MANAGER_STATE_POWERED_OFF
                        };
                        set_bluetooth_state(st, on);
                    }
                    2 => {
                        // Read local 6-byte Bluetooth MAC address
                        if inband_out >= BT_LOCAL_MAC_ADDR.len() {
                            obytes[..BT_LOCAL_MAC_ADDR.len()].copy_from_slice(&BT_LOCAL_MAC_ADDR);
                            inband_out = BT_LOCAL_MAC_ADDR.len();
                        }
                    }
                    3 => {
                        // Toggle BLE/classic scan state
                        let scanning = scalars.first().copied().unwrap_or(0) != 0;
                        super::devices::bluetooth::set_bluetooth_scanning(scanning);
                        if scalar_out >= 1 {
                            oscal[0] = u64::from(scanning);
                        }
                    }
                    _ => {}
                }
            } else if conforms_smc {
                const SMC_BLOCK: usize = 0xa8;
                const SMC_RESULT: usize = 0x28;
                const SMC_COMMAND: usize = 0x2a;
                const SMC_GET_KEY_FROM_INDEX: u8 = 8;
                const SMC_KEY_NOT_FOUND: u8 = 0x84;
                const SMC_KEY_INDEX_RANGE_ERROR: u8 = 0xb8;
                if selector > 2 {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
                if selector == 2 {
                    if inband.len() < SMC_BLOCK || inband_out < SMC_BLOCK {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                        return Some(out);
                    }
                    inband_out = SMC_BLOCK;
                    obytes.resize(SMC_BLOCK, 0);
                    obytes.copy_from_slice(&inband[..SMC_BLOCK]);
                    obytes[SMC_RESULT] = if inband[SMC_COMMAND] == SMC_GET_KEY_FROM_INDEX {
                        SMC_KEY_INDEX_RANGE_ERROR
                    } else {
                        SMC_KEY_NOT_FOUND
                    };
                }
            } else if cls == "AppleKeyStore" && selector == 7 && scalar_out >= 1 {
                // `aks_get_lock_state`: no passcode (2) | unlocked since boot (4).
                oscal[0] = 2 | 4;
            } else if cls == "AppleKeyStore" && selector == 10 {
                // `aks_wrap_key(handle, class, [flags]; inband=key) -> wrapped key, class`
                // RFC 3394 AES-256-KW / RFC 5649 AES-256-KWP bound to (handle, class).
                let handle = scalars.first().copied().unwrap_or(0) as i32;
                let key_cls = scalars.get(1).copied().unwrap_or(0) as u32;
                match super::aks::wrap_key(handle, key_cls, &inband) {
                    Ok(wrapped) => {
                        if inband_out < wrapped.len() {
                            out.ret = K_IO_RETURN_NO_SPACE;
                            return Some(out);
                        }
                        inband_out = wrapped.len();
                        obytes.set_from_slice(&wrapped);
                        if scalar_out >= 1 {
                            oscal[0] = key_cls as u64;
                        }
                    }
                    Err(code) => {
                        out.ret = code;
                        return Some(out);
                    }
                }
            } else if cls == "AppleKeyStore" && selector == 11 {
                // `aks_unwrap_key(handle, class; inband=wrapped) -> key`
                let handle = scalars.first().copied().unwrap_or(0) as i32;
                let wanted_cls = scalars.get(1).copied().unwrap_or(0) as u32;
                match super::aks::unwrap_key(handle, wanted_cls, &inband) {
                    Ok(plain) => {
                        if inband_out < plain.len() {
                            out.ret = K_IO_RETURN_NO_SPACE;
                            return Some(out);
                        }
                        inband_out = plain.len();
                        obytes.set_from_slice(&plain);
                    }
                    Err(code) => {
                        out.ret = code;
                        return Some(out);
                    }
                }
            } else if cls == "AppleKeyStore" && (selector == 17 || selector == 35) {
                // `aks_get_device_state` (17) / `aks_get_extended_device_state` (35):
                // DER SET of key/value SEQUENCEs with `sls` = 3 (no passcode / unlocked).
                const AKS_UNLOCKED_STATE: [u8; 12] = [
                    0x31, 10, 0x30, 8, 0x0c, 3, b's', b'l', b's', 0x02, 1, 3,
                ];
                if scalars.len() != 1 || !inband.is_empty() || scalar_out != 0 {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                if inband_out < AKS_UNLOCKED_STATE.len() {
                    out.ret = K_IO_RETURN_NO_SPACE;
                    return Some(out);
                }
                inband_out = AKS_UNLOCKED_STATE.len();
                obytes.set_from_slice(&AKS_UNLOCKED_STATE);
            } else if cls == "AppleKeyStore" && selector == 43 {
                // `aks_ref_key_*` multiplexer (0x2b): scalar[0] = keybag handle,
                // inband = DER dict with operation "o", output = DER reply (usually 32 KiB OOL).
                if is_async {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
                if scalars.len() != 1 || inband.is_empty() || scalar_out != 0 {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let handle = scalars[0] as i32;
                match super::aks::ref_key_method(handle, &inband) {
                    Ok(resp) => {
                        if ool_out_cap > 0 {
                            if ool_out_addr == 0 {
                                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                                return Some(out);
                            }
                            if (resp.len() as u64) > ool_out_cap {
                                out.ret = K_IO_RETURN_NO_SPACE;
                                return Some(out);
                            }
                            if !resp.is_empty() {
                                let Some(write_cb) = process.copy_out else {
                                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                                    return Some(out);
                                };
                                if unsafe {
                                    write_cb(process.host_context, ool_out_addr, resp.as_ptr(), resp.len())
                                } != 0
                                {
                                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                                    return Some(out);
                                }
                            }
                            ool_written = resp.len() as u64;
                            inband_out = 0;
                            obytes.clear();
                        } else {
                            if inband_out < resp.len() {
                                out.ret = K_IO_RETURN_NO_SPACE;
                                return Some(out);
                            }
                            inband_out = resp.len();
                            obytes.set_from_slice(&resp);
                        }
                    }
                    Err(code) => {
                        out.ret = code;
                        return Some(out);
                    }
                }
            } else if cls == "AppleCredentialManager" {
                // ACMKernelControl's command dispatcher ('DRCS' magic at +0, cmd id at +4).
                if selector == 2 && scalar_out >= 1 {
                    // updateLogLevelFromKext: log level 0.
                    oscal[0] = 0;
                    inband_out = 0;
                    obytes.clear();
                } else if selector == 0 {
                    match super::acm::handle_drcs(&inband, inband_out) {
                        Ok(resp) => {
                            inband_out = resp.len();
                            obytes.set_from_slice(&resp);
                        }
                        Err(code) => {
                            out.ret = code;
                            return Some(out);
                        }
                    }
                } else {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
            } else if cls == "IOPMrootDomain" && selector == 17 && scalar_out >= 1 {
                // `kPMRequestIdleSleepRevert` -> 1 (system awake)
                oscal[0] = 1;
            } else if conforms_hid_ev {
                if selector == 2 {
                    let hinge = hid::hinge::USAGE.matches(primary_page, primary_usage)
                        && scalars.first().copied() == Some(u64::from(hid::hinge::EVENT_TYPE));
                    let orientation = primary_page == USAGE_PAGE_SENSOR
                        && primary_usage == USAGE_DEVICE_ORIENTATION
                        && scalars.first().copied() == Some(10);
                    if hinge || orientation {
                        let ts = super::ns_to_mach_ticks(monotonic_now_ns());
                        let (hinge_pkt, orient_pkt);
                        let raw = if hinge {
                            let angle = f64::from(DUO_HINGE_ANGLE_MILLIDEG.load(Ordering::Acquire)) / 1000.;
                            hinge_pkt = hid::hinge::sample(ts, node_id, angle, 0.);
                            hinge_pkt.as_wire_bytes()
                        } else {
                            orient_pkt = hid::orientation::build_element(
                                ts, node_id, CURRENT_ORIENTATION.load(Ordering::Acquire),
                            );
                            orient_pkt.as_wire_bytes()
                        };
                        let elem_size = raw.len();
                        if ool_out_addr != 0 && ool_out_cap > 0 {
                            if ool_out_cap < elem_size as u64 {
                                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                                return Some(out);
                            }
                            let write_cb = process.copy_out?;
                            if unsafe {
                                write_cb(
                                    process.host_context,
                                    ool_out_addr,
                                    raw.as_ptr(),
                                    elem_size,
                                )
                            } != 0
                            {
                                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                                return Some(out);
                            }
                            ool_written = elem_size as u64;
                            inband_out = 0;
                            obytes.clear();
                        } else {
                            if inband_out < elem_size {
                                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                                return Some(out);
                            }
                            inband_out = elem_size;
                            obytes.set_from_slice(raw);
                        }
                    } else {
                    let elem_size = std::mem::size_of::<HidKeyboardElement>();
                    let mut match_ev = HidKeyboardEventData::default();
                    if inband.len() >= elem_size {
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                inband.as_ptr().add(std::mem::size_of::<HidEventHeader>()),
                                (&mut match_ev as *mut HidKeyboardEventData).cast::<u8>(),
                                std::mem::size_of::<HidKeyboardEventData>(),
                            );
                        }
                    }
                    if primary_page != USAGE_PAGE_TELEPHONY
                        || primary_usage != USAGE_TELEPHONY_PHONE
                        || scalars.first().copied() != Some(3)
                        || match_ev.usage_page as u32 != USAGE_PAGE_TELEPHONY
                        || match_ev.usage as u32 != USAGE_RINGER
                    {
                        out.ret = K_IO_RETURN_UNSUPPORTED;
                        return Some(out);
                    }
                    let elem = HidKeyboardElement {
                        h: HidEventHeader {
                            timestamp: super::ns_to_mach_ticks(monotonic_now_ns()),
                            sender: node_id,
                            options: 1,
                            attribute_length: 0,
                            event_count: 1,
                        },
                        e: HidKeyboardEventData {
                            size: std::mem::size_of::<HidKeyboardEventData>() as u32,
                            event_type: 3,
                            options: 1,
                            depth: 0,
                            reserved: [0; 3],
                            usage_page: USAGE_PAGE_TELEPHONY as u16,
                            usage: USAGE_RINGER as u16,
                            down: u32::from(RINGER_ON.load(Ordering::Acquire)),
                            flags: 0,
                            press_count: 0,
                        },
                    };
                    let raw = unsafe {
                        std::slice::from_raw_parts(
                            (&elem as *const HidKeyboardElement).cast::<u8>(),
                            elem_size,
                        )
                    };
                    if ool_out_addr != 0 && ool_out_cap > 0 {
                        if ool_out_cap < elem_size as u64 {
                            out.ret = K_IO_RETURN_BAD_ARGUMENT;
                            return Some(out);
                        }
                        let write_cb = process.copy_out?;
                        if unsafe {
                            write_cb(process.host_context, ool_out_addr, raw.as_ptr(), elem_size)
                        } != 0
                        {
                            out.ret = K_IO_RETURN_BAD_ARGUMENT;
                            return Some(out);
                        }
                        ool_written = elem_size as u64;
                        inband_out = 0;
                        obytes.clear();
                    } else {
                        if inband_out < elem_size {
                            out.ret = K_IO_RETURN_BAD_ARGUMENT;
                            return Some(out);
                        }
                        inband_out = elem_size;
                        obytes.set_from_slice(raw);
                    }
                    }
                } else if selector > 1 {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
            } else if !accepting_user_client(&cls) {
                out.ret = K_IO_RETURN_UNSUPPORTED;
                return Some(out);
            }

            if let Some(var_bytes) = var_ool_reply {
                let var_len = var_bytes.len() as u32;
                out.set_ool(var_bytes);
                out.push_inband(&[]);
                out.push_u32(var_len); // var_outputCnt
                out.push_u32(oscal.len() as u32);
                for &s in oscal.iter() {
                    out.push_u64(s);
                }
            } else {
                obytes.truncate(inband_out);
                out.push_inband(&obytes);
                if is_var_output {
                    out.set_ool(Vec::new());
                    out.push_u32(0); // var_outputCnt
                }
                out.push_u32(oscal.len() as u32);
                for &s in oscal.iter() {
                    out.push_u64(s);
                }
                if !is_var_output {
                    out.push_u64(ool_written);
                }
            }
            Some(out)
        }
        2836..=2842
        | 2815
        | 2819
        | 2822..=2825
        | 2845..=2848
        | 2852
        | 2853
        | 2875
        | 2876
        | 2891 => {
            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                eprintln!("[iokit_sim] unsupported pid={} id={}", process.pid, rq.id);
            }
            out.ret = IOReturn::Unsupported.code() as i32;
            Some(out)
        }
        _ => None,
    }
}

/// Synchronous `mach_msg2` entry point for Simulator Mode IOKit RPCs (`2800..2895`).
pub(super) fn message2(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    let options = a[1];
    // Require SEND+RCV synchronous RPC.
    if (options & 0x3) != 0x3 {
        return None;
    }
    let id = (a[4] >> 32) as u32;
    let mut remote = a[3] as u32;
    if !(2800..=2899).contains(&id) && IOKitRoutine::from_raw(id).is_none() {
        return None;
    }
    let (read_cb, write_cb) = (process.copy_in?, process.copy_out?);

    let (send_addr, rcv_addr, send_size, rcv_cap) = if (options & 0x1_0000_0000) != 0 {
        // MACH64_MSG_VECTOR
        let mut v0 = [0u8; 24];
        if unsafe { read_cb(process.host_context, a[0], v0.as_mut_ptr(), 24) } != 0 {
            return Some(MachMsgReturn::SendInvalidData.code());
        }
        let data = read_u64(&v0, 0)?;
        let rcv_override = read_u64(&v0, 8)?;
        let s_sz = read_u32(&v0, 16)? as usize;
        let r_sz = read_u32(&v0, 20)? as usize;
        (
            data,
            if rcv_override != 0 { rcv_override } else { data },
            s_sz,
            r_sz,
        )
    } else {
        let hi = (a[2] >> 32) as usize;
        let lo = (a[2] & 0xffff_ffff) as usize;
        let s_sz = if (24..=16384).contains(&hi) { hi } else { lo };
        (a[0], a[0], s_sz, (a[6] as u32) as usize)
    };

    if remote == 0 && (24..=16384).contains(&send_size) {
        let mut hdr = [0u8; 16];
        if unsafe { read_cb(process.host_context, send_addr, hdr.as_mut_ptr(), hdr.len()) } == 0 {
            let hdr_remote = read_u32(&hdr, 8).unwrap_or(0);
            if hdr_remote != 0 {
                remote = hdr_remote;
            }
        }
    }
    if remote == 0 {
        return Some(MachMsgReturn::SendInvalidDest.code());
    }
    let Some(handle) = lookup_handle(process, remote) else {
        static MISS_LOGS: AtomicU32 = AtomicU32::new(0);
        if MISS_LOGS.fetch_add(1, Ordering::Relaxed) < 32 {
            super::xpc::console_line(
                process,
                format_args!(
                    "SimIOKitMiss: pid={} id={id} remote=0x{remote:x} opts=0x{options:x}",
                    process.pid
                ),
            );
        }
        return None;
    };

    if !(24..=16384).contains(&send_size) {
        return Some(MachMsgReturn::SendInvalidData.code());
    }
    if !process.ports.has_send(remote) && !process.ports.acquire_send(remote) {
        return Some(MachMsgReturn::SendInvalidDest.code());
    }
    let local = (a[3] >> 32) as u32;
    let rcv_name = (a[5] >> 32) as u32;
    if local == 0 || (rcv_name != 0 && local != rcv_name) || !process.ports.is_reply(local) {
        return Some(MachMsgReturn::RcvInvalidName.code());
    }

    let mut req_buf = vec![0u8; send_size];
    if unsafe { read_cb(process.host_context, send_addr, req_buf.as_mut_ptr(), send_size) } != 0 {
        return Some(MachMsgReturn::SendInvalidData.code());
    }
    req_buf[4..8].copy_from_slice(&(send_size as u32).to_le_bytes());
    let Some(parsed) = ParsedMigRequest::parse(&req_buf) else {
        return Some(MachMsgReturn::SendInvalidData.code());
    };
    if parsed.id != id || parsed.remote != remote || parsed.local != local {
        return Some(MachMsgReturn::SendInvalidData.code());
    }

    let t0 = std::time::Instant::now();
    let spec = serve_iokit_request(process, handle, &parsed)?;
    let elapsed_ms = t0.elapsed().as_millis();
    if elapsed_ms >= 500 {
        super::xpc::console_line(
            process,
            format_args!(
                "SimIOKitSlow: pid={} id={id} remote=0x{remote:x} ms={elapsed_ms}",
                process.pid
            ),
        );
    }
    let trailer_len = requested_trailer_len(options);
    let reply_bytes = match spec.encode(process, id, local, trailer_len) {
        Ok(b) => b,
        Err(code) => return Some(code),
    };
    if reply_bytes.len() > rcv_cap {
        return Some(MachMsgReturn::RcvTooLarge.code());
    }
    if unsafe {
        write_cb(
            process.host_context,
            rcv_addr,
            reply_bytes.as_ptr(),
            reply_bytes.len(),
        )
    } != 0
    {
        return Some(MachMsgReturn::RcvInvalidData.code());
    }
    Some(MachMsgReturn::Success.code())
}

// ---- C-ABI Exports for Native VPM Simulator & ArkTS XComponent Bridge ----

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duo_secondary_canvas_is_backed_before_pruning() {
        let mut reg = SimRegistry::default();
        if let Some(path) = std::env::var_os("HM_TEST_DUO_REGISTRY") {
            let root = parse_os_binary(&std::fs::read(path).unwrap()).unwrap();
            add_node_recursive(&mut reg, &root, None);
        } else {
            build_fallback_minimal_registry(&mut reg);
            assert!(attach_duo_panels(&mut reg).is_none());
            let outer = reg.nodes.iter().position(|n| n.name == "disp0").unwrap();
            let fb = reg.nodes.iter().position(|n| n.cls == "IOMobileFramebufferShim").unwrap();
            let mut inner = reg.nodes[outer].clone();
            inner.name = "dispsec".into();
            let props = inner.props.as_dict_mut().unwrap();
            dict_set(props, "canvas-width", OsValue::data(2007u32.to_le_bytes().to_vec()));
            dict_set(props, "canvas-height", OsValue::num32(2853));
            reg.nodes.push(inner);
            reg.nodes[outer].children.push(fb);
            for i in 0..2 {
                let mut display = reg.nodes[outer].clone();
                display.name = format!("display{i}");
                display.props = OsValue::dict(vec![
                    ("display-index", OsValue::num32(i)),
                    ("surface-type", OsValue::num32(i + 1)),
                    ("display-rotation", OsValue::num32(i * 270)),
                ]);
                reg.nodes.push(display);
            }
        }
        let panels = attach_duo_panels(&mut reg).unwrap();
        reg.duo_panels = Some(panels);
        prune_unbacked_display_subsystems(&mut reg);
        sync_display_timing(&mut reg);
        assert_ne!(reg.nodes[panels[0].node].id, reg.nodes[panels[1].node].id);
        for (p, (w, h, transform)) in panels.into_iter().zip([(1398, 2034, 0), (2007, 2853, 3)]) {
            let fb = &reg.nodes[p.node];
            assert_eq!(dt_u32(fb, "NormalModeWidth"), Some(w));
            assert_eq!(dt_u32(fb, "NormalModeHeight"), Some(h));
            assert_eq!(dt_u32(fb, "IOFBTransform"), Some(transform));
        }
        let count = reg.nodes.len();
        assert_eq!(attach_duo_panels(&mut reg).unwrap()[1].node, panels[1].node);
        assert_eq!(reg.nodes.len(), count);
    }

    #[test]
    fn duo_inner_orientation_survives_flat_host_samples() {
        for raw in 1..=6 {
            assert_eq!(panel_orientation(raw, false, 3), raw);
        }
        for (raw, expected) in [(1, 3), (2, 4), (3, 3), (4, 4), (5, 3), (6, 3)] {
            assert_eq!(panel_orientation(raw, true, 1), expected);
        }
        assert_eq!(panel_orientation(5, true, 4), 4);
        assert_eq!(panel_orientation(6, true, 4), 4);
    }

    #[test]
    fn fallback_registry_publishes_core_simulator_services_and_keys() {
        let mut reg = SimRegistry::default();
        build_fallback_minimal_registry(&mut reg);
        post_process_registry(&mut reg);

        assert!(!match_all(
            &reg,
            &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOMobileFramebuffer"))])
        )
        .is_empty());
        assert!(!match_all(
            &reg,
            &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOCoreSurfaceRoot"))])
        )
        .is_empty());
        assert!(!match_all(
            &reg,
            &OsValue::dict(vec![("IOProviderClass", OsValue::str("AppleKeyStore"))])
        )
        .is_empty());
        assert!(!match_all(
            &reg,
            &OsValue::dict(vec![("IOProviderClass", OsValue::str("AppleSMC"))])
        )
        .is_empty());
        assert!(!match_all(
            &reg,
            &OsValue::dict(vec![("BSD Name", OsValue::str("en0"))])
        )
        .is_empty());
        assert!(entry_from_path(&reg, "IODeviceTree:/chosen").is_some());
        let arm_io_idx = entry_from_path(&reg, "IODeviceTree:/arm-io")
            .expect("IODeviceTree:/arm-io must exist for MobileGestalt");
        assert_eq!(
            reg.nodes[arm_io_idx].props.get("soc-generation").and_then(|v| v.as_bytes()),
            Some(&b"H17\0"[..])
        );
    }

    #[test]
    fn direct_scanout_bypass_switches_to_gpu_composite_when_overlay_present() {
        use crate::iosurface::{table as surf_table, GpuBacking};

        let base_id = surf_table().insert_test_surface(1080, 2400, 0x4247_5241);
        let overlay_id = surf_table().insert_test_surface(1080, 240, 0x4247_5241);
        let cpu_only_id = surf_table().insert_test_surface(1080, 2400, 0x4247_5241);

        assert!(surf_table().register_gpu_image(
            base_id,
            GpuBacking {
                vk_image: 0x1001,
                width: 1080,
                height: 2400,
                vk_format: 44,
                is_private_gpu: true,
                owner_pid: 99,
                is_fullscreen_candidate: true,
                ..Default::default()
            }
        ));
        assert!(surf_table().register_gpu_image(
            overlay_id,
            GpuBacking {
                vk_image: 0x2002,
                width: 1080,
                height: 240,
                vk_format: 44,
                is_private_gpu: true,
                owner_pid: 26,
                is_fullscreen_candidate: false,
                ..Default::default()
            }
        ));

        // 1. Fullscreen GPU surface + 0 system overlays + single SwapEnd layer -> DirectScanout
        assert_eq!(
            decide_scanout_mode(&[base_id, 0, 0, 0], 0, 1080, 2400),
            Some(ScanoutMode::DirectScanout {
                surface_id: base_id
            })
        );

        // 2. System overlay active (e.g. notification banner / Control Center) -> GpuComposite
        assert_eq!(
            decide_scanout_mode(&[base_id, 0, 0, 0], 1, 1080, 2400),
            Some(ScanoutMode::GpuComposite {
                base_surface_id: base_id,
                overlay_surface_ids: [0, 0, 0, 0],
                overlay_count: 0,
            })
        );

        // 3. Multi-layer SwapEnd (base + overlay GPU IOSurface) -> GpuComposite with overlay listed
        assert_eq!(
            decide_scanout_mode(&[base_id, overlay_id, 0, 0], 0, 1080, 2400),
            Some(ScanoutMode::GpuComposite {
                base_surface_id: base_id,
                overlay_surface_ids: [overlay_id, 0, 0, 0],
                overlay_count: 1,
            })
        );

        // 4. Legacy CPU-only surface without VkImage -> LegacyCpuFallback
        assert_eq!(
            decide_scanout_mode(&[cpu_only_id, 0, 0, 0], 0, 1080, 2400),
            Some(ScanoutMode::LegacyCpuFallback {
                surface_id: cpu_only_id
            })
        );

        surf_table().release_global(base_id);
        surf_table().release_global(overlay_id);
        surf_table().release_global(cpu_only_id);
    }

    #[test]
    fn tv_guest_swap_layout_and_display_profiles() {
        assert_eq!(tv_swap_delta(None, 0x830), 0);
        for model in ["AppleTV14,1", "HomeAccessory17,1"] {
            let tv = TvGuest::from_model(model);
            assert_eq!(tv_swap_delta(tv, 0xac), 0);
            assert_eq!(tv_swap_delta(tv, 0x830), 0x40);
            let (w, h, ppi) = harmonios_format::iokit_registry::builtin_panel_for_model(model).unwrap();
            let metrics = compute_scaled_framebuffer_dims(w, h, ppi, 1.0);
            assert_eq!((metrics.render_width, metrics.render_height, metrics.display_scale), (w, h, 2));
        }
    }

    #[test]
    fn homeview_volume_validates_and_preserves_persona() {
        let root = std::env::temp_dir().join(format!("hm-home-volume-{}", std::process::id()));
        let mut reg = SimRegistry { ios_root: Some(root.clone()), ..Default::default() };
        let mut req = [0; 504];
        req[..8].copy_from_slice(b"apfsuuid");
        assert_eq!(create_homeview_volume(&mut reg, &req), Err(K_IO_RETURN_BAD_ARGUMENT));
        req[56..92].copy_from_slice(b"abcd1234-1234-1234-abcd-001122334455");
        assert_eq!(create_homeview_volume(&mut reg, &req), Ok(7));
        assert_eq!(create_homeview_volume(&mut reg, &req), Ok(7));
        req[56] = b'0';
        assert_eq!(create_homeview_volume(&mut reg, &req), Err(K_IO_RETURN_NO_SPACE));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn render_scale_computes_balanced_1080p_and_performance_tiers_and_updates_iomfb() {
        // Default panel scale on @3x phones is exact @2x (2/3 per axis) preserving 420x933 pt layout
        let default_scale = default_render_scale_for_panel(1260, 2800);
        assert!((default_scale - (2.0 / 3.0)).abs() < 0.001);
        let two_x = compute_scaled_framebuffer_dims(1260, 2800, 460, default_scale);
        assert_eq!(two_x.render_width, 840);
        assert_eq!(two_x.render_height, 1866);
        assert_eq!(two_x.display_scale, 2);
        let native = compute_scaled_framebuffer_dims(1260, 2800, 460, 1.0);
        assert_eq!(native.render_width, 1260);
        assert_eq!(native.render_height, 2800);
        assert_eq!(native.display_scale, 3);
        assert_eq!(native.effective_ppi, 460);
        // Sub-1125px explicit downscale drops to @2x so logical width never squeezes < 375pt
        let narrow = compute_scaled_framebuffer_dims(1260, 2800, 460, 1080.0 / 1260.0);
        assert_eq!(narrow.render_width, 1080);
        assert_eq!(narrow.display_scale, 2);
        // Physical width in mm stays consistent with proportional effective PPI
        let native_mm = 1260.0 * 25.4 / 460.0;
        let scaled_mm = narrow.render_width as f32 * 25.4 / narrow.effective_ppi as f32;
        assert!((native_mm - scaled_mm).abs() < 0.3);

        // Performance tier (0.65x) drops to 2x display scale and cuts pixel count by >55%
        let perf = compute_scaled_framebuffer_dims(1260, 2800, 460, 0.65);
        assert_eq!(perf.display_scale, 2);
        assert!(
            u64::from(perf.render_width) * u64::from(perf.render_height)
                < (1260u64 * 2800u64) / 2
        );

        // Spec parser handles named tiers and floats
        assert_eq!(parse_render_scale_spec("quarter", 1260, 2800), Some(0.5));
        assert_eq!(parse_render_scale_spec("1/4", 1260, 2800), Some(0.5));
        assert_eq!(parse_render_scale_spec("native", 1260, 2800), Some(1.0));
        assert_eq!(parse_render_scale_spec("performance", 1260, 2800), Some(0.65));
        assert_eq!(parse_render_scale_spec("0.75", 1260, 2800), Some(0.75));
        assert_eq!(parse_render_scale_spec("0.10", 1260, 2800), Some(0.40)); // clamped

        // Verify IOMobileFramebufferShim registry sync reflects scaled dimensions
        let prev_w = PANEL_WIDTH.swap(1260, Ordering::SeqCst);
        let prev_h = PANEL_HEIGHT.swap(2800, Ordering::SeqCst);
        let prev_ppi = PANEL_PPI.swap(460, Ordering::SeqCst);
        let prev_scale = RENDER_SCALE_BITS.load(Ordering::SeqCst);
        set_display_render_tier(RenderScaleTier::Performance);
        let mut reg = SimRegistry::default();
        build_fallback_minimal_registry(&mut reg);
        post_process_registry(&mut reg);
        let fb = reg
            .nodes
            .iter()
            .find(|n| n.cls == "IOMobileFramebufferShim")
            .unwrap();
        assert_eq!(
            fb.props.get("NormalModeWidth").and_then(|v| v.integer()),
            Some(u64::from(perf.render_width))
        );
        assert_eq!(
            fb.props.get("NormalModeHeight").and_then(|v| v.integer()),
            Some(u64::from(perf.render_height))
        );
        // Restore globals
        PANEL_WIDTH.store(prev_w, Ordering::SeqCst);
        PANEL_HEIGHT.store(prev_h, Ordering::SeqCst);
        PANEL_PPI.store(prev_ppi, Ordering::SeqCst);
        RENDER_SCALE_BITS.store(prev_scale, Ordering::SeqCst);
    }

    static SCHED_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn game_mode_throttles_only_non_critical_background_daemons() {
        let _guard = SCHED_TEST_LOCK.lock().unwrap();
        super::super::vpm_proc::set_va_slot_capacity(
            false,
            0,
            super::super::vpm_proc::LEGACY_VA_SLOT_CAP,
        );

        set_foreground_game_pid(0);
        assert!(!is_game_mode_active());
        assert!(!should_throttle_background_daemon("/usr/libexec/chronod", 50));

        // Activate Game Mode for foreground game PID 120
        set_foreground_game_pid(120);
        assert!(is_game_mode_active());
        assert_eq!(foreground_game_pid(), 120);

        // Non-critical background daemons are throttled (both full path and basename)
        assert!(should_throttle_background_daemon("/usr/libexec/PerfPowerServices", 30));
        assert!(should_throttle_background_daemon("/System/Library/PrivateFrameworks/ChronoCore.framework/Support/chronod", 31));
        assert!(should_throttle_background_daemon("dasd", 32));
        assert!(should_throttle_background_daemon("UserEventAgent", 33));
        assert!(should_throttle_background_daemon("photoanalysisd", 34));
        assert!(should_throttle_background_daemon("aonsensed", 35));
        assert!(should_throttle_background_daemon("hangtracerd", 36));
        assert!(background_daemon_throttle_delay_ms("chronod", 31) > 0);

        // Foreground game itself and critical system daemons are NEVER throttled
        assert!(!should_throttle_background_daemon("chronod", 120));
        assert!(!should_throttle_background_daemon("/sbin/launchd", 1));
        assert!(!should_throttle_background_daemon("/usr/libexec/backboardd", 10));
        assert!(!should_throttle_background_daemon("SpringBoard", 11));
        assert!(!should_throttle_background_daemon("audiomxd", 12));
        assert!(!should_throttle_background_daemon("containermanagerd", 13));
        assert!(!should_throttle_background_daemon("runningboardd", 14));
        assert_eq!(background_daemon_throttle_delay_ms("backboardd", 10), 0);

        set_foreground_game_pid(0);
        assert!(!is_game_mode_active());
    }

    #[test]
    fn shared_text_mode_uncaps_background_daemon_throttling_and_preserves_legacy_55_slot_guard() {
        let _guard = SCHED_TEST_LOCK.lock().unwrap();

        // 1. Legacy 55-slot cache under slot pressure (53/55) throttles non-critical daemons
        //    even outside Game Mode, while keeping critical daemons unthrottled.
        set_foreground_game_pid(0);
        super::super::vpm_proc::set_va_slot_capacity(
            false,
            53,
            super::super::vpm_proc::LEGACY_VA_SLOT_CAP,
        );
        let legacy_cap = va_slot_capacity_report();
        assert!(!legacy_cap.shared_text_active);
        assert_eq!(legacy_cap.used_slots, 53);
        assert_eq!(legacy_cap.max_slots, 55);
        assert!(should_throttle_background_daemon("/usr/libexec/chronod", 45));
        assert!(should_throttle_background_daemon("dasd", 46));
        assert!(background_daemon_throttle_delay_ms("dasd", 46) > 0);
        assert!(!should_throttle_background_daemon("SpringBoard", 11));
        assert!(!should_throttle_background_daemon("/usr/libexec/backboardd", 10));

        // 2. Shared-TEXT mode active with 180 concurrent processes (180/512):
        //    uncaps background daemon throttling completely (even if Game Mode is active).
        set_foreground_game_pid(120);
        super::super::vpm_proc::set_va_slot_capacity(
            true,
            180,
            super::super::vpm_proc::SHARED_TEXT_VA_SLOT_CAP,
        );
        let mut st = false;
        let mut used = 0u32;
        let mut max = 0u32;
        let active = unsafe { hm_iokit_va_slot_capacity(&mut st, &mut used, &mut max) };
        assert!(active && st);
        assert_eq!(used, 180);
        assert_eq!(max, 512);
        assert!(!should_throttle_background_daemon("/usr/libexec/PerfPowerServices", 30));
        assert!(!should_throttle_background_daemon("/usr/libexec/chronod", 31));
        assert!(!should_throttle_background_daemon("dasd", 180));
        assert_eq!(background_daemon_throttle_delay_ms("chronod", 31), 0);

        // Restore legacy clean state
        set_foreground_game_pid(0);
        super::super::vpm_proc::set_va_slot_capacity(
            false,
            0,
            super::super::vpm_proc::LEGACY_VA_SLOT_CAP,
        );
    }

    #[test]
    fn vsync_tick_wakes_waiter_and_tracks_120hz_period() {
        let before = VSYNC_SEQ.load(Ordering::Acquire);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            on_vsync_tick(123_456_789_000, 8_333_333, before + 1, true);
        });
        let (seq, ts) = wait_next_vsync(100);
        handle.join().unwrap();
        assert!(seq > before);
        assert_eq!(ts, 123_456_789_000);
        let (_, period, _, hw) = vsync_stats();
        assert_eq!(period, 8_333_333);
        assert!(hw);
    }

    #[test]
    fn add_backlight_service_creates_apple_arm_backlight_once() {
        let mut reg = SimRegistry::default();
        build_fallback_minimal_registry(&mut reg);
        let count_before = reg
            .nodes
            .iter()
            .filter(|n| n.cls == "AppleARMBacklight")
            .count();
        add_backlight_service(&mut reg);
        add_backlight_service(&mut reg);
        let nodes: Vec<_> = reg
            .nodes
            .iter()
            .filter(|n| n.cls == "AppleARMBacklight")
            .collect();
        assert!(count_before <= 1);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].props.get("backlight-control"), Some(&OsValue::Bool(true)));
        assert!(nodes[0].props.get("IODisplayParameters").is_some());
        assert!(nodes[0]
            .props
            .get("backlight-calibration-parameters")
            .is_some());
        assert!(accepting_user_client("AppleARMBacklight"));
    }

    #[test]
    fn projected_app_window_routes_owner_pid_gpu_surface_independently() {
        use crate::iosurface::{table as surf_table, GpuBacking};
        use std::sync::atomic::AtomicU64;

        static CAPTURED_WIN: AtomicU64 = AtomicU64::new(0);
        static CAPTURED_SC: AtomicU64 = AtomicU64::new(0);
        static CAPTURED_SURF: AtomicU32 = AtomicU32::new(0);
        static CAPTURED_DIRECT: AtomicBool = AtomicBool::new(false);

        extern "C" fn test_present(
            window_id: u64,
            swapchain_handle: u64,
            _swap_id: u32,
            surface_id: u32,
            direct_scanout: bool,
        ) -> bool {
            CAPTURED_WIN.store(window_id, Ordering::Release);
            CAPTURED_SC.store(swapchain_handle, Ordering::Release);
            CAPTURED_SURF.store(surface_id, Ordering::Release);
            CAPTURED_DIRECT.store(direct_scanout, Ordering::Release);
            true
        }

        let app_pid = 4101u32;
        let other_pid = 4102u32;
        let app_sid = surf_table().insert_test_surface(1080, 2400, 0x4247_5241);
        let other_sid = surf_table().insert_test_surface(1080, 2400, 0x4247_5241);

        assert!(surf_table().register_gpu_image(
            app_sid,
            GpuBacking {
                vk_image: 0x3001,
                width: 1080,
                height: 2400,
                vk_format: 44,
                is_private_gpu: true,
                owner_pid: app_pid,
                is_fullscreen_candidate: true,
                ..Default::default()
            }
        ));
        assert!(surf_table().register_gpu_image(
            other_sid,
            GpuBacking {
                vk_image: 0x3002,
                width: 1080,
                height: 2400,
                vk_format: 44,
                is_private_gpu: true,
                owner_pid: other_pid,
                is_fullscreen_candidate: true,
                ..Default::default()
            }
        ));

        let bid = c"com.example.App";
        assert!(unsafe {
            hm_vpm_attach_app_window(app_pid, 0xAA01, 0xBB02, bid.as_ptr(), Some(test_present))
        });

        let mut out_win = 0u64;
        let mut out_sc = 0u64;
        assert!(unsafe { hm_vpm_lookup_app_window(app_pid, &mut out_win, &mut out_sc) });
        assert_eq!((out_win, out_sc), (0xAA01, 0xBB02));

        assert!(try_present_projected_surface(7, app_sid, true));
        assert_eq!(CAPTURED_WIN.load(Ordering::Acquire), 0xAA01);
        assert_eq!(CAPTURED_SC.load(Ordering::Acquire), 0xBB02);
        assert_eq!(CAPTURED_SURF.load(Ordering::Acquire), app_sid);
        assert!(CAPTURED_DIRECT.load(Ordering::Acquire));

        // Unprojected PID falls through to primary display path.
        assert!(!try_present_projected_surface(8, other_sid, true));

        assert!(hm_vpm_detach_app_window(app_pid));
        assert!(!try_present_projected_surface(9, app_sid, true));

        surf_table().release_global(app_sid);
        surf_table().release_global(other_sid);
    }

    #[test]
    fn cleanup_process_detaches_projected_app_window() {
        let pid = 4201u32;
        assert!(attach_app_window(ProjectedWindow {
            pid,
            window_id: 0xCC01,
            swapchain_handle: 0xDD02,
            bundle_id: "com.example.Cleanup".to_string(),
            present_cb: None,
        }));
        assert!(lookup_app_window(pid).is_some());
        cleanup_process(pid);
        assert!(lookup_app_window(pid).is_none());
    }

    #[test]
    fn post_process_registry_injects_hid_touch_and_button_services() {
        let mut reg = SimRegistry::default();
        reg.nodes.push(RegNode {
            name: "Root".to_string(),
            cls: "IORegistryEntry".to_string(),
            chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
            id: 0x1_0000_0001,
            planes: PLANE_IO_SERVICE,
            props: OsValue::Dict(Vec::new()),
            parent: None,
            children: vec![1],
        });
        reg.nodes.push(RegNode {
            name: "arm-io".to_string(),
            cls: "AppleARMPE".to_string(),
            chain: vec![
                "AppleARMPE".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: 0x1_0000_0100,
            planes: PLANE_IO_SERVICE,
            props: OsValue::Dict(Vec::new()),
            parent: Some(0),
            children: Vec::new(),
        });

        post_process_registry(&mut reg);

        for (page, usage, expected_name) in [
            (USAGE_PAGE_DIGITIZER, USAGE_TOUCH_SCREEN, "touchscreen"),
            (USAGE_PAGE_CONSUMER, USAGE_CONSUMER_CONTROL, "buttons"),
        ] {
            let node = reg
                .nodes
                .iter()
                .find(|n| {
                    node_conforms(n, "IOHIDEventService")
                        && n.props.get("PrimaryUsagePage").and_then(|v| v.integer())
                            == Some(u64::from(page))
                        && n.props.get("PrimaryUsage").and_then(|v| v.integer())
                            == Some(u64::from(usage))
                })
                .expect("missing synthesized IOHIDEventService");
            assert_eq!(node.name, expected_name);
            assert_eq!(
                node.props.get("HIDServiceSupport"),
                Some(&OsValue::Bool(true))
            );
            assert_eq!(
                node.props.get("IOUserClientClass").and_then(|v| match v {
                    OsValue::String(s) => Some(s.as_str()),
                    _ => None,
                }),
                Some("IOHIDEventServiceUserClient")
            );
        }
    }

    fn build_mig_inband(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(bytes);
        while (buf.len() & 3) != 0 {
            buf.push(0);
        }
    }

    fn build_mig_cstr(buf: &mut Vec<u8>, s: &str) {
        let len = (s.len() + 1) as u32;
        buf.extend_from_slice(&0u32.to_le_bytes()); // offset
        buf.extend_from_slice(&len.to_le_bytes()); // count
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
        while (buf.len() & 3) != 0 {
            buf.push(0);
        }
    }

    #[test]
    fn hid_matching_notification_finds_touchscreen_by_hid_service_support() {
        ensure_registry_loaded();
        let process = Process::new(4320, 1, 1);
        // Exact `Matching` dict from iOS 27 `IOHIDEventServicePlugin.plugin/Info.plist`:
        // `{ "HIDServiceSupport": true }`.
        let match_dict = OsValue::dict(vec![("HIDServiceSupport", OsValue::Bool(true))]);
        let match_bin = serialize_os_binary(&match_dict);

        let mut data = Vec::new();
        build_mig_cstr(&mut data, "IOServiceFirstMatch");
        build_mig_inband(&mut data, &match_bin);
        let rq = ParsedMigRequest {
            id: 2884, // io_service_add_notification_bin_64
            remote: 0x103,
            local: 0x203,
            ports: [0x303, 0, 0, 0, 0, 0, 0, 0],
            nports: 1,
            ool_addr: 0,
            ool_size: 0,
            has_ool: false,
            data: &data,
        };
        let reply = serve_iokit_request(&process, IoHandle::IoMain, &rq)
            .expect("2884 should be handled");
        assert_eq!(reply.ret, 0);
        assert_eq!(reply.ports.len(), 1);
        let iter_port = reply.ports[0];
        assert_ne!(iter_port, 0);

        // Drain iterator via `io_iterator_next` (2802) and verify `touchscreen` is matched.
        let mut saw_touchscreen = false;
        let mut touchscreen_port = 0u32;
        for _ in 0..32 {
            let next_rq = ParsedMigRequest {
                id: 2802,
                remote: iter_port,
                local: 0x203,
                ports: [0; 8],
                nports: 0,
                ool_addr: 0,
                ool_size: 0,
                has_ool: false,
                data: &[],
            };
            let next_rep = serve_iokit_request(
                &process,
                lookup_handle(&process, iter_port).expect("iterator handle"),
                &next_rq,
            )
            .expect("2802 should be handled");
            let svc_port = next_rep.ports[0];
            if svc_port == 0 {
                break;
            }
            if let Some(IoHandle::Object { node }) = lookup_handle(&process, svc_port) {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if reg.nodes[node].name == "touchscreen" {
                    saw_touchscreen = true;
                    touchscreen_port = svc_port;
                }
            }
        }
        assert!(saw_touchscreen, "touchscreen not matched by HIDServiceSupport=true");

        // Verify `io_service_match_property_table_bin` (2882) matches touchscreen.
        let mut match_data = Vec::new();
        build_mig_inband(&mut match_data, &match_bin);
        let m_rq = ParsedMigRequest {
            id: 2882,
            remote: touchscreen_port,
            local: 0x203,
            ports: [0; 8],
            nports: 0,
            ool_addr: 0,
            ool_size: 0,
            has_ool: false,
            data: &match_data,
        };
        let m_rep = serve_iokit_request(
            &process,
            lookup_handle(&process, touchscreen_port).expect("touchscreen handle"),
            &m_rq,
        )
        .expect("2882 should be handled");
        assert_eq!(m_rep.ret, 0);
        assert_eq!(read_u32(&m_rep.payload, 0), Some(1));

        cleanup_process(process.pid);
    }

    #[test]
    fn hid_event_service_open_map_notify_and_touch_delivery_end_to_end() {
        ensure_registry_loaded();
        let mut process = Process::new(4321, 1, 1);

        // Stub `map_file` callback so `io_connect_map_memory_into_task` succeeds in unit tests.
        unsafe extern "C" fn stub_map_file(
            _ctx: *const core::ffi::c_void,
            address: *mut u64,
            _size: u64,
            _prot: u32,
            _flags: u32,
            _fd: i32,
            _offset: u64,
        ) -> u32 {
            unsafe {
                *address = 0x7000_0000;
            }
            0
        }
        process.map_file = Some(stub_map_file);

        // Locate the `touchscreen` node in the loaded registry.
        let touch_node = {
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            reg.nodes
                .iter()
                .position(|n| {
                    node_conforms(n, "IOHIDEventService")
                        && n.props.get("PrimaryUsagePage").and_then(|v| v.integer())
                            == Some(u64::from(USAGE_PAGE_DIGITIZER))
                        && n.props.get("PrimaryUsage").and_then(|v| v.integer())
                            == Some(u64::from(USAGE_TOUCH_SCREEN))
                })
                .expect("touchscreen node must exist")
        };
        let touch_obj_port = alloc_object_port(&process, Some(touch_node));
        assert_ne!(touch_obj_port, 0);

        // 1. `IOServiceOpen(touchscreen, task, 'esuc', &connect)` (MIG 2862)
        let mut open_data = Vec::new();
        open_data.extend_from_slice(&HID_EVENT_SERVICE_CLIENT_TYPE.to_le_bytes());
        let open_rq = ParsedMigRequest {
            id: 2862,
            remote: touch_obj_port,
            local: 0x203,
            ports: [0; 8],
            nports: 0,
            ool_addr: 0,
            ool_size: 0,
            has_ool: false,
            data: &open_data,
        };
        let open_rep = serve_iokit_request(
            &process,
            lookup_handle(&process, touch_obj_port).unwrap(),
            &open_rq,
        )
        .expect("2862 should be handled");
        assert_eq!(open_rep.ret, 0);
        let conn_port = open_rep.ports[0];
        assert_ne!(conn_port, 0);

        // 2. `IOConnectMapMemory64(connect, 0, ...)` (MIG 2863)
        let map_data = 0u32.to_le_bytes();
        let map_rq = ParsedMigRequest {
            id: 2863,
            remote: conn_port,
            local: 0x203,
            ports: [0; 8],
            nports: 0,
            ool_addr: 0,
            ool_size: 0,
            has_ool: false,
            data: &map_data,
        };
        let map_rep = serve_iokit_request(
            &process,
            lookup_handle(&process, conn_port).unwrap(),
            &map_rq,
        )
        .expect("2863 should be handled");
        assert_eq!(map_rep.ret, 0);
        assert_eq!(read_u64(&map_rep.payload, 0), Some(0x7000_0000));
        assert_eq!(read_u64(&map_rep.payload, 8), Some(HID_QUEUE_BYTES));

        // 3. `IOConnectSetNotificationPort(connect, 0, notify_port, 0)` (MIG 2867)
        let notify_port = process.ports.allocate_receive().expect("notify receive port");
        let notif_rq = ParsedMigRequest {
            id: 2867,
            remote: conn_port,
            local: 0x203,
            ports: [notify_port, 0, 0, 0, 0, 0, 0, 0],
            nports: 1,
            ool_addr: 0,
            ool_size: 0,
            has_ool: false,
            data: &[],
        };
        let notif_rep = serve_iokit_request(
            &process,
            lookup_handle(&process, conn_port).unwrap(),
            &notif_rq,
        )
        .expect("2867 should be handled");
        assert_eq!(notif_rep.ret, 0);

        // 4. Inject a Down + Up touch and verify `IOSharedDataQueue` tail advances with 2x188B elements.
        inject_hid_touch(0, 0, 0.5, 0.5, 1_000_000);
        inject_hid_touch(0, 2, 0.5, 0.5, 2_000_000);
        {
            let hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
            let svc = hid
                .services
                .iter()
                .find(|s| s.node == touch_node)
                .expect("hid service binding");
            assert_eq!(svc.owner_pid, process.pid);
            assert_eq!(svc.notify_port, notify_port);
            assert!(!svc.host_queue.is_null());
            let tail = unsafe { (*(svc.host_queue.add(2) as *const AtomicU32)).load(Ordering::Acquire) };
            let expected_entry = 4 + 2 * (std::mem::size_of::<HidDigitizerElement>() as u32);
            assert_eq!(tail, 2 * expected_entry);
        }

        cleanup_process(process.pid);
    }

    #[test]
    fn post_process_registry_registers_audio_and_bluetooth_nodes() {
        let mut reg = SimRegistry::default();
        build_fallback_minimal_registry(&mut reg);
        post_process_registry(&mut reg);

        assert!(!match_all(&reg, &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOAudioEngine"))])).is_empty());
        assert!(!match_all(&reg, &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOAudioEngineInput"))])).is_empty());
        assert!(!match_all(&reg, &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOBluetoothHCIController"))])).is_empty());

        assert!(accepting_user_client("IOAudioEngine"));
        assert!(accepting_user_client("IOAudioEngineInput"));
        assert!(accepting_user_client("IOBluetoothHCIController"));
    }

    #[test]
    fn brightness_bridge_updates_registry_and_invokes_host_callback() {
        static LAST_CB_BITS: AtomicU32 = AtomicU32::new(0);
        static CB_CALLS: AtomicU32 = AtomicU32::new(0);
        extern "C" fn on_brightness(level: f32) {
            LAST_CB_BITS.store(level.to_bits(), Ordering::Release);
            CB_CALLS.fetch_add(1, Ordering::AcqRel);
        }

        LAST_CB_BITS.store(0, Ordering::Release);
        CB_CALLS.store(0, Ordering::Release);
        set_brightness_callback(Some(on_brightness));

        // Guest update notifies host callback
        set_display_brightness(0.75, true);
        assert!((display_brightness() - 0.75).abs() < 1e-5);
        assert_eq!(CB_CALLS.load(Ordering::Acquire), 1);
        assert!((f32::from_bits(LAST_CB_BITS.load(Ordering::Acquire)) - 0.75).abs() < 1e-5);

        // Host -> guest sync does not re-trigger host callback
        set_display_brightness(0.25, false);
        assert!((display_brightness() - 0.25).abs() < 1e-5);
        assert_eq!(CB_CALLS.load(Ordering::Acquire), 1);

        // Property extraction supports IODisplayParameters fixed-point brightness
        let props = OsValue::dict(vec![(
            "IODisplayParameters",
            OsValue::dict(vec![(
                "brightness",
                OsValue::dict(vec![("value", OsValue::num64(0x4000))]),
            )]),
        )]);
        let extracted = extract_brightness_from_os_value(&props).expect("brightness extracted");
        assert!((extracted - 0.25).abs() < 1e-4);

        set_brightness_callback(None);
    }

    #[test]
    fn audio_and_mic_bridge_routes_callbacks_and_enforces_permission() {
        static OUT_BYTES: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn out_ctrl(_start: bool, _rate: u32, _ch: u32) -> i32 {
            0
        }
        extern "C" fn out_write(_ptr: *const u8, len: usize, _rate: u32, _ch: u32) -> i32 {
            OUT_BYTES.fetch_add(len, Ordering::AcqRel);
            len as i32
        }
        extern "C" fn in_ctrl(_start: bool, _rate: u32, _ch: u32) -> i32 {
            0
        }
        extern "C" fn in_read(out_ptr: *mut u8, cap: usize) -> i32 {
            let n = cap.min(4);
            unsafe {
                std::ptr::write_bytes(out_ptr, 0x5A, n);
            }
            n as i32
        }

        OUT_BYTES.store(0, Ordering::Release);
        set_audio_callbacks(Some(out_ctrl), Some(out_write), Some(in_ctrl), Some(in_read));
        set_mic_permission(true);

        assert_eq!(audio_output_control(true, 48_000, 2), 0);
        assert_eq!(audio_output_write(&[1, 2, 3, 4], 48_000, 2), 4);
        assert_eq!(OUT_BYTES.load(Ordering::Acquire), 4);

        let mut cap_buf = [0u8; 8];
        assert_eq!(audio_input_control(true, 48_000, 1), 0);
        assert_eq!(audio_input_read(&mut cap_buf), 4);
        assert_eq!(&cap_buf[..4], &[0x5A, 0x5A, 0x5A, 0x5A]);

        // Denied mic permission blocks capture cleanly
        set_mic_permission(false);
        assert_eq!(audio_input_control(true, 48_000, 1), K_IO_RETURN_NOT_PERMITTED);
        assert_eq!(audio_input_read(&mut cap_buf), K_IO_RETURN_NOT_PERMITTED);

        set_mic_permission(true);
        set_audio_callbacks(None, None, None, None);
    }

    #[test]
    fn bluetooth_bridge_tracks_power_and_cb_state() {
        set_bluetooth_state(CB_MANAGER_STATE_POWERED_OFF, false);
        assert_eq!(bluetooth_state(), CB_MANAGER_STATE_POWERED_OFF);
        assert!(!bluetooth_powered_on());

        set_bluetooth_state(CB_MANAGER_STATE_POWERED_ON, true);
        assert_eq!(bluetooth_state(), CB_MANAGER_STATE_POWERED_ON);
        assert!(bluetooth_powered_on());
    }

    #[test]
    fn shared_event_registry_and_swap_end_wait_signal_roundtrip() {
        // 1. Registering with port=0 allocates a non-zero fallback port; explicit port preserves it.
        let (wait_id, wait_port) = register_shared_event(31, 0x1903);
        let (sig_id, sig_port) = register_shared_event(31, 0);
        assert_ne!(wait_id, 0);
        assert_eq!(wait_port, 0x1903);
        assert_ne!(sig_id, 0);
        assert_ne!(sig_port, 0);
        assert_eq!(lookup_shared_event(31, wait_port), wait_id);
        assert_eq!(lookup_shared_event(31, sig_port), sig_id);

        // 2. Signal monotonicity and wait behavior.
        assert!(!wait_shared_event(wait_id, 1, 0));
        assert_eq!(signal_shared_event(wait_id, 5), 5);
        assert_eq!(signal_shared_event(wait_id, 3), 5);
        assert!(wait_shared_event(wait_id, 5, 0));

        // 3. Parse SwapEnd 1760-byte payload (wait at 0x2a8/0x50, signal at 0x2bc/0x78).
        let mut payload = vec![0u8; 1760];
        payload[0x2a8..0x2ac].copy_from_slice(&wait_port.to_le_bytes());
        payload[0x50..0x58].copy_from_slice(&5u64.to_le_bytes());
        payload[0x2bc + 4..0x2bc + 8].copy_from_slice(&sig_port.to_le_bytes());
        payload[0x78 + 8..0x78 + 16].copy_from_slice(&7u64.to_le_bytes());

        let (waits, signals) = parse_swap_end_events(31, &payload);
        assert_eq!(waits, vec![(wait_id, 5)]);
        assert_eq!(signals, vec![(sig_id, 7)]);

        // 4. Signaling from SwapEnd advances the signal event so backboardd frame 3 does not stall.
        for (ev, val) in signals {
            signal_shared_event(ev, val);
        }
        assert_eq!(shared_event_value(sig_id), 7);
        assert!(wait_shared_event(sig_id, 7, 0));

        // 5. Unregister cleans up table entries cleanly.
        unregister_shared_event(31, wait_port, wait_id);
        unregister_shared_event(31, sig_port, sig_id);
        assert_eq!(lookup_shared_event(31, wait_port), 0);
        assert_eq!(lookup_shared_event(31, sig_port), 0);
    }

    #[test]
    fn iphone_duo_profile_and_state_guards() {
        static DUO_LOCK: Mutex<()> = Mutex::new(());
        let _guard = DUO_LOCK.lock().unwrap();

        let (name, subtype, island, idiom) = device_profile_for_machine("iPhone19,4");
        assert_eq!(name, b"iPhone Duo\0");
        assert_eq!(subtype, 2034);
        assert_eq!(island, Some(144));
        assert_eq!(idiom, b"phone\0");

        let (prev_angle, prev_posture, prev_crease) = duo_state_snapshot();
        let prev_w = PANEL_WIDTH.load(Ordering::SeqCst);
        let prev_h = PANEL_HEIGHT.load(Ordering::SeqCst);
        let prev_ppi = PANEL_PPI.load(Ordering::SeqCst);
        let prev_hz = PANEL_REFRESH_HZ.load(Ordering::SeqCst);

        // Hinge clamping and posture clamping
        set_duo_hinge_state(-12.5, DUO_POSTURE_FOLDED);
        let (angle, posture, _) = duo_state_snapshot();
        assert_eq!(angle, 0.0);
        assert_eq!(posture, DUO_POSTURE_FOLDED);

        set_duo_hinge_state(245.0, 99);
        let (angle, posture, _) = duo_state_snapshot();
        assert_eq!(angle, 180.0);
        assert_eq!(posture, DUO_POSTURE_EXPANDED);

        set_duo_hinge_state(92.25, DUO_POSTURE_HALF_FOLDED);
        let (angle, posture, _) = duo_state_snapshot();
        assert!((angle - 92.25).abs() < 0.002);
        assert_eq!(posture, DUO_POSTURE_HALF_FOLDED);

        set_duo_hinge_state(f32::NAN, DUO_POSTURE_EXPANDED);
        let (angle, posture, _) = duo_state_snapshot();
        assert_eq!(angle, 180.0);
        assert_eq!(posture, DUO_POSTURE_EXPANDED);

        // Crease rect sanitization
        set_duo_crease_rect(f32::NAN, f32::INFINITY, -10.0, f32::NEG_INFINITY);
        let (_, _, crease) = duo_state_snapshot();
        assert_eq!(crease, [0.0, 0.0, 0.0, 0.0]);

        set_duo_crease_rect(300.0, 0.0, 26.0, 890.0);
        let (_, _, crease) = duo_state_snapshot();
        assert_eq!(crease, [300.0, 0.0, 26.0, 890.0]);

        // Display geometry range guards
        set_display_geometry(1878, 2670, 458, 120);
        assert_eq!(PANEL_WIDTH.load(Ordering::SeqCst), 1878);
        assert_eq!(PANEL_HEIGHT.load(Ordering::SeqCst), 2670);
        assert_eq!(PANEL_PPI.load(Ordering::SeqCst), 458);
        assert_eq!(PANEL_REFRESH_HZ.load(Ordering::SeqCst), 120);

        // Out-of-range values leave existing geometry intact
        set_display_geometry(32, 0, 50, 15);
        assert_eq!(PANEL_WIDTH.load(Ordering::SeqCst), 1878);
        assert_eq!(PANEL_HEIGHT.load(Ordering::SeqCst), 2670);
        assert_eq!(PANEL_PPI.load(Ordering::SeqCst), 458);
        assert_eq!(PANEL_REFRESH_HZ.load(Ordering::SeqCst), 120);

        set_display_geometry(63, 63, 1001, 241);
        assert_eq!(PANEL_WIDTH.load(Ordering::SeqCst), 1878);
        assert_eq!(PANEL_HEIGHT.load(Ordering::SeqCst), 2670);
        assert_eq!(PANEL_PPI.load(Ordering::SeqCst), 458);
        assert_eq!(PANEL_REFRESH_HZ.load(Ordering::SeqCst), 120);

        // C ABI entry points forward properly
        hm_iokit_set_duo_hinge(45.5, DUO_POSTURE_HALF_FOLDED);
        hm_iokit_set_duo_crease(10.0, 20.0, 30.0, 40.0);
        hm_iokit_set_display_geometry(1398, 2034, 458, 120);
        let (angle, posture, crease) = duo_state_snapshot();
        assert!((angle - 45.5).abs() < 0.002);
        assert_eq!(posture, DUO_POSTURE_HALF_FOLDED);
        assert_eq!(crease, [10.0, 20.0, 30.0, 40.0]);
        assert_eq!(PANEL_WIDTH.load(Ordering::SeqCst), 1398);
        assert_eq!(PANEL_HEIGHT.load(Ordering::SeqCst), 2034);

        // Restore globals
        set_duo_hinge_state(prev_angle, prev_posture);
        set_duo_crease_rect(prev_crease[0], prev_crease[1], prev_crease[2], prev_crease[3]);
        PANEL_WIDTH.store(prev_w, Ordering::SeqCst);
        PANEL_HEIGHT.store(prev_h, Ordering::SeqCst);
        PANEL_PPI.store(prev_ppi, Ordering::SeqCst);
        PANEL_REFRESH_HZ.store(prev_hz, Ordering::SeqCst);
    }
}
