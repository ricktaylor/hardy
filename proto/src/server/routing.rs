use std::error::Error;

use tracing::{Instrument as _, Span, field, info_span};

use super::*;
use proto::routing::*;

type RoutingSink = Arc<dyn hardy_bpa::routing::RoutingSink>;

fn routing_error_to_status(e: hardy_bpa::routing::Error) -> tonic::Status {
    match e {
        hardy_bpa::routing::Error::NullNextHop | hardy_bpa::routing::Error::ViaOwnNode(_) => {
            tonic::Status::invalid_argument(e.to_string())
        }
        hardy_bpa::routing::Error::Disconnected => tonic::Status::unavailable(e.to_string()),
        other => tonic::Status::internal(other.to_string()),
    }
}

struct RemoteRoutingAgent {
    sink: Mutex<Option<RoutingSink>>,
    proxy: Once<RpcProxy<Result<BpaToAgent, tonic::Status>, AgentToBpa>>,
}

impl RemoteRoutingAgent {
    fn sink(&self) -> Result<RoutingSink, tonic::Status> {
        self.sink
            .lock()
            .clone()
            .ok_or(tonic::Status::unavailable("Unregistered"))
    }

    async fn add_route(
        &self,
        request: AddRouteRequest,
    ) -> Result<bpa_to_agent::Msg, tonic::Status> {
        let pattern = request
            .pattern
            .parse()
            .map_err(|e| tonic::Status::invalid_argument(format!("Invalid EID pattern: {e}")))?;

        let action: hardy_bpa::routing::RouteAction = request
            .action
            .ok_or(tonic::Status::invalid_argument("Missing action"))?
            .try_into()?;

        let added = self
            .sink()?
            .add_route(pattern, action, request.priority)
            .await
            .map_err(routing_error_to_status)?;

        Ok(bpa_to_agent::Msg::AddRoute(AddRouteResponse { added }))
    }

    async fn remove_route(
        &self,
        request: RemoveRouteRequest,
    ) -> Result<bpa_to_agent::Msg, tonic::Status> {
        let pattern = request
            .pattern
            .parse()
            .map_err(|e| tonic::Status::invalid_argument(format!("Invalid EID pattern: {e}")))?;

        let action: hardy_bpa::routing::RouteAction = request
            .action
            .ok_or(tonic::Status::invalid_argument("Missing action"))?
            .try_into()?;

        let removed = self
            .sink()?
            .remove_route(&pattern, &action, request.priority)
            .await
            .map_err(routing_error_to_status)?;

        Ok(bpa_to_agent::Msg::RemoveRoute(RemoveRouteResponse {
            removed,
        }))
    }

    /// Take the sink and unregister from the BPA. No-op if already taken.
    async fn unregister(&self) {
        let sink = self.sink.lock().take();
        if let Some(sink) = sink {
            sink.unregister().await;
        }
    }
}

#[async_trait]
impl hardy_bpa::routing::RoutingAgent for RemoteRoutingAgent {
    async fn on_register(
        &self,
        sink: Box<dyn hardy_bpa::routing::RoutingSink>,
        _node_ids: &[hardy_bpv7::eid::NodeId],
    ) {
        *self.sink.lock() = Some(Arc::from(sink));
    }

    async fn on_unregister(&self) {
        if self.sink.lock().take().is_none() {
            return;
        }

        if let Some(proxy) = self.proxy.get() {
            proxy.shutdown().await;
        }
    }
}

struct Handler {
    agent: Arc<RemoteRoutingAgent>,
}

#[async_trait]
impl ProxyHandler for Handler {
    type SMsg = bpa_to_agent::Msg;
    type RMsg = agent_to_bpa::Msg;

    async fn on_notify(&self, msg: Self::RMsg) -> Option<Self::SMsg> {
        let msg = match msg {
            agent_to_bpa::Msg::AddRoute(msg) => self.agent.add_route(msg).await,
            agent_to_bpa::Msg::RemoveRoute(msg) => self.agent.remove_route(msg).await,
            _ => {
                debug!(grpc.msg_type = %variant_name(&msg), "unsolicited gRPC response ignored");
                return None;
            }
        };

        match msg {
            Ok(msg) => Some(msg),
            Err(e) => Some(bpa_to_agent::Msg::Status(e.into())),
        }
    }

    async fn on_close(&self) {
        self.agent.unregister().await;
        if let Some(proxy) = self.agent.proxy.get() {
            proxy.cancel();
        }
    }
}

pub struct Service {
    bpa: Arc<dyn hardy_bpa::bpa::BpaRegistration>,
    session_tasks: hardy_async::TaskPool,
    streams: OpenStreams,
    channel_size: usize,
}

#[async_trait]
impl routing_agent_server::RoutingAgent for Service {
    type RegisterStream = tokio_stream::wrappers::ReceiverStream<Result<BpaToAgent, tonic::Status>>;

    async fn register(
        &self,
        request: tonic::Request<tonic::Streaming<AgentToBpa>>,
    ) -> Result<tonic::Response<Self::RegisterStream>, tonic::Status> {
        let (channel_sender, rx) = tokio::sync::mpsc::channel(self.channel_size);
        let span = info_span!(
            "grpc_session",
            grpc.addr = field::Empty,
            agent = field::Empty
        );
        if let Some(addr) = request.remote_addr() {
            span.record("grpc.addr", field::display(addr));
        }
        let channel_receiver = request.into_inner();

        // Spawn the registration handshake and proxy — we must return the
        // response stream immediately so the client can start sending messages.
        let bpa = self.bpa.clone();
        let stream = self.streams.open("routing");
        let cancel = self.session_tasks.cancel_token().clone();
        hardy_async::spawn!(self.session_tasks, "routing_session", async move {
            run_routing_session(
                channel_sender,
                channel_receiver,
                bpa,
                span.clone(),
                stream,
                cancel,
            )
            .instrument(span)
            .await;
        });

        Ok(tonic::Response::new(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
    }
}

async fn run_routing_session(
    mut channel_sender: tokio::sync::mpsc::Sender<Result<BpaToAgent, tonic::Status>>,
    mut channel_receiver: tonic::Streaming<AgentToBpa>,
    bpa: Arc<dyn hardy_bpa::bpa::BpaRegistration>,
    span: Span,
    stream: OpenStream,
    cancel: CancellationToken,
) {
    let agent = Arc::new(RemoteRoutingAgent {
        sink: Mutex::new(None),
        proxy: Once::new(),
    });

    // Wait for the client's registration message and process it
    let result = RpcProxy::recv(&mut channel_sender, &mut channel_receiver, |msg| async {
        match msg {
            agent_to_bpa::Msg::Register(request) => {
                span.record("agent", field::display(&request.name));
                stream.set_name(&request.name);
                let node_ids = bpa
                    .register_routing_agent(request.name, agent.clone())
                    .await
                    .map_err(routing_error_to_status)?
                    .into_iter()
                    .map(|node_id| node_id.to_string())
                    .collect();

                Ok(bpa_to_agent::Msg::Register(RegisterRoutingAgentResponse {
                    node_ids,
                }))
            }
            _ => {
                warn!(grpc.msg_type = %variant_name(&msg), "unexpected gRPC message, registration expected");
                Err(tonic::Status::internal(format!(
                    "Unexpected response: {}",
                    variant_name(&msg)
                )))
            }
        }
    })
    .await;

    if let Err(e) = result {
        debug!(grpc.code = %e.code(), grpc.message = ?peer_message(&e), error = Error::source(&e), "gRPC registration refused");
        return;
    }

    // Start the proxy for ongoing communication
    let handler = Box::new(Handler {
        agent: agent.clone(),
    });
    agent.proxy.call_once(|| {
        RpcProxy::run(
            channel_sender,
            channel_receiver,
            handler,
            Side::Server,
            span,
        )
    });
    if let Some(proxy) = agent.proxy.get() {
        close_on_shutdown(proxy, &cancel).await;
    }
}

/// Create a new RoutingAgent gRPC service.
pub fn new_routing_agent_service(
    bpa: &Arc<dyn hardy_bpa::bpa::BpaRegistration>,
    tasks: &hardy_async::TaskPool,
    streams: &OpenStreams,
) -> routing_agent_server::RoutingAgentServer<Service> {
    routing_agent_server::RoutingAgentServer::new(Service {
        bpa: bpa.clone(),
        session_tasks: tasks.clone(),
        streams: streams.clone(),
        channel_size: 16,
    })
    .max_encoding_message_size(crate::MAX_MESSAGE_SIZE)
    .max_decoding_message_size(crate::MAX_MESSAGE_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hardy_bpa::routing::RoutingAgent;
    use std::sync::atomic::{AtomicBool, Ordering};

    // ── Mock BPA routing sink ────────────────────────────────────────

    struct MockSink {
        unregistered: AtomicBool,
    }

    impl MockSink {
        fn new() -> Self {
            Self {
                unregistered: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl hardy_bpa::routing::RoutingSink for MockSink {
        async fn unregister(&self) {
            self.unregistered.store(true, Ordering::Relaxed);
        }

        async fn add_route(
            &self,
            _pattern: hardy_eid_patterns::EidPattern,
            _action: hardy_bpa::routing::RouteAction,
            _priority: u32,
        ) -> hardy_bpa::routing::Result<bool> {
            Ok(true)
        }

        async fn remove_route(
            &self,
            _pattern: &hardy_eid_patterns::EidPattern,
            _action: &hardy_bpa::routing::RouteAction,
            _priority: u32,
        ) -> hardy_bpa::routing::Result<bool> {
            Ok(true)
        }
    }

    // A mock sink whose `unregister()` re-enters `agent.on_unregister()`,
    // simulating the BPA calling back into the agent during cleanup.
    struct ReentrantSink {
        agent: Arc<RemoteRoutingAgent>,
    }

    #[async_trait]
    impl hardy_bpa::routing::RoutingSink for ReentrantSink {
        async fn unregister(&self) {
            self.agent.on_unregister().await;
        }

        async fn add_route(
            &self,
            _pattern: hardy_eid_patterns::EidPattern,
            _action: hardy_bpa::routing::RouteAction,
            _priority: u32,
        ) -> hardy_bpa::routing::Result<bool> {
            Ok(true)
        }

        async fn remove_route(
            &self,
            _pattern: &hardy_eid_patterns::EidPattern,
            _action: &hardy_bpa::routing::RouteAction,
            _priority: u32,
        ) -> hardy_bpa::routing::Result<bool> {
            Ok(true)
        }
    }

    // ── Tests ────────────────────────────────────────────────────────

    // SRV-02: After registration stores a sink, `sink()` returns it.
    #[test]
    fn srv_02_sink_available_after_register() {
        let agent = RemoteRoutingAgent {
            sink: Mutex::new(None),
            proxy: Once::new(),
        };

        // Before registration: no sink
        assert!(agent.sink().is_err());

        // Simulate on_register storing a sink
        *agent.sink.lock() = Some(Arc::new(MockSink::new()));

        // After registration: sink available
        assert!(agent.sink().is_ok());
    }

    // SRV-03: After the sink is taken (unregistration), `sink()` returns
    // `Err(Unavailable)`.
    #[test]
    fn srv_03_sink_unavailable_after_unregister() {
        let agent = RemoteRoutingAgent {
            sink: Mutex::new(Some(Arc::new(MockSink::new()) as RoutingSink)),
            proxy: Once::new(),
        };

        assert!(agent.sink().is_ok());

        // Simulate unregistration: take the sink
        agent.sink.lock().take();

        let err = agent.sink().err().expect("sink() should return Err");
        assert_eq!(err.code(), tonic::Code::Unavailable);
    }

    // SRV-04: `unregister()` releases the spin lock before awaiting
    // `sink.unregister()`, so a re-entrant `on_unregister()` callback
    // does not deadlock.
    //
    // This is a regression test for a real bug where the spin lock was
    // held across `.await` in `if let Some(sink) = self.sink.lock().take()`.
    #[tokio::test]
    async fn srv_04_spin_lock_not_held_across_await() {
        let agent = Arc::new(RemoteRoutingAgent {
            sink: Mutex::new(None),
            proxy: Once::new(),
        });

        // Install a sink that re-enters on_unregister when unregistered
        let reentrant_sink = Arc::new(ReentrantSink {
            agent: agent.clone(),
        });
        *agent.sink.lock() = Some(reentrant_sink);

        // This must complete without deadlock. If the spin lock were held
        // across the await, the re-entrant on_unregister() would spin forever.
        tokio::time::timeout(std::time::Duration::from_secs(2), agent.unregister())
            .await
            .expect("unregister() should not deadlock");
    }
}
