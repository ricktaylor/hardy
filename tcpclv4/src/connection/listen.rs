use std::{
    fmt::{self, Debug, Formatter},
    io,
    net::SocketAddr,
    num::NonZeroU32,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use hardy_async::TaskPool;
use tokio::net::{self, TcpStream};
use tower::{Service, ServiceBuilder, ServiceExt as _};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error, info, warn};

use crate::connection::context::ConnectionContext;

struct ListenerService {
    listener: net::TcpListener,
    ready: Option<(TcpStream, SocketAddr)>,
}

impl ListenerService {
    fn new(listener: net::TcpListener) -> Self {
        Self {
            listener,
            ready: None,
        }
    }
}

impl Service<()> for ListenerService {
    type Response = (TcpStream, SocketAddr);
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.listener.poll_accept(cx).map_ok(|(s, a)| {
            self.ready = Some((s, a));
        })
    }

    fn call(&mut self, _: ()) -> Self::Future {
        let (s, a) = self.ready.take().trace_expect("poll_ready not called");
        Box::pin(async move { Ok((s, a)) })
    }
}

pub struct Listener {
    pub connection_rate_limit: NonZeroU32,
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
    // The builder binds the socket and sets it non-blocking, as `from_std`
    // requires.
    #[cfg_attr(feature = "instrument", instrument(skip(tasks, listener)))]
    pub async fn listen(self, tasks: Arc<TaskPool>, listener: std::net::TcpListener) {
        let Ok(listener) = net::TcpListener::from_std(listener)
            .inspect_err(|e| error!("Failed to register the TCP listener with the runtime: {e:?}"))
        else {
            return;
        };

        match listener.local_addr() {
            Ok(address) => info!("TCP server listening on {address}"),
            Err(_) => info!("TCP server listening"),
        }

        let mut service = ServiceBuilder::new()
            .rate_limit(
                u64::from(self.connection_rate_limit.get()),
                Duration::from_secs(1),
            )
            .service(ListenerService::new(listener));

        loop {
            tokio::select! {
                r = service.ready() => match r {
                    Ok(_) => {
                        match service.call(()).await {
                            Ok((stream,remote_addr)) => {
                                debug!(%remote_addr, "New TCP connection");
                                // The contact runs on its own task, so a slow
                                // handshake does not block the accept loop.
                                let context = self.context.clone();
                                hardy_async::spawn!(tasks, "passive_session_task", async move {
                                    context.new_contact(stream, remote_addr).await
                                });
                            }
                            Err(e) => warn!("Failed to accept connection: {e}")
                        }
                    }
                    Err(e) => {
                        warn!("Listener closed: {e}");
                        break;
                    }
                },
                _ = tasks.cancel_token().cancelled() => {
                    break;
                }
            }
        }
    }
}
