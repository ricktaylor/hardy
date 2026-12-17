use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use hardy_async::{TaskPool, signal::listen_for_cancel};
#[cfg(feature = "otel")]
use hardy_otel::LogFormat;
use tracing::{error, info};

use crate::{
    config::{Config, config_file},
    server::Tcpclv4Server,
};

mod config;
mod server;

const PKG_NAME: &str = env!("CARGO_PKG_NAME");
const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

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

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    // Path to configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let args = Args::parse();
    let config_file = config_file(args.config);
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
    listen_for_cancel(&tasks);

    let outcome = async { Tcpclv4Server::new(config, tasks)?.run().await }.await;
    // The error goes through tracing so that a `json` log stays one record
    // per line; an error returned from `main` prints as plain text.
    if let Err(e) = outcome {
        error!("{e:#}");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}
