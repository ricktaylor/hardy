use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use clap::Parser;
use hardy_async::TaskPool;
use tracing::{error, info};

mod config;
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

    info!("{} version {} starting...", PKG_NAME, PKG_VERSION);

    inner_main(config).await.inspect_err(|e| error!("{e:#}"))
}

async fn inner_main(config: config::Config) -> anyhow::Result<()> {
    // Describe metrics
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

    // The scheduler handle is usable at once; its task starts once the
    // registration has supplied the sink.
    let (scheduler_handle, scheduler_rx) = scheduler::channel();

    // Create the routing agent
    let agent = Arc::new(contacts::TvrAgent::new(
        config.priority,
        scheduler_handle.clone(),
    ));

    let tasks = TaskPool::new();
    hardy_async::signal::listen_for_cancel(&tasks);

    // Connect to BPA and register as a RoutingAgent
    info!("Connecting to BPA at {}", config.bpa_address);

    let client = hardy_proto::client::BpaClient::new(config.bpa_address, tasks.clone())
        .context("Invalid BPA address")?;

    // Registration returns once the handshake completes, so the sink is
    // stored and the node ids are known before the scheduler starts. The
    // session runs on the pool; there is no automatic re-registration, a
    // supervisor restarts the process.
    let handle = client
        .register_routing_agent(config.agent_name.clone(), agent.clone())
        .await
        .context("RoutingAgent registration failed")?;
    info!(
        "Routing agent '{}' registered, node IDs: {:?}",
        config.agent_name,
        handle
            .id()
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
    );

    // The sink is set, so the scheduler task can start.
    {
        let sink = agent
            .sink()
            .expect("the sink is set once registration completes");
        scheduler::start(scheduler_rx, sink, &tasks);
    }

    // Start TVR gRPC session server
    let mut serve_failure_rx = server::start(config.grpc_listen, &agent, &tasks)?;

    // Load contact plan file if configured
    if let Some(contact_plan) = &config.contact_plan {
        info!("Loading contact plan from '{}'", contact_plan.display());
        match parser::load_contacts(
            contact_plan,
            false,
            !matches!(config.watch, config::WatchConfig::None),
        )
        .await
        {
            Ok(contacts) => {
                let source = format!("file:{}", contact_plan.display());
                if let Some(result) = scheduler_handle
                    .replace_contacts(&source, contacts, config.priority)
                    .await
                {
                    info!(
                        "Loaded contact plan: {} added, {} active",
                        result.added,
                        result.added - result.removed, // all new on first load
                    );
                }
            }
            Err(e) => {
                error!("Failed to load contact plan: {e:#}");
            }
        }
        if let Some(watch_mode) = config.watch.into() {
            let contact_plan = contact_plan.clone();
            let source = format!("file:{}", contact_plan.display());
            let priority = config.priority;
            let scheduler = scheduler_handle.clone();
            let cancel = tasks.cancel_token().clone();

            info!(
                "Watching contact plan file '{}' for changes",
                contact_plan.display()
            );

            hardy_async::spawn!(tasks, "contact_plan_watcher", async move {
                let watch_path = contact_plan.clone();
                hardy_async::watcher::watch(&watch_path, watch_mode, cancel, move || {
                    let contact_plan = contact_plan.clone();
                    let source = source.clone();
                    let scheduler = scheduler.clone();
                    async move {
                        if !contact_plan.exists() {
                            info!("Contact plan file removed, withdrawing all contacts");
                            scheduler.withdraw_all(&source).await;
                            return;
                        }

                        info!("Reloading contact plan from '{}'", contact_plan.display());
                        match parser::load_contacts(&contact_plan, true, true).await {
                            Ok(contacts) => {
                                if let Some(result) = scheduler
                                    .replace_contacts(&source, contacts, priority)
                                    .await
                                {
                                    info!(
                                        "Contact plan reloaded: {} added, {} removed, {} unchanged",
                                        result.added, result.removed, result.unchanged
                                    );
                                }
                                metrics::counter!("tvr_file_reloads", "outcome" => "success")
                                    .increment(1);
                            }
                            Err(e) => {
                                error!("Failed to reload contact plan: {e:#}");
                                metrics::counter!("tvr_file_reloads", "outcome" => "error")
                                    .increment(1);
                            }
                        }
                    }
                })
                .await;
            });
        }
    }

    info!("Started successfully");

    // Whichever ends first decides the exit: the routing session or the
    // gRPC server. The session resolves on every ending, `Ok` only for
    // one this process asked for: the signal path (SIGINT/SIGTERM cancel
    // the pool, which ends the session). The BPA closing the session or a
    // lost connection is an error: the routes are withdrawn with the
    // session and nothing here re-installs them, so the exit code tells a
    // supervisor to restart the process. The stream teardown is the
    // unregistration: the BPA withdraws this agent's routes on it. A serve
    // failure is an error for the same reason: the control plane is gone
    // and nothing restarts it. A serve task that ends cleanly drops its
    // sender, which only disables that branch, so the session still
    // decides the exit.
    let result = tokio::select! {
        result = handle.join() => result.context("Routing session ended"),
        Ok(e) = &mut serve_failure_rx => Err(e),
    };
    tasks.shutdown().await;
    info!("Stopped");

    result
}
