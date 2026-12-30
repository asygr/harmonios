//! `hm-emulator` — run an ARM64 / ARM64E iOS 27.3 Mach-O image on the macOS host.
//!
//! Uses the shared `harmonios_runtime::host` kernel layer and the exact same
//! `harmonios_runtime::darwin` syscall / Mach trap dispatcher as the device.

use harmonios_emulator::backend::{self, Backend};
use harmonios_emulator::guest::{self, Outcome, Status};
use harmonios_emulator::image::Image;
use harmonios_runtime::host::{
    CacheInfo, ExecutionMode, LoadedSharedCache, MultiProcessConfig, ProcessHost, ServiceSpec,
    SubprocessHost,
};
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
hm-emulator — run an ARM64 / ARM64E iOS 27.3 Mach-O image on the macOS host

USAGE:
    hm-emulator <image> [options]

OPTIONS:
    --mode <single|multi|vpm> Execution mode (default: single; vpm uses fork COW).
    --cache <path>        Primary dyld_shared_cache_arm64e path (enables dyld boot).
    --cache-info <path>   cache-info.json matching --cache.
    --rootfs <dir>        Guest rootfs overlay directory (repeatable).
    --ipc-dir <dir>       Shared IPC directory for multi-process mode.
    --run-ms <ms>         Keep dispatch_main() workers alive for ms before exit.
    --timeout-ms <ms>     Supervisor timeout in multi-process mode (default: 60000).
    --exe-path <path>     Guest virtual executable path (default: /sbin/launchd).
    --log <path>          Write the run report and console output here.
    --max-traps <n>       Stop after n Darwin traps (default: 2000000).
    --exit-code <n>       Expect this guest return value; non-zero fails the run.
    --json                Print the run report as JSON on stdout.
    --quiet               Do not echo guest console output to stderr.
";

#[cfg(target_os = "macos")]
extern "C" {
    fn hm_macos_native_metal_vgpu_ops() -> *const harmonios_runtime::vgpu::NativeMetalVgpuOps;
}

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    {
        let kind = harmonios_runtime::vgpu::register_macos_metal_vgpu(unsafe {
            hm_macos_native_metal_vgpu_ops()
        });
        if std::env::var_os("HM_VGPU_LOG").is_some() {
            eprintln!("[vgpu] active backend: {}", kind.as_str());
        }
    }
    let mut args = std::env::args().skip(1);
    let mut options = Options::default();
    let mut path = None;
    while let Some(arg) = args.next() {
        let mut value = |name: &str| -> Result<String, String> {
            args.next().ok_or_else(|| format!("{name} needs a value"))
        };
        let result = match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "--json" => {
                options.json = true;
                Ok(())
            }
            "--quiet" => {
                options.quiet = true;
                Ok(())
            }
            "--mode" => value("--mode").and_then(|v| {
                if v.eq_ignore_ascii_case("inproc") {
                    options.inproc = true;
                    options.mode = ExecutionMode::SingleProcess;
                    Ok(())
                } else if v.eq_ignore_ascii_case("vpm") || v.eq_ignore_ascii_case("in-process") {
                    options.vpm = true;
                    options.mode = ExecutionMode::SingleProcess;
                    Ok(())
                } else {
                    ExecutionMode::parse(&v)
                        .map(|m| options.mode = m)
                        .ok_or_else(|| {
                            format!("--mode: expected single, multi, vpm, or inproc, got {v}")
                        })
                }
            }),
            "--ipc-dir" => value("--ipc-dir").map(|v| options.ipc_dir = Some(PathBuf::from(v))),
            "--vpm-worker" => value("--vpm-worker").map(|v| options.vpm_worker = Some(v)),
            "--timeout-ms" => value("--timeout-ms").and_then(|v| {
                v.parse()
                    .map(|n| options.timeout_ms = n)
                    .map_err(|e| format!("--timeout-ms: {e}"))
            }),
            "--dump-preview" => {
                value("--dump-preview").map(|v| options.dump_preview = Some(PathBuf::from(v)))
            }
            "--cache" => value("--cache").map(|v| options.cache = Some(PathBuf::from(v))),
            "--cache-info" => {
                value("--cache-info").map(|v| options.cache_info = Some(PathBuf::from(v)))
            }
            "--rootfs" => value("--rootfs").map(|v| options.rootfs.push(PathBuf::from(v))),
            "--run-ms" => value("--run-ms").and_then(|v| {
                v.parse()
                    .map(|n| options.run_ms = n)
                    .map_err(|e| format!("--run-ms: {e}"))
            }),
            "--exe-path" => value("--exe-path").map(|v| options.exe_path = v),
            "--log" => value("--log").map(|v| options.log = Some(PathBuf::from(v))),
            "--max-traps" => value("--max-traps").and_then(|v| {
                v.parse()
                    .map(|n| options.max_traps = n)
                    .map_err(|e| format!("--max-traps: {e}"))
            }),
            "--exit-code" => value("--exit-code").and_then(|v| {
                v.parse()
                    .map(|n| options.expect_exit = Some(n))
                    .map_err(|e| format!("--exit-code: {e}"))
            }),
            other if other.starts_with('-') => Err(format!("unknown option {other}")),
            other if path.is_none() => {
                path = Some(PathBuf::from(other));
                Ok(())
            }
            other => Err(format!("unexpected argument {other}")),
        };
        if let Err(error) = result {
            eprintln!("error: {error}\n");
            print!("{USAGE}");
            return ExitCode::FAILURE;
        }
    }
    let res = if let Some(out_path) = &options.dump_preview {
        dump_preview(out_path, options.mode)
    } else if let Some(worker) = options.vpm_worker.clone() {
        run_vpm_worker(&worker, &options)
    } else if options.inproc {
        run_inproc(&options)
    } else if options.vpm {
        run_vpm(&options)
    } else if options.mode == ExecutionMode::MultiProcess {
        run_multi(&options)
    } else if let Some(path) = &path {
        if let Some(cache_path) = &options.cache {
            run_with_cache(path, cache_path, &options)
        } else {
            run(path, &options)
        }
    } else {
        eprintln!("error: an image path is required\n");
        print!("{USAGE}");
        return ExitCode::FAILURE;
    };
    match res {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

struct Options {
    mode: ExecutionMode,
    vpm: bool,
    vpm_worker: Option<String>,
    inproc: bool,
    ipc_dir: Option<PathBuf>,
    timeout_ms: u64,
    dump_preview: Option<PathBuf>,
    cache: Option<PathBuf>,
    cache_info: Option<PathBuf>,
    rootfs: Vec<PathBuf>,
    run_ms: u64,
    exe_path: String,
    log: Option<PathBuf>,
    max_traps: u64,
    expect_exit: Option<i32>,
    json: bool,
    quiet: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::SingleProcess,
            vpm: false,
            vpm_worker: None,
            inproc: false,
            ipc_dir: None,
            timeout_ms: 60_000,
            dump_preview: None,
            cache: None,
            cache_info: None,
            rootfs: Vec::new(),
            run_ms: 0,
            exe_path: "/sbin/launchd".into(),
            log: None,
            max_traps: 2_000_000,
            expect_exit: None,
            json: false,
            quiet: false,
        }
    }
}

fn run(path: &PathBuf, options: &Options) -> Result<bool, String> {
    let image = Image::load(path)?;
    let backend = Backend::new(backend::Config {
        log: options.log.clone(),
        max_traps: options.max_traps,
        echo_console: !options.quiet,
        pid: 0,
    })?;
    let outcome = guest::run(&image, &backend, options.max_traps)?;

    let report = outcome.report(&image, &backend);
    backend.flush_report(&report);
    if options.json {
        println!("{report}");
    } else {
        print_human(&outcome, &image, &backend);
    }
    Ok(match options.expect_exit {
        Some(expected) => outcome.returned == Some(expected as i64),
        None => outcome.status == Status::Returned,
    })
}

fn run_with_cache(
    image_path: &PathBuf,
    cache_path: &PathBuf,
    options: &Options,
) -> Result<bool, String> {
    for rootfs in &options.rootfs {
        harmonios_runtime::host::posix::set_rootfs(rootfs);
        eprintln!("rootfs overlay mounted at {}", rootfs.display());
    }
    if let Some(primary) = options.rootfs.first() {
        harmonios_runtime::darwin::iokit_sim::configure_root_and_panel(
            Some(primary.as_path()),
            1272,
            2860,
            460,
            60,
        );
        harmonios_runtime::darwin::vpm_proc::reset_for_boot();
    }
    for rootfs in &options.rootfs {
        if rootfs
            .join("System/Library/Caches/harmonios/identity")
            .exists()
            || rootfs
                .join("System/Library/CoreServices/SystemVersion.plist")
                .exists()
        {
            harmonios_runtime::darwin::sysctl::load_identity_from_ios_root(rootfs);
        }
    }
    let info_path = options
        .cache_info
        .as_ref()
        .ok_or("--cache-info is required with --cache")?;
    let info = CacheInfo::load(info_path)?;
    eprintln!(
        "loading iOS {} dyld_shared_cache from {}...",
        info.os_version_string(),
        cache_path.display()
    );
    let cache = LoadedSharedCache::load(cache_path, &info)?;
    eprintln!(
        "cache mapped base={:#x} size={:#x} subcaches={} maps={} bridged={} pac={} rebased={}",
        cache.base,
        cache.region_size,
        cache.subcache_count,
        cache.mapping_count,
        cache.bridged_instructions,
        cache.pac_stripped,
        cache.rebased_pointers
    );
    if let Some(ipc_dir) = options
        .ipc_dir
        .clone()
        .or_else(|| std::env::var_os("HM_IPC_DIR").map(PathBuf::from))
    {
        let surfaces = ipc_dir.join("surfaces");
        let _ = std::fs::create_dir_all(&surfaces);
        harmonios_runtime::iosurface::set_shared_fd_dir(&surfaces.to_string_lossy());
    }
    let pid = std::env::var("HM_GUEST_PID")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or_else(|| if options.exe_path == "/sbin/launchd" { 1 } else { 0 });
    if let Some(hub_sock) = std::env::var_os("HM_HUB_SOCK") {
        let name = std::env::var("HM_SERVICE_NAME").unwrap_or_else(|_| options.exe_path.clone());
        let sock_path = PathBuf::from(&hub_sock);
        harmonios_runtime::mach_hub::set_hub_sock_path(Some(sock_path.clone()));
        let client = harmonios_runtime::host::HubRelayClient::new(sock_path);
        let _ = client.register_process(pid, name);
    }
    let backend = Backend::new(backend::Config {
        log: options.log.clone(),
        max_traps: options.max_traps,
        echo_console: !options.quiet,
        pid,
    })?;
    let outcome = guest::run_dyld(
        image_path,
        &options.exe_path,
        &cache,
        &backend,
        options.max_traps,
        options.run_ms,
    )?;
    let report = serde_json::json!({
        "schemaVersion": 1,
        "mode": "dyld",
        "osVersion": info.os_version_string(),
        "status": outcome.status_label(),
        "stop": harmonios_emulator::signals::stop_label(),
        "stopSignal": harmonios_emulator::signals::stop_signal(),
        "stopDetail": format!("{:#x}", harmonios_emulator::signals::stop_detail()),
        "returned": outcome.returned,
        "detail": outcome.detail,
        "elapsedMs": outcome.elapsed.as_millis() as u64,
        "traps": backend.trap_count(),
        "tlsTraps": harmonios_emulator::signals::tls_trap_count(),
        "cacheBase": format!("{:#x}", cache.base),
        "dyldEntry": format!("{:#x}", cache.dyld_entry),
        "bridged": cache.bridged_instructions,
        "pacStripped": cache.pac_stripped,
        "rebased": cache.rebased_pointers,
        "trapSites": harmonios_emulator::signals::sites().into_iter().map(|s| serde_json::json!({
            "offset": format!("{:#x}", s.guest_pc),
            "insn": format!("{:#010x}", s.instruction),
            "class": s.class,
            "count": s.count,
        })).collect::<Vec<_>>(),
        "console": backend.console_text(),
    });
    backend.flush_report(&report);
    if options.json {
        println!("{report}");
    } else {
        println!("mode       dyld (iOS {})", info.os_version_string());
        println!("status     {}", outcome.status_label());
        println!("traps      {}", backend.trap_count());
        println!("detail     {}", outcome.detail);
    }
    if options.run_ms > 0 {
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let _ = std::io::Write::flush(&mut std::io::stderr());
        std::process::exit(if outcome.status == Status::Returned { 0 } else { 1 });
    }
    Ok(outcome.status == Status::Returned)
}

fn dump_preview(out_path: &PathBuf, mode: ExecutionMode) -> Result<bool, String> {
    let session = harmonios_runtime::host::EmulatorSession::new(
        harmonios_runtime::host::DeviceProfile::Iphone,
    )?;
    session.set_execution_mode(mode);
    session.record_run_result(
        "/System/Library/CoreServices/SpringBoard.app/SpringBoard".into(),
        "running".into(),
        7382,
        6897,
        50_605_641,
        1523,
        Some(0),
        "launchd pid=1 dispatch_main OK\nbackboardd pid=2 alive (23.7k+ traps)\nSpringBoard pid=3 alive (45.4k+ traps)",
    );
    let url = format!("{}/frame.bmp?seq=999", session.base_url());
    let status = std::process::Command::new("curl")
        .args(["-sf", "-o"])
        .arg(out_path)
        .arg(&url)
        .status()
        .map_err(|e| format!("curl {url}: {e}"))?;
    Ok(status.success())
}

fn run_inproc(options: &Options) -> Result<bool, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    for rootfs in &options.rootfs {
        harmonios_runtime::host::posix::set_rootfs(rootfs);
        eprintln!("rootfs overlay mounted at {}", rootfs.display());
    }
    if let Some(primary) = options.rootfs.first() {
        harmonios_runtime::darwin::iokit_sim::configure_root_and_panel(
            Some(primary.as_path()),
            1272,
            2860,
            460,
            60,
        );
        harmonios_runtime::darwin::vpm_proc::reset_for_boot();
    }
    for rootfs in &options.rootfs {
        if rootfs
            .join("System/Library/Caches/harmonios/identity")
            .exists()
            || rootfs
                .join("System/Library/CoreServices/SystemVersion.plist")
                .exists()
        {
            harmonios_runtime::darwin::sysctl::load_identity_from_ios_root(rootfs);
        }
    }
    let cache_path = options
        .cache
        .as_ref()
        .ok_or("--cache is required with --mode inproc")?;
    let info_path = options
        .cache_info
        .as_ref()
        .ok_or("--cache-info is required with --mode inproc")?;
    let info = CacheInfo::load(info_path)?;
    let ipc_dir = options
        .ipc_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/tmp/hm_ios273_ipc"));
    let _ = std::fs::create_dir_all(&ipc_dir);
    let _ = std::fs::remove_dir_all(ipc_dir.join("mem_entries"));
    let surfaces_dir = ipc_dir.join("surfaces");
    let _ = std::fs::create_dir_all(&surfaces_dir);
    harmonios_runtime::iosurface::set_shared_fd_dir(&surfaces_dir.to_string_lossy());
    if let Some(writable_root) = options.rootfs.first() {
        harmonios_runtime::darwin::vpm_proc::seed_simulator_boot_preferences(writable_root);
        seed_mobileactivation_data_ark(writable_root);
    }
    let sys_root = options
        .rootfs
        .iter()
        .find(|r| r.join("System/Library/Caches/harmonios/registry.bin").exists())
        .or_else(|| {
            options
                .rootfs
                .iter()
                .find(|r| r.join("System/Library/CoreServices/SystemVersion.plist").exists())
        })
        .or_else(|| options.rootfs.last());
    if let Some(root) = sys_root {
        harmonios_runtime::darwin::sysctl::load_identity_from_ios_root(root);
        let (pw, ph, ppi) = read_identity_panel(root).unwrap_or((1284, 2778, 458));
        harmonios_runtime::darwin::iokit_sim::configure_root_and_panel(
            Some(root),
            pw,
            ph,
            ppi,
            60,
        );
        harmonios_runtime::darwin::iokit_sim::hm_sim_set_display_render_scale(1.0);
    }

    eprintln!(
        "loading iOS {} dyld_shared_cache once (single-process VPM)...",
        info.os_version_string()
    );
    let cache = Arc::new(LoadedSharedCache::load(cache_path, &info)?);
    eprintln!(
        "cache mapped base={:#x} size={:#x} subcaches={} maps={} bridged={} pac={} rebased={}",
        cache.base,
        cache.region_size,
        cache.subcache_count,
        cache.mapping_count,
        cache.bridged_instructions,
        cache.pac_stripped,
        cache.rebased_pointers
    );
    // Keep MachHub in pure single-process mode (no hub.sock relay).
    harmonios_runtime::mach_hub::set_hub_sock_path(None);
    if std::env::var("HM_NATIVE_TIER1").as_deref() != Ok("0") {
        harmonios_runtime::mach_hub::set_native_tier1_interception(true);
    }

    let roots = options.rootfs.clone();
    let find_in_overlays = Arc::new(move |rel: &str| -> Option<PathBuf> {
        for root in &roots {
            let candidate = root.join(rel.trim_start_matches('/'));
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    });
    let launchd_bin = find_in_overlays("/sbin/launchd")
        .ok_or("/sbin/launchd not found in --rootfs overlays")?;

    let launchd_backend = Backend::new(backend::Config {
        log: options.log.clone(),
        max_traps: options.max_traps,
        echo_console: !options.quiet,
        pid: 1,
    })?;

    // Install shared-address-space thread spawner mirroring HarmonyOS vpm_simulator.cpp.
    let spawned = Arc::new(AtomicUsize::new(0));
    let spawned_cb = spawned.clone();
    let cache_cb = cache.clone();
    let find_cb = find_in_overlays.clone();
    let run_ms = options.run_ms.max(500);
    let max_traps = options.max_traps;
    let is_boot_noop = |path: &str| -> bool {
        matches!(
            path,
            "/sbin/fsck"
                | "/sbin/fsck_apfs"
                | "/sbin/mount"
                | "/sbin/mount_apfs"
                | "/sbin/umount"
                | "/sbin/pfctl"
                | "/usr/libexec/cc_fips_test"
                | "/usr/libexec/dirs_cleaner"
                | "/usr/libexec/dirhelper"
                | "/usr/libexec/mobile_obliterator"
                | "/usr/libexec/launchd_cache_loader"
        )
    };
    let spawner = Arc::new(
        move |spec: &harmonios_runtime::darwin::vpm_proc::VpmSpawnSpec| -> Result<u32, u32> {
            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                eprintln!(
                    "[inproc_spawner] pid={} ppid={} setexec={} exec={} argv={:?}",
                    spec.pid, spec.ppid, spec.setexec, spec.executable, spec.argv
                );
            }
            if is_boot_noop(&spec.executable) || spec.argv.iter().any(|a| a == "--init") {
                let vpid = spec.pid;
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                    harmonios_runtime::darwin::vpm_proc::hm_vpm_mark_process_exited(vpid, 0);
                });
                return Ok(vpid);
            }
            let Some(host_bin) = find_cb(&spec.executable) else {
                return Err(2); // ENOENT
            };
            let is_setexec = spec.setexec;
            let vpid = spec.pid;
            let exe = spec.executable.clone();
            let argv = spec.argv.clone();
            let envp = spec.envp.clone();
            let cache_t = cache_cb.clone();
            spawned_cb.fetch_add(1, Ordering::Relaxed);
            let _ = std::thread::Builder::new()
                .name(format!("hm-vproc-{vpid}"))
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    harmonios_emulator::signals::reset_thread_stop();
                    let child_backend = match Backend::new(backend::Config {
                        log: None,
                        max_traps,
                        echo_console: false,
                        pid: vpid,
                    }) {
                        Ok(b) => b,
                        Err(e) => {
                            eprintln!("[inproc] Backend::new pid={vpid} exec={exe} failed: {e}");
                            return;
                        }
                    };
                    if exe == "/usr/libexec/xpcproxy" {
                        harmonios_runtime::darwin::vpm_proc::register_process(
                            vpid,
                            1,
                            0,
                            0,
                            "/usr/libexec/xpcproxy",
                        );
                    }
                    let res = guest::run_dyld_in_process_with_args(
                        &host_bin,
                        &exe,
                        &argv,
                        &envp,
                        &cache_t,
                        &child_backend,
                        max_traps,
                        run_ms,
                    );
                    if let Err(e) = res {
                        eprintln!("[inproc] pid={vpid} exec={exe} err={e}");
                    }
                });
            if is_setexec {
                harmonios_emulator::signals::PENDING_SETEXEC_UNWIND_TLS.with(|c| c.set(true));
            }
            Ok(vpid)
        },
    );
    harmonios_runtime::darwin::vpm_proc::set_full_spawner(Some(spawner));

    harmonios_emulator::signals::set_inproc_mode(true);
    harmonios_emulator::signals::reset_range(cache.base, cache.base + cache.region_size, max_traps);
    harmonios_emulator::signals::install()?;
    let started = std::time::Instant::now();
    let launchd_argv = vec!["/sbin/launchd".to_string()];
    let outcome = guest::run_dyld_in_process_with_args(
        &launchd_bin,
        "/sbin/launchd",
        &launchd_argv,
        &[],
        &cache,
        &launchd_backend,
        max_traps,
        run_ms,
    )?;
    println!(
        "{}",
        serde_json::json!({
            "schemaVersion": 1,
            "mode": "inproc-vpm",
            "osVersion": info.os_version_string(),
            "elapsedMs": started.elapsed().as_millis() as u64,
            "launchdStatus": outcome.status_label(),
            "spawnedVirtualProcs": spawned.load(Ordering::Relaxed),
        })
    );
    Ok(true)
}

fn run_vpm(options: &Options) -> Result<bool, String> {
    for rootfs in &options.rootfs {
        harmonios_runtime::host::posix::set_rootfs(rootfs);
        eprintln!("rootfs overlay mounted at {}", rootfs.display());
    }
    if let Some(primary) = options.rootfs.first() {
        harmonios_runtime::darwin::iokit_sim::configure_root_and_panel(
            Some(primary.as_path()),
            1272,
            2860,
            460,
            60,
        );
        harmonios_runtime::darwin::vpm_proc::reset_for_boot();
    }
    for rootfs in &options.rootfs {
        if rootfs
            .join("System/Library/Caches/harmonios/identity")
            .exists()
            || rootfs
                .join("System/Library/CoreServices/SystemVersion.plist")
                .exists()
        {
            harmonios_runtime::darwin::sysctl::load_identity_from_ios_root(rootfs);
        }
    }
    let cache_path = options
        .cache
        .as_ref()
        .ok_or("--cache is required with --mode vpm")?;
    let info_path = options
        .cache_info
        .as_ref()
        .ok_or("--cache-info is required with --mode vpm")?;
    let info = CacheInfo::load(info_path)?;
    let ipc_dir = options
        .ipc_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/tmp/hm_ios273_ipc"));
    let _ = std::fs::create_dir_all(&ipc_dir);
    let _ = std::fs::remove_dir_all(ipc_dir.join("mem_entries"));
    let surfaces_dir = ipc_dir.join("surfaces");
    let _ = std::fs::create_dir_all(&surfaces_dir);
    let hub_sock = ipc_dir.join("hub.sock");
    let _ = std::fs::remove_file(&hub_sock);
    if let Some(writable_root) = options.rootfs.first() {
        harmonios_runtime::darwin::vpm_proc::seed_simulator_boot_preferences(writable_root);
        seed_mobileactivation_data_ark(writable_root);
    }
    let sys_root = options
        .rootfs
        .iter()
        .find(|r| r.join("System/Library/Caches/harmonios/registry.bin").exists())
        .or_else(|| {
            options
                .rootfs
                .iter()
                .find(|r| r.join("System/Library/CoreServices/SystemVersion.plist").exists())
        })
        .or_else(|| options.rootfs.last());
    if let Some(root) = sys_root {
        harmonios_runtime::darwin::sysctl::load_identity_from_ios_root(root);
        let (pw, ph, ppi) = read_identity_panel(root).unwrap_or((1284, 2778, 458));
        harmonios_runtime::darwin::iokit_sim::configure_root_and_panel(
            Some(root),
            pw,
            ph,
            ppi,
            60,
        );
        harmonios_runtime::darwin::iokit_sim::hm_sim_set_display_render_scale(1.0);
    }

    eprintln!(
        "loading iOS {} dyld_shared_cache once (fork COW)...",
        info.os_version_string()
    );
    let cache = LoadedSharedCache::load(cache_path, &info)?;
    eprintln!(
        "cache mapped base={:#x} size={:#x} subcaches={} maps={} bridged={} pac={} rebased={}",
        cache.base,
        cache.region_size,
        cache.subcache_count,
        cache.mapping_count,
        cache.bridged_instructions,
        cache.pac_stripped,
        cache.rebased_pointers
    );

    let find_in_overlays = |rel: &str| -> Option<PathBuf> {
        for root in &options.rootfs {
            let candidate = root.join(rel.trim_start_matches('/'));
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    };
    if let Some(var_root) = options.rootfs.first() {
        let xpc_dir = var_root.join("System/Library/xpc");
        let dst_plist = xpc_dir.join("launchd.plist");
        if let Some(src_plist) = options
            .rootfs
            .iter()
            .skip(1)
            .map(|r| r.join("System/Library/xpc/launchd.plist"))
            .find(|p| p.is_file())
        {
            let _ = std::fs::create_dir_all(&xpc_dir);
            let _ = std::fs::copy(&src_plist, &dst_plist);
        }
        let caches_dir = var_root.join("System/Library/Caches/harmonios");
        let _ = std::fs::create_dir_all(&caches_dir);
        let targets_json = serde_json::json!({
            "targets": [
                {"guestPath": "/sbin/launchd"},
                {"guestPath": "/usr/libexec/xpcproxy"},
                {"guestPath": "/usr/libexec/diagnosticd"},
                {"guestPath": "/usr/sbin/notifyd"},
                {"guestPath": "/usr/sbin/cfprefsd"},
                {"guestPath": "/usr/sbin/distnoted"},
                {"guestPath": "/usr/libexec/keybagd"},
                {"guestPath": "/usr/libexec/usermanagerd"},
                {"guestPath": "/usr/libexec/containermanagerd"},
                {"guestPath": "/usr/libexec/runningboardd"},
                {"guestPath": "/System/Library/CoreServices/coreservicesd"},
                {"guestPath": "/usr/libexec/lsd"},
                {"guestPath": "/usr/libexec/installd"},
                {"guestPath": "/usr/libexec/configd"},
                {"guestPath": "/usr/libexec/securityd"},
                {"guestPath": "/usr/libexec/pkd"},
                {"guestPath": "/usr/libexec/nehelper"},
                {"guestPath": "/System/Library/PrivateFrameworks/SystemStatusServer.framework/Support/systemstatusd"},
                {"guestPath": "/System/Library/CoreServices/iconservicesagent"},
                {"guestPath": "/System/Library/PrivateFrameworks/TCC.framework/Support/tccd"},
                {"guestPath": "/System/Library/PrivateFrameworks/IntlPreferences.framework/Support/localizationswitcherd"},
                {"guestPath": "/System/Library/PrivateFrameworks/UserNotificationsCore.framework/Support/usernotificationsd"},
                {"guestPath": "/usr/libexec/profiled"},
                {"guestPath": "/usr/libexec/MobileGestaltHelper"},
                {"guestPath": "/usr/libexec/mobileactivationd"},
                {"guestPath": "/usr/libexec/splashboardd"},
                {"guestPath": "/usr/libexec/backboardd"},
                {"guestPath": "/System/Library/CoreServices/SpringBoard.app/SpringBoard"},
            ]
        });
        let _ = std::fs::write(
            caches_dir.join("ios-system-targets.json"),
            targets_json.to_string(),
        );
        if let Ok(c_root) = std::ffi::CString::new(var_root.to_string_lossy().as_bytes()) {
            let pruned = unsafe {
                harmonios_runtime::darwin::vpm_proc::hm_vpm_prune_uncompiled_launchd_jobs(
                    c_root.as_ptr(),
                )
            };
            eprintln!("[vpm] pruned {pruned} uncompiled launchd jobs in {}", var_root.display());
        }
    }
    let specs: &[(&str, &str, u32, Option<&str>)] = &[
        ("launchd", "/sbin/launchd", 1u32, None),
        ("logd", "/usr/libexec/logd", 17u32, Some("com.apple.logd")),
        (
            "logd-exec",
            "/usr/libexec/logd",
            18u32,
            Some("com.apple.logd.exec"),
        ),
        (
            "logd_helper",
            "/usr/libexec/logd_helper",
            25u32,
            Some("com.apple.logd_helper"),
        ),
        (
            "logd_helper-exec",
            "/usr/libexec/logd_helper",
            26u32,
            Some("com.apple.logd_helper.exec"),
        ),
        (
            "notifyd",
            "/usr/sbin/notifyd",
            19u32,
            Some("com.apple.notifyd"),
        ),
        (
            "notifyd-exec",
            "/usr/sbin/notifyd",
            20u32,
            Some("com.apple.notifyd.exec"),
        ),
        (
            "cfprefsd",
            "/usr/sbin/cfprefsd",
            21u32,
            Some("com.apple.cfprefsd.xpc.daemon"),
        ),
        (
            "cfprefsd-exec",
            "/usr/sbin/cfprefsd",
            22u32,
            Some("com.apple.cfprefsd.xpc.daemon.exec"),
        ),
        (
            "distnoted",
            "/usr/sbin/distnoted",
            23u32,
            Some("com.apple.distnoted.xpc.daemon"),
        ),
        (
            "distnoted-exec",
            "/usr/sbin/distnoted",
            24u32,
            Some("com.apple.distnoted.xpc.daemon.exec"),
        ),
        (
            "keybagd",
            "/usr/libexec/keybagd",
            11u32,
            Some("com.apple.mobile.keybagd"),
        ),
        (
            "keybagd-exec",
            "/usr/libexec/keybagd",
            12u32,
            Some("com.apple.mobile.keybagd.exec"),
        ),
        (
            "usermanagerd-init",
            "/usr/libexec/usermanagerd",
            909u32,
            Some("com.apple.mobile.usermanagerd.init"),
        ),
        (
            "usermanagerd",
            "/usr/libexec/usermanagerd",
            13u32,
            Some("com.apple.mobile.usermanagerd"),
        ),
        (
            "usermanagerd-exec",
            "/usr/libexec/usermanagerd",
            14u32,
            Some("com.apple.mobile.usermanagerd.exec"),
        ),
        (
            "containermanagerd",
            "/usr/libexec/containermanagerd",
            15u32,
            Some("com.apple.containermanagerd"),
        ),
        (
            "containermanagerd-exec",
            "/usr/libexec/containermanagerd",
            16u32,
            Some("com.apple.containermanagerd.exec"),
        ),
        (
            "containermanagerd-system",
            "/usr/libexec/containermanagerd_system",
            910u32,
            Some("com.apple.containermanagerd.system"),
        ),
        (
            "containermanagerd-system-exec",
            "/usr/libexec/containermanagerd_system",
            911u32,
            Some("com.apple.containermanagerd.system.exec"),
        ),
        (
            "runningboardd",
            "/usr/libexec/runningboardd",
            5u32,
            Some("com.apple.runningboardd"),
        ),
        (
            "runningboardd-exec",
            "/usr/libexec/runningboardd",
            6u32,
            Some("com.apple.runningboardd.exec"),
        ),
        (
            "coreservicesd",
            "/System/Library/CoreServices/coreservicesd",
            912u32,
            Some("com.apple.coreservicesd"),
        ),
        (
            "coreservicesd-exec",
            "/System/Library/CoreServices/coreservicesd",
            913u32,
            Some("com.apple.coreservicesd.exec"),
        ),
        ("lsd", "/usr/libexec/lsd", 7u32, Some("com.apple.lsd")),
        (
            "lsd-exec",
            "/usr/libexec/lsd",
            8u32,
            Some("com.apple.lsd.exec"),
        ),
        (
            "installd",
            "/usr/libexec/installd",
            9u32,
            Some("com.apple.mobile.installd"),
        ),
        (
            "installd-exec",
            "/usr/libexec/installd",
            10u32,
            Some("com.apple.mobile.installd.exec"),
        ),
        (
            "configd",
            "/usr/libexec/configd",
            901u32,
            Some("com.apple.configd"),
        ),
        (
            "configd-exec",
            "/usr/libexec/configd",
            902u32,
            Some("com.apple.configd.exec"),
        ),
        (
            "securityd",
            "/usr/libexec/securityd",
            903u32,
            Some("com.apple.securityd"),
        ),
        (
            "securityd-exec",
            "/usr/libexec/securityd",
            904u32,
            Some("com.apple.securityd.exec"),
        ),
        (
            "pkd",
            "/usr/libexec/pkd",
            905u32,
            Some("com.apple.pluginkit.pkd"),
        ),
        (
            "pkd-exec",
            "/usr/libexec/pkd",
            906u32,
            Some("com.apple.pluginkit.pkd.exec"),
        ),
        (
            "nehelper",
            "/usr/libexec/nehelper",
            907u32,
            Some("com.apple.nehelper"),
        ),
        (
            "nehelper-exec",
            "/usr/libexec/nehelper",
            908u32,
            Some("com.apple.nehelper.exec"),
        ),
        (
            "systemstatusd",
            "/System/Library/PrivateFrameworks/SystemStatusServer.framework/Support/systemstatusd",
            914u32,
            Some("com.apple.systemstatusd"),
        ),
        (
            "systemstatusd-exec",
            "/System/Library/PrivateFrameworks/SystemStatusServer.framework/Support/systemstatusd",
            915u32,
            Some("com.apple.systemstatusd.exec"),
        ),
        (
            "iconservicesagent",
            "/System/Library/CoreServices/iconservicesagent",
            916u32,
            Some("com.apple.iconservices.iconservicesagent"),
        ),
        (
            "iconservicesagent-exec",
            "/System/Library/CoreServices/iconservicesagent",
            917u32,
            Some("com.apple.iconservices.iconservicesagent.exec"),
        ),
        (
            "tccd",
            "/System/Library/PrivateFrameworks/TCC.framework/Support/tccd",
            918u32,
            Some("com.apple.tccd"),
        ),
        (
            "tccd-exec",
            "/System/Library/PrivateFrameworks/TCC.framework/Support/tccd",
            919u32,
            Some("com.apple.tccd.exec"),
        ),
        (
            "localizationswitcherd",
            "/System/Library/PrivateFrameworks/IntlPreferences.framework/Support/localizationswitcherd",
            920u32,
            Some("com.apple.localizationswitcherd"),
        ),
        (
            "localizationswitcherd-exec",
            "/System/Library/PrivateFrameworks/IntlPreferences.framework/Support/localizationswitcherd",
            921u32,
            Some("com.apple.localizationswitcherd.exec"),
        ),
        (
            "usernotificationsd",
            "/System/Library/PrivateFrameworks/UserNotificationsCore.framework/Support/usernotificationsd",
            922u32,
            Some("com.apple.usernotificationsd"),
        ),
        (
            "usernotificationsd-exec",
            "/System/Library/PrivateFrameworks/UserNotificationsCore.framework/Support/usernotificationsd",
            923u32,
            Some("com.apple.usernotificationsd.exec"),
        ),
        (
            "profiled",
            "/usr/libexec/profiled",
            924u32,
            Some("com.apple.managedconfiguration.profiled"),
        ),
        (
            "profiled-exec",
            "/usr/libexec/profiled",
            925u32,
            Some("com.apple.managedconfiguration.profiled.exec"),
        ),
        (
            "mobilegestalthelper",
            "/usr/libexec/MobileGestaltHelper",
            926u32,
            Some("com.apple.mobilegestalt.xpc"),
        ),
        (
            "mobilegestalthelper-exec",
            "/usr/libexec/MobileGestaltHelper",
            927u32,
            Some("com.apple.mobilegestalt.xpc.exec"),
        ),
        (
            "mobileactivationd",
            "/usr/libexec/mobileactivationd",
            928u32,
            Some("com.apple.mobileactivationd"),
        ),
        (
            "mobileactivationd-exec",
            "/usr/libexec/mobileactivationd",
            929u32,
            Some("com.apple.mobileactivationd.exec"),
        ),
        (
            "splashboardd",
            "/usr/libexec/splashboardd",
            930u32,
            Some("com.apple.splashboard"),
        ),
        (
            "splashboardd-exec",
            "/usr/libexec/splashboardd",
            931u32,
            Some("com.apple.splashboard.exec"),
        ),
        (
            "backboardd",
            "/usr/libexec/backboardd",
            2u32,
            Some("com.apple.backboardd"),
        ),
        (
            "backboardd-exec",
            "/usr/libexec/backboardd",
            4u32,
            Some("com.apple.backboardd.exec"),
        ),
        (
            "SpringBoard",
            "/System/Library/CoreServices/SpringBoard.app/SpringBoard",
            3u32,
            Some("com.apple.SpringBoard"),
        ),
    ];
    let mut active = Vec::new();
    for &(name, guest_path, pid, want_label) in specs {
        if let Some(label) = want_label {
            let base_label = label.strip_suffix(".exec").unwrap_or(label);
            if harmonios_runtime::services::profile::is_launchd_label_replaced(base_label) {
                continue;
            }
        }
        if let Some(host_binary) = find_in_overlays(guest_path) {
            active.push((name, guest_path, pid, want_label, host_binary));
        }
    }
    if active.is_empty() {
        return Err("no iOS services found in --rootfs overlays".into());
    }

    // Fork while the parent is strictly single-threaded so every child inherits
    // shared read-only TEXT/RO pages and private copy-on-write .dylddata.
    let started = std::time::Instant::now();
    let mut children: Vec<(&str, u32, libc::pid_t)> = Vec::new();
    for (name, guest_path, pid, want_label, host_binary) in &active {
        // Spawn Metal/MoltenVK graphics processes (`backboardd-exec` and
        // `SpringBoard`) as fresh execve() workers so macOS launchd grants each
        // its own XPC domain for `MTLCompilerService` (MoltenVK shader compile),
        // avoiding `VK_ERROR_INITIALIZATION_FAILED (-3)` on forked children.
        if *name == "SpringBoard" || *name == "backboardd-exec" {
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = std::process::Command::new(exe);
                cmd.args(["--vpm-worker", *name]);
                if let Some(ref c) = options.cache {
                    cmd.arg("--cache").arg(c);
                }
                if let Some(ref ci) = options.cache_info {
                    cmd.arg("--cache-info").arg(ci);
                }
                for dir in &options.rootfs {
                    cmd.arg("--rootfs").arg(dir);
                }
                cmd.arg("--ipc-dir").arg(&ipc_dir);
                cmd.arg("--max-traps").arg(options.max_traps.to_string());
                cmd.arg("--run-ms").arg(options.run_ms.to_string());
                if options.quiet {
                    cmd.arg("--quiet");
                }
                match cmd.spawn() {
                    Ok(child) => {
                        let child_pid = child.id() as libc::pid_t;
                        std::mem::forget(child);
                        children.push((name, *pid, child_pid));
                        continue;
                    }
                    Err(e) => {
                        eprintln!("[vpm] exec SpringBoard worker failed ({e}), falling back to fork");
                    }
                }
            }
        }
        let child_pid = unsafe { libc::fork() };
        if child_pid < 0 {
            return Err(format!("fork {name} failed"));
        }
        if child_pid == 0 {
            // Child process: wait briefly for parent's HubRelayServer to bind.
            let wait_start = std::time::Instant::now();
            while !hub_sock.exists() && wait_start.elapsed() < std::time::Duration::from_secs(5) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if hub_sock.exists() {
                harmonios_runtime::mach_hub::set_hub_sock_path(Some(hub_sock.clone()));
                let client = harmonios_runtime::host::HubRelayClient::new(hub_sock.clone());
                let _ = client.register_process(*pid, *name);
                if *pid != 1 {
                    let bs_wait = std::time::Instant::now();
                    while bs_wait.elapsed() < std::time::Duration::from_secs(3) {
                        if let Ok(Some(_)) = client.lookup_service("com.apple.xpc.launchd.bootstrap")
                        {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                }
            }
            let mut run_pid = *pid;
            let mut run_host_binary = host_binary.clone();
            let mut run_guest_path = (*guest_path).to_string();
            let mut run_argv: Vec<String> = Vec::new();
            let mut run_envp: Vec<String> = Vec::new();
            let mut run_bootstrap_target: Option<(u32, String)> = None;
            if *pid != 1 && hub_sock.exists() {
                let client = harmonios_runtime::host::HubRelayClient::new(hub_sock.clone());
                if let Some(label) = *want_label {
                    let is_exec = label.ends_with(".exec");
                    let wait_secs = if is_exec || *name == "installd" || *name == "SpringBoard" {
                        300
                    } else {
                        120
                    };
                    let sp_wait = std::time::Instant::now();
                    while sp_wait.elapsed() < std::time::Duration::from_secs(wait_secs) {
                        if let Ok(Some(job)) = client.poll_spawn(label) {
                            run_pid = job.pid;
                            run_guest_path = job.executable.clone();
                            run_argv = job.argv;
                            run_envp = job.envp;
                            run_bootstrap_target = job.bootstrap_target;
                            if let Some(bin) = find_in_overlays(&run_guest_path) {
                                run_host_binary = bin;
                            }
                            if is_exec {
                                // Let xpcproxy finish unwinding PENDING_SETEXEC_UNWIND before we
                                // replace its hub.sock process registration and start polling.
                                std::thread::sleep(std::time::Duration::from_millis(350));
                            }
                            if *name == "containermanagerd-exec"
                                || *name == "containermanagerd-system-exec"
                            {
                                let um_wait = std::time::Instant::now();
                                while um_wait.elapsed() < std::time::Duration::from_secs(5) {
                                    if client
                                        .lookup_service("svc_owner:com.apple.mobile.usermanagerd.xpc")
                                        .ok()
                                        .flatten()
                                        .is_some()
                                    {
                                        std::thread::sleep(std::time::Duration::from_millis(200));
                                        break;
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(50));
                                }
                            }
                            if *name == "lsd-exec" {
                                let cm_wait = std::time::Instant::now();
                                while cm_wait.elapsed() < std::time::Duration::from_secs(5) {
                                    let cm_ok = client
                                        .lookup_service("svc_owner:com.apple.containermanagerd")
                                        .ok()
                                        .flatten()
                                        .is_some();
                                    let cms_ok = client
                                        .lookup_service("svc_owner:com.apple.containermanagerd.system")
                                        .ok()
                                        .flatten()
                                        .is_some();
                                    if cm_ok && cms_ok {
                                        std::thread::sleep(std::time::Duration::from_millis(400));
                                        break;
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(50));
                                }
                            }
                            let reg_name = if run_guest_path != "/usr/libexec/xpcproxy" {
                                run_guest_path.as_str()
                            } else {
                                *name
                            };
                            let _ = client.register_process(run_pid, reg_name);
                            eprintln!(
                                "[fork {name}] claimed launchd {label} pid={run_pid} exec={run_guest_path} argv={run_argv:?}"
                            );
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    if run_argv.is_empty() {
                        unsafe { libc::_exit(0) };
                    }
                    // Let `backboardd-exec` finish `StartWindowServer` (clearing
                    // QuartzCore's self-PID-only gate at `0x1eb0203de`) before
                    // `SpringBoard` issues its first `CARenderServer` `0x9d28`.
                    if *name == "SpringBoard" {
                        let ws_wait = std::time::Instant::now();
                        let mut ws_ready = false;
                        while ws_wait.elapsed() < std::time::Duration::from_secs(60) {
                            if let Ok(Some(_)) = client
                                .lookup_service("svc_owner:com.apple.backboard.watchdog")
                            {
                                ws_ready = true;
                                eprintln!(
                                    "[fork SpringBoard] backboard.watchdog ready after {}ms",
                                    ws_wait.elapsed().as_millis()
                                );
                                std::thread::sleep(std::time::Duration::from_millis(200));
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        if !ws_ready {
                            eprintln!(
                                "[fork SpringBoard] CARenderServer gate timed out after {}ms",
                                ws_wait.elapsed().as_millis()
                            );
                        }
                    }
                }
            }
            if std::env::var("HM_NATIVE_TIER1").as_deref() == Ok("1") {
                harmonios_runtime::mach_hub::set_native_tier1_interception(true);
            }
            harmonios_runtime::iosurface::set_shared_fd_dir(&surfaces_dir.to_string_lossy());
            let run_ms = options.run_ms.max(500);
            let mut exec_count = 0u32;
            loop {
                exec_count += 1;
                let was_xpcproxy = run_guest_path == "/usr/libexec/xpcproxy";
                let backend = match Backend::new(backend::Config {
                    log: None,
                    max_traps: options.max_traps,
                    echo_console: !options.quiet,
                    pid: run_pid,
                }) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("[fork {name}] backend error: {e}");
                        unsafe { libc::_exit(2) };
                    }
                };
                if let Some((target_pid, ref svc)) = run_bootstrap_target {
                    unsafe {
                        let proc_ref = &*backend.process();
                        let _ = harmonios_runtime::mach_hub::MachHub::global()
                            .bind_remote_bootstrap_port(proc_ref, target_pid, svc);
                    }
                }
                if run_pid == 1 {
                    for kv in [
                        "PATH=/usr/sbin:/sbin:/usr/bin:/bin",
                        "HOME=/var/root",
                        "USER=root",
                        "LOGNAME=root",
                    ] {
                        let prefix = kv.split('=').next().unwrap_or("");
                        if !run_envp.iter().any(|e| e.starts_with(&format!("{prefix}="))) {
                            run_envp.push(kv.to_string());
                        }
                    }
                }
                if !run_envp.iter().any(|e| e.starts_with("CA_HEARTBEAT_RATE=")) {
                    run_envp.push("CA_HEARTBEAT_RATE=60".to_string());
                }
                if std::env::var("HM_OS_ACTIVITY_DT_MODE").as_deref() == Ok("1")
                    && (run_guest_path == "/usr/libexec/lsd"
                        || run_guest_path.contains("SpringBoard")
                        || run_guest_path.contains("backboardd")
                        || run_guest_path.contains("containermanagerd")
                        || run_guest_path.contains("mobileactivationd"))
                {
                    if !run_envp.iter().any(|e| e.starts_with("OS_ACTIVITY_DT_MODE=")) {
                        run_envp.push("OS_ACTIVITY_DT_MODE=1".to_string());
                    }
                }
                if run_pid != 1 {
                    let is_mobile = run_guest_path.contains("SpringBoard")
                        || (run_guest_path == "/usr/libexec/lsd"
                            && !run_argv.iter().any(|a| a == "runAsRoot"));
                    let (uid, gid) = if is_mobile { (501u32, 501u32) } else { (0u32, 0u32) };
                    harmonios_runtime::darwin::vpm_proc::register_process(
                        run_pid,
                        1,
                        uid,
                        gid,
                        &run_guest_path,
                    );
                }
                eprintln!(
                    "[fork {name}] launching pid={run_pid} os_pid={} exec={run_guest_path}",
                    std::process::id()
                );
                match guest::run_dyld_with_args(
                    &run_host_binary,
                    &run_guest_path,
                    &run_argv,
                    &run_envp,
                    &cache,
                    &backend,
                    options.max_traps,
                    if was_xpcproxy { 0 } else { run_ms },
                ) {
                    Ok(outcome) => {
                        eprintln!(
                            "[fork {name}] pid={run_pid} exec={run_guest_path} status={} traps={} tls={} elapsed={}ms {}",
                            outcome.status_label(),
                            backend.trap_count(),
                            harmonios_emulator::signals::tls_trap_count(),
                            outcome.elapsed.as_millis(),
                            outcome.detail
                        );
                        let _ = std::io::Write::flush(&mut std::io::stderr());
                        if was_xpcproxy && exec_count < 2 {
                            // `backboardd-exec` handles `SETEXEC` on a pristine COW cache.
                            unsafe { libc::_exit(0) };
                        }
                        unsafe {
                            libc::_exit(if outcome.status == Status::Returned { 0 } else { 1 });
                        }
                    }
                    Err(e) => {
                        eprintln!("[fork {name}] run_dyld error: {e}");
                        let _ = std::io::Write::flush(&mut std::io::stderr());
                        unsafe { libc::_exit(3) };
                    }
                }
            }
        }
        children.push((*name, *pid, child_pid));
    }

    // Parent starts HubRelayServer after forking so no threads are active across fork().
    let hub_server = harmonios_runtime::host::HubRelayServer::start(&hub_sock)?;
    let deadline = started + std::time::Duration::from_millis(options.timeout_ms.max(5000));
    let mut results = Vec::new();
    for (name, pid, os_pid) in children {
        let exit_code = loop {
            let mut status: libc::c_int = 0;
            let got = unsafe { libc::waitpid(os_pid, &mut status, libc::WNOHANG) };
            if got == os_pid {
                if libc::WIFEXITED(status) {
                    break Some(libc::WEXITSTATUS(status));
                }
                if libc::WIFSIGNALED(status) {
                    break Some(128 + libc::WTERMSIG(status));
                }
                break Some(-1);
            }
            if std::time::Instant::now() >= deadline {
                unsafe {
                    libc::kill(os_pid, libc::SIGKILL);
                    libc::waitpid(os_pid, &mut status, 0);
                }
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        results.push(serde_json::json!({
            "name": name,
            "pid": pid,
            "osPid": os_pid,
            "exitCode": exit_code,
        }));
    }
    let out = serde_json::json!({
        "schemaVersion": 1,
        "mode": "fork-cow-vpm",
        "osVersion": info.os_version_string(),
        "elapsedMs": started.elapsed().as_millis() as u64,
        "hubProcesses": hub_server.process_count(),
        "hubServices": hub_server.service_count(),
        "hubMachMsgs": hub_server.mach_msg_count(),
        "services": results,
    });
    println!("{out}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    std::process::exit(0);
}

fn run_multi(options: &Options) -> Result<bool, String> {
    let cache = options
        .cache
        .clone()
        .ok_or("--cache is required with --mode multi")?;
    let cache_info = options
        .cache_info
        .clone()
        .ok_or("--cache-info is required with --mode multi")?;
    let emulator_bin = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let find_in_overlays = |rel: &str| -> Option<PathBuf> {
        for root in &options.rootfs {
            let candidate = root.join(rel.trim_start_matches('/'));
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    };
    let mut services = Vec::new();
    let specs = [
        ("launchd", "/sbin/launchd", 1u32, options.run_ms.max(500)),
        ("backboardd", "/usr/libexec/backboardd", 2u32, options.run_ms.max(500)),
        (
            "SpringBoard",
            "/System/Library/CoreServices/SpringBoard.app/SpringBoard",
            3u32,
            options.run_ms.max(500),
        ),
    ];
    for (name, guest_path, pid, run_ms) in specs {
        if let Some(host_binary) = find_in_overlays(guest_path) {
            services.push(ServiceSpec {
                name: name.into(),
                host_binary,
                guest_exe_path: guest_path.into(),
                pid,
                max_traps: options.max_traps,
                run_ms,
            });
        }
    }
    if services.is_empty() {
        return Err(
            "no iOS services found in --rootfs overlays (expected launchd/backboardd/SpringBoard)"
                .into(),
        );
    }
    let config = MultiProcessConfig {
        emulator_bin,
        cache,
        cache_info,
        rootfs: options.rootfs.clone(),
        ipc_dir: options
            .ipc_dir
            .clone()
            .or_else(|| Some(PathBuf::from("/tmp/hm_ios273_ipc"))),
        probe_4cc664: std::env::var_os("HM_PROBE_4CC664").is_some(),
        timeout_ms: options.timeout_ms,
        services,
    };
    let host = SubprocessHost::new(config);
    let report = host.run_services(&host.config().services)?;
    let json = serde_json::to_string(&report).map_err(|e| format!("serialize report: {e}"))?;
    if options.json {
        println!("{json}");
    } else {
        println!(
            "mode       {} ({} services, {}ms, totalTraps={}, totalTlsTraps={}, hubProcs={}, hubSvcs={}, hubMsgs={})",
            report.mode.label(),
            report.services.len(),
            report.elapsed_ms,
            report.total_traps,
            report.total_tls_traps,
            report.hub_processes,
            report.hub_services,
            report.hub_mach_msgs
        );
        for svc in &report.services {
            println!(
                "  {:<12} pid={} status={} traps={} tls={} elapsed={}ms {}",
                svc.name,
                svc.pid,
                svc.status,
                svc.traps,
                svc.tls_traps,
                svc.elapsed_ms,
                svc.detail
            );
        }
    }
    Ok(report
        .services
        .iter()
        .any(|s| s.status == "returned" || s.traps > 0))
}

fn print_human(outcome: &Outcome, image: &Image, backend: &Backend) {
    println!("image      {}", image.path.display());
    println!("entry      {:#x} ({})", image.entry_address, image.entry_command);
    println!("status     {}", outcome.status_label());
    if let Some(value) = outcome.returned {
        println!("returned   {value}");
    }
    println!("fixups     {}", image.fixups);
    println!("rewrites   {}", image.rewrites.len());
    if image.arm64e {
        println!(
            "pac        {} instructions stripped (arm64e)",
            image.pac_stripped
        );
    }
    println!("traps      {}", backend.trap_count());
    if !outcome.detail.is_empty() {
        println!("detail     {}", outcome.detail);
    }
}

fn seed_mobileactivation_data_ark(var_root: &std::path::Path) {
    let sys_dir = var_root.join("private/var/containers/Data/System");
    let Ok(entries) = std::fs::read_dir(&sys_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let meta = dir.join(".com.apple.mobile_container_manager.metadata.plist");
        if !meta.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&meta) else {
            continue;
        };
        if !bytes
            .windows(b"com.apple.mobileactivationd".len())
            .any(|w| w == b"com.apple.mobileactivationd")
        {
            continue;
        }
        let ark = dir.join("Library/internal/data_ark.plist");
        let _ = std::fs::create_dir_all(ark.parent().unwrap());
        for (key, typ, val) in [
            ("-PreSydroDataMigrationCompleted", "bool", "true"),
            ("-DataMigrationCompleted", "bool", "true"),
            ("-ActivationState", "string", "Activated"),
        ] {
            let _ = std::process::Command::new("/usr/libexec/PlistBuddy")
                .args(["-c", &format!("Delete :{key}")])
                .arg(&ark)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = std::process::Command::new("/usr/libexec/PlistBuddy")
                .args(["-c", &format!("Add :{key} {typ} {val}")])
                .arg(&ark)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        eprintln!("[vpm] seeded mobileactivationd data_ark.plist at {}", ark.display());
    }
}

fn read_identity_panel(root: &std::path::Path) -> Option<(u32, u32, u32)> {
    let text = std::fs::read_to_string(root.join("System/Library/Caches/harmonios/identity")).ok()?;
    let mut w = 0u32;
    let mut h = 0u32;
    let mut ppi = 0u32;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("panel_width=") {
            w = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("panel_height=") {
            h = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("panel_ppi=") {
            ppi = v.trim().parse().unwrap_or(0);
        }
    }
    (w > 0 && h > 0).then_some((w, h, if ppi > 0 { ppi } else { 458 }))
}

/// Standalone `execve()`'d VPM worker process (used for `SpringBoard` so macOS
/// gives it a fresh XPC domain for `MTLCompilerService` / MoltenVK).
fn run_vpm_worker(worker_name: &str, options: &Options) -> Result<bool, String> {
    let cache_path = options
        .cache
        .as_ref()
        .ok_or("--vpm-worker requires --cache")?;
    let info_path = options
        .cache_info
        .as_ref()
        .ok_or("--vpm-worker requires --cache-info")?;
    for dir in &options.rootfs {
        harmonios_runtime::host::posix::set_rootfs(dir);
        if dir
            .join("System/Library/CoreServices/SystemVersion.plist")
            .exists()
        {
            harmonios_runtime::darwin::sysctl::load_identity_from_ios_root(dir);
        }
    }
    let sys_root = options
        .rootfs
        .iter()
        .find(|r| r.join("System/Library/Caches/harmonios/registry.bin").exists())
        .or_else(|| {
            options
                .rootfs
                .iter()
                .find(|r| r.join("System/Library/CoreServices/SystemVersion.plist").exists())
        })
        .or_else(|| options.rootfs.last());
    if let Some(root) = sys_root {
        harmonios_runtime::darwin::sysctl::load_identity_from_ios_root(root);
        let (pw, ph, ppi) = read_identity_panel(root).unwrap_or((1284, 2778, 458));
        harmonios_runtime::darwin::iokit_sim::configure_root_and_panel(
            Some(root),
            pw,
            ph,
            ppi,
            60,
        );
        harmonios_runtime::darwin::iokit_sim::hm_sim_set_display_render_scale(1.0);
    }
    let info = CacheInfo::load(info_path)?;
    let cache = LoadedSharedCache::load(cache_path, &info)?;
    let ipc_dir = options
        .ipc_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/tmp/hm_emulator_ipc"));
    let surfaces_dir = ipc_dir.join("surfaces");
    let _ = std::fs::create_dir_all(&surfaces_dir);
    let hub_sock = ipc_dir.join("hub.sock");

    let wait_start = std::time::Instant::now();
    while !hub_sock.exists() && wait_start.elapsed() < std::time::Duration::from_secs(15) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !hub_sock.exists() {
        return Err(format!("[worker {worker_name}] hub.sock never appeared"));
    }
    harmonios_runtime::mach_hub::set_hub_sock_path(Some(hub_sock.clone()));
    let client = harmonios_runtime::host::HubRelayClient::new(hub_sock.clone());
    let is_backboardd = worker_name == "backboardd-exec";
    let default_pid = if is_backboardd { 4u32 } else { 3u32 };
    let _ = client.register_process(default_pid, worker_name);

    let bs_wait = std::time::Instant::now();
    while bs_wait.elapsed() < std::time::Duration::from_secs(15) {
        if let Ok(Some(_)) = client.lookup_service("com.apple.xpc.launchd.bootstrap") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    let label = if is_backboardd {
        "com.apple.backboardd.exec".to_string()
    } else {
        format!("com.apple.{worker_name}")
    };
    let mut run_pid = default_pid;
    let mut run_guest_path = if is_backboardd {
        "/usr/libexec/backboardd".to_string()
    } else {
        "/System/Library/CoreServices/SpringBoard.app/SpringBoard".to_string()
    };
    let mut run_argv: Vec<String> = Vec::new();
    let mut run_envp: Vec<String> = Vec::new();
    let mut run_bootstrap_target: Option<(u32, String)> = None;

    let sp_wait = std::time::Instant::now();
    while sp_wait.elapsed() < std::time::Duration::from_secs(300) {
        if let Ok(Some(job)) = client.poll_spawn(&label) {
            run_pid = job.pid;
            run_guest_path = job.executable;
            run_argv = job.argv;
            run_envp = job.envp;
            run_bootstrap_target = job.bootstrap_target;
            if is_backboardd {
                std::thread::sleep(std::time::Duration::from_millis(350));
            }
            let _ = client.register_process(run_pid, &run_guest_path);
            eprintln!(
                "[exec {worker_name}] claimed launchd {label} pid={run_pid} exec={run_guest_path} argv={run_argv:?}"
            );
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    if run_argv.is_empty() {
        return Ok(true);
    }

    if !is_backboardd {
        let ws_wait = std::time::Instant::now();
        while ws_wait.elapsed() < std::time::Duration::from_secs(60) {
            let bb_ok = client
                .lookup_service("svc_owner:com.apple.backboard.watchdog")
                .ok()
                .flatten()
                .is_some();
            let rb_ok = client
                .lookup_service("svc_owner:com.apple.runningboard")
                .ok()
                .flatten()
                .is_some();
            if bb_ok && rb_ok {
                eprintln!(
                    "[exec {worker_name}] backboard.watchdog + runningboard ready after {}ms",
                    ws_wait.elapsed().as_millis()
                );
                std::thread::sleep(std::time::Duration::from_millis(200));
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    if is_backboardd {
        let hid_sock = ipc_dir.join("hid.sock");
        let _ = std::fs::remove_file(&hid_sock);
        if let Ok(sock) = std::os::unix::net::UnixDatagram::bind(&hid_sock) {
            let _ = std::thread::Builder::new()
                .name("hm-hid-ipc".into())
                .spawn(move || {
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = sock.recv(&mut buf) {
                        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&buf[..n]) else {
                            continue;
                        };
                        if let Some(arr) = val.get("tap").and_then(|v| v.as_array()) {
                            if arr.len() >= 2 {
                                let x = arr[0].as_f64().unwrap_or(0.5) as f32;
                                let y = arr[1].as_f64().unwrap_or(0.5) as f32;
                                harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 0, x, y, 0);
                                std::thread::sleep(std::time::Duration::from_millis(35));
                                harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 2, x, y, 0);
                            }
                        } else if let Some(arr) = val.get("longPress").and_then(|v| v.as_array()) {
                            if arr.len() >= 2 {
                                let x = arr[0].as_f64().unwrap_or(0.5) as f32;
                                let y = arr[1].as_f64().unwrap_or(0.5) as f32;
                                harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 0, x, y, 0);
                                std::thread::sleep(std::time::Duration::from_millis(550));
                                harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 2, x, y, 0);
                            }
                        } else if let Some(arr) = val.get("swipe").and_then(|v| v.as_array()) {
                            if arr.len() >= 4 {
                                let x1 = arr[0].as_f64().unwrap_or(0.5) as f32;
                                let y1 = arr[1].as_f64().unwrap_or(0.5) as f32;
                                let x2 = arr[2].as_f64().unwrap_or(0.5) as f32;
                                let y2 = arr[3].as_f64().unwrap_or(0.5) as f32;
                                let dur = arr.get(4).and_then(|v| v.as_u64()).unwrap_or(240).clamp(60, 1200);
                                let steps = (dur / 10).clamp(4, 80);
                                let step_ms = (dur / steps).max(2);
                                harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 0, x1, y1, 0);
                                for s in 1..steps {
                                    std::thread::sleep(std::time::Duration::from_millis(step_ms));
                                    let t = s as f32 / steps as f32;
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_touch(
                                        0,
                                        1,
                                        x1 + (x2 - x1) * t,
                                        y1 + (y2 - y1) * t,
                                        0,
                                    );
                                }
                                std::thread::sleep(std::time::Duration::from_millis(step_ms));
                                harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 2, x2, y2, 0);
                            }
                        } else if let Some(key) = val.get("key").and_then(|v| v.as_str()) {
                            match key.to_ascii_uppercase().as_str() {
                                "HOME" => {
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, true, 0);
                                    std::thread::sleep(std::time::Duration::from_millis(40));
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, false, 0);
                                }
                                "POWER" => {
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_button(0x0C, 0x30, true, 0);
                                    std::thread::sleep(std::time::Duration::from_millis(40));
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_button(0x0C, 0x30, false, 0);
                                }
                                "VOLUME_UP" => {
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_button(0x0C, 0xE9, true, 0);
                                    std::thread::sleep(std::time::Duration::from_millis(40));
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_button(0x0C, 0xE9, false, 0);
                                }
                                "VOLUME_DOWN" => {
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_button(0x0C, 0xEA, true, 0);
                                    std::thread::sleep(std::time::Duration::from_millis(40));
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_button(0x0C, 0xEA, false, 0);
                                }
                                "APP_SWITCH" => {
                                    // Swipe up from bottom and pause briefly.
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 0, 0.5, 0.99, 0);
                                    for s in 1..=12 {
                                        std::thread::sleep(std::time::Duration::from_millis(12));
                                        let t = s as f32 / 12.0;
                                        harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 1, 0.5, 0.99 - 0.35 * t, 0);
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(220));
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 2, 0.5, 0.64, 0);
                                }
                                "SPOTLIGHT" => {
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 0, 0.5, 0.35, 0);
                                    for s in 1..=10 {
                                        std::thread::sleep(std::time::Duration::from_millis(12));
                                        let t = s as f32 / 10.0;
                                        harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 1, 0.5, 0.35 + 0.25 * t, 0);
                                    }
                                    harmonios_runtime::darwin::iokit_sim::inject_hid_touch(0, 2, 0.5, 0.60, 0);
                                }
                                _ => {}
                            }
                        }
                    }
                });
        }
    }

    if std::env::var("HM_NATIVE_TIER1").as_deref() == Ok("1") {
        harmonios_runtime::mach_hub::set_native_tier1_interception(true);
    }
    harmonios_runtime::iosurface::set_shared_fd_dir(&surfaces_dir.to_string_lossy());
    let run_host_binary = options
        .rootfs
        .iter()
        .map(|root| root.join(run_guest_path.trim_start_matches('/')))
        .find(|p| p.exists())
        .ok_or_else(|| format!("[exec {worker_name}] binary not found: {run_guest_path}"))?;

    let backend = Backend::new(backend::Config {
        log: None,
        max_traps: options.max_traps,
        echo_console: !options.quiet,
        pid: run_pid,
    })?;
    if let Some((target_pid, ref svc)) = run_bootstrap_target {
        unsafe {
            let proc_ref = &*backend.process();
            let _ = harmonios_runtime::mach_hub::MachHub::global()
                .bind_remote_bootstrap_port(proc_ref, target_pid, svc);
        }
    }
    if !run_envp.iter().any(|e| e.starts_with("CA_HEARTBEAT_RATE=")) {
        run_envp.push("CA_HEARTBEAT_RATE=60".to_string());
    }
    if std::env::var("HM_OS_ACTIVITY_DT_MODE").as_deref() == Ok("1")
        && !run_envp.iter().any(|e| e.starts_with("OS_ACTIVITY_DT_MODE="))
    {
        run_envp.push("OS_ACTIVITY_DT_MODE=1".to_string());
    }
    let (uid, gid) = if is_backboardd { (0, 0) } else { (501, 501) };
    harmonios_runtime::darwin::vpm_proc::register_process(run_pid, 1, uid, gid, &run_guest_path);
    eprintln!(
        "[exec {worker_name}] launching pid={run_pid} os_pid={} exec={run_guest_path}",
        std::process::id()
    );
    let run_ms = options.run_ms.max(500);
    let outcome = guest::run_dyld_with_args(
        &run_host_binary,
        &run_guest_path,
        &run_argv,
        &run_envp,
        &cache,
        &backend,
        options.max_traps,
        run_ms,
    )?;
    eprintln!(
        "[exec {worker_name}] pid={run_pid} exec={run_guest_path} status={} traps={} tls={} elapsed={}ms {}",
        outcome.status_label(),
        backend.trap_count(),
        harmonios_emulator::signals::tls_trap_count(),
        outcome.elapsed.as_millis(),
        outcome.detail
    );
    Ok(true)
}
