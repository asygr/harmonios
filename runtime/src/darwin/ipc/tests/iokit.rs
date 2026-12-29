use super::*;

#[test]
fn host_io_main_query_returns_a_process_owned_send_right() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x303));
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (offset, value) in [(0, 0x1513u32), (4, 24), (8, 0x303), (12, local), (20, 205)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (24 << 32) | 0x1513,
            ((local as u64) << 32) | 0x303,
            205 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 40));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 305));
    assert_eq!((word(&memory, 24), word(&memory, 32)), (1, 0));
    let service = word(&memory, 28);
    assert!(process.ports.has_receive(service));
    assert!(process.ports.has_send(service));
    assert_eq!(word(&memory, 36), 17 << 16);
    // The guest's MOVE_SEND user reference can be released without
    // destroying the service-owned dispatch reference.
    assert_eq!(process.ports.modify_send_refs(service, -1), 0);
    assert!(process.ports.has_send(service));
}

#[test]
fn iokit_server_version_uses_the_local_main_port() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let io_main = process.ports.construct(0x10).unwrap();
    process
        .io_main_port
        .store(io_main, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 24),
        (8, io_main),
        (12, local),
        (20, 2877),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (24 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(io_main),
            2877 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x1200, 44));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2977));
    assert_eq!(&memory[24..32], &NDR);
    assert_eq!(word(&memory, 32), 0);
    assert_eq!(
        u64::from_le_bytes(memory[36..44].try_into().unwrap()),
        20_210_810
    );
}

#[test]
fn iokit_short_optional_property_returns_not_found() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let registry = io_registry_service(&process).unwrap();
    let local = process.ports.construct(0x1000).unwrap();
    // UIKit's ui-pip query on its background transition, with the
    // request port names and caller buffer remapped to the test process.
    let request = hex("131500005000000003220000030a000000000000490b00000000000001000000000000000100000000000000000000000700000075692d706970000000000000e8bd6e805b0000000008000000000000");
    memory[..request.len()].copy_from_slice(&request);
    memory[8..12].copy_from_slice(&registry.to_le_bytes());
    memory[12..16].copy_from_slice(&local.to_le_bytes());
    memory[64..72].copy_from_slice(&96u64.to_le_bytes());
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (80 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(registry),
            2889 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x1200, 36));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2989));
    assert_eq!(&memory[24..32], &crate::mig::message::NDR);
    assert_eq!(word(&memory, 32), 0xe000_02f0);
    assert_eq!(&memory[96..], &[0; 32]);
}

#[test]
fn iokit_apt_device_property_returns_a_serialized_number() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let display = process.ports.construct(0x10).unwrap();
    process
        .io_display_service_port
        .store(display, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 84),
        (8, display),
        (12, local),
        (20, 2889),
        (48, 10),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&NDR);
    memory[52..62].copy_from_slice(b"APTDevice\0");
    memory[68..76].copy_from_slice(&96u64.to_le_bytes());
    memory[76..84].copy_from_slice(&16u64.to_le_bytes());
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (84 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(display),
            2889 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 64));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2989));
    assert_eq!((word(&memory, 24), word(&memory, 40)), (1, 0));
    assert_eq!(word(&memory, 36), 1 << 24);
    assert_eq!(u64::from_le_bytes(memory[52..60].try_into().unwrap()), 16);
    assert_eq!(&memory[96..100], &[0xd3, 0, 0, 0]);
    assert_eq!(
        u32::from_le_bytes(memory[100..104].try_into().unwrap()),
        0x8400_0040
    );
    assert_eq!(u64::from_le_bytes(memory[104..112].try_into().unwrap()), 1);
    #[cfg(target_os = "macos")]
    assert_native_iokit_property(&memory[96..112], true);
}

#[test]
fn iokit_supports_apt_returns_serialized_true() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let registry = process.ports.construct(0x10).unwrap();
    process
        .io_registry_port
        .store(registry, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 88),
        (8, registry),
        (12, local),
        (20, 2889),
        (48, 13),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&NDR);
    memory[52..65].copy_from_slice(b"supports-apt\0");
    memory[72..80].copy_from_slice(&96u64.to_le_bytes());
    memory[80..88].copy_from_slice(&8u64.to_le_bytes());
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (88 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(registry),
            2889 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 64));
    assert_eq!(&memory[96..104], &[0xd3, 0, 0, 0, 1, 0, 0, 0x8b]);
    #[cfg(target_os = "macos")]
    assert_native_iokit_property(&memory[96..104], false);
}

#[test]
fn iokit_registry_path_returns_a_local_entry_port() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let io_main = process.ports.construct(0x10).unwrap();
    process
        .io_main_port
        .store(io_main, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 68),
        (8, io_main),
        (12, local),
        (20, 2809),
        (36, 27),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&NDR);
    memory[40..67].copy_from_slice(b"IODeviceTree:/arm-io/disp0\0");
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (68 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(io_main),
            2809 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 40));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2909));
    assert_eq!((word(&memory, 24), word(&memory, 32)), (1, 0));
    let service = word(&memory, 28);
    assert!(process.ports.has_receive(service));
    assert!(process.ports.has_send(service));
    assert_eq!(word(&memory, 36), 17 << 16);
}

#[test]
fn iokit_absent_registry_paths_return_null_without_creating_hardware() {
    for malformed in [false, true] {
        let mut process = Process::new(1, 0, 2);
        let mut memory = [0u8; 128];
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        let io_main = process.ports.construct(0x10).unwrap();
        process
            .io_main_port
            .store(io_main, std::sync::atomic::Ordering::Release);
        let local = process.ports.construct(0x1000).unwrap();
        for (offset, value) in [
            (0, 0x1513u32),
            (4, 64),
            (8, io_main),
            (12, local),
            (20, 2809),
            (36, 22),
        ] {
            memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        memory[24..32].copy_from_slice(&NDR);
        memory[40..62].copy_from_slice(b"IODeviceTree:/buttons\0");
        if malformed {
            memory[61] = b'x';
        }
        let original = memory;
        let frame = TrapFrame {
            number: -47,
            arguments: [
                0,
                0x2_0000_0003,
                (64 << 32) | 0x1513,
                ((local as u64) << 32) | u64::from(io_main),
                2809 << 32,
                (local as u64) << 32,
                48,
                0,
            ],
            ..Default::default()
        };
        if malformed {
            assert_eq!(message2(&process, &frame), None);
            assert_eq!(memory, original);
        } else {
            assert_eq!(message2(&process, &frame), Some(0));
            assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 40));
            assert_eq!((word(&memory, 24), word(&memory, 28)), (1, 0));
            assert_eq!(word(&memory, 36), 17 << 16);
        }
        assert_eq!(
            process
                .io_registry_port
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }
}

#[test]
fn iokit_product_path_acquires_receive_only_master_and_returns_local_service() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let io_main = process.ports.construct(0x10).unwrap();
    assert_eq!(process.ports.deallocate(io_main), 0);
    assert!(process.ports.has_receive(io_main));
    assert!(!process.ports.has_send(io_main));
    process
        .io_main_port
        .store(io_main, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    let captured = hex("1315000040000000032200000308000000000000f90a000000000000010000000000000016000000494f446576696365547265653a2f70726f64756374000000");
    assert_eq!(captured.len(), 64);
    memory[..64].copy_from_slice(&captured);
    for (offset, value) in [(8, io_main), (12, local)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (64 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(io_main),
            2809 << 32,
            (local as u64) << 32,
            48,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 40));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2909));
    assert_eq!((word(&memory, 24), word(&memory, 32)), (1, 0));
    let service = word(&memory, 28);
    assert_ne!(service, 0);
    assert_ne!(service, io_main);
    assert!(process.ports.has_receive(service));
    assert!(process.ports.has_send(service));
    assert_eq!(word(&memory, 36), 17 << 16);
    assert!(process.ports.has_send(io_main));
    assert_eq!(
        process
            .io_registry_port
            .load(std::sync::atomic::Ordering::Acquire),
        service
    );
    assert_eq!(
        process
            .io_display_service_port
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );

    // Releasing the descriptor's user reference must leave the
    // service-owned dispatch reference usable by the property RPC.
    assert_eq!(process.ports.modify_send_refs(service, -1), 0);
    assert!(process.ports.has_send(service));

    memory.fill(0);
    let captured = hex("1315000060000000032300000308000000000000490b000000000000010000000000000001000000000000000000000016000000617274776f726b2d646973706c61792d67616d757400000000000000a8c067135f0000000008000000000000");
    assert_eq!(captured.len(), 96);
    memory[..96].copy_from_slice(&captured);
    for (offset, value) in [(8, service), (12, local)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    // Redirect only the captured guest pointer into this test's memory.
    memory[80..88].copy_from_slice(&96u64.to_le_bytes());
    let property = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (96 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(service),
            2889 << 32,
            (local as u64) << 32,
            72,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &property), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 64));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2989));
    assert_eq!(word(&memory, 24), 1);
    assert_eq!(quad(&memory, 28), 0); // properties == NULL
    assert_eq!(word(&memory, 36), 1 << 24);
    assert_eq!(word(&memory, 40), 0);
    assert_eq!(&memory[44..52], &NDR);
    assert_eq!(u64::from_le_bytes(memory[52..60].try_into().unwrap()), 12);
    assert_eq!(word(&memory, 60), 0); // propertiesCnt == 0
    let serialized = &[0xd3, 0, 0, 0, 2, 0, 0, 0x89, b'P', b'3', 0, 0];
    assert_eq!(&memory[96..108], serialized);
    assert!(process.ports.has_send(service));
    #[cfg(target_os = "macos")]
    assert_native_iokit_string(&memory[96..108], "P3");
}

#[test]
fn iokit_display_match_returns_a_local_service_port() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let io_main = process.ports.construct(0x10).unwrap();
    process
        .io_main_port
        .store(io_main, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 80),
        (8, io_main),
        (12, local),
        (20, 2880),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[48..63].copy_from_slice(b"IOProviderClass");
    memory[68..77].copy_from_slice(b"AppleCLCD");
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (80 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(io_main),
            2880 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 40));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2980));
    assert_eq!((word(&memory, 24), word(&memory, 32)), (1, 0));
    let service = word(&memory, 28);
    assert!(process.ports.has_receive(service));
    assert!(process.ports.has_send(service));
    assert_eq!(word(&memory, 36), 17 << 16);
}

#[test]
fn iokit_registry_property_returns_not_found_for_an_absent_value() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let registry = process.ports.construct(0x10).unwrap();
    process
        .io_registry_port
        .store(registry, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 88),
        (8, registry),
        (12, local),
        (20, 2889),
        (48, 14),
        (72, 0x1000),
        (80, 2048),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&NDR);
    memory[52..66].copy_from_slice(b"missing-value\0");
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (88 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(registry),
            2889 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x1200, 36));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2989));
    assert_eq!(&memory[24..32], &NDR);
    assert_eq!(word(&memory, 32), 0xe000_02f0);
}

#[test]
fn iokit_property_bin_buf_accepts_the_full_captured_layout() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let registry = process.ports.construct(0x10).unwrap();
    process
        .io_registry_port
        .store(registry, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    let captured = hex("1315000068000000033500000308000000000000490b0000000000000100000000000000010000000000000000000000200000004261736541646472657373416c69676e6d656e74526571756972656d656e74000000000048c30f3b5a0000000008000000000000");
    assert_eq!(captured.len(), 104);
    memory[..104].copy_from_slice(&captured);
    for (offset, value) in [(8, registry), (12, local)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (104 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(registry),
            2889 << 32,
            (local as u64) << 32,
            72,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x1200, 36));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2989));
    assert_eq!(&memory[24..32], &NDR);
    assert_eq!(word(&memory, 32), 0xe000_02f0);
}

#[test]
fn iokit_property_bin_buf_accepts_a_96_byte_request() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let registry = process.ports.construct(0x10).unwrap();
    process
        .io_registry_port
        .store(registry, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 96),
        (8, registry),
        (12, local),
        (20, 2889),
        (36, 1),
        (48, 23),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&NDR);
    memory[52..75].copy_from_slice(b"IOPlatformSerialNumber\0");
    memory[80..88].copy_from_slice(&96u64.to_le_bytes());
    memory[88..96].copy_from_slice(&2048u64.to_le_bytes());
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (96 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(registry),
            2889 << 32,
            (local as u64) << 32,
            72,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x1200, 36));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2989));
    assert_eq!(word(&memory, 32), 0xe000_02f0);
}

#[test]
fn iokit_property_bin_buf_accepts_named_plane_and_search_options() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let registry = process.ports.construct(0x10).unwrap();
    process
        .io_registry_port
        .store(registry, std::sync::atomic::Ordering::Release);
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    // Plane "IODeviceTree\0" (13 bytes, padded to 16 at 40..56),
    // name_offset=0 at 56, name_size=13 at 60, name="wifi-address\0" at 64..77,
    // options=3 (kIORegistryIterateRecursively|Parents) at 80,
    // output ptr at 84..92, capacity at 92..100 => total size 100.
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 100),
        (8, registry),
        (12, local),
        (20, 2889),
        (36, 13),
        (60, 13),
        (80, 3),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&NDR);
    memory[40..53].copy_from_slice(b"IODeviceTree\0");
    memory[64..77].copy_from_slice(b"wifi-address\0");
    memory[84..92].copy_from_slice(&104u64.to_le_bytes());
    memory[92..100].copy_from_slice(&2048u64.to_le_bytes());
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (100 << 32) | 0x1513,
            ((local as u64) << 32) | u64::from(registry),
            2889 << 32,
            (local as u64) << 32,
            72,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x1200, 36));
    assert_eq!((word(&memory, 12), word(&memory, 20)), (local, 2989));
    assert_eq!(word(&memory, 32), 0xe000_02f0);
}

