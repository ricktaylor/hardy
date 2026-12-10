use std::{error::Error, path::PathBuf, process::ExitCode};

use clap::Parser;
use hardy_async::TaskPool;
use tracing::{error, info};

use self::{config::Config, server::BpaServer};

mod bpsec;
mod config;
mod error;
mod server;
mod static_routes;

#[cfg(feature = "otel")]
const PKG_NAME: &str = env!("CARGO_PKG_NAME");
const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Use a custom configuration file
    #[arg(short = 'c', long = "config", value_name = "FILE")]
    config_file: Option<PathBuf>,

    /// Upgrade the stores to this build's format, in place, then run
    /// recovery (as --recover-store). An upgrade cannot be undone: back up
    /// the stores first
    #[arg(short = 'u', long = "upgrade-store")]
    upgrade_storage: bool,

    /// Reconcile the metadata store with the bundle store at startup
    #[arg(short = 'r', long = "recover-store")]
    recover_storage: bool,
}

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

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();

    let config_file = Config::resolve_path(args.config_file);
    let config = match Config::load(Some(config_file.clone())) {
        Ok(config) => config,
        Err(e) => {
            // The log level comes from the configuration, so no subscriber
            // exists yet to report this through.
            eprintln!("{}", error_chain(&e));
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
        "BPA server starting"
    );

    let code = match run(args.upgrade_storage, args.recover_storage, config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!(error = %error_chain(e.as_ref()), "BPA server failed");
            ExitCode::FAILURE
        }
    };
    #[cfg(feature = "otel")]
    drop(guard);
    code
}

async fn run(upgrade_storage: bool, recover_storage: bool, config: Config) -> anyhow::Result<()> {
    // Process policy lives here: the top-level task pool and the wiring of
    // SIGINT/SIGTERM to its cancellation token.
    let tasks = TaskPool::new();
    hardy_async::signal::listen_for_cancel(&tasks);

    // An upgrade can remove records for recovery to rebuild from the bundle
    // data, so it always runs recovery.
    let recover_storage = recover_storage || upgrade_storage;
    let server = BpaServer::new(config, tasks, upgrade_storage, recover_storage).await?;
    server.run().await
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
