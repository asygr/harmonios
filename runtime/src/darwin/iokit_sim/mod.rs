//! Registry-backed IOKit, `IOMobileFramebufferShim`, `IOHIDEventService`, `AppleKeyStore`,
//! `IOPMrootDomain`, `AppleSMC`, `AppleAPFSContainer`, and `IOSurfaceRoot` kernel subsystem
//! for the iOS Simulator kernel.
//!
//! 100% Pure Rust. Zero Go, Zero Python.

use harmonios_format::iokit_registry::TvGuest;
use super::{Process, TrapFrame};
use crate::darwin::abi::{KernReturn, MachMsgReturn, ARM64_PAGE_MASK};
use crate::darwin::hid::{
    self, HidDeviceMotionEvent, HidDigitizerElement, HidDigitizerEventData, HidEventHeader,
    HidKeyboardElement, HidKeyboardEventData, HidWirePacket,
};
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


mod device_identity;
mod dispatch;
mod dispatch_method;
mod display;
mod ffi;
mod hid_runtime;
mod mig_codec;
mod registry;
mod shared_event;
mod swap;
mod virtual_services;
#[cfg(test)]
mod tests;

pub use display::*;
pub use ffi::*;
pub use hid_runtime::*;
pub use registry::*;
pub use shared_event::*;

use dispatch::*;
use dispatch_method::*;
pub(super) use mig_codec::message2;
use mig_codec::*;
use swap::*;
use virtual_services::*;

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

