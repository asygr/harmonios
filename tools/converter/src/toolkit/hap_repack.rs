//! Zero-`hvigorw` HAP/HSP template repacker, `.abc` / `resources.index` /
//! `libhm_load_probe` patcher, IPA/`.app` inspector, `.p7b` profile analyzer,
//! and `hap-sign-tool` signing bridge.

use super::{macho, Result};
use crate::sha256::sha256_hex;
use crate::unpacker::{extract_bundle_to_dir, unpack_ipa};
use harmonios_format::macho as rt_macho;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::write::FileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

// ============================================================================
// 1. Fixed-Length Guest Identity + Binary Patchers (ABC, load_probe, resources.index)
// ============================================================================

/// Produce a deterministic OpenHarmony feature module name of EXACT byte length
/// `target_len` (default 27, matching `guest_packing_list_1bc4f62d`) so Panda
/// `.abc` bytecode and `libhm_load_probe` `.so` strings can be patched in-place
/// without shifting a single byte offset.
///
/// The name is derived solely from `bundle_id` (ignoring `app_name` and binary
/// `sha256`) so reinstalling or upgrading the same iOS bundle ID always maps to
/// the exact same OpenHarmony module name and overwrites in place.
pub fn make_fixed_module_name(
    _app_name: &str,
    bundle_id: &str,
    _sha256: &str,
    target_len: usize,
) -> Result<String> {
    if !(16..=31).contains(&target_len) {
        return Err(format!(
            "target module name length must be 16..=31, got {target_len}"
        ));
    }
    let normalized_bid = bundle_id.trim();
    let hash_hex = format!("{:x}", Sha256::digest(normalized_bid.as_bytes()));
    let suffix = &hash_hex[..8];
    let prefix = "guest_";
    // format: guest_<slug>_<8hex>
    let slug_len = target_len - prefix.len() - 1 - suffix.len();
    let slug_source = normalized_bid
        .rsplit('.')
        .find(|seg| !seg.trim().is_empty())
        .unwrap_or(normalized_bid);
    let mut slug = String::new();
    let mut last_us = false;
    for ch in slug_source.to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            last_us = false;
        } else if !last_us && !slug.is_empty() {
            slug.push('_');
            last_us = true;
        }
        if slug.len() >= slug_len {
            break;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("app");
    }
    // Pad or trim to exact `slug_len` using extra deterministic hex chars so names never collide.
    if slug.len() > slug_len {
        slug.truncate(slug_len);
    } else if slug.len() < slug_len {
        let extra_hex = &hash_hex[8..];
        let need = slug_len - slug.len();
        if !slug.ends_with('_') && need > 1 {
            slug.push('_');
            let rem = slug_len - slug.len();
            slug.push_str(&extra_hex[..rem.min(extra_hex.len())]);
        } else {
            slug.push_str(&extra_hex[..need.min(extra_hex.len())]);
        }
        while slug.len() < slug_len {
            slug.push('0');
        }
    }
    let name = format!("{prefix}{slug}_{suffix}");
    assert_eq!(name.len(), target_len);
    Ok(name)
}

pub fn make_ability_name(bundle_id: &str) -> String {
    let hash_hex = format!("{:x}", Sha256::digest(bundle_id.as_bytes()));
    format!("Guest_{}Ability", &hash_hex[..8])
}

/// Standard Adler-32 over `data` (used by Panda `.abc` header at bytes 8..12).
pub fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

fn replace_exact_bytes(buf: &mut [u8], old: &[u8], new: &[u8]) -> Result<usize> {
    if old.len() != new.len() || old.is_empty() {
        return Err(format!(
            "in-place binary patch requires equal non-empty lengths ({} vs {})",
            old.len(),
            new.len()
        ));
    }
    let mut count = 0usize;
    let mut i = 0usize;
    while i + old.len() <= buf.len() {
        if &buf[i..i + old.len()] == old {
            buf[i..i + old.len()].copy_from_slice(new);
            count += 1;
            i += old.len();
        } else {
            i += 1;
        }
    }
    Ok(count)
}

/// Patch a precompiled Panda `ets/modules.abc` in-place for a new same-length
/// guest module name (and optional same-length bundle name) and recompute the
/// Adler-32 checksum in bytes 8..12.
pub fn patch_abc_bytes(
    abc: &[u8],
    old_module: &str,
    new_module: &str,
    old_bundle: Option<&str>,
    new_bundle: Option<&str>,
) -> Result<Vec<u8>> {
    if abc.len() < 16 || &abc[0..8] != b"PANDA\x00\x00\x00" {
        return Err("invalid Panda .abc magic header".into());
    }
    let mut out = abc.to_vec();
    let replaced = replace_exact_bytes(&mut out, old_module.as_bytes(), new_module.as_bytes())?;
    if replaced == 0 {
        return Err(format!(
            "template module name '{old_module}' not found in ets/modules.abc"
        ));
    }
    if let (Some(ob), Some(nb)) = (old_bundle, new_bundle) {
        if ob != nb {
            replace_exact_bytes(&mut out, ob.as_bytes(), nb.as_bytes())?;
        }
    }
    let csum = adler32(&out[12..]);
    out[8..12].copy_from_slice(&csum.to_le_bytes());
    Ok(out)
}

/// Patch a precompiled `libhm_load_probe_<template>.so` in-place so its
/// `DT_SONAME` and embedded `HM_TARGET_LIBRARY_NAME` point to `new_module`.
pub fn patch_load_probe_so(
    so_bytes: &[u8],
    old_module: &str,
    new_module: &str,
    old_bundle: Option<&str>,
    new_bundle: Option<&str>,
) -> Result<Vec<u8>> {
    if so_bytes.len() < 64 || &so_bytes[0..4] != b"\x7fELF" {
        return Err("invalid load_probe ELF header".into());
    }
    let mut out = so_bytes.to_vec();
    let replaced = replace_exact_bytes(&mut out, old_module.as_bytes(), new_module.as_bytes())?;
    if replaced < 2 {
        return Err(format!(
            "expected at least 2 occurrences of '{old_module}' in load_probe .so, found {replaced}"
        ));
    }
    if let (Some(ob), Some(nb)) = (old_bundle, new_bundle) {
        if ob != nb {
            replace_exact_bytes(&mut out, ob.as_bytes(), nb.as_bytes())?;
        }
    }
    Ok(out)
}

/// Rewrite an OpenHarmony `RestoolV2` `resources.index` binary table in pure Rust:
/// updates `GuestAbility_label` (0x1b000005), `GuestAbility_desc` (0x1b000004),
/// and `<old_module>/resources/...` asset paths to arbitrary UTF-8 lengths without `restool`.
pub fn rewrite_resources_index(
    res_bytes: &[u8],
    old_module: &str,
    new_module: &str,
    app_label: &str,
) -> Result<Vec<u8>> {
    if res_bytes.len() < 152 || !res_bytes.starts_with(b"RestoolV2") {
        return Err("unsupported resources.index format (expected RestoolV2)".into());
    }
    let data_off = u32::from_le_bytes(res_bytes[136..140].try_into().unwrap()) as usize;
    if data_off + 12 > res_bytes.len() || &res_bytes[data_off..data_off + 4] != b"DATA" {
        return Err("missing DATA block in resources.index".into());
    }
    let data_block_size = u32::from_le_bytes(res_bytes[data_off + 4..data_off + 8].try_into().unwrap()) as usize;
    let entry_count = u32::from_le_bytes(res_bytes[data_off + 8..data_off + 12].try_into().unwrap()) as usize;
    let pool_start = data_off + data_block_size;
    if data_off + 12 + entry_count * 20 > pool_start || pool_start > res_bytes.len() {
        return Err("invalid RestoolV2 DATA table bounds".into());
    }

    let mut out = res_bytes[..pool_start].to_vec();
    let old_prefix = format!("{old_module}/");
    let new_prefix = format!("{new_module}/");

    // Preserve original string pool order (entries point from tail back to pool_start)
    let mut entries = Vec::with_capacity(entry_count);
    for i in 0..entry_count {
        let pos = data_off + 12 + i * 20;
        let rid = u32::from_le_bytes(res_bytes[pos..pos + 4].try_into().unwrap());
        let old_str_off = u32::from_le_bytes(res_bytes[pos + 16..pos + 20].try_into().unwrap()) as usize;
        if old_str_off + 2 > res_bytes.len() {
            return Err("resources.index string offset out of bounds".into());
        }
        let slen = u16::from_le_bytes(res_bytes[old_str_off..old_str_off + 2].try_into().unwrap()) as usize;
        if old_str_off + 2 + slen > res_bytes.len() {
            return Err("resources.index string truncated".into());
        }
        let s = String::from_utf8_lossy(&res_bytes[old_str_off + 2..old_str_off + 2 + slen]).into_owned();
        entries.push((i, pos, rid, old_str_off, s));
    }

    // Rebuild pool ordered by original offset
    entries.sort_by_key(|e| e.3);
    for (_, pos, rid, _, mut val) in entries {
        // Match GuestAbility_label (*000005) and GuestAbility_desc (*000004)
        // regardless of the module's RestoolV2 package-ID high byte (e.g. 0x13, 0x1b).
        let low_id = rid & 0x00ff_ffff;
        if low_id == 0x0000_0005 || low_id == 0x0000_0004 {
            val = app_label.to_string();
        } else if val.starts_with(&old_prefix) {
            val = format!("{new_prefix}{}", &val[old_prefix.len()..]);
        }
        let new_off = out.len() as u32;
        let bytes = val.as_bytes();
        let len_u16 = u16::try_from(bytes.len()).map_err(|_| "resource string exceeds 64 KiB")?;
        out.extend_from_slice(&len_u16.to_le_bytes());
        out.extend_from_slice(bytes);
        out[pos + 16..pos + 20].copy_from_slice(&new_off.to_le_bytes());
    }

    let final_len = out.len() as u32;
    out[128..132].copy_from_slice(&final_len.to_le_bytes());
    Ok(out)
}

/// Rewrite exact `"果易通"` / `"Harmonios"` app & ability label entries in a
/// `RestoolV2` `resources.index` binary table to `new_label` (e.g. primary VM name).
pub fn rewrite_harmonios_app_label(res_bytes: &[u8], new_label: &str) -> Result<Vec<u8>> {
    if res_bytes.len() < 152 || !res_bytes.starts_with(b"RestoolV2") {
        return Err("unsupported resources.index format (expected RestoolV2)".into());
    }
    let data_off = u32::from_le_bytes(res_bytes[136..140].try_into().unwrap()) as usize;
    if data_off + 12 > res_bytes.len() || &res_bytes[data_off..data_off + 4] != b"DATA" {
        return Err("missing DATA block in resources.index".into());
    }
    let data_block_size =
        u32::from_le_bytes(res_bytes[data_off + 4..data_off + 8].try_into().unwrap()) as usize;
    let entry_count =
        u32::from_le_bytes(res_bytes[data_off + 8..data_off + 12].try_into().unwrap()) as usize;
    let pool_start = data_off + data_block_size;
    if data_off + 12 + entry_count * 20 > pool_start || pool_start > res_bytes.len() {
        return Err("invalid RestoolV2 DATA table bounds".into());
    }

    let mut out = res_bytes[..pool_start].to_vec();
    let mut entries = Vec::with_capacity(entry_count);
    for i in 0..entry_count {
        let pos = data_off + 12 + i * 20;
        let old_str_off =
            u32::from_le_bytes(res_bytes[pos + 16..pos + 20].try_into().unwrap()) as usize;
        if old_str_off + 2 > res_bytes.len() {
            return Err("resources.index string offset out of bounds".into());
        }
        let slen = u16::from_le_bytes(res_bytes[old_str_off..old_str_off + 2].try_into().unwrap())
            as usize;
        if old_str_off + 2 + slen > res_bytes.len() {
            return Err("resources.index string truncated".into());
        }
        let s = String::from_utf8_lossy(&res_bytes[old_str_off + 2..old_str_off + 2 + slen])
            .into_owned();
        entries.push((pos, old_str_off, s));
    }

    entries.sort_by_key(|e| e.1);
    for (pos, _, mut val) in entries {
        if val == "果易通" || val == "Harmonios" {
            val = new_label.to_string();
        }
        let new_off = out.len() as u32;
        let bytes = val.as_bytes();
        let len_u16 = u16::try_from(bytes.len()).map_err(|_| "resource string exceeds 64 KiB")?;
        out.extend_from_slice(&len_u16.to_le_bytes());
        out.extend_from_slice(bytes);
        out[pos + 16..pos + 20].copy_from_slice(&new_off.to_le_bytes());
    }

    let final_len = out.len() as u32;
    out[128..132].copy_from_slice(&final_len.to_le_bytes());
    Ok(out)
}

// ============================================================================
// 2. IPA & `.app` Deep Inspector (Icon Data URI, Encryption, Platform Check)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectedAppPackage {
    pub source_path: String,
    pub source_kind: String, // "ipa" | "tipa" | "app"
    pub name: String,
    pub bundle_id: String,
    pub version: String,
    pub minimum_os: String,
    pub executable: String,
    pub sha256: String,
    pub architecture: String,
    pub platform: String, // "iOS" | "iOS Simulator" | "unknown"
    pub platform_supported: bool,
    pub encrypted: bool,
    pub size_bytes: u64,
    pub size_label: String,
    pub icon_data_uri: Option<String>,
    pub warnings: Vec<String>,
    pub blockers: Vec<String>,
    pub installable: bool,
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(rd) = fs::read_dir(path) else { return 0 };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_size(&p);
        } else if let Ok(m) = p.metadata() {
            total += m.len();
        }
    }
    total
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Detect `LC_BUILD_VERSION.platform` from Mach-O ARM64 slice:
/// 2 = iOS, 7 = iOS Simulator.
fn detect_macho_platform(bytes: &[u8], slice_offset: usize) -> (String, bool) {
    let hdr = match bytes.get(slice_offset..slice_offset + 32) {
        Some(h) => h,
        None => return ("unknown".into(), false),
    };
    let ncmds = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
    let mut off = slice_offset + 32;
    for _ in 0..ncmds {
        let Some(cmd_hdr) = bytes.get(off..off + 8) else {
            break;
        };
        let cmd = u32::from_le_bytes(cmd_hdr[0..4].try_into().unwrap());
        let cmdsize = u32::from_le_bytes(cmd_hdr[4..8].try_into().unwrap()) as usize;
        if cmdsize < 8 || off + cmdsize > bytes.len() {
            break;
        }
        // LC_BUILD_VERSION = 0x32 -> platform at +8
        if cmd == 0x32 && cmdsize >= 12 {
            let platform = u32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap());
            return match platform {
                2 => ("iOS".into(), true),
                7 => ("iOS Simulator".into(), false),
                1 => ("macOS".into(), false),
                other => (format!("platform({other})"), false),
            };
        }
        // LC_VERSION_MIN_IPHONEOS = 0x25
        if cmd == 0x25 {
            return ("iOS".into(), true);
        }
        off += cmdsize;
    }
    ("iOS (legacy)".into(), true)
}

fn find_icon_png_in_app_dir(app_dir: &Path, preferred: Option<&str>) -> Option<Vec<u8>> {
    crate::unpacker::select_best_icon_from_app_dir(app_dir, preferred).map(|(_, bytes)| bytes)
}

/// Resolve the effective iOS `.app` root directory, handling Apple Silicon
/// `WrappedBundle` / `Wrapper/*.app` layouts and rejecting macOS or incomplete `.app` dirs
/// with clear diagnostic messages.
fn resolve_ios_app_bundle_dir(path: &Path) -> Result<PathBuf> {
    if path.join("Info.plist").is_file() {
        return Ok(path.to_path_buf());
    }
    let wrapped = path.join("WrappedBundle");
    if wrapped.join("Info.plist").is_file() {
        return Ok(wrapped);
    }
    let wrapper_dir = path.join("Wrapper");
    if wrapper_dir.is_dir() {
        if let Ok(rd) = fs::read_dir(&wrapper_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
                    && p.join("Info.plist").is_file()
                {
                    return Ok(p);
                }
            }
        }
    }
    if path.join("Contents/Info.plist").is_file() {
        return Err(
            "这是一个 macOS 应用包（包含 Contents/Info.plist），请选择 iOS 的 .ipa / .tipa / .app 包"
                .into(),
        );
    }
    Err(format!(
        "无效的 .app 应用包：{} 内缺少 Info.plist（该目录可能不是完整的 iOS 应用构建产物）",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string())
    ))
}

/// Inspect an `.ipa`, `.tipa` (AirDrop-friendly IPA), or `.app` bundle without modifying it.
pub fn inspect_ipa_or_app(path: &Path) -> Result<InspectedAppPackage> {
    inspect_ipa_or_app_inner(path, true)
}

/// Find the `.app` root prefix inside an `.ipa`/`.tipa`/zipped `.app` ZIP archive.
fn find_ipa_app_prefix<R: Read + std::io::Seek>(zip: &mut ZipArchive<R>) -> Option<String> {
    crate::unpacker::find_zip_app_layout(zip, None).map(|(prefix, _, _)| prefix)
}

/// Return true if a relative path inside `<App>.app/` is needed on disk for
/// AOT ELF conversion, icon extraction, splash extraction, or Info.plist parsing.
fn is_needed_for_aot_or_meta(rel: &str, executable: &str) -> bool {
    if rel == "Info.plist" || rel == executable || rel == "Assets.car" {
        return true;
    }
    // Embedded frameworks / dylibs needed by `collect_embedded_dylibs_for_elf`
    if let Some(fw_rel) = rel.strip_prefix("Frameworks/") {
        if !fw_rel.contains('/') {
            // Direct file under Frameworks/ (e.g. libswift*.dylib or extensionless MH_DYLIB)
            return true;
        }
        if let Some((dir, rest)) = fw_rel.split_once('/') {
            if let Some(stem) = dir.strip_suffix(".framework") {
                if rest == stem || rest == format!("Versions/A/{stem}") {
                    return true;
                }
            }
        }
        return false;
    }
    // Root-level PNGs (icons & launch images)
    if !rel.contains('/') {
        let lower = rel.to_ascii_lowercase();
        if lower.ends_with(".png") || lower.ends_with(".nib") {
            return true;
        }
    }
    // Launch storyboard / nib assets
    if rel.contains(".storyboardc/") || rel.ends_with(".nib") {
        return true;
    }
    false
}

/// Selectively extract only the files needed for AOT ELF generation + icon/splash
/// from an `.ipa`/`.tipa` ZIP archive (skipping hundreds of MB of game/app assets).
fn extract_ipa_selective<R: Read + std::io::Seek>(
    zip: &mut ZipArchive<R>,
    app_prefix: &str,
    dest_dir: &Path,
    executable: &str,
) -> Result<()> {
    let mut copy_buf = vec![0u8; 256 * 1024];
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name().trim_start_matches("./");
        if raw_name.starts_with("__MACOSX/") || raw_name.contains("/__MACOSX/") {
            continue;
        }
        let Some(rel) = raw_name.strip_prefix(app_prefix) else {
            continue;
        };
        if rel.is_empty() || rel.starts_with('/') || rel.contains("..") {
            continue;
        }
        if !is_needed_for_aot_or_meta(rel, executable) {
            continue;
        }
        let out_path = dest_dir.join(rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let out_file = File::create(&out_path).map_err(|e| e.to_string())?;
        let mut writer = std::io::BufWriter::with_capacity(256 * 1024, out_file);
        loop {
            let n = entry.read(&mut copy_buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            writer.write_all(&copy_buf[..n]).map_err(|e| e.to_string())?;
        }
        writer.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Zero-decompression, zero-recompression raw ZIP copy of all `.app` bundle files
/// directly from a source `.ipa`/`.tipa` into the output HAP ZIP.
fn raw_copy_ipa_bundle_into_zip<R: Read + std::io::Seek, W: Write + std::io::Seek>(
    src_zip: &mut ZipArchive<R>,
    app_prefix: &str,
    out_zip: &mut ZipWriter<W>,
    zip_prefix: &str,
    rel_list: &mut Vec<String>,
    exec_override: Option<(&str, &[u8])>,
) -> Result<()> {
    let total = src_zip.len();
    for i in 0..total {
        let entry = src_zip.by_index(i).map_err(|e| e.to_string())?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name().trim_start_matches("./");
        if raw_name.starts_with("__MACOSX/") || raw_name.contains("/__MACOSX/") {
            continue;
        }
        let Some(rel_owned) = raw_name.strip_prefix(app_prefix).map(|s| s.to_string()) else {
            continue;
        };
        if rel_owned.is_empty() || rel_owned.starts_with('/') || rel_owned.contains("..") {
            continue;
        }
        let dst_name = format!("{zip_prefix}/{rel_owned}");
        if let Some((ov_rel, ov_bytes)) = exec_override {
            if rel_owned == ov_rel {
                out_zip
                    .start_file(&dst_name, FileOptions::default().compression_method(CompressionMethod::Stored))
                    .map_err(|e| e.to_string())?;
                out_zip.write_all(ov_bytes).map_err(|e| e.to_string())?;
                rel_list.push(rel_owned);
                continue;
            }
        }
        let method = entry.compression();
        if method == CompressionMethod::Stored || method == CompressionMethod::Deflated {
            out_zip
                .raw_copy_file_rename(entry, &dst_name)
                .map_err(|e| format!("raw copy {rel_owned}: {e}"))?;
        } else {
            let mut entry = entry;
            let mut bytes = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            out_zip
                .start_file(&dst_name, FileOptions::default().compression_method(CompressionMethod::Stored))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        }
        rel_list.push(rel_owned);
    }
    Ok(())
}

fn inspect_ipa_or_app_inner(path: &Path, extract_icon: bool) -> Result<InspectedAppPackage> {
    if !path.exists() {
        return Err(format!("文件不存在: {}", path.display()));
    }

    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let (source_kind, name, bundle_id, version, minimum_os, executable, exec_bytes, sha, size_bytes, icon_bytes) =
        if path.is_dir() {
            let app_root = resolve_ios_app_bundle_dir(path)?;
            let info_path = app_root.join("Info.plist");
            let info = plist::Value::from_file(&info_path)
                .map_err(|e| format!("无法解析 Info.plist: {e}"))?;
            let dict = info.as_dictionary().ok_or("Info.plist 格式无效")?;
            let bundle_id = dict
                .get("CFBundleIdentifier")
                .and_then(plist::Value::as_string)
                .ok_or("Info.plist 缺少 CFBundleIdentifier")?
                .to_string();
            let name = dict
                .get("CFBundleDisplayName")
                .or_else(|| dict.get("CFBundleName"))
                .and_then(plist::Value::as_string)
                .unwrap_or(&bundle_id)
                .to_string();
            let executable = dict
                .get("CFBundleExecutable")
                .and_then(plist::Value::as_string)
                .ok_or("Info.plist 缺少 CFBundleExecutable")?
                .to_string();
            let version = dict
                .get("CFBundleShortVersionString")
                .or_else(|| dict.get("CFBundleVersion"))
                .and_then(plist::Value::as_string)
                .unwrap_or("1.0")
                .to_string();
            let minimum_os = dict
                .get("MinimumOSVersion")
                .and_then(plist::Value::as_string)
                .unwrap_or("15.0")
                .to_string();
            let exec_path = app_root.join(&executable);
            if !exec_path.is_file() {
                return Err(format!(
                    "无效的 .app 应用包：缺少可执行文件 {executable}（该目录可能未编译完整）"
                ));
            }
            let exec_bytes = fs::read(&exec_path)
                .map_err(|e| format!("读取可执行文件 {executable} 失败: {e}"))?;
            let sha = sha256_hex(&exec_bytes);
            let icon = find_icon_png_in_app_dir(&app_root, None);
            (
                "app".to_string(),
                name,
                bundle_id,
                version,
                minimum_os,
                executable,
                exec_bytes,
                sha,
                dir_size(&app_root),
                icon,
            )
        } else {
            let app = unpack_ipa(path)?;
            let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let icon = if extract_icon {
                let tmp_dir = std::env::temp_dir().join(format!(
                    "hm-ipa-inspect-{}-{}",
                    std::process::id(),
                    &app.executable_sha256[..8]
                ));
                let _ = fs::remove_dir_all(&tmp_dir);
                let extracted = if let Ok(f) = File::open(path) {
                    if let Ok(mut z) = ZipArchive::new(std::io::BufReader::with_capacity(512 * 1024, f)) {
                        if let Some(prefix) = find_ipa_app_prefix(&mut z) {
                            let _ = fs::create_dir_all(&tmp_dir);
                            extract_ipa_selective(&mut z, &prefix, &tmp_dir, "").is_ok()
                        } else {
                            extract_bundle_to_dir(path, &tmp_dir).is_ok()
                        }
                    } else {
                        extract_bundle_to_dir(path, &tmp_dir).is_ok()
                    }
                } else {
                    false
                };
                if extracted {
                    let b = find_icon_png_in_app_dir(&tmp_dir, app.icon_filename.as_deref());
                    let _ = fs::remove_dir_all(&tmp_dir);
                    b
                } else {
                    let _ = fs::remove_dir_all(&tmp_dir);
                    None
                }
            } else {
                None
            };
            let archive_kind = match ext_lower.as_deref() {
                Some("tipa") => "tipa",
                Some("deb") => "deb",
                Some("app") => "app",
                _ => "ipa",
            };
            (
                archive_kind.to_string(),
                app.bundle_name,
                app.bundle_id,
                app.version,
                app.minimum_os,
                app.executable_name,
                app.executable_bytes,
                app.executable_sha256,
                size_bytes,
                icon,
            )
        };

    let mut warnings = Vec::new();
    let mut blockers = Vec::new();
    let (architecture, encrypted, platform, platform_supported) = match rt_macho::parse(&exec_bytes) {
        Ok(parsed) => {
            let (plat, plat_ok) = detect_macho_platform(&exec_bytes, parsed.slice_offset);
            if parsed.architecture != "arm64" {
                blockers.push(format!(
                    "Unsupported architecture '{}': ARM64 iOS binary required",
                    parsed.architecture
                ));
            }
            if parsed.encrypted {
                blockers.push(
                    "FairPlay encrypted binary (cryptid != 0): only decrypted / unencrypted IPA or .app packages can be installed"
                        .into(),
                );
            }
            if !plat_ok {
                blockers.push(format!(
                    "Built for {plat}, not real iOS device (iphoneos). Rebuild/archive for Generic iOS Device."
                ));
            }
            if parsed.cpu_subtype & 0xffffff != 0 {
                warnings.push("Executable uses ARM64e subtype; verify PAC compatibility".into());
            }
            (parsed.architecture.to_string(), parsed.encrypted, plat, plat_ok)
        }
        Err(e) => {
            blockers.push(format!("Invalid Mach-O executable: {e}"));
            ("unknown".to_string(), false, "unknown".to_string(), false)
        }
    };

    let icon_data_uri = icon_bytes
        .as_deref()
        .map(|b| format!("data:image/png;base64,{}", base64_encode(b)));
    let installable = blockers.is_empty();

    Ok(InspectedAppPackage {
        source_path: path.to_string_lossy().into_owned(),
        source_kind,
        name,
        bundle_id,
        version,
        minimum_os,
        executable,
        sha256: sha,
        architecture,
        platform,
        platform_supported,
        encrypted,
        size_bytes,
        size_label: format_bytes(size_bytes),
        icon_data_uri,
        warnings,
        blockers,
        installable,
    })
}

pub fn is_background_vpm_bundle_id(bundle_id: &str) -> bool {
    let lower = bundle_id.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "fun.oboard.harmonios.home"
            | "com.apple.dragui.druid"
            | "com.apple.runningboardd"
            | "com.apple.lsd"
            | "com.apple.pluginkit.pkd"
            | "com.apple.chronod"
            | "com.apple.containermanagerd"
    ) || lower.ends_with(".appex")
        || lower.ends_with(".widget")
        || lower.ends_with("widget")
        || lower.ends_with("widgetextension")
}

/// Build HarmonyOS `abilities[0].skills` from an iOS `Info.plist` so installed
/// guest apps can receive incoming shares (`ohos.want.action.sendData` /
/// `viewData`) and custom URL schemes (`CFBundleURLTypes`).
/// Background VPM daemons, `.appex` extensions, and the internal simulator
/// shell (`fun.oboard.harmonios.home`) omit `entity.system.home` so they never
/// clutter the HarmonyOS home screen as standalone app icons.
pub fn build_guest_skills_from_info_plist(info_plist: &Path) -> Vec<Value> {
    let Ok(val) = plist::Value::from_file(info_plist) else {
        return vec![json!({
            "entities": ["entity.system.home"],
            "actions": ["ohos.want.action.home"]
        })];
    };
    let Some(dict) = val.as_dictionary() else {
        return vec![json!({
            "entities": ["entity.system.home"],
            "actions": ["ohos.want.action.home"]
        })];
    };
    let bundle_id = dict
        .get("CFBundleIdentifier")
        .and_then(plist::Value::as_string)
        .unwrap_or("");
    let is_bg = is_background_vpm_bundle_id(bundle_id)
        || dict.get("NSExtension").is_some()
        || dict.get("EXAppExtensionAttributes").is_some();
    let mut skills = if is_bg {
        Vec::new()
    } else {
        vec![json!({
            "entities": ["entity.system.home"],
            "actions": ["ohos.want.action.home"]
        })]
    };

    // 1. CFBundleURLTypes -> custom URL scheme deep links
    let mut schemes: Vec<String> = Vec::new();
    if let Some(url_types) = dict.get("CFBundleURLTypes").and_then(plist::Value::as_array) {
        for entry in url_types {
            if let Some(entry_dict) = entry.as_dictionary() {
                if let Some(arr) = entry_dict.get("CFBundleURLSchemes").and_then(plist::Value::as_array) {
                    for s in arr {
                        if let Some(raw) = s.as_string() {
                            let scheme = raw.trim().to_ascii_lowercase();
                            if !scheme.is_empty()
                                && scheme != "http"
                                && scheme != "https"
                                && scheme != "file"
                                && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
                                && !schemes.contains(&scheme)
                            {
                                schemes.push(scheme);
                            }
                        }
                    }
                }
            }
        }
    }
    if !schemes.is_empty() {
        let uris: Vec<Value> = schemes.into_iter().map(|s| json!({ "scheme": s })).collect();
        skills.push(json!({
            "entities": ["entity.system.browsable"],
            "actions": ["ohos.want.action.viewData"],
            "uris": uris
        }));
    }

    // 2. CFBundleDocumentTypes -> HarmonyOS incoming Share / Open-With
    let has_doc_types = dict
        .get("CFBundleDocumentTypes")
        .and_then(plist::Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if has_doc_types {
        skills.push(json!({
            "actions": ["ohos.want.action.viewData", "ohos.want.action.sendData"],
            "uris": [
                {
                    "scheme": "file",
                    "utd": "general.object",
                    "maxFileSupported": 10
                }
            ]
        }));
    }

    skills
}

// ============================================================================
// 3. Zero-`hvigorw` Template Guest HAP & `ioscache` HSP Repackers
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepackedGuestResult {
    pub module_name: String,
    pub ability_name: String,
    pub bundle_id: String,
    pub app_name: String,
    pub version: String,
    pub unsigned_hap: String,
    pub target_so_bytes: usize,
    pub pure_rust_elf: bool,
    #[serde(default)]
    pub bundle_directory: String,
    #[serde(default)]
    pub executable: String,
}

fn copy_bundle_dir_into_zip<W: Write + std::io::Seek>(
    zip: &mut ZipWriter<W>,
    src_dir: &Path,
    zip_prefix: &str,
    rel_list: &mut Vec<String>,
) -> Result<()> {
    fn walk<W: Write + std::io::Seek>(
        zip: &mut ZipWriter<W>,
        base: &Path,
        cur: &Path,
        zip_prefix: &str,
        rel_list: &mut Vec<String>,
    ) -> Result<()> {
        let mut entries: Vec<PathBuf> = fs::read_dir(cur)
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for p in entries {
            let rel = p
                .strip_prefix(base)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            if p.is_dir() {
                walk(zip, base, &p, zip_prefix, rel_list)?;
            } else if p.is_file() {
                let bytes = fs::read(&p).map_err(|e| e.to_string())?;
                // Store uncompressed for fast on-device/local HAP packaging;
                // avoids single-threaded Deflate level-6 over large assets & Mach-O binaries.
                let opts = FileOptions::default().compression_method(CompressionMethod::Stored);
                zip.start_file(format!("{zip_prefix}/{rel}"), opts)
                    .map_err(|e| e.to_string())?;
                zip.write_all(&bytes).map_err(|e| e.to_string())?;
                rel_list.push(rel);
            }
        }
        Ok(())
    }
    walk(zip, src_dir, src_dir, zip_prefix, rel_list)
}

/// Repack a precompiled unsigned/signed guest template `.hap` for ANY new `.ipa` or `.app`
/// using our ELF64 generator (`macho::build_target_elf_file`) — completely
/// eliminating `hvigorw`, `clang`, `ld.lld`, `CMake`, `es2abc`, and `restool`.
pub fn repack_guest_hap(
    template_hap: &Path,
    ipa_or_app: &Path,
    cache_path: &Path,
    host_bundle_name: &str,
    version_code: u32,
    output_unsigned_hap: &Path,
) -> Result<RepackedGuestResult> {
    super::emit_progress(18, "正在解析安装包信息...");
    let inspected = inspect_ipa_or_app_inner(ipa_or_app, false)?;
    if !inspected.installable {
        return Err(format!(
            "Package cannot be installed: {}",
            inspected.blockers.join("; ")
        ));
    }

    // 1. Read template metadata to discover its exact module name & host bundle name
    let tmpl_file =
        File::open(template_hap).map_err(|e| format!("open template HAP {}: {e}", template_hap.display()))?;
    let mut tmpl_zip = ZipArchive::new(std::io::BufReader::with_capacity(1024 * 1024, tmpl_file))
        .map_err(|e| format!("invalid template HAP: {e}"))?;

    let tmpl_module_json: Value = {
        let mut f = tmpl_zip
            .by_name("module.json")
            .map_err(|e| format!("template HAP missing module.json: {e}"))?;
        let mut s = String::new();
        f.read_to_string(&mut s).map_err(|e| e.to_string())?;
        serde_json::from_str(&s).map_err(|e| e.to_string())?
    };
    let old_module = tmpl_module_json["module"]["name"]
        .as_str()
        .ok_or("template module.json missing module.name")?
        .to_string();
    let old_bundle = tmpl_module_json["app"]["bundleName"]
        .as_str()
        .unwrap_or("fun.oboard.harmonios")
        .to_string();

    if old_bundle != host_bundle_name && old_bundle.len() != host_bundle_name.len() {
        return Err(format!(
            "custom host bundleName '{}' must match template length ({}) for zero-hvigor ABC patching",
            host_bundle_name,
            old_bundle.len()
        ));
    }

    let new_module = make_fixed_module_name(
        &inspected.name,
        &inspected.bundle_id,
        &inspected.sha256,
        old_module.len(),
    )?;
    let new_ability = make_ability_name(&inspected.bundle_id);

    // 2. Stage unpacked app bundle in temp workdir & build target ELF
    super::emit_progress(
        24,
        &format!("正在提取 {} 核心二进制与框架...", inspected.name),
    );
    let work_dir = std::env::temp_dir().join(format!(
        "hm-repack-{}-{}",
        std::process::id(),
        &inspected.sha256[..8]
    ));
    let _ = fs::remove_dir_all(&work_dir);
    let app_stage = work_dir.join("bundle");
    fs::create_dir_all(&app_stage).map_err(|e| e.to_string())?;

    // Fast path for ZIP-based .ipa/.tipa: selectively extract only binaries/frameworks/meta
    // and later raw-copy all bundle entries directly from the source ZIP without decompression.
    let mut fast_ipa_zip: Option<(ZipArchive<std::io::BufReader<File>>, String)> = None;
    if ipa_or_app.is_dir() {
        let app_root = resolve_ios_app_bundle_dir(ipa_or_app)?;
        copy_dir_all(&app_root, &app_stage)?;
    } else {
        let mut used_fast = false;
        if let Ok(f) = File::open(ipa_or_app) {
            if let Ok(mut z) = ZipArchive::new(std::io::BufReader::with_capacity(1024 * 1024, f)) {
                if let Some(prefix) = find_ipa_app_prefix(&mut z) {
                    extract_ipa_selective(&mut z, &prefix, &app_stage, &inspected.executable)?;
                    fast_ipa_zip = Some((z, prefix));
                    used_fast = true;
                }
            }
        }
        if !used_fast {
            extract_bundle_to_dir(ipa_or_app, &app_stage)?;
        }
    }
    let exec_path = app_stage.join(&inspected.executable);
    let exec_bytes = fs::read(&exec_path)
        .map_err(|e| format!("staged executable missing ({}): {e}", exec_path.display()))?;

    super::emit_progress(35, &format!("正在 AOT 转换 {}...", inspected.name));
    let target_soname = format!("libhm_target_{new_module}.so");
    let (target_so_bytes, _) = macho::build_target_elf_bytes(&exec_path, cache_path, &target_soname)?;
    let mut exec_bytes = exec_bytes;
    let mut exec_overridden = false;
    if let Ok(parsed) = harmonios_format::macho::parse(&exec_bytes) {
        if super::macho::is_arm64e_subtype(parsed.cpu_subtype) {
            let pac = super::pacstrip::strip_macho_code(&mut exec_bytes)?;
            if !pac.left.is_empty() {
                return Err(format!(
                    "unrewritable PAC instructions remain in arm64e target ({} sites)",
                    pac.left.len()
                ));
            }
            let subtype_off = parsed.slice_offset + 8;
            if subtype_off + 4 <= exec_bytes.len() {
                exec_bytes[subtype_off..subtype_off + 4].copy_from_slice(&0u32.to_le_bytes());
            }
            let _ = fs::write(&exec_path, &exec_bytes);
            exec_overridden = true;
        }
    }
    let icon_png = find_icon_png_in_app_dir(&app_stage, None);

    // 3. Assemble new unsigned HAP from template ZIP (buffered 4 MiB writer)
    super::emit_progress(50, &format!("正在打包 {} HAP...", inspected.name));
    if let Some(parent) = output_unsigned_hap.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let out_file = File::create(output_unsigned_hap)
        .map_err(|e| format!("create {}: {e}", output_unsigned_hap.display()))?;
    let mut out_zip = ZipWriter::new(std::io::BufWriter::with_capacity(4 * 1024 * 1024, out_file));

    let old_probe_entry = format!("libs/arm64-v8a/libhm_load_probe_{old_module}.so");
    let old_target_entry = format!("libs/arm64-v8a/libhm_target_{old_module}.so");

    for i in 0..tmpl_zip.len() {
        let mut entry = tmpl_zip.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        if entry.is_dir() {
            continue;
        }
        // Drop old target ELF, old app rawfiles, embedded sysroot/probes, x86_64 libs, and sourceMaps
        if name == old_target_entry
            || name.starts_with("resources/rawfile/target/")
            || name.starts_with("resources/rawfile/sysroot/")
            || name.starts_with("resources/rawfile/probes/")
            || name.starts_with("libs/x86_64/")
            || name == "ets/sourceMaps.map"
        {
            continue;
        }
        let mut raw = Vec::new();
        entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;

        if name == "ets/modules.abc" {
            let patched = patch_abc_bytes(
                &raw,
                &old_module,
                &new_module,
                Some(&old_bundle),
                Some(host_bundle_name),
            )?;
            let opts = FileOptions::default().compression_method(CompressionMethod::Stored);
            out_zip.start_file(&name, opts).map_err(|e| e.to_string())?;
            out_zip.write_all(&patched).map_err(|e| e.to_string())?;
        } else if name == old_probe_entry {
            let patched = patch_load_probe_so(
                &raw,
                &old_module,
                &new_module,
                Some(&old_bundle),
                Some(host_bundle_name),
            )?;
            let new_probe_name = format!("libs/arm64-v8a/libhm_load_probe_{new_module}.so");
            let opts = FileOptions::default().compression_method(CompressionMethod::Stored);
            out_zip
                .start_file(&new_probe_name, opts)
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&patched).map_err(|e| e.to_string())?;
        } else if name == "module.json" {
            let mut mj: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            mj["app"]["bundleName"] = json!(host_bundle_name);
            mj["app"]["versionCode"] = json!(version_code);
            mj["module"]["name"] = json!(new_module);
            mj["module"]["packageName"] = json!(new_module);
            mj["module"]["mainElement"] = json!(new_ability);
            if let Some(deps) = mj["module"]["dependencies"].as_array_mut() {
                for dep in deps {
                    dep["versionCode"] = json!(version_code);
                }
            }
            if let Some(abilities) = mj["module"]["abilities"].as_array_mut() {
                if let Some(ab) = abilities.first_mut() {
                    ab["name"] = json!(new_ability);
                    let skills = build_guest_skills_from_info_plist(&app_stage.join("Info.plist"));
                    ab["skills"] = json!(skills);
                }
            }
            let mut meta_obj = json!({
                "abilityName": new_ability,
                "bundleId": inspected.bundle_id,
                "moduleName": new_module,
                "name": inspected.name,
                "version": inspected.version,
            });
            if icon_png.is_some() {
                meta_obj["icon"] = json!("target/icon.png");
            }
            let meta_val = meta_obj.to_string();
            mj["module"]["metadata"] = json!([{
                "name": "harmonios.guest",
                "value": meta_val,
            }]);
            let bytes = serde_json::to_vec(&mj).map_err(|e| e.to_string())?;
            let opts = FileOptions::default().compression_method(CompressionMethod::Deflated);
            out_zip.start_file(&name, opts).map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if name == "pack.info" {
            let mut pi: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            pi["summary"]["app"]["bundleName"] = json!(host_bundle_name);
            pi["summary"]["app"]["version"]["code"] = json!(version_code);
            if let Some(m) = pi["summary"]["modules"].as_array_mut().and_then(|a| a.first_mut()) {
                m["mainAbility"] = json!(new_ability);
                m["distro"]["moduleName"] = json!(new_module);
                if let Some(ab) = m["abilities"].as_array_mut().and_then(|a| a.first_mut()) {
                    ab["name"] = json!(new_ability);
                }
            }
            if let Some(p) = pi["packages"].as_array_mut().and_then(|a| a.first_mut()) {
                p["name"] = json!(format!("{new_module}-default"));
            }
            let bytes = serde_json::to_vec(&pi).map_err(|e| e.to_string())?;
            let opts = FileOptions::default().compression_method(CompressionMethod::Deflated);
            out_zip.start_file(&name, opts).map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if name == "pkgContextInfo.json" {
            let s = String::from_utf8_lossy(&raw).replace(&old_module, &new_module);
            let opts = FileOptions::default().compression_method(CompressionMethod::Deflated);
            out_zip.start_file(&name, opts).map_err(|e| e.to_string())?;
            out_zip
                .write_all(s.as_bytes())
                .map_err(|e| e.to_string())?;
        } else if name == "resources.index" {
            let patched = rewrite_resources_index(&raw, &old_module, &new_module, &inspected.name)?;
            let opts = FileOptions::default().compression_method(CompressionMethod::Stored);
            out_zip.start_file(&name, opts).map_err(|e| e.to_string())?;
            out_zip.write_all(&patched).map_err(|e| e.to_string())?;
        } else if let (true, Some(icon_bytes)) = (
            name == "resources/base/media/foreground.png"
                || name == "resources/base/media/background.png"
                || name == "resources/base/media/startIcon.png",
            icon_png.as_ref(),
        ) {
            let opts = FileOptions::default().compression_method(CompressionMethod::Stored);
            out_zip.start_file(&name, opts).map_err(|e| e.to_string())?;
            out_zip.write_all(icon_bytes).map_err(|e| e.to_string())?;
        } else {
            let method = if name.ends_with(".so")
                || name.ends_with(".png")
                || name.ends_with(".abc")
                || name.starts_with("resources/rawfile/sysroot/")
            {
                CompressionMethod::Stored
            } else {
                CompressionMethod::Deflated
            };
            let opts = FileOptions::default().compression_method(method);
            out_zip.start_file(&name, opts).map_err(|e| e.to_string())?;
            out_zip.write_all(&raw).map_err(|e| e.to_string())?;
        }
    }

    // 4. Write libhm_target_<new_module>.so (Stored uncompressed!)
    let target_zip_path = format!("libs/arm64-v8a/{target_soname}");
    out_zip
        .start_file(
            &target_zip_path,
            FileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .map_err(|e| e.to_string())?;
    out_zip
        .write_all(&target_so_bytes)
        .map_err(|e| e.to_string())?;

    // 5. Write resources/rawfile/target/{bundle/..., executable, manifest.json}
    let mut bundle_files = Vec::new();
    if let Some((mut src_zip, app_prefix)) = fast_ipa_zip {
        raw_copy_ipa_bundle_into_zip(
            &mut src_zip,
            &app_prefix,
            &mut out_zip,
            "resources/rawfile/target/bundle",
            &mut bundle_files,
            if exec_overridden {
                Some((inspected.executable.as_str(), exec_bytes.as_slice()))
            } else {
                None
            },
        )?;
    } else {
        copy_bundle_dir_into_zip(
            &mut out_zip,
            &app_stage,
            "resources/rawfile/target/bundle",
            &mut bundle_files,
        )?;
    }
    if exec_overridden {
        if let Ok(rootfs_str) = std::env::var("HM_IOS_ROOTFS") {
            let rootfs = PathBuf::from(rootfs_str);
            if rootfs.is_dir() {
                if let Ok(fw_dirs) =
                    super::cache_pack::collect_app_framework_dirs(&exec_path, cache_path)
                {
                    let mut total_res_bytes: u64 = 0;
                    const MAX_RES_OVERLAY_BYTES: u64 = 48 * 1024 * 1024;
                    let mut stack: Vec<(PathBuf, String)> = Vec::new();
                    for fw in fw_dirs.iter().rev() {
                        let rel = fw.trim_start_matches('/');
                        let src_dir = rootfs.join(rel);
                        if src_dir.is_dir() {
                            stack.push((src_dir, rel.to_string()));
                        }
                    }
                    let mut res_count = 0usize;
                    while let Some((dir, rel_prefix)) = stack.pop() {
                        let Ok(entries) = fs::read_dir(&dir) else {
                            continue;
                        };
                        for entry in entries.flatten() {
                            let path = entry.path();
                            let name = entry.file_name().to_string_lossy().to_string();
                            let Ok(meta) = fs::symlink_metadata(&path) else {
                                continue;
                            };
                            if meta.file_type().is_symlink() {
                                continue;
                            }
                            if meta.is_dir() {
                                // Keep Base/en/zh locales; skip 40+ other .lproj dirs to stay lean.
                                if name.ends_with(".lproj")
                                    && !matches!(
                                        name.as_str(),
                                        "Base.lproj"
                                            | "en.lproj"
                                            | "en_US.lproj"
                                            | "zh_CN.lproj"
                                            | "zh-Hans.lproj"
                                    )
                                {
                                    continue;
                                }
                                stack.push((path, format!("{rel_prefix}/{name}")));
                            } else if meta.is_file() {
                                let len = meta.len();
                                if len == 0 || len > 16 * 1024 * 1024 {
                                    continue;
                                }
                                if total_res_bytes + len > MAX_RES_OVERLAY_BYTES {
                                    continue;
                                }
                                let Ok(bytes) = fs::read(&path) else {
                                    continue;
                                };
                                // Skip Mach-O binaries; only pack resources (.momd, .car, .plist, .nib, .loctable, etc.)
                                if bytes.len() >= 4
                                    && matches!(
                                        &bytes[0..4],
                                        [0xcf, 0xfa, 0xed, 0xfe]
                                            | [0xca, 0xfe, 0xba, 0xbe]
                                            | [0xce, 0xfa, 0xed, 0xfe]
                                    )
                                {
                                    continue;
                                }
                                let bundle_rel = format!(".hm_sysroot/{rel_prefix}/{name}");
                                let zip_path = format!("resources/rawfile/target/bundle/{bundle_rel}");
                                out_zip
                                    .start_file(
                                        &zip_path,
                                        FileOptions::default()
                                            .compression_method(CompressionMethod::Deflated),
                                    )
                                    .map_err(|e| e.to_string())?;
                                out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
                                bundle_files.push(bundle_rel);
                                total_res_bytes += len;
                                res_count += 1;
                            }
                        }
                    }
                    if res_count > 0 {
                        eprintln!(
                            "==> packed {res_count} PrivateFramework resource files ({:.2} MiB) from {} frameworks",
                            total_res_bytes as f64 / (1024.0 * 1024.0),
                            fw_dirs.len()
                        );
                    }
                }
            }
        }
    }
    out_zip
        .start_file(
            "resources/rawfile/target/executable",
            FileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .map_err(|e| e.to_string())?;
    out_zip.write_all(&exec_bytes).map_err(|e| e.to_string())?;

    if let Some(ref icon_bytes) = icon_png {
        out_zip
            .start_file(
                "resources/rawfile/target/icon.png",
                FileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .map_err(|e| e.to_string())?;
        out_zip.write_all(icon_bytes).map_err(|e| e.to_string())?;
    }

    if let Some(splash) = crate::splash::extract_splash_from_app_dir(&app_stage) {
        for (rel, bytes) in &splash.assets {
            out_zip
                .start_file(
                    format!("resources/rawfile/{rel}"),
                    FileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .map_err(|e| e.to_string())?;
            out_zip.write_all(bytes).map_err(|e| e.to_string())?;
        }
        let splash_json =
            serde_json::to_vec_pretty(&splash.spec).map_err(|e| e.to_string())?;
        out_zip
            .start_file(
                "resources/rawfile/target/splash.json",
                FileOptions::default().compression_method(CompressionMethod::Deflated),
            )
            .map_err(|e| e.to_string())?;
        out_zip.write_all(&splash_json).map_err(|e| e.to_string())?;
    }

    let bundle_dir_stem = inspected
        .executable
        .trim()
        .replace(|c: char| c.is_whitespace() || c == '/' || c == '\\', "_");
    let bundle_directory = if bundle_dir_stem.is_empty() {
        "App.app".to_string()
    } else {
        format!("{bundle_dir_stem}.app")
    };
    let manifest_sha256 = if exec_overridden {
        super::hash(&exec_bytes)
    } else {
        inspected.sha256.clone()
    };
    let mut target_manifest = json!({
        "name": inspected.name,
        "bundleId": inspected.bundle_id,
        "minimumOS": inspected.minimum_os,
        "sha256": manifest_sha256,
        "executable": inspected.executable,
        "version": inspected.version,
        "size": inspected.size_label,
        "bundleDirectory": bundle_directory,
        "bundleFiles": bundle_files,
    });
    if icon_png.is_some() {
        target_manifest["icon"] = json!("target/icon.png");
    }
    let manifest_bytes = serde_json::to_vec_pretty(&target_manifest).map_err(|e| e.to_string())?;
    out_zip
        .start_file(
            "resources/rawfile/target/manifest.json",
            FileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .map_err(|e| e.to_string())?;
    out_zip
        .write_all(&manifest_bytes)
        .map_err(|e| e.to_string())?;

    out_zip.finish().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&work_dir);

    Ok(RepackedGuestResult {
        module_name: new_module,
        ability_name: new_ability,
        bundle_id: inspected.bundle_id,
        app_name: inspected.name,
        version: inspected.version,
        unsigned_hap: output_unsigned_hap.to_string_lossy().into_owned(),
        target_so_bytes: target_so_bytes.len(),
        pure_rust_elf: true,
        bundle_directory,
        executable: inspected.executable,
    })
}

/// Standardized per-module version and binary payload fingerprint embedded into
/// `module.json` (`module.metadata[name="harmonios.build"]`) so Harmonios Installer
/// can compare bundled runtime / ioscache versions against the device via `bm dump`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleBuildInfo {
    pub module: String,
    pub version_code: u32,
    pub version_name: String,
    pub payload_sha256: String,
}

/// Fast, deterministic content fingerprint for multi-GB files like `libhm_ioscache.so`:
/// hashes `file_len` + first 1 MiB + last 1 MiB (takes <2 ms, changes on any rebuild).
pub fn fast_file_fingerprint(path: &Path) -> Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut h = Sha256::new();
    h.update(len.to_le_bytes());
    let chunk = 1024 * 1024usize;
    let mut buf = vec![0u8; chunk.min(len as usize)];
    if !buf.is_empty() {
        f.read_exact(&mut buf).map_err(|e| e.to_string())?;
        h.update(&buf);
    }
    if len as usize > chunk {
        f.seek(SeekFrom::End(-(chunk as i64)))
            .map_err(|e| e.to_string())?;
        let mut tail = vec![0u8; chunk];
        f.read_exact(&mut tail).map_err(|e| e.to_string())?;
        h.update(&tail);
    }
    let hex = format!("{:x}", h.finalize());
    Ok(hex[..16].to_string())
}

/// Fast version-code-only lookup from a HAP/HSP package's `module.json`
/// without reading or hashing any binary payload entries.
pub fn read_package_version_code(pkg: &Path) -> Result<u32> {
    let f = File::open(pkg).map_err(|e| format!("open {}: {e}", pkg.display()))?;
    let mut zip = ZipArchive::new(f).map_err(|e| e.to_string())?;
    let mut entry = zip
        .by_name("module.json")
        .map_err(|e| format!("{} missing module.json: {e}", pkg.display()))?;
    let mut s = String::new();
    entry.read_to_string(&mut s).map_err(|e| e.to_string())?;
    let mj: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
    Ok(mj["app"]["versionCode"].as_u64().unwrap_or(1000041) as u32)
}

/// Read `(module_name, guest_bundle_id, app_name, ability_name)` from a prebuilt
/// guest HAP's `module.json` so installers can deduplicate by iOS bundle ID.
pub fn read_guest_hap_identity(pkg: &Path) -> Result<(String, String, String, String)> {
    let f = File::open(pkg).map_err(|e| format!("open {}: {e}", pkg.display()))?;
    let mut zip = ZipArchive::new(f).map_err(|e| e.to_string())?;
    let mut entry = zip
        .by_name("module.json")
        .map_err(|e| format!("{} missing module.json: {e}", pkg.display()))?;
    let mut s = String::new();
    entry.read_to_string(&mut s).map_err(|e| e.to_string())?;
    let mj: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
    let module_name = mj["module"]["name"].as_str().unwrap_or("").to_string();
    let mut bundle_id = String::new();
    let mut app_name = String::new();
    let mut ability_name = String::new();
    if let Some(metas) = mj["module"]["metadata"].as_array() {
        for meta in metas {
            if meta["name"].as_str() == Some("harmonios.guest") {
                if let Some(val_str) = meta["value"].as_str() {
                    if let Ok(g) = serde_json::from_str::<Value>(val_str) {
                        bundle_id = g["bundleId"].as_str().unwrap_or("").to_string();
                        app_name = g["name"].as_str().unwrap_or("").to_string();
                        ability_name = g["abilityName"].as_str().unwrap_or("").to_string();
                    }
                }
            }
        }
    }
    Ok((module_name, bundle_id, app_name, ability_name))
}

/// Read a HAP/HSP package's module name, `versionCode`, `versionName`, and deterministic
/// 16-hex `payloadSha256` (from embedded `harmonios.build` metadata or key payload entries).
pub fn read_package_build_info(pkg: &Path) -> Result<ModuleBuildInfo> {
    let f = File::open(pkg).map_err(|e| format!("open {}: {e}", pkg.display()))?;
    let mut zip = ZipArchive::new(f).map_err(|e| e.to_string())?;
    let mj: Value = {
        let mut entry = zip
            .by_name("module.json")
            .map_err(|e| format!("{} missing module.json: {e}", pkg.display()))?;
        let mut s = String::new();
        entry.read_to_string(&mut s).map_err(|e| e.to_string())?;
        serde_json::from_str(&s).map_err(|e| e.to_string())?
    };
    let module = mj["module"]["name"].as_str().unwrap_or("").to_string();
    let version_code = mj["app"]["versionCode"].as_u64().unwrap_or(1000041) as u32;
    let version_name = mj["app"]["versionName"]
        .as_str()
        .unwrap_or("1.0.0")
        .to_string();

    if let Some(metas) = mj["module"]["metadata"].as_array() {
        for m in metas {
            if m["name"].as_str() == Some("harmonios.build") {
                if let Some(v) = m["value"].as_str() {
                    if let Ok(parsed) = serde_json::from_str::<ModuleBuildInfo>(v) {
                        if !parsed.payload_sha256.is_empty() {
                            return Ok(ModuleBuildInfo {
                                module: if parsed.module.is_empty() { module } else { parsed.module },
                                version_code,
                                version_name: if parsed.version_name.is_empty() {
                                    version_name
                                } else {
                                    parsed.version_name
                                },
                                payload_sha256: parsed.payload_sha256,
                            });
                        }
                    }
                }
            }
        }
    }

    // Compute deterministic payload hash from key binaries inside the HAP/HSP
    let mut h = Sha256::new();
    let keys: &[&str] = match module.as_str() {
        "hmruntime" => &["libs/arm64-v8a/libharmonios.so"],
        "harmonios" => &["ets/modules.abc", "libs/arm64-v8a/libhm_load_probe.so"],
        "ioscache" => &["libs/arm64-v8a/libhm_ioscache.so", "module.json"],
        _ => &["ets/modules.abc", "module.json"],
    };
    let mut hashed_any = false;
    for &k in keys {
        if let Ok(mut entry) = zip.by_name(k) {
            hashed_any = true;
            h.update(k.as_bytes());
            h.update(entry.size().to_le_bytes());
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = entry.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
        }
    }
    if !hashed_any {
        h.update(pkg.to_string_lossy().as_bytes());
    }
    let hex = format!("{:x}", h.finalize());
    Ok(ModuleBuildInfo {
        module,
        version_code,
        version_name,
        payload_sha256: hex[..16].to_string(),
    })
}

fn upsert_build_metadata(mj: &mut Value, info: &ModuleBuildInfo) {
    let val_str = serde_json::to_string(info).unwrap_or_default();
    let entry = json!({
        "name": "harmonios.build",
        "value": val_str,
    });
    if let Some(arr) = mj["module"]["metadata"].as_array_mut() {
        arr.retain(|m| m["name"].as_str() != Some("harmonios.build"));
        arr.push(entry);
    } else {
        mj["module"]["metadata"] = json!([entry]);
    }
}

/// Repack a prebuilt base `harmonios-unsigned.hap` or `hmruntime-unsigned.hsp`
/// template with the user's `host_bundle_name` and `version_code`, stripping
/// any leftover test `resources/rawfile/{target,sysroot,probes}/` and `libs/x86_64/` entries,
/// and embedding `harmonios.build` version metadata for upgrade detection.
pub fn repack_base_hap_or_hsp(
    template_pkg: &Path,
    host_bundle_name: &str,
    version_code: u32,
    output_unsigned: &Path,
) -> Result<()> {
    repack_base_hap_with_label(template_pkg, host_bundle_name, version_code, None, output_unsigned)
}

pub fn repack_base_hap_with_label(
    template_pkg: &Path,
    host_bundle_name: &str,
    version_code: u32,
    app_label: Option<&str>,
    output_unsigned: &Path,
) -> Result<()> {
    let mut build_info = read_package_build_info(template_pkg)?;
    build_info.version_code = version_code;

    let tmpl_file = File::open(template_pkg)
        .map_err(|e| format!("open base template {}: {e}", template_pkg.display()))?;
    let mut tmpl_zip = ZipArchive::new(tmpl_file).map_err(|e| e.to_string())?;
    if let Some(parent) = output_unsigned.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let out_file = File::create(output_unsigned).map_err(|e| e.to_string())?;
    let mut out_zip = ZipWriter::new(out_file);

    for i in 0..tmpl_zip.len() {
        let mut entry = tmpl_zip.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        if entry.is_dir()
            || name.starts_with("resources/rawfile/target/")
            || name.starts_with("resources/rawfile/sysroot/")
            || name.starts_with("resources/rawfile/probes/")
            || name.starts_with("libs/x86_64/")
            || name == "ets/sourceMaps.map"
        {
            continue;
        }
        let orig_compression = entry.compression();
        let mut raw = Vec::new();
        entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        if name == "module.json" {
            let mut mj: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            mj["app"]["bundleName"] = json!(host_bundle_name);
            mj["app"]["versionCode"] = json!(version_code);
            if let Some(deps) = mj["module"]["dependencies"].as_array_mut() {
                for dep in deps {
                    dep["versionCode"] = json!(version_code);
                }
            }
            upsert_build_metadata(&mut mj, &build_info);
            let bytes = serde_json::to_vec(&mj).map_err(|e| e.to_string())?;
            out_zip
                .start_file(
                    &name,
                    FileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if name == "pack.info" {
            let mut pi: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            pi["summary"]["app"]["bundleName"] = json!(host_bundle_name);
            pi["summary"]["app"]["version"]["code"] = json!(version_code);
            let bytes = serde_json::to_vec(&pi).map_err(|e| e.to_string())?;
            out_zip
                .start_file(
                    &name,
                    FileOptions::default().compression_method(orig_compression),
                )
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else {
            if name == "resources.index" {
                if let Some(lbl) = app_label.map(str::trim).filter(|s| !s.is_empty()) {
                    if let Ok(patched) = rewrite_harmonios_app_label(&raw, lbl) {
                        raw = patched;
                    }
                }
            }
            let method = if name == "resources.index"
                || name.starts_with("resources/base/media/")
                || name.ends_with(".so")
                || name.ends_with(".abc")
                || name.ends_with(".png")
                || name.starts_with("resources/rawfile/sysroot/")
            {
                CompressionMethod::Stored
            } else {
                orig_compression
            };
            out_zip
                .start_file(&name, FileOptions::default().compression_method(method))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&raw).map_err(|e| e.to_string())?;
        }
    }
    out_zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

/// Validate an 8-byte HarmonyOS shared HSP module name that matches the exact
/// byte length of `"ioscache"` (so `ets/modules.abc` and `resources.index` can
/// be patched in-place without invoking `hvigorw`).
pub fn validate_8byte_hsp_module_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.len() != 8 {
        return Err(format!(
            "invalid HSP module name '{name}': must be exactly 8 ASCII bytes"
        ));
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err(format!(
            "invalid HSP module name '{name}': must start with a lowercase ASCII letter"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
    {
        return Err(format!(
            "invalid HSP module name '{name}': only [a-z0-9_] characters are allowed"
        ));
    }
    Ok(())
}

/// Deterministically derive the `(cache_module, systm_module)` 8-byte HSP names
/// for a VM instance root path (`""` or `"ios-root"` -> `("ioscache", "iossystm")`,
/// otherwise `("hmc_<4hex>", "hms_<4hex>")`).
pub fn vm_slot_hsp_modules(root_rel: &str) -> (String, String) {
    let norm = root_rel.trim().trim_matches('/');
    if norm.is_empty() || norm == "ios-root" {
        return ("ioscache".to_string(), "iossystm".to_string());
    }
    let digest = Sha256::digest(norm.as_bytes());
    let slot = format!("{:02x}{:02x}", digest[0], digest[1]);
    (format!("hmc_{slot}"), format!("hms_{slot}"))
}

/// Repack a prebuilt `ioscache-shell-unsigned.hsp` template into the `iossystm`
/// shared HSP (`moduleName: "iossystm"`, 8-byte exact parity with `"ioscache"`
/// so `ets/modules.abc` + `resources.index` patch cleanly with zero `hvigorw`),
/// bundling all signed-ready `libhm_sys_*.so` binaries for VPM Simulator Mode.
pub fn repack_iossystem_hsp(
    template_hsp: &Path,
    so_files: &[(String, PathBuf)],
    manifest_json: Option<&[u8]>,
    host_bundle_name: &str,
    version_code: u32,
    output_unsigned_hsp: &Path,
) -> Result<()> {
    repack_iossystem_hsp_for_module(
        template_hsp,
        so_files,
        manifest_json,
        host_bundle_name,
        version_code,
        "iossystm",
        output_unsigned_hsp,
    )
}

/// Variant of [`repack_iossystem_hsp`] targeting a custom 8-byte HSP module name
/// (e.g. `"hms_a3f2"` for an isolated secondary VM instance).
pub fn repack_iossystem_hsp_for_module(
    template_hsp: &Path,
    so_files: &[(String, PathBuf)],
    manifest_json: Option<&[u8]>,
    host_bundle_name: &str,
    version_code: u32,
    module_name: &str,
    output_unsigned_hsp: &Path,
) -> Result<()> {
    const OLD_MOD: &str = "ioscache";
    validate_8byte_hsp_module_name(module_name)?;
    let new_mod = module_name;
    let mut h = Sha256::new();
    for (soname, p) in so_files {
        h.update(soname.as_bytes());
        h.update(fast_file_fingerprint(p)?.as_bytes());
    }
    let payload_fp = format!("{:x}", h.finalize())[..16].to_string();

    let tmpl_file = File::open(template_hsp)
        .map_err(|e| format!("open template HSP {}: {e}", template_hsp.display()))?;
    let mut tmpl_zip = ZipArchive::new(tmpl_file).map_err(|e| e.to_string())?;
    if let Some(parent) = output_unsigned_hsp.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let out_file = File::create(output_unsigned_hsp).map_err(|e| e.to_string())?;
    let mut out_zip = ZipWriter::new(out_file);

    let mut old_bundle = String::from("fun.oboard.harmonios");
    if let Ok(mut mf) = tmpl_zip.by_name("module.json") {
        let mut s = String::new();
        if mf.read_to_string(&mut s).is_ok() {
            if let Ok(mj) = serde_json::from_str::<Value>(&s) {
                if let Some(b) = mj["app"]["bundleName"].as_str() {
                    old_bundle = b.to_string();
                }
            }
        }
    }

    for i in 0..tmpl_zip.len() {
        let mut entry = tmpl_zip.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        if entry.is_dir() || name.starts_with("libs/") {
            continue;
        }
        let orig_compression = entry.compression();
        let mut raw = Vec::new();
        entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        if name == "module.json" {
            let mut mj: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let version_name = mj["app"]["versionName"]
                .as_str()
                .unwrap_or("1.0.0")
                .to_string();
            mj["app"]["bundleName"] = json!(host_bundle_name);
            mj["app"]["versionCode"] = json!(version_code);
            mj["module"]["name"] = json!(new_mod);
            mj["module"]["packageName"] = json!(new_mod);
            if let Some(devs) = mj["module"]["deviceTypes"].as_array_mut() {
                devs.retain(|d| d.as_str() != Some("2in1"));
            }
            upsert_build_metadata(
                &mut mj,
                &ModuleBuildInfo {
                    module: new_mod.into(),
                    version_code,
                    version_name,
                    payload_sha256: payload_fp.clone(),
                },
            );
            let bytes = serde_json::to_vec(&mj).map_err(|e| e.to_string())?;
            out_zip
                .start_file(&name, FileOptions::default().compression_method(CompressionMethod::Stored))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if name == "pack.info" {
            let mut pi: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            pi["summary"]["app"]["bundleName"] = json!(host_bundle_name);
            pi["summary"]["app"]["version"]["code"] = json!(version_code);
            if let Some(mods) = pi["summary"]["modules"].as_array_mut() {
                for m in mods {
                    m["distro"]["moduleName"] = json!(new_mod);
                    if let Some(devs) = m["deviceType"].as_array_mut() {
                        devs.retain(|d| d.as_str() != Some("2in1"));
                    }
                }
            }
            if let Some(pkgs) = pi["packages"].as_array_mut() {
                for p in pkgs {
                    p["name"] = json!(format!("{new_mod}-default"));
                    if let Some(devs) = p["deviceType"].as_array_mut() {
                        devs.retain(|d| d.as_str() != Some("2in1"));
                    }
                }
            }
            let bytes = serde_json::to_vec(&pi).map_err(|e| e.to_string())?;
            out_zip
                .start_file(&name, FileOptions::default().compression_method(orig_compression))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if name == "pkgContextInfo.json" {
            let mut ctx_obj: serde_json::Map<String, Value> =
                serde_json::from_slice(&raw).unwrap_or_default();
            ctx_obj.remove(OLD_MOD);
            ctx_obj.remove("libhm_ioscache.so");
            ctx_obj.insert(
                new_mod.into(),
                json!({
                    "isSO": false,
                    "moduleName": "",
                    "bundleName": "",
                    "dependencyAlias": "",
                    "packageName": new_mod,
                    "entryPath": "",
                    "version": ""
                }),
            );
            let slot_suffix = new_mod.strip_prefix("hms_");
            for (soname, _) in so_files {
                let packaged_name = if let Some(slot) = slot_suffix {
                    if let Some(rest) = soname.strip_prefix("libhm_sys_") {
                        format!("libhm_{slot}_sys_{rest}")
                    } else {
                        soname.clone()
                    }
                } else {
                    soname.clone()
                };
                ctx_obj.insert(
                    packaged_name.clone(),
                    json!({
                        "isSO": true,
                        "moduleName": "",
                        "bundleName": "",
                        "dependencyAlias": "",
                        "packageName": packaged_name,
                        "entryPath": "",
                        "version": ""
                    }),
                );
            }
            let bytes = serde_json::to_vec(&Value::Object(ctx_obj)).map_err(|e| e.to_string())?;
            out_zip
                .start_file(&name, FileOptions::default().compression_method(orig_compression))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if name == "ets/modules.abc" {
            let bundle_pair = if old_bundle.len() == host_bundle_name.len() && old_bundle != host_bundle_name {
                (Some(old_bundle.as_str()), Some(host_bundle_name))
            } else {
                (None, None)
            };
            let patched = patch_abc_bytes(&raw, OLD_MOD, new_mod, bundle_pair.0, bundle_pair.1)
                .unwrap_or(raw);
            out_zip
                .start_file(&name, FileOptions::default().compression_method(CompressionMethod::Stored))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&patched).map_err(|e| e.to_string())?;
        } else if name == "resources.index" {
            let _ = replace_exact_bytes(&mut raw, OLD_MOD.as_bytes(), new_mod.as_bytes());
            out_zip
                .start_file(&name, FileOptions::default().compression_method(CompressionMethod::Stored))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&raw).map_err(|e| e.to_string())?;
        } else {
            let method = if name.starts_with("resources/base/media/") || name.ends_with(".png") {
                CompressionMethod::Stored
            } else {
                orig_compression
            };
            out_zip
                .start_file(&name, FileOptions::default().compression_method(method))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&raw).map_err(|e| e.to_string())?;
        }
    }

    if let Some(mj_bytes) = manifest_json {
        out_zip
            .start_file(
                "resources/rawfile/ios-system-targets.json",
                FileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .map_err(|e| e.to_string())?;
        out_zip.write_all(mj_bytes).map_err(|e| e.to_string())?;
    }

    let slot_suffix = new_mod.strip_prefix("hms_");
    let mut buf = vec![0u8; 2 * 1024 * 1024];
    for (soname, so_path) in so_files {
        let packaged_name = if let Some(slot) = slot_suffix {
            if let Some(rest) = soname.strip_prefix("libhm_sys_") {
                format!("libhm_{slot}_sys_{rest}")
            } else {
                soname.clone()
            }
        } else {
            soname.clone()
        };
        let so_len = fs::metadata(so_path).map_err(|e| e.to_string())?.len();
        let opts = FileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .large_file(so_len > 0xffff_ffff);
        out_zip
            .start_file(format!("libs/arm64-v8a/{packaged_name}"), opts)
            .map_err(|e| e.to_string())?;
        let mut src = File::open(so_path).map_err(|e| e.to_string())?;
        loop {
            let n = src.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            out_zip.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        }
    }

    out_zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

/// Repack a prebuilt `ioscache` HSP template with a newly generated `libhm_ioscache.so`
/// (streaming directly so even 2.5 GB caches never blow up memory), ZERO `hvigorw`.
pub fn repack_ioscache_hsp(
    template_hsp: &Path,
    cache_so: &Path,
    host_bundle_name: &str,
    version_code: u32,
    output_unsigned_hsp: &Path,
) -> Result<()> {
    repack_ioscache_hsp_with_boot(
        template_hsp,
        cache_so,
        None,
        host_bundle_name,
        version_code,
        output_unsigned_hsp,
    )
}

/// Repack a prebuilt `ioscache` HSP template with `libhm_ioscache.so` and an optional
/// on-device-built `libhm_iosboot.so` (Apple `dyld` + `libobjc-trampolines.dylib`).
pub fn repack_ioscache_hsp_with_boot(
    template_hsp: &Path,
    cache_so: &Path,
    boot_so: Option<&Path>,
    host_bundle_name: &str,
    version_code: u32,
    output_unsigned_hsp: &Path,
) -> Result<()> {
    repack_ioscache_hsp_for_module(
        template_hsp,
        cache_so,
        boot_so,
        host_bundle_name,
        version_code,
        "ioscache",
        output_unsigned_hsp,
    )
}

/// Variant of [`repack_ioscache_hsp_with_boot`] targeting a custom 8-byte HSP module name
/// (e.g. `"hmc_a3f2"` for an isolated secondary VM instance, keeping primary `"ioscache"`
/// completely untouched on device).
pub fn repack_ioscache_hsp_for_module(
    template_hsp: &Path,
    cache_so: &Path,
    boot_so: Option<&Path>,
    host_bundle_name: &str,
    version_code: u32,
    module_name: &str,
    output_unsigned_hsp: &Path,
) -> Result<()> {
    const OLD_MOD: &str = "ioscache";
    validate_8byte_hsp_module_name(module_name)?;
    let custom_mod = module_name != OLD_MOD;
    let cache_soname = if let Some(slot) = module_name.strip_prefix("hmc_") {
        format!("libhm_ioscache_{slot}.so")
    } else {
        "libhm_ioscache.so".to_string()
    };
    let boot_soname = if let Some(slot) = module_name.strip_prefix("hmc_") {
        format!("libhm_iosboot_{slot}.so")
    } else {
        "libhm_iosboot.so".to_string()
    };

    let mut cache_fp = fast_file_fingerprint(cache_so)?;
    if let Some(b) = boot_so {
        let boot_fp = fast_file_fingerprint(b)?;
        cache_fp = format!("{cache_fp}+{boot_fp}");
    }
    let tmpl_file =
        File::open(template_hsp).map_err(|e| format!("open template HSP {}: {e}", template_hsp.display()))?;
    let mut tmpl_zip = ZipArchive::new(tmpl_file).map_err(|e| e.to_string())?;
    if let Some(parent) = output_unsigned_hsp.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let out_file = File::create(output_unsigned_hsp).map_err(|e| e.to_string())?;
    let mut out_zip = ZipWriter::new(out_file);

    let mut old_bundle = String::from("fun.oboard.harmonios");
    if custom_mod {
        if let Ok(mut mf) = tmpl_zip.by_name("module.json") {
            let mut s = String::new();
            if mf.read_to_string(&mut s).is_ok() {
                if let Ok(mj) = serde_json::from_str::<Value>(&s) {
                    if let Some(b) = mj["app"]["bundleName"].as_str() {
                        old_bundle = b.to_string();
                    }
                }
            }
        }
    }

    for i in 0..tmpl_zip.len() {
        let mut entry = tmpl_zip.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        if entry.is_dir()
            || name == "libs/arm64-v8a/libhm_ioscache.so"
            || name == "libs/arm64-v8a/libhm_iosboot.so"
        {
            continue;
        }
        let orig_compression = entry.compression();
        let mut raw = Vec::new();
        entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        if name == "module.json" {
            let mut mj: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let version_name = mj["app"]["versionName"]
                .as_str()
                .unwrap_or("1.0.0")
                .to_string();
            mj["app"]["bundleName"] = json!(host_bundle_name);
            mj["app"]["versionCode"] = json!(version_code);
            if custom_mod {
                mj["module"]["name"] = json!(module_name);
                mj["module"]["packageName"] = json!(module_name);
                if let Some(devs) = mj["module"]["deviceTypes"].as_array_mut() {
                    devs.retain(|d| d.as_str() != Some("2in1"));
                }
            }
            upsert_build_metadata(
                &mut mj,
                &ModuleBuildInfo {
                    module: module_name.into(),
                    version_code,
                    version_name,
                    payload_sha256: cache_fp.clone(),
                },
            );
            let bytes = serde_json::to_vec(&mj).map_err(|e| e.to_string())?;
            out_zip
                .start_file(&name, FileOptions::default().compression_method(CompressionMethod::Stored))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if name == "pack.info" {
            let mut pi: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            pi["summary"]["app"]["bundleName"] = json!(host_bundle_name);
            pi["summary"]["app"]["version"]["code"] = json!(version_code);
            if custom_mod {
                if let Some(mods) = pi["summary"]["modules"].as_array_mut() {
                    for m in mods {
                        m["distro"]["moduleName"] = json!(module_name);
                        if let Some(devs) = m["deviceType"].as_array_mut() {
                            devs.retain(|d| d.as_str() != Some("2in1"));
                        }
                    }
                }
                if let Some(pkgs) = pi["packages"].as_array_mut() {
                    for p in pkgs {
                        p["name"] = json!(format!("{module_name}-default"));
                        if let Some(devs) = p["deviceType"].as_array_mut() {
                            devs.retain(|d| d.as_str() != Some("2in1"));
                        }
                    }
                }
            }
            let bytes = serde_json::to_vec(&pi).map_err(|e| e.to_string())?;
            out_zip
                .start_file(&name, FileOptions::default().compression_method(orig_compression))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if custom_mod && name == "pkgContextInfo.json" {
            let mut ctx_obj: serde_json::Map<String, Value> =
                serde_json::from_slice(&raw).unwrap_or_default();
            ctx_obj.remove(OLD_MOD);
            ctx_obj.remove("libhm_ioscache.so");
            ctx_obj.remove("libhm_iosboot.so");
            ctx_obj.insert(
                module_name.into(),
                json!({
                    "isSO": false,
                    "moduleName": "",
                    "bundleName": "",
                    "dependencyAlias": "",
                    "packageName": module_name,
                    "entryPath": "",
                    "version": ""
                }),
            );
            ctx_obj.insert(
                cache_soname.clone(),
                json!({
                    "isSO": true,
                    "moduleName": "",
                    "bundleName": "",
                    "dependencyAlias": "",
                    "packageName": cache_soname,
                    "entryPath": "",
                    "version": ""
                }),
            );
            if boot_so.is_some() {
                ctx_obj.insert(
                    boot_soname.clone(),
                    json!({
                        "isSO": true,
                        "moduleName": "",
                        "bundleName": "",
                        "dependencyAlias": "",
                        "packageName": boot_soname,
                        "entryPath": "",
                        "version": ""
                    }),
                );
            }
            let bytes = serde_json::to_vec(&Value::Object(ctx_obj)).map_err(|e| e.to_string())?;
            out_zip
                .start_file(&name, FileOptions::default().compression_method(orig_compression))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&bytes).map_err(|e| e.to_string())?;
        } else if custom_mod && name == "ets/modules.abc" {
            let bundle_pair = if old_bundle.len() == host_bundle_name.len() && old_bundle != host_bundle_name {
                (Some(old_bundle.as_str()), Some(host_bundle_name))
            } else {
                (None, None)
            };
            let patched = patch_abc_bytes(&raw, OLD_MOD, module_name, bundle_pair.0, bundle_pair.1)
                .unwrap_or(raw);
            out_zip
                .start_file(&name, FileOptions::default().compression_method(CompressionMethod::Stored))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&patched).map_err(|e| e.to_string())?;
        } else if custom_mod && name == "resources.index" {
            let _ = replace_exact_bytes(&mut raw, OLD_MOD.as_bytes(), module_name.as_bytes());
            out_zip
                .start_file(&name, FileOptions::default().compression_method(CompressionMethod::Stored))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&raw).map_err(|e| e.to_string())?;
        } else {
            let method = if name == "resources.index"
                || name.starts_with("resources/base/media/")
                || name.ends_with(".abc")
                || name.ends_with(".png")
            {
                CompressionMethod::Stored
            } else {
                orig_compression
            };
            out_zip
                .start_file(&name, FileOptions::default().compression_method(method))
                .map_err(|e| e.to_string())?;
            out_zip.write_all(&raw).map_err(|e| e.to_string())?;
        }
    }

    // Stream libhm_ioscache.so uncompressed with large_file(true) (ZIP64 for >2GB)
    let so_len = fs::metadata(cache_so).map_err(|e| e.to_string())?.len();
    let opts = FileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .large_file(so_len > 0xffff_ffff);
    out_zip
        .start_file(format!("libs/arm64-v8a/{cache_soname}"), opts)
        .map_err(|e| e.to_string())?;
    let mut src = File::open(cache_so).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    loop {
        let n = src.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        out_zip.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    if let Some(b_so) = boot_so {
        let b_opts = FileOptions::default().compression_method(CompressionMethod::Stored);
        out_zip
            .start_file(format!("libs/arm64-v8a/{boot_soname}"), b_opts)
            .map_err(|e| e.to_string())?;
        let mut b_src = File::open(b_so).map_err(|e| format!("open {}: {e}", b_so.display()))?;
        loop {
            let n = b_src.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            out_zip.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        }
    }
    out_zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

// ============================================================================
// 4. Toolchain Discovery, `.p7b` Profile Inspection & `hap-sign-tool` Signer
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SigningMaterial {
    pub keystore_file: String,
    pub keystore_pwd: String,
    pub key_alias: String,
    pub key_pwd: String,
    pub app_cert_file: String,
    pub profile_file: String,
    pub sign_alg: String,
    pub compatible_version: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileInspection {
    pub path: String,
    pub bundle_name: String,
    pub profile_type: String,
    pub udids: Vec<String>,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    pub device_authorized: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolchainPaths {
    pub hdc: Option<String>,
    pub hap_sign_tool_jar: Option<String>,
    pub java: Option<String>,
    pub ipsw_cli: Option<String>,
    pub launcher_template_hap: Option<String>,
    pub runtime_template_hsp: Option<String>,
    pub ioscache_template_hsp: Option<String>,
    pub guest_template_hap: Option<String>,
}

/// Extract embedded JSON payload from a HarmonyOS `.p7b` provision profile (PKCS#7 CMS).
pub fn inspect_p7b_profile(profile_path: &Path, device_udid: Option<&str>) -> Result<ProfileInspection> {
    let bytes = fs::read(profile_path)
        .map_err(|e| format!("read profile {}: {e}", profile_path.display()))?;
    // The signed profile embeds a UTF-8 JSON object starting with `{"version-code"` or `{"app-distribution-type"`
    let start = bytes
        .windows(2)
        .position(|w| w == b"{\"")
        .ok_or("no JSON payload found inside .p7b provision profile")?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    let mut end = None;
    for (idx, &b) in bytes[start..].iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(start + idx + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end.ok_or("unterminated JSON inside .p7b profile")?;
    let val: Value = serde_json::from_slice(&bytes[start..end]).map_err(|e| e.to_string())?;
    let bundle_name = val["bundle-info"]["bundle-name"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let profile_type = val["type"].as_str().unwrap_or("debug").to_string();
    let udids: Vec<String> = val["debug-info"]["device-ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let valid_from = val["validity"]["not-before"].as_i64();
    let valid_to = val["validity"]["not-after"].as_i64();
    let device_authorized = device_udid.map(|u| {
        profile_type == "release"
            || udids.iter().any(|x| x.eq_ignore_ascii_case(u.trim()))
    });
    Ok(ProfileInspection {
        path: profile_path.to_string_lossy().into_owned(),
        bundle_name,
        profile_type,
        udids,
        valid_from,
        valid_to,
        device_authorized,
    })
}

/// Discover bundled or host-installed `hdc`, `hap-sign-tool.jar`, `java`, `ipsw`,
/// and prebuilt HAP/HSP templates without requiring DevEco Studio or a git checkout.
pub fn discover_toolchain(workspace_root: Option<&Path>) -> ToolchainPaths {
    let pick_first = |candidates: &[PathBuf]| -> Option<String> {
        candidates
            .iter()
            .find(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
    };
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));

    // Search app-bundled directories FIRST (macOS .app/Contents/Resources and Windows app dir)
    let mut bundled_toolchain_roots = Vec::new();
    let mut bundled_runtime_roots = Vec::new();
    let mut bundled_template_roots = Vec::new();
    if let Ok(custom_res) = std::env::var("HARMONIOS_RESOURCES_DIR") {
        let r = PathBuf::from(custom_res);
        bundled_toolchain_roots.push(r.join("toolchains"));
        bundled_runtime_roots.push(r.join("runtime"));
        bundled_template_roots.push(r.join("templates"));
    }
    if let Some(ref d) = exe_dir {
        // Windows portable / installed folder: <AppDir>/{runtime,templates,toolchains}
        bundled_toolchain_roots.push(d.join("toolchains"));
        bundled_toolchain_roots.push(d.join("resources/toolchains"));
        bundled_runtime_roots.push(d.join("runtime"));
        bundled_runtime_roots.push(d.join("resources/runtime"));
        bundled_template_roots.push(d.join("templates"));
        bundled_template_roots.push(d.join("resources/templates"));
        // macOS .app bundle: Contents/MacOS/<exe> -> Contents/Resources/{runtime,templates,toolchains}
        bundled_toolchain_roots.push(d.join("../Resources/toolchains"));
        bundled_toolchain_roots.push(d.join("../Resources/resources/toolchains"));
        bundled_runtime_roots.push(d.join("../Resources/runtime"));
        bundled_runtime_roots.push(d.join("../Resources/resources/runtime"));
        bundled_template_roots.push(d.join("../Resources/templates"));
        bundled_template_roots.push(d.join("../Resources/resources/templates"));
    }
    if let Some(ws) = workspace_root {
        bundled_toolchain_roots.push(ws.join("tools/installer/resources/toolchains"));
        bundled_toolchain_roots.push(ws.join("artifacts/tools"));
        bundled_runtime_roots.push(ws.join("tools/installer/resources/runtime"));
        bundled_template_roots.push(ws.join("tools/installer/resources/templates"));
    }

    let mut hdc_cands = Vec::new();
    if let Ok(v) = std::env::var("HARMONIOS_HDC") {
        hdc_cands.push(PathBuf::from(v));
    }
    for r in &bundled_toolchain_roots {
        hdc_cands.push(r.join("hdc"));
        hdc_cands.push(r.join("hdc.exe"));
    }
    hdc_cands.push(PathBuf::from(
        "/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc",
    ));
    if let Ok(path_var) = std::env::var("PATH") {
        for p in std::env::split_paths(&path_var) {
            hdc_cands.push(p.join("hdc"));
            hdc_cands.push(p.join("hdc.exe"));
        }
    }

    let mut sign_cands = Vec::new();
    if let Ok(v) = std::env::var("HARMONIOS_SIGN_TOOL") {
        sign_cands.push(PathBuf::from(v));
    }
    for r in &bundled_toolchain_roots {
        sign_cands.push(r.join("hap-sign-tool.jar"));
        sign_cands.push(r.join("lib/hap-sign-tool.jar"));
    }
    sign_cands.push(PathBuf::from(
        "/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/lib/hap-sign-tool.jar",
    ));

    let mut java_cands = Vec::new();
    for r in &bundled_toolchain_roots {
        java_cands.push(r.join("jre/bin/java"));
        java_cands.push(r.join("jre/bin/java.exe"));
        java_cands.push(r.join("jre/Contents/Home/bin/java"));
    }
    if let Ok(jh) = std::env::var("JAVA_HOME") {
        java_cands.push(PathBuf::from(&jh).join("bin/java"));
        java_cands.push(PathBuf::from(&jh).join("bin/java.exe"));
    }
    java_cands.push(PathBuf::from(
        "/Applications/DevEco-Studio.app/Contents/jbr/Contents/Home/bin/java",
    ));
    if let Ok(path_var) = std::env::var("PATH") {
        for p in std::env::split_paths(&path_var) {
            java_cands.push(p.join("java"));
            java_cands.push(p.join("java.exe"));
        }
    }

    let mut ipsw_cands = Vec::new();
    for r in &bundled_toolchain_roots {
        ipsw_cands.push(r.join("ipsw"));
        ipsw_cands.push(r.join("ipsw.exe"));
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for p in std::env::split_paths(&path_var) {
            ipsw_cands.push(p.join("ipsw"));
            ipsw_cands.push(p.join("ipsw.exe"));
        }
    }

    let mut launcher_cands = Vec::new();
    let mut runtime_cands = Vec::new();
    let mut cache_cands = Vec::new();
    let mut guest_cands = Vec::new();

    for rt in &bundled_runtime_roots {
        launcher_cands.push(rt.join("harmonios-unsigned.hap"));
        runtime_cands.push(rt.join("hmruntime-unsigned.hsp"));
    }
    for tmpl in &bundled_template_roots {
        // Backwards-compatible fallback for older layouts that put runtime HAP/HSP under templates/
        launcher_cands.push(tmpl.join("harmonios-unsigned.hap"));
        runtime_cands.push(tmpl.join("hmruntime-unsigned.hsp"));
        cache_cands.push(tmpl.join("ioscache-shell-unsigned.hsp"));
        cache_cands.push(tmpl.join("ioscache-template-unsigned.hsp"));
        guest_cands.push(tmpl.join("guest-shell-unsigned.hap"));
        guest_cands.push(tmpl.join("guest-template-unsigned.hap"));
    }

    if let Some(ws) = workspace_root {
        launcher_cands.push(ws.join("harmonios/build/default/outputs/default/harmonios-default-unsigned.hap"));
        launcher_cands.push(ws.join("harmonios/build/default/outputs/default/harmonios-default-signed.hap"));

        runtime_cands.push(ws.join("hmruntime/build/default/outputs/default/hmruntime-default-unsigned.hsp"));
        runtime_cands.push(ws.join("hmruntime/build/default/outputs/default/hmruntime-default-signed.hsp"));

        cache_cands.push(ws.join("ioscache/build/default/outputs/default/ioscache-default-signed.hsp"));

        // Also scan any built guest HAP in apps/ as reusable template
        if let Ok(rd) = fs::read_dir(ws.join("apps")) {
            let mut built: Vec<PathBuf> = rd
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !name.starts_with("guest_") {
                        return None;
                    }
                    let unsigned = e
                        .path()
                        .join(format!("build/default/outputs/default/{name}-default-unsigned.hap"));
                    if unsigned.is_file() {
                        return Some(unsigned);
                    }
                    let signed = e
                        .path()
                        .join(format!("build/default/outputs/default/{name}-default-signed.hap"));
                    if signed.is_file() {
                        return Some(signed);
                    }
                    None
                })
                .collect();
            built.sort();
            guest_cands.extend(built);
        }
    }

    ToolchainPaths {
        hdc: pick_first(&hdc_cands),
        hap_sign_tool_jar: pick_first(&sign_cands),
        java: pick_first(&java_cands),
        ipsw_cli: pick_first(&ipsw_cands),
        launcher_template_hap: pick_first(&launcher_cands),
        runtime_template_hsp: pick_first(&runtime_cands),
        ioscache_template_hsp: pick_first(&cache_cands),
        guest_template_hap: pick_first(&guest_cands),
    }
}

/// Sign an unsigned `.hap` or `.hsp` using `hap-sign-tool.jar` (zero DevEco / zero `hvigorw`).
pub fn sign_hap_or_hsp(
    java_bin: &Path,
    hap_sign_tool_jar: &Path,
    signing: &SigningMaterial,
    in_unsigned: &Path,
    out_signed: &Path,
) -> Result<String> {
    if let Some(parent) = out_signed.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let output = Command::new(java_bin)
        .arg("-jar")
        .arg(hap_sign_tool_jar)
        .args([
            "sign-app",
            "-mode",
            "localSign",
            "-keyAlias",
            &signing.key_alias,
            "-keyPwd",
            &signing.key_pwd,
            "-appCertFile",
            &signing.app_cert_file,
            "-profileFile",
            &signing.profile_file,
            "-profileSigned",
            "1",
            "-inFile",
        ])
        .arg(in_unsigned)
        .args([
            "-signAlg",
            &signing.sign_alg,
            "-keystoreFile",
            &signing.keystore_file,
            "-keystorePwd",
            &signing.keystore_pwd,
            "-outFile",
        ])
        .arg(out_signed)
        .args([
            "-compatibleVersion",
            &signing.compatible_version.to_string(),
            "-signCode",
            "1",
        ])
        .output()
        .map_err(|e| format!("failed to run hap-sign-tool: {e}"))?;

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() {
        return Err(format!("hap-sign-tool failed: {}", combined.trim()));
    }
    Ok(combined)
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if from.is_file() {
            fs::copy(&from, &to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_module_name_keeps_exact_template_length() {
        let m1 = make_fixed_module_name("Packing List", "org.harmonios.tasklist", "deadbeef01234567", 27).unwrap();
        let m2 = make_fixed_module_name("A", "com.example.a", "0123456789abcdef", 27).unwrap();
        let m3 = make_fixed_module_name("Very Long Chinese 中文 App Name!!!", "com.test.long", "fedcba9876543210", 27).unwrap();
        for m in [&m1, &m2, &m3] {
            assert_eq!(m.len(), 27, "name={m}");
            assert!(m.starts_with("guest_"));
            assert!(m.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
        }
        assert_ne!(m1, m2);
        // Same bundle ID with a different display name and binary SHA-256 must map
        // to the exact same module name so upgrades overwrite instead of coexisting.
        let m1_v2 = make_fixed_module_name("Packing List Pro", "org.harmonios.tasklist", "9999999999999999", 27).unwrap();
        assert_eq!(m1, m1_v2);
    }

    #[test]
    fn patches_panda_abc_and_recomputes_adler32() {
        let old = "guest_packing_list_1bc4f62d";
        let new = "guest_my_demo_app__deadbeef";
        assert_eq!(old.len(), new.len());
        let mut abc = Vec::new();
        abc.extend_from_slice(b"PANDA\x00\x00\x00");
        abc.extend_from_slice(&0u32.to_le_bytes()); // placeholder checksum
        abc.extend_from_slice(format!("L&{old}/src/main/ets/pages/AppRunner&;").as_bytes());
        let init_sum = adler32(&abc[12..]);
        abc[8..12].copy_from_slice(&init_sum.to_le_bytes());

        let patched = patch_abc_bytes(&abc, old, new, None, None).unwrap();
        assert!(patched.windows(new.len()).any(|w| w == new.as_bytes()));
        assert!(!patched.windows(old.len()).any(|w| w == old.as_bytes()));
        let stored = u32::from_le_bytes(patched[8..12].try_into().unwrap());
        assert_eq!(stored, adler32(&patched[12..]));
    }

    #[test]
    fn rewrites_restool_v2_resources_index_with_utf8_label() {
        // Synthetic RestoolV2 with 2 entries: label (0x1b000005) and path (0x1b000002)
        let mut res = vec![0u8; 152];
        res[0..9].copy_from_slice(b"RestoolV2");
        let data_off = 152u32;
        res[136..140].copy_from_slice(&data_off.to_le_bytes());
        let data_block_size = 12 + 2 * 20;
        res.extend_from_slice(b"DATA");
        res.extend_from_slice(&(data_block_size as u32).to_le_bytes());
        res.extend_from_slice(&2u32.to_le_bytes());

        let pool_start = data_off as usize + data_block_size;
        let s0 = b"guest_packing_list_1bc4f62d/resources/base/media/foreground.png";
        let s1 = b"Packing List";
        let off0 = pool_start as u32;
        let off1 = (pool_start + 2 + s0.len()) as u32;
        // Entry 0: 0x1b000002 -> s0
        res.extend_from_slice(&0x1b00_0002u32.to_le_bytes());
        res.extend_from_slice(&20u32.to_le_bytes());
        res.extend_from_slice(&1u32.to_le_bytes());
        res.extend_from_slice(&0u32.to_le_bytes());
        res.extend_from_slice(&off0.to_le_bytes());
        // Entry 1: 0x1b000005 -> s1
        res.extend_from_slice(&0x1b00_0005u32.to_le_bytes());
        res.extend_from_slice(&20u32.to_le_bytes());
        res.extend_from_slice(&1u32.to_le_bytes());
        res.extend_from_slice(&0u32.to_le_bytes());
        res.extend_from_slice(&off1.to_le_bytes());

        res.extend_from_slice(&(s0.len() as u16).to_le_bytes());
        res.extend_from_slice(s0);
        res.extend_from_slice(&(s1.len() as u16).to_le_bytes());
        res.extend_from_slice(s1);
        let len = res.len() as u32;
        res[128..132].copy_from_slice(&len.to_le_bytes());

        let out = rewrite_resources_index(
            &res,
            "guest_packing_list_1bc4f62d",
            "guest_custom_app___12345678",
            "中文清单 App",
        )
        .unwrap();
        let new_len = u32::from_le_bytes(out[128..132].try_into().unwrap()) as usize;
        assert_eq!(new_len, out.len());
        let label_off = u32::from_le_bytes(out[152 + 12 + 20 + 16..152 + 12 + 20 + 20].try_into().unwrap()) as usize;
        let label_len = u16::from_le_bytes(out[label_off..label_off + 2].try_into().unwrap()) as usize;
        assert_eq!(&out[label_off + 2..label_off + 2 + label_len], "中文清单 App".as_bytes());
    }

    #[test]
    fn parses_p7b_embedded_json_profile() {
        let dir = std::env::temp_dir().join(format!("hm-p7b-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("test.p7b");
        let mut raw = vec![0x30, 0x82, 0x01, 0x00]; // fake DER prefix
        raw.extend_from_slice(br#"{"type":"debug","bundle-info":{"bundle-name":"fun.oboard.harmonios"},"debug-info":{"device-ids":["UDID-AAA-111"]},"validity":{"not-before":1700000000,"not-after":1900000000}}"#);
        raw.extend_from_slice(&[0x00, 0x01, 0x02]);
        fs::write(&p, raw).unwrap();

        let info = inspect_p7b_profile(&p, Some("UDID-AAA-111")).unwrap();
        assert_eq!(info.bundle_name, "fun.oboard.harmonios");
        assert_eq!(info.device_authorized, Some(true));
        let info2 = inspect_p7b_profile(&p, Some("OTHER-UDID")).unwrap();
        assert_eq!(info2.device_authorized, Some(false));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repacks_base_hap_or_hsp_rewriting_bundle_and_stripping_target() {
        let dir = std::env::temp_dir().join(format!("hm-base-repack-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("harmonios-unsigned.hap");
        let dst = dir.join("harmonios-repacked.hap");

        {
            let mut zw = ZipWriter::new(File::create(&src).unwrap());
            let opts = FileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("module.json", opts).unwrap();
            zw.write_all(
                br#"{"app":{"bundleName":"fun.oboard.harmonios","versionCode":1000001},"module":{"name":"harmonios","dependencies":[{"moduleName":"hmruntime","versionCode":1000001}]}}"#,
            )
            .unwrap();
            zw.start_file("pack.info", opts).unwrap();
            zw.write_all(
                br#"{"summary":{"app":{"bundleName":"fun.oboard.harmonios","version":{"code":1000001}}}}"#,
            )
            .unwrap();
            zw.start_file("resources/rawfile/target/leftover.bin", opts)
                .unwrap();
            zw.write_all(b"stale-guest-data").unwrap();
            zw.start_file("resources/rawfile/sysroot/usr/lib/dyld", opts)
                .unwrap();
            zw.write_all(b"apple-dyld").unwrap();
            zw.start_file("resources/rawfile/probes/return42.macho", opts)
                .unwrap();
            zw.write_all(b"probe").unwrap();
            zw.start_file("libs/x86_64/libc++_shared.so", opts)
                .unwrap();
            zw.write_all(b"x86-so").unwrap();
            zw.start_file("ets/modules.abc", FileOptions::default().compression_method(CompressionMethod::Stored))
                .unwrap();
            zw.write_all(b"PANDA\0\0\0").unwrap();
            zw.finish().unwrap();
        }

        repack_base_hap_or_hsp(&src, "com.example.customhost", 2000099, &dst).unwrap();

        let mut zr = ZipArchive::new(File::open(&dst).unwrap()).unwrap();
        assert!(zr.by_name("resources/rawfile/target/leftover.bin").is_err());
        assert!(zr.by_name("resources/rawfile/sysroot/usr/lib/dyld").is_err());
        assert!(zr.by_name("resources/rawfile/probes/return42.macho").is_err());
        assert!(zr.by_name("libs/x86_64/libc++_shared.so").is_err());
        assert!(zr.by_name("ets/modules.abc").is_ok());

        let mut mj_raw = String::new();
        zr.by_name("module.json").unwrap().read_to_string(&mut mj_raw).unwrap();
        let mj: Value = serde_json::from_str(&mj_raw).unwrap();
        assert_eq!(mj["app"]["bundleName"], "com.example.customhost");
        assert_eq!(mj["app"]["versionCode"], 2000099);
        assert_eq!(mj["module"]["dependencies"][0]["versionCode"], 2000099);

        let mut pi_raw = String::new();
        zr.by_name("pack.info").unwrap().read_to_string(&mut pi_raw).unwrap();
        let pi: Value = serde_json::from_str(&pi_raw).unwrap();
        assert_eq!(pi["summary"]["app"]["bundleName"], "com.example.customhost");
        assert_eq!(pi["summary"]["app"]["version"]["code"], 2000099);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovers_bundled_resources_without_workspace_root() {
        let dir = std::env::temp_dir().join(format!("hm-bundle-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rt = dir.join("runtime");
        let tmpl = dir.join("templates");
        let tc = dir.join("toolchains");
        fs::create_dir_all(&rt).unwrap();
        fs::create_dir_all(&tmpl).unwrap();
        fs::create_dir_all(&tc).unwrap();

        let hdc_name = if cfg!(windows) { "hdc.exe" } else { "hdc" };
        fs::write(tc.join(hdc_name), b"stub-hdc").unwrap();
        fs::write(tc.join("hap-sign-tool.jar"), b"stub-jar").unwrap();
        fs::write(rt.join("harmonios-unsigned.hap"), b"stub").unwrap();
        fs::write(rt.join("hmruntime-unsigned.hsp"), b"stub").unwrap();
        fs::write(tmpl.join("ioscache-shell-unsigned.hsp"), b"stub").unwrap();
        fs::write(tmpl.join("guest-shell-unsigned.hap"), b"stub").unwrap();

        let prev = std::env::var_os("HARMONIOS_RESOURCES_DIR");
        std::env::set_var("HARMONIOS_RESOURCES_DIR", &dir);
        let found = discover_toolchain(None);
        match prev {
            Some(v) => std::env::set_var("HARMONIOS_RESOURCES_DIR", v),
            None => std::env::remove_var("HARMONIOS_RESOURCES_DIR"),
        }

        assert_eq!(
            found.hdc.as_deref(),
            Some(tc.join(hdc_name).to_string_lossy().as_ref())
        );
        assert_eq!(
            found.hap_sign_tool_jar.as_deref(),
            Some(tc.join("hap-sign-tool.jar").to_string_lossy().as_ref())
        );
        assert_eq!(
            found.launcher_template_hap.as_deref(),
            Some(rt.join("harmonios-unsigned.hap").to_string_lossy().as_ref())
        );
        assert_eq!(
            found.runtime_template_hsp.as_deref(),
            Some(rt.join("hmruntime-unsigned.hsp").to_string_lossy().as_ref())
        );
        assert_eq!(
            found.ioscache_template_hsp.as_deref(),
            Some(
                tmpl.join("ioscache-shell-unsigned.hsp")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            found.guest_template_hap.as_deref(),
            Some(tmpl.join("guest-shell-unsigned.hap").to_string_lossy().as_ref())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspects_tipa_archive_identically_to_ipa() {
        let dir = std::env::temp_dir().join(format!("hm-tipa-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tipa_path = dir.join("AirDropFriendly.tipa");

        // Minimal ARM64 iOS Mach-O header (MH_MAGIC_64, CPU_TYPE_ARM64, MH_EXECUTE, LC_BUILD_VERSION platform=2 iOS)
        let mut macho = vec![0u8; 64];
        macho[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
        macho[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        macho[12..16].copy_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        macho[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        macho[20..24].copy_from_slice(&24u32.to_le_bytes()); // sizeofcmds = 24
        macho[32..36].copy_from_slice(&0x32u32.to_le_bytes()); // LC_BUILD_VERSION
        macho[36..40].copy_from_slice(&24u32.to_le_bytes()); // cmdsize
        macho[40..44].copy_from_slice(&2u32.to_le_bytes()); // PLATFORM_IOS

        let plist_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.tipademo</string>
  <key>CFBundleDisplayName</key><string>Tipa Demo</string>
  <key>CFBundleExecutable</key><string>TipaDemo</string>
  <key>CFBundleShortVersionString</key><string>2.1</string>
  <key>MinimumOSVersion</key><string>16.0</string>
</dict></plist>"#;

        {
            let mut zw = ZipWriter::new(File::create(&tipa_path).unwrap());
            let opts = FileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("Payload/TipaDemo.app/Info.plist", opts).unwrap();
            zw.write_all(plist_xml).unwrap();
            zw.start_file("Payload/TipaDemo.app/TipaDemo", opts).unwrap();
            zw.write_all(&macho).unwrap();
            zw.finish().unwrap();
        }

        let inspected = inspect_ipa_or_app(&tipa_path).unwrap();
        assert_eq!(inspected.source_kind, "tipa");
        assert_eq!(inspected.bundle_id, "com.example.tipademo");
        assert_eq!(inspected.name, "Tipa Demo");
        assert_eq!(inspected.architecture, "arm64");
        assert!(inspected.platform_supported);
        assert!(!inspected.encrypted);
        assert!(inspected.installable, "blockers={:?}", inspected.blockers);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_wrapped_ios_app_and_rejects_macos_or_incomplete_app() {
        let dir = std::env::temp_dir().join(format!("hm-app-resolve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // 1. Incomplete .app (like an aborted Xcode build with no Info.plist)
        let incomplete = dir.join("Broken.app");
        fs::create_dir_all(&incomplete).unwrap();
        let err = resolve_ios_app_bundle_dir(&incomplete).unwrap_err();
        assert!(err.contains("缺少 Info.plist"), "err={err}");

        // 2. macOS .app (Contents/Info.plist)
        let macos_app = dir.join("Desktop.app");
        fs::create_dir_all(macos_app.join("Contents")).unwrap();
        fs::write(macos_app.join("Contents/Info.plist"), b"<plist/>").unwrap();
        let err = resolve_ios_app_bundle_dir(&macos_app).unwrap_err();
        assert!(err.contains("macOS"), "err={err}");

        // 3. Apple Silicon Wrapped iOS .app (Wrapper/Inner.app/Info.plist)
        let wrapped = dir.join("Wrapped.app");
        let inner = wrapped.join("Wrapper/Inner.app");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("Info.plist"), b"<plist/>").unwrap();
        assert_eq!(resolve_ios_app_bundle_dir(&wrapped).unwrap(), inner);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires local iOS 27 dyld cache and built guest template HAP"]
    fn repacks_real_guest_hap_with_pure_rust_elf64_no_hvigor_no_clang() {
        let ws = super::super::root();
        let tmpl = ws.join(
            "apps/guest_packing_list_1bc4f62d/build/default/outputs/default/guest_packing_list_1bc4f62d-default-signed.hap",
        );
        let cache = ws.join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e");
        let app_dir = ws.join("apps/guest_packing_list_1bc4f62d/src/main/resources/rawfile/target/bundle");
        // Stage a clean .app directory copy
        let work = std::env::temp_dir().join(format!("hm-real-repack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&work);
        let fake_app = work.join("PackingListTest.app");
        copy_dir_all(&app_dir, &fake_app).unwrap();
        let out_hap = work.join("repacked-unsigned.hap");

        let res = repack_guest_hap(
            &tmpl,
            &fake_app,
            &cache,
            "fun.oboard.harmonios",
            1000041,
            &out_hap,
        )
        .unwrap();
        assert!(res.pure_rust_elf);
        assert!(res.target_so_bytes > 100_000);
        assert_eq!(res.module_name.len(), 27);

        // Verify the repacked HAP contents: patched ABC checksum, target .so, patched load_probe .so, RestoolV2 resources.index
        let mut z = ZipArchive::new(File::open(&out_hap).unwrap()).unwrap();
        let mut abc = Vec::new();
        z.by_name("ets/modules.abc").unwrap().read_to_end(&mut abc).unwrap();
        assert_eq!(u32::from_le_bytes(abc[8..12].try_into().unwrap()), adler32(&abc[12..]));
        assert!(abc.windows(27).any(|w| w == res.module_name.as_bytes()));

        let target_so_entry = format!("libs/arm64-v8a/libhm_target_{}.so", res.module_name);
        let mut target_so = Vec::new();
        z.by_name(&target_so_entry).unwrap().read_to_end(&mut target_so).unwrap();
        assert_eq!(&target_so[0..4], b"\x7fELF");
        let probe_so_entry = format!("libs/arm64-v8a/libhm_load_probe_{}.so", res.module_name);
        let mut probe_so = Vec::new();
        z.by_name(&probe_so_entry).unwrap().read_to_end(&mut probe_so).unwrap();
        assert!(probe_so.windows(27).any(|w| w == res.module_name.as_bytes()));

        // Dump the .so to a known path if requested by env var for llvm-readelf audit
        if let Ok(dump) = std::env::var("HM_DUMP_PURE_RUST_SO") {
            fs::write(dump, &target_so).unwrap();
        }
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn vm_slot_hsp_modules_and_custom_ioscache_repack_isolate_modules() {
        assert_eq!(
            vm_slot_hsp_modules(""),
            ("ioscache".to_string(), "iossystm".to_string())
        );
        assert_eq!(
            vm_slot_hsp_modules("ios-root"),
            ("ioscache".to_string(), "iossystm".to_string())
        );
        let (c1, s1) = vm_slot_hsp_modules("vms/watch-abc/ios-root");
        let (c2, s2) = vm_slot_hsp_modules("vms/ipados-def/ios-root");
        assert_eq!(c1.len(), 8);
        assert_eq!(s1.len(), 8);
        assert!(c1.starts_with("hmc_"));
        assert!(s1.starts_with("hms_"));
        assert_ne!(c1, c2);
        assert_ne!(s1, s2);

        let dir = std::env::temp_dir().join(format!("hm_ioscache_mod_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tmpl = dir.join("ioscache-shell-unsigned.hsp");
        let cache_so = dir.join("libhm_ioscache.so");
        let boot_so = dir.join("libhm_iosboot.so");
        let out_hsp = dir.join("custom-ioscache.hsp");
        fs::write(&cache_so, b"\x7fELFfake-cache").unwrap();
        fs::write(&boot_so, b"\x7fELFfake-boot").unwrap();

        {
            let mut zw = ZipWriter::new(File::create(&tmpl).unwrap());
            let opts = FileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("module.json", opts).unwrap();
            zw.write_all(
                br#"{"app":{"bundleName":"fun.oboard.harmonios","versionCode":1000001,"versionName":"1.0.0"},"module":{"name":"ioscache","packageName":"ioscache","deviceTypes":["phone","tablet","2in1"]}}"#,
            )
            .unwrap();
            zw.start_file("pack.info", opts).unwrap();
            zw.write_all(
                br#"{"summary":{"app":{"bundleName":"fun.oboard.harmonios","version":{"code":1000001}},"modules":[{"distro":{"moduleName":"ioscache"},"deviceType":["phone","2in1"]}]},"packages":[{"name":"ioscache-default","deviceType":["phone","2in1"]}]}"#,
            )
            .unwrap();
            zw.start_file("pkgContextInfo.json", opts).unwrap();
            zw.write_all(br#"{"ioscache":{"isSO":false,"packageName":"ioscache"}}"#)
                .unwrap();
            zw.start_file("resources.index", opts).unwrap();
            zw.write_all(b"RES\0ioscache\0END").unwrap();
            zw.finish().unwrap();
        }

        repack_ioscache_hsp_for_module(
            &tmpl,
            &cache_so,
            Some(&boot_so),
            "fun.oboard.harmonios",
            1001281,
            &c1,
            &out_hsp,
        )
        .unwrap();

        let mut zr = ZipArchive::new(File::open(&out_hsp).unwrap()).unwrap();
        let mut mj_raw = String::new();
        zr.by_name("module.json").unwrap().read_to_string(&mut mj_raw).unwrap();
        let mj: Value = serde_json::from_str(&mj_raw).unwrap();
        assert_eq!(mj["module"]["name"], c1);
        assert_eq!(mj["module"]["packageName"], c1);
        assert_eq!(mj["app"]["versionCode"], 1001281);

        let mut pi_raw = String::new();
        zr.by_name("pack.info").unwrap().read_to_string(&mut pi_raw).unwrap();
        let pi: Value = serde_json::from_str(&pi_raw).unwrap();
        assert_eq!(pi["summary"]["modules"][0]["distro"]["moduleName"], c1);
        assert_eq!(pi["packages"][0]["name"], format!("{c1}-default"));

        let mut pkg_raw = String::new();
        zr.by_name("pkgContextInfo.json").unwrap().read_to_string(&mut pkg_raw).unwrap();
        let pkg: Value = serde_json::from_str(&pkg_raw).unwrap();
        assert!(pkg.get(&c1).is_some());
        assert!(pkg.get("ioscache").is_none());
        let expected_cache_so = format!("libhm_ioscache_{}.so", &c1[4..]);
        let expected_boot_so = format!("libhm_iosboot_{}.so", &c1[4..]);
        assert!(pkg.get(&expected_cache_so).is_some());
        assert!(pkg.get(&expected_boot_so).is_some());

        let mut res_idx = Vec::new();
        zr.by_name("resources.index").unwrap().read_to_end(&mut res_idx).unwrap();
        assert!(res_idx.windows(8).any(|w| w == c1.as_bytes()));
        assert!(!res_idx.windows(8).any(|w| w == b"ioscache"));
        assert!(zr.by_name(&format!("libs/arm64-v8a/{expected_cache_so}")).is_ok());
        assert!(zr.by_name(&format!("libs/arm64-v8a/{expected_boot_so}")).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
