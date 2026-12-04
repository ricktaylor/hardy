use core::time::Duration;
use std::{
    collections::VecDeque,
    io::{self, ErrorKind},
    sync::Arc,
};

use futures::{Stream, StreamExt as _};
use hardy_bpa::cla::{Acceptance, ClaAddress, Sink, TransferOutcome};
use hardy_bpv7::eid::NodeId;
use tokio::{
    spawn,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    time::timeout,
};
use tokio_util::{
    bytes::{Bytes, BytesMut},
    sync::CancellationToken,
};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::{Instrument, Span, instrument};
use tracing::{debug, error, warn};

use crate::{
    codec::{
        self, Message, MessageRejectMessage, MessageRejectionReasonCode, MessageType,
        SessionTermMessage, SessionTermReasonCode, TransferAckMessage, TransferRefuseMessage,
        TransferRefuseReasonCode, TransferSegmentMessage, TransferSegmentMessageFlags,
    },
    writer::{SendError, WriterHandle},
};

// Number of queued ingest items (acknowledgments and completed bundles)
// before the session reader stops draining the socket, applying TCP
// backpressure. Acknowledgments are small; completed bundles are bounded
// separately by INGEST_MAX_PENDING_DISPATCH.
const INGEST_QUEUE_DEPTH: usize = 128;

// Number of completed bundles that may await dispatch to the BPA before the
// session reader stops draining the socket. Each pending bundle can hold up
// to transfer_mru bytes, so this bound is deliberately small — at the 1 GiB
// default transfer-mru it still permits 2 GiB held per session, bounded in
// practice by peers' actual bundle sizes.
const INGEST_MAX_PENDING_DISPATCH: usize = 2;

/// How a session, or the establishment of one, ended. The terminal
/// outcome rides the error channel: the run loop's epilogue is the single
/// consumer and dispatches teardown on the variant.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// The peer closed the transport cleanly (EOF between messages).
    /// Teardown without a SESS_TERM exchange: no one is left to talk to.
    #[error("peer closed the connection")]
    PeerHangup,

    /// Timed out waiting for a message from the peer, bounded by the
    /// contact timeout during establishment and the negotiated keepalive
    /// interval mid-session.
    #[error("timed out waiting for message from peer")]
    PeerTimeout,

    /// The exchange was abandoned because the local entity is shutting
    /// down.
    #[error("the local entity is shutting down")]
    ShuttingDown,

    /// The peer's contact header is not TCPCLv4 (bad magic, or an
    /// unsupported protocol version).
    #[error("the peer is not a TCPCLv4 speaker")]
    InvalidProtocol,

    /// The peer sent SESS_TERM. Teardown completes in-flight transfers and
    /// replies per RFC 9174 Section 6.1.
    #[error("peer has started to end the session: {0:?}")]
    PeerTerminated(SessionTermMessage),

    /// This side is ending the session. Teardown sends SESS_TERM with the
    /// carried reason and drains the peer's remaining messages.
    #[error("shutdown connection: {0:?}")]
    LocalShutdown(SessionTermReasonCode),

    /// The writer task has already closed (transport write failure seen
    /// there first, or cancellation). Teardown skips the SESS_TERM
    /// exchange: nothing can be written any more.
    #[error("the writer has closed")]
    WriterClosed,

    /// The ingest task has stopped: a received bundle could not be
    /// dispatched. The unacknowledged transfer stays with the peer for
    /// retransmission; teardown sends SESS_TERM (Resource Exhaustion).
    #[error("the ingest task has stopped")]
    IngestStopped,

    /// Transport I/O failed. An `UnexpectedEof` is a peer that vanished
    /// without a TLS close_notify: handled as a hangup.
    #[error("transport I/O failed: {0}")]
    Io(#[from] io::Error),

    /// The peer sent bytes that do not decode as TCPCLv4. The transport is
    /// alive, the dialect is not: teardown sends SESS_TERM (Unknown).
    #[error("codec error: {0}")]
    Codec(codec::Error),
}

impl Error {
    /// Label for the `tcpclv4.session.terminated` metric.
    pub(crate) fn reason(&self) -> String {
        match self {
            Error::PeerTerminated(msg) => format!("{:?}", msg.reason_code),
            Error::LocalShutdown(code) => format!("{code:?}"),
            Error::WriterClosed => "writer_closed".to_string(),
            Error::IngestStopped => "ingest_stopped".to_string(),
            Error::PeerHangup => "hangup".to_string(),
            Error::Io(e) if e.kind() == ErrorKind::UnexpectedEof => "hangup".to_string(),
            Error::Io(_) => "io_error".to_string(),
            Error::Codec(_) => "codec_error".to_string(),
            Error::PeerTimeout => "peer_timeout".to_string(),
            Error::ShuttingDown => "shutting_down".to_string(),
            Error::InvalidProtocol => "invalid_protocol".to_string(),
        }
    }
}

impl From<codec::Error> for Error {
    fn from(e: codec::Error) -> Self {
        match e {
            codec::Error::Io(e) => Error::Io(e),
            e => Error::Codec(e),
        }
    }
}

impl From<SendError<codec::Error>> for Error {
    fn from(e: SendError<codec::Error>) -> Self {
        match e {
            SendError::Closed => Error::WriterClosed,
            SendError::Transport(e) => e.into(),
        }
    }
}

// The expected shape of a forthcoming XFER_ACK message, named for the
// RFC 9174 message it anticipates (Section 5.2.3: an ack echoes its
// segment's flags and carries the cumulative acknowledged length). The
// queue of these is the acknowledgment matcher: acks must arrive in
// exactly this order.
struct XferAck {
    flags: TransferSegmentMessageFlags,
    transfer_id: u64,
    acknowledged_length: usize,
}

// Outcome of processing a peer message while a transfer is being sent.
enum SendState {
    Continue,
    Refused(TransferRefuseReasonCode),
}

// Every XFER_ACK emitted flows through this queue, not just final ones:
// acknowledgments must be sent in segment-arrival order (a sender's ack
// matcher may be strictly ordered — ours is), and a single FIFO consumer
// preserves that order even when a dispatch is in flight ahead of later
// acknowledgments.
pub enum Ingest {
    // Acknowledge a non-final segment.
    Ack(TransferAckMessage),
    // Dispatch a completed bundle to the BPA, then acknowledge its final
    // segment. The final acknowledgment transfers responsibility for the
    // bundle to this node — the peer deletes its copy on receipt — so it is
    // only sent once dispatch has completed.
    Dispatch {
        bundle: Bytes,
        ack: TransferAckMessage,
        _permit: OwnedSemaphorePermit,
    },
}

// This runs as its own task so that a dispatch blocked on the BPA (storage
// write, ingress backpressure) never stops the session reader: segments,
// acknowledgments of outbound transfers, and keepalives keep flowing, bounded
// by the ingest queue depth.
//
// A transfer the BPA refuses is answered with XFER_REFUSE in place of its
// final acknowledgement — a per-bundle outcome, so the session stays up and
// the peer retains responsibility for the bundle.
//
// Exits on dispatch fault or writer failure, cancelling the session's token
// so the session tears down promptly rather than discovering the closed
// queue on the next inbound segment — with keepalives negotiated off, a
// quiet peer waiting for its final ack and a stalled session could
// otherwise both wait forever. An undispatched transfer is then never
// acknowledged: the peer retains responsibility for the bundle and will
// retransmit.
async fn run_ingest(
    mut queue: mpsc::Receiver<Ingest>,
    sink: Arc<dyn Sink>,
    peer_node: Option<NodeId>,
    peer_addr: Option<ClaAddress>,
    writer: WriterHandle<codec::Error>,
    cancel_token: CancellationToken,
) {
    while let Some(item) = queue.recv().await {
        let ack = match item {
            Ingest::Ack(ack) => ack,
            Ingest::Dispatch {
                mut bundle,
                ack,
                _permit,
            } => {
                // The session reassembles XFER_SEGMENT frames into a whole
                // bundle before dispatching it as a one-segment stream
                // (`Bytes` is a `stream::Receiver`). A streaming
                // implementation would dispatch segments as they arrive; see
                // bpa/docs/streaming_pipeline_design.md.
                match sink
                    .dispatch(peer_node.as_ref(), peer_addr.as_ref(), &mut bundle)
                    .await
                {
                    Ok(Acceptance::Accepted) => {
                        metrics::counter!("tcpclv4.transfers.received").increment(1);
                        ack
                    }
                    Ok(Acceptance::Refused) => {
                        // Withhold the final ack and refuse the transfer
                        // instead; the peer retains responsibility for the
                        // bundle.
                        debug!("BPA refused bundle acceptance, refusing transfer");
                        metrics::counter!("tcpclv4.transfers.dispatch_refused").increment(1);
                        if !writer
                            .feed(Message::TransferRefuse(TransferRefuseMessage {
                                transfer_id: ack.transfer_id,
                                reason_code: TransferRefuseReasonCode::NotAcceptable,
                            }))
                            .await
                        {
                            debug!("Writer closed, stopping ingest");
                            cancel_token.cancel();
                            return;
                        }
                        continue;
                    }
                    Err(e) => {
                        warn!("CLA dispatch failed: {e:?}");
                        cancel_token.cancel();
                        return;
                    }
                }
            }
        };

        if !writer.feed(Message::TransferAck(ack)).await {
            debug!("Writer closed, stopping ingest");
            cancel_token.cancel();
            return;
        }
    }
}

/// Keepalives are filtered out, and a peer silent for twice the keepalive
/// interval times out. A free function so a caller can select over it while
/// holding borrows of other [`Session`] fields (e.g. the writer).
async fn next_msg<R>(reader: &mut R, keepalive_interval: Option<Duration>) -> Result<Message, Error>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    loop {
        let msg = if let Some(keepalive_interval) = keepalive_interval {
            match timeout(keepalive_interval.saturating_mul(2), reader.next()).await {
                Err(_) => {
                    return Err(Error::LocalShutdown(SessionTermReasonCode::IdleTimeout));
                }
                Ok(Some(Ok(Message::Keepalive))) => continue,
                Ok(msg) => msg,
            }
        } else {
            reader.next().await
        };

        return match msg {
            None => Err(Error::PeerHangup),
            Some(Err(e)) => Err(e.into()),
            Some(Ok(msg)) => Ok(msg),
        };
    }
}

// The reader never awaits a transport write or a BPA dispatch directly:
// writes go through the writer task's bounded command channel, and completed
// inbound bundles go through the bounded ingest queue. Backpressure reaches
// the peer through those bounds rather than by stalling the protocol loop, so
// keepalives and acknowledgment processing continue while the BPA is busy.
pub struct Session<R>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    reader: R,
    writer: WriterHandle<codec::Error>,
    sink: Arc<dyn Sink>,
    peer_node: Option<NodeId>,
    peer_addr: Option<ClaAddress>,
    keepalive_interval: Option<Duration>,
    segment_mtu: usize,
    transfer_mru: usize,
    from_sink: mpsc::Receiver<(Bytes, oneshot::Sender<TransferOutcome>)>,
    transfer_id: u64,
    acks: VecDeque<XferAck>,
    ingress_bundle: Option<BytesMut>,
    // Transfer id whose remaining segments are being swallowed after an
    // XFER_REFUSE (over-MRU)
    refusing: Option<u64>,
    ingest_tx: mpsc::Sender<Ingest>,
    // The CLA-wide token, distinct from this session's child token below: the
    // graceful-teardown skip must only trigger on CLA shutdown, not when the
    // ingest task cancelled just this session
    cla_cancel_token: CancellationToken,
    dispatch_permits: Arc<Semaphore>,
    cancel_token: CancellationToken,
}

impl<R> Session<R>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        reader: R,
        writer: WriterHandle<codec::Error>,
        sink: Arc<dyn Sink>,
        peer_node: Option<NodeId>,
        peer_addr: Option<ClaAddress>,
        keepalive_interval: Option<Duration>,
        segment_mtu: usize,
        transfer_mru: usize,
        from_sink: mpsc::Receiver<(Bytes, oneshot::Sender<TransferOutcome>)>,
        cancel_token: CancellationToken,
    ) -> (Self, mpsc::Receiver<Ingest>) {
        let (ingest_tx, ingest_rx) = mpsc::channel(INGEST_QUEUE_DEPTH);
        // Each session gets its own child token: the ingest task cancels it
        // to terminate just this session on failure, while CLA-wide
        // cancellation still propagates down from the parent.
        let cla_cancel_token = cancel_token.clone();
        let cancel_token = cancel_token.child_token();
        (
            Self {
                reader,
                writer,
                sink,
                peer_node,
                peer_addr,
                keepalive_interval,
                segment_mtu,
                transfer_mru,
                from_sink,
                transfer_id: 0,
                acks: VecDeque::new(),
                ingress_bundle: None,
                refusing: None,
                ingest_tx,
                cla_cancel_token,
                dispatch_permits: Arc::new(Semaphore::new(INGEST_MAX_PENDING_DISPATCH)),
                cancel_token,
            },
            ingest_rx,
        )
    }

    async fn reject_msg(
        &mut self,
        reason_code: MessageRejectionReasonCode,
        rejected_message: u8,
    ) -> Result<(), Error> {
        // WriterHandle::send's SendError (closed or transport failure)
        // converts into the session outcome, so `?` cannot silently skip
        // the closed case
        self.writer
            .send(Message::Reject(MessageRejectMessage {
                reason_code,
                rejected_message,
            }))
            .await?;
        Ok(())
    }

    async fn unexpected_msg(&mut self, rejected_message: MessageType) -> Result<(), Error> {
        self.reject_msg(
            MessageRejectionReasonCode::Unexpected,
            rejected_message as u8,
        )
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn on_transfer(&mut self, msg: TransferSegmentMessage) -> Result<(), Error> {
        if msg.message_flags.start {
            self.refusing = None;
            if self.ingress_bundle.take().is_some() {
                // Out of order bundle! The in-progress reassembly is dropped
                // with it: appending the new transfer's segments to the old
                // bytes would dispatch a cross-transfer amalgam to the BPA.
                // The new transfer's remaining segments are swallowed rather
                // than rejected one by one.
                self.refusing = (!msg.message_flags.end).then_some(msg.transfer_id);
                debug!("Out of order segment received");
                return self.unexpected_msg(MessageType::XFER_SEGMENT).await;
            }
            self.ingress_bundle = Some(BytesMut::with_capacity(msg.data.len()));
        } else if self.refusing == Some(msg.transfer_id) {
            // Remaining in-flight segments of a refused transfer.
            if msg.message_flags.end {
                self.refusing = None;
            }
            return Ok(());
        }

        let Some(bundle) = &mut self.ingress_bundle else {
            debug!("Unexpected segment received");
            return self.unexpected_msg(MessageType::XFER_SEGMENT).await;
        };

        if msg.data.len() + bundle.len() > self.transfer_mru {
            // A bundle past the negotiated MRU is refused with XFER_REFUSE (RFC
            // 9174 Section 5.2.4); the transfer's later segments are swallowed
            // above.
            self.ingress_bundle = None;
            self.refusing = (!msg.message_flags.end).then_some(msg.transfer_id);

            debug!("Segment received beyond the negotiated MRU");
            self.writer
                .send(Message::TransferRefuse(TransferRefuseMessage {
                    transfer_id: msg.transfer_id,
                    reason_code: TransferRefuseReasonCode::NotAcceptable,
                }))
                .await?;
            return Ok(());
        }

        bundle.extend_from_slice(&msg.data);
        let acknowledged_length = bundle.len() as u64;

        metrics::counter!("tcpclv4.segments.received").increment(1);

        // Per RFC9174 Section 5.2.3: "A receiving TCPCL entity SHALL send a
        // XFER_ACK message in response to each received XFER_SEGMENT message
        // after the segment has been fully processed."
        //
        // Emission is delegated to the ingest task, which keeps
        // acknowledgments in segment-arrival order while dispatching
        // completed bundles off the reader path.
        let end = msg.message_flags.end;
        let ack = TransferAckMessage {
            transfer_id: msg.transfer_id,
            message_flags: msg.message_flags,
            acknowledged_length,
        };

        let item = if end {
            // The permit blocks while INGEST_MAX_PENDING_DISPATCH bundles
            // already await dispatch; keepalives come from the separate
            // writer task, so the session stays alive.
            let permit = self
                .dispatch_permits
                .clone()
                .acquire_owned()
                .await
                .trace_expect("Dispatch semaphore closed");
            Ingest::Dispatch {
                bundle: self
                    .ingress_bundle
                    .take()
                    .trace_expect("End segment without reassembly buffer")
                    .freeze(),
                ack,
                _permit: permit,
            }
        } else {
            Ingest::Ack(ack)
        };

        self.ingest_tx.send(item).await.map_err(|_| {
            debug!("Ingest task has stopped");
            Error::IngestStopped
        })
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn on_peer_msg_while_sending(&mut self, msg: Message) -> Result<SendState, Error> {
        match msg {
            Message::SessionTerm(msg) => {
                debug!("Peer has started to end the session: {msg:?}");
                Err(Error::PeerTerminated(msg))
            }
            Message::TransferSegment(msg) => {
                self.on_transfer(msg).await?;
                Ok(SendState::Continue)
            }
            Message::TransferAck(msg) => {
                if let Some(ack) = self.acks.pop_front() {
                    if ack.transfer_id != msg.transfer_id {
                        debug!(
                            "Mismatched transfer id in TransferAck message: expected {:?} got {:?}",
                            ack.transfer_id, msg.transfer_id
                        );
                    } else if (ack.flags.start, ack.flags.end)
                        != (msg.message_flags.start, msg.message_flags.end)
                    {
                        // RFC 9174 Section 5.2.3: the ack mirrors every flag of
                        // the segment, and a receiver ignores the bits it
                        // cannot decode, so only START and END are matched.
                        debug!(
                            "Mismatched flags in TransferAck message: expected {:?} got {:?}",
                            ack.flags, msg.message_flags
                        );
                    } else if ack.acknowledged_length as u64 != msg.acknowledged_length {
                        debug!(
                            "Mismatched acknowledged_length in TransferAck message: expected {} got {}",
                            ack.acknowledged_length, msg.acknowledged_length
                        );
                    } else {
                        return Ok(SendState::Continue);
                    }
                } else {
                    debug!("Received TransferAck with no outstanding transfers");
                }

                self.reject_msg(
                    MessageRejectionReasonCode::Unexpected,
                    MessageType::XFER_ACK as u8,
                )
                .await?;

                Err(Error::LocalShutdown(SessionTermReasonCode::Unknown))
            }
            Message::TransferRefuse(msg) => {
                if let Some(ack) = self.acks.front() {
                    if ack.transfer_id == msg.transfer_id {
                        // RFC 9174 Section 5.2.4: a refusing peer refuses the
                        // transfer's later segments, and any XFER_ACK it sent
                        // first arrives ahead of the refusal, so none follows.
                        self.acks.retain(|a| a.transfer_id != msg.transfer_id);

                        metrics::counter!("tcpclv4.transfers.refused", "reason" => match msg.reason_code {
                            TransferRefuseReasonCode::Unknown => "unknown",
                            TransferRefuseReasonCode::Completed => "completed",
                            TransferRefuseReasonCode::NoResources => "no_resources",
                            TransferRefuseReasonCode::Retransmit => "retransmit",
                            TransferRefuseReasonCode::NotAcceptable => "not_acceptable",
                            TransferRefuseReasonCode::ExtensionFailure => "extension_failure",
                            TransferRefuseReasonCode::SessionTerminating => "session_terminating",
                            TransferRefuseReasonCode::Unassigned(_) => "unassigned",
                            TransferRefuseReasonCode::Private(_) => "private",
                        }).increment(1);
                        return Ok(SendState::Refused(msg.reason_code));
                    }
                    debug!(
                        "Mismatched transfer id in TransferRefuse message: expected {:?} got {:?}",
                        ack.transfer_id, msg.transfer_id
                    );
                } else {
                    debug!("Received TransferRefuse with no outstanding transfers");
                }

                self.reject_msg(
                    MessageRejectionReasonCode::Unexpected,
                    MessageType::XFER_REFUSE as u8,
                )
                .await?;

                Err(Error::LocalShutdown(SessionTermReasonCode::Unknown))
            }
            msg => {
                self.unexpected_msg(msg.message_type()).await?;
                Ok(SendState::Continue)
            }
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, data)))]
    async fn send_segment(
        &mut self,
        transfer_id: u64,
        cumulative_acknowledged_length: usize,
        flags: TransferSegmentMessageFlags,
        data: Bytes,
    ) -> Result<Option<TransferRefuseReasonCode>, Error> {
        self.acks.push_back(XferAck {
            flags: flags.clone(),
            transfer_id,
            acknowledged_length: cumulative_acknowledged_length,
        });

        let last = flags.end;
        let mut msg = Some(Message::TransferSegment(TransferSegmentMessage {
            message_flags: flags,
            transfer_id,
            data,
            ..Default::default()
        }));

        // Feed the segment once the writer has room, processing inbound
        // messages while waiting: a full writer must never stop the reader,
        // both to keep acknowledgments flowing and to avoid deadlock when
        // both peers write at once. Inbound is polled first so peer traffic
        // is drained between segments. The handle is cloned so the reserved
        // permit does not hold a borrow of self across the select arms.
        let writer = self.writer.clone();
        while let Some(segment) = msg.take() {
            tokio::select! {
                biased;
                r = next_msg(&mut self.reader, self.keepalive_interval) => {
                    msg = Some(segment);
                    match r {
                        Err(Error::Codec(codec::Error::InvalidMessageType(rejected_message))) => {
                            self.reject_msg(
                                MessageRejectionReasonCode::UnknownType,
                                rejected_message,
                            )
                            .await?;
                        }
                        r => {
                            if let SendState::Refused(reason) =
                                self.on_peer_msg_while_sending(r?).await?
                            {
                                // The remaining segments of this transfer are moot
                                return Ok(Some(reason));
                            }
                        }
                    }
                }
                permit = writer.reserve() => {
                    let Some(permit) = permit else {
                        return Err(Error::WriterClosed);
                    };
                    permit.feed(segment);
                }
            }
        }

        metrics::counter!("tcpclv4.segments.sent").increment(1);

        if !last {
            return Ok(None);
        }

        // Wait for every outstanding acknowledgment: the transfer is only
        // complete (and the bundle deletable by the local BPA) once the peer has
        // fully acknowledged it.
        while !self.acks.is_empty() {
            let msg = self.recv_from_peer().await?;
            if let SendState::Refused(reason) = self.on_peer_msg_while_sending(msg).await? {
                return Ok(Some(reason));
            }
        }
        Ok(None)
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle)))]
    async fn send_once(
        &mut self,
        mut bundle: Bytes,
    ) -> Result<Option<TransferRefuseReasonCode>, Error> {
        // RFC 9174 Section 5.2.1: every segment of a transfer carries the
        // same Transfer ID.
        let transfer_id = self.transfer_id;
        self.transfer_id += 1;

        let mut start = true;
        let mut cumulative_acknowledged_length = 0usize;

        while bundle.len() > self.segment_mtu {
            let segment = bundle.split_to(self.segment_mtu);
            cumulative_acknowledged_length += segment.len();
            if let Some(refused) = self
                .send_segment(
                    transfer_id,
                    cumulative_acknowledged_length,
                    TransferSegmentMessageFlags {
                        start,
                        end: false,
                        ..Default::default()
                    },
                    segment,
                )
                .await?
            {
                debug!("Peer refused the transfer: {refused:?}");
                return Ok(Some(refused));
            }

            start = false;
        }

        cumulative_acknowledged_length += bundle.len();
        self.send_segment(
            transfer_id,
            cumulative_acknowledged_length,
            TransferSegmentMessageFlags {
                start,
                end: true,
                ..Default::default()
            },
            bundle,
        )
        .await
        .inspect(|r| {
            r.as_ref().inspect(|r| {
                debug!("Peer refused the transfer: {r:?}");
            });
        })
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn forward_to_peer(
        &mut self,
        bundle: Bytes,
        result: oneshot::Sender<TransferOutcome>,
    ) -> Result<(), Error> {
        // A Transfer ID must be allocated without rollover (RFC 9174
        // Section 5.2.1).
        if self.transfer_id == u64::MAX {
            debug!("Out of Transfer Ids, closing session");
            return Err(Error::LocalShutdown(
                SessionTermReasonCode::ResourceExhaustion,
            ));
        }

        loop {
            match self.send_once(bundle.clone()).await? {
                None | Some(TransferRefuseReasonCode::Completed) => {
                    metrics::counter!("tcpclv4.transfers.sent").increment(1);
                    _ = result.send(TransferOutcome::Completed);
                    return Ok(());
                }
                Some(TransferRefuseReasonCode::Retransmit) => {
                    continue;
                }
                Some(TransferRefuseReasonCode::NoResources) => {
                    return Err(Error::LocalShutdown(
                        SessionTermReasonCode::ResourceExhaustion,
                    ));
                }
                _ => {
                    return Err(Error::LocalShutdown(SessionTermReasonCode::Unknown));
                }
            }
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn shutdown(&mut self, reason_code: SessionTermReasonCode) {
        // Closing the sink queue stops further transfers.
        self.from_sink.close();

        // On CLA-wide shutdown, skip the graceful SESS_TERM exchange. The
        // session's own token does not gate this: an ingest-stopped session
        // has cancelled itself but still owes the peer its courtesy message.
        if self.cla_cancel_token.is_cancelled() {
            return;
        }

        let msg = SessionTermMessage {
            reason_code,
            ..Default::default()
        };

        if self.writer.send(Message::SessionTerm(msg)).await.is_ok() {
            let cancel_token = self.cancel_token.clone();
            loop {
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        break;
                    }
                    result = self.recv_from_peer() => {
                        if match result {
                            Ok(Message::SessionTerm(msg)) => {
                                // A non-reply here is a crossing termination:
                                // the peer sent its own SESS_TERM before
                                // seeing ours. RFC 9174 Section 6.1: an
                                // entity that has already sent a SESS_TERM
                                // does not send an acknowledging one — both
                                // ends are Ending, so just finish up.
                                let _ = msg;
                                break;
                            }
                            Ok(Message::TransferSegment(msg)) => self.on_transfer(msg).await,
                            Ok(msg) => self.unexpected_msg(msg.message_type()).await,
                            Err(e) => Err(e),
                        }
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn on_terminate(&mut self, mut msg: SessionTermMessage) {
        self.from_sink.close();

        // RFC 9174 Section 6.1: no new outgoing transfers once the session
        // is Ending. Dropping each queued result sender returns the bundle
        // to the pool, which retries it on another session.
        while self.from_sink.recv().await.is_some() {}

        msg.message_flags.reply = true;
        if self.writer.send(Message::SessionTerm(msg)).await.is_ok() {
            while !self.acks.is_empty() {
                if match self.recv_from_peer().await {
                    Ok(Message::TransferSegment(msg)) => {
                        if msg.message_flags.start {
                            // Peer has started a new transfer in the 'Ending' state
                            if self
                                .writer
                                .send(Message::TransferRefuse(TransferRefuseMessage {
                                    transfer_id: msg.transfer_id,
                                    reason_code: TransferRefuseReasonCode::SessionTerminating,
                                }))
                                .await
                                .is_ok()
                            {
                                continue;
                            } else {
                                break;
                            }
                        }
                        self.on_transfer(msg).await
                    }
                    Ok(msg) => self.unexpected_msg(msg.message_type()).await,
                    Err(_) => break,
                }
                .is_err()
                {
                    break;
                }
            }
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn recv_from_peer(&mut self) -> Result<Message, Error> {
        loop {
            match next_msg(&mut self.reader, self.keepalive_interval).await {
                Err(Error::Codec(codec::Error::InvalidMessageType(rejected_message))) => {
                    self.reject_msg(MessageRejectionReasonCode::UnknownType, rejected_message)
                        .await?;
                }
                r => return r,
            }
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn run(mut self, ingest_rx: mpsc::Receiver<Ingest>) {
        // Dispatch to the BPA is delegated to the ingest task so the reader
        // below never blocks on the BPA: see run_ingest
        let ingest = run_ingest(
            ingest_rx,
            self.sink.clone(),
            self.peer_node.clone(),
            self.peer_addr.clone(),
            self.writer.clone(),
            self.cancel_token.clone(),
        );
        #[cfg(feature = "instrument")]
        let ingest = {
            let span = tracing::trace_span!(parent: None, "session_ingest");
            span.follows_from(Span::current());
            Instrument::instrument(ingest, span)
        };
        // Spawned directly (not in a TaskPool) - the session owns the ingest
        // task's lifecycle via the queue and joins it before closing
        let ingest = spawn(ingest);

        let cancel_token = self.cancel_token.clone();
        let e = loop {
            // Keepalives are sent by the writer task, and received bundles
            // dispatched by the ingest task, so this loop never waits on
            // either.
            let msg = tokio::select! {
                _ = cancel_token.cancelled() => {
                    if self.cla_cancel_token.is_cancelled() {
                        Err(Error::LocalShutdown(SessionTermReasonCode::Unknown))
                    } else {
                        // Only the ingest task cancels the session's own token
                        Err(Error::IngestStopped)
                    }
                }
                r = self.from_sink.recv() => match r {
                    Some((bundle, result)) => {
                        let Err(e) = self.forward_to_peer(bundle, result).await else {
                            continue;
                        };
                        Err(e)
                    }
                    None => Err(Error::LocalShutdown(SessionTermReasonCode::Unknown)),
                },
                r = next_msg(&mut self.reader, self.keepalive_interval) => r,
            };

            if let Err(e) = match msg {
                Ok(Message::TransferSegment(msg)) => self.on_transfer(msg).await,
                Ok(Message::SessionTerm(msg)) => {
                    debug!("Peer has started to end the session: {msg:?}");
                    Err(Error::PeerTerminated(msg))
                }
                Ok(msg) => self.unexpected_msg(msg.message_type()).await,
                Err(Error::Codec(codec::Error::InvalidMessageType(rejected_message))) => {
                    // Reject-and-continue, mirroring recv_from_peer: an
                    // unknown message type must not be fatal only when the
                    // session happens to be idle
                    self.reject_msg(MessageRejectionReasonCode::UnknownType, rejected_message)
                        .await
                }
                Err(e) => Err(e),
            } {
                break e;
            }
        };

        metrics::counter!("tcpclv4.session.terminated", "reason" => e.reason()).increment(1);

        match e {
            Error::PeerTerminated(session_term_message) => {
                self.on_terminate(session_term_message).await;
            }
            Error::LocalShutdown(session_term_reason_code) => {
                self.shutdown(session_term_reason_code).await;
            }
            Error::WriterClosed => {
                debug!("Writer closed, ending session");
            }
            Error::IngestStopped => {
                self.shutdown(SessionTermReasonCode::ResourceExhaustion)
                    .await;
            }
            Error::Io(e) if e.kind() == ErrorKind::UnexpectedEof => {
                debug!("Peer closed connection (UnexpectedEof), ending session");
            }
            Error::Io(e) => {
                debug!("Session I/O failure: {e:?}, ending session");
            }
            Error::Codec(e) => {
                debug!("Peer sent invalid data: {e:?}, shutting down session");
                self.shutdown(SessionTermReasonCode::Unknown).await;
            }
            Error::PeerHangup => {
                debug!("Peer hung up, ending session");
            }
            e @ (Error::PeerTimeout | Error::ShuttingDown | Error::InvalidProtocol) => {
                // Establishment-phase terminations: the taxonomy is shared
                // with the handshake, but the session loop maps its own
                // timeouts and cancellation before reaching here
                debug!("Session failed: {e:?}, shutting down session");
                self.shutdown(SessionTermReasonCode::Unknown).await;
            }
        }

        // Let the ingest queue drain - dispatching any fully received bundles
        // and flushing their acknowledgments - before the writer closes.
        // Destructuring closes the ingest queue by dropping its sender.
        let Session {
            ingest_tx, writer, ..
        } = self;
        drop(ingest_tx);
        if let Err(e) = ingest.await {
            error!("Ingest task failed: {e}");
        }
        writer.close().await;
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::Mutex;

    use futures::stream::{self, empty};
    use hardy_bpa::{
        async_trait,
        cla::{self, Segment},
        stream::{Receiver, concat_stream},
    };
    use hardy_bpv7::bundle::Id;
    use tokio::time::{Instant, sleep};

    use super::*;
    use crate::writer::WriteCommand;

    // A recording `hardy_bpa::cla::Sink`, shared with the connection tests
    // (T17): `dispatch` optionally delays, fails, or refuses.
    pub struct MockSink {
        fail: bool,
        refuse: bool,
        delay: Option<Duration>,
        dispatched: Mutex<Vec<Bytes>>,
    }

    impl MockSink {
        pub fn new(fail: bool, delay: Option<Duration>) -> Arc<Self> {
            Arc::new(Self {
                fail,
                refuse: false,
                delay,
                dispatched: Mutex::new(Vec::new()),
            })
        }

        // A sink that answers every complete transfer with a Refused verdict.
        fn refusing() -> Arc<Self> {
            Arc::new(Self {
                fail: false,
                refuse: true,
                delay: None,
                dispatched: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl cla::Sink for MockSink {
        async fn unregister(&self) {}

        async fn dispatch(
            &self,
            _peer_node: Option<&NodeId>,
            _peer_addr: Option<&ClaAddress>,
            stream: &mut dyn Receiver<Segment>,
        ) -> cla::Result<Acceptance> {
            let Ok(bundle) = concat_stream(stream, usize::MAX).await else {
                return Ok(Acceptance::Refused);
            };
            if let Some(delay) = self.delay {
                sleep(delay).await;
            }
            if self.fail {
                return Err(cla::Error::Disconnected);
            }
            if self.refuse {
                return Ok(Acceptance::Refused);
            }
            self.dispatched.lock().unwrap().push(bundle);
            Ok(Acceptance::Accepted)
        }

        async fn add_peer(&self, _cla_addr: ClaAddress, _node_ids: &[NodeId]) -> cla::Result<bool> {
            Ok(true)
        }

        async fn remove_peer(&self, _cla_addr: &ClaAddress) -> cla::Result<bool> {
            Ok(true)
        }
        async fn transfer_outcome(
            &self,
            _bundle_id: &Id,
            _outcome: TransferOutcome,
        ) -> cla::Result<()> {
            Ok(())
        }
    }

    // A session with keepalives disabled over a recording sink. The outbound
    // bundle channel is owned and closed by the helper: these tests drive the
    // receive side directly and never pull from the sink.
    fn test_session<R>(
        reader: R,
        writer_tx: mpsc::Sender<WriteCommand<codec::Error>>,
        segment_mtu: usize,
        transfer_mru: usize,
    ) -> (Session<R>, mpsc::Receiver<Ingest>)
    where
        R: Stream<Item = Result<Message, codec::Error>> + Unpin,
    {
        let (_sink_tx, from_sink) = mpsc::channel(1);
        Session::new(
            reader,
            WriterHandle::new(writer_tx),
            MockSink::new(false, None),
            None,
            None,
            None,
            segment_mtu,
            transfer_mru,
            from_sink,
            CancellationToken::new(),
        )
    }

    // A stand-in writer task that reports every `Send` as written and
    // exposes the messages it received.
    fn stub_writer() -> (
        mpsc::Sender<WriteCommand<codec::Error>>,
        mpsc::UnboundedReceiver<Message>,
    ) {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        spawn(async move {
            while let Some(cmd) = writer_rx.recv().await {
                match cmd {
                    WriteCommand::Send { msg, result } => {
                        _ = msg_tx.send(msg);
                        _ = result.send(Ok(()));
                    }
                    WriteCommand::Feed { msg } => {
                        _ = msg_tx.send(msg);
                    }
                    WriteCommand::Close => break,
                }
            }
        });
        (writer_tx, msg_rx)
    }

    fn seg(
        transfer_id: u64,
        start: bool,
        end: bool,
        data: &'static [u8],
    ) -> TransferSegmentMessage {
        TransferSegmentMessage {
            message_flags: TransferSegmentMessageFlags {
                start,
                end,
                reserved: 0,
            },
            transfer_id,
            transfer_extensions: vec![],
            data: Bytes::from_static(data),
        }
    }

    // Later transfers' expectations stay intact: stale ones would
    // desynchronise the acknowledgment matcher and tear the session down.
    #[tokio::test]
    async fn refuse_clears_all_expectations_for_refused_transfer() {
        let (writer_tx, _writer_rx) = mpsc::channel(16);
        let (mut session, _ingest_rx) = test_session(
            empty::<Result<Message, codec::Error>>(),
            writer_tx,
            1024,
            1 << 20,
        );

        for (transfer_id, end) in [(7, false), (7, true), (8, false)] {
            session.acks.push_back(XferAck {
                flags: TransferSegmentMessageFlags {
                    start: false,
                    end,
                    ..Default::default()
                },
                transfer_id,
                acknowledged_length: 10,
            });
        }

        let r = session
            .on_peer_msg_while_sending(Message::TransferRefuse(TransferRefuseMessage {
                transfer_id: 7,
                reason_code: TransferRefuseReasonCode::NotAcceptable,
            }))
            .await
            .expect("a matched refuse must not error");

        assert!(matches!(
            r,
            SendState::Refused(TransferRefuseReasonCode::NotAcceptable)
        ));
        assert_eq!(
            session.acks.len(),
            1,
            "the later transfer's expectation must survive"
        );
        assert_eq!(session.acks[0].transfer_id, 8);
    }

    fn ack(transfer_id: u64, start: bool, end: bool, len: u64) -> TransferAckMessage {
        TransferAckMessage {
            transfer_id,
            message_flags: TransferSegmentMessageFlags {
                start,
                end,
                ..Default::default()
            },
            acknowledged_length: len,
        }
    }

    // The final ack is held until dispatch completes, and later acks queue
    // behind it. The paused clock lets the dispatch's delay end only once
    // ingest has read every queued message.
    #[tokio::test(start_paused = true)]
    async fn ingest_preserves_ack_order_across_dispatch() {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let writer = WriterHandle::<codec::Error>::new(writer_tx);
        let sink = MockSink::new(false, Some(Duration::from_millis(20)));
        let permits = Arc::new(Semaphore::new(INGEST_MAX_PENDING_DISPATCH));

        let (tx, rx) = mpsc::channel(INGEST_QUEUE_DEPTH);
        let task = spawn(run_ingest(
            rx,
            sink.clone(),
            None,
            None,
            writer,
            CancellationToken::new(),
        ));

        tx.send(Ingest::Ack(ack(0, true, false, 100)))
            .await
            .unwrap();
        tx.send(Ingest::Dispatch {
            bundle: Bytes::from_static(b"bundle-0"),
            ack: ack(0, false, true, 200),
            _permit: permits.clone().acquire_owned().await.unwrap(),
        })
        .await
        .unwrap();
        tx.send(Ingest::Ack(ack(1, true, false, 50))).await.unwrap();
        drop(tx);
        task.await.unwrap();

        let mut acks = Vec::new();
        while let Some(cmd) = writer_rx.recv().await {
            if let WriteCommand::Feed {
                msg: Message::TransferAck(a),
            } = cmd
            {
                acks.push(a);
            }
        }

        assert_eq!(acks.len(), 3);
        assert_eq!((acks[0].transfer_id, acks[0].acknowledged_length), (0, 100));
        assert_eq!((acks[1].transfer_id, acks[1].acknowledged_length), (0, 200));
        assert!(acks[1].message_flags.end);
        assert_eq!((acks[2].transfer_id, acks[2].acknowledged_length), (1, 50));

        assert_eq!(
            sink.dispatched.lock().unwrap().first().unwrap().as_ref(),
            b"bundle-0".as_slice()
        );
    }

    // The session observes the closed ingest queue as a send error, and the
    // cancelled token tears it down without waiting on a quiet peer.
    #[tokio::test]
    async fn ingest_stops_unacknowledged_on_dispatch_failure() {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let writer = WriterHandle::<codec::Error>::new(writer_tx);
        let sink = MockSink::new(true, None);
        let permits = Arc::new(Semaphore::new(INGEST_MAX_PENDING_DISPATCH));
        let cancel_token = CancellationToken::new();

        let (tx, rx) = mpsc::channel(INGEST_QUEUE_DEPTH);
        let task = spawn(run_ingest(
            rx,
            sink,
            None,
            None,
            writer,
            cancel_token.clone(),
        ));

        tx.send(Ingest::Dispatch {
            bundle: Bytes::from_static(b"lost"),
            ack: ack(0, true, true, 4),
            _permit: permits.clone().acquire_owned().await.unwrap(),
        })
        .await
        .unwrap();

        task.await.unwrap();

        assert!(cancel_token.is_cancelled());

        assert!(tx.send(Ingest::Ack(ack(1, true, false, 1))).await.is_err());

        assert!(writer_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn ingest_stops_and_cancels_on_writer_close() {
        let (writer_tx, writer_rx) = mpsc::channel(16);
        drop(writer_rx);
        let writer = WriterHandle::<codec::Error>::new(writer_tx);
        let cancel_token = CancellationToken::new();

        let (tx, rx) = mpsc::channel(INGEST_QUEUE_DEPTH);
        let task = spawn(run_ingest(
            rx,
            MockSink::new(false, None),
            None,
            None,
            writer,
            cancel_token.clone(),
        ));

        tx.send(Ingest::Ack(ack(0, true, false, 1))).await.unwrap();
        task.await.unwrap();

        assert!(cancel_token.is_cancelled());
        assert!(tx.send(Ingest::Ack(ack(1, false, true, 2))).await.is_err());
    }

    // Refusing per bundle without tearing the session down is what ends the
    // over-cap reconnect and retransmit loop.
    #[tokio::test]
    async fn ingest_refusal_withholds_ack_without_teardown() {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let writer = WriterHandle::<codec::Error>::new(writer_tx);
        let sink = MockSink::refusing();
        let permits = Arc::new(Semaphore::new(INGEST_MAX_PENDING_DISPATCH));
        let cancel_token = CancellationToken::new();

        let (tx, rx) = mpsc::channel(INGEST_QUEUE_DEPTH);
        let task = spawn(run_ingest(
            rx,
            sink.clone(),
            None,
            None,
            writer,
            cancel_token.clone(),
        ));

        tx.send(Ingest::Dispatch {
            bundle: Bytes::from_static(b"over-cap"),
            ack: ack(0, true, true, 8),
            _permit: permits.clone().acquire_owned().await.unwrap(),
        })
        .await
        .unwrap();
        // A later transfer's ack queues behind the refusal and still flows:
        // the refusal closes nothing.
        tx.send(Ingest::Ack(ack(1, true, false, 1))).await.unwrap();
        drop(tx);
        task.await.unwrap();

        assert!(!cancel_token.is_cancelled());
        assert!(sink.dispatched.lock().unwrap().is_empty());

        let mut msgs = Vec::new();
        while let Some(cmd) = writer_rx.recv().await {
            if let WriteCommand::Feed { msg } = cmd {
                msgs.push(msg);
            }
        }
        let [
            Message::TransferRefuse(refuse),
            Message::TransferAck(later_ack),
        ] = msgs.as_slice()
        else {
            panic!("expected exactly XFER_REFUSE then the later ack, got {msgs:?}");
        };
        assert_eq!(refuse.transfer_id, 0);
        assert!(matches!(
            refuse.reason_code,
            TransferRefuseReasonCode::NotAcceptable
        ));
        assert_eq!(
            (later_ack.transfer_id, later_ack.acknowledged_length),
            (1, 1)
        );
    }

    // codec::Error::Io normalizes to Error::Io at conversion, and a writer
    // SendError maps to WriterClosed or through the same normalization.
    #[test]
    fn error_conversions_normalize_io() {
        let e: Error = codec::Error::Io(io::Error::other("boom")).into();
        assert!(matches!(e, Error::Io(_)));

        let e: Error = SendError::<codec::Error>::Closed.into();
        assert!(matches!(e, Error::WriterClosed));

        let e: Error = SendError::Transport(codec::Error::Io(io::Error::other("boom"))).into();
        assert!(matches!(e, Error::Io(_)));
    }

    // An UnexpectedEof counts as a hangup, not a codec error.
    #[test]
    fn reason_labels() {
        assert_eq!(Error::WriterClosed.reason(), "writer_closed");
        assert_eq!(Error::IngestStopped.reason(), "ingest_stopped");
        assert_eq!(Error::PeerHangup.reason(), "hangup");
        assert_eq!(
            Error::Io(io::Error::from(ErrorKind::UnexpectedEof)).reason(),
            "hangup"
        );
        assert_eq!(Error::Io(io::Error::other("boom")).reason(), "io_error");
        assert_eq!(
            Error::Codec(codec::Error::InvalidMessageType(9)).reason(),
            "codec_error"
        );
    }

    #[tokio::test]
    async fn reject_msg_reports_writer_closed() {
        let (writer_tx, writer_rx) = mpsc::channel(16);
        drop(writer_rx);
        let (mut session, _ingest_rx) = test_session(
            empty::<Result<Message, codec::Error>>(),
            writer_tx,
            1024,
            1 << 20,
        );

        assert!(matches!(
            session
                .reject_msg(MessageRejectionReasonCode::Unexpected, 0)
                .await,
            Err(Error::WriterClosed)
        ));
    }

    // UT-TCP-04: `send_once` against production code.

    // Drive send_once against a mini peer: a pump task acknowledges each
    // segment exactly as RFC 9174 prescribes (echoed flags, cumulative
    // acknowledged length) as it arrives at the writer, and records what was
    // sent. Acks are generated from received segments, never precomputed, so
    // the test cannot drift from the production framing.
    async fn run_send_once(
        bundle_len: usize,
        mtu: usize,
        ack_reserved: u8,
    ) -> Vec<(usize, bool, bool)> {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let (ack_tx, mut ack_rx) = mpsc::channel::<Message>(16);

        // The pump owns the segment log and returns it when it joins.
        let pump = spawn(async move {
            let mut cumulative = 0u64;
            let mut segments = Vec::new();
            while let Some(cmd) = writer_rx.recv().await {
                match cmd {
                    WriteCommand::Feed {
                        msg: Message::TransferSegment(seg),
                    } => {
                        cumulative += seg.data.len() as u64;
                        segments.push((
                            seg.data.len(),
                            seg.message_flags.start,
                            seg.message_flags.end,
                        ));
                        let end = seg.message_flags.end;
                        let mut message_flags = seg.message_flags;
                        message_flags.reserved |= ack_reserved;
                        _ = ack_tx
                            .send(Message::TransferAck(TransferAckMessage {
                                transfer_id: seg.transfer_id,
                                message_flags,
                                acknowledged_length: cumulative,
                            }))
                            .await;
                        if end {
                            break;
                        }
                    }
                    WriteCommand::Close => break,
                    _ => {}
                }
            }
            segments
        });

        let reader = stream::poll_fn(move |cx| ack_rx.poll_recv(cx)).map(Ok);

        let (mut session, _ingest_rx) = test_session(reader, writer_tx, mtu, 1 << 20);

        // The timeout only bounds a regression; the pump acknowledges at once.
        let refused = timeout(
            Duration::from_secs(5),
            session.send_once(Bytes::from(vec![0u8; bundle_len])),
        )
        .await
        .expect("send_once timed out")
        .expect("send_once failed");
        assert!(refused.is_none(), "transfer must not be refused");
        assert!(
            session.acks.is_empty(),
            "every acknowledgment expectation must be drained"
        );

        drop(session);
        pump.await.unwrap()
    }

    // A bundle at or under the MTU ships as one START+END segment.
    #[tokio::test]
    async fn send_once_single_segment() {
        for len in [500usize, 1000] {
            let segments = run_send_once(len, 1000, 0).await;
            assert_eq!(segments, vec![(len, true, true)]);
        }
    }

    // A larger bundle segments at the MTU with a short final segment, START
    // on the first and END on the last.
    #[tokio::test]
    async fn send_once_segments_and_flags() {
        let segments = run_send_once(1050, 100, 0).await;

        assert_eq!(segments.len(), 11);
        assert!(segments[..10].iter().all(|(size, _, _)| *size == 100));
        assert_eq!(segments[10].0, 50);
        assert_eq!(
            (segments[0].1, segments[0].2),
            (true, false),
            "first segment is START"
        );
        assert!(
            segments[1..10].iter().all(|(_, start, end)| !start && !end),
            "middle segments carry no flags"
        );
        assert_eq!(
            (segments[10].1, segments[10].2),
            (false, true),
            "last segment is END"
        );
    }

    // RFC 9174 Section 5.2.3: a peer's ack is matched on START and END; the
    // reserved bits it mirrors or sets are ignored.
    #[tokio::test]
    async fn send_once_ignores_reserved_bits_in_acks() {
        let segments = run_send_once(250, 100, 0xFC).await;
        assert_eq!(segments.len(), 3);
    }

    // RFC 9174 Section 5.2.4: the transfer past the MRU is refused with
    // NotAcceptable and its remaining segments are swallowed, not rejected
    // one by one.
    #[tokio::test]
    async fn on_transfer_refuses_over_mru_and_swallows_remainder() {
        let (writer_tx, mut written) = stub_writer();
        let (mut session, mut ingest_rx) =
            test_session(empty::<Result<Message, codec::Error>>(), writer_tx, 1024, 8);

        session
            .on_transfer(seg(7, true, false, b"123456"))
            .await
            .unwrap();
        let Ok(Ingest::Ack(ack)) = ingest_rx.try_recv() else {
            panic!("the first segment must be acknowledged")
        };
        assert_eq!(ack.acknowledged_length, 6);

        session
            .on_transfer(seg(7, false, false, b"789"))
            .await
            .unwrap();
        let Ok(Message::TransferRefuse(refuse)) = written.try_recv() else {
            panic!("the over-MRU segment must be refused")
        };
        assert_eq!(refuse.transfer_id, 7);
        assert_eq!(refuse.reason_code, TransferRefuseReasonCode::NotAcceptable);
        assert_eq!(session.refusing, Some(7));
        assert!(session.ingress_bundle.is_none());

        session
            .on_transfer(seg(7, false, false, b"abc"))
            .await
            .unwrap();
        assert!(written.try_recv().is_err());
        assert!(ingest_rx.try_recv().is_err());

        session.on_transfer(seg(7, false, true, b"")).await.unwrap();
        assert!(session.refusing.is_none());
        assert!(written.try_recv().is_err());
        assert!(ingest_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn on_transfer_accepts_exactly_mru_sized_transfer() {
        let (writer_tx, mut written) = stub_writer();
        let (mut session, mut ingest_rx) =
            test_session(empty::<Result<Message, codec::Error>>(), writer_tx, 1024, 8);

        session
            .on_transfer(seg(1, true, true, b"12345678"))
            .await
            .unwrap();
        let Ok(Ingest::Dispatch { bundle, ack, .. }) = ingest_rx.try_recv() else {
            panic!("an exactly-MRU transfer must dispatch")
        };
        assert_eq!(bundle.as_ref(), b"12345678".as_slice());
        assert_eq!(ack.acknowledged_length, 8);
        assert!(ack.message_flags.end);
        assert!(written.try_recv().is_err());
    }

    // Appending the second transfer to the first would dispatch a
    // cross-transfer amalgam to the BPA.
    #[tokio::test]
    async fn on_transfer_second_start_drops_reassembly() {
        let (writer_tx, mut written) = stub_writer();
        let (mut session, mut ingest_rx) = test_session(
            empty::<Result<Message, codec::Error>>(),
            writer_tx,
            1024,
            1 << 20,
        );

        session
            .on_transfer(seg(1, true, false, b"abc"))
            .await
            .unwrap();
        assert!(matches!(ingest_rx.try_recv(), Ok(Ingest::Ack(_))));

        session
            .on_transfer(seg(2, true, false, b"def"))
            .await
            .unwrap();
        let Ok(Message::Reject(reject)) = written.try_recv() else {
            panic!("the out-of-order START must be rejected")
        };
        assert_eq!(reject.reason_code, MessageRejectionReasonCode::Unexpected);
        assert_eq!(reject.rejected_message, MessageType::XFER_SEGMENT as u8);
        assert!(session.ingress_bundle.is_none());
        assert_eq!(session.refusing, Some(2));

        session
            .on_transfer(seg(2, false, true, b"ghi"))
            .await
            .unwrap();
        assert!(session.refusing.is_none());
        assert!(written.try_recv().is_err());
        assert!(ingest_rx.try_recv().is_err());
    }

    // A retransmission reusing the refused transfer id must be reassembled,
    // not swallowed.
    #[tokio::test]
    async fn on_transfer_new_start_clears_refusal_of_same_id() {
        let (writer_tx, mut written) = stub_writer();
        let (mut session, mut ingest_rx) =
            test_session(empty::<Result<Message, codec::Error>>(), writer_tx, 1024, 8);

        session
            .on_transfer(seg(7, true, false, b"123456"))
            .await
            .unwrap();
        session
            .on_transfer(seg(7, false, false, b"789"))
            .await
            .unwrap();
        assert!(matches!(ingest_rx.try_recv(), Ok(Ingest::Ack(_))));
        assert!(matches!(written.try_recv(), Ok(Message::TransferRefuse(_))));
        assert_eq!(session.refusing, Some(7));

        session
            .on_transfer(seg(7, true, false, b"ab"))
            .await
            .unwrap();
        assert!(matches!(ingest_rx.try_recv(), Ok(Ingest::Ack(_))));

        session
            .on_transfer(seg(7, false, true, b"cd"))
            .await
            .unwrap();
        let Ok(Ingest::Dispatch { bundle, .. }) = ingest_rx.try_recv() else {
            panic!("the retransmitted transfer must dispatch")
        };
        assert_eq!(bundle.as_ref(), b"abcd".as_slice());
        assert!(written.try_recv().is_err());
    }

    // RFC 9174 Section 5.1.1: a peer is silent only after twice the keepalive
    // interval, so a keepalive due at exactly one interval never trips it.
    #[tokio::test(start_paused = true)]
    async fn next_msg_filters_keepalives_and_times_out_at_twice_the_interval() {
        let mut reader =
            stream::iter([Ok::<_, codec::Error>(Message::Keepalive)]).chain(stream::pending());
        let interval = Duration::from_secs(5);
        let start = Instant::now();

        let fut = next_msg(&mut reader, Some(interval));
        tokio::pin!(fut);

        // The keepalive was filtered, not returned, and restarted the window.
        tokio::select! {
            r = &mut fut => panic!("next_msg resolved before twice the interval: {r:?}"),
            _ = sleep(interval * 2 - Duration::from_millis(1)) => {}
        }

        let r = fut.await;
        assert_eq!(start.elapsed(), interval * 2);
        assert!(matches!(
            r,
            Err(Error::LocalShutdown(SessionTermReasonCode::IdleTimeout))
        ));
    }
}
