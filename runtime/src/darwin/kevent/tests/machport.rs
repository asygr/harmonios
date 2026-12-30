use super::*;

#[test]
fn memorystatus_control_registration_returns_without_faking_events() {
    let mut memory = Memory(vec![0u8; 0x300]);
    let mut note = manager_note(EV_ADD | EV_ENABLE | 0x0080 | 0x0100, 0);
    note.filter = EVFILT_MEMORYSTATUS;
    note.ident = 0;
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
    assert_eq!(trap.result, [0, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert!(!process.workqueue.present.load(Ordering::Relaxed));
}

#[test]
fn timer_control_registration_delivers_real_expiry_once() {
    unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
        unsafe { *output = 1_000 };
        0
    }
    let mut memory = Memory(vec![0u8; 0x300]);
    let mut note = manager_note(EV_ADD | EV_ENABLE, 0);
    note.filter = EVFILT_TIMER;
    note.ident = 0x1234;
    write_event(&mut memory, 0, note);
    let mut process = process(&mut memory);
    process.clock = Some(clock);
    let mut trap = frame(
        BASE,
        1,
        BASE + 0x100,
        16,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [0, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    let mut event = [0u8; KEVENT_QOS_SIZE];
    assert!(unsafe { hm_process_pop_workloop_event(&process, event.as_mut_ptr()) });
    assert_eq!(
        i16::from_le_bytes(event[8..10].try_into().unwrap()),
        EVFILT_TIMER
    );
    assert_eq!(read_u64(&event, 32), 1);
    assert!(!unsafe { hm_process_pop_workloop_event(&process, event.as_mut_ptr()) });
}

#[test]
fn workloop_control_registration_returns_a_receipt_without_faking_events() {
    let mut memory = Memory(vec![0u8; 0x300]);
    let mut note = manager_note(EV_RECEIPT | EV_ADD | EV_DELETE | EV_ENABLE, 0x21);
    note.filter = EVFILT_WORKLOOP;
    write_event(&mut memory, 0, note);
    let process = process(&mut memory);
    let mut trap = frame(
        BASE,
        1,
        BASE + 0x100,
        1,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [1, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    let flags = u16::from_le_bytes(memory.0[0x10a..0x10c].try_into().unwrap());
    assert_ne!(flags & EV_ERROR, 0);
    assert_eq!(read_u64(&memory.0, 0x120), 0);
    assert!(!process.workqueue.present.load(Ordering::Relaxed));
}

#[test]
fn trigger_updates_the_registered_event_and_clear_receipt_is_copied_out() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let mut note = manager_note(EV_ADD | 0x20, 0);
    write_event(&mut memory, 0, note);
    let process = process(&mut memory);
    let mut trap = frame(
        BASE,
        1,
        0,
        0,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
    );
    assert!(process.dispatch(&mut trap));

    note.flags = EV_RECEIPT;
    note.fflags = NOTE_TRIGGER;
    write_event(&mut memory, 0x100, note);
    let mut trap = frame(
        BASE + 0x100,
        1,
        BASE + 0x200,
        1,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [1, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert!(process.workqueue.pending.load(Ordering::Relaxed));
    let flags = u16::from_le_bytes(memory.0[0x20a..0x20c].try_into().unwrap());
    assert_ne!(flags & EV_ERROR, 0);
    assert_eq!(read_u64(&memory.0, 0x220), 0);
}

#[test]
fn absent_delete_faults_and_ordinary_polling_remains_unsupported() {
    let mut memory = Memory(vec![0u8; 0x200]);
    write_event(&mut memory, 0, manager_note(EV_DELETE, 0));
    let process = process(&mut memory);
    let mut trap = frame(
        BASE,
        1,
        0,
        0,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [ENOENT as u64, 0]);
    assert_ne!(trap.nzcv & crate::darwin::CARRY, 0);

    let mut trap = frame(
        BASE,
        0,
        BASE + 0x100,
        1,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [EINVAL as u64, 0]);
}

#[test]
fn backend_failures_are_receipts_when_output_space_exists() {
    let mut memory = Memory(vec![0u8; 0x300]);
    write_event(&mut memory, 0, manager_note(EV_RECEIPT | EV_DELETE, 0));
    let process = process(&mut memory);
    let mut trap = frame(
        BASE,
        1,
        BASE + 0x100,
        1,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [1, 0]);
    let flags = u16::from_le_bytes(memory.0[0x10a..0x10c].try_into().unwrap());
    assert_ne!(flags & EV_ERROR, 0);
    assert_eq!(read_u64(&memory.0, 0x120), ENOENT as u64);
}

#[test]
fn timer_control_is_accepted_but_data_buffers_stay_outside_the_boundary() {
    unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
        unsafe { *output = 1_000 };
        0
    }
    let mut memory = Memory(vec![0u8; 0x300]);
    let mut note = manager_note(EV_ADD, 0);
    note.ident = 7;
    write_event(&mut memory, 0, note);
    memory.0[8..10].copy_from_slice(&(-7i16).to_le_bytes());
    let mut process = process(&mut memory);
    process.clock = Some(clock);
    let mut trap = frame(
        BASE,
        1,
        0,
        0,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
    );
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [0, 0]);

    write_event(&mut memory, 0, manager_note(EV_ADD, 0));
    let mut trap = frame(
        BASE,
        1,
        0,
        0,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
    );
    trap.arguments[5] = BASE + 0x100;
    trap.arguments[6] = BASE + 0x108;
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [ENOTSUP as u64, 0]);
}

#[test]
fn workloop_accepts_signal_source_registration_and_removal() {
    let mut memory = Memory(vec![0u8; 0x300]);
    let mut note = manager_note(EV_ADD | EV_ENABLE | EV_RECEIPT, 0x42);
    note.filter = EVFILT_SIGNAL;
    note.ident = 30; // SIGUSR1
    write_event(&mut memory, 0, note);
    let proc_add = process(&mut memory);
    let mut trap = TrapFrame {
        number: 375,
        arguments: [
            0x6000,
            BASE,
            1,
            BASE + 0x100,
            1,
            0,
            0,
            u64::from(KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        ],
        ..Default::default()
    };
    assert!(proc_add.dispatch(&mut trap));
    assert_eq!(trap.result, [1, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert_eq!(read_u64(&memory.0, 0x120), 0);

    let mut remove = manager_note(EV_DELETE | EV_RECEIPT, 0x42);
    remove.filter = EVFILT_SIGNAL;
    remove.ident = 30;
    write_event(&mut memory, 0, remove);
    let proc_del = process(&mut memory);
    assert!(proc_del.dispatch(&mut trap));
    assert_eq!(trap.result, [1, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert_eq!(read_u64(&memory.0, 0x120), 0);
}

#[test]
fn workloop_accepts_read_write_vnode_and_wallclock_timer_sources() {
    let mut memory = Memory(vec![0u8; 0x300]);
    for filter in [EVFILT_READ, EVFILT_WRITE, EVFILT_VNODE, EVFILT_PROC] {
        let mut note = manager_note(EV_ADD | EV_ENABLE | EV_RECEIPT, 0);
        note.filter = filter;
        note.ident = 7;
        write_event(&mut memory, 0, note);
        let proc = process(&mut memory);
        let mut trap = TrapFrame {
            number: 375,
            arguments: [
                0x7000,
                BASE,
                1,
                BASE + 0x100,
                1,
                0,
                0,
                u64::from(
                    KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS,
                ),
            ],
            ..Default::default()
        };
        assert!(proc.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
        assert_eq!(read_u64(&memory.0, 0x120), 0);
    }

    // Wall-clock absolute EVFILT_TIMER (NOTE_ABSOLUTE without NOTE_MACHTIME)
    unsafe extern "C" fn test_clock(_ctx: *const c_void, _kind: u32, out: *mut u64) -> u32 {
        *out = 1_000_000_000;
        0
    }
    let mut timer_note = manager_note(EV_ADD | EV_ENABLE | EV_RECEIPT, NOTE_ABSOLUTE | 0x4);
    timer_note.filter = EVFILT_TIMER;
    timer_note.ident = 99;
    timer_note.data = 1_700_000_000_000_000_000;
    write_event(&mut memory, 0, timer_note);
    let mut proc_timer = process(&mut memory);
    proc_timer.clock = Some(test_clock);
    let mut trap = TrapFrame {
        number: 375,
        arguments: [
            0x7000,
            BASE,
            1,
            BASE + 0x100,
            1,
            0,
            0,
            u64::from(KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        ],
        ..Default::default()
    };
    assert!(proc_timer.dispatch(&mut trap));
    assert_eq!(trap.result, [1, 0]);
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    assert_eq!(read_u64(&memory.0, 0x120), 0);
}

#[test]
fn workloop_request_cannot_overlap_active_machport_lease_on_same_workloop() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    let workloop = 0x5000u64;
    register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
    assert_eq!(send_local_message(&process, &mut memory, port, 91), 0);

    // Worker A leases workloop via Machport delivery.
    let mut event = [0u8; KEVENT_QOS_SIZE];
    assert!(unsafe { hm_process_pop_machport_event(&process, workloop, event.as_mut_ptr()) });

    // Another thread enqueues a userspace EVFILT_WORKLOOP request on the SAME workloop.
    let mut wl_note = manager_note(EV_ADD | EV_ENABLE, 0x111);
    wl_note.filter = EVFILT_WORKLOOP;
    wl_note.ident = workloop;
    write_event(&mut memory, 0, wl_note);
    let mut trap = frame(BASE, 1, 0, 0, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result[0], 0);

    // Worker B must NOT pop the workloop request while Worker A still holds the machport lease!
    let mut event2 = [0u8; KEVENT_QOS_SIZE];
    assert!(!unsafe { hm_process_pop_workloop_event(&process, event2.as_mut_ptr()) });

    // Once Worker A finishes, Worker B can pop the queued workloop request cleanly.
    unsafe { hm_process_finish_workloop(&process, workloop) };
    assert!(unsafe { hm_process_pop_workloop_event(&process, event2.as_mut_ptr()) });
    assert_eq!(read_u64(&event2, 0), workloop);
    unsafe { hm_process_finish_workloop(&process, workloop) };
}

#[test]
fn stale_copy_in_cannot_discard_a_reissued_workloop_request() {
    const WL: u64 = 0x6000;
    const ENQUEUED: u64 = 0x001f_fea5_0000_0001;
    struct Race<'a> {
        queue: &'a State,
        event: [u8; KEVENT_QOS_SIZE],
        reissued: std::cell::Cell<bool>,
    }

    unsafe extern "C" fn read_state(
        context: *const c_void,
        address: u64,
        output: *mut u8,
        size: usize,
    ) -> u32 {
        let race = &*context.cast::<Race>();
        if address != WL + 0x38 || size != 8 {
            return EFAULT;
        }
        let mut state = ENQUEUED;
        if !race.reissued.replace(true) {
            // The old drain completed. Re-enqueue the very same event
            // between sampling dq_state and reacquiring workloop_lock.
            state = 0;
            let note = UserNote::from_bytes(&race.event).unwrap();
            if race.queue.apply_event(WL, note, &race.event).is_err() {
                return EFAULT;
            }
        }
        std::ptr::copy_nonoverlapping(state.to_le_bytes().as_ptr(), output, size);
        0
    }

    let mut process = Process::new(1, 0, 2);
    let mut event = [0u8; KEVENT_QOS_SIZE];
    write_u64(&mut event, 0, WL);
    event[8..10].copy_from_slice(&EVFILT_WORKLOOP.to_le_bytes());
    event[10..12].copy_from_slice(&(EV_ADD | EV_ENABLE).to_le_bytes());
    event[12..16].copy_from_slice(&0x8000_10ffu32.to_le_bytes());
    event[24..28].copy_from_slice(&0x111u32.to_le_bytes());
    write_u64(&mut event, 48, WL + 0x38);
    write_u64(&mut event, 56, 0x0000_0067_0000_0001);
    write_u64(&mut event, 64, ENQUEUED);
    let race = Race {
        queue: &process.workqueue,
        event,
        reissued: std::cell::Cell::new(false),
    };
    process.host_context = std::ptr::from_ref(&race).cast();
    process.copy_in = Some(read_state);
    let note = UserNote::from_bytes(&event).unwrap();
    process.workqueue.apply_event(WL, note, &event).unwrap();
    let mut out = [0u8; KEVENT_QOS_SIZE];
    unsafe {
        assert!(!hm_process_pop_workloop_event(&process, out.as_mut_ptr()));
        assert!(race.reissued.get());
        assert!(hm_process_pop_workloop_event(&process, out.as_mut_ptr()));
        assert_eq!(read_u64(&out, 0), WL);
        hm_process_finish_workloop(&process, WL);
        assert!(!hm_process_pop_workloop_event(&process, out.as_mut_ptr()));
    }
}

#[test]
fn stale_redriven_workloop_request_is_dropped_when_dq_state_already_drained() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let workloop = 0x6000u64;
    let state_offset = 0x200usize;
    let state_addr = BASE + state_offset as u64;
    let pended_state: u64 = 0x0000_0020_0000_0001; // ENQUEUED | DRAIN_PENDED
    write_u64(&mut memory.0, state_offset, pended_state);

    let mut note_bytes = [0u8; KEVENT_QOS_SIZE];
    write_u64(&mut note_bytes, 0, workloop);
    note_bytes[8..10].copy_from_slice(&EVFILT_WORKLOOP.to_le_bytes());
    note_bytes[10..12].copy_from_slice(&(EV_ADD | EV_ENABLE).to_le_bytes());
    note_bytes[24..28].copy_from_slice(&0x111u32.to_le_bytes());
    write_u64(&mut note_bytes, 48, state_addr);
    write_u64(&mut note_bytes, 56, 0x0000_0037_0000_0001);
    write_u64(&mut note_bytes, 64, pended_state);
    memory.0[0..KEVENT_QOS_SIZE].copy_from_slice(&note_bytes);

    // Initial EV_ADD and pop (Worker A leases workloop).
    let mut trap = frame(BASE, 1, 0, 0, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));
    let mut out = [0u8; KEVENT_QOS_SIZE];
    assert!(unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });

    // Concurrent EV_ADD while Worker A is running sets REDRIVE.
    let mut trap2 = frame(BASE, 1, 0, 0, 0x403);
    trap2.number = 375;
    trap2.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap2));

    // Worker A drains the new item itself and clears ENQUEUED/DRAIN_PENDED,
    // then parks without EV_DELETE.
    write_u64(&mut memory.0, state_offset, 0);
    unsafe { hm_process_finish_workloop(&process, workloop) };

    // Popping must discard the stale REDRIVE instead of triggering Invalid wlh state.
    assert!(!unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });

    // Conversely, if ENQUEUED|DRAIN_PENDED remain set (even with QoS/dirty bits
    // updated), the request MUST still be delivered.
    write_u64(&mut memory.0, state_offset, pended_state);
    let mut trap3 = frame(BASE, 1, 0, 0, 0x403);
    trap3.number = 375;
    trap3.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap3));
    write_u64(&mut memory.0, state_offset, pended_state | (0x14u64 << 32));
    assert!(unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });
    assert_eq!(read_u64(&out, 0), workloop);
    unsafe { hm_process_finish_workloop(&process, workloop) };
}

#[test]
fn machport_zero_buffer_uses_stack_data_and_disables_ev_dispatch() {
    let mut memory = Memory(vec![0u8; 0x1000]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    let workloop = 0x7777u64;

    // Register EVFILT_MACHPORT exactly like libdispatch XPC listeners:
    // ext[0]=0, ext[1]=0, flags=EV_ADD|EV_ENABLE|EV_DISPATCH|EV_UDATA_SPECIFIC|EV_VANISHED (0x385),
    // fflags=MACH_RCV_MSG|MACH_RCV_LARGE|MACH_RCV_LARGE_IDENTITY|audit trailer (0x0300_000e).
    let mut note = manager_note(EV_ADD | EV_ENABLE | EV_DISPATCH | 0x0100 | EV_VANISHED, 0x0300_000e);
    note.filter = EVFILT_MACHPORT;
    note.ident = port as u64;
    write_event(&mut memory, 0, note);
    write_u64(&mut memory.0, 40, 0);
    write_u64(&mut memory.0, 48, 0);
    let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [0, 0]);

    // Enqueue two messages back-to-back into VPM inbox.
    for id in [0x7730_3074u32, 0x1000_0000u32] {
        let mut raw = vec![0u8; 24];
        raw[0..4].copy_from_slice(&0x1100u32.to_le_bytes());
        raw[4..8].copy_from_slice(&24u32.to_le_bytes());
        raw[12..16].copy_from_slice(&port.to_le_bytes());
        raw[20..24].copy_from_slice(&id.to_le_bytes());
        process.vpm_inbox.push(crate::mach_hub::DeliveredMessage {
            dest_port: port,
            bytes: raw,
            auxiliary: Vec::new(),
            ool_segments: Vec::new(),
            sender_uid: 2000,
            sender_pid: 1000,
            sender_tid: 1,
        });
    }

    let data_bottom = BASE + 0x400;
    let data_size = 0x400u64;
    let mut data_left = data_size;
    let mut event = [0u8; KEVENT_QOS_SIZE];
    assert!(unsafe {
        hm_process_pop_machport_event_with_data(
            &process,
            workloop,
            event.as_mut_ptr(),
            data_bottom,
            data_size,
            &mut data_left,
        )
    });
    // Delivered cleanly with fflags == 0, EV_VANISHED stripped, ext[0] inside stack data.
    assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 0);
    let out_flags = u16::from_le_bytes(event[10..12].try_into().unwrap());
    assert_eq!(out_flags & (EV_ADD | EV_ENABLE | EV_VANISHED), 0);
    assert_ne!(out_flags & EV_DISPATCH, 0);
    let msg_addr = read_u64(&event, 40);
    let msg_size = read_u64(&event, 48);
    assert!(msg_addr >= data_bottom && msg_addr < data_bottom + data_size);
    assert_eq!(msg_addr & 7, 0);
    assert_eq!(msg_size, 76); // 24-byte header + 52-byte audit trailer
    assert_eq!(data_left, msg_addr - data_bottom);
    let mem_off = (msg_addr - BASE) as usize;
    assert_eq!(
        u32::from_le_bytes(memory.0[mem_off + 20..mem_off + 24].try_into().unwrap()),
        0x7730_3074
    );

    // Finishing workloop must NOT immediately re-fire because EV_DISPATCH disabled the knote.
    unsafe { hm_process_finish_workloop(&process, workloop) };
    assert_eq!(unsafe { hm_process_next_machport_workloop(&process) }, 0);

    // Re-arm with EV_ENABLE (without EV_ADD), like libdispatch's WQOPS_THREAD_WORKLOOP_RETURN.
    let mut rearm = manager_note(EV_ENABLE | EV_DISPATCH | 0x0100, 0);
    rearm.filter = EVFILT_MACHPORT;
    rearm.ident = port as u64;
    write_event(&mut memory, 0, rearm);
    let mut trap2 = frame(BASE, 1, 0, 0, 0x403);
    trap2.number = 375;
    trap2.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap2));
    assert_eq!(trap2.result, [0, 0]);

    // Now the second queued message is immediately deliverable!
    assert_eq!(
        unsafe { hm_process_next_machport_workloop(&process) },
        workloop
    );
    data_left = data_size;
    assert!(unsafe {
        hm_process_pop_machport_event_with_data(
            &process,
            workloop,
            event.as_mut_ptr(),
            data_bottom,
            data_size,
            &mut data_left,
        )
    });
    assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 0);
    let msg2_addr = read_u64(&event, 40);
    let mem2_off = (msg2_addr - BASE) as usize;
    assert_eq!(
        u32::from_le_bytes(memory.0[mem2_off + 20..mem2_off + 24].try_into().unwrap()),
        0x1000_0000
    );
    unsafe { hm_process_finish_workloop(&process, workloop) };
}

#[test]
fn machport_defer_delete_and_post_move_receive_delete_follow_xnu_invariants() {
    let mut memory = Memory(vec![0u8; 0x600]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    let workloop = 0x8888u64;

    // Register EV_DISPATCH2 (EV_DISPATCH | EV_UDATA_SPECIFIC) machport knote and deliver 1 message
    // so the knote transitions to KN_DISABLED.
    let mut note = manager_note(EV_ADD | EV_ENABLE | EV_DISPATCH2, 0);
    note.filter = EVFILT_MACHPORT;
    note.ident = port as u64;
    note.udata = 0xdead_beef;
    write_event(&mut memory, 0, note);
    let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [0, 0]);

    assert_eq!(send_local_message(&process, &mut memory, port, 42), 0);
    let mut delivered = [0u8; KEVENT_QOS_SIZE];
    assert!(unsafe { hm_process_pop_machport_event(&process, workloop, delivered.as_mut_ptr()) });
    unsafe { hm_process_finish_workloop(&process, workloop) };

    // Simulate launchd transferring the receive right out via MOVE_RECEIVE before EV_DELETE.
    assert!(process.ports.revoke_receive_keep_send(port));
    assert!(!process.ports.has_receive(port));

    // First EV_DELETE without EV_ENABLE on disabled EV_DISPATCH2 knote -> EINPROGRESS (36).
    let mut del1 = manager_note(EV_DELETE | EV_DISPATCH2 | EV_RECEIPT, 0);
    del1.filter = EVFILT_MACHPORT;
    del1.ident = port as u64;
    del1.udata = 0xdead_beef;
    write_event(&mut memory, 0, del1);
    let mut trap_del1 = frame(BASE, 1, BASE + 0x100, 1, 0x403);
    trap_del1.number = 375;
    trap_del1.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap_del1));
    assert_eq!(trap_del1.result, [1, 0]);
    assert_eq!(read_u64(&memory.0, 0x120), EINPROGRESS as u64);

    // Final EV_DELETE | EV_ENABLE acknowledgement -> 0 (dropped cleanly even without receive right).
    let mut del2 = manager_note(EV_DELETE | EV_ENABLE | EV_DISPATCH2 | EV_RECEIPT, 0);
    del2.filter = EVFILT_MACHPORT;
    del2.ident = port as u64;
    del2.udata = 0xdead_beef;
    write_event(&mut memory, 0, del2);
    let mut trap_del2 = frame(BASE, 1, BASE + 0x100, 1, 0x403);
    trap_del2.number = 375;
    trap_del2.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap_del2));
    assert_eq!(trap_del2.result, [1, 0]);
    assert_eq!(read_u64(&memory.0, 0x120), 0);
}

#[test]
fn workloop_ownership_modifiers_and_zero_qos_parking_succeed() {
    let mut memory = Memory(vec![0u8; 0x400]);
    let process = process(&mut memory);
    let workloop = 0x9999u64;

    for fflags in [
        NOTE_WL_END_OWNERSHIP,
        NOTE_WL_DISCOVER_OWNER,
        NOTE_WL_UPDATE_QOS,
        NOTE_WL_SYNC_WAKE | NOTE_WL_DISCOVER_OWNER | NOTE_WL_IGNORE_ESTALE | NOTE_WL_DISCOVER_INTERMEDIATE,
    ] {
        let mut note = manager_note(EV_ADD | EV_RECEIPT, fflags);
        note.filter = EVFILT_WORKLOOP;
        note.ident = workloop;
        write_event(&mut memory, 0, note);
        let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));
        assert_eq!(read_u64(&memory.0, 0x120), 0, "fflags=0x{fflags:x} failed");
    }

    // Enqueue a workloop request with non-zero QoS, then park it via EV_ADD (no EV_ENABLE)
    // + NOTE_WL_UPDATE_QOS + qos=0 NOTE_WL_THREAD_REQUEST.
    let mut req = manager_note(EV_ADD | EV_ENABLE, NOTE_WL_THREAD_REQUEST);
    req.filter = EVFILT_WORKLOOP;
    req.ident = workloop;
    write_event(&mut memory, 0, req);
    memory.0[12..16].copy_from_slice(&0x0000_0800u32.to_le_bytes());
    let mut trap = frame(BASE, 1, 0, 0, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));

    let mut park_req =
        manager_note(EV_ADD, NOTE_WL_THREAD_REQUEST | NOTE_WL_UPDATE_QOS);
    park_req.filter = EVFILT_WORKLOOP;
    park_req.ident = workloop;
    write_event(&mut memory, 0, park_req);
    memory.0[12..16].copy_from_slice(&0u32.to_le_bytes());
    let mut trap_park = frame(BASE, 1, 0, 0, 0x403);
    trap_park.number = 375;
    trap_park.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap_park));

    let mut out = [0u8; KEVENT_QOS_SIZE];
    assert!(!unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });
}

#[test]
fn readiness_only_machport_clears_sync_peek_fflags_to_zero() {
    let mut memory = Memory(vec![0u8; 0x600]);
    let process = process(&mut memory);
    let port = process.ports.construct(0x10).unwrap();
    let workloop = 0xaaaa_u64;

    // Register readiness-only EVFILT_MACHPORT with MACH_RCV_SYNC_PEEK (0x8000), no MACH_RCV_MSG (0x2),
    // matching launchd's on-demand MachServices watcher.
    let mut note = manager_note(EV_ADD | EV_ENABLE | EV_DISPATCH2, 0x8000);
    note.filter = EVFILT_MACHPORT;
    note.ident = port as u64;
    write_event(&mut memory, 0, note);
    let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [0, 0]);

    let mut raw = vec![0u8; 24];
    raw[0..4].copy_from_slice(&0x1100u32.to_le_bytes());
    raw[4..8].copy_from_slice(&24u32.to_le_bytes());
    raw[12..16].copy_from_slice(&port.to_le_bytes());
    raw[20..24].copy_from_slice(&0x4000_02ceu32.to_le_bytes());
    process.vpm_inbox.push(crate::mach_hub::DeliveredMessage {
        dest_port: port,
        bytes: raw,
        auxiliary: Vec::new(),
        ool_segments: Vec::new(),
        sender_uid: 0,
        sender_pid: 42,
        sender_tid: 1,
    });

    let mut event = [0u8; KEVENT_QOS_SIZE];
    assert!(unsafe { hm_process_pop_machport_event(&process, workloop, event.as_mut_ptr()) });
    // Delivered event MUST clear fflags to 0 (not leave kn_sfflags=0x8000) and report port in data.
    assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 0);
    assert_eq!(read_u64(&event, 32), port as u64);
    unsafe { hm_process_finish_workloop(&process, workloop) };
}

#[test]
fn thread_request_survives_while_sync_owner_holds_workloop() {
    let mut memory = Memory(vec![0u8; 0x600]);
    let process = process(&mut memory);
    let workloop = 0xbeef_0000u64;
    let state_addr = BASE + 0x200;
    let mask = 0x0000_0060_0000_0001u64;
    let expected = 0x0000_0020_0000_0001u64;
    // Sync owner holds the queue (`lock_owner = 0x1200`), so bit 0 / ENQUEUED differ from `expected`.
    let held_state = 0x1203u64;
    memory.0[0x200..0x208].copy_from_slice(&held_state.to_le_bytes());

    let mut req = manager_note(EV_ADD | EV_ENABLE, NOTE_WL_THREAD_REQUEST | NOTE_WL_IGNORE_ESTALE);
    req.filter = EVFILT_WORKLOOP;
    req.ident = workloop;
    write_event(&mut memory, 0, req);
    memory.0[12..16].copy_from_slice(&0x0000_0800u32.to_le_bytes());
    memory.0[48..56].copy_from_slice(&state_addr.to_le_bytes());
    memory.0[56..64].copy_from_slice(&mask.to_le_bytes());
    memory.0[64..72].copy_from_slice(&expected.to_le_bytes());
    // Register without ext[1] debounce (ext[1]=0 on registration, or match expected temporarily).
    memory.0[0x200..0x208].copy_from_slice(&expected.to_le_bytes());
    let mut trap = frame(BASE, 1, 0, 0, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));

    // Now a sync owner acquires the workloop (`lock_owner != 0`) before a worker pops it.
    memory.0[0x200..0x208].copy_from_slice(&held_state.to_le_bytes());
    let mut out = [0u8; KEVENT_QOS_SIZE];
    assert!(!unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });

    // Once the sync owner releases the workloop back to `expected`, the pending request must still fire!
    memory.0[0x200..0x208].copy_from_slice(&expected.to_le_bytes());
    assert!(unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });
    assert_eq!(read_u64(&out, 0), workloop);
    unsafe { hm_process_finish_workloop(&process, workloop) };
}

#[test]
fn evfilt_proc_udata_specific_coexists_on_same_workloop_and_pid() {
    use crate::darwin::vpm_proc::{NOTE_EXEC, NOTE_EXIT};
    let mut memory = Memory(vec![0u8; 0x600]);
    let process = process(&mut memory);
    let workloop = 0x6000_0000_0000_1234u64;
    let target_pid = 42u64;

    // First registration: launchd job exit monitor (NOTE_EXIT, udata = 0x1111).
    let mut n1 = manager_note(EV_ADD | EV_ENABLE | EV_UDATA_SPECIFIC, NOTE_EXIT);
    n1.filter = EVFILT_PROC;
    n1.ident = target_pid;
    n1.udata = 0x1111;
    write_event(&mut memory, 0, n1);
    let mut t1 = frame(BASE, 1, 0, 0, 0x403);
    t1.number = 375;
    t1.arguments[0] = workloop;
    assert!(process.dispatch(&mut t1));

    // Second registration: pid/<N> sub-domain exec source (NOTE_EXEC, udata = 0x2222).
    let mut n2 = manager_note(EV_ADD | EV_ENABLE | EV_UDATA_SPECIFIC, NOTE_EXEC);
    n2.filter = EVFILT_PROC;
    n2.ident = target_pid;
    n2.udata = 0x2222;
    write_event(&mut memory, 0, n2);
    let mut t2 = frame(BASE, 1, 0, 0, 0x403);
    t2.number = 375;
    t2.arguments[0] = workloop;
    assert!(process.dispatch(&mut t2));

    // Both knotes must coexist instead of n2 clobbering n1.
    let regs = process.workqueue.proc_watches.lock().unwrap();
    let matching: Vec<(u64, u32)> = regs
        .iter()
        .filter(|r| r.workloop == workloop && r.ident == target_pid as u32)
        .map(|r| {
            let udata = u64::from_le_bytes(r.raw_event[16..24].try_into().unwrap());
            let fflags = u32::from_le_bytes(r.raw_event[24..28].try_into().unwrap());
            (udata, fflags)
        })
        .collect();
    assert_eq!(matching, vec![(0x1111, NOTE_EXIT), (0x2222, NOTE_EXEC)]);
}

#[test]
fn evfilt_write_coexists_with_evfilt_read_and_fires_on_writable_pipe() {
    extern "C" {
        fn pipe(fds: *mut i32) -> i32;
        fn close(fd: i32) -> i32;
    }
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
    let (read_fd, write_fd) = (fds[0], fds[1]);

    let mut memory = Memory(vec![0u8; 0x600]);
    let process = process(&mut memory);
    let guest_fd = process
        .files
        .insert_socket(write_fd)
        .expect("insert write fd");
    let workloop = 0x6000_0000_0000_5678u64;

    // Register EVFILT_READ and EVFILT_WRITE on the same (workloop, guest_fd, udata).
    let mut n_read = manager_note(EV_ADD | EV_ENABLE | EV_ONESHOT, 0);
    n_read.filter = EVFILT_READ;
    n_read.ident = u64::from(guest_fd);
    n_read.udata = 0xabc;
    write_event(&mut memory, 0, n_read);
    let mut t1 = frame(BASE, 1, 0, 0, 0x403);
    t1.number = 375;
    t1.arguments[0] = workloop;
    assert!(process.dispatch(&mut t1));

    let mut n_write = manager_note(EV_ADD | EV_ENABLE | EV_ONESHOT, 0);
    n_write.filter = EVFILT_WRITE;
    n_write.ident = u64::from(guest_fd);
    n_write.udata = 0xabc;
    write_event(&mut memory, 0, n_write);
    let mut t2 = frame(BASE, 1, 0, 0, 0x403);
    t2.number = 375;
    t2.arguments[0] = workloop;
    assert!(process.dispatch(&mut t2));

    // Both registrations must coexist in pty_reads.
    {
        let regs = process.workqueue.pty_reads.lock().unwrap();
        let filters: Vec<i16> = regs
            .iter()
            .filter(|r| r.workloop == workloop && r.ident == u64::from(guest_fd))
            .map(|r| reg_filter(&r.raw_event))
            .collect();
        assert_eq!(filters, vec![EVFILT_READ, EVFILT_WRITE]);
    }

    // Pop the ready EVFILT_WRITE event from the workloop.
    assert_eq!(
        process.workqueue.next_machport_workloop(&process),
        workloop
    );
    let mut out = [0u8; KEVENT_QOS_SIZE];
    assert!(process
        .workqueue
        .pop_machport(&process, workloop, out.as_mut_ptr(), 0, 0, None));
    assert_eq!(i16::from_le_bytes(out[8..10].try_into().unwrap()), EVFILT_WRITE);
    assert!(read_u64(&out, 32) > 0);

    // Deleting EVFILT_WRITE must leave EVFILT_READ intact.
    let mut del_write = manager_note(EV_DELETE, 0);
    del_write.filter = EVFILT_WRITE;
    del_write.ident = u64::from(guest_fd);
    del_write.udata = 0xabc;
    write_event(&mut memory, 0, del_write);
    let mut t3 = frame(BASE, 1, 0, 0, 0x403);
    t3.number = 375;
    t3.arguments[0] = workloop;
    assert!(process.dispatch(&mut t3));
    {
        let regs = process.workqueue.pty_reads.lock().unwrap();
        let filters: Vec<i16> = regs
            .iter()
            .filter(|r| r.workloop == workloop && r.ident == u64::from(guest_fd))
            .map(|r| reg_filter(&r.raw_event))
            .collect();
        assert_eq!(filters, vec![EVFILT_READ]);
    }

    unsafe {
        close(write_fd);
        close(read_fd);
    }
}

#[test]
fn evfilt_sock_fires_note_connected_once_on_connected_socket() {
    extern "C" {
        fn socketpair(domain: i32, ty: i32, proto: i32, sv: *mut i32) -> i32;
        fn close(fd: i32) -> i32;
    }
    #[cfg(target_os = "macos")]
    const AF_UNIX: i32 = 1;
    #[cfg(not(target_os = "macos"))]
    const AF_UNIX: i32 = 1;
    const SOCK_STREAM: i32 = 1;
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { socketpair(AF_UNIX, SOCK_STREAM, 0, fds.as_mut_ptr()) }, 0);
    let (a, b) = (fds[0], fds[1]);

    let mut memory = Memory(vec![0u8; 0x600]);
    let process = process(&mut memory);
    let guest_fd = process.files.insert_socket(a).expect("insert socket fd");
    let workloop = 0x6000_0000_0000_9abcu64;

    let mut note = manager_note(EV_ADD | EV_ENABLE | EV_UDATA_SPECIFIC, NOTE_CONNECTED);
    note.filter = EVFILT_SOCK;
    note.ident = u64::from(guest_fd);
    note.udata = 0x999;
    write_event(&mut memory, 0, note);
    let mut t1 = frame(BASE, 1, 0, 0, 0x403);
    t1.number = 375;
    t1.arguments[0] = workloop;
    assert!(process.dispatch(&mut t1));
    assert_eq!(t1.nzcv & crate::darwin::CARRY, 0);

    assert_eq!(process.workqueue.next_machport_workloop(&process), workloop);
    let mut out = [0u8; KEVENT_QOS_SIZE];
    assert!(process
        .workqueue
        .pop_machport(&process, workloop, out.as_mut_ptr(), 0, 0, None));
    assert_eq!(
        i16::from_le_bytes(out[8..10].try_into().unwrap()),
        EVFILT_SOCK
    );
    assert_eq!(
        u32::from_le_bytes(out[24..28].try_into().unwrap()),
        NOTE_CONNECTED
    );

    // Second poll must not re-fire NOTE_CONNECTED.
    assert_eq!(process.workqueue.next_machport_workloop(&process), 0);

    unsafe {
        close(a);
        close(b);
    }
}

#[test]
fn proc_watch_manager_and_workloop_retain_same_reaped_exit_independently() {
    use crate::darwin::vpm_proc::{self, NOTE_EXIT, NOTE_EXITSTATUS};
    let mut memory = Memory(vec![0u8; 0x600]);
    let process = process(&mut memory);
    let parent = Process::new(95_008, 1, 1);
    let child = 95_009u32;
    let workloop = 0x6000_0000_0000_8234;
    vpm_proc::register_process(child, parent.pid, 0, 0, "/synthetic/child");

    let mut note = manager_note(EV_ADD | EV_ENABLE, NOTE_EXIT | NOTE_EXITSTATUS);
    note.filter = EVFILT_PROC;
    note.ident = child as u64;
    note.udata = 0x1234;
    write_event(&mut memory, 0, note);
    let mut trap = frame(BASE, 1, BASE + 0x100, 1,
        u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS));
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);
    note.udata = 0x5678;
    write_event(&mut memory, 0, note);
    let mut trap = frame(BASE, 1, 0, 0, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.nzcv & crate::darwin::CARRY, 0);

    vpm_proc::mark_process_exited(child, 15);
    let mut wait = TrapFrame::default();
    wait.arguments[0] = child as u64;
    assert!(vpm_proc::dispatch_wait4(&parent, &mut wait));
    assert!(!vpm_proc::pid_exists(child));

    let mut out = [0u8; KEVENT_QOS_SIZE];
    assert!(unsafe { hm_process_pop_manager_event(&process, out.as_mut_ptr()) });
    assert_eq!(read_u64(&out, 0), child as u64);
    assert_eq!(read_u64(&out, 16), 0x1234);
    assert_eq!(u32::from_le_bytes(out[24..28].try_into().unwrap()), NOTE_EXIT | NOTE_EXITSTATUS);
    assert_eq!(read_u64(&out, 32), 15);
    unsafe { hm_process_finish_manager(&process) };
    assert!(!unsafe { hm_process_pop_manager_event(&process, out.as_mut_ptr()) });

    assert!(unsafe { hm_process_pop_machport_event(&process, workloop, out.as_mut_ptr()) });
    assert_eq!(read_u64(&out, 0), child as u64);
    assert_eq!(read_u64(&out, 16), 0x5678);
    assert_eq!(u32::from_le_bytes(out[24..28].try_into().unwrap()), NOTE_EXIT | NOTE_EXITSTATUS);
    assert_eq!(read_u64(&out, 32), 15);
    unsafe { hm_process_finish_workloop(&process, workloop) };
    assert!(!unsafe { hm_process_pop_machport_event(&process, workloop, out.as_mut_ptr()) });
}
