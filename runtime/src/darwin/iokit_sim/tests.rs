use super::*;

#[test]
fn duo_secondary_canvas_is_backed_before_pruning() {
    let mut reg = SimRegistry::default();
    if let Some(path) = std::env::var_os("HM_TEST_DUO_REGISTRY") {
        let root = parse_os_binary(&std::fs::read(path).unwrap()).unwrap();
        add_node_recursive(&mut reg, &root, None);
    } else {
        build_fallback_minimal_registry(&mut reg);
        assert!(attach_duo_panels(&mut reg).is_none());
        let outer = reg.nodes.iter().position(|n| n.name == "disp0").unwrap();
        let fb = reg.nodes.iter().position(|n| n.cls == "IOMobileFramebufferShim").unwrap();
        let mut inner = reg.nodes[outer].clone();
        inner.name = "dispsec".into();
        let props = inner.props.as_dict_mut().unwrap();
        dict_set(props, "canvas-width", OsValue::data(2007u32.to_le_bytes().to_vec()));
        dict_set(props, "canvas-height", OsValue::num32(2853));
        reg.nodes.push(inner);
        reg.nodes[outer].children.push(fb);
        for i in 0..2 {
            let mut display = reg.nodes[outer].clone();
            display.name = format!("display{i}");
            display.props = OsValue::dict(vec![
                ("display-index", OsValue::num32(i)),
                ("surface-type", OsValue::num32(i + 1)),
                ("display-rotation", OsValue::num32(i * 270)),
            ]);
            reg.nodes.push(display);
        }
    }
    let panels = attach_duo_panels(&mut reg).unwrap();
    reg.duo_panels = Some(panels);
    prune_unbacked_display_subsystems(&mut reg);
    sync_display_timing(&mut reg);
    assert_ne!(reg.nodes[panels[0].node].id, reg.nodes[panels[1].node].id);
    for (p, (w, h, transform)) in panels.into_iter().zip([(1398, 2034, 0), (2007, 2853, 3)]) {
        let fb = &reg.nodes[p.node];
        assert_eq!(dt_u32(fb, "NormalModeWidth"), Some(w));
        assert_eq!(dt_u32(fb, "NormalModeHeight"), Some(h));
        assert_eq!(dt_u32(fb, "IOFBTransform"), Some(transform));
    }
    let count = reg.nodes.len();
    assert_eq!(attach_duo_panels(&mut reg).unwrap()[1].node, panels[1].node);
    assert_eq!(reg.nodes.len(), count);
}

#[test]
fn duo_inner_orientation_survives_flat_host_samples() {
    for raw in 1..=6 {
        assert_eq!(panel_orientation(raw, false, 3), raw);
    }
    for (raw, expected) in [(1, 3), (2, 4), (3, 3), (4, 4), (5, 3), (6, 3)] {
        assert_eq!(panel_orientation(raw, true, 1), expected);
    }
    assert_eq!(panel_orientation(5, true, 4), 4);
    assert_eq!(panel_orientation(6, true, 4), 4);
}

#[test]
fn fallback_registry_publishes_core_simulator_services_and_keys() {
    let mut reg = SimRegistry::default();
    build_fallback_minimal_registry(&mut reg);
    post_process_registry(&mut reg);

    assert!(!match_all(
        &reg,
        &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOMobileFramebuffer"))])
    )
    .is_empty());
    assert!(!match_all(
        &reg,
        &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOCoreSurfaceRoot"))])
    )
    .is_empty());
    assert!(!match_all(
        &reg,
        &OsValue::dict(vec![("IOProviderClass", OsValue::str("AppleKeyStore"))])
    )
    .is_empty());
    assert!(!match_all(
        &reg,
        &OsValue::dict(vec![("IOProviderClass", OsValue::str("AppleSMC"))])
    )
    .is_empty());
    assert!(!match_all(
        &reg,
        &OsValue::dict(vec![("BSD Name", OsValue::str("en0"))])
    )
    .is_empty());
    assert!(entry_from_path(&reg, "IODeviceTree:/chosen").is_some());
    let arm_io_idx = entry_from_path(&reg, "IODeviceTree:/arm-io")
        .expect("IODeviceTree:/arm-io must exist for MobileGestalt");
    assert_eq!(
        reg.nodes[arm_io_idx].props.get("soc-generation").and_then(|v| v.as_bytes()),
        Some(&b"H17\0"[..])
    );
}

#[test]
fn direct_scanout_bypass_switches_to_gpu_composite_when_overlay_present() {
    use crate::iosurface::{table as surf_table, GpuBacking};

    let base_id = surf_table().insert_test_surface(1080, 2400, 0x4247_5241);
    let overlay_id = surf_table().insert_test_surface(1080, 240, 0x4247_5241);
    let cpu_only_id = surf_table().insert_test_surface(1080, 2400, 0x4247_5241);

    assert!(surf_table().register_gpu_image(
        base_id,
        GpuBacking {
            vk_image: 0x1001,
            width: 1080,
            height: 2400,
            vk_format: 44,
            is_private_gpu: true,
            owner_pid: 99,
            is_fullscreen_candidate: true,
            ..Default::default()
        }
    ));
    assert!(surf_table().register_gpu_image(
        overlay_id,
        GpuBacking {
            vk_image: 0x2002,
            width: 1080,
            height: 240,
            vk_format: 44,
            is_private_gpu: true,
            owner_pid: 26,
            is_fullscreen_candidate: false,
            ..Default::default()
        }
    ));

    // 1. Fullscreen GPU surface + 0 system overlays + single SwapEnd layer -> DirectScanout
    assert_eq!(
        decide_scanout_mode(&[base_id, 0, 0, 0], 0, 1080, 2400),
        Some(ScanoutMode::DirectScanout {
            surface_id: base_id
        })
    );

    // 2. System overlay active (e.g. notification banner / Control Center) -> GpuComposite
    assert_eq!(
        decide_scanout_mode(&[base_id, 0, 0, 0], 1, 1080, 2400),
        Some(ScanoutMode::GpuComposite {
            base_surface_id: base_id,
            overlay_surface_ids: [0, 0, 0, 0],
            overlay_count: 0,
        })
    );

    // 3. Multi-layer SwapEnd (base + overlay GPU IOSurface) -> GpuComposite with overlay listed
    assert_eq!(
        decide_scanout_mode(&[base_id, overlay_id, 0, 0], 0, 1080, 2400),
        Some(ScanoutMode::GpuComposite {
            base_surface_id: base_id,
            overlay_surface_ids: [overlay_id, 0, 0, 0],
            overlay_count: 1,
        })
    );

    // 4. Legacy CPU-only surface without VkImage -> LegacyCpuFallback
    assert_eq!(
        decide_scanout_mode(&[cpu_only_id, 0, 0, 0], 0, 1080, 2400),
        Some(ScanoutMode::LegacyCpuFallback {
            surface_id: cpu_only_id
        })
    );

    surf_table().release_global(base_id);
    surf_table().release_global(overlay_id);
    surf_table().release_global(cpu_only_id);
}

#[test]
fn tv_guest_swap_layout_and_display_profiles() {
    assert_eq!(tv_swap_delta(None, 0x830), 0);
    for model in ["AppleTV14,1", "HomeAccessory17,1"] {
        let tv = TvGuest::from_model(model);
        assert_eq!(tv_swap_delta(tv, 0xac), 0);
        assert_eq!(tv_swap_delta(tv, 0x830), 0x40);
        let (w, h, ppi) = harmonios_format::iokit_registry::builtin_panel_for_model(model).unwrap();
        let metrics = compute_scaled_framebuffer_dims(w, h, ppi, 1.0);
        assert_eq!((metrics.render_width, metrics.render_height, metrics.display_scale), (w, h, 2));
    }
}

#[test]
fn homeview_volume_validates_and_preserves_persona() {
    let root = std::env::temp_dir().join(format!("hm-home-volume-{}", std::process::id()));
    let mut reg = SimRegistry { ios_root: Some(root.clone()), ..Default::default() };
    let mut req = [0; 504];
    req[..8].copy_from_slice(b"apfsuuid");
    assert_eq!(create_homeview_volume(&mut reg, &req), Err(K_IO_RETURN_BAD_ARGUMENT));
    req[56..92].copy_from_slice(b"abcd1234-1234-1234-abcd-001122334455");
    assert_eq!(create_homeview_volume(&mut reg, &req), Ok(7));
    assert_eq!(create_homeview_volume(&mut reg, &req), Ok(7));
    req[56] = b'0';
    assert_eq!(create_homeview_volume(&mut reg, &req), Err(K_IO_RETURN_NO_SPACE));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn render_scale_computes_balanced_1080p_and_performance_tiers_and_updates_iomfb() {
    // Default panel scale on @3x phones is exact @2x (2/3 per axis) preserving 420x933 pt layout
    let default_scale = default_render_scale_for_panel(1260, 2800);
    assert!((default_scale - (2.0 / 3.0)).abs() < 0.001);
    let two_x = compute_scaled_framebuffer_dims(1260, 2800, 460, default_scale);
    assert_eq!(two_x.render_width, 840);
    assert_eq!(two_x.render_height, 1866);
    assert_eq!(two_x.display_scale, 2);
    let native = compute_scaled_framebuffer_dims(1260, 2800, 460, 1.0);
    assert_eq!(native.render_width, 1260);
    assert_eq!(native.render_height, 2800);
    assert_eq!(native.display_scale, 3);
    assert_eq!(native.effective_ppi, 460);
    // Sub-1125px explicit downscale drops to @2x so logical width never squeezes < 375pt
    let narrow = compute_scaled_framebuffer_dims(1260, 2800, 460, 1080.0 / 1260.0);
    assert_eq!(narrow.render_width, 1080);
    assert_eq!(narrow.display_scale, 2);
    // Physical width in mm stays consistent with proportional effective PPI
    let native_mm = 1260.0 * 25.4 / 460.0;
    let scaled_mm = narrow.render_width as f32 * 25.4 / narrow.effective_ppi as f32;
    assert!((native_mm - scaled_mm).abs() < 0.3);

    // Performance tier (0.65x) drops to 2x display scale and cuts pixel count by >55%
    let perf = compute_scaled_framebuffer_dims(1260, 2800, 460, 0.65);
    assert_eq!(perf.display_scale, 2);
    assert!(
        u64::from(perf.render_width) * u64::from(perf.render_height)
            < (1260u64 * 2800u64) / 2
    );

    // Spec parser handles named tiers and floats
    assert_eq!(parse_render_scale_spec("quarter", 1260, 2800), Some(0.5));
    assert_eq!(parse_render_scale_spec("1/4", 1260, 2800), Some(0.5));
    assert_eq!(parse_render_scale_spec("native", 1260, 2800), Some(1.0));
    assert_eq!(parse_render_scale_spec("performance", 1260, 2800), Some(0.65));
    assert_eq!(parse_render_scale_spec("0.75", 1260, 2800), Some(0.75));
    assert_eq!(parse_render_scale_spec("0.10", 1260, 2800), Some(0.40)); // clamped

    // Verify IOMobileFramebufferShim registry sync reflects scaled dimensions
    let prev_w = PANEL_WIDTH.swap(1260, Ordering::SeqCst);
    let prev_h = PANEL_HEIGHT.swap(2800, Ordering::SeqCst);
    let prev_ppi = PANEL_PPI.swap(460, Ordering::SeqCst);
    let prev_scale = RENDER_SCALE_BITS.load(Ordering::SeqCst);
    set_display_render_tier(RenderScaleTier::Performance);
    let mut reg = SimRegistry::default();
    build_fallback_minimal_registry(&mut reg);
    post_process_registry(&mut reg);
    let fb = reg
        .nodes
        .iter()
        .find(|n| n.cls == "IOMobileFramebufferShim")
        .unwrap();
    assert_eq!(
        fb.props.get("NormalModeWidth").and_then(|v| v.integer()),
        Some(u64::from(perf.render_width))
    );
    assert_eq!(
        fb.props.get("NormalModeHeight").and_then(|v| v.integer()),
        Some(u64::from(perf.render_height))
    );
    // Restore globals
    PANEL_WIDTH.store(prev_w, Ordering::SeqCst);
    PANEL_HEIGHT.store(prev_h, Ordering::SeqCst);
    PANEL_PPI.store(prev_ppi, Ordering::SeqCst);
    RENDER_SCALE_BITS.store(prev_scale, Ordering::SeqCst);
}

static SCHED_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn game_mode_throttles_only_non_critical_background_daemons() {
    let _guard = SCHED_TEST_LOCK.lock().unwrap();
    super::super::vpm_proc::set_va_slot_capacity(
        false,
        0,
        super::super::vpm_proc::LEGACY_VA_SLOT_CAP,
    );

    set_foreground_game_pid(0);
    assert!(!is_game_mode_active());
    assert!(!should_throttle_background_daemon("/usr/libexec/chronod", 50));

    // Activate Game Mode for foreground game PID 120
    set_foreground_game_pid(120);
    assert!(is_game_mode_active());
    assert_eq!(foreground_game_pid(), 120);

    // Non-critical background daemons are throttled (both full path and basename)
    assert!(should_throttle_background_daemon("/usr/libexec/PerfPowerServices", 30));
    assert!(should_throttle_background_daemon("/System/Library/PrivateFrameworks/ChronoCore.framework/Support/chronod", 31));
    assert!(should_throttle_background_daemon("dasd", 32));
    assert!(should_throttle_background_daemon("UserEventAgent", 33));
    assert!(should_throttle_background_daemon("photoanalysisd", 34));
    assert!(should_throttle_background_daemon("aonsensed", 35));
    assert!(should_throttle_background_daemon("hangtracerd", 36));
    assert!(background_daemon_throttle_delay_ms("chronod", 31) > 0);

    // Foreground game itself and critical system daemons are NEVER throttled
    assert!(!should_throttle_background_daemon("chronod", 120));
    assert!(!should_throttle_background_daemon("/sbin/launchd", 1));
    assert!(!should_throttle_background_daemon("/usr/libexec/backboardd", 10));
    assert!(!should_throttle_background_daemon("SpringBoard", 11));
    assert!(!should_throttle_background_daemon("audiomxd", 12));
    assert!(!should_throttle_background_daemon("containermanagerd", 13));
    assert!(!should_throttle_background_daemon("runningboardd", 14));
    assert_eq!(background_daemon_throttle_delay_ms("backboardd", 10), 0);

    set_foreground_game_pid(0);
    assert!(!is_game_mode_active());
}

#[test]
fn shared_text_mode_uncaps_background_daemon_throttling_and_preserves_legacy_55_slot_guard() {
    let _guard = SCHED_TEST_LOCK.lock().unwrap();

    // 1. Legacy 55-slot cache under slot pressure (53/55) throttles non-critical daemons
    //    even outside Game Mode, while keeping critical daemons unthrottled.
    set_foreground_game_pid(0);
    super::super::vpm_proc::set_va_slot_capacity(
        false,
        53,
        super::super::vpm_proc::LEGACY_VA_SLOT_CAP,
    );
    let legacy_cap = va_slot_capacity_report();
    assert!(!legacy_cap.shared_text_active);
    assert_eq!(legacy_cap.used_slots, 53);
    assert_eq!(legacy_cap.max_slots, 55);
    assert!(should_throttle_background_daemon("/usr/libexec/chronod", 45));
    assert!(should_throttle_background_daemon("dasd", 46));
    assert!(background_daemon_throttle_delay_ms("dasd", 46) > 0);
    assert!(!should_throttle_background_daemon("SpringBoard", 11));
    assert!(!should_throttle_background_daemon("/usr/libexec/backboardd", 10));

    // 2. Shared-TEXT mode active with 180 concurrent processes (180/512):
    //    uncaps background daemon throttling completely (even if Game Mode is active).
    set_foreground_game_pid(120);
    super::super::vpm_proc::set_va_slot_capacity(
        true,
        180,
        super::super::vpm_proc::SHARED_TEXT_VA_SLOT_CAP,
    );
    let mut st = false;
    let mut used = 0u32;
    let mut max = 0u32;
    let active = unsafe { hm_iokit_va_slot_capacity(&mut st, &mut used, &mut max) };
    assert!(active && st);
    assert_eq!(used, 180);
    assert_eq!(max, 512);
    assert!(!should_throttle_background_daemon("/usr/libexec/PerfPowerServices", 30));
    assert!(!should_throttle_background_daemon("/usr/libexec/chronod", 31));
    assert!(!should_throttle_background_daemon("dasd", 180));
    assert_eq!(background_daemon_throttle_delay_ms("chronod", 31), 0);

    // Restore legacy clean state
    set_foreground_game_pid(0);
    super::super::vpm_proc::set_va_slot_capacity(
        false,
        0,
        super::super::vpm_proc::LEGACY_VA_SLOT_CAP,
    );
}

#[test]
fn vsync_tick_wakes_waiter_and_tracks_120hz_period() {
    let before = VSYNC_SEQ.load(Ordering::Acquire);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        on_vsync_tick(123_456_789_000, 8_333_333, before + 1, true);
    });
    let (seq, ts) = wait_next_vsync(100);
    handle.join().unwrap();
    assert!(seq > before);
    assert_eq!(ts, 123_456_789_000);
    let (_, period, _, hw) = vsync_stats();
    assert_eq!(period, 8_333_333);
    assert!(hw);
}

#[test]
fn add_backlight_service_creates_apple_arm_backlight_once() {
    let mut reg = SimRegistry::default();
    build_fallback_minimal_registry(&mut reg);
    let count_before = reg
        .nodes
        .iter()
        .filter(|n| n.cls == "AppleARMBacklight")
        .count();
    add_backlight_service(&mut reg);
    add_backlight_service(&mut reg);
    let nodes: Vec<_> = reg
        .nodes
        .iter()
        .filter(|n| n.cls == "AppleARMBacklight")
        .collect();
    assert!(count_before <= 1);
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].props.get("backlight-control"), Some(&OsValue::Bool(true)));
    assert!(nodes[0].props.get("IODisplayParameters").is_some());
    assert!(nodes[0]
        .props
        .get("backlight-calibration-parameters")
        .is_some());
    assert!(accepting_user_client("AppleARMBacklight"));
}

#[test]
fn projected_app_window_routes_owner_pid_gpu_surface_independently() {
    use crate::iosurface::{table as surf_table, GpuBacking};
    use std::sync::atomic::AtomicU64;

    static CAPTURED_WIN: AtomicU64 = AtomicU64::new(0);
    static CAPTURED_SC: AtomicU64 = AtomicU64::new(0);
    static CAPTURED_SURF: AtomicU32 = AtomicU32::new(0);
    static CAPTURED_DIRECT: AtomicBool = AtomicBool::new(false);

    extern "C" fn test_present(
        window_id: u64,
        swapchain_handle: u64,
        _swap_id: u32,
        surface_id: u32,
        direct_scanout: bool,
    ) -> bool {
        CAPTURED_WIN.store(window_id, Ordering::Release);
        CAPTURED_SC.store(swapchain_handle, Ordering::Release);
        CAPTURED_SURF.store(surface_id, Ordering::Release);
        CAPTURED_DIRECT.store(direct_scanout, Ordering::Release);
        true
    }

    let app_pid = 4101u32;
    let other_pid = 4102u32;
    let app_sid = surf_table().insert_test_surface(1080, 2400, 0x4247_5241);
    let other_sid = surf_table().insert_test_surface(1080, 2400, 0x4247_5241);

    assert!(surf_table().register_gpu_image(
        app_sid,
        GpuBacking {
            vk_image: 0x3001,
            width: 1080,
            height: 2400,
            vk_format: 44,
            is_private_gpu: true,
            owner_pid: app_pid,
            is_fullscreen_candidate: true,
            ..Default::default()
        }
    ));
    assert!(surf_table().register_gpu_image(
        other_sid,
        GpuBacking {
            vk_image: 0x3002,
            width: 1080,
            height: 2400,
            vk_format: 44,
            is_private_gpu: true,
            owner_pid: other_pid,
            is_fullscreen_candidate: true,
            ..Default::default()
        }
    ));

    let bid = c"com.example.App";
    assert!(unsafe {
        hm_vpm_attach_app_window(app_pid, 0xAA01, 0xBB02, bid.as_ptr(), Some(test_present))
    });

    let mut out_win = 0u64;
    let mut out_sc = 0u64;
    assert!(unsafe { hm_vpm_lookup_app_window(app_pid, &mut out_win, &mut out_sc) });
    assert_eq!((out_win, out_sc), (0xAA01, 0xBB02));

    assert!(try_present_projected_surface(7, app_sid, true));
    assert_eq!(CAPTURED_WIN.load(Ordering::Acquire), 0xAA01);
    assert_eq!(CAPTURED_SC.load(Ordering::Acquire), 0xBB02);
    assert_eq!(CAPTURED_SURF.load(Ordering::Acquire), app_sid);
    assert!(CAPTURED_DIRECT.load(Ordering::Acquire));

    // Unprojected PID falls through to primary display path.
    assert!(!try_present_projected_surface(8, other_sid, true));

    assert!(hm_vpm_detach_app_window(app_pid));
    assert!(!try_present_projected_surface(9, app_sid, true));

    surf_table().release_global(app_sid);
    surf_table().release_global(other_sid);
}

#[test]
fn cleanup_process_detaches_projected_app_window() {
    let pid = 4201u32;
    assert!(attach_app_window(ProjectedWindow {
        pid,
        window_id: 0xCC01,
        swapchain_handle: 0xDD02,
        bundle_id: "com.example.Cleanup".to_string(),
        present_cb: None,
    }));
    assert!(lookup_app_window(pid).is_some());
    cleanup_process(pid);
    assert!(lookup_app_window(pid).is_none());
}

#[test]
fn post_process_registry_injects_hid_touch_and_button_services() {
    let mut reg = SimRegistry::default();
    reg.nodes.push(RegNode {
        name: "Root".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_0001,
        planes: PLANE_IO_SERVICE,
        props: OsValue::Dict(Vec::new()),
        parent: None,
        children: vec![1],
    });
    reg.nodes.push(RegNode {
        name: "arm-io".to_string(),
        cls: "AppleARMPE".to_string(),
        chain: vec![
            "AppleARMPE".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0100,
        planes: PLANE_IO_SERVICE,
        props: OsValue::Dict(Vec::new()),
        parent: Some(0),
        children: Vec::new(),
    });

    post_process_registry(&mut reg);

    for (page, usage, expected_name) in [
        (USAGE_PAGE_DIGITIZER, USAGE_TOUCH_SCREEN, "touchscreen"),
        (USAGE_PAGE_CONSUMER, USAGE_CONSUMER_CONTROL, "buttons"),
    ] {
        let node = reg
            .nodes
            .iter()
            .find(|n| {
                node_conforms(n, "IOHIDEventService")
                    && n.props.get("PrimaryUsagePage").and_then(|v| v.integer())
                        == Some(u64::from(page))
                    && n.props.get("PrimaryUsage").and_then(|v| v.integer())
                        == Some(u64::from(usage))
            })
            .expect("missing synthesized IOHIDEventService");
        assert_eq!(node.name, expected_name);
        assert_eq!(
            node.props.get("HIDServiceSupport"),
            Some(&OsValue::Bool(true))
        );
        assert_eq!(
            node.props.get("IOUserClientClass").and_then(|v| match v {
                OsValue::String(s) => Some(s.as_str()),
                _ => None,
            }),
            Some("IOHIDEventServiceUserClient")
        );
    }
}

fn build_mig_inband(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
    while (buf.len() & 3) != 0 {
        buf.push(0);
    }
}

fn build_mig_cstr(buf: &mut Vec<u8>, s: &str) {
    let len = (s.len() + 1) as u32;
    buf.extend_from_slice(&0u32.to_le_bytes()); // offset
    buf.extend_from_slice(&len.to_le_bytes()); // count
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
    while (buf.len() & 3) != 0 {
        buf.push(0);
    }
}

#[test]
fn hid_matching_notification_finds_touchscreen_by_hid_service_support() {
    ensure_registry_loaded();
    let process = Process::new(4320, 1, 1);
    // Exact `Matching` dict from iOS 27 `IOHIDEventServicePlugin.plugin/Info.plist`:
    // `{ "HIDServiceSupport": true }`.
    let match_dict = OsValue::dict(vec![("HIDServiceSupport", OsValue::Bool(true))]);
    let match_bin = serialize_os_binary(&match_dict);

    let mut data = Vec::new();
    build_mig_cstr(&mut data, "IOServiceFirstMatch");
    build_mig_inband(&mut data, &match_bin);
    let rq = ParsedMigRequest {
        id: 2884, // io_service_add_notification_bin_64
        remote: 0x103,
        local: 0x203,
        ports: [0x303, 0, 0, 0, 0, 0, 0, 0],
        nports: 1,
        ool_addr: 0,
        ool_size: 0,
        has_ool: false,
        data: &data,
    };
    let reply = serve_iokit_request(&process, IoHandle::IoMain, &rq)
        .expect("2884 should be handled");
    assert_eq!(reply.ret, 0);
    assert_eq!(reply.ports.len(), 1);
    let iter_port = reply.ports[0];
    assert_ne!(iter_port, 0);

    // Drain iterator via `io_iterator_next` (2802) and verify `touchscreen` is matched.
    let mut saw_touchscreen = false;
    let mut touchscreen_port = 0u32;
    for _ in 0..32 {
        let next_rq = ParsedMigRequest {
            id: 2802,
            remote: iter_port,
            local: 0x203,
            ports: [0; 8],
            nports: 0,
            ool_addr: 0,
            ool_size: 0,
            has_ool: false,
            data: &[],
        };
        let next_rep = serve_iokit_request(
            &process,
            lookup_handle(&process, iter_port).expect("iterator handle"),
            &next_rq,
        )
        .expect("2802 should be handled");
        let svc_port = next_rep.ports[0];
        if svc_port == 0 {
            break;
        }
        if let Some(IoHandle::Object { node }) = lookup_handle(&process, svc_port) {
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            if reg.nodes[node].name == "touchscreen" {
                saw_touchscreen = true;
                touchscreen_port = svc_port;
            }
        }
    }
    assert!(saw_touchscreen, "touchscreen not matched by HIDServiceSupport=true");

    // Verify `io_service_match_property_table_bin` (2882) matches touchscreen.
    let mut match_data = Vec::new();
    build_mig_inband(&mut match_data, &match_bin);
    let m_rq = ParsedMigRequest {
        id: 2882,
        remote: touchscreen_port,
        local: 0x203,
        ports: [0; 8],
        nports: 0,
        ool_addr: 0,
        ool_size: 0,
        has_ool: false,
        data: &match_data,
    };
    let m_rep = serve_iokit_request(
        &process,
        lookup_handle(&process, touchscreen_port).expect("touchscreen handle"),
        &m_rq,
    )
    .expect("2882 should be handled");
    assert_eq!(m_rep.ret, 0);
    assert_eq!(read_u32(&m_rep.payload, 0), Some(1));

    cleanup_process(process.pid);
}

#[test]
fn hid_event_service_open_map_notify_and_touch_delivery_end_to_end() {
    ensure_registry_loaded();
    let mut process = Process::new(4321, 1, 1);

    // Stub `map_file` callback so `io_connect_map_memory_into_task` succeeds in unit tests.
    unsafe extern "C" fn stub_map_file(
        _ctx: *const core::ffi::c_void,
        address: *mut u64,
        _size: u64,
        _prot: u32,
        _flags: u32,
        _fd: i32,
        _offset: u64,
    ) -> u32 {
        unsafe {
            *address = 0x7000_0000;
        }
        0
    }
    process.map_file = Some(stub_map_file);

    // Locate the `touchscreen` node in the loaded registry.
    let touch_node = {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        reg.nodes
            .iter()
            .position(|n| {
                node_conforms(n, "IOHIDEventService")
                    && n.props.get("PrimaryUsagePage").and_then(|v| v.integer())
                        == Some(u64::from(USAGE_PAGE_DIGITIZER))
                    && n.props.get("PrimaryUsage").and_then(|v| v.integer())
                        == Some(u64::from(USAGE_TOUCH_SCREEN))
            })
            .expect("touchscreen node must exist")
    };
    let touch_obj_port = alloc_object_port(&process, Some(touch_node));
    assert_ne!(touch_obj_port, 0);

    // 1. `IOServiceOpen(touchscreen, task, 'esuc', &connect)` (MIG 2862)
    let mut open_data = Vec::new();
    open_data.extend_from_slice(&HID_EVENT_SERVICE_CLIENT_TYPE.to_le_bytes());
    let open_rq = ParsedMigRequest {
        id: 2862,
        remote: touch_obj_port,
        local: 0x203,
        ports: [0; 8],
        nports: 0,
        ool_addr: 0,
        ool_size: 0,
        has_ool: false,
        data: &open_data,
    };
    let open_rep = serve_iokit_request(
        &process,
        lookup_handle(&process, touch_obj_port).unwrap(),
        &open_rq,
    )
    .expect("2862 should be handled");
    assert_eq!(open_rep.ret, 0);
    let conn_port = open_rep.ports[0];
    assert_ne!(conn_port, 0);

    // 2. `IOConnectMapMemory64(connect, 0, ...)` (MIG 2863)
    let map_data = 0u32.to_le_bytes();
    let map_rq = ParsedMigRequest {
        id: 2863,
        remote: conn_port,
        local: 0x203,
        ports: [0; 8],
        nports: 0,
        ool_addr: 0,
        ool_size: 0,
        has_ool: false,
        data: &map_data,
    };
    let map_rep = serve_iokit_request(
        &process,
        lookup_handle(&process, conn_port).unwrap(),
        &map_rq,
    )
    .expect("2863 should be handled");
    assert_eq!(map_rep.ret, 0);
    assert_eq!(read_u64(&map_rep.payload, 0), Some(0x7000_0000));
    assert_eq!(read_u64(&map_rep.payload, 8), Some(HID_QUEUE_BYTES));

    // 3. `IOConnectSetNotificationPort(connect, 0, notify_port, 0)` (MIG 2867)
    let notify_port = process.ports.allocate_receive().expect("notify receive port");
    let notif_rq = ParsedMigRequest {
        id: 2867,
        remote: conn_port,
        local: 0x203,
        ports: [notify_port, 0, 0, 0, 0, 0, 0, 0],
        nports: 1,
        ool_addr: 0,
        ool_size: 0,
        has_ool: false,
        data: &[],
    };
    let notif_rep = serve_iokit_request(
        &process,
        lookup_handle(&process, conn_port).unwrap(),
        &notif_rq,
    )
    .expect("2867 should be handled");
    assert_eq!(notif_rep.ret, 0);

    // 4. Inject a Down + Up touch and verify `IOSharedDataQueue` tail advances with 2x188B elements.
    inject_hid_touch(0, 0, 0.5, 0.5, 1_000_000);
    inject_hid_touch(0, 2, 0.5, 0.5, 2_000_000);
    {
        let hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let svc = hid
            .services
            .iter()
            .find(|s| s.node == touch_node)
            .expect("hid service binding");
        assert_eq!(svc.owner_pid, process.pid);
        assert_eq!(svc.notify_port, notify_port);
        assert!(!svc.host_queue.is_null());
        let tail = unsafe { (*(svc.host_queue.add(2) as *const AtomicU32)).load(Ordering::Acquire) };
        let expected_entry = 4 + 2 * (std::mem::size_of::<HidDigitizerElement>() as u32);
        assert_eq!(tail, 2 * expected_entry);
    }

    cleanup_process(process.pid);
}

#[test]
fn post_process_registry_registers_audio_and_bluetooth_nodes() {
    let mut reg = SimRegistry::default();
    build_fallback_minimal_registry(&mut reg);
    post_process_registry(&mut reg);

    assert!(!match_all(&reg, &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOAudioEngine"))])).is_empty());
    assert!(!match_all(&reg, &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOAudioEngineInput"))])).is_empty());
    assert!(!match_all(&reg, &OsValue::dict(vec![("IOProviderClass", OsValue::str("IOBluetoothHCIController"))])).is_empty());

    assert!(accepting_user_client("IOAudioEngine"));
    assert!(accepting_user_client("IOAudioEngineInput"));
    assert!(accepting_user_client("IOBluetoothHCIController"));
}

#[test]
fn brightness_bridge_updates_registry_and_invokes_host_callback() {
    static LAST_CB_BITS: AtomicU32 = AtomicU32::new(0);
    static CB_CALLS: AtomicU32 = AtomicU32::new(0);
    extern "C" fn on_brightness(level: f32) {
        LAST_CB_BITS.store(level.to_bits(), Ordering::Release);
        CB_CALLS.fetch_add(1, Ordering::AcqRel);
    }

    LAST_CB_BITS.store(0, Ordering::Release);
    CB_CALLS.store(0, Ordering::Release);
    set_brightness_callback(Some(on_brightness));

    // Guest update notifies host callback
    set_display_brightness(0.75, true);
    assert!((display_brightness() - 0.75).abs() < 1e-5);
    assert_eq!(CB_CALLS.load(Ordering::Acquire), 1);
    assert!((f32::from_bits(LAST_CB_BITS.load(Ordering::Acquire)) - 0.75).abs() < 1e-5);

    // Host -> guest sync does not re-trigger host callback
    set_display_brightness(0.25, false);
    assert!((display_brightness() - 0.25).abs() < 1e-5);
    assert_eq!(CB_CALLS.load(Ordering::Acquire), 1);

    // Property extraction supports IODisplayParameters fixed-point brightness
    let props = OsValue::dict(vec![(
        "IODisplayParameters",
        OsValue::dict(vec![(
            "brightness",
            OsValue::dict(vec![("value", OsValue::num64(0x4000))]),
        )]),
    )]);
    let extracted = extract_brightness_from_os_value(&props).expect("brightness extracted");
    assert!((extracted - 0.25).abs() < 1e-4);

    set_brightness_callback(None);
}

#[test]
fn audio_and_mic_bridge_routes_callbacks_and_enforces_permission() {
    static OUT_BYTES: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn out_ctrl(_start: bool, _rate: u32, _ch: u32) -> i32 {
        0
    }
    extern "C" fn out_write(_ptr: *const u8, len: usize, _rate: u32, _ch: u32) -> i32 {
        OUT_BYTES.fetch_add(len, Ordering::AcqRel);
        len as i32
    }
    extern "C" fn in_ctrl(_start: bool, _rate: u32, _ch: u32) -> i32 {
        0
    }
    extern "C" fn in_read(out_ptr: *mut u8, cap: usize) -> i32 {
        let n = cap.min(4);
        unsafe {
            std::ptr::write_bytes(out_ptr, 0x5A, n);
        }
        n as i32
    }

    OUT_BYTES.store(0, Ordering::Release);
    set_audio_callbacks(Some(out_ctrl), Some(out_write), Some(in_ctrl), Some(in_read));
    set_mic_permission(true);

    assert_eq!(audio_output_control(true, 48_000, 2), 0);
    assert_eq!(audio_output_write(&[1, 2, 3, 4], 48_000, 2), 4);
    assert_eq!(OUT_BYTES.load(Ordering::Acquire), 4);

    let mut cap_buf = [0u8; 8];
    assert_eq!(audio_input_control(true, 48_000, 1), 0);
    assert_eq!(audio_input_read(&mut cap_buf), 4);
    assert_eq!(&cap_buf[..4], &[0x5A, 0x5A, 0x5A, 0x5A]);

    // Denied mic permission blocks capture cleanly
    set_mic_permission(false);
    assert_eq!(audio_input_control(true, 48_000, 1), K_IO_RETURN_NOT_PERMITTED);
    assert_eq!(audio_input_read(&mut cap_buf), K_IO_RETURN_NOT_PERMITTED);

    set_mic_permission(true);
    set_audio_callbacks(None, None, None, None);
}

#[test]
fn bluetooth_bridge_tracks_power_and_cb_state() {
    set_bluetooth_state(CB_MANAGER_STATE_POWERED_OFF, false);
    assert_eq!(bluetooth_state(), CB_MANAGER_STATE_POWERED_OFF);
    assert!(!bluetooth_powered_on());

    set_bluetooth_state(CB_MANAGER_STATE_POWERED_ON, true);
    assert_eq!(bluetooth_state(), CB_MANAGER_STATE_POWERED_ON);
    assert!(bluetooth_powered_on());
}

#[test]
fn shared_event_registry_and_swap_end_wait_signal_roundtrip() {
    // 1. Registering with port=0 allocates a non-zero fallback port; explicit port preserves it.
    let (wait_id, wait_port) = register_shared_event(31, 0x1903);
    let (sig_id, sig_port) = register_shared_event(31, 0);
    assert_ne!(wait_id, 0);
    assert_eq!(wait_port, 0x1903);
    assert_ne!(sig_id, 0);
    assert_ne!(sig_port, 0);
    assert_eq!(lookup_shared_event(31, wait_port), wait_id);
    assert_eq!(lookup_shared_event(31, sig_port), sig_id);

    // 2. Signal monotonicity and wait behavior.
    assert!(!wait_shared_event(wait_id, 1, 0));
    assert_eq!(signal_shared_event(wait_id, 5), 5);
    assert_eq!(signal_shared_event(wait_id, 3), 5);
    assert!(wait_shared_event(wait_id, 5, 0));

    // 3. Parse SwapEnd 1760-byte payload (wait at 0x2a8/0x50, signal at 0x2bc/0x78).
    let mut payload = vec![0u8; 1760];
    payload[0x2a8..0x2ac].copy_from_slice(&wait_port.to_le_bytes());
    payload[0x50..0x58].copy_from_slice(&5u64.to_le_bytes());
    payload[0x2bc + 4..0x2bc + 8].copy_from_slice(&sig_port.to_le_bytes());
    payload[0x78 + 8..0x78 + 16].copy_from_slice(&7u64.to_le_bytes());

    let (waits, signals) = parse_swap_end_events(31, &payload);
    assert_eq!(waits, vec![(wait_id, 5)]);
    assert_eq!(signals, vec![(sig_id, 7)]);

    // 4. Signaling from SwapEnd advances the signal event so backboardd frame 3 does not stall.
    for (ev, val) in signals {
        signal_shared_event(ev, val);
    }
    assert_eq!(shared_event_value(sig_id), 7);
    assert!(wait_shared_event(sig_id, 7, 0));

    // 5. Unregister cleans up table entries cleanly.
    unregister_shared_event(31, wait_port, wait_id);
    unregister_shared_event(31, sig_port, sig_id);
    assert_eq!(lookup_shared_event(31, wait_port), 0);
    assert_eq!(lookup_shared_event(31, sig_port), 0);
}

#[test]
fn iphone_duo_profile_and_state_guards() {
    static DUO_LOCK: Mutex<()> = Mutex::new(());
    let _guard = DUO_LOCK.lock().unwrap();

    let (name, subtype, island, idiom) = device_profile_for_machine("iPhone19,4");
    assert_eq!(name, b"iPhone Duo\0");
    assert_eq!(subtype, 2034);
    assert_eq!(island, Some(144));
    assert_eq!(idiom, b"phone\0");

    let (prev_angle, prev_posture, prev_crease) = duo_state_snapshot();
    let prev_w = PANEL_WIDTH.load(Ordering::SeqCst);
    let prev_h = PANEL_HEIGHT.load(Ordering::SeqCst);
    let prev_ppi = PANEL_PPI.load(Ordering::SeqCst);
    let prev_hz = PANEL_REFRESH_HZ.load(Ordering::SeqCst);

    // Hinge clamping and posture clamping
    set_duo_hinge_state(-12.5, DUO_POSTURE_FOLDED);
    let (angle, posture, _) = duo_state_snapshot();
    assert_eq!(angle, 0.0);
    assert_eq!(posture, DUO_POSTURE_FOLDED);

    set_duo_hinge_state(245.0, 99);
    let (angle, posture, _) = duo_state_snapshot();
    assert_eq!(angle, 180.0);
    assert_eq!(posture, DUO_POSTURE_EXPANDED);

    set_duo_hinge_state(92.25, DUO_POSTURE_HALF_FOLDED);
    let (angle, posture, _) = duo_state_snapshot();
    assert!((angle - 92.25).abs() < 0.002);
    assert_eq!(posture, DUO_POSTURE_HALF_FOLDED);

    set_duo_hinge_state(f32::NAN, DUO_POSTURE_EXPANDED);
    let (angle, posture, _) = duo_state_snapshot();
    assert_eq!(angle, 180.0);
    assert_eq!(posture, DUO_POSTURE_EXPANDED);

    // Crease rect sanitization
    set_duo_crease_rect(f32::NAN, f32::INFINITY, -10.0, f32::NEG_INFINITY);
    let (_, _, crease) = duo_state_snapshot();
    assert_eq!(crease, [0.0, 0.0, 0.0, 0.0]);

    set_duo_crease_rect(300.0, 0.0, 26.0, 890.0);
    let (_, _, crease) = duo_state_snapshot();
    assert_eq!(crease, [300.0, 0.0, 26.0, 890.0]);

    // Display geometry range guards
    set_display_geometry(1878, 2670, 458, 120);
    assert_eq!(PANEL_WIDTH.load(Ordering::SeqCst), 1878);
    assert_eq!(PANEL_HEIGHT.load(Ordering::SeqCst), 2670);
    assert_eq!(PANEL_PPI.load(Ordering::SeqCst), 458);
    assert_eq!(PANEL_REFRESH_HZ.load(Ordering::SeqCst), 120);

    // Out-of-range values leave existing geometry intact
    set_display_geometry(32, 0, 50, 15);
    assert_eq!(PANEL_WIDTH.load(Ordering::SeqCst), 1878);
    assert_eq!(PANEL_HEIGHT.load(Ordering::SeqCst), 2670);
    assert_eq!(PANEL_PPI.load(Ordering::SeqCst), 458);
    assert_eq!(PANEL_REFRESH_HZ.load(Ordering::SeqCst), 120);

    set_display_geometry(63, 63, 1001, 241);
    assert_eq!(PANEL_WIDTH.load(Ordering::SeqCst), 1878);
    assert_eq!(PANEL_HEIGHT.load(Ordering::SeqCst), 2670);
    assert_eq!(PANEL_PPI.load(Ordering::SeqCst), 458);
    assert_eq!(PANEL_REFRESH_HZ.load(Ordering::SeqCst), 120);

    // C ABI entry points forward properly
    hm_iokit_set_duo_hinge(45.5, DUO_POSTURE_HALF_FOLDED);
    hm_iokit_set_duo_crease(10.0, 20.0, 30.0, 40.0);
    hm_iokit_set_display_geometry(1398, 2034, 458, 120);
    let (angle, posture, crease) = duo_state_snapshot();
    assert!((angle - 45.5).abs() < 0.002);
    assert_eq!(posture, DUO_POSTURE_HALF_FOLDED);
    assert_eq!(crease, [10.0, 20.0, 30.0, 40.0]);
    assert_eq!(PANEL_WIDTH.load(Ordering::SeqCst), 1398);
    assert_eq!(PANEL_HEIGHT.load(Ordering::SeqCst), 2034);

    // Restore globals
    set_duo_hinge_state(prev_angle, prev_posture);
    set_duo_crease_rect(prev_crease[0], prev_crease[1], prev_crease[2], prev_crease[3]);
    PANEL_WIDTH.store(prev_w, Ordering::SeqCst);
    PANEL_HEIGHT.store(prev_h, Ordering::SeqCst);
    PANEL_PPI.store(prev_ppi, Ordering::SeqCst);
    PANEL_REFRESH_HZ.store(prev_hz, Ordering::SeqCst);
}
