//! The `hardy.application.v1` API.

use core::{
    fmt::{self, Debug, Formatter},
    time::Duration,
};
use std::sync::Arc;

use dashmap::DashMap;
use foldhash::fast::RandomState;
use hardy_async::{CancellationToken, TaskPool, sync::spin::Once};
use hardy_bpa::{
    Bytes, async_trait,
    bpa::BpaRegistration,
    services::{self, Application, ApplicationSink, Error, SendOptions, StatusNotify},
    stream::{self, ConcatError, Segment, concat_stream},
};
use hardy_bpv7::{
    bundle::Id as BundleId,
    eid::{Eid, Service},
    status_report::ReasonCode,
};
use time::OffsetDateTime;
#[cfg(test)]
use tokio::sync::broadcast;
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

use super::deliver;
use crate::{
    application::{
        BundleStatusReport, Delivery, ReceiveMetadata, ReceiveRequest, ReceiveResponse,
        Registration, SendMetadata, SendRequest, SendResponse, StatusAssertion, SubscribeRequest,
        SubscribeResponse,
        application_service_server::{ApplicationService, ApplicationServiceServer},
        receive_request,
        register::ServiceId,
        send_request, subscribe_response,
    },
    chunking::{BoundedChunkReceiver, MAX_DECLARED_TRANSFER_SIZE, MaxChunkSize},
    common::Sizes,
    server::{
        Limits, MAX_INBOUND_TRANSFERS, MAX_SERVER_MESSAGE_SIZE,
        announce::{AnnounceError, Announcements},
        services::{
            EventStream, dtn_service_id, expect_first, expect_register, prepend, send_event,
            token_subject, transfer_permit, wait_for_unregister,
        },
        status::{internal, service_status},
    },
    timeouts::{SLOW_CONSUMER, Timeouts},
    timestamp::to_timestamp,
    token::Token,
};

/// The API's name, used in token subjects, logs, and spans.
const LABEL: &str = "application";

/// The most an ADU sent without a declared size is assembled to before it
/// reaches the sink.
///
/// It is the declared-transfer ceiling, which fits a `usize` by construction;
/// the sink then applies the BPA's own bundle size limit.
const MAX_UNDECLARED_TRANSFER_SIZE: usize = MAX_DECLARED_TRANSFER_SIZE as usize;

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

/// The [`Application`] the BPA holds for one session, and what a data-plane
/// call resolves its token to.
///
/// `on_deliver` announces the bundle, waits for the client's `Receive`, streams
/// the ADU to it and waits for its `ack`; `on_status_notify` sends a status
/// report event; `on_unregister` ends the session. The `WeakSender` keeps a
/// call that resolved the token from holding the event stream open past the
/// session task.
struct GrpcApplication {
    timeouts: Arc<Timeouts>,
    max_chunk_size: MaxChunkSize,
    registered: Once<Box<dyn ApplicationSink>>,
    events_tx: WeakSender<Result<SubscribeResponse, Status>>,
    deliveries: Announcements<ReceiveResponse, ReceiveRequest>,
    /// The `Send` calls the session may have open at once.
    transfers: Semaphore,
}

impl GrpcApplication {
    /// Creates the session with [`MAX_INBOUND_TRANSFERS`] transfer permits.
    fn new(
        cancel: CancellationToken,
        limits: Limits,
        max_chunk_size: MaxChunkSize,
        events_tx: WeakSender<Result<SubscribeResponse, Status>>,
    ) -> Self {
        let timeouts = Arc::new(Timeouts::new(limits, cancel));
        Self {
            deliveries: Announcements::default(),
            registered: Once::new(),
            events_tx,
            timeouts,
            max_chunk_size,
            transfers: Semaphore::new(MAX_INBOUND_TRANSFERS),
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
}

#[async_trait]
impl Application for GrpcApplication {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ApplicationSink>) {
        self.registered.call_once(|| sink);
    }

    async fn on_unregister(&self) {
        self.timeouts.cancel_token().cancel();
    }

    /// Announces the bundle, then streams the ADU through [`deliver`] to the
    /// client's `Receive` call and waits for the `ack` that commits it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Disconnected`] for a stall or a closed session and
    /// [`Error::StreamCancelled`] for any other ending; both make the BPA keep
    /// the bundle.
    async fn on_deliver(
        &self,
        bundle_id: &BundleId,
        expiry: OffsetDateTime,
        ack_requested: bool,
        adu_size: u64,
        stream: &mut dyn stream::Receiver<Segment>,
    ) -> services::Result<()> {
        let delivery = subscribe_response::Event::Delivery(Delivery {
            bundle_id: bundle_id.to_key(),
            source: bundle_id.source.to_string(),
            expire_time: Some(to_timestamp(expiry)),
            ack_requested,
            adu_size,
        });
        let collection = self
            .deliveries
            .announce(&self.timeouts, bundle_id, async move || {
                self.send_event(delivery).await
            })
            .await
            .map_err(|error| match error {
                AnnounceError::AlreadyAnnounced => {
                    warn!(%bundle_id, "duplicate announcement refused");
                    Error::StreamCancelled
                }
                AnnounceError::Uncollected => Error::Disconnected,
            })?;

        deliver(collection, stream, &self.timeouts, self.max_chunk_size).await
    }

    async fn on_status_notify(
        &self,
        bundle_id: &BundleId,
        from: &Eid,
        kind: StatusNotify,
        reason: ReasonCode,
        timestamp: Option<OffsetDateTime>,
    ) {
        let report = subscribe_response::Event::BundleStatusReport(BundleStatusReport {
            bundle_id: bundle_id.to_key(),
            reporting_node: from.to_string(),
            assertion: StatusAssertion::from(kind).into(),
            reason_code: u64::from(reason),
            status_time: timestamp.map(to_timestamp),
        });
        // A report the session cannot take is dropped: the stall or the close
        // that refused it ends the session by itself.
        if let Err(status) = self.send_event(report).await {
            debug!(%status, "status report dropped");
        }
    }
}

/// The `hardy.application.v1` API of a BPA.
///
/// Implements the generated tonic trait [`ApplicationService`] over a
/// [`BpaRegistration`]. Each `Subscribe` registers an [`Application`] with the
/// BPA and runs a session task on the API's [`TaskPool`]; `Send` and `Receive`
/// present the session token and move ADUs. A host wraps the API in
/// [`ApplicationServiceServer`](crate::application::application_service_server::ApplicationServiceServer)
/// and adds it to a tonic server; the [`server`](crate::server) module shows
/// how.
///
/// Clones share the session map and the session semaphore. Shutting the pool
/// down ends every session; a host does so when the tonic server stops.
#[derive(Clone)]
pub struct ApplicationServiceImpl {
    bpa: Arc<dyn BpaRegistration>,
    tasks: TaskPool,
    limits: Limits,
    session_permits: Arc<Semaphore>,
    sessions: Arc<DashMap<Token, Arc<GrpcApplication>, RandomState>>,
    #[cfg(test)]
    opened_tx: broadcast::Sender<()>,
    #[cfg(test)]
    closed_tx: broadcast::Sender<()>,
}

impl ApplicationServiceImpl {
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
            #[cfg(test)]
            opened_tx: broadcast::channel(16).0,
            #[cfg(test)]
            closed_tx: broadcast::channel(16).0,
        }
    }

    /// Registers `application` with the BPA under `service_id`, or under a
    /// service number of the BPA's choosing if `None`, and returns the endpoint
    /// id.
    async fn register(
        &self,
        service_id: Option<Service>,
        application: Arc<GrpcApplication>,
    ) -> services::Result<Eid> {
        match service_id {
            Some(service_id) => self.bpa.register_application(service_id, application).await,
            None => self.bpa.register_dynamic_application(application).await,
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
    pub fn into_server(self) -> ApplicationServiceServer<Self> {
        ApplicationServiceServer::new(self)
            .max_encoding_message_size(MAX_SERVER_MESSAGE_SIZE)
            .max_decoding_message_size(MAX_SERVER_MESSAGE_SIZE)
    }

    /// Resolves a session token to its live application.
    ///
    /// # Errors
    ///
    /// Returns `UNAUTHENTICATED` if no live session holds `token`.
    fn resolve(&self, token: Bytes) -> Result<Arc<GrpcApplication>, Status> {
        Token::presented(token)
            .and_then(|token| {
                self.sessions
                    .get(&token)
                    .map(|application| application.clone())
            })
            .ok_or_else(|| Status::unauthenticated("unknown session token"))
    }

    /// Runs one session from registration to its end.
    ///
    /// Registers the application with the BPA, indexes its token, sends the
    /// `Registration` and the event channel through `registration_tx`, and
    /// waits for the first of: the client dropping the response stream, a
    /// stall, server shutdown, the BPA unregistering the application, or the
    /// client's `Unregister` or half-close. The exit sequence is in
    /// `proto/docs/design.md`, "One `CancellationToken` per session, one exit
    /// sequence".
    async fn run_session(
        self,
        session_permit: OwnedSemaphorePermit,
        service_id: Option<Service>,
        max_chunk_size: MaxChunkSize,
        mut requests: Streaming<SubscribeRequest>,
        registration_tx: oneshot::Sender<Result<Session, Status>>,
    ) {
        let (events_tx, events_rx) = mpsc::channel(EVENT_DEPTH + 1);
        let status_permit = events_tx
            .clone()
            .try_reserve_owned()
            .expect("a freshly created channel has spare capacity");
        let token = match Token::mint(&token_subject(LABEL, service_id.as_ref())) {
            Ok(token) => token,
            Err(error) => {
                let _ = registration_tx.send(Err(internal(error)));
                return;
            }
        };
        let child = self.tasks.child_token();
        let application = Arc::new(GrpcApplication::new(
            child.clone(),
            self.limits,
            max_chunk_size,
            events_tx.downgrade(),
        ));

        let endpoint_id = match self.register(service_id, application.clone()).await {
            Ok(endpoint_id) => endpoint_id,
            Err(error) => {
                let _ = registration_tx.send(Err(service_status(error)));
                return;
            }
        };

        self.sessions.insert(token.clone(), application.clone());

        let registration = Registration {
            endpoint_id: endpoint_id.to_string(),
            session_token: token.clone().into(),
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
                _ = application.timeouts.timed_out() => Err(Status::deadline_exceeded(SLOW_CONSUMER)),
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
        if let Some(sink) = application.registered.get() {
            sink.unregister().await;
        }
        // The status is sent after the BPA has released the registration, so a
        // client that re-registers when its stream ends cannot collide with the
        // registration it closed.
        if let Err(status) = result {
            let _ = status_permit.send(Err(status));
        }
        drop(session_permit);

        #[cfg(test)]
        let _ = self.closed_tx.send(());
    }
}

/// Prints the limits and the session count, never a token.
impl Debug for ApplicationServiceImpl {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApplicationServiceImpl")
            .field("limits", &self.limits)
            .field("sessions", &self.sessions.len())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ApplicationService for ApplicationServiceImpl {
    type SubscribeStream = EventStream<SubscribeResponse>;

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn subscribe(
        &self,
        request: Request<Streaming<SubscribeRequest>>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let mut requests = request.into_inner();

        #[cfg(test)]
        let _ = self.opened_tx.send(());
        let register = expect_register(
            &mut requests,
            self.tasks.cancel_token(),
            self.limits.handshake,
        )
        .await?;
        let max_chunk_size = MaxChunkSize::negotiate(register.max_chunk_size)?;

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

        let service_id = register
            .service_id
            .map(|id| match id {
                ServiceId::Ipn(n) => Ok(Service::Ipn(n)),
                ServiceId::Dtn(demux) => dtn_service_id(demux),
            })
            .transpose()?;

        let (registration_tx, registration_rx) = oneshot::channel();
        let session = self.clone().run_session(
            session_permit,
            service_id,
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
    async fn send(
        &self,
        request: Request<Streaming<SendRequest>>,
    ) -> Result<Response<SendResponse>, Status> {
        let mut requests = request.into_inner();

        let Some(send_request::Request::Metadata(SendMetadata {
            session_token,
            destination,
            lifetime,
            options,
            adu_size,
        })) = expect_first(
            &mut requests,
            self.tasks.cancel_token(),
            self.limits.handshake,
            "SendMetadata",
        )
        .await?
        .request
        else {
            return Err(Status::invalid_argument(
                "the first message must be SendMetadata",
            ));
        };

        let application = self.resolve(session_token)?;

        let destination = destination
            .parse::<Eid>()
            .map_err(|_| Status::invalid_argument("SendMetadata.destination is not a valid EID"))?;
        let lifetime = lifetime
            .ok_or_else(|| Status::invalid_argument("SendMetadata.lifetime is required"))
            .and_then(|lifetime| {
                Duration::try_from(lifetime)
                    .map_err(|_| Status::invalid_argument("SendMetadata.lifetime is out of range"))
            })?;

        let options = options.map(SendOptions::from);

        let _transfer_permit =
            transfer_permit(&application.transfers, &application.timeouts).await?;
        let mut receiver = BoundedChunkReceiver::new(
            &mut requests,
            &application.timeouts,
            application.max_chunk_size,
            adu_size,
        )?;
        let sink = application
            .registered
            .get()
            .ok_or_else(|| Status::unavailable("registration closed"))?;
        // The sink frames the bundle on the declared length before the first
        // pull, so an ADU with no declared size is assembled here first.
        let result = match adu_size {
            Some(adu_size) => {
                sink.send_streamed(destination, adu_size, &mut receiver, lifetime, options)
                    .await
            }
            None => match concat_stream(&mut receiver, MAX_UNDECLARED_TRANSFER_SIZE).await {
                Ok(adu) => sink.send(destination, adu, lifetime, options).await,
                Err(ConcatError::Cancelled) => Err(Error::StreamCancelled),
                Err(ConcatError::TooLarge { size, max }) => Err(Error::PayloadTooLarge {
                    size: size as u64,
                    max: max as u64,
                }),
            },
        };
        match result {
            Ok(bundle_id) => Ok(Response::new(SendResponse {
                bundle_id: bundle_id.to_key(),
            })),
            Err(error) => Err(receiver.into_error().unwrap_or_else(|| match error {
                // The receiver recorded no ending, so the BPA ended the stream:
                // a registration being closed cancels its streams before it
                // notifies this session.
                Error::StreamCancelled => Status::unavailable("registration closed"),
                error => service_status(error),
            })),
        }
    }

    type ReceiveStream = ReceiverStream<Result<ReceiveResponse, Status>>;

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn receive(
        &self,
        request: Request<Streaming<ReceiveRequest>>,
    ) -> Result<Response<Self::ReceiveStream>, Status> {
        let mut requests = request.into_inner();

        let Some(receive_request::Request::Metadata(ReceiveMetadata {
            session_token,
            bundle_id,
        })) = expect_first(
            &mut requests,
            self.tasks.cancel_token(),
            self.limits.handshake,
            "ReceiveMetadata",
        )
        .await?
        .request
        else {
            return Err(Status::invalid_argument(
                "the first message must be ReceiveMetadata",
            ));
        };

        let application = self.resolve(session_token)?;
        let bundle_id = BundleId::from_key(&bundle_id).map_err(|_| {
            Status::invalid_argument("ReceiveMetadata.bundle_id is not a valid bundle id")
        })?;
        let Some(responses_rx) = application.deliveries.collect(&bundle_id, requests) else {
            return Err(Status::not_found("no such Delivery"));
        };
        Ok(Response::new(responses_rx))
    }
}

#[cfg(test)]
mod tests {
    use core::{
        future::Future,
        num::NonZeroUsize,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use hardy_async::CancellationToken;
    use hardy_bpa::bpa::Bpa;
    use tokio::{spawn, sync::mpsc::error::TryRecvError};
    use tonic::{
        Code,
        transport::{Channel, Server},
    };

    use super::*;
    use crate::{
        application::{
            Register, application_service_client::ApplicationServiceClient,
            application_service_server::ApplicationServiceServer, subscribe_request,
        },
        server::services::tests::{build_bpa, ipn1, serve, timeout},
        timeouts::Stage,
    };

    fn event() -> subscribe_response::Event {
        subscribe_response::Event::Delivery(Delivery::default())
    }

    #[tokio::test]
    async fn an_event_after_the_session_closes_is_refused() {
        let cancel = CancellationToken::new();
        let (events_tx, mut events_rx) = mpsc::channel(1);
        let application = GrpcApplication::new(
            cancel.clone(),
            Limits::default(),
            MaxChunkSize::default(),
            events_tx.downgrade(),
        );

        cancel.cancel();

        let Err(status) = application.send_event(event()).await else {
            panic!("no event may follow a close");
        };
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(status.message(), "registration closed");
        assert_eq!(events_rx.try_recv().unwrap_err(), TryRecvError::Empty);
    }

    #[tokio::test]
    async fn an_event_after_the_session_is_retired_is_refused() {
        let (events_tx, _events_rx) = mpsc::channel(1);
        let application = GrpcApplication::new(
            CancellationToken::new(),
            Limits::default(),
            MaxChunkSize::default(),
            events_tx.downgrade(),
        );

        drop(events_tx);
        let Err(status) = application.send_event(event()).await else {
            panic!("no event may follow a retired session");
        };
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(status.message(), "registration closed");
    }

    #[tokio::test]
    async fn an_event_pending_on_a_full_channel_is_refused_by_teardown() {
        let cancel = CancellationToken::new();
        let (events_tx, _events_rx) = mpsc::channel(1);
        let application = GrpcApplication::new(
            cancel.clone(),
            Limits::default(),
            MaxChunkSize::default(),
            events_tx.downgrade(),
        );
        application.send_event(event()).await.unwrap();

        let mut send = pin!(application.send_event(event()));
        assert!(
            send.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending(),
            "the send must wait on the full channel"
        );

        cancel.cancel();
        let Poll::Ready(result) = send.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("teardown alone must complete a pending event");
        };
        let Err(status) = result else {
            panic!("teardown must refuse the pending event");
        };
        assert_eq!(status.code(), Code::Unavailable);
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_the_client_has_no_capacity_for_stalls_the_session() {
        let (events_tx, _events_rx) = mpsc::channel(1);
        let application = GrpcApplication::new(
            CancellationToken::new(),
            Limits {
                idle: Duration::ZERO,
                ..Limits::default()
            },
            MaxChunkSize::default(),
            events_tx.downgrade(),
        );

        application.send_event(event()).await.unwrap();
        let Err(status) = application.send_event(event()).await else {
            panic!("an event the client has no capacity for must stall");
        };
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(
            application.timeouts.timed_out().await,
            Stage::Event,
            "the stall must be recorded against the event stage"
        );
    }

    struct Harness {
        bpa: Arc<Bpa>,
        tasks: TaskPool,
        client: ApplicationServiceClient<Channel>,
        server: ApplicationServiceImpl,
    }

    async fn harness() -> Harness {
        harness_with_limits(Limits::default()).await
    }

    async fn harness_with_limits(limits: Limits) -> Harness {
        let bpa = build_bpa(ipn1(), true).await;

        let tasks = TaskPool::new();
        let server = ApplicationServiceImpl::with_limits(bpa.clone(), tasks.clone(), limits);
        let service = ApplicationServiceServer::new(server.clone());
        let address = serve(Server::builder().add_service(service)).await;

        let client = ApplicationServiceClient::connect(format!("http://{address}"))
            .await
            .unwrap();
        Harness {
            bpa,
            tasks,
            client,
            server,
        }
    }

    type Subscription = (mpsc::Sender<SubscribeRequest>, Streaming<SubscribeResponse>);

    async fn register(
        client: &mut ApplicationServiceClient<Channel>,
        service_id: Option<ServiceId>,
    ) -> Subscription {
        let (requests_tx, requests_rx) = mpsc::channel(4);
        requests_tx
            .send(SubscribeRequest {
                request: Some(subscribe_request::Request::Register(Register {
                    service_id,
                    max_chunk_size: None,
                })),
            })
            .await
            .unwrap();

        let mut events = client
            .subscribe(ReceiverStream::new(requests_rx))
            .await
            .unwrap()
            .into_inner();
        let event = timeout(events.message()).await.unwrap().unwrap();
        let Some(subscribe_response::Event::Registration(registration)) = event.event else {
            panic!("expected the Registration event first");
        };
        assert!(!registration.session_token.is_empty());

        (requests_tx, events)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unregistered_subscription_does_not_block_shutdown() {
        let harness = harness().await;
        let mut opened_rx = harness.server.opened_tx.subscribe();

        let (_requests_tx, requests_rx) = mpsc::channel::<SubscribeRequest>(1);
        let mut client = harness.client.clone();
        let handle = spawn(async move { client.subscribe(ReceiverStream::new(requests_rx)).await });
        timeout(opened_rx.recv()).await.unwrap();

        timeout(harness.tasks.shutdown()).await;

        let Err(status) = timeout(handle).await.unwrap() else {
            panic!("shutdown must end a subscription that never registered");
        };
        assert_eq!(status.code(), Code::Unavailable);

        harness.bpa.shutdown().await;
    }

    fn one_session() -> Limits {
        Limits {
            max_sessions: NonZeroUsize::new(1).unwrap(),
            ..Limits::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_session_releases_its_permit() {
        let mut harness = harness_with_limits(one_session()).await;
        let mut closed_rx = harness.server.closed_tx.subscribe();

        let subscription = register(&mut harness.client, Some(ServiceId::Ipn(7))).await;
        drop(subscription);
        timeout(closed_rx.recv()).await.unwrap();

        let _subscription = register(&mut harness.client, Some(ServiceId::Ipn(8))).await;

        harness.bpa.shutdown().await;
    }
}
