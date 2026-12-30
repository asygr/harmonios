//! Virtual IOKit service node builders (camera, network, backlight,
//! audio, Bluetooth, SMC, haptics, live battery overlay, HomeView).

use super::*;

pub(super) fn add_camera_services(reg: &mut SimRegistry) {
    let has_provider = reg
        .ios_root
        .as_ref()
        .is_some_and(|r| r.join("System/Library/MediaCapture/ISP.mediacapture").is_file());
    if !has_provider {
        return;
    }
    let Some(parent) = reg.nodes.iter().position(|n| n.cls == "AppleARMPE") else {
        return;
    };
    let mut next_id = max_entry_id(reg) + 1;
    if !reg.nodes.iter().any(|n| n.cls == "AppleM2ScalerCSCDriver") {
        let id = next_id;
        next_id += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "HarmoniosPreviewScaler".to_string(),
            cls: "AppleM2ScalerCSCDriver".to_string(),
            chain: vec![
                "AppleM2ScalerCSCDriver".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![(
                "IOSurfaceAcceleratorCapabilitiesDict",
                OsValue::dict(vec![
                    ("IOSurfaceAcceleratorFilterHorizontalTapsCount", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorFilterVerticalTapsCount", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorFilterHorizontalPhasesCount", OsValue::num64(256)),
                    ("IOSurfaceAcceleratorFilterVerticalPhasesCount", OsValue::num64(256)),
                    ("IOSurfaceAcceleratorFilterCoefficientsPrePointBits", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorFilterCoefficientsPostPointBits", OsValue::num64(8)),
                    ("IOSurfaceAcceleratorCapabilitiesSymmetricScaling", OsValue::Bool(false)),
                    ("IOSurfaceAcceleratorCapabilitiesMaxHUpscale", OsValue::num64(4)),
                    ("IOSurfaceAcceleratorCapabilitiesMaxVUpscale", OsValue::num64(4)),
                    ("IOSurfaceAcceleratorCapabilitiesMaxHDownscale", OsValue::num64(4)),
                    ("IOSurfaceAcceleratorCapabilitiesMaxVDownscale", OsValue::num64(4)),
                    ("IOSurfaceAcceleratorCapabilitiesMinSourceWidth", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorCapabilitiesMinSourceHeight", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorCapabilitiesMinDestWidth", OsValue::num64(2)),
                    ("IOSurfaceAcceleratorCapabilitiesMinDestHeight", OsValue::num64(2)),
                ]),
            )]),
            parent: Some(parent),
            children: Vec::new(),
        });
        reg.nodes[parent].children.push(idx);
    }
    if !reg.nodes.iter().any(|n| n.cls == "AppleCamera") {
        let id = next_id;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "HarmoniosCamera".to_string(),
            cls: "AppleCamera".to_string(),
            chain: vec![
                "AppleCamera".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![("FirmwareLoaded", OsValue::Bool(true))]),
            parent: Some(parent),
            children: Vec::new(),
        });
        reg.nodes[parent].children.push(idx);
    }
}

pub(super) fn add_virtual_services(reg: &mut SimRegistry) {
    let Some(platform) = reg.nodes.iter().position(|n| n.cls == "AppleARMPE") else {
        return;
    };
    let mut top = max_entry_id(reg);
    if !reg.nodes.iter().any(|n| n.cls == "IOHIDResource") {
        top += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "IOHIDResource".to_string(),
            cls: "IOHIDResource".to_string(),
            chain: vec![
                "IOHIDResource".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: top,
            planes: PLANE_IO_SERVICE,
            props: OsValue::Dict(Vec::new()),
            parent: Some(platform),
            children: Vec::new(),
        });
        reg.nodes[platform].children.push(idx);
    }
    if !reg
        .nodes
        .iter()
        .any(|n| node_conforms(n, "IOAcceleratorES"))
    {
        top += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "IOAccelerator".to_string(),
            cls: "IOAcceleratorES".to_string(),
            chain: vec![
                "IOAcceleratorES".to_string(),
                "IOGPU".to_string(),
                "IOGraphicsAccelerator2".to_string(),
                "IOAccelerator".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: top,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("IOAcceleratorES")),
                ("IOProviderClass", OsValue::str("IOResources")),
                ("IOMatchCategory", OsValue::str("IOAcceleratorES")),
            ]),
            parent: Some(platform),
            children: Vec::new(),
        });
        reg.nodes[platform].children.push(idx);
    }
    let tv = crate::darwin::sysctl::tv_guest();
    if tv == Some(TvGuest::AppleTv) {
        // A fallback phone registry may already contain a digitizer.
        for node in &mut reg.nodes {
            if node.cls == "IOHIDEventDriver" && node.name == "touchscreen" {
                node.planes = 0;
                node.cls = "IOService".into();
                node.chain.clear();
            }
        }
        if !has_hid_usage(reg, 1, 6) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top, platform, "keyboard", "Keyboard", 1, 6, false,
            ));
            reg.nodes[platform].children.push(idx);
        }
    } else if !has_hid_usage(reg, USAGE_PAGE_DIGITIZER, USAGE_TOUCH_SCREEN) {
        top += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(make_hid_event_service_node(
            top,
            platform,
            "touchscreen",
            "Touchscreen",
            USAGE_PAGE_DIGITIZER,
            USAGE_TOUCH_SCREEN,
            true,
        ));
        reg.nodes[platform].children.push(idx);
    }
    if !has_hid_usage(reg, USAGE_PAGE_CONSUMER, USAGE_CONSUMER_CONTROL) {
        top += 1;
        let idx = reg.nodes.len();
        reg.nodes.push(make_hid_event_service_node(
            top,
            platform,
            "buttons",
            "Buttons",
            USAGE_PAGE_CONSUMER,
            USAGE_CONSUMER_CONTROL,
            false,
        ));
        reg.nodes[platform].children.push(idx);
    }
    if reg.duo_panels.is_some() {
        // Xcode's Duo simulator publishes one touchscreen HID service per display, each
        // tagged with that display's ID/UUID (cover = 1, inner = 3). Events sent to the
        // service of the inactive display are dropped, so tag + clone ours and let
        // `inject_hid_touch` route to the active display's digitizer.
        let tag = |node: &mut RegNode, id: u32, uuid: &str| {
            if let Some(d) = node.props.as_dict_mut() {
                dict_set(d, "DisplayID", OsValue::num32(id));
                dict_set(d, "displayUUID", OsValue::String(uuid.to_string()));
                dict_set(d, "DisplayUUID", OsValue::String(uuid.to_string()));
                dict_set(d, "DisplayIntegrated", OsValue::Bool(true));
            }
        };
        let touch_idx = reg.nodes.iter().position(|n| {
            node_conforms(n, "IOHIDEventService")
                && n.props.get("PrimaryUsagePage").and_then(|v| v.integer())
                    == Some(u64::from(USAGE_PAGE_DIGITIZER))
                && n.props.get("PrimaryUsage").and_then(|v| v.integer())
                    == Some(u64::from(USAGE_TOUCH_SCREEN))
                && n.props.get("DisplayID").is_none()
        });
        if let Some(ti) = touch_idx {
            top += 1;
            let mut inner = reg.nodes[ti].clone();
            inner.id = top;
            inner.name = "touchscreen".to_string();
            inner.children.clear();
            tag(&mut inner, 3, "00000000-0000-0000-0000-000000000002");
            reg.nodes[ti].name = "mainTouchscreen".to_string();
            tag(&mut reg.nodes[ti], 1, "00000000-0000-0000-0000-000000000001");
            let parent = inner.parent.unwrap_or(platform);
            let idx = reg.nodes.len();
            reg.nodes.push(inner);
            reg.nodes[parent].children.push(idx);
        }
    }
    if tv.is_some() || crate::darwin::sysctl::is_watchos() {
        // Strip phone-only motion HID services from pre-built watchOS registries
        const WATCH_DROP_HID_NAMES: &[&str] = &[
            "orientation",
            "accel",
            "gyro",
            "compass",
            "devicemotion",
        ];
        for node in &mut reg.nodes {
            if node.cls == "IOHIDEventDriver"
                && WATCH_DROP_HID_NAMES.contains(&node.name.as_str())
            {
                node.planes = 0;
                node.cls = "IOService".to_string();
                node.chain.clear();
            }
        }
    } else {
        let hinge = hid::hinge::USAGE;
        if reg.duo_panels.is_some() && !has_hid_usage(reg, hinge.page, hinge.usage) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top, platform, "hinge", "HingeAngle", hinge.page, hinge.usage, false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        let avp = hid::hinge::AVP_RELAY_USAGE;
        if reg.duo_panels.is_some() && !has_hid_usage(reg, avp.page, avp.usage) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top, platform, "avp", "CLAVPMonitor", avp.page, avp.usage, false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_SENSOR, USAGE_DEVICE_ORIENTATION) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top,
                platform,
                "orientation",
                "DeviceOrientation",
                USAGE_PAGE_SENSOR,
                USAGE_DEVICE_ORIENTATION,
                false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_APPLE_VENDOR, USAGE_ACCEL) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top,
                platform,
                "accel",
                "Accelerometer",
                USAGE_PAGE_APPLE_VENDOR,
                USAGE_ACCEL,
                false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_APPLE_VENDOR, USAGE_GYRO) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top,
                platform,
                "gyro",
                "Gyro",
                USAGE_PAGE_APPLE_VENDOR,
                USAGE_GYRO,
                false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_APPLE_VENDOR, 0x0A) {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(make_hid_event_service_node(
                top,
                platform,
                "compass",
                "Compass",
                USAGE_PAGE_APPLE_VENDOR,
                0x0A,
                false,
            ));
            reg.nodes[platform].children.push(idx);
        }
        if !has_hid_usage(reg, USAGE_PAGE_APPLE_VENDOR_MOTION, USAGE_DEVICE_MOTION) {
            top += 1;
            let idx = reg.nodes.len();
            let mut dm = make_hid_event_service_node(
                top,
                platform,
                "devicemotion",
                "Device Motion",
                USAGE_PAGE_APPLE_VENDOR_MOTION,
                USAGE_DEVICE_MOTION,
                false,
            );
            if let OsValue::Dict(ref mut entries) = dm.props {
                entries.push((
                    "IOCFPlugInTypes".to_string(),
                    OsValue::dict(vec![(
                        "0B842ADD-C395-4352-95F6-6585EB515623",
                        OsValue::str("IOHIDFamily.kext/PlugIns/IOHIDLib.plugin"),
                    )]),
                ));
            }
            reg.nodes.push(dm);
            reg.nodes[platform].children.push(idx);
        }
    }
}

pub(super) fn add_network_stack(reg: &mut SimRegistry) {
    let have_stack = reg.nodes.iter().any(|n| n.cls == "IONetworkStack");
    let have_iface = reg
        .nodes
        .iter()
        .any(|n| node_conforms(n, "IONetworkInterface"));
    let resources = reg.nodes.iter().position(|n| n.cls == "IOResources");
    let platform = reg.nodes.iter().position(|n| n.cls == "AppleARMPE");
    let mut top = max_entry_id(reg);

    if !have_stack {
        if let Some(res_idx) = resources {
            top += 1;
            let idx = reg.nodes.len();
            reg.nodes.push(RegNode {
                name: "IONetworkStack".to_string(),
                cls: "IONetworkStack".to_string(),
                chain: vec![
                    "IONetworkStack".to_string(),
                    "IOService".to_string(),
                    "IORegistryEntry".to_string(),
                    "OSObject".to_string(),
                ],
                id: top,
                planes: PLANE_IO_SERVICE,
                props: OsValue::dict(vec![
                    ("IOClass", OsValue::str("IONetworkStack")),
                    ("IOProviderClass", OsValue::str("IOResources")),
                    ("IOMatchCategory", OsValue::str("IONetworkStack")),
                    ("IOUserClientClass", OsValue::str("IONetworkStackUserClient")),
                ]),
                parent: Some(res_idx),
                children: Vec::new(),
            });
            reg.nodes[res_idx].children.push(idx);
        }
    }

    if !have_iface {
        if let Some(plat_idx) = platform {
            const EN0_MAC: [u8; 6] = [0x02, 0xd2, 0x7a, 0x00, 0x00, 0x01];
            if crate::darwin::wifi::control::is_enabled() {
                if entry_from_path(reg, "IODeviceTree:/wlan").is_none() {
                    if let Some(dt_root) = reg
                        .nodes
                        .iter()
                        .position(|n| (n.planes & PLANE_IO_DEVICE_TREE) != 0 && n.parent.is_none())
                    {
                        top += 1;
                        let dt_idx = reg.nodes.len();
                        reg.nodes.push(RegNode {
                            name: "wlan".to_string(),
                            cls: "IOPlatformDevice".to_string(),
                            chain: vec![
                                "IOPlatformDevice".to_string(),
                                "IOService".to_string(),
                                "IORegistryEntry".to_string(),
                                "OSObject".to_string(),
                            ],
                            id: top,
                            planes: PLANE_IO_DEVICE_TREE,
                            props: OsValue::dict(vec![
                                ("name", OsValue::data(b"wlan\0".to_vec())),
                                ("compatible", OsValue::data(b"wlan\0".to_vec())),
                                ("device_type", OsValue::data(b"network\0".to_vec())),
                                ("mac-address-wifi0", OsValue::data(EN0_MAC.to_vec())),
                            ]),
                            parent: Some(dt_root),
                            children: Vec::new(),
                        });
                        reg.nodes[dt_root].children.push(dt_idx);
                    }
                }
                top += 1;
                let bus_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "wlan".to_string(),
                    cls: "AppleARMIODevice".to_string(),
                    chain: vec![
                        "AppleARMIODevice".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("name", OsValue::str("wlan")),
                        ("IOClass", OsValue::str("AppleARMIODevice")),
                    ]),
                    parent: Some(plat_idx),
                    children: Vec::new(),
                });
                reg.nodes[plat_idx].children.push(bus_idx);

                top += 1;
                let ctl_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "HarmoniosWLANController".to_string(),
                    cls: "IO80211Controller".to_string(),
                    chain: vec![
                        "IO80211Controller".to_string(),
                        "IOEthernetController".to_string(),
                        "IONetworkController".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("IOClass", OsValue::str("IO80211Controller")),
                        ("IOProviderClass", OsValue::str("AppleARMIODevice")),
                        ("IOMACAddress", OsValue::data(EN0_MAC.to_vec())),
                        ("IOBuiltin", OsValue::Bool(true)),
                        ("WiFiHardwareHealthy", OsValue::Bool(true)),
                    ]),
                    parent: Some(bus_idx),
                    children: Vec::new(),
                });
                reg.nodes[bus_idx].children.push(ctl_idx);

                top += 1;
                let if_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "en0".to_string(),
                    cls: "IO80211Interface".to_string(),
                    chain: vec![
                        "IO80211Interface".to_string(),
                        "IOEthernetInterface".to_string(),
                        "IONetworkInterface".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("IOClass", OsValue::str("IO80211Interface")),
                        ("IOProviderClass", OsValue::str("IO80211Controller")),
                        ("IOInterfaceName", OsValue::str("en0")),
                        ("BSD Name", OsValue::str("en0")),
                        ("IOInterfaceNamePrefix", OsValue::str("en")),
                        ("IOInterfaceUnit", OsValue::num32(0)),
                        ("IOInterfaceType", OsValue::num32(6)),
                        ("IOBuiltin", OsValue::Bool(true)),
                        ("IOPrimaryInterface", OsValue::Bool(true)),
                        ("IO80211InterfaceRole", OsValue::str("Infrastructure")),
                        ("IOMACAddress", OsValue::data(EN0_MAC.to_vec())),
                        ("WiFiHardwareHealthy", OsValue::Bool(true)),
                    ]),
                    parent: Some(ctl_idx),
                    children: Vec::new(),
                });
                reg.nodes[ctl_idx].children.push(if_idx);
            } else {
                top += 1;
                let bus_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "harmonios-net".to_string(),
                    cls: "IOService".to_string(),
                    chain: vec![
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![("name", OsValue::str("ethernet"))]),
                    parent: Some(plat_idx),
                    children: Vec::new(),
                });
                reg.nodes[plat_idx].children.push(bus_idx);

                top += 1;
                let ctl_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "IOEthernetController".to_string(),
                    cls: "IOEthernetController".to_string(),
                    chain: vec![
                        "IOEthernetController".to_string(),
                        "IONetworkController".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("IOClass", OsValue::str("IOEthernetController")),
                        ("IOProviderClass", OsValue::str("IOService")),
                        ("IOMACAddress", OsValue::data(EN0_MAC.to_vec())),
                        ("IOBuiltin", OsValue::Bool(true)),
                    ]),
                    parent: Some(bus_idx),
                    children: Vec::new(),
                });
                reg.nodes[bus_idx].children.push(ctl_idx);

                top += 1;
                let if_idx = reg.nodes.len();
                reg.nodes.push(RegNode {
                    name: "en0".to_string(),
                    cls: "IOEthernetInterface".to_string(),
                    chain: vec![
                        "IOEthernetInterface".to_string(),
                        "IONetworkInterface".to_string(),
                        "IOService".to_string(),
                        "IORegistryEntry".to_string(),
                        "OSObject".to_string(),
                    ],
                    id: top,
                    planes: PLANE_IO_SERVICE,
                    props: OsValue::dict(vec![
                        ("IOClass", OsValue::str("IOEthernetInterface")),
                        ("IOProviderClass", OsValue::str("IOEthernetController")),
                        ("BSD Name", OsValue::str("en0")),
                        ("IOInterfaceNamePrefix", OsValue::str("en")),
                        ("IOInterfaceUnit", OsValue::num32(0)),
                        ("IOInterfaceType", OsValue::num32(6)),
                        ("IOBuiltin", OsValue::Bool(true)),
                        ("IOPrimaryInterface", OsValue::Bool(true)),
                        ("IOMACAddress", OsValue::data(EN0_MAC.to_vec())),
                    ]),
                    parent: Some(ctl_idx),
                    children: Vec::new(),
                });
                reg.nodes[ctl_idx].children.push(if_idx);
            }
        }
    }
}

pub(super) fn add_backlight_service(reg: &mut SimRegistry) {
    // watchOS uses OLED + BacklightServices directly
    // rather than an LCD `AppleARMBacklight` service node.
    if crate::darwin::sysctl::is_watchos() {
        return;
    }
    if reg.nodes.iter().any(|n| n.cls == "AppleARMBacklight") {
        return;
    }
    let backlight_idx = reg.nodes.iter().position(|n| n.name == "backlight");
    let Some(parent_idx) = backlight_idx.or_else(|| reg.nodes.iter().position(|n| n.cls == "AppleARMPE")) else {
        return;
    };
    let fixed_prop = |name: &str| -> Option<u64> {
        let idx = backlight_idx?;
        match reg.nodes[idx].props.get(name)? {
            OsValue::Data(d) if d.len() == 4 => {
                Some(u64::from(u32::from_le_bytes(d[..4].try_into().ok()?)))
            }
            _ => None,
        }
    };
    let most = fixed_prop("LmaxProduct").unwrap_or(800u64 << 16);
    let mid = fixed_prop("LmidProduct").unwrap_or(400u64 << 16);
    let least = fixed_prop("LminProduct").unwrap_or(2u64 << 16);
    let max_cur = fixed_prop("calibratedMaxCurrent").unwrap_or(25u64 << 16);
    let mid_cur = fixed_prop("calibratedMidCurrent").unwrap_or(12u64 << 16);
    let milli = |f: u64| -> u64 { f.saturating_mul(1000) >> 16 };
    let level = |min: u64, max: u64, val: u64| -> OsValue {
        OsValue::dict(vec![
            ("min", OsValue::num64(min)),
            ("max", OsValue::num64(max)),
            ("value", OsValue::num64(val)),
        ])
    };
    let id = max_entry_id(reg) + 1;
    let idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "AppleARMBacklight".to_string(),
        cls: "AppleARMBacklight".to_string(),
        chain: vec![
            "AppleARMBacklight".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("AppleARMBacklight")),
            ("IOProviderClass", OsValue::str("AppleARMIODevice")),
            ("backlight-control", OsValue::Bool(true)),
            (
                "IODisplayParameters",
                OsValue::dict(vec![
                    ("brightness", level(0, 0x10000, 0x8000)),
                    (
                        "BrightnessMilliNits",
                        level(milli(least), milli(most), milli(mid)),
                    ),
                    (
                        "BrightnessMicroAmps",
                        level(0, milli(max_cur), milli(mid_cur)),
                    ),
                ]),
            ),
            (
                "backlight-calibration-parameters",
                OsValue::dict(vec![
                    ("lMaxProduct", OsValue::num64(most)),
                    ("lMidProduct", OsValue::num64(mid)),
                    ("lMinProduct", OsValue::num64(least)),
                    ("lMaxPanel", OsValue::num64(most)),
                    ("lMidPanel", OsValue::num64(mid)),
                    ("lMinPanel", OsValue::num64(least)),
                    ("milliAmps2NitsScaleFactor", OsValue::num64(1 << 16)),
                    (
                        "NitsToUserBrightnessTable",
                        OsValue::Array(vec![
                            OsValue::num64(least),
                            OsValue::num64(mid),
                            OsValue::num64(most),
                        ]),
                    ),
                ]),
            ),
            (
                "backlight-marketing-table",
                OsValue::data(
                    [least as u32, mid as u32, most as u32]
                        .into_iter()
                        .flat_map(u32::to_le_bytes)
                        .collect::<Vec<u8>>(),
                ),
            ),
        ]),
        parent: Some(parent_idx),
        children: Vec::new(),
    });
    reg.nodes[parent_idx].children.push(idx);
    sync_backlight_properties(reg, display_brightness());
}

pub(super) fn sync_backlight_properties(reg: &mut SimRegistry, norm: f32) {
    let clamped = norm.clamp(0.0, 1.0);
    let fixed = (clamped * 65536.0).round() as u64;
    let milli_nits = (2_000.0 + clamped * 798_000.0).round() as u64;
    let micro_amps = (clamped * 25_000.0).round() as u64;
    let level = |min: u64, max: u64, val: u64| -> OsValue {
        OsValue::dict(vec![
            ("min", OsValue::num64(min)),
            ("max", OsValue::num64(max)),
            ("value", OsValue::num64(val)),
        ])
    };
    for node in &mut reg.nodes {
        if node.cls == "AppleARMBacklight" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(
                    props,
                    "IODisplayParameters",
                    OsValue::dict(vec![
                        ("brightness", level(0, 0x10000, fixed)),
                        ("BrightnessMilliNits", level(2_000, 800_000, milli_nits)),
                        ("BrightnessMicroAmps", level(0, 25_000, micro_amps)),
                    ]),
                );
                dict_set(props, "DisplayBrightness", OsValue::num64(fixed));
            }
        } else if node.cls == "IOMobileFramebufferShim" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(props, "DisplayBrightness", OsValue::num64(fixed));
            }
        }
    }
}

pub(super) fn add_audio_services(reg: &mut SimRegistry) {
    let Some(parent_idx) = reg.nodes.iter().position(|n| n.cls == "AppleARMPE") else {
        return;
    };
    if !reg.nodes.iter().any(|n| n.cls == "IOAudioEngine") {
        let id = max_entry_id(reg) + 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "speaker".to_string(),
            cls: "IOAudioEngine".to_string(),
            chain: vec![
                "IOAudioEngine".to_string(),
                "IOAudio2Device".to_string(),
                "AppleHDA".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("IOAudioEngine")),
                ("IOProviderClass", OsValue::str("AppleARMIODevice")),
                ("IOAudioEngineDescription", OsValue::str("Harmonios Speaker")),
                ("IOAudio2DeviceUID", OsValue::str("Speaker")),
                ("IOAudioEngineState", OsValue::num32(1)),
                ("IOAudioEngineSampleRate", OsValue::num32(48_000)),
                ("IOAudioEngineNumSampleFramesPerBuffer", OsValue::num32(480)),
                ("IOAudioEngineOutputChannelLayout", OsValue::num32(2)),
                ("IOAudioDeviceTransportType", OsValue::num32(0x626c_746e)), // 'bltn'
            ]),
            parent: Some(parent_idx),
            children: Vec::new(),
        });
        reg.nodes[parent_idx].children.push(idx);
    }

    if !reg.nodes.iter().any(|n| n.cls == "IOAudioEngineInput") {
        let id = max_entry_id(reg) + 1;
        let idx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "microphone".to_string(),
            cls: "IOAudioEngineInput".to_string(),
            chain: vec![
                "IOAudioEngineInput".to_string(),
                "IOAudioEngine".to_string(),
                "IOAudio2Device".to_string(),
                "AppleHDA".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("IOAudioEngineInput")),
                ("IOProviderClass", OsValue::str("AppleARMIODevice")),
                ("IOAudioEngineDescription", OsValue::str("Harmonios Microphone")),
                ("IOAudio2DeviceUID", OsValue::str("BuiltInMicrophone")),
                ("IOAudioEngineState", OsValue::num32(1)),
                ("IOAudioEngineSampleRate", OsValue::num32(48_000)),
                ("IOAudioEngineNumSampleFramesPerBuffer", OsValue::num32(480)),
                ("IOAudioEngineInputChannelLayout", OsValue::num32(1)),
                ("IOAudioDeviceTransportType", OsValue::num32(0x626c_746e)), // 'bltn'
            ]),
            parent: Some(parent_idx),
            children: Vec::new(),
        });
        reg.nodes[parent_idx].children.push(idx);
    }
}

pub(super) fn parse_bt_firmware_filename(name: &str) -> Option<(u32, String, String, String)> {
    let stem = name.strip_suffix(".bin")?;
    let rest = stem.strip_prefix("BCM")?;
    if rest.len() < 6 || !rest[..4].bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let chip = u32::from_str_radix(&rest[..4], 16).ok()?;
    let after_chip = &rest[4..];
    let step_end = after_chip.find('_')?;
    let step = &after_chip[..step_end];
    if step.is_empty() {
        return None;
    }
    let parts: Vec<&str> = stem.split('_').collect();
    let pcie_idx = parts.iter().position(|&p| p.eq_ignore_ascii_case("PCIE"))?;
    let project = *parts.get(pcie_idx + 1)?;
    if project.is_empty() {
        return None;
    }
    let vendor = parts
        .iter()
        .skip(pcie_idx + 2)
        .find(|p| matches!(p.to_ascii_uppercase().as_str(), "USI" | "MUR" | "AMK" | "WCN"))
        .copied()
        .unwrap_or("USI");
    Some((chip, step.to_string(), project.to_string(), vendor.to_string()))
}

pub(super) fn detect_bt_hw_identifiers(ios_root: Option<&Path>) -> (u32, String, String, String) {
    if let Some(root) = ios_root {
        let fw_dir = root.join("usr/share/firmware/bluetooth");
        if let Ok(entries) = std::fs::read_dir(&fw_dir) {
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            names.sort();
            for name in names {
                if let Some(parsed) = parse_bt_firmware_filename(&name) {
                    return parsed;
                }
            }
        }
    }
    (0x4387, "C2".to_string(), "Oakley".to_string(), "USI".to_string())
}

pub(super) fn ensure_credential_manager(reg: &mut SimRegistry) {
    if reg.nodes.iter().any(|n| n.cls == "AppleCredentialManager") {
        return;
    }
    let parent_idx = reg
        .nodes
        .iter()
        .position(|n| n.name == "IOService" || n.parent.is_none())
        .unwrap_or(0);
    let acm_id = max_entry_id(reg) + 1;
    let acm_idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "AppleCredentialManager".to_string(),
        cls: "AppleCredentialManager".to_string(),
        chain: vec![
            "AppleCredentialManager".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id: acm_id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![("IOClass", OsValue::str("AppleCredentialManager"))]),
        parent: Some(parent_idx),
        children: Vec::new(),
    });
    reg.nodes[parent_idx].children.push(acm_idx);
}

pub(super) fn add_bluetooth_service(reg: &mut SimRegistry) {
    // Ensure IODeviceTree:/chosen (and any existing bluetooth nodes) carry a non-zero
    // mac-address-bluetooth0 so bluetoothd does not abort with "Not a valid MAC address (all 00s)".
    for node in &mut reg.nodes {
        if node.name == "chosen" || node.name.contains("bluetooth") || node.name == "bt" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(
                    props,
                    "mac-address-bluetooth0",
                    OsValue::Data(BT_LOCAL_MAC_ADDR.to_vec()),
                );
                if node.name.contains("bluetooth") || node.name == "bt" {
                    dict_set(
                        props,
                        "local-mac-address",
                        OsValue::Data(BT_LOCAL_MAC_ADDR.to_vec()),
                    );
                    dict_set(
                        props,
                        "transport-encoding",
                        OsValue::Data(7u32.to_le_bytes().to_vec()),
                    );
                }
            }
        }
    }

    // Publish the three services bluetoothd matches for VIRT transport.
    let root_idx = reg.nodes.iter().position(|n| n.parent.is_none()).unwrap_or(0);
    if !reg.nodes.iter().any(|n| n.cls == "AppleOLYHAL") {
        let (chip, step, project, vendor) = detect_bt_hw_identifiers(reg.ios_root.as_deref());
        let oid = max_entry_id(reg) + 1;
        let oidx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "AppleOLYHAL".to_string(),
            cls: "AppleOLYHAL".to_string(),
            chain: vec![
                "AppleOLYHAL".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: oid,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("AppleOLYHAL")),
                (
                    "HWIdentifiers",
                    OsValue::dict(vec![
                        ("C", OsValue::num32(chip)),
                        ("s", OsValue::str(&step)),
                        ("P", OsValue::str(&project)),
                        ("V", OsValue::str(&vendor)),
                    ]),
                ),
            ]),
            parent: Some(root_idx),
            children: Vec::new(),
        });
        reg.nodes[root_idx].children.push(oidx);
    }
    if !reg.nodes.iter().any(|n| n.cls == "AppleBluetoothModule") {
        let mid = max_entry_id(reg) + 1;
        let midx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "AppleBluetoothModule".to_string(),
            cls: "AppleBluetoothModule".to_string(),
            chain: vec![
                "AppleBluetoothModule".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: mid,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("AppleBluetoothModule")),
            ]),
            parent: Some(root_idx),
            children: Vec::new(),
        });
        reg.nodes[root_idx].children.push(midx);
    }
    if !reg.nodes.iter().any(|n| n.cls == "AppleConvergedIPCOLYBTControl") {
        let cid = max_entry_id(reg) + 1;
        let cidx = reg.nodes.len();
        reg.nodes.push(RegNode {
            name: "AppleConvergedIPCOLYBTControl".to_string(),
            cls: "AppleConvergedIPCOLYBTControl".to_string(),
            chain: vec![
                "AppleConvergedIPCOLYBTControl".to_string(),
                "AppleConvergedIPCControl".to_string(),
                "IOService".to_string(),
                "IORegistryEntry".to_string(),
                "OSObject".to_string(),
            ],
            id: cid,
            planes: PLANE_IO_SERVICE,
            props: OsValue::dict(vec![
                ("IOClass", OsValue::str("AppleConvergedIPCOLYBTControl")),
                ("IOProviderClass", OsValue::str("AppleOLYHAL")),
            ]),
            parent: Some(root_idx),
            children: Vec::new(),
        });
        reg.nodes[root_idx].children.push(cidx);
    }

    if reg.nodes.iter().any(|n| n.cls == "IOBluetoothHCIController") {
        return;
    }
    let parent_idx = reg
        .nodes
        .iter()
        .position(|n| n.name == "bluetooth" || n.name == "bt")
        .or_else(|| reg.nodes.iter().position(|n| n.cls == "AppleARMPE"));
    let Some(parent_idx) = parent_idx else {
        return;
    };
    let powered = bluetooth_powered_on();
    let id = max_entry_id(reg) + 1;
    let idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "IOBluetoothHCIController".to_string(),
        cls: "IOBluetoothHCIController".to_string(),
        chain: vec![
            "IOBluetoothHCIController".to_string(),
            "AppleBluetoothModule".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("IOBluetoothHCIController")),
            ("IOProviderClass", OsValue::str("AppleARMIODevice")),
            ("Transport", OsValue::str("UART")),
            ("BluetoothTransportType", OsValue::num32(4)),
            ("BluetoothPowerState", OsValue::num32(u32::from(powered))),
            ("HCIControllerPowerState", OsValue::num32(u32::from(powered))),
            ("BluetoothAddress", OsValue::Data(BT_LOCAL_MAC_ADDR.to_vec())),
            ("local-mac-address", OsValue::Data(BT_LOCAL_MAC_ADDR.to_vec())),
        ]),
        parent: Some(parent_idx),
        children: Vec::new(),
    });
    reg.nodes[parent_idx].children.push(idx);
}

pub(super) fn sync_bluetooth_properties(reg: &mut SimRegistry, powered_on: bool) {
    for node in &mut reg.nodes {
        if node.cls == "IOBluetoothHCIController" || node.cls == "AppleBluetoothModule" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(props, "BluetoothPowerState", OsValue::num32(u32::from(powered_on)));
                dict_set(
                    props,
                    "HCIControllerPowerState",
                    OsValue::num32(u32::from(powered_on)),
                );
            }
        }
    }
}

pub(super) fn extract_brightness_from_os_value(val: &OsValue) -> Option<f32> {
    let norm_from_u64 = |raw: u64, key: &str| -> f32 {
        if key.eq_ignore_ascii_case("BrightnessMilliNits") {
            ((raw as f32 - 2_000.0) / 798_000.0).clamp(0.0, 1.0)
        } else if raw <= 100 && key.to_ascii_lowercase().contains("percent") {
            (raw as f32 / 100.0).clamp(0.0, 1.0)
        } else if raw <= 0x10000 {
            (raw as f32 / 65536.0).clamp(0.0, 1.0)
        } else {
            // Possibly IEEE-754 f32 bit pattern passed as u32/u64.
            let as_f32 = f32::from_bits(raw as u32);
            if as_f32.is_finite() && (0.0..=1.0).contains(&as_f32) {
                as_f32
            } else {
                1.0
            }
        }
    };
    let read_entry = |key: &str, v: &OsValue| -> Option<f32> {
        match v {
            OsValue::Number { raw, .. } => Some(norm_from_u64(*raw, key)),
            OsValue::Data(bytes) if bytes.len() == 4 => {
                let f = f32::from_le_bytes(bytes[..4].try_into().ok()?);
                if f.is_finite() && (0.0..=1.0).contains(&f) {
                    Some(f)
                } else {
                    let u = u32::from_le_bytes(bytes[..4].try_into().ok()?);
                    Some(norm_from_u64(u64::from(u), key))
                }
            }
            OsValue::Dict(_) => {
                if let Some(inner) = v.get("value") {
                    match inner {
                        OsValue::Number { raw, .. } => Some(norm_from_u64(*raw, key)),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    for key in [
        "brightness",
        "DisplayBrightness",
        "DisplayBrightnessFactor",
        "backlight-brightness",
        "BrightnessMilliNits",
    ] {
        if let Some(v) = val.get(key) {
            if let Some(norm) = read_entry(key, v) {
                return Some(norm);
            }
        }
    }
    if let Some(params) = val.get("IODisplayParameters") {
        for key in ["brightness", "BrightnessMilliNits"] {
            if let Some(v) = params.get(key) {
                if let Some(norm) = read_entry(key, v) {
                    return Some(norm);
                }
            }
        }
    }
    None
}

pub(super) fn add_smc(reg: &mut SimRegistry) {
    if reg.nodes.iter().any(|n| node_conforms(n, "AppleSMC")) {
        return;
    }
    let Some(parent) = reg.nodes.iter().position(|n| n.cls == "IOResources") else {
        return;
    };
    let id = max_entry_id(reg) + 1;
    let idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "AppleSMCKeysEndpoint".to_string(),
        cls: "AppleSMCKeysEndpoint".to_string(),
        chain: vec![
            "AppleSMCKeysEndpoint".to_string(),
            "AppleSMC".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![
            ("IOClass", OsValue::str("AppleSMCKeysEndpoint")),
            ("IOProviderClass", OsValue::str("IOResources")),
            ("IOUserClientClass", OsValue::str("AppleSMCClient")),
        ]),
        parent: Some(parent),
        children: Vec::new(),
    });
    reg.nodes[parent].children.push(idx);
}

pub(super) fn add_haptics(reg: &mut SimRegistry) {
    if reg.nodes.iter().any(|n| n.cls == "AHSFirmwareReadyNotifier") {
        return;
    }
    let Some(parent) = reg
        .nodes
        .iter()
        .position(|n| n.name == "haptics-support-interface")
    else {
        return;
    };
    let id = max_entry_id(reg) + 1;
    let idx = reg.nodes.len();
    reg.nodes.push(RegNode {
        name: "AHSFirmwareReadyNotifier".to_string(),
        cls: "AHSFirmwareReadyNotifier".to_string(),
        chain: vec![
            "AHSFirmwareReadyNotifier".to_string(),
            "IOService".to_string(),
            "IORegistryEntry".to_string(),
            "OSObject".to_string(),
        ],
        id,
        planes: PLANE_IO_SERVICE,
        props: OsValue::dict(vec![(
            "IOClass",
            OsValue::str("AHSFirmwareReadyNotifier"),
        )]),
        parent: Some(parent),
        children: Vec::new(),
    });
    reg.nodes[parent].children.push(idx);
}

pub(super) fn overlay_live_battery(props: &OsValue) -> OsValue {
    let mut snap = props.clone();
    let pct = BATTERY_PERCENT.load(Ordering::Acquire).clamp(1, 100) as u64;
    let charging = BATTERY_CHARGING.load(Ordering::Acquire);
    let external = BATTERY_EXTERNAL.load(Ordering::Acquire) || charging;
    let full: u64 = 4325;
    let left: u64 = full * pct / 100;

    if let Some(d) = snap.as_dict_mut() {
        dict_set(d, "BatteryInstalled", OsValue::Bool(true));
        dict_set(d, "ExternalConnected", OsValue::Bool(external));
        dict_set(d, "AppleRawExternalConnected", OsValue::Bool(external));
        dict_set(d, "ExternalChargeCapable", OsValue::Bool(external));
        dict_set(d, "IsCharging", OsValue::Bool(charging));
        dict_set(d, "FullyCharged", OsValue::Bool(pct >= 100 && external));
        dict_set(d, "AtCriticalLevel", OsValue::Bool(pct <= 1));
        dict_set(d, "CurrentCapacity", OsValue::num64(pct));
        dict_set(d, "AppleRawCurrentCapacity", OsValue::num64(left));
        for (k, v) in d.iter_mut() {
            if k == "BatteryData" {
                if let Some(bd) = v.as_dict_mut() {
                    dict_set(bd, "AppleRawCurrentCapacity", OsValue::num64(left));
                    dict_set(bd, "StateOfCharge", OsValue::num64(pct));
                }
            }
        }
    }
    snap
}

// In the extended TV SwapEnd payload the layer IDs and event ports
// move together. The 64-bit event values stay in the fixed prefix.
pub(super) fn tv_swap_delta(tv: Option<TvGuest>, len: usize) -> usize {
    if tv.is_some() && len >= 0xec { 0x40 } else { 0 }
}

pub(super) fn homeview_label(bytes: &[u8]) -> Option<&str> {
    if bytes.len() != 36 || !bytes.iter().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) { *b == b'-' } else { b.is_ascii_hexdigit() }
    }) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

pub(super) const USER_VOLUME_LABEL: &str = "private/var/db/.harmonios-user-volume";

pub(super) fn set_homeview_label(reg: &mut SimRegistry, label: &str) {
    for node in &mut reg.nodes {
        if node.cls == "AppleAPFSVolume" && node.name == "Guest" {
            if let Some(props) = node.props.as_dict_mut() {
                dict_set(props, "FullName", OsValue::str(label));
            }
        }
    }
}

// HomeView has one directory-backed user. Serialize creation with the registry
// lock and retain the name under this VM's writable Data directory.
pub(super) fn create_homeview_volume(reg: &mut SimRegistry, request: &[u8]) -> Result<u32, i32> {
    if request.len() != 504 || !request.starts_with(b"apfsuuid") || request[92] != 0 {
        return Err(K_IO_RETURN_BAD_ARGUMENT);
    }
    let label = homeview_label(&request[56..92]).ok_or(K_IO_RETURN_BAD_ARGUMENT)?;
    let path = reg.ios_root.as_ref().ok_or(K_IO_RETURN_NOT_FOUND)?.join(USER_VOLUME_LABEL);
    match std::fs::read(&path) {
        Ok(old) if old == label.as_bytes() => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path.parent().unwrap()).map_err(|_| K_IO_RETURN_NO_SPACE)?;
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, label).and_then(|_| std::fs::rename(tmp, path))
                .map_err(|_| K_IO_RETURN_NO_SPACE)?;
        }
        _ => return Err(K_IO_RETURN_NO_SPACE),
    }
    set_homeview_label(reg, label);
    Ok(7)
}

