use super::super::abi::Errno;
use super::super::{sysctl, xpc, Process, TrapFrame};
use super::ffi::notify_c_kill;
use super::{
    asid_of_pid, kernel, make_persona_record, mark_process_exited, persona_id_of, persona_of_pid,
    persona_type_of, AuditSession, PersonaState, VpmCred, VpmProcEntry, ASSUMED_IDENTITY,
    AUTH_ID_NONE, PERSONA_INFO_SIZE, PERSONA_SYSTEM_ID,
};
use std::sync::atomic::Ordering;

// ============================================================================
// Guest Memory Copy Helpers
// ============================================================================

pub(super) fn copy_in_bytes(process: &Process, addr: u64, out: &mut [u8]) -> Result<(), Errno> {
    if addr == 0 {
        return Err(Errno::Efault);
    }
    let read = process.copy_in.ok_or(Errno::Efault)?;
    let rc = unsafe { read(process.host_context, addr, out.as_mut_ptr(), out.len()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Errno::Efault)
    }
}

pub(super) fn copy_out_bytes(process: &Process, addr: u64, src: &[u8]) -> Result<(), Errno> {
    if addr == 0 {
        return Err(Errno::Efault);
    }
    let write = process.copy_out.ok_or(Errno::Efault)?;
    let rc = unsafe { write(process.host_context, addr, src.as_ptr(), src.len()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Errno::Efault)
    }
}

pub(crate) fn copy_in_cstring(
    process: &Process,
    addr: u64,
    max_len: usize,
) -> Result<String, Errno> {
    if addr == 0 {
        return Err(Errno::Efault);
    }
    let read = process.copy_in.ok_or(Errno::Efault)?;
    let mut out = Vec::with_capacity(64);
    let mut scratch = [0u8; 256];
    let mut copied = 0usize;
    while copied < max_len {
        let cur = addr.wrapping_add(copied as u64);
        let page_rem = (4096 - (cur & 4095) as usize).max(1);
        let chunk = page_rem.min(scratch.len()).min(max_len - copied);
        let rc = unsafe { read(process.host_context, cur, scratch.as_mut_ptr(), chunk) };
        if rc != 0 {
            if chunk == 1 {
                return Err(Errno::Efault);
            }
            while copied < max_len {
                let byte_addr = addr.wrapping_add(copied as u64);
                let mut byte = 0u8;
                if unsafe { read(process.host_context, byte_addr, &mut byte, 1) } != 0 {
                    return Err(Errno::Efault);
                }
                if byte == 0 {
                    return Ok(String::from_utf8_lossy(&out).into_owned());
                }
                out.push(byte);
                copied += 1;
            }
            return Err(Errno::Enametoolong);
        }
        if let Some(rel) = scratch[..chunk].iter().position(|&b| b == 0) {
            out.extend_from_slice(&scratch[..rel]);
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
        out.extend_from_slice(&scratch[..chunk]);
        copied += chunk;
    }
    Err(Errno::Enametoolong)
}

pub(super) fn copy_in_string_array(process: &Process, arr_ptr: u64, max_items: usize) -> Result<Vec<String>, Errno> {
    if arr_ptr == 0 {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for i in 0..max_items {
        let mut ptr_buf = [0u8; 8];
        copy_in_bytes(process, arr_ptr + (i as u64) * 8, &mut ptr_buf)?;
        let str_ptr = u64::from_le_bytes(ptr_buf);
        if str_ptr == 0 {
            break;
        }
        items.push(copy_in_cstring(process, str_ptr, 4096)?);
    }
    Ok(items)
}

// ============================================================================
// Syscall Implementations
// ============================================================================

pub fn dispatch_setcred(process: &Process, frame: &mut TrapFrame, syscall_num: i32) -> bool {
    const SYS_SETREUID: i32 = 126;
    const SYS_SETREGID: i32 = 127;
    const SYS_SETGID: i32 = 181;
    const SYS_SETEGID: i32 = 182;
    let a0 = frame.arguments[0] as u32;
    let a1 = frame.arguments[1] as u32;
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = t.procs.entry(process.pid).or_insert_with(|| {
        let init = if process.pid == 1 {
            VpmCred::root()
        } else {
            VpmCred::mobile()
        };
        VpmProcEntry::new(process.pid, process.parent_pid, init, "guest")
    });
    let is_gid = matches!(syscall_num, SYS_SETGID | SYS_SETEGID | SYS_SETREGID);
    let is_root = entry.cred.euid == 0;
    let (r, e, sv) = if is_gid {
        (&mut entry.cred.rgid, &mut entry.cred.egid, &mut entry.cred.svgid)
    } else {
        (&mut entry.cred.ruid, &mut entry.cred.euid, &mut entry.cred.svuid)
    };
    let allowed = |v: u32, cur_r: u32, cur_sv: u32| is_root || v == cur_r || v == cur_sv;
    match syscall_num {
        SYS_SETREUID | SYS_SETREGID => {
            // setreuid / setregid
            if (a0 != u32::MAX && !allowed(a0, *r, *sv))
                || (a1 != u32::MAX && !allowed(a1, *r, *sv))
            {
                return process.complete_bsd_errno(frame, Errno::Eperm);
            }
            let old_r = *r;
            if a0 != u32::MAX {
                *r = a0;
            }
            if a1 != u32::MAX {
                *e = a1;
            }
            if a0 != u32::MAX || (a1 != u32::MAX && a1 != old_r) {
                *sv = *e;
            }
        }
        182 | 183 => {
            // setegid / seteuid
            if !allowed(a0, *r, *sv) {
                return process.complete_bsd_errno(frame, Errno::Eperm);
            }
            *e = a0;
        }
        23 | 181 => {
            // setuid / setgid
            if !allowed(a0, *r, *sv) {
                return process.complete_bsd_errno(frame, Errno::Eperm);
            }
            if is_root {
                *r = a0;
                *e = a0;
                *sv = a0;
            } else {
                *e = a0;
            }
        }
        _ => {}
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_settid(process: &Process, frame: &mut TrapFrame, with_pid: bool) -> bool {
    let my_cred = {
        let t = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        t.procs
            .get(&process.pid)
            .map(|e| e.cred)
            .unwrap_or_else(|| {
                if process.pid == 1 {
                    VpmCred::root()
                } else {
                    VpmCred::mobile()
                }
            })
    };
    if my_cred.euid != 0 {
        return process.complete_bsd_errno(frame, Errno::Eperm);
    }
    let (uid, gid) = if with_pid {
        let target_pid = frame.arguments[0] as u32;
        let assume = frame.arguments[1];
        if assume == 0 {
            (AUTH_ID_NONE, AUTH_ID_NONE)
        } else {
            let t = kernel()
                .proc_table
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(other) = t.procs.get(&target_pid) else {
                return process.complete_bsd_errno(frame, Errno::Esrch);
            };
            (other.cred.euid, other.cred.egid)
        }
    } else {
        (frame.arguments[0] as u32, frame.arguments[1] as u32)
    };

    if uid == AUTH_ID_NONE {
        let was_assumed = ASSUMED_IDENTITY.with(|c| {
            let cur = c.get();
            if cur.is_some_and(|(p, _)| p == process.pid) {
                c.set(None);
                true
            } else {
                false
            }
        });
        return if was_assumed {
            process.complete_bsd_ok(frame, 0)
        } else {
            process.complete_bsd_errno(frame, Errno::Eperm)
        };
    }

    let ok = ASSUMED_IDENTITY.with(|c| {
        if c.get().is_some_and(|(p, _)| p == process.pid) {
            return false;
        }
        c.set(Some((
            process.pid,
            VpmCred {
                ruid: uid,
                euid: uid,
                svuid: uid,
                rgid: gid,
                egid: gid,
                svgid: gid,
            },
        )));
        true
    });
    if ok {
        process.complete_bsd_ok(frame, 0)
    } else {
        process.complete_bsd_errno(frame, Errno::Eperm)
    }
}

pub fn assumed_thread_ids(process: &Process) -> Option<(u32, u32)> {
    ASSUMED_IDENTITY.with(|c| {
        c.get()
            .filter(|(p, _)| *p == process.pid)
            .map(|(_, cr)| (cr.ruid, cr.rgid))
    })
}

#[cfg(unix)]
fn personas_ipc_path() -> Option<std::path::PathBuf> {
    crate::mach_hub::hub_sock_path()
        .and_then(|sock| sock.parent().map(|dir| dir.join("personas.bin")))
}

#[cfg(unix)]
fn sync_personas_from_ipc(table: &mut PersonaState) {
    static LAST_SYNC_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if table.entries.len() >= 2 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let prev = LAST_SYNC_NS.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < 2_000_000_000 {
            return;
        }
        LAST_SYNC_NS.store(now, Ordering::Relaxed);
    }
    let Some(path) = personas_ipc_path() else {
        return;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    if bytes.len() < 4 || (bytes.len() - 4) % PERSONA_INFO_SIZE != 0 {
        return;
    }
    table.next_id = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    table.entries.clear();
    for chunk in bytes[4..].chunks_exact(PERSONA_INFO_SIZE) {
        let mut rec = [0u8; PERSONA_INFO_SIZE];
        rec.copy_from_slice(chunk);
        table.entries.push(rec);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    LAST_SYNC_NS.store(now, Ordering::Relaxed);
}

#[cfg(unix)]
fn persist_personas_to_ipc(table: &PersonaState) {
    let Some(path) = personas_ipc_path() else {
        return;
    };
    let mut buf = Vec::with_capacity(4 + table.entries.len() * PERSONA_INFO_SIZE);
    buf.extend_from_slice(&table.next_id.to_le_bytes());
    for rec in &table.entries {
        buf.extend_from_slice(rec);
    }
    let tmp = path.with_extension(format!("bin.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, &buf).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub fn dispatch_persona(process: &Process, frame: &mut TrapFrame) -> bool {
    // persona(operation, flags, kpersona_info *info, uid_t *id, size_t *idlen, char *path)
    let op = frame.arguments[0] as u32;
    let info_ptr = frame.arguments[2];
    let id_ptr = frame.arguments[3];
    let idlen_ptr = frame.arguments[4];

    let mut about_pid = process.pid;
    if op == 6 && id_ptr != 0 {
        let mut buf = [0u8; 4];
        if copy_in_bytes(process, id_ptr, &mut buf).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
        about_pid = u32::from_le_bytes(buf);
    } else if op == 10 && id_ptr != 0 {
        let mut buf = [0u8; 4];
        if copy_in_bytes(process, id_ptr + 20, &mut buf).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
        about_pid = u32::from_le_bytes(buf);
    }
    let current_persona = persona_of_pid(about_pid);

    // Identity is loaded after kernel creation. tvOS usermanagerd allocates
    // all personas itself, including the system persona.
    let mut state = kernel().personas.lock().unwrap_or_else(|e| e.into_inner());
    let table = state.get_or_insert_with(|| {
        if sysctl::tv_guest().is_some() {
            PersonaState { next_id: 0, entries: Vec::new() }
        } else {
            PersonaState::default()
        }
    });
    #[cfg(unix)]
    sync_personas_from_ipc(table);
    // watchOS launchd spawns daemons without an explicit persona, yet system
    // daemons (containermanagerd, lsd, backboardd, pkd, bluetoothd) query the
    // caller's persona and abort on ESRCH. 
    if sysctl::is_watchos()
        && !table.entries.iter().any(|e| persona_id_of(e) == PERSONA_SYSTEM_ID)
    {
        table
            .entries
            .push(make_persona_record(PERSONA_SYSTEM_ID, 4, 0, "system"));
    }
    match op {
        1 | 2 => {
            // PERSONA_OP_ALLOC / PALLOC
            if info_ptr == 0 || table.entries.len() >= 64 {
                return process.complete_bsd_errno(frame, Errno::Einval);
            }
            let mut info = [0u8; PERSONA_INFO_SIZE];
            if copy_in_bytes(process, info_ptr, &mut info).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let mut id = u32::from_le_bytes(info[4..8].try_into().unwrap());
            if id == 0 || id == u32::MAX {
                id = 1000 + table.next_id;
                table.next_id += 1;
            }
            info[4..8].copy_from_slice(&id.to_le_bytes());
            table.entries.push(info);
            #[cfg(unix)]
            persist_personas_to_ipc(table);
            if id_ptr != 0 && copy_out_bytes(process, id_ptr, &id.to_le_bytes()).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        3 => {
            // PERSONA_OP_DEALLOC
            let mut id_buf = [0u8; 4];
            if id_ptr != 0 && copy_in_bytes(process, id_ptr, &mut id_buf).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let id = u32::from_le_bytes(id_buf);
            if let Some(pos) = table.entries.iter().position(|e| persona_id_of(e) == id) {
                table.entries.remove(pos);
                #[cfg(unix)]
                persist_personas_to_ipc(table);
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        4 | 6 | 10 => {
            // GET / PIDINFO / PIDINFO_AUDIT
            if let Some(rec) = table
                .entries
                .iter()
                .find(|e| persona_id_of(e) == current_persona)
            {
                if op == 4 && id_ptr != 0 {
                    if copy_out_bytes(process, id_ptr, &current_persona.to_le_bytes()).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                } else if op != 4 && info_ptr != 0 && copy_out_bytes(process, info_ptr, rec).is_err()
                {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        5 => {
            // INFO
            let mut id = 0u32;
            if id_ptr != 0 {
                let mut buf = [0u8; 4];
                if copy_in_bytes(process, id_ptr, &mut buf).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                id = u32::from_le_bytes(buf);
            }
            if id == 0 {
                id = current_persona;
            }
            if let Some(rec) = table.entries.iter().find(|e| persona_id_of(e) == id) {
                if info_ptr != 0 && copy_out_bytes(process, info_ptr, rec).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        7 | 9 => {
            // FIND / FIND_BY_TYPE
            let mut want_type = -1i32;
            if op == 9 && info_ptr != 0 {
                let mut buf = [0u8; 4];
                if copy_in_bytes(process, info_ptr + 8, &mut buf).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                want_type = i32::from_le_bytes(buf);
            }
            let mut cap = 0u64;
            if idlen_ptr != 0 {
                let mut buf = [0u8; 8];
                if copy_in_bytes(process, idlen_ptr, &mut buf).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                cap = u64::from_le_bytes(buf);
            }
            let mut found = 0u64;
            for rec in &table.entries {
                if op == 9 && persona_type_of(rec) != want_type {
                    continue;
                }
                if id_ptr != 0 && found < cap {
                    let pid_val = persona_id_of(rec);
                    if copy_out_bytes(process, id_ptr + found * 4, &pid_val.to_le_bytes()).is_err()
                    {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                }
                found += 1;
            }
            if idlen_ptr != 0 && copy_out_bytes(process, idlen_ptr, &found.to_le_bytes()).is_err()
            {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        _ => process.complete_bsd_errno(frame, Errno::Enotsup),
    }
}

pub fn dispatch_audit(process: &Process, frame: &mut TrapFrame, syscall_num: i32) -> bool {
    let write_audit_addr = |s: &AuditSession, dst: &mut [u8]| {
        dst.fill(0);
        let len = dst.len();
        if len >= 4 {
            dst[0..4].copy_from_slice(&s.auid.to_le_bytes());
        }
        if len >= 12 {
            dst[4..8].copy_from_slice(&s.mask_s.to_le_bytes());
            dst[8..12].copy_from_slice(&s.mask_f.to_le_bytes());
        }
        if len >= 36 {
            dst[12..36].copy_from_slice(&s.termid);
        }
        if len >= 40 {
            dst[36..40].copy_from_slice(&s.asid.to_le_bytes());
        }
        if len >= 48 {
            dst[40..48].copy_from_slice(&s.flags.to_le_bytes());
        }
    };

    match syscall_num {
        351 => {
            // auditon(cmd, data, length)
            let cmd = frame.arguments[0] as i32;
            let data_ptr = frame.arguments[1];
            let len = (frame.arguments[2] as usize).min(256);
            let mut audits = kernel().audits.lock().unwrap_or_else(|e| e.into_inner());
            let my_asid = asid_of_pid(process.pid);
            match cmd {
                32 => {
                    // A_GETSINFO_ADDR
                    if data_ptr == 0 || len < 48 {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    }
                    let mut buf = vec![0u8; len];
                    if copy_in_bytes(process, data_ptr, &mut buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    let req = i32::from_le_bytes(buf[36..40].try_into().unwrap());
                    let target = if req != 0 { req } else { my_asid };
                    let Some(s) = audits.sessions.get(&target) else {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    };
                    write_audit_addr(s, &mut buf);
                    if copy_out_bytes(process, data_ptr, &buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    process.complete_bsd_ok(frame, 0)
                }
                39 => {
                    // A_GETSFLAGS
                    if data_ptr == 0 || len < 8 {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    }
                    let fl = audits.sessions.get(&my_asid).map(|s| s.flags).unwrap_or(0);
                    if copy_out_bytes(process, data_ptr, &fl.to_le_bytes()).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    process.complete_bsd_ok(frame, 0)
                }
                40 => {
                    // A_SETSFLAGS
                    if data_ptr == 0 || len < 8 {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    }
                    let mut buf = [0u8; 8];
                    if copy_in_bytes(process, data_ptr, &mut buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    let fl = u64::from_le_bytes(buf);
                    let entry = audits.sessions.entry(my_asid).or_insert(AuditSession {
                        asid: my_asid,
                        auid: -1,
                        mask_s: 0,
                        mask_f: 0,
                        termid: [0u8; 24],
                        flags: 0,
                    });
                    entry.flags = fl;
                    process.complete_bsd_ok(frame, 0)
                }
                28 => {
                    // A_GETPINFO_ADDR
                    if data_ptr == 0 || len < 44 {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    }
                    let mut buf = vec![0u8; len];
                    if copy_in_bytes(process, data_ptr, &mut buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    let pid = u32::from_le_bytes(buf[0..4].try_into().unwrap());
                    let id = asid_of_pid(pid);
                    let Some(s) = audits.sessions.get(&id) else {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    };
                    write_audit_addr(s, &mut buf[4..]);
                    if copy_out_bytes(process, data_ptr, &buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    process.complete_bsd_ok(frame, 0)
                }
                _ => process.complete_bsd_ok(frame, 0),
            }
        }
        357 => {
            // getaudit_addr(auditinfo_addr_t *, int length)
            let ptr = frame.arguments[0];
            let len = (frame.arguments[1] as usize).min(256);
            if ptr != 0 && len > 0 {
                let audits = kernel().audits.lock().unwrap_or_else(|e| e.into_inner());
                let my_asid = asid_of_pid(process.pid);
                let mut buf = vec![0u8; len];
                if let Some(s) = audits.sessions.get(&my_asid) {
                    write_audit_addr(s, &mut buf);
                } else if len >= 40 {
                    buf[36..40].copy_from_slice(&my_asid.to_le_bytes());
                }
                if copy_out_bytes(process, ptr, &buf).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
            }
            process.complete_bsd_ok(frame, 0)
        }
        358 => {
            // setaudit_addr(const auditinfo_addr_t *, int length)
            let ptr = frame.arguments[0];
            let len = frame.arguments[1] as usize;
            if ptr == 0 || len < 48 {
                return process.complete_bsd_errno(frame, Errno::Einval);
            }
            let mut src = [0u8; 48];
            if copy_in_bytes(process, ptr, &mut src).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let auid = i32::from_le_bytes(src[0..4].try_into().unwrap());
            let ms = u32::from_le_bytes(src[4..8].try_into().unwrap());
            let mf = u32::from_le_bytes(src[8..12].try_into().unwrap());
            let req_asid = i32::from_le_bytes(src[36..40].try_into().unwrap());
            let flags = u64::from_le_bytes(src[40..48].try_into().unwrap());
            let mut termid = [0u8; 24];
            termid.copy_from_slice(&src[12..36]);

            let new_asid = {
                let mut audits = kernel().audits.lock().unwrap_or_else(|e| e.into_inner());
                let assigned = if req_asid == -1 {
                    let v = audits.next_asid;
                    audits.next_asid += 1;
                    v
                } else if req_asid == 0 {
                    asid_of_pid(process.pid)
                } else {
                    req_asid
                };
                audits.sessions.insert(
                    assigned,
                    AuditSession {
                        asid: assigned,
                        auid,
                        mask_s: ms,
                        mask_f: mf,
                        termid,
                        flags,
                    },
                );
                assigned
            };
            let mut t = kernel()
                .proc_table
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(e) = t.procs.get_mut(&process.pid) {
                e.asid = new_asid;
            }
            process.complete_bsd_ok(frame, 0)
        }
        428 => {
            // audit_session_self() -> mach_port_name_t
            let port = process.ports.construct_send().unwrap_or(0);
            process.complete_bsd_ok(frame, u64::from(port))
        }
        429 => {
            // audit_session_join(port) -> au_asid_t
            process.complete_bsd_ok(frame, asid_of_pid(process.pid) as u64)
        }
        432 => {
            // audit_session_port(asid, port_out*)
            let out_ptr = frame.arguments[1];
            if out_ptr == 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let port = process.ports.construct_send().unwrap_or(0);
            if copy_out_bytes(process, out_ptr, &port.to_le_bytes()).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        _ => process.complete_bsd_errno(frame, Errno::Enotsup),
    }
}

pub(crate) fn suspend_resume(target_pid: u32, suspend: bool) -> Result<(), Errno> {
    let k = kernel();
    let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = t.procs.get_mut(&target_pid) else {
        return Err(Errno::Esrch);
    };
    if entry.exited {
        return Err(Errno::Esrch);
    }
    if suspend {
        entry.suspend_count = entry.suspend_count.saturating_add(1);
    } else if entry.suspend_count > 0 {
        entry.suspend_count -= 1;
        if entry.suspend_count == 0 {
            k.proc_cv.notify_all();
        }
    }
    Ok(())
}

pub fn dispatch_pid_suspend_resume(process: &Process, frame: &mut TrapFrame, suspend: bool) -> bool {
    let target_pid = frame.arguments[0] as u32;
    match suspend_resume(target_pid, suspend) {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_errno(frame, e),
    }
}

pub fn dispatch_session_pgrp(process: &Process, frame: &mut TrapFrame, syscall_num: i32) -> bool {
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match syscall_num {
        147 => {
            // setsid()
            let entry = t.procs.entry(process.pid).or_insert_with(|| {
                VpmProcEntry::new(process.pid, process.parent_pid, VpmCred::mobile(), "guest")
            });
            entry.sid = process.pid;
            entry.pgid = process.pid;
            process.complete_bsd_ok(frame, u64::from(process.pid))
        }
        310 => {
            // getsid(pid)
            let req = frame.arguments[0] as i32;
            if req < 0 {
                return process.complete_bsd_errno(frame, Errno::Einval);
            }
            let target = if req == 0 { process.pid } else { req as u32 };
            if let Some(e) = t.procs.get(&target).filter(|e| !e.exited) {
                process.complete_bsd_ok(frame, u64::from(e.sid.max(1)))
            } else if target == process.pid {
                process.complete_bsd_ok(frame, u64::from(process.pid))
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        81 | 151 => {
            // getpgrp() / getpgid(pid)
            let target = if syscall_num == 81 || frame.arguments[0] == 0 {
                process.pid
            } else {
                frame.arguments[0] as u32
            };
            if let Some(e) = t.procs.get(&target).filter(|e| !e.exited) {
                process.complete_bsd_ok(frame, u64::from(e.pgid.max(1)))
            } else if target == process.pid {
                process.complete_bsd_ok(frame, u64::from(process.pid))
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        82 => {
            // setpgid(pid, pgid)
            let req_pid = frame.arguments[0] as i32;
            let req_pgid = frame.arguments[1] as i32;
            if req_pid < 0 || req_pgid < 0 {
                return process.complete_bsd_errno(frame, Errno::Einval);
            }
            let target = if req_pid == 0 {
                process.pid
            } else {
                req_pid as u32
            };
            let new_pgid = if req_pgid == 0 {
                target
            } else {
                req_pgid as u32
            };
            if let Some(e) = t.procs.get_mut(&target).filter(|e| !e.exited) {
                e.pgid = new_pgid;
                process.complete_bsd_ok(frame, 0)
            } else if target == process.pid {
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        _ => process.complete_bsd_errno(frame, Errno::Einval),
    }
}

pub fn dispatch_coalition(process: &Process, frame: &mut TrapFrame) -> bool {
    // coalition(operation, uint64_t *cid, flags)
    let op = frame.arguments[0];
    let cid_ptr = frame.arguments[1];
    if op == 1 && cid_ptr != 0 {
        let id = kernel().next_coalition.fetch_add(1, Ordering::Relaxed);
        if copy_out_bytes(process, cid_ptr, &id.to_le_bytes()).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn alloc_sandbox_extension_handle() -> i64 {
    kernel().next_sandbox_ext.fetch_add(1, Ordering::Relaxed) as i64
}

pub fn dispatch_gethostuuid(process: &Process, frame: &mut TrapFrame) -> bool {
    const UUID: [u8; 16] = [
        0x6B, 0x0E, 0x3C, 0x9A, 0x1D, 0x27, 0x4F, 0x2A, 0x9C, 0x11, 0xD2, 0x7A, 0x00, 0x00, 0x00,
        0x01,
    ];
    if copy_out_bytes(process, frame.arguments[0], &UUID).is_err() {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_memorystatus_get_level(process: &Process, frame: &mut TrapFrame) -> bool {
    let ptr = frame.arguments[0];
    if ptr != 0 {
        let level: i32 = sysctl::host_memory_pressure_snapshot().memorystatus_level;
        if copy_out_bytes(process, ptr, &level.to_le_bytes()).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_csrctl(process: &Process, frame: &mut TrapFrame) -> bool {
    let op = frame.arguments[0];
    let out_ptr = frame.arguments[1];
    let size = frame.arguments[2];
    if op == 1 && out_ptr != 0 && size >= 4 {
        if copy_out_bytes(process, out_ptr, &0u32.to_le_bytes()).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
        process.complete_bsd_ok(frame, 0)
    } else {
        process.complete_bsd_errno(frame, Errno::Eperm)
    }
}

pub fn dispatch_fsctl(process: &Process, frame: &mut TrapFrame) -> bool {
    let req = frame.arguments[1] as u32;
    let data_ptr = frame.arguments[2];
    let len = ((req >> 16) & 0x1fff) as usize;
    if (req & 0x4000_0000) != 0 && data_ptr != 0 && len > 0 {
        let zeros = vec![0u8; len];
        if copy_out_bytes(process, data_ptr, &zeros).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_exit(process: &Process, frame: &mut TrapFrame) -> bool {
    let exit_code = (frame.arguments[0] as i32) & 0xff;
    mark_process_exited(process.pid, exit_code << 8);
    process.stopping.store(true, Ordering::Release);
    // Returning `false` instructs the native trap dispatcher to unwind the virtual
    // process root thread cleanly (`guest-exit`) WITHOUT terminating the HarmonyOS host PID!
    process.complete_bsd_ok(frame, 0);
    false
}

pub fn dispatch_terminate_with_payload(
    process: &Process,
    frame: &mut TrapFrame,
    is_abort: bool,
) -> bool {
    if !is_abort {
        let target_pid = frame.arguments[0] as u32;
        let ns = frame.arguments[1];
        let code = frame.arguments[2];
        let str_ptr = frame.arguments[5];
        let mut reason = String::new();
        if str_ptr != 0 {
            if let Some(read) = process.copy_in {
                let mut buf = [0u8; 256];
                if unsafe { read(process.host_context, str_ptr, buf.as_mut_ptr(), buf.len()) } == 0
                {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    reason = String::from_utf8_lossy(&buf[..end]).into_owned();
                }
            }
        }
        if target_pid != 0 && target_pid != process.pid {
            let target_exe = {
                let t = kernel()
                    .proc_table
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                t.procs
                    .get(&target_pid)
                    .map(|e| e.executable.clone())
                    .unwrap_or_default()
            };
            let is_boot_ui_helper = target_exe.contains("WidgetRenderer")
                || target_exe.contains("PosterBoard")
                || target_exe.contains("MercuryPoster")
                || target_exe.contains("CollectionsPoster")
                || target_exe.contains("DockFolderViewService")
                || target_exe.contains("Spotlight");
            let is_watchdog = code == 0x8bad_f00d || reason.contains("scene-create") || reason.contains("watchdog");
            if is_boot_ui_helper && is_watchdog {
                xpc::console_line(
                    process,
                    format_args!(
                        "SimTerminateWithPayload SUPPRESSED: caller={} target={}({}) ns=0x{ns:x} code=0x{code:x} reason={reason:?}",
                        process.pid, target_pid, target_exe
                    ),
                );
                return process.complete_bsd_ok(frame, 0);
            }
            xpc::console_line(
                process,
                format_args!(
                    "SimTerminateWithPayload: caller={} target={}({}) ns=0x{ns:x} code=0x{code:x} reason={reason:?}",
                    process.pid, target_pid, target_exe
                ),
            );
            notify_c_kill(target_pid, 9);
            mark_process_exited(target_pid, 9); // SIGKILL
            return process.complete_bsd_ok(frame, 0);
        }
    }
    if is_abort {
        let ns = frame.arguments[0];
        let code = frame.arguments[1];
        let str_ptr = frame.arguments[4];
        let mut reason = String::new();
        if str_ptr != 0 {
            if let Some(read) = process.copy_in {
                let mut buf = [0u8; 768];
                if unsafe { read(process.host_context, str_ptr, buf.as_mut_ptr(), buf.len()) } == 0
                {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    reason = String::from_utf8_lossy(&buf[..end]).into_owned();
                }
            }
        }
        xpc::console_line(
            process,
            format_args!(
                "SimAbortWithPayload: pid={} ns=0x{ns:x} code=0x{code:x} len={}",
                process.pid,
                reason.len()
            ),
        );
        let bytes = reason.as_bytes();
        for (idx, chunk) in bytes.chunks(140).enumerate() {
            let text = String::from_utf8_lossy(chunk);
            xpc::console_line(
                process,
                format_args!("SimAbortWithPayload[{idx}]: {text:?}"),
            );
        }
    }
    mark_process_exited(process.pid, 6); // SIGABRT
    process.stopping.store(true, Ordering::Release);
    process.complete_bsd_ok(frame, 0);
    false
}


// ============================================================================
// APFS Mount Table (`statfs64` / `getfsstat64`) for Full iOS Simulator Mode
// ============================================================================

pub struct IosMountSpec {
    pub on: &'static str,
    pub fstype: &'static str,
    pub from: &'static str,
    pub flags: u32,
    pub fsid: i32,
}

pub const IOS_MOUNTS: &[IosMountSpec] = &[
    IosMountSpec {
        on: "/",
        fstype: "apfs",
        from: "com.apple.os.update-0000000000000000@/dev/disk0s1s1",
        flags: 0x1 | 0x1000 | 0x4000 | 0x8000 | 0x80_0000 | 0x4000_0000,
        fsid: 0x0100_0001,
    },
    IosMountSpec {
        on: "/dev",
        fstype: "devfs",
        from: "devfs",
        flags: 0x1000 | 0x10_0000,
        fsid: 0x0200_0002,
    },
    IosMountSpec {
        on: "/private/var",
        fstype: "apfs",
        from: "/dev/disk0s1s2",
        flags: 0x8 | 0x10 | 0x1000 | 0x8000 | 0x80_0000,
        fsid: 0x0100_0002,
    },
    IosMountSpec {
        on: "/private/preboot",
        fstype: "apfs",
        from: "/dev/disk0s1s3",
        flags: 0x8 | 0x10 | 0x1000 | 0x8000 | 0x80_0000,
        fsid: 0x0100_0003,
    },
    IosMountSpec {
        on: "/System/Cryptexes/OS",
        fstype: "apfs",
        from: "/dev/disk2s1",
        flags: 0x1 | 0x8 | 0x10 | 0x1000 | 0x8000 | 0x10_0000,
        fsid: 0x0100_0004,
    },
];

pub fn mount_for_guest_path(guest_path: &str) -> &'static IosMountSpec {
    let is_under = |prefix: &str| {
        guest_path == prefix
            || (guest_path.starts_with(prefix)
                && guest_path.as_bytes().get(prefix.len()) == Some(&b'/'))
    };
    let normalized = if is_under("/var")
        || is_under("/tmp")
        || is_under("/Library")
        || is_under("/Users")
    {
        "/private/var"
    } else {
        guest_path
    };
    let mut best = &IOS_MOUNTS[0];
    let mut best_len = 1usize;
    for m in IOS_MOUNTS {
        let n = m.on.len();
        if n > best_len
            && normalized.starts_with(m.on)
            && (normalized.len() == n || normalized.as_bytes().get(n) == Some(&b'/'))
        {
            best = m;
            best_len = n;
        }
    }
    best
}

pub fn fill_statfs64_record(m: &IosMountSpec, out: &mut [u8; 2168]) {
    out.fill(0);
    let bsize: u32 = 4096;
    let iosize: i32 = 1 << 20;
    let blocks: u64 = 33_554_432; // 128 GiB
    let bfree: u64 = 16_777_216;  // 64 GiB free
    let bavail: u64 = 16_777_216;
    let files: u64 = 4_000_000;
    let ffree: u64 = 3_000_000;
    let fstypenum: i32 = if m.fstype == "apfs" { 0x1a } else { 0x13 };

    out[0..4].copy_from_slice(&bsize.to_le_bytes());
    out[4..8].copy_from_slice(&iosize.to_le_bytes());
    out[8..16].copy_from_slice(&blocks.to_le_bytes());
    out[16..24].copy_from_slice(&bfree.to_le_bytes());
    out[24..32].copy_from_slice(&bavail.to_le_bytes());
    out[32..40].copy_from_slice(&files.to_le_bytes());
    out[40..48].copy_from_slice(&ffree.to_le_bytes());
    out[48..52].copy_from_slice(&m.fsid.to_le_bytes());
    out[52..56].copy_from_slice(&fstypenum.to_le_bytes());
    out[60..64].copy_from_slice(&(fstypenum as u32).to_le_bytes());
    out[64..68].copy_from_slice(&m.flags.to_le_bytes());

    let tb = m.fstype.as_bytes();
    out[72..72 + tb.len().min(15)].copy_from_slice(&tb[..tb.len().min(15)]);
    let ob = m.on.as_bytes();
    out[88..88 + ob.len().min(1023)].copy_from_slice(&ob[..ob.len().min(1023)]);
    let fb = m.from.as_bytes();
    out[1112..1112 + fb.len().min(1023)].copy_from_slice(&fb[..fb.len().min(1023)]);
}

