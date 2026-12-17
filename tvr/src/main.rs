use std::{path::PathBuf, process::ExitCode, sync::Arc};

use clap::Parser;
use hardy_async::TaskPool;
use hardy_bpa::bpa::BpaRegistration;
use tracing::{error, info};

use self::{
    config::{Config, config_file},
    contact_plan::{load_at_startup, reload_on_change},
};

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
async fn main() -> anyhow::Result<ExitCode> {
    let args = Args::parse();
    let config_file = config_file(args.config);
    let config = Config::load(Some(config_file.clone()))?;

    #[cfg(feature = "otel")]
    let _guard = hardy_otel::init(PKG_NAME, PKG_VERSION, config.log_level, config.log_format);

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

    info!("{} version {} starting...", PKG_NAME, PKG_VERSION);
    info!(config_file = %config_file.display(), "loaded configuration");

    // The error goes through tracing so that a `json` log stays one record
    // per line; an error returned from `main` prints as plain text.
    if let Err(e) = inner_main(config).await {
        error!("{e:#}");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

async fn inner_main(config: Config) -> anyhow::Result<()> {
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

    info!("Connecting to BPA at {}", config.bpa_address);

    let remote_bpa = hardy_proto::client::RemoteBpa::new(config.bpa_address);

    let node_ids = remote_bpa
        .register_routing_agent(config.agent_name.clone(), agent.clone())
        .await
        .map_err(|e| anyhow::anyhow!("RoutingAgent registration failed: {e}"))?;

    info!(
        "Routing agent '{}' registered, node IDs: {:?}",
        config.agent_name,
        node_ids.iter().map(|n| n.to_string()).collect::<Vec<_>>()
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

            info!(
                "Watching contact plan file '{}' for changes",
                plan.display()
            );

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

    info!("Started successfully");

    tasks.cancel_token().cancelled().await;

    agent.unregister().await;

    tasks.shutdown().await;

    info!("Stopped");

    Ok(())
}
