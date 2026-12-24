pub mod analyzer;
pub mod aot;
pub mod cli;
pub mod deb;
pub mod device;
pub mod ir;
pub mod manifest;
pub mod probe_tools;
pub mod sha256;
pub mod shell;
pub mod splash;
pub mod toolkit;
pub mod unpacker;

pub fn print_usage() {
    println!("Harmonios unified Rust toolchain (use `harmonios --help` for full CLI usage)");
}
