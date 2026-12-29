//! Modular Rust-first GPU renderer core for Harmonios on HarmonyOS NEXT (Maleoon 920C / Vulkan 1.3).
//!
//! Consolidates GPU state management, per-PID glass/blur descriptors, complete
//! Metal render-encoder state tracking & replay, O(1) command-buffer completion
//! queues, hardware capability flags, and frame-time P95/P99 telemetry into
//! memory-safe Rust — shrinking the C++ layer to a thin ObjC ABI shim.

pub mod bridge;
pub mod encoder_state;
pub mod glass_registry;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

/// Verified Vulkan hardware capabilities detected once at device creation.
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuCapabilities {
    pub api_minor: u32,
    pub queue_count: u32,
    pub has_dynamic_rendering: bool,
    pub has_synchronization2: bool,
    pub has_timeline_semaphore: bool,
    pub has_shader_tile_image: bool,
    pub has_subpass_shading: bool,
    pub has_unified_host_cached_memory: bool,
    pub has_ohos_external_memory: bool,
    pub has_dual_src_blend: bool,
    pub has_lazily_allocated_memory: bool,
    pub has_logic_op: bool,
    pub has_imageless_framebuffer: bool,
    pub has_descriptor_update_template: bool,
    pub has_inline_uniform_block: bool,
    pub has_astc_decode_mode: bool,
    pub max_compute_work_group_invocations: u32,
    pub max_bound_descriptor_sets: u32,
    pub min_storage_buffer_offset_alignment: u64,
}

static CAPS_INITIALIZED: AtomicBool = AtomicBool::new(false);
static CAPS: Mutex<GpuCapabilities> = Mutex::new(GpuCapabilities {
    api_minor: 0,
    queue_count: 1,
    has_dynamic_rendering: false,
    has_synchronization2: false,
    has_timeline_semaphore: false,
    has_shader_tile_image: false,
    has_subpass_shading: false,
    has_unified_host_cached_memory: false,
    has_ohos_external_memory: false,
    has_dual_src_blend: false,
    has_lazily_allocated_memory: false,
    has_logic_op: false,
    has_imageless_framebuffer: false,
    has_descriptor_update_template: false,
    has_inline_uniform_block: false,
    has_astc_decode_mode: false,
    max_compute_work_group_invocations: 0,
    max_bound_descriptor_sets: 0,
    min_storage_buffer_offset_alignment: 0,
});

pub fn set_capabilities(caps: GpuCapabilities) {
    *CAPS.lock().unwrap_or_else(|e| e.into_inner()) = caps;
    CAPS_INITIALIZED.store(true, Ordering::Release);
}

pub fn capabilities() -> GpuCapabilities {
    if !CAPS_INITIALIZED.load(Ordering::Acquire) {
        return GpuCapabilities::default();
    }
    *CAPS.lock().unwrap_or_else(|e| e.into_inner())
}

#[no_mangle]
pub extern "C" fn hm_gpu_supports_memoryless_targets() -> bool {
    capabilities().has_lazily_allocated_memory
}

/// Rolling frame-time ring buffer (last 256 frames in microseconds) for P50/P95/P99 telemetry.
const FRAME_RING_LEN: usize = 256;

struct FrameRing {
    samples_us: [u32; FRAME_RING_LEN],
    cursor: usize,
    filled: usize,
}

impl FrameRing {
    const fn new() -> Self {
        Self {
            samples_us: [0; FRAME_RING_LEN],
            cursor: 0,
            filled: 0,
        }
    }

    fn push(&mut self, us: u32) {
        self.samples_us[self.cursor] = us;
        self.cursor = (self.cursor + 1) % FRAME_RING_LEN;
        if self.filled < FRAME_RING_LEN {
            self.filled += 1;
        }
    }

    fn percentiles(&self) -> (u32, u32, u32) {
        if self.filled == 0 {
            return (0, 0, 0);
        }
        let mut sorted = Vec::with_capacity(self.filled);
        sorted.extend_from_slice(&self.samples_us[..self.filled]);
        sorted.sort_unstable();
        let idx = |pct: usize| -> usize {
            ((sorted.len().saturating_sub(1)) * pct) / 100
        };
        (sorted[idx(50)], sorted[idx(95)], sorted[idx(99)])
    }
}

static FRAME_RING: Mutex<FrameRing> = Mutex::new(FrameRing::new());
static TOTAL_DRAWS: AtomicU64 = AtomicU64::new(0);
static TOTAL_RENDER_PASSES: AtomicU64 = AtomicU64::new(0);
static TOTAL_GLASS_BATCHES: AtomicU64 = AtomicU64::new(0);
static LAST_FRAME_US: AtomicU32 = AtomicU32::new(0);

pub fn record_frame_time_us(us: u32) {
    LAST_FRAME_US.store(us, Ordering::Relaxed);
    FRAME_RING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(us);
}

pub fn record_draw() {
    TOTAL_DRAWS.fetch_add(1, Ordering::Relaxed);
}

pub fn record_render_pass() {
    TOTAL_RENDER_PASSES.fetch_add(1, Ordering::Relaxed);
}

pub fn record_glass_batch() {
    TOTAL_GLASS_BATCHES.fetch_add(1, Ordering::Relaxed);
}

/// Returns `(p50_us, p95_us, p99_us, total_draws, total_passes, total_glass_batches)`.
pub fn telemetry_snapshot() -> (u32, u32, u32, u64, u64, u64) {
    let (p50, p95, p99) = FRAME_RING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .percentiles();
    (
        p50,
        p95,
        p99,
        TOTAL_DRAWS.load(Ordering::Relaxed),
        TOTAL_RENDER_PASSES.load(Ordering::Relaxed),
        TOTAL_GLASS_BATCHES.load(Ordering::Relaxed),
    )
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmGpuTelemetry {
    pub p50_us: u32,
    pub p95_us: u32,
    pub p99_us: u32,
    pub _pad: u32,
    pub total_draws: u64,
    pub total_passes: u64,
    pub total_glass_batches: u64,
}

#[no_mangle]
pub unsafe extern "C" fn hm_gpu_telemetry_snapshot(out: *mut HmGpuTelemetry) {
    if out.is_null() {
        return;
    }
    let (p50_us, p95_us, p99_us, total_draws, total_passes, total_glass_batches) =
        telemetry_snapshot();
    unsafe {
        *out = HmGpuTelemetry {
            p50_us,
            p95_us,
            p99_us,
            _pad: 0,
            total_draws,
            total_passes,
            total_glass_batches,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_ring_percentiles_are_accurate() {
        let mut ring = FrameRing::new();
        for v in 1..=100u32 {
            ring.push(v * 100);
        }
        let (p50, p95, p99) = ring.percentiles();
        assert_eq!(p50, 5000);
        assert_eq!(p95, 9500);
        assert_eq!(p99, 9900);
    }
}
