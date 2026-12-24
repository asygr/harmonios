use clap::Parser;
use harmonios_converter::cli::{self, Cli};

fn main() {
    let cli = Cli::parse();
    if let Err(e) = cli::run(cli) {
        eprintln!("\nError: {e}");
        std::process::exit(1);
    }
}
