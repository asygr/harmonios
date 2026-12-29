use super::super::{ipsw_fs, Result};
use super::config::{
    ends_with_ignore_ascii_case, max_bytes_for_rootfs_entry, rel_matches_prefix,
    should_skip_rootfs_entry, write_rootfs_extract_stamp, ROOTFS_MANIFEST_FILE,
};
use super::launchd_staging::pac_strip_simulator_standalone_plugins;
use super::tar_shard::{RootfsShardCallback, StreamingTarShardWriter};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

/// Result of an incremental rootfs delta extraction from an IPSW.
#[derive(Clone, Debug, Default)]
pub struct IncrementalRootfsResult {
    pub files: usize,
    pub symlinks: usize,
    pub bytes: u64,
    pub manifest_entries: usize,
}

pub(super) fn load_rootfs_manifest(sysroot_dir: &Path) -> Option<std::collections::HashSet<String>> {
    let path = sysroot_dir.join(ROOTFS_MANIFEST_FILE);
    let raw = fs::read_to_string(&path).ok()?;
    let mut set = std::collections::HashSet::with_capacity(raw.lines().count());
    for line in raw.lines() {
        let rel = line.trim();
        if !rel.is_empty() {
            set.insert(rel.to_string());
        }
    }
    if set.is_empty() {
        None
    } else {
        Some(set)
    }
}

pub(super) fn save_rootfs_manifest(
    sysroot_dir: &Path,
    entries: &std::collections::HashSet<String>,
) -> Result<()> {
    use std::io::Write as _;
    fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    let path = sysroot_dir.join(ROOTFS_MANIFEST_FILE);
    let mut sorted: Vec<&str> = entries.iter().map(|s| s.as_str()).collect();
    sorted.sort_unstable();
    let mut out = std::io::BufWriter::new(
        File::create(&path).map_err(|e| format!("create rootfs manifest: {e}"))?,
    );
    for rel in sorted {
        out.write_all(rel.as_bytes())
            .and_then(|_| out.write_all(b"\n"))
            .map_err(|e| format!("write rootfs manifest: {e}"))?;
    }
    out.flush().map_err(|e| format!("flush rootfs manifest: {e}"))
}

/// Stream relative paths under `ios_root` straight into `.rootfs_manifest.tsv`
/// using O(depth) memory (no 250k-entry `HashSet<String>` in RAM).
pub(super) fn save_rootfs_manifest_from_dir(sysroot_dir: &Path, ios_root: &Path) {
    use std::io::Write as _;
    if fs::create_dir_all(sysroot_dir).is_err() {
        return;
    }
    let final_path = sysroot_dir.join(ROOTFS_MANIFEST_FILE);
    let tmp_path = sysroot_dir.join(format!("{ROOTFS_MANIFEST_FILE}.tmp"));
    let Ok(file) = File::create(&tmp_path) else {
        return;
    };
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, file);
    let mut count = 0usize;
    let mut stack = vec![(ios_root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for item in rd.flatten() {
            let name = item.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let rel = if prefix.is_empty() {
                name_str.to_string()
            } else {
                format!("{prefix}/{name_str}")
            };
            let Ok(meta) = fs::symlink_metadata(item.path()) else {
                continue;
            };
            if meta.is_dir() {
                stack.push((item.path(), rel));
            } else if out
                .write_all(rel.as_bytes())
                .and_then(|_| out.write_all(b"\n"))
                .is_ok()
            {
                count += 1;
            }
        }
    }
    if count > 0 && out.flush().is_ok() {
        ipsw_fs::drop_file_page_cache(out.get_ref());
        drop(out);
        let _ = fs::rename(&tmp_path, &final_path);
    } else {
        drop(out);
        let _ = fs::remove_file(&tmp_path);
    }
}

pub(super) fn is_newly_allowed_since_v3(guest_rel: &str, name: &str) -> bool {
    let trimmed = guest_rel.trim_start_matches('/');
    let rel = trimmed
        .strip_prefix("System/Cryptexes/OS/")
        .unwrap_or(trimmed);
    if rel_matches_prefix(rel, "Library/Wallpaper")
        || rel_matches_prefix(rel, "System/Library/ExtensionKit/Extensions")
        || rel_matches_prefix(rel, "System/Library/PrivateFrameworks/PlugInKitDaemon.framework")
    {
        return true;
    }
    if ends_with_ignore_ascii_case(name, ".metallib") {
        return true;
    }
    ends_with_ignore_ascii_case(name, ".car")
        && [
            "System/Library/PrivateFrameworks/CoreMaterial.framework",
            "System/Library/PrivateFrameworks/MaterialKit.framework",
            "System/Library/PrivateFrameworks/CoverSheet.framework",
            "System/Library/PrivateFrameworks/PosterBoard.framework",
            "System/Library/PrivateFrameworks/PosterKit.framework",
            "System/Library/PrivateFrameworks/PosterBoardUI.framework",
            "System/Library/PrivateFrameworks/PosterBoardUIServices.framework",
            "System/Library/PrivateFrameworks/PosterBoardServices.framework",
            "System/Library/PrivateFrameworks/PosterFoundation.framework",
        ]
        .iter()
        .any(|p| rel_matches_prefix(rel, p))
}

/// Incrementally extract only newly added or newly unblocked RootFS/SystemOS
/// entries from an IPSW into `delta_out_dir/ios-root`, without rebuilding
/// `libhm_ioscache.so`, `cache-data.pack`, or `iossystm.hsp`.
pub fn extract_incremental_rootfs_from_ipsw(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    delta_out_dir: &Path,
    device_rootfs_version: Option<&str>,
) -> Result<IncrementalRootfsResult> {
    fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(delta_out_dir).map_err(|e| e.to_string())?;
    let ios_root = delta_out_dir.join("ios-root");
    let work_dir = delta_out_dir.join(".inc_rootfs_work");
    let _ = fs::remove_dir_all(&work_dir);
    let _ = fs::remove_dir_all(&ios_root);
    fs::create_dir_all(&ios_root).map_err(|e| e.to_string())?;
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let fcs_cache = sysroot_dir.join(".fcs_keys");

    let existing_manifest = load_rootfs_manifest(sysroot_dir);
    let is_v3_fallback = existing_manifest.is_none()
        && matches!(
            device_rootfs_version.map(|v| v.trim()),
            Some("full-blacklist-v3" | "full-blacklist-v4" | "full-blacklist-v5")
        );
    let mut updated_manifest = existing_manifest.clone().unwrap_or_default();

    super::emit_progress(3, "正在解析 IPSW 增量更新清单...");
    let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
    let mut members: Vec<(&str, String)> = Vec::new();
    if let Some(sys_m) = summary.system_os_member.clone() {
        members.push(("SystemOS", sys_m));
    }
    if let Some(rf_m) = summary.rootfs_member.clone() {
        if !members.iter().any(|(_, m)| m == &rf_m) {
            members.push(("RootFS", rf_m));
        }
    }
    if members.is_empty() {
        return Err("IPSW BuildManifest.plist missing Cryptex1,SystemOS and OS entries".to_string());
    }

    let mut result = IncrementalRootfsResult::default();
    let member_count = members.len() as u32;
    for (idx, (label, member)) in members.into_iter().enumerate() {
        let base_pct = 5 + (idx as u32 * 85) / member_count;
        let dec_end_pct = base_pct + 55 / member_count;
        let ext_end_pct = base_pct + 85 / member_count;
        let leaf = Path::new(&member)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image.dmg.aea");
        let dmg_path = work_dir.join(leaf.trim_end_matches(".aea"));
        super::emit_progress(base_pct, &format!("正在解密 {label} 镜像（增量比对）..."));
        super::aea_decrypt::decrypt_aea_from_ipsw_member(
            ipsw_path,
            &member,
            &dmg_path,
            &fcs_cache,
            |w, total| {
                if let Some(scaled) = w
                    .saturating_mul(u64::from(dec_end_pct.saturating_sub(base_pct)))
                    .checked_div(total)
                {
                    let pct = base_pct + (scaled as u32).min(dec_end_pct - base_pct);
                    super::emit_progress(
                        pct,
                        &format!(
                            "解密 {label} ({:.1}/{:.1} GB)...",
                            w as f64 / 1e9,
                            total as f64 / 1e9
                        ),
                    );
                }
            },
        )?;

        let mut reader = ipsw_fs::ApfsReader::open(&dmg_path)?;
        let nvols = reader.volumes().len();
        super::emit_progress(dec_end_pct, &format!("正在扫描并增量提取 {label} 新增文件..."));
        for vol_idx in 0..nvols {
            let st = reader.extract_volume_incremental(
                vol_idx,
                &ios_root,
                should_skip_rootfs_entry,
                max_bytes_for_rootfs_entry,
                |guest_rel, name, _is_symlink| {
                    if let Some(ref existing) = existing_manifest {
                        !existing.contains(guest_rel)
                    } else if is_v3_fallback {
                        is_newly_allowed_since_v3(guest_rel, name)
                    } else {
                        true
                    }
                },
                |guest_rel| {
                    if !updated_manifest.contains(guest_rel) {
                        updated_manifest.insert(guest_rel.to_string());
                    }
                },
                |s| {
                    super::emit_progress(
                        ext_end_pct.saturating_sub(2),
                        &format!(
                            "增量提取 {label}（已提取 {} 文件 / {:.1} MB）...",
                            result.files + s.files,
                            (result.bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                        ),
                    );
                },
            )?;
            result.files += st.files;
            result.symlinks += st.symlinks;
            result.bytes += st.bytes;
        }
        drop(reader);
        let _ = fs::remove_file(&dmg_path);
    }

    pac_strip_simulator_standalone_plugins(&ios_root);
    write_rootfs_extract_stamp(&ios_root)?;
    let _ = save_rootfs_manifest(sysroot_dir, &updated_manifest);
    result.manifest_entries = updated_manifest.len();
    let _ = fs::remove_dir_all(&work_dir);
    super::emit_progress(
        100,
        &format!(
            "增量 RootFS 提取完成（{} 文件 / {} 符号链接 / {:.1} MB）",
            result.files,
            result.symlinks,
            result.bytes as f64 / (1024.0 * 1024.0)
        ),
    );
    Ok(result)
}


/// Normalize a list of user-selected RootFS directory prefixes (trim leading/trailing `/`,
/// drop duplicates and redundant children covered by a selected ancestor).
pub fn normalize_selected_rootfs_prefixes(raw: &[String]) -> Vec<String> {
    let mut cleaned: Vec<String> = raw
        .iter()
        .map(|s| s.trim().trim_matches('/').replace('\\', "/"))
        .filter(|s| !s.is_empty() && !s.contains(".."))
        .collect();
    cleaned.sort();
    cleaned.dedup();
    let mut minimal: Vec<String> = Vec::with_capacity(cleaned.len());
    for p in cleaned {
        if minimal.iter().any(|anc| rel_matches_prefix(&p, anc)) {
            continue;
        }
        minimal.push(p);
    }
    minimal
}

/// Filter predicate for selective RootFS extraction when `selected_prefixes` is non-empty.
/// Returns `true` if the entry should be SKIPPED (pruned).
///
/// Accounts for the two virtual mount points remapped during `extract_volume_streaming`:
/// - `System/Cryptexes/OS` -> `/` (so `System` and `System/Cryptexes` stay traversable)
/// - `private/var/staged_system_apps` / `var/staged_system_apps` -> `Applications`
///   (so `private`, `private/var`, and `var` stay traversable when any `Applications` path is selected)
pub fn should_skip_for_selected_prefixes(
    guest_rel: &str,
    name: &str,
    is_dir: bool,
    selected_prefixes: &[String],
) -> bool {
    if should_skip_rootfs_entry(guest_rel, name, is_dir) {
        return true;
    }
    if selected_prefixes.is_empty() {
        return false;
    }
    let trimmed = guest_rel.trim_matches('/');
    let rel = trimmed
        .strip_prefix("System/Cryptexes/OS/")
        .unwrap_or(trimmed);
    if rel.is_empty() {
        return false;
    }
    // Entry is inside (or equal to) a selected prefix -> keep!
    if selected_prefixes.iter().any(|sel| rel_matches_prefix(rel, sel)) {
        return false;
    }
    if !is_dir {
        return true;
    }
    // Directory is an ancestor of any selected prefix -> descend!
    if selected_prefixes.iter().any(|sel| rel_matches_prefix(sel, rel)) {
        return false;
    }
    // Keep virtual mount ancestors reachable:
    // 1. `System/Cryptexes/OS` remaps to `/`
    if rel == "System" || rel == "System/Cryptexes" || rel == "System/Cryptexes/OS" {
        return false;
    }
    // 2. `private/var/staged_system_apps` & `var/staged_system_apps` remap to `Applications`
    let wants_apps = selected_prefixes
        .iter()
        .any(|sel| rel_matches_prefix(sel, "Applications") || rel_matches_prefix("Applications", sel));
    if wants_apps && matches!(rel, "private" | "private/var" | "var") {
        return false;
    }
    true
}

/// A single directory node returned by [`RootfsBrowser::list_subdirs`].
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootfsTreeEntry {
    pub name: String,
    pub path: String,
    pub has_children: bool,
}

/// On-demand APFS RootFS directory tree browser backed by zero-copy AEA access inside an `.ipsw`.
pub struct RootfsBrowser {
    readers: Vec<ipsw_fs::ApfsReader>,
    tmp_dmgs: Vec<PathBuf>,
}

impl Drop for RootfsBrowser {
    fn drop(&mut self) {
        self.readers.clear();
        for p in &self.tmp_dmgs {
            let _ = fs::remove_file(p);
        }
    }
}

impl RootfsBrowser {
    /// Mount RootFS (and SystemOS if present) from `ipsw_path` for fast lazy directory browsing.
    pub fn open(ipsw_path: &Path, fcs_cache: &Path, work_dir: &Path) -> Result<Self> {
        fs::create_dir_all(fcs_cache).map_err(|e| e.to_string())?;
        fs::create_dir_all(work_dir).map_err(|e| e.to_string())?;
        let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
        let mut readers = Vec::new();
        let mut tmp_dmgs = Vec::new();
        let mut members: Vec<String> = Vec::new();
        if let Some(rf) = summary.rootfs_member {
            members.push(rf);
        }
        if let Some(sys) = summary.system_os_member {
            if !members.contains(&sys) {
                members.push(sys);
            }
        }
        if members.is_empty() {
            return Err("IPSW 中未找到 RootFS 或 SystemOS 镜像".into());
        }
        for m in members {
            let (reader, tmp_dmg) =
                ipsw_fs::ApfsReader::open_ipsw_member(ipsw_path, &m, fcs_cache, work_dir, |_, _| {
                })?;
            readers.push(reader);
            if let Some(p) = tmp_dmg {
                tmp_dmgs.push(p);
            }
        }
        Ok(Self { readers, tmp_dmgs })
    }

    fn candidate_apfs_paths(rel_path: &str) -> Vec<String> {
        let norm = rel_path.trim().trim_matches('/');
        let mut out = Vec::new();
        out.push(norm.to_string());
        if norm.is_empty() {
            out.push("System/Cryptexes/OS".to_string());
        } else {
            out.push(format!("System/Cryptexes/OS/{norm}"));
            if norm == "Applications" {
                out.push("private/var/staged_system_apps".to_string());
                out.push("var/staged_system_apps".to_string());
            } else if let Some(rest) = norm.strip_prefix("Applications/") {
                out.push(format!("private/var/staged_system_apps/{rest}"));
                out.push(format!("var/staged_system_apps/{rest}"));
            }
        }
        out
    }

    fn dir_has_any_subdir(&mut self, guest_rel: &str) -> bool {
        let cands = Self::candidate_apfs_paths(guest_rel);
        for reader in &mut self.readers {
            let nvols = reader.volumes().len();
            for vol_idx in 0..nvols {
                for apfs_path in &cands {
                    if let Ok(Some(entries)) = reader.list_dir(vol_idx, apfs_path) {
                        for e in entries {
                            if !e.is_dir
                                || e.name == "."
                                || e.name == ".."
                                || e.name.is_empty()
                                || e.name.contains('/')
                            {
                                continue;
                            }
                            let child_rel = if guest_rel.is_empty() {
                                e.name.clone()
                            } else {
                                format!("{guest_rel}/{}", e.name)
                            };
                            if child_rel == "System/Cryptexes/OS"
                                || child_rel == "private/var/staged_system_apps"
                                || child_rel == "var/staged_system_apps"
                                || should_skip_rootfs_entry(&child_rel, &e.name, true)
                            {
                                continue;
                            }
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// List immediate subdirectories under virtual iOS RootFS path `rel_path` (`""` for `/`).
    pub fn list_subdirs(&mut self, rel_path: &str) -> Result<Vec<RootfsTreeEntry>> {
        let norm = rel_path.trim().trim_matches('/');
        let cands = Self::candidate_apfs_paths(norm);
        let mut names: BTreeSet<String> = BTreeSet::new();

        for reader in &mut self.readers {
            let nvols = reader.volumes().len();
            for vol_idx in 0..nvols {
                for apfs_path in &cands {
                    if let Ok(Some(entries)) = reader.list_dir(vol_idx, apfs_path) {
                        for e in entries {
                            if !e.is_dir
                                || e.name == "."
                                || e.name == ".."
                                || e.name.is_empty()
                                || e.name.contains('/')
                            {
                                continue;
                            }
                            let child_rel = if norm.is_empty() {
                                e.name.clone()
                            } else {
                                format!("{norm}/{}", e.name)
                            };
                            // Hide raw remapped mount points (they are merged into `/` & `Applications`)
                            if child_rel == "System/Cryptexes/OS"
                                || child_rel == "private/var/staged_system_apps"
                                || child_rel == "var/staged_system_apps"
                            {
                                continue;
                            }
                            if should_skip_rootfs_entry(&child_rel, &e.name, true) {
                                continue;
                            }
                            names.insert(e.name);
                        }
                    }
                }
            }
        }

        // If root `/` is requested and `private/var/staged_system_apps` exists, ensure `Applications` is listed.
        if norm.is_empty() && !names.contains("Applications") {
            let has_staged = self.dir_has_any_subdir("Applications");
            if has_staged {
                names.insert("Applications".to_string());
            }
        }

        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let path = if norm.is_empty() {
                name.clone()
            } else {
                format!("{norm}/{name}")
            };
            let has_children = self.dir_has_any_subdir(&path);
            out.push(RootfsTreeEntry {
                name,
                path,
                has_children,
            });
        }
        Ok(out)
    }
}

/// Summary of a selective RootFS / SystemApps / Fonts streaming extraction.
#[derive(Clone, Debug)]
pub struct SelectedRootfsBuildResult {
    pub files: usize,
    pub symlinks: usize,
    pub bytes: u64,
    pub streamed_entries: u64,
    pub streamed_bytes: u64,
    pub system_apps_extracted: usize,
}

/// Stream only the selected RootFS directory prefixes (or full RootFS when `selected_prefixes`
/// is empty) directly from `ipsw_path` into 128 MiB tar shards without rebuilding `ioscache`
/// or `iossystm.hsp`.
///
/// Unselected subtrees are pruned before any APFS extent read / AEA block decryption,
/// making single-directory updates (e.g. `System/Library/Fonts` or `Applications`) 10x–50x faster.
#[allow(clippy::too_many_arguments)]
pub fn extract_selected_rootfs_from_ipsw_streaming<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    work_dir: &Path,
    selected_prefixes: &[String],
    extract_sysroot_fonts: bool,
    extract_system_apps_cache: bool,
    shard_dir: &Path,
    on_shard: RootfsShardCallback<'a>,
) -> Result<SelectedRootfsBuildResult> {
    fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(work_dir);
    fs::create_dir_all(work_dir).map_err(|e| e.to_string())?;
    let ios_root = work_dir.join("ios-root");
    fs::create_dir_all(&ios_root).map_err(|e| e.to_string())?;
    let spill_path = work_dir.join(".stream_entry.tmp");
    let fcs_cache = sysroot_dir.join(".fcs_keys");

    let prefixes = normalize_selected_rootfs_prefixes(selected_prefixes);
    let is_full = prefixes.is_empty();
    let mut sw = StreamingTarShardWriter::new_with_manifest(
        sysroot_dir,
        shard_dir,
        128 * 1024 * 1024,
        is_full,
        on_shard,
    )?;
    if is_full {
        sw.enable_rootfs_pack()?;
    }

    super::emit_progress(3, "正在读取 IPSW 清单...");
    let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;

    let mut total_files = 0usize;
    let mut total_symlinks = 0usize;
    let mut total_bytes = 0u64;
    let mut system_apps_extracted = 0usize;

    // Only mount SystemOS if full RootFS is requested or a selected prefix could exist under
    // SystemOS (`System/...` or `usr/...`).
    let need_system_os = is_full
        || prefixes.iter().any(|p| {
            rel_matches_prefix(p, "System")
                || rel_matches_prefix("System", p)
                || rel_matches_prefix(p, "usr")
                || rel_matches_prefix("usr", p)
        });

    if need_system_os {
        if let Some(sys_member) = summary.system_os_member.as_deref() {
            super::check_cancelled()?;
            super::emit_progress(8, "正在挂载 SystemOS 镜像...");
            let (mut sys_reader, sys_tmp) = ipsw_fs::ApfsReader::open_ipsw_member(
                ipsw_path,
                sys_member,
                &fcs_cache,
                work_dir,
                |_, _| {},
            )?;
            let prefixes_ref = &prefixes;
            for vol_idx in 0..sys_reader.volumes().len() {
                let st = sys_reader.extract_volume_streaming(
                    vol_idx,
                    &ios_root,
                    &spill_path,
                    true,
                    |rel, name, is_dir| {
                        should_skip_for_selected_prefixes(rel, name, is_dir, prefixes_ref)
                    },
                    max_bytes_for_rootfs_entry,
                    |_rel, _name| false,
                    |rel, payload| sw.write_streamed_payload(rel, payload),
                    |s| {
                        let pct = (10 + (((s.files + s.symlinks) as u32) / 512).min(18)).min(28);
                        super::emit_progress(
                            pct,
                            &format!(
                                "提取 SystemOS ({} 文件 / {:.1} MB)...",
                                total_files + s.files,
                                (total_bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                            ),
                        );
                    },
                )?;
                total_files += st.files;
                total_symlinks += st.symlinks;
                total_bytes += st.bytes;
            }
            drop(sys_reader);
            if let Some(tmp) = sys_tmp {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    if let Some(rootfs_member) = summary.rootfs_member.as_deref() {
        super::check_cancelled()?;
        super::emit_progress(32, "正在挂载 RootFS 镜像（仅解密已选目录）...");
        let (mut rf_reader, rf_tmp) = ipsw_fs::ApfsReader::open_ipsw_member(
            ipsw_path,
            rootfs_member,
            &fcs_cache,
            work_dir,
            |_, _| {},
        )?;

        if extract_sysroot_fonts {
            super::emit_progress(38, "正在提取字体与系统着色器至 sysroot...");
            let _ = ipsw_fs::extract_sysroot_resources_with_reader(
                &summary.build_version,
                Some(&mut rf_reader),
                None,
                None,
                true,
                sysroot_dir,
            );
        }
        if extract_system_apps_cache {
            super::emit_progress(42, "正在刷新系统应用缓存 (system_apps)...");
            system_apps_extracted = ipsw_fs::extract_system_apps_from_reader(
                &mut rf_reader,
                &sysroot_dir.join("system_apps"),
            )?;
        }

        let prefixes_ref = &prefixes;
        for vol_idx in 0..rf_reader.volumes().len() {
            let st = rf_reader.extract_volume_streaming(
                vol_idx,
                &ios_root,
                &spill_path,
                true,
                |rel, name, is_dir| {
                    should_skip_for_selected_prefixes(rel, name, is_dir, prefixes_ref)
                },
                max_bytes_for_rootfs_entry,
                |rel, _name| {
                    // Only locally stage standalone plugins that need PAC-stripping if they match
                    rel == "System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon"
                        || rel_matches_prefix(rel, "System/Library/HIDPlugins")
                },
                |rel, payload| {
                    if (extract_sysroot_fonts || is_full) && ipsw_fs::should_mirror_to_sysroot(rel) {
                        let dst = sysroot_dir.join(rel);
                        if !dst.is_file() {
                            if let Some(parent) = dst.parent() {
                                let _ = fs::create_dir_all(parent);
                            }
                            match payload {
                                ipsw_fs::StreamedPayload::Bytes(b) => {
                                    let _ = fs::write(&dst, b);
                                }
                                ipsw_fs::StreamedPayload::SpillFile(p, _) => {
                                    let _ = fs::copy(p, &dst);
                                }
                                ipsw_fs::StreamedPayload::Symlink(_)
                                | ipsw_fs::StreamedPayload::EmptyDir => {}
                            }
                        }
                    }
                    sw.write_streamed_payload(rel, payload)
                },
                |s| {
                    let pct = (45 + (((s.files + s.symlinks) as u32) / 3000).min(48)).min(93);
                    super::emit_progress(
                        pct,
                        &format!(
                            "提取已选目录 ({} 文件 / {:.1} MB)...",
                            total_files + s.files,
                            (total_bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                        ),
                    );
                },
            )?;
            total_files += st.files;
            total_symlinks += st.symlinks;
            total_bytes += st.bytes;
        }
        drop(rf_reader);
        if let Some(tmp) = rf_tmp {
            let _ = fs::remove_file(&tmp);
        }
    }

    pac_strip_simulator_standalone_plugins(&ios_root);
    if is_full {
        write_rootfs_extract_stamp(&ios_root)?;
    }
    sw.pack_local_dir(&ios_root)?;
    let (streamed_entries, streamed_bytes) = sw.finish()?;
    let _ = fs::remove_dir_all(work_dir);

    super::emit_progress(100, "目录提取完成");
    Ok(SelectedRootfsBuildResult {
        files: total_files,
        symlinks: total_symlinks,
        bytes: total_bytes,
        streamed_entries,
        streamed_bytes,
        system_apps_extracted,
    })
}
