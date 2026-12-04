use hardy_bpa::bpa::BpaRegistration;

use super::*;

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

async fn exec_async(args: &Command) -> anyhow::Result<ExitCode> {
    if !args.quiet {
        eprintln!("Pinging {} from {}", args.destination, args.source);
    }

    let node = args
        .node
        .start(
            args.source.node().clone(),
            args.peer,
            &args.destination,
            args.destination.node(),
        )
        .await?;

    let result = run_ping(args, node.bpa()).await;
    node.shutdown().await;
    result
}

async fn run_ping(args: &Command, bpa: &hardy_bpa::bpa::Bpa) -> anyhow::Result<ExitCode> {
    let tasks = hardy_async::TaskPool::new();
    hardy_async::signal::listen_for_cancel(&tasks);

    let service = alloc::sync::Arc::new(service::Service::new(args));

    // Set by the deadline task alone, so an expired deadline can be told apart
    // from an operator's Ctrl+C when choosing the exit code — both cancel the
    // same token, but only the former is a failure.
    let timed_out = alloc::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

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
            if tokio::time::timeout(t, cancel.cancelled()).await.is_err() {
                timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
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
    let truncated = timed_out.load(std::sync::atomic::Ordering::Relaxed)
        && args.count.is_some_and(|count| stats.received < count);

    if stats.received > 0 && !truncated {
        Ok(ExitCode::Success)
    } else {
        Ok(ExitCode::NoResponse)
    }
}

async fn exec_inner(
    args: &Command,
    bpa: &dyn BpaRegistration,
    cancel_token: &tokio_util::sync::CancellationToken,
    service: alloc::sync::Arc<service::Service>,
) -> anyhow::Result<()> {
    bpa.register_service(args.source.service().clone(), service.clone())
        .await
        .map_err(|e| anyhow::anyhow!("Failed to register as {}: {e}", args.source))?;

    for seq_no in 0..args.count.unwrap_or(u32::MAX) {
        service.send(args, seq_no).await?;

        if tokio::time::timeout(args.interval, cancel_token.cancelled())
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
        if tokio::time::timeout(wait_time, service.wait_for_responses(cancel_token))
            .await
            .is_err()
            && !args.quiet
        {
            eprintln!("Timeout waiting for responses");
        }
    }
    Ok(())
}

pub fn exec(args: Command) -> ! {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Failed to build tokio runtime: {e}");
            std::process::exit(ExitCode::Error as i32);
        }
    };

    match runtime.block_on(exec_async(&args)) {
        Ok(exit_code) => std::process::exit(exit_code as i32),
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(ExitCode::Error as i32);
        }
    }
}
