mod posix;

use super::abi::{KernReturn, MPO_INSERT_SEND_RIGHT};
use super::*;

unsafe extern "C" fn write_task_query(
    context: *const c_void,
    address: u64,
    data: *const u8,
    size: usize,
) -> u32 {
    if address != 32 || size != 4 {
        return 14;
    }
    std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(32), size);
    0
}

#[test]
fn dyld_notifier_query_returns_an_empty_list() {
    unsafe extern "C" fn read(
        context: *const c_void,
        address: u64,
        out: *mut u8,
        size: usize,
    ) -> u32 {
        if address != 32 || size != 4 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(context.cast::<u8>().add(32), out, size);
        0
    }
    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if address != 32 || size != 4 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(32), size);
        0
    }
    let mut memory = [0u8; 40];
    memory[32..36].copy_from_slice(&1000u32.to_le_bytes());
    let mut process = Process::new(1, 0, 2);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let mut frame = TrapFrame {
        number: -13,
        arguments: [16, 32, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [0, 0]);
    assert_eq!(u32::from_le_bytes(memory[32..36].try_into().unwrap()), 0);
    assert!(memory[16..32].iter().all(|&byte| byte == 0));

    memory[32..36].copy_from_slice(&0u32.to_le_bytes());
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [6, 0]);
    frame.arguments[0] = 0;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [4, 0]);
}

#[test]
fn task_name_uses_the_current_guest_pid_and_returns_a_send_right() {
    let mut memory = [0u8; 40];
    let mut process = Process::new(1001, 0, 2);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_out = Some(write_task_query);
    let mut frame = TrapFrame {
        number: -44,
        arguments: [0x103, 1000, 32, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [5, 0]);
    assert_eq!(&memory[32..36], &[0; 4]);
    frame.arguments[1] = 1001;
    frame.arguments[2] = 36;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [10, 0]);
    frame.arguments[2] = 32;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [0, 0]);
    assert_eq!(&memory[32..36], &0x103u32.to_le_bytes());
    assert_eq!(process.ports.modify_send_refs(0x103, -1), 0);
    assert_eq!(process.ports.modify_send_refs(0x103, -1), 17);
}

unsafe extern "C" fn test_fcntl(
    context: *const c_void,
    fd: i32,
    command: u32,
    argument: u64,
) -> u32 {
    let observed = &mut *(context as *mut [u64; 3]);
    *observed = [fd as u64, command as u64, argument];
    if argument == 0xbad {
        14
    } else {
        0
    }
}

#[test]
fn unsupported_purge_control_returns_mach_error_without_writing_state() {
    let process = Process::new(91, 0, 2);
    let mut state = 0xaabbccddu32;
    for control in [0, 1, 2, 3, u32::MAX] {
        let mut frame = TrapFrame {
            number: -11,
            arguments: [0x103, 0x60000000, u64::from(control),
                (&mut state as *mut u32) as u64, 0, 0, 0, 0],
            nzcv: CARRY,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [KernReturn::NotSupported.as_u64(), 0]);
        assert_eq!(frame.nzcv & CARRY, 0);
        assert_eq!(state, 0xaabbccdd);
    }
    assert_eq!(process.unsupported.load(Ordering::Relaxed), 0);
    let mut next = TrapFrame { number: 20, ..Default::default() };
    assert!(process.dispatch(&mut next));
    assert_eq!(next.result[0], 91);
    let mut foreign = TrapFrame { number: -11,
        arguments: [0x203, 0, 1, 0, 0, 0, 0, 0], ..Default::default() };
    assert!(!process.dispatch(&mut foreign));
}

#[test]
fn library_validation_uses_owned_host_descriptor_and_propagates_errno() {
    let mut process = Process::new(1, 0, 2);
    let mut observed = [0u64; 3];
    process.host_context = observed.as_mut_ptr().cast();
    process.fcntl = Some(test_fcntl);
    let fd = process.files.insert(91).unwrap();
    let mut frame = TrapFrame {
        number: 92,
        arguments: [fd as u64, 97, 0x1000, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [0, 0]);
    assert_eq!(observed, [91, 97, 0x1000]);
    frame.arguments[2] = 0xbad;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [14, 0]);
    assert_ne!(frame.nzcv & CARRY, 0);
    frame.arguments[0] = 91;
    observed = [0; 3];
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [9, 0]);
    assert_eq!(observed, [0; 3]);
}

#[test]
fn port_construction_copies_names_and_rolls_back_bad_output_memory() {
    unsafe extern "C" fn read(
        context: *const c_void,
        address: u64,
        out: *mut u8,
        size: usize,
    ) -> u32 {
        if address != 0 || size != 24 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(context.cast::<u8>(), out, size);
        0
    }
    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if address != 32 || size != 4 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(32), size);
        0
    }
    let mut memory = [0u8; 64];
    memory[..4].copy_from_slice(&0x10u32.to_le_bytes());
    let mut process = Process::new(1, 0, 2);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let mut frame = TrapFrame {
        number: -24,
        arguments: [0x103, 0, 0, 999, 0, 0, 0, 0],
        nzcv: 0xf0000000,
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 1);
    assert_eq!(frame.nzcv, 0xd0000000);
    frame.arguments[3] = 32;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    let name = u32::from_le_bytes(memory[32..36].try_into().unwrap());
    assert_eq!(name >> 8, 4); // slot reused with a fresh generation
    assert!(process.ports.has_receive(name));
    assert_eq!(process.ports.modify_send_refs(name, -1), 0);
    memory[..4].copy_from_slice(&0x31u32.to_le_bytes());
    frame.arguments[2] = 0x71b75ace;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    let guarded = u32::from_le_bytes(memory[32..36].try_into().unwrap());
    assert_eq!(process.ports.guard(guarded), Some(0x71b75ace));
    assert_eq!(process.ports.modify_send_refs(guarded, -1), 0);
    memory[..4].copy_from_slice(&0x28abu32.to_le_bytes());
    memory[8..16].copy_from_slice(&0xffff_fffeu64.to_le_bytes());
    frame.arguments[2] = 0x71b75ace;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    let connection = u32::from_le_bytes(memory[32..36].try_into().unwrap());
    assert!(process.ports.has_receive(connection));
    assert_eq!(process.ports.guard(connection), Some(0x71b75ace));
    memory[..4].copy_from_slice(&0x283fu32.to_le_bytes());
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    let sending = u32::from_le_bytes(memory[32..36].try_into().unwrap());
    assert_ne!(sending, connection);
    assert_eq!(process.ports.guard(sending), Some(0x71b75ace));
    assert_eq!(process.ports.modify_send_refs(sending, -1), 0);
    memory[..4].copy_from_slice(&1u32.to_le_bytes());
    assert!(!process.dispatch(&mut frame)); // a requested guard needs context
    assert_eq!(frame.result[0], 46);
}

#[test]
fn port_notification_request_returns_the_previous_name() {
    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if address != 32 || size != 4 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(32), size);
        0
    }
    let mut memory = [0u8; 40];
    let mut process = Process::new(1, 0, 2);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_out = Some(write);
    let target = process.ports.construct(0x10).unwrap();
    let notify = process.ports.construct(0x10).unwrap();
    let mut frame = TrapFrame {
        number: -77,
        arguments: [0x103, target as u64, 69, 0, notify as u64, 21, 32, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    assert_eq!(u32::from_le_bytes(memory[32..36].try_into().unwrap()), 0);
    assert!(process.dispatch(&mut frame));
    assert!(process.dispatch(&mut frame));
    assert_eq!(
        u32::from_le_bytes(memory[32..36].try_into().unwrap()),
        notify
    );
}

#[test]
fn file_id_lookup_checks_identity_buffer_size_and_guest_memory() {
    unsafe extern "C" fn read(
        _: *const c_void,
        address: u64,
        out: *mut u8,
        size: usize,
    ) -> u32 {
        if address != 0x100 || size != 8 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(42u64.to_le_bytes().as_ptr(), out, size);
        0
    }
    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if address != 0x200 || size > 32 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(data, context as *mut u8, size);
        0
    }
    unsafe extern "C" fn resolve(
        _: *const c_void,
        device: u64,
        inode: u64,
        path: *mut u8,
        size: *mut usize,
    ) -> u32 {
        if device != 42 || inode != 7 {
            return 2;
        }
        let value = b"/cache\0";
        assert!(*size >= value.len());
        std::ptr::copy_nonoverlapping(value.as_ptr(), path, value.len());
        *size = value.len();
        0
    }
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0xaau8; 32];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.resolve_file_id = Some(resolve);
    let mut frame = TrapFrame {
        number: 427,
        arguments: [0x200, 6, 0x100, 7, 0, 0, 0, 0],
        nzcv: 0xf0000000,
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 34);
    assert_eq!(memory, [0xaa; 32]);
    frame.arguments[1] = 32;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 7);
    assert_eq!(frame.nzcv, 0xd0000000);
    assert_eq!(&memory[..7], b"/cache\0");
    for (index, value, error) in [(3, 9, 2), (2, 0, 14), (0, 0, 14)] {
        let saved = frame.arguments[index];
        frame.arguments[index] = value;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], error);
        assert_ne!(frame.nzcv & CARRY, 0);
        frame.arguments[index] = saved;
    }
}

#[test]
fn fast_clock_preserves_64_bits_flags_and_w16_trap_encoding() {
    unsafe extern "C" fn clock(_: *const c_void, continuous: u32, out: *mut u64) -> u32 {
        *out = 0x1_23456789 + continuous as u64;
        0
    }
    let mut process = Process::new(1, 0, 2);
    process.clock = Some(clock);
    let mut frame = TrapFrame {
        number: 0xffff_fffd,
        nzcv: 0xf0000000,
        arguments: [0, 17, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [0x1_23456789, 17]);
    assert_eq!(frame.nzcv, 0xf0000000);
    frame.number = -4;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0x1_2345678a);
    frame.number = 38;
    frame.nzcv = 0;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 45);
    assert_ne!(frame.nzcv & CARRY, 0);
    assert_eq!(process.unsupported.load(Ordering::Relaxed), 0);
}

#[test]
fn mach_timebase_matches_the_nanosecond_guest_clock() {
    unsafe extern "C" fn copy_out(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if address != 8 || size != 8 {
            return 1;
        }
        std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(address as usize), size);
        0
    }
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 16];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_out = Some(copy_out);
    let mut frame = TrapFrame {
        number: -89,
        arguments: [8, 0, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    // Apple A15 24 MHz Mach timebase: numer=125, denom=3.
    assert_eq!(&memory[8..], &[125, 0, 0, 0, 3, 0, 0, 0]);
}

#[test]
fn special_reply_port_is_rebound_with_receive_and_send_rights() {
    let process = Process::new(1, 0, 2);
    let mut first = TrapFrame {
        number: -50,
        ..Default::default()
    };
    assert!(process.dispatch(&mut first));
    let initial = first.result[0] as u32;
    assert_ne!(initial, 0);
    assert!(process.ports.has_receive(initial));
    assert!(process.ports.has_send(initial));
    let mut second = TrapFrame {
        number: -50,
        ..Default::default()
    };
    assert!(process.dispatch(&mut second));
    let replacement = second.result[0] as u32;
    assert_ne!(replacement, 0);
    assert_ne!(replacement, initial);
    assert!(process.ports.has_receive(initial));
    assert!(process.ports.has_send(initial));
    assert!(process.ports.has_receive(replacement));
    assert!(process.ports.has_send(replacement));
}

#[test]
fn special_reply_port_rebind_does_not_clobber_recycled_guarded_port() {
    let process = Process::new(1, 0, 2);
    let mut first = TrapFrame {
        number: -50,
        ..Default::default()
    };
    assert!(process.dispatch(&mut first));
    let initial = first.result[0] as u32;
    assert_ne!(initial, 0);
    assert_eq!(process.ports.destroy_name(initial), 0);

    let mut recycled = 0u32;
    for _ in 0..63 {
        let candidate = process.ports.construct(MPO_INSERT_SEND_RIGHT).unwrap();
        assert_eq!(process.ports.destroy_name(candidate), 0);
        recycled = process.ports.construct(MPO_INSERT_SEND_RIGHT).unwrap();
        if recycled == initial {
            break;
        }
        assert_eq!(process.ports.destroy_name(recycled), 0);
    }
    assert_eq!(recycled, initial);
    assert_eq!(process.ports.apply_guard(recycled, 0xdead_beef, false), 0);
    let port_set = process.ports.allocate_port_set().unwrap();

    let mut second = TrapFrame {
        number: -50,
        ..Default::default()
    };
    assert!(process.dispatch(&mut second));
    let replacement = second.result[0] as u32;
    assert_ne!(replacement, 0);
    assert_ne!(replacement, initial);
    assert!(process.ports.has_receive(initial));
    assert!(process.ports.has_send(initial));
    assert_eq!(process.ports.insert_member(initial, port_set), 0);
}

#[test]
fn host_voucher_trap_returns_a_process_owned_port_and_validates_recipe() {
    unsafe extern "C" fn read(
        context: *const c_void,
        address: u64,
        out: *mut u8,
        size: usize,
    ) -> u32 {
        if address != 0 || size != 16 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(context.cast::<u8>().add(32), out, size);
        0
    }
    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if address != 16 || size != 4 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(16), size);
        0
    }
    let mut memory = [0u8; 64];
    memory[32..48].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    let mut process = Process::new(1, 0, 2);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let mut frame = TrapFrame {
        number: -70,
        arguments: [0x303, 0, 16, 16, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    let voucher = u32::from_le_bytes(memory[16..20].try_into().unwrap());
    assert_ne!(voucher, 0);
    assert!(process.ports.has_receive(voucher));
    assert!(process.ports.has_send(voucher));
    frame.arguments[2] = 5121;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 4);
}

#[test]
fn registration_reads_the_packed_abi_and_rejects_invalid_layouts() {
    unsafe extern "C" fn read(
        context: *const c_void,
        address: u64,
        out: *mut u8,
        len: usize,
    ) -> u32 {
        if address != 0x1000 || len > 60 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(context as *const u8, out, len);
        0
    }
    let mut bytes = [0u8; 60];
    bytes[..8].copy_from_slice(&60u64.to_le_bytes());
    bytes[8..16].copy_from_slice(&160u64.to_le_bytes());
    bytes[24..28].copy_from_slice(&224u32.to_le_bytes());
    bytes[32..36].copy_from_slice(&24u32.to_le_bytes());
    let mut frame = TrapFrame {
        number: 366,
        arguments: [
            0xee001234,
            0xab005678,
            0x4000,
            0x1000,
            60,
            160,
            0x4f00000000,
            0,
        ],
        ..Default::default()
    };
    let mut process = Process::new(1, 0, 2);
    process.copy_in = Some(read);
    process.host_context = bytes.as_ptr().cast();
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0x4000001e);
    assert_eq!(process.tsd_offset.load(Ordering::Acquire), 224);
    assert_eq!(process.pthread_size.load(Ordering::Relaxed), 0x4000);
    assert_eq!(process.mach_thread_self_offset.load(Ordering::Relaxed), 24);
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 22); // Duplicate registration.
    let mut invalid = Process::new(1, 0, 2);
    invalid.copy_in = Some(read);
    invalid.host_context = bytes.as_ptr().cast();
    bytes[24..28].copy_from_slice(&0x4000u32.to_le_bytes());
    assert!(invalid.dispatch(&mut frame));
    assert_eq!(frame.result[0], 22);
    assert_eq!(invalid.wq_thread.load(Ordering::Acquire), 0);
    bytes[24..28].copy_from_slice(&224u32.to_le_bytes());
    frame.arguments[3] = 0x2000;
    assert!(invalid.dispatch(&mut frame));
    assert_eq!(frame.result[0], 14);
}

#[test]
fn workloop_feature_requires_a_native_scheduler() {
    unsafe extern "C" fn gate() {}
    let mut process = Process::new(1, 0, 2);
    let mut trap = TrapFrame {
        number: 366,
        arguments: [0x1000, 0x2000, 0x4000, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    process.wait_enter = Some(gate);
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result[0] & 0x80, 0);
    let mut process = Process::new(1, 0, 2);
    process.wait_enter = Some(gate);
    process.wait_leave = Some(gate);
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result[0], 0x4000009e);
}

#[test]
fn attached_threads_have_independent_tsd_ids_and_reply_ports() {
    let process = Process::new(1, 0, 2);
    let address = &process as *const Process as usize;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let workers: Vec<_> = (10..12)
        .map(|id| {
            let barrier = barrier.clone();
            std::thread::spawn(move || unsafe {
                let process = &*(address as *const Process);
                let port = threads::hm_process_attach_thread(process, id, id * 4096);
                assert_ne!(port, 0);
                barrier.wait();
                assert_eq!(hm_process_tsd_base(process), id * 4096);
                let mut trap = TrapFrame {
                    number: 372,
                    ..Default::default()
                };
                assert!(process.dispatch(&mut trap));
                assert_eq!(trap.result[0], id);
                trap.number = -27;
                assert!(process.dispatch(&mut trap));
                assert_eq!(trap.result[0], u64::from(port));
                trap.number = -50;
                assert!(process.dispatch(&mut trap));
                let reply = trap.result[0];
                barrier.wait();
                assert!(process.ports.has_receive(reply as u32));
                threads::hm_process_detach_thread(process);
                assert_eq!(hm_process_tsd_base(process), 0);
                (port, reply)
            })
        })
        .collect();
    barrier.wait();
    assert_eq!(unsafe { hm_process_tsd_base(&process) }, 0);
    barrier.wait();
    let first = workers
        .into_iter()
        .map(|w| w.join().unwrap())
        .collect::<Vec<_>>();
    assert_ne!(first[0].0, first[1].0);
    assert_ne!(first[0].1, first[1].1);
}

#[test]
fn platform_tsd_storage_is_isolated_and_preserves_flags() {
    let process = Process::new(100, 10, 101);
    let other = Process::new(200, 10, 201);
    let mut frame = TrapFrame {
        number: 0x80000000,
        arguments: [0x12345000, 9, 0, 2, 0, 0, 0, 0],
        nzcv: 0xf0000000,
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [0x12345000, 9]);
    assert_eq!(frame.nzcv, 0xf0000000);
    frame.arguments[3] = 3;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0x12345000);
    assert!(other.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
}

#[test]
fn arm64_time_traps_return_absolute_and_continuous_clocks() {
    unsafe extern "C" fn clock(_: *const c_void, continuous: u32, out: *mut u64) -> u32 {
        *out = if continuous == 0 { 11 } else { 22 };
        0
    }
    let mut process = Process::new(1, 0, 2);
    process.clock = Some(clock);
    for (number, expected) in [(-3, 11), (-4, 22)] {
        let mut frame = TrapFrame {
            number,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], expected);
    }
}

#[test]
fn direct_vm_map_copies_the_host_result_to_guest_memory() {
    unsafe extern "C" fn map(
        _: *const c_void,
        address: *mut u64,
        size: u64,
        mask: u64,
        flags: u32,
        protection: u32,
    ) -> u32 {
        if size != 0x4000 || mask != 0x3fff || flags != 1 || protection != 3 {
            return 4;
        }
        if *address != 0x6000_0000 {
            return 1;
        }
        *address = 0x7000_0000;
        0
    }
    unsafe extern "C" fn copy_out(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        let memory = &mut *(context as *mut [u8; 32]);
        memory[address as usize..address as usize + size]
            .copy_from_slice(std::slice::from_raw_parts(data, size));
        0
    }
    unsafe extern "C" fn copy_in(
        context: *const c_void,
        address: u64,
        out: *mut u8,
        size: usize,
    ) -> u32 {
        let memory = &*(context as *const [u8; 32]);
        std::ptr::copy_nonoverlapping(memory.as_ptr().add(address as usize), out, size);
        0
    }

    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 32];
    memory[8..16].copy_from_slice(&0x6000_0000u64.to_le_bytes());
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(copy_in);
    process.copy_out = Some(copy_out);
    process.vm_map = Some(map);
    let mut frame = TrapFrame {
        number: -10,
        arguments: [0x103, 8, 0x4000, 1, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    assert_eq!(
        u64::from_le_bytes(memory[8..16].try_into().unwrap()),
        0x7000_0000
    );
}

