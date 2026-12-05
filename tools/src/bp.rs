use clap::{Parser, Subcommand};

mod duration;
mod exit;
mod node;
mod ping;
mod send;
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
    /// Send one bundle to a destination endpoint and report its fate
    Send(send::Command),
}

fn main() {
    match Cli::parse().command {
        Commands::Ping(args) => args.exec(),
        Commands::Send(args) => args.exec(),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::Cli;

    // clap's own checks on the derived command: a short flag used twice, a
    // default value its own parser rejects, and the rest.
    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }
}
