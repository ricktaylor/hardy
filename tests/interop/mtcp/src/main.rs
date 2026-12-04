mod cla;
mod codec;
mod config;
mod connect;
mod listen;

use core::num::NonZeroU64;
use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use clap::Parser;
use hardy_async::{TaskPool, signal::listen_for_cancel, sync::spin::Once};
use hardy_bpa::cla::{ClaAddressType, ClaInit};
use hardy_bpv7::eid::NodeId;
use hardy_proto::client::BpaClient;
use tracing::{debug, error, info, warn};

const PKG_NAME: &str = env!("CARGO_PKG_NAME");
const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let config = config::Config::load(args.config)?;

    {
        use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};
        let filter = EnvFilter::builder()
            .with_default_directive(
                tracing_subscriber::filter::LevelFilter::from_level(config.log_level).into(),
            )
            .from_env_lossy();
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_filter(filter))
            .init();
    }

    info!("{} version {} starting...", PKG_NAME, PKG_VERSION);

    inner_main(config).await.inspect_err(|e| error!("{e:#}"))
}

async fn inner_main(config: config::Config) -> anyhow::Result<()> {
    let init = ClaInit {
        address_type: Some(ClaAddressType::Tcp),
        lane_count: None,
        max_bundle_size: NonZeroU64::new(config.cla.max_bundle_size),
    };
    let cla = Arc::new(cla::Cla::new(config.cla));

    let tasks = TaskPool::new();
    listen_for_cancel(&tasks);

    info!("Connecting to BPA at {}", config.bpa_address);

    let client =
        BpaClient::new(config.bpa_address, tasks.clone()).context("Invalid BPA address")?;

    // `register_cla` returns once the handshake completes; the session then
    // runs on the pool.
    let handle = client
        .register_cla(config.cla_name.clone(), cla.clone(), init)
        .await
        .context("CLA registration failed")?;
    info!(
        "CLA {} registered, node IDs: {:?}",
        config.cla_name,
        handle
            .id()
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
    );

    // `Ok` means this process cancelled the pool; the BPA closing the session
    // or a lost connection leaves the CLA unregistered, so the exit status
    // tells a supervisor to restart the process.
    let result = handle.await;
    tasks.shutdown().await;
    info!("Stopped");

    result.context("CLA session ended")
}
