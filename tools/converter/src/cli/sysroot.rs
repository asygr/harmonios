use crate::toolkit;
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct SysrootArgs {
    #[command(subcommand)]
    pub command: SysrootCommand,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum SysrootCommand {
    /// Stage sysroot files from a source directory
    Stage(StageSysrootArgs),
    /// Stage specific system resource paths from a source directory
    StageResources(StageSystemResourcesArgs),
    /// Extract sysroot from a firmware archive
    Extract(ExtractSysrootArgs),
    /// Extract bootstrap artifacts from a firmware archive
    ExtractBootstrap(ExtractBootstrapArgs),
    /// Download a single member from a remote ZIP archive
    FetchZipMember(FetchZipMemberArgs),
    /// Inspect metadata for a member in a remote ZIP archive
    InspectZipMember(InspectZipMemberArgs),
    /// Import an IPSW firmware archive directly into a sysroot directory
    ImportIpsw(ImportIpswArgs),
    /// Prepare full iOS simulator system AOT artifacts from an IPSW
    PrepareIosSystem(PrepareIosSystemArgs),
    /// Slim and version on-device installer templates
    SlimInstallerTemplates(SlimInstallerTemplatesArgs),
    /// Optimize an installer HAP package
    OptimizeInstallerHap(OptimizeInstallerHapArgs),
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct StageSysrootArgs {
    /// Source sysroot directory
    #[arg(value_name = "SOURCE_DIR")]
    pub source_dir: PathBuf,
    /// Destination directory
    #[arg(long, value_name = "DIR")]
    pub output: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct StageSystemResourcesArgs {
    /// Source sysroot directory
    #[arg(value_name = "SOURCE_DIR")]
    pub source_dir: PathBuf,
    /// Relative resource paths to stage
    #[arg(value_name = "PATHS", required = true)]
    pub paths: Vec<String>,
    /// Destination directory
    #[arg(long, value_name = "DIR")]
    pub output: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ExtractSysrootArgs {
    /// Firmware archive path
    #[arg(value_name = "ARCHIVE")]
    pub archive: PathBuf,
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
    /// Path to IPSW archive
    #[arg(long, value_name = "PATH")]
    pub ipsw: PathBuf,
    /// Path to PEM key database
    #[arg(long, value_name = "PATH")]
    pub pem_db: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ExtractBootstrapArgs {
    /// Firmware archive path
    #[arg(value_name = "ARCHIVE")]
    pub archive: PathBuf,
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
    /// Path to IPSW archive
    #[arg(long, value_name = "PATH")]
    pub ipsw: PathBuf,
    /// Path to primary dyld_shared_cache
    #[arg(long, value_name = "CACHE")]
    pub cache: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct FetchZipMemberArgs {
    /// Remote ZIP URL
    #[arg(value_name = "URL")]
    pub url: String,
    /// Member path inside the ZIP archive
    #[arg(value_name = "MEMBER")]
    pub member: String,
    /// Output file path
    #[arg(value_name = "OUTPUT_FILE")]
    pub output: PathBuf,
    /// Parallel download worker count (default: 16)
    #[arg(long, alias = "connections", value_name = "N")]
    pub workers: Option<usize>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct InspectZipMemberArgs {
    /// Remote ZIP URL
    #[arg(value_name = "URL")]
    pub url: String,
    /// Member path inside the ZIP archive
    #[arg(value_name = "MEMBER")]
    pub member: String,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ImportIpswArgs {
    /// Path to .ipsw archive
    #[arg(value_name = "IPSW")]
    pub ipsw: PathBuf,
    /// Target sysroot directory
    #[arg(value_name = "SYSROOT_DIR")]
    pub sysroot_dir: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PrepareIosSystemArgs {
    /// Path to .ipsw archive
    #[arg(value_name = "IPSW")]
    pub ipsw: PathBuf,
    /// Output directory
    #[arg(value_name = "OUT_DIR")]
    pub out_dir: PathBuf,
    /// Existing extracted Cryptex DMG path
    #[arg(long, value_name = "PATH")]
    pub cryptex_dmg: Option<PathBuf>,
    /// Existing extracted RootFS DMG path
    #[arg(long, value_name = "PATH")]
    pub rootfs_dmg: Option<PathBuf>,
    /// Existing primary dyld_shared_cache path
    #[arg(long, value_name = "PATH")]
    pub cache: Option<PathBuf>,
    /// Path to libhm_ioscache.so
    #[arg(long, value_name = "PATH")]
    pub ioscache_so: Option<PathBuf>,
    /// Path to template ioscache unsigned HSP
    #[arg(long, value_name = "PATH")]
    pub template_hsp: Option<PathBuf>,
    /// Host bundle name (default: fun.oboard.harmonios)
    #[arg(long, value_name = "BUNDLE")]
    pub bundle: Option<String>,
    /// Version code for generated packages
    #[arg(long, value_name = "CODE")]
    pub version_code: Option<u32>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct SlimInstallerTemplatesArgs {
    /// Templates directory
    #[arg(value_name = "TEMPLATES_DIR")]
    pub templates_dir: PathBuf,
    /// Output directory
    #[arg(value_name = "OUT_DIR")]
    pub out_dir: PathBuf,
    /// Version manifest or metadata path
    #[arg(value_name = "MANIFEST")]
    pub manifest: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct OptimizeInstallerHapArgs {
    /// Path to installer HAP file
    #[arg(value_name = "HAP")]
    pub hap: PathBuf,
}

pub fn run(cmd: SysrootCommand) -> Result<(), String> {
    let raw = match cmd {
        SysrootCommand::Stage(a) => {
            let mut v = vec!["stage-sysroot".into(), path_str(&a.source_dir)];
            push_path_opt(&mut v, "--output", a.output);
            v
        }
        SysrootCommand::StageResources(a) => {
            let mut v = vec!["stage-system-resources".into(), path_str(&a.source_dir)];
            v.extend(a.paths);
            push_path_opt(&mut v, "--output", a.output);
            v
        }
        SysrootCommand::Extract(a) => vec![
            "extract-sysroot".into(),
            path_str(&a.archive),
            path_str(&a.output_dir),
            "--ipsw".into(),
            path_str(&a.ipsw),
            "--pem-db".into(),
            path_str(&a.pem_db),
        ],
        SysrootCommand::ExtractBootstrap(a) => vec![
            "extract-bootstrap".into(),
            path_str(&a.archive),
            path_str(&a.output_dir),
            "--ipsw".into(),
            path_str(&a.ipsw),
            "--cache".into(),
            path_str(&a.cache),
        ],
        SysrootCommand::FetchZipMember(a) => {
            let mut v = vec![
                "fetch-zip-member".into(),
                a.url,
                a.member,
                path_str(&a.output),
            ];
            if let Some(w) = a.workers {
                v.push("--workers".into());
                v.push(w.to_string());
            }
            v
        }
        SysrootCommand::InspectZipMember(a) => {
            vec!["inspect-zip-member".into(), a.url, a.member]
        }
        SysrootCommand::ImportIpsw(a) => {
            vec![
                "import-ipsw".into(),
                path_str(&a.ipsw),
                path_str(&a.sysroot_dir),
            ]
        }
        SysrootCommand::PrepareIosSystem(a) => {
            let mut v = vec![
                "prepare-ios-system".into(),
                path_str(&a.ipsw),
                path_str(&a.out_dir),
            ];
            push_path_opt(&mut v, "--cryptex-dmg", a.cryptex_dmg);
            push_path_opt(&mut v, "--rootfs-dmg", a.rootfs_dmg);
            push_path_opt(&mut v, "--cache", a.cache);
            push_path_opt(&mut v, "--ioscache-so", a.ioscache_so);
            push_path_opt(&mut v, "--template-hsp", a.template_hsp);
            if let Some(bundle) = a.bundle {
                v.push("--bundle".into());
                v.push(bundle);
            }
            if let Some(code) = a.version_code {
                v.push("--version-code".into());
                v.push(code.to_string());
            }
            v
        }
        SysrootCommand::SlimInstallerTemplates(a) => vec![
            "slim-installer-templates".into(),
            path_str(&a.templates_dir),
            path_str(&a.out_dir),
            path_str(&a.manifest),
        ],
        SysrootCommand::OptimizeInstallerHap(a) => {
            vec!["optimize-installer-hap".into(), path_str(&a.hap)]
        }
    };
    toolkit::dispatch(raw)
}

fn path_str(p: &PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

fn push_path_opt(raw: &mut Vec<String>, flag: &str, value: Option<PathBuf>) {
    if let Some(v) = value {
        raw.push(flag.to_string());
        raw.push(path_str(&v));
    }
}
