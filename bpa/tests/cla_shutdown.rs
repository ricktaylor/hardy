//! A transfer a CLA answers `Sent` while the BPA shuts down is settled
//! before `shutdown()` returns, and a bundle still queued behind it when the
//! CLA stops returns to `Waiting` without being offered.

use core::{num::NonZeroU64, time::Duration};
use std::{borrow::Cow, sync::Arc};

use flume::{Sender, unbounded};
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    bundle::BundleStatus,
    cla::{self, Acceptance, Cla, ClaAddress, ClaInit, ForwardBundleResult, Sink},
    node_ids::NodeIds,
    storage::{MetadataMemStorage, MetadataStorage},
    stream::{self, Segment},
};
use hardy_bpv7::{
    builder::Builder,
    bundle::Id,
    creation_timestamp::CreationTimestamp,
    eid::{IpnNodeId, NodeId},
};
use tokio::time::{sleep, timeout};

// Reports each offer, then answers `Sent` after a timer. On the paused
// clock a timer elapses only when the runtime is idle. The answer arrives
// after everything the BPA does without waiting for it.
struct LateSentCla {
    sink: Once<Box<dyn Sink>>,
    offered_tx: Sender<Id>,
}

#[async_trait]
impl Cla for LateSentCla {
    async fn on_register(
        &self,
        sink: Box<dyn Sink>,
        _node_ids: &[NodeId],
        _max_bundle_size: Option<NonZeroU64>,
    ) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn forward(
        &self,
        _lane: Option<u32>,
        _cla_addr: &ClaAddress,
        bundle_id: &Id,
        _total_len: u64,
        _stream: &mut dyn stream::Receiver<Segment>,
    ) -> cla::Result<ForwardBundleResult> {
        let _ = self.offered_tx.send(bundle_id.clone());
        sleep(Duration::from_secs(1)).await;
        Ok(ForwardBundleResult::Sent)
    }
}

fn build_bundle(destination: &str) -> (Id, Bytes) {
    let (bundle, data) = Builder::new("ipn:0.3.1".parse().unwrap(), destination.parse().unwrap())
        .with_payload(Cow::Borrowed(b"payload".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    (bundle.primary.id, Bytes::from(data))
}

// Node ipn:0.1, with a `LateSentCla` peer for ipn:0.2.
async fn start_node(
    metadata: Arc<MetadataMemStorage>,
) -> (Bpa, Arc<LateSentCla>, flume::Receiver<Id>) {
    let bpa = Bpa::builder()
        .node_ids(
            NodeIds::try_from(
                [NodeId::Ipn(IpnNodeId {
                    allocator_id: 0,
                    node_number: 1,
                })]
                .as_slice(),
            )
            .unwrap(),
        )
        .metadata_storage(metadata)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (offered_tx, offered_rx) = unbounded();
    let cla = Arc::new(LateSentCla {
        sink: Once::new(),
        offered_tx,
    });
    bpa.register_cla("late".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            ClaAddress::Private("peer".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            })],
        )
        .await
        .unwrap();
    (bpa, cla, offered_rx)
}

// The status of `bundle_id`'s live record, or `None` once it is tombstoned.
async fn stored_status(metadata: &MetadataMemStorage, bundle_id: &Id) -> Option<BundleStatus> {
    metadata
        .get(bundle_id)
        .await
        .unwrap()
        .map(|bundle| bundle.status)
}

// The peer withdrawal at shutdown returns each `ForwardAckPending` bundle
// of the peer to `Waiting`. A transfer still in the CLA's `forward` must
// resolve its claim before the withdrawal. Otherwise its `Sent` loses and a
// restart offers the bundle again. The poller is busy with that transfer
// until the join. The bundle queued behind it is still queued when the CLA
// stops, and it returns to `Waiting` without being offered.
#[tokio::test(start_paused = true)]
async fn shutdown_settles_a_transfer_sent_while_it_runs() {
    let metadata = Arc::new(MetadataMemStorage::new(None));
    let (bpa, cla, offered_rx) = start_node(metadata.clone()).await;
    let sink = cla.sink.get().unwrap();

    // A CLA dispatch routes and queues on the caller's task. Each bundle is
    // in its peer queue when `dispatch` returns. The timeout only bounds a
    // regression.
    let (sent_id, mut sent_data) = build_bundle("ipn:0.2.1");
    assert_eq!(
        sink.dispatch(None, None, &mut sent_data).await.unwrap(),
        Acceptance::Accepted
    );
    assert_eq!(
        timeout(Duration::from_secs(5), offered_rx.recv_async())
            .await
            .expect("Timeout waiting for the first offer")
            .unwrap(),
        sent_id
    );
    let (queued_id, mut queued_data) = build_bundle("ipn:0.2.2");
    assert_eq!(
        sink.dispatch(None, None, &mut queued_data).await.unwrap(),
        Acceptance::Accepted
    );

    // The completed shutdown is the barrier for every assertion below.
    bpa.shutdown().await;
    assert!(
        offered_rx.is_empty(),
        "the queued bundle must not be offered"
    );
    assert_eq!(
        stored_status(&metadata, &sent_id).await,
        None,
        "the `Sent` transfer's record must be tombstoned"
    );
    assert_eq!(
        stored_status(&metadata, &queued_id).await,
        Some(BundleStatus::Waiting)
    );
}
