pub mod aea_decrypt;
pub mod apps;
pub mod cache;
mod cache_debug;
pub mod cache_pack;
pub mod camera_prep;
pub mod data_pack;
mod device;
pub mod download;
pub mod elf_builder;
pub mod extract;
pub mod hap_repack;
pub mod ios_system_prep;
pub mod ipsw_fs;
mod fixtures;
mod headers;
pub mod macho;
pub mod native_install;
mod objc;
mod pacstrip;
mod reports;
pub mod rootfs_pack;
pub mod shared_text_aot;
mod staging;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Command,
};
type Result<T> = std::result::Result<T, String>;
fn root() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    p.canonicalize().unwrap_or(p)
}
fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}
fn write(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}
#[allow(dead_code)]
fn json(path: &Path) -> Result<Value> {
    serde_json::from_slice(&read(path)?).map_err(|e| e.to_string())
}
fn write_json(path: &Path, v: &impl serde::Serialize) -> Result<()> {
    write(
        path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(v).map_err(|e| e.to_string())?
        ),
    )
}
fn hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
fn run(c: &mut Command) -> Result<String> {
    let o = c.output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(format!(
            "{c:?}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}
fn arg(args: &[String], i: usize) -> Result<&str> {
    args.get(i)
        .map(String::as_str)
        .ok_or_else(|| "missing argument (harmonios <command> <input> <output>)".into())
}
fn option<'a>(a: &'a [String], n: &str) -> Option<&'a str> {
    a.iter()
        .position(|s| s == n)
        .and_then(|i| a.get(i + 1))
        .map(String::as_str)
}
pub fn dispatch(a: Vec<String>) -> Result<()> {
    if a.iter().any(|arg| arg == "--help" || arg == "-h") {
        crate::print_usage();
        return Ok(());
    }
    match arg(&a, 0)? {
        "verify-relinked-cache" => {
            let llvm = Path::new("/Applications/DevEco-Studio.app/Contents/sdk/default/hms/native/BiSheng/bin/llvm-nm");
            let result = cache_pack::verify_relinked_cache(
                Path::new(arg(&a, 1)?),
                Path::new(arg(&a, 2)?),
                llvm,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "audit-arm64e-target" => {
            let result = macho::audit_arm64e_target(Path::new(arg(&a, 1)?))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "prepare-arm64e-experiment" => {
            let result =
                macho::prepare_arm64e_experiment(Path::new(arg(&a, 1)?), Path::new(arg(&a, 2)?))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "dump-backboard-headers" => headers::dump(
            Path::new(arg(&a, 1)?),
            Path::new(arg(&a, 2)?),
            Path::new(option(&a, "--ipsw").ok_or("--ipsw required")?),
        ),
        "build" | "sign" => {
            let mut options = a[1..].to_vec();
            options.push("--build-only".into());
            device::execute(&options, false)
        }
        "inspect-zip-member" => {
            let metadata = download::locate(arg(&a, 1)?, arg(&a, 2)?)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&metadata).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "fetch-zip-member" | "fetch-zip-member-aria2" => {
            let workers = option(&a, "--workers")
                .or_else(|| option(&a, "--connections"))
                .unwrap_or("16")
                .parse::<usize>()
                .map_err(|e| e.to_string())?;
            download::download(arg(&a, 1)?, arg(&a, 2)?, Path::new(arg(&a, 3)?), workers)
        }
        "extract-sysroot" => extract::sysroot(
            Path::new(arg(&a, 1)?),
            Path::new(arg(&a, 2)?),
            Path::new(option(&a, "--ipsw").ok_or("--ipsw required")?),
            Path::new(option(&a, "--pem-db").ok_or("--pem-db required")?),
        ),
        "extract-bootstrap" => extract::bootstrap(
            Path::new(arg(&a, 1)?),
            Path::new(arg(&a, 2)?),
            Path::new(option(&a, "--ipsw").ok_or("--ipsw required")?),
            Path::new(option(&a, "--cache").ok_or("--cache required")?),
        ),
        "render-probe" => {
            for (path, words) in [
                (
                    "System/Library/Frameworks/QuartzCore.framework/QuartzCore",
                    vec![
                        "kCARender",
                        "CARenderSoftware",
                        "CARenderOGL",
                        "CARenderCARP",
                    ],
                ),
                (
                    "System/Library/Frameworks/IOSurface.framework/IOSurface",
                    vec![
                        "IOSurfaceCreate",
                        "IOSurfaceLock",
                        "IOSurfaceGetBaseAddress",
                        "IOConnect",
                    ],
                ),
                (
                    "System/Library/Frameworks/IOKit.framework/Versions/A/IOKit",
                    vec!["IOConnectTrap", "IOServiceOpen"],
                ),
            ] {
                let output = run(Command::new("nm")
                    .arg("-g")
                    .arg(root().join("artifacts/ios27-extract").join(path)))?;
                println!("{path}");
                for line in output
                    .lines()
                    .filter(|line| words.iter().any(|word| line.contains(word)))
                {
                    println!("{line}")
                }
            }
            Ok(())
        }
        "derive-demand" => {
            let overrides = option(&a, "--overrides").map(Path::new);
            let demand = cache_pack::derive_demand(
                Path::new(arg(&a, 1)?),
                Path::new(arg(&a, 2)?),
                overrides,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&demand).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "pack-cache" => {
            if a.iter().any(|v| v == "--audit-full") {
                let report = cache_pack::audit_full(Path::new(arg(&a, 1)?))?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
                );
                if report["failures"]
                    .as_array()
                    .is_some_and(|failures| !failures.is_empty())
                {
                    return Err("full cache image audit failed".into());
                }
                return Ok(());
            }
            let clang=option(&a,"--clang").map(PathBuf::from).unwrap_or_else(||PathBuf::from("/Applications/DevEco-Studio.app/Contents/sdk/default/hms/native/BiSheng/bin/clang"));
            let pac_mode = match option(&a, "--pac") {
                Some(value) => pacstrip::PacMode::parse(value)
                    .ok_or_else(|| "--pac expects one of: strip, none".to_string())?,
                None => pacstrip::PacMode::Strip,
            };
            let shared_text = if a.iter().any(|v| v == "--shared-text") {
                let mut opts = cache_pack::SharedTextPackOptions::default();
                if let Some(mode_str) = option(&a, "--shared-text-mode") {
                    opts.stub_mode = cache_pack::SharedTextStubMode::parse(mode_str).ok_or_else(
                        || "--shared-text-mode expects: safe, fast, or reg:<N>".to_string(),
                    )?;
                }
                if let Some(off_str) = option(&a, "--shared-text-x18-offset") {
                    let parsed = if let Some(hex) = off_str
                        .strip_prefix("0x")
                        .or_else(|| off_str.strip_prefix("0X"))
                    {
                        u16::from_str_radix(hex, 16)
                    } else {
                        off_str.parse::<u16>()
                    }
                    .map_err(|e| format!("invalid --shared-text-x18-offset: {e}"))?;
                    opts.tls_source = cache_pack::SharedTextTlsSource::X18Offset(parsed);
                }
                Some(opts)
            } else {
                None
            };
            let manifest = cache_pack::pack_with_shared_text(
                Path::new(arg(&a, 1)?),
                Path::new(arg(&a, 2)?),
                &clang,
                option(&a, "--pages").map(Path::new),
                a.iter().any(|v| v == "--full"),
                pac_mode,
                option(&a, "--soname").unwrap_or("libhm_ioscache.so"),
                shared_text.as_ref(),
            )?;
            let mut summary = serde_json::json!({
                "library": manifest["library"],
                "selectedBytes": manifest["selectedBytes"],
            });
            if let Some(layout) = manifest.get("sharedTextLayout") {
                summary["sharedTextLayout"] = layout.clone();
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "analyze-device-fault" | "analyze-workqueue-report" => {
            let value = if a[0] == "analyze-device-fault" {
                reports::fault(Path::new(arg(&a, 1)?))?
            } else {
                reports::workqueue(Path::new(arg(&a, 1)?))?
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "repeat-run-acceptance" => reports::repeat(&a[1..]),
        "stage-sysroot" => staging::sysroot(
            Path::new(arg(&a, 1)?),
            &option(&a, "--output")
                .map(PathBuf::from)
                .unwrap_or_else(|| root().join("harmonios/src/main/resources/rawfile/sysroot")),
        ),
        "stage-system-resources" => {
            let end = a.iter().position(|s| s == "--output").unwrap_or(a.len());
            let out = option(&a, "--output")
                .map(PathBuf::from)
                .unwrap_or_else(|| root().join("harmonios/src/main/resources/rawfile/sysroot"));
            let result = staging::resources(Path::new(arg(&a, 1)?), &out, &a[2..end])?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "build-standard-ioscache" => {
            let primary = Path::new(arg(&a, 1)?);
            let out = Path::new(arg(&a, 2)?);
            let mut overrides: Value = serde_json::from_str(CACHE_DEMAND_OVERRIDES)
                .unwrap_or_else(|_| serde_json::json!({}));
            overrides["primaryUUID"] = serde_json::json!(CACHE_DEMAND_OVERRIDES_UUID);
            if a.iter().any(|s| s == "--shared-text") {
                overrides["sharedText"] = serde_json::json!(true);
            }
            let manifest = cache_pack::build_standard_ioscache(primary, out, Some(&overrides))?;
            let mut out_json = serde_json::json!({
                "library": manifest["library"],
                "selectedBytes": manifest["selectedBytes"],
                "ranges": manifest["ranges"].as_array().map(|v| v.len()).unwrap_or(0),
            });
            if let Some(st) = manifest.get("sharedTextLayout") {
                out_json["sharedTextAudit"] = st["audit"].clone();
                out_json["stubChunks"] = serde_json::json!(st["stubChunks"].as_array().map(|v| v.len()).unwrap_or(0));
                out_json["privateDataSpanMB"] = serde_json::json!(st["privateDataSpan"].as_u64().unwrap_or(0) >> 20);
                out_json["roConstMirrorRequired"] = st["roConstMirrorRequired"].clone();
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&out_json)
                    .map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "pack-cache-data" => {
            let manifest = data_pack::pack(Path::new(arg(&a, 1)?), Path::new(arg(&a, 2)?))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "pack-objc-trampolines" => {
            let pools = option(&a, "--pools")
                .unwrap_or("8")
                .parse::<usize>()
                .map_err(|e| e.to_string())?;
            let result = if let Some(elf) = option(&a, "--verify-elf") {
                objc::verify(Path::new(arg(&a, 1)?), Path::new(elf), pools)?
            } else {
                objc::pack(Path::new(arg(&a, 1)?), Path::new(arg(&a, 2)?), pools)?
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "run-device" => device::execute(&a[1..], false),
        "collect-device" => device::execute(&a[1..], true),
        "audit-libsystem-shim" => {
            device::audit(
                Path::new(arg(&a, 1)?),
                Path::new(arg(&a, 2)?),
                Path::new(arg(&a, 3)?),
            )?;
            Ok(())
        }
        "pack-macho" => macho::pack(
            Path::new(arg(&a, 1)?),
            Path::new(arg(&a, 2)?),
            option(&a, "--role").unwrap_or("target"),
        ),
        "build-target-elf" => {
            let meta = macho::build_target_elf_file(
                Path::new(arg(&a, 1)?),
                Path::new(arg(&a, 2)?),
                arg(&a, 3)?,
                Path::new(arg(&a, 4)?),
            )?;
            println!("{}", serde_json::to_string_pretty(&meta).unwrap_or_default());
            Ok(())
        }
        "build-dylib-elf" => {
            let meta = macho::build_standalone_dylib_elf_file(
                Path::new(arg(&a, 1)?),
                arg(&a, 2)?,
                Path::new(arg(&a, 3)?),
            )?;
            println!("{}", serde_json::to_string_pretty(&meta).unwrap_or_default());
            Ok(())
        }
        "prepare-ipa" => fixtures::prepare_ipa(a.get(1).map(Path::new)),
        "pack-probe" => fixtures::pack_probe(Path::new(arg(&a, 1)?), Path::new(arg(&a, 2)?)),
        "pack-cache-overlay" => fixtures::pack_cache_overlay(Path::new(arg(&a, 1)?), Path::new(arg(&a, 2)?)),
        "pack-darwin-probe" => fixtures::darwin(Path::new(arg(&a, 1)?)),
        "make-bootstrap-fixture" => fixtures::bootstrap(
            Path::new(arg(&a, 1)?),
            option(&a, "--clang").ok_or("--clang required")?,
            option(&a, "--objcopy").ok_or("--objcopy required")?,
        ),
        "prepare-bootstrap" => macho::bootstrap(
            Path::new(arg(&a, 1)?),
            Path::new(arg(&a, 2)?),
            Path::new(arg(&a, 3)?),
        ),
        "cache-read" => {
            let parse = |s: &str| -> Result<u64> {
                if let Some(hex) = s.strip_prefix("0x") {
                    u64::from_str_radix(hex, 16).map_err(|e| e.to_string())
                } else {
                    s.parse()
                        .map_err(|e: std::num::ParseIntError| e.to_string())
                }
            };
            let c = cache::load(Path::new(arg(&a, 1)?))?;
            let address = parse(arg(&a, 2)?)?;
            let size = usize::try_from(parse(arg(&a, 3)?)?).map_err(|e| e.to_string())?;
            write(Path::new(arg(&a, 4)?), cache::vm(&c, address, size)?)
        }
        "cache-disassemble" => {
            let size = usize::try_from(cache_debug::number(option(&a, "--size").unwrap_or("256"))?)
                .map_err(|e| e.to_string())?;
            let out = option(&a, "--output")
                .map(PathBuf::from)
                .unwrap_or_else(|| root().join("artifacts/cache-disassembly"));
            let llvm = option(&a, "--llvm").unwrap_or(
                "/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/native/llvm/bin",
            );
            println!(
                "{}",
                cache_debug::disassemble(
                    Path::new(arg(&a, 1)?),
                    cache_debug::number(arg(&a, 2)?)?,
                    size,
                    &out,
                    Path::new(llvm)
                )?
            );
            Ok(())
        }
        "cache-address" => {
            let base = option(&a, "--runtime-base")
                .map(cache_debug::number)
                .transpose()?;
            println!(
                "{}",
                cache_debug::address(
                    Path::new(arg(&a, 1)?),
                    cache_debug::number(arg(&a, 2)?)?,
                    base
                )?
            );
            Ok(())
        }
        "cache-objc-class" => {
            println!(
                "{}",
                cache_debug::objc_class(Path::new(arg(&a, 1)?), cache_debug::number(arg(&a, 2)?)?)?
            );
            Ok(())
        }
        "cache-selector" => {
            println!(
                "{}",
                cache_debug::selector(Path::new(arg(&a, 1)?), cache_debug::number(arg(&a, 2)?)?)?
            );
            Ok(())
        }
        "cache-pointers" => {
            let count = option(&a, "--count")
                .unwrap_or("1")
                .parse::<usize>()
                .map_err(|_| "invalid pointer count")?;
            println!(
                "{}",
                cache_debug::pointers(
                    Path::new(arg(&a, 1)?),
                    cache_debug::number(arg(&a, 2)?)?,
                    count
                )?
            );
            Ok(())
        }
        "cache-symbol" => {
            let c = cache::load(Path::new(arg(&a, 1)?))?;
            let offset = match option(&a, "--kind").unwrap_or("code") {
                "code" => cache::code_export(&c, arg(&a, 2)?, arg(&a, 3)?)?,
                "objc" => cache::export(&c, arg(&a, 2)?, arg(&a, 3)?, false)?,
                "swift" => cache::export(&c, arg(&a, 2)?, arg(&a, 3)?, true)?,
                _ => return Err("symbol kind must be code, objc or swift".into()),
            };
            println!(
                "{}",
                serde_json::json!({"symbol":arg(&a, 3)?,"offset":offset,"address":format!("{:#x}", c.preferred_base + offset)})
            );
            Ok(())
        }
        "import-ipsw" => {
            let ipsw_path = Path::new(arg(&a, 1)?);
            let sysroot_dir = Path::new(arg(&a, 2)?);
            import_ipsw_to_sysroot(ipsw_path, sysroot_dir)
        }
        "slim-installer-templates" => ios_system_prep::slim_and_version_installer_templates(
            Path::new(arg(&a, 1)?),
            Path::new(arg(&a, 2)?),
            Path::new(arg(&a, 3)?),
        ),
        "optimize-installer-hap" => ios_system_prep::optimize_installer_hap(Path::new(arg(&a, 1)?)),
        "resolve-quartzcore-patches" => {
            let primary = Path::new(arg(&a, 1)?);
            let dmg = option(&a, "--cryptex-dmg").map(Path::new);
            let spec = ios_system_prep::resolve_quartzcore_windowserver_patches(primary, dmg)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&spec).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "prepare-ios-system" => {
            let ipsw_path = Path::new(arg(&a, 1)?);
            let out_dir = Path::new(arg(&a, 2)?);
            let cryptex_dmg = option(&a, "--cryptex-dmg").map(Path::new);
            let rootfs_dmg = option(&a, "--rootfs-dmg").map(Path::new);
            let cache_primary = option(&a, "--cache").map(Path::new);
            let default_ioscache_so = root().join("ioscache/libs/arm64-v8a/libhm_ioscache.so");
            let ioscache_so = option(&a, "--ioscache-so")
                .map(Path::new)
                .unwrap_or(default_ioscache_so.as_path());
            let default_tmpl_hsp = root().join(
                "ohos-installer/entry/src/main/resources/rawfile/templates/ioscache-shell-unsigned.hsp",
            );
            let template_hsp = option(&a, "--template-hsp")
                .map(Path::new)
                .unwrap_or(default_tmpl_hsp.as_path());
            let bundle = option(&a, "--bundle").unwrap_or("fun.oboard.harmonios");
            let vcode = option(&a, "--version-code")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1_000_165);
            let manifest = ios_system_prep::prepare_ios_simulator_system(
                &ios_system_prep::PrepareIosSystemOptions {
                    ipsw_path,
                    out_dir,
                    existing_cryptex_dmg: cryptex_dmg,
                    existing_rootfs_dmg: rootfs_dmg,
                    existing_cache_primary: cache_primary,
                    ioscache_so,
                    template_ioscache_hsp: template_hsp,
                    host_bundle_name: bundle,
                    version_code: vcode,
                },
            )?;
            println!(
                "Prepared {} system AOT targets (build {}, cache {})",
                manifest.targets.len(),
                manifest.build_version,
                manifest.cache_uuid
            );
            Ok(())
        }
        "cache-info" => {
            let c = harmonios_format::cache::read(Path::new(arg(&a, 1)?))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&c).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "--help" | "help" => {
            println!("harmonios commands: prepare-ipa, pack-macho, pack-probe, pack-darwin-probe, make-bootstrap-fixture, prepare-bootstrap, cache-info");
            Ok(())
        }
        c => Err(format!("unknown command: {c}")),
    }
}

pub(crate) fn pack_target(input: &Path, out: &Path) -> Result<()> {
    macho::pack(input, out, "target")
}

pub fn app_command(args: &[String]) -> Result<()> {
    apps::execute(args)
}

type ProgressHook = std::sync::Arc<dyn Fn(u32, &str) + Send + Sync>;

static PROGRESS_HOOK: std::sync::OnceLock<std::sync::RwLock<Option<ProgressHook>>> =
    std::sync::OnceLock::new();

static CANCEL_FLAG: std::sync::OnceLock<
    std::sync::RwLock<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>>,
> = std::sync::OnceLock::new();

pub const CANCELLED_ERR: &str = "已取消";

/// Register an optional in-process cancellation flag checked during long-running
/// IPSW / APFS / AOT operations.
pub fn set_cancel_flag(flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) {
    let lock = CANCEL_FLAG.get_or_init(|| std::sync::RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = flag;
    }
}

pub fn is_cancelled() -> bool {
    CANCEL_FLAG
        .get()
        .and_then(|lock| lock.read().ok())
        .and_then(|guard| {
            guard
                .as_ref()
                .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        })
        .unwrap_or(false)
}

pub(crate) fn check_cancelled() -> Result<()> {
    if is_cancelled() {
        Err(CANCELLED_ERR.to_string())
    } else {
        Ok(())
    }
}

/// Register an optional in-process progress callback for `import_ipsw_to_sysroot`
/// and `extract_sysroot_resources` (used by on-device installers that link the
/// converter directly instead of spawning a CLI subprocess).
pub fn set_progress_hook(hook: Option<ProgressHook>) {
    let lock = PROGRESS_HOOK.get_or_init(|| std::sync::RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = hook;
    }
}

pub(crate) fn emit_progress(pct: u32, message: &str) {
    use std::io::Write;
    println!("PROGRESS {pct} {message}");
    let _ = std::io::stdout().flush();
    if let Some(lock) = PROGRESS_HOOK.get() {
        if let Ok(guard) = lock.read() {
            if let Some(cb) = guard.as_ref() {
                cb(pct, message);
            }
        }
    }
}

/// Feature switches + build-specific instruction patches for iOS 27.0 (24A437).
const CACHE_DEMAND_OVERRIDES: &str = include_str!("../../../cache-demand-overrides.json");
const CACHE_DEMAND_OVERRIDES_UUID: &str = "55c72a0a0bfa3cd1b18ca83ff3411ac3";

/// Build `libhm_ioscache.so`, `cache-data.pack`, and `cache-info.json` from an already-extracted
/// `dyld_shared_cache_arm64e` primary file when not already staged on disk.
pub(crate) fn build_ioscache_and_data_pack_from_primary(
    primary: &Path,
    sysroot_dir: &Path,
) -> Result<()> {
    build_ioscache_and_data_pack_from_primary_inner(primary, sysroot_dir, false)
}

/// Marker written after `libhm_ioscache.so` is built with the full simulator
/// closure including `ContainerManager*`, `Dyld`, `HIDPreferences`, watchOS
/// `Carousel`/`NanoTimeKit`/`ClockKit`/`PepperUICore`/`WatchKit` + face bundles,
/// `fast_svc` 16 KiB trampoline overrides, and universal `mrs xN, TPIDR_EL0` ->
/// `mov xN, #0` rewriting.
pub const IOSCACHE_STAMP_NAME: &str = ".ioscache_overrides_v8_watchos_full_16k";

/// Previous v7 stamp (watchOS Carousel/ContainerManagerCommon subset). Still
/// accepted for iOS caches so phone installs don't need a forced rebuild.
const LEGACY_V7_IOSCACHE_STAMP_NAME: &str = ".ioscache_overrides_v7_watchos_cmr_16k";

/// Previous v6 stamp (universal `TPIDR_EL0` rewrite, before watchOS `Carousel` /
/// `ContainerManagerCommon` stub closure was added). Still accepted for iOS
/// caches so existing phone installs don't need a forced rebuild.
const LEGACY_V6_IOSCACHE_STAMP_NAME: &str = ".ioscache_overrides_v6_tpidr_16k";

/// Previous v5 stamp (only had hardcoded `libdispatch` `TPIDR_EL0` offsets for
/// `CACHE_DEMAND_OVERRIDES_UUID`).
const LEGACY_V5_IOSCACHE_STAMP_NAME: &str = ".ioscache_overrides_v5_sim56_16k";

/// Minimum size (bytes) of a v4 `libhm_ioscache.so` that already contains the
/// expanded 56-framework simulator closure (~2.80 GB vs legacy ~2.55 GB).
const MIN_COMPLETE_V4_IOSCACHE_BYTES: u64 = 2_750_000_000;

fn cache_info_primary_uuid(sysroot_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(sysroot_dir.join("cache-info.json")).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    val.get("files")?
        .as_array()?
        .first()?
        .get("uuid")?
        .as_str()
        .map(|s| s.to_ascii_lowercase())
}

fn cache_info_matches_reference_uuid(sysroot_dir: &Path) -> bool {
    cache_info_primary_uuid(sysroot_dir)
        .is_some_and(|u| u.eq_ignore_ascii_case(CACHE_DEMAND_OVERRIDES_UUID))
}

fn cache_info_is_watchos(sysroot_dir: &Path) -> bool {
    std::fs::read_to_string(sysroot_dir.join("cache-info.json"))
        .map(|s| s.contains("/Carousel.framework/Carousel"))
        .unwrap_or(false)
}

/// Returns `true` if `sysroot_dir` holds an up-to-date `libhm_ioscache.so`:
/// - v7 stamp: always current (includes watchOS `Carousel`/`ContainerManagerCommon` stubs),
/// - legacy v6 stamp: current for iOS caches; watchOS caches must rebuild to v7,
/// - legacy v5 / complete v4: current only if `cache-info.json` matches the
///   reference UUID whose `libdispatch` `TPIDR_EL0` sites were already patched
///   via `cache-demand-overrides.json`.
pub fn is_ioscache_so_current(sysroot_dir: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(sysroot_dir.join("libhm_ioscache.so")) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if sysroot_dir.join(IOSCACHE_STAMP_NAME).is_file() {
        return true;
    }
    if (sysroot_dir.join(LEGACY_V7_IOSCACHE_STAMP_NAME).is_file()
        || sysroot_dir.join(LEGACY_V6_IOSCACHE_STAMP_NAME).is_file())
        && !cache_info_is_watchos(sysroot_dir)
    {
        return true;
    }
    let has_legacy_sim56 = sysroot_dir.join(LEGACY_V5_IOSCACHE_STAMP_NAME).is_file()
        || (sysroot_dir.join(".ioscache_overrides_v4_fast_svc_16k").is_file()
            && meta.len() >= MIN_COMPLETE_V4_IOSCACHE_BYTES);
    has_legacy_sim56 && cache_info_matches_reference_uuid(sysroot_dir)
}

fn build_ioscache_and_data_pack_from_primary_inner(
    primary: &Path,
    sysroot_dir: &Path,
    force: bool,
) -> Result<()> {
    let info = harmonios_format::cache::read(primary)?;
    let primary_uuid = info.files.first().map(|f| f.uuid.to_ascii_lowercase());
    let cached_uuid = cache_info_primary_uuid(sysroot_dir);
    let uuid_matches = match (primary_uuid.as_deref(), cached_uuid.as_deref()) {
        (Some(p), Some(c)) => p == c,
        _ => false,
    };
    let cache_ready = !force
        && uuid_matches
        && is_ioscache_so_current(sysroot_dir)
        && sysroot_dir.join("cache-data.pack").is_file()
        && sysroot_dir.join("cache-info.json").is_file();
    if cache_ready {
        return Ok(());
    }
    emit_progress(50, "Building libhm_ioscache.so (AOT)...");
    let mut overrides: Value =
        serde_json::from_str(CACHE_DEMAND_OVERRIDES).unwrap_or_else(|_| serde_json::json!({}));
    overrides["primaryUUID"] = serde_json::json!(CACHE_DEMAND_OVERRIDES_UUID);
    let enable_shared_text = !std::env::var("HM_SHARED_TEXT_CACHE")
        .ok()
        .as_deref()
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    if enable_shared_text {
        overrides["sharedText"] = serde_json::json!(true);
    }
    let _manifest = cache_pack::build_standard_ioscache(primary, sysroot_dir, Some(&overrides))?;

    emit_progress(70, "Packing cache-data.pack...");
    let data_pack_path = sysroot_dir.join("cache-data.pack");
    let _pack_rep = data_pack::pack(primary, &data_pack_path)?;

    emit_progress(76, "Writing cache-info.json...");
    write_json(&sysroot_dir.join("cache-info.json"), &info)?;
    let _ = std::fs::write(sysroot_dir.join(".ioscache_overrides_v4_fast_svc_16k"), b"4");
    let _ = std::fs::write(sysroot_dir.join(LEGACY_V5_IOSCACHE_STAMP_NAME), b"5");
    let _ = std::fs::write(sysroot_dir.join(LEGACY_V6_IOSCACHE_STAMP_NAME), b"6");
    let _ = std::fs::write(sysroot_dir.join(LEGACY_V7_IOSCACHE_STAMP_NAME), b"7");
    let _ = std::fs::write(sysroot_dir.join(IOSCACHE_STAMP_NAME), b"8");
    Ok(())
}

/// Stream-rebuild ONLY `libhm_ioscache.so`, `cache-data.pack`, `cache-info.json`,
/// and `libhm_iosboot.so` directly from an `.ipsw` using on-demand AEA mounting
/// (zero 6 GB temporary DMG on flash, skips full RootFS extraction).
pub fn rebuild_ioscache_from_ipsw(ipsw_path: &Path, sysroot_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    let work_dir = sysroot_dir.join(".ipsw_ioscache_work");
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let fcs_cache = sysroot_dir.join(".fcs_keys");

    let run = (|| -> Result<()> {
        check_cancelled()?;
        emit_progress(3, "正在校验并读取 IPSW 固件清单...");
        let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
        let sys_member = summary
            .system_os_member
            .clone()
            .or_else(|| summary.rootfs_member.clone())
            .ok_or("IPSW BuildManifest.plist missing Cryptex1,SystemOS and OS entries")?;

        emit_progress(8, "正在直连挂载 SystemOS（零 6 GB 临时镜像）...");
        let (mut sys_reader, sys_tmp_dmg) = ipsw_fs::ApfsReader::open_ipsw_member(
            ipsw_path,
            &sys_member,
            &fcs_cache,
            &work_dir,
            |w, total| {
                if let Some(scaled) = w.saturating_mul(18).checked_div(total) {
                    emit_progress(
                        8 + scaled.min(18) as u32,
                        &format!(
                            "解密 SystemOS ({:.1}/{:.1} GB)...",
                            w as f64 / 1e9,
                            total as f64 / 1e9
                        ),
                    );
                }
            },
        )?;

        let cache_dir = work_dir.join("extracted_cache");
        emit_progress(18, "正在提取 dyld 共享缓存...");
        let extracted_cache = ipsw_fs::extract_cache_from_apfs_reader(&mut sys_reader, &cache_dir)?;
        let primary = extracted_cache
            .get("dyld_shared_cache_arm64e")
            .cloned()
            .or_else(|| extracted_cache.values().next().cloned())
            .ok_or("dyld_shared_cache_arm64e not found in SystemOS DMG")?;

        let mut missing_boot_inputs: Vec<&str> = Vec::new();
        for rel in ["usr/lib/dyld", "usr/lib/libobjc-trampolines.dylib"] {
            let dst = sysroot_dir.join(rel);
            let src = cache_dir.join(rel);
            if src.is_file() {
                if let Some(parent) = dst.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::copy(&src, &dst).is_ok() {
                    continue;
                }
            }
            missing_boot_inputs.push(rel);
        }
        drop(sys_reader);
        if let Some(tmp) = sys_tmp_dmg {
            let _ = std::fs::remove_file(tmp);
        }

        check_cancelled()?;
        // Force-rebuild libhm_ioscache.so + cache-data.pack + cache-info.json
        build_ioscache_and_data_pack_from_primary_inner(&primary, sysroot_dir, true)?;
        cache::clear_memo();
        ipsw_fs::drop_path_page_cache(&sysroot_dir.join("libhm_ioscache.so"));
        ipsw_fs::drop_path_page_cache(&sysroot_dir.join("cache-data.pack"));
        let _ = std::fs::remove_dir_all(&cache_dir);

        // Always refresh whichever of dyld / libobjc-trampolines.dylib SystemOS did not
        // provide directly, so switching iOS versions (e.g. 27.0 -> 27.3) never keeps a
        // stale file inside libhm_iosboot.so.
        if !missing_boot_inputs.is_empty() {
            if let Some(rootfs_member) = summary.rootfs_member.as_deref() {
                if rootfs_member != sys_member {
                    emit_progress(84, "正在按需提取 dyld 与 libobjc-trampolines.dylib...");
                    if let Ok((mut rf_reader, rf_tmp)) = ipsw_fs::ApfsReader::open_ipsw_member(
                        ipsw_path,
                        rootfs_member,
                        &fcs_cache,
                        &work_dir,
                        |_, _| {},
                    ) {
                        for rel in &missing_boot_inputs {
                            let dst = sysroot_dir.join(rel);
                            let cryptex_rel = format!("System/Cryptexes/OS/{rel}");
                            'vol_loop: for vol_idx in 0..rf_reader.volumes().len() {
                                for cand in [*rel, cryptex_rel.as_str()] {
                                    if rf_reader.extract_file_to_path(vol_idx, cand, &dst).unwrap_or(false)
                                        && std::fs::metadata(&dst).map(|m| m.len() > 0).unwrap_or(false)
                                    {
                                        break 'vol_loop;
                                    }
                                }
                            }
                        }
                        drop(rf_reader);
                        if let Some(tmp) = rf_tmp {
                            let _ = std::fs::remove_file(tmp);
                        }
                    }
                }
            }
        }

        let dyld_bin = sysroot_dir.join("usr/lib/dyld");
        let objc_bin = sysroot_dir.join("usr/lib/libobjc-trampolines.dylib");
        if dyld_bin.is_file() && objc_bin.is_file() {
            emit_progress(92, "正在重建系统引导库 libhm_iosboot.so...");
            let boot_so = sysroot_dir.join("libhm_iosboot.so");
            macho::build_iosboot_so(&dyld_bin, &objc_bin, &boot_so, true, 8)?;
            let _ = std::fs::write(sysroot_dir.join(".iosboot_v2"), b"1");
        }
        emit_progress(100, "iOS 共享缓存重建完成");
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&work_dir);
    run
}

/// end-to-end IPSW import for on-device Android (and desktop) setup:
/// extracts SystemOS + RootFS, decrypts `.dmg.aea` via Apple public FCS keys,
/// extracts `dyld_shared_cache_arm64e*`, builds `libhm_ioscache.so`, packs
/// `cache-data.pack` + `cache-info.json`, and extracts Fonts + Metal shaders.
pub fn import_ipsw_to_sysroot(ipsw_path: &Path, sysroot_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    let work_dir = sysroot_dir.join(".ipsw_work");
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let fcs_cache = sysroot_dir.join(".fcs_keys");

    emit_progress(3, "Inspecting IPSW firmware...");
    let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
    let ver_label = if !summary.product_version.is_empty() {
        format!("iOS {} ({})", summary.product_version, summary.build_version)
    } else {
        "iOS Firmware".to_string()
    };
    let sys_member = summary
        .system_os_member
        .clone()
        .or_else(|| summary.rootfs_member.clone())
        .ok_or("IPSW BuildManifest.plist missing Cryptex1,SystemOS and OS entries")?;

    let cache_ready = is_ioscache_so_current(sysroot_dir)
        && sysroot_dir.join("cache-data.pack").is_file()
        && sysroot_dir.join("cache-info.json").is_file();

    if !cache_ready {
        emit_progress(8, &format!("Extracting & decrypting SystemOS from {ver_label}..."));
        let sys_leaf = Path::new(&sys_member)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("SystemOS.dmg");
        let sys_dmg = work_dir.join(sys_leaf.trim_end_matches(".aea"));
        aea_decrypt::decrypt_aea_from_ipsw_member(
            ipsw_path,
            &sys_member,
            &sys_dmg,
            &fcs_cache,
            |written, total| {
                if let Some(scaled) = written.saturating_mul(25).checked_div(total) {
                    let pct = 10 + scaled.min(25) as u32;
                    emit_progress(
                        pct,
                        &format!(
                            "Decrypting SystemOS ({:.1} / {:.1} GB)...",
                            written as f64 / 1e9,
                            total as f64 / 1e9
                        ),
                    );
                }
            },
        )?;

        // 2. Extract dyld_shared_cache_arm64e* + SystemOS resources from APFS
        emit_progress(38, "Extracting dyld_shared_cache from APFS...");
        let cache_dir = work_dir.join("cache");
        let extracted_cache = ipsw_fs::extract_cache_from_dmg_no_hdiutil(&sys_dmg, &cache_dir)?;
        let primary = extracted_cache
            .get("dyld_shared_cache_arm64e")
            .cloned()
            .or_else(|| extracted_cache.values().next().cloned())
            .ok_or("dyld_shared_cache_arm64e not found in SystemOS DMG")?;

        // Also pull any build-locked SystemOS resources before deleting sys_dmg
        let _ = ipsw_fs::extract_sysroot_resources(
            &summary.build_version,
            Some(&sys_dmg),
            None,
            None,
            false,
            sysroot_dir,
        );
        let _ = std::fs::remove_file(&sys_dmg);

        let mut refreshed_boot_inputs = false;
        for rel in ["usr/lib/dyld", "usr/lib/libobjc-trampolines.dylib"] {
            let dst = sysroot_dir.join(rel);
            let src = cache_dir.join(rel);
            if src.is_file() {
                if let Some(parent) = dst.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::copy(&src, &dst);
                refreshed_boot_inputs = true;
            }
        }

        // 3. Build libhm_ioscache.so (pure Rust, no clang) + cache-data.pack + cache-info.json
        build_ioscache_and_data_pack_from_primary(&primary, sysroot_dir)?;
        let boot_so = sysroot_dir.join("libhm_iosboot.so");
        if refreshed_boot_inputs || !boot_so.is_file() {
            let dyld_bin = sysroot_dir.join("usr/lib/dyld");
            let objc_bin = sysroot_dir.join("usr/lib/libobjc-trampolines.dylib");
            if dyld_bin.is_file() && objc_bin.is_file() {
                macho::build_iosboot_so(&dyld_bin, &objc_bin, &boot_so, true, 8)?;
                let _ = std::fs::write(sysroot_dir.join(".iosboot_v2"), b"1");
            }
        }

        // Reclaim ~4 GB raw dyld_shared_cache immediately
        let _ = std::fs::remove_dir_all(&cache_dir);
    } else {
        emit_progress(78, "Reusing existing ioscache & cache-data.pack...");
    }

    // 5. Extract RootFS for Fonts, CoreEmoji, QuartzCore default.metallib
    if let Some(rootfs_member) = summary.rootfs_member.as_deref() {
        if rootfs_member != sys_member {
            emit_progress(80, "Extracting & decrypting RootFS for Fonts & Metal shaders...");
            let rf_leaf = Path::new(rootfs_member)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("RootFS.dmg");
            let rf_dmg = work_dir.join(rf_leaf.trim_end_matches(".aea"));
            aea_decrypt::decrypt_aea_from_ipsw_member(
                ipsw_path,
                rootfs_member,
                &rf_dmg,
                &fcs_cache,
                |written, total| {
                    if let Some(scaled) = written.saturating_mul(13).checked_div(total) {
                        let pct = 81 + scaled.min(13) as u32;
                        emit_progress(
                            pct,
                            &format!(
                                "Decrypting RootFS ({:.1} / {:.1} GB)...",
                                written as f64 / 1e9,
                                total as f64 / 1e9
                            ),
                        );
                    }
                },
            )?;
            emit_progress(94, "Extracting Fonts, CoreEmoji & QuartzCore shaders...");
            let _ = ipsw_fs::extract_sysroot_resources(
                &summary.build_version,
                Some(&rf_dmg),
                None,
                None,
                false,
                sysroot_dir,
            );
            emit_progress(95, "Extracting iOS System Apps from RootFS...");
            let _ = ipsw_fs::extract_system_apps_from_dmg(&rf_dmg, &sysroot_dir.join("system_apps"));
            let _ = std::fs::remove_file(&rf_dmg);
        }
    }

    // Build `libhm_iosboot.so` now if Pass 1 didn't have `/usr/lib/dyld` or
    // `/usr/lib/libobjc-trampolines.dylib` yet (they live in RootFS on iOS 17–27).
    let boot_so = sysroot_dir.join("libhm_iosboot.so");
    if !boot_so.is_file() {
        let dyld_bin = sysroot_dir.join("usr/lib/dyld");
        let objc_bin = sysroot_dir.join("usr/lib/libobjc-trampolines.dylib");
        if dyld_bin.is_file() && objc_bin.is_file() {
            macho::build_iosboot_so(&dyld_bin, &objc_bin, &boot_so, true, 8)?;
            let _ = std::fs::write(sysroot_dir.join(".iosboot_v2"), b"1");
        }
    }

    let _ = std::fs::remove_dir_all(&work_dir);
    emit_progress(100, &format!("Ready ({ver_label})"));
    Ok(())
}

/// Extract only iOS System Apps from an IPSW into `sysroot_dir/system_apps`
/// without rebuilding `libhm_ioscache.so` or `cache-data.pack`.
pub fn extract_system_apps_from_ipsw(ipsw_path: &Path, sysroot_dir: &Path) -> Result<usize> {
    std::fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    let work_dir = sysroot_dir.join(".ipsw_sysapps_work");
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let fcs_cache = sysroot_dir.join(".fcs_keys");

    emit_progress(5, "正在读取 IPSW 清单...");
    let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
    let rootfs_member = summary
        .rootfs_member
        .clone()
        .ok_or("IPSW BuildManifest.plist missing RootFS OS entry")?;
    let rf_leaf = Path::new(&rootfs_member)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("RootFS.dmg");
    let rf_raw = work_dir.join(rf_leaf);
    emit_progress(15, "正在从 IPSW 解包 RootFS 镜像...");
    ipsw_fs::extract_ipsw_member(ipsw_path, &rootfs_member, &rf_raw)?;
    let rf_dmg = if rf_leaf.ends_with(".aea") {
        let dec = work_dir.join(rf_leaf.trim_end_matches(".aea"));
        emit_progress(35, "正在解密 RootFS (AEA)...");
        aea_decrypt::decrypt_aea_file(&rf_raw, &dec, &fcs_cache, |written, total| {
            if let Some(scaled) = written.saturating_mul(55).checked_div(total) {
                let pct = 35 + scaled.min(55) as u32;
                emit_progress(
                    pct,
                    &format!(
                        "正在解密 RootFS ({:.1} / {:.1} GB)...",
                        written as f64 / 1e9,
                        total as f64 / 1e9
                    ),
                );
            }
        })?;
        let _ = std::fs::remove_file(&rf_raw);
        dec
    } else {
        rf_raw
    };
    let count = ipsw_fs::extract_system_apps_from_dmg(&rf_dmg, &sysroot_dir.join("system_apps"))?;
    let _ = std::fs::remove_file(&rf_dmg);
    let _ = std::fs::remove_dir_all(&work_dir);
    emit_progress(100, &format!("已提取 {count} 个系统应用"));
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_ioscache_so_current_requires_v6_for_non_reference_uuid() {
        let dir = std::env::temp_dir().join(format!(
            "harmonios_ioscache_stamp_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("libhm_ioscache.so"), b"fake").unwrap();
        std::fs::write(dir.join(LEGACY_V5_IOSCACHE_STAMP_NAME), b"5").unwrap();

        // Non-reference IPSW UUID with only v5 stamp must trigger rebuild.
        std::fs::write(
            dir.join("cache-info.json"),
            r#"{"files":[{"uuid":"deadbeef000011112222333344445555"}]}"#,
        )
        .unwrap();
        assert!(!is_ioscache_so_current(&dir));

        // Reference IPSW UUID with v5 stamp remains current without forced rebuild.
        std::fs::write(
            dir.join("cache-info.json"),
            format!(r#"{{"files":[{{"uuid":"{CACHE_DEMAND_OVERRIDES_UUID}"}}]}}"#),
        )
        .unwrap();
        assert!(is_ioscache_so_current(&dir));

        // Non-reference iOS IPSW UUID with v6 stamp is current, but watchOS with only v6 must rebuild.
        std::fs::write(
            dir.join("cache-info.json"),
            r#"{"files":[{"uuid":"deadbeef000011112222333344445555"}],"images":[{"path":"/System/Library/PrivateFrameworks/SpringBoard.framework/SpringBoard"}]}"#,
        )
        .unwrap();
        std::fs::write(dir.join(LEGACY_V6_IOSCACHE_STAMP_NAME), b"6").unwrap();
        assert!(is_ioscache_so_current(&dir));

        std::fs::write(
            dir.join("cache-info.json"),
            r#"{"files":[{"uuid":"deadbeef000011112222333344445555"}],"images":[{"path":"/System/Library/PrivateFrameworks/Carousel.framework/Carousel"}]}"#,
        )
        .unwrap();
        assert!(!is_ioscache_so_current(&dir));

        std::fs::write(dir.join(IOSCACHE_STAMP_NAME), b"7").unwrap();
        assert!(is_ioscache_so_current(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
