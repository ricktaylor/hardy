use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use hardy_async::TaskPool;
use hardy_bpv7::ErrorReport;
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

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();

    let config_file = Config::resolve_path(args.config_file);
    let config = match Config::load(Some(config_file.clone())) {
        Ok(config) => config,
        Err(e) => {
            // The log level comes from the configuration, so no subscriber
            // exists yet to report this through.
            eprintln!("{}", ErrorReport(&e));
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
            error!(error = %ErrorReport(e.as_ref()), "BPA server failed");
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
