use super::{
    ipc, threads, xpc, AotMapFile, Clock, Close, CodeSignatureBlob, Console, CopyIn, CopyOut,
    Duplicate, Fcntl, FileMutate, FileRead, FileReadInto, FileReadlink, FileSeek, FileStat,
    FileSync, FileTruncate, FileWrite, GetEntropy, MapFile, NetConnect, NetFcntl, NetPoll,
    NetReceive, NetSend, NetShutdown, NetSocketCreate, NetSocketError, Open, Process,
    ReadDirectory, ResolveFileId, TrapFrame, ValidateDynamicThread, VmDeallocate, VmMap,
    VmProtect, VmReallocate, VmRemap, Xattr,
};
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicU64, Ordering};

#[no_mangle]
pub extern "C" fn hm_process_create(pid: u32, parent_pid: u32, thread_id: u64) -> *mut Process {
    let raw = Box::into_raw(Box::new(Process::new(pid, parent_pid, thread_id)));
    unsafe {
        (*raw).mach_hub.register_process(raw);
    }
    raw
}

pub type OnDemandDaemonSpawnFn = unsafe extern "C" fn(*const c_char) -> bool;
pub type OnDemandExecSpawnFn = unsafe extern "C" fn(*const c_char) -> u64;

/// Register a native C++ callback invoked when a virtual process looks up an
/// on-demand Apple daemon service via `bootstrap_look_up` (e.g. `druid`,
/// `chronod`, `pkd`, `lsd`).
#[no_mangle]
pub extern "C" fn hm_mach_hub_set_spawner(spawner: Option<OnDemandDaemonSpawnFn>) {
    let hub = crate::mach_hub::MachHub::global();
    match spawner {
        Some(func) => {
            hub.set_on_demand_spawner(Some(std::sync::Arc::new(move |name: &str| {
                let Ok(cstr) = std::ffi::CString::new(name) else {
                    return false;
                };
                unsafe { func(cstr.as_ptr()) }
            })));
        }
        None => hub.set_on_demand_spawner(None),
    }
}

/// Register a native C++ callback invoked by Darwin `posix_spawn` to start a
/// registered virtual daemon or `.appex` extension inside this host PID.
#[no_mangle]
pub extern "C" fn hm_mach_hub_set_exec_spawner(spawner: Option<OnDemandExecSpawnFn>) {
    let hub = crate::mach_hub::MachHub::global();
    match spawner {
        Some(func) => {
            hub.set_exec_spawner(Some(std::sync::Arc::new(move |path: &str| {
                let Ok(cstr) = std::ffi::CString::new(path) else {
                    return 0;
                };
                unsafe { func(cstr.as_ptr()) }
            })));
        }
        None => hub.set_exec_spawner(None),
    }
}

/// # Safety
/// `name` must be null or a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn hm_mach_hub_abort_service_activation(name: *const std::ffi::c_char) {
    if name.is_null() {
        return;
    }
    if let Ok(service) = std::ffi::CStr::from_ptr(name).to_str() {
        crate::mach_hub::MachHub::global().abort_service_activation(service);
    }
}

/// # Safety
/// `process` must be a valid pointer returned by `hm_process_create`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_main_stack(
    process: *mut Process,
    stack_top: u64,
    stack_size: u64,
) {
    if let Some(process) = process.as_mut() {
        if stack_top != 0 {
            process.stack_top = stack_top;
        }
        if stack_size != 0 {
            process.stack_size = stack_size;
        }
    }
}

/// # Safety
/// `path` must remain valid for the lifetime of `process`; callers configure
/// this before guest execution.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_executable(
    process: *mut Process,
    path: *const c_char,
    length: usize,
) {
    if let Some(process) = process.as_mut() {
        process.executable = path;
        process.executable_len = length;
        if !path.is_null() && length > 0 {
            let _ = std::slice::from_raw_parts(path as *const u8, length);
        }
    }
}

/// # Safety
/// `process` is a live process context for the current guest thread.
#[no_mangle]
pub unsafe extern "C" fn hm_process_tsd_base(process: *const Process) -> u64 {
    process.as_ref().map_or(0, threads::tsd)
}

/// # Safety
/// `process` is null or the live context of the current guest thread. Called
/// before resuming guest execution after a synchronous signal/trap.
#[no_mangle]
pub unsafe extern "C" fn hm_process_resume_pc(process: *const Process, pc: u64) -> u64 {
    process.as_ref().map_or(pc, |p| p.restartable.resume_pc(pc))
}

/// # Safety
/// Configure only before guest execution. Callback/context remain valid for
/// this process and use only signal-safe host operations on the trap path.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_protect(
    process: *mut Process,
    callback: Option<VmProtect>,
    context: *const c_void,
) {
    if let Some(process) = process.as_mut() {
        process.vm_protect = callback;
        process.host_context = context;
    }
}

/// # Safety
/// Configure before guest execution with the same live context as VM protection.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_getentropy(
    process: *mut Process,
    callback: Option<GetEntropy>,
) {
    if let Some(process) = process.as_mut() {
        process.get_entropy = callback;
    }
}

/// Host address of the shared cache reservation, shared by every VPM process.
pub(crate) static SHARED_CACHE_BASE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// # Safety
/// Configure before guest execution with a live cache reservation and a
/// callback that checks every write against guest memory and current protections.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_memory(
    process: *mut Process,
    read: Option<CopyIn>,
    callback: Option<CopyOut>,
    cache_base: u64,
) {
    if let Some(process) = process.as_mut() {
        process.copy_out = callback;
        process.copy_in = read;
        process.shared_region_base = cache_base;
        if cache_base != 0 {
            SHARED_CACHE_BASE.store(cache_base, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// # Safety
/// Configure before guest execution. Console callback copies bounded bytes
/// into diagnostics storage and does not retain the input pointer.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_console(process: *mut Process, callback: Option<Console>) {
    if let Some(process) = process.as_mut() {
        process.console = callback;
    }
}

/// # Safety
/// Configure before guest execution. The values describe the default host
/// display in physical pixels and must be finite and positive.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_display(
    process: *mut Process,
    width: u32,
    height: u32,
    scale: f32,
    native_scale: f32,
) {
    if let Some(process) = process.as_mut() {
        if width != 0
            && height != 0
            && scale.is_finite()
            && scale > 0.0
            && native_scale.is_finite()
            && native_scale > 0.0
        {
            process.display_width = width;
            process.display_height = height;
            process.display_scale = scale;
            process.display_native_scale = native_scale;
        }
    }
}

/// # Safety
/// Configure before guest execution. A zero refresh rate indicates that
/// the host display service could not supply the rate.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_display_refresh_rate(process: *mut Process, hz: u32) {
    if let Some(process) = process.as_mut() {
        process.display_refresh_hz = hz;
    }
}

/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_touch_pending(process: *mut Process, pending: bool) {
    if let Some(process) = process.as_ref() {
        process.touch_pending.store(pending, Ordering::Release);
        if pending {
            if let Ok(mut epoch) = process.xpc.epoch.lock() {
                *epoch = epoch.wrapping_add(1);
            }
            process.xpc.ready.notify_all();
        }
    }
}

/// Successful kernel timer receives, not a host frame clock or guest callback count.
#[no_mangle]
/// Record a receive that found no due timer, with the two values that decide it.
pub(crate) fn note_timer_probe(now: u64, deadline: Option<u64>) {
    TIMER_PROBE_NOW.store(now, Ordering::Release);
    TIMER_PROBE_DEADLINE.store(deadline.unwrap_or(0), Ordering::Release);
    TIMER_PROBE_VALID.store(1, Ordering::Release);
}

/// Guest-requested cancels and delivery-driven cancels, for the timer probe.
///
/// # Safety
/// `process` must be null or live; `out` must be writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_timer_cancels(process: *const Process, out: *mut u64,
    capacity: usize) -> bool {
    let Some(process) = process.as_ref() else { return false };
    if out.is_null() || capacity < 2 {
        return false;
    }
    out.add(0).write(process.timer_cancels_by_guest.load(Ordering::Acquire));
    out.add(1).write(process.timer_cancels_after_delivery.load(Ordering::Acquire));
    true
}

/// Connect attempts, successes and the last errno, for the network question.
///
/// # Safety
/// `process` must be null or live; `out` must be writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_net_stats(process: *const Process, out: *mut u64,
    capacity: usize) -> bool {
    let Some(process) = process.as_ref() else { return false };
    if out.is_null() || capacity < 3 {
        return false;
    }
    out.add(0).write(process.net_connects.load(Ordering::Acquire));
    out.add(1).write(process.net_connect_ok.load(Ordering::Acquire));
    out.add(2).write(process.net_connect_last_error.load(Ordering::Acquire));
    true
}

/// Which stage the last connect reached, for the socket-versus-address question.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_net_stage(process: *const Process) -> u64 {
    process.as_ref().map_or(0, |p| p.net_connect_stage.load(Ordering::Acquire))
}

pub(crate) static TIMER_PROBE_NOW: AtomicU64 = AtomicU64::new(0);
pub(crate) static TIMER_PROBE_DEADLINE: AtomicU64 = AtomicU64::new(0);
pub(crate) static TIMER_PROBE_VALID: AtomicU64 = AtomicU64::new(0);

/// Values from the last receive that found no due timer: host now, guest deadline.
///
/// # Safety
/// `out` must be null or writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_timer_probe(out: *mut u64, capacity: usize) -> bool {
    if out.is_null() || capacity < 3 || TIMER_PROBE_VALID.load(Ordering::Acquire) == 0 {
        return false;
    }
    out.add(0).write(TIMER_PROBE_NOW.load(Ordering::Acquire));
    out.add(1).write(TIMER_PROBE_DEADLINE.load(Ordering::Acquire));
    out.add(2).write(1);
    true
}

/// How many times the guest asked the runtime to arm a timer.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_timer_arm_count(process: *const Process) -> u64 {
    process.as_ref().map_or(0, |p| p.timer_arms.load(Ordering::Acquire))
}

/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_timer_delivery_count(process: *const Process) -> u64 {
    process.as_ref().map_or(0, |p| p.timer_deliveries.load(Ordering::Acquire))
}

/// Rewrite the guest app's Info.plist so UIKit and SwiftUI select the
/// pre-iOS 26 design (no Liquid Glass) per the host Settings switch.
/// The bundle reads the file once at launch, so the value must be in
/// place before dyld starts the executable. Idempotent; writes only when
/// the key would change. Returns zero on success or no-op.
///
/// # Safety
/// `executable` must be null or a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn hm_guest_patch_design_compatibility(
    executable: *const std::ffi::c_char,
    glass_enabled: bool,
) -> i32 {
    if executable.is_null() {
        return 1;
    }
    let Ok(executable) = std::ffi::CStr::from_ptr(executable).to_str() else {
        return 1;
    };
    let Some(path) = std::path::Path::new(executable)
        .parent()
        .map(|parent| parent.join("Info.plist"))
    else {
        return 1;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return 1;
    };
    let Ok(mut value) = plist::from_bytes::<plist::Value>(&bytes) else {
        return 1;
    };
    let Some(dict) = value.as_dictionary_mut() else {
        return 1;
    };
    let changed = if glass_enabled {
        dict.remove("UIDesignRequiresCompatibility").is_some()
    } else if matches!(
        dict.get("UIDesignRequiresCompatibility"),
        Some(plist::Value::Boolean(true))
    ) {
        false
    } else {
        dict.insert(
            "UIDesignRequiresCompatibility".to_string(),
            plist::Value::Boolean(true),
        );
        true
    };
    if !changed {
        return 0;
    }
    if plist::to_file_binary(&path, &value).is_ok() { 0 } else { 2 }
}


/// Bind exactly one guest-owned receive port for native main-RunLoop events.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_register_scene_port(process: *const Process, port: u32) -> bool {
    process.as_ref().is_some_and(|p| xpc::register_scene_port(p, port))
}

/// Coalesce a wake without entering Apple code on the host UI thread.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_post_scene_event(process: *const Process) -> bool {
    process.as_ref().is_some_and(xpc::post_scene_event)
}

/// Read the posted and consumed generations for the guest scene port.
///
/// # Safety
/// `process` must be null or live; `output` must be writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_scene_event_generations(
    process: *const Process,
    output: *mut u64,
    capacity: usize,
) -> bool {
    let Some(process) = process.as_ref() else { return false };
    if output.is_null() || capacity < 2 {
        return false;
    }
    output.copy_from_nonoverlapping(xpc::scene_event_generations(process).as_ptr(), 2);
    true
}

/// Return the task's bootstrap port name. libxpc caches it in its per-task
/// object; CARenderServerGetServerPort requires a live (non-null, non-dead)
/// value in that slot before it will look up "com.apple.CARenderServer".
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_bootstrap_port(process: *mut Process) -> u32 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    ipc::bootstrap_service(process).unwrap_or(0)
}

/// Bit 0 = the name has a send right, bit 1 = a receive right in this
/// process's port table. Diagnostic for the libxpc lookup-connection study.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_port_rights(process: *mut Process, name: u32) -> u32 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    u32::from(process.ports.has_send(name)) | (u32::from(process.ports.has_receive(name)) << 1)
}

/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_core_animation_port(process: *mut Process) -> u32 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    let Some(service) = process
        .bootstrap_namespace
        .get_service_by_name("com.apple.coreanimation.render-server")
    else {
        return 0;
    };
    service.bootstrap_port(process).unwrap_or(0)
}

/// # Safety
/// `process` must be null or live; `output` must be writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_core_animation_diagnostics(
    process: *const Process,
    output: *mut u64,
    capacity: usize,
) -> usize {
    let Some(process) = process.as_ref() else { return 0 };
    if output.is_null() || capacity < 4 {
        return 0;
    }
    let mut counts = [0u64; 3];
    if let Some(service) = process
        .bootstrap_namespace
        .get_service_by_name("com.apple.coreanimation.render-server")
    {
        counts = service.mach_diagnostics(0x9d28);
    }
    output.copy_from_nonoverlapping(counts.as_ptr(), counts.len());
    *output.add(3) = process.core_animation_reply_deliveries.load(Ordering::Acquire);
    4
}

/// Bitmap of task special-port indices the guest has requested via
/// task_get_special_port (bit N set = index N requested). Used to identify the
/// CoreAnimation render-server special-port index for future render-server work.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_task_special_port_requests(process: *const Process) -> u64 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    process.task_special_port_requests.load(Ordering::Acquire)
}

/// Return the current guest display scale used to convert surface pixels to
/// UIKit points. A missing or invalid process configuration falls back to 1.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_display_scale(process: *const Process) -> f32 {
    process
        .as_ref()
        .map(|process| process.display_scale)
        .filter(|scale| scale.is_finite() && *scale > 0.0)
        .unwrap_or(1.0)
}

/// # Safety
/// Configure before guest execution. Clock callback is live and signal safe.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_clock(process: *mut Process, callback: Option<Clock>) {
    if let Some(process) = process.as_mut() {
        process.clock = callback;
    }
}

/// # Safety
/// Configure before guest execution. The callback validates an initial ARM64
/// PC/SP/PAC representation without starting or joining a host thread.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_dynamic_thread_validator(
    process: *mut Process,
    callback: Option<ValidateDynamicThread>,
) {
    if let Some(process) = process.as_mut() {
        process.validate_dynamic_thread = callback;
    }
}

/// # Safety
/// Configure before guest execution. Callback validates guest pointers and
/// owns every mapping it creates until this guest attempt is discarded.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_map(process: *mut Process, callback: Option<VmMap>) {
    if let Some(process) = process.as_mut() {
        process.vm_map = callback;
    }
}

/// # Safety
/// Configure before guest execution. The callback maps only a guest-owned host
/// descriptor and returns a Darwin errno without retaining path data.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_map_file(process: *mut Process, callback: Option<MapFile>) {
    if let Some(process) = process.as_mut() {
        process.map_file = callback;
    }
}

/// Register remapping of explicitly registered signed AOT trampoline pages.
/// # Safety
/// The callback must remain valid until the process is destroyed.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_remap(process: *mut Process, callback: Option<VmRemap>) {
    if let Some(process) = process.as_mut() {
        process.vm_remap = callback;
    }
}

/// Register the native verifier for already signed, immutable AOT dylibs.
/// # Safety
/// The callback must remain valid until the process is destroyed.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_aot_map_file(
    process: *mut Process,
    callback: Option<AotMapFile>,
) {
    if let Some(process) = process.as_mut() {
        process.aot_map_file = callback;
    }
}

/// Register descriptor-based code-signature/library-validation checks.
/// # Safety
/// The callback must remain valid until the process is destroyed.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_fcntl(process: *mut Process, callback: Option<Fcntl>) {
    if let Some(process) = process.as_mut() {
        process.fcntl = callback;
    }
}

/// # Safety
/// Configure before guest execution. Callback frees only guest-owned mappings.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_deallocate(
    process: *mut Process,
    callback: Option<VmDeallocate>,
) {
    if let Some(process) = process.as_mut() {
        process.vm_deallocate = callback;
    }
}

/// Register content-preserving VM reallocation for the same live cache context.
/// # Safety
/// Configure before guest execution. The callback must leave the old mapping
/// intact unless a replacement has been mapped and populated successfully.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_reallocate(
    process: *mut Process,
    callback: Option<VmReallocate>,
) {
    if let Some(process) = process.as_mut() {
        process.vm_reallocate = callback;
    }
}

/// # Safety
/// Configure before guest execution. Both callbacks remain live until process
/// destruction, which closes every remaining guest-owned host descriptor.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_files(
    process: *mut Process,
    open: Option<Open>,
    close: Option<Close>,
    duplicate: Option<Duplicate>,
) {
    if let Some(process) = process.as_mut() {
        process.open = open;
        process.close = close;
        process.duplicate = duplicate;
    }
}

/// # Safety
/// Configure before guest execution. Callbacks operate only on registered
/// host descriptors; read writes at most the supplied buffer size.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_io(
    process: *mut Process,
    read: Option<FileRead>,
    seek: Option<FileSeek>,
) {
    if let Some(process) = process.as_mut() {
        process.file_read = read;
        process.file_seek = seek;
    }
}

/// # Safety
/// Configure before guest execution. The callback writes into guest memory
/// at the supplied address and must reject addresses it cannot write.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_read_into(
    process: *mut Process,
    read: Option<FileReadInto>,
) {
    if let Some(process) = process.as_mut() {
        process.file_read_into = read;
    }
}

/// # Safety
/// Configure before guest execution. Callbacks and their host context
/// must remain valid for the life of the process.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_mutation(
    process: *mut Process,
    write: Option<FileWrite>,
    mutate: Option<FileMutate>,
    sync: Option<FileSync>,
) {
    if let Some(process) = process.as_mut() {
        process.file_write = write;
        process.file_mutate = mutate;
        process.file_sync = sync;
    }
}

/// # Safety
/// Configure before guest execution. Callback must remain valid for the life of the process.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_readlink(
    process: *mut Process,
    readlink: Option<FileReadlink>,
) {
    if let Some(process) = process.as_mut() {
        process.file_readlink = readlink;
    }
}

/// # Safety
/// Configure before guest execution. Callback must remain valid for the life of the process.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_truncate(
    process: *mut Process,
    truncate: Option<FileTruncate>,
) {
    if let Some(process) = process.as_mut() {
        process.file_truncate = truncate;
    }
}

/// Register the host POSIX socket adapter. All callbacks use only host
/// descriptors owned by the guest table and return positive Darwin errno.
/// # Safety
/// Configure before guest execution. Callbacks and their shared host context
/// remain valid until process destruction; data pointers are valid only for
/// the duration of each call and must not be retained.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_network(
    process: *mut Process,
    socket: Option<NetSocketCreate>,
    connect: Option<NetConnect>,
    send: Option<NetSend>,
    receive: Option<NetReceive>,
    shutdown: Option<NetShutdown>,
    fcntl: Option<NetFcntl>,
) {
    if let Some(process) = process.as_mut() {
        process.net_socket = socket;
        process.net_connect = connect;
        process.net_send = send;
        process.net_receive = receive;
        process.net_shutdown = shutdown;
        process.net_fcntl = fcntl;
    }
}

/// Register nonblocking completion and readiness callbacks.
/// # Safety
/// Configure before guest execution with the same live host context as the
/// base network adapter. Poll records are borrowed only for each call.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_network_readiness(
    process: *mut Process,
    socket_error: Option<NetSocketError>,
    poll: Option<NetPoll>,
) {
    if let Some(process) = process.as_mut() {
        process.net_socket_error = socket_error;
        process.net_poll = poll;
    }
}

/// # Safety
/// Configure before guest execution; callback emits bounded Darwin direntries
/// from a registered host directory descriptor without allocating.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_directory_reader(
    process: *mut Process,
    read: Option<ReadDirectory>,
) {
    if let Some(process) = process.as_mut() {
        process.read_directory = read;
    }
}

/// # Safety
/// Configure before guest execution; callback performs extended attribute
/// queries and updates against resolved simulator paths or open host fds.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_xattr(process: *mut Process, callback: Option<Xattr>) {
    if let Some(process) = process.as_mut() {
        process.xattr = callback;
    }
}

/// # Safety
/// Configure before guest execution. The metadata callback resolves only
/// virtual guest paths and the host descriptors retained in `files`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_stat(
    process: *mut Process,
    callback: Option<FileStat>,
) {
    if let Some(process) = process.as_mut() {
        process.file_stat = callback;
    }
}

/// # Safety
/// Configure before guest execution. The callback copies only the signed
/// executable's prevalidated entitlement blobs into guest-owned memory.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_code_signature(
    process: *mut Process,
    callback: Option<CodeSignatureBlob>,
) {
    if let Some(process) = process.as_mut() {
        process.code_signature_blob = callback;
    }
}

/// # Safety
/// Configure before guest execution; callback returns only registered guest paths.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_resolve_file_id(
    process: *mut Process,
    callback: Option<ResolveFileId>,
) {
    if let Some(process) = process.as_mut() {
        process.resolve_file_id = callback;
    }
}

/// # Safety
/// `process` is null or an owned pointer from hm_process_create, unused by other calls.
#[no_mangle]
pub unsafe extern "C" fn hm_process_destroy(process: *mut Process) {
    if !process.is_null() {
        drop(Box::from_raw(process));
    }
}

/// # Safety
/// `process` is live for the call and `frame` points to an exclusively writable TrapFrame.
#[no_mangle]
pub unsafe extern "C" fn hm_darwin_dispatch(process: *const Process, frame: *mut TrapFrame) -> i32 {
    let (Some(process), Some(frame)) = (process.as_ref(), frame.as_mut()) else {
        return -1;
    };
    if process.dispatch(frame) {
        0
    } else {
        1
    }
}

/// # Safety
/// Configure on an owned process before guest threads start. The callbacks
/// release/reacquire the native execution gate around a real blocked wait.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_wait_hooks(
    process: *mut Process,
    leave: Option<unsafe extern "C" fn()>,
    enter: Option<unsafe extern "C" fn()>,
) {
    if let Some(process) = process.as_mut() {
        process.wait_leave = leave;
        process.wait_enter = enter;
    }
}

/// # Safety
/// The process is live. Cancellation is for shutdown, never a successful wake.
#[no_mangle]
pub unsafe extern "C" fn hm_process_stop_threads(process: *const Process) {
    if let Some(process) = process.as_ref() {
        process.stopping.store(true, Ordering::Release);
        process.xpc.notify();
        process.semaphores.notify_all();
        process.ordinary_kqueue.notify();
        process.thread_objects.notify_dynamic();
        process.workqueue.wake_all_workers();
    }
}

/// # Safety
/// Retrieves registered bsdthread entry points.
#[no_mangle]
pub unsafe extern "C" fn hm_process_get_bsdthread_registration(
    process: *const Process,
    thread_start: *mut u64,
    wq_thread: *mut u64,
    tsd_offset: *mut u64,
    dispatchqueue_offset: *mut u64,
) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    let ts = process.thread_start.load(Ordering::Acquire);
    let wq = process.wq_thread.load(Ordering::Acquire);
    if ts == 0 || wq == 0 {
        return false;
    }
    if !thread_start.is_null() {
        *thread_start = ts;
    }
    if !wq_thread.is_null() {
        *wq_thread = wq;
    }
    if !tsd_offset.is_null() {
        *tsd_offset = process.tsd_offset.load(Ordering::Acquire);
    }
    if !dispatchqueue_offset.is_null() {
        *dispatchqueue_offset = process.dispatchqueue_offset.load(Ordering::Acquire);
    }
    true
}

/// # Safety
/// `process` is live and `out` points to two writable u32 values.
#[no_mangle]
pub unsafe extern "C" fn hm_process_pthread_layout(process: *const Process, out: *mut u32) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    if out.is_null() || process.wq_thread.load(Ordering::Acquire) == 0 {
        return false;
    }
    *out = process.pthread_size.load(Ordering::Relaxed);
    *out.add(1) = process.mach_thread_self_offset.load(Ordering::Relaxed);
    true
}

/// Read-only diagnostics for an IOKit/Mach port in an active process.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_darwin_debug_port(process: *const Process, port: u32) -> u64 {
    let Some(process) = (unsafe { process.as_ref() }) else {
        return 0;
    };
    u64::from(process.ports.has_send(port))
        | (u64::from(process.ports.has_receive(port)) << 1)
        | (u64::from(process.io_main_port.load(Ordering::Acquire)) << 32)
}

/// Read-only armed deadline of a timer in the specified port set.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_darwin_debug_timer_deadline(
    process: *const Process,
    set: u32,
    timer: u32,
) -> u64 {
    let Some(process) = (unsafe { process.as_ref() }) else {
        return 0;
    };
    if process.ports.port_set_contains(set, timer) {
        process.ports.timer_deadline(timer).unwrap_or(0)
    } else {
        0
    }
}

/// Return whether this process has been requested to stop (`exit` / `POSIX_SPAWN_SETEXEC`).
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_is_stopping(process: *const Process) -> bool {
    let Some(process) = (unsafe { process.as_ref() }) else {
        return false;
    };
    process.stopping.load(Ordering::Acquire)
}

/// Read-only count of IOServiceOpen requests reaching the IOKit dispatcher.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_darwin_debug_iokit_open(process: *const Process) -> u32 {
    let Some(process) = (unsafe { process.as_ref() }) else {
        return 0;
    };
    process.iokit_open_count.load(Ordering::Acquire)
}

