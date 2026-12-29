//! cross-VPM `IOSurface` kernel backing store (`IOSurfaceRootUserClient`).
//!
//! Each `IOSurface` owns:
//! 1. An anonymous shared file descriptor (`0x4000` shared state page + `alloc_size`
//!    CPU fallback pixel buffer) mapped `MAP_SHARED` into every Virtual Process
//!    (`SpringBoard`, client apps, `backboardd`).
//! 2. An optional zero-copy shared GPU backing (`GpuBacking` — `VkImage` / `VkImageView` /
//!    `VkDeviceMemory` + retained Metal texture handle on the single shared `VkDevice`)
//!    allocated with `StorageMode::Private` / AFBC-ready `VK_IMAGE_TILING_OPTIMAL` so
//!    `backboardd`, `SpringBoard`, and foreground iOS apps/games share GPU images
//!    directly inside the single HarmonyOS process with zero CPU pixel readback and
//!    zero cross-process DMA-BUF export.

use crate::darwin::Process;
use crate::iokit_registry::{parse_os_binary, parse_os_prop, serialize_os_binary, OsValue};
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_char;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

pub const K_IORETURN_SUCCESS: i32 = 0;
pub const K_IORETURN_NO_MEMORY: i32 = 0xe000_02bd_u32 as i32;
pub const K_IORETURN_BAD_ARGUMENT: i32 = 0xe000_02c2_u32 as i32;
pub const K_IORETURN_UNSUPPORTED: i32 = 0xe000_02c7_u32 as i32;
pub const K_IORETURN_NOT_FOUND: i32 = 0xe000_02f0_u32 as i32;

pub const STATE_PAGE_SIZE: u64 = 0x4000;
const STATE2_OFFSET: u64 = 0x2000;
const ST_REGISTRY_ID: usize = 0x00;
const ST_SEED: usize = 0x0c;
const ST_USE_COUNT: usize = 0x18;
const ST_DISPLAYABLE: usize = 0x2d;
const ROW_ALIGN: u64 = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoSurfacePlane {
    pub width: u64,
    pub height: u64,
    pub offset: u64,
    pub bytes_per_row: u64,
    pub size: u64,
    pub bytes_per_element: u16,
    pub element_width: u8,
    pub element_height: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoSurfaceProps {
    pub width: u64,
    pub height: u64,
    pub bytes_per_row: u64,
    pub alloc_size: u64,
    pub pixel_format: u32,
    pub plane_count: u32,
    pub cache_mode: u32,
    pub bytes_per_element: u16,
    pub element_width: u8,
    pub element_height: u8,
    pub planes: [IoSurfacePlane; 4],
}

fn align_up(val: u64, align: u64) -> Option<u64> {
    if align == 0 {
        return Some(val);
    }
    val.checked_add(align - 1).map(|v| (v / align) * align)
}

fn os_num_u64(dict: &OsValue, key: &str) -> u64 {
    dict.get(key)
        .and_then(|v| v.integer())
        .filter(|&v| v != u64::MAX)
        .unwrap_or(0)
}

pub fn parse_surface_props(bytes: &[u8]) -> Option<IoSurfaceProps> {
    let trimmed = match bytes.iter().position(|&b| b == 0) {
        Some(nul) if bytes.first().copied() != Some(0xd3) && bytes.first().copied() != Some(0xd4) => {
            &bytes[..nul]
        }
        _ => bytes,
    };
    let root = if trimmed.first().copied() == Some(0xd3) || trimmed.first().copied() == Some(0xd4) {
        parse_os_binary(trimmed).ok()?
    } else {
        parse_os_prop(trimmed).ok()?
    };
    if !matches!(root, OsValue::Dict(_)) {
        return None;
    }
    let mut p = IoSurfaceProps {
        width: os_num_u64(&root, "IOSurfaceWidth"),
        height: os_num_u64(&root, "IOSurfaceHeight"),
        bytes_per_row: os_num_u64(&root, "IOSurfaceBytesPerRow"),
        alloc_size: os_num_u64(&root, "IOSurfaceAllocSize"),
        pixel_format: os_num_u64(&root, "IOSurfacePixelFormat") as u32,
        cache_mode: os_num_u64(&root, "IOSurfaceCacheMode") as u32,
        bytes_per_element: os_num_u64(&root, "IOSurfaceBytesPerElement") as u16,
        element_width: os_num_u64(&root, "IOSurfaceElementWidth") as u8,
        element_height: os_num_u64(&root, "IOSurfaceElementHeight") as u8,
        plane_count: 0,
        planes: [IoSurfacePlane::default(); 4],
    };
    if let Some(OsValue::Array(planes)) = root.get("IOSurfacePlaneInfo") {
        for pl in planes {
            if p.plane_count >= 4 || !matches!(pl, OsValue::Dict(_)) {
                break;
            }
            let idx = p.plane_count as usize;
            p.planes[idx] = IoSurfacePlane {
                width: os_num_u64(pl, "IOSurfacePlaneWidth"),
                height: os_num_u64(pl, "IOSurfacePlaneHeight"),
                offset: os_num_u64(pl, "IOSurfacePlaneOffset"),
                bytes_per_row: os_num_u64(pl, "IOSurfacePlaneBytesPerRow"),
                size: os_num_u64(pl, "IOSurfacePlaneSize"),
                bytes_per_element: os_num_u64(pl, "IOSurfacePlaneBytesPerElement") as u16,
                element_width: os_num_u64(pl, "IOSurfacePlaneElementWidth") as u8,
                element_height: os_num_u64(pl, "IOSurfacePlaneElementHeight") as u8,
            };
            p.plane_count += 1;
        }
    }
    Some(p)
}

#[allow(clippy::too_many_arguments)]
fn layout_rows(
    width: u64,
    height: u64,
    ew: u64,
    eh: u64,
    bytes: u64,
    row_align: u64,
    bytes_known: bool,
    stride: &mut u64,
    size: &mut u64,
) -> Option<u64> {
    let columns = width / ew + u64::from(!width.is_multiple_of(ew));
    let rows = height / eh + u64::from(!height.is_multiple_of(eh));
    let mut row_bytes = columns.checked_mul(bytes)?;
    if *stride == 0 {
        *stride = align_up(row_bytes, row_align)?;
    } else if !bytes_known {
        row_bytes = *stride;
    } else if rows > 0 && *stride < row_bytes {
        return None;
    }
    let extent = rows.checked_mul(*stride)?;
    if *size == 0 {
        *size = extent;
        return Some(extent);
    }
    let min_extent = if rows > 0 {
        (rows - 1).checked_mul(*stride)?.checked_add(row_bytes)?
    } else {
        0
    };
    (*size >= min_extent).then_some(extent)
}

pub fn layout_surface_props(p: &mut IoSurfaceProps) -> bool {
    if p.pixel_format == 0 && p.bytes_per_element == 0 && p.plane_count == 0 && p.alloc_size == 0 {
        p.pixel_format = 0x4247_5241; // 'BGRA'
    }
    if p.element_width == 0 {
        p.element_width = 1;
    }
    if p.element_height == 0 {
        p.element_height = 1;
    }
    let biplanar = matches!(
        p.pixel_format,
        0x3432_3076 | 0x3432_3066 | 0x7834_3230 | 0x7866_3230
    );
    if biplanar && p.plane_count == 0 {
        let ten_bit = (p.pixel_format >> 24) == u32::from(b'x');
        p.plane_count = 2;
        p.planes[0] = IoSurfacePlane {
            width: p.width,
            height: p.height,
            offset: 0,
            bytes_per_row: 0,
            size: 0,
            bytes_per_element: if ten_bit { 2 } else { 1 },
            element_width: 1,
            element_height: 1,
        };
        p.planes[1] = IoSurfacePlane {
            width: p.width.div_ceil(2),
            height: p.height.div_ceil(2),
            offset: 0,
            bytes_per_row: 0,
            size: 0,
            bytes_per_element: if ten_bit { 4 } else { 2 },
            element_width: 1,
            element_height: 1,
        };
    }
    if p.plane_count > 4 {
        return false;
    }
    let mut backed = 0u64;
    if p.plane_count > 0 {
        let mut at = 0u64;
        for i in 0..(p.plane_count as usize) {
            let pl = &mut p.planes[i];
            if pl.element_width == 0 {
                pl.element_width = 1;
            }
            if pl.element_height == 0 {
                pl.element_height = 1;
            }
            let bytes_known = pl.bytes_per_element != 0;
            if pl.bytes_per_element == 0 {
                pl.bytes_per_element = 1;
            }
            let Some(extent) = layout_rows(
                pl.width,
                pl.height,
                u64::from(pl.element_width),
                u64::from(pl.element_height),
                u64::from(pl.bytes_per_element),
                ROW_ALIGN,
                bytes_known,
                &mut pl.bytes_per_row,
                &mut pl.size,
            ) else {
                return false;
            };
            if pl.offset == 0 && i > 0 {
                let Some(aligned) = align_up(at, ROW_ALIGN) else {
                    return false;
                };
                pl.offset = aligned;
            }
            if pl.offset > (1u64 << 31)
                || pl.size > (1u64 << 31) - pl.offset
                || extent > (1u64 << 31) - pl.offset
            {
                return false;
            }
            at = at.max(pl.offset + pl.size);
            backed = backed.max(pl.offset + extent);
        }
        if p.alloc_size == 0 {
            p.alloc_size = at;
        }
        if p.alloc_size < at {
            return false;
        }
        if p.bytes_per_row == 0 {
            p.bytes_per_row = p.planes[0].bytes_per_row;
        }
        if p.bytes_per_element == 0 {
            p.bytes_per_element = p.planes[0].bytes_per_element;
        }
    } else {
        let mut bytes_known = true;
        if p.bytes_per_element == 0 {
            p.bytes_per_element = match p.pixel_format {
                0x4c30_3038 | 0x4130_3038 => 1,
                0x4c30_3068 | 0x4c30_3136 | 0x3243_3038 => 2,
                0x3243_3066 | 0x5247_6841 => 8,
                0x5247_6641 => 16,
                0x4247_5241 | 0x5247_4241 => 4,
                _ => {
                    bytes_known = false;
                    4
                }
            };
        }
        let Some(ext) = layout_rows(
            p.width,
            p.height,
            u64::from(p.element_width),
            u64::from(p.element_height),
            u64::from(p.bytes_per_element),
            ROW_ALIGN,
            bytes_known,
            &mut p.bytes_per_row,
            &mut p.alloc_size,
        ) else {
            return false;
        };
        backed = ext;
    }
    if p.alloc_size != 0 && p.alloc_size < backed {
        p.alloc_size = backed;
    }
    if p.alloc_size == 0 {
        p.alloc_size = STATE_PAGE_SIZE;
    }
    if p.alloc_size > (1u64 << 31) {
        return false;
    }
    let Some(rounded) = align_up(p.alloc_size, STATE_PAGE_SIZE) else {
        return false;
    };
    p.alloc_size = rounded;
    true
}

// ============================================================================
// Anonymous Shared File Descriptor Allocation (`memfd_create` / Unlinked File)
// ============================================================================

static SHARED_FD_DIR: Mutex<Option<String>> = Mutex::new(None);
static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn set_shared_fd_dir(dir: &str) {
    let mut slot = SHARED_FD_DIR.lock().unwrap_or_else(|e| e.into_inner());
    *slot = (!dir.is_empty()).then(|| dir.to_string());
}

pub fn shared_fd_dir() -> String {
    let g = SHARED_FD_DIR.lock().unwrap_or_else(|e| e.into_inner());
    g.clone()
        .unwrap_or_else(|| std::env::temp_dir().to_string_lossy().into_owned())
}

/// # Safety
/// `dir` must be a valid NUL-terminated C string or null.
#[no_mangle]
pub unsafe extern "C" fn hm_set_shared_fd_dir(dir: *const c_char) {
    if dir.is_null() {
        set_shared_fd_dir("");
    } else if let Ok(s) = std::ffi::CStr::from_ptr(dir).to_str() {
        set_shared_fd_dir(s);
    }
}

#[cfg(unix)]
pub fn create_shared_fd(size: u64) -> Option<i32> {
    #[cfg(not(target_os = "macos"))]
    use std::ffi::CString;
    #[cfg(not(target_os = "macos"))]
    extern "C" {
        fn open(path: *const c_char, oflag: i32, ...) -> i32;
        fn unlink(path: *const c_char) -> i32;
        fn ftruncate(fd: i32, length: i64) -> i32;
        fn close(fd: i32) -> i32;
    }
    if size == 0 || size > (1u64 << 32) {
        return None;
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        extern "C" {
            fn syscall(num: i64, ...) -> i64;
        }
        // __NR_memfd_create = 279 on aarch64 Linux / HarmonyOS HongMeng kernel
        #[cfg(target_arch = "aarch64")]
        const SYS_MEMFD_CREATE: i64 = 279;
        #[cfg(target_arch = "x86_64")]
        const SYS_MEMFD_CREATE: i64 = 319;
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        unsafe {
            let fd = syscall(SYS_MEMFD_CREATE, c"hm_shmem".as_ptr(), 1u32 /* MFD_CLOEXEC */) as i32;
            if fd >= 0 {
                if ftruncate(fd, size as i64) == 0 {
                    return Some(fd);
                }
                close(fd);
            }
        }
    }

    create_shared_fd_disk(size)
}

#[cfg(unix)]
pub fn create_shared_fd_disk(size: u64) -> Option<i32> {
    use std::ffi::CString;
    extern "C" {
        fn open(path: *const c_char, oflag: i32, ...) -> i32;
        fn unlink(path: *const c_char) -> i32;
        fn ftruncate(fd: i32, length: i64) -> i32;
        fn close(fd: i32) -> i32;
    }
    if size == 0 || size > (1u64 << 32) {
        return None;
    }
    let base_dir = {
        let g = SHARED_FD_DIR.lock().unwrap_or_else(|e| e.into_inner());
        g.clone()
            .unwrap_or_else(|| std::env::temp_dir().to_string_lossy().into_owned())
    };
    let _ = std::fs::create_dir_all(&base_dir);
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = format!("{base_dir}/.hm_shm_{pid}_{seq}");
    let c_path = CString::new(path).ok()?;

    #[cfg(target_os = "macos")]
    const O_FLAGS: i32 = 0x0002 | 0x0200 | 0x0800 | 0x0100_0000; // O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC
    #[cfg(not(target_os = "macos"))]
    const O_FLAGS: i32 = 0x0002 | 0x0040 | 0x0080 | 0x0008_0000; // O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC

    unsafe {
        let fd = open(c_path.as_ptr(), O_FLAGS, 0o600u32);
        if fd < 0 {
            return None;
        }
        let _ = unlink(c_path.as_ptr());
        if ftruncate(fd, size as i64) != 0 {
            close(fd);
            return None;
        }
        Some(fd)
    }
}

#[cfg(not(unix))]
pub fn create_shared_fd_disk(_size: u64) -> Option<i32> {
    None
}

#[cfg(not(unix))]
pub fn create_shared_fd(_size: u64) -> Option<i32> {
    None
}

#[cfg(unix)]
pub(crate) unsafe fn host_mmap_shared_rw(fd: i32, len: usize) -> Option<*mut u8> {
    extern "C" {
        fn mmap(
            addr: *mut std::ffi::c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: i64,
        ) -> *mut std::ffi::c_void;
    }
    const PROT_READ_WRITE: i32 = 0x1 | 0x2;
    const MAP_SHARED: i32 = 0x01;
    let ptr = mmap(
        std::ptr::null_mut(),
        len,
        PROT_READ_WRITE,
        MAP_SHARED,
        fd,
        0,
    );
    if ptr.is_null() || (ptr as isize) == -1 {
        None
    } else {
        Some(ptr.cast::<u8>())
    }
}

#[cfg(unix)]
unsafe fn host_munmap_and_close(ptr: *mut u8, len: usize, fd: i32) {
    extern "C" {
        fn munmap(addr: *mut std::ffi::c_void, len: usize) -> i32;
        fn close(fd: i32) -> i32;
    }
    if !ptr.is_null() && len > 0 {
        let _ = munmap(ptr.cast(), len);
    }
    if fd >= 0 {
        let _ = close(fd);
    }
}

// ============================================================================
// Shared Single-Process Vulkan GPU Backing (`VkImage` / `StorageMode::Private`)
// ============================================================================

/// Shared GPU backing attached to an `IOSurface` on Harmonios's single `VkDevice`.
/// Because `backboardd`, `SpringBoard`, and foreground apps share one HarmonyOS
/// process and one `VkDevice`, every VPM thread accesses the exact same `VkImage`
/// without cross-process DMA-BUF export or CPU readback.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuBacking {
    /// Raw Vulkan `VkImage` handle (opaque 64-bit Vulkan non-dispatchable handle).
    pub vk_image: u64,
    /// Optional raw Vulkan `VkImageView` handle (0 if created on demand).
    pub vk_image_view: u64,
    /// Optional raw Vulkan `VkDeviceMemory` handle (0 if owned by `metal_texture_handle`).
    pub vk_device_memory: u64,
    /// Optional canonical `metal2vulkan_runtime::Texture` handle retained by the
    /// graphics bridge; cloned via `Arc` on cross-VPM `newTextureWithDescriptor:iosurface:plane:`.
    pub metal_texture_handle: u64,
    pub width: u32,
    pub height: u32,
    /// Raw `VkFormat` value (e.g. `44` = `VK_FORMAT_B8G8R8A8_UNORM`, `37` = `VK_FORMAT_R8G8B8A8_UNORM`).
    pub vk_format: u32,
    /// True when backed by `VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT` (`StorageMode::Private` / AFBC-ready).
    pub is_private_gpu: bool,
    pub _pad0: [u8; 3],
    /// VPM PID of the process that allocated / owns the GPU backing.
    pub owner_pid: u32,
    /// Monotonic generation bumped on every GPU write (`mark_gpu_written`).
    pub last_write_generation: u64,
    /// True when this surface is eligible for HWC Direct-Scanout bypass.
    pub is_fullscreen_candidate: bool,
    pub _pad1: [u8; 7],
}

/// Cleanup callback invoked outside `IoSurfaceTable`'s lock whenever an `IOSurface`
/// carrying a `GpuBacking` is destroyed or its GPU backing is released/replaced.
pub type GpuReleaseCallback = extern "C" fn(surface_id: u32, backing: *const GpuBacking);

static GPU_RELEASE_CALLBACK: AtomicUsize = AtomicUsize::new(0);

/// Register (or clear) the global GPU resource release callback so `VkImage` /
/// `VkDeviceMemory` / retained `Texture` handles are deterministically freed when
/// an `IOSurface` reaches refcount 0.
pub fn set_gpu_release_callback(cb: Option<GpuReleaseCallback>) {
    GPU_RELEASE_CALLBACK.store(cb.map(|f| f as usize).unwrap_or(0), Ordering::Release);
}

fn invoke_gpu_release_callback(surface_id: u32, backing: GpuBacking) {
    let raw = GPU_RELEASE_CALLBACK.load(Ordering::Acquire);
    if raw != 0 {
        let cb: GpuReleaseCallback = unsafe { std::mem::transmute(raw) };
        cb(surface_id, &backing);
    }
}

/// Convert an Apple `IOSurface` FourCC pixel format to the matching `VkFormat` raw integer.
pub fn iosurface_pixel_format_to_vk(pixel_format: u32) -> u32 {
    match pixel_format {
        0x4247_5241 | 0 => 44, // 'BGRA' -> VK_FORMAT_B8G8R8A8_UNORM
        0x5247_4241 => 37,     // 'RGBA' -> VK_FORMAT_R8G8B8A8_UNORM
        0x5247_6841 => 97,     // 'RGhA' -> VK_FORMAT_R16G16B16A16_SFLOAT
        0x5247_6641 => 109,    // 'RGfA' -> VK_FORMAT_R32G32B32A32_SFLOAT
        0x4c30_3038 | 0x4130_3038 => 9, // 'L008' / 'A008' -> VK_FORMAT_R8_UNORM
        0x4c30_3068 => 76,     // 'L00h' -> VK_FORMAT_R16_SFLOAT
        _ => 44,               // Default BGRA8Unorm
    }
}

// ============================================================================
// Global `IoSurfaceTable`
// ============================================================================

struct SurfaceEntry {
    refs: i32,
    props: IoSurfaceProps,
    fd: i32,
    total_len: usize,
    host_ptr: usize,
    values: BTreeMap<String, OsValue>,
    gpu: Option<GpuBacking>,
    gpu_dirty: bool,
    purgeable_state: u32,
}

impl Drop for SurfaceEntry {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            host_munmap_and_close(self.host_ptr as *mut u8, self.total_len, self.fd);
        }
        self.host_ptr = 0;
        self.fd = -1;
    }
}

#[derive(Clone, Copy, Debug)]
struct LocalSurfaceMap {
    addr: u64,
    len: u64,
    refs: u32,
}

struct TableInner {
    next_id: u32,
    surfaces: HashMap<u32, SurfaceEntry>,
    local_maps: HashMap<(u32, u32), LocalSurfaceMap>,
}

pub struct IoSurfaceTable {
    inner: Mutex<TableInner>,
}

static GLOBAL_IOSURFACE: OnceLock<IoSurfaceTable> = OnceLock::new();

pub fn table() -> &'static IoSurfaceTable {
    GLOBAL_IOSURFACE.get_or_init(|| IoSurfaceTable {
        inner: Mutex::new(TableInner {
            next_id: 1,
            surfaces: HashMap::new(),
            local_maps: HashMap::new(),
        }),
    })
}

fn encode_lock_result(props: &IoSurfaceProps, id: u32, local_addr: u64) -> Vec<u8> {
    let n = props.plane_count.max(1) as usize;
    let mut out = vec![0u8; 0x88 + n * 0x98];
    let put_u64 = |buf: &mut [u8], off: usize, v: u64| {
        buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    };
    let put_u32 = |buf: &mut [u8], off: usize, v: u32| {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    };
    let put_u16 = |buf: &mut [u8], off: usize, v: u16| {
        buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    };

    put_u64(&mut out, 0x00, local_addr + STATE_PAGE_SIZE);
    put_u64(&mut out, 0x08, local_addr);
    put_u64(&mut out, 0x10, local_addr + STATE2_OFFSET);
    put_u32(&mut out, 0x18, id);
    put_u64(&mut out, 0x20, props.alloc_size);
    put_u64(&mut out, 0x28, props.width);
    put_u64(&mut out, 0x30, props.height);
    put_u64(&mut out, 0x38, props.bytes_per_row);
    put_u64(&mut out, 0x40, 0);
    put_u32(&mut out, 0x48, props.pixel_format);
    put_u32(&mut out, 0x58, props.plane_count);
    put_u16(&mut out, 0x60, props.bytes_per_element);
    out[0x62] = props.element_width;
    out[0x63] = props.element_height;
    put_u32(&mut out, 0x64, props.cache_mode);
    put_u64(&mut out, 0x78, 0x1_0000_1000_u64 + u64::from(id));

    for i in 0..(props.plane_count as usize) {
        let o = 0x88 + i * 0x98;
        let pl = &props.planes[i];
        put_u64(&mut out, o, pl.width);
        put_u64(&mut out, o + 0x08, pl.height);
        put_u64(&mut out, o + 0x18, pl.offset);
        put_u64(&mut out, o + 0x20, pl.bytes_per_row);
        put_u64(&mut out, o + 0x28, pl.size);
        put_u16(&mut out, o + 0x30, pl.bytes_per_element);
        out[o + 0x32] = pl.element_width;
        out[o + 0x33] = pl.element_height;
    }
    out
}

impl IoSurfaceTable {
    fn map_into_process(&self, process: &Process, fd: i32, total_len: u64) -> Option<u64> {
        let mut addr = 0u64;
        if let Some(map_file) = process.map_file {
            // flags = 1 => MAP_SHARED, protection = 3 => PROT_READ | PROT_WRITE
            let rc =
                unsafe { map_file(process.host_context, &mut addr, total_len, 3, 1, fd, 0) };
            if rc == 0 && addr != 0 {
                return Some(addr);
            }
        }
        if let Some(vm_map) = process.vm_map {
            // Unit-test fallback when `map_file` callback is not installed:
            // VM_FLAGS_ANYWHERE (1), RW (3)
            let rc = unsafe { vm_map(process.host_context, &mut addr, total_len, 0x3fff, 1, 3) };
            if rc == 0 && addr != 0 {
                return Some(addr);
            }
        }
        None
    }

    pub fn contains_range(&self, addr: u64, size: u64) -> bool {
        if addr == 0 || size == 0 {
            return false;
        }
        let Some(end) = addr.checked_add(size) else {
            return false;
        };
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for entry in st.surfaces.values() {
            if entry.host_ptr == 0 || entry.total_len == 0 {
                continue;
            }
            let base = entry.host_ptr as u64;
            let limit = base.saturating_add(entry.total_len as u64);
            if addr >= base && end <= limit {
                return true;
            }
        }
        for lm in st.local_maps.values() {
            if lm.addr == 0 || lm.len == 0 {
                continue;
            }
            let limit = lm.addr.saturating_add(lm.len);
            if addr >= lm.addr && end <= limit {
                return true;
            }
        }
        false
    }

    pub fn retain_global(&self, id: u32) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = st.surfaces.get_mut(&id) {
            s.refs += 1;
            true
        } else {
            false
        }
    }

    pub fn release_global(&self, id: u32) {
        let removed_gpu = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let drop_it = if let Some(s) = st.surfaces.get_mut(&id) {
                s.refs -= 1;
                s.refs <= 0
            } else {
                false
            };
            if drop_it {
                st.surfaces.remove(&id).and_then(|mut entry| entry.gpu.take())
            } else {
                None
            }
        };
        if let Some(gpu) = removed_gpu {
            invoke_gpu_release_callback(id, gpu);
        }
    }

    /// Clean up all `IOSurface` mappings held by `pid` on process exit or `SETEXEC`.
    /// When `unmap_in_guest` is `Some(process)`, also unmaps the guest regions.
    pub fn cleanup_process(&self, pid: u32, unmap_in_guest: Option<&Process>) {
        let detached: Vec<(u32, LocalSurfaceMap)> = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<(u32, u32)> = st
                .local_maps
                .keys()
                .filter(|(p, _)| *p == pid)
                .copied()
                .collect();
            let mut out = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(lm) = st.local_maps.remove(&k) {
                    out.push((k.1, lm));
                }
            }
            out
        };
        for (surf_id, lm) in detached {
            if let Some(proc_ref) = unmap_in_guest {
                if let Some(dealloc) = proc_ref.vm_deallocate {
                    unsafe {
                        let _ = dealloc(proc_ref.host_context, lm.addr, lm.len);
                    }
                }
            }
            for _ in 0..lm.refs {
                self.release_global(surf_id);
            }
        }
    }

    fn attach_in_process(&self, process: &Process, id: u32) -> Result<(IoSurfaceProps, u64), i32> {
        let (props, fd, total_len) = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (p, f, tlen) = {
                let Some(surf) = st.surfaces.get_mut(&id) else {
                    return Err(K_IORETURN_NOT_FOUND);
                };
                surf.refs += 1;
                (surf.props, surf.fd, surf.total_len as u64)
            };
            if let Some(lm) = st.local_maps.get_mut(&(process.pid, id)) {
                lm.refs += 1;
                return Ok((p, lm.addr));
            }
            (p, f, tlen)
        };

        let Some(mapped_addr) = self.map_into_process(process, fd, total_len) else {
            self.release_global(id);
            return Err(K_IORETURN_NO_MEMORY);
        };

        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = st.local_maps.get_mut(&(process.pid, id)) {
            existing.refs += 1;
            let addr = existing.addr;
            drop(st);
            if let Some(dealloc) = process.vm_deallocate {
                unsafe {
                    let _ = dealloc(process.host_context, mapped_addr, total_len);
                }
            }
            return Ok((props, addr));
        }
        st.local_maps.insert(
            (process.pid, id),
            LocalSurfaceMap {
                addr: mapped_addr,
                len: total_len,
                refs: 1,
            },
        );
        Ok((props, mapped_addr))
    }

    fn detach_in_process(&self, process: &Process, id: u32) -> bool {
        let to_unmap = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(lm) = st.local_maps.get_mut(&(process.pid, id)) else {
                return false;
            };
            if lm.refs > 1 {
                lm.refs -= 1;
                None
            } else {
                let entry = *lm;
                st.local_maps.remove(&(process.pid, id));
                Some(entry)
            }
        };
        if let Some(lm) = to_unmap {
            if let Some(dealloc) = process.vm_deallocate {
                unsafe {
                    let _ = dealloc(process.host_context, lm.addr, lm.len);
                }
            }
        }
        self.release_global(id);
        true
    }

    /// Invoke an `IOSurfaceRootUserClient` `io_connect_method` selector.
    /// Returns `(io_return, scalar_outputs, struct_output)`.
    pub fn method(
        &self,
        process: &Process,
        selector: u32,
        scalars_in: &[u64],
        struct_in: &[u8],
    ) -> (i32, Vec<u64>, Vec<u8>) {
        match selector {
            0 => {
                // create(serialized properties) -> IOSurfaceLockResult
                let Some(mut props) = parse_surface_props(struct_in) else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                // Refuse Apple compressed lossless formats ('&w3r', '&b38', '&RhA', ...)
                // so WebKit / SBRendererService / CoreAnimation retry with linear BGRA/RGBA!
                if (props.pixel_format >> 24) == u32::from(b'&') {
                    return (K_IORETURN_UNSUPPORTED, Vec::new(), Vec::new());
                }
                if !layout_surface_props(&mut props) {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                }
                let total_len = (STATE_PAGE_SIZE + props.alloc_size) as usize;
                let Some(fd) = create_shared_fd(total_len as u64) else {
                    return (K_IORETURN_NO_MEMORY, Vec::new(), Vec::new());
                };
                #[cfg(unix)]
                let Some(host_ptr) = (unsafe { host_mmap_shared_rw(fd, total_len) }) else {
                    extern "C" {
                        fn close(fd: i32) -> i32;
                    }
                    unsafe {
                        let _ = close(fd);
                    }
                    return (K_IORETURN_NO_MEMORY, Vec::new(), Vec::new());
                };
                #[cfg(not(unix))]
                let host_ptr: *mut u8 = std::ptr::null_mut();

                let id = {
                    let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let assigned = st.next_id;
                    st.next_id = st.next_id.wrapping_add(1).max(1);
                    if !host_ptr.is_null() {
                        let rid = 0x1_0000_1000_u64 + u64::from(assigned);
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                rid.to_le_bytes().as_ptr(),
                                host_ptr.add(ST_REGISTRY_ID),
                                8,
                            );
                            *host_ptr.add(ST_DISPLAYABLE) = 1;
                            let seed_atom = &*(host_ptr.add(ST_SEED) as *const AtomicU32);
                            seed_atom.store(1, Ordering::Release);
                        }
                    }
                    st.surfaces.insert(
                        assigned,
                        SurfaceEntry {
                            refs: 0, // attach_in_process increments to 1
                            props,
                            fd,
                            total_len,
                            host_ptr: host_ptr as usize,
                            values: BTreeMap::new(),
                            gpu: None,
                            gpu_dirty: false,
                            purgeable_state: 0,
                        },
                    );
                    assigned
                };

                match self.attach_in_process(process, id) {
                    Ok((p, local_addr)) => {
                        if host_ptr.is_null() {
                            if let Some(write) = process.copy_out {
                                let rid = (0x1_0000_1000_u64 + u64::from(id)).to_le_bytes();
                                unsafe {
                                    let _ = write(process.host_context, local_addr, rid.as_ptr(), 8);
                                    let _ = write(
                                        process.host_context,
                                        local_addr + ST_SEED as u64,
                                        1u32.to_le_bytes().as_ptr(),
                                        4,
                                    );
                                    let _ = write(
                                        process.host_context,
                                        local_addr + ST_DISPLAYABLE as u64,
                                        [1u8].as_ptr(),
                                        1,
                                    );
                                }
                            }
                        }
                        (
                            K_IORETURN_SUCCESS,
                            Vec::new(),
                            encode_lock_result(&p, id, local_addr),
                        )
                    }
                    Err(err) => {
                        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        st.surfaces.remove(&id);
                        (err, Vec::new(), Vec::new())
                    }
                }
            }
            1 => {
                // release_surface(id)
                let Some(&raw_id) = scalars_in.first() else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                if self.detach_in_process(process, raw_id as u32) {
                    (K_IORETURN_SUCCESS, Vec::new(), Vec::new())
                } else {
                    (K_IORETURN_NOT_FOUND, Vec::new(), Vec::new())
                }
            }
            2 | 3 => {
                // lock_surface / unlock_surface via io_connect_method
                let id = if !scalars_in.is_empty() {
                    scalars_in[0] as u32
                } else if struct_in.len() >= 4 {
                    u32::from_le_bytes(struct_in[0..4].try_into().unwrap())
                } else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                let read_only = if scalars_in.len() >= 2 {
                    (scalars_in[1] & 1) != 0
                } else if struct_in.len() >= 8 {
                    (u32::from_le_bytes(struct_in[4..8].try_into().unwrap()) & 1) != 0
                } else {
                    false
                };
                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let Some(surf) = st.surfaces.get_mut(&id) else {
                    return (K_IORETURN_NOT_FOUND, Vec::new(), Vec::new());
                };
                let seed = if surf.host_ptr != 0 {
                    let seed_atom =
                        unsafe { &*((surf.host_ptr + ST_SEED) as *const AtomicU32) };
                    if selector == 3 && !read_only {
                        surf.gpu_dirty = false;
                        seed_atom.fetch_add(1, Ordering::AcqRel) + 1
                    } else {
                        seed_atom.load(Ordering::Acquire)
                    }
                } else {
                    1
                };
                let readback = if selector == 2 && surf.gpu_dirty && surf.host_ptr != 0 {
                    surf.gpu_dirty = false;
                    Some((
                        surf.host_ptr + STATE_PAGE_SIZE as usize,
                        surf.props.alloc_size as usize,
                        surf.props.width as u32,
                        surf.props.height as u32,
                        surf.props.bytes_per_row as u32,
                    ))
                } else {
                    None
                };
                drop(st);
                #[cfg(all(feature = "metal-renderer", not(windows)))]
                if let Some((dst_addr, alloc_size, width, height, bytes_per_row)) = readback {
                    let _ = crate::metal_objc::sync_gpu_iosurface_to_cpu(
                        id,
                        dst_addr as *mut u8,
                        alloc_size,
                        width,
                        height,
                        bytes_per_row,
                        seed,
                    );
                }
                #[cfg(not(all(feature = "metal-renderer", not(windows))))]
                let _ = readback;
                (
                    K_IORETURN_SUCCESS,
                    vec![u64::from(seed)],
                    seed.to_le_bytes().to_vec(),
                )
            }
            4 => {
                // lookup_by_id(id) -> IOSurfaceLockResult
                let Some(&raw_id) = scalars_in.first() else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                let id = raw_id as u32;
                match self.attach_in_process(process, id) {
                    Ok((props, local_addr)) => (
                        K_IORETURN_SUCCESS,
                        Vec::new(),
                        encode_lock_result(&props, id, local_addr),
                    ),
                    Err(err) => (err, Vec::new(), Vec::new()),
                }
            }
            9 => {
                // set_value(id in struct_in[0..8] + serialized array [value, key] or dict)
                if struct_in.len() > 8 {
                    let id = u64::from_le_bytes(struct_in[0..8].try_into().unwrap()) as u32;
                    let payload = &struct_in[8..];
                    let parsed = parse_os_prop(payload).ok();
                    if let Some(val) = parsed {
                        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(surf) = st.surfaces.get_mut(&id) {
                            match val {
                                OsValue::Array(items) if items.len() == 2 => {
                                    if let OsValue::String(k) = &items[1] {
                                        surf.values.insert(k.clone(), items[0].clone());
                                    }
                                }
                                OsValue::Dict(entries) => {
                                    for (k, v) in entries {
                                        surf.values.insert(k, v);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                (K_IORETURN_SUCCESS, Vec::new(), Vec::new())
            }
            10 => {
                // copy_value(id in struct_in[0..8] + key) -> OSSerializeBinary value or kCFBooleanFalse/empty
                if struct_in.len() > 8 {
                    let id = u64::from_le_bytes(struct_in[0..8].try_into().unwrap()) as u32;
                    let payload = &struct_in[8..];
                    let parsed_key = if payload.first().copied() == Some(0xd3)
                        || payload.first().copied() == Some(0xd4)
                    {
                        parse_os_binary(payload).ok().and_then(|v| match v {
                            OsValue::String(s) => Some(s),
                            _ => None,
                        })
                    } else {
                        let nul = payload
                            .iter()
                            .position(|&b| b == 0)
                            .unwrap_or(payload.len());
                        std::str::from_utf8(&payload[..nul])
                            .ok()
                            .map(|s| s.to_string())
                    };
                    let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(surf) = st.surfaces.get(&id) {
                        if let Some(k) = parsed_key {
                            if let Some(val) = surf.values.get(&k) {
                                return (
                                    K_IORETURN_SUCCESS,
                                    Vec::new(),
                                    serialize_os_binary(val),
                                );
                            }
                        } else {
                            // Copy all values dictionary
                            let entries: Vec<(String, OsValue)> = surf
                                .values
                                .iter()
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect();
                            return (
                                K_IORETURN_SUCCESS,
                                Vec::new(),
                                serialize_os_binary(&OsValue::Dict(entries)),
                            );
                        }
                    }
                }
                (K_IORETURN_NOT_FOUND, Vec::new(), Vec::new())
            }
            11 => {
                // remove_value
                if struct_in.len() > 8 {
                    let id = u64::from_le_bytes(struct_in[0..8].try_into().unwrap()) as u32;
                    let payload = &struct_in[8..];
                    let nul = payload
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(payload.len());
                    if let Ok(key) = std::str::from_utf8(&payload[..nul]) {
                        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(surf) = st.surfaces.get_mut(&id) {
                            surf.values.remove(key);
                        }
                    }
                }
                (K_IORETURN_SUCCESS, Vec::new(), Vec::new())
            }
            13 => {
                // limits: 40-byte IOSurfaceLimits struct
                let mut out = vec![0u8; 40];
                let mask = (ROW_ALIGN as u32) - 1;
                out[0..4].copy_from_slice(&mask.to_le_bytes());
                out[4..8].copy_from_slice(&mask.to_le_bytes());
                out[8..16].copy_from_slice(&(16384u64 * 16).to_le_bytes());
                out[16..24].copy_from_slice(&16384u64.to_le_bytes());
                out[24..32].copy_from_slice(&16384u64.to_le_bytes());
                out[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
                (K_IORETURN_SUCCESS, Vec::new(), out)
            }
            14..=16 => {
                // increment_use_count (14), decrement_use_count (15), get_use_count (16)
                let Some(&raw_id) = scalars_in.first() else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                let id = raw_id as u32;
                let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let Some(surf) = st.surfaces.get(&id) else {
                    return (K_IORETURN_NOT_FOUND, Vec::new(), Vec::new());
                };
                let cnt = if surf.host_ptr != 0 {
                    let atom = unsafe { &*((surf.host_ptr + ST_USE_COUNT) as *const AtomicU64) };
                    match selector {
                        14 => atom.fetch_add(1, Ordering::AcqRel) + 1,
                        15 => atom
                            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| c.checked_sub(1))
                            .map_or(0, |prev| prev - 1),
                        _ => atom.load(Ordering::Acquire),
                    }
                } else {
                    0
                };
                if selector == 16 {
                    (K_IORETURN_SUCCESS, vec![cnt], Vec::new())
                } else {
                    (K_IORETURN_SUCCESS, Vec::new(), Vec::new())
                }
            }
            34 => {
                // lookup_from_mach_port(port_name) -> IOSurfaceLockResult
                let Some(&port_raw) = scalars_in.first() else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                let Some(id) = process
                    .mach_hub
                    .lookup_iosurface_port(process.pid, port_raw as u32)
                else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                match self.attach_in_process(process, id) {
                    Ok((props, local_addr)) => (
                        K_IORETURN_SUCCESS,
                        Vec::new(),
                        encode_lock_result(&props, id, local_addr),
                    ),
                    Err(err) => (err, Vec::new(), Vec::new()),
                }
            }
            35 => {
                // create_mach_port(id[, options]) -> mach_port_name_t
                let Some(&raw_id) = scalars_in.first() else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                let id = raw_id as u32;
                if !self.retain_global(id) {
                    return (K_IORETURN_NOT_FOUND, Vec::new(), Vec::new());
                }
                let Some(port) = process.mach_hub.register_iosurface_port(process, id) else {
                    self.release_global(id);
                    return (K_IORETURN_NO_MEMORY, Vec::new(), Vec::new());
                };
                (K_IORETURN_SUCCESS, vec![u64::from(port)], Vec::new())
            }
            17 => {
                // s_set_purgeable(id, new_state) -> old_state
                // 0 = NonVolatile, 1 = Volatile, 2 = Empty, 3 = KeepCurrent
                let Some(&raw_id) = scalars_in.first() else {
                    return (K_IORETURN_BAD_ARGUMENT, Vec::new(), Vec::new());
                };
                let new_state = scalars_in.get(1).copied().unwrap_or(3) as u32;
                let id = raw_id as u32;
                let (old_state, advise_info) = {
                    let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(surf) = st.surfaces.get_mut(&id) else {
                        return (K_IORETURN_NOT_FOUND, Vec::new(), Vec::new());
                    };
                    let prev = surf.purgeable_state;
                    if new_state <= 2 {
                        surf.purgeable_state = new_state;
                    }
                    let use_cnt = if surf.host_ptr != 0 {
                        unsafe { &*((surf.host_ptr + ST_USE_COUNT) as *const AtomicU64) }
                            .load(Ordering::Acquire)
                    } else {
                        1
                    };
                    let info = if use_cnt == 0
                        && surf.host_ptr != 0
                        && surf.total_len > STATE_PAGE_SIZE as usize
                        && surf.total_len - STATE_PAGE_SIZE as usize >= 64 * 1024
                        && (new_state == 1 || new_state == 2)
                    {
                        Some((
                            surf.fd,
                            surf.host_ptr + STATE_PAGE_SIZE as usize,
                            STATE_PAGE_SIZE as usize,
                            surf.total_len - STATE_PAGE_SIZE as usize,
                            new_state,
                        ))
                    } else {
                        None
                    };
                    (prev, info)
                };
                #[cfg(target_os = "linux")]
                if let Some((fd, ptr, pix_off, alloc_sz, state)) = advise_info {
                    extern "C" {
                        fn madvise(addr: *mut core::ffi::c_void, len: usize, advice: i32) -> i32;
                        fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
                    }
                    const MADV_DONTNEED_VAL: i32 = 4;
                    const MADV_PAGEOUT_VAL: i32 = 21;
                    const FALLOC_FL_KEEP_SIZE_VAL: i32 = 0x01;
                    const FALLOC_FL_PUNCH_HOLE_VAL: i32 = 0x02;
                    unsafe {
                        if state == 2 {
                            let _ = madvise(ptr as *mut core::ffi::c_void, alloc_sz, MADV_DONTNEED_VAL);
                            if fd >= 0 {
                                let _ = fallocate(
                                    fd,
                                    FALLOC_FL_PUNCH_HOLE_VAL | FALLOC_FL_KEEP_SIZE_VAL,
                                    pix_off as i64,
                                    alloc_sz as i64,
                                );
                            }
                        } else if state == 1 {
                            let _ = madvise(ptr as *mut core::ffi::c_void, alloc_sz, MADV_PAGEOUT_VAL);
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                let _ = advise_info;
                (K_IORETURN_SUCCESS, vec![u64::from(old_state)], Vec::new())
            }
            5 | 12 | 18 | 19 | 20 | 21 | 22 | 23 | 24 | 27 | 31 | 33 | 43 | 44 | 50 | 52
            | 54 => (K_IORETURN_SUCCESS, vec![0], Vec::new()),
            _ => (K_IORETURN_UNSUPPORTED, Vec::new(), Vec::new()),
        }
    }

    /// Dispatch `iokit_user_client_trap` (`-100`) on an `IOSurfaceRootUserClient` connection.
    /// `args` are `[p1, p2, p3, p4, p5, p6]` (`frame.arguments[2..8]`).
    pub fn trap(&self, process: &Process, index: u32, args: &[u64; 6]) -> u64 {
        let id = args[0] as u32;
        match index {
            0 | 1 => {
                // increment (0) / decrement (1) global use count
                let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !st.local_maps.contains_key(&(process.pid, id)) {
                    return K_IORETURN_NOT_FOUND as u32 as u64;
                }
                if let Some(surf) = st.surfaces.get(&id) {
                    if surf.host_ptr != 0 {
                        let atom =
                            unsafe { &*((surf.host_ptr + ST_USE_COUNT) as *const AtomicU64) };
                        if index == 0 {
                            atom.fetch_add(1, Ordering::AcqRel);
                        } else {
                            let _ = atom.fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                                c.checked_sub(1)
                            });
                        }
                    }
                }
                0
            }
            2 | 3 => {
                // lock (2) / unlock (3) (id, options, seed_out*)
                let read_only = (args[1] & 1) != 0;
                let seed_ptr = args[2];
                let (seed, readback) = {
                    let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.local_maps.contains_key(&(process.pid, id)) {
                        return K_IORETURN_NOT_FOUND as u32 as u64;
                    }
                    let Some(surf) = st.surfaces.get_mut(&id) else {
                        return K_IORETURN_NOT_FOUND as u32 as u64;
                    };
                    let seed = if surf.host_ptr != 0 {
                        let atom =
                            unsafe { &*((surf.host_ptr + ST_SEED) as *const AtomicU32) };
                        if index == 3 && !read_only {
                            surf.gpu_dirty = false;
                            atom.fetch_add(1, Ordering::AcqRel) + 1
                        } else {
                            atom.load(Ordering::Acquire)
                        }
                    } else {
                        1
                    };
                    let readback = if index == 2 && surf.gpu_dirty && surf.host_ptr != 0 {
                        surf.gpu_dirty = false;
                        Some((
                            surf.host_ptr + STATE_PAGE_SIZE as usize,
                            surf.props.alloc_size as usize,
                            surf.props.width as u32,
                            surf.props.height as u32,
                            surf.props.bytes_per_row as u32,
                        ))
                    } else {
                        None
                    };
                    (seed, readback)
                };
                #[cfg(all(feature = "metal-renderer", not(windows)))]
                if let Some((dst_addr, alloc_size, width, height, bytes_per_row)) = readback {
                    let _ = crate::metal_objc::sync_gpu_iosurface_to_cpu(
                        id,
                        dst_addr as *mut u8,
                        alloc_size,
                        width,
                        height,
                        bytes_per_row,
                        seed,
                    );
                }
                #[cfg(not(all(feature = "metal-renderer", not(windows))))]
                let _ = readback;
                if seed_ptr != 0 {
                    if let Some(write) = process.copy_out {
                        let _ = unsafe {
                            write(
                                process.host_context,
                                seed_ptr,
                                seed.to_le_bytes().as_ptr(),
                                4,
                            )
                        };
                    }
                }
                0
            }
            4 => {
                let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if st.local_maps.contains_key(&(process.pid, id)) {
                    0
                } else {
                    K_IORETURN_NOT_FOUND as u32 as u64
                }
            }
            5 => {
                if self.detach_in_process(process, id) {
                    0
                } else {
                    K_IORETURN_NOT_FOUND as u32 as u64
                }
            }
            8 | 9 => 0,
            _ => K_IORETURN_UNSUPPORTED as u32 as u64,
        }
    }

    /// Inspect and copy/scan out a live `IOSurface`'s host-mapped pixel buffer for
    /// `IOMobileFramebuffer` presentation onto Harmonios's single `XComponent`.
    pub fn with_surface_pixels<R>(
        &self,
        id: u32,
        f: impl FnOnce(&IoSurfaceProps, &[u8]) -> R,
    ) -> Option<R> {
        struct SurfaceRefGuard<'a> {
            table: &'a IoSurfaceTable,
            id: u32,
        }
        impl Drop for SurfaceRefGuard<'_> {
            fn drop(&mut self) {
                self.table.release_global(self.id);
            }
        }
        struct UseCountPin(*const AtomicU64);
        impl Drop for UseCountPin {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    let atom = unsafe { &*self.0 };
                    let _ = atom.fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                        c.checked_sub(1)
                    });
                }
            }
        }
        let (props, host_ptr, total_len, use_atom_ptr) = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let surf = st.surfaces.get_mut(&id)?;
            if surf.host_ptr == 0 || surf.total_len <= STATE_PAGE_SIZE as usize {
                return None;
            }
            // Pin global refcount before dropping `self.inner` so a concurrent
            // destroy cannot `munmap` `host_ptr` while we inspect it.
            surf.refs += 1;
            let atom_ptr = (surf.host_ptr + ST_USE_COUNT) as *const AtomicU64;
            unsafe { &*atom_ptr }.fetch_add(1, Ordering::AcqRel);
            (surf.props, surf.host_ptr, surf.total_len, atom_ptr)
        };
        // Drop order: `_pin` decrements `ST_USE_COUNT` while `host_ptr` is still
        // pinned, then `_ref_guard` releases the global ref (unmapping if 0).
        let _ref_guard = SurfaceRefGuard { table: self, id };
        let _pin = UseCountPin(use_atom_ptr);
        let pixel_len = total_len - STATE_PAGE_SIZE as usize;
        let pixels = unsafe {
            std::slice::from_raw_parts((host_ptr + STATE_PAGE_SIZE as usize) as *const u8, pixel_len)
        };
        Some(f(&props, pixels))
    }

    pub fn surface_props(&self, id: u32) -> Option<IoSurfaceProps> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.surfaces.get(&id).map(|s| s.props)
    }

    /// Read the current atomic seed counter from an `IOSurface`'s shared state page.
    pub fn surface_seed(&self, id: u32) -> u32 {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(surf) = st.surfaces.get(&id) else {
            return 0;
        };
        if surf.host_ptr == 0 || surf.total_len < ST_SEED + std::mem::size_of::<u32>() {
            return 0;
        }
        let seed_atom = unsafe { &*((surf.host_ptr + ST_SEED) as *const AtomicU32) };
        seed_atom.load(Ordering::Acquire)
    }

    /// Batch-snapshot GPU backing and properties for up to 4 layer IDs in one lock acquisition.
    pub fn snapshot_layers(
        &self,
        ids: &[u32; 4],
        count: usize,
    ) -> [(Option<GpuBacking>, Option<IoSurfaceProps>); 4] {
        let mut out: [(Option<GpuBacking>, Option<IoSurfaceProps>); 4] = Default::default();
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (i, &id) in ids.iter().take(count.min(4)).enumerate() {
            if let Some(s) = st.surfaces.get(&id) {
                out[i] = (s.gpu, Some(s.props));
            }
        }
        out
    }

    /// Attach or replace a shared GPU `VkImage` backing on an existing `IOSurface`.
    /// Returns `true` if `id` exists. If an older distinct GPU backing was present,
    /// its release callback is invoked outside the table lock.
    pub fn register_gpu_image(&self, id: u32, mut backing: GpuBacking) -> bool {
        if backing.vk_image == 0 && backing.metal_texture_handle == 0 {
            return false;
        }
        let replaced = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(surf) = st.surfaces.get_mut(&id) else {
                return false;
            };
            if backing.width == 0 {
                backing.width = surf.props.width as u32;
            }
            if backing.height == 0 {
                backing.height = surf.props.height as u32;
            }
            if backing.vk_format == 0 {
                backing.vk_format = iosurface_pixel_format_to_vk(surf.props.pixel_format);
            }
            let prev = surf.gpu.replace(backing);
            match prev {
                Some(old)
                    if old.vk_image != backing.vk_image
                        || old.metal_texture_handle != backing.metal_texture_handle =>
                {
                    Some(old)
                }
                _ => None,
            }
        };
        if let Some(old) = replaced {
            invoke_gpu_release_callback(id, old);
        }
        true
    }

    /// Look up the shared GPU `VkImage` backing for `IOSurface` `id` across any VPM thread.
    pub fn lookup_gpu_image(&self, id: u32) -> Option<GpuBacking> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.surfaces.get(&id).and_then(|s| s.gpu)
    }

    /// Mark an `IOSurface`'s GPU image as newly written by a submitted GPU command buffer.
    /// Increments both `last_write_generation` and the shared IOSurface seed counter.
    pub fn mark_gpu_written(&self, id: u32) -> Option<u64> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let surf = st.surfaces.get_mut(&id)?;
        let gpu = surf.gpu.as_mut()?;
        gpu.last_write_generation = gpu.last_write_generation.saturating_add(1);
        let gen = gpu.last_write_generation;
        if surf.host_ptr != 0 {
            let seed_atom = unsafe { &*((surf.host_ptr + ST_SEED) as *const AtomicU32) };
            seed_atom.fetch_add(1, Ordering::AcqRel);
        }
        Some(gen)
    }

    /// Synchronize a GPU-rendered `IOSurface` back into its shared CPU backing
    /// buffer immediately (used in macOS multi-process `hub.sock` mode so
    /// cross-process `IOSurface` consumers observe fresh MoltenVK-rendered pixels).
    #[cfg(target_os = "macos")]
    pub fn sync_gpu_to_cpu_now(&self, id: u32) -> bool {
        let info = {
            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.surfaces.get(&id).and_then(|surf| {
                if surf.host_ptr == 0 || surf.props.alloc_size == 0 {
                    return None;
                }
                let seed = unsafe { &*((surf.host_ptr + ST_SEED) as *const AtomicU32) }
                    .load(Ordering::Acquire);
                Some((
                    surf.host_ptr + STATE_PAGE_SIZE as usize,
                    surf.props.alloc_size as usize,
                    surf.props.width as u32,
                    surf.props.height as u32,
                    surf.props.bytes_per_row as u32,
                    seed,
                ))
            })
        };
        #[cfg(feature = "metal-renderer")]
        if let Some((dst_addr, alloc_size, width, height, bytes_per_row, seed)) = info {
            return crate::metal_objc::sync_gpu_iosurface_to_cpu(
                id,
                dst_addr as *mut u8,
                alloc_size,
                width,
                height,
                bytes_per_row,
                seed,
            );
        }
        #[cfg(not(feature = "metal-renderer"))]
        let _ = info;
        false
    }

    /// Detach and release the GPU backing from `IOSurface` `id`, invoking the GPU release callback.
    pub fn release_gpu_image(&self, id: u32) -> Option<GpuBacking> {
        let removed = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.surfaces.get_mut(&id).and_then(|s| s.gpu.take())
        };
        if let Some(gpu) = removed {
            invoke_gpu_release_callback(id, gpu);
        }
        removed
    }

    /// Update whether `IOSurface` `id` is eligible for HWC Direct-Scanout bypass.
    pub fn set_fullscreen_candidate(&self, id: u32, is_fullscreen: bool) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(surf) = st.surfaces.get_mut(&id) {
            if let Some(gpu) = surf.gpu.as_mut() {
                gpu.is_fullscreen_candidate = is_fullscreen;
                return true;
            }
        }
        false
    }

    /// Create a host-only `IOSurface` entry directly (used by tests or native host producers).
    #[cfg(test)]
    pub(crate) fn insert_test_surface(&self, width: u64, height: u64, pixel_format: u32) -> u32 {
        let mut props = IoSurfaceProps {
            width,
            height,
            pixel_format,
            ..Default::default()
        };
        assert!(layout_surface_props(&mut props));
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let id = st.next_id;
        st.next_id = st.next_id.wrapping_add(1).max(1);
        st.surfaces.insert(
            id,
            SurfaceEntry {
                refs: 1,
                props,
                fd: -1,
                total_len: 0,
                host_ptr: 0,
                values: BTreeMap::new(),
                gpu: None,
                gpu_dirty: false,
                purgeable_state: 0,
            },
        );
        id
    }

    pub fn mark_gpu_dirty(&self, id: u32) {
        if id == 0 {
            return;
        }
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(surf) = st.surfaces.get_mut(&id) {
            surf.gpu_dirty = true;
        }
    }
}

// ============================================================================
// C FFI for Shared GPU `IOSurface` Backing Lifecycle
// ============================================================================

#[no_mangle]
pub extern "C" fn hm_iosurface_set_gpu_release_callback(cb: Option<GpuReleaseCallback>) {
    set_gpu_release_callback(cb);
}

/// # Safety
/// `backing` must point to a readable `GpuBacking`.
#[no_mangle]
pub unsafe extern "C" fn hm_iosurface_register_gpu_image(
    surface_id: u32,
    backing: *const GpuBacking,
) -> bool {
    if surface_id == 0 || backing.is_null() {
        return false;
    }
    table().register_gpu_image(surface_id, unsafe { *backing })
}

/// # Safety
/// `out` must point to writable `GpuBacking` storage.
#[no_mangle]
pub unsafe extern "C" fn hm_iosurface_lookup_gpu_image(
    surface_id: u32,
    out: *mut GpuBacking,
) -> bool {
    if surface_id == 0 || out.is_null() {
        return false;
    }
    match table().lookup_gpu_image(surface_id) {
        Some(b) => {
            unsafe { *out = b };
            true
        }
        None => false,
    }
}

#[no_mangle]
pub extern "C" fn hm_iosurface_mark_gpu_written(surface_id: u32) -> u64 {
    if surface_id == 0 {
        return 0;
    }
    table().mark_gpu_written(surface_id).unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn hm_iosurface_release_gpu_image(surface_id: u32) -> bool {
    if surface_id == 0 {
        return false;
    }
    table().release_gpu_image(surface_id).is_some()
}

#[no_mangle]
pub extern "C" fn hm_iosurface_set_fullscreen_candidate(
    surface_id: u32,
    is_fullscreen: bool,
) -> bool {
    if surface_id == 0 {
        return false;
    }
    table().set_fullscreen_candidate(surface_id, is_fullscreen)
}

/// # Safety
/// Output pointers may be null; non-null pointers must be writable.
#[no_mangle]
pub unsafe extern "C" fn hm_iosurface_get_props(
    surface_id: u32,
    out_width: *mut u32,
    out_height: *mut u32,
    out_pixel_format: *mut u32,
    out_bytes_per_row: *mut u32,
) -> bool {
    let Some(props) = table().surface_props(surface_id) else {
        return false;
    };
    if !out_width.is_null() {
        unsafe { *out_width = props.width as u32 };
    }
    if !out_height.is_null() {
        unsafe { *out_height = props.height as u32 };
    }
    if !out_pixel_format.is_null() {
        unsafe { *out_pixel_format = props.pixel_format };
    }
    if !out_bytes_per_row.is_null() {
        unsafe { *out_bytes_per_row = props.bytes_per_row as u32 };
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_layout_computes_64b_aligned_bgra_and_biplanar_nv12() {
        let dict = OsValue::Dict(vec![
            ("IOSurfaceWidth".into(), OsValue::num32(1170)),
            ("IOSurfaceHeight".into(), OsValue::num32(2532)),
            ("IOSurfacePixelFormat".into(), OsValue::num32(0x4247_5241)),
            ("IOSurfaceBytesPerElement".into(), OsValue::num32(4)),
        ]);
        let bin = serialize_os_binary(&dict);
        let mut props = parse_surface_props(&bin).expect("parsed binary props");
        assert!(layout_surface_props(&mut props));
        assert_eq!(props.bytes_per_row, 4736); // align(1170 * 4 = 4680, 64)
        assert_eq!(props.alloc_size % STATE_PAGE_SIZE, 0);
        assert!(props.alloc_size >= 4736 * 2532);

        let mut nv12 = IoSurfaceProps {
            width: 1920,
            height: 1080,
            pixel_format: 0x3432_3076, // '420v'
            ..Default::default()
        };
        assert!(layout_surface_props(&mut nv12));
        assert_eq!(nv12.plane_count, 2);
        assert_eq!(nv12.planes[0].bytes_per_row, 1920);
        assert_eq!(nv12.planes[1].bytes_per_row, 1920);
        assert!(nv12.planes[1].offset >= 1920 * 1080);
    }

    #[test]
    fn shared_fd_allocates_and_mmaps_across_views() {
        let fd = create_shared_fd(0x8000).expect("shared fd created");
        unsafe {
            let p1 = host_mmap_shared_rw(fd, 0x8000).expect("view 1");
            let p2 = host_mmap_shared_rw(fd, 0x8000).expect("view 2");
            std::ptr::write_volatile(p1.add(0x4000) as *mut u32, 0xcafe_babe);
            assert_eq!(
                std::ptr::read_volatile(p2.add(0x4000) as *const u32),
                0xcafe_babe
            );
            host_munmap_and_close(p1, 0x8000, -1);
            host_munmap_and_close(p2, 0x8000, fd);
        }
    }

    #[test]
    fn gpu_backing_registers_tracks_generation_and_invokes_release_on_destroy() {
        use std::sync::atomic::AtomicU64;

        static RELEASED_SURFACE: AtomicU32 = AtomicU32::new(0);
        static RELEASED_VK_IMAGE: AtomicU64 = AtomicU64::new(0);
        static RELEASE_COUNT: AtomicU32 = AtomicU32::new(0);
        static TEST_LOCK: Mutex<()> = Mutex::new(());

        extern "C" fn on_release(surface_id: u32, backing: *const GpuBacking) {
            RELEASED_SURFACE.store(surface_id, Ordering::SeqCst);
            if !backing.is_null() {
                RELEASED_VK_IMAGE.store(unsafe { (*backing).vk_image }, Ordering::SeqCst);
            }
            RELEASE_COUNT.fetch_add(1, Ordering::SeqCst);
        }

        let _guard = TEST_LOCK.lock().unwrap();
        RELEASED_SURFACE.store(0, Ordering::SeqCst);
        RELEASED_VK_IMAGE.store(0, Ordering::SeqCst);
        RELEASE_COUNT.store(0, Ordering::SeqCst);
        set_gpu_release_callback(Some(on_release));

        let sid = table().insert_test_surface(1080, 2400, 0x4247_5241);
        assert!(table().lookup_gpu_image(sid).is_none());

        let backing = GpuBacking {
            vk_image: 0xDEAD_BEEF_1234_0001,
            vk_image_view: 0xDEAD_BEEF_1234_0002,
            vk_device_memory: 0xDEAD_BEEF_1234_0003,
            metal_texture_handle: 0x4242,
            width: 0, // auto-filled from surface props
            height: 0,
            vk_format: 0, // auto-mapped from 'BGRA'
            is_private_gpu: true,
            owner_pid: 42,
            last_write_generation: 0,
            is_fullscreen_candidate: true,
            ..Default::default()
        };
        assert!(unsafe { hm_iosurface_register_gpu_image(sid, &backing) });

        // Cross-VPM lookup returns identical VkImage and auto-populated dimensions/format
        let mut fetched = GpuBacking::default();
        assert!(unsafe { hm_iosurface_lookup_gpu_image(sid, &mut fetched) });
        assert_eq!(fetched.vk_image, 0xDEAD_BEEF_1234_0001);
        assert_eq!(fetched.width, 1080);
        assert_eq!(fetched.height, 2400);
        assert_eq!(fetched.vk_format, 44); // VK_FORMAT_B8G8R8A8_UNORM
        assert!(fetched.is_private_gpu);
        assert!(fetched.is_fullscreen_candidate);
        assert_eq!(fetched.owner_pid, 42);

        // GPU write marks bump monotonic generation
        assert_eq!(hm_iosurface_mark_gpu_written(sid), 1);
        assert_eq!(hm_iosurface_mark_gpu_written(sid), 2);
        assert_eq!(table().lookup_gpu_image(sid).unwrap().last_write_generation, 2);

        // Replacing GPU backing releases the old VkImage immediately without leaking
        let replacement = GpuBacking {
            vk_image: 0xCAFE_BABE_9999_0001,
            metal_texture_handle: 0x8484,
            is_private_gpu: true,
            owner_pid: 42,
            ..Default::default()
        };
        assert!(table().register_gpu_image(sid, replacement));
        assert_eq!(RELEASE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(RELEASED_VK_IMAGE.load(Ordering::SeqCst), 0xDEAD_BEEF_1234_0001);

        // Destroying the IOSurface (refcount -> 0) triggers cleanup of the active VkImage
        table().release_global(sid);
        assert_eq!(RELEASE_COUNT.load(Ordering::SeqCst), 2);
        assert_eq!(RELEASED_SURFACE.load(Ordering::SeqCst), sid);
        assert_eq!(RELEASED_VK_IMAGE.load(Ordering::SeqCst), 0xCAFE_BABE_9999_0001);
        assert!(table().lookup_gpu_image(sid).is_none());

        set_gpu_release_callback(None);
    }

    #[test]
    fn saturating_use_count_decrement_never_underflows() {
        let p = Process::new(501, 1, 0);
        let fd = create_shared_fd(STATE_PAGE_SIZE).expect("shared fd created");
        let ptr = unsafe { host_mmap_shared_rw(fd, STATE_PAGE_SIZE as usize) }.expect("mmap page");
        let sid = table().insert_test_surface(64, 64, 0x4247_5241);
        {
            let mut st = table().inner.lock().unwrap();
            let surf = st.surfaces.get_mut(&sid).expect("test surface inserted");
            surf.fd = fd;
            surf.total_len = STATE_PAGE_SIZE as usize;
            surf.host_ptr = ptr as usize;
            st.local_maps.insert(
                (p.pid, sid),
                LocalSurfaceMap {
                    addr: 0x1000_0000,
                    len: STATE_PAGE_SIZE,
                    refs: 1,
                },
            );
        }

        // Decrement at 0 stays 0 via both trap and selector 15
        assert_eq!(table().trap(&p, 1, &[u64::from(sid), 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            table().method(&p, 16, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, vec![0], Vec::new())
        );

        assert_eq!(
            table().method(&p, 14, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, Vec::new(), Vec::new())
        );
        assert_eq!(
            table().method(&p, 16, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, vec![1], Vec::new())
        );
        assert_eq!(
            table().method(&p, 15, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, Vec::new(), Vec::new())
        );
        assert_eq!(
            table().method(&p, 16, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, vec![0], Vec::new())
        );
        assert_eq!(
            table().method(&p, 15, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, Vec::new(), Vec::new())
        );
        assert_eq!(
            table().method(&p, 16, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, vec![0], Vec::new())
        );

        assert_eq!(table().trap(&p, 0, &[u64::from(sid), 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            table().method(&p, 16, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, vec![1], Vec::new())
        );
        assert_eq!(table().trap(&p, 1, &[u64::from(sid), 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            table().method(&p, 16, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, vec![0], Vec::new())
        );
        assert_eq!(table().trap(&p, 1, &[u64::from(sid), 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            table().method(&p, 16, &[u64::from(sid)], &[]),
            (K_IORETURN_SUCCESS, vec![0], Vec::new())
        );

        table()
            .inner
            .lock()
            .unwrap()
            .local_maps
            .remove(&(p.pid, sid));
        table().release_global(sid);
    }
}
