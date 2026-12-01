//! osflux: the OSflux command line.

mod cli;
mod commands;
mod legacy;

use clap::Parser;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if legacy::is_legacy_command(&args) {
        legacy::run(args);
        return;
    }

    // clap prints help and exits 0, or prints the mistake and exits 2.
    let cli = cli::Cli::parse();
    std::process::exit(commands::run(cli));
}
