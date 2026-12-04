//! The CLA session.

use core::{
    num::{NonZeroU32, NonZeroU64},
    ops::ControlFlow,
    pin::pin,
};
use std::sync::Arc;

use hardy_async::{CancellationToken, TaskPool};
// The BPA's address type is aliased, as `lib.rs` aliases it, beside this
// crate's wire message of the same name (C20).
use hardy_bpa::{
    async_trait,
    cla::{
        Acceptance, Cla, ClaAddress as BpaClaAddress, ClaInit, Error, ForwardBundleResult, Result,
        Sink, TransferOutcome,
    },
    stream::{Receiver, Segment},
};
use hardy_bpv7::{bundle::Id as BundleId, eid::NodeId};
use tokio::{
    select,
    sync::mpsc::{self, Sender, WeakSender},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Status, Streaming, transport::Channel};
use tracing::warn;

use super::{expect_registration, next_event, read_to_end};
use crate::{
    MAX_LANE_COUNT, MAX_MESSAGE_SIZE,
    chunking::{ChunkReceiver, ChunkSender, MaxChunkSize},
    cla::{
        AddPeerRequest, AddressError, ClaAddress, ClaAddressType, DispatchMetadata,
        DispatchRequest, ForwardMetadata, ForwardRequest, ForwardResult, Forwarding,
        LaneCountError, Register, RemovePeerRequest, ReportTransferOutcomeRequest,
        SubscribeRequest, SubscribeResponse, cla_service_client::ClaServiceClient,
        dispatch_request, forward_request, forward_result, report_transfer_outcome_request,
        subscribe_request, subscribe_response,
    },
    client::services::{SUBSCRIBE_REQUEST_CAPACITY, TRANSFER_REQUEST_CAPACITY},
    grammar::{Cancel, Unregister},
    token::Token,
};

/// Maps a status from the registration handshake to the CLA's error.
///
/// As [`session_error`], except that `ALREADY_EXISTS` is `AlreadyExists` for
/// `name`. The status carries no name, so the caller passes the one it asked
/// for.
fn registration_error(status: Status, name: &str) -> Error {
    if status.code() == Code::AlreadyExists {
        Error::AlreadyExists(name.to_string())
    } else {
        session_error(status)
    }
}

/// Maps the status a session stream or a unary call ends with to the CLA's
/// error.
///
/// A code the server sends only when it has ended the session maps to
/// `Disconnected`. Any other code, a transport failure included, maps to
/// `Internal`, which keeps the status and its message.
fn session_error(status: Status) -> Error {
    match status.code() {
        Code::Unauthenticated | Code::Unavailable | Code::DeadlineExceeded => Error::Disconnected,
        _ => Error::Internal(status.into()),
    }
}

/// The [`Sink`] a CLA receives from [`ClaSession::subscribe`].
///
/// `dispatch` is a `Dispatch` call, whose response carries the verdict.
/// Anything but an explicit acceptance, a call that fails for that one
/// transfer included, is [`Refused`](Acceptance::Refused), and the CLA then
/// withholds its acknowledgement of a bundle the BPA did not confirm.
/// `add_peer`, `remove_peer` and `transfer_outcome` are the unary calls of the
/// same names, and `unregister` is an `Unregister` on the session stream.
pub struct GrpcClaSink {
    client: ClaServiceClient<Channel>,
    token: Token,
    max_chunk_size: MaxChunkSize,
    requests_tx: Sender<SubscribeRequest>,
}

#[async_trait]
impl Sink for GrpcClaSink {
    async fn unregister(&self) {
        let _ = self.requests_tx.send(SubscribeRequest::unregister()).await;
    }

    async fn dispatch(
        &self,
        peer_node: Option<&NodeId>,
        peer_addr: Option<&BpaClaAddress>,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<Acceptance> {
        let metadata = DispatchRequest {
            request: Some(dispatch_request::Request::Metadata(DispatchMetadata {
                session_token: self.token.clone().into(),
                peer_node_id: peer_node.map(ToString::to_string),
                peer_address: peer_addr.cloned().map(ClaAddress::from),
                // The `Sink` contract carries no bundle size to declare.
                bundle_size: None,
            })),
        };
        let mut client = self.client.clone();
        let (requests_tx, requests_rx) = mpsc::channel(TRANSFER_REQUEST_CAPACITY);
        let sender = ChunkSender::new(requests_tx, stream, self.max_chunk_size);
        // If the server responds before `send_all` completes, the rest of the
        // stream is dropped.
        let mut dispatch = pin!(client.dispatch(ReceiverStream::new(requests_rx)));
        let response = select! {
            biased;
            response = &mut dispatch => response,
            () = sender.send_all(metadata) => dispatch.await,
        };

        match response {
            Ok(response) => Ok(response.into_inner().acceptance().into()),
            // A code the server sends for one transfer refuses that transfer;
            // a code it sends only when the session is over disconnects.
            Err(status) => match status.code() {
                Code::Cancelled | Code::Aborted | Code::ResourceExhausted => {
                    Ok(Acceptance::Refused)
                }
                _ => Err(session_error(status)),
            },
        }
    }

    async fn add_peer(&self, cla_addr: BpaClaAddress, node_ids: &[NodeId]) -> Result<bool> {
        let response = self
            .client
            .clone()
            .add_peer(AddPeerRequest {
                session_token: self.token.clone().into(),
                node_ids: node_ids.iter().map(ToString::to_string).collect(),
                address: Some(cla_addr.into()),
            })
            .await
            .map_err(session_error)?
            .into_inner();
        Ok(response.added)
    }

    async fn remove_peer(&self, cla_addr: &BpaClaAddress) -> Result<bool> {
        let response = self
            .client
            .clone()
            .remove_peer(RemovePeerRequest {
                session_token: self.token.clone().into(),
                address: Some(cla_addr.clone().into()),
            })
            .await
            .map_err(session_error)?
            .into_inner();
        Ok(response.removed)
    }

    async fn transfer_outcome(&self, bundle_id: &BundleId, outcome: TransferOutcome) -> Result<()> {
        let outcome = match outcome {
            TransferOutcome::Completed => report_transfer_outcome_request::Outcome::Completed(()),
            TransferOutcome::Failed => report_transfer_outcome_request::Outcome::Failed(()),
        };
        self.client
            .clone()
            .report_transfer_outcome(ReportTransferOutcomeRequest {
                session_token: self.token.clone().into(),
                bundle_id: bundle_id.to_key(),
                outcome: Some(outcome),
            })
            .await
            .map_err(session_error)?;
        Ok(())
    }
}

/// The state a session's tasks share: the CLA, a client for its data-plane
/// calls, its token, and the token that cancels them all.
struct ClaSessionContext {
    cla: Arc<dyn Cla>,
    client: ClaServiceClient<Channel>,
    token: Token,
    cancel: CancellationToken,
}

impl ClaSessionContext {
    fn new(
        cla: Arc<dyn Cla>,
        client: ClaServiceClient<Channel>,
        token: Token,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            cla,
            client,
            token,
            cancel: cancel.child_token(),
        })
    }

    /// Executes one announced forwarding.
    ///
    /// Opens a `Forward` call for the bundle, hands its response stream to the
    /// CLA's `forward` as the bundle's source, sends the CLA's result on the
    /// request stream, and then reads the response stream to its end (see
    /// `read_to_end`). A malformed bundle id or address in the announcement,
    /// or an error from the CLA, sends a `cancel` instead, and the BPA keeps
    /// the bundle. Session cancellation ends the stream the CLA is reading,
    /// `forward` returns on its own, and the BPA keeps the bundle too.
    async fn forward(self: Arc<Self>, forwarding: Forwarding) {
        let Forwarding {
            bundle_id,
            address,
            lane,
            bundle_size,
        } = forwarding;
        let mut client = self.client.clone();

        let (requests_tx, requests_rx) = mpsc::channel(TRANSFER_REQUEST_CAPACITY);
        if requests_tx
            .send(ForwardRequest {
                request: Some(forward_request::Request::Metadata(ForwardMetadata {
                    session_token: self.token.clone().into(),
                    bundle_id: bundle_id.clone(),
                })),
            })
            .await
            .is_err()
        {
            return;
        }
        let mut responses = select! {
            biased;
            result = client.forward(ReceiverStream::new(requests_rx)) => match result {
                Ok(call) => call.into_inner(),
                Err(status) => {
                    warn!(%bundle_id, %status, "forward call failed");
                    return;
                }
            },
            _ = self.cancel.cancelled() => return,
        };

        // A malformed announcement is answered with a `cancel` on the call
        // opened above; one left unanswered outlasts the server's `claim`
        // limit, which closes the session.
        let id = BundleId::from_key(&bundle_id);
        let cla_addr = address
            .ok_or(AddressError::Unspecified)
            .and_then(BpaClaAddress::try_from);
        let (id, cla_addr) = match (id, cla_addr) {
            (Ok(id), Ok(cla_addr)) => (id, cla_addr),
            (Err(_), _) => {
                warn!(%bundle_id, "cancelling forwarding: malformed bundle id");
                let _ = requests_tx.send(ForwardRequest::cancel()).await;
                return;
            }
            (_, Err(error)) => {
                warn!(%bundle_id, %error, "cancelling forwarding: malformed address");
                let _ = requests_tx.send(ForwardRequest::cancel()).await;
                return;
            }
        };

        let mut receiver = ChunkReceiver::new(&mut responses, &self.cancel);
        let result = self
            .cla
            .forward(lane, &cla_addr, &id, bundle_size, &mut receiver)
            .await;

        match result {
            Ok(result) => {
                let result = match result {
                    ForwardBundleResult::Sent => forward_result::Result::Sent(()),
                    ForwardBundleResult::NoNeighbour => forward_result::Result::NoNeighbour(()),
                    ForwardBundleResult::Accepted => forward_result::Result::Accepted(()),
                };
                if requests_tx
                    .send(ForwardRequest {
                        request: Some(forward_request::Request::Result(ForwardResult {
                            result: Some(result),
                        })),
                    })
                    .await
                    .is_ok()
                {
                    select! {
                        biased;
                        () = read_to_end(&mut responses) => {}
                        () = self.cancel.cancelled() => {}
                    }
                }
            }
            Err(error) => {
                warn!(%bundle_id, %error, "cancelling forwarding: forward failed");
                let _ = requests_tx.send(ForwardRequest::cancel()).await;
            }
        }
    }
}

/// A registered CLA's session, from the registration handshake to the end of
/// its event stream.
pub struct ClaSession {
    ctx: Arc<ClaSessionContext>,
    requests_tx: WeakSender<SubscribeRequest>,
    events: Streaming<SubscribeResponse>,
}

impl ClaSession {
    /// Opens the session and registers the CLA.
    ///
    /// Sends `Register` with `name` and the declarations in `init`, waits for
    /// the `Registration` event, and runs the CLA's `on_register` with its
    /// sink, the BPA's node ids, and the bundle size limit the BPA agreed to,
    /// before returning the node ids and the session, which
    /// [`handle_events`](ClaSession::handle_events) then drives. `cancel` is
    /// the token that ends the session from this side.
    ///
    /// # Errors
    ///
    /// Returns `Internal` carrying a [`LaneCountError`] if `init` declares
    /// more than [`MAX_LANE_COUNT`] lanes, before anything is sent; otherwise
    /// the BPA's error as recorded on the status, `AlreadyExists` for a bare
    /// `ALREADY_EXISTS`, `Disconnected` if the BPA is unreachable or `cancel`
    /// fires during the handshake, and `Internal` for any other status or for
    /// a node id that does not parse.
    pub async fn subscribe(
        channel: Channel,
        name: String,
        cla: Arc<dyn Cla>,
        init: ClaInit,
        cancel: CancellationToken,
    ) -> Result<(Vec<NodeId>, Self)> {
        let mut client = ClaServiceClient::new(channel)
            .max_encoding_message_size(MAX_MESSAGE_SIZE)
            .max_decoding_message_size(MAX_MESSAGE_SIZE);

        let lane_count = init.lane_count.map(NonZeroU32::get);
        if let Some(lane_count) = lane_count
            && lane_count > MAX_LANE_COUNT
        {
            return Err(Error::Internal(Box::new(LaneCountError {
                lane_count,
                max: MAX_LANE_COUNT,
            })));
        }

        let (requests_tx, requests_rx) = mpsc::channel(SUBSCRIBE_REQUEST_CAPACITY);
        let weak_requests_tx = requests_tx.downgrade();
        requests_tx
            .send(SubscribeRequest {
                request: Some(subscribe_request::Request::Register(Register {
                    name: name.clone(),
                    address_type: init
                        .address_type
                        .map(|address_type| ClaAddressType::from(address_type) as i32),
                    lane_count,
                    max_bundle_size: init.max_bundle_size.map(NonZeroU64::get),
                    // `None` asks for the server's default,
                    // `DEFAULT_CHUNK_SIZE`.
                    max_chunk_size: None,
                })),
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
                    .map_err(|status| registration_error(status, &name))?
                    .into_inner();
                let registration = expect_registration(&mut events)
                    .await
                    .map_err(|status| registration_error(status, &name))?;
                Ok::<_, Error>((events, registration))
            } => handshake?,
        };
        let node_ids = registration
            .node_ids
            .iter()
            .map(|node_id| {
                node_id
                    .parse::<NodeId>()
                    .map_err(|error| Error::Internal(error.into()))
            })
            .collect::<Result<Vec<_>>>()?;
        let max_bundle_size = registration.max_bundle_size.and_then(NonZeroU64::new);
        // A size outside the range `MaxChunkSize` allows is replaced by the
        // default.
        let max_chunk_size = registration
            .sizes
            .as_ref()
            .and_then(|sizes| MaxChunkSize::new(sizes.max_chunk_size))
            .unwrap_or_default();
        let token = Token::from(registration.session_token);

        cla.on_register(
            Box::new(GrpcClaSink {
                client: client.clone(),
                token: token.clone(),
                max_chunk_size,
                requests_tx,
            }),
            &node_ids,
            max_bundle_size,
        )
        .await;
        Ok((
            node_ids,
            Self {
                ctx: ClaSessionContext::new(cla, client, token, cancel),
                requests_tx: weak_requests_tx,
                events,
            },
        ))
    }

    /// Runs the session until its stream ends, fails, or is cancelled.
    ///
    /// Each `Forwarding` event is executed on its own task, without a
    /// concurrency bound: the BPA runs at most one transfer per lane and the
    /// server bounds the forwardings it has in flight per session, and a bound
    /// here would let one lane block another, which the CLA contract forbids.
    /// Beyond the connection's stream limit the calls queue in HTTP/2. When
    /// the loop ends, forwardings still in flight are cancelled and awaited,
    /// the CLA's `on_unregister` runs, and the session sends `Unregister`,
    /// which retires the token on the BPA even when this side ended the
    /// session.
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
        // Unbounded: the BPA paces a CLA by its lane count.
        let forwardings = TaskPool::new();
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
                subscribe_response::Event::Forwarding(forwarding) => {
                    let ctx = ctx.clone();
                    hardy_async::spawn!(forwardings, "cla_forward", async move {
                        ctx.forward(forwarding).await
                    });
                }
            }
        };
        ctx.cancel.cancel();
        forwardings.shutdown().await;
        ctx.cla.on_unregister().await;

        // An `Unregister` retires the token now rather than when the
        // connection closes. The sender is weak: a dropped sink has already
        // closed the request stream and with it the registration.
        if let Some(requests_tx) = weak_requests_tx.upgrade() {
            let _ = requests_tx.try_send(SubscribeRequest::unregister());
        }
        result
    }
}
