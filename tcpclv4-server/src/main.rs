use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use hardy_async::{TaskPool, signal::listen_for_cancel};
use hardy_bpv7::ErrorReport;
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
    use std::env::var;

    use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};
    // The `SUPPRESSED_CRATES` list of `hardy-otel`, which this build does not
    // link. It comes before `RUST_LOG`, so a target that `RUST_LOG` names
    // keeps the level given there.
    let suppressed = [
        "reqwest",
        "tonic",
        "tower",
        "h2",
        "hyper_util",
        "opentelemetry_otlp",
        "opentelemetry_sdk",
    ]
    .map(|name| format!("{name}=off"))
    .join(",");
    let env = var(EnvFilter::DEFAULT_ENV).unwrap_or_default();
    let filter = EnvFilter::builder().parse_lossy(format!("{log_level},{suppressed},{env}"));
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
            eprintln!("{}", ErrorReport(e.as_ref()));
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
            error!(error = %ErrorReport(e.as_ref()), "TCPCLv4 server failed");
            ExitCode::FAILURE
        }
    };
    #[cfg(feature = "otel")]
    drop(guard);
    code
}
