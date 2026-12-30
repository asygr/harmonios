use super::cache::{
    load_shader_disk_cache_by_key, resolve_vulkan_cache_dir, save_shader_disk_cache_async_by_key,
    shader_cache_key_parts, ShaderArtifactKind,
};
use super::ffi::{copy_c_string, handle_ref, owned_handle, protect, release_handle};
use super::pipeline::write_fixed_c_str;
use super::types::{
    HmMetalFunctionConstantInfo, HmMetalFunctionConstantValue, HmMetalVertexAttrReflection,
};
use metal2vulkan::library::{FunctionConstantValue, FunctionConstantValues};
use metal2vulkan::metal::{DataType, FunctionOptions};
use metal2vulkan_runtime::{
    Device, Function, FunctionDescriptor as RuntimeFunctionDescriptor, Library,
};
use std::collections::HashMap;
use std::ffi::c_char;
use std::sync::{Mutex, OnceLock};

/// Apple's Metal 2.x `metallib` linker (used by Flutter Impeller) omits the
/// empty 4-byte `ENDT` extended-header terminator when `entries_end ==
/// public_metadata.offset`, whereas `metal2vulkan-air` unconditionally reads an
/// extended tag list at `entries_end`. Insert an empty `ENDT` sentinel and
/// shift the subsequent section offsets by +4 so `metal2vulkan` parses the
/// container without touching `external_refs/metal2vulkan`.
pub(crate) fn normalize_mtlb_extended_header(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 88 || &bytes[0..4] != b"MTLB" {
        return None;
    }
    let read_u64 = |off: usize| -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    };
    let file_size = read_u64(16);
    if file_size != bytes.len() as u64 {
        return None;
    }
    let fl_off = read_u64(24);
    let fl_sz = read_u64(32);
    let pm_off = read_u64(40);
    let pr_off = read_u64(56);
    let bc_off = read_u64(72);
    let entries_end = fl_off.checked_add(4)?.checked_add(fl_sz)?;
    if entries_end != pm_off || entries_end < 88 || entries_end + 4 > file_size {
        return None;
    }
    let split = usize::try_from(entries_end).ok()?;
    if &bytes[split..split + 4] == b"ENDT" {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() + 4);
    out.extend_from_slice(&bytes[..split]);
    out.extend_from_slice(b"ENDT");
    out.extend_from_slice(&bytes[split..]);
    let bump = |buf: &mut [u8], off: usize, val: u64| {
        buf[off..off + 8].copy_from_slice(&(val + 4).to_le_bytes());
    };
    bump(&mut out, 16, file_size);
    bump(&mut out, 40, pm_off);
    if pr_off >= entries_end {
        bump(&mut out, 56, pr_off);
    }
    if bc_off >= entries_end {
        bump(&mut out, 72, bc_off);
    }
    Some(out)
}

/// Legacy Metal 1.x/2.x `metallib` containers (e.g. precompiled game shaders)
/// may omit optional/defaulted function-table tags (`VERS`, `HASH`, `OFFT`, or
/// single-function `MDSZ`) that `metal2vulkan-air` strictly requires. Synthesize
/// any missing tags before `ENDT` and shift downstream section offsets.
pub(crate) fn normalize_mtlb_missing_function_tags(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 88 || &bytes[0..4] != b"MTLB" {
        return None;
    }
    let read_u64 = |off: usize| -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    };
    let file_size = read_u64(16);
    if file_size > bytes.len() as u64 {
        return None;
    }
    let fl_off = usize::try_from(read_u64(24)).ok()?;
    let fl_sz = usize::try_from(read_u64(32)).ok()?;
    let pm_off = read_u64(40);
    let pr_off = read_u64(56);
    let bc_off = read_u64(72);
    let bc_sz = read_u64(80);
    let entries_start = fl_off.checked_add(4)?;
    let entries_end = entries_start.checked_add(fl_sz)?;
    if entries_end > usize::try_from(file_size).ok()? {
        return None;
    }
    let fn_count = u32::from_le_bytes(bytes.get(fl_off..entries_start)?.try_into().ok()?) as usize;
    struct ParsedFnEntry {
        pos: usize,
        end: usize,
        endt_pos: usize,
        has_offt: bool,
        has_mdsz: bool,
        has_vers: bool,
        has_hash: bool,
        bitcode_at: u64,
        mdsz: u64,
        hash: [u8; 32],
    }
    let mut entries = Vec::with_capacity(fn_count);
    let mut distinct_bc_offs: Vec<u64> = Vec::with_capacity(fn_count);
    let mut pos = entries_start;
    let mut any_missing = false;

    for _ in 0..fn_count {
        let ent_sz = u32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize;
        let end = pos.checked_add(ent_sz)?;
        if ent_sz < 8 || end > entries_end {
            return None;
        }
        let mut p = pos + 4;
        let mut endt_pos = None;
        let mut has_offt = false;
        let mut has_mdsz = false;
        let mut has_vers = false;
        let mut has_hash = false;
        let mut bitcode_at: u64 = 0;
        let mut mdsz: u64 = 0;
        let mut hash = [0u8; 32];
        while p + 4 <= end {
            let tag = &bytes[p..p + 4];
            if tag == b"ENDT" {
                endt_pos = Some(p);
                break;
            }
            p += 4;
            if p + 2 > end {
                return None;
            }
            let tsz = u16::from_le_bytes(bytes[p..p + 2].try_into().unwrap()) as usize;
            p += 2;
            if p + tsz > end {
                return None;
            }
            if tag == b"OFFT" && tsz == 24 {
                has_offt = true;
                bitcode_at = u64::from_le_bytes(bytes[p + 16..p + 24].try_into().unwrap());
            } else if tag == b"MDSZ" && tsz == 8 {
                has_mdsz = true;
                mdsz = u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap());
            } else if tag == b"VERS" && tsz == 8 {
                has_vers = true;
            } else if tag == b"HASH" && tsz == 32 {
                has_hash = true;
                hash.copy_from_slice(&bytes[p..p + 32]);
            }
            p += tsz;
        }
        let endt_pos = endt_pos?;
        if !has_offt || !has_mdsz || !has_vers || !has_hash {
            any_missing = true;
        }
        if has_offt {
            distinct_bc_offs.push(bitcode_at);
        }
        entries.push(ParsedFnEntry {
            pos,
            end,
            endt_pos,
            has_offt,
            has_mdsz,
            has_vers,
            has_hash,
            bitcode_at,
            mdsz,
            hash,
        });
        pos = end;
    }

    if !any_missing {
        return None;
    }

    distinct_bc_offs.sort_unstable();
    distinct_bc_offs.dedup();

    let mut new_entries = Vec::with_capacity(fl_sz + fn_count * 72);
    let mut total_added: u64 = 0;
    let mut running_bc_off: u64 = 0;

    for e in &entries {
        let mut extra = Vec::new();
        if !e.has_offt || !e.has_mdsz || !e.has_vers || !e.has_hash {
            let eff_bc_at = if e.has_offt { e.bitcode_at } else { running_bc_off };
            let eff_mdsz = if e.has_mdsz {
                e.mdsz
            } else {
                // Infer bitcode slice length from next distinct OFFT boundary,
                // LLVM bitcode wrapper header, or full remaining bitcode section,
                // verifying against HASH when present.
                let next_off = distinct_bc_offs
                    .iter()
                    .copied()
                    .find(|&o| o > eff_bc_at)
                    .unwrap_or(bc_sz);
                let mut candidates = [0u64; 3];
                let mut ncand = 0usize;
                if next_off > eff_bc_at {
                    candidates[ncand] = next_off - eff_bc_at;
                    ncand += 1;
                }
                if let Some(s) = bc_off.checked_add(eff_bc_at).and_then(|v| usize::try_from(v).ok()) {
                    if let Some(hdr) = bytes.get(s..s + 20) {
                        if &hdr[0..4] == b"\xde\xc0\x17\x0b" {
                            let w_off = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as u64;
                            let w_sz = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as u64;
                            let total = w_off.saturating_add(w_sz);
                            if total >= 20 && eff_bc_at.saturating_add(total) <= bc_sz {
                                candidates[ncand] = total;
                                ncand += 1;
                            }
                        }
                    }
                }
                if bc_sz > eff_bc_at {
                    candidates[ncand] = bc_sz - eff_bc_at;
                    ncand += 1;
                }
                let mut chosen = if ncand > 0 { candidates[0] } else { return None };
                if e.has_hash {
                    for &cand in &candidates[..ncand] {
                        if let (Some(s), Some(len)) = (
                            bc_off.checked_add(eff_bc_at).and_then(|v| usize::try_from(v).ok()),
                            usize::try_from(cand).ok(),
                        ) {
                            if let Some(slice) = bytes.get(s..s.saturating_add(len)) {
                                if crate::air_v1_to_v2::sha256(slice) == e.hash {
                                    chosen = cand;
                                    break;
                                }
                            }
                        }
                    }
                }
                chosen
            };
            running_bc_off = eff_bc_at.saturating_add(eff_mdsz);
            if !e.has_offt {
                extra.extend_from_slice(b"OFFT");
                extra.extend_from_slice(&24u16.to_le_bytes());
                extra.extend_from_slice(&0u64.to_le_bytes());
                extra.extend_from_slice(&0u64.to_le_bytes());
                extra.extend_from_slice(&eff_bc_at.to_le_bytes());
            }
            if !e.has_mdsz {
                extra.extend_from_slice(b"MDSZ");
                extra.extend_from_slice(&8u16.to_le_bytes());
                extra.extend_from_slice(&eff_mdsz.to_le_bytes());
            }
            if !e.has_vers {
                extra.extend_from_slice(b"VERS");
                extra.extend_from_slice(&8u16.to_le_bytes());
                extra.extend_from_slice(&2u16.to_le_bytes());
                extra.extend_from_slice(&0u16.to_le_bytes());
                extra.extend_from_slice(&2u16.to_le_bytes());
                extra.extend_from_slice(&0u16.to_le_bytes());
            }
            if !e.has_hash {
                let slice_start = usize::try_from(bc_off.checked_add(eff_bc_at)?).ok()?;
                let slice_end = slice_start.checked_add(usize::try_from(eff_mdsz).ok()?)?;
                let bc_slice = bytes.get(slice_start..slice_end)?;
                let digest = crate::air_v1_to_v2::sha256(bc_slice);
                extra.extend_from_slice(b"HASH");
                extra.extend_from_slice(&32u16.to_le_bytes());
                extra.extend_from_slice(&digest);
            }
        }
        let ent_sz = e.end - e.pos;
        let new_ent_sz = u32::try_from(ent_sz.checked_add(extra.len())?).ok()?;
        new_entries.extend_from_slice(&new_ent_sz.to_le_bytes());
        new_entries.extend_from_slice(&bytes[e.pos + 4..e.endt_pos]);
        new_entries.extend_from_slice(&extra);
        new_entries.extend_from_slice(&bytes[e.endt_pos..e.end]);
        total_added += extra.len() as u64;
    }

    if total_added == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() + total_added as usize);
    out.extend_from_slice(&bytes[..entries_start]);
    out.extend_from_slice(&new_entries);
    out.extend_from_slice(&bytes[entries_end..]);
    let bump = |buf: &mut [u8], off: usize, val: u64| {
        buf[off..off + 8].copy_from_slice(&(val + total_added).to_le_bytes());
    };
    bump(&mut out, 16, file_size);
    bump(&mut out, 32, fl_sz as u64);
    let entries_end_u64 = entries_end as u64;
    if pm_off >= entries_end_u64 {
        bump(&mut out, 40, pm_off);
    }
    if pr_off >= entries_end_u64 {
        bump(&mut out, 56, pr_off);
    }
    if bc_off >= entries_end_u64 {
        bump(&mut out, 72, bc_off);
    }
    Some(out)
}

/// Create a real Metal library from metallib bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_library_with_data(
    device: u64,
    data: *const u8,
    data_len: usize,
) -> u64 {
    crate::vgpu_dispatch!(device_new_library_with_data(device, data, data_len));
    protect(0, || {
        if data.is_null() || data_len == 0 {
            return Err("library data is empty".into());
        }
        let raw_bytes = unsafe { std::slice::from_raw_parts(data, data_len) };
        let bytes = if raw_bytes.starts_with(b"MTLB") {
            raw_bytes
        } else if let Some(pos) = raw_bytes.windows(4).position(|w| w == b"MTLB") {
            &raw_bytes[pos..]
        } else {
            let hdr: Vec<u8> = raw_bytes.iter().take(16).copied().collect();
            return Err(format!("library data missing MTLB magic (len={data_len} hdr={hdr:02x?})"));
        };
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        // Normalize Metal 1.x/2.x MTLB containers (such as Flutter Impeller's
        // prebuilt shaders): insert missing empty ENDT sentinel if needed,
        // synthesize any omitted function-table tags (VERS/HASH/OFFT/MDSZ), and
        // upgrade any LLVM Bitcode v1 shader modules to Bitcode v2 (STRTAB_BLOCK)
        // so metal2vulkan compiles them cleanly.
        let mut owned_bytes: Option<Vec<u8>> = normalize_mtlb_extended_header(bytes);
        if let Some(patched) =
            normalize_mtlb_missing_function_tags(owned_bytes.as_deref().unwrap_or(bytes))
        {
            owned_bytes = Some(patched);
        }
        let candidate = owned_bytes.as_deref().unwrap_or(bytes);
        if let Some(upgraded) = crate::air_v1_to_v2::upgrade_mtlb_bitcode_v1_to_v2(candidate) {
            owned_bytes = Some(upgraded);
        }
        let final_bytes = owned_bytes.as_deref().unwrap_or(bytes);
        let library = dev.new_library_with_data(final_bytes).map_err(|e| {
            let sample_end = final_bytes.len().min(184);
            let sample = if final_bytes.len() > 88 {
                &final_bytes[88..sample_end]
            } else {
                final_bytes
            };
            format!("{e} (fl88={sample:02x?})")
        })?;
        Ok(owned_handle(library))
    })
}

/// Compile Metal Shading Language (MSL) source code in-process to LLVM AIR v2
/// and create a real `metal2vulkan_runtime::Library` (with source-hash AIR caching).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_library_with_source(
    device: u64,
    source: *const u8,
    source_len: usize,
) -> u64 {
    crate::vgpu_dispatch!(device_new_library_with_source(device, source, source_len));
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    const AIR_CACHE_MAX_ENTRIES: usize = 512;
    type AirCacheMap = HashMap<u128, (String, Vec<u8>, u64)>;
    static AIR_CACHE: OnceLock<Mutex<AirCacheMap>> = OnceLock::new();
    static AIR_CACHE_CLOCK: AtomicU64 = AtomicU64::new(1);

    protect(0, || {
        if source.is_null() || source_len == 0 {
            return Err("MSL source is empty".into());
        }
        let bytes = unsafe { std::slice::from_raw_parts(source, source_len) };
        let src = std::str::from_utf8(bytes)
            .map_err(|e| format!("MSL source is not valid UTF-8: {e}"))?;
        let dev = unsafe { handle_ref::<Device>(device, "device")? };

        // Compute the 128-bit MSL source hash ONCE and reuse it for in-memory
        // lookup, disk-cache read, and disk-cache write.
        let (hi, lo) = shader_cache_key_parts(ShaderArtifactKind::MslAir, bytes, 0);
        let cache_key = (u128::from(hi) << 64) | u128::from(lo);

        let cache = AIR_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let cached_air = cache.lock().ok().and_then(|mut map| {
            let entry = map.get_mut(&cache_key)?;
            if entry.0 == src {
                entry.2 = AIR_CACHE_CLOCK.fetch_add(1, Ordering::Relaxed);
                Some(entry.1.clone())
            } else {
                None
            }
        });

        let air = match cached_air {
            Some(air) => air,
            None => {
                let key_hex = format!("{hi:016x}{lo:016x}");
                // Tier 2: Persistent on-disk MSL -> AIR cache keyed by precomputed source hash.
                let cache_dir = resolve_vulkan_cache_dir();
                let disk_hit = cache_dir.as_deref().and_then(|dir| {
                    load_shader_disk_cache_by_key(dir, ShaderArtifactKind::MslAir, &key_hex, bytes.len())
                });
                let compiled_air = match disk_hit {
                    Some(hit) => hit,
                    None => {
                        let fresh = crate::msl_compiler::compile_msl_to_air(src)?;
                        if let Some(dir) = cache_dir.as_deref() {
                            save_shader_disk_cache_async_by_key(
                                dir,
                                ShaderArtifactKind::MslAir,
                                &key_hex,
                                bytes.len(),
                                &fresh,
                            );
                        }
                        fresh
                    }
                };
                if let Ok(mut map) = cache.lock() {
                    if map.len() >= AIR_CACHE_MAX_ENTRIES {
                        let mut ages: Vec<(u128, u64)> =
                            map.iter().map(|(&k, (_, _, ts))| (k, *ts)).collect();
                        ages.sort_unstable_by_key(|&(_, ts)| ts);
                        let evict_count = map.len() / 2;
                        for (old_key, _) in ages.into_iter().take(evict_count) {
                            map.remove(&old_key);
                        }
                    }
                    let ts = AIR_CACHE_CLOCK.fetch_add(1, Ordering::Relaxed);
                    map.insert(cache_key, (src.to_owned(), compiled_air.clone(), ts));
                }
                compiled_air
            }
        };

        let compiled =
            metal2vulkan::library::Library::from_air(&air).map_err(|e| e.to_string())?;
        let library = dev.new_library_with_compile_library(compiled);
        Ok(owned_handle(library))
    })
}

/// Diagnostic importer for already-specialized AIR. Unlike Metal's
/// `newLibraryWithData:`, this uses the translator's explicit raw-AIR API.
///
/// # Safety
/// `device` must be live; `data` must address `data_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_probe_function_with_air(
    device: u64,
    data: *const u8,
    data_len: usize,
) -> u64 {
    protect(0, || {
        if data.is_null() || data_len == 0 {
            return Err("probe AIR is empty".into());
        }
        let bytes = unsafe { std::slice::from_raw_parts(data, data_len) };
        let compiled =
            metal2vulkan::library::Library::from_air(bytes).map_err(|e| e.to_string())?;
        let library = unsafe { handle_ref::<Device>(device, "device")? }
            .new_library_with_compile_library(compiled);
        let names = library.function_names();
        if names.len() != 1 {
            return Err(format!(
                "specialized AIR must contain one entry, got {}",
                names.len()
            ));
        }
        let function = library
            .new_function_with_name(&names[0])
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(function))
    })
}

const MTL_FUNCTION_CACHE_CAPACITY: usize = 4096;

pub(super) struct MtlFunctionCache<T = Function> {
    by_lib: HashMap<u64, HashMap<String, T>>,
    total_entries: usize,
    max_entries: usize,
}

impl<T: Clone> MtlFunctionCache<T> {
    pub(super) fn new(max_entries: usize) -> Self {
        Self {
            by_lib: HashMap::new(),
            total_entries: 0,
            max_entries: max_entries.max(1),
        }
    }

    pub(super) fn get(&self, library: u64, name: &str) -> Option<T> {
        self.by_lib.get(&library)?.get(name).cloned()
    }

    pub(super) fn insert(&mut self, library: u64, name: String, value: T) {
        let already_present = self
            .by_lib
            .get(&library)
            .is_some_and(|funcs| funcs.contains_key(&name));
        if !already_present && self.total_entries >= self.max_entries {
            self.by_lib.clear();
            self.total_entries = 0;
        }
        let prev = self.by_lib.entry(library).or_default().insert(name, value);
        if prev.is_none() {
            self.total_entries += 1;
        }
    }

    pub(super) fn remove_library(&mut self, library: u64) {
        if let Some(removed) = self.by_lib.remove(&library) {
            self.total_entries = self.total_entries.saturating_sub(removed.len());
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.total_entries
    }
}

fn mtl_function_cache() -> &'static Mutex<MtlFunctionCache<Function>> {
    static CACHE: OnceLock<Mutex<MtlFunctionCache<Function>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(MtlFunctionCache::new(MTL_FUNCTION_CACHE_CAPACITY)))
}

/// Create a function from a real Metal library entry point.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_library_new_function(
    library: u64,
    name: *const c_char,
) -> u64 {
    crate::vgpu_dispatch!(library_new_function(library, name));
    protect(0, || {
        if name.is_null() {
            return Err("null function name".into());
        }
        let name = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .map_err(|e| e.to_string())?;
        if let Ok(cache) = mtl_function_cache().lock() {
            if let Some(cached) = cache.get(library, name) {
                return Ok(owned_handle(cached));
            }
        }
        let function = unsafe { handle_ref::<Library>(library, "library")? }
            .new_function_with_name(name)
            .map_err(|e| e.to_string())?;
        if let Ok(mut cache) = mtl_function_cache().lock() {
            cache.insert(library, name.to_string(), function.clone());
        }
        Ok(owned_handle(function))
    })
}

/// Create a function from a real `MTLFunctionDescriptor`, including all
/// supplied function-constant bytes and their indexed/named identity.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_library_new_function_descriptor(
    library: u64,
    name: *const c_char,
    options: u64,
    has_constant_values: u64,
    constants: *const HmMetalFunctionConstantValue,
    constant_count: u64,
) -> u64 {
    crate::vgpu_dispatch!(library_new_function_descriptor(library, name, options, has_constant_values, constants, constant_count));
    protect(0, || {
        if name.is_null() || (constant_count != 0 && constants.is_null()) {
            return Err("null function descriptor argument".into());
        }
        let name = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .map_err(|e| e.to_string())?;
        let mut descriptor = RuntimeFunctionDescriptor::new(name);
        descriptor.options =
            FunctionOptions::try_from(u32::try_from(options).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if has_constant_values != 0 {
            let count = usize::try_from(constant_count).map_err(|e| e.to_string())?;
            let borrowed = if count == 0 {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(constants, count) }
            };
            let mut values = FunctionConstantValues::defaults();
            for constant in borrowed {
                if constant.bytes.is_null() {
                    return Err("null function constant bytes".into());
                }
                let byte_count = usize::try_from(constant.byte_count).map_err(|e| e.to_string())?;
                let ty = DataType::try_from(
                    u32::try_from(constant.data_type).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
                let bytes = unsafe { std::slice::from_raw_parts(constant.bytes, byte_count) };
                let value = FunctionConstantValue::new(ty, bytes.to_vec());
                if constant.use_index != 0 {
                    let index = u32::try_from(constant.index).map_err(|e| e.to_string())?;
                    values = values.with_index(index, value);
                } else {
                    if constant.name.is_null() {
                        return Err("named function constant has a null name".into());
                    }
                    let name = unsafe { std::ffi::CStr::from_ptr(constant.name) }
                        .to_str()
                        .map_err(|e| e.to_string())?;
                    values = values.with_name(name, value);
                }
            }
            descriptor.constant_values = Some(values);
        }
        let function = unsafe { handle_ref::<Library>(library, "library")? }
            .new_function_with_descriptor(&descriptor)
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(function))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_type(function: u64) -> u64 {
    crate::vgpu_dispatch!(function_type(function));
    protect(0, || {
        let kind = unsafe { handle_ref::<Function>(function, "function")? }
            .function_type()
            .map_err(|e| e.to_string())?;
        Ok(kind.as_raw() as u64)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_name(
    function: u64,
    output: *mut c_char,
    output_len: usize,
) -> i32 {
    crate::vgpu_dispatch!(function_name(function, output, output_len));
    protect(1, || {
        let name = unsafe { handle_ref::<Function>(function, "function")? }.name();
        unsafe { copy_c_string(name, output, output_len)? };
        Ok(0)
    })
}

/// Return the number of constants declared by a real Metal function.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_constant_count(function: u64) -> u64 {
    protect(0, || {
        let constants = unsafe { handle_ref::<Function>(function, "function")? }
            .function_constants_dictionary()
            .map_err(|e| e.to_string())?;
        u64::try_from(constants.len()).map_err(|e| e.to_string())
    })
}

/// Read one declared constant's index, type and name for default-value setup.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_constant_info(
    function: u64,
    ordinal: u64,
    info: *mut HmMetalFunctionConstantInfo,
    name: *mut c_char,
    name_len: usize,
) -> i32 {
    protect(1, || {
        if info.is_null() {
            return Err("null function constant info".into());
        }
        let constants = unsafe { handle_ref::<Function>(function, "function")? }
            .function_constants_dictionary()
            .map_err(|e| e.to_string())?;
        let ordinal = usize::try_from(ordinal).map_err(|e| e.to_string())?;
        let constant = constants
            .values()
            .nth(ordinal)
            .ok_or_else(|| "function constant ordinal is out of range".to_string())?;
        unsafe {
            *info = HmMetalFunctionConstantInfo {
                index: u64::from(constant.index()),
                data_type: u64::from(constant.data_type().as_raw()),
            };
        }
        unsafe { copy_c_string(constant.name(), name, name_len)? };
        Ok(0)
    })
}

/// Reflect a vertex function's `MTLVertexAttribute` array.
/// Returns the total attribute count (writing up to `capacity` entries if `out` is non-null).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_vertex_attributes(
    function: u64,
    out: *mut HmMetalVertexAttrReflection,
    capacity: usize,
) -> usize {
    crate::vgpu_dispatch!(function_vertex_attributes(function, out, capacity));
    protect(0, || {
        let func = unsafe { handle_ref::<Function>(function, "function")? };
        let Some(attrs) = func.vertex_attributes().map_err(|e| e.to_string())? else {
            return Ok(0);
        };
        if !out.is_null() && capacity > 0 {
            let n = attrs.len().min(capacity);
            let slice = unsafe { std::slice::from_raw_parts_mut(out, n) };
            for (dst, attr) in slice.iter_mut().zip(attrs.iter()) {
                *dst = HmMetalVertexAttrReflection::default();
                write_fixed_c_str(&mut dst.name, attr.name());
                dst.attribute_index = u64::from(attr.attribute_index());
                dst.attribute_type = u64::from(attr.attribute_type().as_raw());
                dst.active = u8::from(attr.is_active());
                dst.patch_data = u8::from(attr.is_patch_data());
                dst.patch_control_point_data = u8::from(attr.is_patch_control_point_data());
            }
        }
        Ok(attrs.len())
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_library_clone(library: u64) -> u64 {
    crate::vgpu_dispatch!(library_clone(library));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Library>(library, "library")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_library_release(library: u64) {
    crate::vgpu_dispatch!(library_release(library));
    protect((), || {
        if let Ok(mut cache) = mtl_function_cache().lock() {
            cache.remove_library(library);
        }
        unsafe { release_handle::<Library>(library) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_clone(function: u64) -> u64 {
    crate::vgpu_dispatch!(function_clone(function));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Function>(function, "function")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_release(function: u64) {
    crate::vgpu_dispatch!(function_release(function));
    protect((), || {
        unsafe { release_handle::<Function>(function) };
        Ok(())
    });
}
