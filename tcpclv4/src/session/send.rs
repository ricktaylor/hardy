use futures::Stream;
use hardy_bpa::cla::TransferOutcome;
use tokio::sync::oneshot;
use tokio_util::bytes::Bytes;
use tracing::debug;
#[cfg(feature = "instrument")]
use tracing::instrument;

use crate::{
    codec::{
        self, Message, MessageRejectionReasonCode, MessageType, SessionTermReasonCode,
        TransferRefuseReasonCode, TransferSegmentMessage, TransferSegmentMessageFlags,
    },
    session::{Error, MAX_RETRANSMISSIONS, Session, next_msg},
};

// RFC 9174 Section 5.2.3: an ack echoes its segment's flags and the
// cumulative length; the queue is the matcher, so acks must arrive in this
// order.
pub(super) struct XferAck {
    pub(super) flags: TransferSegmentMessageFlags,
    pub(super) transfer_id: u64,
    pub(super) acknowledged_length: usize,
}

pub(super) enum SendState {
    Continue,
    Refused(TransferRefuseReasonCode),
}

impl<R> Session<R>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub(super) async fn on_peer_msg_while_sending(
        &mut self,
        msg: Message,
    ) -> Result<SendState, Error> {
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

                Err(Error::Terminated(SessionTermReasonCode::Unknown))
            }
            Message::TransferRefuse(msg) => {
                if let Some(ack) = self.acks.front() {
                    if ack.transfer_id == msg.transfer_id {
                        // RFC 9174 Section 5.2.4: no XFER_ACK follows a
                        // refusal.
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

                Err(Error::Terminated(SessionTermReasonCode::Unknown))
            }
            Message::Reject(msg) => {
                // RFC 9174 Section 5.1.2: a MSG_REJECT reports a message this
                // peer would not accept. Answering one with another is a
                // livelock between two of these entities, so the session ends.
                Err(Error::PeerRejected {
                    rejected_message: msg.rejected_message,
                    reason_code: msg.reason_code,
                })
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
            flags,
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

        // A full writer must never stop the reader: acknowledgments keep
        // flowing, and two peers writing at once do not deadlock. Inbound is
        // polled first so peer traffic drains between segments. The handle is
        // cloned so the write permit holds no borrow of `self`.
        let writer = self.writer.clone();
        while let Some(segment) = msg.take() {
            tokio::select! {
                biased;
                r = next_msg(&mut self.reader, self.keepalive_interval) => {
                    msg = Some(segment);
                    match r {
                        Err(Error::Codec(codec::Error::InvalidMessageType(rejected_message))) => {
                            self.reject_unknown_type(rejected_message).await?;
                        }
                        r => {
                            if let SendState::Refused(reason) =
                                self.on_peer_msg_while_sending(r?).await?
                            {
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

        // The transfer is complete, and the bundle deletable by the local BPA,
        // only once the peer has acknowledged all of it.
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
        // RFC 9174 Section 5.2.1: every segment carries the same Transfer ID.
        let transfer_id = self.transfer_id;
        self.transfer_id += 1;

        let mut start = true;
        let mut cumulative_acknowledged_length = 0usize;

        while bundle.len() > self.segment_mtu.get() {
            let segment = bundle.split_to(self.segment_mtu.get());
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
    pub(super) async fn forward_to_peer(
        &mut self,
        bundle: Bytes,
        result: oneshot::Sender<TransferOutcome>,
    ) -> Result<(), Error> {
        // RFC 9174 Section 5.2.1: a Transfer ID is allocated without rollover.
        if self.transfer_id == u64::MAX {
            debug!("Out of Transfer Ids, closing session");
            return Err(Error::Terminated(SessionTermReasonCode::ResourceExhaustion));
        }

        // RFC 9174 Section 4.6: no transfer to this peer is longer than the
        // Transfer MRU it advertised, so an oversized bundle fails here rather
        // than on the wire.
        if bundle.len() as u64 > self.peer_transfer_mru {
            debug!(
                "Bundle of {} octets exceeds the peer's transfer MRU of {}",
                bundle.len(),
                self.peer_transfer_mru
            );
            metrics::counter!("tcpclv4.transfers.over_peer_mru").increment(1);
            _ = result.send(TransferOutcome::Failed);
            return Ok(());
        }

        for _ in 0..MAX_RETRANSMISSIONS {
            match self.send_once(bundle.clone()).await? {
                None | Some(TransferRefuseReasonCode::Completed) => {
                    metrics::counter!("tcpclv4.transfers.sent").increment(1);
                    _ = result.send(TransferOutcome::Completed);
                    return Ok(());
                }
                // RFC 9174 Section 5.2.4: the peer wants the transfer again.
                Some(TransferRefuseReasonCode::Retransmit) => continue,
                Some(TransferRefuseReasonCode::NoResources) => {
                    return Err(Error::Terminated(SessionTermReasonCode::ResourceExhaustion));
                }
                // RFC 9174 Section 5.2.4: the TCPCL has no required behaviour
                // for the remaining codes beyond passing the refusal up; the
                // session stays healthy.
                Some(reason_code) => {
                    debug!("Peer refused the transfer: {reason_code:?}");
                    _ = result.send(TransferOutcome::Failed);
                    return Ok(());
                }
            }
        }

        debug!("Peer asked for retransmission {MAX_RETRANSMISSIONS} times, ending session");
        Err(Error::Terminated(SessionTermReasonCode::ResourceExhaustion))
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use futures::stream::{self, StreamExt as _, empty};
    use tokio::{spawn, sync::mpsc, time::timeout};

    use super::*;
    use crate::{
        codec::{MessageRejectMessage, TransferAckMessage, TransferRefuseMessage},
        session::{
            tests::{ack, stub_writer, test_session},
            writer::WriteCommand,
        },
    };

    // Stale expectations would desynchronise the acknowledgment matcher.
    #[tokio::test]
    async fn refuse_clears_all_expectations_for_refused_transfer() {
        let (writer_tx, _writer_rx) = mpsc::channel(16);
        let (mut session, _ingest_rx, _sink_tx) = test_session(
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

    // Acks are generated from received segments, never precomputed, so the
    // test cannot drift from the production framing.
    async fn run_send_once(
        bundle_len: usize,
        mtu: usize,
        ack_reserved: u8,
    ) -> Vec<(usize, bool, bool)> {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let (ack_tx, mut ack_rx) = mpsc::channel::<Message>(16);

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

        let (mut session, _ingest_rx, _sink_tx) = test_session(reader, writer_tx, mtu, 1 << 20);

        // The timeout only bounds a regression.
        let refusal = timeout(
            Duration::from_secs(5),
            session.send_once(Bytes::from(vec![0u8; bundle_len])),
        )
        .await
        .expect("send_once timed out")
        .expect("send_once failed");
        assert!(refusal.is_none(), "transfer must not be refused");
        assert!(
            session.acks.is_empty(),
            "every acknowledgment expectation must be drained"
        );
        // RFC 9174 Section 5.2.1: the next transfer takes the next ID.
        assert_eq!(session.transfer_id, 1);

        drop(session);
        pump.await.unwrap()
    }

    #[tokio::test]
    async fn send_once_single_segment() {
        for len in [500usize, 1000] {
            let segments = run_send_once(len, 1000, 0).await;
            assert_eq!(segments, vec![(len, true, true)]);
        }
    }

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

    // RFC 9174 Section 5.2.3: the ack that releases a bundle must name its
    // transfer, mirror its START and END flags and carry its cumulative
    // length; anything else is answered MSG_REJECT and ends the session.
    #[tokio::test]
    async fn ack_matcher_rejects_every_mismatch() {
        let expected = |session: &mut Session<_>| {
            session.acks.push_back(XferAck {
                flags: TransferSegmentMessageFlags {
                    start: true,
                    end: true,
                    reserved: 0,
                },
                transfer_id: 3,
                acknowledged_length: 10,
            });
        };

        for (transfer_id, end, acknowledged_length) in [(4, true, 10), (3, false, 10), (3, true, 9)]
        {
            let (writer_tx, mut written) = stub_writer();
            let (mut session, _ingest_rx, _sink_tx) =
                test_session(empty::<Result<Message, codec::Error>>(), writer_tx, 1024, 8);
            expected(&mut session);

            let r = session
                .on_peer_msg_while_sending(Message::TransferAck(ack(
                    transfer_id,
                    true,
                    end,
                    acknowledged_length,
                )))
                .await;
            assert!(
                matches!(r, Err(Error::Terminated(SessionTermReasonCode::Unknown))),
                "({transfer_id}, {end}, {acknowledged_length}) must end the session"
            );
            assert_eq!(
                written.recv().await,
                Some(Message::Reject(MessageRejectMessage {
                    reason_code: MessageRejectionReasonCode::Unexpected,
                    rejected_message: MessageType::XFER_ACK as u8,
                }))
            );
        }

        let (writer_tx, mut written) = stub_writer();
        let (mut session, _ingest_rx, _sink_tx) =
            test_session(empty::<Result<Message, codec::Error>>(), writer_tx, 1024, 8);
        expected(&mut session);
        let r = session
            .on_peer_msg_while_sending(Message::TransferAck(ack(3, true, true, 10)))
            .await;
        assert!(matches!(r, Ok(SendState::Continue)));
        assert!(session.acks.is_empty());
        assert!(written.try_recv().is_err());
    }
}
