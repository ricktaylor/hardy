use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use hardy_async::{TaskPool, signal::listen_for_cancel};
use tracing::{error, info};

use crate::server::Tcpclv4Server;

mod config;
mod server;

#[cfg(feature = "otel")]
const PKG_NAME: &str = env!("CARGO_PKG_NAME");
const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(feature = "otel")]
fn configure_tracing(log_level: tracing::Level) -> hardy_otel::OtelGuard {
    hardy_otel::init(PKG_NAME, PKG_VERSION, log_level)
}

#[cfg(not(feature = "otel"))]
fn configure_tracing(log_level: tracing::Level) {
    use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};
    let filter = EnvFilter::builder()
        .with_default_directive(
            tracing_subscriber::filter::LevelFilter::from_level(log_level).into(),
        )
        .from_env_lossy();
    // The crate filter `hardy_otel::init` applies, which this build does
    // not link.
    let filter = ["reqwest", "tonic", "tower", "h2", "hyper_util"]
        .iter()
        .fold(filter, |filter, name| {
            filter.add_directive(format!("{name}=off").parse().expect("valid directive"))
        });
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(filter))
        .init();
}

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    // Path to configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let config_file = config::Config::resolve_path(args.config);
    let config = match config::Config::load(Some(config_file.clone())) {
        Ok(config) => config,
        Err(e) => {
            // The log level comes from the configuration, so no subscriber
            // exists yet to report this through.
            eprintln!("{}", error_chain(e.as_ref()));
            return ExitCode::FAILURE;
        }
    };

    #[cfg(feature = "otel")]
    let guard = configure_tracing(config.log_level);
    #[cfg(not(feature = "otel"))]
    configure_tracing(config.log_level);

    info!(
        version = PKG_VERSION,
        path = %config_file.display(),
        "TCPCLv4 server starting"
    );

    // Process policy lives here: the top-level task pool and the wiring of
    // SIGINT/SIGTERM to its cancellation token.
    let tasks = TaskPool::new();
    listen_for_cancel(&tasks);

    let result = match Tcpclv4Server::new(config, tasks) {
        Ok(server) => server.run().await,
        Err(e) => Err(e),
    };
    let code = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!(error = %error_chain(e.as_ref()), "TCPCLv4 server failed");
            ExitCode::FAILURE
        }
    };
    #[cfg(feature = "otel")]
    drop(guard);
    code
}

// The error and each cause its message does not already contain, on one
// line: a `thiserror` variant that prints its source repeats it under
// `{e:#}`.
fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        let message = cause.to_string();
        if !text.contains(&message) {
            text.push_str(": ");
            text.push_str(&message);
        }
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod error_chain_tests {
    use core::fmt::{self, Display, Formatter};

    use super::*;

    // An error whose message repeats its source's, as `#[error("…: {0}")]`
    // on a `#[from]` field does.
    #[derive(Debug)]
    struct Layer(std::io::Error);

    impl Display for Layer {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            write!(f, "failed to bind: {}", self.0)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn error_chain_skips_a_cause_its_message_repeats() {
        let io = std::io::Error::new(std::io::ErrorKind::AddrInUse, "address in use");
        let e = anyhow::Error::new(Layer(io)).context("CLA not created");
        assert_eq!(
            error_chain(e.as_ref()),
            "CLA not created: failed to bind: address in use"
        );
    }
}
