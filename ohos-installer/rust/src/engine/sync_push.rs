use super::util::{collect_rel_files_recursive, write_uncompressed_ustar};
use super::OhosInstallerEngine;
use harmonios_converter::toolkit::ios_system_prep::sync_directory_sharded_tars;
use harmonios_converter::toolkit::macho::build_iosboot_so;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

impl OhosInstallerEngine {
    pub(super) fn ensure_iosboot_so(&self, addr: Option<&str>) -> Result<PathBuf, String> {
        let sysroot = self.sysroot_dir();
        let boot_so = sysroot.join("libhm_iosboot.so");
        let boot_marker = sysroot.join(".iosboot_v2");
        if boot_so.is_file() && boot_marker.is_file() {
            return Ok(boot_so);
        }
        let find_local = |rel: &str| -> Option<PathBuf> {
            [sysroot.join(rel), sysroot.join("ios-root").join(rel), sysroot.join("sim_ios_root").join(rel)]
                .into_iter()
                .find(|p| p.is_file() && p.metadata().map(|m| m.len() > 0).unwrap_or(false))
        };
        let mut dyld = find_local("usr/lib/dyld");
        let mut objc = find_local("usr/lib/libobjc-trampolines.dylib");
        if dyld.is_none() || objc.is_none() {
            if let Some(a) = addr {
                let bundle = self.target_bundle();
                for (rel, slot) in [
                    ("usr/lib/dyld", &mut dyld),
                    ("usr/lib/libobjc-trampolines.dylib", &mut objc),
                ] {
                    if slot.is_some() {
                        continue;
                    }
                    let local_dst = sysroot.join(rel);
                    if let Some(parent) = local_dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let local_str = local_dst.to_string_lossy().to_string();
                    let active_root = self.active_vm_root_rel();
                    let active_root_dev = Self::device_root_path(&active_root);
                    let active_sysroot_dev = Self::device_sysroot_path(&active_root);
                    for remote_prefix in [
                        active_root_dev.as_str(),
                        active_sysroot_dev.as_str(),
                    ] {
                        let remote = format!("{remote_prefix}/{rel}");
                        let _ = self.run_hdc(Some(a), &["file", "recv", "-b", &bundle, &remote, &local_str]);
                        if local_dst.is_file() && local_dst.metadata().map(|m| m.len() > 0).unwrap_or(false) {
                            *slot = Some(local_dst);
                            break;
                        }
                    }
                }
            }
        }
        let dyld_path = dyld.ok_or_else(|| {
            "缺少 usr/lib/dyld（无法端侧构建 libhm_iosboot.so），请重新导入 .ipsw".to_string()
        })?;
        let objc_path = objc.ok_or_else(|| {
            "缺少 usr/lib/libobjc-trampolines.dylib（无法端侧构建 libhm_iosboot.so），请重新导入 .ipsw".to_string()
        })?;
        self.set_progress(10, "正在端侧纯 Rust 构建 libhm_iosboot.so...");
        build_iosboot_so(&dyld_path, &objc_path, &boot_so, true, 8)?;
        let _ = fs::write(&boot_marker, b"1");
        self.push_log(format!("built on-device libhm_iosboot.so -> {}", boot_so.display()));
        Ok(boot_so)
    }

    pub(super) fn remote_file_size(&self, addr: &str, bundle: &str, remote_path: &str) -> Option<u64> {
        let cmd = format!("stat -c %s '{remote_path}' 2>/dev/null || ls -ln '{remote_path}' 2>/dev/null");
        let out = self.run_hdc(Some(addr), &["shell", "-b", bundle, &cmd]).ok()?;
        for line in out.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(sz) = trimmed.parse::<u64>() {
                return Some(sz);
            }
            let cols: Vec<&str> = trimmed.split_whitespace().collect();
            if cols.len() >= 5 {
                if let Ok(sz) = cols[4].parse::<u64>() {
                    return Some(sz);
                }
            }
        }
        None
    }

    pub(super) fn normalize_target_root_rel(raw: &str) -> Result<String, String> {
        let trimmed = raw.trim().trim_matches('/');
        if trimmed.is_empty() {
            return Ok("ios-root".to_string());
        }
        if trimmed.contains("..") || trimmed.contains('\0') || trimmed.contains('\'') || trimmed.contains('\\') {
            return Err(format!("无效的目标实例根目录路径: {raw}"));
        }
        Ok(trimmed.to_string())
    }

    /// Prepare target instance root directory for a full RootFS stream by removing stale
    /// read-only system trees and top-level symlink paths (`var`/`tmp`/`etc`) from older
    /// installs while preserving all user apps and user data under `private/var/`.
    /// When `target_root_rel` points to a non-primary VM (e.g. `base/watch-27.2-24S118`),
    /// the primary `ios-root` directory is never touched.
    pub(super) fn prepare_clean_ios_root_for_full_stream(
        &self,
        addr: &str,
        bundle: &str,
        target_root_rel: &str,
    ) -> Result<(), String> {
        let is_primary = target_root_rel == "ios-root";
        if is_primary {
            self.set_progress(1, "正在清理旧系统镜像残留目录（保留用户应用与数据）...");
        } else {
            self.set_progress(
                1,
                format!("正在准备独立实例目录 {target_root_rel}..."),
            );
        }
        let remote_root = format!("data/storage/el2/base/files/{target_root_rel}");
        let cmd = format!(
            "mkdir -p '{remote_root}' && rm -rf \
            '{remote_root}/System' \
            '{remote_root}/Applications' \
            '{remote_root}/usr' \
            '{remote_root}/Library' \
            '{remote_root}/bin' \
            '{remote_root}/sbin' \
            '{remote_root}/Developer' \
            '{remote_root}/var' \
            '{remote_root}/rootfs.erofs' \
            '{remote_root}/rootfs.pack' \
            '{remote_root}/tmp' \
            '{remote_root}/etc' \
            '{remote_root}/private/var/staged_system_apps' \
            data/storage/el2/base/files/.ios-root-shard*.tar \
            2>/dev/null; true"
        );
        self.run_hdc(Some(addr), &["shell", "-b", bundle, &cmd])
            .map(|_| ())
    }

    /// Double-buffered background shard pipeline: overlaps `hdc file send` of shard
    /// `N+1` into an alternating remote slot (`.ios-root-shard-{0,1}.tar`) while
    /// `tar -xmof` unpacks shard `N`, gated by a 2-token slot semaphore so two uploads
    /// can never overwrite an active tar unpack.
    pub(super) fn spawn_double_buffered_shard_pusher(
        self: &Arc<Self>,
        addr: &str,
        bundle: &str,
        log_tag: &'static str,
        queue_cap: usize,
        target_root_rel: &str,
    ) -> (
        std::sync::mpsc::SyncSender<(usize, PathBuf, u64, u64)>,
        std::thread::JoinHandle<Result<usize, String>>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, PathBuf, u64, u64)>(queue_cap.max(2));
        let engine = Arc::clone(self);
        let addr_owned = addr.to_string();
        let bundle_owned = bundle.to_string();
        let remote_root_owned = format!("data/storage/el2/base/files/{target_root_rel}");

        let handle = std::thread::spawn(move || -> Result<usize, String> {
            let (slot_tx, slot_rx) = std::sync::mpsc::sync_channel::<u8>(2);
            let _ = slot_tx.send(0);
            let _ = slot_tx.send(1);
            let (unpack_tx, unpack_rx) =
                std::sync::mpsc::sync_channel::<(u8, usize, u64, u64)>(2);

            let unpack_engine = Arc::clone(&engine);
            let unpack_addr = addr_owned.clone();
            let unpack_bundle = bundle_owned.clone();
            let unpack_root = remote_root_owned.clone();
            let unpack_handle = std::thread::spawn(move || -> Result<usize, String> {
                let mut count = 0usize;
                for (slot, shard_idx, entries, bytes) in unpack_rx {
                    let remote = format!("data/storage/el2/base/files/.ios-root-shard-{slot}.tar");
                    let tar_cmd = format!(
                        "tar -xmof '{remote}' -C '{unpack_root}' 2>&1; rc=$?; if [ $rc -eq 0 ]; then rm -f '{remote}' && echo HM_TAR_OK; else echo \"HM_TAR_ERR rc=$rc\"; fi"
                    );
                    let mut last_err = String::new();
                    let mut unpacked = false;
                    for attempt in 1..=5 {
                        let unpack_out = unpack_engine.run_hdc(
                            Some(&unpack_addr),
                            &["shell", "-b", &unpack_bundle, &tar_cmd],
                        );
                        match unpack_out {
                            Ok(out) if !out.contains("[Fail]") && out.contains("HM_TAR_OK") => {
                                unpacked = true;
                                break;
                            }
                            Ok(out) => {
                                let trimmed = out.trim();
                                let empty_or_drop = trimmed.is_empty()
                                    || Self::is_hdc_session_dropped(trimmed);
                                last_err = if trimmed.is_empty() {
                                    "无线调试连接中断或设备端 tar 无输出".to_string()
                                } else {
                                    trimmed.to_string()
                                };
                                let conflicts = Self::extract_tar_dir_conflicts(trimmed);
                                if attempt < 5 && !conflicts.is_empty() {
                                    unpack_engine.push_log(format!(
                                        "[WARN] 分片 #{shard_idx} 解压遇到目录/符号链接冲突 ({})，正在清理后重试...",
                                        conflicts.join(", ")
                                    ));
                                    unpack_engine.remove_tar_dir_conflicts(
                                        &unpack_addr,
                                        &unpack_bundle,
                                        &unpack_root,
                                        &conflicts,
                                    );
                                    continue;
                                }
                                if attempt == 1 && empty_or_drop {
                                    unpack_engine.push_log(format!(
                                        "[WARN] 分片 #{shard_idx} 解压通信中断 ({last_err})，正在重试..."
                                    ));
                                    std::thread::sleep(Duration::from_millis(600));
                                    continue;
                                }
                                break;
                            }
                            Err(e) => {
                                let retryable = Self::is_hdc_session_dropped(&e);
                                last_err = e;
                                if attempt == 1 && retryable {
                                    unpack_engine.push_log(format!(
                                        "[WARN] 分片 #{shard_idx} 解压通道断开 ({last_err})，正在重试..."
                                    ));
                                    std::thread::sleep(Duration::from_millis(600));
                                    continue;
                                }
                                break;
                            }
                        }
                    }
                    if unpacked {
                        let _ = slot_tx.send(slot);
                        count += 1;
                        unpack_engine.push_log(format!(
                            "streamed {log_tag} shard #{shard_idx} -> sandbox ({entries} entries, {:.1} MB)",
                            bytes as f64 / (1024.0 * 1024.0)
                        ));
                    } else {
                        let err = format!("解压 RootFS 分片 #{shard_idx} 失败: {last_err}");
                        unpack_engine.push_log(format!("[ERROR] {err}"));
                        let _ = unpack_engine.run_hdc(
                            Some(&unpack_addr),
                            &["shell", "-b", &unpack_bundle, "rm -f data/storage/el2/base/files/.ios-root-shard*.tar"],
                        );
                        return Err(err);
                    }
                }
                Ok(count)
            });

            let mut upload_err: Option<String> = None;
            for (shard_idx, shard_path, entries, bytes) in rx {
                if upload_err.is_some() {
                    let _ = fs::remove_file(&shard_path);
                    continue;
                }
                // Fast single-file standard EROFS path: push into `<remote_root>/rootfs.erofs`
                // with automatic 512 MiB chunked streaming for >1 GiB images (avoids hdcd's 4 GiB
                // u32 file-send truncation!) and remote size verification.
                if shard_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == "rootfs.erofs")
                {
                    let remote_pack = format!("{remote_root_owned}/rootfs.erofs");
                    let _ = engine.run_hdc(
                        Some(&addr_owned),
                        &["shell", "-b", &bundle_owned, &format!("mkdir -p '{remote_root_owned}'")],
                    );
                    let send_res = engine.push_large_file_chunked(
                        &addr_owned,
                        &bundle_owned,
                        &shard_path,
                        &remote_pack,
                    );
                    let _ = fs::remove_file(&shard_path);
                    match send_res {
                        Ok(sent_bytes) => {
                            engine.push_log(format!(
                                "synced standard EROFS {log_tag} -> {remote_pack} ({entries} entries, {:.1} MB verified)",
                                sent_bytes as f64 / (1024.0 * 1024.0)
                            ));
                        }
                        Err(e) => {
                            let err = format!("推送 rootfs.erofs 失败: {e}");
                            engine.push_log(format!("[ERROR] {err}"));
                            upload_err = Some(err);
                        }
                    }
                    continue;
                }
                let Ok(slot) = slot_rx.recv() else {
                    let _ = fs::remove_file(&shard_path);
                    break;
                };
                let remote = format!("data/storage/el2/base/files/.ios-root-shard-{slot}.tar");
                let shard_str = shard_path.to_string_lossy().to_string();
                let send_res = engine.run_hdc(
                    Some(&addr_owned),
                    &["file", "send", "-b", &bundle_owned, &shard_str, &remote],
                );
                let _ = fs::remove_file(&shard_path);
                match send_res {
                    Ok(out) if !out.contains("[Fail]") => {
                        if unpack_tx.send((slot, shard_idx, entries, bytes)).is_err() {
                            let _ = engine.run_hdc(
                                Some(&addr_owned),
                                &["shell", "-b", &bundle_owned, &format!("rm -f '{remote}'")],
                            );
                            break;
                        }
                    }
                    Ok(out) => {
                        let err = format!(
                            "推送 RootFS 分片 #{shard_idx} 失败: {}",
                            out.trim()
                        );
                        engine.push_log(format!("[ERROR] {err}"));
                        upload_err = Some(err);
                    }
                    Err(e) => {
                        let err = format!("推送 RootFS 分片 #{shard_idx} 失败: {e}");
                        engine.push_log(format!("[ERROR] {err}"));
                        upload_err = Some(err);
                    }
                }
            }
            drop(unpack_tx);
            let unpack_res = match unpack_handle.join() {
                Ok(r) => r,
                Err(_) => Err("后台解压线程发生 panic".to_string()),
            };
            if let Some(e) = upload_err {
                return Err(e);
            }
            unpack_res
        });

        (tx, handle)
    }

    /// Push a potentially >4 GiB file (such as `rootfs.erofs`) into the target bundle's
    /// sandbox via `hdc file send`. HarmonyOS `hdcd` truncates single `file send` transfers
    /// above ~3.6–4 GiB without returning `[Fail]`, so files > 512 MiB are streamed in
    /// 512 MiB slices, appended remotely via `cat`, and verified against exact byte size.
    pub(super) fn push_large_file_chunked(
        &self,
        addr: &str,
        bundle: &str,
        local_path: &Path,
        remote_path: &str,
    ) -> Result<u64, String> {
        use std::io::{Read, Write};
        const CHUNK_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB per hdc file send

        let total_len = fs::metadata(local_path)
            .map_err(|e| format!("stat {}: {e}", local_path.display()))?
            .len();

        let verify_remote_size = |expected: u64| -> Result<(), String> {
            let out = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    &format!("wc -c < '{remote_path}' 2>/dev/null || echo 0"),
                ],
            )?;
            let actual: u64 = out
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if actual != expected {
                return Err(format!(
                    "远端文件大小校验失败 ({remote_path}): 期望 {expected} 字节，实际 {actual} 字节"
                ));
            }
            Ok(())
        };

        if total_len <= CHUNK_BYTES {
            let local_str = local_path.to_string_lossy().to_string();
            let out = self.run_hdc(
                Some(addr),
                &["file", "send", "-b", bundle, &local_str, remote_path],
            )?;
            if out.contains("[Fail]") {
                return Err(out.trim().to_string());
            }
            verify_remote_size(total_len)?;
            return Ok(total_len);
        }

        let num_chunks = total_len.div_ceil(CHUNK_BYTES);
        self.push_log(format!(
            "分片传输大文件 {} ({:.2} GB, 共 {num_chunks} 片 × 512 MB) -> {remote_path}",
            local_path.display(),
            total_len as f64 / (1024.0 * 1024.0 * 1024.0)
        ));

        let remote_part = format!("{remote_path}.part");
        let _ = self.run_hdc(
            Some(addr),
            &[
                "shell",
                "-b",
                bundle,
                &format!("rm -f '{remote_path}' '{remote_part}'"),
            ],
        );

        let local_chunk = local_path.with_extension("erofs.chunk.tmp");
        let mut src = fs::File::open(local_path)
            .map_err(|e| format!("open {}: {e}", local_path.display()))?;
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        let mut remaining = total_len;
        let mut chunk_idx = 0u64;

        let res: Result<(), String> = (|| {
            while remaining > 0 {
                chunk_idx += 1;
                let want = remaining.min(CHUNK_BYTES);
                {
                    let mut dst = fs::File::create(&local_chunk)
                        .map_err(|e| format!("create chunk {}: {e}", local_chunk.display()))?;
                    let mut copied = 0u64;
                    while copied < want {
                        let to_read = (want - copied).min(buf.len() as u64) as usize;
                        let n = src
                            .read(&mut buf[..to_read])
                            .map_err(|e| format!("read {}: {e}", local_path.display()))?;
                        if n == 0 {
                            return Err(format!(
                                "unexpected EOF in {} at chunk {chunk_idx}",
                                local_path.display()
                            ));
                        }
                        dst.write_all(&buf[..n])
                            .map_err(|e| format!("write chunk {chunk_idx}: {e}"))?;
                        copied += n as u64;
                    }
                    dst.flush().map_err(|e| format!("flush chunk {chunk_idx}: {e}"))?;
                }
                let local_chunk_str = local_chunk.to_string_lossy().to_string();
                let send_out = self.run_hdc(
                    Some(addr),
                    &["file", "send", "-b", bundle, &local_chunk_str, &remote_part],
                )?;
                let _ = fs::remove_file(&local_chunk);
                if send_out.contains("[Fail]") {
                    return Err(format!("chunk {chunk_idx}/{num_chunks}: {}", send_out.trim()));
                }
                let seek_mb = (chunk_idx - 1) * (CHUNK_BYTES / (1024 * 1024));
                // Note: HarmonyOS SELinux denies `O_APPEND` (`>>`) and `rename`/`mv` on
                // debug_hap paths, while `rm -f` + `dd conv=notrunc seek=<MiB>` succeeds cleanly.
                let append_cmd = format!(
                    "dd if='{remote_part}' of='{remote_path}' bs=1048576 seek={seek_mb} conv=notrunc 2>&1 && rm -f '{remote_part}' && echo HM_CHUNK_OK"
                );
                let append_out = self.run_hdc(Some(addr), &["shell", "-b", bundle, &append_cmd])?;
                if append_out.contains("[Fail]") || !append_out.contains("HM_CHUNK_OK") {
                    return Err(format!(
                        "append chunk {chunk_idx}/{num_chunks} failed: {}",
                        append_out.trim()
                    ));
                }
                remaining -= want;
                if chunk_idx % 4 == 0 || remaining == 0 {
                    self.push_log(format!(
                        "已传输 rootfs.erofs 分片 {chunk_idx}/{num_chunks} ({:.2}/{:.2} GB)",
                        (total_len - remaining) as f64 / (1024.0 * 1024.0 * 1024.0),
                        total_len as f64 / (1024.0 * 1024.0 * 1024.0)
                    ));
                }
            }
            verify_remote_size(total_len)?;
            Ok(())
        })();

        let _ = fs::remove_file(&local_chunk);
        if res.is_err() {
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    &format!("rm -f '{remote_path}' '{remote_part}'"),
                ],
            );
        }
        res?;
        Ok(total_len)
    }

    /// Stream-sync `ios_root_dir` into `fun.oboard.harmonios`'s `data/storage/el2/base/files/ios-root`
    /// in 128 MiB tar shards (unpacking and deleting each shard immediately via `/bin/tar -xf`),
    /// avoiding any multi-GB `ios-root.tar` on disk and eliminating the ~100s first-boot unpack.
    pub(super) fn push_one_ios_root_shard(
        &self,
        addr: &str,
        bundle: &str,
        shard_idx: usize,
        shard_path: &Path,
    ) -> Result<(), String> {
        let active_root_dev = Self::device_root_path(&self.active_vm_root_rel());
        let is_erofs = shard_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.ends_with(".erofs"))
            .unwrap_or(false);
        let shard_str = shard_path.to_string_lossy().to_string();
        if is_erofs {
            let remote_erofs = format!("{active_root_dev}/rootfs.erofs");
            self.push_large_file_chunked(addr, bundle, shard_path, &remote_erofs)
                .map_err(|e| format!("推送 EROFS 只读镜像 (rootfs.erofs) 失败: {e}"))?;
            return Ok(());
        }
        let remote_shard = "data/storage/el2/base/files/.ios-root-shard.tar";
        let send_out = self.run_hdc(
            Some(addr),
            &["file", "send", "-b", bundle, &shard_str, remote_shard],
        )?;
        if send_out.contains("[Fail]") {
            return Err(format!(
                "推送 RootFS 分片 #{shard_idx} 失败: {}",
                send_out.trim()
            ));
        }
        let tar_cmd = format!(
            "tar -xmof '{remote_shard}' -C '{active_root_dev}' 2>&1; rc=$?; if [ $rc -eq 0 ]; then rm -f '{remote_shard}' && echo HM_TAR_OK; else echo \"HM_TAR_ERR rc=$rc\"; fi"
        );
        let mut last_err = String::new();
        let mut unpacked = false;
        for attempt in 1..=5 {
            match self.run_hdc(Some(addr), &["shell", "-b", bundle, &tar_cmd]) {
                Ok(out) if !out.contains("[Fail]") && out.contains("HM_TAR_OK") => {
                    unpacked = true;
                    break;
                }
                Ok(out) => {
                    let trimmed = out.trim();
                    let retryable = trimmed.is_empty() || Self::is_hdc_session_dropped(trimmed);
                    last_err = if trimmed.is_empty() {
                        "无线调试连接中断或设备端 tar 无输出".to_string()
                    } else {
                        trimmed.to_string()
                    };
                    let conflicts = Self::extract_tar_dir_conflicts(trimmed);
                    if attempt < 5 && !conflicts.is_empty() {
                        self.push_log(format!(
                            "[WARN] 分片 #{shard_idx} 解压遇到目录/符号链接冲突 ({})，正在清理后重试...",
                            conflicts.join(", ")
                        ));
                        self.remove_tar_dir_conflicts(
                            addr,
                            bundle,
                            &active_root_dev,
                            &conflicts,
                        );
                        continue;
                    }
                    if attempt == 1 && retryable {
                        std::thread::sleep(Duration::from_millis(600));
                        continue;
                    }
                    break;
                }
                Err(e) => {
                    let retryable = Self::is_hdc_session_dropped(&e);
                    last_err = e;
                    if attempt == 1 && retryable {
                        std::thread::sleep(Duration::from_millis(600));
                        continue;
                    }
                    break;
                }
            }
        }
        if !unpacked {
            let _ = self.run_hdc(
                Some(addr),
                &["shell", "-b", bundle, &format!("rm -f '{remote_shard}'")],
            );
            return Err(format!("解压 RootFS 分片 #{shard_idx} 失败: {last_err}"));
        }
        Ok(())
    }

    /// Parse toybox/busybox `tar` directory-vs-symlink conflict lines such as:
    /// `tar: can't remove: Library/Application Support: Is a directory`
    /// and return validated relative paths safe for `rm -rf` under `unpack_root`.
    pub(super) fn extract_tar_dir_conflicts(output: &str) -> Vec<String> {
        let mut out = Vec::new();
        for line in output.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_suffix(": Is a directory") else {
                continue;
            };
            let rel = rest
                .strip_prefix("tar: can't remove: ")
                .or_else(|| rest.strip_prefix("tar: can't remove old file "))
                .map(str::trim)
                .unwrap_or("");
            let rel = rel.trim_start_matches("./");
            if rel.is_empty()
                || rel.starts_with('/')
                || rel.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
                || rel.chars().any(|c| {
                    matches!(
                        c,
                        '\'' | '"' | '\\' | '\n' | '\r' | '\0' | '$' | '`' | ';' | '|' | '&'
                    )
                })
            {
                continue;
            }
            if !out.iter().any(|p| p == rel) {
                out.push(rel.to_string());
            }
        }
        out
    }

    pub(super) fn remove_tar_dir_conflicts(
        &self,
        addr: &str,
        bundle: &str,
        unpack_root: &str,
        conflicts: &[String],
    ) {
        if conflicts.is_empty() {
            return;
        }
        let mut cmd = String::new();
        for rel in conflicts {
            cmd.push_str(&format!("rm -rf '{unpack_root}/{rel}'; "));
        }
        cmd.push_str("true");
        let _ = self.run_hdc(Some(addr), &["shell", "-b", bundle, &cmd]);
    }

    /// Clear stale LaunchServices `.csstore` caches and any legacy stranded
    /// `private/var/staged_system_apps/*.app` after a full/rootfs-only update so
    /// `lsd` rebuilds a complete index of all `/Applications/*.app` on next boot.
    pub(super) fn invalidate_device_lsd_and_legacy_staged_apps(&self, addr: &str, bundle: &str) {
        let cmd = concat!(
            "rm -f ",
            "data/storage/el2/base/files/ios-root/private/var/mobile/Library/Caches/*.csstore ",
            "data/storage/el2/base/files/ios-root/private/var/db/lsd/*.csstore ",
            "data/storage/el2/base/files/ios-root/private/var/mobile/Containers/Data/InternalDaemon/*/Library/Caches/*.csstore ",
            "data/storage/el2/base/files/ios-root/private/var/installd/Library/MobileInstallation/LastBuildInfo.plist ",
            "data/storage/el2/base/files/ios-root/System/Library/Caches/harmonios/.has_completed_boot ",
            "2>/dev/null; ",
            "rm -rf data/storage/el2/base/files/ios-root/private/var/staged_system_apps/*.app 2>/dev/null; ",
            "true"
        );
        let _ = self.run_hdc(Some(addr), &["shell", "-b", bundle, cmd]);
    }

    pub(super) fn sync_ios_root_sharded(
        &self,
        addr: &str,
        bundle: &str,
        ios_root_dir: &Path,
        shard_dir: &Path,
        pct_start: u8,
        pct_end: u8,
        target_root_rel: &str,
    ) -> Result<(u64, u64), String> {
        let remote_root = format!("data/storage/el2/base/files/{target_root_rel}");
        let _ = self.run_hdc(
            Some(addr),
            &[
                "shell",
                "-b",
                bundle,
                &format!(
                    "mkdir -p '{remote_root}' && rm -f data/storage/el2/base/files/ios-root.tar data/storage/el2/base/files/.ios-root-shard.tar"
                ),
            ],
        );
        let remote_shard = "data/storage/el2/base/files/.ios-root-shard.tar";
        const SHARD_BYTES: u64 = 128 * 1024 * 1024;
        sync_directory_sharded_tars(
            ios_root_dir,
            shard_dir,
            SHARD_BYTES,
            |shard_path, shard_idx, shard_bytes, total_entries| {
                self.check_job_cancelled()?;
                let span = pct_end.saturating_sub(pct_start).max(1) as u64;
                let pct = pct_start.saturating_add(
                    ((shard_idx as u64).min(45) * span / 45).min(span) as u8,
                );
                self.set_progress(
                    pct,
                    format!(
                        "正在分片直写 RootFS 第 {shard_idx} 片 ({:.1} MB，累计 {total_entries} 项)...",
                        shard_bytes as f64 / (1024.0 * 1024.0)
                    ),
                );
                let shard_str = shard_path.to_string_lossy().to_string();
                let send_out = self.run_hdc(
                    Some(addr),
                    &["file", "send", "-b", bundle, &shard_str, remote_shard],
                )?;
                if send_out.contains("[Fail]") {
                    return Err(format!("推送 RootFS 分片 #{shard_idx} 失败: {}", send_out.trim()));
                }
                let unpack_out = self.run_hdc(
                    Some(addr),
                    &[
                        "shell",
                        "-b",
                        bundle,
                        &format!(
                            "tar -xmof '{remote_shard}' -C '{remote_root}' 2>&1 && rm -f '{remote_shard}' && echo HM_TAR_OK"
                        ),
                    ],
                )?;
                if unpack_out.contains("[Fail]") {
                    return Err(format!(
                        "解压 RootFS 分片 #{shard_idx} 失败: {}",
                        unpack_out.trim()
                    ));
                }
                Ok(())
            },
        )
    }

    pub(super) fn sync_sysroot_to_sandbox(
        &self,
        addr: &str,
        bundle: &str,
        sysroot: &Path,
        target_root_rel: &str,
    ) -> Result<(), String> {
        let remote_sysroot = Self::device_sysroot_path(target_root_rel);
        let mut small_files: Vec<(PathBuf, String)> = Vec::new();
        for name in ["cache-data.pack.json", "cache-info.json", "package.json"] {
            let p = sysroot.join(name);
            if p.is_file() {
                small_files.push((p, name.to_string()));
            }
        }
        let sys_dir = sysroot.join("System");
        if sys_dir.is_dir() {
            collect_rel_files_recursive(&sys_dir, sysroot, &mut small_files);
        }
        for usr_sub in ["usr/lib", "usr/libexec", "usr/share/icu", "usr/share/locale", "usr/share/langid"] {
            let sub_dir = sysroot.join(usr_sub);
            if sub_dir.is_dir() {
                collect_rel_files_recursive(&sub_dir, sysroot, &mut small_files);
            }
        }
        for tz in [
            "usr/share/zoneinfo.default/UTC",
            "usr/share/zoneinfo.default/PRC",
            "usr/share/zoneinfo.default/Asia/Shanghai",
        ] {
            let p = sysroot.join(tz);
            if p.is_file() {
                small_files.push((p, tz.to_string()));
            }
        }

        let _ = self.run_hdc(
            Some(addr),
            &["shell", "-b", bundle, "mkdir", "-p", &remote_sysroot],
        );

        // 1. Push large cache-data.pack directly with exact byte-size verification,
        //    skipping re-transfer when the sandbox already holds the identical intact pack.
        //    Note: HarmonyOS `sharefs` (`shell -b`) denies `rename()` (`mv`) with EACCES,
        //    so we write directly to `cache-data.pack` and verify `remote_size == local_size`.
        let data_pack = sysroot.join("cache-data.pack");
        if data_pack.is_file() {
            let local_size = fs::metadata(&data_pack).map(|m| m.len()).unwrap_or(0);
            let remote = format!("{remote_sysroot}/cache-data.pack");
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    &format!("rm -f '{remote_sysroot}/cache-data.pack.tmp'"),
                ],
            );
            let local_meta = fs::read_to_string(sysroot.join("cache-data.pack.json")).ok();
            let remote_size = self.remote_file_size(addr, bundle, &remote);
            let remote_meta = self
                .run_hdc(
                    Some(addr),
                    &[
                        "shell",
                        "-b",
                        bundle,
                        &format!("cat '{remote_sysroot}/cache-data.pack.json' 2>/dev/null"),
                    ],
                )
                .ok();
            let already_intact = local_size > 64
                && remote_size == Some(local_size)
                && match (&local_meta, &remote_meta) {
                    (Some(l), Some(r)) => l.trim() == r.trim(),
                    (None, _) => true,
                    (Some(_), None) => false,
                };
            if already_intact {
                self.push_log(format!(
                    "cache-data.pack already intact in {remote_sysroot} ({local_size} bytes), skipping re-transfer"
                ));
            } else {
                self.set_progress(96, "正在同步 cache-data.pack...");
                let lstr = data_pack.to_string_lossy().to_string();
                let out =
                    self.run_hdc(Some(addr), &["file", "send", "-b", bundle, &lstr, &remote])?;
                if out.contains("[Fail]") {
                    return Err(format!("推送 {remote} 失败: {}", out.trim()));
                }
                let got_size = self.remote_file_size(addr, bundle, &remote).unwrap_or(0);
                if local_size == 0 || got_size != local_size {
                    return Err(format!(
                        "推送 cache-data.pack 不完整（预期 {local_size} 字节，实际 {got_size} 字节），请重试"
                    ));
                }
                self.push_log(format!("synced {remote} ({got_size} bytes verified)"));
            }
        }

        // 2. Pack all remaining sysroot files into a single uncompressed ustar archive so
        //    hundreds of framework/LaunchDaemon files transfer in one HDC roundtrip.
        if !small_files.is_empty() {
            let work = self.work_dir().join("env");
            fs::create_dir_all(&work).map_err(|e| e.to_string())?;
            let tar_local = work.join("sysroot-files.tar");
            self.set_progress(
                97,
                format!("正在打包 {} 个系统资源文件...", small_files.len()),
            );
            let tar_ok = write_uncompressed_ustar(&tar_local, &small_files).is_ok();
            let mut extracted = false;
            if tar_ok {
                self.set_progress(98, "正在推送并解压系统资源包...");
                let lstr = tar_local.to_string_lossy().to_string();
                let remote_tar = format!("{remote_sysroot}/sysroot-files.tar");
                let send_out =
                    self.run_hdc(Some(addr), &["file", "send", "-b", bundle, &lstr, &remote_tar]);
                let _ = fs::remove_file(&tar_local);
                if let Ok(out) = send_out {
                    if !out.contains("[Fail]") {
                        let untar_cmd = format!(
                            "tar -xmof '{remote_tar}' -C '{remote_sysroot}' 2>&1 && rm -f '{remote_tar}' && echo HM_TAR_OK"
                        );
                        let untar = self.run_hdc(
                            Some(addr),
                            &["shell", "-b", bundle, &untar_cmd],
                        );
                        if let Ok(u) = untar {
                            if !u.contains("[Fail]") && u.contains("HM_TAR_OK") {
                                extracted = true;
                            }
                        }
                        if !extracted {
                            let _ = self.run_hdc(
                                Some(addr),
                                &["shell", "-b", bundle, &format!("rm -f '{remote_tar}'")],
                            );
                        }
                    }
                }
            }
            if !extracted {
                let total = small_files.len().max(1);
                for (idx, (local, rel)) in small_files.into_iter().enumerate() {
                    if idx % 10 == 0 || idx + 1 == total {
                        let pct = 97u8.saturating_add(((idx * 2) / total) as u8).min(99);
                        let leaf = local
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file");
                        self.set_progress(pct, format!("正在同步系统资源 ({}/{total}): {leaf}", idx + 1));
                    }
                    let remote = format!("{remote_sysroot}/{rel}");
                    if let Some(parent) = Path::new(&remote).parent() {
                        let pstr = parent.to_string_lossy().to_string();
                        let _ = self.run_hdc(Some(addr), &["shell", "-b", bundle, "mkdir", "-p", &pstr]);
                    }
                    let lstr = local.to_string_lossy().to_string();
                    let out = self.run_hdc(Some(addr), &["file", "send", "-b", bundle, &lstr, &remote])?;
                    if out.contains("[Fail]") {
                        return Err(format!("推送 {remote} 失败: {}", out.trim()));
                    }
                }
            }
        }
        Ok(())
    }
}
