use super::super::ipsw_fs;
use super::config::*;
use super::launchd_staging::*;
use super::patches_registry::*;
use super::rootfs_browser::*;
use super::simulator_prep::*;
use super::tar_shard::*;
use serde_json::json;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use zip::write::FileOptions;
use zip::ZipWriter;

use super::*;

#[test]
fn arm64_branch_encodes_forward_and_backward_jumps() {
    // Forward +0x36F824 (0x184301BB4 -> 0x1846713D8)
    let b = arm64_unconditional_branch(0x0001_8430_1BB4, 0x0001_8467_13D8).unwrap();
    assert_eq!(b, 0x140d_be09);
    // Backward -4
    assert_eq!(arm64_unconditional_branch(0x1004, 0x1000).unwrap(), 0x17ff_ffff);
}

#[test]
fn tv_launchd_preserves_only_the_matching_launcher() {
    let root = std::env::temp_dir().join(format!("hm-tv-launch-{}", std::process::id()));
    let xpc = root.join("System/Library/xpc");
    let cache = root.join("System/Library/Caches/harmonios");
    fs::create_dir_all(&xpc).unwrap();
    fs::create_dir_all(&cache).unwrap();
    let mut jobs = plist::Dictionary::new();
    for board in ["PineBoard", "BreadBoard"] {
        let mut job = plist::Dictionary::new();
        job.insert("Label".into(), format!("com.apple.{board}").into());
        job.insert("Program".into(), format!("/bin/{board}").into());
        job.insert("RunAtLoad".into(), true.into());
        job.insert("KeepAlive".into(), true.into());
        jobs.insert(board.into(), job.into());
    }
    let mut doc = plist::Dictionary::new();
    doc.insert("LaunchDaemons".into(), jobs.into());
    write_xml_plist(&xpc.join("launchd.plist"), doc).unwrap();
    for (model, eager) in [("AppleTV14,1", "PineBoard"), ("HomeAccessory17,1", "BreadBoard"), ("iPhone14,8", "")] {
        fs::write(cache.join("identity"), format!("machine={model}\n")).unwrap();
        let programs = prune_launchd_cache_and_collect_programs(&root).unwrap();
        let doc = plist::Value::from_file(xpc.join("launchd.plist")).unwrap();
        let jobs = doc.as_dictionary().unwrap()["LaunchDaemons"].as_dictionary().unwrap();
        for board in ["PineBoard", "BreadBoard"] {
            assert!(programs.contains(&format!("/bin/{board}")));
            let job = jobs[board].as_dictionary().unwrap();
            for key in ["RunAtLoad", "KeepAlive"] {
                assert_eq!(job.get(key).and_then(plist::Value::as_boolean) == Some(true), board == eager);
            }
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn tv_firmware_rejects_mismatched_or_unsupported_models() {
    let path = std::env::temp_dir().join(format!("hm-tv-model-{}.ipsw", std::process::id()));
    for (model, target) in [
        ("AppleTV14,1", "tvOS"), ("HomeAccessory17,1", "HomeView"),
        ("HomeAccessory17,2", ""), ("iPhone14,8", "iOS"),
    ] {
        let mut tree = vec![1, 0, 0, 0, 0, 0, 0, 0];
        tree.extend_from_slice(b"model");
        tree.resize(40, 0);
        tree.extend_from_slice(&(model.len() as u32 + 1).to_le_bytes());
        tree.extend_from_slice(model.as_bytes());
        tree.push(0);
        tree.resize(tree.len().next_multiple_of(4), 0);
        let mut zip = ZipWriter::new(File::create(&path).unwrap());
        zip.start_file("Firmware/all_flash/DeviceTree.board.im4p", FileOptions::default()).unwrap();
        zip.write_all(&tree).unwrap();
        zip.finish().unwrap();
        for label in ["tvOS", "HomeView", "iOS"] {
            assert_eq!(validate_tv_firmware(&path, label).is_ok(), label == target, "{model} {label}");
        }
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn combined_homeview_restore_selects_tabletop_image_and_tree() {
    let path = std::env::temp_dir().join(format!("hm-homeview-{}.ipsw", std::process::id()));
    let mut zip = ZipWriter::new(File::create(&path).unwrap());
    let opts = FileOptions::default();
    let mut identities = Vec::new();
    for board in ["wall", "j490ap"] {
        zip.start_file(format!("Firmware/all_flash/DeviceTree.{board}.im4p"), opts).unwrap();
        zip.write_all(board.as_bytes()).unwrap();
        zip.start_file(format!("{board}.dmg"), opts).unwrap();
        zip.write_all(b"image").unwrap();
        identities.push(json!({
            "Info": {"DeviceClass": board},
            "Manifest": {"OS": {"Info": {"Path": format!("{board}.dmg")}}}
        }));
    }
    zip.start_file("BuildManifest.plist", opts).unwrap();
    plist::to_writer_xml(&mut zip, &json!({"BuildIdentities": identities})).unwrap();
    zip.finish().unwrap();
    let summary = ipsw_fs::inspect_ipsw(&path).unwrap();
    assert_eq!(summary.rootfs_member.as_deref(), Some("j490ap.dmg"));
    assert_eq!(find_device_tree_member_in_ipsw(&path).unwrap().1, b"j490ap");
    fs::remove_file(path).unwrap();
}

#[test]
fn prepares_data_volume_apfs_disk_and_prunes_launchd_plist() {
    let dir = std::env::temp_dir().join(format!("hm-ios-prep-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let root = dir.join("ios-root");
    fs::create_dir_all(root.join("System/Library/CoreServices")).unwrap();
    fs::create_dir_all(root.join("System/Library/xpc")).unwrap();

    let mut sv = plist::Dictionary::new();
    sv.insert("ProductVersion".into(), plist::Value::String("27.0".into()));
    sv.insert("ProductBuildVersion".into(), plist::Value::String("24A437".into()));
    write_xml_plist(&root.join("System/Library/CoreServices/SystemVersion.plist"), sv).unwrap();

    // Synthetic launchd.plist with 1 core job, 1 disabled job, and 1 on-demand job
    let mut lds = plist::Dictionary::new();
    let mut sb = plist::Dictionary::new();
    sb.insert("Label".into(), plist::Value::String("com.apple.SpringBoard".into()));
    sb.insert(
        "Program".into(),
        plist::Value::String("/System/Library/CoreServices/SpringBoard.app/SpringBoard".into()),
    );
    sb.insert("RunAtLoad".into(), plist::Value::Boolean(true));
    lds.insert("sb.plist".into(), plist::Value::Dictionary(sb));

    let mut wd = plist::Dictionary::new();
    wd.insert("Label".into(), plist::Value::String("com.apple.watchdogd".into()));
    wd.insert("Program".into(), plist::Value::String("/usr/libexec/watchdogd".into()));
    wd.insert("RunAtLoad".into(), plist::Value::Boolean(true));
    lds.insert("wd.plist".into(), plist::Value::Dictionary(wd));

    let mut other = plist::Dictionary::new();
    other.insert("Label".into(), plist::Value::String("com.apple.dasd".into()));
    other.insert("Program".into(), plist::Value::String("/usr/libexec/dasd".into()));
    other.insert("RunAtLoad".into(), plist::Value::Boolean(true));
    other.insert("KeepAlive".into(), plist::Value::Boolean(true));
    lds.insert("other.plist".into(), plist::Value::Dictionary(other));

    let mut act = plist::Dictionary::new();
    act.insert("Label".into(), plist::Value::String("com.apple.mobileactivationd".into()));
    act.insert("Program".into(), plist::Value::String("/usr/libexec/mobileactivationd".into()));
    act.insert("RunAtLoad".into(), plist::Value::Boolean(true));
    act.insert("KeepAlive".into(), plist::Value::Boolean(true));
    lds.insert("act.plist".into(), plist::Value::Dictionary(act));

    let mut doc = plist::Dictionary::new();
    doc.insert("LaunchDaemons".into(), plist::Value::Dictionary(lds));
    plist::Value::Dictionary(doc)
        .to_file_binary(root.join("System/Library/xpc/launchd.plist"))
        .unwrap();

    let progs = prepare_ios_data_volume_and_launchd(&root, false).unwrap();
    assert!(progs.contains(&"/System/Library/CoreServices/SpringBoard.app/SpringBoard".to_string()));
    assert!(!progs.contains(&"/usr/libexec/watchdogd".to_string()));
    assert!(progs.contains(&"/usr/libexec/mobileactivationd".to_string()));

    // Verify NXSB disk superblock was synthesized cleanly
    let disk_bytes = fs::read(dir.join("disks/disk0s1")).unwrap();
    assert_eq!(&disk_bytes[32..36], b"NXSB");

    // Verify pruned launchd.plist
    let pruned = plist::Value::from_file(root.join("System/Library/xpc/launchd.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let p_lds = pruned.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
    assert!(p_lds.contains_key("sb.plist"));
    assert!(!p_lds.contains_key("wd.plist"));
    let p_other = p_lds.get("other.plist").unwrap().as_dictionary().unwrap();
    assert!(!p_other.contains_key("RunAtLoad"));
    assert!(!p_other.contains_key("KeepAlive"));
    assert!(p_lds.contains_key("act.plist"));
    let p_act = p_lds.get("act.plist").unwrap().as_dictionary().unwrap();
    assert!(!p_act.contains_key("RunAtLoad"));
    assert!(!p_act.contains_key("KeepAlive"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rootfs_full_extraction_only_skips_dyld_cache_and_vm() {
    // Must only skip raw dyld shared cache blobs (compiled into libhm_ioscache.so) and private/var/vm.
    assert!(should_skip_rootfs_entry(
        "System/Library/Caches/com.apple.dyld",
        "com.apple.dyld",
        true
    ));
    assert!(should_skip_rootfs_entry(
        "System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e",
        "dyld_shared_cache_arm64e",
        false
    ));
    assert!(should_skip_rootfs_entry(
        "System/DriverKit/System/Library/dyld/dyld_shared_cache_arm64e",
        "dyld_shared_cache_arm64e",
        false
    ));
    assert!(should_skip_rootfs_entry(
        "private/var/vm/swapfile0",
        "swapfile0",
        false
    ));

    // Everything else (fonts, frameworks, keyboards, localizations, assets, apps) must be kept with no size cap.
    assert!(!should_skip_rootfs_entry(
        "System/Library/Fonts/Core/SFUI.ttf",
        "SFUI.ttf",
        false
    ));
    assert!(!should_skip_rootfs_entry(
        "System/Library/PrivateFrameworks/FontServices.framework/CorePrivate/PingFangUI.ttc",
        "PingFangUI.ttc",
        false
    ));
    assert!(!should_skip_rootfs_entry(
        "System/Library/PrivateFrameworks/CoreUI.framework/fr.lproj",
        "fr.lproj",
        true
    ));
    assert!(!should_skip_rootfs_entry(
        "System/Library/PrivateFrameworks/Foo.framework/Model.mlmodelc",
        "Model.mlmodelc",
        true
    ));
    assert!(!should_skip_rootfs_entry(
        "System/Library/Speech/Voices",
        "Voices",
        true
    ));
    assert!(!should_skip_rootfs_entry(
        "System/Library/Caches/harmonios/.rootfs_extract_version",
        ".rootfs_extract_version",
        false
    ));
    assert_eq!(
        max_bytes_for_rootfs_entry(
            "System/Library/PrivateFrameworks/FontServices.framework/CorePrivate/PingFangUI.ttc",
            "PingFangUI.ttc"
        ),
        None
    );
    assert_eq!(
        max_bytes_for_rootfs_entry(
            "System/Library/PrivateFrameworks/VisionCore.framework/weights.bin",
            "weights.bin"
        ),
        None
    );
    assert!(is_kept_lproj_dir("Base.lproj"));
    assert!(is_kept_lproj_dir("en.lproj"));
    assert!(is_kept_lproj_dir("zh-Hans.lproj"));
}

#[test]
fn resolve_virtual_dest_traverses_virtual_symlinks() {
    let dir = std::env::temp_dir().join(format!(
        "harmonios_virtual_dest_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("private/var/db")).unwrap();
    let mut symlinks_supported = false;
    ipsw_fs::write_symlink_or_virtual(
        "private/var",
        &dir.join("var"),
        &mut symlinks_supported,
    )
    .unwrap();
    let resolved = ipsw_fs::resolve_virtual_dest(&dir, "var/db/daemon").unwrap();
    assert_eq!(resolved, dir.join("private/var/db/daemon"));

    fs::write(dir.join("regular_file"), b"x").unwrap();
    assert!(ipsw_fs::resolve_virtual_dest(&dir, "regular_file/sub/bin").is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pack_tar_converts_virtual_symlinks_to_tar_symlink_entries() {
    let dir = std::env::temp_dir().join(format!(
        "harmonios_virtual_symlink_tar_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("usr/lib")).unwrap();
    let real_path = dir.join("usr/lib/real.dylib");
    fs::write(&real_path, b"dylib-bytes").unwrap();

    let link_path = dir.join("usr/lib/alias.dylib");
    let mut symlinks_supported = false;
    ipsw_fs::write_symlink_or_virtual("real.dylib", &link_path, &mut symlinks_supported).unwrap();
    assert_eq!(
        fs::read(&link_path).unwrap(),
        b"\x7fHMSYMLINK1\nreal.dylib"
    );
    assert_eq!(
        ipsw_fs::resolve_virtual_file(&dir, &link_path).as_deref(),
        Some(real_path.as_path())
    );

    let tar_path = dir.join("out.tar");
    let count = pack_directory_with_symlinks_tar(&dir, &tar_path).unwrap();
    assert!(count >= 2);

    let tar_bytes = fs::read(&tar_path).unwrap();
    let mut off = 0usize;
    let mut found_alias = false;
    while off + 512 <= tar_bytes.len() {
        let hdr = &tar_bytes[off..off + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = std::str::from_utf8(&hdr[..name_end]).unwrap();
        let typeflag = hdr[156];
        let link_end = hdr[157..257].iter().position(|&b| b == 0).unwrap_or(100);
        let linkname = std::str::from_utf8(&hdr[157..157 + link_end]).unwrap();
        let size_end = hdr[124..136]
            .iter()
            .position(|&b| b == 0 || b == b' ')
            .unwrap_or(12);
        let size_str = std::str::from_utf8(&hdr[124..124 + size_end]).unwrap();
        let size = u64::from_str_radix(size_str, 8).unwrap_or(0) as usize;
        if name == "usr/lib/alias.dylib" {
            assert_eq!(typeflag, b'2');
            assert_eq!(linkname, "real.dylib");
            assert_eq!(size, 0);
            found_alias = true;
        }
        let padded = size.div_ceil(512) * 512;
        off += 512 + padded;
    }
    assert!(found_alias, "missing tar symlink entry for usr/lib/alias.dylib");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn needs_local_stage_keeps_execs_and_streams_assets() {
    assert!(needs_local_ios_root_stage("sbin/launchd", "launchd"));
    assert!(needs_local_ios_root_stage("usr/lib/dyld", "dyld"));
    assert!(needs_local_ios_root_stage(
        "usr/lib/libobjc-trampolines.dylib",
        "libobjc-trampolines.dylib"
    ));
    assert!(needs_local_ios_root_stage(
        "Applications/Calculator.app/Info.plist",
        "Info.plist"
    ));
    assert!(needs_local_ios_root_stage(
        "Applications/Calculator.app/Calculator",
        "Calculator"
    ));
    assert!(needs_local_ios_root_stage(
        "System/Library/LaunchDaemons/com.apple.SpringBoard.plist",
        "com.apple.SpringBoard.plist"
    ));
    // Heavy assets/resources must stream straight into tar shards without local staging
    assert!(!needs_local_ios_root_stage(
        "Applications/Calculator.app/AppIcon60x60@2x.png",
        "AppIcon60x60@2x.png"
    ));
    assert!(!needs_local_ios_root_stage(
        "Applications/Calculator.app/Assets.car",
        "Assets.car"
    ));
    assert!(!needs_local_ios_root_stage(
        "System/Library/PrivateFrameworks/CoreUI.framework/Assets.car",
        "Assets.car"
    ));
    assert!(!needs_local_ios_root_stage(
        "Library/Wallpaper/iPhone/wallpaper.png",
        "wallpaper.png"
    ));
}

#[test]
fn streaming_tar_shard_writer_packs_bytes_symlinks_long_paths_and_local_dir() {
    let base = std::env::temp_dir().join(format!("hm_stream_shard_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let sysroot = base.join("sysroot");
    let shards_dir = base.join("shards");
    let local_overlay = base.join("local");
    fs::create_dir_all(local_overlay.join("sbin")).unwrap();
    fs::write(local_overlay.join("sbin/launchd"), b"fake-launchd").unwrap();

    let emitted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(usize, PathBuf, u64, u64)>::new()));
    let emitted_cb = emitted.clone();
    let mut sw = StreamingTarShardWriter::new(
        &sysroot,
        &shards_dir,
        16 * 1024 * 1024,
        Box::new(move |idx, path, entries, bytes| {
            emitted_cb.borrow_mut().push((idx, path, entries, bytes));
            Ok(())
        }),
    )
    .unwrap();

    let long_path = format!(
        "System/Library/PrivateFrameworks/{}/Resources/data.bin",
        "VeryLongFrameworkNameSegment".repeat(4)
    );
    assert!(long_path.len() > 100);
    sw.write_streamed_payload(&long_path, ipsw_fs::StreamedPayload::Bytes(b"hello-stream"))
        .unwrap();
    sw.write_streamed_payload("var", ipsw_fs::StreamedPayload::Symlink("private/var"))
        .unwrap();
    sw.pack_local_dir(&local_overlay).unwrap();
    let (total_entries, total_bytes) = sw.finish().unwrap();

    assert_eq!(total_entries, 3);
    assert!(total_bytes > 20);
    let shards = emitted.borrow();
    assert_eq!(shards.len(), 1);
    assert!(shards[0].1.is_file());
    let manifest_text = fs::read_to_string(sysroot.join(ROOTFS_MANIFEST_FILE)).unwrap();
    assert!(manifest_text.contains(&long_path));
    assert!(manifest_text.contains("sbin/launchd"));
    assert!(manifest_text.contains("var"));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn streaming_tar_shard_writer_skips_cross_volume_dir_file_conflicts_and_cryptex_self_symlinks() {
    assert_eq!(
        ipsw_fs::normalize_cryptex_symlink_target(
            "System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
            "/System/Cryptexes/OS/System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
        ),
        None
    );
    assert_eq!(
        ipsw_fs::normalize_cryptex_symlink_target(
            "System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
            "../../../../System/Cryptexes/OS/System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
        ),
        None
    );
    assert_eq!(
        ipsw_fs::normalize_cryptex_symlink_target(
            "System/Library/Foo",
            "/System/Cryptexes/OS/System/Library/Bar",
        )
        .as_deref(),
        Some("/System/Library/Bar")
    );
    assert_eq!(
        ipsw_fs::normalize_cryptex_symlink_target("var", "private/var").as_deref(),
        Some("private/var")
    );

    let base = std::env::temp_dir().join(format!(
        "hm_stream_conflict_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let sysroot = base.join("sysroot");
    let shards_dir = base.join("shards");
    let unpack_dir = base.join("unpacked");
    let local_overlay = base.join("local");
    fs::create_dir_all(&unpack_dir).unwrap();
    fs::create_dir_all(local_overlay.join("var/db")).unwrap();
    fs::write(local_overlay.join("var/db/bad.txt"), b"should-skip").unwrap();
    fs::create_dir_all(
        local_overlay.join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle"),
    )
    .unwrap();
    fs::write(
        local_overlay
            .join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle/Info.plist"),
        b"<plist/>",
    )
    .unwrap();

    let emitted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
    let emitted_cb = emitted.clone();
    let mut sw = StreamingTarShardWriter::new(
        &sysroot,
        &shards_dir,
        16 * 1024 * 1024,
        Box::new(move |_idx, path, _entries, _bytes| {
            emitted_cb.borrow_mut().push(path);
            Ok(())
        }),
    )
    .unwrap();

    sw.write_streamed_payload(
        "System/Library/Accounts/DataclassOwners/Bookmarks.bundle/Data.bin",
        ipsw_fs::StreamedPayload::Bytes(b"real-cryptex-data"),
    )
    .unwrap();
    sw.write_streamed_payload(
        "System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
        ipsw_fs::StreamedPayload::Symlink("/some/other/target"),
    )
    .unwrap();
    sw.write_streamed_payload("var", ipsw_fs::StreamedPayload::Symlink("private/var"))
        .unwrap();
    sw.write_streamed_payload(
        "var/sub/conflict.txt",
        ipsw_fs::StreamedPayload::Bytes(b"x"),
    )
    .unwrap();
    sw.pack_local_dir(&local_overlay).unwrap();
    let skipped = sw.skipped_conflicts;
    let _ = sw.finish().unwrap();
    assert!(skipped >= 3, "expected at least 3 skipped conflicts, got {skipped}");

    for shard in emitted.borrow().iter() {
        let status = std::process::Command::new("tar")
            .args(["-xmof"])
            .arg(shard)
            .arg("-C")
            .arg(&unpack_dir)
            .output()
            .expect("spawn tar");
        assert!(
            status.status.success(),
            "tar -xmof failed on {}: stdout={} stderr={}",
            shard.display(),
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        );
    }
    assert!(unpack_dir
        .join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle/Data.bin")
        .is_file());
    assert!(unpack_dir
        .join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle/Info.plist")
        .is_file());
    assert!(unpack_dir.join("var").is_file());
    let _ = fs::remove_dir_all(&base);
}

#[test]
#[ignore = "requires local 11.2 GB iOS 27 IPSW at ~/.harmonios-installer/downloads/iPhone14,8_27.0_24A437_Restore.ipsw"]
fn real_ipsw_streaming_tar_shards_unpack_cleanly_with_zero_conflicts() {
    let home = std::env::var("HOME").unwrap_or_default();
    let ipsw = PathBuf::from(&home)
        .join(".harmonios-installer/downloads/iPhone14,8_27.0_24A437_Restore.ipsw");
    assert!(ipsw.is_file(), "missing real IPSW at {}", ipsw.display());

    let base =
        std::env::temp_dir().join(format!("hm_real_ipsw_stream_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let sysroot = base.join("sysroot");
    let shards_dir = base.join("shards");
    let local_root = base.join("local_ios_root");
    let unpack_dir = base.join("unpacked_ios_root");
    let work_dir = base.join("work");
    let fcs_cache = PathBuf::from(&home).join(".harmonios-installer/fcs_keys");
    fs::create_dir_all(&sysroot).unwrap();
    fs::create_dir_all(&shards_dir).unwrap();
    fs::create_dir_all(&local_root).unwrap();
    fs::create_dir_all(&unpack_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();
    let spill_path = work_dir.join(".spill.tmp");

    let t0 = std::time::Instant::now();
    let summary = ipsw_fs::inspect_ipsw(&ipsw).unwrap();
    let sys_member = summary.system_os_member.as_deref().unwrap();
    let rf_member = summary.rootfs_member.as_deref().unwrap();

    let unpack_dir_cb = unpack_dir.clone();
    let shard_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let shard_count_cb = shard_count.clone();
    let mut sw = StreamingTarShardWriter::new(
        &sysroot,
        &shards_dir,
        128 * 1024 * 1024,
        Box::new(move |idx, shard_path, entries, bytes| {
            let out = std::process::Command::new("tar")
                .args(["-xmof"])
                .arg(&shard_path)
                .arg("-C")
                .arg(&unpack_dir_cb)
                .output()
                .map_err(|e| format!("spawn tar: {e}"))?;
            let _ = fs::remove_file(&shard_path);
            if !out.status.success() {
                return Err(format!(
                    "shard #{idx} ({entries} entries, {bytes} B) tar -xmof FAILED: {}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            shard_count_cb.set(shard_count_cb.get() + 1);
            Ok(())
        }),
    )
    .unwrap();

    let (mut sys_reader, _) = ipsw_fs::ApfsReader::open_ipsw_member(
        &ipsw,
        sys_member,
        &fcs_cache,
        &work_dir,
        |_, _| {},
    )
    .unwrap();
    for vol_idx in 0..sys_reader.volumes().len() {
        sys_reader
            .extract_volume_streaming(
                vol_idx,
                &local_root,
                &spill_path,
                true,
                should_skip_rootfs_entry,
                max_bytes_for_rootfs_entry,
                needs_local_ios_root_stage,
                |rel, payload| sw.write_streamed_payload(rel, payload),
                |_| {},
            )
            .unwrap();
    }
    drop(sys_reader);

    let t_rf = std::time::Instant::now();
    let (mut rf_reader, _) = ipsw_fs::ApfsReader::open_ipsw_member(
        &ipsw,
        rf_member,
        &fcs_cache,
        &work_dir,
        |_, _| {},
    )
    .unwrap();
    let mut rf_bytes = 0u64;
    for vol_idx in 0..rf_reader.volumes().len() {
        let st = rf_reader
            .extract_volume_streaming(
                vol_idx,
                &local_root,
                &spill_path,
                true,
                should_skip_rootfs_entry,
                max_bytes_for_rootfs_entry,
                needs_local_ios_root_stage,
                |rel, payload| sw.write_streamed_payload(rel, payload),
                |_| {},
            )
            .unwrap();
        rf_bytes += st.bytes;
    }
    drop(rf_reader);
    let rf_secs = t_rf.elapsed().as_secs_f64();

    sw.pack_local_dir(&local_root).unwrap();
    let skipped_conflicts = sw.skipped_conflicts;
    let (total_entries, total_bytes) = sw.finish().unwrap();
    let total_secs = t0.elapsed().as_secs_f64();
    eprintln!(
        "REAL IPSW STREAM TEST OK: shards={}, entries={}, bytes={:.1} MB, conflicts_skipped={}, rootfs_rate={:.1} MB/s ({:.1}s), total={:.1}s",
        shard_count.get(),
        total_entries,
        total_bytes as f64 / (1024.0 * 1024.0),
        skipped_conflicts,
        (rf_bytes as f64 / (1024.0 * 1024.0)) / rf_secs.max(0.1),
        rf_secs,
        total_secs
    );

    assert!(
        unpack_dir
            .join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle")
            .is_dir(),
        "Bookmarks.bundle must remain a real directory"
    );
    for app in [
        "Applications/Preferences.app/Info.plist",
        "Applications/Calculator.app/Info.plist",
        "Applications/AppStore.app/Info.plist",
        "Applications/Weather.app/Info.plist",
        "Applications/MobileNotes.app/Info.plist",
        "Applications/Photos.app/Info.plist",
        "Applications/EmojiPoster.app/Info.plist",
    ] {
        assert!(
            unpack_dir.join(app).is_file(),
            "expected system app missing after streaming unpack: {app}"
        );
    }
    let _ = fs::remove_dir_all(&base);
}

fn make_minimal_arm64_mh_bundle() -> Vec<u8> {
    let mut buf = vec![0u8; 0x4000];
    // Mach-O 64-bit header: MH_MAGIC_64, CPU_TYPE_ARM64, subtype=0, MH_BUNDLE=8, ncmds=1, sizeofcmds=152
    buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
    buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
    buf[8..12].copy_from_slice(&0u32.to_le_bytes());
    buf[12..16].copy_from_slice(&8u32.to_le_bytes()); // MH_BUNDLE
    buf[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds
    buf[20..24].copy_from_slice(&152u32.to_le_bytes()); // sizeofcmds = 72 + 80
    buf[24..28].copy_from_slice(&0x0020_0085u32.to_le_bytes()); // flags
    // LC_SEGMENT_64 (0x19), cmdsize = 152
    let seg = 32;
    buf[seg..seg + 4].copy_from_slice(&0x19u32.to_le_bytes());
    buf[seg + 4..seg + 8].copy_from_slice(&152u32.to_le_bytes());
    buf[seg + 8..seg + 14].copy_from_slice(b"__TEXT");
    buf[seg + 24..seg + 32].copy_from_slice(&0u64.to_le_bytes()); // vmaddr
    buf[seg + 32..seg + 40].copy_from_slice(&0x4000u64.to_le_bytes()); // vmsize
    buf[seg + 40..seg + 48].copy_from_slice(&0u64.to_le_bytes()); // fileoff
    buf[seg + 48..seg + 56].copy_from_slice(&0x4000u64.to_le_bytes()); // filesize
    buf[seg + 56..seg + 60].copy_from_slice(&5u32.to_le_bytes()); // maxprot = RX
    buf[seg + 60..seg + 64].copy_from_slice(&5u32.to_le_bytes()); // initprot = RX
    buf[seg + 64..seg + 68].copy_from_slice(&1u32.to_le_bytes()); // nsects = 1
    // section_64 (__text)
    let sec = seg + 72;
    buf[sec..sec + 6].copy_from_slice(b"__text");
    buf[sec + 16..sec + 22].copy_from_slice(b"__TEXT");
    buf[sec + 32..sec + 40].copy_from_slice(&0x1000u64.to_le_bytes()); // addr
    buf[sec + 40..sec + 48].copy_from_slice(&4u64.to_le_bytes()); // size
    buf[sec + 48..sec + 52].copy_from_slice(&0x1000u32.to_le_bytes()); // offset
    buf[sec + 52..sec + 56].copy_from_slice(&2u32.to_le_bytes()); // align
    buf[sec + 64..sec + 68].copy_from_slice(&0x8000_0400u32.to_le_bytes()); // S_ATTR_PURE_INSTRUCTIONS
    // Single `ret` instruction at 0x1000
    buf[0x1000..0x1004].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
    buf
}

#[test]
fn framework_scan_covers_embedded_versioned_and_arbitrary_binaries() {
    let base = std::env::temp_dir().join(format!("hm_ntk_xpc_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let mut expected = BTreeSet::new();
    let binary = make_minimal_arm64_mh_bundle();
    for rel in [
        "System/Library/PrivateFrameworks/New.framework/XPCServices/Make.xpc/Make",
        "Applications/A.app/Frameworks/Outer.framework/Frameworks/Inner.framework/Inner",
        "System/Cryptexes/OS/a/b/c/d/e/f/F.framework/Versions/A/F",
        "Library/More.framework/PlugIns/Extension.appex/Extension",
    ] {
        assert!(needs_local_ios_root_stage(rel, rel.rsplit('/').next().unwrap()));
        let exe = base.join(rel);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(exe, &binary).unwrap();
        expected.insert(format!("/{rel}"));
    }
    let rel = "Library/More.framework/Support/odd.name";
    assert!(stage_framework_binary(&base, rel, &ipsw_fs::StreamedPayload::Bytes(&binary)).unwrap());
    expected.insert(format!("/{rel}"));
    assert!(!stage_framework_binary(&base, "Library/More.framework/Assets.car",
        &ipsw_fs::StreamedPayload::Bytes(b"resource")).unwrap());
    #[cfg(unix)]
    std::os::unix::fs::symlink(&base, base.join("Library/More.framework/loop")).unwrap();
    let mut seen = BTreeSet::new();
    let mut extracted = Vec::new();
    collect_system_extension_execs(&base, &mut seen, &mut extracted).unwrap();
    collect_system_extension_execs(&base, &mut seen, &mut extracted).unwrap();
    fs::remove_dir_all(&base).unwrap();
    assert_eq!(seen, expected);
    assert_eq!(extracted.len(), expected.len());
}

#[test]
fn collect_system_preference_bundles_discovers_nested_and_compiles_mh_bundle() {
    let base = std::env::temp_dir().join(format!(
        "hm_pref_bundles_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let bundle_bytes = make_minimal_arm64_mh_bundle();

    let about_dir = base.join("System/Library/PreferenceBundles/AboutSettings.bundle");
    let mail_dir = base.join("System/Library/PreferenceBundles/AccountSettings/MailSettings.bundle");
    let non_macho_dir = base.join("System/Library/PreferenceBundles/ResourcesOnly.bundle");
    fs::create_dir_all(&about_dir).unwrap();
    fs::create_dir_all(&mail_dir).unwrap();
    fs::create_dir_all(&non_macho_dir).unwrap();

    fs::write(about_dir.join("AboutSettings"), &bundle_bytes).unwrap();
    fs::write(
        mail_dir.join("Info.plist"),
        b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>MailSettingsCustom</string></dict></plist>",
    )
    .unwrap();
    fs::write(mail_dir.join("MailSettingsCustom"), &bundle_bytes).unwrap();
    fs::write(non_macho_dir.join("ResourcesOnly"), b"not a macho").unwrap();

    let mut seen = BTreeSet::new();
    let mut extracted = Vec::new();
    collect_system_extension_execs(&base, &mut seen, &mut extracted).unwrap();

    let guest_paths: Vec<&str> = extracted.iter().map(|(g, _)| g.as_str()).collect();
    assert_eq!(
        guest_paths,
        vec![
            "/System/Library/PreferenceBundles/AboutSettings.bundle/AboutSettings",
            "/System/Library/PreferenceBundles/AccountSettings/MailSettings.bundle/MailSettingsCustom",
        ]
    );

    let ctx = macho::PreloadedArm64eCacheContext {
        cache_uuid_hex: "00000000000000000000000000000000".to_string(),
        objc_cache_uuid: [0u8; 16],
        objc_runtime_symbols: Vec::new(),
        scene_idle_ranges: Vec::new(),
        swift_abi_auth_sites: Vec::new(),
    };
    let (elf_bytes, norm_macho, info) = macho::build_arm64e_system_target_elf_bytes(
        &extracted[0].1,
        &ctx,
        "libhm_sys_aboutsettings.so",
        Vec::new(),
    )
    .expect("MH_BUNDLE should compile cleanly into AOT ELF");
    assert_eq!(&elf_bytes[0..4], b"\x7fELF");
    assert_eq!(norm_macho.len(), bundle_bytes.len());
    assert_eq!(info["entryOffset"], 0);
    assert_eq!(info["entryWitnessInstalled"], false);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn selective_rootfs_prefix_filter_prunes_unrelated_and_preserves_virtual_mounts() {
    let prefixes = normalize_selected_rootfs_prefixes(&[
        "/System/Library/Fonts/".to_string(),
        "System/Library/Fonts/Core".to_string(),
        "Applications/MobileCal.app".to_string(),
    ]);
    assert_eq!(
        prefixes,
        vec![
            "Applications/MobileCal.app".to_string(),
            "System/Library/Fonts".to_string(),
        ]
    );

    // Selected files and subdirectories are kept
    assert!(!should_skip_for_selected_prefixes(
        "System/Library/Fonts/CoreUI/PingFangUI.ttc",
        "PingFangUI.ttc",
        false,
        &prefixes
    ));
    assert!(!should_skip_for_selected_prefixes(
        "Applications/MobileCal.app/Info.plist",
        "Info.plist",
        false,
        &prefixes
    ));

    // Ancestor directories of selected prefixes stay traversable
    assert!(!should_skip_for_selected_prefixes(
        "System", "System", true, &prefixes
    ));
    assert!(!should_skip_for_selected_prefixes(
        "System/Library",
        "Library",
        true,
        &prefixes
    ));
    assert!(!should_skip_for_selected_prefixes(
        "Applications",
        "Applications",
        true,
        &prefixes
    ));

    // Virtual mount ancestors (`private/var` for staged_system_apps -> Applications,
    // `System/Cryptexes` for Cryptexes/OS -> `/`) stay traversable
    assert!(!should_skip_for_selected_prefixes(
        "private", "private", true, &prefixes
    ));
    assert!(!should_skip_for_selected_prefixes(
        "private/var",
        "var",
        true,
        &prefixes
    ));
    assert!(!should_skip_for_selected_prefixes(
        "System/Cryptexes",
        "Cryptexes",
        true,
        &prefixes
    ));

    // Unrelated directories and files are pruned
    assert!(should_skip_for_selected_prefixes(
        "System/Library/Frameworks",
        "Frameworks",
        true,
        &prefixes
    ));
    assert!(should_skip_for_selected_prefixes(
        "usr/lib/libSystem.B.dylib",
        "libSystem.B.dylib",
        false,
        &prefixes
    ));
    assert!(should_skip_for_selected_prefixes(
        "Applications/MobileSafari.app",
        "MobileSafari.app",
        true,
        &prefixes
    ));

    // Structural dyld cache exclude still applies even if `System/Library` is selected
    let lib_sel = normalize_selected_rootfs_prefixes(&["System/Library".to_string()]);
    assert!(should_skip_for_selected_prefixes(
        "System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e",
        "dyld_shared_cache_arm64e",
        false,
        &lib_sel
    ));
}
