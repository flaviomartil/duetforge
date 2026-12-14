//! `duetforge-cli` — `client` compatible owner client binary.
//! Same subcommands, flags and exit codes as the reference implementation.

use clap::Parser;
use duetforge_cli::{dispatch_compat, CompatCli};

fn main() {
    let cli = CompatCli::parse();
    std::process::exit(dispatch_compat(cli));
}
