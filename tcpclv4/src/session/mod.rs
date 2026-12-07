use core::{num::NonZeroUsize, time::Duration};
use std::{
    collections::VecDeque,
    io::{self, ErrorKind},
    sync::Arc,
};

use futures::{Stream, StreamExt as _};
use hardy_bpa::cla::{ClaAddress, Sink};
use hardy_bpv7::eid::NodeId;
use tokio::{
    spawn,
    sync::{Semaphore, mpsc},
    time::timeout,
};
use tokio_util::{bytes::BytesMut, sync::CancellationToken};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::{Instrument, Span, instrument};
use tracing::{debug, error};

use crate::codec::{
    self, Message, MessageRejectMessage, MessageRejectionReasonCode, MessageType,
    SessionTermMessage, SessionTermReasonCode, TransferAckMessage, TransferRefuseMessage,
    TransferRefuseReasonCode, TransferSegmentMessage,
};
use crate::registry::SessionRx;

use self::{
    ingest::{IngestCommand, SessionIngest},
    send::XferAck,
    writer::{SendError, WriterHandle},
};

pub(crate) mod establish;
pub(crate) mod ingest;
mod send;
pub(crate) mod writer;

// RFC 9174 Section 5.2.4 sets no bound on how often a peer may ask for a
// transfer again, and each pass re-sends the whole bundle.
const MAX_RETRANSMISSIONS: usize = 4;

/// The terminal outcome of a session or its establishment.
///
/// The run loop's epilogue is the single consumer and dispatches teardown on
/// the variant.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// The peer closed the transport cleanly, so teardown skips the SESS_TERM
    /// exchange.
    #[error("peer closed the connection")]
    PeerHangup,

    /// The peer sent SESS_TERM.
    ///
    /// Teardown completes in-flight transfers and replies per RFC 9174 Section
    /// 6.1.
    #[error("peer has started to end the session: {0:?}")]
    PeerTerminated(SessionTermMessage),

    /// This side is ending the session.
    ///
    /// Teardown sends SESS_TERM with the carried reason and drains the peer's
    /// remaining messages.
    #[error("ending the session: {0:?}")]
    Terminated(SessionTermReasonCode),

    /// The writer task has closed, so teardown skips the SESS_TERM exchange.
    #[error("the writer has closed")]
    WriterClosed,

    /// The ingest task stopped on a dispatch failure.
    ///
    /// The peer keeps the unacknowledged transfer for retransmission, and
    /// teardown sends SESS_TERM (Resource Exhaustion).
    #[error("the ingest task has stopped")]
    IngestStopped,

    /// Transport I/O failed, an `UnexpectedEof` counting as a hangup.
    #[error("transport I/O failed: {0}")]
    Io(#[from] io::Error),

    /// The peer rejected a message this entity sent.
    ///
    /// Answering a MSG_REJECT with another is a livelock, so the session ends
    /// instead (RFC 9174 Section 5.1.2).
    #[error("peer rejected a {rejected_message:#x} message: {reason_code:?}")]
    PeerRejected {
        rejected_message: u8,
        reason_code: MessageRejectionReasonCode,
    },

    /// The peer sent a message type RFC 9174 does not define.
    ///
    /// No message carries a common length prefix, so the stream cannot be
    /// resynchronised past one; the session ends after the MSG_REJECT.
    #[error("peer sent unknown message type {0:#x}")]
    UnknownMessageType(u8),

    /// The peer's bytes are not TCPCLv4, so teardown sends SESS_TERM (Unknown).
    #[error("codec error: {0}")]
    Codec(codec::Error),
}

impl Error {
    /// The `reason` label of the `tcpclv4.session.terminated` metric.
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Error::PeerTerminated(msg) => msg.reason_code.label(),
            Error::Terminated(code) => code.label(),
            Error::WriterClosed => "writer_closed",
            Error::IngestStopped => "ingest_stopped",
            Error::PeerHangup => "hangup",
            Error::Io(e) if e.kind() == ErrorKind::UnexpectedEof => "hangup",
            Error::Io(_) => "io_error",
            Error::Codec(_) => "codec_error",
            Error::PeerRejected { .. } => "peer_rejected",
            Error::UnknownMessageType(_) => "unknown_message_type",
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

impl From<SendError> for Error {
    fn from(e: SendError) -> Self {
        match e {
            SendError::Closed => Error::WriterClosed,
            SendError::Transport(e) => e.into(),
        }
    }
}

/// A free function so a caller can select over it while borrowing other
/// [`Session`] fields.
async fn next_msg<R>(reader: &mut R, keepalive_interval: Option<Duration>) -> Result<Message, Error>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    loop {
        let msg = if let Some(keepalive_interval) = keepalive_interval {
            match timeout(keepalive_interval.saturating_mul(2), reader.next()).await {
                Err(_) => {
                    return Err(Error::Terminated(SessionTermReasonCode::IdleTimeout));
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

/// The outcome of session negotiation (RFC 9174 Section 4.7).
pub struct SessionParameters {
    pub peer_node: Option<NodeId>,
    pub peer_addr: Option<ClaAddress>,
    pub keepalive_interval: Option<Duration>,
    /// The peer's Segment MRU, folded with any local bound.
    ///
    /// Non-zero because a zero would segment a bundle into an endless run of
    /// empty segments; RFC 9174 Section 4.7 refuses the session instead.
    pub segment_mtu: NonZeroUsize,
    /// This entity's Transfer MRU, the bound on what it will reassemble.
    pub transfer_mru: usize,
    /// The peer's Transfer MRU, the bound on what it will accept (RFC 9174
    /// Section 4.6).
    pub peer_transfer_mru: u64,
    /// How long a SESS_TERM exchange may take.
    ///
    /// The keepalive interval cannot serve: RFC 9174 Section 4.6 lets the peer
    /// negotiate it to zero, which would leave teardown unbounded.
    pub teardown_timeout: Duration,
}

// The reader never awaits a transport write or a dispatch: both go through
// bounded queues, so backpressure reaches the peer without stalling
// keepalives.
pub struct Session<R>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    reader: R,
    writer: WriterHandle,
    sink: Arc<dyn Sink>,
    peer_node: Option<NodeId>,
    peer_addr: Option<ClaAddress>,
    keepalive_interval: Option<Duration>,
    segment_mtu: NonZeroUsize,
    transfer_mru: usize,
    peer_transfer_mru: u64,
    teardown_timeout: Duration,
    from_sink: SessionRx,
    transfer_id: u64,
    acks: VecDeque<XferAck>,
    // The transfer being reassembled, keyed by its ID: RFC 9174 Section 5.2.1
    // gives every segment of a transfer the same one.
    ingress_bundle: Option<(u64, BytesMut)>,
    // The transfer whose remaining segments are swallowed after an XFER_REFUSE.
    refusing: Option<u64>,
    ingest_tx: mpsc::Sender<IngestCommand>,
    dispatch_permits: Arc<Semaphore>,
    cancel_token: CancellationToken,
}

impl<R> Session<R>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    pub(super) fn new(
        reader: R,
        writer: WriterHandle,
        sink: Arc<dyn Sink>,
        parameters: SessionParameters,
        from_sink: SessionRx,
        cancel_token: CancellationToken,
    ) -> (Self, mpsc::Receiver<IngestCommand>) {
        let SessionParameters {
            peer_node,
            peer_addr,
            keepalive_interval,
            segment_mtu,
            transfer_mru,
            peer_transfer_mru,
            teardown_timeout,
        } = parameters;
        let (ingest_tx, ingest_rx) = mpsc::channel(SessionIngest::QUEUE_DEPTH);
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
                peer_transfer_mru,
                teardown_timeout,
                from_sink,
                transfer_id: 0,
                acks: VecDeque::new(),
                ingress_bundle: None,
                refusing: None,
                ingest_tx,
                dispatch_permits: Arc::new(Semaphore::new(SessionIngest::MAX_PENDING_DISPATCH)),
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
        // `SendError` converts into the outcome, so `?` cannot skip the closed
        // case.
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

    // RFC 9174 Section 5.2.4: refuse the transfer, and swallow the segments
    // still to come when the refused one was not the last.
    async fn refuse_transfer(
        &mut self,
        transfer_id: u64,
        more_segments: bool,
        reason_code: TransferRefuseReasonCode,
    ) -> Result<(), Error> {
        self.ingress_bundle = None;
        self.refusing = more_segments.then_some(transfer_id);
        // RFC 9174 Section 5.2.4: the refusal follows the acks already queued
        // for the transfers before it.
        self.ingest_tx
            .send(IngestCommand::Refuse(TransferRefuseMessage {
                transfer_id,
                reason_code,
            }))
            .await
            .map_err(|_| {
                debug!("Ingest task has stopped");
                Error::IngestStopped
            })
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn on_transfer(&mut self, msg: TransferSegmentMessage) -> Result<(), Error> {
        if msg.message_flags.start {
            self.refusing = None;
            if self.ingress_bundle.take().is_some() {
                // Appending the new transfer's segments to the old bytes would
                // dispatch a cross-transfer amalgam; its remaining segments are
                // swallowed.
                self.refusing = (!msg.message_flags.end).then_some(msg.transfer_id);
                debug!("Out of order segment received");
                return self.unexpected_msg(MessageType::XFER_SEGMENT).await;
            }
            // RFC 9174 Section 5.2.5: an unknown item with the CRITICAL flag
            // refuses the transfer. This entity understands no transfer
            // extension item types.
            if let Some(item) = msg
                .transfer_extensions
                .iter()
                .find(|extension| extension.flags.critical)
            {
                debug!(
                    "Refusing a transfer carrying unknown critical extension item type {}",
                    item.item_type
                );
                return self
                    .refuse_transfer(
                        msg.transfer_id,
                        !msg.message_flags.end,
                        TransferRefuseReasonCode::ExtensionFailure,
                    )
                    .await;
            }
            self.ingress_bundle = Some((msg.transfer_id, BytesMut::with_capacity(msg.data.len())));
        } else if self.refusing == Some(msg.transfer_id) {
            if msg.message_flags.end {
                self.refusing = None;
            }
            return Ok(());
        }

        let Some((transfer_id, bundle)) = &mut self.ingress_bundle else {
            debug!("Unexpected segment received");
            return self.unexpected_msg(MessageType::XFER_SEGMENT).await;
        };

        // RFC 9174 Section 5.2.1: every segment of a transfer carries the same
        // Transfer ID, so a continuation naming another transfer is not part
        // of this reassembly.
        if *transfer_id != msg.transfer_id {
            let reassembling = *transfer_id;
            debug!(
                "Segment for transfer {} received while reassembling transfer {reassembling}",
                msg.transfer_id
            );
            return self.unexpected_msg(MessageType::XFER_SEGMENT).await;
        }

        if msg.data.len() + bundle.len() > self.transfer_mru {
            // RFC 9174 Section 5.2.4: a bundle past the MRU is refused.
            debug!("Segment received beyond the negotiated MRU");
            return self
                .refuse_transfer(
                    msg.transfer_id,
                    !msg.message_flags.end,
                    TransferRefuseReasonCode::NotAcceptable,
                )
                .await;
        }

        bundle.extend_from_slice(&msg.data);
        let acknowledged_length = bundle.len() as u64;

        metrics::counter!("tcpclv4.segments.received").increment(1);

        // RFC 9174 Section 5.2.3: every XFER_SEGMENT is acknowledged after
        // processing; the ingest task emits acks in arrival order.
        let end = msg.message_flags.end;
        let ack = TransferAckMessage {
            transfer_id: msg.transfer_id,
            message_flags: msg.message_flags,
            acknowledged_length,
        };

        let item = if end {
            // The permit blocks while SessionIngest::MAX_PENDING_DISPATCH bundles await
            // dispatch; keepalives come from the writer task.
            let permit = self
                .dispatch_permits
                .clone()
                .acquire_owned()
                .await
                .trace_expect("Dispatch semaphore closed");
            IngestCommand::Dispatch {
                bundle: self
                    .ingress_bundle
                    .take()
                    .trace_expect("End segment without reassembly buffer")
                    .1
                    .freeze(),
                ack,
                _permit: permit,
            }
        } else {
            IngestCommand::Ack(ack)
        };

        self.ingest_tx.send(item).await.map_err(|_| {
            debug!("Ingest task has stopped");
            Error::IngestStopped
        })
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn terminate(&mut self, reason_code: SessionTermReasonCode) {
        self.from_sink.close();

        // On CLA-wide shutdown the SESS_TERM exchange is skipped; an
        // ingest-stopped session still owes the peer its courtesy message.
        if self.cancel_token.is_cancelled() {
            return;
        }

        let msg = SessionTermMessage {
            reason_code,
            ..Default::default()
        };

        if self.writer.send(Message::SessionTerm(msg)).await.is_ok() {
            let cancel_token = self.cancel_token.clone();
            let teardown_timeout = self.teardown_timeout;
            let drain = async {
                loop {
                    match self.recv_from_peer().await {
                        // RFC 9174 Section 6.1: a crossing SESS_TERM is not
                        // acknowledged; both ends are Ending.
                        Ok(Message::SessionTerm(_)) => break,
                        Ok(Message::TransferSegment(msg)) => {
                            if self.on_transfer(msg).await.is_err() {
                                break;
                            }
                        }
                        Ok(msg) => {
                            if self.unexpected_msg(msg.message_type()).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            };

            // A peer that stops answering must not hold the session open.
            tokio::select! {
                _ = cancel_token.cancelled() => {}
                _ = timeout(teardown_timeout, drain) => {}
            }
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn on_terminate(&mut self, mut msg: SessionTermMessage) {
        self.from_sink.close();

        // RFC 9174 Section 6.1: no new transfers once Ending; a dropped result
        // sender returns the bundle to the pool.
        while self.from_sink.recv().await.is_some() {}

        // RFC 9174 Section 6.1: the reply carries the peer's own reason code.
        msg.message_flags.reply = true;
        if self.writer.send(Message::SessionTerm(msg)).await.is_err() {
            return;
        }

        let cancel_token = self.cancel_token.clone();
        let teardown_timeout = self.teardown_timeout;
        let drain = async {
            // In-flight transfers finish before the session closes, and
            // `on_peer_msg_while_sending` is the matcher that pops `acks`.
            while !self.acks.is_empty() {
                let Ok(msg) = self.recv_from_peer().await else {
                    break;
                };
                // RFC 9174 Section 6.1: a transfer started while Ending is
                // refused outright.
                if let Message::TransferSegment(segment) = &msg
                    && segment.message_flags.start
                {
                    let refusal = Message::TransferRefuse(TransferRefuseMessage {
                        transfer_id: segment.transfer_id,
                        reason_code: TransferRefuseReasonCode::SessionTerminating,
                    });
                    if self.writer.send(refusal).await.is_err() {
                        break;
                    }
                    continue;
                }
                if self.on_peer_msg_while_sending(msg).await.is_err() {
                    break;
                }
            }
        };

        // A peer that never acknowledges must not hold the session open, and
        // CLA shutdown must be able to reclaim the task.
        tokio::select! {
            _ = cancel_token.cancelled() => {}
            _ = timeout(teardown_timeout, drain) => {}
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn recv_from_peer(&mut self) -> Result<Message, Error> {
        match next_msg(&mut self.reader, self.keepalive_interval).await {
            Err(Error::Codec(codec::Error::InvalidMessageType(rejected_message))) => {
                self.reject_unknown_type(rejected_message).await
            }
            r => r,
        }
    }

    // RFC 9174 Section 5.1.2: the peer is told the type was not understood.
    // No TCPCLv4 message is skippable without knowing its type, so the stream
    // cannot be resynchronised and the session ends.
    async fn reject_unknown_type(&mut self, rejected_message: u8) -> Result<Message, Error> {
        self.reject_msg(MessageRejectionReasonCode::UnknownType, rejected_message)
            .await?;
        Err(Error::UnknownMessageType(rejected_message))
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub(super) async fn run(mut self, ingest_rx: mpsc::Receiver<IngestCommand>) {
        let ingest = SessionIngest::new(
            ingest_rx,
            self.sink.clone(),
            self.peer_node.clone(),
            self.peer_addr.clone(),
            self.writer.clone(),
        )
        .run();
        #[cfg(feature = "instrument")]
        let ingest = {
            let span = tracing::trace_span!(parent: None, "session_ingest");
            span.follows_from(Span::current());
            Instrument::instrument(ingest, span)
        };
        // Spawned outside the `TaskPool`: the session joins it before closing.
        let ingest = spawn(ingest);

        let cancel_token = self.cancel_token.clone();
        let e = loop {
            let msg = tokio::select! {
                _ = cancel_token.cancelled() => {
                    Err(Error::Terminated(SessionTermReasonCode::Unknown))
                }
                // The ingest task holds the only receiver, so its end closes
                // the queue.
                _ = self.ingest_tx.closed() => Err(Error::IngestStopped),
                r = self.from_sink.recv() => match r {
                    Some((bundle, result)) => {
                        let Err(e) = self.forward_to_peer(bundle, result).await else {
                            continue;
                        };
                        Err(e)
                    }
                    None => Err(Error::Terminated(SessionTermReasonCode::Unknown)),
                },
                r = next_msg(&mut self.reader, self.keepalive_interval) => r,
            };

            if let Err(e) = match msg {
                Ok(Message::TransferSegment(msg)) => self.on_transfer(msg).await,
                Ok(Message::SessionTerm(msg)) => {
                    debug!("Peer has started to end the session: {msg:?}");
                    Err(Error::PeerTerminated(msg))
                }
                // RFC 9174 Section 5.1.2: answering a MSG_REJECT with another
                // is a livelock between two of these entities.
                Ok(Message::Reject(msg)) => Err(Error::PeerRejected {
                    rejected_message: msg.rejected_message,
                    reason_code: msg.reason_code,
                }),
                Ok(msg) => self.unexpected_msg(msg.message_type()).await,
                Err(Error::Codec(codec::Error::InvalidMessageType(rejected_message))) => {
                    self.reject_unknown_type(rejected_message).await.map(|_| ())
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
            Error::Terminated(session_term_reason_code) => {
                self.terminate(session_term_reason_code).await;
            }
            Error::WriterClosed => {
                debug!("Writer closed, ending session");
            }
            Error::IngestStopped => {
                self.terminate(SessionTermReasonCode::ResourceExhaustion)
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
                self.terminate(SessionTermReasonCode::Unknown).await;
            }
            Error::PeerHangup => {
                debug!("Peer hung up, ending session");
            }
            Error::PeerRejected {
                rejected_message,
                reason_code,
            } => {
                debug!("Peer rejected a {rejected_message:#x} message: {reason_code:?}");
                self.terminate(SessionTermReasonCode::Unknown).await;
            }
            Error::UnknownMessageType(message_type) => {
                debug!("Peer sent unknown message type {message_type:#x}");
                self.terminate(SessionTermReasonCode::Unknown).await;
            }
        }

        // Destructuring drops the ingest sender, so the queue drains before the
        // writer closes.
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
        cla::{self, Acceptance, Segment, TransferOutcome},
        stream::{Receiver, concat_stream},
    };
    use hardy_bpv7::bundle::Id;
    use tokio::time::{Instant, sleep};
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::{
        codec::TransferSegmentMessageFlags, registry::SessionTx, session::writer::WriteCommand,
    };

    // Shared with the connection and entity tests (T17).
    pub struct MockSink {
        fail: bool,
        refuse: bool,
        delay: Option<Duration>,
        pub(super) dispatched: Mutex<Vec<Bytes>>,
    }

    impl MockSink {
        pub fn new(fail: bool, delay: Option<Duration>) -> Self {
            Self {
                fail,
                refuse: false,
                delay,
                dispatched: Mutex::new(Vec::new()),
            }
        }

        pub fn refusing() -> Self {
            Self {
                fail: false,
                refuse: true,
                delay: None,
                dispatched: Mutex::new(Vec::new()),
            }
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

    // The sink's sender is handed back: dropping it reads to the session as
    // the entity closing the session.
    pub(super) fn test_session<R>(
        reader: R,
        writer_tx: mpsc::Sender<WriteCommand>,
        segment_mtu: usize,
        transfer_mru: usize,
    ) -> (Session<R>, mpsc::Receiver<IngestCommand>, SessionTx)
    where
        R: Stream<Item = Result<Message, codec::Error>> + Unpin,
    {
        let (sink_tx, from_sink) = mpsc::channel(1);
        let (session, ingest_rx) = Session::new(
            reader,
            WriterHandle::new(writer_tx),
            Arc::new(MockSink::new(false, None)),
            SessionParameters {
                peer_node: None,
                peer_addr: None,
                keepalive_interval: None,
                segment_mtu: NonZeroUsize::new(segment_mtu).unwrap(),
                transfer_mru,
                peer_transfer_mru: u64::MAX,
                teardown_timeout: Duration::from_secs(1),
            },
            from_sink,
            CancellationToken::new(),
        );
        (session, ingest_rx, sink_tx)
    }

    pub(super) fn stub_writer() -> (mpsc::Sender<WriteCommand>, mpsc::UnboundedReceiver<Message>) {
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

    pub(super) fn seg(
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

    pub(super) fn ack(transfer_id: u64, start: bool, end: bool, len: u64) -> TransferAckMessage {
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

    #[test]
    fn error_conversions_normalize_io() {
        let e: Error = codec::Error::Io(io::Error::other("boom")).into();
        assert!(matches!(e, Error::Io(_)));

        let e: Error = SendError::Closed.into();
        assert!(matches!(e, Error::WriterClosed));

        let e: Error = SendError::Transport(codec::Error::Io(io::Error::other("boom"))).into();
        assert!(matches!(e, Error::Io(_)));
    }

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
        let (mut session, _ingest_rx, _sink_tx) = test_session(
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

    // RFC 9174 Section 6.1: the peer's SESS_TERM is answered with the same
    // reason and the REPLY flag.
    #[tokio::test]
    async fn peer_sess_term_is_answered_with_the_reply_flag() {
        let (writer_tx, mut written) = stub_writer();
        let term = SessionTermMessage {
            reason_code: SessionTermReasonCode::IdleTimeout,
            ..Default::default()
        };
        let reader = stream::iter([Ok(Message::SessionTerm(term.clone()))]);
        let (session, ingest_rx, _sink_tx) = test_session(reader, writer_tx, 1024, 8);

        session.run(ingest_rx).await;

        let mut reply = term;
        reply.message_flags.reply = true;
        assert_eq!(written.recv().await, Some(Message::SessionTerm(reply)));
    }

    // A peer that ends the session and then never acknowledges the transfer
    // in flight holds it open for the teardown timeout and no longer.
    #[tokio::test(start_paused = true)]
    async fn teardown_waits_no_longer_than_its_timeout() {
        let (writer_tx, _written) = stub_writer();
        let reader = stream::iter([Ok(Message::SessionTerm(SessionTermMessage::default()))])
            .chain(stream::pending());
        let (mut session, ingest_rx, _sink_tx) = test_session(reader, writer_tx, 1024, 8);
        session.acks.push_back(XferAck {
            flags: TransferSegmentMessageFlags::default(),
            transfer_id: 0,
            acknowledged_length: 1,
        });

        let start = Instant::now();
        session.run(ingest_rx).await;
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    // RFC 9174 Section 5.2.4.
    #[tokio::test]
    async fn on_transfer_refuses_over_mru_and_swallows_remainder() {
        let (writer_tx, mut written) = stub_writer();
        let (mut session, mut ingest_rx, _sink_tx) =
            test_session(empty::<Result<Message, codec::Error>>(), writer_tx, 1024, 8);

        session
            .on_transfer(seg(7, true, false, b"123456"))
            .await
            .unwrap();
        let Ok(IngestCommand::Ack(ack)) = ingest_rx.try_recv() else {
            panic!("the first segment must be acknowledged")
        };
        assert_eq!(ack.acknowledged_length, 6);

        session
            .on_transfer(seg(7, false, false, b"789"))
            .await
            .unwrap();
        let Ok(IngestCommand::Refuse(refuse)) = ingest_rx.try_recv() else {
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
        let (mut session, mut ingest_rx, _sink_tx) =
            test_session(empty::<Result<Message, codec::Error>>(), writer_tx, 1024, 8);

        session
            .on_transfer(seg(1, true, true, b"12345678"))
            .await
            .unwrap();
        let Ok(IngestCommand::Dispatch { bundle, ack, .. }) = ingest_rx.try_recv() else {
            panic!("an exactly-MRU transfer must dispatch")
        };
        assert_eq!(bundle.as_ref(), b"12345678".as_slice());
        assert_eq!(ack.acknowledged_length, 8);
        assert!(ack.message_flags.end);
        assert!(written.try_recv().is_err());
    }

    #[tokio::test]
    async fn on_transfer_second_start_drops_reassembly() {
        let (writer_tx, mut written) = stub_writer();
        let (mut session, mut ingest_rx, _sink_tx) = test_session(
            empty::<Result<Message, codec::Error>>(),
            writer_tx,
            1024,
            1 << 20,
        );

        session
            .on_transfer(seg(1, true, false, b"abc"))
            .await
            .unwrap();
        assert!(matches!(ingest_rx.try_recv(), Ok(IngestCommand::Ack(_))));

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

    #[tokio::test]
    async fn on_transfer_new_start_clears_refusal_of_same_id() {
        let (writer_tx, mut written) = stub_writer();
        let (mut session, mut ingest_rx, _sink_tx) =
            test_session(empty::<Result<Message, codec::Error>>(), writer_tx, 1024, 8);

        session
            .on_transfer(seg(7, true, false, b"123456"))
            .await
            .unwrap();
        session
            .on_transfer(seg(7, false, false, b"789"))
            .await
            .unwrap();
        assert!(matches!(ingest_rx.try_recv(), Ok(IngestCommand::Ack(_))));
        assert!(matches!(ingest_rx.try_recv(), Ok(IngestCommand::Refuse(_))));
        assert_eq!(session.refusing, Some(7));

        session
            .on_transfer(seg(7, true, false, b"ab"))
            .await
            .unwrap();
        assert!(matches!(ingest_rx.try_recv(), Ok(IngestCommand::Ack(_))));

        session
            .on_transfer(seg(7, false, true, b"cd"))
            .await
            .unwrap();
        let Ok(IngestCommand::Dispatch { bundle, .. }) = ingest_rx.try_recv() else {
            panic!("the retransmitted transfer must dispatch")
        };
        assert_eq!(bundle.as_ref(), b"abcd".as_slice());
        assert!(written.try_recv().is_err());
    }

    // RFC 9174 Section 5.1.1: silence is twice the keepalive interval.
    #[tokio::test(start_paused = true)]
    async fn next_msg_filters_keepalives_and_times_out_at_twice_the_interval() {
        let mut reader =
            stream::iter([Ok::<_, codec::Error>(Message::Keepalive)]).chain(stream::pending());
        let interval = Duration::from_secs(5);
        let start = Instant::now();

        let fut = next_msg(&mut reader, Some(interval));
        tokio::pin!(fut);

        tokio::select! {
            r = &mut fut => panic!("next_msg resolved before twice the interval: {r:?}"),
            _ = sleep(interval * 2 - Duration::from_millis(1)) => {}
        }

        let r = fut.await;
        assert_eq!(start.elapsed(), interval * 2);
        assert!(matches!(
            r,
            Err(Error::Terminated(SessionTermReasonCode::IdleTimeout))
        ));
    }
}
