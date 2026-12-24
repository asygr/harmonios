use crate::{analyzer, aot, device::DeviceManager, shell, toolkit, unpacker};
use clap::{Args, Subcommand};
use std::env;
use std::path::PathBuf;

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct InstallArgs {
    /// Path to .ipa, .tipa, .deb, or .app bundle
    #[arg(
        value_name = "APP_PATH",
        required_unless_present = "selected_ipa",
        conflicts_with = "selected_ipa"
    )]
    pub input: Option<String>,

    /// Retrieve and install the IPA selected on the phone for this bundle ID
    #[arg(long, value_name = "BUNDLE_ID")]
    pub selected_ipa: Option<String>,

    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,

    /// HarmonyOS host bundle identifier
    #[arg(long, value_name = "HOST_ID")]
    pub bundle: Option<String>,

    /// Output directory for staging/artifacts
    #[arg(long, value_name = "DIR")]
    pub output: Option<String>,

    /// Operation timeout in seconds
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<String>,

    /// Launch the application after installation
    #[arg(long, conflicts_with = "no_launch")]
    pub launch: bool,

    /// Install without launching (default)
    #[arg(long, conflicts_with = "launch")]
    pub no_launch: bool,

    /// Delegate installation to the on-device Harmonios installer
    #[arg(long, alias = "installer", conflicts_with = "local")]
    pub via_installer: bool,

    /// Force legacy desktop hvigor/DevEco guest HAP build and sign
    #[arg(long, conflicts_with = "via_installer")]
    pub local: bool,

    /// Skip capturing a screenshot
    #[arg(long)]
    pub no_screenshot: bool,

    /// Deprecated flag preserved for clear error reporting
    #[arg(long, hide = true)]
    pub guest_only: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// Guest CFBundleIdentifier
    #[arg(value_name = "BUNDLE_ID")]
    pub bundle_id: String,

    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,

    /// HarmonyOS host bundle identifier
    #[arg(long, value_name = "HOST_ID")]
    pub bundle: Option<String>,

    /// Output directory for logs and reports
    #[arg(long, value_name = "DIR")]
    pub output: Option<String>,

    /// Operation timeout in seconds
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<String>,

    /// Directly launch the registered independent guest HAP without rebuilding
    #[arg(long, conflicts_with = "rebuild")]
    pub fast: bool,

    /// Force full incremental rebuild and deployment
    #[arg(long, conflicts_with = "fast")]
    pub rebuild: bool,

    /// Skip capturing a screenshot
    #[arg(long)]
    pub no_screenshot: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ShellArgs {
    /// Target HDC device serial or address
    #[arg(short = 'd', long, value_name = "ID")]
    pub device: Option<String>,

    /// Local TCP port to bind for hdc fport
    #[arg(short = 'p', long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Execute a single non-interactive command string in the guest shell
    #[arg(short = 'c', value_name = "COMMAND")]
    pub exec: Option<String>,

    /// Non-interactive guest shell command and arguments (e.g. `input tap 540 1200`)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "CMD")]
    pub command: Vec<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct DebugArgs {
    /// Guest CFBundleIdentifier
    #[arg(value_name = "BUNDLE_ID")]
    pub bundle_id: String,

    /// Debug action: run (default), collect, logs, status, threads, memory, crashes, screenshot, report, frames, analyze, stop
    #[arg(value_name = "ACTION")]
    pub action: Option<String>,

    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,

    /// HarmonyOS host bundle identifier
    #[arg(long, value_name = "HOST_ID")]
    pub bundle: Option<String>,

    /// Output directory for reports and screenshots
    #[arg(long, value_name = "DIR")]
    pub output: Option<String>,

    /// Operation timeout in seconds (default: 240)
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<String>,

    /// Target process PID (for logs/threads/memory actions)
    #[arg(long, value_name = "PID")]
    pub pid: Option<u64>,

    /// Reuse current host without rebuilding
    #[arg(long, conflicts_with = "rebuild")]
    pub fast: bool,

    /// Force full incremental rebuild and deployment
    #[arg(long, conflicts_with = "fast")]
    pub rebuild: bool,

    /// Skip capturing a screenshot
    #[arg(long)]
    pub no_screenshot: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ListArgs {
    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct RemoveArgs {
    /// Application directory name or bundle name (e.g. MyApp or MyApp.app)
    #[arg(value_name = "APP")]
    pub app: String,

    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PerformanceArgs {
    /// Arguments forwarded to the performance profiler (e.g. configure, record, report)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "ARGS")]
    pub args: Vec<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct SetupArgs {
    /// Component to set up: `runtime` or `ioscache`
    #[arg(value_name = "COMPONENT")]
    pub component: String,

    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,

    /// Output directory for staged files
    #[arg(long, value_name = "DIR")]
    pub output: Option<String>,

    /// Force rebuilding/re-staging even if already up to date
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct InstallerArgs {
    /// Target HDC device serial or address
    #[arg(long, global = true, value_name = "ID")]
    pub device: Option<String>,

    /// Operation timeout in seconds
    #[arg(long, global = true, value_name = "SECONDS")]
    pub timeout: Option<String>,

    /// On-device installer action (defaults to `status`)
    #[command(subcommand)]
    pub action: Option<InstallerCommand>,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum InstallerCommand {
    /// Query on-device installer presence and last job status
    Status,
    /// Trigger an on-device runtime HSP update
    UpdateRuntime,
    /// Trigger an on-device factory reset via the installer
    FactoryReset,
    /// Deploy the signed installer HAP to the device
    Deploy,
    /// Import an IPSW already located on the device via the installer
    ImportIpsw {
        /// On-device path to the .ipsw file
        #[arg(value_name = "DEVICE_IPSW_PATH")]
        path: String,
    },
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct FactoryResetArgs {
    /// Target HDC device serial or address
    #[arg(long, value_name = "ID")]
    pub device: Option<String>,

    /// HarmonyOS host bundle identifier
    #[arg(long, value_name = "HOST_ID")]
    pub bundle: Option<String>,

    /// Launch Harmonios after factory reset
    #[arg(long, conflicts_with = "no_launch")]
    pub launch: bool,

    /// Do not launch after factory reset
    #[arg(long, conflicts_with = "launch")]
    pub no_launch: bool,

    /// Operation timeout in seconds
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct InspectArgs {
    /// Path to .ipa, .tipa, or .deb archive
    #[arg(value_name = "IPA_PATH")]
    pub ipa: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ConvertArgs {
    /// Path to .ipa, .tipa, or .deb archive
    #[arg(value_name = "IPA_PATH")]
    pub ipa: PathBuf,

    /// Output directory (defaults to ./build-<bundle_id>)
    #[arg(long, value_name = "OUTPUT_DIR")]
    pub out: Option<PathBuf>,
}

pub fn run_install(args: InstallArgs) -> Result<(), String> {
    let mut raw = vec!["install".to_string()];
    if let Some(id) = args.selected_ipa {
        raw.push("--selected-ipa".to_string());
        raw.push(id);
    } else if let Some(input) = args.input {
        raw.push(input);
    }
    push_opt(&mut raw, "--device", args.device);
    push_opt(&mut raw, "--bundle", args.bundle);
    push_opt(&mut raw, "--output", args.output);
    push_opt(&mut raw, "--timeout", args.timeout);
    if args.launch {
        raw.push("--launch".to_string());
    }
    if args.no_launch {
        raw.push("--no-launch".to_string());
    }
    if args.via_installer {
        raw.push("--via-installer".to_string());
    }
    if args.local {
        raw.push("--local".to_string());
    }
    if args.no_screenshot {
        raw.push("--no-screenshot".to_string());
    }
    if args.guest_only {
        raw.push("--guest-only".to_string());
    }
    toolkit::app_command(&raw)
}

pub fn run_app(args: RunArgs) -> Result<(), String> {
    let mut raw = vec!["run".to_string(), args.bundle_id];
    push_opt(&mut raw, "--device", args.device);
    push_opt(&mut raw, "--bundle", args.bundle);
    push_opt(&mut raw, "--output", args.output);
    push_opt(&mut raw, "--timeout", args.timeout);
    if args.fast {
        raw.push("--fast".to_string());
    }
    if args.rebuild {
        raw.push("--rebuild".to_string());
    }
    if args.no_screenshot {
        raw.push("--no-screenshot".to_string());
    }
    toolkit::app_command(&raw)
}

pub fn run_shell(args: ShellArgs) -> Result<(), String> {
    let mut raw = Vec::new();
    push_opt(&mut raw, "--device", args.device);
    if let Some(port) = args.port {
        raw.push("--port".to_string());
        raw.push(port.to_string());
    }
    if let Some(exec) = args.exec {
        raw.push("-c".to_string());
        raw.push(exec);
        raw.extend(args.command);
    } else if !args.command.is_empty() {
        raw.push("--".to_string());
        raw.extend(args.command);
    }
    shell::cmd_shell(&raw)
}

pub fn run_debug(args: DebugArgs) -> Result<(), String> {
    let mut raw = vec!["debug".to_string(), args.bundle_id];
    if let Some(action) = args.action {
        raw.push(action);
    }
    push_opt(&mut raw, "--device", args.device);
    push_opt(&mut raw, "--bundle", args.bundle);
    push_opt(&mut raw, "--output", args.output);
    push_opt(&mut raw, "--timeout", args.timeout);
    if let Some(pid) = args.pid {
        raw.push("--pid".to_string());
        raw.push(pid.to_string());
    }
    if args.fast {
        raw.push("--fast".to_string());
    }
    if args.rebuild {
        raw.push("--rebuild".to_string());
    }
    if args.no_screenshot {
        raw.push("--no-screenshot".to_string());
    }
    toolkit::app_command(&raw)
}

pub fn run_apps() -> Result<(), String> {
    toolkit::app_command(&["apps".to_string()])
}

pub fn run_setup(args: SetupArgs) -> Result<(), String> {
    let mut raw = vec!["setup".to_string(), args.component];
    push_opt(&mut raw, "--device", args.device);
    push_opt(&mut raw, "--output", args.output);
    if args.force {
        raw.push("--force".to_string());
    }
    toolkit::app_command(&raw)
}

pub fn run_installer(args: InstallerArgs) -> Result<(), String> {
    let mut raw = vec!["installer".to_string()];
    match args.action.unwrap_or(InstallerCommand::Status) {
        InstallerCommand::Status => raw.push("status".to_string()),
        InstallerCommand::UpdateRuntime => raw.push("update-runtime".to_string()),
        InstallerCommand::FactoryReset => raw.push("factory-reset".to_string()),
        InstallerCommand::Deploy => raw.push("deploy".to_string()),
        InstallerCommand::ImportIpsw { path } => {
            raw.push("import-ipsw".to_string());
            raw.push(path);
        }
    }
    push_opt(&mut raw, "--device", args.device);
    push_opt(&mut raw, "--timeout", args.timeout);
    toolkit::app_command(&raw)
}

pub fn run_factory_reset(args: FactoryResetArgs) -> Result<(), String> {
    let mut raw = vec!["factory-reset".to_string()];
    push_opt(&mut raw, "--device", args.device);
    push_opt(&mut raw, "--bundle", args.bundle);
    push_opt(&mut raw, "--timeout", args.timeout);
    if args.launch {
        raw.push("--launch".to_string());
    }
    if args.no_launch {
        raw.push("--no-launch".to_string());
    }
    toolkit::app_command(&raw)
}

pub fn run_inspect(args: InspectArgs) -> Result<(), String> {
    if !args.ipa.exists() {
        return Err(format!("IPA file not found: {:?}", args.ipa));
    }
    println!("==> Inspecting IPA: {:?}", args.ipa);
    let app = unpacker::unpack_ipa(&args.ipa)?;
    let image = analyzer::analyze_app(&app, &args.ipa)?;
    let json = serde_json::to_string_pretty(&image).map_err(|e| e.to_string())?;
    println!("{json}");
    Ok(())
}

pub fn run_convert(args: ConvertArgs) -> Result<(), String> {
    if !args.ipa.exists() {
        return Err(format!("IPA file not found: {:?}", args.ipa));
    }
    println!("==> [1/3] Unpacking IPA: {:?}", args.ipa);
    let app = unpacker::unpack_ipa(&args.ipa)?;
    let image = analyzer::analyze_app(&app, &args.ipa)?;

    let target_out = match args.out {
        Some(d) => d,
        None => {
            let mut d = env::current_dir().map_err(|e| e.to_string())?;
            d.push(format!("build-{}", app.bundle_id));
            d
        }
    };

    let app_dir = target_out.join(&app.app_dir_name);
    println!("==> [2/3] Extracting bundle resources to {:?}", app_dir);
    let bundle_result = unpacker::extract_bundle_to_dir(&args.ipa, &app_dir)?;

    println!("==> [3/3] Generating AOT packaging artifacts...");
    aot::generate_aot_artifacts(&image, &app, &bundle_result, Some(&args.ipa), &app_dir)?;

    println!("\n==> Conversion completed successfully: {:?}", app_dir);
    println!("    App Name:     {}", app.bundle_name);
    println!("    Bundle ID:    {}", app.bundle_id);
    println!("    Version:      {}", app.version);
    println!("    Executable:   {}", app.executable_name);
    println!("    Total Size:   {}", bundle_result.formatted_size);
    Ok(())
}

pub fn run_list(args: ListArgs) -> Result<(), String> {
    let device_mgr = DeviceManager::new()?;
    let device = device_mgr.resolve_device(args.device.as_deref())?;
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

pub fn run_remove(args: RemoveArgs) -> Result<(), String> {
    let device_mgr = DeviceManager::new()?;
    let device = device_mgr.resolve_device(args.device.as_deref())?;
    let app_dir = if args.app.ends_with(".app") {
        args.app
    } else {
        format!("{}.app", args.app)
    };
    println!("==> Removing {} from device ({})...", app_dir, device);
    device_mgr.remove_app_from_device(&device, &app_dir)?;
    println!("==> Successfully removed.");
    Ok(())
}

pub fn run_performance(args: PerformanceArgs) -> Result<(), String> {
    let status = std::process::Command::new("python3")
        .arg("-c")
        .arg(include_str!("../../../performance.py"))
        .args(&args.args)
        .status();
    match status {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => Err(format!("performance requires Python 3: {error}")),
    }
}

fn push_opt(raw: &mut Vec<String>, flag: &str, value: Option<String>) {
    if let Some(v) = value {
        raw.push(flag.to_string());
        raw.push(v);
    }
}
