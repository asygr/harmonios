use super::*;

#[test]
fn sync_wait_prepost_and_shutdown_use_dynamic_workloop_receipts() {
    let mut memory = Memory(vec![0u8; 0x300]);
    let process = process(&mut memory);
    let mut note = manager_note(EV_ADD | EV_DISABLE, 8);
    note.filter = EVFILT_WORKLOOP;
    note.ident = 0x1203;
    note.udata = 0x4000;
    write_event(&mut memory, 0, note);
    let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
    trap.number = 375;
    trap.arguments[0] = 0x4000;
    assert!(process.dispatch(&mut trap)); // wake before the wait is posted
    assert_eq!(trap.result[0], 0);
    note.fflags = 4;
    write_event(&mut memory, 0, note);
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result[0], 0);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    note.ident += 4; // a different waiter cannot consume the prepost
    write_event(&mut memory, 0, note);
    process.stopping.store(true, Ordering::Release);
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result[0], 1);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert_eq!(read_u64(&memory.0, 0x120), 4); // EINTR, not successful wake
    let flags = u16::from_le_bytes(memory.0[0x10a..0x10c].try_into().unwrap());
    assert_ne!(flags & EV_ERROR, 0);
    trap.arguments[4] = 0; // blocking register requires an error output slot
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result[0], u64::from(ENOTSUP));
    assert_ne!(trap.nzcv & crate::darwin::CARRY, 0);
}

#[test]
fn workloop_delivery_preserves_event_and_leases_until_park() {
    let mut memory = Memory(vec![0u8; 0x300]);
    let process = process(&mut memory);
    let mut note = manager_note(EV_ADD | EV_ENABLE, 0x111);
    note.filter = EVFILT_WORKLOOP;
    note.ident = 0x4000;
    note.udata = 0x1234;
    write_event(&mut memory, 0, note);
    memory.0[12..16].copy_from_slice(&0x800008ffu32.to_le_bytes());
    write_u64(&mut memory.0, 48, BASE + 0x200);
    write_u64(&mut memory.0, 56, 1);
    write_u64(&mut memory.0, 64, 1);
    write_u64(&mut memory.0, 0x200, 1);
    let mut trap = frame(BASE, 1, 0, 0, 0x403);
    trap.number = 375;
    trap.arguments[0] = 0x4000;
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result[0], 0);
    let mut event = [0u8; 72];
    unsafe {
        assert!(hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
        assert_eq!(read_u64(&event, 0), 0x4000);
        assert_eq!(read_u64(&event, 16), 0x1234);
        assert_eq!(
            u32::from_le_bytes(event[12..16].try_into().unwrap()),
            0x800008ff
        );
        assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 1);
        assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
        // Updating an active workloop must not admit a second servicer.
        assert!(process.dispatch(&mut trap));
        assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
        hm_process_finish_workloop(&process, 0x4000);
        assert!(hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
        hm_process_finish_workloop(&process, 0x4000);
        assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
        // A stale update with IGNORE_ESTALE must not enqueue work.
        write_u64(&mut memory.0, 0x200, 0);
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0], 0);
        assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
        note.fflags = 1;
        write_event(&mut memory, 0, note);
        write_u64(&mut memory.0, 48, BASE + 0x200);
        write_u64(&mut memory.0, 56, 1);
        write_u64(&mut memory.0, 64, 1);
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0], 70);
        assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
    }
}

#[test]
fn workloop_requests_preserve_manager_and_each_other() {
    let state = State::default();
    state
        .apply(manager_note(EV_ADD | 0x20, NOTE_TRIGGER))
        .unwrap();
    let mut request = manager_note(EV_ADD, 1);
    request.filter = EVFILT_WORKLOOP;
    let last_ident = 1 + WORKLOOP_CAPACITY as u64;
    for ident in 2..=last_ident {
        request.ident = ident;
        state.apply(request).unwrap();
    }
    // Duplicate registration does not consume another slot.
    state.apply(request).unwrap();
    request.ident = last_ident + 1;
    assert_eq!(state.apply(request), Err(35));
    assert_eq!(state.ident.load(Ordering::Acquire), 1);
    assert!(state.pending.load(Ordering::Acquire));
    assert!(state.clear.load(Ordering::Acquire));
    request.ident = 5;
    request.flags = EV_DELETE;
    state.apply(request).unwrap();
    request.ident = last_ident + 1;
    request.flags = EV_ADD;
    state.apply(request).unwrap();
    let ids: Vec<_> = state
        .workloop_requests
        .iter()
        .map(|slot| slot.load(Ordering::Acquire))
        .collect();
    assert!(!ids.contains(&5));
    assert!(ids.contains(&2) && ids.contains(&last_ident) && ids.contains(&(last_ident + 1)));
}

#[test]
fn concurrent_workloop_pokes_never_race_into_eagain_or_leak_slots() {
    use std::thread;

    #[derive(Clone, Copy)]
    struct SendProcess(*const Process);
    impl SendProcess {
        fn ptr(self) -> *const Process {
            self.0
        }
    }
    unsafe impl Sync for SendProcess {}
    unsafe impl Send for SendProcess {}

    let mut memory = Memory(vec![0; 0x200]);
    let process = process(&mut memory);
    let shared = SendProcess(&process);

    thread::scope(|scope| {
        let poker = scope.spawn(move || {
            let proc_ref = unsafe { &*shared.ptr() };
            let mut request = manager_note(EV_ADD, 1);
            request.filter = EVFILT_WORKLOOP;
            for round in 0..400u64 {
                for ident in 1..=16u64 {
                    request.ident = 0x1000 + ident + (round % 4) * 16;
                    proc_ref
                        .workqueue
                        .apply(request)
                        .expect("concurrent workloop poke must not fail with EAGAIN");
                }
            }
        });

        let worker = scope.spawn(move || {
            let mut event = [0u8; KEVENT_QOS_SIZE];
            for _ in 0..20_000 {
                unsafe {
                    if hm_process_pop_workloop_event(shared.ptr(), event.as_mut_ptr()) {
                        let ident = read_u64(&event, 0);
                        hm_process_finish_workloop(shared.ptr(), ident);
                    } else {
                        thread::yield_now();
                    }
                }
            }
        });

        poker.join().unwrap();
        worker.join().unwrap();
    });

    // Drain any remaining queued or redriven workloops and verify zero slots leak.
    let mut event = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        while hm_process_pop_workloop_event(&process, event.as_mut_ptr()) {
            let ident = read_u64(&event, 0);
            hm_process_finish_workloop(&process, ident);
        }
    }
    assert!(process
        .workqueue
        .workloop_requests
        .iter()
        .all(|slot| slot.load(Ordering::Acquire) == 0));
}

#[test]
fn pop_workloop_request_cannot_consume_manager_event_or_lose_null_output() {
    let mut memory = Memory(vec![0; 0x200]);
    let process = process(&mut memory);
    process
        .workqueue
        .apply(manager_note(EV_ADD, NOTE_TRIGGER))
        .unwrap();
    let mut output = [99u8; 72];
    unsafe {
        assert!(!hm_process_pop_workloop_event(
            &process,
            output.as_mut_ptr()
        ));
        assert_eq!(output, [99; 72]);
        let mut request = manager_note(EV_ADD, 1);
        request.filter = EVFILT_WORKLOOP;
        request.ident = 42;
        process.workqueue.apply(request).unwrap();
        assert!(!hm_process_pop_workloop_event(
            &process,
            std::ptr::null_mut()
        ));
        assert!(hm_process_pop_workloop_event(&process, output.as_mut_ptr()));
        assert_eq!(read_u64(&output, 0), 42);
        assert!(!hm_process_pop_workloop_event(
            &process,
            output.as_mut_ptr()
        ));
        hm_process_finish_workloop(&process, 42);
    }
    assert!(process.workqueue.pending.load(Ordering::Acquire));
}

#[test]
fn registers_the_dispatch_manager_user_event() {
    let mut memory = Memory(vec![0u8; 0x200]);
    write_event(&mut memory, 0, manager_note(EV_ADD | 0x20, 0));
    let process = process(&mut memory);
    let mut trap = frame(
        BASE,
        1,
        0,
        0,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [0, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert!(!process.workqueue.pending.load(Ordering::Relaxed));
}

#[test]
fn manager_send_local_produces_real_event_and_idle_delivery() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    register_manager(
        &process,
        &mut memory,
        EV_ADD | EV_ENABLE,
        NOTE_FFCOPY | 0x123,
    );
    unsafe {
        assert!(!hm_process_next_manager_event(&process));
    }
    assert_eq!(send_local_message(&process, &mut memory, port, 90), 0);
    unsafe {
        assert!(hm_process_next_manager_event(&process));
        assert!(hm_process_next_manager_event(&process));
    }
    let mut event = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
        assert!(!hm_process_next_manager_event(&process));
    }
    assert_eq!(read_u64(&event, 0), 1);
    assert_eq!(
        i16::from_le_bytes(event[8..10].try_into().unwrap()),
        EVFILT_USER
    );
    assert_eq!(read_u64(&event, 16), !7);
    assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 0x123);
    assert_eq!(read_u64(&event, 32), 0);
    assert_eq!(
        u32::from_le_bytes(event[12..16].try_into().unwrap()),
        0x21ff
    );
    unsafe {
        hm_process_finish_manager(&process);
        assert!(!hm_process_next_manager_event(&process));
        process.workqueue.dispatch_manager_message_arrived();
        assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
        hm_process_finish_manager(&process);
        process.workqueue.dispatch_manager_message_arrived();
        assert!(hm_process_next_manager_event(&process));
        process.workqueue.dispatch_manager_message_consumed(true);
        assert!(!hm_process_next_manager_event(&process));
        process.workqueue.dispatch_manager_message_arrived();
        assert!(hm_process_next_manager_event(&process));
    }
}

#[test]
fn manager_trigger_during_lease_is_redriven_after_park() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    register_manager(&process, &mut memory, EV_ADD | EV_ENABLE, 0);
    assert_eq!(send_local_message(&process, &mut memory, port, 94), 0);
    let mut event = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
        process.workqueue.dispatch_manager_message_arrived();
        hm_process_finish_manager(&process);
        assert!(hm_process_next_manager_event(&process));
        assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
        hm_process_finish_manager(&process);
        assert!(!hm_process_next_manager_event(&process));
    }
}

#[test]
fn manager_clear_disable_and_delete_control_pending_and_delivery() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    register_manager(&process, &mut memory, EV_ADD | EV_ENABLE | 0x20, 0);
    assert_eq!(send_local_message(&process, &mut memory, port, 91), 0);
    let mut event = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
        assert!(!hm_process_next_manager_event(&process));
        hm_process_finish_manager(&process);
        assert!(!hm_process_next_manager_event(&process));
    }
    assert_eq!(send_local_message(&process, &mut memory, port, 92), 0);
    register_manager(&process, &mut memory, EV_ADD | EV_DISABLE, 0);
    unsafe {
        assert!(!hm_process_next_manager_event(&process));
        assert!(!hm_process_pop_manager_event(&process, event.as_mut_ptr()));
    }
    register_manager(&process, &mut memory, EV_ADD | EV_ENABLE, 0);
    unsafe {
        assert!(hm_process_next_manager_event(&process));
        assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
        hm_process_finish_manager(&process);
    }
    register_manager(&process, &mut memory, EV_DELETE, 0);
    assert_eq!(send_local_message(&process, &mut memory, port, 93), 0);
    unsafe {
        assert!(!hm_process_next_manager_event(&process));
    }
}

#[test]
fn unknown_workloop_command_returns_an_error_receipt() {
    let mut memory = Memory(vec![0u8; 0x300]);
    let mut note = manager_note(EV_ADD | EV_ENABLE | 0x0100, 0);
    note.filter = EVFILT_WORKLOOP;
    write_event(&mut memory, 0, note);
    let process = process(&mut memory);
    let mut trap = frame(
        BASE,
        1,
        BASE + 0x100,
        16,
        u64::from(KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
    );
    trap.number = 375;
    trap.arguments[0] = 0x607c_03c000;
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [1, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert_eq!(read_u64(&memory.0, 0x120), u64::from(EINVAL));
}

#[test]
fn machport_process_workqueue_registration_is_explicitly_unsupported() {
    let mut memory = Memory(vec![0u8; 0x300]);
    let mut note = manager_note(EV_ADD | EV_ENABLE | 0x0080 | 0x0100 | 0x0200, 0);
    note.filter = EVFILT_MACHPORT;
    note.ident = 3;
    write_event(&mut memory, 0, note);
    let process = process(&mut memory);
    let mut trap = frame(
        BASE,
        1,
        BASE + 0x100,
        16,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [1, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert_eq!(read_u64(&memory.0, 0x120), u64::from(ENOTSUP));
    assert!(!process.workqueue.present.load(Ordering::Relaxed));
}

#[test]
fn machport_direct_receive_matches_native_buffer_failures() {
    let mut memory = Memory(vec![0u8; 0x800]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    let mut note = manager_note(EV_ADD | EV_ENABLE, 0x0300_000e);
    note.filter = EVFILT_MACHPORT;
    note.ident = port as u64;
    assert_eq!(send_local_message(&process, &mut memory, port, 93), 0);
    for (address, capacity, expected) in [
        (0, 0, 0x1000_4004u32),
        (0xdead, 128, 0x1000_4008),
        (BASE + 0x400, 128, 0),
    ] {
        if expected == 0 {
            assert_eq!(send_local_message(&process, &mut memory, port, 93), 0);
        }
        write_event(&mut memory, 0, note);
        write_u64(&mut memory.0, 40, address);
        write_u64(&mut memory.0, 48, capacity);
        let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap.number = 375;
        trap.arguments[0] = 0x4000;
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);
        let mut event = [0u8; 72];
        unsafe {
            assert!(hm_process_pop_machport_event(
                &process,
                0x4000,
                event.as_mut_ptr()
            ));
        }
        assert_eq!(
            u32::from_le_bytes(event[24..28].try_into().unwrap()),
            expected
        );
        if expected == 0x1000_4004 {
            assert_eq!(read_u64(&event, 32), u64::from(port));
            assert_eq!(read_u64(&event, 48), 24);
        }
        if expected == 0 {
            assert_eq!(read_u64(&event, 48), 76);
            assert_eq!(
                u32::from_le_bytes(memory.0[0x414..0x418].try_into().unwrap()),
                93
            );
            assert_eq!(
                u32::from_le_bytes(memory.0[0x40c..0x410].try_into().unwrap()),
                port
            );
        }
        assert_eq!(
            crate::darwin::xpc::local_message_waiting(&process, port),
            expected == 0x1000_4004
        );
        unsafe {
            hm_process_finish_workloop(&process, 0x4000);
        }
    }
}

#[test]
fn machport_registration_and_matching_send_produce_real_readiness() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let first = process.ports.construct(0x10).unwrap();
    let second = process.ports.construct(0x10).unwrap();
    let workloop = 0x4000;
    assert_eq!(
        register_machport(&process, &mut memory, workloop, first, EV_ADD | EV_ENABLE).result,
        [0, 0]
    );
    assert_eq!(
        register_machport(&process, &mut memory, workloop, second, EV_ADD | EV_ENABLE).result,
        [0, 0]
    );
    let mut event = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        assert!(!hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
    }
    assert_eq!(send_local_message(&process, &mut memory, first, 77), 0);
    unsafe {
        assert!(hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
    }
    assert_eq!(read_u64(&event, 0), first as u64);
    assert_eq!(
        i16::from_le_bytes(event[8..10].try_into().unwrap()),
        EVFILT_MACHPORT
    );
    assert_eq!(read_u64(&event, 16), !7);
    assert_eq!(read_u64(&event, 32), first as u64);
    unsafe {
        assert!(!hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
        hm_process_finish_workloop(&process, workloop);
    }
    assert_eq!(send_local_message(&process, &mut memory, second, 78), 0);
    unsafe {
        assert!(hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
    }
    assert_eq!(read_u64(&event, 0), second as u64);
}

#[test]
fn next_machport_workloop_peeks_without_consuming_and_honors_lease() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    let workloop = 0x4000;
    register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
    unsafe {
        assert_eq!(hm_process_next_machport_workloop(&process), 0);
    }
    assert_eq!(send_local_message(&process, &mut memory, port, 82), 0);
    unsafe {
        assert_eq!(hm_process_next_machport_workloop(&process), workloop);
        assert_eq!(hm_process_next_machport_workloop(&process), workloop);
    }
    let mut event = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        assert!(hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
        assert_eq!(hm_process_next_machport_workloop(&process), 0);
        assert!(!hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
        hm_process_finish_workloop(&process, workloop);
        assert_eq!(hm_process_next_machport_workloop(&process), 0);
    }
    assert_eq!(send_local_message(&process, &mut memory, port, 83), 0);
    unsafe {
        assert_eq!(hm_process_next_machport_workloop(&process), workloop);
        assert!(hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
        hm_process_finish_workloop(&process, workloop);
    }
}

#[test]
fn machport_disable_enable_and_delete_control_readiness() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    let workloop = 0x4000;
    register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
    assert_eq!(send_local_message(&process, &mut memory, port, 79), 0);
    register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_DISABLE);
    let mut event = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        assert!(!hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
    }
    register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
    unsafe {
        assert!(hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
        hm_process_finish_workloop(&process, workloop);
    }
    register_machport(&process, &mut memory, workloop, port, EV_DELETE);
    assert_eq!(send_local_message(&process, &mut memory, port, 80), 0);
    unsafe {
        assert!(!hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
    }
}

#[test]
fn machport_capacity_and_invalid_rights_return_real_errors() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    for workloop in 1..=MACHPORT_CAPACITY as u64 {
        assert_eq!(
            register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE).result,
            [0, 0]
        );
    }
    let full = register_machport(
        &process,
        &mut memory,
        MACHPORT_CAPACITY as u64 + 1,
        port,
        EV_ADD | EV_ENABLE | EV_RECEIPT,
    );
    assert_eq!(full.result, [1, 0]);
    assert_eq!(read_u64(&memory.0, 0x120), 35);
    let invalid = register_machport(
        &process,
        &mut memory,
        MACHPORT_CAPACITY as u64 + 2,
        0xdead,
        EV_ADD | EV_ENABLE | EV_RECEIPT,
    );
    assert_eq!(invalid.result, [1, 0]);
    assert_eq!(read_u64(&memory.0, 0x120), u64::from(ENOENT));
}

#[test]
fn full_local_queue_does_not_create_additional_machport_readiness() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    let workloop = 0x4000;
    register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
    let mut event = [0u8; KEVENT_QOS_SIZE];
    let cap = crate::darwin::xpc::LOCAL_MESSAGE_CAPACITY as u32;
    for id in 0..cap {
        assert_eq!(send_local_message(&process, &mut memory, port, id), 0);
        unsafe {
            assert!(hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
            hm_process_finish_workloop(&process, workloop);
        }
    }
    assert_eq!(
        send_local_message(&process, &mut memory, port, cap),
        0x1000_0004
    );
    unsafe {
        assert!(!hm_process_pop_machport_event(
            &process,
            workloop,
            event.as_mut_ptr()
        ));
    }
}

#[test]
fn machport_arrival_preserves_gate_balance_while_waking_local_receive() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static LEFT: AtomicUsize = AtomicUsize::new(0);
    static ENTERED: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn leave() {
        LEFT.fetch_add(1, AtomicOrdering::SeqCst);
    }
    unsafe extern "C" fn enter() {
        ENTERED.fetch_add(1, AtomicOrdering::SeqCst);
    }
    let mut memory = Box::new(Memory(vec![0u8; 0x400]));
    let mut process = Box::new(process(&mut memory));
    process.wait_leave = Some(leave);
    process.wait_enter = Some(enter);
    let port = process.ports.construct(0x10).unwrap();
    let workloop = 0x4000;
    register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
    register_manager(&process, &mut memory, EV_ADD | EV_ENABLE, 0);
    let process_address = (&*process as *const Process) as usize;
    let receive = TrapFrame {
        number: -47,
        arguments: [
            BASE + 0x300,
            0x4_0700_020e,
            0,
            0,
            0,
            (port as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    let receiver = std::thread::spawn(move || unsafe {
        crate::darwin::xpc::receive(&*(process_address as *const Process), &receive)
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while LEFT.load(AtomicOrdering::SeqCst) == 0 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(!receiver.is_finished());
    assert_eq!(send_local_message(&process, &mut memory, port, 81), 0);
    assert_eq!(receiver.join().unwrap(), Some(0));
    let mut event = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        // The competing receiver already consumed the message. XNU
        // suppresses this stale readiness instead of delivering a ghost.
        assert!(!hm_process_pop_machport_event(
            &*process,
            workloop,
            event.as_mut_ptr()
        ));
        hm_process_finish_workloop(&*process, workloop);
        // The successful local receive consumed the message and its manager
        // notification; there is no second event left to deliver.
        assert!(!hm_process_next_manager_event(&*process));
        assert!(!hm_process_pop_manager_event(&*process, event.as_mut_ptr()));
    }
    assert_eq!(
        LEFT.load(AtomicOrdering::SeqCst),
        ENTERED.load(AtomicOrdering::SeqCst)
    );
}

