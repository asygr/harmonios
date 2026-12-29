use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedLogInfo {
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub line_count: usize,
    pub hdc_connected: bool,
}

pub(super) fn local_cpu_isa_summary() -> String {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        extern "C" {
            fn getauxval(r#type: std::ffi::c_ulong) -> std::ffi::c_ulong;
        }
        const AT_HWCAP: std::ffi::c_ulong = 16;
        const AT_HWCAP2: std::ffi::c_ulong = 26;
        let hc = unsafe { getauxval(AT_HWCAP) } as u64;
        let hc2 = unsafe { getauxval(AT_HWCAP2) } as u64;
        let bit = |v: u64, n: u32| -> u8 { ((v >> n) & 1) as u8 };
        // Bit positions from <asm/hwcap.h> (aarch64-linux-ohos):
        // HWCAP:  8=ATOMICS(LSE) 13=JSCVT 14=FCMA 15=LRCPC 20=ASIMDDP 24=DIT 26=ILRCPC 27=FLAGM 30=PACA 31=PACG
        // HWCAP2: 7=FLAGM2 8=FRINT 17=BTI
        format!(
            "cpu.cores: {cores}  AT_HWCAP=0x{hc:x}  AT_HWCAP2=0x{hc2:x}\ncpu.isa: lse={} jscvt={} fcma={} lrcpc={} dotprod={} dit={} lrcpc2={} flagm={} paca={} pacg={} flagm2={} frint={} bti={}",
            bit(hc, 8),
            bit(hc, 13),
            bit(hc, 14),
            bit(hc, 15),
            bit(hc, 20),
            bit(hc, 24),
            bit(hc, 26),
            bit(hc, 27),
            bit(hc, 30),
            bit(hc, 31),
            bit(hc2, 7),
            bit(hc2, 8),
            bit(hc2, 17),
        )
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "linux")))]
    {
        format!("cpu.cores: {cores}  arch: {}", std::env::consts::ARCH)
    }
}

pub(super) fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(super) fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Format current time in UTC+8 (`YYYYMMDD-HHMMSS`) without external date crates.
pub(super) fn format_local_like_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_add(8 * 3600);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

pub(super) fn collect_rel_files_recursive(dir: &Path, sysroot: &Path, out: &mut Vec<(PathBuf, String)>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rel_files_recursive(&path, sysroot, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(sysroot) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                out.push((path, rel_str));
            }
        }
    }
}

pub(super) fn write_uncompressed_ustar(tar_path: &Path, files: &[(PathBuf, String)]) -> Result<(), String> {
    use std::io::Write;
    let out_file = fs::File::create(tar_path).map_err(|e| e.to_string())?;
    let mut w = std::io::BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    for (src, rel) in files {
        let meta = fs::metadata(src).map_err(|e| e.to_string())?;
        let size = meta.len();
        let rel_bytes = rel.as_bytes();
        let (prefix, name) = if rel_bytes.len() <= 100 {
            (&[][..], rel_bytes)
        } else {
            // Split at a '/' boundary so prefix <= 155 and name <= 100 (POSIX ustar).
            let mut split_at = None;
            for (idx, &b) in rel_bytes.iter().enumerate() {
                if b == b'/' && idx <= 155 && rel_bytes.len() - idx - 1 <= 100 {
                    split_at = Some(idx);
                }
            }
            let Some(pos) = split_at else {
                return Err(format!("tar path exceeds ustar limit: {rel}"));
            };
            (&rel_bytes[..pos], &rel_bytes[pos + 1..])
        };

        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", size);
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        if !prefix.is_empty() {
            hdr[345..345 + prefix.len()].copy_from_slice(prefix);
        }
        let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
        let cksum_oct = format!("{:06o}\0 ", cksum);
        hdr[148..156].copy_from_slice(cksum_oct.as_bytes());

        w.write_all(&hdr).map_err(|e| e.to_string())?;
        let mut src_f = fs::File::open(src).map_err(|e| e.to_string())?;
        let copied = std::io::copy(&mut src_f, &mut w).map_err(|e| e.to_string())?;
        if copied != size {
            return Err(format!("short read while tarring {rel}"));
        }
        let rem = (size % 512) as usize;
        if rem != 0 {
            let pad = [0u8; 512];
            w.write_all(&pad[..512 - rem]).map_err(|e| e.to_string())?;
        }
    }
    w.write_all(&[0u8; 1024]).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) fn decode_base64_loose(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

pub(super) fn parse_df_k_avail(out: &str) -> Option<u64> {
    for line in out.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 4 {
            if let Ok(kb) = cols[3].parse::<u64>() {
                return Some(kb.saturating_mul(1024));
            }
        }
    }
    None
}

pub(super) fn parse_all_guest_bundle_modules(dump: &str) -> Vec<(String, String)> {
    let Some(start) = dump.find('{') else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&dump[start..]) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(modules) = root.get("hapModuleInfos").and_then(|v| v.as_array()) {
        for m in modules {
            let name = m.get("moduleName").and_then(|v| v.as_str()).unwrap_or("");
            if !name.starts_with("guest_") {
                continue;
            }
            if let Some(metas) = m.get("metadata").and_then(|v| v.as_array()) {
                for meta in metas {
                    if meta.get("name").and_then(|v| v.as_str()) == Some("harmonios.guest") {
                        if let Some(val_str) = meta.get("value").and_then(|v| v.as_str()) {
                            if let Ok(g) = serde_json::from_str::<Value>(val_str) {
                                let bid = g["bundleId"].as_str().unwrap_or("").trim();
                                if !bid.is_empty() {
                                    out.push((name.to_string(), bid.to_string()));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

pub(super) fn parse_bm_dump(
    dump: &str,
    expected_cache_mod: &str,
    expected_systm_mod: &str,
) -> (u32, bool, bool, bool, bool) {
    let start = match dump.find('{') {
        Some(idx) => idx,
        None => return (0, false, false, false, false),
    };
    let Ok(root) = serde_json::from_str::<Value>(&dump[start..]) else {
        return (0, false, false, false, false);
    };
    let version_code = root
        .get("versionCode")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            root.get("applicationInfo")
                .and_then(|a| a.get("versionCode"))
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0) as u32;
    let mut has_launcher = false;
    let mut has_runtime = false;
    let mut has_ioscache = false;
    let mut has_iossystm = false;

    if let Some(modules) = root.get("hapModuleInfos").and_then(|v| v.as_array()) {
        for m in modules {
            let name = m.get("moduleName").and_then(|v| v.as_str()).unwrap_or("");
            if name == "harmonios" {
                has_launcher = true;
            } else if name == "hmruntime" {
                has_runtime = true;
            }
            if name == expected_cache_mod {
                has_ioscache = true;
            }
            if name == expected_systm_mod {
                has_iossystm = true;
            }
        }
    }
    (
        version_code,
        has_launcher,
        has_runtime,
        has_ioscache,
        has_iossystm,
    )
}

#[cfg(test)]
mod tests {
    use super::super::OhosInstallerEngine;

    #[test]
    fn extract_tar_dir_conflicts_parses_and_validates_paths() {
        let out = "tar: can't remove: Library/Application Support: Is a directory\n\
                   tar: can't remove: ./var/mobile/Library: Is a directory\n\
                   tar: can't remove: ../escape: Is a directory\n\
                   tar: can't remove: /abs/path: Is a directory\n\
                   tar: can't remove: bad'quote: Is a directory\n\
                   tar: had errors\n\
                   HM_TAR_ERR rc=1\n";
        assert_eq!(
            OhosInstallerEngine::extract_tar_dir_conflicts(out),
            vec![
                "Library/Application Support".to_string(),
                "var/mobile/Library".to_string(),
            ]
        );
    }
}
