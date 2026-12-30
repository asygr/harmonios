//! IOKit Registry loader, fallback tree builder, display timing sync,
//! Duo panel attachment, and plane/path/property matching.

use super::*;

pub(super) fn ensure_registry_loaded() {
    {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        if reg.loaded {
            return;
        }
    }
    let mut reg = registry_lock().write().unwrap_or_else(|e| e.into_inner());
    if reg.loaded {
        return;
    }
    ensure_battery_from_env();
    reg.nodes.clear();
    reg.dt_root = None;
    reg.battery_node = None;

    let mut loaded_from_file = false;
    if let Some(root_dir) = reg.ios_root.clone() {
        crate::darwin::aks::init_master_key(&root_dir);
        crate::darwin::sysctl::load_identity_from_ios_root(&root_dir);
        let id_path = root_dir.join("System/Library/Caches/harmonios/identity");
        if let Ok(text) = std::fs::read_to_string(&id_path) {
            let mut id_w: Option<u32> = None;
            let mut id_h: Option<u32> = None;
            for line in text.lines() {
                if let Some(panel) = line.strip_prefix("panel=") {
                    let (wh, ppi_opt) = match panel.split_once('@') {
                        Some((a, b)) => (a, b.parse::<u32>().ok()),
                        None => (panel, None),
                    };
                    if let Some((ws, hs)) = wh.split_once('x') {
                        if let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                            if PANEL_WIDTH.load(Ordering::Acquire) == 0 {
                                PANEL_WIDTH.store(w, Ordering::Release);
                                PANEL_HEIGHT.store(h, Ordering::Release);
                            }
                        }
                    }
                    if let Some(p) = ppi_opt {
                        if PANEL_PPI.load(Ordering::Acquire) == 0 {
                            PANEL_PPI.store(p, Ordering::Release);
                        }
                    }
                } else if let Some(v) = line.strip_prefix("panel_width=") {
                    id_w = v.trim().parse::<u32>().ok();
                } else if let Some(v) = line.strip_prefix("panel_height=") {
                    id_h = v.trim().parse::<u32>().ok();
                } else if let Some(v) = line.strip_prefix("panel_ppi=") {
                    if let Ok(p) = v.trim().parse::<u32>() {
                        if PANEL_PPI.load(Ordering::Acquire) == 0 {
                            PANEL_PPI.store(p, Ordering::Release);
                        }
                    }
                }
            }
            if let (Some(w), Some(h)) = (id_w, id_h) {
                if PANEL_WIDTH.load(Ordering::Acquire) == 0 {
                    PANEL_WIDTH.store(w, Ordering::Release);
                    PANEL_HEIGHT.store(h, Ordering::Release);
                }
            }
        }
        let reg_path = root_dir.join("System/Library/Caches/harmonios/registry.bin");
        if let Ok(bytes) = std::fs::read(&reg_path) {
            if let Ok(val) = parse_os_binary(&bytes) {
                add_node_recursive(&mut reg, &val, None);
                loaded_from_file = true;
            }
        }
    }

    if !loaded_from_file {
        build_fallback_minimal_registry(&mut reg);
    }

    post_process_registry(&mut reg);
    if crate::darwin::sysctl::tv_guest() == Some(TvGuest::HomeView) {
        if let Some(bytes) = reg.ios_root.as_ref().and_then(|root| std::fs::read(root.join(USER_VOLUME_LABEL)).ok()) {
            if let Some(label) = homeview_label(&bytes) {
                set_homeview_label(&mut reg, label);
            }
        }
    }
    reg.loaded = true;
}

pub(super) const CHOSEN_DEMOTED_FUSE_PROPS: &[(&str, u32)] = &[
    ("certificate-production-status", 1),
    ("certificate-security-mode", 1),
    ("effective-production-status-ap", 0),
    ("effective-production-status-sep", 1),
    ("effective-security-mode-ap", 1),
    ("effective-security-mode-sep", 1),
];

pub(super) fn ensure_chosen_demoted_fuses(props: &mut Vec<(String, OsValue)>) {
    for &(key, val) in CHOSEN_DEMOTED_FUSE_PROPS {
        dict_set(props, key, OsValue::data(val.to_le_bytes().to_vec()));
    }
    // Empty SysCfg v2 header ('SCfg', size=24, maxSize=24, version=0x00020002,
    // flags=0, count=0). Without it, MobileGestaltHelper falls back to
    // IOServiceAddMatchingNotification for AppleDiagnosticDataAccessReadOnly
    // and blocks SpringBoard when rebuilding com.apple.MobileGestalt.plist.
    if !props.iter().any(|(k, _)| k == "syscfg-v2-data") {
        dict_set(
            props,
            "syscfg-v2-data",
            OsValue::data(vec![
                b'g', b'f', b'C', b'S', 24, 0, 0, 0, 24, 0, 0, 0, 2, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0,
                0,
            ]),
        );
    }
}

pub(super) fn make_hid_event_service_node(
    id: u64,
    parent: usize,
    name: &str,
    product: &str,
    usage_page: u32,
    usage: u32,
    display_integrated: bool,
) -> RegNode {
    let mut props = vec![
        ("IOClass", OsValue::str("IOHIDEventDriver")),
        ("IOProviderClass", OsValue::str("IOHIDInterface")),
        ("IOUserClientClass", OsValue::str("IOHIDEventServiceUserClient")),
        ("HIDServiceSupport", OsValue::Bool(true)),
        ("Built-In", OsValue::Bool(true)),
        ("Transport", OsValue::str("SPI")),
        ("Product", OsValue::str(product)),
        ("Manufacturer", OsValue::str("Apple Inc.")),
        ("VendorID", OsValue::num32(0x05AC)),
        ("ProductID", OsValue::num32(0)),
        ("LocationID", OsValue::num32(0)),
        ("PrimaryUsagePage", OsValue::num32(usage_page)),
        ("PrimaryUsage", OsValue::num32(usage)),
        (
            "DeviceUsagePairs",
            OsValue::Array(vec![OsValue::dict(vec![
                ("DeviceUsagePage", OsValue::num32(usage_page)),
                ("DeviceUsage", OsValue::num32(usage)),
            ])]),
        ),
        ("ReportInterval", OsValue::num32(8333)),
    ];
    if display_integrated {
        props.push(("DisplayIntegrated", OsValue::Bool(true)));
    }
    RegNode {
        name: name.to_string(),
        cls: "IOHIDEventDriver".to_string(),
        chain: vec![
            "IOHIDEventDriver".to_string(),
            "IOHIDEventService".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(props),
        parent: Some(parent),
        children: Vec::new(),
    }
}

pub(super) fn has_hid_usage(reg: &SimRegistry, usage_page: u32, usage: u32) -> bool {
    reg.nodes.iter().any(|n| {
        node_conforms(n, "IOHIDEventService")
            && n.props.get("PrimaryUsagePage").and_then(|v| v.integer()) == Some(u64::from(usage_page))
            && n.props.get("PrimaryUsage").and_then(|v| v.integer()) == Some(u64::from(usage))
    })
}

pub(super) fn build_fallback_minimal_registry(reg: &mut SimRegistry) {
    let w = PANEL_WIDTH.load(Ordering::Acquire).max(1170);
    let h = PANEL_HEIGHT.load(Ordering::Acquire).max(2532);
    let ppi = PANEL_PPI.load(Ordering::Acquire).max(458);
    let root = RegNode {
        name: "Root".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_0100,
        planes: PLANE_IO_SERVICE | PLANE_IO_DEVICE_TREE,
        props: OsValue::Dict(Vec::new()),
        parent: None,
        children: vec![1, 2],
    };
    let machine = crate::darwin::sysctl::current_machine();
    let board = crate::darwin::sysctl::current_board();
    let (marketing, subtype, island_loc, idiom) = device_profile_for_machine(&machine);
    let arm_pe = RegNode {
        name: board,
        cls: "AppleARMPE".to_string(),
        chain: vec![
            "AppleARMPE".to_string(),
            "IOPlatformExpertDevice".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0101,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![("IOClass", OsValue::str("AppleARMPE"))]),
        parent: Some(0),
        children: vec![3, 4, 5, 6, 7, 8, 9],
    };
    let dt_root = RegNode {
        name: "device-tree".to_string(),
        cls: "IOPlatformExpertDevice".to_string(),
        chain: vec![
            "IOPlatformExpertDevice".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0102,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::dict(vec![
            ("model", OsValue::data(b"iPhone17,1\0".to_vec())),
            (
                "compatible",
                OsValue::data(b"D93AP\0iPhone17,1\0AppleARM\0".to_vec()),
            ),
        ]),
        parent: Some(0),
        children: vec![10, 11, 12],
    };
    let io_res = RegNode {
        name: "IOResources".to_string(),
        cls: "IOResources".to_string(),
        chain: vec![
            "IOResources".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0103,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("IOResources")),
            ("IOKit", OsValue::str("IOKit")),
        ]),
        parent: Some(1),
        children: Vec::new(),
    };
    let surf_root = RegNode {
        name: "IOSurfaceRoot".to_string(),
        cls: "IOSurfaceRoot".to_string(),
        chain: vec![
            "IOSurfaceRoot".to_string(),
            "IOCoreSurfaceRoot".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0104,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("IOSurfaceRoot")),
            ("name", OsValue::data(b"IOCoreSurfaceRoot\0".to_vec())),
            (
                "compatible",
                OsValue::data(b"IOCoreSurfaceRoot\0IOSurfaceRoot\0".to_vec()),
            ),
        ]),
        parent: Some(1),
        children: Vec::new(),
    };
    let disp0 = RegNode {
        name: "IOMobileFramebuffer".to_string(),
        cls: "IOMobileFramebufferShim".to_string(),
        chain: vec![
            "IOMobileFramebufferShim".to_string(),
            "IOMobileFramebufferAP".to_string(),
            "IOMobileFramebuffer".to_string(),
            "IOFramebuffer".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0105,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("IOMobileFramebufferShim")),
            ("IOProviderClass", OsValue::str("AppleARMIODevice")),
            ("IOUserClientClass", OsValue::str("IOMobileFramebufferUserClient")),
            ("IOMFBDisplayExternal", OsValue::Bool(false)),
            ("IOMFBDisplayRefresh", iomfb_display_refresh_dict(120)),
            ("NormalModeHeight", OsValue::num32(h)),
            ("NormalModeWidth", OsValue::num32(w)),
            ("DotPitch", OsValue::num32(ppi)),
            ("IOFBTransform", OsValue::num32(if w > h { 0 } else { 3 })),
            (
                "TimingElements",
                OsValue::Array(vec![OsValue::dict(vec![
                    (
                        "HorizontalAttributes",
                        OsValue::dict(vec![
                            ("Active", OsValue::num32(w)),
                            ("Total", OsValue::num32(w + 80)),
                            ("SyncRate", OsValue::num32(120u32 << 16)),
                            ("PreciseSyncRate", OsValue::num32(120u32 << 16)),
                        ]),
                    ),
                    (
                        "VerticalAttributes",
                        OsValue::dict(vec![
                            ("Active", OsValue::num32(h)),
                            ("Total", OsValue::num32(h + 60)),
                            ("SyncRate", OsValue::num32(120u32 << 16)),
                            ("PreciseSyncRate", OsValue::num32(120u32 << 16)),
                        ]),
                    ),
                ])]),
            ),
        ]),
        parent: Some(1),
        children: Vec::new(),
    };
    let aks = RegNode {
        name: "AppleKeyStore".to_string(),
        cls: "AppleKeyStore".to_string(),
        chain: vec![
            "AppleKeyStore".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0106,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![("IOClass", OsValue::str("AppleKeyStore"))]),
        parent: Some(1),
        children: Vec::new(),
    };
    let pm = RegNode {
        name: "IOPMrootDomain".to_string(),
        cls: "IOPMrootDomain".to_string(),
        chain: vec![
            "IOPMrootDomain".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_0107,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![("IOClass", OsValue::str("IOPMrootDomain"))]),
        parent: Some(1),
        children: Vec::new(),
    };
    let touch = make_hid_event_service_node(
        0x1_0000_0108,
        1,
        "touchscreen",
        "Touchscreen",
        USAGE_PAGE_DIGITIZER,
        USAGE_TOUCH_SCREEN,
        true,
    );
    let buttons = make_hid_event_service_node(
        0x1_0000_0109,
        1,
        "buttons",
        "Buttons",
        USAGE_PAGE_CONSUMER,
        USAGE_CONSUMER_CONTROL,
        false,
    );
    let orientation = make_hid_event_service_node(
        0x1_0000_010d,
        1,
        "orientation",
        "DeviceOrientation",
        USAGE_PAGE_SENSOR,
        USAGE_DEVICE_ORIENTATION,
        false,
    );
    let init_scale = u32::from(render_display_metrics().display_scale);
    let mut chosen_props = vec![(
        "display-scale".to_string(),
        OsValue::data(init_scale.to_le_bytes().to_vec()),
    )];
    ensure_chosen_demoted_fuses(&mut chosen_props);
    let chosen = RegNode {
        name: "chosen".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_010a,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::Dict(chosen_props),
        parent: Some(2),
        children: Vec::new(),
    };
    let mut product_props = vec![
        ("product-name", OsValue::data(b"iPhone\0".to_vec())),
        ("product-description", OsValue::data(b"iPhone\0".to_vec())),
        ("marketing-name", OsValue::data(marketing.to_vec())),
        ("artwork-device-idiom", OsValue::data(idiom.to_vec())),
        (
            "artwork-device-subtype",
            OsValue::data(subtype.to_le_bytes().to_vec()),
        ),
        (
            "artwork-scale-factor",
            OsValue::data(u32::from(render_display_metrics().display_scale).to_le_bytes().to_vec()),
        ),
        (
            "artwork-display-gamut",
            OsValue::data(0u32.to_le_bytes().to_vec()),
        ),
        (
            "artwork-dynamic-displaymode",
            OsValue::data(0u32.to_le_bytes().to_vec()),
        ),
        (
            "display-corner-radius",
            if crate::darwin::sysctl::is_iphone_duo() {
                // Outer cover display: 59 pt corner radius; inner unfolded display: 55 pt.
                let corner_pt = if PANEL_WIDTH.load(Ordering::Acquire)
                    <= PANEL_HEIGHT.load(Ordering::Acquire)
                {
                    59u32
                } else {
                    55u32
                };
                let scale = u32::from(render_display_metrics().display_scale);
                let mut v = (corner_pt * scale).to_le_bytes().to_vec();
                v.extend_from_slice(&scale.to_le_bytes());
                OsValue::data(v)
            } else {
                OsValue::data(0u32.to_le_bytes().to_vec())
            },
        ),
    ];
    if let Some(loc) = island_loc {
        product_props.push((
            "island-notch-location",
            OsValue::data(loc.to_le_bytes().to_vec()),
        ));
    }
    let product = RegNode {
        name: "product".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_010b,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::dict(product_props),
        parent: Some(2),
        children: Vec::new(),
    };
    let arm_io = RegNode {
        name: "arm-io".to_string(),
        cls: "IORegistryEntry".to_string(),
        chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
        id: 0x1_0000_010c,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::dict(vec![("soc-generation", OsValue::data(b"H17\0".to_vec()))]),
        parent: Some(2),
        children: Vec::new(),
    };
    reg.dt_root = Some(2);
    reg.nodes = vec![
        root, arm_pe, dt_root, io_res, surf_root, disp0, aks, pm, touch, buttons, chosen, product,
        arm_io, orientation,
    ];
    let arm_io_idx = 12;
    reg.nodes[2].children.push(arm_io_idx);
    let dt_disp0_idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "disp0".to_string(),
        cls: "AppleARMIODevice".to_string(),
        chain: vec![
            "AppleARMIODevice".to_string(),
            "IOPlatformDevice".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: 0x1_0000_010e,
        planes: PLANE_IO_DEVICE_TREE,
        props: OsValue::dict(vec![
            ("name", OsValue::data(b"disp0\0".to_vec())),
            ("device_type", OsValue::data(b"display-subsystem\0".to_vec())),
            ("compatible", OsValue::data(b"disp0,t8140\0".to_vec())),
            ("IONameMatch", OsValue::str("IOMobileFramebuffer")),
        ]),
        parent: Some(arm_io_idx),
        children: Vec::new(),
    });
    reg.nodes[arm_io_idx].children.push(dt_disp0_idx);
    let orient_idx = 13;
    reg.nodes[1].children.push(orient_idx);
}

pub(super) fn add_node_recursive(reg: &mut SimRegistry, v: &OsValue, parent: Option<usize>) -> usize {
    let idx = reg.nodes.len();
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let cls = v
        .get("class")
        .and_then(|x| x.as_str())
        .unwrap_or("IORegistryEntry")
        .to_string();
    let chain = v
        .get("chain")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let id = v.get("id").and_then(|x| x.integer()).unwrap_or(0);
    let planes = v.get("planes").and_then(|x| x.integer()).unwrap_or(0);
    let props = v
        .get("props")
        .cloned()
        .unwrap_or_else(|| OsValue::Dict(Vec::new()));

    reg.nodes.push(RegNode {
        name: name.clone(),
        cls,
        chain,
        id,
        planes,
        props,
        parent,
        children: Vec::new(),
    });
    if name == "device-tree" && reg.dt_root.is_none() {
        reg.dt_root = Some(idx);
    }
    if let Some(children) = v.get("children").and_then(|x| x.as_array()) {
        let mut child_indices = Vec::with_capacity(children.len());
        for ch in children {
            let ci = add_node_recursive(reg, ch, Some(idx));
            child_indices.push(ci);
        }
        reg.nodes[idx].children = child_indices;
    }
    idx
}

pub(super) fn node_conforms(node: &RegNode, cls: &str) -> bool {
    node.cls == cls || node.chain.iter().any(|c| c == cls)
}

pub(super) fn post_process_registry(reg: &mut SimRegistry) {
    let scale = render_display_metrics().display_scale;
    for n in &mut reg.nodes {
        if n.name == "chosen" {
            if let Some(d) = n.props.as_dict_mut() {
                dict_set(
                    d,
                    "display-scale",
                    OsValue::data(u32::from(scale).to_le_bytes().to_vec()),
                );
                ensure_chosen_demoted_fuses(d);
            }
        } else if n.name == "product" {
            if let Some(d) = n.props.as_dict_mut() {
                dict_set(
                    d,
                    "artwork-scale-factor",
                    OsValue::data(u32::from(scale).to_le_bytes().to_vec()),
                );
                let machine = crate::darwin::sysctl::current_machine();
                let (marketing, subtype, island_loc, idiom) =
                    device_profile_for_machine(&machine);
                dict_set(d, "artwork-device-idiom", OsValue::data(idiom.to_vec()));
                dict_set(
                    d,
                    "artwork-device-subtype",
                    OsValue::data(subtype.to_le_bytes().to_vec()),
                );
                if let Some(loc) = island_loc {
                    dict_set(
                        d,
                        "island-notch-location",
                        OsValue::data(loc.to_le_bytes().to_vec()),
                    );
                }
                let scale = u32::from(render_display_metrics().display_scale);
                dict_set(d, "artwork-scale-factor", OsValue::data(scale.to_le_bytes().to_vec()));
                if crate::darwin::sysctl::is_iphone_duo() {
                    let is_outer = PANEL_WIDTH.load(Ordering::Acquire)
                        <= PANEL_HEIGHT.load(Ordering::Acquire);
                    let corner_pt = if is_outer { 59u32 } else { 55u32 };
                    let subtype = if is_outer { 2034u32 } else { 2853u32 };
                    dict_set(
                        d,
                        "artwork-device-subtype",
                        OsValue::data(subtype.to_le_bytes().to_vec()),
                    );
                    let mut v = (corner_pt * scale).to_le_bytes().to_vec();
                    v.extend_from_slice(&scale.to_le_bytes());
                    dict_set(d, "display-corner-radius", OsValue::data(v));
                }
                dict_set(
                    d,
                    "marketing-name",
                    OsValue::data(marketing.to_vec()),
                );
            }
        } else if n.name == "device-tree" {
            if let Some(d) = n.props.as_dict_mut() {
                let machine = crate::darwin::sysctl::current_machine();
                let mut m_bytes = machine.as_bytes().to_vec();
                m_bytes.push(0);
                dict_set(d, "model", OsValue::data(m_bytes));
                if TvGuest::from_model(&machine).is_some() {
                    continue; // Keep the board list supplied by the device tree.
                }
                let mut compat = Vec::new();
                compat.extend_from_slice(machine.as_bytes());
                compat.push(0);
                compat.extend_from_slice(b"AppleARM\0");
                dict_set(d, "compatible", OsValue::data(compat));
            }
        }
    }
    super::device_identity::apply_device_identity(reg);
    if let Some(dt_root) = reg.dt_root {
        if entry_from_path(reg, "IODeviceTree:/product").is_none() {
            let machine = crate::darwin::sysctl::current_machine();
            let (marketing, subtype, island_loc, idiom) = device_profile_for_machine(&machine);
            let product: &[u8] = if TvGuest::from_model(&machine).is_some() {
                marketing
            } else {
                b"iPhone\0"
            };
            let mut prod_props = vec![
                ("product-name", OsValue::data(product.to_vec())),
                ("product-description", OsValue::data(product.to_vec())),
                ("marketing-name", OsValue::data(marketing.to_vec())),
                ("artwork-device-idiom", OsValue::data(idiom.to_vec())),
                (
                    "artwork-device-subtype",
                    OsValue::data(subtype.to_le_bytes().to_vec()),
                ),
                (
                    "artwork-scale-factor",
                    OsValue::data(u32::from(scale).to_le_bytes().to_vec()),
                ),
            ];
            if let Some(loc) = island_loc {
                prod_props.push((
                    "island-notch-location",
                    OsValue::data(loc.to_le_bytes().to_vec()),
                ));
            }
            let prod_idx = reg.nodes.len();
            reg.nodes.push(RegNode {
                name: "product".to_string(),
                cls: "IORegistryEntry".to_string(),
                chain: vec!["IORegistryEntry".to_string(), "OSObject".to_string()],
                id: 0x1_0000_010b,
                planes: PLANE_IO_DEVICE_TREE,
                props: OsValue::dict(prod_props),
                parent: Some(dt_root),
                children: Vec::new(),
            });
            reg.nodes[dt_root].children.push(prod_idx);
        }
    }
    reg.duo_panels = if crate::darwin::sysctl::is_iphone_duo()
        && std::env::var("HM_DUO_DUAL_DISPLAY").as_deref() != Ok("0")
    {
        attach_duo_panels(reg)
    } else {
        None
    };
    prune_unbacked_display_subsystems(reg);
    sync_display_timing(reg);
    size_disk(reg);
    add_virtual_services(reg);
    for (idx, n) in reg.nodes.iter().enumerate() {
        if node_conforms(n, "IOPMPowerSource") {
            reg.battery_node = Some(idx);
            break;
        }
    }
    for node in &mut reg.nodes {
        if node.cls == "AppleARMPE"
            && !node.chain.iter().any(|c| c == "IOPlatformExpertDevice")
        {
            node.chain.insert(1, "IOPlatformExpertDevice".to_string());
        }
    }
    add_network_stack(reg);
    add_backlight_service(reg);
    add_audio_services(reg);
    add_bluetooth_service(reg);
    ensure_credential_manager(reg);
    add_smc(reg);
    add_haptics(reg);
    add_camera_services(reg);
}


#[derive(Clone, Copy, Debug)]
pub(super) struct DuoPanel {
    pub(super) node: usize,
    pub(super) index: usize,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) rotation: u32,
}

pub(super) fn dt_u32(node: &RegNode, key: &str) -> Option<u32> {
    match node.props.get(key)? {
        OsValue::Data(bytes) => Some(u32::from_le_bytes(bytes.as_slice().try_into().ok()?)),
        other => other.integer()?.try_into().ok(),
    }
}

// Upgrade existing single-shim registry.bin files in memory. The firmware
// owns display-index, native rotation and inner canvas. Keep both services
// stable across posture changes so existing IOConnect ports stay valid.
pub(super) fn attach_duo_panels(reg: &mut SimRegistry) -> Option<[DuoPanel; 2]> {
    let subsystem = |name: &str| reg.nodes.iter().position(|n| {
        n.name == name && n.props.get("device_type").is_some_and(|v| {
            matches!(v, OsValue::Data(b) if b.strip_suffix(&[0]).unwrap_or(b) == b"display-subsystem")
        })
    });
    let outer = subsystem("disp0")?;
    let inner = subsystem("dispsec")?;
    let panel = |idx, parent: usize, defaults: (u32, u32)| {
        let display = reg.nodes.iter().find(|n| {
            dt_u32(n, "display-index") == Some(idx) && n.props.get("surface-type").is_some()
        })?;
        let rotation = dt_u32(display, "display-rotation")?;
        let width = dt_u32(&reg.nodes[parent], "canvas-width").unwrap_or(defaults.0);
        let height = dt_u32(&reg.nodes[parent], "canvas-height").unwrap_or(defaults.1);
        if !(64..=8192).contains(&width) || !(64..=8192).contains(&height) {
            return None;
        }
        Some(DuoPanel { node: parent, index: idx as usize, width, height, rotation })
    };
    let mut panels = [panel(0, outer, (1398, 2034))?, panel(1, inner, (2007, 2853))?];
    let shim = |parent: usize| reg.nodes[parent].children.iter().copied()
        .find(|&i| reg.nodes[i].cls == "IOMobileFramebufferShim");
    panels[0].node = shim(outer)?;
    panels[1].node = match shim(inner) {
        Some(existing) => existing,
        None => {
            let mut fb = reg.nodes[panels[0].node].clone();
            fb.name = reg.nodes[inner].name.clone();
            fb.parent = Some(inner);
            fb.id = reg.nodes.iter().map(|n| n.id).max()?.checked_add(1)?;
            fb.children.clear();
            let id = reg.nodes.len();
            reg.nodes.push(fb);
            reg.nodes[inner].children.push(id);
            id
        }
    };
    Some(panels)
}

/// Remove secondary/external `device_type = "display-subsystem"` or
/// `"ext-display-subsystem"` DeviceTree nodes (such as `dispsec` and `dispext0`
/// on `iPhone19,4` / iPhone Duo) that have no backing `IOMobileFramebufferShim`
/// child. Otherwise `IOMobileFramebuffer.framework` (`getDisplayListNumber` +
/// `iomfb_populate_all_display_infos`) counts `expect >= 2` and blocks 25s in
/// `backboardd` + 25s in `SpringBoard` (= 50s boot stall) waiting for
/// framebuffer services that never register.
pub(super) fn prune_unbacked_display_subsystems(reg: &mut SimRegistry) {
    let mut to_prune = Vec::new();
    for (idx, node) in reg.nodes.iter().enumerate() {
        let is_display_subsystem = node.props.as_dict().is_some_and(|d| {
            d.iter().any(|(k, v)| {
                k == "device_type"
                    && matches!(
                        v,
                        OsValue::Data(b)
                            if matches!(
                                b.as_slice(),
                                b"display-subsystem\0"
                                    | b"display-subsystem"
                                    | b"ext-display-subsystem\0"
                                    | b"ext-display-subsystem"
                            )
                    )
            })
        });
        if !is_display_subsystem {
            continue;
        }
        let has_fb_child = node.children.iter().any(|&c| {
            reg.nodes
                .get(c)
                .is_some_and(|child| child.cls == "IOMobileFramebufferShim")
        });
        if !has_fb_child {
            to_prune.push(idx);
        }
    }
    for idx in to_prune {
        if let Some(parent_idx) = reg.nodes[idx].parent.take() {
            if let Some(parent) = reg.nodes.get_mut(parent_idx) {
                parent.children.retain(|&c| c != idx);
            }
        }
        reg.nodes[idx].planes = 0;
        reg.nodes[idx].children.clear();
        if let Some(d) = reg.nodes[idx].props.as_dict_mut() {
            d.retain(|(k, _)| k != "device_type");
        }
    }
}

pub(super) fn iomfb_display_refresh_dict(hz: u32) -> OsValue {
    let rate = u64::from(hz.max(1));
    let fixed = (1u64 << 32) / rate;
    let ticks = 24_000_000u64 / rate;
    OsValue::dict(vec![
        ("displayMinRefreshInterval", OsValue::num64(fixed)),
        ("displayMaxRefreshInterval", OsValue::num64(fixed)),
        ("displayMinRefreshIntervalMachTime", OsValue::num64(ticks)),
        ("displayMaxRefreshIntervalMachTime", OsValue::num64(ticks)),
        ("displayRefreshStep", OsValue::num64(0)),
        ("displayRefreshStepMachTime", OsValue::num64(0)),
    ])
}

pub(super) fn sync_display_timing(reg: &mut SimRegistry) {
    let metrics = render_display_metrics();
    let w = metrics.render_width;
    let h = metrics.render_height;
    let ppi = metrics.effective_ppi;
    let hz = PANEL_REFRESH_HZ.load(Ordering::Acquire);
    if w == 0 || h == 0 {
        return;
    }
    if crate::darwin::sysctl::is_iphone_duo() {
        // On iPhone Duo, DisplayExtendedProperties.DisplayRotation=270 already rotates
        // the 2007x2853 inner panel into wide-fold landscape at orientation=1 (Portrait).
        CURRENT_ORIENTATION.store(1u32, Ordering::Release);
    }
    let duo_inner_main = crate::darwin::sysctl::is_iphone_duo()
        && PANEL_WIDTH.load(Ordering::Acquire) > PANEL_HEIGHT.load(Ordering::Acquire);
    if let Some(ps) = reg.duo_panels.as_mut() {
        if duo_inner_main {
            ps[0].width = 2007;
            ps[0].height = 2853;
            ps[0].rotation = 0;
            ps[1].width = 1398;
            ps[1].height = 2034;
            ps[1].rotation = 0;
        } else {
            ps[0].width = 1398;
            ps[0].height = 2034;
            ps[0].rotation = 0;
            ps[1].width = 2007;
            ps[1].height = 2853;
            ps[1].rotation = 0;
        }
    }
    for (node, n) in reg.nodes.iter_mut().enumerate() {
        if crate::darwin::sysctl::is_iphone_duo() && n.props.get("surface-type").is_some() {
            if let Some(didx) = dt_u32(n, "display-index") {
                if didx <= 1 {
                    // Keep display-rotation = 0 so SpringBoard Home Screen and UIStatusBarWindow
                    // (AxisAlignableSplit2007) share the exact same native coordinate system:
                    // portrait 669x951 when upright, rotating to wide-fold 951x669 via host sensor.
                    let rot = 0u32;
                    if let Some(d) = n.props.as_dict_mut() {
                        let val = match d.iter().find(|(k, _)| k == "display-rotation").map(|(_, v)| v) {
                            Some(OsValue::Data(_)) => OsValue::data(rot.to_le_bytes().to_vec()),
                            _ => OsValue::num32(rot),
                        };
                        dict_set(d, "display-rotation", val);
                    }
                }
            }
        }
        if n.name == "chosen" {
            if let Some(d) = n.props.as_dict_mut() {
                dict_set(
                    d,
                    "display-scale",
                    OsValue::data(u32::from(metrics.display_scale).to_le_bytes().to_vec()),
                );
            }
            continue;
        }
        if n.name == "product" {
            if let Some(d) = n.props.as_dict_mut() {
                let scale = u32::from(metrics.display_scale);
                dict_set(
                    d,
                    "artwork-scale-factor",
                    OsValue::data(scale.to_le_bytes().to_vec()),
                );
                if crate::darwin::sysctl::is_iphone_duo() {
                    let is_outer = PANEL_WIDTH.load(Ordering::Acquire)
                        <= PANEL_HEIGHT.load(Ordering::Acquire);
                    let corner_pt = if is_outer { 59u32 } else { 55u32 };
                    let subtype = 2034u32;
                    let _ = is_outer;
                    dict_set(
                        d,
                        "artwork-device-subtype",
                        OsValue::data(subtype.to_le_bytes().to_vec()),
                    );
                    let mut v = (corner_pt * scale).to_le_bytes().to_vec();
                    v.extend_from_slice(&scale.to_le_bytes());
                    dict_set(d, "display-corner-radius", OsValue::data(v));
                }
            }
            continue;
        }
        if n.cls != "IOMobileFramebufferShim" {
            continue;
        }
        let Some(props) = n.props.as_dict_mut() else {
            continue;
        };
        let panel = reg.duo_panels.and_then(|ps| ps.into_iter().find(|p| p.node == node));
        let (w, h, transform) = if let Some(p) = panel {
            let uuid = if p.index == 0 {
                "00000000-0000-0000-0000-000000000001"
            } else {
                "00000000-0000-0000-0000-000000000002"
            };
            // Xcode iPhone Duo screenIDs: outer LCD = 1 (main), inner LCD-1 = 3.
            // ID 1 is the system main LCD, so it must belong to the outer panel.
            dict_set(props, "DisplayID", OsValue::num32(if p.index == 0 { 1 } else { 3 }));
            // Keep disp0 (p.index == 0) as the active main LCD (primary=false -> index 0)
            // so QuartzCore always treats it as AppleInternalDisplay and applies
            // DisplayExtendedProperties[0] (270 when unfolded -> 951x669 D77; 0 when folded -> 466x678 D76).
            dict_set(props, "IOMFBDisplayPrimary", OsValue::num32(u32::from(p.index == 0)));
            dict_set(props, "primary", OsValue::Bool(p.index != 0));
            dict_set(props, "external", OsValue::Bool(false));
            dict_set(props, "DisplayUUID", OsValue::String(uuid.to_string()));
            dict_set(props, "displayUUID", OsValue::String(uuid.to_string()));
            dict_set(props, "IOMFBUUID", OsValue::String(uuid.to_string()));
            dict_set(props, "unique-id", OsValue::String(uuid.to_string()));
            dict_set(props, "BuiltIn", OsValue::Bool(true));
            (p.width, p.height, p.rotation / 90)
        } else {
            (w, h, if w > h { 0 } else { 3 })
        };
        dict_set(props, "NormalModeWidth", OsValue::num32(w));
        dict_set(props, "NormalModeHeight", OsValue::num32(h));
        dict_set(props, "DotPitch", OsValue::num32(ppi));
        dict_set(
            props,
            "IOFBTransform",
            OsValue::num32(transform),
        );
        if hz > 0 {
            dict_set(props, "IOMFBDisplayRefresh", iomfb_display_refresh_dict(hz));
        }
        let mut has_timing_elements = false;
        for (k, v) in props.iter_mut() {
            if k == "TimingElements" {
                has_timing_elements = true;
                if let OsValue::Array(arr) = v {
                    if let Some(OsValue::Dict(elem)) = arr.first_mut() {
                        let rate16 = (hz as u64) << 16;
                        for (ek, ev) in elem.iter_mut() {
                            if ek == "HorizontalAttributes" {
                                if let Some(ha) = ev.as_dict_mut() {
                                    dict_set(ha, "Active", OsValue::num32(w));
                                    dict_set(ha, "Total", OsValue::num32(w + 80));
                                    if hz > 0 {
                                        dict_set(
                                            ha,
                                            "SyncRate",
                                            OsValue::Number {
                                                bits: 32,
                                                raw: rate16,
                                            },
                                        );
                                        dict_set(
                                            ha,
                                            "PreciseSyncRate",
                                            OsValue::Number {
                                                bits: 32,
                                                raw: rate16,
                                            },
                                        );
                                    }
                                }
                            } else if ek == "VerticalAttributes" {
                                if let Some(va) = ev.as_dict_mut() {
                                    dict_set(va, "Active", OsValue::num32(h));
                                    dict_set(va, "Total", OsValue::num32(h + 60));
                                    if hz > 0 {
                                        dict_set(
                                            va,
                                            "SyncRate",
                                            OsValue::Number {
                                                bits: 32,
                                                raw: rate16,
                                            },
                                        );
                                        dict_set(
                                            va,
                                            "PreciseSyncRate",
                                            OsValue::Number {
                                                bits: 32,
                                                raw: rate16,
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            } else if k == "DisplayAttributes" {
                if let Some(da) = v.as_dict_mut() {
                    for (dk, dv) in da.iter_mut() {
                        if dk == "ProductAttributes" {
                            if let Some(pa) = dv.as_dict_mut() {
                                let w_cm = ((w as u64) * 254 / (ppi as u64 * 100)).max(1) as u32;
                                let h_cm = ((h as u64) * 254 / (ppi as u64 * 100)).max(1) as u32;
                                dict_set(pa, "MaxHorizontalImageSize", OsValue::num32(w_cm));
                                dict_set(pa, "MaxVerticalImageSize", OsValue::num32(h_cm));
                            }
                        }
                    }
                }
            }
        }
        if !has_timing_elements {
            let rate16 = ((if hz > 0 { hz } else { 120 }) as u64) << 16;
            dict_set(
                props,
                "TimingElements",
                OsValue::Array(vec![OsValue::dict(vec![
                    (
                        "HorizontalAttributes",
                        OsValue::dict(vec![
                            ("Active", OsValue::num32(w)),
                            ("Total", OsValue::num32(w + 80)),
                            (
                                "SyncRate",
                                OsValue::Number {
                                    bits: 32,
                                    raw: rate16,
                                },
                            ),
                            (
                                "PreciseSyncRate",
                                OsValue::Number {
                                    bits: 32,
                                    raw: rate16,
                                },
                            ),
                        ]),
                    ),
                    (
                        "VerticalAttributes",
                        OsValue::dict(vec![
                            ("Active", OsValue::num32(h)),
                            ("Total", OsValue::num32(h + 60)),
                            (
                                "SyncRate",
                                OsValue::Number {
                                    bits: 32,
                                    raw: rate16,
                                },
                            ),
                            (
                                "PreciseSyncRate",
                                OsValue::Number {
                                    bits: 32,
                                    raw: rate16,
                                },
                            ),
                        ]),
                    ),
                ])]),
            );
        }
    }
}

pub(super) fn size_disk(reg: &mut SimRegistry) {
    #[cfg(unix)]
    if let Some(ref root) = reg.ios_root {
        let var_dir = root.join("private/var");
        let target = if var_dir.exists() {
            var_dir
        } else {
            root.clone()
        };
        if let Ok(c_path) = std::ffi::CString::new(target.to_string_lossy().as_bytes()) {
            #[repr(C)]
            struct Statvfs {
                f_bsize: u64,
                f_frsize: u64,
                f_blocks: u64,
                _rest: [u64; 16],
            }
            extern "C" {
                fn statvfs(path: *const c_char, buf: *mut Statvfs) -> i32;
            }
            let mut sv: Statvfs = unsafe { std::mem::zeroed() };
            if unsafe { statvfs(c_path.as_ptr(), &mut sv) } == 0 && sv.f_blocks > 0 {
                let unit = if sv.f_frsize > 0 {
                    sv.f_frsize
                } else {
                    sv.f_bsize.max(4096)
                };
                let disk_bytes = sv.f_blocks.saturating_mul(unit);
                if disk_bytes > 0 {
                    for n in &mut reg.nodes {
                        if n.cls == "IOMedia" {
                            if let Some(d) = n.props.as_dict_mut() {
                                dict_set(d, "Size", OsValue::num64(disk_bytes));
                            }
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn max_entry_id(reg: &SimRegistry) -> u64 {
    reg.nodes
        .iter()
        .map(|n| n.id)
        .max()
        .unwrap_or(0x1_0000_0100)
}


pub(super) fn node_props_snapshot(reg: &SimRegistry, idx: usize) -> OsValue {
    if reg.battery_node == Some(idx) {
        overlay_live_battery(&reg.nodes[idx].props)
    } else {
        reg.nodes[idx].props.clone()
    }
}

pub(super) fn plane_bit(plane: &str) -> u64 {
    if plane == "IODeviceTree" {
        PLANE_IO_DEVICE_TREE
    } else {
        PLANE_IO_SERVICE
    }
}

pub(super) fn children_in(reg: &SimRegistry, idx: usize, bit: u64) -> Vec<usize> {
    reg.nodes[idx]
        .children
        .iter()
        .copied()
        .filter(|&c| (reg.nodes[c].planes & bit) != 0)
        .collect()
}

pub(super) fn name_matches(node: &RegNode, want: &str) -> bool {
    if node.name == want {
        return true;
    }
    if let Some((prefix, _)) = want.split_once('@') {
        if node.name == prefix {
            return true;
        }
    }
    if let Some(compat) = node.props.get("compatible").and_then(|v| v.as_bytes()) {
        for part in compat.split(|&b| b == 0) {
            if !part.is_empty() && part == want.as_bytes() {
                return true;
            }
        }
    }
    if let Some(nm) = node.props.get("name").and_then(|v| v.as_bytes()) {
        let mut trimmed = nm;
        while trimmed.last() == Some(&0) {
            trimmed = &trimmed[..trimmed.len() - 1];
        }
        if trimmed == want.as_bytes() {
            return true;
        }
    }
    false
}

pub(super) fn entry_from_path(reg: &SimRegistry, path: &str) -> Option<usize> {
    let (plane, rest_raw) = match path.split_once(':') {
        Some((p, r)) => (p, r),
        None => ("IOService", path),
    };
    if plane == "IOPower" {
        let last = rest_raw.rsplit('/').next().unwrap_or(rest_raw);
        return reg
            .nodes
            .iter()
            .position(|n| (n.planes & PLANE_IO_SERVICE) != 0 && (n.name == last || n.cls == last));
    }
    let bit = plane_bit(plane);
    let mut cur = if bit == PLANE_IO_DEVICE_TREE {
        reg.dt_root?
    } else {
        0usize
    };
    if cur >= reg.nodes.len() {
        return None;
    }
    let rest_owned;
    let rest = if bit == PLANE_IO_DEVICE_TREE && !rest_raw.is_empty() && !rest_raw.starts_with('/') {
        // Resolve DeviceTree aliases when present (e.g. `IODeviceTree:chosen`).
        rest_owned = format!("/{rest_raw}");
        rest_owned.as_str()
    } else {
        rest_raw
    };
    for comp in rest.split('/') {
        if comp.is_empty() {
            continue;
        }
        let found = children_in(reg, cur, bit)
            .into_iter()
            .find(|&c| name_matches(&reg.nodes[c], comp) || reg.nodes[c].cls == comp)?;
        cur = found;
    }
    Some(cur)
}

pub(super) fn path_of_entry(reg: &SimRegistry, idx: usize, plane: &str) -> String {
    let bit = plane_bit(plane);
    let stop = if bit == PLANE_IO_DEVICE_TREE {
        reg.dt_root
    } else {
        Some(0)
    };
    let mut comps = Vec::new();
    let mut cur = Some(idx);
    while let Some(c) = cur {
        if Some(c) == stop {
            break;
        }
        comps.push(reg.nodes[c].name.as_str());
        cur = reg.nodes[c].parent;
    }
    if comps.is_empty() {
        format!("{plane}:/")
    } else {
        comps.reverse();
        format!("{plane}:/{}", comps.join("/"))
    }
}

pub(super) fn prop_dict_match(props: &OsValue, want: &OsValue) -> bool {
    let Some(entries) = want.as_dict() else {
        return false;
    };
    entries
        .iter()
        .all(|(k, v)| props.get(k).is_some_and(|have| have.os_equal(v)))
}

pub(super) fn entry_matches(reg: &SimRegistry, idx: usize, m: &OsValue) -> bool {
    let node = &reg.nodes[idx];
    if let Some(v) = m.get("IOProviderClass").and_then(|x| x.as_str()) {
        if !node_conforms(node, v) {
            return false;
        }
    }
    if let Some(v) = m.get("IOClass").and_then(|x| x.as_str()) {
        if !node_conforms(node, v) {
            return false;
        }
    }
    if let Some(v) = m.get("IONameMatch") {
        let mut any = false;
        if let Some(s) = v.as_str() {
            any = name_matches(node, s);
        } else if let Some(arr) = v.as_array() {
            any = arr
                .iter()
                .any(|x| x.as_str().is_some_and(|s| name_matches(node, s)));
        }
        if !any {
            return false;
        }
    }
    let props = node_props_snapshot(reg, idx);
    if let Some(v) = m.get("IOPropertyMatch") {
        if v.as_dict().is_some() {
            if !prop_dict_match(&props, v) {
                return false;
            }
        } else if let Some(arr) = v.as_array() {
            if !arr.iter().any(|x| prop_dict_match(&props, x)) {
                return false;
            }
        }
    }
    if let Some(s) = m.get("IOPropertyExistsMatch").and_then(|x| x.as_str()) {
        if props.get(s).is_none() {
            return false;
        }
    }
    if let Some(s) = m.get("IOPathMatch").and_then(|x| x.as_str()) {
        if entry_from_path(reg, s) != Some(idx) {
            return false;
        }
    }
    if let Some(want_id) = m.get("IORegistryEntryID").and_then(|x| x.integer()) {
        if want_id != node.id {
            return false;
        }
    }
    if let Some(parent_m) = m.get("IOParentMatch") {
        let Some(p_idx) = node.parent else {
            return false;
        };
        if !entry_matches(reg, p_idx, parent_m) {
            return false;
        }
    }
    if let Some(res_key) = m.get("IOResourceMatch").and_then(|x| x.as_str()) {
        let Some(res_idx) = reg.nodes.iter().position(|n| n.cls == "IOResources") else {
            return false;
        };
        if reg.nodes[res_idx].props.get(res_key).is_none() {
            return false;
        }
    }

    const SPECIAL_KEYS: &[&str] = &[
        "IOProviderClass",
        "IOClass",
        "IONameMatch",
        "IOPropertyMatch",
        "IOPropertyExistsMatch",
        "IOPathMatch",
        "IORegistryEntryID",
        "IOParentMatch",
        "IOResourceMatch",
        "IOMatchCategory",
        "IOProbeScore",
        "IOKitDebug",
        "IOUserClientClass",
        "IOMatchedPersonality",
        "IONameMatched",
        "IOMatchedAtBoot",
        "IOServiceMatchDeferred",
    ];
    if let Some(entries) = m.as_dict() {
        for (k, v) in entries {
            if SPECIAL_KEYS.contains(&k.as_str()) {
                continue;
            }
            if k == "IOLocationMatch" {
                return false;
            }
            let prop_key = if k == "IOBSDName" {
                "BSD Name"
            } else {
                k.as_str()
            };
            if !props.get(prop_key).is_some_and(|have| have.os_equal(v)) {
                return false;
            }
        }
    }
    true
}

pub(super) fn match_all(reg: &SimRegistry, m: &OsValue) -> Vec<usize> {
    (0..reg.nodes.len())
        .filter(|&i| entry_matches(reg, i, m))
        .collect()
}

/// Resolve `/dev/disk*` or `/dev/rdisk*` against `IOMedia` entries in `registry.bin`.
/// Returns `(is_raw, darwin_rdev, optional_disk_image_path)`.
pub fn resolve_disk_node(dev_name: &str) -> Option<(bool, u32, Option<PathBuf>)> {
    let (raw, base) = match dev_name.strip_prefix('r') {
        Some(rest) => (true, rest),
        None => (false, dev_name),
    };
    if !base.starts_with("disk") {
        return None;
    }
    ensure_registry_loaded();
    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
    for n in &reg.nodes {
        let Some(bsd) = n.props.get("BSD Name").and_then(|v| v.as_str()) else {
            continue;
        };
        if bsd != base {
            continue;
        }
        let Some(major) = n.props.get("BSD Major").and_then(|v| v.integer()) else {
            continue;
        };
        let Some(minor) = n.props.get("BSD Minor").and_then(|v| v.integer()) else {
            continue;
        };
        let rdev = ((major as u32) << 24) | (minor as u32);
        let img = reg.ios_root.as_ref().and_then(|root| {
            root.parent()
                .map(|parent| parent.join("disks").join(base))
        });
        return Some((raw, rdev, img));
    }
    None
}

