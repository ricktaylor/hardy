use core::{
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
    time::Duration,
};
use std::{net::TcpListener as StdTcpListener, sync::Arc};

use hardy_async::TaskPool;
use tokio::{net::TcpListener, sync::Semaphore};
use tower::{ServiceBuilder, ServiceExt as _, service_fn};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error, info, warn};

use crate::connection::context::ConnectionContext;

pub struct Listener {
    pub connection_rate_limit: NonZeroU32,
    pub session_permits: Arc<Semaphore>,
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
    // The socket arrives already bound (and non-blocking) from the
    // builder; this task registers it with the runtime and accepts.
    #[cfg_attr(feature = "instrument", instrument(skip(tasks, socket)))]
    pub async fn listen(self, tasks: Arc<TaskPool>, socket: StdTcpListener) {
        let Ok(socket) = TcpListener::from_std(socket)
            .inspect_err(|e| error!("Failed to register the TCP listener with the runtime: {e:?}"))
        else {
            return;
        };

        match socket.local_addr() {
            Ok(address) => info!("TCP server listening on {address}"),
            Err(_) => info!("TCP server listening"),
        }

        // A service future that borrowed the socket would leave this task's
        // future without a `Send` implementation general enough to spawn.
        let socket = Arc::new(socket);
        let mut service = ServiceBuilder::new()
            .rate_limit(
                u64::from(self.connection_rate_limit.get()),
                Duration::from_secs(1),
            )
            .service(service_fn(move |()| {
                let socket = socket.clone();
                async move { socket.accept().await }
            }));

        let cancel_token = tasks.cancel_token();
        loop {
            // A permit is held for the length of a session, so at the cap
            // a further peer waits in the kernel's backlog.
            let permit = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                permit = self.session_permits.clone().acquire_owned() => {
                    permit.trace_expect("Session permit semaphore closed")
                }
            };

            let connection = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                connection = (&mut service).oneshot(()) => connection,
            };

            match connection {
                Ok((stream, remote_addr)) => {
                    debug!(%remote_addr, "New TCP connection");
                    // The contact runs in its own task, so a slow one does
                    // not delay the next accept.
                    let context = self.context.clone();
                    hardy_async::spawn!(tasks, "passive_session_task", async move {
                        let _permit = permit;
                        context.new_contact(stream, remote_addr).await
                    });
                }
                // `EMFILE`, `ENFILE` and `ECONNABORTED` are per-connection
                // errors; the listening socket remains usable.
                Err(e) => warn!("Failed to accept connection: {e}"),
            }
        }
    }
}
