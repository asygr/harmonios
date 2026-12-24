pub mod app;
pub mod cache;
pub mod device;
pub mod macho;
pub mod probe;
pub mod sysroot;

use clap::{Parser, Subcommand};

#[derive(Parser, Debug, Clone, PartialEq, Eq)]
#[command(
    name = "harmonios",
    version,
    about = "Harmonios unified Rust toolchain",
    long_about = "Harmonios unified Rust toolchain for iOS app conversion, installation, \
                  debugging, interactive guest shell, dyld_shared_cache AOT packing, and \
                  HarmonyOS device workflows.",
    arg_required_else_help = true,
    subcommand_required = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum Command {
    // ── Core user commands ────────────────────────────────────────────────
    /// Install an .ipa, .tipa, .deb, or .app onto a connected HarmonyOS device
    Install(app::InstallArgs),
    /// Launch a registered independent guest HAP on the device
    Run(app::RunArgs),
    /// Open an interactive iOS Darwin TTY shell or execute a single guest command
    Shell(app::ShellArgs),
    /// Run, collect, or inspect diagnostics for a guest app (defaults to run + report + screenshot)
    Debug(app::DebugArgs),
    /// List registered independent guest apps in the local CLI registry
    Apps,
    /// List applications installed in the Harmonios sandbox on a device
    List(app::ListArgs),
    /// Remove an application from the Harmonios sandbox on a device
    Remove(app::RemoveArgs),
    /// Run performance profiling workflows (configure, record, report)
    Performance(app::PerformanceArgs),
    /// Stage or update runtime / ioscache components on a device
    Setup(app::SetupArgs),
    /// Interact with the on-device Harmonios installer (status, update-runtime, factory-reset, deploy, import-ipsw)
    Installer(app::InstallerArgs),
    /// Reset mutable iOS user data and app containers while preserving sysroot
    FactoryReset(app::FactoryResetArgs),
    /// Inspect an .ipa, .tipa, or .deb archive and print analyzed metadata as JSON
    Inspect(app::InspectArgs),
    /// Unpack an .ipa, .tipa, or .deb archive and generate AOT packaging artifacts
    Convert(app::ConvertArgs),

    // ── Grouped advanced commands ─────────────────────────────────────────
    /// Inspect, disassemble, pack, and verify dyld_shared_cache artifacts
    Cache(cache::CacheArgs),
    /// Inspect, audit, and pack Mach-O / bootstrap / IPA binaries
    Macho(macho::MachoArgs),
    /// Build, sign, run, collect, and analyze HarmonyOS device test runs
    Device(device::DeviceArgs),
    /// Extract, stage, download, and prepare iOS sysroot and firmware resources
    Sysroot(sysroot::SysrootArgs),
    /// Live guest probe utilities (disas, sym, crash, batch) and probe fixture tools
    Probe(probe::ProbeArgs),

    // ── Legacy flat top-level commands (100% backward-compatible, hidden) ─
    #[command(name = "cache-info", hide = true)]
    LegacyCacheInfo(cache::CacheInfoArgs),
    #[command(name = "cache-read", hide = true)]
    LegacyCacheRead(cache::CacheReadArgs),
    #[command(name = "cache-symbol", hide = true)]
    LegacyCacheSymbol(cache::CacheSymbolArgs),
    #[command(name = "cache-pointers", hide = true)]
    LegacyCachePointers(cache::CachePointersArgs),
    #[command(name = "cache-disassemble", hide = true)]
    LegacyCacheDisassemble(cache::CacheDisassembleArgs),
    #[command(name = "cache-address", hide = true)]
    LegacyCacheAddress(cache::CacheAddressArgs),
    #[command(name = "cache-objc-class", hide = true)]
    LegacyCacheObjcClass(cache::CacheObjcClassArgs),
    #[command(name = "cache-selector", hide = true)]
    LegacyCacheSelector(cache::CacheSelectorArgs),
    #[command(name = "pack-cache", hide = true)]
    LegacyPackCache(cache::PackCacheArgs),
    #[command(name = "pack-cache-data", hide = true)]
    LegacyPackCacheData(cache::PackCacheDataArgs),
    #[command(name = "pack-cache-overlay", hide = true)]
    LegacyPackCacheOverlay(cache::PackCacheOverlayArgs),
    #[command(name = "build-standard-ioscache", hide = true)]
    LegacyBuildStandardIoscache(cache::BuildStandardIoscacheArgs),
    #[command(name = "verify-relinked-cache", hide = true)]
    LegacyVerifyRelinkedCache(cache::VerifyRelinkedCacheArgs),
    #[command(name = "pack-objc-trampolines", hide = true)]
    LegacyPackObjcTrampolines(cache::PackObjcTrampolinesArgs),
    #[command(name = "dump-backboard-headers", hide = true)]
    LegacyDumpBackboardHeaders(cache::DumpBackboardHeadersArgs),
    #[command(name = "audit-libsystem-shim", hide = true)]
    LegacyAuditLibsystemShim(cache::AuditLibsystemShimArgs),
    #[command(name = "derive-demand", hide = true)]
    LegacyDeriveDemand(cache::DeriveDemandArgs),
    #[command(name = "resolve-quartzcore-patches", hide = true)]
    LegacyResolveQuartzcorePatches(cache::ResolveQuartzcorePatchesArgs),

    #[command(name = "pack-macho", hide = true)]
    LegacyPackMacho(macho::PackMachoArgs),
    #[command(name = "audit-arm64e-target", hide = true)]
    LegacyAuditArm64eTarget(macho::AuditArm64eArgs),
    #[command(name = "prepare-arm64e-experiment", hide = true)]
    LegacyPrepareArm64eExperiment(macho::PrepareArm64eArgs),
    #[command(name = "prepare-bootstrap", hide = true)]
    LegacyPrepareBootstrap(macho::PrepareBootstrapArgs),
    #[command(name = "prepare-ipa", hide = true)]
    LegacyPrepareIpa(macho::PrepareIpaArgs),
    #[command(name = "build-target-elf", hide = true)]
    LegacyBuildTargetElf(macho::BuildTargetElfArgs),
    #[command(name = "build-dylib-elf", hide = true)]
    LegacyBuildDylibElf(macho::BuildDylibElfArgs),

    #[command(name = "build", hide = true)]
    LegacyBuild(device::DeviceRunArgs),
    #[command(name = "sign", hide = true)]
    LegacySign(device::DeviceRunArgs),
    #[command(name = "run-device", hide = true)]
    LegacyRunDevice(device::DeviceRunArgs),
    #[command(name = "collect-device", hide = true)]
    LegacyCollectDevice(device::DeviceRunArgs),
    #[command(name = "repeat-run-acceptance", hide = true)]
    LegacyRepeatRunAcceptance(device::RepeatAcceptanceArgs),
    #[command(name = "analyze-device-fault", hide = true)]
    LegacyAnalyzeDeviceFault(device::ReportPathArgs),
    #[command(name = "analyze-workqueue-report", hide = true)]
    LegacyAnalyzeWorkqueueReport(device::ReportPathArgs),

    #[command(name = "stage-sysroot", hide = true)]
    LegacyStageSysroot(sysroot::StageSysrootArgs),
    #[command(name = "stage-system-resources", hide = true)]
    LegacyStageSystemResources(sysroot::StageSystemResourcesArgs),
    #[command(name = "extract-sysroot", hide = true)]
    LegacyExtractSysroot(sysroot::ExtractSysrootArgs),
    #[command(name = "extract-bootstrap", hide = true)]
    LegacyExtractBootstrap(sysroot::ExtractBootstrapArgs),
    #[command(name = "fetch-zip-member", alias = "fetch-zip-member-aria2", hide = true)]
    LegacyFetchZipMember(sysroot::FetchZipMemberArgs),
    #[command(name = "inspect-zip-member", hide = true)]
    LegacyInspectZipMember(sysroot::InspectZipMemberArgs),
    #[command(name = "import-ipsw", hide = true)]
    LegacyImportIpsw(sysroot::ImportIpswArgs),
    #[command(name = "prepare-ios-system", hide = true)]
    LegacyPrepareIosSystem(sysroot::PrepareIosSystemArgs),
    #[command(name = "slim-installer-templates", hide = true)]
    LegacySlimInstallerTemplates(sysroot::SlimInstallerTemplatesArgs),
    #[command(name = "optimize-installer-hap", hide = true)]
    LegacyOptimizeInstallerHap(sysroot::OptimizeInstallerHapArgs),

    #[command(name = "pack-probe", hide = true)]
    LegacyPackProbe(probe::PackProbeArgs),
    #[command(name = "pack-darwin-probe", hide = true)]
    LegacyPackDarwinProbe(probe::PackDarwinProbeArgs),
    #[command(name = "make-bootstrap-fixture", hide = true)]
    LegacyMakeBootstrapFixture(probe::MakeBootstrapFixtureArgs),
    #[command(name = "render-probe", hide = true)]
    LegacyRenderProbe,
}

pub fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        // Core commands
        Command::Install(args) => app::run_install(args),
        Command::Run(args) => app::run_app(args),
        Command::Shell(args) => app::run_shell(args),
        Command::Debug(args) => app::run_debug(args),
        Command::Apps => app::run_apps(),
        Command::List(args) => app::run_list(args),
        Command::Remove(args) => app::run_remove(args),
        Command::Performance(args) => app::run_performance(args),
        Command::Setup(args) => app::run_setup(args),
        Command::Installer(args) => app::run_installer(args),
        Command::FactoryReset(args) => app::run_factory_reset(args),
        Command::Inspect(args) => app::run_inspect(args),
        Command::Convert(args) => app::run_convert(args),

        // Grouped commands
        Command::Cache(args) => cache::run(args.command),
        Command::Macho(args) => macho::run(args.command),
        Command::Device(args) => device::run(args.command),
        Command::Sysroot(args) => sysroot::run(args.command),
        Command::Probe(args) => probe::run(args),

        // Legacy flat cache commands
        Command::LegacyCacheInfo(a) => cache::run(cache::CacheCommand::Info(a)),
        Command::LegacyCacheRead(a) => cache::run(cache::CacheCommand::Read(a)),
        Command::LegacyCacheSymbol(a) => cache::run(cache::CacheCommand::Symbol(a)),
        Command::LegacyCachePointers(a) => cache::run(cache::CacheCommand::Pointers(a)),
        Command::LegacyCacheDisassemble(a) => cache::run(cache::CacheCommand::Disassemble(a)),
        Command::LegacyCacheAddress(a) => cache::run(cache::CacheCommand::Address(a)),
        Command::LegacyCacheObjcClass(a) => cache::run(cache::CacheCommand::ObjcClass(a)),
        Command::LegacyCacheSelector(a) => cache::run(cache::CacheCommand::Selector(a)),
        Command::LegacyPackCache(a) => cache::run(cache::CacheCommand::Pack(a)),
        Command::LegacyPackCacheData(a) => cache::run(cache::CacheCommand::PackData(a)),
        Command::LegacyPackCacheOverlay(a) => cache::run(cache::CacheCommand::PackOverlay(a)),
        Command::LegacyBuildStandardIoscache(a) => {
            cache::run(cache::CacheCommand::BuildStandard(a))
        }
        Command::LegacyVerifyRelinkedCache(a) => {
            cache::run(cache::CacheCommand::VerifyRelinked(a))
        }
        Command::LegacyPackObjcTrampolines(a) => {
            cache::run(cache::CacheCommand::PackTrampolines(a))
        }
        Command::LegacyDumpBackboardHeaders(a) => {
            cache::run(cache::CacheCommand::DumpBackboardHeaders(a))
        }
        Command::LegacyAuditLibsystemShim(a) => {
            cache::run(cache::CacheCommand::AuditLibsystemShim(a))
        }
        Command::LegacyDeriveDemand(a) => cache::run(cache::CacheCommand::DeriveDemand(a)),
        Command::LegacyResolveQuartzcorePatches(a) => {
            cache::run(cache::CacheCommand::ResolveQuartzcorePatches(a))
        }

        // Legacy flat macho commands
        Command::LegacyPackMacho(a) => macho::run(macho::MachoCommand::Pack(a)),
        Command::LegacyAuditArm64eTarget(a) => macho::run(macho::MachoCommand::AuditArm64e(a)),
        Command::LegacyPrepareArm64eExperiment(a) => {
            macho::run(macho::MachoCommand::PrepareArm64e(a))
        }
        Command::LegacyPrepareBootstrap(a) => {
            macho::run(macho::MachoCommand::PrepareBootstrap(a))
        }
        Command::LegacyPrepareIpa(a) => macho::run(macho::MachoCommand::PrepareIpa(a)),
        Command::LegacyBuildTargetElf(a) => macho::run(macho::MachoCommand::BuildTargetElf(a)),
        Command::LegacyBuildDylibElf(a) => macho::run(macho::MachoCommand::BuildDylibElf(a)),

        // Legacy flat device commands
        Command::LegacyBuild(a) => device::run(device::DeviceCommand::Build(a)),
        Command::LegacySign(a) => device::run(device::DeviceCommand::Sign(a)),
        Command::LegacyRunDevice(a) => device::run(device::DeviceCommand::Run(a)),
        Command::LegacyCollectDevice(a) => device::run(device::DeviceCommand::Collect(a)),
        Command::LegacyRepeatRunAcceptance(a) => {
            device::run(device::DeviceCommand::RepeatAcceptance(a))
        }
        Command::LegacyAnalyzeDeviceFault(a) => {
            device::run(device::DeviceCommand::AnalyzeFault(a))
        }
        Command::LegacyAnalyzeWorkqueueReport(a) => {
            device::run(device::DeviceCommand::AnalyzeWorkqueue(a))
        }

        // Legacy flat sysroot commands
        Command::LegacyStageSysroot(a) => sysroot::run(sysroot::SysrootCommand::Stage(a)),
        Command::LegacyStageSystemResources(a) => {
            sysroot::run(sysroot::SysrootCommand::StageResources(a))
        }
        Command::LegacyExtractSysroot(a) => sysroot::run(sysroot::SysrootCommand::Extract(a)),
        Command::LegacyExtractBootstrap(a) => {
            sysroot::run(sysroot::SysrootCommand::ExtractBootstrap(a))
        }
        Command::LegacyFetchZipMember(a) => {
            sysroot::run(sysroot::SysrootCommand::FetchZipMember(a))
        }
        Command::LegacyInspectZipMember(a) => {
            sysroot::run(sysroot::SysrootCommand::InspectZipMember(a))
        }
        Command::LegacyImportIpsw(a) => sysroot::run(sysroot::SysrootCommand::ImportIpsw(a)),
        Command::LegacyPrepareIosSystem(a) => {
            sysroot::run(sysroot::SysrootCommand::PrepareIosSystem(a))
        }
        Command::LegacySlimInstallerTemplates(a) => {
            sysroot::run(sysroot::SysrootCommand::SlimInstallerTemplates(a))
        }
        Command::LegacyOptimizeInstallerHap(a) => {
            sysroot::run(sysroot::SysrootCommand::OptimizeInstallerHap(a))
        }

        // Legacy flat probe commands
        Command::LegacyPackProbe(a) => probe::run(probe::ProbeArgs {
            device: None,
            command: Some(probe::ProbeCommand::Pack(a)),
        }),
        Command::LegacyPackDarwinProbe(a) => probe::run(probe::ProbeArgs {
            device: None,
            command: Some(probe::ProbeCommand::PackDarwin(a)),
        }),
        Command::LegacyMakeBootstrapFixture(a) => probe::run(probe::ProbeArgs {
            device: None,
            command: Some(probe::ProbeCommand::MakeBootstrapFixture(a)),
        }),
        Command::LegacyRenderProbe => probe::run(probe::ProbeArgs {
            device: None,
            command: Some(probe::ProbeCommand::Render),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::path::PathBuf;

    #[test]
    fn verify_clap_command_invariants() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_install_variants() {
        let cli = Cli::try_parse_from(["harmonios", "install", "/tmp/App.ipa", "--launch"])
            .expect("install with --launch");
        match cli.command {
            Command::Install(a) => {
                assert_eq!(a.input.as_deref(), Some("/tmp/App.ipa"));
                assert!(a.launch);
                assert!(!a.via_installer);
                assert!(!a.local);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "harmonios",
            "install",
            "--selected-ipa",
            "com.example.app",
            "--device",
            "192.168.1.5:5555",
            "--installer",
        ])
        .expect("install --selected-ipa --installer");
        match cli.command {
            Command::Install(a) => {
                assert_eq!(a.selected_ipa.as_deref(), Some("com.example.app"));
                assert_eq!(a.device.as_deref(), Some("192.168.1.5:5555"));
                assert!(a.via_installer);
                assert!(a.input.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Conflicting flags must fail
        assert!(Cli::try_parse_from(["harmonios", "install", "a.ipa", "--launch", "--no-launch"]).is_err());
        assert!(Cli::try_parse_from(["harmonios", "install", "a.ipa", "--via-installer", "--local"]).is_err());
    }

    #[test]
    fn parse_shell_variants() {
        let cli = Cli::try_parse_from([
            "harmonios",
            "shell",
            "--device",
            "192.168.1.10:5555",
            "input",
            "tap",
            "540",
            "1200",
        ])
        .expect("shell with --device and trailing command");
        match cli.command {
            Command::Shell(a) => {
                assert_eq!(a.device.as_deref(), Some("192.168.1.10:5555"));
                assert_eq!(a.command, vec!["input", "tap", "540", "1200"]);
                assert!(a.exec.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Guest flags like `--last 10s` must be preserved in trailing command
        let cli = Cli::try_parse_from([
            "harmonios",
            "shell",
            "--device",
            "127.0.0.1:5555",
            "log",
            "show",
            "--last",
            "10s",
        ])
        .expect("shell with guest flags");
        match cli.command {
            Command::Shell(a) => {
                assert_eq!(a.device.as_deref(), Some("127.0.0.1:5555"));
                assert_eq!(a.command, vec!["log", "show", "--last", "10s"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["harmonios", "shell", "-d", "dev1", "-p", "48492", "-c", "ps aux"])
            .expect("shell with -c");
        match cli.command {
            Command::Shell(a) => {
                assert_eq!(a.device.as_deref(), Some("dev1"));
                assert_eq!(a.port, Some(48492));
                assert_eq!(a.exec.as_deref(), Some("ps aux"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_debug_and_run_and_installer() {
        let cli = Cli::try_parse_from([
            "harmonios",
            "debug",
            "com.example.demo",
            "logs",
            "--device",
            "dev1",
            "--pid",
            "1234",
            "--timeout",
            "180",
        ])
        .expect("debug logs");
        match cli.command {
            Command::Debug(a) => {
                assert_eq!(a.bundle_id, "com.example.demo");
                assert_eq!(a.action.as_deref(), Some("logs"));
                assert_eq!(a.device.as_deref(), Some("dev1"));
                assert_eq!(a.pid, Some(1234));
                assert_eq!(a.timeout.as_deref(), Some("180"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["harmonios", "debug", "com.example.demo", "--fast"])
            .expect("debug default action");
        match cli.command {
            Command::Debug(a) => {
                assert_eq!(a.bundle_id, "com.example.demo");
                assert!(a.action.is_none());
                assert!(a.fast);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["harmonios", "run", "com.example.demo", "--device", "dev1", "--fast"])
            .expect("run");
        match cli.command {
            Command::Run(a) => {
                assert_eq!(a.bundle_id, "com.example.demo");
                assert_eq!(a.device.as_deref(), Some("dev1"));
                assert!(a.fast);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["harmonios", "installer", "update-runtime", "--device", "dev1", "--timeout", "300"])
            .expect("installer update-runtime");
        match cli.command {
            Command::Installer(a) => {
                assert_eq!(a.device.as_deref(), Some("dev1"));
                assert_eq!(a.timeout.as_deref(), Some("300"));
                assert_eq!(a.action, Some(app::InstallerCommand::UpdateRuntime));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["harmonios", "installer", "--device", "dev1"])
            .expect("installer default status");
        match cli.command {
            Command::Installer(a) => {
                assert_eq!(a.device.as_deref(), Some("dev1"));
                assert!(a.action.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_grouped_cache_and_legacy_aliases() {
        let grouped = Cli::try_parse_from([
            "harmonios",
            "cache",
            "pack",
            "/tmp/dyld_shared_cache_arm64e",
            "/tmp/out",
            "--pages",
            "/tmp/pages.json",
            "--shared-text",
            "--shared-text-mode",
            "fast",
            "--shared-text-x18-offset",
            "0xff0",
        ])
        .expect("grouped cache pack");
        let legacy = Cli::try_parse_from([
            "harmonios",
            "pack-cache",
            "/tmp/dyld_shared_cache_arm64e",
            "/tmp/out",
            "--pages",
            "/tmp/pages.json",
            "--shared-text",
            "--shared-text-mode",
            "fast",
            "--shared-text-x18-offset",
            "0xff0",
        ])
        .expect("legacy pack-cache");

        match (grouped.command, legacy.command) {
            (
                Command::Cache(cache::CacheArgs {
                    command: cache::CacheCommand::Pack(a),
                }),
                Command::LegacyPackCache(b),
            ) => {
                assert_eq!(a, b);
                assert!(a.shared_text);
                assert_eq!(a.shared_text_mode.as_deref(), Some("fast"));
                assert_eq!(a.shared_text_x18_offset.as_deref(), Some("0xff0"));
            }
            other => panic!("unexpected match: {other:?}"),
        }

        // `--audit-full` does not require output_dir
        let audit = Cli::try_parse_from(["harmonios", "pack-cache", "/tmp/cache", "--audit-full"])
            .expect("pack-cache --audit-full");
        match audit.command {
            Command::LegacyPackCache(a) => {
                assert!(a.audit_full);
                assert!(a.output_dir.is_none());
            }
            other => panic!("unexpected: {other:?}"),
        }

        // build-standard-ioscache vs cache build-standard
        let g = Cli::try_parse_from(["harmonios", "cache", "build-standard", "c", "o", "--shared-text"])
            .expect("cache build-standard");
        let l = Cli::try_parse_from(["harmonios", "build-standard-ioscache", "c", "o", "--shared-text"])
            .expect("build-standard-ioscache");
        match (g.command, l.command) {
            (
                Command::Cache(cache::CacheArgs {
                    command: cache::CacheCommand::BuildStandard(a),
                }),
                Command::LegacyBuildStandardIoscache(b),
            ) => {
                assert_eq!(a, b);
                assert!(a.shared_text);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // cache-info vs cache info
        let g = Cli::try_parse_from(["harmonios", "cache", "info", "/tmp/cache"]).expect("cache info");
        let l = Cli::try_parse_from(["harmonios", "cache-info", "/tmp/cache"]).expect("cache-info");
        match (g.command, l.command) {
            (
                Command::Cache(cache::CacheArgs {
                    command: cache::CacheCommand::Info(a),
                }),
                Command::LegacyCacheInfo(b),
            ) => assert_eq!(a, b),
            other => panic!("unexpected: {other:?}"),
        }

        // pack-objc-trampolines --verify-elf without output_dir
        let v = Cli::try_parse_from(["harmonios", "pack-objc-trampolines", "libobjc.dylib", "--verify-elf", "t.elf"])
            .expect("pack-objc-trampolines --verify-elf");
        match v.command {
            Command::LegacyPackObjcTrampolines(a) => {
                assert!(a.output_dir.is_none());
                assert_eq!(a.verify_elf, Some(PathBuf::from("t.elf")));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parse_grouped_macho_device_sysroot_probe_and_legacy() {
        // macho pack vs pack-macho
        let g = Cli::try_parse_from(["harmonios", "macho", "pack", "bin", "out", "--role", "dyld"])
            .expect("macho pack");
        let l = Cli::try_parse_from(["harmonios", "pack-macho", "bin", "out", "--role", "dyld"])
            .expect("pack-macho");
        match (g.command, l.command) {
            (
                Command::Macho(macho::MachoArgs {
                    command: macho::MachoCommand::Pack(a),
                }),
                Command::LegacyPackMacho(b),
            ) => assert_eq!(a, b),
            other => panic!("unexpected: {other:?}"),
        }

        // device run vs run-device
        let g = Cli::try_parse_from([
            "harmonios",
            "device",
            "run",
            "--device",
            "dev1",
            "--skip-build",
            "--skip-install",
            "--output",
            "./out",
        ])
        .expect("device run");
        let l = Cli::try_parse_from([
            "harmonios",
            "run-device",
            "--device",
            "dev1",
            "--skip-build",
            "--skip-install",
            "--output",
            "./out",
        ])
        .expect("run-device");
        match (g.command, l.command) {
            (
                Command::Device(device::DeviceArgs {
                    command: device::DeviceCommand::Run(a),
                }),
                Command::LegacyRunDevice(b),
            ) => assert_eq!(a, b),
            other => panic!("unexpected: {other:?}"),
        }

        // sysroot stage-resources vs stage-system-resources
        let g = Cli::try_parse_from([
            "harmonios",
            "sysroot",
            "stage-resources",
            "/src",
            "a/b",
            "c/d",
            "--output",
            "/dst",
        ])
        .expect("sysroot stage-resources");
        let l = Cli::try_parse_from([
            "harmonios",
            "stage-system-resources",
            "/src",
            "a/b",
            "c/d",
            "--output",
            "/dst",
        ])
        .expect("stage-system-resources");
        match (g.command, l.command) {
            (
                Command::Sysroot(sysroot::SysrootArgs {
                    command: sysroot::SysrootCommand::StageResources(a),
                }),
                Command::LegacyStageSystemResources(b),
            ) => assert_eq!(a, b),
            other => panic!("unexpected: {other:?}"),
        }

        // fetch-zip-member-aria2 alias
        let l = Cli::try_parse_from([
            "harmonios",
            "fetch-zip-member-aria2",
            "https://example.com/a.zip",
            "member",
            "out.bin",
            "--connections",
            "8",
        ])
        .expect("fetch-zip-member-aria2");
        match l.command {
            Command::LegacyFetchZipMember(a) => assert_eq!(a.workers, Some(8)),
            other => panic!("unexpected: {other:?}"),
        }

        // probe grouped + live guest passthrough
        let p_pack = Cli::try_parse_from(["harmonios", "probe", "pack", "img", "asm"])
            .expect("probe pack");
        assert!(matches!(
            p_pack.command,
            Command::Probe(probe::ProbeArgs {
                command: Some(probe::ProbeCommand::Pack(_)),
                ..
            })
        ));

        let p_sym = Cli::try_parse_from(["harmonios", "probe", "--device", "dev1", "sym", "cache+0x1234"])
            .expect("probe sym");
        match p_sym.command {
            Command::Probe(probe::ProbeArgs {
                device,
                command: Some(probe::ProbeCommand::Sym(a)),
            }) => {
                assert_eq!(device.as_deref(), Some("dev1"));
                assert_eq!(a.args, vec!["cache+0x1234"]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let p_guest = Cli::try_parse_from(["harmonios", "probe", "--device", "dev1", "objc", "class", "UIView"])
            .expect("probe guest passthrough");
        match p_guest.command {
            Command::Probe(probe::ProbeArgs {
                device,
                command: Some(probe::ProbeCommand::Guest(args)),
            }) => {
                assert_eq!(device.as_deref(), Some("dev1"));
                assert_eq!(args, vec!["objc", "class", "UIView"]);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn help_hides_legacy_flat_commands() {
        let mut cmd = Cli::command();
        let help = cmd.render_help().to_string();
        // Visible top-level commands must appear
        for expected in [
            "install",
            "run",
            "shell",
            "debug",
            "apps",
            "list",
            "remove",
            "performance",
            "setup",
            "installer",
            "factory-reset",
            "inspect",
            "convert",
            "cache",
            "macho",
            "device",
            "sysroot",
            "probe",
        ] {
            assert!(help.contains(expected), "missing `{expected}` in top-level help:\n{help}");
        }
        // Hidden legacy commands must not clutter top-level help
        for hidden in [
            "pack-cache",
            "build-standard-ioscache",
            "cache-disassemble",
            "run-device",
            "stage-system-resources",
        ] {
            assert!(!help.contains(hidden), "legacy `{hidden}` leaked into top-level help:\n{help}");
        }
    }
}
