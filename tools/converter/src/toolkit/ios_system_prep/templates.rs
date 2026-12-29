use super::super::{write_json, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use zip::write::FileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

// ============================================================================
// 1. Installer Template Slimmer, Version Stamper, & HAP Optimizer
//    (Replaces 100% of inline Python in `ohos-installer/scripts/package_installer.sh`)
// ============================================================================

pub fn slim_and_version_installer_templates(
    app_json5_path: &Path,
    state_path: &Path,
    tmpl_dir: &Path,
) -> Result<()> {
    let harmonios_hap = tmpl_dir.join("harmonios-unsigned.hap");
    let hmruntime_hsp = tmpl_dir.join("hmruntime-unsigned.hsp");
    let guest_hap = tmpl_dir.join("guest-shell-unsigned.hap");
    let ioscache_hsp = tmpl_dir.join("ioscache-shell-unsigned.hsp");

    // 1. Slim harmonios-unsigned.hap
    let before = fs::metadata(&harmonios_hap).map_err(|e| e.to_string())?.len();
    let tmp_slim = tmpl_dir.join("harmonios-unsigned.hap.slim");
    {
        let mut zin = ZipArchive::new(File::open(&harmonios_hap).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut zout = ZipWriter::new(File::create(&tmp_slim).map_err(|e| e.to_string())?);
        let drop_prefixes = [
            "resources/rawfile/target/",
            "resources/rawfile/sysroot/",
            "resources/rawfile/probes/",
            "libs/x86_64/",
        ];
        for i in 0..zin.len() {
            let mut entry = zin.by_index(i).map_err(|e| e.to_string())?;
            let name = entry.name().to_string();
            if entry.is_dir()
                || name == "ets/sourceMaps.map"
                || drop_prefixes.iter().any(|p| name.starts_with(p))
            {
                continue;
            }
            let mut raw = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
            let method = if name.ends_with(".so")
                || name.ends_with(".abc")
                || name == "resources.index"
            {
                CompressionMethod::Stored
            } else {
                CompressionMethod::Deflated
            };
            zout.start_file(&name, FileOptions::default().compression_method(method))
                .map_err(|e| e.to_string())?;
            zout.write_all(&raw).map_err(|e| e.to_string())?;
        }
        zout.finish().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp_slim, &harmonios_hap).map_err(|e| e.to_string())?;
    let after = fs::metadata(&harmonios_hap).map_err(|e| e.to_string())?.len();
    println!(
        "    slimmed harmonios-unsigned.hap: {:.2} MB -> {:.2} MB",
        before as f64 / 1048576.0,
        after as f64 / 1048576.0
    );

    // 2. Deterministic content hash of harmonios + hmruntime ignoring versionCode
    let mut h = Sha256::new();
    normalized_zip_hash(&mut h, "harmonios", &harmonios_hap)?;
    normalized_zip_hash(&mut h, "hmruntime", &hmruntime_hsp)?;
    let runtime_hash = format!("{:x}", h.finalize());

    // 3. Parse & bump versionCode in AppScope/app.json5 when runtimeHash changes
    let app_text = fs::read_to_string(app_json5_path).map_err(|e| e.to_string())?;
    let (mut vcode, num_start, num_end) = find_version_code_in_json5(&app_text)
        .ok_or_else(|| format!("versionCode not found in {}", app_json5_path.display()))?;

    let prev_hash = fs::read_to_string(state_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["runtimeHash"].as_str().map(ToOwned::to_owned))
        .unwrap_or_default();

    if !prev_hash.is_empty() && prev_hash != runtime_hash {
        vcode += 1;
        let mut updated = String::with_capacity(app_text.len() + 8);
        updated.push_str(&app_text[..num_start]);
        updated.push_str(&vcode.to_string());
        updated.push_str(&app_text[num_end..]);
        fs::write(app_json5_path, updated).map_err(|e| e.to_string())?;
        println!(
            "    runtime hash changed ({} -> {}), bumped vCode -> {vcode}",
            &prev_hash[..prev_hash.len().min(12)],
            &runtime_hash[..12]
        );
    } else if prev_hash.is_empty() {
        println!(
            "    recorded initial runtime hash {} at vCode {vcode}",
            &runtime_hash[..12]
        );
    } else {
        println!(
            "    runtime hash unchanged ({}), keeping vCode {vcode}",
            &runtime_hash[..12]
        );
    }

    write_json(
        state_path,
        &json!({
            "runtimeHash": runtime_hash,
            "versionCode": vcode,
        }),
    )?;

    // 4. Stamp authoritative versionCode into all 4 templates
    for zp in [&harmonios_hap, &hmruntime_hsp, &guest_hap, &ioscache_hsp] {
        stamp_template_vcode(zp, vcode)?;
    }
    Ok(())
}

pub(super) fn find_version_code_in_json5(text: &str) -> Option<(u32, usize, usize)> {
    let key = "\"versionCode\"";
    let kpos = text.find(key)? + key.len();
    let rest = &text[kpos..];
    let colon = rest.find(':')? + 1;
    let after_colon = &rest[colon..];
    let digits_rel = after_colon.find(|c: char| c.is_ascii_digit())?;
    let start = kpos + colon + digits_rel;
    let end = text[start..]
        .find(|c: char| !c.is_ascii_digit())
        .map(|off| start + off)
        .unwrap_or(text.len());
    let vc = text[start..end].parse::<u32>().ok()?;
    Some((vc, start, end))
}

pub(super) fn normalized_zip_hash(h: &mut Sha256, label: &str, zpath: &Path) -> Result<()> {
    h.update(label.as_bytes());
    let mut z =
        ZipArchive::new(File::open(zpath).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let mut names: Vec<String> = (0..z.len())
        .filter_map(|i| z.by_index(i).ok().map(|e| e.name().to_string()))
        .filter(|n| !n.ends_with('/'))
        .collect();
    names.sort();
    for name in names {
        let mut entry = z.by_name(&name).map_err(|e| e.to_string())?;
        let mut raw = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        if name == "module.json" {
            if let Ok(mut obj) = serde_json::from_slice::<Value>(&raw) {
                if obj["app"].is_object() {
                    obj["app"]["versionCode"] = json!(0);
                }
                // serde_json::Value with default Map (BTreeMap) serializes deterministically sorted keys
                if let Ok(canon) = serde_json::to_vec(&obj) {
                    raw = canon;
                }
            }
        } else if name == "pack.info" {
            if let Ok(mut obj) = serde_json::from_slice::<Value>(&raw) {
                if obj["summary"]["app"]["version"].is_object() {
                    obj["summary"]["app"]["version"]["code"] = json!(0);
                }
                if let Ok(canon) = serde_json::to_vec(&obj) {
                    raw = canon;
                }
            }
        }
        h.update(name.as_bytes());
        h.update(Sha256::digest(&raw));
    }
    Ok(())
}

pub(super) fn stamp_template_vcode(zpath: &Path, vc: u32) -> Result<()> {
    if !zpath.is_file() {
        return Ok(());
    }
    let need_patch = {
        let mut zin = ZipArchive::new(File::open(zpath).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut patch = false;
        if let Ok(mut mf) = zin.by_name("module.json") {
            let mut s = String::new();
            let _ = mf.read_to_string(&mut s);
            if let Ok(mj) = serde_json::from_str::<Value>(&s) {
                if mj["app"]["versionCode"].as_u64() != Some(vc as u64) {
                    patch = true;
                }
            }
        }
        patch
    };
    if !need_patch {
        return Ok(());
    }
    let tmp = zpath.with_extension("vc_tmp");
    {
        let mut zin = ZipArchive::new(File::open(zpath).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut zout = ZipWriter::new(File::create(&tmp).map_err(|e| e.to_string())?);
        for i in 0..zin.len() {
            let mut entry = zin.by_index(i).map_err(|e| e.to_string())?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().to_string();
            if name != "module.json" && name != "pack.info" {
                zout.raw_copy_file(entry).map_err(|e| e.to_string())?;
                continue;
            }
            let method = entry.compression();
            let mut raw = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
            if name == "module.json" {
                let mut obj: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                if obj["app"].is_object() {
                    obj["app"]["versionCode"] = json!(vc);
                }
                raw = serde_json::to_vec(&obj).map_err(|e| e.to_string())?;
            } else {
                let mut obj: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                if obj["summary"]["app"]["version"].is_object() {
                    obj["summary"]["app"]["version"]["code"] = json!(vc);
                }
                raw = serde_json::to_vec(&obj).map_err(|e| e.to_string())?;
            }
            zout.start_file(&name, FileOptions::default().compression_method(method))
                .map_err(|e| e.to_string())?;
            zout.write_all(&raw).map_err(|e| e.to_string())?;
        }
        zout.finish().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, zpath).map_err(|e| e.to_string())?;
    if let Some(fname) = zpath.file_name().and_then(|n| n.to_str()) {
        println!("    stamped vCode {vc} -> {fname}");
    }
    Ok(())
}

pub fn optimize_installer_hap(hap_path: &Path) -> Result<()> {
    let before = fs::metadata(hap_path).map_err(|e| e.to_string())?.len();
    let level: i32 = std::env::var("HM_HAP_COMPRESS_LEVEL")
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1)
        .clamp(1, 9);
    let tmp = hap_path.with_extension("opt_tmp");
    {
        let mut zin = ZipArchive::new(File::open(hap_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut zout = ZipWriter::new(File::create(&tmp).map_err(|e| e.to_string())?);
        for i in 0..zin.len() {
            let mut entry = zin.by_index(i).map_err(|e| e.to_string())?;
            let name = entry.name().to_string();
            if entry.is_dir() || name == "ets/sourceMaps.map" {
                continue;
            }
            let mut raw = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
            let opts = if name == "resources.index"
                || name.ends_with(".abc")
                || name.ends_with(".png")
            {
                FileOptions::default().compression_method(CompressionMethod::Stored)
            } else {
                FileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .compression_level(Some(level))
            };
            zout.start_file(&name, opts).map_err(|e| e.to_string())?;
            zout.write_all(&raw).map_err(|e| e.to_string())?;
        }
        zout.finish().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, hap_path).map_err(|e| e.to_string())?;
    let after = fs::metadata(hap_path).map_err(|e| e.to_string())?.len();
    println!(
        "    compressed installer HAP: {:.2} MB -> {:.2} MB",
        before as f64 / 1048576.0,
        after as f64 / 1048576.0
    );
    Ok(())
}

