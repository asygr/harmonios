//! Construct Darwin's initial kernel argument stack without host pointer aliases.
use std::ffi::{c_char, CStr};

#[derive(Debug)]
pub struct StackLayout {
    pub stack_pointer: u64,
    pub argument_pointer: u64,
    pub apple_pointer: u64,
}

pub fn build_stack(
    bytes: &mut [u8],
    base: u64,
    header: u64,
    executable: &str,
) -> Result<StackLayout, String> {
    build_stack_inner(bytes, base, header, executable, &[], false)
}

pub(crate) const GUEST_DATA_HOME: &str = "/HarmoniosData";

/// Format a UTC offset in seconds as a `TZ=...` environment entry understood by
/// BOTH Darwin POSIX `localtime_r`/`tzset` and Apple `CFTimeZone`/`NSDateFormatter`.
/// Whole-hour offsets use IANA `Etc/GMT` names (inverted sign: UTC+8 -> `Etc/GMT-8`)
/// or `UTC`; fractional offsets fall back to `GMT±HHMM` for `CFTimeZone`.
fn format_tz_for_offset(secs: i64) -> String {
    if secs == 0 {
        return "TZ=UTC".to_string();
    }
    if secs % 3600 == 0 {
        let hours = secs / 3600;
        if (1..=14).contains(&hours) {
            return format!("TZ=Etc/GMT-{hours}");
        }
        if (-12..=-1).contains(&hours) {
            return format!("TZ=Etc/GMT+{}", -hours);
        }
    }
    let sign = if secs >= 0 { '+' } else { '-' };
    let abs = secs.unsigned_abs();
    let hours = abs / 3600;
    let mins = (abs % 3600) / 60;
    format!("TZ=GMT{sign}{hours:02}{mins:02}")
}

fn is_iana_tz_env(val: &str) -> bool {
    let trimmed = val.strip_prefix(':').unwrap_or(val);
    if trimmed == "UTC" {
        return true;
    }
    if !trimmed.contains('/')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.contains("..")
    {
        return false;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'+' | b'-'))
}

/// Format the host's current timezone as a `TZ=...` environment entry
/// understood by both POSIX `localtime_r` and Apple `CFTimeZone`.
fn host_gmt_offset_tz() -> Option<String> {
    if let Ok(explicit) = std::env::var("HM_TZ") {
        if !explicit.is_empty() {
            return Some(format!("TZ={explicit}"));
        }
    }
    if let Ok(host_tz) = std::env::var("TZ") {
        if is_iana_tz_env(&host_tz) {
            let trimmed = host_tz.strip_prefix(':').unwrap_or(&host_tz);
            return Some(format!("TZ={trimmed}"));
        }
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    unsafe {
        #[repr(C)]
        struct Tm {
            tm_sec: i32,
            tm_min: i32,
            tm_hour: i32,
            tm_mday: i32,
            tm_mon: i32,
            tm_year: i32,
            tm_wday: i32,
            tm_yday: i32,
            tm_isdst: i32,
            tm_gmtoff: isize,
            tm_zone: *const u8,
        }
        extern "C" {
            fn time(tloc: *mut isize) -> isize;
            fn localtime_r(timep: *const isize, result: *mut Tm) -> *mut Tm;
        }
        let now = time(std::ptr::null_mut());
        let mut tm: Tm = std::mem::zeroed();
        if localtime_r(&now, &mut tm).is_null() {
            return None;
        }
        Some(format_tz_for_offset(tm.tm_gmtoff as i64))
    }
    #[cfg(not(all(unix, target_pointer_width = "64")))]
    {
        None
    }
}

fn build_stack_inner(
    bytes: &mut [u8],
    base: u64,
    header: u64,
    executable: &str,
    extra_args: &[&str],
    data_mount: bool,
) -> Result<StackLayout, String> {
    if bytes.len() < 4096
        || header == 0
        || executable.is_empty()
        || executable.as_bytes().contains(&0)
        || extra_args.iter().any(|arg| arg.as_bytes().contains(&0))
    {
        return Err("invalid bootstrap stack configuration".into());
    }
    let end = base
        .checked_add(bytes.len() as u64)
        .ok_or("stack address overflow")?;
    let mut token = 0xcbf29ce484222325u64;
    for byte in base
        .to_le_bytes()
        .into_iter()
        .chain(header.to_le_bytes())
        .chain(executable.bytes())
    {
        token ^= u64::from(byte);
        token = token.wrapping_mul(0x100000001b3);
    }
    if token == 0 {
        token = 1;
    }
    let mut env_entries = vec![
        "MallocAllowInternalSecurity=1",
        "MallocSecureAllocator=0",
        "MallocNanoZone=0",
        "GIGACAGE_ENABLED=0",
        "Malloc=1",
        "JSC_useJIT=0",
        "PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        "USER=mobile",
        "LOGNAME=mobile",
        "SHELL=/bin/sh",
        "LANG=en_US.UTF-8",
    ];
    let home = format!("HOME={GUEST_DATA_HOME}");
    let fixed_home = format!("CFFIXED_USER_HOME={GUEST_DATA_HOME}");
    let tmp = format!("TMPDIR={GUEST_DATA_HOME}/tmp/");
    if data_mount {
        env_entries.extend([home.as_str(), fixed_home.as_str(), tmp.as_str()]);
    }
    let tz_entry = host_gmt_offset_tz();
    if let Some(ref tz) = tz_entry {
        env_entries.push(tz.as_str());
    }
    let bat_level = std::env::var("HM_BATTERY_LEVEL")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| format!("HM_BATTERY_LEVEL={v}"));
    if let Some(ref b) = bat_level {
        env_entries.push(b.as_str());
    }
    let bat_charging = std::env::var("HM_BATTERY_CHARGING")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| format!("HM_BATTERY_CHARGING={v}"));
    if let Some(ref c) = bat_charging {
        env_entries.push(c.as_str());
    }
    let apple_entries = [
        format!("executable_path={executable}"),
        format!("ptr_munge=0x{token:016x}"),
        "ptrauth_disabled=1".to_string(),
    ];
    let apple_size = apple_entries
        .iter()
        .map(|entry| entry.len())
        .sum::<usize>()
        .checked_add(apple_entries.len())
        .ok_or("stack string overflow")?;
    let env_size = env_entries
        .iter()
        .map(|entry| entry.len())
        .sum::<usize>()
        .checked_add(env_entries.len())
        .ok_or("stack string overflow")?;
    let mut argv_entries = Vec::with_capacity(1 + extra_args.len());
    argv_entries.push(executable);
    argv_entries.extend_from_slice(extra_args);
    let argv_size = argv_entries
        .iter()
        .map(|entry| entry.len())
        .sum::<usize>()
        .checked_add(argv_entries.len())
        .ok_or("stack string overflow")?;
    let strings = argv_size
        .checked_add(apple_size)
        .and_then(|v| v.checked_add(env_size))
        .ok_or("stack string overflow")?;
    if strings + 128 > bytes.len() {
        return Err("bootstrap strings exceed stack space".into());
    }
    let argv_offset = bytes.len() - argv_size;
    let env_offset = argv_offset - env_size;
    let apple_offset = env_offset - apple_size;
    let sp_slots = 2 + argv_entries.len() as u64 + 1 + env_entries.len() as u64 + 1 + apple_entries.len() as u64 + 1;
    let sp = (base + apple_offset as u64 - sp_slots * 8) & !15;
    if sp < base + 1024 || sp >= end {
        return Err("insufficient guest stack space".into());
    }
    let stack_zero_start = ((sp - base) as usize).saturating_sub(64);
    bytes[stack_zero_start..].fill(0);
    let mut argv_at = argv_offset;
    for entry in &argv_entries {
        bytes[argv_at..argv_at + entry.len()].copy_from_slice(entry.as_bytes());
        argv_at += entry.len() + 1;
    }
    let mut apple_at = apple_offset;
    for entry in &apple_entries {
        bytes[apple_at..apple_at + entry.len()].copy_from_slice(entry.as_bytes());
        apple_at += entry.len() + 1;
    }
    let mut env_at = env_offset;
    for entry in &env_entries {
        bytes[env_at..env_at + entry.len()].copy_from_slice(entry.as_bytes());
        env_at += entry.len() + 1;
    }
    let argv_ptr = |index: usize| -> u64 {
        base + argv_offset as u64
            + argv_entries[..index]
                .iter()
                .map(|entry| entry.len() as u64 + 1)
                .sum::<u64>()
    };
    let apple_ptr = |index: usize| -> u64 {
        base + apple_offset as u64
            + apple_entries[..index]
                .iter()
                .map(|entry| entry.len() as u64 + 1)
                .sum::<u64>()
    };
    let env_ptr = |index: usize| -> u64 {
        base + env_offset as u64
            + env_entries[..index]
                .iter()
                .map(|entry| entry.len() as u64 + 1)
                .sum::<u64>()
    };
    let mut words = Vec::with_capacity(sp_slots as usize);
    words.push(header);
    words.push(argv_entries.len() as u64);
    words.extend((0..argv_entries.len()).map(argv_ptr));
    words.push(0);
    words.extend((0..env_entries.len()).map(env_ptr));
    words.push(0);
    words.extend((0..apple_entries.len()).map(apple_ptr));
    words.push(0);
    if (sp - base) < (words.len() * 8) as u64 {
        return Err("insufficient guest stack space".into());
    }
    let offset = (sp - base) as usize;
    for (i, word) in words.iter().enumerate() {
        bytes[offset + i * 8..offset + i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    Ok(StackLayout {
        stack_pointer: sp,
        argument_pointer: base + argv_offset as u64,
        apple_pointer: base + apple_offset as u64,
    })
}

/// # Safety
/// `stack` points to `len` exclusively writable bytes, `executable` to a valid
/// NUL-terminated UTF-8 string, `out` to a writable u64. No pointers escape this allocation.
#[no_mangle]
pub unsafe extern "C" fn hm_build_boot_stack(
    stack: *mut u8,
    len: usize,
    header: u64,
    executable: *const c_char,
    out: *mut u64,
) -> i32 {
    hm_build_boot_stack_with_data(stack, len, header, executable, out, false)
}

/// Same buffer contract as hm_build_boot_stack. A configured data mount adds
/// virtual Darwin home paths to the environment.
///
/// # Safety
/// `stack`, `executable`, and `out` must follow `hm_build_boot_stack` safety requirements.
#[no_mangle]
pub unsafe extern "C" fn hm_build_boot_stack_with_data(
    stack: *mut u8,
    len: usize,
    header: u64,
    executable: *const c_char,
    out: *mut u64,
    data_mount: bool,
) -> i32 {
    hm_build_boot_stack_with_args(
        stack,
        len,
        header,
        executable,
        std::ptr::null(),
        0,
        out,
        data_mount,
    )
}

/// # Safety
/// `stack`, `executable`, and `out` must follow `hm_build_boot_stack`; when `extra_argc > 0`,
/// `extra_argv` must point to `extra_argc` valid NUL-terminated UTF-8 C string pointers.
#[no_mangle]
pub unsafe extern "C" fn hm_build_boot_stack_with_args(
    stack: *mut u8,
    len: usize,
    header: u64,
    executable: *const c_char,
    extra_argv: *const *const c_char,
    extra_argc: usize,
    out: *mut u64,
    data_mount: bool,
) -> i32 {
    if stack.is_null()
        || executable.is_null()
        || out.is_null()
        || len > 64 * 1024 * 1024
        || extra_argc > 64
        || (extra_argc > 0 && extra_argv.is_null())
    {
        return -1;
    }
    let Ok(path) = CStr::from_ptr(executable).to_str() else {
        return -2;
    };
    let mut extras = Vec::with_capacity(extra_argc);
    for i in 0..extra_argc {
        let ptr = *extra_argv.add(i);
        if ptr.is_null() {
            return -2;
        }
        let Ok(arg) = CStr::from_ptr(ptr).to_str() else {
            return -2;
        };
        extras.push(arg);
    }
    let bytes = std::slice::from_raw_parts_mut(stack, len);
    match build_stack_inner(bytes, stack as u64, header, path, &extras, data_mount) {
        Ok(layout) => {
            *out = layout.stack_pointer;
            0
        }
        Err(_) => -3,
    }
}

pub fn build_stack_full(
    bytes: &mut [u8],
    base: u64,
    header: u64,
    executable: &str,
    argv: &[&str],
    envp: &[&str],
) -> Result<StackLayout, String> {
    if bytes.len() < 4096
        || header == 0
        || executable.is_empty()
        || executable.as_bytes().contains(&0)
        || argv.iter().any(|arg| arg.as_bytes().contains(&0))
        || envp.iter().any(|kv| kv.as_bytes().contains(&0))
    {
        return Err("invalid full bootstrap stack configuration".into());
    }
    let end = base
        .checked_add(bytes.len() as u64)
        .ok_or("stack address overflow")?;
    let mut token = 0xcbf29ce484222325u64;
    for byte in base
        .to_le_bytes()
        .into_iter()
        .chain(header.to_le_bytes())
        .chain(executable.bytes())
    {
        token ^= u64::from(byte);
        token = token.wrapping_mul(0x100000001b3);
    }
    if token == 0 {
        token = 1;
    }

    let has_key = |entries: &[String], key: &str| -> bool {
        let prefix = format!("{key}=");
        entries.iter().any(|kv| kv.starts_with(&prefix))
    };
    let mut env_entries: Vec<String> = envp.iter().map(|s| (*s).to_string()).collect();
    for (k, v) in [
        ("CA_DISABLE_ASYNCHRONOUS", "1"),
        ("CA_DISABLE_PRECOMPILED_PIPELINES", "1"),
        ("CA_DISABLE_COMPRESSED_CG_IMAGES", "1"),
        ("CA_DISABLE_COMPUTE_BLUR", "1"),
        ("CA_DISABLE_BACKDROP_COMPUTE", "1"),
        ("CA_DISABLE_COMPUTE_COPY_BASE_MIP", "1"),
        ("CA_DISABLE_COMPUTE_DOWNSAMPLE_BLUR", "1"),
        ("CA_VIBRANT_CLAMP_LIMIT", "1"),
        ("RB_DISABLE_GPU", "1"),
        ("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"),
    ] {
        if !has_key(&env_entries, k) {
            env_entries.push(format!("{k}={v}"));
        }
    }
    if !has_key(&env_entries, "TZ") {
        if let Some(tz) = host_gmt_offset_tz() {
            env_entries.push(tz);
        }
    }

    let stack_len = bytes.len() as u64;
    let stack_guard = (token.rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15) & !(0xffu64 << 8);
    let ent0 = (token.rotate_left(29) ^ 0x517c_c1b7_2722_0a95).max(1);
    let ent1 = (token.rotate_left(43) ^ 0xbf58_476d_1ce4_e5b9).max(1);
    let cdhash = format!("{token:016x}{ent0:016x}{:08x}", ent1 as u32);
    let boothash = format!("{ent1:016x}{token:016x}{:08x}", ent0 as u32);
    let apple_entries = [
        format!("executable_path={executable}"),
        format!("stack_guard=0x{stack_guard:016x}"),
        format!("malloc_entropy=0x{ent0:016x},0x{ent1:016x}"),
        format!("ptr_munge=0x{token:016x}"),
        format!("main_stack=0x{end:x},0x{stack_len:x},0x{base:x},0x{stack_len:x}"),
        format!("executable_cdhash={cdhash}"),
        format!("executable_boothash={boothash}"),
        "ptrauth_disabled=1".to_string(),
        "arm64e_abi=os".to_string(),
        "th_port=0x203".to_string(),
    ];
    let apple_size = apple_entries
        .iter()
        .map(|entry| entry.len())
        .sum::<usize>()
        .checked_add(apple_entries.len())
        .ok_or("stack string overflow")?;
    let env_size = env_entries
        .iter()
        .map(|entry| entry.len())
        .sum::<usize>()
        .checked_add(env_entries.len())
        .ok_or("stack string overflow")?;
    let argv_entries: Vec<&str> = if argv.is_empty() {
        vec![executable]
    } else {
        argv.to_vec()
    };
    let argv_size = argv_entries
        .iter()
        .map(|entry| entry.len())
        .sum::<usize>()
        .checked_add(argv_entries.len())
        .ok_or("stack string overflow")?;
    let strings = argv_size
        .checked_add(apple_size)
        .and_then(|v| v.checked_add(env_size))
        .ok_or("stack string overflow")?;
    if strings + 128 > bytes.len() {
        return Err("bootstrap strings exceed stack space".into());
    }
    let argv_offset = bytes.len() - argv_size;
    let env_offset = argv_offset - env_size;
    let apple_offset = env_offset - apple_size;
    let sp_slots = 2
        + argv_entries.len() as u64
        + 1
        + env_entries.len() as u64
        + 1
        + apple_entries.len() as u64
        + 1;
    let sp = (base + apple_offset as u64 - sp_slots * 8) & !15;
    if sp < base + 1024 || sp >= end {
        return Err("insufficient guest stack space".into());
    }
    let stack_zero_start = ((sp - base) as usize).saturating_sub(64);
    bytes[stack_zero_start..].fill(0);
    let mut argv_at = argv_offset;
    for entry in &argv_entries {
        bytes[argv_at..argv_at + entry.len()].copy_from_slice(entry.as_bytes());
        argv_at += entry.len() + 1;
    }
    let mut apple_at = apple_offset;
    for entry in &apple_entries {
        bytes[apple_at..apple_at + entry.len()].copy_from_slice(entry.as_bytes());
        apple_at += entry.len() + 1;
    }
    let mut env_at = env_offset;
    for entry in &env_entries {
        bytes[env_at..env_at + entry.len()].copy_from_slice(entry.as_bytes());
        env_at += entry.len() + 1;
    }
    let argv_ptr = |index: usize| -> u64 {
        base + argv_offset as u64
            + argv_entries[..index]
                .iter()
                .map(|entry| entry.len() as u64 + 1)
                .sum::<u64>()
    };
    let apple_ptr = |index: usize| -> u64 {
        base + apple_offset as u64
            + apple_entries[..index]
                .iter()
                .map(|entry| entry.len() as u64 + 1)
                .sum::<u64>()
    };
    let env_ptr = |index: usize| -> u64 {
        base + env_offset as u64
            + env_entries[..index]
                .iter()
                .map(|entry| entry.len() as u64 + 1)
                .sum::<u64>()
    };
    let mut words = Vec::with_capacity(sp_slots as usize);
    words.push(header);
    words.push(argv_entries.len() as u64);
    words.extend((0..argv_entries.len()).map(argv_ptr));
    words.push(0);
    words.extend((0..env_entries.len()).map(env_ptr));
    words.push(0);
    words.extend((0..apple_entries.len()).map(apple_ptr));
    words.push(0);
    if (sp - base) < (words.len() * 8) as u64 {
        return Err("insufficient guest stack space".into());
    }
    let offset = (sp - base) as usize;
    for (i, word) in words.iter().enumerate() {
        bytes[offset + i * 8..offset + i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    Ok(StackLayout {
        stack_pointer: sp,
        argument_pointer: base + argv_offset as u64,
        apple_pointer: base + apple_offset as u64,
    })
}

/// # Safety
/// `stack` points to `len` writable bytes, `executable`, `argv[0..argc]`, and
/// `envp[0..envc]` are valid NUL-terminated UTF-8 strings, and `out` is writable.
#[no_mangle]
pub unsafe extern "C" fn hm_build_boot_stack_full(
    stack: *mut u8,
    len: usize,
    header: u64,
    executable: *const c_char,
    argv: *const *const c_char,
    argc: usize,
    envp: *const *const c_char,
    envc: usize,
    out: *mut u64,
) -> i32 {
    if stack.is_null()
        || executable.is_null()
        || out.is_null()
        || len > 64 * 1024 * 1024
        || argc > 512
        || envc > 512
        || (argc > 0 && argv.is_null())
        || (envc > 0 && envp.is_null())
    {
        return -1;
    }
    let Ok(path) = CStr::from_ptr(executable).to_str() else {
        return -2;
    };
    let mut args = Vec::with_capacity(argc);
    for i in 0..argc {
        let ptr = *argv.add(i);
        if ptr.is_null() {
            return -2;
        }
        let Ok(s) = CStr::from_ptr(ptr).to_str() else {
            return -2;
        };
        args.push(s);
    }
    let mut envs = Vec::with_capacity(envc);
    for i in 0..envc {
        let ptr = *envp.add(i);
        if ptr.is_null() {
            return -2;
        }
        let Ok(s) = CStr::from_ptr(ptr).to_str() else {
            return -2;
        };
        envs.push(s);
    }
    let bytes = std::slice::from_raw_parts_mut(stack, len);
    match build_stack_full(bytes, stack as u64, header, path, &args, &envs) {
        Ok(layout) => {
            *out = layout.stack_pointer;
            0
        }
        Err(_) => -3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_args_use_pointers_into_the_guest_stack_and_align_sp() {
        let mut bytes = vec![0u8; 8192];
        let base = 0x1000_0007;
        let layout = build_stack(&mut bytes, base, 0x2000_0000, "/apps/Hello.app/Hello").unwrap();
        assert_eq!(layout.stack_pointer & 15, 0);
        let offset = (layout.stack_pointer - base) as usize;
        let word = |i: usize| {
            u64::from_le_bytes(
                bytes[offset + i * 8..offset + i * 8 + 8]
                    .try_into()
                    .unwrap(),
            )
        };
        assert_eq!(word(0), 0x2000_0000);
        assert_eq!(word(1), 1);
        assert_eq!(word(2), layout.argument_pointer);
        assert_eq!(word(3), 0);
        let mut env_count = 0usize;
        while word(4 + env_count) != 0 {
            assert!(
                env_count == 0 || word(4 + env_count) > word(4 + env_count - 1),
                "env pointers ascend"
            );
            env_count += 1;
        }
        assert!(env_count >= 8, "expected at least 8 env entries, got {env_count}");
        assert_eq!(word(4 + env_count), 0);
        let apple_index = 4 + env_count + 1;
        assert_eq!(word(apple_index), layout.apple_pointer);
        assert!(word(apple_index + 1) > word(apple_index));
        assert!(word(apple_index + 2) > word(apple_index + 1));
        assert_eq!(word(apple_index + 3), 0);
        let argv = (layout.argument_pointer - base) as usize;
        assert!(bytes[argv..].starts_with(b"/apps/Hello.app/Hello\0"));
        let apple = (layout.apple_pointer - base) as usize;
        assert!(bytes[apple..].starts_with(b"executable_path=/apps/Hello.app/Hello\0"));
        let second = (word(apple_index + 1) - base) as usize;
        let entry = bytes[second..].split(|byte| *byte == 0).next().unwrap();
        let token = entry.strip_prefix(b"ptr_munge=").unwrap();
        assert_eq!(token.len(), 18);
        assert!(token.starts_with(b"0x"));
        assert_ne!(token, b"0x0000000000000000");
        let third = (word(apple_index + 2) - base) as usize;
        assert!(bytes[third..].starts_with(b"ptrauth_disabled=1\0"));
    }

    #[test]
    fn extra_argv_entries_are_placed_on_guest_stack() {
        let mut bytes = vec![0u8; 8192];
        let base = 0x2000_0000;
        let extras = ["--runmode=agent", "--kernel-upcall=no"];
        let layout = build_stack_inner(
            &mut bytes,
            base,
            0x3000_0000,
            "/usr/libexec/containermanagerd",
            &extras,
            true,
        )
        .unwrap();
        assert_eq!(layout.stack_pointer & 15, 0);
        let offset = (layout.stack_pointer - base) as usize;
        let word = |i: usize| {
            u64::from_le_bytes(
                bytes[offset + i * 8..offset + i * 8 + 8]
                    .try_into()
                    .unwrap(),
            )
        };
        assert_eq!(word(0), 0x3000_0000);
        assert_eq!(word(1), 3);
        let s0 = (word(2) - base) as usize;
        let s1 = (word(3) - base) as usize;
        let s2 = (word(4) - base) as usize;
        assert!(bytes[s0..].starts_with(b"/usr/libexec/containermanagerd\0"));
        assert!(bytes[s1..].starts_with(b"--runmode=agent\0"));
        assert!(bytes[s2..].starts_with(b"--kernel-upcall=no\0"));
        assert_eq!(word(5), 0);
    }

    #[test]
    fn invalid_or_overflowing_inputs_do_not_mutate_stack() {
        let mut bytes = vec![0xa5; 4096];
        for (base, header, path) in [(u64::MAX, 1, "/app"), (0, 0, "/app"), (0, 1, "bad\0path")] {
            assert!(build_stack(&mut bytes, base, header, path).is_err());
            assert!(bytes.iter().all(|b| *b == 0xa5));
        }
    }

    #[test]
    fn format_tz_for_offset_uses_iana_etc_gmt_for_whole_hours_and_gmt_for_fractional() {
        assert_eq!(format_tz_for_offset(0), "TZ=UTC");
        assert_eq!(format_tz_for_offset(8 * 3600), "TZ=Etc/GMT-8");
        assert_eq!(format_tz_for_offset(-5 * 3600), "TZ=Etc/GMT+5");
        assert_eq!(format_tz_for_offset(14 * 3600), "TZ=Etc/GMT-14");
        assert_eq!(format_tz_for_offset(-12 * 3600), "TZ=Etc/GMT+12");
        assert_eq!(format_tz_for_offset(5 * 3600 + 30 * 60), "TZ=GMT+0530");
        assert_eq!(format_tz_for_offset(-(3 * 3600 + 30 * 60)), "TZ=GMT-0330");
        assert!(is_iana_tz_env("Asia/Shanghai"));
        assert!(is_iana_tz_env(":Asia/Shanghai"));
        assert!(is_iana_tz_env("UTC"));
        assert!(!is_iana_tz_env("GMT+0800"));
        assert!(!is_iana_tz_env("../etc/passwd"));
    }

    #[test]
    fn build_stack_full_injects_tz_when_missing() {
        let mut bytes = vec![0u8; 8192];
        let base = 0x4000_0000;
        let layout = build_stack_full(
            &mut bytes,
            base,
            0x5000_0000,
            "/System/Library/CoreServices/SpringBoard.app/SpringBoard",
            &["/System/Library/CoreServices/SpringBoard.app/SpringBoard"],
            &["HOME=/var/mobile"],
        )
        .unwrap();
        let offset = (layout.stack_pointer - base) as usize;
        let word = |i: usize| {
            u64::from_le_bytes(
                bytes[offset + i * 8..offset + i * 8 + 8]
                    .try_into()
                    .unwrap(),
            )
        };
        let mut env_strings = Vec::new();
        let mut idx = 4;
        while word(idx) != 0 {
            let off = (word(idx) - base) as usize;
            let s = bytes[off..].split(|b| *b == 0).next().unwrap();
            env_strings.push(std::str::from_utf8(s).unwrap().to_string());
            idx += 1;
        }
        let tz = env_strings
            .iter()
            .find(|e| e.starts_with("TZ="))
            .expect("build_stack_full must inject TZ");
        assert!(
            tz == "TZ=UTC"
                || tz.starts_with("TZ=Etc/GMT")
                || tz.starts_with("TZ=GMT")
                || tz.contains('/'),
            "unexpected TZ value: {tz}"
        );
    }
}
