use crate::toolkit;
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CacheArgs {
    #[command(subcommand)]
    pub command: CacheCommand,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum CacheCommand {
    /// Print dyld_shared_cache metadata as JSON
    Info(CacheInfoArgs),
    /// Read raw bytes from a cache VM address to a file
    Read(CacheReadArgs),
    /// Resolve an exported symbol address in a cache library
    Symbol(CacheSymbolArgs),
    /// Inspect pointer values at a cache VM address
    Pointers(CachePointersArgs),
    /// Disassemble instructions at a cache VM address
    Disassemble(CacheDisassembleArgs),
    /// Translate a cache or runtime address into image/section info
    Address(CacheAddressArgs),
    /// Inspect an ObjC class reference at a cache VM address
    ObjcClass(CacheObjcClassArgs),
    /// Inspect an ObjC selector stub at a cache VM address
    Selector(CacheSelectorArgs),
    /// Pack a dyld_shared_cache into an AOT shared library (or audit with --audit-full)
    Pack(PackCacheArgs),
    /// Pack dyld_shared_cache data segments into cache-data.pack
    PackData(PackCacheDataArgs),
    /// Pack a cache overlay package
    PackOverlay(PackCacheOverlayArgs),
    /// Build the standard libhm_ioscache.so using built-in demand overrides
    BuildStandard(BuildStandardIoscacheArgs),
    /// Verify a relinked cache ELF against its package.json manifest
    VerifyRelinked(VerifyRelinkedCacheArgs),
    /// Pack or verify ObjC trampoline pools from a dylib
    PackTrampolines(PackObjcTrampolinesArgs),
    /// Dump backboard headers from cache + IPSW
    DumpBackboardHeaders(DumpBackboardHeadersArgs),
    /// Audit libsystem shim patches against a packed cache manifest
    AuditLibsystemShim(AuditLibsystemShimArgs),
    /// Derive dyld_shared_cache demand from an app executable
    DeriveDemand(DeriveDemandArgs),
    /// Resolve QuartzCore WindowServer patch offsets from a cache
    ResolveQuartzcorePatches(ResolveQuartzcorePatchesArgs),
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CacheInfoArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CacheReadArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Virtual memory address (decimal or 0x-prefixed hex)
    #[arg(value_name = "VM_ADDRESS")]
    pub address: String,
    /// Number of bytes to read (decimal or 0x-prefixed hex)
    #[arg(value_name = "SIZE")]
    pub size: String,
    /// Output file path
    #[arg(value_name = "OUTPUT_FILE")]
    pub output: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CacheSymbolArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Library install path or name inside the cache
    #[arg(value_name = "LIBRARY")]
    pub library: String,
    /// Symbol name to look up
    #[arg(value_name = "SYMBOL")]
    pub symbol: String,
    /// Symbol kind: code (default), objc, or swift
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CachePointersArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Virtual memory address (decimal or 0x-prefixed hex)
    #[arg(value_name = "VM_ADDRESS")]
    pub address: String,
    /// Number of pointers to inspect (default: 1)
    #[arg(long, value_name = "N")]
    pub count: Option<usize>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CacheDisassembleArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Virtual memory address (decimal or 0x-prefixed hex)
    #[arg(value_name = "VM_ADDRESS")]
    pub address: String,
    /// Number of bytes to disassemble (default: 256)
    #[arg(long, value_name = "BYTES")]
    pub size: Option<String>,
    /// Output directory for temporary disassembly artifacts
    #[arg(long, value_name = "DIR")]
    pub output: Option<PathBuf>,
    /// Path to LLVM bin directory
    #[arg(long, value_name = "DIR")]
    pub llvm: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CacheAddressArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Cache or runtime address (decimal or 0x-prefixed hex)
    #[arg(value_name = "ADDRESS")]
    pub address: String,
    /// Runtime cache base address (decimal or 0x-prefixed hex)
    #[arg(long, value_name = "BASE")]
    pub runtime_base: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CacheObjcClassArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Classref virtual memory address
    #[arg(value_name = "CLASSREF_VM_ADDRESS")]
    pub address: String,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CacheSelectorArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Selector stub virtual memory address
    #[arg(value_name = "STUB_VM_ADDRESS")]
    pub address: String,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PackCacheArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Output directory (required unless --audit-full is set)
    #[arg(value_name = "OUTPUT_DIR", required_unless_present = "audit_full")]
    pub output_dir: Option<PathBuf>,
    /// Path to demand/pages JSON config
    #[arg(long, value_name = "CONFIG")]
    pub pages: Option<PathBuf>,
    /// Path to clang executable
    #[arg(long, value_name = "PATH")]
    pub clang: Option<PathBuf>,
    /// Output ELF SONAME (default: libhm_ioscache.so)
    #[arg(long, value_name = "NAME")]
    pub soname: Option<String>,
    /// PAC handling mode: strip (default) or none
    #[arg(long, value_name = "MODE")]
    pub pac: Option<String>,
    /// Include full cache images
    #[arg(long)]
    pub full: bool,
    /// Audit full cache images without packing
    #[arg(long)]
    pub audit_full: bool,
    /// Enable shared-text AOT layout
    #[arg(long)]
    pub shared_text: bool,
    /// Shared-text stub mode: safe, fast, or reg:<N>
    #[arg(long, value_name = "MODE")]
    pub shared_text_mode: Option<String>,
    /// Shared-text x18 TLS offset (e.g. 0xff0)
    #[arg(long, value_name = "OFFSET")]
    pub shared_text_x18_offset: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PackCacheDataArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Output cache-data.pack path
    #[arg(value_name = "OUTPUT_FILE")]
    pub output: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PackCacheOverlayArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildStandardIoscacheArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
    /// Enable shared-text AOT layout
    #[arg(long)]
    pub shared_text: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct VerifyRelinkedCacheArgs {
    /// Path to relinked cache ELF
    #[arg(value_name = "ELF")]
    pub elf: PathBuf,
    /// Path to package.json manifest
    #[arg(value_name = "PACKAGE_JSON")]
    pub package_json: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct PackObjcTrampolinesArgs {
    /// Path to libobjc dylib
    #[arg(value_name = "DYLIB")]
    pub dylib: PathBuf,
    /// Output directory (required unless --verify-elf is set)
    #[arg(value_name = "OUTPUT_DIR", required_unless_present = "verify_elf")]
    pub output_dir: Option<PathBuf>,
    /// Number of trampoline pools (default: 8)
    #[arg(long, value_name = "N")]
    pub pools: Option<usize>,
    /// Verify an existing trampoline ELF instead of packing
    #[arg(long, value_name = "ELF")]
    pub verify_elf: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct DumpBackboardHeadersArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
    /// Path to IPSW archive
    #[arg(long, value_name = "PATH")]
    pub ipsw: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AuditLibsystemShimArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Path to package.json manifest
    #[arg(value_name = "PACKAGE_JSON")]
    pub package_json: PathBuf,
    /// Output directory
    #[arg(value_name = "OUTPUT_DIR")]
    pub output_dir: PathBuf,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct DeriveDemandArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Path to target Mach-O executable
    #[arg(value_name = "EXECUTABLE")]
    pub executable: PathBuf,
    /// Optional overrides JSON path
    #[arg(long, value_name = "PATH")]
    pub overrides: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ResolveQuartzcorePatchesArgs {
    /// Path to primary dyld_shared_cache file
    #[arg(value_name = "CACHE")]
    pub cache: PathBuf,
    /// Optional Cryptex DMG path
    #[arg(long, value_name = "PATH")]
    pub cryptex_dmg: Option<PathBuf>,
}

pub fn run(cmd: CacheCommand) -> Result<(), String> {
    let raw = match cmd {
        CacheCommand::Info(a) => vec!["cache-info".into(), path_str(&a.cache)],
        CacheCommand::Read(a) => vec![
            "cache-read".into(),
            path_str(&a.cache),
            a.address,
            a.size,
            path_str(&a.output),
        ],
        CacheCommand::Symbol(a) => {
            let mut v = vec![
                "cache-symbol".into(),
                path_str(&a.cache),
                a.library,
                a.symbol,
            ];
            push_opt(&mut v, "--kind", a.kind);
            v
        }
        CacheCommand::Pointers(a) => {
            let mut v = vec!["cache-pointers".into(), path_str(&a.cache), a.address];
            if let Some(count) = a.count {
                v.push("--count".into());
                v.push(count.to_string());
            }
            v
        }
        CacheCommand::Disassemble(a) => {
            let mut v = vec!["cache-disassemble".into(), path_str(&a.cache), a.address];
            push_opt(&mut v, "--size", a.size);
            push_path_opt(&mut v, "--output", a.output);
            push_path_opt(&mut v, "--llvm", a.llvm);
            v
        }
        CacheCommand::Address(a) => {
            let mut v = vec!["cache-address".into(), path_str(&a.cache), a.address];
            push_opt(&mut v, "--runtime-base", a.runtime_base);
            v
        }
        CacheCommand::ObjcClass(a) => {
            vec!["cache-objc-class".into(), path_str(&a.cache), a.address]
        }
        CacheCommand::Selector(a) => {
            vec!["cache-selector".into(), path_str(&a.cache), a.address]
        }
        CacheCommand::Pack(a) => {
            let mut v = vec!["pack-cache".into(), path_str(&a.cache)];
            if let Some(out) = a.output_dir {
                v.push(path_str(&out));
            }
            push_path_opt(&mut v, "--pages", a.pages);
            push_path_opt(&mut v, "--clang", a.clang);
            push_opt(&mut v, "--soname", a.soname);
            push_opt(&mut v, "--pac", a.pac);
            if a.full {
                v.push("--full".into());
            }
            if a.audit_full {
                v.push("--audit-full".into());
            }
            if a.shared_text {
                v.push("--shared-text".into());
            }
            push_opt(&mut v, "--shared-text-mode", a.shared_text_mode);
            push_opt(&mut v, "--shared-text-x18-offset", a.shared_text_x18_offset);
            v
        }
        CacheCommand::PackData(a) => {
            vec![
                "pack-cache-data".into(),
                path_str(&a.cache),
                path_str(&a.output),
            ]
        }
        CacheCommand::PackOverlay(a) => {
            vec![
                "pack-cache-overlay".into(),
                path_str(&a.cache),
                path_str(&a.output_dir),
            ]
        }
        CacheCommand::BuildStandard(a) => {
            let mut v = vec![
                "build-standard-ioscache".into(),
                path_str(&a.cache),
                path_str(&a.output_dir),
            ];
            if a.shared_text {
                v.push("--shared-text".into());
            }
            v
        }
        CacheCommand::VerifyRelinked(a) => vec![
            "verify-relinked-cache".into(),
            path_str(&a.elf),
            path_str(&a.package_json),
        ],
        CacheCommand::PackTrampolines(a) => {
            let mut v = vec!["pack-objc-trampolines".into(), path_str(&a.dylib)];
            if let Some(out) = a.output_dir {
                v.push(path_str(&out));
            }
            if let Some(pools) = a.pools {
                v.push("--pools".into());
                v.push(pools.to_string());
            }
            push_path_opt(&mut v, "--verify-elf", a.verify_elf);
            v
        }
        CacheCommand::DumpBackboardHeaders(a) => vec![
            "dump-backboard-headers".into(),
            path_str(&a.cache),
            path_str(&a.output_dir),
            "--ipsw".into(),
            path_str(&a.ipsw),
        ],
        CacheCommand::AuditLibsystemShim(a) => vec![
            "audit-libsystem-shim".into(),
            path_str(&a.cache),
            path_str(&a.package_json),
            path_str(&a.output_dir),
        ],
        CacheCommand::DeriveDemand(a) => {
            let mut v = vec![
                "derive-demand".into(),
                path_str(&a.cache),
                path_str(&a.executable),
            ];
            push_path_opt(&mut v, "--overrides", a.overrides);
            v
        }
        CacheCommand::ResolveQuartzcorePatches(a) => {
            let mut v = vec!["resolve-quartzcore-patches".into(), path_str(&a.cache)];
            push_path_opt(&mut v, "--cryptex-dmg", a.cryptex_dmg);
            v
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
