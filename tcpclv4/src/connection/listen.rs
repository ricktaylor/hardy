use core::{
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
    time::Duration,
};
use std::{io::ErrorKind, net::TcpListener as StdTcpListener, sync::Arc};

use hardy_async::TaskPool;
use tokio::{net::TcpListener, sync::Semaphore, time::sleep};
use tower::{ServiceBuilder, ServiceExt as _, service_fn};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error, info};

use crate::connection::context::ConnectionContext;

// `EMFILE` and `ENFILE` hold across accepts, unlike a per-connection
// error, so retrying at once spins on the same error until a descriptor
// is freed.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_secs(1);

pub struct Listener {
    pub connection_rate_limit: NonZeroU32,
    pub connection_permits: Arc<Semaphore>,
    pub context: ConnectionContext,
}

impl Debug for Listener {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("connection_rate_limit", &self.connection_rate_limit)
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl Listener {
    // The builder leaves the listener bound and non-blocking, as
    // `from_std` requires.
    #[cfg_attr(feature = "instrument", instrument(skip(tasks, listener)))]
    pub async fn listen(self, tasks: Arc<TaskPool>, listener: StdTcpListener) {
        let Ok(listener) = TcpListener::from_std(listener)
            .inspect_err(|e| error!("Failed to register the TCP listener with the runtime: {e:?}"))
        else {
            return;
        };

        match listener.local_addr() {
            Ok(address) => info!("TCP server listening on {address}"),
            Err(_) => info!("TCP server listening"),
        }

        // A service future that borrowed the listener would leave this task's
        // future without a `Send` implementation general enough to spawn.
        let listener = Arc::new(listener);
        let mut service = ServiceBuilder::new()
            .rate_limit(
                u64::from(self.connection_rate_limit.get()),
                Duration::from_secs(1),
            )
            .service(service_fn(move |()| {
                let listener = listener.clone();
                async move { listener.accept().await }
            }));

        let cancel_token = tasks.cancel_token();
        loop {
            let (stream, remote_addr) = match cancel_token
                .run_until_cancelled((&mut service).oneshot(()))
                .await
            {
                None => break,
                Some(Ok(connection)) => connection,
                // Linux reports an error pending on the connection being
                // accepted as an error from `accept(2)` itself: hyper's
                // `is_connection_error` set, and those the accept(2) manual
                // lists for TCP that `ErrorKind` names.
                Some(Err(e))
                    if matches!(
                        e.kind(),
                        ErrorKind::ConnectionRefused
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::ConnectionReset
                            | ErrorKind::NetworkDown
                            | ErrorKind::NetworkUnreachable
                            | ErrorKind::HostUnreachable
                    ) =>
                {
                    debug!(error = %e, "Connection failed before it was accepted");
                    continue;
                }
                Some(Err(e)) => {
                    error!(error = %e, "Failed to accept connection");
                    if cancel_token
                        .run_until_cancelled(sleep(ACCEPT_RETRY_DELAY))
                        .await
                        .is_none()
                    {
                        break;
                    }
                    continue;
                }
            };

            // A permit is held for the length of a session, so at the limit
            // this connection waits here and the rest in the kernel's backlog.
            let Some(permit) = cancel_token
                .run_until_cancelled(self.connection_permits.clone().acquire_owned())
                .await
                .transpose()
                .trace_expect("Connection permit semaphore closed")
            else {
                break;
            };

            debug!(%remote_addr, "New TCP connection");
            // The contact runs in its own task, so a slow one does not delay
            // the next accept.
            let context = self.context.clone();
            hardy_async::spawn!(tasks, "passive_session_task", async move {
                let _permit = permit;
                context.new_contact(stream, remote_addr).await
            });
        }
    }
}
