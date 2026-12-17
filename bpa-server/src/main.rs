use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use hardy_async::TaskPool;
#[cfg(feature = "otel")]
use hardy_otel::LogFormat;
use tracing::{error, info};

use self::{
    config::{Config, config_file},
    server::BpaServer,
};

mod bpsec;
mod config;
mod error;
mod server;
mod static_routes;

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
fn configure_tracing(log_level: tracing::Level, log_format: LogFormat) -> hardy_otel::OtelGuard {
    hardy_otel::init(PKG_NAME, PKG_VERSION, log_level, log_format)
}

#[cfg(not(feature = "otel"))]
fn configure_tracing(log_level: tracing::Level) {
    use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};
    let filter = EnvFilter::builder()
        .with_default_directive(
            tracing_subscriber::filter::LevelFilter::from_level(log_level).into(),
        )
        .from_env_lossy();
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(filter))
        .init();
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let args = Args::parse();

    let config_file = config_file(args.config_file);
    let config = Config::load(Some(config_file.clone()))?;
    #[cfg(feature = "otel")]
    let _guard = configure_tracing(config.log_level, config.log_format);
    #[cfg(not(feature = "otel"))]
    configure_tracing(config.log_level);

    info!("{} version {} starting...", PKG_NAME, PKG_VERSION);
    info!(config_file = %config_file.display(), "loaded configuration");

    // Process policy lives here: the top-level task pool and the wiring of
    // SIGINT/SIGTERM to its cancellation token.
    let tasks = TaskPool::new();
    hardy_async::signal::listen_for_cancel(&tasks);

    // An upgrade can remove records for recovery to rebuild from the bundle
    // data, so it always runs recovery.
    let recover_storage = args.recover_storage || args.upgrade_storage;
    let outcome = async {
        let server = BpaServer::new(config, tasks, args.upgrade_storage, recover_storage).await?;
        server.run().await
    }
    .await;
    // The error goes through tracing so that a `json` log stays one record
    // per line; an error returned from `main` prints as plain text.
    if let Err(e) = outcome {
        error!("{e:#}");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}
