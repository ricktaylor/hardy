//! The `hardy.cla.v1` API.

use core::{
    fmt::{self, Debug, Formatter},
    future::Future,
    num::{NonZeroU32, NonZeroU64},
};
use std::sync::Arc;

use dashmap::DashMap;
use foldhash::fast::RandomState;
use hardy_async::{CancellationToken, TaskPool, sync::spin::Once};
// The BPA's `ClaAddressType` is aliased: the wire message of that name is the
// one this file converts (C20).
use hardy_bpa::{
    Bytes, async_trait,
    bpa::BpaRegistration,
    cla::{
        Cla, ClaAddress, ClaAddressType as BpaClaAddressType, ClaInit, Error, ForwardBundleResult,
        Sink, TransferOutcome,
    },
    stream::{self, Segment},
};
use hardy_bpv7::{bundle::Id as BundleId, eid::NodeId};
use tokio::sync::{
    OwnedSemaphorePermit, Semaphore,
    mpsc::{self, WeakSender},
    oneshot,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
#[cfg(feature = "instrument")]
use tracing::{Instrument as _, Span, instrument, trace_span};
use tracing::{debug, warn};

use super::{
    EventStream, expect_first, expect_register, is_disconnect, prepend, registered_name,
    send_event, transfer_permit, wait_for_unregister,
};
use crate::{
    MAX_LANE_COUNT,
    chunking::{
        BoundedChunkReceiver, BoundedChunkSender, MAX_DECLARED_TRANSFER_SIZE, MaxChunkSize,
    },
    cla::{
        Acceptance, AddPeerRequest, AddPeerResponse, ClaAddressType, DispatchMetadata,
        DispatchRequest, DispatchResponse, ForwardMetadata, ForwardRequest, ForwardResponse,
        Forwarding, Registration, RemovePeerRequest, RemovePeerResponse,
        ReportTransferOutcomeRequest, ReportTransferOutcomeResponse, SubscribeRequest,
        SubscribeResponse,
        cla_service_server::{ClaService, ClaServiceServer},
        dispatch_request, forward_request, forward_result, report_transfer_outcome_request,
        subscribe_response,
    },
    common::Sizes,
    server::{
        Limits, MAX_INBOUND_TRANSFERS, MAX_OUTBOUND_FORWARDINGS, MAX_SERVER_MESSAGE_SIZE,
        announce::{AnnounceError, Announcements, Collection},
        status::{cla_status, internal},
    },
    timeouts::{SLOW_CONSUMER, Stage, Timeouts},
    token::Token,
};

/// The API's name, used in token subjects, logs, and spans.
const LABEL: &str = "cla";

/// The number of events a session stream buffers ahead of the client.
///
/// One more permit is reserved for the status the session ends with.
const EVENT_DEPTH: usize = 16;

/// The `Registration` event and the receiving end of the session's event
/// channel.
type Session = (
    Registration,
    mpsc::Receiver<Result<SubscribeResponse, Status>>,
);

/// The sink and the bundle size limit the BPA passed at registration.
struct Registered {
    sink: Box<dyn Sink>,
    max_bundle_size: Option<NonZeroU64>,
}

/// The [`Cla`] the BPA holds for one session, and what a data-plane call
/// resolves its token to.
///
/// `forward` announces the bundle, waits for the client's `Forward`, streams
/// the bundle to it and waits for its result; `on_unregister` ends the session.
/// The `WeakSender` keeps a call that resolved the token from holding the event
/// stream open past the session task.
struct GrpcCla {
    timeouts: Arc<Timeouts>,
    max_chunk_size: MaxChunkSize,
    registered: Once<Registered>,
    events_tx: WeakSender<Result<SubscribeResponse, Status>>,
    forwardings: Announcements<ForwardResponse, ForwardRequest>,
    /// The `Dispatch` calls the session may have open at once.
    transfers: Semaphore,
    /// The forwardings the session may have in flight at once.
    forwards: Semaphore,
}

impl GrpcCla {
    /// Creates the session with [`MAX_INBOUND_TRANSFERS`] transfer permits and
    /// [`MAX_OUTBOUND_FORWARDINGS`] forwarding permits.
    fn new(
        cancel: CancellationToken,
        limits: Limits,
        max_chunk_size: MaxChunkSize,
        events_tx: WeakSender<Result<SubscribeResponse, Status>>,
    ) -> Self {
        let timeouts = Arc::new(Timeouts::new(limits, cancel));
        Self {
            forwardings: Announcements::default(),
            registered: Once::new(),
            events_tx,
            timeouts,
            max_chunk_size,
            transfers: Semaphore::new(MAX_INBOUND_TRANSFERS),
            forwards: Semaphore::new(MAX_OUTBOUND_FORWARDINGS),
        }
    }

    /// Sends `event` on the session stream.
    async fn send_event(&self, event: subscribe_response::Event) -> Result<(), Status> {
        send_event(
            &self.events_tx,
            &self.timeouts,
            SubscribeResponse { event: Some(event) },
        )
        .await
    }

    /// Awaits `call` unless the session ends first.
    ///
    /// A call that resolved its token just before the session ended would
    /// otherwise reach the BPA after the registration began to close, and the
    /// state it adds is never removed.
    ///
    /// # Errors
    ///
    /// Returns `UNAVAILABLE` if the session ends before `call` completes.
    async fn unless_closed<T>(&self, call: impl Future<Output = T>) -> Result<T, Status> {
        tokio::select! {
            biased;
            _ = self.timeouts.cancelled() => Err(Status::unavailable("registration closed")),
            value = call => Ok(value),
        }
    }
}

/// The message the client ends a forwarding with.
///
/// A `cancel` is an ending the client asked for, not a fault, so the call ends
/// `OK` with nothing sent back.
enum ForwardCompletion {
    /// The client reported the transfer's result.
    Reported(ForwardBundleResult),
    /// The client sent `cancel`.
    Cancelled,
}

/// Waits for the CLA's `ForwardResult` or `cancel` on the request side of a
/// `Forward` call.
///
/// Any other message is ignored; the first one is logged.
///
/// # Errors
///
/// Returns `INVALID_ARGUMENT` on a result with nothing set, `CANCELLED` if the
/// stream ends first, and `ABORTED` if it fails.
async fn wait_for_forward_completion(
    requests: &mut Streaming<ForwardRequest>,
) -> Result<ForwardCompletion, Status> {
    let mut warned = false;
    loop {
        match requests.message().await {
            Ok(Some(ForwardRequest {
                request: Some(forward_request::Request::Result(result)),
            })) => {
                let result = match result.result {
                    Some(forward_result::Result::Sent(_)) => ForwardBundleResult::Sent,
                    Some(forward_result::Result::NoNeighbour(_)) => {
                        ForwardBundleResult::NoNeighbour
                    }
                    Some(forward_result::Result::Accepted(_)) => ForwardBundleResult::Accepted,
                    None => {
                        return Err(Status::invalid_argument("ForwardResult.result is required"));
                    }
                };
                return Ok(ForwardCompletion::Reported(result));
            }
            Ok(Some(ForwardRequest {
                request: Some(forward_request::Request::Cancel(_)),
            })) => return Ok(ForwardCompletion::Cancelled),
            Ok(Some(_)) if !warned => {
                warned = true;
                warn!("ignoring unexpected message on the Forward request stream");
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(Status::cancelled("request stream closed before the result"));
            }
            Err(error) => {
                debug!(%error, "request stream failed");
                return Err(Status::aborted("request stream failed"));
            }
        }
    }
}

#[async_trait]
impl Cla for GrpcCla {
    async fn on_register(
        &self,
        sink: Box<dyn Sink>,
        _node_ids: &[NodeId],
        max_bundle_size: Option<NonZeroU64>,
    ) {
        self.registered.call_once(|| Registered {
            sink,
            max_bundle_size,
        });
    }

    async fn on_unregister(&self) {
        self.timeouts.cancel_token().cancel();
    }

    /// Announces the bundle, streams it to the client's `Forward` call, and
    /// returns the result the CLA reports.
    ///
    /// The result is awaited from the first chunk, since a neighbour can be
    /// lost at any point. Once the client has taken the last chunk it owes the
    /// result within the idle bound, so a CLA whose transmission may take
    /// longer reports `accepted` and a later `ReportTransferOutcome`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Disconnected`] for a stall or a closed session and
    /// [`Error::StreamCancelled`] for any other ending; both make the BPA keep
    /// the bundle. The status the call ends with is sent through the reserved
    /// permit first.
    async fn forward(
        &self,
        lane: Option<u32>,
        cla_addr: &ClaAddress,
        bundle_id: &BundleId,
        total_len: u64,
        stream: &mut dyn stream::Receiver<Segment>,
    ) -> Result<ForwardBundleResult, Error> {
        // A forwarding beyond the session's bound waits for a permit, so the
        // BPA's fan-out over the client's peers is bounded by the session, not
        // by the number of peers the client added.
        let _forward_permit = tokio::select! {
            biased;
            _ = self.timeouts.cancelled() => return Err(Error::Disconnected),
            permit = self.forwards.acquire() => {
                permit.map_err(|_| Error::Disconnected)?
            }
        };

        let forwarding = subscribe_response::Event::Forwarding(Forwarding {
            bundle_id: bundle_id.to_key(),
            address: Some(cla_addr.clone().into()),
            lane,
            bundle_size: total_len,
        });
        let Collection {
            mut requests,
            responses_tx,
            guard,
        } = self
            .forwardings
            .announce(&self.timeouts, bundle_id, async move || {
                self.send_event(forwarding).await
            })
            .await
            .map_err(|error| match error {
                AnnounceError::AlreadyAnnounced => {
                    warn!(%bundle_id, "duplicate announcement refused");
                    Error::StreamCancelled
                }
                AnnounceError::Uncollected => Error::Disconnected,
            })?;

        let mut sender =
            BoundedChunkSender::new(responses_tx, &self.timeouts, stream, self.max_chunk_size);
        // `send_all` completes when the client takes the last chunk, which is
        // the chunk the result reports on, so the send is polled first:
        // otherwise a result arriving with it would count as an early one.
        let transfer = tokio::select! {
            biased;
            _ = self.timeouts.cancelled() => Err(Status::unavailable("registration closed")),
            sent = sender.send_all() => sent,
            result = wait_for_forward_completion(&mut requests) => match result {
                // A neighbour can be lost at any point, so `no_neighbour` may
                // arrive before the last chunk; the BPA re-reads the bundle to
                // route it elsewhere.
                Ok(ForwardCompletion::Reported(ForwardBundleResult::NoNeighbour)) => {
                    drop(guard.disarm());
                    return Ok(ForwardBundleResult::NoNeighbour);
                }
                Ok(ForwardCompletion::Reported(
                    ForwardBundleResult::Sent | ForwardBundleResult::Accepted,
                )) => Err(Status::invalid_argument("result before the last chunk")),
                // A cancel is an ending the client asked for: the permit is
                // dropped unused and the stream ends `OK`.
                Ok(ForwardCompletion::Cancelled) => {
                    drop(guard.disarm());
                    return Err(Error::StreamCancelled);
                }
                Err(status) => Err(status),
            },
        };

        let status = match transfer {
            Err(status) => status,
            Ok(()) => {
                let completion = self
                    .timeouts
                    .bound(Stage::Ack, wait_for_forward_completion(&mut requests))
                    .await;
                match completion {
                    Ok(ForwardCompletion::Reported(result)) => {
                        drop(guard.disarm());
                        return Ok(result);
                    }
                    Ok(ForwardCompletion::Cancelled) => {
                        drop(guard.disarm());
                        return Err(Error::StreamCancelled);
                    }
                    Err(status) => status,
                }
            }
        };

        // The status is sent on the permit reserved before the transfer, so the

        // send does not wait on a client that left responses unread.
        let error = if is_disconnect(&status) {
            Error::Disconnected
        } else {
            Error::StreamCancelled
        };
        guard.disarm().send(Err(status));
        Err(error)
    }
}

/// The `hardy.cla.v1` API of a BPA.
///
/// Implements the generated tonic trait [`ClaService`] over a
/// [`BpaRegistration`]. Each `Subscribe` registers a [`Cla`] with the BPA and
/// runs a session task on the API's [`TaskPool`]; `Dispatch` and `Forward`
/// present the session token and move bundles, and `AddPeer`, `RemovePeer` and
/// `ReportTransferOutcome` drive the CLA's sink. A host wraps the API in
/// [`ClaServiceServer`](crate::cla::cla_service_server::ClaServiceServer) and
/// adds it to a tonic server; the [`server`](crate::server) module shows how.
///
/// Clones share the session map and the session semaphore. Shutting the pool
/// down ends every session; a host does so when the tonic server stops.
#[derive(Clone)]
pub struct ClaServiceImpl {
    bpa: Arc<dyn BpaRegistration>,
    tasks: TaskPool,
    limits: Limits,
    session_permits: Arc<Semaphore>,
    sessions: Arc<DashMap<Token, Arc<GrpcCla>, RandomState>>,
}

impl ClaServiceImpl {
    /// Creates the API over `bpa` with the default [`Limits`], running its
    /// sessions on `tasks`.
    pub fn new(bpa: Arc<dyn BpaRegistration>, tasks: TaskPool) -> Self {
        Self::with_limits(bpa, tasks, Limits::default())
    }

    /// Creates the API over `bpa` with `limits`, running its sessions on
    /// `tasks`.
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
    pub fn into_server(self) -> ClaServiceServer<Self> {
        ClaServiceServer::new(self)
            .max_encoding_message_size(MAX_SERVER_MESSAGE_SIZE)
            .max_decoding_message_size(MAX_SERVER_MESSAGE_SIZE)
    }

    /// Resolves a session token to its live CLA.
    ///
    /// # Errors
    ///
    /// Returns `UNAUTHENTICATED` if no live session holds `token`.
    fn resolve(&self, token: Bytes) -> Result<Arc<GrpcCla>, Status> {
        Token::presented(token)
            .and_then(|token| self.sessions.get(&token).map(|cla| cla.clone()))
            .ok_or_else(|| Status::unauthenticated("unknown session token"))
    }

    /// Runs one session from registration to its end.
    ///
    /// Registers the CLA with the BPA under `name` and `init`, indexes its
    /// token, sends the `Registration`, which carries the bundle size limit the
    /// BPA agreed to, and the event channel through `registration_tx`, and
    /// waits for the first of: the client dropping the response stream, a
    /// stall, server shutdown, the BPA unregistering the CLA, or the client's
    /// `Unregister` or half-close. The exit sequence is in
    /// `proto/docs/design.md`, "One `CancellationToken` per session, one exit
    /// sequence".
    async fn run_session(
        self,
        _session_permit: OwnedSemaphorePermit,
        name: String,
        init: ClaInit,
        max_chunk_size: MaxChunkSize,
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
        let cla = Arc::new(GrpcCla::new(
            child.clone(),
            self.limits,
            max_chunk_size,
            events_tx.downgrade(),
        ));

        let node_ids = match self.bpa.register_cla(name, cla.clone(), None, init).await {
            Ok(node_ids) => node_ids,
            Err(error) => {
                let _ = registration_tx.send(Err(cla_status(error)));
                return;
            }
        };

        // `register_cla` must drive `on_register` to completion before it
        // returns; a BPA that did not has given this session no sink.
        let Some(registered) = cla.registered.get() else {
            // Every call on the registration the BPA still holds fails at once.
            child.cancel();
            let _ = registration_tx.send(Err(internal(format!(
                "the BPA registered the {LABEL} without delivering its sink"
            ))));
            return;
        };
        let max_bundle_size = registered.max_bundle_size;

        self.sessions.insert(token.clone(), cla.clone());

        let registration = Registration {
            node_ids: node_ids.iter().map(ToString::to_string).collect(),
            session_token: token.clone().into(),
            max_bundle_size: max_bundle_size.map(NonZeroU64::get),
            sizes: Some(Sizes {
                max_message_size: MAX_SERVER_MESSAGE_SIZE as u64,
                max_chunk_size: max_chunk_size.get() as u64,
                max_transfer_size: MAX_DECLARED_TRANSFER_SIZE,
            }),
        };
        let result = if registration_tx.send(Ok((registration, events_rx))).is_ok() {
            tokio::select! {
                biased;
                _ = events_tx.closed() => Ok(()),
                _ = cla.timeouts.timed_out() => Err(Status::deadline_exceeded(SLOW_CONSUMER)),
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
        if let Some(registered) = cla.registered.get() {
            registered.sink.unregister().await;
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
impl Debug for ClaServiceImpl {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaServiceImpl")
            .field("limits", &self.limits)
            .field("sessions", &self.sessions.len())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ClaService for ClaServiceImpl {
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
        let max_chunk_size = MaxChunkSize::negotiate(register.max_chunk_size)?;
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

        let address_type = register
            .address_type
            .map(|address_type| {
                ClaAddressType::try_from(address_type)
                    .ok()
                    .and_then(|address_type| BpaClaAddressType::try_from(address_type).ok())
                    .ok_or_else(|| {
                        Status::invalid_argument("Register.address_type is unspecified or unknown")
                    })
            })
            .transpose()?;

        let lane_count = match register.lane_count {
            Some(0) => {
                return Err(Status::invalid_argument(
                    "Register.lane_count must not be zero",
                ));
            }
            Some(n) if n > MAX_LANE_COUNT => {
                return Err(Status::invalid_argument(format!(
                    "Register.lane_count exceeds the maximum of {MAX_LANE_COUNT}"
                )));
            }
            Some(n) => NonZeroU32::new(n),
            None => None,
        };
        let max_bundle_size = match register.max_bundle_size {
            Some(0) => {
                return Err(Status::invalid_argument(
                    "Register.max_bundle_size must not be zero",
                ));
            }
            Some(n) => NonZeroU64::new(n),
            None => None,
        };
        let init = ClaInit {
            address_type,
            lane_count,
            max_bundle_size,
        };

        let (registration_tx, registration_rx) = oneshot::channel();
        let session = self.clone().run_session(
            session_permit,
            name,
            init,
            max_chunk_size,
            requests,
            registration_tx,
        );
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
    async fn dispatch(
        &self,
        request: Request<Streaming<DispatchRequest>>,
    ) -> Result<Response<DispatchResponse>, Status> {
        let mut requests = request.into_inner();

        let Some(dispatch_request::Request::Metadata(DispatchMetadata {
            session_token,
            peer_node_id,
            peer_address,
            bundle_size,
        })) = expect_first(
            &mut requests,
            self.tasks.cancel_token(),
            self.limits.handshake,
            "DispatchMetadata",
        )
        .await?
        .request
        else {
            return Err(Status::invalid_argument(
                "the first message must be DispatchMetadata",
            ));
        };

        let cla = self.resolve(session_token)?;
        let peer_node = peer_node_id
            .map(|node_id| node_id.parse::<NodeId>())
            .transpose()
            .map_err(|_| {
                Status::invalid_argument("DispatchMetadata.peer_node_id is not a valid node id")
            })?;
        let peer_address = peer_address.map(ClaAddress::try_from).transpose()?;

        let registered = cla
            .registered
            .get()
            .ok_or_else(|| Status::unavailable("registration closed"))?;
        if let Some((bundle_size, max)) = bundle_size.zip(registered.max_bundle_size)
            && bundle_size > max.get()
        {
            return Err(Status::resource_exhausted(format!(
                "a declared bundle of {bundle_size} bytes exceeds the registration's limit of {max} bytes"
            )));
        }

        let _transfer_permit = transfer_permit(&cla.transfers, &cla.timeouts).await?;
        let mut receiver = BoundedChunkReceiver::new(
            &mut requests,
            &cla.timeouts,
            cla.max_chunk_size,
            bundle_size,
        )?;
        let acceptance = registered
            .sink
            .dispatch(peer_node.as_ref(), peer_address.as_ref(), &mut receiver)
            .await;
        // A chunk the receiver refused, or a stream the client cancelled,
        // outranks the BPA's refusal of the truncated bundle that follows.
        if let Some(status) = receiver.into_error() {
            return Err(status);
        }
        match acceptance {
            Ok(acceptance) => Ok(Response::new(DispatchResponse {
                acceptance: Acceptance::from(acceptance).into(),
            })),
            // The receiver recorded no ending, so the BPA ended the stream: a
            // registration being closed cancels its streams before it notifies
            // this session.
            Err(Error::StreamCancelled) => Err(Status::unavailable("registration closed")),
            Err(error) => Err(cla_status(error)),
        }
    }

    type ForwardStream = ReceiverStream<Result<ForwardResponse, Status>>;

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn forward(
        &self,
        request: Request<Streaming<ForwardRequest>>,
    ) -> Result<Response<Self::ForwardStream>, Status> {
        let mut requests = request.into_inner();

        let Some(forward_request::Request::Metadata(ForwardMetadata {
            session_token,
            bundle_id,
        })) = expect_first(
            &mut requests,
            self.tasks.cancel_token(),
            self.limits.handshake,
            "ForwardMetadata",
        )
        .await?
        .request
        else {
            return Err(Status::invalid_argument(
                "the first message must be ForwardMetadata",
            ));
        };

        let cla = self.resolve(session_token)?;
        let bundle_id = BundleId::from_key(&bundle_id).map_err(|_| {
            Status::invalid_argument("ForwardMetadata.bundle_id is not a valid bundle id")
        })?;
        let Some(responses_rx) = cla.forwardings.collect(&bundle_id, requests) else {
            return Err(Status::not_found("no such Forwarding"));
        };
        Ok(Response::new(responses_rx))
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn add_peer(
        &self,
        request: Request<AddPeerRequest>,
    ) -> Result<Response<AddPeerResponse>, Status> {
        let AddPeerRequest {
            session_token,
            node_ids,
            address,
        } = request.into_inner();
        let cla = self.resolve(session_token)?;
        let address: ClaAddress = address
            .ok_or_else(|| Status::invalid_argument("AddPeerRequest.address is required"))?
            .try_into()?;
        let node_ids = node_ids
            .into_iter()
            .map(|node_id| node_id.parse::<NodeId>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| {
                Status::invalid_argument("AddPeerRequest.node_ids holds an invalid node id")
            })?;

        let registered = cla
            .registered
            .get()
            .ok_or_else(|| Status::unavailable("registration closed"))?;
        let added = cla
            .unless_closed(registered.sink.add_peer(address, &node_ids))
            .await?
            .map_err(cla_status)?;
        Ok(Response::new(AddPeerResponse { added }))
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn remove_peer(
        &self,
        request: Request<RemovePeerRequest>,
    ) -> Result<Response<RemovePeerResponse>, Status> {
        let RemovePeerRequest {
            session_token,
            address,
        } = request.into_inner();
        let cla = self.resolve(session_token)?;
        let address: ClaAddress = address
            .ok_or_else(|| Status::invalid_argument("RemovePeerRequest.address is required"))?
            .try_into()?;

        let registered = cla
            .registered
            .get()
            .ok_or_else(|| Status::unavailable("registration closed"))?;
        let removed = cla
            .unless_closed(registered.sink.remove_peer(&address))
            .await?
            .map_err(cla_status)?;
        Ok(Response::new(RemovePeerResponse { removed }))
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn report_transfer_outcome(
        &self,
        request: Request<ReportTransferOutcomeRequest>,
    ) -> Result<Response<ReportTransferOutcomeResponse>, Status> {
        let ReportTransferOutcomeRequest {
            session_token,
            bundle_id,
            outcome,
        } = request.into_inner();
        let cla = self.resolve(session_token)?;
        let bundle_id = BundleId::from_key(&bundle_id).map_err(|_| {
            Status::invalid_argument(
                "ReportTransferOutcomeRequest.bundle_id is not a valid bundle id",
            )
        })?;
        let outcome = match outcome {
            Some(report_transfer_outcome_request::Outcome::Completed(_)) => {
                TransferOutcome::Completed
            }
            Some(report_transfer_outcome_request::Outcome::Failed(_)) => TransferOutcome::Failed,
            None => {
                return Err(Status::invalid_argument(
                    "ReportTransferOutcomeRequest.outcome is required",
                ));
            }
        };

        let registered = cla
            .registered
            .get()
            .ok_or_else(|| Status::unavailable("registration closed"))?;
        cla.unless_closed(registered.sink.transfer_outcome(&bundle_id, outcome))
            .await?
            .map_err(cla_status)?;
        Ok(Response::new(ReportTransferOutcomeResponse {}))
    }
}
