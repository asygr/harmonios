use super::super::{cache, ipsw_fs, Result};
use super::config::REGISTRY_VERSION_PHONE;
use harmonios_format::iokit_registry::{
    build_registry, identity_for_device_tree, parse_device_tree, parse_im4p_payload,
    serialize_os_binary,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

// ============================================================================
// 2. `dyld_shared_cache_arm64e.symbols` Resolver for `QuartzCore`
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuartzCorePatchSpec {
    pub cache_uuid: String,
    pub accel_renderer_addr: u64,
    pub sw_renderer_addr: u64,
    pub metal_context_create_addr: u64,
    pub branch_word: u32,
}

pub(super) fn arm64_unconditional_branch(from: u64, to: u64) -> Result<u32> {
    let diff = (to as i64) - (from as i64);
    if (diff & 3) != 0 {
        return Err(format!("unaligned branch target {from:#x} -> {to:#x}"));
    }
    let imm26 = diff >> 2;
    if !(-(1 << 25)..(1 << 25)).contains(&imm26) {
        return Err(format!(
            "branch distance out of 128 MiB range ({from:#x} -> {to:#x})"
        ));
    }
    Ok(0x1400_0000 | ((imm26 as u32) & 0x03ff_ffff))
}

/// Read local symbols for a specific cached dylib (`dylib_vm_offset` from `preferred_base`
/// or `dylib_file_offset` in primary cache) from a `dyld_shared_cache_arm64e.symbols` stream.
pub(super) fn lookup_local_symbols_in_stream<R: Read + Seek>(
    sym_stream: &mut R,
    stream_len: u64,
    dylib_vm_offset: u64,
    dylib_file_offset: u64,
    wanted: &[&str],
) -> Result<BTreeMap<String, u64>> {
    let mut hdr = [0u8; 0x80];
    sym_stream.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    sym_stream.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    if !hdr.starts_with(b"dyld_v1") {
        return Err("invalid .symbols dyld_v1 header".into());
    }
    let local_off = u64::from_le_bytes(hdr[0x48..0x50].try_into().unwrap());
    let local_size = u64::from_le_bytes(hdr[0x50..0x58].try_into().unwrap());
    if local_off == 0 || local_size < 24 || local_off + 24 > stream_len {
        return Err("missing localSymbolsInfo in .symbols file".into());
    }

    let mut lhdr = [0u8; 24];
    sym_stream
        .seek(SeekFrom::Start(local_off))
        .map_err(|e| e.to_string())?;
    sym_stream.read_exact(&mut lhdr).map_err(|e| e.to_string())?;
    let nlist_off = u32::from_le_bytes(lhdr[0..4].try_into().unwrap()) as u64;
    let nlist_count = u32::from_le_bytes(lhdr[4..8].try_into().unwrap()) as u64;
    let strings_off = u32::from_le_bytes(lhdr[8..12].try_into().unwrap()) as u64;
    let strings_size = u32::from_le_bytes(lhdr[12..16].try_into().unwrap()) as u64;
    let entries_off = u32::from_le_bytes(lhdr[16..20].try_into().unwrap()) as u64;
    let entries_count = u32::from_le_bytes(lhdr[20..24].try_into().unwrap()) as usize;

    if entries_count == 0 || entries_count > 100_000 {
        return Err(format!("unexpected local symbol entriesCount={entries_count}"));
    }

    // Modern dyld uses 16-byte `dyld_cache_local_symbols_entry_64` { u64 dylibOffset; u32 nlistStartIndex; u32 nlistCount }.
    let entries_abs = local_off + entries_off;
    let entries_bytes_64 = entries_count * 16;
    sym_stream
        .seek(SeekFrom::Start(entries_abs))
        .map_err(|e| e.to_string())?;
    let mut entries_buf = vec![0u8; entries_bytes_64];
    sym_stream
        .read_exact(&mut entries_buf)
        .map_err(|e| e.to_string())?;

    let mut target_range: Option<(u64, u64)> = None;
    for chunk in entries_buf.as_chunks::<16>().0 {
        let doff = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let start_idx = u32::from_le_bytes(chunk[8..12].try_into().unwrap()) as u64;
        let count = u32::from_le_bytes(chunk[12..16].try_into().unwrap()) as u64;
        if (doff == dylib_vm_offset || doff == dylib_file_offset)
            && start_idx + count <= nlist_count
        {
            target_range = Some((start_idx, count));
            break;
        }
    }

    let (start_idx, count) =
        target_range.ok_or("QuartzCore dylib entry not found in .symbols table")?;
    let nlist_abs = local_off + nlist_off + start_idx * 16;
    let mut nlists = vec![0u8; (count as usize) * 16];
    sym_stream
        .seek(SeekFrom::Start(nlist_abs))
        .map_err(|e| e.to_string())?;
    sym_stream
        .read_exact(&mut nlists)
        .map_err(|e| e.to_string())?;

    let strings_abs = local_off + strings_off;
    let mut found = BTreeMap::new();
    let wanted_set: BTreeSet<&str> = wanted.iter().copied().collect();

    // Group string offsets for only the `count` nlists of QuartzCore so we avoid reading
    // the entire ~200 MB strings pool when streaming from disk.
    let mut min_strx = u64::MAX;
    let mut max_strx = 0u64;
    for nl in nlists.as_chunks::<16>().0 {
        let strx = u32::from_le_bytes(nl[0..4].try_into().unwrap()) as u64;
        if strx < strings_size {
            min_strx = min_strx.min(strx);
            max_strx = max_strx.max(strx);
        }
    }
    if min_strx <= max_strx {
        let span_end = (max_strx + 512).min(strings_size);
        let span_len = (span_end - min_strx) as usize;
        if span_len <= 64 * 1024 * 1024 {
            let mut sbuf = vec![0u8; span_len];
            sym_stream
                .seek(SeekFrom::Start(strings_abs + min_strx))
                .map_err(|e| e.to_string())?;
            sym_stream.read_exact(&mut sbuf).map_err(|e| e.to_string())?;
            for nl in nlists.as_chunks::<16>().0 {
                let strx = u32::from_le_bytes(nl[0..4].try_into().unwrap()) as u64;
                let n_value = u64::from_le_bytes(nl[8..16].try_into().unwrap());
                if n_value == 0 || strx < min_strx || strx >= span_end {
                    continue;
                }
                let rel = (strx - min_strx) as usize;
                let slice = &sbuf[rel..];
                let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                if let Ok(name) = std::str::from_utf8(&slice[..nul]) {
                    if wanted_set.contains(name) {
                        found.insert(name.to_string(), n_value);
                        if found.len() == wanted_set.len() {
                            return Ok(found);
                        }
                    }
                }
            }
            return Ok(found);
        }
    }

    // Fallback per-entry read if strings are non-contiguous across >64 MiB
    let mut name_buf = [0u8; 256];
    for nl in nlists.as_chunks::<16>().0 {
        let strx = u32::from_le_bytes(nl[0..4].try_into().unwrap()) as u64;
        let n_value = u64::from_le_bytes(nl[8..16].try_into().unwrap());
        if n_value == 0 || strx >= strings_size {
            continue;
        }
        let avail = ((strings_size - strx) as usize).min(name_buf.len());
        sym_stream
            .seek(SeekFrom::Start(strings_abs + strx))
            .map_err(|e| e.to_string())?;
        sym_stream
            .read_exact(&mut name_buf[..avail])
            .map_err(|e| e.to_string())?;
        let nul = name_buf[..avail]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(avail);
        if let Ok(name) = std::str::from_utf8(&name_buf[..nul]) {
            if wanted_set.contains(name) {
                found.insert(name.to_string(), n_value);
                if found.len() == wanted_set.len() {
                    break;
                }
            }
        }
    }
    Ok(found)
}

/// Dynamically resolve `QuartzCore`'s `CA::WindowServer::AccelServer::renderer()`,
/// `CA::WindowServer::Server::sw_renderer()`, and `CAMetalContextCreate()` for any
/// iOS `dyld_shared_cache_arm64e`, reading `.symbols` either beside `primary_cache`
/// or directly inside a Cryptex APFS `.dmg`.
pub fn resolve_quartzcore_windowserver_patches(
    primary_cache: &Path,
    cryptex_dmg: Option<&Path>,
) -> Result<QuartzCorePatchSpec> {
    let mut reader = match cryptex_dmg.filter(|p| p.is_file()) {
        Some(dmg) => Some(ipsw_fs::ApfsReader::open(dmg)?),
        None => None,
    };
    resolve_quartzcore_windowserver_patches_with_reader(primary_cache, reader.as_mut())
}

pub fn resolve_quartzcore_windowserver_patches_with_reader(
    primary_cache: &Path,
    cryptex_reader: Option<&mut ipsw_fs::ApfsReader>,
) -> Result<QuartzCorePatchSpec> {
    const QC_PATH: &str = "/System/Library/Frameworks/QuartzCore.framework/QuartzCore";
    const SYM_ACCEL: &str = "__ZN2CA12WindowServer11AccelServer8rendererEv";
    const SYM_SW: &str = "__ZN2CA12WindowServer6Server11sw_rendererEv";
    const SYM_METAL_CTX: &str = "_CAMetalContextCreate";

    let c = cache::load(primary_cache)?;
    let cache_uuid = c.files[0].uuid.clone();
    if cache_uuid == "55c72a0a0bfa3cd1b18ca83ff3411ac3" {
        return Ok(QuartzCorePatchSpec {
            cache_uuid,
            accel_renderer_addr: 0x0001_8440_FA38,
            sw_renderer_addr: 0x0001_8477_654C,
            metal_context_create_addr: 0x0001_847B_D61C,
            branch_word: 0x140D_9AC5,
        });
    }
    if cache_uuid == "5d2c3c24243038ad87c8de1e45cab89c" {
        return Ok(QuartzCorePatchSpec {
            cache_uuid,
            accel_renderer_addr: 0x0001_83AC_A964,
            sw_renderer_addr: 0x0001_83DB_7730,
            metal_context_create_addr: 0x0001_83E0_8B14,
            branch_word: 0x140B_B373,
        });
    }
    let qc_img =
        cache::find_image(&c, QC_PATH).ok_or("QuartzCore not found in dyld_shared_cache")?;
    let dylib_vm_off = qc_img.address - c.preferred_base;
    let (_, _, dylib_file_off) = cache::location(&c, qc_img.address, 32)?;

    let sym_path = primary_cache.with_extension("symbols");
    let mut extracted_temp_sym = false;
    if !sym_path.is_file() {
        if let Some(reader) = cryptex_reader {
            let tmp_sym = primary_cache.with_extension("symbols.tmp");
            let mut extracted = false;
            let base_name = primary_cache
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("dyld_shared_cache_arm64e");
            let sym_name = format!("{base_name}.symbols");
            let dir_candidates = [
                "System/Library/Caches/com.apple.dyld",
                "System/Cryptexes/OS/System/Library/Caches/com.apple.dyld",
            ];
            let mut seen_entries: Vec<String> = Vec::new();
            for vol_idx in 0..reader.volumes().len() {
                for dir in dir_candidates {
                    let exact = format!("{dir}/{sym_name}");
                    if reader.extract_file_to_path(vol_idx, &exact, &tmp_sym)? {
                        extracted = true;
                        break;
                    }
                    if let Ok(Some(entries)) = reader.list_dir(vol_idx, dir) {
                        for entry in entries {
                            seen_entries.push(format!("v{vol_idx}:{dir}/{}", entry.name));
                            if entry.name.ends_with(".symbols") {
                                let found_rel = format!("{dir}/{}", entry.name);
                                if reader.extract_file_to_path(vol_idx, &found_rel, &tmp_sym)? {
                                    extracted = true;
                                    break;
                                }
                            }
                        }
                    }
                    if extracted {
                        break;
                    }
                }
                if extracted {
                    break;
                }
            }
            if !extracted {
                let sample = if seen_entries.is_empty() {
                    "none".to_string()
                } else {
                    seen_entries.into_iter().take(12).collect::<Vec<_>>().join(", ")
                };
                return Err(format!(
                    "dyld_shared_cache_arm64e.symbols not found in Cryptex DMG (base={base_name}, vols={}, seen=[{sample}])",
                    reader.volumes().len()
                ));
            }
            fs::rename(&tmp_sym, &sym_path).map_err(|e| e.to_string())?;
            extracted_temp_sym = true;
        } else {
            return Err(
                "missing dyld_shared_cache_arm64e.symbols (pass Cryptex DMG or keep .symbols)"
                    .into(),
            );
        }
    }

    let mut f = File::open(&sym_path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let local_syms_res = lookup_local_symbols_in_stream(
        &mut f,
        len,
        dylib_vm_off,
        dylib_file_off,
        &[SYM_ACCEL, SYM_SW, SYM_METAL_CTX],
    );
    drop(f);
    if extracted_temp_sym {
        let _ = fs::remove_file(&sym_path);
    }
    let local_syms = local_syms_res?;

    let accel_renderer_addr = *local_syms
        .get(SYM_ACCEL)
        .ok_or("failed to resolve CA::WindowServer::AccelServer::renderer()")?;
    let sw_renderer_addr = *local_syms
        .get(SYM_SW)
        .ok_or("failed to resolve CA::WindowServer::Server::sw_renderer()")?;
    let metal_context_create_addr = match local_syms.get(SYM_METAL_CTX).copied() {
        Some(addr) => addr,
        None => c.preferred_base + cache::code_export(&c, QC_PATH, SYM_METAL_CTX)?,
    };
    let branch_word = arm64_unconditional_branch(accel_renderer_addr, sw_renderer_addr)?;

    Ok(QuartzCorePatchSpec {
        cache_uuid,
        accel_renderer_addr,
        sw_renderer_addr,
        metal_context_create_addr,
        branch_word,
    })
}

// ============================================================================
// 3. IOKit Registry (`DeviceTree.*.im4p` -> `registry.bin` + `identity`),
//    Data Volume (`/private/var`), Synthetic APFS Disk, & `launchd.plist` Pruner
// ============================================================================

pub fn decode_device_tree_bytes(raw: &[u8]) -> Result<Vec<u8>> {
    if !raw.is_empty() && raw[0] == 0x30 {
        let (payload, is_lzfse) = parse_im4p_payload(raw)?;
        if is_lzfse {
            let mut decoded = Vec::new();
            lzfse_rust::decode_bytes(payload, &mut decoded)
                .map_err(|e| format!("LZFSE decode DeviceTree IM4P failed: {e:?}"))?;
            if decoded.is_empty() {
                return Err("LZFSE decode of DeviceTree IM4P produced empty output".into());
            }
            return Ok(decoded);
        }
        return Ok(payload.to_vec());
    }
    Ok(raw.to_vec())
}

pub fn install_iokit_registry_to_root(raw_im4p_or_dt: &[u8], ios_root: &Path) -> Result<PathBuf> {
    let dt_bytes = decode_device_tree_bytes(raw_im4p_or_dt)?;
    let dt = parse_device_tree(&dt_bytes)?;
    let include_camera = ios_root
        .join("System/Library/MediaCapture/ISP.mediacapture")
        .is_file();
    let reg = build_registry(&dt, include_camera);
    let bin = serialize_os_binary(&reg.to_os_value());

    let reg_dir = ios_root.join("System/Library/Caches/harmonios");
    fs::create_dir_all(&reg_dir).map_err(|e| e.to_string())?;
    fs::write(reg_dir.join("DeviceTree"), raw_im4p_or_dt).map_err(|e| e.to_string())?;

    let sys_ver_path = ios_root.join("System/Library/CoreServices/SystemVersion.plist");
    let sys_ver_pair = plist::Value::from_file(&sys_ver_path)
        .ok()
        .and_then(|v| {
            let d = v.into_dictionary()?;
            let ver = d.get("ProductVersion")?.as_string()?.to_string();
            let bld = d.get("ProductBuildVersion")?.as_string()?.to_string();
            Some((ver, bld))
        });
    let id_ref = sys_ver_pair
        .as_ref()
        .map(|(v, b)| (v.as_str(), b.as_str()));
    let id_path = reg_dir.join("identity");
    if let Some(id_text) = identity_for_device_tree(&dt, id_ref) {
        fs::write(&id_path, id_text).map_err(|e| e.to_string())?;
    } else {
        let _ = fs::remove_file(&id_path);
    }

    let reg_path = reg_dir.join("registry.bin");
    fs::write(&reg_path, &bin).map_err(|e| e.to_string())?;
    fs::write(reg_dir.join("registry.version"), REGISTRY_VERSION_PHONE)
        .map_err(|e| e.to_string())?;
    Ok(reg_path)
}

/// Synthesize a valid minimal `NXSB` + `APSB` APFS container header at `disks/disk0s1`
/// beside `ios_root` so boot-time raw superblock checks (`fsck_apfs` / `apfs_iosd`) pass
/// without invoking any external guest tool.
pub(super) fn write_synthetic_apfs_disk(ios_root: &Path) -> Result<()> {
    let parent = ios_root.parent().unwrap_or(ios_root);
    let disks_dir = parent.join("disks");
    fs::create_dir_all(&disks_dir).map_err(|e| e.to_string())?;
    let disk_path = disks_dir.join("disk0s1");
    if fs::metadata(&disk_path).map(|m| m.len() >= 32768).unwrap_or(false) {
        return Ok(());
    }

    const BS: usize = 4096;
    const BTNODE_ROOT: u16 = 0x0001;
    const BTNODE_LEAF: u16 = 0x0002;
    const BTNODE_FIXED_KV_SIZE: u16 = 0x0004;

    let mut img = vec![0u8; BS * 8];
    let stamp_cksum = |img: &mut [u8], paddr: usize| {
        let b = &mut img[paddr * BS..(paddr + 1) * BS];
        let cksum = ipsw_fs::apfs::fletcher::fletcher64(&b[8..]);
        b[0..8].copy_from_slice(&cksum.to_le_bytes());
    };
    let write_omap_leaf = |img: &mut [u8], paddr: usize, entries: &[(u64, u64)]| {
        let b = &mut img[paddr * BS..(paddr + 1) * BS];
        b[32..34].copy_from_slice(&(BTNODE_ROOT | BTNODE_LEAF | BTNODE_FIXED_KV_SIZE).to_le_bytes());
        b[36..40].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        let toc_len = entries.len() * 4;
        b[42..44].copy_from_slice(&(toc_len as u16).to_le_bytes());
        let key_base = 56 + toc_len;
        let val_end = BS - 40;
        b[val_end + 4..val_end + 8].copy_from_slice(&4096u32.to_le_bytes());
        b[val_end + 8..val_end + 12].copy_from_slice(&16u32.to_le_bytes());
        b[val_end + 12..val_end + 16].copy_from_slice(&16u32.to_le_bytes());
        for (i, &(oid, phys)) in entries.iter().enumerate() {
            let k_off = i * 16;
            let v_off = (i + 1) * 16;
            b[56 + i * 4..56 + i * 4 + 2].copy_from_slice(&(k_off as u16).to_le_bytes());
            b[56 + i * 4 + 2..56 + i * 4 + 4].copy_from_slice(&(v_off as u16).to_le_bytes());
            b[key_base + k_off..key_base + k_off + 8].copy_from_slice(&oid.to_le_bytes());
            b[key_base + k_off + 8..key_base + k_off + 16].copy_from_slice(&1u64.to_le_bytes());
            let vs = val_end - v_off;
            b[vs + 4..vs + 8].copy_from_slice(&4096u32.to_le_bytes());
            b[vs + 8..vs + 16].copy_from_slice(&phys.to_le_bytes());
        }
    };

    // Block 0: NXSB superblock
    img[8..16].copy_from_slice(&1u64.to_le_bytes()); // o_oid = 1
    img[16..24].copy_from_slice(&1u64.to_le_bytes()); // o_xid = 1
    img[24..28].copy_from_slice(&0x8000_0001u32.to_le_bytes()); // OBJECT_TYPE_NX_SUPERBLOCK | EPHEMERAL
    img[32..36].copy_from_slice(b"NXSB");
    img[36..40].copy_from_slice(&4096u32.to_le_bytes());
    img[40..48].copy_from_slice(&33_554_432u64.to_le_bytes()); // 128 GiB in 4 KiB blocks
    img[160..168].copy_from_slice(&1u64.to_le_bytes()); // nx_omap_oid = block 1
    img[180..184].copy_from_slice(&1u32.to_le_bytes()); // nx_max_file_systems = 1
    img[184..192].copy_from_slice(&100u64.to_le_bytes()); // nx_fs_oid[0] = 100
    stamp_cksum(&mut img, 0);

    // Block 1: Container omap -> block 2
    img[BS + 24..BS + 28].copy_from_slice(&0x4000_000bu32.to_le_bytes());
    img[BS + 48..BS + 56].copy_from_slice(&2u64.to_le_bytes());
    stamp_cksum(&mut img, 1);

    // Block 2: Container omap B-tree: oid 100 -> block 3
    img[2 * BS + 24..2 * BS + 28].copy_from_slice(&0x4000_0002u32.to_le_bytes());
    write_omap_leaf(&mut img, 2, &[(100, 3)]);
    stamp_cksum(&mut img, 2);

    // Block 3: APSB System volume superblock
    let voff = 3 * BS;
    img[voff + 8..voff + 16].copy_from_slice(&100u64.to_le_bytes());
    img[voff + 16..voff + 24].copy_from_slice(&1u64.to_le_bytes());
    img[voff + 24..voff + 28].copy_from_slice(&0x0du32.to_le_bytes());
    img[voff + 32..voff + 36].copy_from_slice(b"APSB");
    img[voff + 128..voff + 136].copy_from_slice(&4u64.to_le_bytes());
    img[voff + 136..voff + 144].copy_from_slice(&200u64.to_le_bytes());
    img[voff + 704..voff + 710].copy_from_slice(b"System");
    stamp_cksum(&mut img, 3);

    // Block 4 & 5: Volume omap -> empty catalog root leaf at block 6
    img[4 * BS + 24..4 * BS + 28].copy_from_slice(&0x4000_000bu32.to_le_bytes());
    img[4 * BS + 48..4 * BS + 56].copy_from_slice(&5u64.to_le_bytes());
    stamp_cksum(&mut img, 4);

    img[5 * BS + 24..5 * BS + 28].copy_from_slice(&0x4000_0002u32.to_le_bytes());
    write_omap_leaf(&mut img, 5, &[(200, 6)]);
    stamp_cksum(&mut img, 5);

    img[6 * BS + 24..6 * BS + 28].copy_from_slice(&0x02u32.to_le_bytes());
    img[6 * BS + 32..6 * BS + 34].copy_from_slice(&(BTNODE_ROOT | BTNODE_LEAF).to_le_bytes());
    img[6 * BS + BS - 36..6 * BS + BS - 32].copy_from_slice(&4096u32.to_le_bytes());
    stamp_cksum(&mut img, 6);

    fs::write(&disk_path, &img).map_err(|e| e.to_string())?;
    let embedded_disk_dir = ios_root.join(".sim_disks");
    fs::create_dir_all(&embedded_disk_dir).map_err(|e| e.to_string())?;
    fs::write(embedded_disk_dir.join("disk0s1"), &img).map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) fn write_xml_plist(path: &Path, dict: plist::Dictionary) -> Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    plist::Value::Dictionary(dict)
        .to_file_xml(path)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

