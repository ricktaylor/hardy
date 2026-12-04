extern crate alloc;

use clap::{Parser, Subcommand};

mod duration;
mod node;
mod ping;
mod verbosity;

/// Bundle Protocol diagnostic and testing tools.
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Send ping bundles and measure round-trip time
    Ping(ping::Command),
}

fn main() {
    match Cli::parse().command {
        Commands::Ping(args) => args.exec(),
    }
}
