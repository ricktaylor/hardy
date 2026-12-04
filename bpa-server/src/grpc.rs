//! The gRPC server of the BPA server.
//!
//! [`GrpcServer::new`] mounts the configured `hardy-proto` APIs and the
//! health service on one tonic router and binds the listener;
//! [`GrpcServer::serve`] runs the router until cancelled and then drains
//! open connections for a bounded time. An extension registers against the
//! BPA through `hardy_bpa`'s registration traits, which these APIs are
//! clients of, so the router mounts no foreign gRPC service.

use std::{
    net::{IpAddr, Ipv6Addr, SocketAddr},
    pin::pin,
    sync::Arc,
    time::Duration,
};

use hardy_async::{CancellationToken, TaskPool};
use hardy_bpa::bpa::Bpa;
use hardy_proto::{
    DEFAULT_MAX_FRAME_SIZE,
    server::{
        ApplicationServiceImpl, ClaServiceImpl, Limits, RoutingServiceImpl, ServiceServiceImpl,
    },
};
use tokio::time::sleep;
use tonic::{
    service::Routes,
    transport::{
        Server,
        server::{Router, TcpIncoming},
    },
};
use tonic_health::{
    ServingStatus,
    server::{HealthReporter, health_reporter},
};
use tracing::{error, info, warn};

use crate::{config::grpc::GrpcService, error::Error};

/// The listen address used when `grpc.address` is absent.
const DEFAULT_ADDRESS: SocketAddr = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 50051);

/// The HTTP/2 streams one connection may hold open at once.
///
/// A component opens a subscription and a few calls, and each open call
/// buffers chunks, so the bound sits far above the first and far below what
/// exhausts a host.
const MAX_CONCURRENT_STREAMS: u32 = 256;

/// The composed router and its bound listener, not yet serving.
pub struct GrpcServer {
    router: Router,
    incoming: TcpIncoming,
    reporter: HealthReporter,
    address: SocketAddr,
    drain_timeout: Duration,
}

impl GrpcServer {
    /// Mounts `services` and the health service, then binds `address`, or
    /// [`DEFAULT_ADDRESS`] when it is `None`.
    ///
    /// Binding here makes a bad address fail startup rather than the serve
    /// task. Until [`serve`](Self::serve) runs, a connection waits unanswered
    /// in the kernel backlog, as it does on a node still recovering its
    /// store.
    ///
    /// The HTTP/2 settings are fixed. Keepalive bounds how long a dead peer
    /// holds sessions and pending calls; a peer that closes cleanly is seen
    /// by the streams themselves. The flow-control window is adaptive because
    /// the fixed 64 KiB default caps a transfer at one window per round trip,
    /// which throttles large bundles on any link with latency. The frame size
    /// carries a chunk in as few DATA frames as possible, matching the
    /// client's default endpoint. The stream cap bounds one connection's
    /// fan-out, which nothing else limits.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Bind`] when the listener cannot be bound.
    pub fn new(
        address: Option<SocketAddr>,
        services: Vec<GrpcService>,
        drain_timeout: Duration,
        limits: Limits,
        bpa: &Arc<Bpa>,
        tasks: &TaskPool,
    ) -> Result<Self, Error> {
        // The caller guarantees `services` is non-empty without repeats; the
        // exhaustive match makes a new `GrpcService` variant a compile error
        // until it is mounted.
        let mut routes = Routes::builder();
        for service in &services {
            match service {
                GrpcService::Application => routes.add_service(
                    ApplicationServiceImpl::with_limits(bpa.clone(), tasks.clone(), limits)
                        .into_server(),
                ),
                GrpcService::Service => routes.add_service(
                    ServiceServiceImpl::with_limits(bpa.clone(), tasks.clone(), limits)
                        .into_server(),
                ),
                GrpcService::Cla => routes.add_service(
                    ClaServiceImpl::with_limits(bpa.clone(), tasks.clone(), limits).into_server(),
                ),
                GrpcService::Routing => routes.add_service(
                    RoutingServiceImpl::with_limits(bpa.clone(), tasks.clone(), limits)
                        .into_server(),
                ),
            };
        }

        let (reporter, health_service) = health_reporter();

        let address = address.unwrap_or(DEFAULT_ADDRESS);
        // `serve_with_incoming` ignores the `Server` TCP settings, so
        // `TCP_NODELAY`, tonic's default, is set on the listener itself.
        let incoming = TcpIncoming::bind(address)
            .map_err(|source| Error::Bind { address, source })?
            .with_nodelay(Some(true));
        // A `:0` address reads back as the port the OS assigned.
        let address = incoming.local_addr().unwrap_or(address);

        let router = Server::builder()
            .http2_keepalive_interval(Some(Duration::from_secs(30)))
            .http2_keepalive_timeout(Some(Duration::from_secs(10)))
            .http2_adaptive_window(Some(true))
            .max_frame_size(Some(DEFAULT_MAX_FRAME_SIZE))
            .max_concurrent_streams(Some(MAX_CONCURRENT_STREAMS))
            .add_routes(routes.routes())
            .add_service(health_service);

        info!(?services, %address, "gRPC server bound");

        Ok(Self {
            router,
            incoming,
            reporter,
            address,
            drain_timeout,
        })
    }

    // Only the lifecycle test dials the bound port.
    #[cfg(test)]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Serves until `cancel` is cancelled, then drains open connections for
    /// at most `drain_timeout`.
    ///
    /// The health status is set to `Serving` on entry, so a health check is
    /// answered `SERVING` only once the router accepts connections. A
    /// cancel-driven shutdown returns `Ok`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Serve`] when the transport fails. `cancel` is
    /// cancelled first, which ends the composition root's wait on it.
    pub async fn serve(self, cancel: CancellationToken) -> Result<(), Error> {
        let Self {
            router,
            incoming,
            reporter,
            address,
            drain_timeout,
        } = self;

        reporter
            .set_service_status("", ServingStatus::Serving)
            .await;
        info!(%address, "gRPC server listening");

        let mut server = pin!(router.serve_with_incoming_shutdown(incoming, cancel.cancelled()));
        tokio::select! {
            biased;
            result = &mut server => {
                if let Err(e) = result {
                    error!(error = %e, "gRPC server failed, shutting down");
                    // Cancelling ends the composition root's wait; the error
                    // sets the process exit status.
                    cancel.cancel();
                    return Err(Error::Serve(e));
                }
            }
            // A client holding an unread response stream keeps its connection
            // open indefinitely, so the drain has a deadline. A connection
            // still open at the deadline closes with the process.
            _ = async {
                cancel.cancelled().await;
                // Tonic stops accepting once the token is cancelled, so
                // `NotServing` reaches only the connections still draining.
                reporter
                    .set_service_status("", ServingStatus::NotServing)
                    .await;
                sleep(drain_timeout).await;
            } => {
                // A zero `drain_timeout` closes connections at once by
                // configuration, not by a failed drain.
                if !drain_timeout.is_zero() {
                    warn!(?drain_timeout, "gRPC connections did not drain, abandoning them");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv6Addr, sync::Arc, time::Duration};

    use hardy_async::{CancellationToken, TaskPool};
    use hardy_bpa::bpa::Bpa;
    use hardy_proto::server::Limits;
    use tokio::{spawn, task::JoinHandle, time::timeout};
    use tonic::transport::Channel;
    use tonic_health::pb::{
        HealthCheckRequest, health_check_response::ServingStatus, health_client::HealthClient,
    };

    use super::GrpcServer;
    use crate::{config::grpc::GrpcService, error::Error};

    async fn minimal_bpa() -> Arc<Bpa> {
        Arc::new(Bpa::builder().build().await.unwrap())
    }

    async fn assert_serving(channel: Channel) {
        let status = HealthClient::new(channel)
            .check(HealthCheckRequest {
                service: String::new(),
            })
            .await
            .unwrap()
            .into_inner()
            .status;
        assert_eq!(status, ServingStatus::Serving as i32);
    }

    async fn cancel_and_join(cancel: CancellationToken, handle: JoinHandle<Result<(), Error>>) {
        cancel.cancel();
        // The timeout only bounds a regression; cancellation returns at once.
        timeout(Duration::from_secs(10), handle)
            .await
            .expect("serve did not return on cancellation")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn serves_health_and_returns_on_cancel() {
        let bpa = minimal_bpa().await;
        let tasks = TaskPool::new();
        let server = GrpcServer::new(
            // The listener is bound before the serve task is spawned, so the
            // dial below cannot precede it.
            Some((Ipv6Addr::LOCALHOST, 0).into()),
            vec![GrpcService::Application],
            // A zero drain timeout does not wait on the open health connection.
            Duration::ZERO,
            Limits::default(),
            &bpa,
            &tasks,
        )
        .unwrap();
        let address = server.address();

        let cancel = tasks.cancel_token().clone();
        let handle = spawn(server.serve(cancel.clone()));

        let channel = Channel::from_shared(format!("http://{address}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        assert_serving(channel).await;

        cancel_and_join(cancel, handle).await;
    }
}
