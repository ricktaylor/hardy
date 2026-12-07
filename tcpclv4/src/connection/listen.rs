use core::{
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
    time::Duration,
};
use std::{net::TcpListener as StdTcpListener, sync::Arc};

use hardy_async::TaskPool;
// Aliased beside tokio's `TcpListener`, which the service accepts from.
use tokio::{net::TcpListener, sync::Semaphore};
use tower::{Service as _, ServiceBuilder, ServiceExt as _, service_fn};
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

        let socket = Arc::new(socket);
        let mut accept = ServiceBuilder::new()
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
            // Held until the session ends. At the limit nothing is accepted,
            // so further peers wait in the kernel's backlog instead of each
            // holding a task, a socket and a reassembly buffer.
            let permit = tokio::select! {
                permit = self.session_permits.clone().acquire_owned() => {
                    permit.trace_expect("Session permit semaphore closed")
                }
                _ = cancel_token.cancelled() => break,
            };

            let accepted = tokio::select! {
                r = async { accept.ready().await?.call(()).await } => r,
                _ = cancel_token.cancelled() => break,
            };

            match accepted {
                Ok((stream, remote_addr)) => {
                    debug!(%remote_addr, "New TCP connection");
                    // Spawned at once, so one slow contact does not block the
                    // accept loop.
                    let context = self.context.clone();
                    hardy_async::spawn!(tasks, "passive_session_task", async move {
                        let _permit = permit;
                        context.new_contact(stream, remote_addr).await
                    });
                }
                // EMFILE, ENFILE and ECONNABORTED are per-connection: the
                // listening socket remains usable, so the next accept is tried.
                Err(e) => warn!("Failed to accept connection: {e}"),
            }
        }
    }
}
