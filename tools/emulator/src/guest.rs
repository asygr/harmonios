//! Entering and leaving guest code.
//!
//! The device path enters the guest with `hm_enter_guest_stack` from
//! `native/abi/guest_stack.S`: switch to the guest's stack, call the entry with
//! the guest's `mach_header` in `x0`, restore the host stack afterwards. The
//! same sequence is needed here, and it is the only assembly in the emulator.
//!
//! On return the guest's `x0` is the result. There is no dyld and no destructor
//! pass, so "returned" is a complete run: reporting anything else would invent
//! lifecycle the harness does not implement.

use crate::backend::Backend;
use crate::image::Image;
use crate::recover;
use crate::signals;
use harmonios_runtime::host::trap::class_label;
use harmonios_runtime::host::{LoadedSharedCache, Stop};
use std::ffi::CString;
use std::path::Path;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

/// 16 MiB guest main stack, matching the device bootstrap order of magnitude.
const GUEST_STACK_SIZE: usize = 16 * 1024 * 1024;

static PROCESS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static CURRENT_PROCESS: std::cell::Cell<*mut harmonios_runtime::darwin::Process> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
    static CURRENT_WORKER_WORKLOOP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub fn worker_workloop() -> u64 {
    CURRENT_WORKER_WORKLOOP.with(|c| c.get())
}

pub fn set_worker_workloop(workloop: u64) {
    CURRENT_WORKER_WORKLOOP.with(|c| c.set(workloop));
}

pub fn process() -> *mut harmonios_runtime::darwin::Process {
    let tls = CURRENT_PROCESS.with(|c| c.get());
    if !tls.is_null() {
        return tls;
    }
    PROCESS.load(Ordering::Acquire) as *mut harmonios_runtime::darwin::Process
}

pub fn replace_process(process: *mut harmonios_runtime::darwin::Process) {
    PROCESS.store(process as u64, Ordering::Release);
}

pub fn set_process(process: *mut harmonios_runtime::darwin::Process) {
    let _ = PROCESS.compare_exchange(
        0,
        process as u64,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    CURRENT_PROCESS.with(|c| c.set(process));
}

pub fn set_thread_process(process: *mut harmonios_runtime::darwin::Process) {
    CURRENT_PROCESS.with(|c| c.set(process));
}

/// The guest's thread-local storage base. `mrs xN, tpidrro_el0` is rewritten to
/// a trap; this value is what the rewrite answers with. A fixed, page-aligned
/// per-thread block is enough for the single guest thread a headless run has.
pub fn tsd_base() -> u64 {
    TSD.with(|value| *value)
}

thread_local! {
    static TSD: u64 = allocate_tsd();
}

fn allocate_tsd() -> u64 {
    // 64 KiB is one thread's worth of TSD pointers with room for the pthread
    // structure the guest may place above it.
    let size = 64 * 1024;
    let mapping = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if mapping == libc::MAP_FAILED {
        return 0;
    }
    // Publish it as guest memory so the runtime's copy_in/copy_out can reach
    // the guest's TLS variables through the same validation as everything else.
    let base = mapping as u64;
    crate::signals::register_region(base, base + size as u64, true);
    base
}

pub struct Outcome {
    pub status: Status,
    pub returned: Option<i64>,
    pub detail: String,
    pub elapsed: std::time::Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Returned,
    Stopped,
}

impl Outcome {
    pub const RETURNED: Status = Status::Returned;

    pub fn status_label(&self) -> &'static str {
        match self.status {
            Status::Returned => "returned",
            Status::Stopped => "stopped",
        }
    }

    pub fn report(&self, image: &Image, backend: &Backend) -> serde_json::Value {
        let sites = signals::sites()
            .into_iter()
            .map(|site| {
                serde_json::json!({
                    "guestPc": format!("{:#x}", image.guest_address(site.guest_pc + image.base)),

                    "instruction": format!("{:#010x}", site.instruction),
                    "count": site.count,
                    "class": class_label(site.class),
                    "nanos": site.nanos,
                    "meanNanos": if site.count == 0 { 0 } else { site.nanos / site.count },
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "schemaVersion": 1,
            "status": self.status_label(),
            "stop": signals::stop_label(),
            "stopPc": if signals::stop_pc() == 0 { serde_json::Value::Null }
                else { serde_json::Value::String(format!("{:#x}", image.guest_address(signals::stop_pc()))) },
            "stopDetail": signals::stop_detail().to_string(),
            "stopSignal": signals::stop_signal(),
            "returned": self.returned,
            "detail": self.detail,
            "elapsedMs": self.elapsed.as_millis() as u64,
            "traps": backend.trap_count(),
            "trapNanos": signals::sites().iter().map(|site| site.nanos).sum::<u64>(),
            "tlsTraps": signals::tls_trap_count(),
            "consoleBytes": backend.console_bytes(),
            "image": {
                "path": image.path.display().to_string(),
                "base": format!("{:#x}", image.base),
                "span": format!("{:#x}", image.span),
                "preferredBase": format!("{:#x}", image.preferred_base),
                "entry": format!("{:#x}", image.entry_address),
                "entryCommand": image.entry_command,
                "fileBytes": image.file_bytes,
                "fixups": image.fixups,
                "arm64e": image.arm64e,
                "pacStripped": image.pac_stripped,
                "segments": image.segments.iter().map(|segment| serde_json::json!({
                    "name": segment.name,
                    "start": format!("{:#x}", segment.start),
                    "end": format!("{:#x}", segment.end),
                    "writable": segment.writable,
                    "executable": segment.executable,
                })).collect::<Vec<_>>(),
                "rewrites": image.rewrites.iter().map(|rewrite| serde_json::json!({
                    "guestAddress": format!("{:#x}", image.guest_address(rewrite.address)),
                    "original": format!("{:#010x}", rewrite.original),
                    "replacement": format!("{:#010x}", rewrite.replacement),
                    "reason": rewrite.reason,
                })).collect::<Vec<_>>(),
            },
            "trapSites": sites,
            "console": backend.console_text(),
        })
    }
}

pub fn run(image: &Image, backend: &Backend, max_traps: u64) -> Result<Outcome, String> {
    let _stack = signals::SignalStack::new()?;
    signals::reset(image, max_traps);
    signals::install()?;
    set_process(backend.process());
    // Attach this host thread so the runtime's per-thread Mach/TSD state is
    // available to the dispatcher, exactly as the device does for its root
    // thread.
    let port = unsafe {
        harmonios_runtime::darwin::hm_process_attach_thread(
            backend.process(),
            backend.process() as u64,
            tsd_base(),
        )
    };
    if port == 0 {
        return Err("attach the guest root thread".into());
    }

    let stack = GuestStack::new(GUEST_STACK_SIZE)?;
    // x0 carries the image's mach header, as the device entry contract expects.
    let header = image.base;
    let started = std::time::Instant::now();
    backend.write_log(&format!(
        "enter entry={:#x} stack={:#x} size={:#x} header={:#x}",
        image.entry_address,
        stack.top,
        GUEST_STACK_SIZE,
        header
    ));

    // Publish the recovery point before guest code can trap. A trap the harness
    // cannot answer jumps back here instead of killing the process, so the run
    // still produces a report with its console output and trap table.
    let recovered = unsafe { recover::sigsetjmp(recover::buffer_ptr(), 1) };
    recover::set_armed(recovered == 0);
    let returned = if recovered == 0 {
        Some(unsafe { enter_guest(image.entry_address, stack.top, header) })
    } else {
        None
    };
    recover::set_armed(false);
    let elapsed = started.elapsed();
    unsafe {
        harmonios_runtime::darwin::hm_process_detach_thread(backend.process());
    }

    let stop = signals::stop();
    let outcome = match (stop, returned) {
        (Stop::None, Some(value)) => Outcome {
            status: Status::Returned,
            returned: Some(value as i64),
            detail: String::new(),
            elapsed,
        },
        (Stop::None, None) => Outcome {
            status: Status::Returned,
            returned: Some(0),
            detail: "dispatch_main / bsdthread_terminate".into(),
            elapsed,
        },
        _ => Outcome {
            status: Status::Stopped,
            returned: None,
            detail: format!(
                "{} at guest pc {:#x}",
                signals::stop_label(),
                image.guest_address(signals::stop_pc())
            ),
            elapsed,
        },
    };
    backend.note_traps(signals::trap_count());
    Ok(outcome)
}

/// Boot a real iOS Mach-O executable (e.g. `/sbin/launchd`) through the mapped
/// `dyld_shared_cache` and Apple's `dyld` entry point.
pub fn run_dyld_with_bootstrap(
    host_image_path: &Path,
    guest_exe_path: &str,
    cache: &LoadedSharedCache,
    backend: &Backend,
    max_traps: u64,
    run_ms: u64,
    bootstrap_gid: Option<harmonios_runtime::mach_hub::GlobalPortId>,
) -> Result<Outcome, String> {
    if let Some(gid) = bootstrap_gid {
        unsafe {
            let proc_ref = &*backend.process();
            if let Some(local) = harmonios_runtime::mach_hub::MachHub::global()
                .import_port_from_spawn(proc_ref, gid)
            {
                harmonios_runtime::darwin::vpm_proc::set_pending_bootstrap_gid(
                    backend.pid(),
                    Some(gid),
                );
                if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                    eprintln!(
                        "[guest] pid={} imported bootstrap {gid:?} -> local={local:#x}",
                        backend.pid()
                    );
                }
            }
        }
    }
    run_dyld(host_image_path, guest_exe_path, cache, backend, max_traps, run_ms)
}

pub fn run_dyld_with_args(
    exe_file: &Path,
    guest_exe_path: &str,
    guest_argv: &[String],
    guest_envp: &[String],
    cache: &LoadedSharedCache,
    backend: &Backend,
    max_traps: u64,
    run_ms: u64,
) -> Result<Outcome, String> {
    run_dyld_inner(
        exe_file,
        guest_exe_path,
        guest_argv,
        guest_envp,
        cache,
        backend,
        max_traps,
        run_ms,
        true,
    )
}

pub fn run_dyld(
    exe_file: &Path,
    guest_exe_path: &str,
    cache: &LoadedSharedCache,
    backend: &Backend,
    max_traps: u64,
    run_ms: u64,
) -> Result<Outcome, String> {
    run_dyld_inner(
        exe_file,
        guest_exe_path,
        &[],
        &[],
        cache,
        backend,
        max_traps,
        run_ms,
        true,
    )
}

/// Run a guest Mach-O inside an already-initialized shared `LoadedSharedCache`
/// and `signals` table, isolating `Process` via TLS (`CURRENT_PROCESS`).
pub fn run_dyld_in_process(
    exe_file: &Path,
    guest_exe_path: &str,
    cache: &LoadedSharedCache,
    backend: &Backend,
    max_traps: u64,
    run_ms: u64,
) -> Result<Outcome, String> {
    run_dyld_inner(
        exe_file,
        guest_exe_path,
        &[],
        &[],
        cache,
        backend,
        max_traps,
        run_ms,
        false,
    )
}

pub fn run_dyld_in_process_with_args(
    exe_file: &Path,
    guest_exe_path: &str,
    guest_argv: &[String],
    guest_envp: &[String],
    cache: &LoadedSharedCache,
    backend: &Backend,
    max_traps: u64,
    run_ms: u64,
) -> Result<Outcome, String> {
    run_dyld_inner(
        exe_file,
        guest_exe_path,
        guest_argv,
        guest_envp,
        cache,
        backend,
        max_traps,
        run_ms,
        false,
    )
}

fn run_dyld_inner(
    exe_file: &Path,
    guest_exe_path: &str,
    guest_argv: &[String],
    guest_envp: &[String],
    cache: &LoadedSharedCache,
    backend: &Backend,
    max_traps: u64,
    run_ms: u64,
    reset_signals: bool,
) -> Result<Outcome, String> {
    let _stack = signals::SignalStack::new()?;
    let exe_bytes = std::fs::read(exe_file)
        .map_err(|e| format!("read {}: {e}", exe_file.display()))?;
    let parsed = harmonios_runtime::macho::parse(&exe_bytes)?;
    let loaded: Vec<_> = parsed
        .segments
        .iter()
        .filter(|s| s.protection != 0 && s.name != "__PAGEZERO" && s.vm_size != 0)
        .collect();
    let pref = loaded
        .iter()
        .map(|s| s.vm_address)
        .min()
        .ok_or("executable has no loadable segments")?;
    let span = loaded
        .iter()
        .map(|s| s.vm_address + s.vm_size - pref)
        .max()
        .ok_or("executable has no loadable segments")?;
    let span = harmonios_runtime::host::memory::round_up_page(span);
    let app_base = harmonios_runtime::host::memory::reserve(span)?;
    for seg in &loaded {
        let start = app_base + (seg.vm_address - pref);
        let ptr = harmonios_runtime::host::memory::map_fixed(start, seg.vm_size, true)?;
        if seg.file_size > 0 {
            let src = &exe_bytes
                [seg.file_offset as usize..(seg.file_offset + seg.file_size) as usize];
            let lead = (start - (ptr as u64)) as usize;
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr(), (ptr as *mut u8).add(lead), src.len());
            }
        }
        let exec = (seg.protection & 4) != 0;
        let writ = (seg.protection & 2) != 0;
        unsafe {
            harmonios_runtime::host::memory::protect(
                ptr,
                seg.vm_size,
                exec,
                writ,
            )?;
        }
    }

    if reset_signals {
        signals::reset_range(cache.base, cache.base + cache.region_size, max_traps);
        signals::install()?;
        replace_process(backend.process());
    } else {
        set_thread_process(backend.process());
    }
    signals::register_region(app_base, app_base + span, true);

    crate::metal_bridge::init_for_process(cache, backend.pid(), guest_exe_path);
    if crate::metal_bridge::should_register_metal(guest_exe_path) {
        let main_pc = parsed
            .entry_vm_address
            .map(|vm| app_base + (vm - pref))
            .or_else(|| parsed.entry_file_offset.map(|off| app_base + off))
            .unwrap_or(0);
        if main_pc != 0 {
            if let Err(e) = crate::metal_bridge::install_main_entry_hook(main_pc) {
                eprintln!("[metal_bridge] install_main_entry_hook({guest_exe_path}) failed: {e}");
            }
        }
    }

    let stack = GuestStack::new(GUEST_STACK_SIZE)?;
    let stack_start = stack.top - GUEST_STACK_SIZE as u64;
    let c_exe = CString::new(guest_exe_path).map_err(|e| e.to_string())?;
    let c_argv_owned: Vec<CString> = if guest_argv.is_empty() {
        vec![c_exe.clone()]
    } else {
        guest_argv
            .iter()
            .filter_map(|s| CString::new(s.as_str()).ok())
            .collect()
    };
    let c_argv: Vec<*const i8> = c_argv_owned.iter().map(|s| s.as_ptr()).collect();
    let c_envp_owned: Vec<CString> = guest_envp
        .iter()
        .filter_map(|s| CString::new(s.as_str()).ok())
        .collect();
    let c_envp: Vec<*const i8> = c_envp_owned.iter().map(|s| s.as_ptr()).collect();
    let mut sp_out = 0u64;
    let rc = unsafe {
        harmonios_runtime::bootstrap::hm_build_boot_stack_full(
            stack_start as *mut u8,
            GUEST_STACK_SIZE,
            app_base,
            c_exe.as_ptr(),
            c_argv.as_ptr(),
            c_argv.len(),
            if c_envp.is_empty() {
                std::ptr::null()
            } else {
                c_envp.as_ptr()
            },
            c_envp.len(),
            &mut sp_out,
        )
    };
    if rc != 0 {
        return Err(format!("hm_build_boot_stack_full failed: {rc}"));
    }

    unsafe {
        harmonios_runtime::darwin::hm_process_set_wait_hooks(
            backend.process(),
            Some(emulator_wait_leave),
            Some(emulator_wait_enter),
        );
        harmonios_runtime::darwin::hm_process_set_dynamic_thread_validator(
            backend.process(),
            Some(emulator_validate_dynamic_thread),
        );
        harmonios_runtime::darwin::hm_process_set_vm_map(
            backend.process(),
            Some(emulator_vm_map),
        );
        harmonios_runtime::darwin::hm_process_set_map_file(
            backend.process(),
            Some(emulator_map_file),
        );
        harmonios_runtime::darwin::hm_process_set_vm_reallocate(
            backend.process(),
            Some(emulator_vm_reallocate),
        );
        harmonios_runtime::darwin::hm_process_set_memory(
            backend.process(),
            Some(crate::backend::copy_in),
            Some(crate::backend::copy_out),
            cache.base,
        );
        harmonios_runtime::darwin::hm_process_set_vm_protect(
            backend.process(),
            Some(emulator_vm_protect),
            cache as *const LoadedSharedCache as *const c_void,
        );
        harmonios_runtime::darwin::hm_process_set_resolve_file_id(
            backend.process(),
            Some(harmonios_runtime::host::cache::cache_resolve_file_id),
        );
        harmonios_runtime::darwin::hm_process_set_executable(
            backend.process(),
            c_exe.as_ptr(),
            guest_exe_path.len(),
        );
        harmonios_runtime::darwin::hm_process_set_main_stack(
            backend.process(),
            stack.top,
            GUEST_STACK_SIZE as u64,
        );
    }
    let port = unsafe {
        harmonios_runtime::darwin::hm_process_attach_thread(
            backend.process(),
            backend.process() as u64,
            tsd_base(),
        )
    };
    if port == 0 {
        return Err("attach the guest root thread".into());
    }

    let stop_workers = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut worker_handles =
        spawn_dynamic_workers(backend.process() as usize, stop_workers.clone());
    worker_handles.extend(spawn_workqueue_workers(
        backend.process() as usize,
        stop_workers.clone(),
    ));
    #[cfg(unix)]
    if let Some(pump) = harmonios_runtime::mach_hub::start_ipc_poll_pump(
        harmonios_runtime::mach_hub::MachHub::global(),
        backend.process() as usize,
        backend.pid(),
        stop_workers.clone(),
    ) {
        if let Some(transport) = harmonios_runtime::mach_hub::ipc_transport() {
            let _ = transport.register_process(backend.pid(), &guest_exe_path);
        }
        worker_handles.push(pump);
    }
    let started = std::time::Instant::now();
    if guest_exe_path == "/usr/libexec/xpcproxy" {
        harmonios_runtime::darwin::vpm_proc::register_process(
            backend.pid(),
            1,
            0,
            0,
            "/usr/libexec/xpcproxy",
        );
    }
    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
        eprintln!(
            "[guest] enter_guest pid={} exec={guest_exe_path} app_base={app_base:#x}",
            backend.pid()
        );
    }
    let recovered = unsafe { recover::sigsetjmp(recover::buffer_ptr(), 1) };
    recover::set_armed(recovered == 0);
    let returned = if recovered == 0 {
        Some(unsafe { enter_guest(cache.dyld_entry, sp_out, app_base) })
    } else {
        None
    };
    recover::set_armed(false);
    let elapsed = started.elapsed();
    if returned.is_none()
        && (std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
            || signals::stop() != Stop::None
            || guest_exe_path.contains("SpringBoard"))
    {
        let stop_pc = signals::stop_pc();
        eprintln!(
            "[guest] main_unwound pid={} exec={guest_exe_path} stop={} pc={stop_pc:#x} (cache+{:#x}) traps={}",
            backend.pid(),
            signals::stop_label(),
            stop_pc.wrapping_sub(cache.base),
            signals::trap_count(),
        );
    }
    if run_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(run_ms));
    }
    stop_workers.store(true, Ordering::Release);
    // Avoid blocking forever on a worker parked inside mach_msg/kevent after
    // launchd enters dispatch_main().
    if run_ms == 0 {
        for handle in worker_handles {
            let _ = handle.join();
        }
    }
    unsafe {
        harmonios_runtime::darwin::hm_process_detach_thread(backend.process());
    }
    let stop = signals::stop();
    backend.note_traps(signals::trap_count());
    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
        eprintln!(
            "[guest] exit_guest pid={} exec={guest_exe_path} traps={} stop={:?} returned={returned:?}",
            backend.pid(),
            backend.trap_count(),
            stop
        );
    }
    let outcome = match (stop, returned) {
        (Stop::None, Some(value)) => Outcome {
            status: Status::Returned,
            returned: Some(value as i64),
            detail: String::new(),
            elapsed,
        },
        (Stop::None, None) => Outcome {
            status: Status::Returned,
            returned: Some(0),
            detail: "dispatch_main / bsdthread_terminate".into(),
            elapsed,
        },
        _ => Outcome {
            status: Status::Stopped,
            returned: None,
            detail: format!(
                "{} at host pc {:#x} (cache+{:#x})",
                signals::stop_label(),
                signals::stop_pc(),
                signals::stop_pc().wrapping_sub(cache.base)
            ),
            elapsed,
        },
    };
    Ok(outcome)
}

struct GuestStack {
    _mapping: *mut u8,
    top: u64,
    _size: usize,
}

impl GuestStack {
    fn new(size: usize) -> Result<Self, String> {
        let page = 0x4000usize;
        // One guard page below the stack so an overflow faults instead of
        // silently running into whatever the host mapped next.
        let total = size + page;
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if mapping == libc::MAP_FAILED {
            return Err(format!(
                "guest stack: {}",
                std::io::Error::last_os_error()
            ));
        }
        let base = mapping as *mut u8;
        if unsafe { libc::mprotect(base as *mut c_void, page, libc::PROT_NONE) } != 0 {
            unsafe { libc::munmap(base as *mut c_void, total) };
            return Err("guard the guest stack".into());
        }
        let start = base as u64 + page as u64;
        let top = start + size as u64;
        crate::signals::register_region(start, top, true);
        Ok(Self {
            _mapping: base,
            top,
            _size: total,
        })
    }
}

impl Drop for GuestStack {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self._mapping as *mut c_void, self._size);
        }
    }
}

extern "C" {
    /// Save the host callee-saved registers, switch to `stack`, call `entry`
    /// with `header` in `x0`, restore, and return the guest's `x0`.
    fn hm_emulator_enter_guest(entry: u64, stack: u64, header: u64) -> u64;
    fn hm_emulator_enter_guest_regs(entry: u64, stack: u64, regs: *const u64) -> u64;
}

unsafe fn enter_guest(entry: u64, stack: u64, header: u64) -> u64 {
    unsafe { hm_emulator_enter_guest(entry, stack, header) }
}

unsafe extern "C" fn emulator_wait_leave() {}

unsafe extern "C" fn emulator_wait_enter() {}

unsafe extern "C" fn emulator_validate_dynamic_thread(
    _context: *const c_void,
    pc: u64,
    sp: u64,
    _flags: u32,
) -> u32 {
    if pc == 0 || sp == 0 || (sp & 15) != 0 {
        return 22; // EINVAL
    }
    0
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DynamicThreadState {
    x: [u64; 29],
    fp: u64,
    lr: u64,
    sp: u64,
    pc: u64,
    cpsr: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DynamicThreadStart {
    id: u64,
    port: u32,
    slot: u32,
    state: DynamicThreadState,
}

#[allow(improper_ctypes)]
extern "C" {
    fn hm_process_get_bsdthread_registration(
        process: *const harmonios_runtime::darwin::Process,
        thread_start: *mut u64,
        workqueue_entry: *mut u64,
        tsd_offset: *mut u64,
        dispatch_queue_offset: *mut u64,
    ) -> bool;
    fn hm_process_pop_dynamic_thread(
        process: *const harmonios_runtime::darwin::Process,
        slot: u32,
        out: *mut DynamicThreadStart,
    ) -> bool;
    fn hm_process_wait_dynamic_thread(
        process: *const harmonios_runtime::darwin::Process,
        timeout_ms: u32,
    );
    fn hm_process_attach_dynamic_thread(
        process: *const harmonios_runtime::darwin::Process,
        slot: u32,
        tsd: u64,
    ) -> u32;
    fn hm_process_finish_dynamic_thread(
        process: *const harmonios_runtime::darwin::Process,
        slot: u32,
    );
    fn hm_process_pthread_layout(
        process: *const harmonios_runtime::darwin::Process,
        size_and_mach_offset: *mut u32,
    ) -> bool;
    fn hm_process_attach_thread(
        process: *const harmonios_runtime::darwin::Process,
        id: u64,
        tsd: u64,
    ) -> u32;
    fn hm_process_workqueue_epoch(process: *const harmonios_runtime::darwin::Process) -> u64;
    fn hm_process_wait_workqueue(
        process: *const harmonios_runtime::darwin::Process,
        observed_epoch: u64,
        timeout_ms: u32,
    );
    fn hm_process_pop_workloop_event(
        process: *const harmonios_runtime::darwin::Process,
        output: *mut u8,
    ) -> bool;
    fn hm_process_finish_workloop(
        process: *const harmonios_runtime::darwin::Process,
        ident: u64,
    );
    fn hm_process_next_machport_workloop(
        process: *const harmonios_runtime::darwin::Process,
    ) -> u64;
    fn hm_process_pop_machport_event_with_data(
        process: *const harmonios_runtime::darwin::Process,
        workloop: u64,
        output: *mut u8,
        data_bottom: u64,
        data_size: u64,
        data_left: *mut u64,
    ) -> bool;
    fn hm_process_next_manager_event(process: *const harmonios_runtime::darwin::Process) -> bool;
    fn hm_process_pop_manager_event_with_data(
        process: *const harmonios_runtime::darwin::Process,
        output: *mut u8,
        data_bottom: u64,
        data_size: u64,
        data_left: *mut u64,
    ) -> bool;
    fn hm_process_finish_manager(process: *const harmonios_runtime::darwin::Process);
    fn hm_process_finish_timer(process: *const harmonios_runtime::darwin::Process);
    fn hm_process_pop_root_thread(
        process: *const harmonios_runtime::darwin::Process,
        priority: *mut u32,
    ) -> bool;
}

fn spawn_workqueue_workers(
    proc_addr: usize,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Vec<std::thread::JoinHandle<()>> {
    let anon_mutex = std::sync::Arc::new(std::sync::Mutex::new(()));
    let pop_mutex = std::sync::Arc::new(std::sync::Mutex::new(()));
    let active_workloops = std::sync::Arc::new((
        std::sync::Mutex::new(std::collections::HashSet::<u64>::new()),
        std::sync::Condvar::new(),
    ));
    let mut handles = Vec::new();
    let count: u32 = std::env::var("HM_WQ_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(16)
        .clamp(1, 24);
    for slot in 0..count {
        let stop = stop.clone();
        let _anon_mutex = anon_mutex.clone();
        let pop_mutex = pop_mutex.clone();
        let active_workloops = active_workloops.clone();
        let handle = std::thread::Builder::new()
            .name(format!("hm-wq-{slot}"))
            .spawn(move || {
                const GUARD: usize = 0x4000;
                const STACK_SIZE: usize = 0x10_0000;
                const PTHREAD_RESERVE: usize = 0x4000;
                const KEVENT_DATA_SIZE: u64 = 32 * 1024;
                let total = GUARD + STACK_SIZE;
                let alloc = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        total,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANON,
                        -1,
                        0,
                    )
                };
                if alloc == libc::MAP_FAILED {
                    return;
                }
                let _ = unsafe { libc::mprotect(alloc, GUARD, libc::PROT_NONE) };
                let self_ptr = (alloc as usize + total - PTHREAD_RESERVE) as u64;
                let stack_bottom = (alloc as usize + GUARD) as u64;
                signals::register_region(stack_bottom, (alloc as usize + total) as u64, true);
                let proc_ptr = proc_addr as *mut harmonios_runtime::darwin::Process;
                set_thread_process(proc_ptr);
                let Ok(_sig_stack) = signals::SignalStack::new() else {
                    let _ = unsafe { libc::munmap(alloc, total) };
                    return;
                };
                let _ = signals::install();
                let worker_id = 0x10000u64 + slot as u64;
                let mut attached_port = 0u32;
                let mut initialized = false;

                while !stop.load(Ordering::Acquire) {
                    let mut start = 0u64;
                    let mut entry = 0u64;
                    let mut tsd = 0u64;
                    let mut dq = 0u64;
                    let mut layout = [0u32; 2];
                    let registered = unsafe {
                        hm_process_get_bsdthread_registration(
                            proc_ptr,
                            &mut start,
                            &mut entry,
                            &mut tsd,
                            &mut dq,
                        )
                    };
                    if !registered
                        || entry == 0
                        || tsd == 0
                        || !unsafe { hm_process_pthread_layout(proc_ptr, layout.as_mut_ptr()) }
                        || (layout[0] as usize) > PTHREAD_RESERVE
                    {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    let wq_epoch = unsafe { hm_process_workqueue_epoch(proc_ptr) };
                    let mut event = [0u8; 72];
                    let mut priority = 0u32;
                    let mut workloop = 0u64;
                    let event_list = self_ptr - 0x1000;
                    let data_top = event_list - 16;
                    let data_bottom = data_top - KEVENT_DATA_SIZE;
                    let mut data_left = KEVENT_DATA_SIZE;
                    let (timer_event, workloop_event, machport_event, manager_event, popped_root) = {
                        let _pop_guard = pop_mutex.lock().unwrap_or_else(|e| e.into_inner());
                        let popped_event =
                            unsafe { hm_process_pop_workloop_event(proc_ptr, event.as_mut_ptr()) };
                        let event_filter = if popped_event {
                            i16::from_le_bytes([event[8], event[9]])
                        } else {
                            0
                        };
                        let timer_event = popped_event && event_filter == -7;
                        let workloop_event = popped_event && !timer_event;
                        if workloop_event {
                            workloop = u64::from_le_bytes(event[0..8].try_into().unwrap());
                        }
                        let mut machport_event = false;
                        if !popped_event {
                            let ready = unsafe { hm_process_next_machport_workloop(proc_ptr) };
                            if ready != 0 {
                                machport_event = unsafe {
                                    hm_process_pop_machport_event_with_data(
                                        proc_ptr,
                                        ready,
                                        event.as_mut_ptr(),
                                        data_bottom,
                                        KEVENT_DATA_SIZE,
                                        &mut data_left,
                                    )
                                };
                                if machport_event {
                                    workloop = ready;
                                }
                            }
                        }
                        let workloop_upcall = workloop_event || machport_event;
                        let manager_event = !workloop_upcall
                            && !timer_event
                            && unsafe { hm_process_next_manager_event(proc_ptr) }
                            && unsafe {
                                hm_process_pop_manager_event_with_data(
                                    proc_ptr,
                                    event.as_mut_ptr(),
                                    data_bottom,
                                    KEVENT_DATA_SIZE,
                                    &mut data_left,
                                )
                            };
                        let event_upcall = workloop_upcall || timer_event || manager_event;
                        let popped_root = !event_upcall
                            && unsafe { hm_process_pop_root_thread(proc_ptr, &mut priority) };
                        (timer_event, workloop_event, machport_event, manager_event, popped_root)
                    };
                    let workloop_upcall = workloop_event || machport_event;
                    let anonymous_event = timer_event || manager_event;
                    let event_upcall = workloop_upcall || anonymous_event;
                    if !event_upcall && !popped_root {
                        unsafe { hm_process_wait_workqueue(proc_ptr, wq_epoch, 10) };
                        continue;
                    }
                    if event_upcall {
                        priority = u32::from_le_bytes(event[12..16].try_into().unwrap());
                    }
                    unsafe {
                        if dq != 0 {
                            ((self_ptr + tsd + dq) as *mut u64).write_unaligned(workloop);
                        }
                        let wlh_ptr = (self_ptr + tsd + 216) as *mut u64;
                        let wlh = wlh_ptr.read_unaligned();
                        if (wlh & !1u64) == !3u64 {
                            wlh_ptr.write_unaligned(0);
                        }
                    }
                    let qos_bits = (priority >> 8) & 0x3f;
                    let is_event_manager = anonymous_event && (priority & 0x0200_0000) != 0;
                    let qos = if is_event_manager {
                        0u32
                    } else if qos_bits != 0 {
                        qos_bits.trailing_zeros() + 1
                    } else {
                        4u32
                    };
                    if event_upcall && !is_event_manager && qos_bits == 0 {
                        let patched = priority | 0x0800;
                        event[12..16].copy_from_slice(&patched.to_le_bytes());
                    }
                    if attached_port == 0 {
                        attached_port = unsafe {
                            hm_process_attach_thread(proc_ptr, worker_id, self_ptr + tsd)
                        };
                        if attached_port == 0 {
                            break;
                        }
                        unsafe {
                            ((self_ptr + tsd + layout[1] as u64) as *mut u64)
                                .write_unaligned(attached_port as u64);
                        }
                    }
                    unsafe {
                        ((event_list - 8) as *mut u64).write_unaligned(workloop);
                        std::ptr::copy_nonoverlapping(
                            event.as_ptr(),
                            event_list as *mut u8,
                            event.len(),
                        );
                    }
                    let worker_sp = if (machport_event || manager_event)
                        && data_left < KEVENT_DATA_SIZE
                    {
                        ((data_bottom + data_left) - 0x100) & !15u64
                    } else {
                        (event_list - 0x100) & !15u64
                    };
                    let upcall_kind_flags = if workloop_upcall {
                        0x0040_0000u64 | 0x0008_0000u64
                    } else if anonymous_event {
                        if is_event_manager {
                            0x0010_0000u64 | 0x0008_0000u64
                        } else {
                            0x0008_0000u64
                        }
                    } else {
                        0u64
                    };
                    let prio_flags = if is_event_manager {
                        0u64
                    } else {
                        0x0000_4000u64 | qos as u64
                    };
                    let flags = upcall_kind_flags
                        | 0x0020_0000u64
                        | 0x0004_0000u64
                        | prio_flags
                        | if initialized { 0x0002_0000u64 } else { 0 }
                        | if (priority & 0x8000_0000) != 0 {
                            0x0001_0000u64
                        } else {
                            0
                        }
                        | if (priority & 0x0800_0000) != 0 {
                            0x0100_0000u64
                        } else {
                            0
                        };
                    let _wl_guard = if workloop != 0 {
                        let (lock, cv) = &*active_workloops;
                        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !active.insert(workloop) {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                            let (guard, _) = cv
                                .wait_timeout(active, std::time::Duration::from_millis(10))
                                .unwrap_or_else(|e| e.into_inner());
                            active = guard;
                        }
                        struct WorkloopLease(
                            std::sync::Arc<(
                                std::sync::Mutex<std::collections::HashSet<u64>>,
                                std::sync::Condvar,
                            )>,
                            u64,
                        );
                        impl Drop for WorkloopLease {
                            fn drop(&mut self) {
                                let (lock, cv) = &*self.0;
                                if let Ok(mut set) = lock.lock() {
                                    set.remove(&self.1);
                                    cv.notify_all();
                                }
                            }
                        }
                        Some(WorkloopLease(active_workloops.clone(), workloop))
                    } else {
                        None
                    };
                    let _anon_guard: Option<()> = None;
                    let regs = [
                        self_ptr,
                        attached_port as u64,
                        stack_bottom,
                        if event_upcall { event_list } else { 0 },
                        flags,
                        if event_upcall { 1 } else { 0 },
                    ];
                    if std::env::var_os("HM_TRACE_WQ").is_some() {
                        eprintln!(
                            "wq[{slot}] enter wl={workloop:#x} upcall={event_upcall} mgr={manager_event} tmr={timer_event} mp={machport_event} port={attached_port:#x}"
                        );
                    }
                    set_worker_workloop(workloop);
                    let recovered = unsafe { recover::sigsetjmp(recover::buffer_ptr(), 1) };
                    recover::set_armed(recovered == 0);
                    if recovered == 0 {
                        let _ = unsafe {
                            hm_emulator_enter_guest_regs(entry, worker_sp, regs.as_ptr())
                        };
                    }
                    set_worker_workloop(0);
                    if std::env::var_os("HM_TRACE_WQ").is_some() {
                        eprintln!(
                            "wq[{slot}] exit wl={workloop:#x} recovered={recovered} stop={} pc={:#x}",
                            signals::stop_label(),
                            signals::stop_pc()
                        );
                    }
                    recover::set_armed(false);
                    initialized = true;
                    unsafe {
                        if workloop != 0 {
                            hm_process_finish_workloop(proc_ptr, workloop);
                        }
                        if manager_event {
                            hm_process_finish_manager(proc_ptr);
                        }
                        if timer_event {
                            hm_process_finish_timer(proc_ptr);
                        }
                        // Clear per-upcall libdispatch TSD pointers (matches
                        // native/platform/execution_probe/workers.cpp).
                        for offset in [
                            0x28u64, 0xa0, 0xa8, 0xb0, 0xb8, 0xc8, 0xd8, 0xe0, 0xe8, 0xf0,
                        ] {
                            ((self_ptr + tsd + offset) as *mut u64).write_unaligned(0);
                        }
                        if dq != 0 {
                            ((self_ptr + tsd + dq) as *mut u64).write_unaligned(0);
                        }
                    }
                }
                let _ = unsafe { libc::munmap(alloc, total) };
            });
        if let Ok(h) = handle {
            handles.push(h);
        }
    }
    handles
}

fn spawn_dynamic_workers(
    proc_addr: usize,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Vec<std::thread::JoinHandle<()>> {
    let mut handles = Vec::new();
    for slot in 0..32u32 {
        let stop = stop.clone();
        let handle = std::thread::Builder::new()
            .name(format!("hm-dyn-{slot}"))
            .spawn(move || {
                let proc_ptr = proc_addr as *mut harmonios_runtime::darwin::Process;
                set_thread_process(proc_ptr);
                let Ok(_sig_stack) = signals::SignalStack::new() else {
                    return;
                };
                let _ = signals::install();
                while !stop.load(Ordering::Acquire) {
                    let mut start = DynamicThreadStart::default();
                    let popped = unsafe { hm_process_pop_dynamic_thread(proc_ptr, slot, &mut start) };
                    if !popped {
                        let t0 = std::time::Instant::now();
                        unsafe { hm_process_wait_dynamic_thread(proc_ptr, 50) };
                        // Prevent busy-spinning across all 32 worker slots when
                        // another slot is queued or the process is stopping.
                        if t0.elapsed() < std::time::Duration::from_millis(1) {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        continue;
                    }
                    let mut ignored_start = 0u64;
                    let mut ignored_entry = 0u64;
                    let mut tsd_offset = 224u64;
                    let mut ignored_dq = 0u64;
                    unsafe {
                        hm_process_get_bsdthread_registration(
                            proc_ptr,
                            &mut ignored_start,
                            &mut ignored_entry,
                            &mut tsd_offset,
                            &mut ignored_dq,
                        );
                    }
                    let initial_tsd = if (start.slot & 0x8000_0000) != 0 {
                        start.state.x[0].wrapping_add(tsd_offset)
                    } else {
                        0
                    };
                    let port = unsafe {
                        hm_process_attach_dynamic_thread(proc_ptr, slot, initial_tsd)
                    };
                    if port != 0 {
                        eprintln!(
                            "dyn[{slot}] enter port={port:#x} pc=+{:#x} sp={:#x}",
                            start.state.pc.wrapping_sub(0),
                            start.state.sp
                        );
                        let regs = [
                            start.state.x[0],
                            start.state.x[1],
                            start.state.x[2],
                            start.state.x[3],
                            start.state.x[4],
                            start.state.x[5],
                        ];
                        let recovered = unsafe { recover::sigsetjmp(recover::buffer_ptr(), 1) };
                        recover::set_armed(recovered == 0);
                        if recovered == 0 {
                            let _ = unsafe {
                                hm_emulator_enter_guest_regs(
                                    start.state.pc,
                                    start.state.sp,
                                    regs.as_ptr(),
                                )
                            };
                        } else {
                            eprintln!(
                                "dyn[{slot}] stopped port={port:#x} stop={} pc={:#x}",
                                signals::stop_label(),
                                signals::stop_pc()
                            );
                        }
                        recover::set_armed(false);
                    }
                    unsafe { hm_process_finish_dynamic_thread(proc_ptr, slot) };
                }
            });
        if let Ok(h) = handle {
            handles.push(h);
        }
    }
    handles
}

unsafe extern "C" fn emulator_vm_map(
    context: *const c_void,
    address: *mut u64,
    size: u64,
    mask: u64,
    flags: u32,
    protection: u32,
) -> u32 {
    let rc = unsafe {
        harmonios_runtime::host::posix::vm_map(context, address, size, mask, flags, protection)
    };
    if rc == 0 && !address.is_null() {
        let base = unsafe { *address };
        crate::signals::register_region(base, base.saturating_add(size), (protection & 2) != 0);
    }
    rc
}

unsafe extern "C" fn emulator_map_file(
    context: *const c_void,
    address: *mut u64,
    size: u64,
    protection: u32,
    flags: u32,
    fd: i32,
    offset: u64,
) -> u32 {
    let rc = unsafe {
        harmonios_runtime::host::posix::map_file(
            context, address, size, protection, flags, fd, offset,
        )
    };
    if rc == 0 && !address.is_null() {
        let base = unsafe { *address };
        crate::signals::register_region(base, base.saturating_add(size), (protection & 2) != 0);
    }
    rc
}

unsafe extern "C" fn emulator_vm_reallocate(
    context: *const c_void,
    old_address: u64,
    old_size: u64,
    new_address: *mut u64,
    new_size: u64,
    mask: u64,
    flags: u32,
    protection: u32,
) -> u32 {
    let rc = unsafe {
        harmonios_runtime::host::posix::vm_reallocate(
            context,
            old_address,
            old_size,
            new_address,
            new_size,
            mask,
            flags,
            protection,
        )
    };
    if rc == 0 && !new_address.is_null() {
        let base = unsafe { *new_address };
        crate::signals::register_region(base, base.saturating_add(new_size), (protection & 2) != 0);
    }
    rc
}

unsafe extern "C" fn emulator_vm_protect(
    context: *const c_void,
    address: u64,
    size: u64,
    set_maximum: u32,
    new_protection: u32,
) -> u32 {
    if size == 0 {
        return 22;
    }
    if !context.is_null() {
        let cache = unsafe { &*(context as *const LoadedSharedCache) };
        if cache.contains(address, size) {
            return unsafe {
                harmonios_runtime::host::cache::cache_vm_protect(
                    context,
                    address,
                    size,
                    set_maximum,
                    new_protection,
                )
            };
        }
    }
    if unsafe { crate::signals::check(address, size, false) }.is_err() {
        if std::env::var_os("HM_TRACE_ERRS").is_some() {
            eprintln!("vm_protect EFAULT addr={address:#x} size={size:#x} prot={new_protection}");
        }
        return 14; // EFAULT
    }
    let writable = (new_protection & 2) != 0;
    let executable = (new_protection & 4) != 0;
    if executable && writable {
        return 13; // refuse W+X
    }
    let page = harmonios_runtime::host::memory::PAGE_SIZE;
    let down = address & !(page - 1);
    let mapped = harmonios_runtime::host::memory::round_up_page(address - down + size);
    let prot = harmonios_runtime::host::host_protection(new_protection);
    if unsafe { libc::mprotect(down as *mut c_void, mapped as usize, prot) } == 0 {
        0
    } else {
        harmonios_runtime::host::darwin_errno()
    }
}
