//! Command-line interface for fromage-rust.

use clap::{Parser, Subcommand};

/// Build Python wheels from source.
#[derive(Debug, Parser)]
#[command(name = "fromage", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

/// Subcommands are added as pipeline stages land.
#[derive(Debug, Subcommand)]
enum Command {}

fn main() {
    let _cli = Cli::parse();
}
