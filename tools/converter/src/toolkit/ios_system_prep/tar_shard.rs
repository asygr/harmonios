use super::super::{ipsw_fs, Result};
use super::config::{
    rel_matches_prefix, EXTRA_BOOT_DAEMON_PATHS, ROOTFS_MANIFEST_FILE, SIMULATOR_ROOT_FILES,
};
use super::launchd_staging::framework_file;
use super::simulator_prep::PreparedIosSystemManifest;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub struct UnifiedEnvBuildResult {
    pub manifest: PreparedIosSystemManifest,
    pub system_apps_extracted: usize,
    /// `true` when `ios-root` was streamed directly into 128 MiB tar shards via
    /// the caller's shard callback (including the final local overlay shard).
    pub streamed_shards: bool,
    pub streamed_entries: u64,
    pub streamed_bytes: u64,
}

/// Callback invoked whenever a 128 MiB RootFS/SystemOS ustar shard is finalized
/// on disk: `(shard_idx, shard_path, shard_entries, shard_bytes)`.
pub type RootfsShardCallback<'a> = Box<dyn FnMut(usize, PathBuf, u64, u64) -> Result<()> + 'a>;

/// Decide whether a RootFS/SystemOS entry must be staged locally in `sim_work/ios-root`
/// for Pass 2/3 (launchd config, PAC stripping, daemon/app AOT compilation). All other
/// ~240k+ resource/asset/localization files stream straight into 128 MiB tar shards
/// without ever creating 250k tiny files on local flash.
pub(super) fn needs_local_ios_root_stage(guest_rel: &str, name: &str) -> bool {
    let trimmed = guest_rel.trim_start_matches('/');
    let rel = trimmed
        .strip_prefix("System/Cryptexes/OS/")
        .unwrap_or(trimmed);

    if matches!(
        rel,
        "usr/lib/dyld"
            | "usr/lib/libobjc-trampolines.dylib"
            | "System/Library/CoreServices/SystemVersion.plist"
            | "System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon"
    ) {
        return true;
    }
    if rel_matches_prefix(rel, "sbin")
        || rel_matches_prefix(rel, "usr/libexec")
        || rel_matches_prefix(rel, "usr/sbin")
        || rel_matches_prefix(rel, "System/Library/xpc")
        || rel_matches_prefix(rel, "System/Library/LaunchDaemons")
        || rel_matches_prefix(rel, "System/Library/LaunchAgents")
        || rel_matches_prefix(rel, "System/Library/HIDPlugins")
    {
        return true;
    }
    if SIMULATOR_ROOT_FILES.contains(&rel) || EXTRA_BOOT_DAEMON_PATHS.contains(&rel) {
        return true;
    }
    // Keep Info.plist + extensionless Mach-O executables inside app/extension/daemon bundles
    // so Pass 3 AOT compilation discovers 100% of apps, appex, xpc, and Support daemons.
    let in_bundle_area = framework_file(rel)
        || rel_matches_prefix(rel, "Applications")
        || rel_matches_prefix(rel, "System/Applications")
        || rel_matches_prefix(rel, "System/Library/CoreServices")
        || rel_matches_prefix(rel, "System/Library/ExtensionKit/Extensions")
        || (rel_matches_prefix(rel, "System/Library")
            && (rel.contains(".bundle/") || rel.contains(".plugin/")))
        || rel.contains("/PlugIns/")
        || rel.contains("/Extensions/")
        || rel.contains("/XPCServices/")
        || rel.contains("/Support/");
    let is_dotted_apple_exec = name.starts_with("com.apple.")
        && !matches!(
            name.rsplit('.').next().map(|s| s.to_ascii_lowercase()).as_deref(),
            Some(
                "plist"
                    | "strings"
                    | "loctable"
                    | "json"
                    | "xml"
                    | "txt"
                    | "html"
                    | "js"
                    | "css"
                    | "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "svg"
                    | "pdf"
                    | "heic"
                    | "icns"
                    | "car"
                    | "nib"
                    | "wav"
                    | "caf"
                    | "mp3"
                    | "m4a"
                    | "aiff"
                    | "mov"
                    | "mp4"
                    | "ttf"
                    | "otf"
                    | "ttc"
                    | "db"
                    | "sqlite"
                    | "sql"
                    | "dat"
                    | "bin"
                    | "der"
                    | "cer"
                    | "pem"
                    | "dylib"
                    | "appex"
                    | "xpc"
                    | "bundle"
                    | "framework"
                    | "app"
                    | "lproj"
                    | "xcassets"
            )
        );
    if in_bundle_area && (name == "Info.plist" || !name.contains('.') || is_dotted_apple_exec) {
        return true;
    }
    false
}

/// Compact 128-bit path digest (`FNV-1a` + rotated second lane) used by
/// [`StreamingTarShardWriter`] to track all emitted directories and files across
/// Pass 1 (`SystemOS`), Pass 2 (`RootFS`), and Pass 3 (`pack_local_dir`) in ~4 MB RAM
/// so `tar -xmof` never encounters file-over-dir (`EISDIR`) or dir-over-file (`ENOTDIR`).
pub(super) fn path_digest128(rel: &str) -> (u64, u64) {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x9e3779b97f4a7c15;
    for &b in rel.as_bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= (b as u64).wrapping_add(0x517cc1b727220a95);
        h2 = h2.rotate_left(13).wrapping_mul(0x94d049bb133111eb);
    }
    (h1, h2)
}

/// Streaming 128 MiB ustar shard writer that accepts APFS entries directly from
/// [`ipsw_fs::ApfsReader::extract_volume_streaming`], records every extracted path
/// into `.rootfs_manifest.tsv.tmp` in O(1) RAM, deduplicates cross-volume
/// file-vs-directory collisions, and hands off each completed shard immediately
/// to `on_shard` (e.g. a background `hdc` sandbox pusher).
pub(super) struct StreamingTarShardWriter<'a> {
    shard_dir: PathBuf,
    max_shard_bytes: u64,
    shard_idx: usize,
    cur_path: Option<PathBuf>,
    cur_writer: Option<std::io::BufWriter<File>>,
    cur_bytes: u64,
    cur_entries: u64,
    total_entries: u64,
    total_bytes: u64,
    pub(super) skipped_conflicts: u64,
    seen_dirs: std::collections::HashSet<(u64, u64)>,
    seen_files: std::collections::HashSet<(u64, u64)>,
    manifest_tmp: PathBuf,
    manifest_final: PathBuf,
    manifest_out: Option<std::io::BufWriter<File>>,
    manifest_count: u64,
    copy_buf: Vec<u8>,
    pack_writer: Option<super::rootfs_pack::RootfsPackWriter>,
    force_tar_mode: bool,
    on_shard: RootfsShardCallback<'a>,
}

/// Files that host-side ArkTS / C++ / installer inspect directly on host disk
/// (outside guest VFS). Everything else (~350k+ read-only system files) is packed
/// sequentially into single-file `rootfs.pack` with zero small-file creation!
pub(super) fn needs_host_disk_file(guest_rel: &str) -> bool {
    let rel = guest_rel.trim_matches('/');
    if rel == "sbin/launchd"
        || rel == "var"
        || rel == "etc"
        || rel == "tmp"
        || rel == "System/Library/CoreServices/SystemVersion.plist"
        || rel == "System/Library/xpc/launchd.plist"
        || rel.starts_with("System/Library/Caches/harmonios/")
        || rel.starts_with("System/Library/MediaCapture/")
        || rel.starts_with("private/var/")
    {
        return true;
    }
    // Keep top-level `/Applications/*.app/Info.plist` on host disk so the installer's
    // `discover_ios_root_apps` can list system apps quickly without parsing `rootfs.pack`.
    if let Some(rest) = rel.strip_prefix("Applications/") {
        if let Some((app_dir, leaf)) = rest.split_once('/') {
            if app_dir.ends_with(".app") && leaf == "Info.plist" {
                return true;
            }
        }
    }
    false
}

impl<'a> StreamingTarShardWriter<'a> {
    pub(super) fn new(
        sysroot_dir: &Path,
        shard_dir: &Path,
        max_shard_bytes: u64,
        on_shard: RootfsShardCallback<'a>,
    ) -> Result<Self> {
        Self::new_with_manifest(sysroot_dir, shard_dir, max_shard_bytes, true, on_shard)
    }

    pub(super) fn new_with_manifest(
        sysroot_dir: &Path,
        shard_dir: &Path,
        max_shard_bytes: u64,
        write_manifest: bool,
        on_shard: RootfsShardCallback<'a>,
    ) -> Result<Self> {
        fs::create_dir_all(shard_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
        let manifest_final = sysroot_dir.join(ROOTFS_MANIFEST_FILE);
        let manifest_tmp = sysroot_dir.join(format!("{ROOTFS_MANIFEST_FILE}.tmp"));
        let manifest_out = if write_manifest {
            File::create(&manifest_tmp)
                .ok()
                .map(|f| std::io::BufWriter::with_capacity(64 * 1024, f))
        } else {
            None
        };
        Ok(Self {
            shard_dir: shard_dir.to_path_buf(),
            max_shard_bytes: max_shard_bytes.max(16 * 1024 * 1024),
            shard_idx: 0,
            cur_path: None,
            cur_writer: None,
            cur_bytes: 0,
            cur_entries: 0,
            total_entries: 0,
            total_bytes: 0,
            skipped_conflicts: 0,
            seen_dirs: std::collections::HashSet::with_capacity(32_768),
            seen_files: std::collections::HashSet::with_capacity(131_072),
            manifest_tmp,
            manifest_final,
            manifest_out,
            manifest_count: 0,
            copy_buf: vec![0u8; 256 * 1024],
            pack_writer: None,
            force_tar_mode: false,
            on_shard,
        })
    }

    pub(super) fn enable_rootfs_pack(&mut self) -> Result<()> {
        let pack_path = self.shard_dir.join("rootfs.erofs");
        self.pack_writer = Some(super::rootfs_pack::RootfsPackWriter::create(&pack_path)?);
        Ok(())
    }

    /// Check whether writing a regular file or virtual symlink at `guest_rel` is
    /// conflict-free with all previously emitted directories and files.
    /// Returns `false` if `guest_rel` is already a directory (`EISDIR`) or has an
    /// ancestor that was already emitted as a file/virtual-symlink (`ENOTDIR`).
    pub(super) fn claim_file_path(&mut self, guest_rel: &str) -> bool {
        let rel = guest_rel.trim_matches('/');
        if rel.is_empty() {
            return false;
        }
        let self_key = path_digest128(rel);
        if self.seen_dirs.contains(&self_key) {
            self.skipped_conflicts += 1;
            return false;
        }
        for (idx, b) in rel.bytes().enumerate() {
            if b == b'/' && idx > 0 {
                let anc_key = path_digest128(&rel[..idx]);
                if self.seen_files.contains(&anc_key) {
                    self.skipped_conflicts += 1;
                    return false;
                }
            }
        }
        for (idx, b) in rel.bytes().enumerate() {
            if b == b'/' && idx > 0 {
                self.seen_dirs.insert(path_digest128(&rel[..idx]));
            }
        }
        self.seen_files.insert(self_key);
        true
    }

    /// Check whether emitting an empty directory at `guest_rel` is conflict-free.
    pub(super) fn claim_dir_path(&mut self, guest_rel: &str) -> bool {
        let rel = guest_rel.trim_matches('/');
        if rel.is_empty() {
            return false;
        }
        let self_key = path_digest128(rel);
        if self.seen_files.contains(&self_key) {
            self.skipped_conflicts += 1;
            return false;
        }
        for (idx, b) in rel.bytes().enumerate() {
            if b == b'/' && idx > 0 {
                let anc_key = path_digest128(&rel[..idx]);
                if self.seen_files.contains(&anc_key) {
                    self.skipped_conflicts += 1;
                    return false;
                }
            }
        }
        for (idx, b) in rel.bytes().enumerate() {
            if b == b'/' && idx > 0 {
                self.seen_dirs.insert(path_digest128(&rel[..idx]));
            }
        }
        self.seen_dirs.insert(self_key);
        true
    }

    pub(super) fn record_manifest(&mut self, guest_rel: &str) {
        if let Some(ref mut mw) = self.manifest_out {
            if mw
                .write_all(guest_rel.as_bytes())
                .and_then(|_| mw.write_all(b"\n"))
                .is_ok()
            {
                self.manifest_count += 1;
            }
        }
    }

    pub(super) fn ensure_open(&mut self) -> Result<()> {
        if self.cur_writer.is_some() {
            return Ok(());
        }
        self.shard_idx += 1;
        let path = self
            .shard_dir
            .join(format!("stream-shard-{:04}.tar", self.shard_idx));
        let f = File::create(&path)
            .map_err(|e| format!("create streaming shard {}: {e}", path.display()))?;
        self.cur_path = Some(path);
        self.cur_writer = Some(std::io::BufWriter::with_capacity(256 * 1024, f));
        self.cur_bytes = 0;
        self.cur_entries = 0;
        Ok(())
    }

    pub(super) fn flush_shard(&mut self) -> Result<()> {
        let Some(mut w) = self.cur_writer.take() else {
            return Ok(());
        };
        let path = self.cur_path.take().unwrap();
        let entries = self.cur_entries;
        let bytes = self.cur_bytes;
        self.cur_entries = 0;
        self.cur_bytes = 0;
        if entries == 0 {
            drop(w);
            let _ = fs::remove_file(&path);
            return Ok(());
        }
        w.write_all(&[0u8; 1024]).map_err(|e| e.to_string())?;
        w.flush().map_err(|e| e.to_string())?;
        ipsw_fs::drop_file_page_cache(w.get_ref());
        drop(w);
        (self.on_shard)(self.shard_idx, path, entries, bytes)
    }

    pub(super) fn write_tar_bytes(&mut self, guest_rel: &str, mode: u32, data: &[u8]) -> Result<()> {
        if !self.force_tar_mode && !needs_host_disk_file(guest_rel) {
            if let Some(ref mut pw) = self.pack_writer {
                pw.add_file_bytes(guest_rel, data, mode, 0)?;
                self.total_entries += 1;
                self.total_bytes += data.len() as u64;
                self.record_manifest(guest_rel);
                return Ok(());
            }
        }
        if !self.claim_file_path(guest_rel) {
            return Ok(());
        }
        const MAX_SHARD_ENTRIES: u64 = 10_000;
        let size = data.len() as u64;
        // Account for 512-byte ustar header (+ optional GNU LongLink) + 512-byte block
        // padding so tiny-file-dense shards (e.g. inline decmpfs + symlinks) never bloat
        // into a 400+ MB / 170k-entry head-of-line blocker for `tar -xmof`.
        let tar_bytes = size.div_ceil(512) * 512 + if guest_rel.len() > 100 { 1536 } else { 512 };
        if self.cur_entries > 0
            && (self.cur_entries >= MAX_SHARD_ENTRIES
                || self.cur_bytes.saturating_add(tar_bytes) > self.max_shard_bytes)
        {
            self.flush_shard()?;
        }
        self.ensure_open()?;
        let w = self.cur_writer.as_mut().unwrap();
        let rel_bytes = guest_rel.as_bytes();
        if rel_bytes.len() > 100 {
            write_gnu_long_record(w, b'L', rel_bytes)?;
        }
        write_tar_header(w, rel_bytes, mode, size, b'0', b"")?;
        if !data.is_empty() {
            w.write_all(data).map_err(|e| e.to_string())?;
            let pad = (512 - ((size as usize) % 512)) % 512;
            if pad > 0 {
                w.write_all(&[0u8; 512][..pad]).map_err(|e| e.to_string())?;
            }
        }
        self.cur_entries += 1;
        self.cur_bytes += tar_bytes;
        self.total_entries += 1;
        self.total_bytes += size;
        self.record_manifest(guest_rel);
        if self.cur_bytes >= self.max_shard_bytes || self.cur_entries >= MAX_SHARD_ENTRIES {
            self.flush_shard()?;
        }
        Ok(())
    }

    pub(super) fn write_tar_spill_file(&mut self, guest_rel: &str, mode: u32, path: &Path, size: u64) -> Result<()> {
        if !self.force_tar_mode && !needs_host_disk_file(guest_rel) {
            if let Some(ref mut pw) = self.pack_writer {
                let mut src = File::open(path).map_err(|e| format!("open spill {}: {e}", path.display()))?;
                pw.add_file_from_reader(guest_rel, &mut src, mode, 0)?;
                self.total_entries += 1;
                self.total_bytes += size;
                self.record_manifest(guest_rel);
                return Ok(());
            }
        }
        if !self.claim_file_path(guest_rel) {
            return Ok(());
        }
        const MAX_SHARD_ENTRIES: u64 = 10_000;
        let tar_bytes = size.div_ceil(512) * 512 + if guest_rel.len() > 100 { 1536 } else { 512 };
        if self.cur_entries > 0
            && (self.cur_entries >= MAX_SHARD_ENTRIES
                || self.cur_bytes.saturating_add(tar_bytes) > self.max_shard_bytes)
        {
            self.flush_shard()?;
        }
        self.ensure_open()?;
        let w = self.cur_writer.as_mut().unwrap();
        let rel_bytes = guest_rel.as_bytes();
        if rel_bytes.len() > 100 {
            write_gnu_long_record(w, b'L', rel_bytes)?;
        }
        write_tar_header(w, rel_bytes, mode, size, b'0', b"")?;
        let mut src = File::open(path).map_err(|e| format!("open spill {}: {e}", path.display()))?;
        let mut remaining = size;
        while remaining > 0 {
            let chunk = (remaining as usize).min(self.copy_buf.len());
            let n = src
                .read(&mut self.copy_buf[..chunk])
                .map_err(|e| format!("read spill {}: {e}", path.display()))?;
            if n == 0 {
                return Err(format!("truncated spill file {}", path.display()));
            }
            w.write_all(&self.copy_buf[..n]).map_err(|e| e.to_string())?;
            remaining -= n as u64;
        }
        let pad = (512 - ((size as usize) % 512)) % 512;
        if pad > 0 {
            w.write_all(&[0u8; 512][..pad]).map_err(|e| e.to_string())?;
        }
        self.cur_entries += 1;
        self.cur_bytes += tar_bytes;
        self.total_entries += 1;
        self.total_bytes += size;
        self.record_manifest(guest_rel);
        if self.cur_bytes >= self.max_shard_bytes || self.cur_entries >= MAX_SHARD_ENTRIES {
            self.flush_shard()?;
        }
        Ok(())
    }

    pub(super) fn write_streamed_payload(
        &mut self,
        guest_rel: &str,
        payload: ipsw_fs::StreamedPayload<'_>,
    ) -> Result<()> {
        match payload {
            ipsw_fs::StreamedPayload::Bytes(bytes) => self.write_tar_bytes(guest_rel, 0o644, bytes),
            ipsw_fs::StreamedPayload::SpillFile(path, size) => {
                self.write_tar_spill_file(guest_rel, 0o644, path, size)
            }
            ipsw_fs::StreamedPayload::Symlink(target) => {
                self.write_virtual_symlink(guest_rel, target)
            }
            ipsw_fs::StreamedPayload::EmptyDir => self.write_tar_dir(guest_rel, 0o755),
        }
    }

    pub(super) fn write_tar_dir(&mut self, guest_rel: &str, mode: u32) -> Result<()> {
        if !self.force_tar_mode && !needs_host_disk_file(guest_rel) {
            if let Some(ref mut pw) = self.pack_writer {
                pw.add_dir(guest_rel, mode, 0)?;
                self.total_entries += 1;
                return Ok(());
            }
        }
        if !self.claim_dir_path(guest_rel) {
            return Ok(());
        }
        const MAX_SHARD_ENTRIES: u64 = 10_000;
        if self.cur_entries > 0 && self.cur_entries >= MAX_SHARD_ENTRIES {
            self.flush_shard()?;
        }
        self.ensure_open()?;
        let w = self.cur_writer.as_mut().unwrap();
        let dir_rel = format!("{}/", guest_rel.trim_matches('/'));
        let rb = dir_rel.as_bytes();
        if rb.len() > 100 {
            write_gnu_long_record(w, b'L', rb)?;
        }
        write_tar_header(w, rb, mode, 0, b'5', b"")?;
        self.cur_entries += 1;
        self.total_entries += 1;
        self.cur_bytes += if rb.len() > 100 { 1536 } else { 512 };
        Ok(())
    }

    pub(super) fn write_virtual_symlink(&mut self, guest_rel: &str, target: &str) -> Result<()> {
        if !self.force_tar_mode && !needs_host_disk_file(guest_rel) {
            if let Some(ref mut pw) = self.pack_writer {
                pw.add_symlink(guest_rel, target, 0)?;
                self.total_entries += 1;
                self.record_manifest(guest_rel);
                return Ok(());
            }
        }
        let mut payload =
            Vec::with_capacity(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC.len() + target.len());
        payload.extend_from_slice(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC);
        payload.extend_from_slice(target.as_bytes());
        self.write_tar_bytes(guest_rel, 0o644, &payload)
    }

    /// Pack the small locally-staged overlay directory (`ios_root`, containing normalized
    /// daemon Mach-Os, patched `launchd.plist`, IOKit registry, and `ios-system-targets.json`)
    /// into the final shard(s) so `ios-root` on device has all post-processed files.
    pub(super) fn pack_local_dir(&mut self, base: &Path) -> Result<()> {
        if !base.is_dir() {
            return Ok(());
        }
        let prev_force = self.force_tar_mode;
        self.force_tar_mode = true;
        let res = self.pack_local_dir_inner(base);
        self.force_tar_mode = prev_force;
        res
    }

    pub(super) fn pack_local_dir_inner(&mut self, base: &Path) -> Result<()> {
        let mut stack = vec![(base.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = stack.pop() {
            super::check_cancelled()?;
            let mut entries: Vec<fs::DirEntry> = fs::read_dir(&dir)
                .map_err(|e| format!("read_dir {}: {e}", dir.display()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            entries.sort_by_key(|e| e.file_name());
            for ent in entries {
                let name = ent.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                let rel = if prefix.is_empty() {
                    name_str.to_string()
                } else {
                    format!("{prefix}/{name_str}")
                };
                let path = ent.path();
                let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
                if meta.file_type().is_symlink() {
                    #[cfg(unix)]
                    if let Ok(target) = fs::read_link(&path) {
                        self.write_virtual_symlink(&rel, &target.to_string_lossy())?;
                    }
                    continue;
                }
                if meta.is_dir() {
                    let is_empty = fs::read_dir(&path)
                        .map(|mut rd| rd.next().is_none())
                        .unwrap_or(false);
                    if is_empty {
                        if !self.claim_dir_path(&rel) {
                            continue;
                        }
                        self.ensure_open()?;
                        let w = self.cur_writer.as_mut().unwrap();
                        let dir_rel = format!("{rel}/");
                        let rb = dir_rel.as_bytes();
                        if rb.len() > 100 {
                            write_gnu_long_record(w, b'L', rb)?;
                        }
                        write_tar_header(w, rb, 0o755, 0, b'5', b"")?;
                        self.cur_entries += 1;
                        self.total_entries += 1;
                    } else {
                        stack.push((path, rel));
                    }
                } else if meta.is_file() {
                    #[cfg(unix)]
                    let mode = {
                        use std::os::unix::fs::PermissionsExt;
                        meta.permissions().mode() & 0o7777
                    };
                    #[cfg(not(unix))]
                    let mode = 0o755u32;
                    let size = meta.len();
                    self.write_tar_spill_file(&rel, mode, &path, size)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<(u64, u64)> {
        self.flush_shard()?;
        if let Some(pw) = self.pack_writer.take() {
            super::emit_progress(96, "正在封装标准只读 EROFS 镜像 (rootfs.erofs)...");
            let stats = pw.finish()?;
            (self.on_shard)(0, stats.path, stats.entry_count as u64, stats.total_bytes)?;
        }
        if let Some(mut mw) = self.manifest_out.take() {
            if self.manifest_count > 0 && mw.flush().is_ok() {
                ipsw_fs::drop_file_page_cache(mw.get_ref());
                drop(mw);
                let _ = fs::rename(&self.manifest_tmp, &self.manifest_final);
            } else {
                drop(mw);
                let _ = fs::remove_file(&self.manifest_tmp);
            }
        }
        Ok((self.total_entries, self.total_bytes))
    }
}

// ============================================================================
// 5. POSIX/GNU Tar Packager Preserving Symlinks & Modes (`ios-root.tar`)
// ============================================================================

pub(super) fn write_tar_octal(field: &mut [u8], mut val: u64) {
    let n = field.len();
    if n == 0 {
        return;
    }
    field[n - 1] = 0;
    for i in (0..n - 1).rev() {
        field[i] = b'0' + ((val & 7) as u8);
        val >>= 3;
    }
}

pub(super) fn write_tar_header<W: Write>(
    out: &mut W,
    name: &[u8],
    mode: u32,
    size: u64,
    typeflag: u8,
    linkname: &[u8],
) -> Result<()> {
    let mut hdr = [0u8; 512];
    let nlen = name.len().min(100);
    hdr[..nlen].copy_from_slice(&name[..nlen]);
    write_tar_octal(&mut hdr[100..108], mode as u64);
    write_tar_octal(&mut hdr[108..116], 0);
    write_tar_octal(&mut hdr[116..124], 0);
    write_tar_octal(&mut hdr[124..136], size);
    write_tar_octal(&mut hdr[136..148], 0);
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    let llen = linkname.len().min(100);
    hdr[157..157 + llen].copy_from_slice(&linkname[..llen]);
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let cksum: u64 = hdr.iter().map(|&b| b as u64).sum();
    write_tar_octal(&mut hdr[148..155], cksum);
    hdr[155] = b' ';
    out.write_all(&hdr).map_err(|e| e.to_string())
}

pub(super) fn write_gnu_long_record<W: Write>(out: &mut W, typeflag: u8, text: &[u8]) -> Result<()> {
    let payload_len = text.len() + 1;
    write_tar_header(
        out,
        b"././@LongLink",
        0o644,
        payload_len as u64,
        typeflag,
        b"",
    )?;
    out.write_all(text).map_err(|e| e.to_string())?;
    out.write_all(&[0u8]).map_err(|e| e.to_string())?;
    let pad = (512 - (payload_len % 512)) % 512;
    if pad > 0 {
        out.write_all(&[0u8; 512][..pad])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) fn pack_tar_entry_recursive<W: Write>(
    out: &mut W,
    base: &Path,
    cur: &Path,
    buf: &mut [u8],
    count: &mut u64,
) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(cur)
        .map_err(|e| format!("read_dir {}: {e}", cur.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    entries.sort_by_key(|e| e.file_name());

    for ent in entries {
        if (*count).is_multiple_of(64) {
            super::check_cancelled()?;
        }
        let path = ent.path();
        let rel = path
            .strip_prefix(base)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        let ft = meta.file_type();
        let rel_bytes = rel.as_bytes();

        if ft.is_symlink() {
            let target = fs::read_link(&path).map_err(|e| e.to_string())?;
            let target_str = target.to_string_lossy();
            let target_bytes = target_str.as_bytes();
            if rel_bytes.len() > 100 {
                write_gnu_long_record(out, b'L', rel_bytes)?;
            }
            if target_bytes.len() > 100 {
                write_gnu_long_record(out, b'K', target_bytes)?;
            }
            write_tar_header(out, rel_bytes, 0o777, 0, b'2', target_bytes)?;
            *count += 1;
        } else if ft.is_dir() {
            if rel_bytes.len() > 100 {
                write_gnu_long_record(out, b'L', rel_bytes)?;
            }
            write_tar_header(out, rel_bytes, 0o755, 0, b'5', b"")?;
            *count += 1;
            pack_tar_entry_recursive(out, base, &path, buf, count)?;
        } else if ft.is_file() {
            if let Some(target) = ipsw_fs::read_virtual_symlink(&path) {
                let target_bytes = target.as_bytes();
                if rel_bytes.len() > 100 {
                    write_gnu_long_record(out, b'L', rel_bytes)?;
                }
                if target_bytes.len() > 100 {
                    write_gnu_long_record(out, b'K', target_bytes)?;
                }
                write_tar_header(out, rel_bytes, 0o777, 0, b'2', target_bytes)?;
                *count += 1;
                continue;
            }
            let size = meta.len();
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                if (meta.permissions().mode() & 0o111) != 0 {
                    0o755
                } else {
                    0o644
                }
            };
            #[cfg(not(unix))]
            let mode = 0o755;

            if rel_bytes.len() > 100 {
                write_gnu_long_record(out, b'L', rel_bytes)?;
            }
            write_tar_header(out, rel_bytes, mode, size, b'0', b"")?;
            let mut f = File::open(&path).map_err(|e| e.to_string())?;
            let mut written = 0u64;
            while written < size {
                let want = ((size - written) as usize).min(buf.len());
                let n = f.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err(format!("unexpected EOF packing {}", path.display()));
                }
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                written += n as u64;
            }
            let pad = ((512 - (size % 512)) % 512) as usize;
            if pad > 0 {
                out.write_all(&[0u8; 512][..pad])
                    .map_err(|e| e.to_string())?;
            }
            *count += 1;
        }
    }
    Ok(())
}

pub fn pack_directory_with_symlinks_tar(src_dir: &Path, out_tar: &Path) -> Result<u64> {
    if let Some(p) = out_tar.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let f = File::create(out_tar).map_err(|e| e.to_string())?;
    let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, f);
    let mut buf = vec![0u8; 512 * 1024];
    let mut count = 0u64;
    pack_tar_entry_recursive(&mut writer, src_dir, src_dir, &mut buf, &mut count)?;
    // Two 512-byte zero EOF blocks
    writer
        .write_all(&[0u8; 1024])
        .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    Ok(count)
}

/// Pack `src_dir` into bounded-size `.tar` shards (default e.g. 128 MiB each)
/// keeping HarmonyOS virtual-symlink files as plain regular files (no TAR
/// `SYMTYPE`, since OHOS SELinux blocks `symlink()` in `/bin/tar -xf`), and
/// invoke `on_shard(shard_path, shard_index, shard_bytes, total_entries)` for
/// each shard so callers can stream-unpack directly into the target sandbox
/// without ever materializing a multi-GB `ios-root.tar` on disk.
pub fn sync_directory_sharded_tars<F>(
    src_dir: &Path,
    shard_dir: &Path,
    max_shard_bytes: u64,
    mut on_shard: F,
) -> Result<(u64, u64)>
where
    F: FnMut(&Path, usize, u64, u64) -> Result<()>,
{
    fs::create_dir_all(shard_dir).map_err(|e| e.to_string())?;
    let max_bytes = max_shard_bytes.max(4 * 1024 * 1024);
    let mut buf = vec![0u8; 512 * 1024];
    let shard_path = shard_dir.join("ios-root-shard.tar");

    struct ShardState {
        writer: std::io::BufWriter<File>,
        shard_bytes: u64,
        shard_entries: u64,
        shard_index: usize,
        total_entries: u64,
        total_bytes: u64,
    }

    let open_shard = |path: &Path| -> Result<std::io::BufWriter<File>> {
        let f = File::create(path).map_err(|e| e.to_string())?;
        Ok(std::io::BufWriter::with_capacity(1024 * 1024, f))
    };

    let mut state = ShardState {
        writer: open_shard(&shard_path)?,
        shard_bytes: 0,
        shard_entries: 0,
        shard_index: 0,
        total_entries: 0,
        total_bytes: 0,
    };

    let flush_shard = |st: &mut ShardState,
                       shard_path: &Path,
                       on_shard: &mut F,
                       reopen: bool|
     -> Result<()> {
        if st.shard_entries == 0 {
            return Ok(());
        }
        st.writer
            .write_all(&[0u8; 1024])
            .map_err(|e| e.to_string())?;
        st.writer.flush().map_err(|e| e.to_string())?;
        let actual_bytes = fs::metadata(shard_path).map(|m| m.len()).unwrap_or(st.shard_bytes);
        st.shard_index += 1;
        st.total_bytes += actual_bytes;
        on_shard(shard_path, st.shard_index, actual_bytes, st.total_entries)?;
        let _ = fs::remove_file(shard_path);
        st.shard_bytes = 0;
        st.shard_entries = 0;
        if reopen {
            st.writer = open_shard(shard_path)?;
        }
        Ok(())
    };

    fn walk_sharded<F: FnMut(&Path, usize, u64, u64) -> Result<()>>(
        base: &Path,
        dir: &Path,
        shard_path: &Path,
        max_bytes: u64,
        buf: &mut [u8],
        st: &mut ShardState,
        on_shard: &mut F,
        flush_shard: &dyn Fn(&mut ShardState, &Path, &mut F, bool) -> Result<()>,
    ) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let path = ent.path();
            let rel = path.strip_prefix(base).map_err(|e| e.to_string())?;
            let rel_str = rel.to_string_lossy();
            let rel_bytes = rel_str.as_bytes();
            let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            let ft = meta.file_type();
            if ft.is_dir() {
                if rel_bytes.len() > 100 {
                    write_gnu_long_record(&mut st.writer, b'L', rel_bytes)?;
                    st.shard_bytes += 1024;
                }
                write_tar_header(&mut st.writer, rel_bytes, 0o755, 0, b'5', b"")?;
                st.shard_bytes += 512;
                st.shard_entries += 1;
                st.total_entries += 1;
                walk_sharded(base, &path, shard_path, max_bytes, buf, st, on_shard, flush_shard)?;
            } else if ft.is_symlink() {
                // Convert host symlink into Harmonios virtual symlink regular file so
                // HarmonyOS `/bin/tar -xf` extracts it cleanly without `symlink()` EPERM.
                let target = fs::read_link(&path).map_err(|e| e.to_string())?;
                let target_str = target.to_string_lossy();
                let mut payload =
                    Vec::with_capacity(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC.len() + target_str.len());
                payload.extend_from_slice(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC);
                payload.extend_from_slice(target_str.as_bytes());
                let size = payload.len() as u64;
                if rel_bytes.len() > 100 {
                    write_gnu_long_record(&mut st.writer, b'L', rel_bytes)?;
                    st.shard_bytes += 1024;
                }
                write_tar_header(&mut st.writer, rel_bytes, 0o644, size, b'0', b"")?;
                st.writer.write_all(&payload).map_err(|e| e.to_string())?;
                let pad = ((512 - (size % 512)) % 512) as usize;
                if pad > 0 {
                    st.writer.write_all(&[0u8; 512][..pad]).map_err(|e| e.to_string())?;
                }
                st.shard_bytes += 512 + size + pad as u64;
                st.shard_entries += 1;
                st.total_entries += 1;
            } else if ft.is_file() {
                let size = meta.len();
                if st.shard_entries > 0 && st.shard_bytes + size + 1024 > max_bytes {
                    flush_shard(st, shard_path, on_shard, true)?;
                }
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    if (meta.permissions().mode() & 0o111) != 0 {
                        0o755
                    } else {
                        0o644
                    }
                };
                #[cfg(not(unix))]
                let mode = 0o755;

                if rel_bytes.len() > 100 {
                    write_gnu_long_record(&mut st.writer, b'L', rel_bytes)?;
                    st.shard_bytes += 1024;
                }
                write_tar_header(&mut st.writer, rel_bytes, mode, size, b'0', b"")?;
                let mut f = File::open(&path).map_err(|e| e.to_string())?;
                let mut written = 0u64;
                while written < size {
                    let want = ((size - written) as usize).min(buf.len());
                    let n = f.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Err(format!("unexpected EOF packing {}", path.display()));
                    }
                    st.writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                    written += n as u64;
                }
                let pad = ((512 - (size % 512)) % 512) as usize;
                if pad > 0 {
                    st.writer
                        .write_all(&[0u8; 512][..pad])
                        .map_err(|e| e.to_string())?;
                }
                st.shard_bytes += 512 + size + pad as u64;
                st.shard_entries += 1;
                st.total_entries += 1;
            }
            if st.shard_bytes >= max_bytes {
                flush_shard(st, shard_path, on_shard, true)?;
            }
        }
        Ok(())
    }

    walk_sharded(
        src_dir,
        src_dir,
        &shard_path,
        max_bytes,
        &mut buf,
        &mut state,
        &mut on_shard,
        &flush_shard,
    )?;
    flush_shard(&mut state, &shard_path, &mut on_shard, false)?;
    Ok((state.total_entries, state.total_bytes))
}

