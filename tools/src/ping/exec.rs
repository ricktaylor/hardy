use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::anyhow;
use hardy_async::{TaskPool, signal::listen_for_cancel};
use hardy_bpa::{
    bpa::{Bpa, BpaRegistration},
    lanes::Lanes,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{Command, service};
use crate::{duration::format_duration, exit::Code, node::Transport};

// Exit codes matching Linux/BSD ping conventions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    // At least one response was received
    Success = 0,
    // No responses received (100% packet loss)
    NoResponse = 1,
    // Other error (connection failure, invalid arguments, etc.)
    Error = 2,
}

impl From<ExitCode> for i32 {
    fn from(code: ExitCode) -> Self {
        code as Self
    }
}

impl Code for ExitCode {
    const ERROR: Self = Self::Error;
}

pub async fn exec_async(args: &Command, transport: &Transport) -> anyhow::Result<ExitCode> {
    if !args.quiet {
        eprintln!("Pinging {} from {}", args.destination, args.source);
    }

    let node = args
        .node
        .start(args.source.node(), transport, &args.destination)
        .await?;

    let result = run_ping(args, node.bpa()).await;
    node.shutdown().await;
    result
}

async fn run_ping(args: &Command, bpa: &Bpa) -> anyhow::Result<ExitCode> {
    let tasks = TaskPool::new();
    listen_for_cancel(&tasks);

    let service = Arc::new(service::Service::new(args));

    // Set by the deadline task alone, so an expired deadline can be told apart
    // from an operator's Ctrl+C when choosing the exit code — both cancel the
    // same token, but only the former is a failure.
    let timed_out = Arc::new(AtomicBool::new(false));

    // A session deadline is a scheduled Ctrl+C, so drive it through the same
    // cancellation token the session already observes. Racing the session future
    // against a sleep would instead drop it wherever it was suspended, leaving a
    // bundle on the wire but never recorded. Waiting on the token rather than
    // sleeping bare also lets this task exit as soon as the pool shuts down
    // after a normal run.
    if let Some(t) = args.timeout {
        let cancel = tasks.cancel_token().clone();
        let timed_out = timed_out.clone();
        hardy_async::spawn!(tasks, "ping_deadline", async move {
            if timeout(t, cancel.cancelled()).await.is_err() {
                timed_out.store(true, Ordering::Relaxed);
                cancel.cancel();
            }
        });
    }

    exec_inner(args, bpa, tasks.cancel_token(), service.clone()).await?;

    let stats = service.statistics();
    service.print_summary(&stats);
    tasks.shutdown().await;

    // iputils `ping -c N -w D` exits 1 when the deadline arrives having received
    // fewer than N replies, so a run the deadline truncated is a failure even
    // when everything it managed to send was answered.
    let truncated =
        timed_out.load(Ordering::Relaxed) && args.count.is_some_and(|count| stats.received < count);

    if stats.received > 0 && !truncated {
        Ok(ExitCode::Success)
    } else {
        Ok(ExitCode::NoResponse)
    }
}

async fn exec_inner(
    args: &Command,
    bpa: &dyn BpaRegistration,
    cancel_token: &CancellationToken,
    service: Arc<service::Service>,
) -> anyhow::Result<()> {
    bpa.register_service(
        args.source.service().clone(),
        service.clone(),
        Lanes::Serial,
    )
    .await
    .map_err(|e| anyhow!("Failed to register as {}: {e}", args.source))?;

    for seq_no in 0..args.count.unwrap_or(u32::MAX) {
        service.send(args, seq_no).await?;

        if timeout(args.interval, cancel_token.cancelled())
            .await
            .is_ok()
        {
            // Cancelled
            break;
        }
    }

    // Wait for responses after sending all pings
    // Default wait time is one interval if not explicitly specified
    if !cancel_token.is_cancelled() && args.count.is_some() {
        let wait_time = args.wait.unwrap_or(args.interval);

        if !args.quiet {
            eprintln!(
                "Waiting up to {} for responses...",
                format_duration(wait_time)
            );
        }
        if timeout(wait_time, service.wait_for_responses(cancel_token))
            .await
            .is_err()
            && !args.quiet
        {
            eprintln!("Timeout waiting for responses");
        }
    }
    Ok(())
}
