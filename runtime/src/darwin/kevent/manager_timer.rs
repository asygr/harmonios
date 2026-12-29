use super::*;

impl State {
    pub(super) fn signal_manager(&self) {
        self.manager_epoch.fetch_add(1, Ordering::AcqRel);
        self.pending.store(true, Ordering::Release);
    }

    pub(crate) fn dispatch_manager_message_arrived(&self) {
        if self.present.load(Ordering::Acquire) && self.enabled.load(Ordering::Acquire) {
            self.signal_manager();
            self.wake_workers();
        }
    }

    pub(in crate::darwin) fn dispatch_manager_message_consumed(&self, queue_drained: bool) {
        if queue_drained && !self.user_triggered.load(Ordering::Acquire) {
            self.pending.store(false, Ordering::Release);
        }
    }

    pub(super) fn apply_timer(&self, process: &Process, event: &[u8; KEVENT_QOS_SIZE]) -> Result<(), u32> {
        let note = UserNote::from_bytes(event).ok_or(ENOTSUP)?;
        let timer_hwm = self.timer_hwm.load(Ordering::Acquire).min(TIMER_CAPACITY);
        let existing = self.timers[..timer_hwm].iter().position(|timer| {
            timer.state.load(Ordering::Acquire) & TIMER_USED != 0
                && timer.ident.load(Ordering::Acquire) == note.ident
        });
        let Some(index) = existing.or_else(|| {
            (note.flags & EV_ADD != 0)
                .then(|| {
                    self.timers
                        .iter()
                        .position(|timer| timer.state.load(Ordering::Acquire) & TIMER_USED == 0)
                })
                .flatten()
        }) else {
            return Err(if note.flags & EV_ADD != 0 && note.flags & EV_DELETE == 0 {
                28
            } else {
                ENOENT
            });
        };
        let timer = &self.timers[index];
        if note.flags & EV_DELETE != 0 {
            timer.state.store(0, Ordering::Release);
            return Ok(());
        }
        if note.flags & EV_ADD != 0 && note.data > i64::MAX as u64 {
            return Err(EINVAL);
        }
        let interval = scale_interval(note.data as i64, note.fflags & !NOTE_ABSOLUTE)?;
        const WALL_EPOCH_MIN_NS: u64 = 1_000_000_000_000_000_000;
        let is_mach_clock = (note.fflags & NOTE_MACHTIME != 0)
            || (note.fflags & NOTE_MACH_CONTINUOUS_TIME != 0 && interval < WALL_EPOCH_MIN_NS);
        let wall_absolute = note.fflags & NOTE_ABSOLUTE != 0 && !is_mach_clock;
        let now = clock_now(process)?;
        let deadline = if wall_absolute {
            let wall_now_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            now.saturating_add(interval.saturating_sub(wall_now_ns))
        } else if note.fflags & NOTE_ABSOLUTE != 0 {
            interval
        } else if note.flags & EV_ADD != 0 {
            now.saturating_add(interval)
        } else {
            timer.deadline_ns.load(Ordering::Acquire)
        };
        timer.ident.store(note.ident, Ordering::Relaxed);
        timer.flags.store(u32::from(note.flags), Ordering::Relaxed);
        timer.fflags.store(note.fflags, Ordering::Relaxed);
        timer.interval_ns.store(interval, Ordering::Relaxed);
        timer.deadline_ns.store(deadline, Ordering::Relaxed);
        for (index, word) in timer.raw.iter().enumerate() {
            word.store(read_u64(event, index * 8), Ordering::Relaxed);
        }
        let mut state = TIMER_USED;
        if note.flags & EV_DISABLE == 0 {
            state |= TIMER_ENABLED;
        }
        if note.flags & EV_ONESHOT != 0 || note.fflags & NOTE_ABSOLUTE != 0 {
            state |= TIMER_ONESHOT;
        }
        timer.state.store(state, Ordering::Release);
        self.timer_hwm.fetch_max(index + 1, Ordering::Release);
        Ok(())
    }

    pub(super) fn pop_timer(&self, process: &Process, output: *mut u8) -> bool {
        // EVFILT_TIMER upcalls run on libdispatch's singleton _dispatch_mgr_q
        // just like EVFILT_USER manager events. Serialize both with
        // manager_leased so two workers never contend on _dispatch_mgr_q
        // ("BUG IN LIBDISPATCH: Locking the manager should not fail").
        if self.manager_leased.load(Ordering::Acquire) {
            return false;
        }
        let timer_hwm = self.timer_hwm.load(Ordering::Acquire).min(TIMER_CAPACITY);
        if timer_hwm == 0 {
            return false;
        }
        let Ok(now) = clock_now(process) else {
            return false;
        };
        for timer in &self.timers[..timer_hwm] {
            let state = timer.state.load(Ordering::Acquire);
            if state & (TIMER_USED | TIMER_ENABLED) != TIMER_USED | TIMER_ENABLED {
                continue;
            }
            let deadline = timer.deadline_ns.load(Ordering::Acquire);
            if deadline > now {
                continue;
            }
            if self
                .manager_leased
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return false;
            }
            let interval = timer.interval_ns.load(Ordering::Acquire);
            let expirations = (now - deadline).checked_div(interval).map_or(1, |q| q + 1);
            let mut bytes = [0u8; KEVENT_QOS_SIZE];
            for (index, word) in timer.raw.iter().enumerate() {
                write_u64(&mut bytes, index * 8, word.load(Ordering::Relaxed));
            }
            write_u64(&mut bytes, 32, expirations);
            let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                & !(EV_ADD | EV_DELETE | EV_RECEIPT);
            bytes[10..12].copy_from_slice(&flags.to_le_bytes());
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
            if state & TIMER_ONESHOT != 0 {
                timer.state.store(0, Ordering::Release);
            } else {
                timer.deadline_ns.store(
                    next_repeating_deadline(deadline, interval, now),
                    Ordering::Release,
                );
            }
            return true;
        }
        false
    }

    pub(super) fn next_manager(&self) -> bool {
        self.present.load(Ordering::Acquire)
            && self.enabled.load(Ordering::Acquire)
            && self.pending.load(Ordering::Acquire)
            && !self.manager_leased.load(Ordering::Acquire)
    }

    pub(super) fn pop_manager(&self, output: *mut u8) -> bool {
        let lease_epoch = self.manager_epoch.load(Ordering::Acquire);
        if !self.next_manager()
            || self
                .manager_leased
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }
        if !self.present.load(Ordering::Acquire)
            || !self.enabled.load(Ordering::Acquire)
            || !self.pending.load(Ordering::Acquire)
        {
            self.manager_leased.store(false, Ordering::Release);
            return false;
        }
        self.manager_lease_epoch
            .store(lease_epoch, Ordering::Release);
        let mut bytes = [0u8; KEVENT_QOS_SIZE];
        for (i, word) in self.manager_event.iter().enumerate() {
            write_u64(&mut bytes, i * 8, word.load(Ordering::Relaxed));
        }
        write_u64(&mut bytes, 0, self.ident.load(Ordering::Acquire));
        bytes[8..10].copy_from_slice(&EVFILT_USER.to_le_bytes());
        let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
            & !(EV_ADD | EV_DELETE | EV_RECEIPT | EV_DISABLE);
        bytes[10..12].copy_from_slice(&flags.to_le_bytes());
        write_u64(&mut bytes, 16, self.udata.load(Ordering::Acquire));
        let fflags = self.fflags.load(Ordering::Acquire) & !NOTE_FFCTRLMASK;
        bytes[24..28].copy_from_slice(&fflags.to_le_bytes());
        write_u64(&mut bytes, 32, self.data.load(Ordering::Acquire));
        if self.clear.load(Ordering::Acquire) {
            self.user_triggered.store(false, Ordering::Release);
            self.pending.store(false, Ordering::Release);
        } else {
            self.user_triggered.store(false, Ordering::Release);
        }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
        true
    }

    pub(super) fn finish_manager(&self) {
        // A trigger published while this upcall was leased belongs to the next
        // drain. Clear only the generation consumed by this upcall.
        let redrive = self.manager_epoch.load(Ordering::Acquire)
            != self.manager_lease_epoch.load(Ordering::Acquire);
        self.pending.store(redrive, Ordering::Release);
        self.manager_leased.store(false, Ordering::Release);
    }

    pub(super) fn finish_timer(&self) {
        self.manager_leased.store(false, Ordering::Release);
    }

}
