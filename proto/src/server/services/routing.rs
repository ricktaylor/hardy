//! The `hardy.routing.v1` API.

use core::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use dashmap::DashMap;
use foldhash::fast::RandomState;
use hardy_async::{CancellationToken, TaskPool, sync::spin::Once};
use hardy_bpa::{
    Bytes, async_trait,
    bpa::BpaRegistration,
    routing::{RouteAction, RoutingAgent, RoutingSink},
};
use hardy_bpv7::eid::NodeId;
use hardy_eid_patterns::EidPattern;
use tokio::sync::{
    OwnedSemaphorePermit, Semaphore,
    mpsc::{self, Receiver},
    oneshot,
};
use tonic::{Request, Response, Status, Streaming};
use tracing::debug;
#[cfg(feature = "instrument")]
use tracing::{Instrument as _, Span, instrument, trace_span};

use super::{EventStream, expect_register, prepend, registered_name, wait_for_unregister};
use crate::{
    chunking::{DEFAULT_CHUNK_SIZE, MAX_DECLARED_TRANSFER_SIZE},
    common::Sizes,
    routing::{
        AddRouteRequest, AddRouteResponse, Registration, RemoveRouteRequest, RemoveRouteResponse,
        RouteActionError, SubscribeRequest, SubscribeResponse,
        routing_service_server::{RoutingService, RoutingServiceServer},
        subscribe_response,
    },
    server::{
        Limits, MAX_SERVER_MESSAGE_SIZE,
        status::{internal, routing_status},
    },
    token::Token,
};

/// The API's name, used in token subjects, logs, and spans.
const LABEL: &str = "routing";

/// The number of events a session stream buffers ahead of the client.
///
/// One more permit is reserved for the status the session ends with. A routing
/// session carries no events after its registration, so the depth is zero.
const EVENT_DEPTH: usize = 0;

impl From<RouteActionError> for Status {
    fn from(error: RouteActionError) -> Self {
        Status::invalid_argument(match error {
            RouteActionError::InvalidVia(_) => "RouteAction.via is not a valid EID",
            RouteActionError::ReservedReason => "RouteAction.drop uses the reserved reason code",
        })
    }
}

/// The `Registration` event and the receiving end of the session's event
/// channel.
type Session = (Registration, Receiver<Result<SubscribeResponse, Status>>);

/// The [`RoutingAgent`] the BPA holds for one session, and what a route call
/// resolves its token to.
///
/// The BPA calls a routing agent back only to register and unregister it;
/// `on_unregister` ends the session. The route calls drive the sink the BPA
/// passed at registration.
struct GrpcRoutingAgent {
    cancel: CancellationToken,
    registered: Once<Box<dyn RoutingSink>>,
}

#[async_trait]
impl RoutingAgent for GrpcRoutingAgent {
    async fn on_register(&self, sink: Box<dyn RoutingSink>, _node_ids: &[NodeId]) {
        self.registered.call_once(|| sink);
    }

    async fn on_unregister(&self) {
        self.cancel.cancel();
    }
}

/// The `hardy.routing.v1` API of a BPA.
///
/// Implements the generated tonic trait [`RoutingService`] over a
/// [`BpaRegistration`]. Each `Subscribe` registers a [`RoutingAgent`] with the
/// BPA and runs a session task on the API's [`TaskPool`]; `AddRoute` and
/// `RemoveRoute` present the session token and maintain the agent's routes in
/// the BPA's routing information base, which the BPA removes when the session
/// ends. A host wraps the API in
/// [`RoutingServiceServer`](crate::routing::routing_service_server::RoutingServiceServer)
/// and adds it to a tonic server; the [`server`](crate::server) module shows
/// how.
///
/// Clones share the session map and the session semaphore. Shutting the pool
/// down ends every session; a host does so when the tonic server stops.
#[derive(Clone)]
pub struct RoutingServiceImpl {
    bpa: Arc<dyn BpaRegistration>,
    tasks: TaskPool,
    limits: Limits,
    session_permits: Arc<Semaphore>,
    sessions: Arc<DashMap<Token, Arc<GrpcRoutingAgent>, RandomState>>,
}

impl RoutingServiceImpl {
    /// Creates the API over `bpa` with the default [`Limits`], running its
    /// sessions on `tasks`.
    ///
    /// Of the limits, only the handshake and the session ceiling apply to a
    /// routing session, which has no transfers and no events.
    pub fn new(bpa: Arc<dyn BpaRegistration>, tasks: TaskPool) -> Self {
        Self::with_limits(bpa, tasks, Limits::default())
    }

    /// Creates the API over `bpa` with `limits`, running its sessions on
    /// `tasks`.
    ///
    /// Of the limits, only [`handshake`](Limits::handshake) and
    /// [`max_sessions`](Limits::max_sessions) apply to a routing session, which
    /// has no transfers and no events.
    pub fn with_limits(bpa: Arc<dyn BpaRegistration>, tasks: TaskPool, limits: Limits) -> Self {
        Self {
            bpa,
            tasks,
            limits,
            session_permits: Arc::new(Semaphore::new(
                limits.max_sessions.get().min(Semaphore::MAX_PERMITS),
            )),
            sessions: Arc::new(DashMap::with_hasher(RandomState::default())),
        }
    }

    /// Wraps the API in its generated tonic server, sized for the wire
    /// contract.
    ///
    /// The server accepts and sends messages of up to
    /// [`MAX_SERVER_MESSAGE_SIZE`] bytes, a chunk of any negotiable size plus
    /// the rest of its message, which is what the `Registration` announces. A
    /// host that mounts the API another way must apply the same bounds, or a
    /// client can make it hold more per call than
    /// [`SESSION_FOOTPRINT`](crate::server::SESSION_FOOTPRINT) accounts for.
    pub fn into_server(self) -> RoutingServiceServer<Self> {
        RoutingServiceServer::new(self)
            .max_encoding_message_size(MAX_SERVER_MESSAGE_SIZE)
            .max_decoding_message_size(MAX_SERVER_MESSAGE_SIZE)
    }

    /// Resolves a session token to its live agent.
    ///
    /// # Errors
    ///
    /// Returns `UNAUTHENTICATED` if no live session holds `token`.
    fn resolve(&self, token: Bytes) -> Result<Arc<GrpcRoutingAgent>, Status> {
        Token::presented(token)
            .and_then(|token| self.sessions.get(&token).map(|agent| agent.clone()))
            .ok_or_else(|| Status::unauthenticated("unknown session token"))
    }

    /// Runs one session from registration to its end.
    ///
    /// Registers the agent with the BPA under `name`, indexes its token, sends
    /// the `Registration` and the event channel through `registration_tx`, and
    /// waits for the first of: the client dropping the response stream, server
    /// shutdown, the BPA unregistering the agent, or the client's `Unregister`
    /// or half-close. The exit sequence is in `proto/docs/design.md`, "One
    /// `CancellationToken` per session, one exit sequence".
    async fn run_session(
        self,
        _session_permit: OwnedSemaphorePermit,
        name: String,
        mut requests: Streaming<SubscribeRequest>,
        registration_tx: oneshot::Sender<Result<Session, Status>>,
    ) {
        let (events_tx, events_rx) = mpsc::channel(EVENT_DEPTH + 1);
        let status_permit = events_tx
            .clone()
            .try_reserve_owned()
            .expect("a freshly created channel has spare capacity");
        let token = match Token::mint(&format!("{LABEL}:{name}")) {
            Ok(token) => token,
            Err(error) => {
                let _ = registration_tx.send(Err(internal(error)));
                return;
            }
        };
        let child = self.tasks.child_token();
        let agent = Arc::new(GrpcRoutingAgent {
            cancel: child.clone(),
            registered: Once::new(),
        });

        let node_ids = match self.bpa.register_routing_agent(name, agent.clone()).await {
            Ok(node_ids) => node_ids,
            Err(error) => {
                let _ = registration_tx.send(Err(routing_status(error)));
                return;
            }
        };

        self.sessions.insert(token.clone(), agent.clone());

        let registration = Registration {
            node_ids: node_ids.iter().map(ToString::to_string).collect(),
            session_token: token.clone().into(),
            sizes: Some(Sizes {
                max_message_size: MAX_SERVER_MESSAGE_SIZE as u64,
                // The routing API has no transfers, so it announces the
                // server's own chunk size.
                max_chunk_size: DEFAULT_CHUNK_SIZE as u64,
                max_transfer_size: MAX_DECLARED_TRANSFER_SIZE,
            }),
        };
        let result = if registration_tx.send(Ok((registration, events_rx))).is_ok() {
            tokio::select! {
                biased;
                _ = events_tx.closed() => Ok(()),
                _ = self.tasks.cancel_token().cancelled() => {
                    Err(Status::unavailable("server shutting down"))
                }
                _ = child.cancelled() => Err(Status::unavailable("registration closed")),
                unregister = wait_for_unregister(&mut requests) => unregister,
            }
        } else {
            Ok(())
        };

        child.cancel();
        self.sessions.remove(&token);
        if let Some(sink) = agent.registered.get() {
            sink.unregister().await;
        }
        // The status is sent after the BPA has released the registration, so a
        // client that re-registers when its stream ends cannot collide with the
        // registration it closed.
        if let Err(status) = result {
            let _ = status_permit.send(Err(status));
        }
    }
}

/// Prints the limits and the session count, never a token.
impl Debug for RoutingServiceImpl {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutingServiceImpl")
            .field("limits", &self.limits)
            .field("sessions", &self.sessions.len())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl RoutingService for RoutingServiceImpl {
    type SubscribeStream = EventStream<SubscribeResponse>;

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn subscribe(
        &self,
        request: Request<Streaming<SubscribeRequest>>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let mut requests = request.into_inner();

        let register = expect_register(
            &mut requests,
            self.tasks.cancel_token(),
            self.limits.handshake,
        )
        .await?;
        let name = registered_name("Register.name", register.name)?;

        // The permit is taken only once the client has sent `Register`, so a
        // connection that opens the call and sends nothing holds none for the
        // handshake.
        let Ok(session_permit) = self.session_permits.clone().try_acquire_owned() else {
            // A peer that has not registered can repeat this at will, so it is
            // logged at `debug`.
            debug!(
                api = LABEL,
                max_sessions = %self.limits.max_sessions,
                "session limit reached"
            );
            return Err(Status::resource_exhausted("session limit reached"));
        };

        let (registration_tx, registration_rx) = oneshot::channel();
        let session = self
            .clone()
            .run_session(session_permit, name, requests, registration_tx);
        #[cfg(feature = "instrument")]
        {
            let span = trace_span!(parent: None, "grpc_session", api = LABEL);
            span.follows_from(Span::current());
            self.tasks.spawn(session.instrument(span));
        }
        #[cfg(not(feature = "instrument"))]
        self.tasks.spawn(session);

        let (registration, events_rx) = registration_rx
            .await
            .map_err(|_| Status::unavailable("server shutting down"))??;

        Ok(Response::new(prepend(
            SubscribeResponse {
                event: Some(subscribe_response::Event::Registration(registration)),
            },
            events_rx,
        )))
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn add_route(
        &self,
        request: Request<AddRouteRequest>,
    ) -> Result<Response<AddRouteResponse>, Status> {
        let AddRouteRequest {
            session_token,
            pattern,
            action,
            priority,
        } = request.into_inner();
        let agent = self.resolve(session_token)?;
        let pattern = pattern.parse::<EidPattern>().map_err(|_| {
            Status::invalid_argument("AddRouteRequest.pattern is not a valid EID pattern")
        })?;
        let action: RouteAction = action
            .and_then(|action| action.action)
            .ok_or_else(|| Status::invalid_argument("AddRouteRequest.action is required"))?
            .try_into()?;

        let added = agent
            .registered
            .get()
            .ok_or_else(|| Status::unavailable("registration closed"))?
            .add_route(pattern, action, priority)
            .await
            .map_err(routing_status)?;
        Ok(Response::new(AddRouteResponse { added }))
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn remove_route(
        &self,
        request: Request<RemoveRouteRequest>,
    ) -> Result<Response<RemoveRouteResponse>, Status> {
        let RemoveRouteRequest {
            session_token,
            pattern,
            action,
            priority,
        } = request.into_inner();
        let agent = self.resolve(session_token)?;
        let pattern = pattern.parse::<EidPattern>().map_err(|_| {
            Status::invalid_argument("RemoveRouteRequest.pattern is not a valid EID pattern")
        })?;
        let action: RouteAction = action
            .and_then(|action| action.action)
            .ok_or_else(|| Status::invalid_argument("RemoveRouteRequest.action is required"))?
            .try_into()?;

        let removed = agent
            .registered
            .get()
            .ok_or_else(|| Status::unavailable("registration closed"))?
            .remove_route(&pattern, &action, priority)
            .await
            .map_err(routing_status)?;
        Ok(Response::new(RemoveRouteResponse { removed }))
    }
}
