use crate::toolkit;
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct MachoArgs {
    #[command(subcommand)]
    pub command: MachoCommand,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum MachoCommand {
    /// Pack a Mach-O binary into an AOT ELF package
    Pack(PackMachoArgs),
    /// Audit an arm64e Mach-O target for compatibility
    AuditArm64e(AuditArm64eArgs),
    /// Prepare an arm64e experimental binary
    PrepareArm64e(PrepareArm64eArgs),
    /// Prepare dyld bootstrap package from dyld and shared cache
    PrepareBootstrap(PrepareBootstrapArgs),
    /// Prepare an IPA/TIPA/DEB for the Harmonios target workspace
    PrepareIpa(PrepareIpaArgs),
    /// Build a standalone target ELF from a Mach-O and cache
    BuildTargetElf(BuildTargetElfArgs),
    /// Build a standalone dylib ELF from a Mach-O
    BuildDylibElf(BuildDylibElfArgs),
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PackMachoArgs {
    /// Path to input Mach-O binary
    #[arg(value_name = "MACHO")]
    pub macho: PathBuf,
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
    /// Binary role: target (default), bootstrap, or dyld
    #[arg(long, value_name = "ROLE")]
    pub role: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AuditArm64eArgs {
    /// Path to input Mach-O binary
    #[arg(value_name = "MACHO")]
    pub macho: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PrepareArm64eArgs {
    /// Path to input Mach-O binary
    #[arg(value_name = "MACHO")]
    pub macho: PathBuf,
    /// Output path
    #[arg(value_name = "OUTPUT")]
    pub output: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PrepareBootstrapArgs {
    /// Path to dyld binary
    #[arg(value_name = "DYLD")]
    pub dyld: PathBuf,
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PrepareIpaArgs {
    /// Optional path to .ipa, .tipa, or .deb archive
    #[arg(value_name = "IPA_PATH")]
    pub ipa: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildTargetElfArgs {
    /// Path to input Mach-O executable
    #[arg(value_name = "MACHO")]
    pub macho: PathBuf,
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Output ELF SONAME
    #[arg(value_name = "SONAME")]
    pub soname: String,
    /// Output ELF path
    #[arg(value_name = "OUTPUT")]
    pub output: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildDylibElfArgs {
    /// Path to input Mach-O dylib
    #[arg(value_name = "MACHO")]
    pub macho: PathBuf,
    /// Output ELF SONAME
    #[arg(value_name = "SONAME")]
    pub soname: String,
    /// Output ELF path
    #[arg(value_name = "OUTPUT")]
    pub output: PathBuf,
}

pub fn run(cmd: MachoCommand) -> Result<(), String> {
    let raw = match cmd {
        MachoCommand::Pack(a) => {
            let mut v = vec![
                "pack-macho".into(),
                path_str(&a.macho),
                path_str(&a.output_dir),
            ];
            if let Some(role) = a.role {
                v.push("--role".into());
                v.push(role);
            }
            v
        }
        MachoCommand::AuditArm64e(a) => vec!["audit-arm64e-target".into(), path_str(&a.macho)],
        MachoCommand::PrepareArm64e(a) => vec![
            "prepare-arm64e-experiment".into(),
            path_str(&a.macho),
            path_str(&a.output),
        ],
        MachoCommand::PrepareBootstrap(a) => vec![
            "prepare-bootstrap".into(),
            path_str(&a.dyld),
            path_str(&a.cache),
            path_str(&a.output_dir),
        ],
        MachoCommand::PrepareIpa(a) => {
            let mut v = vec!["prepare-ipa".into()];
            if let Some(ipa) = a.ipa {
                v.push(path_str(&ipa));
            }
            v
        }
        MachoCommand::BuildTargetElf(a) => vec![
            "build-target-elf".into(),
            path_str(&a.macho),
            path_str(&a.cache),
            a.soname,
            path_str(&a.output),
        ],
        MachoCommand::BuildDylibElf(a) => vec![
            "build-dylib-elf".into(),
            path_str(&a.macho),
            a.soname,
            path_str(&a.output),
        ],
    };
    toolkit::dispatch(raw)
}

fn path_str(p: &PathBuf) -> String {
    p.to_string_lossy().into_owned()
}
