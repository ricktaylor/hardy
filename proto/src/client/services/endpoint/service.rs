//! The service session.

use core::{ops::ControlFlow, pin::pin};
use std::sync::Arc;

use hardy_async::{CancellationToken, TaskPool};
use hardy_bpa::{
    async_trait,
    services::{Error, Result, Service, ServiceSink},
    stream::{Receiver, Segment},
};
// `Service` is the trait above; the EID service number is aliased (C20).
use hardy_bpv7::{
    bundle::Id as BundleId,
    eid::{Eid, Service as ServiceId},
    status_report::ReasonCode,
};
use time::OffsetDateTime;
use tokio::{
    select,
    sync::mpsc::{self, Sender, WeakSender},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Streaming, transport::Channel};
use tracing::{debug, warn};

use super::{registration_error, session_error, transfer_error};
use crate::{
    MAX_MESSAGE_SIZE,
    chunking::{ChunkReceiver, ChunkSender, MaxChunkSize},
    client::services::{
        SUBSCRIBE_REQUEST_CAPACITY, TRANSFER_REQUEST_CAPACITY, expect_registration, next_event,
        read_to_end,
    },
    grammar::{Ack, Cancel, Unregister},
    service::{
        BundleStatusReport, Delivery, ReceiveMetadata, ReceiveRequest, Register, SendMetadata,
        SendRequest, SubscribeRequest, SubscribeResponse, receive_request, register, send_request,
        service_service_client::ServiceServiceClient, subscribe_request, subscribe_response,
    },
    timestamp::from_timestamp,
    token::Token,
};

/// The [`ServiceSink`] a service receives from [`ServiceSession::subscribe`]:
/// its `send` is a `Send` call and its `unregister` an `Unregister` on the
/// session stream.
pub struct GrpcServiceSink {
    client: ServiceServiceClient<Channel>,
    token: Token,
    max_chunk_size: MaxChunkSize,
    requests_tx: Sender<SubscribeRequest>,
}

#[async_trait]
impl ServiceSink for GrpcServiceSink {
    async fn unregister(&self) {
        let _ = self.requests_tx.send(SubscribeRequest::unregister()).await;
    }

    async fn send(&self, stream: &mut dyn Receiver<Segment>) -> Result<BundleId> {
        let metadata = SendRequest {
            request: Some(send_request::Request::Metadata(SendMetadata {
                session_token: self.token.clone().into(),
                // The `ServiceSink` contract carries no bundle size to
                // declare.
                bundle_size: None,
            })),
        };
        let mut client = self.client.clone();
        let (requests_tx, requests_rx) = mpsc::channel(TRANSFER_REQUEST_CAPACITY);
        let sender = ChunkSender::new(requests_tx, stream, self.max_chunk_size);
        // If the server responds before `send_all` completes, the rest of the
        // stream is dropped.
        let mut send = pin!(client.send(ReceiverStream::new(requests_rx)));
        let response = select! {
            biased;
            response = &mut send => response,
            () = sender.send_all(metadata) => send.await,
        }
        .map_err(transfer_error)?
        .into_inner();
        BundleId::from_key(&response.bundle_id).map_err(|error| Error::Internal(error.into()))
    }
}

/// The state a session's tasks share: the service, a client for its data-plane
/// calls, its token, and the token that cancels them all.
struct ServiceSessionContext {
    service: Arc<dyn Service>,
    client: ServiceServiceClient<Channel>,
    token: Token,
    cancel: CancellationToken,
}

impl ServiceSessionContext {
    fn new(
        service: Arc<dyn Service>,
        client: ServiceServiceClient<Channel>,
        token: Token,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            service,
            client,
            token,
            cancel: cancel.child_token(),
        })
    }

    /// Collects one announced delivery.
    ///
    /// Opens a `Receive` call for the bundle and hands its response stream to
    /// the service's `on_deliver` as the bundle's source. An `Ok` from
    /// `on_deliver` sends an `ack`, after which the response stream is read to
    /// its end (see `read_to_end`); an `Err` sends a `cancel`, and the BPA
    /// keeps the bundle. Session cancellation ends the stream the service is
    /// reading, `on_deliver` returns on its own, and the BPA keeps the bundle
    /// too.
    async fn deliver(
        self: Arc<Self>,
        bundle_id: BundleId,
        expiry: OffsetDateTime,
        delivery: Delivery,
    ) {
        let mut client = self.client.clone();

        let (requests_tx, requests_rx) = mpsc::channel(TRANSFER_REQUEST_CAPACITY);
        if requests_tx
            .send(ReceiveRequest {
                request: Some(receive_request::Request::Metadata(ReceiveMetadata {
                    session_token: self.token.clone().into(),
                    bundle_id: delivery.bundle_id.clone(),
                })),
            })
            .await
            .is_err()
        {
            return;
        }
        let mut responses = select! {
            biased;
            result = client.receive(ReceiverStream::new(requests_rx)) => match result {
                Ok(call) => call.into_inner(),
                Err(status) => {
                    warn!(bundle_id = %delivery.bundle_id, %status, "receive call failed");
                    return;
                }
            },
            _ = self.cancel.cancelled() => return,
        };

        let mut receiver = ChunkReceiver::new(&mut responses, &self.cancel);
        let result = self
            .service
            .on_deliver(&bundle_id, expiry, delivery.bundle_size, &mut receiver)
            .await;

        match result {
            Ok(()) => {
                select! {
                    biased;
                    () = async {
                        if requests_tx.send(ReceiveRequest::ack()).await.is_ok() {
                            read_to_end(&mut responses).await;
                        }
                    } => {}
                    () = self.cancel.cancelled() => {}
                }
            }
            Err(error) => {
                debug!(bundle_id = %delivery.bundle_id, %error, "service declined delivery");
                let _ = requests_tx.send(ReceiveRequest::cancel()).await;
            }
        }
    }

    /// Passes a bundle status report to the service.
    ///
    /// A report with no assertion, a malformed bundle id or reporting node, or
    /// a reserved reason code is logged and dropped; a status time that cannot
    /// be represented is passed as `None`.
    async fn status_notify(&self, report: BundleStatusReport) {
        let Some(kind) = report.assertion().notify() else {
            warn!(?report, "ignoring status report with no assertion");
            return;
        };
        let Ok(bundle_id) = BundleId::from_key(&report.bundle_id) else {
            warn!(?report, "ignoring status report with a malformed bundle id");
            return;
        };
        let Ok(from) = report.reporting_node.parse::<Eid>() else {
            warn!(
                ?report,
                "ignoring status report with a malformed reporting node"
            );
            return;
        };
        let Ok(reason) = ReasonCode::try_from(report.reason_code) else {
            warn!(
                ?report,
                "ignoring status report with an invalid reason code"
            );
            return;
        };
        let timestamp = report.status_time.and_then(from_timestamp);
        self.service
            .on_status_notify(&bundle_id, &from, kind, reason, timestamp)
            .await;
    }
}

/// A registered service's session, from the registration handshake to the end
/// of its event stream.
pub struct ServiceSession {
    ctx: Arc<ServiceSessionContext>,
    requests_tx: WeakSender<SubscribeRequest>,
    events: Streaming<SubscribeResponse>,
}

impl ServiceSession {
    /// Opens the session and registers the service.
    ///
    /// Sends `Register` for `service_id`, or for a service number of the BPA's
    /// choosing if `None`, waits for the `Registration` event, and runs the
    /// service's `on_register` with its sink before returning the assigned
    /// endpoint id and the session, which
    /// [`handle_events`](ServiceSession::handle_events) then drives. `cancel`
    /// is the token that ends the session from this side.
    ///
    /// # Errors
    ///
    /// Returns the BPA's error as recorded on the status, `ServiceIdInUse` for
    /// a bare `ALREADY_EXISTS`, `Disconnected` if the BPA is unreachable or
    /// `cancel` fires during the handshake, and `Internal` for any other
    /// status or for an endpoint id that does not parse.
    pub async fn subscribe(
        channel: Channel,
        service_id: Option<ServiceId>,
        service: Arc<dyn Service>,
        cancel: CancellationToken,
    ) -> Result<(Eid, Self)> {
        let mut client = ServiceServiceClient::new(channel)
            .max_encoding_message_size(MAX_MESSAGE_SIZE)
            .max_decoding_message_size(MAX_MESSAGE_SIZE);

        let (requests_tx, requests_rx) = mpsc::channel(SUBSCRIBE_REQUEST_CAPACITY);
        let weak_requests_tx = requests_tx.downgrade();
        let register = Register {
            service_id: service_id.as_ref().map(|id| match id {
                ServiceId::Ipn(n) => register::ServiceId::Ipn(*n),
                ServiceId::Dtn(name) => register::ServiceId::Dtn(name.to_string()),
            }),
            // `None` asks for the server's default, `DEFAULT_CHUNK_SIZE`.
            max_chunk_size: None,
        };
        requests_tx
            .send(SubscribeRequest {
                request: Some(subscribe_request::Request::Register(register)),
            })
            .await
            .map_err(|error| Error::Internal(error.into()))?;

        let (events, registration) = select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Disconnected),
            handshake = async {
                let mut events = client
                    .subscribe(ReceiverStream::new(requests_rx))
                    .await
                    .map_err(|status| registration_error(status, service_id.as_ref()))?
                    .into_inner();
                let registration = expect_registration(&mut events)
                    .await
                    .map_err(|status| registration_error(status, service_id.as_ref()))?;
                Ok::<_, Error>((events, registration))
            } => handshake?,
        };
        let eid = registration
            .endpoint_id
            .parse::<Eid>()
            .map_err(|error| Error::Internal(error.into()))?;

        // A size outside the range `MaxChunkSize` allows is replaced by the
        // default.
        let max_chunk_size = registration
            .sizes
            .as_ref()
            .and_then(|sizes| MaxChunkSize::new(sizes.max_chunk_size))
            .unwrap_or_default();
        let token = Token::from(registration.session_token);
        let ctx =
            ServiceSessionContext::new(service.clone(), client.clone(), token.clone(), cancel);
        service
            .on_register(
                &eid,
                Box::new(GrpcServiceSink {
                    client,
                    token,
                    max_chunk_size,
                    requests_tx,
                }),
            )
            .await;
        Ok((
            eid,
            Self {
                ctx,
                requests_tx: weak_requests_tx,
                events,
            },
        ))
    }

    /// Runs the session until its stream ends, fails, or is cancelled.
    ///
    /// Each delivery is collected on its own task, without a concurrency
    /// bound: the server announces one bundle per endpoint at a time and holds
    /// each announcement to its `claim` limit, which closes the session, so a
    /// bound here could only close the session. Status reports are passed on
    /// inline. When the loop ends, collections still in flight are cancelled
    /// and awaited, the service's `on_unregister` runs, and the session sends
    /// `Unregister`, which retires the token on the BPA even when this side
    /// ended the session.
    ///
    /// # Errors
    ///
    /// Returns the error the stream failed with, mapped as described on
    /// [`RegistrationHandle`](crate::client::RegistrationHandle).
    pub async fn handle_events(self) -> Result<()> {
        let Self {
            ctx,
            requests_tx: weak_requests_tx,
            mut events,
        } = self;
        let deliveries = TaskPool::new();
        let result = loop {
            let SubscribeResponse { event, .. } = match next_event(&mut events, &ctx.cancel).await {
                ControlFlow::Continue(response) => response,
                ControlFlow::Break(None) => break Ok(()),
                ControlFlow::Break(Some(status)) => break Err(session_error(status)),
            };
            let Some(event) = event else {
                warn!("ignoring event with no payload");
                continue;
            };
            match event {
                subscribe_response::Event::Registration(_) => {
                    warn!("ignoring unexpected Registration event")
                }
                subscribe_response::Event::Delivery(delivery) => {
                    let Ok(bundle_id) = BundleId::from_key(&delivery.bundle_id) else {
                        warn!(?delivery, "ignoring delivery with an invalid bundle id");
                        continue;
                    };
                    let Some(expiry) = delivery.expire_time.and_then(from_timestamp) else {
                        warn!(?delivery, "ignoring delivery with an invalid expiry");
                        continue;
                    };
                    let ctx = ctx.clone();
                    hardy_async::spawn!(deliveries, "service_delivery", async move {
                        ctx.deliver(bundle_id, expiry, delivery).await
                    });
                }
                subscribe_response::Event::BundleStatusReport(report) => {
                    ctx.status_notify(report).await
                }
            }
        };
        ctx.cancel.cancel();
        deliveries.shutdown().await;
        ctx.service.on_unregister().await;

        // An `Unregister` retires the token now rather than when the
        // connection closes. The sender is weak: a dropped sink has already
        // closed the request stream and with it the registration.
        if let Some(requests_tx) = weak_requests_tx.upgrade() {
            let _ = requests_tx.try_send(SubscribeRequest::unregister());
        }
        result
    }
}
