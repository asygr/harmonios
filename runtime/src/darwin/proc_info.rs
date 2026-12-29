//! Darwin proc_info(2) queries that can be answered by the compatibility
//! process model. XNU returns fixed ABI structures; unsupported flavors remain
//! explicit errors instead of returning partial success.
use super::abi::{SANDBOX_GID, SANDBOX_UID};
use super::vpm_proc;
use super::{Process, TrapFrame};

const PROC_INFO_CALL_LISTPIDS: u64 = 1;
const PROC_INFO_CALL_PIDINFO: u64 = 2;
const PROC_INFO_CALL_SETCONTROL: u64 = 5;
const PROC_INFO_CALL_DIRTYCONTROL: u64 = 8;
const PROC_INFO_CALL_PIDRUSAGE: u64 = 9;
const PROC_INFO_CALL_UDATA_INFO: u64 = 14;
const PROC_INFO_CALL_SET_DYLD_IMAGES: u64 = 15;
const PROC_PIDPATHINFO_LEGACY: u64 = 2;
const PROC_PIDTBSDINFO: u64 = 3;
const PROC_PIDTASKINFO: u64 = 4;
const PROC_PIDPATHINFO: u64 = 11;
const PROC_PIDT_SHORTBSDINFO: u64 = 13;
const PROC_PIDUNIQIDENTIFIERINFO: u64 = 17;
const PROC_PIDT_BSDINFOWITHUNIQID: u64 = 18;
const PROC_PIDCOALITIONINFO: u64 = 20;
const PROC_PIDEXITREASONINFO: u64 = 24;
const PROC_PIDEXITREASONBASICINFO: u64 = 25;
const PROC_PIDPLATFORMINFO: u64 = 30;
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
const MAXPATHLEN: usize = 1024;
const PROC_PIDTBSDINFO_SIZE: usize = 136;
const PROC_PIDT_SHORTBSDINFO_SIZE: usize = 64;
const PROC_PIDTASKINFO_SIZE: usize = 96;
const PROC_PIDUNIQIDENTIFIERINFO_SIZE: usize = 56;
const PROC_PIDT_BSDINFOWITHUNIQID_SIZE: usize = 192;
const PLATFORM_IOS: u32 = 2;
const PLATFORM_TVOS: u32 = 3;

fn guest_platform() -> u32 {
    if super::sysctl::tv_guest().is_some() { PLATFORM_TVOS } else { PLATFORM_IOS }
}

const ESRCH: u32 = 3;
const ENOMEM: u32 = 12;
const EFAULT: u32 = 14;
const EINVAL: u32 = 22;

fn unique_identity(pid: u32, generation: u32) -> u64 {
    (u64::from(pid) << 32) | u64::from(generation)
}

fn exe_basename(process: &Process) -> &[u8] {
    if process.executable.is_null() || process.executable_len == 0 {
        return b"guest";
    }
    let full = unsafe {
        std::slice::from_raw_parts(process.executable.cast::<u8>(), process.executable_len)
    };
    let trimmed = full.split(|&b| b == 0).next().unwrap_or(full);
    match trimmed.iter().rposition(|&b| b == b'/') {
        Some(pos) if pos + 1 < trimmed.len() => &trimmed[pos + 1..],
        _ => trimmed,
    }
}

fn write_bsdinfo_raw(
    pid: u32,
    ppid: u32,
    pgid: u32,
    cred: vpm_proc::VpmCred,
    name: &[u8],
) -> [u8; PROC_PIDTBSDINFO_SIZE] {
    let mut b = [0u8; PROC_PIDTBSDINFO_SIZE];
    let header: [u32; 11] = [
        0x10, // P_LP64
        2,    // SRUN
        0,
        pid,
        ppid,
        cred.euid,
        cred.egid,
        cred.ruid,
        cred.rgid,
        cred.svuid,
        cred.svgid,
    ];
    for (i, v) in header.iter().enumerate() {
        b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    let trimmed = name.split(|&c| c == 0).next().unwrap_or(name);
    let comm_len = trimmed.len().min(15);
    b[48..48 + comm_len].copy_from_slice(&trimmed[..comm_len]);
    let name_len = trimmed.len().min(31);
    b[64..64 + name_len].copy_from_slice(&trimmed[..name_len]);
    b[100..104].copy_from_slice(&pgid.to_le_bytes());
    b
}

fn write_bsdinfo(process: &Process) -> [u8; PROC_PIDTBSDINFO_SIZE] {
    let cred = vpm_proc::VpmCred {
        ruid: SANDBOX_UID as u32,
        euid: SANDBOX_UID as u32,
        svuid: SANDBOX_UID as u32,
        rgid: SANDBOX_GID as u32,
        egid: SANDBOX_GID as u32,
        svgid: SANDBOX_GID as u32,
    };
    write_bsdinfo_raw(
        process.pid,
        process.parent_pid,
        process.pid,
        cred,
        exe_basename(process),
    )
}

fn write_short_bsdinfo_raw(
    pid: u32,
    ppid: u32,
    pgid: u32,
    cred: vpm_proc::VpmCred,
    name: &[u8],
) -> [u8; PROC_PIDT_SHORTBSDINFO_SIZE] {
    let mut b = [0u8; PROC_PIDT_SHORTBSDINFO_SIZE];
    let head: [u32; 4] = [pid, ppid, pgid, 2];
    for (i, v) in head.iter().enumerate() {
        b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    let trimmed = name.split(|&c| c == 0).next().unwrap_or(name);
    let comm_len = trimmed.len().min(15);
    b[16..16 + comm_len].copy_from_slice(&trimmed[..comm_len]);
    let tail: [u32; 7] = [
        0x10,
        cred.euid,
        cred.egid,
        cred.ruid,
        cred.rgid,
        cred.svuid,
        cred.svgid,
    ];
    for (i, v) in tail.iter().enumerate() {
        b[32 + i * 4..36 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    b
}

fn write_short_bsdinfo(process: &Process) -> [u8; PROC_PIDT_SHORTBSDINFO_SIZE] {
    let cred = vpm_proc::VpmCred {
        ruid: SANDBOX_UID as u32,
        euid: SANDBOX_UID as u32,
        svuid: SANDBOX_UID as u32,
        rgid: SANDBOX_GID as u32,
        egid: SANDBOX_GID as u32,
        svgid: SANDBOX_GID as u32,
    };
    write_short_bsdinfo_raw(
        process.pid,
        process.parent_pid,
        process.pid,
        cred,
        exe_basename(process),
    )
}

fn write_struct_raw(pid: u32, ppid: u32, generation: u32) -> [u8; PROC_PIDUNIQIDENTIFIERINFO_SIZE] {
    let mut bytes = [0u8; PROC_PIDUNIQIDENTIFIERINFO_SIZE];
    bytes[16..24].copy_from_slice(&unique_identity(pid, generation).to_le_bytes());
    bytes[24..32].copy_from_slice(&unique_identity(ppid, 1).to_le_bytes());
    bytes[32..36].copy_from_slice(&1u32.to_le_bytes()); // p_idversion
    bytes[36..40].copy_from_slice(&1u32.to_le_bytes()); // p_orig_ppidversion
    bytes
}

fn write_struct(process: &Process) -> [u8; PROC_PIDUNIQIDENTIFIERINFO_SIZE] {
    write_struct_raw(process.pid, process.parent_pid, process.thread_id as u32)
}

pub(super) fn query_extended_id(process: &Process, frame: &TrapFrame) -> Option<(u32, u64)> {
    // proc_info_extended_id(callnum, pid, flavor, flags, ext_id, arg, buffer, buffersize)
    let flags = frame.arguments[3] as u32;
    if (flags & 3) == 3 {
        return Some((EINVAL, 0));
    }
    let mut mapped = *frame;
    mapped.arguments[3] = frame.arguments[5];
    mapped.arguments[4] = frame.arguments[6];
    mapped.arguments[5] = frame.arguments[7];
    query(process, &mapped)
}

pub(super) fn query(process: &Process, frame: &TrapFrame) -> Option<(u32, u64)> {
    let call = frame.arguments[0];
    let pid = frame.arguments[1] as u32;
    let flavor = frame.arguments[2];
    let buffer = frame.arguments[4];
    let size = frame.arguments[5];
    if call == PROC_INFO_CALL_LISTPIDS {
        let mut pids = vpm_proc::list_live_pids();
        #[cfg(unix)]
        if let Some(sock) = crate::mach_hub::hub_sock_path() {
            let client = crate::host::HubRelayClient::new(sock);
            if let Ok(crate::host::HubResponse::Processes { entries }) =
                client.call(&crate::host::HubRequest::ListProcesses)
            {
                for (p, _) in entries {
                    if !pids.contains(&p) {
                        pids.push(p);
                    }
                }
            }
        }
        if !pids.contains(&process.pid) {
            pids.push(process.pid);
        }
        if buffer == 0 {
            return Some((0, (pids.len() * 4) as u64));
        }
        let Some(copy_out) = process.copy_out else {
            return Some((EFAULT, 0));
        };
        let max_entries = (size as usize) / 4;
        let write_count = pids.len().min(max_entries);
        let mut out = Vec::with_capacity(write_count * 4);
        for p in pids.iter().take(write_count) {
            out.extend_from_slice(&p.to_le_bytes());
        }
        if !out.is_empty()
            && unsafe { copy_out(process.host_context, buffer, out.as_ptr(), out.len()) } != 0
        {
            return Some((EFAULT, 0));
        }
        return Some((0, (write_count * 4) as u64));
    }
    if call == PROC_INFO_CALL_SETCONTROL {
        if pid != process.pid && pid != 0 {
            return Some((ESRCH, 0));
        }
        return Some((0, 0));
    }
    if matches!(
        call,
        PROC_INFO_CALL_DIRTYCONTROL | PROC_INFO_CALL_UDATA_INFO | PROC_INFO_CALL_SET_DYLD_IMAGES
    ) {
        if call == PROC_INFO_CALL_DIRTYCONTROL && flavor == 2 && buffer != 0 && size >= 4 {
            if let Some(copy_out) = process.copy_out {
                let zero = 0u32.to_le_bytes();
                if unsafe { copy_out(process.host_context, buffer, zero.as_ptr(), 4) } != 0 {
                    return Some((EFAULT, 0));
                }
            }
        }
        return Some((0, 0));
    }
    if call == PROC_INFO_CALL_PIDRUSAGE {
        const RUSAGE_SIZES: [usize; 7] = [96, 144, 160, 248, 296, 304, 464];
        let Ok(idx) = usize::try_from(flavor) else {
            return Some((EINVAL, 0));
        };
        let Some(&need) = RUSAGE_SIZES.get(idx) else {
            return Some((EINVAL, 0));
        };
        let target_pid = if pid == 0 { process.pid } else { pid };
        if target_pid != process.pid && vpm_proc::snapshot_pid(target_pid).is_none() {
            return Some((ESRCH, 0));
        }
        let Some(copy_out) = process.copy_out else {
            return Some((EFAULT, 0));
        };
        if buffer == 0 {
            return Some((EFAULT, 0));
        }
        let zeros = [0u8; 464];
        let err = unsafe { copy_out(process.host_context, buffer, zeros.as_ptr(), need) };
        return Some(if err == 0 { (0, 0) } else { (EFAULT, 0) });
    }
    if call != PROC_INFO_CALL_PIDINFO {
        return Some((EINVAL, 0));
    }
    let target_pid = if pid == 0 { process.pid } else { pid };
    let vpm_entry = vpm_proc::snapshot_pid(target_pid);
    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() && target_pid != process.pid {
        eprintln!(
            "[proc_info] pid={} call={call} target={target_pid} flavor={flavor} found={}",
            process.pid,
            vpm_entry.is_some()
        );
    }
    if target_pid != process.pid && vpm_entry.is_none() {
        return Some((ESRCH, 0));
    }
    let Some(copy_out) = process.copy_out else {
        return Some((EFAULT, 0));
    };
    let copy_fixed = |bytes: &[u8]| -> Option<(u32, u64)> {
        if buffer == 0 || size < bytes.len() as u64 {
            return Some((ENOMEM, 0));
        }
        let error = unsafe { copy_out(process.host_context, buffer, bytes.as_ptr(), bytes.len()) };
        Some(if error != 0 {
            (EFAULT, 0)
        } else {
            (0, bytes.len() as u64)
        })
    };
    if let Some(entry) = vpm_entry {
        let gen = if entry.pid == process.pid {
            process.thread_id as u32
        } else {
            entry.exec_count.saturating_add(1)
        };
        return match flavor {
            PROC_PIDPATHINFO | PROC_PIDPATHINFO_LEGACY => {
                if !(MAXPATHLEN as u64..=PROC_PIDPATHINFO_MAXSIZE as u64).contains(&size)
                    || buffer == 0
                    || entry.executable.len() >= MAXPATHLEN
                {
                    return Some((ENOMEM, 0));
                }
                let mut path = [0u8; MAXPATHLEN];
                path[..entry.executable.len()].copy_from_slice(entry.executable.as_bytes());
                let error =
                    unsafe { copy_out(process.host_context, buffer, path.as_ptr(), path.len()) };
                Some(if error == 0 { (0, 0) } else { (EFAULT, 0) })
            }
            PROC_PIDTBSDINFO => copy_fixed(&write_bsdinfo_raw(
                entry.pid,
                entry.ppid,
                entry.pgid,
                entry.cred,
                &entry.comm,
            )),
            PROC_PIDT_SHORTBSDINFO => copy_fixed(&write_short_bsdinfo_raw(
                entry.pid,
                entry.ppid,
                entry.pgid,
                entry.cred,
                &entry.comm,
            )),
            PROC_PIDTASKINFO => {
                let mut b = [0u8; PROC_PIDTASKINFO_SIZE];
                let vsz: u64 = 1u64 << 32;
                let rsz: u64 = 64u64 << 20;
                b[0..8].copy_from_slice(&vsz.to_le_bytes());
                b[8..16].copy_from_slice(&rsz.to_le_bytes());
                copy_fixed(&b)
            }
            PROC_PIDUNIQIDENTIFIERINFO => {
                copy_fixed(&write_struct_raw(entry.pid, entry.ppid, gen))
            }
            PROC_PIDT_BSDINFOWITHUNIQID => {
                let mut b = [0u8; PROC_PIDT_BSDINFOWITHUNIQID_SIZE];
                b[0..PROC_PIDTBSDINFO_SIZE].copy_from_slice(&write_bsdinfo_raw(
                    entry.pid,
                    entry.ppid,
                    entry.pgid,
                    entry.cred,
                    &entry.comm,
                ));
                b[PROC_PIDTBSDINFO_SIZE..]
                    .copy_from_slice(&write_struct_raw(entry.pid, entry.ppid, gen));
                copy_fixed(&b)
            }
            PROC_PIDCOALITIONINFO => {
                let mut b = [0u8; 40];
                b[0..8].copy_from_slice(&1u64.to_le_bytes());
                b[8..16].copy_from_slice(&2u64.to_le_bytes());
                copy_fixed(&b)
            }
            PROC_PIDEXITREASONINFO | PROC_PIDEXITREASONBASICINFO => Some((ESRCH, 0)),
            PROC_PIDPLATFORMINFO => copy_fixed(&guest_platform().to_le_bytes()),
            _ => Some((EINVAL, 0)),
        };
    }
    match flavor {
        PROC_PIDPATHINFO | PROC_PIDPATHINFO_LEGACY => {
            if !(MAXPATHLEN as u64..=PROC_PIDPATHINFO_MAXSIZE as u64).contains(&size) {
                return Some((ENOMEM, 0));
            }
            if buffer == 0 || process.executable.is_null() || process.executable_len >= MAXPATHLEN {
                return Some((ENOMEM, 0));
            }
            let mut path = [0u8; MAXPATHLEN];
            let source = unsafe {
                std::slice::from_raw_parts(process.executable.cast::<u8>(), process.executable_len)
            };
            path[..source.len()].copy_from_slice(source);
            let error = unsafe { copy_out(process.host_context, buffer, path.as_ptr(), path.len()) };
            Some(if error == 0 { (0, 0) } else { (EFAULT, 0) })
        }
        PROC_PIDTBSDINFO => copy_fixed(&write_bsdinfo(process)),
        PROC_PIDT_SHORTBSDINFO => copy_fixed(&write_short_bsdinfo(process)),
        PROC_PIDTASKINFO => {
            let mut b = [0u8; PROC_PIDTASKINFO_SIZE];
            let vsz: u64 = 1u64 << 32;
            let rsz: u64 = 64u64 << 20;
            b[0..8].copy_from_slice(&vsz.to_le_bytes());
            b[8..16].copy_from_slice(&rsz.to_le_bytes());
            copy_fixed(&b)
        }
        PROC_PIDUNIQIDENTIFIERINFO => copy_fixed(&write_struct(process)),
        PROC_PIDT_BSDINFOWITHUNIQID => {
            let mut b = [0u8; PROC_PIDT_BSDINFOWITHUNIQID_SIZE];
            b[0..PROC_PIDTBSDINFO_SIZE].copy_from_slice(&write_bsdinfo(process));
            b[PROC_PIDTBSDINFO_SIZE..].copy_from_slice(&write_struct(process));
            copy_fixed(&b)
        }
        PROC_PIDCOALITIONINFO => {
            let mut b = [0u8; 40];
            b[0..8].copy_from_slice(&1u64.to_le_bytes());
            b[8..16].copy_from_slice(&2u64.to_le_bytes());
            copy_fixed(&b)
        }
        PROC_PIDEXITREASONINFO | PROC_PIDEXITREASONBASICINFO => Some((ESRCH, 0)),
        PROC_PIDPLATFORMINFO => copy_fixed(&guest_platform().to_le_bytes()),
        _ => Some((EINVAL, 0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;

    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if address != 0x100 || size > MAXPATHLEN {
            return EFAULT;
        }
        let bytes = &mut *(context as *mut [u8; MAXPATHLEN]);
        std::ptr::copy_nonoverlapping(data, bytes.as_mut_ptr(), size);
        0
    }

    fn frame(pid: u32, flavor: u64, size: u64) -> TrapFrame {
        TrapFrame {
            number: 336,
            arguments: [
                PROC_INFO_CALL_PIDINFO,
                u64::from(pid),
                flavor,
                0,
                0x100,
                size,
                0,
                0,
            ],
            nzcv: 0xf000_0000,
            ..Default::default()
        }
    }

    #[test]
    fn unique_identifier_flavor_writes_the_exact_darwin_abi() {
        let mut process = Process::new(1234, 5678, 0x99aa_bbcc);
        let mut output = [0u8; MAXPATHLEN];
        process.host_context = output.as_mut_ptr().cast();
        process.copy_out = Some(write);
        let mut frame = frame(1234, PROC_PIDUNIQIDENTIFIERINFO, 56);
        assert_eq!(
            query(&process, &frame),
            Some((0, PROC_PIDUNIQIDENTIFIERINFO_SIZE as u64))
        );
        assert_eq!(&output[..16], &[0; 16]);
        assert_eq!(
            u64::from_le_bytes(output[16..24].try_into().unwrap()),
            unique_identity(1234, 0x99aa_bbcc)
        );
        assert_eq!(
            u64::from_le_bytes(output[24..32].try_into().unwrap()),
            unique_identity(5678, 1)
        );
        assert_eq!(u32::from_le_bytes(output[32..36].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(output[36..40].try_into().unwrap()), 1);
        assert!(output[40..].iter().all(|byte| *byte == 0));
        frame.arguments[1] = 1235;
        assert_eq!(query(&process, &frame), Some((ESRCH, 0)));
        frame.arguments[1] = 1234;
        frame.arguments[2] = 999;
        assert_eq!(query(&process, &frame), Some((EINVAL, 0)));
        frame.arguments[2] = PROC_PIDPLATFORMINFO;
        frame.arguments[5] = 4;
        assert_eq!(query(&process, &frame), Some((0, 4)));
        assert_eq!(u32::from_le_bytes(output[0..4].try_into().unwrap()), PLATFORM_IOS);
        frame.arguments[2] = PROC_PIDTBSDINFO;
        frame.arguments[5] = PROC_PIDTBSDINFO_SIZE as u64;
        assert_eq!(query(&process, &frame), Some((0, PROC_PIDTBSDINFO_SIZE as u64)));
        assert_eq!(u32::from_le_bytes(output[12..16].try_into().unwrap()), 1234);
        frame.arguments[2] = PROC_PIDUNIQIDENTIFIERINFO;
        frame.arguments[5] = 55;
        assert_eq!(query(&process, &frame), Some((ENOMEM, 0)));
        frame.arguments[5] = 56;
        frame.arguments[4] = 0;
        assert_eq!(query(&process, &frame), Some((ENOMEM, 0)));
        frame.arguments[4] = 0x200;
        assert_eq!(query(&process, &frame), Some((EFAULT, 0)));
        frame.arguments[0] = 7;
        frame.arguments[4] = 0x100;
        assert_eq!(query(&process, &frame), Some((EINVAL, 0)));
    }

    #[test]
    fn process_path_flavor_copies_the_real_app_executable() {
        let path = b"/data/apps/SwiftUIHelloWorld.app/SwiftUIHelloWorld";
        let mut process = Process::new(1234, 1, 2);
        process.executable = path.as_ptr().cast();
        process.executable_len = path.len();
        let mut output = [0xAAu8; MAXPATHLEN];
        process.host_context = output.as_mut_ptr().cast();
        process.copy_out = Some(write);
        let mut frame = frame(1234, PROC_PIDPATHINFO, MAXPATHLEN as u64);
        assert_eq!(query(&process, &frame), Some((0, 0)));
        assert_eq!(&output[..path.len()], path);
        assert_eq!(output[path.len()], 0);
        assert!(output[path.len() + 1..].iter().all(|byte| *byte == 0));
        frame.arguments[5] = (MAXPATHLEN - 1) as u64;
        assert_eq!(query(&process, &frame), Some((ENOMEM, 0)));
        frame.arguments[5] = (PROC_PIDPATHINFO_MAXSIZE + 1) as u64;
        assert_eq!(query(&process, &frame), Some((ENOMEM, 0)));
    }

    #[test]
    fn setcontrol_threadname_succeeds_for_current_process() {
        const PROC_SELFSET_THREADNAME: u64 = 2;
        let process = Process::new(1234, 1, 2);
        let mut f = frame(1234, PROC_SELFSET_THREADNAME, 64);
        f.arguments[0] = PROC_INFO_CALL_SETCONTROL;
        assert_eq!(query(&process, &f), Some((0, 0)));
        f.arguments[1] = 0;
        assert_eq!(query(&process, &f), Some((0, 0)));
        f.arguments[1] = 9999;
        assert_eq!(query(&process, &f), Some((ESRCH, 0)));
        f.arguments[1] = 1234;
        f.arguments[2] = 99;
        assert_eq!(query(&process, &f), Some((0, 0)));
    }

    #[test]
    fn dirtycontrol_rusage_and_coalition_info_succeed() {
        let mut process = Process::new(45, 1, 2);
        let mut output = [0xAAu8; MAXPATHLEN];
        process.host_context = output.as_mut_ptr().cast();
        process.copy_out = Some(write);

        // proc_track_dirty(pid=45, flags=7) called by _libxpc_initializer
        let dirty = TrapFrame {
            number: 336,
            arguments: [PROC_INFO_CALL_DIRTYCONTROL, 45, 1, 7, 0, 0, 0, 0],
            ..Default::default()
        };
        assert_eq!(query(&process, &dirty), Some((0, 0)));

        // proc_pid_rusage(pid=45, RUSAGE_INFO_V4)
        let rusage = TrapFrame {
            number: 336,
            arguments: [PROC_INFO_CALL_PIDRUSAGE, 45, 4, 0, 0x100, 0, 0, 0],
            ..Default::default()
        };
        assert_eq!(query(&process, &rusage), Some((0, 0)));
        assert!(output[..296].iter().all(|&b| b == 0));

        // PROC_PIDCOALITIONINFO (flavor 20, 40 bytes)
        let coal = frame(45, PROC_PIDCOALITIONINFO, 40);
        assert_eq!(query(&process, &coal), Some((0, 40)));
        assert_eq!(u64::from_le_bytes(output[0..8].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(output[8..16].try_into().unwrap()), 2);
    }
}
