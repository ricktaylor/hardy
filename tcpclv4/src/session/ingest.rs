use std::sync::Arc;

use hardy_bpa::cla::{Acceptance, ClaAddress, Sink};
use hardy_bpv7::eid::NodeId;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio_util::bytes::Bytes;
use tracing::{debug, warn};

use crate::{
    codec::{Message, TransferAckMessage, TransferRefuseMessage, TransferRefuseReasonCode},
    session::writer::WriterHandle,
};

// Every ack flows through the queue so they leave in segment-arrival order
// while a dispatch is in flight.
pub enum IngestCommand {
    Ack(TransferAckMessage),
    // RFC 9174 Section 5.2.4: a refusal follows the acks of the transfers
    // before it, so it travels the same queue.
    Refuse(TransferRefuseMessage),
    // The final acknowledgment hands responsibility for the bundle to this
    // node, so it waits for the dispatch.
    Dispatch {
        bundle: Bytes,
        ack: TransferAckMessage,
        _permit: OwnedSemaphorePermit,
    },
}

/// Runs in its own task so a dispatch blocked on the BPA does not stop the
/// session reader.
pub(super) struct SessionIngest {
    queue: mpsc::Receiver<IngestCommand>,
    sink: Arc<dyn Sink>,
    peer_node: Option<NodeId>,
    peer_addr: Option<ClaAddress>,
    writer: WriterHandle,
}

impl SessionIngest {
    // Past this many queued acknowledgments and bundles the reader stops
    // draining the socket.
    pub(super) const QUEUE_DEPTH: usize = 128;

    // Each pending bundle may hold transfer_mru bytes, so the bound is small:
    // at the 1 GiB default it still allows 2 GiB held per session.
    pub(super) const MAX_PENDING_DISPATCH: usize = 2;

    pub(super) fn new(
        queue: mpsc::Receiver<IngestCommand>,
        sink: Arc<dyn Sink>,
        peer_node: Option<NodeId>,
        peer_addr: Option<ClaAddress>,
        writer: WriterHandle,
    ) -> Self {
        Self {
            queue,
            sink,
            peer_node,
            peer_addr,
            writer,
        }
    }

    // A dispatch fault ends the task, and the session reads the closed queue
    // as its own cue to close: with keepalives off, both ends could otherwise
    // wait forever. An undispatched transfer is never acknowledged, so the
    // peer keeps the bundle and retransmits.
    pub(super) async fn run(mut self) {
        let Self {
            ref mut queue,
            ref sink,
            ref peer_node,
            ref peer_addr,
            ref writer,
        } = self;

        while let Some(command) = queue.recv().await {
            let ack = match command {
                IngestCommand::Ack(ack) => ack,
                IngestCommand::Refuse(refusal) => {
                    if writer.feed(Message::TransferRefuse(refusal)).await.is_err() {
                        debug!("Writer closed, stopping ingest");
                        return;
                    }
                    continue;
                }
                IngestCommand::Dispatch {
                    mut bundle,
                    ack,
                    _permit,
                } => {
                    // Reassembled whole before dispatch; a streaming implementation
                    // would dispatch segments as they arrive
                    // (bpa/docs/streaming_pipeline_design.md).
                    match sink
                        .dispatch(peer_node.as_ref(), peer_addr.as_ref(), &mut bundle)
                        .await
                    {
                        Ok(Acceptance::Accepted) => {
                            metrics::counter!("tcpclv4.transfers.received").increment(1);
                            ack
                        }
                        Ok(Acceptance::Refused) => {
                            // The final ack is withheld, so the peer keeps the
                            // bundle.
                            debug!("BPA refused bundle acceptance, refusing transfer");
                            metrics::counter!("tcpclv4.transfers.dispatch_refused").increment(1);
                            if writer
                                .feed(Message::TransferRefuse(TransferRefuseMessage {
                                    transfer_id: ack.transfer_id,
                                    reason_code: TransferRefuseReasonCode::NotAcceptable,
                                }))
                                .await
                                .is_err()
                            {
                                debug!("Writer closed, stopping ingest");
                                return;
                            }
                            continue;
                        }
                        Err(e) => {
                            warn!("CLA dispatch failed: {e:?}");
                            return;
                        }
                    }
                }
            };

            if writer.feed(Message::TransferAck(ack)).await.is_err() {
                debug!("Writer closed, stopping ingest");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use tokio::{spawn, sync::Semaphore};

    use super::*;
    use crate::session::{
        tests::{MockSink, ack},
        writer::WriteCommand,
    };

    // The paused clock ends the dispatch's delay only once ingest has read
    // every queued message.
    #[tokio::test(start_paused = true)]
    async fn ingest_preserves_ack_order_across_dispatch() {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let writer = WriterHandle::new(writer_tx);
        let sink = Arc::new(MockSink::new(false, Some(Duration::from_millis(20))));
        let permits = Arc::new(Semaphore::new(SessionIngest::MAX_PENDING_DISPATCH));

        let (tx, rx) = mpsc::channel(SessionIngest::QUEUE_DEPTH);
        let task = spawn(SessionIngest::new(rx, sink.clone(), None, None, writer).run());

        tx.send(IngestCommand::Ack(ack(0, true, false, 100)))
            .await
            .unwrap();
        tx.send(IngestCommand::Dispatch {
            bundle: Bytes::from_static(b"bundle-0"),
            ack: ack(0, false, true, 200),
            _permit: permits.clone().acquire_owned().await.unwrap(),
        })
        .await
        .unwrap();
        tx.send(IngestCommand::Ack(ack(1, true, false, 50)))
            .await
            .unwrap();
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

    #[tokio::test]
    async fn ingest_stops_unacknowledged_on_dispatch_failure() {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let writer = WriterHandle::new(writer_tx);
        let sink = Arc::new(MockSink::new(true, None));
        let permits = Arc::new(Semaphore::new(SessionIngest::MAX_PENDING_DISPATCH));

        let (tx, rx) = mpsc::channel(SessionIngest::QUEUE_DEPTH);
        let task = spawn(SessionIngest::new(rx, sink, None, None, writer).run());

        tx.send(IngestCommand::Dispatch {
            bundle: Bytes::from_static(b"lost"),
            ack: ack(0, true, true, 4),
            _permit: permits.clone().acquire_owned().await.unwrap(),
        })
        .await
        .unwrap();

        task.await.unwrap();

        tx.closed().await;
        assert!(
            tx.send(IngestCommand::Ack(ack(1, true, false, 1)))
                .await
                .is_err()
        );

        assert!(writer_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn ingest_stops_on_writer_close() {
        let (writer_tx, writer_rx) = mpsc::channel(16);
        drop(writer_rx);
        let writer = WriterHandle::new(writer_tx);

        let (tx, rx) = mpsc::channel(SessionIngest::QUEUE_DEPTH);
        let task = spawn(
            SessionIngest::new(rx, Arc::new(MockSink::new(false, None)), None, None, writer).run(),
        );

        tx.send(IngestCommand::Ack(ack(0, true, false, 1)))
            .await
            .unwrap();
        task.await.unwrap();

        tx.closed().await;
        assert!(
            tx.send(IngestCommand::Ack(ack(1, false, true, 2)))
                .await
                .is_err()
        );
    }

    // Refusing per bundle ends the over-cap reconnect loop.
    #[tokio::test]
    async fn ingest_refusal_withholds_ack_without_teardown() {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let writer = WriterHandle::new(writer_tx);
        let sink = Arc::new(MockSink::refusing());
        let permits = Arc::new(Semaphore::new(SessionIngest::MAX_PENDING_DISPATCH));

        let (tx, rx) = mpsc::channel(SessionIngest::QUEUE_DEPTH);
        let task = spawn(SessionIngest::new(rx, sink.clone(), None, None, writer).run());

        tx.send(IngestCommand::Dispatch {
            bundle: Bytes::from_static(b"over-cap"),
            ack: ack(0, true, true, 8),
            _permit: permits.clone().acquire_owned().await.unwrap(),
        })
        .await
        .unwrap();
        tx.send(IngestCommand::Ack(ack(1, true, false, 1)))
            .await
            .unwrap();
        drop(tx);
        task.await.unwrap();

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
}
