//! Shared `cache-info.json`, `HMDATA01` (`cache-data.pack`), and raw
//! `dyld_shared_cache_arm64e*` loader in the common Rust kernel.
//!
//! Reads the exact metadata format produced by
//! `tools/converter/src/toolkit/data_pack.rs` and consumed by
//! `native/platform/data_pager.cpp`, and maps a real multi-subcache Apple
//! `dyld_shared_cache` into the host process with slide rebases, instruction
//! bridging (`svc #0x80`, `mrs tpidrro_el0`, `mrs tpidr_el0`), and `arm64e`
//! PAC stripping.

use crate::cache::{self, CacheFile, CacheSet};
use crate::host::bridge_instruction;
use crate::host::memory::{flush_instruction_cache, map_fixed, protect, reserve, PAGE_SIZE};
use crate::macho::pacstrip;
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use std::sync::OnceLock;

/// Host `pthread_key_t` storing the current thread's guest TSD base pointer on
/// macOS `arm64`, read directly in 2 cycles by inline TLS trampolines
/// (`mrs xN, tpidrro_el0; ldr xN, [xN, #(key * 8)]; b pc+4`) with zero traps.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
static HOST_GUEST_TSD_KEY: OnceLock<Option<u32>> = OnceLock::new();

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn host_guest_tsd_key() -> Option<u32> {
    if std::env::var_os("HM_DISABLE_TLS_TRAMPOLINE").is_some() {
        return None;
    }
    *HOST_GUEST_TSD_KEY.get_or_init(|| {
        let mut key: libc::pthread_key_t = 0;
        if unsafe { libc::pthread_key_create(&mut key, None) } == 0 && (key as u64) < 4096 {
            Some(key as u32)
        } else {
            None
        }
    })
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn set_host_guest_tsd(tsd: u64) {
    if let Some(key) = host_guest_tsd_key() {
        unsafe {
            libc::pthread_setspecific(key as libc::pthread_key_t, tsd as *const c_void);
        }
    }
}

/// 512 KiB per-subcache executable trampoline cave placed right before each
/// 124 MiB `__TEXT` subcache (within ±128 MiB ARM64 `b` range).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const TLS_CAVE_SIZE: u64 = 0x8_0000;

pub const HMDATA_MAGIC: &[u8; 8] = b"HMDATA01";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheInfo {
    pub architecture: String,
    pub platform: u32,
    pub os_version: u32,
    pub preferred_base: u64,
    pub region_size: u64,
    pub dyld_header_address: u64,
    pub dyld_entry_address: u64,
    pub files: Vec<CacheFileInfo>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheFileInfo {
    pub path: String,
    pub uuid: String,
    pub size: u64,
}

impl CacheInfo {
    pub fn load(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))
    }

    pub fn os_version_string(&self) -> String {
        let major = (self.os_version >> 16) & 0xff;
        let minor = (self.os_version >> 8) & 0xff;
        let patch = self.os_version & 0xff;
        format!("{major}.{minor}.{patch}")
    }

    pub fn primary_uuid(&self) -> Option<&str> {
        self.files.first().map(|f| f.uuid.as_str())
    }
}

#[derive(Clone, Debug)]
pub struct DataMapping {
    pub start: u64,
    pub size: u64,
    pub data_offset: u64,
    pub max_prot: u32,
    pub init_prot: u32,
    pub slide_page: u64,
    pub value_add: u64,
    pub starts_offset: u64,
    pub crc_offset: u64,
    pub starts_count: u64,
}

#[derive(Clone, Debug)]
pub struct CacheDataPackHeader {
    pub uuid_hex: String,
    pub preferred_base: u64,
    pub region_size: u64,
    pub total_bytes: u64,
    pub metadata_end: u32,
    pub metadata_crc: u32,
    pub mappings: Vec<DataMapping>,
}

impl CacheDataPackHeader {
    /// Parse the `HMDATA01` header and mapping table from a `cache-data.pack` file.
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let mut hdr = [0u8; 64];
        file.read_exact(&mut hdr)
            .map_err(|e| format!("read header {}: {e}", path.display()))?;
        if &hdr[0..8] != HMDATA_MAGIC {
            return Err("invalid cache-data.pack magic (expected HMDATA01)".into());
        }
        let mut uuid_hex = String::with_capacity(32);
        for b in &hdr[8..24] {
            uuid_hex.push_str(&format!("{b:02x}"));
        }
        let preferred_base = u64_le(&hdr, 24);
        let region_size = u64_le(&hdr, 32);
        let mapping_count = u64_le(&hdr, 40) as usize;
        let total_bytes = u64_le(&hdr, 48);
        let metadata_end = u32_le(&hdr, 56);
        let metadata_crc = u32_le(&hdr, 60);

        if mapping_count == 0 || mapping_count > 16384 {
            return Err(format!("invalid HMDATA01 mapping count {mapping_count}"));
        }
        let table_bytes = mapping_count * 80;
        let mut table = vec![0u8; table_bytes];
        file.seek(SeekFrom::Start(64))
            .map_err(|e| format!("seek {}: {e}", path.display()))?;
        file.read_exact(&mut table)
            .map_err(|e| format!("read mapping table {}: {e}", path.display()))?;

        let mut mappings = Vec::with_capacity(mapping_count);
        for i in 0..mapping_count {
            let off = i * 80;
            mappings.push(DataMapping {
                start: u64_le(&table, off),
                size: u64_le(&table, off + 8),
                data_offset: u64_le(&table, off + 16),
                max_prot: u64_le(&table, off + 24) as u32,
                init_prot: u64_le(&table, off + 32) as u32,
                slide_page: u64_le(&table, off + 40),
                value_add: u64_le(&table, off + 48),
                starts_offset: u64_le(&table, off + 56),
                crc_offset: u64_le(&table, off + 64),
                starts_count: u64_le(&table, off + 72),
            });
        }
        Ok(Self {
            uuid_hex,
            preferred_base,
            region_size,
            total_bytes,
            metadata_end,
            metadata_crc,
            mappings,
        })
    }
}

/// A live, slid `dyld_shared_cache_arm64e*` mapped in the current host process.
pub struct LoadedSharedCache {
    pub base: u64,
    pub preferred_base: u64,
    pub region_size: u64,
    pub dyld_header: u64,
    pub dyld_entry: u64,
    pub cache_file_device: u64,
    pub cache_file_inode: u64,
    pub subcache_count: usize,
    pub mapping_count: usize,
    pub bridged_instructions: u64,
    pub pac_stripped: u64,
    pub rebased_pointers: u64,
    /// `(start, end, writable)` ranges for publishing into `RegionTable`.
    pub regions: Vec<(u64, u64, bool)>,
}

/// Guest virtual path for the primary iOS `dyld_shared_cache`.
pub const GUEST_CACHE_PATH: &[u8] =
    b"/System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e\0";

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PrepatchedEntry {
    rel_offset: u64,
    size: u64,
    file_offset: u64,
    src_path: Option<String>,
    executable: bool,
    final_writable: bool,
    region_writable: bool,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PrepatchedManifest {
    version: u32,
    uuid: String,
    base: u64,
    preferred_base: u64,
    region_size: u64,
    tsd_key: Option<u32>,
    subcache_count: usize,
    mapping_count: usize,
    bridged_instructions: u64,
    pac_stripped: u64,
    rebased_pointers: u64,
    entries: Vec<PrepatchedEntry>,
}

#[cfg(target_os = "macos")]
fn prepatched_cache_dir(uuid: &str) -> Option<std::path::PathBuf> {
    if std::env::var_os("HM_DISABLE_PREPATCHED_CACHE").is_some() || uuid.is_empty() {
        return None;
    }
    let root = std::env::var_os("HM_PREPATCHED_CACHE_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| std::path::PathBuf::from(h).join(".harmonios/emulator/prepatched"))
        })?;
    Some(root.join(uuid))
}

#[cfg(target_os = "macos")]
fn write_dyld_data_tail(
    primary_path: &Path,
    base: u64,
    region_size: u64,
    regions: &[(u64, u64, bool)],
) -> (u64, u64) {
    let mut cache_file_device = 1u64;
    let mut cache_file_inode = 1u64;
    if let Ok(meta) = std::fs::metadata(primary_path) {
        use std::os::unix::fs::MetadataExt;
        cache_file_device = (meta.dev() as u32) as u64;
        cache_file_inode = meta.ino();
        if cache_file_device == 0 {
            cache_file_device = 1;
        }
        if cache_file_inode == 0 {
            cache_file_inode = 1;
        }
    }
    if let Some(last_end) = regions.iter().map(|r| r.1).max() {
        if last_end < base + region_size {
            if let Ok(tail_ptr) = map_fixed(last_end, (base + region_size) - last_end, true) {
                let page = tail_ptr as *mut u8;
                let magic = b"dyld_data    v4";
                let path_offset = 112u32;
                let path_size = GUEST_CACHE_PATH.len() as u32;
                unsafe {
                    std::ptr::copy_nonoverlapping(magic.as_ptr(), page, magic.len());
                    std::ptr::copy_nonoverlapping(
                        cache_file_device.to_le_bytes().as_ptr(),
                        page.add(16),
                        8,
                    );
                    std::ptr::copy_nonoverlapping(
                        cache_file_inode.to_le_bytes().as_ptr(),
                        page.add(24),
                        8,
                    );
                    std::ptr::copy_nonoverlapping(
                        path_offset.to_le_bytes().as_ptr(),
                        page.add(36),
                        4,
                    );
                    std::ptr::copy_nonoverlapping(
                        path_size.to_le_bytes().as_ptr(),
                        page.add(92),
                        4,
                    );
                    std::ptr::copy_nonoverlapping(
                        GUEST_CACHE_PATH.as_ptr(),
                        page.add(path_offset as usize),
                        GUEST_CACHE_PATH.len(),
                    );
                    let _ = protect(tail_ptr, (base + region_size) - last_end, false, false);
                }
            }
        }
    }
    (cache_file_device, cache_file_inode)
}

#[cfg(target_os = "macos")]
fn reserve_hinted(hint: u64, span: u64) -> Result<u64, String> {
    if hint != 0 {
        let addr = unsafe {
            libc::mmap(
                hint as *mut c_void,
                span as usize,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if addr != libc::MAP_FAILED {
            return Ok(addr as u64);
        }
    }
    reserve(span)
}

#[cfg(target_os = "macos")]
fn read_prepatched_manifest(info: &CacheInfo) -> Option<(std::path::PathBuf, PrepatchedManifest)> {
    let uuid = info.primary_uuid()?;
    let dir = prepatched_cache_dir(uuid)?;
    let manifest_bytes = std::fs::read(dir.join("manifest.json")).ok()?;
    let manifest: PrepatchedManifest = serde_json::from_slice(&manifest_bytes).ok()?;
    if manifest.version != 1
        || manifest.uuid != uuid
        || manifest.preferred_base != info.preferred_base
        || manifest.region_size != info.region_size
    {
        return None;
    }
    Some((dir, manifest))
}

#[cfg(target_os = "macos")]
fn try_load_prepatched(
    primary_path: &Path,
    info: &CacheInfo,
    dir: &Path,
    manifest: &PrepatchedManifest,
    base: u64,
    tsd_key: Option<u32>,
) -> Option<LoadedSharedCache> {
    if manifest.base != base || manifest.tsd_key != tsd_key {
        return None;
    }
    let image_file = File::open(dir.join("image.bin")).ok()?;
    let image_len = image_file.metadata().ok()?.len();
    let mut src_files: std::collections::HashMap<String, (File, u64)> =
        std::collections::HashMap::new();
    let mut regions = Vec::with_capacity(manifest.entries.len());

    let t0 = std::time::Instant::now();
    for entry in &manifest.entries {
        if entry.size == 0 || entry.rel_offset + entry.size > info.region_size {
            return None;
        }
        let dest = base + entry.rel_offset;
        if (dest & (PAGE_SIZE - 1)) != 0 || (entry.file_offset & (PAGE_SIZE - 1)) != 0 {
            return None;
        }
        // macOS arm64 refuses mmap(PROT_READ | PROT_EXEC) directly on unsigned
        // files; map PROT_READ (or RW) first and then mprotect to PROT_READ|PROT_EXEC.
        let init_prot = if entry.final_writable {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        let (fd, flen) = match &entry.src_path {
            None => (image_file.as_raw_fd(), image_len),
            Some(path) => {
                if !src_files.contains_key(path) {
                    let f = File::open(path).ok()?;
                    let len = f.metadata().ok()?.len();
                    src_files.insert(path.clone(), (f, len));
                }
                let (f, len) = src_files.get(path)?;
                (f.as_raw_fd(), *len)
            }
        };
        if entry.file_offset.checked_add(entry.size)? > flen {
            return None;
        }
        let mapped = unsafe {
            libc::mmap(
                dest as *mut c_void,
                entry.size as usize,
                init_prot,
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                fd,
                entry.file_offset as libc::off_t,
            )
        };
        if mapped == libc::MAP_FAILED || mapped as u64 != dest {
            return None;
        }
        if entry.executable {
            if unsafe { protect(dest as *mut c_void, entry.size, true, false) }.is_err() {
                return None;
            }
        }
        regions.push((dest, dest + entry.size, entry.region_writable));
    }

    let (cache_file_device, cache_file_inode) =
        write_dyld_data_tail(primary_path, base, info.region_size, &regions);
    let dyld_header = base + (info.dyld_header_address - info.preferred_base);
    let dyld_entry = base + (info.dyld_entry_address - info.preferred_base);
    eprintln!(
        "[cache] prepatched fast-load hit in {}ms ({} entries, base={:#x})",
        t0.elapsed().as_millis(),
        manifest.entries.len(),
        base
    );

    Some(LoadedSharedCache {
        base,
        preferred_base: info.preferred_base,
        region_size: info.region_size,
        dyld_header,
        dyld_entry,
        cache_file_device,
        cache_file_inode,
        subcache_count: manifest.subcache_count,
        mapping_count: manifest.mapping_count,
        bridged_instructions: manifest.bridged_instructions,
        pac_stripped: manifest.pac_stripped,
        rebased_pointers: manifest.rebased_pointers,
        regions,
    })
}

#[cfg(target_os = "macos")]
fn save_prepatched(
    info: &CacheInfo,
    cache: &LoadedSharedCache,
    tsd_key: Option<u32>,
    segments: &[MappedSegment],
) {
    use std::io::Write;
    let Some(uuid) = info.primary_uuid() else {
        return;
    };
    let Some(dir) = prepatched_cache_dir(uuid) else {
        return;
    };
    if dir.join("manifest.json").exists() && dir.join("image.bin").exists() {
        return;
    }
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let pid = std::process::id();
    let img_tmp = dir.join(format!("image.bin.{pid}.tmp"));
    let man_tmp = dir.join(format!("manifest.json.{pid}.tmp"));
    let Ok(mut img_file) = File::create(&img_tmp) else {
        return;
    };

    let mut entries = Vec::with_capacity(segments.len());
    let mut cur_off = 0u64;
    let zeros = [0u8; 16384];

    for seg in segments {
        if seg.size == 0 || (seg.dest & (PAGE_SIZE - 1)) != 0 {
            let _ = std::fs::remove_file(&img_tmp);
            return;
        }
        if let Some((ref src_path, src_off)) = seg.unmodified_src {
            entries.push(PrepatchedEntry {
                rel_offset: seg.dest - cache.base,
                size: seg.size,
                file_offset: src_off,
                src_path: Some(src_path.clone()),
                executable: seg.executable,
                final_writable: seg.final_writable,
                region_writable: seg.region_writable,
            });
            continue;
        }
        let slice = unsafe { std::slice::from_raw_parts(seg.dest as *const u8, seg.size as usize) };
        if img_file.write_all(slice).is_err() {
            let _ = std::fs::remove_file(&img_tmp);
            return;
        }
        let file_offset = cur_off;
        cur_off += seg.size;
        let rem = (cur_off & (PAGE_SIZE - 1)) as usize;
        if rem != 0 {
            let pad = (PAGE_SIZE as usize) - rem;
            if img_file.write_all(&zeros[..pad]).is_err() {
                let _ = std::fs::remove_file(&img_tmp);
                return;
            }
            cur_off += pad as u64;
        }
        entries.push(PrepatchedEntry {
            rel_offset: seg.dest - cache.base,
            size: seg.size,
            file_offset,
            src_path: None,
            executable: seg.executable,
            final_writable: seg.final_writable,
            region_writable: seg.region_writable,
        });
    }
    if img_file.flush().is_err() {
        let _ = std::fs::remove_file(&img_tmp);
        return;
    }
    drop(img_file);

    let manifest = PrepatchedManifest {
        version: 1,
        uuid: uuid.to_string(),
        base: cache.base,
        preferred_base: cache.preferred_base,
        region_size: cache.region_size,
        tsd_key,
        subcache_count: cache.subcache_count,
        mapping_count: cache.mapping_count,
        bridged_instructions: cache.bridged_instructions,
        pac_stripped: cache.pac_stripped,
        rebased_pointers: cache.rebased_pointers,
        entries,
    };
    let Ok(json) = serde_json::to_vec(&manifest) else {
        let _ = std::fs::remove_file(&img_tmp);
        return;
    };
    if std::fs::write(&man_tmp, json).is_err() {
        let _ = std::fs::remove_file(&img_tmp);
        let _ = std::fs::remove_file(&man_tmp);
        return;
    }
    if std::fs::rename(&img_tmp, dir.join("image.bin")).is_err() {
        let _ = std::fs::remove_file(&img_tmp);
        let _ = std::fs::remove_file(&man_tmp);
        return;
    }
    if std::fs::rename(&man_tmp, dir.join("manifest.json")).is_err() {
        let _ = std::fs::remove_file(&man_tmp);
    }
}

impl LoadedSharedCache {
    /// Load and prepare a raw Apple `dyld_shared_cache_arm64e` (plus all subcaches)
    /// into the current process:
    /// 1. Reserves `region_size` bytes via `mmap(PROT_NONE)`.
    /// 2. Processes subcaches in parallel (up to `available_parallelism().min(8)` threads):
    ///    - Maps 16 KiB-aligned mappings via file-backed `mmap(MAP_PRIVATE | MAP_FIXED)`
    ///      (unslid read-only mappings like `__LINKEDIT` directly `PROT_READ` with zero copy
    ///      and zero anonymous RAM; unaligned or failed mmaps fall back to `map_fixed + read_exact`).
    ///    - Applies version-5 slide rebases in place on the `MAP_PRIVATE` slice.
    ///    - Bridges `svc #0x80` / `mrs tpidrro_el0` / `mrs tpidr_el0` / TPRO and strips
    ///      `arm64e` PAC instructions across executable mappings (writing only patched words).
    ///    - Flushes the instruction cache and sets final W^X protections.
    pub fn load(primary_path: &Path, info: &CacheInfo) -> Result<Self, String> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let tsd_key = host_guest_tsd_key();
        #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
        let tsd_key: Option<u32> = None;

        #[cfg(target_os = "macos")]
        {
            if let Some((dir, manifest)) = read_prepatched_manifest(info) {
                if let Ok(fast_base) = reserve_hinted(manifest.base, info.region_size) {
                    let mut fast_rb = CacheRollback {
                        base: fast_base,
                        size: info.region_size,
                        armed: true,
                    };
                    if let Some(loaded) = try_load_prepatched(
                        primary_path,
                        info,
                        &dir,
                        &manifest,
                        fast_base,
                        tsd_key,
                    ) {
                        fast_rb.armed = false;
                        return Ok(loaded);
                    }
                }
            }
        }

        let set: CacheSet = cache::read(primary_path)?;
        let preferred_base = set.preferred_base;
        let region_size = set.region_size;
        let base = reserve(region_size)?;
        let mut rollback = CacheRollback {
            base,
            size: region_size,
            armed: true,
        };

        let files = &set.files;
        let mut image_addrs: Vec<u64> = set.images.iter().map(|img| img.address).collect();
        image_addrs.sort_unstable();
        image_addrs.dedup();
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let all_ranges: Vec<(u64, u64)> = files
            .iter()
            .flat_map(|f| f.mappings.iter().map(|m| (m.address, m.address + m.size)))
            .collect();
        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
            .min(files.len().max(1));

        let next_idx = AtomicUsize::new(0);
        let aborted = AtomicBool::new(false);

        let worker_results: Vec<Result<Vec<(usize, SubcacheResult)>, String>> =
            std::thread::scope(|scope| {
                let image_addrs_ref: &[u64] = &image_addrs;
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                let ranges_ref: &[(u64, u64)] = &all_ranges;
                let mut handles = Vec::with_capacity(worker_count);
                for _ in 0..worker_count {
                    handles.push(scope.spawn(|| -> Result<Vec<(usize, SubcacheResult)>, String> {
                        let mut done = Vec::new();
                        loop {
                            if aborted.load(Ordering::Relaxed) {
                                return Ok(done);
                            }
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= files.len() {
                                break;
                            }
                            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                            let res = process_subcache(
                                &files[idx],
                                base,
                                preferred_base,
                                region_size,
                                image_addrs_ref,
                                Some((ranges_ref, tsd_key)),
                            );
                            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                            let res = process_subcache(
                                &files[idx],
                                base,
                                preferred_base,
                                region_size,
                                image_addrs_ref,
                            );
                            match res {
                                Ok(res) => done.push((idx, res)),
                                Err(e) => {
                                    aborted.store(true, Ordering::Relaxed);
                                    return Err(e);
                                }
                            }
                        }
                        Ok(done)
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err("subcache loader worker thread panicked".into()))
                    })
                    .collect()
            });

        let mut indexed = Vec::with_capacity(files.len());
        for res in worker_results {
            indexed.extend(res?);
        }
        indexed.sort_by_key(|(idx, _)| *idx);

        let mut regions = Vec::new();
        #[cfg(target_os = "macos")]
        let mut segments = Vec::new();
        let mut mapping_count = 0usize;
        let mut rebased_pointers = 0u64;
        let mut bridged_instructions = 0u64;
        let mut pac_stripped = 0u64;
        for (_, sub) in indexed {
            regions.extend(sub.regions);
            #[cfg(target_os = "macos")]
            segments.extend(sub.segments);
            mapping_count += sub.mapping_count;
            rebased_pointers += sub.rebased_pointers;
            bridged_instructions += sub.bridged_instructions;
            pac_stripped += sub.pac_stripped;
        }
        // Ensure the trailing dynamicConfig page (dyld_cache_header+0x1f0) is
        // mapped with the exact "dyld_data    v4" layout matching
        // native/platform/cache_image.cpp.
        let mut cache_file_device = 1u64;
        let mut cache_file_inode = 1u64;
        if let Ok(meta) = std::fs::metadata(primary_path) {
            use std::os::unix::fs::MetadataExt;
            cache_file_device = (meta.dev() as u32) as u64;
            cache_file_inode = meta.ino();
            if cache_file_device == 0 {
                cache_file_device = 1;
            }
            if cache_file_inode == 0 {
                cache_file_inode = 1;
            }
        }
        if let Some(last_end) = regions.iter().map(|r| r.1).max() {
            if last_end < base + region_size {
                if let Ok(tail_ptr) = map_fixed(last_end, (base + region_size) - last_end, true) {
                    let page = tail_ptr as *mut u8;
                    let magic = b"dyld_data    v4";
                    let path_offset = 112u32;
                    let path_size = GUEST_CACHE_PATH.len() as u32;
                    unsafe {
                        std::ptr::copy_nonoverlapping(magic.as_ptr(), page, magic.len());
                        std::ptr::copy_nonoverlapping(
                            cache_file_device.to_le_bytes().as_ptr(),
                            page.add(16),
                            8,
                        );
                        std::ptr::copy_nonoverlapping(
                            cache_file_inode.to_le_bytes().as_ptr(),
                            page.add(24),
                            8,
                        );
                        std::ptr::copy_nonoverlapping(
                            path_offset.to_le_bytes().as_ptr(),
                            page.add(36),
                            4,
                        );
                        std::ptr::copy_nonoverlapping(
                            path_size.to_le_bytes().as_ptr(),
                            page.add(92),
                            4,
                        );
                        std::ptr::copy_nonoverlapping(
                            GUEST_CACHE_PATH.as_ptr(),
                            page.add(path_offset as usize),
                            GUEST_CACHE_PATH.len(),
                        );
                        let _ = protect(tail_ptr, (base + region_size) - last_end, false, false);
                    }
                }
            }
        }

        let dyld_header = base + (info.dyld_header_address - preferred_base);
        let dyld_entry = base + (info.dyld_entry_address - preferred_base);

        rollback.armed = false;
        let loaded = Self {
            base,
            preferred_base,
            region_size,
            dyld_header,
            dyld_entry,
            cache_file_device,
            cache_file_inode,
            subcache_count: set.files.len(),
            mapping_count,
            bridged_instructions,
            pac_stripped,
            rebased_pointers,
            regions,
        };
        #[cfg(target_os = "macos")]
        save_prepatched(info, &loaded, tsd_key, &segments);
        Ok(loaded)
    }

    pub fn host_address(&self, vm_address: u64) -> u64 {
        self.base + vm_address.wrapping_sub(self.preferred_base)
    }

    pub fn guest_address(&self, host: u64) -> u64 {
        host.wrapping_sub(self.base).wrapping_add(self.preferred_base)
    }

    /// Check if `[address, address + size)` falls inside this cache reservation.
    pub fn contains(&self, address: u64, size: u64) -> bool {
        let Some(end) = address.checked_add(size) else {
            return false;
        };
        address >= self.base && end <= self.base + self.region_size
    }
}

/// Host `VmProtect` callback backed by a live `LoadedSharedCache`.
///
/// Allows `dyld` and guest frameworks to change page protections (e.g.
/// Host `VmProtect` callback for page protection transitions (e.g. malloc
/// guard pages and `dyld` `__DATA_CONST` RW <-> RO).
///
/// # Safety
/// `context` must point to a live `LoadedSharedCache`.
pub unsafe extern "C" fn cache_vm_protect(
    context: *const c_void,
    address: u64,
    size: u64,
    _set_maximum: u32,
    new_protection: u32,
) -> u32 {
    if context.is_null() || size == 0 {
        return 22;
    }
    let cache = unsafe { &*(context as *const LoadedSharedCache) };
    if !cache.contains(address, size) {
        return 14; // EFAULT
    }
    let writable = (new_protection & 2) != 0;
    let executable = (new_protection & 4) != 0;
    if executable && writable {
        return 13; // refuse W+X
    }
    let down = address & !(crate::host::memory::PAGE_SIZE - 1);
    let mapped = crate::host::memory::round_up_page(address - down + size);
    let prot = crate::host::host_protection(new_protection);
    if unsafe { libc::mprotect(down as *mut c_void, mapped as usize, prot) } == 0 {
        0
    } else {
        crate::host::darwin_errno()
    }
}

/// Host `ResolveFileId` callback returning the guest cache path when `(device, inode)`
/// matches the loaded primary `dyld_shared_cache`.
///
/// # Safety
/// `context` must point to a live `LoadedSharedCache`.
pub unsafe extern "C" fn cache_resolve_file_id(
    context: *const c_void,
    device: u64,
    inode: u64,
    path: *mut u8,
    size: *mut usize,
) -> u32 {
    if context.is_null() || path.is_null() || size.is_null() {
        return 14;
    }
    let cache = unsafe { &*(context as *const LoadedSharedCache) };
    if device != cache.cache_file_device || inode != cache.cache_file_inode {
        return 2; // ENOENT
    }
    if unsafe { *size } < GUEST_CACHE_PATH.len() {
        return 34; // ERANGE
    }
    unsafe {
        std::ptr::copy_nonoverlapping(GUEST_CACHE_PATH.as_ptr(), path, GUEST_CACHE_PATH.len());
        *size = GUEST_CACHE_PATH.len();
    }
    0
}

impl Drop for LoadedSharedCache {
    fn drop(&mut self) {
        if self.base != 0 && self.region_size > 0 {
            unsafe { libc::munmap(self.base as *mut c_void, self.region_size as usize) };
        }
    }
}

struct CacheRollback {
    base: u64,
    size: u64,
    armed: bool,
}

impl Drop for CacheRollback {
    fn drop(&mut self) {
        if self.armed && self.base != 0 && self.size > 0 {
            unsafe { libc::munmap(self.base as *mut c_void, self.size as usize) };
        }
    }
}

const MAX_SLIDE_METADATA_BYTES: u64 = 32 * 1024 * 1024;

#[cfg(target_os = "macos")]
struct MappedSegment {
    dest: u64,
    size: u64,
    executable: bool,
    final_writable: bool,
    region_writable: bool,
    unmodified_src: Option<(String, u64)>,
}

struct SubcacheResult {
    regions: Vec<(u64, u64, bool)>,
    #[cfg(target_os = "macos")]
    segments: Vec<MappedSegment>,
    mapping_count: usize,
    rebased_pointers: u64,
    bridged_instructions: u64,
    pac_stripped: u64,
}

fn process_subcache(
    file: &CacheFile,
    base: u64,
    preferred_base: u64,
    region_size: u64,
    image_addrs: &[u64],
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    tls_ctx: Option<(&[(u64, u64)], Option<u32>)>,
) -> Result<SubcacheResult, String> {
    let mut src = File::open(&file.path)
        .map_err(|e| format!("open subcache {}: {e}", file.path.display()))?;
    let mut result = SubcacheResult {
        regions: Vec::with_capacity(file.mappings.len()),
        #[cfg(target_os = "macos")]
        segments: Vec::with_capacity(file.mappings.len() + 1),
        mapping_count: 0,
        rebased_pointers: 0,
        bridged_instructions: 0,
        pac_stripped: 0,
    };

    for m in &file.mappings {
        if m.size == 0 {
            continue;
        }
        let Some(rel) = m.address.checked_sub(preferred_base) else {
            continue;
        };
        if rel + m.size > region_size {
            continue;
        }
        let dest = base + rel;
        let region_writable = (m.protection & 2) != 0;
        let executable = (m.protection & 4) != 0;
        // Keep non-executable RW-capable mappings (e.g. TPRO / .dylddata
        // with max=3, init=1) writable for user-space execution without
        // hardware TPRO keys.
        let final_writable = region_writable || (!executable && (m.max_protection & 2) != 0);
        let needs_rebase = m.slide_info_size != 0 && m.slide_version == Some(5);
        let map_rw = needs_rebase || executable || final_writable;

        let file_backed = map_mapping_file_backed(dest, m.size, &src, m.file_offset, file.size, map_rw);
        if !file_backed {
            let _ = map_fixed(dest, m.size, true)?;
            src.seek(SeekFrom::Start(m.file_offset))
                .map_err(|e| format!("seek {}: {e}", file.path.display()))?;
            let slice = unsafe { std::slice::from_raw_parts_mut(dest as *mut u8, m.size as usize) };
            src.read_exact(slice)
                .map_err(|e| format!("read {}: {e}", file.path.display()))?;
        }
        let already_final_prot = file_backed && !map_rw;

        if needs_rebase {
            let meta_len = usize::try_from(m.slide_info_size)
                .map_err(|_| "slide metadata size overflow".to_string())?;
            if m.slide_info_size > MAX_SLIDE_METADATA_BYTES
                || m.slide_info_offset
                    .checked_add(m.slide_info_size)
                    .filter(|end| *end <= file.size)
                    .is_none()
            {
                return Err("cache slide metadata exceeds file bounds or limit".into());
            }
            let mut metadata = vec![0u8; meta_len];
            src.seek(SeekFrom::Start(m.slide_info_offset))
                .map_err(|e| format!("seek slide_info {}: {e}", file.path.display()))?;
            src.read_exact(&mut metadata)
                .map_err(|e| format!("read slide_info {}: {e}", file.path.display()))?;
            let mapped = unsafe { std::slice::from_raw_parts_mut(dest as *mut u8, m.size as usize) };
            result.rebased_pointers += rebase_v5_in_place(mapped, &metadata, base, preferred_base)?;
        }

        if executable {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            let cave = tls_ctx.and_then(|(ranges, key_opt)| {
                let key = key_opt?;
                if m.size < 1024 * 1024 || m.address < preferred_base + TLS_CAVE_SIZE {
                    return None;
                }
                let cave_pref_start = m.address - TLS_CAVE_SIZE;
                if ranges.iter().any(|&(s, e)| s < m.address && cave_pref_start < e) {
                    return None;
                }
                let cave_dest = dest - TLS_CAVE_SIZE;
                if (dest + m.size).saturating_sub(cave_dest) >= 0x0800_0000 {
                    return None;
                }
                map_fixed(cave_dest, TLS_CAVE_SIZE, true).ok()?;
                Some((cave_dest, TLS_CAVE_SIZE, key))
            });
            let code_ranges = exec_code_ranges_in_mapping(dest, m.address, m.size, image_addrs);
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            let mut cave_off = 0u64;
            for (r_start, r_end) in code_ranges {
                let r_size = r_end.saturating_sub(r_start);
                if r_size < 4 {
                    continue;
                }
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                {
                    let sub_cave = cave.map(|(cb, cs, key)| (cb + cave_off, cs - cave_off, key));
                    let (bridged, pac, used) = patch_exec_mapping_with_cave(r_start, r_size, sub_cave);
                    cave_off += used;
                    result.bridged_instructions += bridged;
                    result.pac_stripped += pac;
                }
                #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                {
                    let (bridged, pac) = patch_exec_mapping(r_start, r_size);
                    result.bridged_instructions += bridged;
                    result.pac_stripped += pac;
                }
            }
            flush_instruction_cache(dest, dest + m.size);
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            if let Some((cave_dest, cave_size, _)) = cave {
                if cave_off > 0 {
                    flush_instruction_cache(cave_dest, cave_dest + cave_off);
                }
                unsafe { protect(cave_dest as *mut c_void, cave_size, true, false)? };
                result.regions.push((cave_dest, cave_dest + cave_size, false));
                result.segments.push(MappedSegment {
                    dest: cave_dest,
                    size: cave_size,
                    executable: true,
                    final_writable: false,
                    region_writable: false,
                    unmodified_src: None,
                });
            }
        }

        if !already_final_prot {
            unsafe { protect(dest as *mut c_void, m.size, executable, final_writable)? };
        }

        #[cfg(target_os = "macos")]
        result.segments.push(MappedSegment {
            dest,
            size: m.size,
            executable,
            final_writable,
            region_writable,
            unmodified_src: if already_final_prot {
                Some((file.path.to_string_lossy().into_owned(), m.file_offset))
            } else {
                None
            },
        });
        result.regions.push((dest, dest + m.size, region_writable));
        result.mapping_count += 1;
    }

    Ok(result)
}

/// Try to map a 16 KiB-aligned subcache mapping directly from the backing file
/// using `MAP_PRIVATE | MAP_FIXED`. Returns `false` if unaligned, out of file
/// bounds, or `mmap` fails so the caller can fall back to `map_fixed + read_exact`.
fn map_mapping_file_backed(
    dest: u64,
    size: u64,
    file: &File,
    file_offset: u64,
    file_size: u64,
    writable: bool,
) -> bool {
    if (dest & (PAGE_SIZE - 1)) != 0 || (file_offset & (PAGE_SIZE - 1)) != 0 {
        return false;
    }
    if file_offset
        .checked_add(size)
        .filter(|end| *end <= file_size)
        .is_none()
    {
        return false;
    }
    let Ok(offset) = libc::off_t::try_from(file_offset) else {
        return false;
    };
    let Ok(len) = usize::try_from(size) else {
        return false;
    };
    if len == 0 {
        return false;
    }
    let prot = if writable {
        libc::PROT_READ | libc::PROT_WRITE
    } else {
        libc::PROT_READ
    };
    let mapped = unsafe {
        libc::mmap(
            dest as *mut c_void,
            len,
            prot,
            libc::MAP_PRIVATE | libc::MAP_FIXED,
            file.as_raw_fd(),
            offset,
        )
    };
    mapped != libc::MAP_FAILED
}

/// Apply dyld shared cache version-5 slide rebases directly in place on a
/// `MAP_PRIVATE` mapped slice, matching `harmonios_format::cache::slide::walk`.
fn rebase_v5_in_place(
    mapped: &mut [u8],
    metadata: &[u8],
    base: u64,
    preferred_base: u64,
) -> Result<u64, String> {
    if metadata.len() < 24 || u32_le(metadata, 0) != 5 {
        return Err("invalid cache slide header".into());
    }
    let page_size = u32_le(metadata, 4) as usize;
    let pages = u32_le(metadata, 8) as usize;
    let value_add = u64_le(metadata, 16);
    if !matches!(page_size, 0x1000 | 0x4000)
        || pages > 1_000_000
        || pages > mapped.len().div_ceil(page_size)
        || 24 + pages * 2 > metadata.len()
    {
        return Err("invalid cache slide page table".into());
    }
    let mut rebased = 0u64;
    for index in 0..pages {
        let start_off = 24 + index * 2;
        let mut offset =
            u16::from_le_bytes([metadata[start_off], metadata[start_off + 1]]) as usize;
        if offset == 0xffff {
            continue;
        }
        let page_offset = index * page_size;
        let available = (mapped.len() - page_offset).min(page_size);
        let page = &mut mapped[page_offset..page_offset + available];
        loop {
            if offset & 7 != 0
                || offset
                    .checked_add(8)
                    .filter(|end| *end <= page.len())
                    .is_none()
            {
                return Err("cache rebase chain escapes data page".into());
            }
            let raw = u64_le(page, offset);
            let auth = raw >> 63 != 0;
            if !auth && (raw >> 42) & 0x3ff != 0 {
                return Err("reserved cache rebase bits are nonzero".into());
            }
            let target = value_add
                .checked_add(raw & ((1u64 << 34) - 1))
                .ok_or("cache target overflow")?;
            let target_offset = target
                .checked_sub(preferred_base)
                .ok_or("cache target below shared region")?;
            let high8 = if auth { 0 } else { ((raw >> 34) & 255) as u8 };
            let encoded = (base + target_offset) | ((high8 as u64) << 56);
            page[offset..offset + 8].copy_from_slice(&encoded.to_le_bytes());
            rebased += 1;

            let next = ((raw >> 52) & 0x7ff) as usize * 8;
            if next == 0 {
                break;
            }
            offset += next;
        }
    }
    Ok(rebased)
}

/// Compute the executable code byte ranges within a `__TEXT` mapping `[dest, dest + size)`
/// by excluding Mach-O headers and non-code read-only data sections (`__swift5_typeref`,
/// `__swift5_proto`, `__const`, `__cstring`, `__objc_methname`, `__unwind_info`, etc.)
/// while preserving all code sections (`S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS`)
/// and inter-image branch-island pools.
///
/// Without this exclusion, ARMv9.5 PAC/CPA encodings (`RETAASPPC`, `ADDPT`, `SUBPT`, `LDRAA`)
/// collide with arbitrary read-only data in `__TEXT` (e.g. `CoverSheetKit` `__swift5_typeref`
/// `0x550200ff` rewritten to `RET`).
fn exec_code_ranges_in_mapping(
    dest: u64,
    pref_start: u64,
    size: u64,
    image_addrs: &[u64],
) -> Vec<(u64, u64)> {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const LC_SEGMENT_64: u32 = 0x19;
    const S_ATTR_INSTRUCTIONS: u32 = 0x8000_0400; // S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS

    let pref_end = pref_start.saturating_add(size);
    let first = image_addrs.partition_point(|&a| a < pref_start);
    let last = image_addrs.partition_point(|&a| a < pref_end);
    if first >= last {
        return vec![(dest, dest + size)];
    }

    let mapped = unsafe { std::slice::from_raw_parts(dest as *const u8, size as usize) };
    let mut non_code: Vec<(u64, u64)> = Vec::new();

    for &img_pref in &image_addrs[first..last] {
        let off = (img_pref - pref_start) as usize;
        if off + 32 > mapped.len() || u32_le(mapped, off) != MH_MAGIC_64 {
            continue;
        }
        let ncmds = u32_le(mapped, off + 16) as usize;
        let sizeofcmds = u32_le(mapped, off + 20) as usize;
        let hdr_end = (off + 32).saturating_add(sizeofcmds).min(mapped.len());
        non_code.push((dest + off as u64, dest + hdr_end as u64));

        let mut pos = off + 32;
        for _ in 0..ncmds {
            if pos + 8 > hdr_end {
                break;
            }
            let cmd = u32_le(mapped, pos);
            let cmdsize = u32_le(mapped, pos + 4) as usize;
            if cmdsize < 8 || pos + cmdsize > hdr_end {
                break;
            }
            if cmd == LC_SEGMENT_64 && cmdsize >= 72 {
                let nsects = u32_le(mapped, pos + 64) as usize;
                let mut spos = pos + 72;
                for _ in 0..nsects {
                    if spos + 80 > pos + cmdsize {
                        break;
                    }
                    let sec_addr = u64_le(mapped, spos + 32);
                    let sec_size = u64_le(mapped, spos + 40);
                    let sec_flags = u32_le(mapped, spos + 64);
                    if sec_size > 0
                        && (sec_flags & S_ATTR_INSTRUCTIONS) == 0
                        && sec_addr >= pref_start
                        && sec_addr < pref_end
                    {
                        let s_start = dest + (sec_addr - pref_start);
                        let s_end = dest + (sec_addr.saturating_add(sec_size).min(pref_end) - pref_start);
                        if s_end > s_start {
                            non_code.push((s_start, s_end));
                        }
                    }
                    spos += 80;
                }
            }
            pos += cmdsize;
        }
    }

    if non_code.is_empty() {
        return vec![(dest, dest + size)];
    }
    non_code.sort_unstable_by_key(|&(s, _)| s);
    let mut code_ranges = Vec::new();
    let mut cursor = dest;
    let map_end = dest + size;
    for (ns, ne) in non_code {
        // Align excluded non-code start down / end up to 4-byte boundaries conservatively:
        // keep any 4-byte word that overlaps non-code data UNTOUCHED!
        let ex_start = ns & !3;
        let ex_end = (ne.saturating_add(3) & !3).min(map_end);
        if ex_start > cursor {
            code_ranges.push((cursor, ex_start));
        }
        if ex_end > cursor {
            cursor = ex_end;
        }
    }
    if cursor < map_end {
        code_ranges.push((cursor, map_end));
    }
    code_ranges
}

/// Scan an executable mapping for bridged instructions (`svc #0x80`, TLS `mrs`,
/// TPRO `mrs`/`msr`) and `arm64e` PAC instructions, writing back only modified
/// words so untouched `MAP_PRIVATE` pages remain clean file-backed page cache.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn patch_exec_mapping_with_cave(
    dest: u64,
    size: u64,
    cave: Option<(u64, u64, u32)>,
) -> (u64, u64, u64) {
    let mut bridged = 0u64;
    let mut pac = 0u64;
    let mut cave_off = 0u64;
    if (dest & 3) == 0 {
        let words =
            unsafe { std::slice::from_raw_parts_mut(dest as *mut u32, (size / 4) as usize) };
        for (idx, slot) in words.iter_mut().enumerate() {
            let word = *slot;
            if let Some((cave_base, cave_size, tsd_key)) = cave {
                // Fast zero-trap inline trampoline for `mrs xN, tpidrro_el0` (`0xd53bd060 | rt`):
                //   site:  b tramp
                //   tramp: mrs xN, tpidrro_el0
                //          ldr xN, [xN, #(tsd_key * 8)]
                //          b (site + 4)
                if (word & !31) == 0xd53b_d060 && (word & 31) != 31 && cave_off + 12 <= cave_size {
                    let rt = word & 31;
                    let site_va = dest + (idx as u64) * 4;
                    let tramp_va = cave_base + cave_off;
                    let delta_to = (tramp_va as i64) - (site_va as i64);
                    let delta_back = ((site_va + 4) as i64) - ((tramp_va + 8) as i64);
                    if (-0x0800_0000..0x0800_0000).contains(&delta_to)
                        && (-0x0800_0000..0x0800_0000).contains(&delta_back)
                    {
                        let b_to = 0x1400_0000u32 | (((delta_to >> 2) as u32) & 0x03ff_ffff);
                        let mrs_host = 0xd53b_d060u32 | rt;
                        let ldr_tsd =
                            0xf940_0000u32 | ((tsd_key & 0xfff) << 10) | (rt << 5) | rt;
                        let b_back = 0x1400_0000u32 | (((delta_back >> 2) as u32) & 0x03ff_ffff);
                        let tptr = tramp_va as *mut u32;
                        unsafe {
                            tptr.add(0).write(mrs_host);
                            tptr.add(1).write(ldr_tsd);
                            tptr.add(2).write(b_back);
                        }
                        *slot = b_to;
                        cave_off += 12;
                        bridged += 1;
                        continue;
                    }
                }
            }
            if let Some((replacement, _)) = bridge_instruction(word) {
                *slot = replacement;
                bridged += 1;
            } else if pacstrip::may_contain_pac(word) {
                if let (Some(replacement), Some(_)) = pacstrip::rewrite_word(word) {
                    *slot = replacement;
                    pac += 1;
                }
            }
        }
        return (bridged, pac, cave_off);
    }
    let (b, p) = patch_exec_mapping(dest, size);
    (b, p, 0)
}

#[allow(dead_code)]
fn patch_exec_mapping(dest: u64, size: u64) -> (u64, u64) {
    let mut bridged = 0u64;
    let mut pac = 0u64;
    if (dest & 3) == 0 {
        let words =
            unsafe { std::slice::from_raw_parts_mut(dest as *mut u32, (size / 4) as usize) };
        for slot in words.iter_mut() {
            let word = *slot;
            if let Some((replacement, _)) = bridge_instruction(word) {
                *slot = replacement;
                bridged += 1;
            } else if pacstrip::may_contain_pac(word) {
                if let (Some(replacement), Some(_)) = pacstrip::rewrite_word(word) {
                    *slot = replacement;
                    pac += 1;
                }
            }
        }
    } else {
        let bytes = unsafe { std::slice::from_raw_parts_mut(dest as *mut u8, size as usize) };
        for chunk in bytes.chunks_exact_mut(4) {
            let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if let Some((replacement, _)) = bridge_instruction(word) {
                chunk.copy_from_slice(&replacement.to_le_bytes());
                bridged += 1;
            } else if pacstrip::may_contain_pac(word) {
                if let (Some(replacement), Some(_)) = pacstrip::rewrite_word(word) {
                    chunk.copy_from_slice(&replacement.to_le_bytes());
                    pac += 1;
                }
            }
        }
    }
    (bridged, pac)
}

#[inline]
fn u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_ios_27_3_os_version() {
        let info = CacheInfo {
            architecture: "arm64e".into(),
            platform: 2,
            os_version: 1_770_240, // 0x1B0300
            preferred_base: 0x1_8000_0000,
            region_size: 0x1_9e31_8000,
            dyld_header_address: 0x1_8048_3000,
            dyld_entry_address: 0x1_8048_89f0,
            files: vec![],
        };
        assert_eq!(info.os_version_string(), "27.3.0");
    }

    #[test]
    fn rebase_v5_in_place_matches_slide_math() {
        let preferred_base = 0x1_8000_0000u64;
        let base = 0x3_0000_0000u64;
        let value_add = preferred_base + 0x1000;
        let page_size = 0x4000usize;
        let mut mapped = vec![0u8; page_size * 2];

        // Page 0: chain of 2 entries:
        //   offset 0x10: non-auth pointer with target_delta=0x200, high8=0xab, next=3 (24 bytes -> 0x28)
        //   offset 0x28: auth pointer with bit63=1, diversity/key bits set, target_delta=0x400, next=0
        let raw0: u64 = 0x200u64 | (0xabu64 << 34) | (3u64 << 52);
        let raw1: u64 = 0x400u64 | (0x1234u64 << 34) | (1u64 << 50) | (1u64 << 51) | (1u64 << 63);
        mapped[0x10..0x18].copy_from_slice(&raw0.to_le_bytes());
        mapped[0x28..0x30].copy_from_slice(&raw1.to_le_bytes());

        // Page 1: 0xffff (no rebases) — sentinel stays untouched.
        let sentinel = 0xdead_beef_cafe_babeu64;
        mapped[page_size..page_size + 8].copy_from_slice(&sentinel.to_le_bytes());

        let mut metadata = Vec::new();
        metadata.extend_from_slice(&5u32.to_le_bytes()); // version = 5
        metadata.extend_from_slice(&(page_size as u32).to_le_bytes()); // page_size
        metadata.extend_from_slice(&2u32.to_le_bytes()); // pages = 2
        metadata.extend_from_slice(&0u32.to_le_bytes()); // padding/unused
        metadata.extend_from_slice(&value_add.to_le_bytes()); // value_add
        metadata.extend_from_slice(&0x10u16.to_le_bytes()); // page 0 start
        metadata.extend_from_slice(&0xffffu16.to_le_bytes()); // page 1 empty

        let count = rebase_v5_in_place(&mut mapped, &metadata, base, preferred_base)
            .expect("v5 rebase should succeed");
        assert_eq!(count, 2);

        let got0 = u64_le(&mapped, 0x10);
        let got1 = u64_le(&mapped, 0x28);
        assert_eq!(got0, (base + 0x1200) | (0xabu64 << 56));
        assert_eq!(got1, base + 0x1400);
        assert_eq!(u64_le(&mapped, page_size), sentinel);
    }

    #[test]
    fn rebase_v5_in_place_rejects_reserved_bits() {
        let preferred_base = 0x1_8000_0000u64;
        let base = 0x3_0000_0000u64;
        let page_size = 0x4000usize;
        let mut mapped = vec![0u8; page_size];
        // Non-auth entry with reserved bit 42 set.
        let bad_raw: u64 = 0x100u64 | (1u64 << 42);
        mapped[0..8].copy_from_slice(&bad_raw.to_le_bytes());

        let mut metadata = Vec::new();
        metadata.extend_from_slice(&5u32.to_le_bytes());
        metadata.extend_from_slice(&(page_size as u32).to_le_bytes());
        metadata.extend_from_slice(&1u32.to_le_bytes());
        metadata.extend_from_slice(&0u32.to_le_bytes());
        metadata.extend_from_slice(&preferred_base.to_le_bytes());
        metadata.extend_from_slice(&0u16.to_le_bytes());

        assert!(rebase_v5_in_place(&mut mapped, &metadata, base, preferred_base).is_err());
    }

    #[test]
    fn patch_exec_mapping_bridges_and_strips_pac() {
        let mut code: [u32; 4] = [
            0xd503_201f, // nop (untouched)
            0xd400_1001, // svc #0x80 -> BRK_SVC
            0xd503_233f, // paciasp -> nop
            0xd65f_03c0, // ret (untouched)
        ];
        let (bridged, pac) = patch_exec_mapping(code.as_mut_ptr() as u64, (code.len() * 4) as u64);
        assert_eq!(bridged, 1);
        assert_eq!(pac, 1);
        assert_eq!(code[0], 0xd503_201f);
        assert_eq!(code[1], crate::host::BRK_SVC);
        assert_eq!(code[2], 0xd503_201f);
        assert_eq!(code[3], 0xd65f_03c0);
    }

    #[test]
    fn map_mapping_file_backed_maps_aligned_ro_and_rejects_unaligned() {
        let mut tmp_path = std::env::temp_dir();
        tmp_path.push(format!("hm_cache_fast_test_{}.bin", std::process::id()));
        let mut data = vec![0u8; PAGE_SIZE as usize];
        data[0..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        std::fs::write(&tmp_path, &data).expect("write temp file");

        let file = File::open(&tmp_path).expect("open temp file");
        let base = reserve(PAGE_SIZE).expect("reserve page");
        let _rollback = CacheRollback {
            base,
            size: PAGE_SIZE,
            armed: true,
        };

        // Unaligned file_offset must fall back.
        assert!(!map_mapping_file_backed(base, PAGE_SIZE, &file, 4, PAGE_SIZE, false));
        // Aligned file_offset maps cleanly PROT_READ.
        assert!(map_mapping_file_backed(base, PAGE_SIZE, &file, 0, PAGE_SIZE, false));
        let got = unsafe { std::ptr::read(base as *const u64) };
        assert_eq!(got, 0x1122_3344_5566_7788u64);

        let _ = std::fs::remove_file(&tmp_path);
    }
}
