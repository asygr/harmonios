use super::*;

#[test]
fn mount_table_resolves_apfs_volumes_and_distinct_fsids() {
    assert_eq!(mount_for_guest_path("/sbin/launchd").fsid, 0x0100_0001);
    assert_eq!(mount_for_guest_path("/dev/null").fsid, 0x0200_0002);
    assert_eq!(
        mount_for_guest_path("/private/var/mobile/Library").fsid,
        0x0100_0002
    );
    assert_eq!(mount_for_guest_path("/var/mobile").fsid, 0x0100_0002);
    assert_eq!(
        mount_for_guest_path("/System/Cryptexes/OS/usr/lib").fsid,
        0x0100_0004
    );
}

#[test]
fn proc_watch_emits_note_exec_and_note_exitstatus() {
    register_process(9001, 1, 0, 0, "/usr/libexec/xpcproxy");
    let (mut execs, mut forks, identity) = current_proc_watch(9001);
    let mut exited = false;
    assert!(poll_proc_watch(
        9001,
        identity.as_ref(),
        NOTE_EXEC | NOTE_EXIT | NOTE_EXITSTATUS,
        &mut execs,
        &mut forks,
        &mut exited
    )
    .is_none());

    {
        let mut t = kernel().proc_table.lock().unwrap();
        t.procs.get_mut(&9001).unwrap().exec_count += 1;
    }
    assert_eq!(
        poll_proc_watch(
            9001,
            identity.as_ref(),
            NOTE_EXEC | NOTE_EXIT | NOTE_EXITSTATUS,
            &mut execs,
            &mut forks,
            &mut exited
        ),
        Some((NOTE_EXEC, 0))
    );

    mark_process_exited(9001, 0x0200);
    assert_eq!(
        poll_proc_watch(
            9001,
            identity.as_ref(),
            NOTE_EXEC | NOTE_EXIT | NOTE_EXITSTATUS,
            &mut execs,
            &mut forks,
            &mut exited
        ),
        Some((NOTE_EXIT | NOTE_EXITSTATUS, 0x0200))
    );

    let (mut execs2, mut forks2) = (0u32, 0u32);
    let mut exited2 = false;
    assert_eq!(
        poll_proc_watch(9001, identity.as_ref(), 0, &mut execs2, &mut forks2, &mut exited2),
        Some((NOTE_EXIT, 0))
    );
    assert!(exited2);

    let mut exited3 = false;
    assert_eq!(
        poll_proc_watch(9001, identity.as_ref(), NOTE_EXITSTATUS, &mut execs2, &mut forks2, &mut exited3),
        Some((NOTE_EXIT | NOTE_EXITSTATUS, 0x0200))
    );
    assert!(exited3);
}

#[test]
fn launchd_prune_removes_uncompiled_app_jobs_and_configd_plugin_services() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "harmonios_launchd_prune_{}_{}",
        std::process::id(),
        nanos
    ));
    let caches_dir = root.join("System/Library/Caches/harmonios");
    let xpc_dir = root.join("System/Library/xpc");
    std::fs::create_dir_all(&caches_dir).unwrap();
    std::fs::create_dir_all(&xpc_dir).unwrap();
    std::fs::write(
        caches_dir.join("ios-system-targets.json"),
        r#"{"targets":[{"guestPath":"/usr/libexec/configd"},{"guestPath":"/Applications/PosterBoard.app/PosterBoard"}]}"#,
    )
    .unwrap();

    let mut configd_ms = plist::Dictionary::new();
    for svc in [
        "com.apple.SystemConfiguration.configd",
        "com.apple.networking.captivenetworksupport",
        "com.apple.SystemConfiguration.NetworkInformation",
        "com.apple.SystemConfiguration.DNSConfiguration",
    ] {
        configd_ms.insert(svc.into(), plist::Value::Boolean(true));
    }
    let mut configd = plist::Dictionary::new();
    configd.insert("Label".into(), plist::Value::String("com.apple.configd".into()));
    configd.insert(
        "ProgramArguments".into(),
        plist::Value::Array(vec![plist::Value::String("/usr/libexec/configd".into())]),
    );
    configd.insert("MachServices".into(), plist::Value::Dictionary(configd_ms));

    let mut poster = plist::Dictionary::new();
    poster.insert("Label".into(), plist::Value::String("com.apple.PosterBoard".into()));
    poster.insert(
        "ProgramArguments".into(),
        plist::Value::Array(vec![plist::Value::String("/Applications/PosterBoard.app/PosterBoard".into())]),
    );

    let mut uncompiled_app = plist::Dictionary::new();
    uncompiled_app.insert(
        "Label".into(),
        plist::Value::String("com.apple.systemvoiceassistant".into()),
    );
    uncompiled_app.insert(
        "ProgramArguments".into(),
        plist::Value::Array(vec![plist::Value::String(
            "/Applications/SystemVoiceAssistant.app/SystemVoiceAssistant".into(),
        )]),
    );

    let mut launch_daemons = plist::Dictionary::new();
    launch_daemons.insert("com.apple.configd".into(), plist::Value::Dictionary(configd));
    launch_daemons.insert("com.apple.PosterBoard".into(), plist::Value::Dictionary(poster));
    launch_daemons.insert(
        "com.apple.systemvoiceassistant".into(),
        plist::Value::Dictionary(uncompiled_app),
    );

    let mut doc = plist::Dictionary::new();
    doc.insert("LaunchDaemons".into(), plist::Value::Dictionary(launch_daemons));
    plist::Value::Dictionary(doc)
        .to_file_binary(xpc_dir.join("launchd.plist"))
        .unwrap();

    let hm_cache_dir = root.join("System/Library/Caches/harmonios");
    std::fs::create_dir_all(&hm_cache_dir).unwrap();
    std::fs::write(
        hm_cache_dir.join("features.json"),
        r#"{"wallpaperEnabled":true,"widgetsEnabled":true}"#,
    )
    .unwrap();

    let root_c = std::ffi::CString::new(root.to_string_lossy().as_bytes()).unwrap();
    let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
    assert_eq!(removed, 2);

    let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let lds = pruned.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
    assert!(lds.contains_key("com.apple.PosterBoard"));
    assert!(!lds.contains_key("com.apple.systemvoiceassistant"));

    // Default (wallpaperEnabled=false) must prune PosterBoard when re-pruned from .orig.
    std::fs::remove_file(hm_cache_dir.join("features.json")).unwrap();
    let _ = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
    let pruned_off = plist::Value::from_file(xpc_dir.join("launchd.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let lds_off = pruned_off
        .get("LaunchDaemons")
        .unwrap()
        .as_dictionary()
        .unwrap();
    assert!(!lds_off.contains_key("com.apple.PosterBoard"));

    let cfg_ms = lds
        .get("com.apple.configd")
        .unwrap()
        .as_dictionary()
        .unwrap()
        .get("MachServices")
        .unwrap()
        .as_dictionary()
        .unwrap();
    assert!(cfg_ms.contains_key("com.apple.SystemConfiguration.configd"));
    assert!(cfg_ms.contains_key("com.apple.networking.captivenetworksupport"));
    assert!(!cfg_ms.contains_key("com.apple.SystemConfiguration.NetworkInformation"));
    assert!(!cfg_ms.contains_key("com.apple.SystemConfiguration.DNSConfiguration"));

    assert!(root.join("private/var/mobile/Library/DuetActivityScheduler").is_dir());
    assert!(root.join("private/var/mobile/Library/DuetExpertCenter").is_dir());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn mount_for_guest_path_marks_library_and_tmp_writable() {
    assert_eq!(
        mount_for_guest_path("/Library/Keychains/keychain-2.db").flags & 0x1,
        0
    );
    assert_eq!(mount_for_guest_path("/tmp/test").flags & 0x1, 0);
    assert_eq!(mount_for_guest_path("/Users/mobile").flags & 0x1, 0);
    assert_eq!(mount_for_guest_path("/System/Library/CoreServices").flags & 0x1, 1);
}

#[test]
fn prune_uncompiled_launchd_jobs_prunes_native_replaced_tier1_daemons() {
    let root = std::env::temp_dir().join(format!(
        "hm_vpm_tier1_native_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let xpc_dir = root.join("System/Library/xpc");
    let manifest_dir = root.join("System/Library/Caches/harmonios");
    std::fs::create_dir_all(&xpc_dir).unwrap();
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::write(
        manifest_dir.join("ios-system-targets.json"),
        r#"{"targets":[
            {"guestPath":"/usr/libexec/logd"},
            {"guestPath":"/usr/sbin/notifyd"},
            {"guestPath":"/usr/sbin/cfprefsd"},
            {"guestPath":"/usr/libexec/timed"},
            {"guestPath":"/usr/libexec/lsd"}
        ]}"#,
    )
    .unwrap();

    let make_job = |label: &str, prog: &str, svc: &str| {
        let mut job = plist::Dictionary::new();
        job.insert("Label".into(), plist::Value::String(label.into()));
        job.insert("RunAtLoad".into(), plist::Value::Boolean(true));
        job.insert(
            "ProgramArguments".into(),
            plist::Value::Array(vec![plist::Value::String(prog.into())]),
        );
        let mut ms = plist::Dictionary::new();
        ms.insert(svc.into(), plist::Value::Boolean(true));
        job.insert("MachServices".into(), plist::Value::Dictionary(ms));
        plist::Value::Dictionary(job)
    };

    let mut launch_daemons = plist::Dictionary::new();
    launch_daemons.insert(
        "com.apple.logd".into(),
        make_job("com.apple.logd", "/usr/libexec/logd", "com.apple.logd"),
    );
    launch_daemons.insert(
        "com.apple.notifyd".into(),
        make_job(
            "com.apple.notifyd",
            "/usr/sbin/notifyd",
            "com.apple.system.notification_center",
        ),
    );
    launch_daemons.insert(
        "com.apple.cfprefsd.xpc.daemon.system".into(),
        make_job(
            "com.apple.cfprefsd.xpc.daemon.system",
            "/usr/sbin/cfprefsd",
            "com.apple.cfprefsd.daemon",
        ),
    );
    launch_daemons.insert(
        "com.apple.timed".into(),
        make_job("com.apple.timed", "/usr/libexec/timed", "com.apple.timed.xpc"),
    );
    launch_daemons.insert(
        "com.apple.lsd".into(),
        make_job("com.apple.lsd", "/usr/libexec/lsd", "com.apple.lsd.mapdb"),
    );

    let mut doc = plist::Dictionary::new();
    doc.insert(
        "LaunchDaemons".into(),
        plist::Value::Dictionary(launch_daemons),
    );
    plist::Value::Dictionary(doc)
        .to_file_binary(xpc_dir.join("launchd.plist"))
        .unwrap();

    let root_c = std::ffi::CString::new(root.to_string_lossy().as_bytes()).unwrap();
    let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
    assert_eq!(removed, 1);

    let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let lds = pruned.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
    // `com.apple.logd` stays enabled for libdispatch Firehose (`0x2d51`).
    assert!(lds.contains_key("com.apple.logd"));
    // `com.apple.notifyd` is controlled by `services::profile`.
    assert!(lds.contains_key("com.apple.notifyd"));
    // `com.apple.cfprefsd.*` stays enabled until shmem caching is implemented.
    assert!(lds.contains_key("com.apple.cfprefsd.xpc.daemon.system"));
    // `com.apple.timed` is served in-process by `NativeTimedEngine`.
    assert!(!lds.contains_key("com.apple.timed"));
    assert!(lds.contains_key("com.apple.lsd"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn prune_uncompiled_launchd_jobs_retains_posterboard_deps_and_gates_pkd() {
    let root = std::env::temp_dir().join(format!(
        "hm_vpm_boot_opt_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let xpc_dir = root.join("System/Library/xpc");
    let manifest_dir = root.join("System/Library/Caches/harmonios");
    std::fs::create_dir_all(&xpc_dir).unwrap();
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::write(
        manifest_dir.join("ios-system-targets.json"),
        r#"{"targets":[
            {"guestPath":"/usr/libexec/securityd"},
            {"guestPath":"/usr/libexec/mobileactivationd"},
            {"guestPath":"/usr/libexec/profiled"},
            {"guestPath":"/usr/libexec/dasd"},
            {"guestPath":"/usr/libexec/nanoregistryd"},
            {"guestPath":"/usr/libexec/nanoregistrylaunchd"},
            {"guestPath":"/usr/libexec/pkd"},
            {"guestPath":"/System/Library/PrivateFrameworks/PointerUIServices.framework/Support/pointeruid"}
        ]}"#,
    )
    .unwrap();

    let make_job = |label: &str, prog: &str| {
        let mut d = plist::Dictionary::new();
        d.insert("Label".into(), plist::Value::String(label.into()));
        d.insert(
            "ProgramArguments".into(),
            plist::Value::Array(vec![plist::Value::String(prog.into())]),
        );
        plist::Value::Dictionary(d)
    };

    let mut lds = plist::Dictionary::new();
    lds.insert(
        "com.apple.securityd".into(),
        make_job("com.apple.securityd", "/usr/libexec/securityd"),
    );
    lds.insert(
        "com.apple.mobileactivationd".into(),
        make_job("com.apple.mobileactivationd", "/usr/libexec/mobileactivationd"),
    );
    lds.insert(
        "com.apple.managedconfiguration.profiled".into(),
        make_job(
            "com.apple.managedconfiguration.profiled",
            "/usr/libexec/profiled",
        ),
    );
    lds.insert(
        "com.apple.dasd".into(),
        make_job("com.apple.dasd", "/usr/libexec/dasd"),
    );
    lds.insert(
        "com.apple.nanoregistryd".into(),
        make_job("com.apple.nanoregistryd", "/usr/libexec/nanoregistryd"),
    );
    lds.insert(
        "com.apple.nanoregistrylaunchd".into(),
        make_job(
            "com.apple.nanoregistrylaunchd",
            "/usr/libexec/nanoregistrylaunchd",
        ),
    );
    lds.insert(
        "com.apple.pluginkit.pkd".into(),
        make_job("com.apple.pluginkit.pkd", "/usr/libexec/pkd"),
    );
    lds.insert(
        "com.apple.PointerUI.pointeruid".into(),
        make_job(
            "com.apple.PointerUI.pointeruid",
            "/System/Library/PrivateFrameworks/PointerUIServices.framework/Support/pointeruid",
        ),
    );
    let mut doc = plist::Dictionary::new();
    doc.insert("LaunchDaemons".into(), plist::Value::Dictionary(lds));
    plist::Value::Dictionary(doc)
        .to_file_binary(xpc_dir.join("launchd.plist"))
        .unwrap();

    let root_c = std::ffi::CString::new(root.to_string_lossy().as_bytes()).unwrap();
    // Without PlugInKitDaemon on disk, pkd and pointeruid are pruned while
    // dasd + nanoregistryd + nanoregistrylaunchd stay enabled on-demand.
    let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
    assert_eq!(removed, 2);

    let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let lds = pruned.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
    assert!(!lds.contains_key("com.apple.PointerUI.pointeruid"));
    assert!(!lds.contains_key("com.apple.pluginkit.pkd"));
    for label in [
        "com.apple.securityd",
        "com.apple.mobileactivationd",
        "com.apple.managedconfiguration.profiled",
        "com.apple.dasd",
        "com.apple.nanoregistryd",
        "com.apple.nanoregistrylaunchd",
    ] {
        let job = lds.get(label).expect(label).as_dictionary().unwrap();
        assert!(
            !job.contains_key("RunAtLoad"),
            "{label} stays on-demand so early boot stays uncontended"
        );
    }

    // Once PlugInKitDaemon.framework/PlugInKitDaemon is extracted on disk,
    // re-pruning from launchd.plist.orig automatically re-enables pkd.
    let pkd_fw = root.join("System/Library/PrivateFrameworks/PlugInKitDaemon.framework");
    std::fs::create_dir_all(&pkd_fw).unwrap();
    std::fs::write(pkd_fw.join("PlugInKitDaemon"), b"\xcf\xfa\xed\xfe").unwrap();
    let removed2 = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
    assert_eq!(removed2, 1);
    let pruned2 = plist::Value::from_file(xpc_dir.join("launchd.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let lds2 = pruned2.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
    assert!(lds2.contains_key("com.apple.pluginkit.pkd"));
    assert!(!lds2.contains_key("com.apple.PointerUI.pointeruid"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn prune_uncompiled_launchd_jobs_keeps_poster_appextensions_with_relative_or_absolute_exec() {
    let root = std::env::temp_dir().join(format!(
        "hm_vpm_appex_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let xpc_dir = root.join("System/Library/xpc");
    let manifest_dir = root.join("System/Library/Caches/harmonios");
    std::fs::create_dir_all(&xpc_dir).unwrap();
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::write(
        manifest_dir.join("ios-system-targets.json"),
        r#"{"targets":[
            {"guestPath":"/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex/CollectionsPoster"},
            {"guestPath":"/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex/MercuryPosterExtension"},
            {"guestPath":"/System/Library/ExtensionKit/Extensions/PhotosPosterProvider.appex/PhotosPosterProvider"}
        ]}"#,
    )
    .unwrap();

    let mut appex = plist::Dictionary::new();
    // 1. Absolute _executablePath
    let mut abs_ext = plist::Dictionary::new();
    abs_ext.insert(
        "_executablePath".into(),
        plist::Value::String(
            "/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex/CollectionsPoster"
                .into(),
        ),
    );
    appex.insert(
        "/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex".into(),
        plist::Value::Dictionary(abs_ext),
    );
    // 2. Relative _executablePath
    let mut rel_ext = plist::Dictionary::new();
    rel_ext.insert(
        "_executablePath".into(),
        plist::Value::String("MercuryPosterExtension".into()),
    );
    appex.insert(
        "/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex".into(),
        plist::Value::Dictionary(rel_ext),
    );
    // 3. Fallback via _infoPlist.CFBundleExecutable
    let mut info_ext = plist::Dictionary::new();
    let mut info_plist = plist::Dictionary::new();
    info_plist.insert(
        "CFBundleExecutable".into(),
        plist::Value::String("PhotosPosterProvider".into()),
    );
    info_ext.insert("_infoPlist".into(), plist::Value::Dictionary(info_plist));
    appex.insert(
        "/System/Library/ExtensionKit/Extensions/PhotosPosterProvider.appex".into(),
        plist::Value::Dictionary(info_ext),
    );
    // 4. Uncompiled extension -> must be pruned
    let mut uncompiled = plist::Dictionary::new();
    uncompiled.insert(
        "_executablePath".into(),
        plist::Value::String("MissingPoster".into()),
    );
    appex.insert(
        "/System/Library/ExtensionKit/Extensions/MissingPoster.appex".into(),
        plist::Value::Dictionary(uncompiled),
    );

    let mut doc = plist::Dictionary::new();
    doc.insert("AppExtensions".into(), plist::Value::Dictionary(appex));
    plist::Value::Dictionary(doc)
        .to_file_binary(xpc_dir.join("launchd.plist"))
        .unwrap();

    let root_c = std::ffi::CString::new(root.to_string_lossy().as_bytes()).unwrap();
    let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
    assert_eq!(removed, 1);

    let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let got = pruned.get("AppExtensions").unwrap().as_dictionary().unwrap();
    assert!(got.contains_key("/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex"));
    assert!(got.contains_key("/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex"));
    assert!(!got.contains_key("/System/Library/ExtensionKit/Extensions/PhotosPosterProvider.appex"));
    assert!(!got.contains_key("/System/Library/ExtensionKit/Extensions/MissingPoster.appex"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn heal_simulator_data_volume_rebuilds_csstore_missing_poster_extensions() {
    let root = std::env::temp_dir().join(format!(
        "hm_heal_csstore_poster_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let poster_dir =
        root.join("System/Library/ExtensionKit/Extensions/CollectionsPoster.appex");
    let caches_dir = root.join(
        "private/var/mobile/Containers/Data/InternalDaemon/lsd-uuid/Library/Caches",
    );
    let installd_dir = root.join("private/var/installd/Library/MobileInstallation");
    std::fs::create_dir_all(&poster_dir).unwrap();
    std::fs::create_dir_all(&caches_dir).unwrap();
    std::fs::create_dir_all(&installd_dir).unwrap();

    let csstore = caches_dir.join("com.apple.LaunchServices-6059-v2.csstore");
    let last_build = installd_dir.join("LastBuildInfo.plist");
    // Stale .csstore from pre-ExtensionKit boot: has SpringBoard + posterkit.provider
    // string (e.g. from PosterBoard.app), but lacks CollectionsPoster extension itself.
    std::fs::write(
        &csstore,
        b"fake csstore com.apple.springboard com.apple.posterkit.provider only",
    )
    .unwrap();
    std::fs::write(&last_build, b"old").unwrap();
    // Also place a stale system-domain csstore and a disabled.plist with com.apple.dasd.
    let sys_caches = root.join("private/var/containers/Data/System/sys-lsd-uuid/Library/Caches");
    std::fs::create_dir_all(&sys_caches).unwrap();
    let sys_csstore = sys_caches.join("com.apple.LaunchServices-6059-v2.csstore");
    std::fs::write(&sys_csstore, b"stale system csstore com.apple.springboard").unwrap();
    let disabled_dir = root.join("private/var/db/com.apple.xpc.launchd");
    std::fs::create_dir_all(&disabled_dir).unwrap();
    let disabled_path = disabled_dir.join("disabled.plist");
    let mut dis = plist::Dictionary::new();
    dis.insert("com.apple.dasd".into(), plist::Value::Boolean(true));
    dis.insert("com.apple.seld".into(), plist::Value::Boolean(true));
    plist::Value::Dictionary(dis).to_file_xml(&disabled_path).unwrap();

    seed_simulator_boot_preferences(&root);
    assert!(
        !csstore.exists(),
        "stale .csstore without CollectionsPoster must be removed"
    );
    assert!(
        !sys_csstore.exists(),
        "stale system-domain .csstore without CollectionsPoster must be removed"
    );
    assert!(
        !last_build.exists(),
        "LastBuildInfo.plist must be removed alongside stale .csstore"
    );
    let dis_after = plist::Value::from_file(&disabled_path)
        .unwrap()
        .into_dictionary()
        .unwrap();
    assert!(!dis_after.contains_key("com.apple.dasd"));
    assert_eq!(
        dis_after.get("com.apple.seld").and_then(plist::Value::as_boolean),
        Some(true)
    );

    // Fresh .csstore with SpringBoard, posterkit.provider, and CollectionsPoster must be preserved
    std::fs::write(
        &csstore,
        b"fresh csstore com.apple.springboard com.apple.posterkit.provider CollectionsPoster",
    )
    .unwrap();
    std::fs::write(&last_build, b"new").unwrap();
    seed_simulator_boot_preferences(&root);
    assert!(
        csstore.exists(),
        "fresh .csstore with CollectionsPoster must be preserved"
    );
    assert!(
        last_build.exists(),
        "LastBuildInfo.plist must be preserved for fresh .csstore"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn seed_boot_preferences_heals_empty_control_center_page0_and_bloated_poster_store() {
    let root = std::env::temp_dir().join(format!(
        "hm_vpm_cc_poster_heal_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);

    // 1. Place poster appex + extensionkitservice on disk so PosterBoard healing is active.
    std::fs::create_dir_all(
        root.join("System/Library/ExtensionKit/Extensions/CollectionsPoster.appex"),
    )
    .unwrap();
    let exkit = root.join(
        "System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc/extensionkitservice",
    );
    std::fs::create_dir_all(exkit.parent().unwrap()).unwrap();
    std::fs::write(&exkit, b"stub").unwrap();

    // Create a bloated PRBPosterExtensionDataStore with 5 accumulated MercuryPoster configs.
    let prb_store = root.join("private/var/mobile/Library/Application Support/PRBPosterExtensionDataStore");
    let mercury_cfgs = prb_store.join("61/Extensions/com.apple.MercuryPoster/configurations");
    for i in 0..5 {
        std::fs::create_dir_all(mercury_cfgs.join(format!("UUID-{i}"))).unwrap();
    }
    let prb_defaults = root.join(
        "private/var/mobile/Library/Preferences/com.apple.PosterBoard.unprotectedUserDefaults.plist",
    );
    std::fs::create_dir_all(prb_defaults.parent().unwrap()).unwrap();
    std::fs::write(&prb_defaults, b"stale").unwrap();

    // 2. Create a ControlsIconState.plist whose Page 0 is EMPTY while Page 1 has a tile.
    let cc_dir = root.join("private/var/mobile/Library/ControlCenter");
    std::fs::create_dir_all(&cc_dir).unwrap();
    let cc_icon_state = cc_dir.join("ControlsIconState.plist");
    let cc_desired = cc_dir.join("ControlsDesiredIconState.plist");
    std::fs::write(&cc_desired, b"stale").unwrap();
    let mut stale_cc = plist::Dictionary::new();
    stale_cc.insert(
        "iconLists".into(),
        plist::Value::Array(vec![
            plist::Value::Array(vec![]),
            plist::Value::Array(vec![plist::Value::Dictionary(plist::Dictionary::new())]),
        ]),
    );
    plist::Value::Dictionary(stale_cc)
        .to_file_binary(&cc_icon_state)
        .unwrap();

    seed_simulator_boot_preferences(&root);

    // Bloated PRBPosterExtensionDataStore (>4 MercuryPoster configs) must be reset.
    assert!(!prb_store.exists(), "bloated PRBPosterExtensionDataStore must be removed");
    assert!(!prb_defaults.exists(), "stale PosterBoard defaults must be removed");

    // ControlsIconState.plist must now be seeded with a non-empty Page 0 + Pages 1 & 2,
    // and stale ControlsDesiredIconState.plist must be removed.
    assert!(!cc_desired.exists(), "stale ControlsDesiredIconState.plist must be removed");
    let seeded = plist::Value::from_file(&cc_icon_state)
        .unwrap()
        .into_dictionary()
        .unwrap();
    let pages = seeded
        .get("iconLists")
        .and_then(plist::Value::as_array)
        .unwrap();
    assert_eq!(pages.len(), 3);
    let page0 = pages[0].as_array().unwrap();
    assert!(
        page0.len() >= 10,
        "Page 0 (Favorites) must be seeded with native Control Center tiles, got {}",
        page0.len()
    );

    // Re-running with a half-baked PosterBoard store (config dir without `versions/`
    // or missing SQLite DB) must reset the store.
    std::fs::create_dir_all(mercury_cfgs.join("UUID-HALF")).unwrap();
    seed_simulator_boot_preferences(&root);
    assert!(
        !prb_store.exists(),
        "half-baked PRBPosterExtensionDataStore without versions/ or sqlite DB must be removed"
    );

    // Re-running with a valid Page 0 and healthy (<=4 configs + versions/ + sqlite DB)
    // PosterBoard store preserves both AND still writes IconServices FeatureFlags.
    std::fs::create_dir_all(mercury_cfgs.join("UUID-OK/versions/1")).unwrap();
    std::fs::write(prb_store.join("61/dataStore.sqlite3"), b"SQLite format 3\0").unwrap();
    let mut custom_cc = plist::Dictionary::new();
    custom_cc.insert(
        "iconLists".into(),
        plist::Value::Array(vec![plist::Value::Array(vec![plist::Value::String(
            "custom-marker".into(),
        )])]),
    );
    plist::Value::Dictionary(custom_cc)
        .to_file_binary(&cc_icon_state)
        .unwrap();
    let ff_path =
        root.join("private/var/preferences/FeatureFlags/Domain/IconServices.plist");
    let _ = std::fs::remove_file(&ff_path);
    seed_simulator_boot_preferences(&root);
    assert!(prb_store.exists(), "healthy PRBPosterExtensionDataStore must be preserved");
    assert!(
        ff_path.is_file(),
        "IconServices.plist FeatureFlag must be written even when ControlsIconState is already healthy"
    );
    assert!(
        cc_dir.join("ModuleConfiguration.plist").is_file(),
        "ModuleConfiguration.plist must be seeded"
    );
    let after = plist::Value::from_file(&cc_icon_state)
        .unwrap()
        .into_dictionary()
        .unwrap();
    let after_page0 = after
        .get("iconLists")
        .and_then(plist::Value::as_array)
        .unwrap()[0]
        .as_array()
        .unwrap();
    assert_eq!(after_page0.len(), 1);
    assert_eq!(after_page0[0].as_string(), Some("custom-marker"));

    // Degraded partial-migration ControlsIconState (only CC01000* control stubs, 0 modules)
    // must be healed back to the full 3-page layout.
    let mut degraded_elem = plist::Dictionary::new();
    degraded_elem.insert("elementType".into(), plist::Value::String("control".into()));
    let mut degraded_item = plist::Dictionary::new();
    degraded_item.insert(
        "displayIdentifier".into(),
        plist::Value::String("CC01000C-0000-4000-8000-00000000000C".into()),
    );
    degraded_item.insert(
        "elements".into(),
        plist::Value::Array(vec![plist::Value::Dictionary(degraded_elem)]),
    );
    let mut degraded_cc = plist::Dictionary::new();
    degraded_cc.insert(
        "iconLists".into(),
        plist::Value::Array(vec![plist::Value::Array(vec![plist::Value::Dictionary(
            degraded_item,
        )])]),
    );
    plist::Value::Dictionary(degraded_cc)
        .to_file_binary(&cc_icon_state)
        .unwrap();
    seed_simulator_boot_preferences(&root);
    let healed = plist::Value::from_file(&cc_icon_state)
        .unwrap()
        .into_dictionary()
        .unwrap();
    let healed_pages = healed
        .get("iconLists")
        .and_then(plist::Value::as_array)
        .unwrap();
    assert_eq!(healed_pages.len(), 3);
    assert!(healed_pages[0].as_array().unwrap().len() >= 10);
    let list_meta = healed
        .get("listMetadata")
        .and_then(plist::Value::as_dictionary)
        .expect("ControlsIconState.plist must include listMetadata");
    assert_eq!(list_meta.len(), 3);

    // Managed SpringBoard plist must enable SBEnableControlCenterPrototypeFeatures.
    let sb_managed = plist::Value::from_file(
        root.join("private/var/Managed Preferences/mobile/com.apple.springboard.plist"),
    )
    .unwrap()
    .into_dictionary()
    .unwrap();
    assert_eq!(
        sb_managed
            .get("SBEnableControlCenterPrototypeFeatures")
            .and_then(plist::Value::as_boolean),
        Some(true)
    );

    // MobileGestalt cache one-time invalidation (`.mg_cache_v4`): removes stale
    // cache once so MobileGestaltHelper rebuilds it with consistent sysctl +
    // IODeviceTree:/product identity, then preserves subsequent rebuilt caches.
    let mg_path = root.join(
        "private/var/containers/Shared/SystemGroup/systemgroup.com.apple.mobilegestaltcache/Library/Caches/com.apple.MobileGestalt.plist",
    );
    std::fs::create_dir_all(mg_path.parent().unwrap()).unwrap();
    let mut mg_extra = plist::Dictionary::new();
    mg_extra.insert(
        "+3Uf0Pm5F8Xy7Onyvko0vA".into(),
        plist::Value::String("iPhone".into()),
    );
    let mut mg_root = plist::Dictionary::new();
    mg_root.insert("CacheExtra".into(), plist::Value::Dictionary(mg_extra));
    plist::Value::Dictionary(mg_root.clone())
        .to_file_binary(&mg_path)
        .unwrap();
    seed_simulator_boot_preferences(&root);
    assert!(
        !mg_path.exists(),
        "stale MobileGestalt cache must be removed once on .mg_cache_v4"
    );
    assert!(
        root.join("private/var/.mg_cache_v4").is_file(),
        ".mg_cache_v4 stamp must be written"
    );
    // Re-creating MobileGestalt cache simulates MobileGestaltHelper rebuilding it;
    // subsequent boots must preserve it.
    plist::Value::Dictionary(mg_root)
        .to_file_binary(&mg_path)
        .unwrap();
    seed_simulator_boot_preferences(&root);
    assert!(
        mg_path.is_file(),
        "fresh MobileGestalt cache must be preserved after .mg_cache_v4 stamp exists"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn prune_uncompiled_launchd_jobs_preserves_bundle_keyed_xpc_services() {
    let root = std::env::temp_dir().join(format!(
        "hm_vpm_xpc_services_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let cache_dir = root.join("System/Library/Caches/harmonios");
    let xpc_dir = root.join("System/Library/xpc");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&xpc_dir).unwrap();

    let manifest = r#"{"targets":[
        {"guestPath":"/System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc/extensionkitservice"},
        {"guestPath":"/System/Library/PrivateFrameworks/PaperBoardUI.framework/XPCServices/SBRendererService.xpc/SBRendererService"}
    ]}"#;
    std::fs::write(cache_dir.join("ios-system-targets.json"), manifest).unwrap();

    let mut xpc_services = plist::Dictionary::new();
    // 1. Bundle-keyed XPCService using relative `_executablePath`
    let mut exkit = plist::Dictionary::new();
    exkit.insert(
        "_executablePath".into(),
        plist::Value::String("extensionkitservice".into()),
    );
    xpc_services.insert(
        "/System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc".into(),
        plist::Value::Dictionary(exkit),
    );
    // 2. Bundle-keyed XPCService using `_infoPlist.CFBundleExecutable`
    let mut sb_info = plist::Dictionary::new();
    sb_info.insert(
        "CFBundleExecutable".into(),
        plist::Value::String("SBRendererService".into()),
    );
    let mut sb_render = plist::Dictionary::new();
    sb_render.insert("_infoPlist".into(), plist::Value::Dictionary(sb_info));
    xpc_services.insert(
        "/System/Library/PrivateFrameworks/PaperBoardUI.framework/XPCServices/SBRendererService.xpc".into(),
        plist::Value::Dictionary(sb_render),
    );
    // 3. `/Applications/` XPCService (PosterPlatformSupportBundleService)
    let mut pps = plist::Dictionary::new();
    pps.insert(
        "BundleProgram".into(),
        plist::Value::String("PosterPlatformSupportBundleService".into()),
    );
    xpc_services.insert(
        "/Applications/PosterBoard.app/XPCServices/PosterPlatformSupportBundleService.xpc".into(),
        plist::Value::Dictionary(pps),
    );
    // 4. Uncompiled XPCService must still be pruned
    let mut uncompiled = plist::Dictionary::new();
    uncompiled.insert(
        "_executablePath".into(),
        plist::Value::String("UncompiledHelper".into()),
    );
    xpc_services.insert(
        "/System/Library/PrivateFrameworks/Missing.framework/XPCServices/UncompiledHelper.xpc".into(),
        plist::Value::Dictionary(uncompiled),
    );

    let mut doc = plist::Dictionary::new();
    doc.insert("XPCServices".into(), plist::Value::Dictionary(xpc_services));
    plist::Value::Dictionary(doc)
        .to_file_binary(xpc_dir.join("launchd.plist"))
        .unwrap();

    let root_c = std::ffi::CString::new(root.to_str().unwrap()).unwrap();
    let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
    assert_eq!(removed, 1, "only the uncompiled XPCService should be pruned");

    let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let got = pruned
        .get("XPCServices")
        .and_then(plist::Value::as_dictionary)
        .unwrap();
    assert!(got.contains_key(
        "/System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc"
    ));
    assert!(got.contains_key(
        "/System/Library/PrivateFrameworks/PaperBoardUI.framework/XPCServices/SBRendererService.xpc"
    ));
    assert!(got.contains_key(
        "/Applications/PosterBoard.app/XPCServices/PosterPlatformSupportBundleService.xpc"
    ));
    assert!(!got.contains_key(
        "/System/Library/PrivateFrameworks/Missing.framework/XPCServices/UncompiledHelper.xpc"
    ));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn va_slot_capacity_legacy_55_slot_cap_and_shared_text_100_plus_uncapping() {
    static CAP_LOCK: Mutex<()> = Mutex::new(());
    let _guard = CAP_LOCK.lock().unwrap();

    // 1. Legacy 55-slot cache mode
    hm_vpm_set_va_slot_capacity(false, 40, LEGACY_VA_SLOT_CAP);
    assert!(!hm_vpm_is_shared_text_active());
    assert_eq!(hm_vpm_va_slots_used(), 40);
    assert_eq!(hm_vpm_va_slots_max(), 55);
    assert!(!is_under_legacy_va_slot_pressure());
    assert!(can_spawn_background_daemon(54));
    assert!(!can_spawn_background_daemon(55));
    assert!(!can_spawn_background_daemon(100));

    // Legacy pressure kicks in at >= 52 / 55 slots
    hm_vpm_set_va_slot_capacity(false, 52, LEGACY_VA_SLOT_CAP);
    assert!(is_under_legacy_va_slot_pressure());

    // 2. Shared-TEXT mode active: lifts legacy 55-slot cap to 512 slots (100-250+ procs)
    hm_vpm_set_va_slot_capacity(true, 160, SHARED_TEXT_VA_SLOT_CAP);
    assert!(hm_vpm_is_shared_text_active());
    assert_eq!(hm_vpm_va_slots_used(), 160);
    assert_eq!(hm_vpm_va_slots_max(), 512);
    assert!(!is_under_legacy_va_slot_pressure());
    assert!(can_spawn_background_daemon(55));
    assert!(can_spawn_background_daemon(150));
    assert!(can_spawn_background_daemon(250));
    assert!(!can_spawn_background_daemon(512));

    // Zero max_slots defaults safely based on shared_text_active
    hm_vpm_set_va_slot_capacity(true, 120, 0);
    assert_eq!(effective_max_process_slots(), SHARED_TEXT_VA_SLOT_CAP);
    assert!(can_spawn_background_daemon(200));

    // Restore legacy default for other tests
    hm_vpm_set_va_slot_capacity(false, 0, LEGACY_VA_SLOT_CAP);
}

fn assert_proc_watch_after_reap(child: u32, waitid: bool) {
    let parent = crate::darwin::Process::new(95_001, 1, 1);
    register_process(child, parent.pid, 0, 0, "/synthetic/child");
    let (mut execs, mut forks, identity) = current_proc_watch(child);
    let (_, _, second_identity) = current_proc_watch(child);
    let mut delivered = false;
    assert!(poll_proc_watch(child, identity.as_ref(), NOTE_EXIT | NOTE_EXITSTATUS,
        &mut execs, &mut forks, &mut delivered).is_none());
    mark_process_exited(child, 15);
    mark_process_exited(child, 9); // original terminal status wins
    let mut wait = crate::darwin::TrapFrame::default();
    if waitid {
        wait.arguments = [1, child as u64, 0, 4 | 0x20, 0, 0, 0, 0]; // WNOWAIT
        assert!(dispatch_waitid(&parent, &mut wait));
        assert!(pid_exists(child));
        wait.arguments[3] = 4;
        assert!(dispatch_waitid(&parent, &mut wait));
        assert_eq!(wait.result[0], 0);
    } else {
        wait.arguments[0] = child as u64;
        assert!(dispatch_wait4(&parent, &mut wait));
        assert_eq!(wait.result[0], child as u64);
    }
    assert!(!pid_exists(child), "parent actually reaped child");
    // Explicit PID reuse tests incarnation identity, despite monotonic normal allocation.
    register_process(child, parent.pid, 0, 0, "/synthetic/new-incarnation");
    let (_, _, new_identity) = current_proc_watch(child);
    assert!(poll_proc_watch(child, new_identity.as_ref(), NOTE_EXITSTATUS,
        &mut 0, &mut 0, &mut false).is_none());
    assert_eq!(poll_proc_watch(child, identity.as_ref(), NOTE_EXIT | NOTE_EXITSTATUS,
        &mut execs, &mut forks, &mut delivered), Some((NOTE_EXIT | NOTE_EXITSTATUS, 15)));
    assert!(delivered);
    assert!(poll_proc_watch(child, identity.as_ref(), NOTE_EXITSTATUS,
        &mut execs, &mut forks, &mut delivered).is_none());
    assert_eq!(poll_proc_watch(child, second_identity.as_ref(), NOTE_EXIT,
        &mut 0, &mut 0, &mut false), Some((NOTE_EXIT, 0)));
    mark_process_exited(child, 0x0200);
    assert_eq!(poll_proc_watch(child, new_identity.as_ref(), NOTE_EXITSTATUS,
        &mut 0, &mut 0, &mut false), Some((NOTE_EXIT | NOTE_EXITSTATUS, 0x0200)));
    // No global tombstone: an unregistered post-reap observer cannot recover
    // a prior incarnation's status; only existing registered knotes retain it.
    wait.arguments = [child as u64, 0, 0, 0, 0, 0, 0, 0];
    assert!(dispatch_wait4(&parent, &mut wait));
    assert!(current_proc_watch(child).2.is_none());
}

#[test]
fn proc_watch_retains_requested_exit_status_after_wait4_reap() {
    assert_proc_watch_after_reap(95_002, false);
}

#[test]
fn proc_watch_retains_requested_exit_status_after_waitid_reap() {
    assert_proc_watch_after_reap(95_003, true);
}


#[test]
fn proc_watch_known_terminal_identity_bypasses_stale_remote_cache_and_releases_snapshot() {
    let parent = crate::darwin::Process::new(95_006, 1, 1);
    let child = 95_007;
    register_process(child, parent.pid, 0, 0, "/synthetic/child");
    let (_, _, identity) = current_proc_watch(child);
    let weak = Arc::downgrade(&identity.as_ref().unwrap().0);
    mark_process_exited(child, 0x0200);
    let mut wait = crate::darwin::TrapFrame::default();
    wait.arguments[0] = child as u64;
    assert!(dispatch_wait4(&parent, &mut wait));
    assert!(!pid_exists(child));
    let mut delivered = false;
    // Stale remote "still live" cache would suppress the missing-entry
    // fallback; a local incarnation must never consult it for its terminal result.
    assert_eq!(poll_proc_watch_with_remote(child, identity.as_ref(), NOTE_EXITSTATUS,
        &mut 0, &mut 0, &mut delivered, |_| panic!("known incarnation consulted remote cache")),
        Some((NOTE_EXIT | NOTE_EXITSTATUS, 0x0200)));
    assert!(delivered);
    assert!(weak.upgrade().is_some());
    drop(identity);
    assert!(weak.upgrade().is_none(), "no globally retained tombstone");

    // An unrelated remote-only watch keeps the existing fallback contract:
    // remote presence delays exit; unknown disappearance has no known status.
    let mut remote_exit = false;
    assert!(poll_proc_watch_with_remote(child, None, NOTE_EXITSTATUS,
        &mut 0, &mut 0, &mut remote_exit, |pid| { assert_eq!(pid, child); true }).is_none());
    assert_eq!(poll_proc_watch_with_remote(child, None, NOTE_EXITSTATUS,
        &mut 0, &mut 0, &mut remote_exit, |_| false), Some((NOTE_EXIT, 0)));
}


#[test]
fn proc_watch_stale_exit_publication_cannot_mark_pid_reused_during_cleanup() {
    let parent = crate::darwin::Process::new(97_007, 1, 1);
    let child = 97_008;
    register_process(child, parent.pid, 0, 0, "/synthetic/first-child");
    let (_, _, old_identity) = current_proc_watch(child);

    // Deterministic interleaving: another caller publishes/reaps the old
    // incarnation and registers the replacement while the first cleanup is
    // outside proc_table. The first caller must not publish against it.
    mark_process_exited_with_cleanup(child, 15, |pid| {
        mark_process_exited(pid, 9);
        let mut wait = crate::darwin::TrapFrame::default();
        wait.arguments[0] = pid as u64;
        assert!(dispatch_wait4(&parent, &mut wait));
        assert_eq!(wait.result[0], pid as u64);
        register_process(pid, parent.pid, 0, 0, "/synthetic/replacement");
    });

    let (_, _, new_identity) = current_proc_watch(child);
    assert!(!snapshot_pid(child).unwrap().exited);
    assert_eq!(poll_proc_watch(child, old_identity.as_ref(), NOTE_EXITSTATUS,
        &mut 0, &mut 0, &mut false), Some((NOTE_EXIT | NOTE_EXITSTATUS, 9)));
    assert!(poll_proc_watch(child, new_identity.as_ref(), NOTE_EXITSTATUS,
        &mut 0, &mut 0, &mut false).is_none());
    mark_process_exited(child, 0x0200);
    assert_eq!(poll_proc_watch(child, new_identity.as_ref(), NOTE_EXITSTATUS,
        &mut 0, &mut 0, &mut false), Some((NOTE_EXIT | NOTE_EXITSTATUS, 0x0200)));
    let mut wait = crate::darwin::TrapFrame::default();
    wait.arguments[0] = child as u64;
    assert!(dispatch_wait4(&parent, &mut wait));
}
