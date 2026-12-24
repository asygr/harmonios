use crate::{probe_tools, shell, toolkit};
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ProbeArgs {
    /// Target HDC device serial or address (defaults to $HARMONIOS_DEVICE)
    #[arg(long, global = true, value_name = "ID")]
    pub device: Option<String>,

    #[command(subcommand)]
    pub command: Option<ProbeCommand>,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum ProbeCommand {
    /// Pack a probe image and assembly fixture
    Pack(PackProbeArgs),
    /// Pack a Darwin probe fixture into an output directory
    PackDarwin(PackDarwinProbeArgs),
    /// Build a bootstrap fixture using clang and objcopy
    MakeBootstrapFixture(MakeBootstrapFixtureArgs),
    /// Inspect QuartzCore/IOSurface/IOKit render symbols in extracted frameworks
    Render,
    /// Disassemble live guest memory via `probe dump` + `otool -tV`
    Disas(ProbePassthroughArgs),
    /// Symbolicate live guest or `cache+0x...` addresses
    Sym(ProbePassthroughArgs),
    /// Collect and symbolicate recent guest crash logs
    Crash(ProbePassthroughArgs),
    /// Execute a batch of guest probe commands from a file or semicolon-separated string
    Batch(ProbeBatchArgs),
    /// Forward any other subcommand directly to the live guest `probe` command
    #[command(external_subcommand)]
    Guest(Vec<String>),
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PackProbeArgs {
    /// Path to probe image
    #[arg(value_name = "IMAGE")]
    pub image: PathBuf,
    /// Path to probe assembly
    #[arg(value_name = "ASSEMBLY")]
    pub assembly: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PackDarwinProbeArgs {
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct MakeBootstrapFixtureArgs {
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
    /// Path to clang executable
    #[arg(long, value_name = "PATH")]
    pub clang: String,
    /// Path to objcopy executable
    #[arg(long, value_name = "PATH")]
    pub objcopy: String,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ProbePassthroughArgs {
    /// Arguments passed to the host probe utility
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "ARGS")]
    pub args: Vec<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ProbeBatchArgs {
    /// Read probe commands from a script file (one per line)
    #[arg(short = 'f', value_name = "SCRIPT_FILE", conflicts_with = "commands")]
    pub file: Option<PathBuf>,
    /// Semicolon-separated probe commands
    #[arg(value_name = "COMMANDS", required_unless_present = "file")]
    pub commands: Option<String>,
}

pub fn run(args: ProbeArgs) -> Result<(), String> {
    let device_opt = args.device.or_else(|| {
        std::env::var("HARMONIOS_DEVICE")
            .ok()
            .filter(|s| !s.trim().is_empty())
    });

    match args.command {
        Some(ProbeCommand::Pack(a)) => toolkit::dispatch(vec![
            "pack-probe".into(),
            a.image.to_string_lossy().into_owned(),
            a.assembly.to_string_lossy().into_owned(),
        ]),
        Some(ProbeCommand::PackDarwin(a)) => toolkit::dispatch(vec![
            "pack-darwin-probe".into(),
            a.output_dir.to_string_lossy().into_owned(),
        ]),
        Some(ProbeCommand::MakeBootstrapFixture(a)) => toolkit::dispatch(vec![
            "make-bootstrap-fixture".into(),
            a.output_dir.to_string_lossy().into_owned(),
            "--clang".into(),
            a.clang,
            "--objcopy".into(),
            a.objcopy,
        ]),
        Some(ProbeCommand::Render) => toolkit::dispatch(vec!["render-probe".into()]),
        Some(ProbeCommand::Disas(a)) => probe_tools::cmd_probe_disas(device_opt.as_deref(), &a.args),
        Some(ProbeCommand::Crash(a)) => probe_tools::cmd_probe_crash(device_opt.as_deref(), &a.args),
        Some(ProbeCommand::Sym(a)) => {
            if a.args.len() == 1 && a.args[0].starts_with("cache+") {
                if let Some(line) = resolve_host_dyld_sym(&a.args[0]) {
                    println!("{line}");
                    return Ok(());
                }
            }
            probe_tools::cmd_probe_sym(device_opt.as_deref(), &a.args)
        }
        Some(ProbeCommand::Batch(a)) => run_probe_batch(device_opt, a),
        Some(ProbeCommand::Guest(rest)) => run_guest_probe(device_opt, &rest),
        None => run_guest_probe(device_opt, &[]),
    }
}

fn run_probe_batch(device_opt: Option<String>, a: ProbeBatchArgs) -> Result<(), String> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(path) = a.file {
        let content = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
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
    } else if let Some(joined) = a.commands {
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
    }
    if lines.is_empty() {
        return Ok(());
    }
    let mut shell_args = Vec::new();
    if let Some(dev) = device_opt {
        shell_args.push("--device".to_string());
        shell_args.push(dev);
    }
    shell_args.push(lines.join("; "));
    shell::cmd_shell(&shell_args)
}

fn run_guest_probe(device_opt: Option<String>, rest: &[String]) -> Result<(), String> {
    let mut shell_args: Vec<String> = Vec::new();
    if let Some(dev) = device_opt {
        shell_args.push("--device".to_string());
        shell_args.push(dev);
    }
    let mut probe_parts: Vec<String> = vec!["probe".to_string()];
    for a in rest {
        probe_parts.push(probe_cli_quote(a));
    }
    shell_args.push(probe_parts.join(" "));
    shell::cmd_shell(&shell_args)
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
