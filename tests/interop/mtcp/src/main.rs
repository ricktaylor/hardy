mod cla;
mod codec;
mod config;
mod connect;
mod listen;

use core::num::NonZeroU64;

use hardy_async::TaskPool;
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    bpa::BpaRegistration,
    cla::{ClaAddressType, ClaInit},
};
use hardy_bpv7::{
    ErrorReport,
    eid::{NodeId, NodeIdList},
};
use std::sync::Arc;
use tracing::{debug, error, info, warn};

use anyhow::Context;
use clap::Parser;
use std::path::PathBuf;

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

    info!(version = %PKG_VERSION, "MTCP CLA starting");

    inner_main(config)
        .await
        .inspect_err(|e| error!(error = %ErrorReport(e.as_ref()), "MTCP CLA failed"))
}

async fn inner_main(config: config::Config) -> anyhow::Result<()> {
    // The configured inbound framing bound doubles as the declared
    // receive limit (0 = unbounded, declared as no limit).
    let init = ClaInit {
        address_type: Some(ClaAddressType::Tcp),
        lane_count: None,
        max_bundle_size: NonZeroU64::new(config.cla.max_bundle_size),
    };
    let cla = Arc::new(cla::Cla::new(config.cla));

    info!(grpc.addr = %config.bpa_address, "connecting to the BPA");

    let remote_bpa = hardy_proto::client::RemoteBpa::new(config.bpa_address);

    let node_ids = remote_bpa
        .register_cla(config.cla_name.clone(), cla.clone(), None, init)
        .await
        .context("CLA registration failed")?;

    info!(
        cla = %config.cla_name,
        local.node = %NodeIdList(&node_ids),
        "CLA registered"
    );

    let tasks = TaskPool::new();
    hardy_async::signal::listen_for_cancel(&tasks);

    info!("MTCP CLA ready");

    tasks.cancel_token().cancelled().await;

    // Gracefully unregister from the BPA before shutting down
    cla.unregister().await;

    tasks.shutdown().await;

    info!("Stopped");

    Ok(())
}
