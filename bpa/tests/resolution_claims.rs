//! Every resolution that deletes a bundle's data claims the bundle first,
//! with the conditional tombstone, and deletes the data only once the claim
//! has won. The reaper expires bundles whoever owns them, so a resolution
//! can lose that claim to it; the loser then neither deletes the data nor
//! tells anyone of the bundle. Claiming first also means a crash between
//! the two leaves unrecorded data, which is garbage, never a live record
//! whose data is gone.
//!
//! The storage doubles log each claim, each unconditional tombstone and each
//! data deletion in order, and can lose a chosen bundle's claim to a rival
//! resolver, as the reaper would win it.

use core::num::NonZeroU64;
use std::{
    borrow::Cow,
    sync::{Arc, Mutex},
};

use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    bundle::{Bundle, BundleStatus},
    cla,
    node_ids::NodeIds,
    routing::{RouteAction, RoutingAgent, RoutingSink},
    services,
    storage::{
        BundleMemStorage, BundleStorage, ConfirmResponse, MetadataMemStorage, MetadataStorage,
        RecoveryResponse, Result as StorageResult,
    },
    stream::{Receiver, Segment, Sender},
};
use hardy_bpv7::{
    builder::Builder,
    bundle::{Flags, Id},
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnNodeId, NodeId, Service},
    status_report::{AdministrativeRecord, BundleStatusReport, ReasonCode, StatusAssertion},
};
use hardy_cbor::encode::emit;

#[derive(Clone, Debug, PartialEq)]
enum Op {
    // A record stored, or a status swapped in, with the status it now holds.
    Status(Id, BundleStatus),
    Save(Arc<str>),
    Claim { id: Id, won: bool },
    Tombstone(Id),
    Delete(Arc<str>),
}

// The operations both doubles log, in order, and each one as it happens.
struct OpLog {
    ops: Mutex<Vec<Op>>,
    op_tx: flume::Sender<Op>,
}

impl OpLog {
    fn push(&self, op: Op) {
        self.ops.lock().unwrap().push(op.clone());
        let _ = self.op_tx.send(op);
    }

    // The claims, tombstones and deletions of the bundle `id` stored as
    // `storage_name`, in order.
    fn resolution_of(&self, id: &Id, storage_name: &str) -> Vec<Op> {
        self.ops
            .lock()
            .unwrap()
            .iter()
            .filter(|op| match op {
                Op::Status(..) | Op::Save(_) => false,
                Op::Claim { id: claimed, .. } | Op::Tombstone(claimed) => claimed == id,
                Op::Delete(name) => &**name == storage_name,
            })
            .cloned()
            .collect()
    }

    // The storage name of the one bundle the test saves.
    fn saved_name(&self) -> Arc<str> {
        let names: Vec<Arc<str>> = self
            .ops
            .lock()
            .unwrap()
            .iter()
            .filter_map(|op| match op {
                Op::Save(name) => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names.len(), 1, "the test saves one bundle");
        names[0].clone()
    }
}

struct LoggedStorage {
    inner: BundleMemStorage,
    log: Arc<OpLog>,
}

#[async_trait]
impl BundleStorage for LoggedStorage {
    async fn recover(&self, stream: &dyn Sender<RecoveryResponse>) -> StorageResult<()> {
        self.inner.recover(stream).await
    }

    async fn load(&self, storage_name: &str) -> StorageResult<Option<Bytes>> {
        self.inner.load(storage_name).await
    }

    async fn save(&self, data: Bytes) -> StorageResult<Arc<str>> {
        let storage_name = self.inner.save(data).await?;
        self.log.push(Op::Save(storage_name.clone()));
        Ok(storage_name)
    }

    async fn delete(&self, storage_name: &str) -> StorageResult<()> {
        self.log.push(Op::Delete(storage_name.into()));
        self.inner.delete(storage_name).await
    }
}

struct LoggedMetadata {
    inner: MetadataMemStorage,
    log: Arc<OpLog>,
    // The bundle whose claim a rival resolver wins: it is tombstoned, and
    // the claim reports the loss.
    rival: Mutex<Option<Id>>,
}

#[async_trait]
impl MetadataStorage for LoggedMetadata {
    async fn get(&self, bundle_id: &Id) -> StorageResult<Option<Bundle>> {
        self.inner.get(bundle_id).await
    }

    async fn insert(&self, bundle: &Bundle) -> StorageResult<bool> {
        let inserted = self.inner.insert(bundle).await?;
        if inserted {
            self.log
                .push(Op::Status(bundle.id().clone(), bundle.status.clone()));
        }
        Ok(inserted)
    }

    async fn swap_status(
        &self,
        bundle_id: &Id,
        expected: &BundleStatus,
        status: &BundleStatus,
    ) -> StorageResult<bool> {
        let swapped = self.inner.swap_status(bundle_id, expected, status).await?;
        if swapped {
            self.log.push(Op::Status(bundle_id.clone(), status.clone()));
        }
        Ok(swapped)
    }

    async fn tombstone_if(&self, bundle_id: &Id, expected: &BundleStatus) -> StorageResult<bool> {
        let won = if self.rival.lock().unwrap().as_ref() == Some(bundle_id) {
            self.inner.tombstone(bundle_id).await?;
            false
        } else {
            self.inner.tombstone_if(bundle_id, expected).await?
        };
        self.log.push(Op::Claim {
            id: bundle_id.clone(),
            won,
        });
        Ok(won)
    }

    async fn tombstone(&self, bundle_id: &Id) -> StorageResult<()> {
        self.log.push(Op::Tombstone(bundle_id.clone()));
        self.inner.tombstone(bundle_id).await
    }

    async fn start_recovery(&self) -> StorageResult<()> {
        self.inner.start_recovery().await
    }

    async fn confirm_exists(&self, bundle_id: &Id) -> StorageResult<Option<ConfirmResponse>> {
        self.inner.confirm_exists(bundle_id).await
    }

    async fn remove_unconfirmed(&self, stream: &dyn Sender<Bundle>) -> StorageResult<()> {
        self.inner.remove_unconfirmed(stream).await
    }

    async fn reset_peer_queue(&self, peer: u32) -> StorageResult<u64> {
        self.inner.reset_peer_queue(peer).await
    }

    async fn reset_peer_ack_pending(&self, peer: u32) -> StorageResult<u64> {
        self.inner.reset_peer_ack_pending(peer).await
    }

    async fn reset_service_queue(&self, service: &Eid) -> StorageResult<u64> {
        self.inner.reset_service_queue(service).await
    }

    async fn poll_expiry(&self, stream: &dyn Sender<Bundle>) -> StorageResult<()> {
        self.inner.poll_expiry(stream).await
    }

    async fn poll_waiting(&self, stream: &dyn Sender<Bundle>) -> StorageResult<()> {
        self.inner.poll_waiting(stream).await
    }

    async fn poll_service_waiting(
        &self,
        source: Eid,
        stream: &dyn Sender<Bundle>,
    ) -> StorageResult<()> {
        self.inner.poll_service_waiting(source, stream).await
    }

    async fn poll_adu_fragments(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
    ) -> StorageResult<()> {
        self.inner.poll_adu_fragments(stream, status).await
    }

    async fn poll_pending(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
        limit: usize,
    ) -> StorageResult<()> {
        self.inner.poll_pending(stream, status, limit).await
    }
}

struct ArrivalCla {
    sink: hardy_async::sync::spin::Once<Box<dyn cla::Sink>>,
}

#[async_trait]
impl cla::Cla for ArrivalCla {
    async fn on_register(
        &self,
        sink: Box<dyn cla::Sink>,
        _node_ids: &[NodeId],
        _max_bundle_size: Option<NonZeroU64>,
    ) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn forward(
        &self,
        _lane: Option<u32>,
        _cla_addr: &cla::ClaAddress,
        _bundle_id: &Id,
        _total_len: u64,
        _stream: &mut dyn Receiver<cla::Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        unreachable!("no peer is ever added")
    }
}

// An application that signals each status notification it receives.
struct NotifiedApp {
    // Held: dropping the sink unregisters the application.
    sink: hardy_async::sync::spin::Once<Box<dyn services::ApplicationSink>>,
    notified_tx: flume::Sender<services::StatusNotify>,
}

#[async_trait]
impl services::Application for NotifiedApp {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn services::ApplicationSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: time::OffsetDateTime,
        _ack_requested: bool,
        _total_len: u64,
        _stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        kind: services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
        let _ = self.notified_tx.send(kind);
    }
}

// A routing agent that hands its sink to the test.
struct SinkAgent {
    sink: hardy_async::sync::spin::Once<Box<dyn RoutingSink>>,
}

#[async_trait]
impl RoutingAgent for SinkAgent {
    async fn on_register(&self, sink: Box<dyn RoutingSink>, _node_ids: &[NodeId]) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}
}

struct Node {
    bpa: Bpa,
    cla: Arc<ArrivalCla>,
    log: Arc<OpLog>,
    op_rx: flume::Receiver<Op>,
    metadata: Arc<LoggedMetadata>,
}

// A started BPA as ipn:0.1 on the logging doubles, with a CLA to arrive on.
async fn node() -> Node {
    let (op_tx, op_rx) = flume::unbounded();
    let log = Arc::new(OpLog {
        ops: Mutex::new(Vec::new()),
        op_tx,
    });
    let metadata = Arc::new(LoggedMetadata {
        inner: MetadataMemStorage::new(None),
        log: log.clone(),
        rival: Mutex::new(None),
    });
    let storage = Arc::new(LoggedStorage {
        inner: BundleMemStorage::new(None, None),
        log: log.clone(),
    });
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .bundle_storage(storage)
        .no_cache()
        .metadata_storage(metadata.clone())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let cla = Arc::new(ArrivalCla {
        sink: hardy_async::sync::spin::Once::new(),
    });
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    Node {
        bpa,
        cla,
        log,
        op_rx,
        metadata,
    }
}

impl Node {
    async fn arrive(&self, data: Box<[u8]>) {
        assert_eq!(
            self.cla
                .sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut Bytes::from(data))
                .await
                .unwrap(),
            cla::Acceptance::Accepted
        );
    }

    // Waits for the first logged operation `matches` accepts, returning it.
    async fn op(&self, matches: impl Fn(&Op) -> bool) -> Op {
        loop {
            // Event-driven wait; the timeout only bounds a regression.
            let op =
                tokio::time::timeout(tokio::time::Duration::from_secs(5), self.op_rx.recv_async())
                    .await
                    .expect("Timeout waiting for the storage operation")
                    .expect("Channel closed");
            if matches(&op) {
                return op;
            }
        }
    }
}

// Registers an application at ipn:0.1.42, returning it, which must be held,
// and its notifications.
async fn register_app(bpa: &Bpa) -> (Arc<NotifiedApp>, flume::Receiver<services::StatusNotify>) {
    let (notified_tx, notified_rx) = flume::unbounded();
    let app = Arc::new(NotifiedApp {
        sink: hardy_async::sync::spin::Once::new(),
        notified_tx,
    });
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();
    (app, notified_rx)
}

// A delivery report from ipn:0.2's administrative endpoint about a bundle
// ipn:0.1.42 sent: its id and its encoding.
fn delivery_report() -> (Id, Box<[u8]>) {
    let (record, ()) = emit(&AdministrativeRecord::BundleStatusReport(
        BundleStatusReport {
            bundle_id: Id {
                source: "ipn:0.1.42".parse().unwrap(),
                timestamp: CreationTimestamp::now(),
                fragment_info: None,
            },
            delivered: Some(StatusAssertion(None)),
            ..Default::default()
        },
    ));
    let (built, data) = Builder::new("ipn:0.2.0".parse().unwrap(), "ipn:0.1.0".parse().unwrap())
        .with_flags(Flags {
            is_admin_record: true,
            ..Default::default()
        })
        .with_payload(Cow::Owned(record))
        .build(CreationTimestamp::now())
        .unwrap();
    (built.primary.id, data)
}

// A bundle from ipn:0.2 to ipn:0.9.1, for which no route exists until the
// test adds one: its id and its encoding.
fn unroutable_bundle() -> (Id, Box<[u8]>) {
    let (built, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.9.1".parse().unwrap())
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    (built.primary.id, data)
}

/// A consumed status report is claimed, then its data deleted, and the
/// claim is the only tombstone written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumed_status_report_is_claimed_before_its_data_is_deleted() {
    let node = node().await;
    let (_app, notified_rx) = register_app(&node.bpa).await;
    let (id, data) = delivery_report();

    node.arrive(data).await;
    let Op::Delete(storage_name) = node.op(|op| matches!(op, Op::Delete(_))).await else {
        unreachable!()
    };

    node.bpa.shutdown().await;
    assert_eq!(
        node.log.resolution_of(&id, &storage_name),
        vec![
            Op::Claim {
                id: id.clone(),
                won: true
            },
            Op::Delete(storage_name.clone()),
        ]
    );
    assert_eq!(
        notified_rx.drain().collect::<Vec<_>>(),
        vec![services::StatusNotify::Delivered]
    );
}

/// A status report whose claim a rival resolver wins notifies no one and
/// leaves the data to the winner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_report_whose_claim_is_lost_notifies_no_one() {
    let node = node().await;
    let (_app, notified_rx) = register_app(&node.bpa).await;
    let (id, data) = delivery_report();
    *node.metadata.rival.lock().unwrap() = Some(id.clone());

    node.arrive(data).await;
    node.op(|op| matches!(op, Op::Status(status_id, _) if *status_id == id))
        .await;
    let storage_name = node.log.saved_name();
    node.op(|op| matches!(op, Op::Claim { id: claimed, .. } if *claimed == id))
        .await;

    // The completed shutdown is the barrier proving the absences.
    node.bpa.shutdown().await;
    assert_eq!(
        node.log.resolution_of(&id, &storage_name),
        vec![Op::Claim {
            id: id.clone(),
            won: false
        }]
    );
    assert!(notified_rx.is_empty(), "a lost claim notifies no one");
}

/// A bundle a reasonless Drop route resolves is claimed, then its data
/// deleted, and the claim is the only tombstone written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reasonless_route_drop_is_claimed_before_its_data_is_deleted() {
    let node = node().await;
    let agent = Arc::new(SinkAgent {
        sink: hardy_async::sync::spin::Once::new(),
    });
    node.bpa
        .register_routing_agent("drop".to_string(), agent.clone())
        .await
        .unwrap();
    let (id, data) = unroutable_bundle();

    node.arrive(data).await;
    node.op(|op| matches!(op, Op::Status(status_id, BundleStatus::Waiting) if *status_id == id))
        .await;
    let storage_name = node.log.saved_name();
    agent
        .sink
        .get()
        .unwrap()
        .add_route("ipn:0.9.*".parse().unwrap(), RouteAction::Drop(None), 1)
        .await
        .unwrap();
    node.op(|op| matches!(op, Op::Delete(name) if *name == storage_name))
        .await;

    node.bpa.shutdown().await;
    assert_eq!(
        node.log.resolution_of(&id, &storage_name),
        vec![
            Op::Claim {
                id: id.clone(),
                won: true
            },
            Op::Delete(storage_name.clone()),
        ]
    );
}

/// A reasonless Drop route whose claim a rival resolver wins leaves the
/// data to the winner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reasonless_route_drop_whose_claim_is_lost_deletes_nothing() {
    let node = node().await;
    let agent = Arc::new(SinkAgent {
        sink: hardy_async::sync::spin::Once::new(),
    });
    node.bpa
        .register_routing_agent("drop".to_string(), agent.clone())
        .await
        .unwrap();
    let (id, data) = unroutable_bundle();
    *node.metadata.rival.lock().unwrap() = Some(id.clone());

    node.arrive(data).await;
    node.op(|op| matches!(op, Op::Status(status_id, BundleStatus::Waiting) if *status_id == id))
        .await;
    let storage_name = node.log.saved_name();
    agent
        .sink
        .get()
        .unwrap()
        .add_route("ipn:0.9.*".parse().unwrap(), RouteAction::Drop(None), 1)
        .await
        .unwrap();
    node.op(|op| matches!(op, Op::Claim { id: claimed, .. } if *claimed == id))
        .await;

    // The completed shutdown is the barrier proving the absence.
    node.bpa.shutdown().await;
    assert_eq!(
        node.log.resolution_of(&id, &storage_name),
        vec![Op::Claim {
            id: id.clone(),
            won: false
        }]
    );
}
