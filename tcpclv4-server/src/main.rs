use std::{error::Error, path::PathBuf, process::ExitCode};

use clap::Parser;
use hardy_async::{TaskPool, signal::listen_for_cancel};
use tracing::{error, info};

use self::{config::Config, server::Tcpclv4Server};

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
    // The `SUPPRESSED_CRATES` list of `hardy-otel`, which this build does not
    // link.
    let filter = [
        "reqwest",
        "tonic",
        "tower",
        "h2",
        "hyper_util",
        "opentelemetry_otlp",
        "opentelemetry_sdk",
    ]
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
    let config_file = Config::resolve_path(args.config);
    let config = match Config::load(Some(config_file.clone())) {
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

/// Formats `e` and each cause whose message `e` does not already contain, on
/// one line.
///
/// A `thiserror` variant whose message prints its source repeats it under
/// `{e:#}`.
fn error_chain(e: &(dyn Error + 'static)) -> String {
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
mod tests {
    use core::fmt::{self, Display, Formatter};
    use std::{
        error,
        io::{self, ErrorKind},
    };

    use super::*;

    // An error whose message repeats its source's, as `#[error("…: {0}")]`
    // on a `#[from]` field does.
    #[derive(Debug)]
    struct BindError(io::Error);

    impl Display for BindError {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            write!(f, "failed to bind: {}", self.0)
        }
    }

    impl error::Error for BindError {
        fn source(&self) -> Option<&(dyn error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn error_chain_skips_a_cause_its_message_repeats() {
        let cause = io::Error::new(ErrorKind::AddrInUse, "address in use");
        let e = anyhow::Error::new(BindError(cause)).context("CLA not created");
        assert_eq!(
            error_chain(e.as_ref()),
            "CLA not created: failed to bind: address in use"
        );
    }
}
