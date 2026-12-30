use super::*;

impl State {
    pub(super) fn matches(&self, note: UserNote) -> bool {
        self.present.load(Ordering::Acquire) && self.ident.load(Ordering::Relaxed) == note.ident
    }

    #[cfg(test)]
    pub(super) fn apply(&self, note: UserNote) -> Result<(), u32> {
        self.apply_event(0, note, &[0; KEVENT_QOS_SIZE])
    }

    pub(super) fn apply_event(
        &self,
        workloop: u64,
        note: UserNote,
        event: &[u8; KEVENT_QOS_SIZE],
    ) -> Result<(), u32> {
        if note.filter == EVFILT_WORKLOOP {
            if note.fflags & NOTE_WL_DISCOVER_INTERMEDIATE != 0 {
                return Ok(());
            }
            let command = note.fflags & NOTE_WL_COMMANDS_MASK;
            if command == NOTE_WL_SYNC_IPC
                || (command == 0
                    && note.fflags
                        & (NOTE_WL_END_OWNERSHIP
                            | NOTE_WL_DISCOVER_OWNER
                            | NOTE_WL_UPDATE_QOS
                            | NOTE_WL_IGNORE_ESTALE
                            | 0x2)
                        != 0)
                || command == 0x2
            {
                // Ownership / turnstile QoS / debounce updates without a thread request.
                return Ok(());
            }
            if command != NOTE_WL_THREAD_REQUEST {
                return Err(EINVAL);
            }
            if note.ident == 0 || note.ident > IDENT_MASK {
                return Err(EINVAL);
            }
            let qos_word = u32::from_le_bytes(event[12..16].try_into().unwrap());
            let parked_zero_qos = note.flags & EV_DELETE == 0
                && (note.flags & EV_DISABLE != 0
                    || (note.flags & EV_ENABLE == 0
                        && note.fflags & NOTE_WL_UPDATE_QOS != 0
                        && ((qos_word >> 8) & 0x3fff) == 0));
            let mut _guard = self.workloop_lock.lock().unwrap_or_else(|e| e.into_inner());
            let wl_hwm = self.workloop_hwm.load(Ordering::Acquire).min(WORKLOOP_CAPACITY);
            if note.flags & EV_DELETE != 0 || parked_zero_qos {
                for slot in &self.workloop_requests[..wl_hwm] {
                    let value = slot.load(Ordering::Acquire);
                    if value & IDENT_MASK == note.ident {
                        let replacement = if value & LEASED != 0 {
                            note.ident | LEASED
                        } else {
                            0
                        };
                        slot.store(replacement, Ordering::Release);
                    }
                }
                return Ok(());
            }
            // Serialize slot updates with pop/finish via mutex
            // so concurrent pokes never race into spurious EAGAIN or leaked LEASED slots.
            let slot = self.workloop_requests[..wl_hwm]
                .iter()
                .position(|slot| slot.load(Ordering::Acquire) & IDENT_MASK == note.ident)
                .or_else(|| {
                    self.workloop_requests
                        .iter()
                        .position(|slot| slot.load(Ordering::Acquire) == 0)
                });
            let Some(index) = slot else {
                return Err(35);
            };
            let previous = self.workloop_requests[index].load(Ordering::Acquire);
            let generation = &self.workloop_generations[index];
            generation.store(generation.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
            for (i, word) in self.workloop_events[index].iter().enumerate() {
                word.store(read_u64(event, i * 8), Ordering::Relaxed);
            }
            self.workloop_requests[index].store(
                note.ident | (previous & LEASED) | if previous & LEASED != 0 { REDRIVE } else { 0 },
                Ordering::Release,
            );
            self.workloop_hwm.fetch_max(index + 1, Ordering::Release);
            return Ok(());
        }
        if matches!(
            note.filter,
            EVFILT_READ
                | EVFILT_WRITE
                | EVFILT_SOCK
                | EVFILT_VNODE
                | EVFILT_PROC
                | EVFILT_SIGNAL
                | EVFILT_FS
                | EVFILT_MEMORYSTATUS
                | EVFILT_TIMER
        ) {
            const CONTROL_FLAGS: u16 = EV_ADD
                | EV_DELETE
                | EV_ENABLE
                | EV_DISABLE
                | EV_RECEIPT
                | 0x0010
                | 0x0020
                | 0x0080
                | 0x0100
                | 0x0200;
            let required = if matches!(
                note.filter,
                EVFILT_READ
                    | EVFILT_WRITE
                    | EVFILT_SOCK
                    | EVFILT_VNODE
                    | EVFILT_PROC
                    | EVFILT_SIGNAL
                    | EVFILT_FS
            ) {
                EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE
            } else {
                EV_ADD | EV_DELETE
            };
            if note.flags & !CONTROL_FLAGS != 0 || note.flags & required == 0 {
                return Err(EINVAL);
            }
            if matches!(note.filter, EVFILT_READ | EVFILT_WRITE | EVFILT_SOCK) {
                let mut should_wake = false;
                {
                    let mut regs = self.pty_reads.lock().unwrap_or_else(|e| e.into_inner());
                    if note.flags & EV_DELETE != 0 {
                        if let Some(idx) = regs.iter().position(|r| {
                            r.workloop == workloop
                                && r.ident == note.ident
                                && reg_filter(&r.raw_event) == note.filter
                                && udata_matches(&r.raw_event, note)
                        }) {
                            let saved_flags =
                                u16::from_le_bytes(regs[idx].raw_event[10..12].try_into().unwrap());
                            if (saved_flags & EV_DISPATCH2) == EV_DISPATCH2
                                && (note.flags & EV_ENABLE) == 0
                                && !regs[idx].enabled
                            {
                                regs[idx].defer_delete = true;
                                return Err(EINPROGRESS);
                            }
                            regs.swap_remove(idx);
                        }
                    } else if let Some(existing) = regs.iter_mut().find(|r| {
                        r.workloop == workloop
                            && r.ident == note.ident
                            && reg_filter(&r.raw_event) == note.filter
                            && udata_matches(&r.raw_event, note)
                    }) {
                        existing.raw_event = *event;
                        if note.flags & EV_ADD != 0 {
                            existing.fired_fflags = 0;
                        }
                        if note.flags & EV_DISABLE != 0 {
                            existing.enabled = false;
                        } else if note.flags & (EV_ADD | EV_ENABLE) != 0 && !existing.defer_delete {
                            existing.enabled = true;
                            should_wake = true;
                        }
                    } else if note.flags & EV_ADD != 0 {
                        let enabled = (note.flags & EV_DISABLE) == 0;
                        regs.push(PtyReadReg {
                            workloop,
                            ident: note.ident,
                            raw_event: *event,
                            enabled,
                            defer_delete: false,
                            fired_fflags: 0,
                        });
                        should_wake = enabled;
                    }
                }
                if should_wake {
                    if workloop == 0 {
                        self.dispatch_manager_message_arrived();
                    } else {
                        self.wake_workers();
                    }
                }
            } else if note.filter == EVFILT_PROC {
                let target_pid = note.ident as u32;
                let mut regs = self.proc_watches.lock().unwrap_or_else(|e| e.into_inner());
                if note.flags & EV_DELETE != 0 {
                    if let Some(idx) = regs.iter().position(|r| {
                        r.workloop == workloop
                            && r.ident == target_pid
                            && udata_matches(&r.raw_event, note)
                    }) {
                        let saved_flags =
                            u16::from_le_bytes(regs[idx].raw_event[10..12].try_into().unwrap());
                        if (saved_flags & EV_DISPATCH2) == EV_DISPATCH2
                            && (note.flags & EV_ENABLE) == 0
                            && !regs[idx].enabled
                        {
                            regs[idx].defer_delete = true;
                            return Err(EINPROGRESS);
                        }
                        regs.swap_remove(idx);
                    }
                } else if let Some(existing) = regs.iter_mut().find(|r| {
                    r.workloop == workloop
                        && r.ident == target_pid
                        && udata_matches(&r.raw_event, note)
                }) {
                    existing.raw_event = *event;
                    if note.fflags != 0 {
                        existing.fflags = note.fflags;
                    }
                    if note.flags & EV_DISABLE != 0 {
                        existing.enabled = false;
                    } else if note.flags & (EV_ADD | EV_ENABLE) != 0 && !existing.defer_delete {
                        existing.enabled = true;
                    }
                } else if note.flags & EV_ADD != 0 {
                    let (seen_execs, seen_forks, identity) =
                        crate::darwin::vpm_proc::current_proc_watch(target_pid);
                    let enabled = (note.flags & EV_DISABLE) == 0;
                    regs.push(ProcWatchReg {
                        workloop,
                        ident: target_pid,
                        fflags: note.fflags,
                        identity: identity.clone(),
                        seen_execs,
                        seen_forks,
                        delivered_exit: false,
                        raw_event: *event,
                        enabled,
                        defer_delete: false,
                    });
                    if workloop == 0 && enabled {
                        let mut ex = seen_execs;
                        let mut fk = seen_forks;
                        let mut dx = false;
                        if crate::darwin::vpm_proc::poll_proc_watch(
                            target_pid,
                            identity.as_ref(),
                            note.fflags,
                            &mut ex,
                            &mut fk,
                            &mut dx,
                        )
                        .is_some()
                        {
                            self.dispatch_manager_message_arrived();
                        }
                    }
                }
            } else if note.filter == EVFILT_SIGNAL {
                let signo = note.ident as u32;
                let mut regs = self
                    .signal_watches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if note.flags & EV_DELETE != 0 {
                    if let Some(idx) = regs.iter().position(|r| {
                        r.workloop == workloop
                            && r.signo == signo
                            && udata_matches(&r.raw_event, note)
                    }) {
                        let saved_flags =
                            u16::from_le_bytes(regs[idx].raw_event[10..12].try_into().unwrap());
                        if (saved_flags & EV_DISPATCH2) == EV_DISPATCH2
                            && (note.flags & EV_ENABLE) == 0
                            && !regs[idx].enabled
                        {
                            regs[idx].defer_delete = true;
                            return Err(EINPROGRESS);
                        }
                        regs.swap_remove(idx);
                    }
                } else if let Some(existing) = regs.iter_mut().find(|r| {
                    r.workloop == workloop
                        && r.signo == signo
                        && udata_matches(&r.raw_event, note)
                }) {
                    existing.raw_event = *event;
                    if note.flags & EV_DISABLE != 0 {
                        existing.enabled = false;
                    } else if note.flags & (EV_ADD | EV_ENABLE) != 0 && !existing.defer_delete {
                        existing.enabled = true;
                        if existing.pending_count > 0 {
                            if workloop == 0 {
                                self.dispatch_manager_message_arrived();
                            } else {
                                self.wake_workers();
                            }
                        }
                    }
                } else if note.flags & EV_ADD != 0 {
                    regs.push(SignalWatchReg {
                        workloop,
                        signo,
                        raw_event: *event,
                        enabled: (note.flags & EV_DISABLE) == 0,
                        defer_delete: false,
                        pending_count: 0,
                    });
                }
            }
            // Control knotes for dispatch sources (read/write/vnode/proc/signal/
            // memory-pressure/timer). Accept registration and soft-delete receipts
            // cleanly so libdispatch never traps with ENOTSUP.
            return Ok(());
        }
        let present = self.matches(note);
        let mut flags = note.flags;
        if flags & EV_DELETE != 0 {
            flags &= !EV_ADD;
        }
        if flags & EV_DISABLE != 0 {
            flags &= !EV_ENABLE;
        }

        if !present && flags & EV_ADD == 0 {
            return Err(ENOENT);
        }
        if present && flags & EV_DELETE != 0 {
            self.present.store(false, Ordering::Release);
            self.enabled.store(false, Ordering::Release);
            self.pending.store(false, Ordering::Release);
            self.user_triggered.store(false, Ordering::Release);
            return Ok(());
        }

        if !present {
            for (i, word) in self.manager_event.iter().enumerate() {
                word.store(read_u64(event, i * 8), Ordering::Relaxed);
            }
            self.ident.store(note.ident, Ordering::Relaxed);
            self.udata.store(note.udata, Ordering::Relaxed);
            self.fflags.store(note.fflags, Ordering::Relaxed);
            self.data.store(note.data, Ordering::Relaxed);
            self.clear.store(flags & 0x0020 != 0, Ordering::Relaxed);
            self.enabled
                .store(flags & EV_DISABLE == 0, Ordering::Release);
            self.pending.store(false, Ordering::Release);
            self.user_triggered.store(false, Ordering::Release);
            if note.fflags & NOTE_TRIGGER != 0 {
                self.user_triggered.store(true, Ordering::Release);
                self.signal_manager();
            }
            self.present.store(true, Ordering::Release);
            return Ok(());
        }

        if flags & EV_ADD != 0 {
            let prev_w1 = self.manager_event[1].load(Ordering::Relaxed).to_le_bytes();
            let prev_qos = u32::from_le_bytes(prev_w1[4..8].try_into().unwrap());
            for (i, word) in self.manager_event.iter().enumerate() {
                word.store(read_u64(event, i * 8), Ordering::Relaxed);
            }
            let new_qos = u32::from_le_bytes(event[12..16].try_into().unwrap());
            if new_qos == 0 && prev_qos != 0 {
                let mut w1 = self.manager_event[1].load(Ordering::Relaxed).to_le_bytes();
                w1[4..8].copy_from_slice(&prev_qos.to_le_bytes());
                self.manager_event[1].store(u64::from_le_bytes(w1), Ordering::Relaxed);
            }
            if note.udata != 0 {
                self.udata.store(note.udata, Ordering::Relaxed);
            }
            self.clear.store(flags & 0x0020 != 0, Ordering::Relaxed);
        }
        if note.data != 0 {
            self.data.store(note.data, Ordering::Relaxed);
        }
        let control = note.fflags & NOTE_FFCTRLMASK;
        let value = note.fflags & NOTE_FFLAGSMASK;
        let mut stored = self.fflags.load(Ordering::Relaxed);
        match control {
            NOTE_FFAND => stored &= value,
            NOTE_FFOR => stored |= value,
            NOTE_FFCOPY => stored = value,
            _ => {}
        }
        self.fflags.store(stored, Ordering::Relaxed);
        if note.fflags & NOTE_TRIGGER != 0 {
            self.user_triggered.store(true, Ordering::Release);
            self.signal_manager();
        }
        if flags & EV_ENABLE != 0 {
            self.enabled.store(true, Ordering::Release);
        } else if flags & EV_DISABLE != 0 {
            self.enabled.store(false, Ordering::Release);
        }
        Ok(())
    }
}
