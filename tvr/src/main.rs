use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use clap::Parser;
use hardy_async::TaskPool;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpv7::{ErrorReport, eid::NodeIdList};
use tracing::{error, info};

use self::contact_plan::{load_at_startup, reload_on_change};

mod config;
mod contact_plan;
mod contacts;
mod cron;
mod duration;
mod parser;
mod scheduler;
mod server;

const PKG_NAME: &str = env!("CARGO_PKG_NAME");
const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser, Debug)]
#[command(author, version, about = "Time-Variant Routing agent for Hardy DTN")]
struct Args {
    /// Path to configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let config = config::Config::load(args.config)?;

    #[cfg(feature = "otel")]
    let _guard = hardy_otel::init(PKG_NAME, PKG_VERSION, config.log_level);

    #[cfg(not(feature = "otel"))]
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

    info!(version = %PKG_VERSION, "TVR agent starting");

    inner_main(config)
        .await
        .inspect_err(|e| error!(error = %ErrorReport(e.as_ref()), "TVR agent failed"))
}

async fn inner_main(config: config::Config) -> anyhow::Result<()> {
    metrics::describe_gauge!(
        "tvr_contacts",
        metrics::Unit::Count,
        "Total managed contacts"
    );
    metrics::describe_gauge!(
        "tvr_active_routes",
        metrics::Unit::Count,
        "Routes currently installed in BPA FIB"
    );
    metrics::describe_gauge!(
        "tvr_timeline_depth",
        metrics::Unit::Count,
        "Pending events in scheduler timeline"
    );
    metrics::describe_counter!(
        "tvr_route_installs",
        metrics::Unit::Count,
        "Total route install operations"
    );
    metrics::describe_counter!(
        "tvr_route_withdrawals",
        metrics::Unit::Count,
        "Total route withdrawal operations"
    );
    metrics::describe_gauge!("tvr_sessions", metrics::Unit::Count, "Active gRPC sessions");
    metrics::describe_counter!(
        "tvr_file_reloads",
        metrics::Unit::Count,
        "Contact plan file reload attempts"
    );

    // The handle works at once; the task starts after registration.
    let (scheduler_handle, scheduler_rx) = scheduler::channel();

    let agent = Arc::new(contacts::TvrAgent::new(
        config.priority,
        scheduler_handle.clone(),
    ));

    info!(grpc.addr = %config.bpa_address, "connecting to the BPA");

    let remote_bpa = hardy_proto::client::RemoteBpa::new(config.bpa_address);

    let node_ids = remote_bpa
        .register_routing_agent(config.agent_name.clone(), agent.clone())
        .await
        .context("RoutingAgent registration failed")?;

    info!(
        agent = %config.agent_name,
        local.node = %NodeIdList(&node_ids),
        "routing agent registered"
    );

    let tasks = TaskPool::new();
    hardy_async::signal::listen_for_cancel(&tasks);

    // The sink exists only once registration has completed.
    {
        let sink = agent.sink().expect("sink should be set after registration");
        scheduler::start(scheduler_rx, sink, &tasks);
    }

    server::start(config.grpc_listen, &agent, &tasks).await;

    if let Some(plan) = &config.contact_plan {
        let source = format!("file:{}", plan.display());
        load_at_startup(plan, &source, config.priority, &scheduler_handle).await;
        if let Some(watch_mode) = config.watch.into() {
            let plan = plan.clone();
            let priority = config.priority;
            let scheduler = scheduler_handle.clone();
            let cancel = tasks.cancel_token().clone();

            info!(path = %plan.display(), "contact plan watched for changes");

            hardy_async::spawn!(tasks, "contact_plan_watcher", async move {
                let watch_path = plan.clone();
                hardy_async::watcher::watch(&watch_path, watch_mode, cancel, move || {
                    let plan = plan.clone();
                    let source = source.clone();
                    let scheduler = scheduler.clone();
                    async move {
                        reload_on_change(&plan, &source, priority, &scheduler).await;
                    }
                })
                .await;
            });
        }
    }

    info!("TVR agent ready");

    tasks.cancel_token().cancelled().await;

    agent.unregister().await;

    tasks.shutdown().await;

    info!("Stopped");

    Ok(())
}
