use crate::toolkit;
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct DeviceArgs {
    #[command(subcommand)]
    pub command: DeviceCommand,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum DeviceCommand {
    /// Build HarmonyOS host/runtime artifacts without deploying
    Build(DeviceRunArgs),
    /// Build and sign HarmonyOS host/runtime artifacts
    Sign(DeviceRunArgs),
    /// Build, deploy, run, and collect diagnostics from a connected HarmonyOS device
    Run(DeviceRunArgs),
    /// Collect diagnostics from an already-running device session
    Collect(DeviceRunArgs),
    /// Run repeated acceptance tests and summarize pass/fail results
    RepeatAcceptance(RepeatAcceptanceArgs),
    /// Symbolicate and analyze a device-compat-report.json fault
    AnalyzeFault(ReportPathArgs),
    /// Analyze workqueue / kevent diagnostics from a device-compat-report.json
    AnalyzeWorkqueue(ReportPathArgs),
}

#[derive(Args, Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceRunArgs {
    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,
    /// Guest bundle identifier
    #[arg(long, value_name = "ID")]
    pub guest_id: Option<String>,
    /// HarmonyOS host bundle identifier
    #[arg(long, value_name = "BUNDLE")]
    pub bundle: Option<String>,
    /// HarmonyOS ability name
    #[arg(long, value_name = "ABILITY")]
    pub ability: Option<String>,
    /// Output directory for reports and screenshots
    #[arg(long, value_name = "DIR")]
    pub output: Option<PathBuf>,
    /// Run timeout in seconds
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<String>,
    /// Polling interval in seconds
    #[arg(long, value_name = "SECONDS")]
    pub interval: Option<String>,
    /// Path to cache-data.pack
    #[arg(long, value_name = "PATH")]
    pub cache_data_pack: Option<PathBuf>,
    /// Warm-up timeout in seconds
    #[arg(long, value_name = "SECONDS")]
    pub warm_up_timeout: Option<String>,
    /// PAC mode: strip or none
    #[arg(long, value_name = "MODE")]
    pub pac: Option<String>,
    /// Skip building host/cache artifacts
    #[arg(long)]
    pub skip_build: bool,
    /// Launch only without waiting for full diagnostic cycle
    #[arg(long)]
    pub launch_only: bool,
    /// Skip capturing a screenshot
    #[arg(long)]
    pub no_screenshot: bool,
    /// Skip installing HAP/HSP packages
    #[arg(long)]
    pub skip_install: bool,
    /// Do not launch the app after installing
    #[arg(long)]
    pub no_launch: bool,
    /// Build only without installing or running
    #[arg(long)]
    pub build_only: bool,
    /// Clean build outputs before building
    #[arg(long)]
    pub clean: bool,
    /// Skip cleaning build outputs
    #[arg(long)]
    pub no_clean: bool,
    /// Force rebuilding the ioscache HSP
    #[arg(long)]
    pub force_cache_hsp: bool,
    /// Force repacking libhm_ioscache.so
    #[arg(long)]
    pub repack_cache: bool,
    /// Fail instead of repacking stale cache
    #[arg(long)]
    pub no_repack_cache: bool,
    /// Force repacking cache-data.pack
    #[arg(long)]
    pub repack_cache_data: bool,
    /// Skip staging cache-data.pack to device
    #[arg(long)]
    pub no_stage_cache_data: bool,
    /// Stage cache-data.pack to device
    #[arg(long)]
    pub stage_cache_data: bool,
    /// Run a warm-up launch first
    #[arg(long)]
    pub warm_up: bool,
    /// Skip warm-up launch
    #[arg(long)]
    pub no_warm_up: bool,
    /// Use compressed installation
    #[arg(long)]
    pub compressed_install: bool,
    /// Disable transfer compression
    #[arg(long)]
    pub no_compress_transfer: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct RepeatAcceptanceArgs {
    /// Number of acceptance runs (1..=100, default: 3)
    #[arg(long, value_name = "N")]
    pub runs: Option<usize>,
    /// Output directory for run summaries
    #[arg(long, value_name = "DIR")]
    pub output: Option<PathBuf>,
    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,
    /// HarmonyOS host bundle identifier
    #[arg(long, value_name = "BUNDLE")]
    pub bundle: Option<String>,
    /// HarmonyOS ability name
    #[arg(long, value_name = "ABILITY")]
    pub ability: Option<String>,
    /// Per-run timeout in seconds
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ReportPathArgs {
    /// Path to device-compat-report.json
    #[arg(value_name = "REPORT_JSON")]
    pub report: PathBuf,
}

impl DeviceRunArgs {
    fn to_raw_args(&self, cmd: &str) -> Vec<String> {
        let mut v = vec![cmd.to_string()];
        push_opt(&mut v, "--device", self.device.clone());
        push_opt(&mut v, "--guest-id", self.guest_id.clone());
        push_opt(&mut v, "--bundle", self.bundle.clone());
        push_opt(&mut v, "--ability", self.ability.clone());
        push_path_opt(&mut v, "--output", self.output.clone());
        push_opt(&mut v, "--timeout", self.timeout.clone());
        push_opt(&mut v, "--interval", self.interval.clone());
        push_path_opt(&mut v, "--cache-data-pack", self.cache_data_pack.clone());
        push_opt(&mut v, "--warm-up-timeout", self.warm_up_timeout.clone());
        push_opt(&mut v, "--pac", self.pac.clone());
        for (flag, enabled) in [
            ("--skip-build", self.skip_build),
            ("--launch-only", self.launch_only),
            ("--no-screenshot", self.no_screenshot),
            ("--skip-install", self.skip_install),
            ("--no-launch", self.no_launch),
            ("--build-only", self.build_only),
            ("--clean", self.clean),
            ("--no-clean", self.no_clean),
            ("--force-cache-hsp", self.force_cache_hsp),
            ("--repack-cache", self.repack_cache),
            ("--no-repack-cache", self.no_repack_cache),
            ("--repack-cache-data", self.repack_cache_data),
            ("--no-stage-cache-data", self.no_stage_cache_data),
            ("--stage-cache-data", self.stage_cache_data),
            ("--warm-up", self.warm_up),
            ("--no-warm-up", self.no_warm_up),
            ("--compressed-install", self.compressed_install),
            ("--no-compress-transfer", self.no_compress_transfer),
        ] {
            if enabled {
                v.push(flag.to_string());
            }
        }
        v
    }
}

pub fn run(cmd: DeviceCommand) -> Result<(), String> {
    let raw = match cmd {
        DeviceCommand::Build(a) => a.to_raw_args("build"),
        DeviceCommand::Sign(a) => a.to_raw_args("sign"),
        DeviceCommand::Run(a) => a.to_raw_args("run-device"),
        DeviceCommand::Collect(a) => a.to_raw_args("collect-device"),
        DeviceCommand::RepeatAcceptance(a) => {
            let mut v = vec!["repeat-run-acceptance".into()];
            if let Some(runs) = a.runs {
                v.push("--runs".into());
                v.push(runs.to_string());
            }
            push_path_opt(&mut v, "--output", a.output);
            push_opt(&mut v, "--device", a.device);
            push_opt(&mut v, "--bundle", a.bundle);
            push_opt(&mut v, "--ability", a.ability);
            push_opt(&mut v, "--timeout", a.timeout);
            v
        }
        DeviceCommand::AnalyzeFault(a) => {
            vec!["analyze-device-fault".into(), path_str(&a.report)]
        }
        DeviceCommand::AnalyzeWorkqueue(a) => {
            vec!["analyze-workqueue-report".into(), path_str(&a.report)]
        }
    };
    toolkit::dispatch(raw)
}

fn path_str(p: &PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

fn push_opt(raw: &mut Vec<String>, flag: &str, value: Option<String>) {
    if let Some(v) = value {
        raw.push(flag.to_string());
        raw.push(v);
    }
}

fn push_path_opt(raw: &mut Vec<String>, flag: &str, value: Option<PathBuf>) {
    if let Some(v) = value {
        raw.push(flag.to_string());
        raw.push(path_str(&v));
    }
}
