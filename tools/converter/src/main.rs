use harmonios_converter::{
    analyzer, aot, device::DeviceManager, probe_tools, shell, toolkit, unpacker,
};
use std::env;
use std::path::{Path, PathBuf};

fn print_usage() {
    println!(
        r#"Harmonios unified Rust toolchain

Usage:
    harmonios install <App.ipa|App.tipa|App.deb|App.app> [--device <id>] [--launch] [--via-installer|--local]
    harmonios installer <status|update-runtime|factory-reset|deploy> [--device <id>] [--timeout <sec>]
    harmonios factory-reset [--device <id>] [--bundle <host_id>] [--launch]
    harmonios setup runtime|ioscache [--device <id>] [--force]
    harmonios run <bundle-id> [--device <id>] [--fast]
    harmonios shell [--device <id>] [-c <cmd> | <cmd...>]
    harmonios debug <bundle-id> [run|collect|logs|status|screenshot|report|analyze|stop] [options]
    harmonios apps
    harmonios performance [configure|record|report] [options]
    debug also supports: frames, threads, memory, crashes (see harmonios debug --help)

    run/debug options: --device ID --bundle HOST_ID --output DIR --timeout SECONDS
                       --fast (reuse current host) --rebuild (full incremental deployment)
    debug defaults to run + report + screenshot; debug report/analyze work offline.

Advanced commands:
    harmonios convert <App.ipa|App.tipa|App.deb> [--out <output_dir>]
    harmonios inspect <App.ipa|App.tipa|App.deb>
    harmonios list [--device <id>]
    harmonios remove <app_dir_or_bundle> [--device <id>]
    harmonios prepare-ipa <App.ipa|App.tipa|App.deb>
    harmonios pack-macho <Mach-O> <output_dir> [--role target|bootstrap|dyld]
    harmonios audit-arm64e-target <Mach-O>
    harmonios prepare-arm64e-experiment <Mach-O> <output>
    harmonios prepare-bootstrap <dyld> <cache> <output_dir>
    harmonios pack-probe <image> <assembly>
    harmonios pack-darwin-probe <output_dir>
    harmonios make-bootstrap-fixture <output_dir> --clang <path> --objcopy <path>
    harmonios cache-info <cache>
    harmonios dump-backboard-headers <cache> <output_dir> --ipsw <path>
    harmonios cache-read <cache> <VM_address> <size> <output_file>
    harmonios cache-symbol <cache> <library> <symbol>
    harmonios cache-pointers <cache> <VM_address> [--count 1]
    harmonios cache-disassemble <cache> <VM_address> [--size 256] [--output <directory>]
    harmonios cache-address <cache> <address> [--runtime-base <base>]
    harmonios cache-objc-class <cache> <classref_VM_address>
    harmonios cache-selector <cache> <stub_VM_address>
    harmonios pack-cache <cache> <output_dir> --pages <config> [--clang <path>] [--soname <name>] [--shared-text] [--shared-text-mode safe|fast|reg:N] [--shared-text-x18-offset 0xff0]
    harmonios pack-cache <cache> --audit-full
    harmonios verify-relinked-cache <ELF> <package.json>
    harmonios pack-cache-data <cache> <output_file>
    harmonios pack-objc-trampolines <dylib> <output_dir> [--pools 8]
    harmonios pack-objc-trampolines <dylib> --verify-elf <ELF>
    harmonios build [--clean] [--output <directory>]
    harmonios sign [--output <directory>]
    harmonios run-device [--device <id>] [--skip-build] [--skip-install] [--output <directory>]
    harmonios collect-device [--device <id>] [--output <directory>]
    harmonios repeat-run-acceptance [--runs 3] [--output <directory>]
    harmonios analyze-device-fault <report.json>
    harmonios analyze-workqueue-report <report.json>
    harmonios audit-libsystem-shim <cache> <package.json> <output_dir>
    harmonios stage-sysroot <source_dir> [--output <directory>]
    harmonios stage-system-resources <source_dir> <paths...> [--output <directory>]
    harmonios fetch-zip-member <URL> <member> <output_file> [--workers 16]
    harmonios inspect-zip-member <URL> <member>
    harmonios extract-sysroot <archive> <output_dir> --ipsw <path> --pem-db <path>
    harmonios extract-bootstrap <archive> <output_dir> --ipsw <path> --cache <cache>
    harmonios render-probe

Examples:
    harmonios install /path/to/MyCoolApp.ipa
    harmonios install /path/to/MyCoolApp.app
    harmonios inspect /path/to/MyCoolApp.ipa
    harmonios convert /path/to/MyCoolApp.ipa --out ./dist
    harmonios list
"#
    );
}

fn cmd_inspect(ipa_path: &Path) -> Result<(), String> {
    if !ipa_path.exists() {
        return Err(format!("IPA file not found: {:?}", ipa_path));
    }
    println!("==> Inspecting IPA: {:?}", ipa_path);
    let app = unpacker::unpack_ipa(ipa_path)?;
    let image = analyzer::analyze_app(&app, ipa_path)?;
    let json = serde_json::to_string_pretty(&image).map_err(|e| e.to_string())?;
    println!("{json}");
    Ok(())
}

fn cmd_convert(ipa_path: &Path, out_dir: Option<PathBuf>) -> Result<(), String> {
    if !ipa_path.exists() {
        return Err(format!("IPA file not found: {:?}", ipa_path));
    }
    println!("==> [1/3] Unpacking IPA: {:?}", ipa_path);
    let app = unpacker::unpack_ipa(ipa_path)?;
    let image = analyzer::analyze_app(&app, ipa_path)?;

    let target_out = match out_dir {
        Some(d) => d,
        None => {
            let mut d = env::current_dir().map_err(|e| e.to_string())?;
            d.push(format!("build-{}", app.bundle_id));
            d
        }
    };

    let app_dir = target_out.join(&app.app_dir_name);
    println!("==> [2/3] Extracting bundle resources to {:?}", app_dir);
    let bundle_result = unpacker::extract_bundle_to_dir(ipa_path, &app_dir)?;

    println!("==> [3/3] Generating AOT packaging artifacts...");
    aot::generate_aot_artifacts(&image, &app, &bundle_result, Some(ipa_path), &app_dir)?;

    println!("\n==> Conversion completed successfully: {:?}", app_dir);
    println!("    App Name:     {}", app.bundle_name);
    println!("    Bundle ID:    {}", app.bundle_id);
    println!("    Version:      {}", app.version);
    println!("    Executable:   {}", app.executable_name);
    println!("    Total Size:   {}", bundle_result.formatted_size);
    Ok(())
}

fn cmd_list(device_opt: Option<&str>) -> Result<(), String> {
    let device_mgr = DeviceManager::new()?;
    let device = device_mgr.resolve_device(device_opt)?;
    println!("==> Installed applications on device ({device}):");
    let apps = device_mgr.list_apps_on_device(&device)?;
    if apps.is_empty() {
        println!("    (No extra applications installed in Harmonios sandbox)");
    } else {
        for app in apps {
            println!("    • {}", app);
        }
    }
    Ok(())
}

fn cmd_remove(target_app: &str, device_opt: Option<&str>) -> Result<(), String> {
    let device_mgr = DeviceManager::new()?;
    let device = device_mgr.resolve_device(device_opt)?;
    let app_dir = if target_app.ends_with(".app") {
        target_app.to_string()
    } else {
        format!("{}.app", target_app)
    };
    println!("==> Removing {} from device ({})...", app_dir, device);
    device_mgr.remove_app_from_device(&device, &app_dir)?;
    println!("==> Successfully removed.");
    Ok(())
}

fn probe_cli_quote(a: &str) -> String {
    if a.is_empty() || a.chars().any(|c| c.is_whitespace() || c == '\'' || c == '"') {
        format!("'{}'", a.replace('\'', "'\\''"))
    } else {
        a.to_string()
    }
}

fn resolve_host_dyld_sym(spec: &str) -> Option<String> {
    let hex_str = spec
        .strip_prefix("cache+")
        .unwrap_or(spec)
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    let raw = u64::from_str_radix(hex_str, 16).ok()?;
    let target_va = if spec.starts_with("cache+") || raw < 0x180000000 {
        0x180000000u64.wrapping_add(raw)
    } else {
        raw
    };
    let home = std::env::var("HOME").ok()?;
    let cache_dir = PathBuf::from(home).join(".harmonios-installer/firmware-extracted/cache");
    let main_cache = cache_dir.join("dyld_shared_cache_arm64e");
    let data = std::fs::read(&main_cache).ok()?;
    if data.len() < 0x200 {
        return None;
    }
    let u32_at = |buf: &[u8], off: usize| -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap_or([0; 4]))
    };
    let u64_at = |buf: &[u8], off: usize| -> u64 {
        u64::from_le_bytes(buf[off..off + 8].try_into().unwrap_or([0; 8]))
    };
    let img_off = u32_at(&data, 0x1c0) as usize;
    let img_cnt = u32_at(&data, 0x1c4) as usize;
    let mut best: Option<(u64, String)> = None;
    for i in 0..img_cnt {
        let entry = img_off + i * 32;
        if entry + 32 > data.len() {
            break;
        }
        let addr = u64_at(&data, entry);
        let path_off = u32_at(&data, entry + 24) as usize;
        if addr <= target_va && path_off < data.len() {
            if best.as_ref().map_or(true, |(b, _)| addr >= *b) {
                let end = data[path_off..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| path_off + p)
                    .unwrap_or(data.len());
                let path = String::from_utf8_lossy(&data[path_off..end]).into_owned();
                best = Some((addr, path));
            }
        }
    }
    let (img_addr, img_path) = best?;
    let name = img_path.rsplit('/').next().unwrap_or(&img_path);
    Some(format!(
        "host-dyld: cache+0x{:x} (va=0x{:x}) -> {}+0x{:x} ({})",
        target_va.wrapping_sub(0x180000000),
        target_va,
        name,
        target_va.wrapping_sub(img_addr),
        img_path
    ))
}

fn cmd_probe_cli(raw_args: &[String]) -> Result<(), String> {
    let mut device_opt: Option<String> = std::env::var("HARMONIOS_DEVICE")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < raw_args.len() {
        if raw_args[i] == "--device" && i + 1 < raw_args.len() {
            device_opt = Some(raw_args[i + 1].clone());
            i += 2;
        } else {
            rest.push(raw_args[i].clone());
            i += 1;
        }
    }

    // Host-side `probe disas / sym / crash` subcommands.
    match rest.first().map(|s| s.as_str()) {
        Some("disas") => return probe_tools::cmd_probe_disas(device_opt.as_deref(), &rest[1..]),
        Some("crash") => return probe_tools::cmd_probe_crash(device_opt.as_deref(), &rest[1..]),
        Some("sym") => {
            if rest.len() == 2 && rest[1].starts_with("cache+") {
                if let Some(line) = resolve_host_dyld_sym(&rest[1]) {
                    println!("{line}");
                    return Ok(());
                }
            }
            return probe_tools::cmd_probe_sym(device_opt.as_deref(), &rest[1..]);
        }
        _ => {}
    }

    let mut shell_args: Vec<String> = Vec::new();
    if let Some(dev) = device_opt {
        shell_args.push("--device".to_string());
        shell_args.push(dev);
    }

    // Batch mode: `harmonios probe batch -f script.probe` or `harmonios probe batch "cmd1; cmd2"`
    if rest.first().map(|s| s.as_str()) == Some("batch") {
        let mut lines: Vec<String> = Vec::new();
        if rest.get(1).map(|s| s.as_str()) == Some("-f") {
            let path = rest
                .get(2)
                .ok_or_else(|| "usage: harmonios probe batch -f <script.probe>".to_string())?;
            let content = std::fs::read_to_string(path)
                .map_err(|e| format!("failed to read {path}: {e}"))?;
            for l in content.lines() {
                let t = l.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                lines.push(if t.starts_with("probe ") {
                    t.to_string()
                } else {
                    format!("probe {t}")
                });
            }
        } else if let Some(joined) = rest.get(1) {
            for part in joined.split(';') {
                let t = part.trim();
                if t.is_empty() {
                    continue;
                }
                lines.push(if t.starts_with("probe ") {
                    t.to_string()
                } else {
                    format!("probe {t}")
                });
            }
        } else {
            return Err("usage: harmonios probe batch <-f file | \"cmd1; cmd2\">".to_string());
        }
        if lines.is_empty() {
            return Ok(());
        }
        shell_args.push(lines.join("; "));
        return shell::cmd_shell(&shell_args);
    }

    let mut probe_parts: Vec<String> = vec!["probe".to_string()];
    for a in &rest {
        probe_parts.push(probe_cli_quote(a));
    }
    shell_args.push(probe_parts.join(" "));
    shell::cmd_shell(&shell_args)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_usage();
        std::process::exit(1);
    }

    let command = args[1].as_str();
    let result = match command {
        "--version" | "-V" => {
            println!("harmonios {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "inspect" => {
            if args.len() < 3 {
                eprintln!("Error: inspect requires an IPA path");
                std::process::exit(1);
            }
            cmd_inspect(Path::new(&args[2]))
        }
        "convert" => {
            if args.len() < 3 {
                eprintln!("Error: convert requires an IPA path");
                std::process::exit(1);
            }
            let mut out = None;
            let mut idx = 3;
            while idx < args.len() {
                if args[idx] == "--out" && idx + 1 < args.len() {
                    out = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            cmd_convert(Path::new(&args[2]), out)
        }
        "install" | "installer" | "factory-reset" | "run" | "debug" | "setup" | "apps" => {
            toolkit::app_command(&args[1..])
        }
        "shell" => shell::cmd_shell(&args[2..]),
        "probe" => cmd_probe_cli(&args[2..]),
        "performance" => {
            let status = std::process::Command::new("python3")
                .arg("-c")
                .arg(include_str!("../../performance.py"))
                .args(&args[2..])
                .status();
            match status {
                Ok(status) => std::process::exit(status.code().unwrap_or(1)),
                Err(error) => Err(format!("performance requires Python 3: {error}")),
            }
        }
        "list" => {
            let mut device_opt = None;
            if args.len() >= 4 && args[2] == "--device" {
                device_opt = Some(args[3].as_str());
            }
            cmd_list(device_opt)
        }
        "remove" => {
            if args.len() < 3 {
                eprintln!("Error: remove requires an application name");
                std::process::exit(1);
            }
            let app_name = &args[2];
            let mut device_opt = None;
            if args.len() >= 5 && args[3] == "--device" {
                device_opt = Some(args[4].as_str());
            }
            cmd_remove(app_name, device_opt)
        }
        "--help" | "-h" | "help" => {
            print_usage();
            Ok(())
        }
        "build"
        | "sign"
        | "verify-relinked-cache"
        | "audit-arm64e-target"
        | "prepare-arm64e-experiment"
        | "inspect-zip-member"
        | "fetch-zip-member"
        | "fetch-zip-member-aria2"
        | "extract-sysroot"
        | "extract-bootstrap"
        | "render-probe"
        | "pack-cache"
        | "derive-demand"
        | "analyze-device-fault"
        | "analyze-workqueue-report"
        | "repeat-run-acceptance"
        | "stage-sysroot"
        | "stage-system-resources"
        | "build-standard-ioscache"
        | "pack-cache-data"
        | "pack-objc-trampolines"
        | "pack-cache-overlay"
        | "run-device"
        | "collect-device"
        | "audit-libsystem-shim"
        | "prepare-ipa"
        | "pack-macho"
        | "build-target-elf"
        | "build-dylib-elf"
        | "import-ipsw"
        | "slim-installer-templates"
        | "optimize-installer-hap"
        | "resolve-quartzcore-patches"
        | "prepare-ios-system"
        | "pack-probe"
        | "pack-darwin-probe"
        | "make-bootstrap-fixture"
        | "prepare-bootstrap"
        | "cache-read"
        | "cache-symbol"
        | "cache-pointers"
        | "cache-disassemble"
        | "cache-address"
        | "cache-objc-class"
        | "cache-selector"
        | "dump-backboard-headers"
        | "cache-info" => toolkit::dispatch(args[1..].to_vec()),
        other => {
            eprintln!("Unknown command: {other}");
            print_usage();
            std::process::exit(1);
        }
    };

    if let Err(e) = result {
        eprintln!("\nError: {e}");
        std::process::exit(1);
    }
}
