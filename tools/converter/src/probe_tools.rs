//! Host-side `harmonios probe disas / sym / crash` utilities.
//!
//! Automates pulling `cache-info.json`, computing per-process `cacheBase` slides
//! from `hilog`, batch-symbolicizing addresses/backtraces, and disassembling
//! live guest memory via `probe dump` + minimal Mach-O + `otool -tV`.

use crate::device::DeviceManager;
use crate::shell;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct CacheImageMap {
    pub preferred_base: u64,
    pub images: Vec<(u64, String)>,
}

impl CacheImageMap {
    pub fn load_or_fetch(device_opt: Option<&str>) -> Result<Self, String> {
        // 1. Explicit env override
        if let Ok(p) = std::env::var("HARMONIOS_CACHE_INFO") {
            let path = PathBuf::from(p.trim());
            if path.is_file() {
                return Self::from_json_file(&path);
            }
        }
        // 2. Cached local path (~/.cache/harmonios/cache-info.json)
        let cache_file = default_cache_info_path();
        if cache_file.is_file() {
            if let Ok(map) = Self::from_json_file(&cache_file) {
                if !map.images.is_empty() {
                    return Ok(map);
                }
            }
        }
        // 3. Try fetching from guest via `harmonios shell` (`cat /System/Library/Caches/com.apple.dyld/cache-info.json`
        //    or `/ios-root/cache-info.json` or device active vm cache dir via hdc)
        if let Some(json) = fetch_cache_info_from_device(device_opt) {
            if let Ok(map) = Self::from_json_str(&json) {
                if !map.images.is_empty() {
                    if let Some(parent) = cache_file.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&cache_file, &json);
                    return Ok(map);
                }
            }
        }
        // 4. Fallback to host dyld_shared_cache_arm64e if present
        if let Ok(home) = std::env::var("HOME") {
            let main_cache =
                PathBuf::from(home).join(".harmonios-installer/firmware-extracted/cache/dyld_shared_cache_arm64e");
            if main_cache.is_file() {
                if let Ok(map) = Self::from_dyld_cache_file(&main_cache) {
                    return Ok(map);
                }
            }
        }
        Err(format!(
            "Could not locate cache-info.json. Set HARMONIOS_CACHE_INFO or place it at {}",
            cache_file.display()
        ))
    }

    fn from_json_file(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        Self::from_json_str(&text)
    }

    fn from_json_str(text: &str) -> Result<Self, String> {
        let val: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("invalid cache-info.json: {e}"))?;
        let preferred_base = parse_json_u64(val.get("preferredBase")).unwrap_or(0x18000_0000);
        let mut images = Vec::new();
        if let Some(arr) = val.get("images").and_then(|v| v.as_array()) {
            for item in arr {
                if let (Some(addr), Some(path)) = (
                    parse_json_u64(item.get("address")),
                    item.get("path").and_then(|v| v.as_str()),
                ) {
                    images.push((addr, path.to_string()));
                }
            }
        }
        images.sort_by_key(|(a, _)| *a);
        Ok(Self {
            preferred_base,
            images,
        })
    }

    fn from_dyld_cache_file(path: &Path) -> Result<Self, String> {
        let data = std::fs::read(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if data.len() < 0x200 {
            return Err("dyld_shared_cache too small".into());
        }
        let u32_at = |off: usize| -> u32 {
            u32::from_le_bytes(data[off..off + 4].try_into().unwrap_or([0; 4]))
        };
        let u64_at = |off: usize| -> u64 {
            u64::from_le_bytes(data[off..off + 8].try_into().unwrap_or([0; 8]))
        };
        let img_off = u32_at(0x1c0) as usize;
        let img_cnt = u32_at(0x1c4) as usize;
        let mut images = Vec::with_capacity(img_cnt);
        for i in 0..img_cnt {
            let entry = img_off + i * 32;
            if entry + 32 > data.len() {
                break;
            }
            let addr = u64_at(entry);
            let path_off = u32_at(entry + 24) as usize;
            if path_off < data.len() {
                let end = data[path_off..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| path_off + p)
                    .unwrap_or(data.len());
                let p = String::from_utf8_lossy(&data[path_off..end]).into_owned();
                images.push((addr, p));
            }
        }
        images.sort_by_key(|(a, _)| *a);
        Ok(Self {
            preferred_base: 0x18000_0000,
            images,
        })
    }

    pub fn lookup_unslid(&self, unslid_va: u64) -> Option<(&str, u64, &str)> {
        if self.images.is_empty() {
            return None;
        }
        let idx = self.images.partition_point(|(a, _)| *a <= unslid_va);
        if idx == 0 {
            return None;
        }
        let (img_addr, img_path) = &self.images[idx - 1];
        let off = unslid_va.wrapping_sub(*img_addr);
        // Sanity cap: 64MB max offset inside a single image
        if off > 0x0400_0000 {
            return None;
        }
        let name = img_path.rsplit('/').next().unwrap_or(img_path.as_str());
        Some((name, off, img_path.as_str()))
    }

    pub fn format_addr(&self, runtime_addr: u64, cache_base: Option<u64>) -> String {
        if let Some(base) = cache_base {
            if runtime_addr >= base {
                let unslid = self.preferred_base.wrapping_add(runtime_addr - base);
                if let Some((name, off, _path)) = self.lookup_unslid(unslid) {
                    return format!("{runtime_addr:#x} -> {name} + {off:#x}");
                }
            }
        }
        // Also try treating as unslid VA directly
        if runtime_addr >= self.preferred_base {
            if let Some((name, off, _path)) = self.lookup_unslid(runtime_addr) {
                return format!("{runtime_addr:#x} -> {name} + {off:#x}");
            }
        }
        format!("{runtime_addr:#x} -> <unmapped>")
    }
}

fn default_cache_info_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join(".cache/harmonios/cache-info.json")
    } else {
        PathBuf::from("/tmp/harmonios-cache-info.json")
    }
}

fn parse_json_u64(v: Option<&serde_json::Value>) -> Option<u64> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(s) = v.as_str() {
        return parse_hex_or_dec(s);
    }
    None
}

pub fn parse_hex_or_dec(s: &str) -> Option<u64> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if t.chars().any(|c| matches!(c, 'a'..='f' | 'A'..='F')) {
        u64::from_str_radix(t, 16).ok()
    } else {
        t.parse::<u64>().ok()
    }
}

fn run_hdc_shell(device_opt: Option<&str>, cmd: &str) -> Result<String, String> {
    let mgr = DeviceManager::new()?;
    let device = mgr.resolve_device(device_opt)?;
    let out = Command::new(&mgr.hdc_path)
        .args(["-t", &device, "shell", cmd])
        .output()
        .map_err(|e| format!("hdc shell failed: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn fetch_cache_info_from_device(device_opt: Option<&str>) -> Option<String> {
    // Check common device paths via hdc shell (works when accessible) or guest shell
    let probe_cmd = "cat /data/local/tmp/cache-info.json 2>/dev/null";
    if let Ok(s) = run_hdc_shell(device_opt, probe_cmd) {
        if s.trim_start().starts_with('{') && s.contains("\"images\"") {
            return Some(s);
        }
    }
    None
}

pub fn lookup_pid_cache_base(device_opt: Option<&str>, pid: u32) -> Option<u64> {
    let cmd = format!("hilog -x | grep 'VPM ready pid={pid} ' | tail -n 1");
    let out = run_hdc_shell(device_opt, &cmd).ok()?;
    extract_kv_hex(&out, "cacheBase=")
}

fn extract_kv_hex(line: &str, key: &str) -> Option<u64> {
    let pos = line.find(key)?;
    let rest = &line[pos + key.len()..];
    let tok = rest.split(|c: char| c.is_whitespace() || c == ',' || c == ']').next()?;
    parse_hex_or_dec(tok)
}

fn extract_kv_str<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let pos = line.find(key)?;
    let rest = &line[pos + key.len()..];
    rest.split(|c: char| c.is_whitespace() || c == ',' || c == ']').next()
}

fn parse_probe_dump_bytes(dump: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for line in dump.lines() {
        let trimmed = line.trim();
        if trimmed.len() < 18 {
            continue;
        }
        // Format: `00000078b824da6c  1f 20 03 d5 ...  . ...`
        let Some((addr_part, rest)) = trimmed.split_once("  ") else {
            continue;
        };
        if addr_part.len() < 8 || !addr_part.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let hex_part = rest.split("  ").next().unwrap_or(rest);
        for tok in hex_part.split_whitespace() {
            if tok.len() == 2 {
                if let Ok(b) = u8::from_str_radix(tok, 16) {
                    bytes.push(b);
                }
            }
        }
    }
    bytes
}

fn disassemble_arm64_bytes(start_addr: u64, bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("no bytes to disassemble".into());
    }
    // Build a minimal 64-bit ARM64 Mach-O object file so `otool -tV` prints exact VAs.
    let n = bytes.len() as u64;
    let file_off: u64 = 32 + 72 + 80;
    let mut obj = Vec::with_capacity(file_off as usize + bytes.len());
    // mach_header_64
    obj.extend_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
    obj.extend_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
    obj.extend_from_slice(&0u32.to_le_bytes());
    obj.extend_from_slice(&1u32.to_le_bytes()); // MH_OBJECT
    obj.extend_from_slice(&1u32.to_le_bytes()); // ncmds
    obj.extend_from_slice(&(72u32 + 80u32).to_le_bytes()); // sizeofcmds
    obj.extend_from_slice(&0u32.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes());
    // LC_SEGMENT_64
    obj.extend_from_slice(&0x19u32.to_le_bytes());
    obj.extend_from_slice(&(72u32 + 80u32).to_le_bytes());
    let mut segname = [0u8; 16];
    segname[..6].copy_from_slice(b"__TEXT");
    obj.extend_from_slice(&segname);
    obj.extend_from_slice(&start_addr.to_le_bytes());
    obj.extend_from_slice(&n.to_le_bytes());
    obj.extend_from_slice(&file_off.to_le_bytes());
    obj.extend_from_slice(&n.to_le_bytes());
    obj.extend_from_slice(&7u32.to_le_bytes());
    obj.extend_from_slice(&5u32.to_le_bytes());
    obj.extend_from_slice(&1u32.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes());
    // section_64 (__text, __TEXT)
    let mut secname = [0u8; 16];
    secname[..6].copy_from_slice(b"__text");
    obj.extend_from_slice(&secname);
    obj.extend_from_slice(&segname);
    obj.extend_from_slice(&start_addr.to_le_bytes());
    obj.extend_from_slice(&n.to_le_bytes());
    obj.extend_from_slice(&(file_off as u32).to_le_bytes());
    obj.extend_from_slice(&2u32.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes());
    obj.extend_from_slice(&0x8000_0400u32.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes());
    obj.extend_from_slice(bytes);

    let tmp = std::env::temp_dir().join(format!("harmonios_disas_{}.o", std::process::id()));
    std::fs::write(&tmp, &obj).map_err(|e| format!("failed to write temp mach-o: {e}"))?;
    let out = Command::new("otool").args(["-tV"]).arg(&tmp).output();
    let _ = std::fs::remove_file(&tmp);
    match out {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => Err(format!(
            "otool failed: {}",
            String::from_utf8_lossy(&o.stderr)
        )),
        Err(e) => Err(format!("failed to invoke otool: {e}")),
    }
}

/// `harmonios probe disas [--device <addr>] <pid> <hex_addr> [bytes]`
pub fn cmd_probe_disas(device_opt: Option<&str>, args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err("usage: harmonios probe disas [--device <addr>] <pid> <hex_addr> [bytes]".into());
    }
    let pid: u32 = args[0]
        .parse()
        .map_err(|_| format!("invalid pid: {}", args[0]))?;
    let addr = parse_hex_or_dec(&args[1])
        .ok_or_else(|| format!("invalid hex address: {}", args[1]))?
        & !3u64;
    let len: usize = args
        .get(2)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(128)
        .clamp(4, 4096);

    let cache_base = lookup_pid_cache_base(device_opt, pid);
    if let Ok(map) = CacheImageMap::load_or_fetch(device_opt) {
        println!(
            "# pid={pid} cacheBase={} target: {}",
            cache_base
                .map(|b| format!("{b:#x}"))
                .unwrap_or_else(|| "?".into()),
            map.format_addr(addr, cache_base)
        );
    }

    let dump = shell::exec_shell_capture(device_opt, &format!("probe dump {pid} {addr:#x} {len}"))?;
    let bytes = parse_probe_dump_bytes(&dump);
    if bytes.is_empty() {
        return Err(format!("probe dump returned no bytes:\n{dump}"));
    }
    let disas = disassemble_arm64_bytes(addr, &bytes)?;
    print!("{disas}");
    Ok(())
}

/// `harmonios probe sym [--device <addr>] <pid> <hex_addr...>`
pub fn cmd_probe_sym(device_opt: Option<&str>, args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err("usage: harmonios probe sym [--device <addr>] <pid> <hex_addr...>".into());
    }
    let pid: u32 = args[0]
        .parse()
        .map_err(|_| format!("invalid pid: {}", args[0]))?;
    let map = CacheImageMap::load_or_fetch(device_opt)?;
    let cache_base = lookup_pid_cache_base(device_opt, pid);
    println!(
        "# pid={pid} preferredBase={:#x} cacheBase={}",
        map.preferred_base,
        cache_base
            .map(|b| format!("{b:#x}"))
            .unwrap_or_else(|| "unknown".into())
    );
    for spec in &args[1..] {
        if let Some(off_str) = spec.strip_prefix("c+").or_else(|| spec.strip_prefix("cache+")) {
            if let Some(off) = parse_hex_or_dec(off_str) {
                let unslid = map.preferred_base.wrapping_add(off);
                if let Some((name, img_off, path)) = map.lookup_unslid(unslid) {
                    println!("  {spec} -> {name} + {img_off:#x} ({path})");
                    continue;
                }
            }
        }
        if let Some(addr) = parse_hex_or_dec(spec) {
            println!("  {}", map.format_addr(addr, cache_base));
        } else {
            println!("  {spec} -> <invalid hex>");
        }
    }
    Ok(())
}

/// `harmonios probe crash [--device <addr>] [pid]`
pub fn cmd_probe_crash(device_opt: Option<&str>, args: &[String]) -> Result<(), String> {
    let filter_pid: Option<u32> = args.first().and_then(|s| s.parse::<u32>().ok());
    let log = run_hdc_shell(
        device_opt,
        "hilog -x | grep -E 'ProbeSignal entry:|Workqueue exit:|SimWorkqueue fault detail' | tail -n 60",
    )?;
    let lines: Vec<&str> = log.lines().collect();
    // Pick the last matching `SimWorkqueue fault detail` (or `Workqueue exit` / `ProbeSignal`)
    let mut chosen_idx = None;
    for (i, line) in lines.iter().enumerate().rev() {
        if let Some(pid) = filter_pid {
            if !line.contains(&format!("pid={pid} ")) && !line.contains(&format!("pid={pid}:")) {
                continue;
            }
        }
        if line.contains("SimWorkqueue fault detail") {
            chosen_idx = Some(i);
            break;
        }
    }
    let Some(idx) = chosen_idx else {
        // Fallback: print last ProbeSignal
        if let Some(sig) = lines.iter().rev().find(|l| l.contains("ProbeSignal entry:")) {
            println!("Latest ProbeSignal:\n  {sig}");
            return Ok(());
        }
        return Err("No crash/fault found in hilog".into());
    };

    let detail = lines[idx];
    let pid: u32 = extract_kv_str(detail, "pid=")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let exe = extract_kv_str(detail, "exe=").unwrap_or("?");
    let worker = extract_kv_str(detail, "worker=")
        .map(|s| s.trim_end_matches(':'))
        .unwrap_or("?");

    // Look back up to 2 lines for Workqueue exit / ProbeSignal entry
    let exit_line = (idx.saturating_sub(2)..idx)
        .rev()
        .map(|j| lines[j])
        .find(|l| l.contains("Workqueue exit:"));
    let sig_line = (idx.saturating_sub(3)..idx)
        .rev()
        .map(|j| lines[j])
        .find(|l| l.contains("ProbeSignal entry:"));

    let pc = sig_line
        .and_then(|l| extract_kv_hex(l, "pc="))
        .or_else(|| exit_line.and_then(|l| extract_kv_hex(l, "pc=")));
    let lr = sig_line
        .and_then(|l| extract_kv_hex(l, "lr="))
        .or_else(|| exit_line.and_then(|l| extract_kv_hex(l, "lr=")));
    let fault_addr = sig_line
        .and_then(|l| extract_kv_hex(l, "addr="))
        .or_else(|| exit_line.and_then(|l| extract_kv_hex(l, "address=")));
    let signo = sig_line
        .and_then(|l| extract_kv_str(l, "signo="))
        .or_else(|| exit_line.and_then(|l| extract_kv_str(l, "signal=")))
        .unwrap_or("?");

    let cache_base = if pid != 0 {
        lookup_pid_cache_base(device_opt, pid)
    } else {
        None
    };
    let map = CacheImageMap::load_or_fetch(device_opt).ok();
    let fmt = |a: u64| -> String {
        if let Some(ref m) = map {
            m.format_addr(a, cache_base)
        } else {
            format!("{a:#x}")
        }
    };

    println!("=== Crash Summary ===");
    println!(
        "pid={pid} exe={exe} worker={worker} signal={signo} addr={} cacheBase={}",
        fault_addr
            .map(|a| format!("{a:#x}"))
            .unwrap_or_else(|| "?".into()),
        cache_base
            .map(|b| format!("{b:#x}"))
            .unwrap_or_else(|| "?".into())
    );
    if let Some(p) = pc {
        println!("  pc: {}", fmt(p));
    }
    if let Some(l) = lr {
        println!("  lr: {}", fmt(l));
    }

    // Parse frames from `frames 0x... 0x... kevents`
    if let Some(fpos) = detail.find("frames ") {
        let rest = &detail[fpos + 7..];
        let frames_str = rest.split(" kevents").next().unwrap_or(rest);
        println!("Backtrace:");
        for (n, tok) in frames_str.split_whitespace().enumerate() {
            if let Some(a) = parse_hex_or_dec(tok) {
                println!("  #{n}: {}", fmt(a));
            }
        }
    }

    // Disassemble pc-0x20..pc+0x20 if pid is still alive
    if let (true, Some(p)) = (pid != 0, pc) {
        let start = p.saturating_sub(0x20) & !3u64;
        if let Ok(dump) =
            shell::exec_shell_capture(device_opt, &format!("probe dump {pid} {start:#x} 64"))
        {
            let bytes = parse_probe_dump_bytes(&dump);
            if !bytes.is_empty() {
                if let Ok(disas) = disassemble_arm64_bytes(start, &bytes) {
                    println!("Disassembly around pc={p:#x}:");
                    for line in disas.lines().skip(2) {
                        let marker = if line.starts_with(&format!("{p:016x}")) {
                            "=>"
                        } else {
                            "  "
                        };
                        println!("{marker} {line}");
                    }
                }
            }
        }
    }
    Ok(())
}
