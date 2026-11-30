//! Dispatch-queue duplicate suppression: the hybrid storage channel is
//! at-least-once, so its poller may re-push a copy of a bundle that the
//! consumer is already processing. The consumer must claim each dequeued
//! bundle out of `DispatchPending` and drop every copy that loses the swap,
//! or a slow service sees the same bundle delivered concurrently more than
//! once.

use core::time::Duration;
use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration as _},
    bundle::{Bundle, BundleMetadata, BundleStatus},
    node_ids::NodeIds,
    service::{
        self, Service, ServiceContext, ServiceFactory, ServiceSink, StatusNotify,
        service_factory_fn,
    },
    storage::{self, MetadataMemStorage, MetadataStorage},
    stream::{Receiver, Segment, SendError, Sender},
};
use hardy_bpv7::{
    builder::Builder,
    bundle::Id,
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnNodeId, NodeId, Service as ServiceId},
    status_report::ReasonCode,
};

mod common;

use common::Registered;

// ---------------------------------------------------------------------------
// A metadata store that replays the poller-duplicate race
// ---------------------------------------------------------------------------

/// Collects a poll into a `Vec` so the injecting wrapper can replay it.
#[derive(Default)]
struct VecSink(Mutex<Vec<Bundle>>);

impl VecSink {
    fn into_inner(self) -> Vec<Bundle> {
        self.0.into_inner().unwrap()
    }
}

#[async_trait]
impl Sender<Bundle> for VecSink {
    async fn send(&self, item: Bundle) -> core::result::Result<(), SendError<Bundle>> {
        self.0.lock().unwrap().push(item);
        Ok(())
    }
}

/// Delegates to [`MetadataMemStorage`], holding the dispatch channel's
/// initial recovery poll open until armed, then answering it with each
/// queued bundle **twice** — the second copy being exactly the stale
/// duplicate the at-least-once channel contract permits the poller to
/// produce while the first copy is in flight.
struct InjectingStorage {
    inner: MetadataMemStorage,
    /// Fires when a bundle lands in `DispatchPending` (the channel send's swap).
    queued_tx: flume::Sender<()>,
    /// The initial `DispatchPending` poll blocks here until the test arms it,
    /// so the bundle under test verifiably rides the storage slow path.
    arm_rx: flume::Receiver<()>,
    /// Fires after the armed poll has pushed the duplicate copies.
    injected_tx: flume::Sender<()>,
    injected: AtomicBool,
}

impl InjectingStorage {
    fn new() -> (
        Arc<Self>,
        flume::Receiver<()>,
        flume::Sender<()>,
        flume::Receiver<()>,
    ) {
        let (queued_tx, queued_rx) = flume::unbounded();
        let (arm_tx, arm_rx) = flume::unbounded();
        let (injected_tx, injected_rx) = flume::unbounded();
        (
            Arc::new(Self {
                inner: MetadataMemStorage::new(None),
                queued_tx,
                arm_rx,
                injected_tx,
                injected: AtomicBool::new(false),
            }),
            queued_rx,
            arm_tx,
            injected_rx,
        )
    }
}

#[async_trait]
impl MetadataStorage for InjectingStorage {
    async fn get(&self, bundle_id: &Id) -> storage::Result<Option<Bundle>> {
        self.inner.get(bundle_id).await
    }

    async fn insert(&self, bundle: &Bundle) -> storage::Result<bool> {
        self.inner.insert(bundle).await
    }

    async fn swap_status(
        &self,
        bundle_id: &Id,
        expected: &BundleStatus,
        status: &BundleStatus,
    ) -> storage::Result<bool> {
        let swapped = self.inner.swap_status(bundle_id, expected, status).await?;
        if swapped && *status == BundleStatus::DispatchPending {
            let _ = self.queued_tx.send(());
        }
        Ok(swapped)
    }

    async fn tombstone_if(&self, bundle_id: &Id, expected: &BundleStatus) -> storage::Result<bool> {
        self.inner.tombstone_if(bundle_id, expected).await
    }

    async fn tombstone(&self, bundle_id: &Id) -> storage::Result<()> {
        self.inner.tombstone(bundle_id).await
    }

    async fn start_recovery(&self) {
        self.inner.start_recovery().await
    }

    async fn confirm_exists(
        &self,
        bundle_id: &Id,
    ) -> storage::Result<Option<(BundleMetadata, BundleStatus)>> {
        self.inner.confirm_exists(bundle_id).await
    }

    async fn remove_unconfirmed(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        self.inner.remove_unconfirmed(stream).await
    }

    async fn reset_peer_queue(&self, peer: u32) -> storage::Result<u64> {
        self.inner.reset_peer_queue(peer).await
    }

    async fn reset_peer_ack_pending(&self, peer: u32) -> storage::Result<u64> {
        self.inner.reset_peer_ack_pending(peer).await
    }

    async fn reset_service_queue(&self, service: &Eid) -> storage::Result<u64> {
        self.inner.reset_service_queue(service).await
    }

    async fn poll_expiry(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        self.inner.poll_expiry(stream).await
    }

    async fn poll_waiting(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        self.inner.poll_waiting(stream).await
    }

    async fn poll_service_waiting(
        &self,
        source: Eid,
        stream: &dyn Sender<Bundle>,
    ) -> storage::Result<()> {
        self.inner.poll_service_waiting(source, stream).await
    }

    async fn poll_adu_fragments(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
    ) -> storage::Result<()> {
        self.inner.poll_adu_fragments(stream, status).await
    }

    async fn poll_pending(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
        limit: usize,
    ) -> storage::Result<()> {
        if *status == BundleStatus::DispatchPending && !self.injected.load(Ordering::SeqCst) {
            let _ = self.arm_rx.recv_async().await;
            self.injected.store(true, Ordering::SeqCst);

            let collected = VecSink::default();
            self.inner.poll_pending(&collected, status, limit).await?;
            for bundle in collected.into_inner() {
                let duplicate = bundle.clone();
                if stream.send(bundle).await.is_err() || stream.send(duplicate).await.is_err() {
                    break;
                }
            }
            let _ = self.injected_tx.send(());
            return Ok(());
        }
        self.inner.poll_pending(stream, status, limit).await
    }
}

// ---------------------------------------------------------------------------
// A service that holds every delivery open and counts invocations
// ---------------------------------------------------------------------------

/// Holds each delivery open until the release sender is dropped, so the
/// bundle under test stays in flight while the poller injects its duplicate.
struct CountingHoldService {
    sink: Arc<dyn ServiceSink>,
    deliveries: AtomicUsize,
    started_tx: flume::Sender<()>,
    release_rx: flume::Receiver<()>,
}

impl CountingHoldService {
    fn factory(
        registered: Arc<Registered<Self>>,
    ) -> (impl ServiceFactory, flume::Receiver<()>, flume::Sender<()>) {
        let (started_tx, started_rx) = flume::unbounded();
        let (release_tx, release_rx) = flume::bounded(1);
        (
            service_factory_fn(move |cx: ServiceContext| {
                let service = Arc::new(Self {
                    sink: cx.sink,
                    deliveries: AtomicUsize::new(0),
                    started_tx,
                    release_rx,
                });
                registered.set(&service);
                Ok(service)
            }),
            started_rx,
            release_tx,
        )
    }
}

#[async_trait]
impl Service for CountingHoldService {
    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: time::OffsetDateTime,
        _total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> service::Result<()> {
        self.deliveries.fetch_add(1, Ordering::SeqCst);
        let _ = self.started_tx.send(());
        // Released by channel closure, so a wrongly-delivered duplicate
        // completes and is counted rather than hanging the test.
        let _ = self.release_rx.recv_async().await;
        loop {
            match stream.recv().await {
                Ok(Segment::Final(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
    }
}

// ---------------------------------------------------------------------------

/// A stale queued-status copy re-pushed by the channel's storage poller
/// while the bundle is mid-delivery must lose the consumer's dequeue claim:
/// the service sees exactly one delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_poller_duplicate_never_redelivers() {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let (metadata_store, queued_rx, arm_tx, injected_rx) = InjectingStorage::new();
    // Deliveries run on per-service channels, not the dispatch processing
    // pool, so the held delivery cannot starve the marker's; a duplicate
    // that wrongly survived the dispatch dequeue claim would queue behind
    // the held delivery and be counted when it is released below.
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .metadata_storage(metadata_store)
        .build();
    bpa.start(false).await;

    // Both originate and fresh CLA arrivals now route at their doors and
    // execute directly, so the dispatch queue (and the DispatchPending
    // state this rig arms) belongs to the re-dispatch paths. The feeder
    // here is the service-registration poll: bundles originated to a
    // not-yet-registered service park WaitingForService, and registering
    // the service pushes them through `dispatch_bundle` into the queue.
    let registered_originator = Registered::empty();
    let (service, _originator_started_rx, originator_release_tx) =
        CountingHoldService::factory(registered_originator.clone());
    drop(originator_release_tx);
    bpa.register_service(Some(ServiceId::Ipn(9)), Box::new(service))
        .await
        .unwrap();
    let originator = registered_originator.get();

    let (_, data) = Builder::new("ipn:0.1.9".parse().unwrap(), "ipn:0.1.7".parse().unwrap())
        .with_lifetime(Duration::from_secs(3600))
        .with_payload(Cow::Borrowed(b"deliver me once".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    originator
        .sink
        .send(&mut Bytes::from(data))
        .await
        .expect("raw origination failed");
    let (_, marker_data) = Builder::new("ipn:0.1.9".parse().unwrap(), "ipn:0.1.8".parse().unwrap())
        .with_lifetime(Duration::from_secs(3600))
        .with_payload(Cow::Borrowed(b"marker".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    originator
        .sink
        .send(&mut Bytes::from(marker_data))
        .await
        .expect("raw origination failed");

    // The service under test holds its deliveries open. Registering it
    // recovers the parked bundle through poll_service_waiting →
    // dispatch_bundle, which parks it in DispatchPending on the storage
    // slow path — the channel's initial recovery poll is still blocked on
    // the arm signal, keeping the fast path closed. (Every timeout below
    // only bounds a regression.)
    let registered_svc = Registered::empty();
    let (service, started_rx, release_tx) = CountingHoldService::factory(registered_svc.clone());
    bpa.register_service(Some(ServiceId::Ipn(7)), Box::new(service))
        .await
        .unwrap();
    let svc = registered_svc.get();
    tokio::time::timeout(tokio::time::Duration::from_secs(10), queued_rx.recv_async())
        .await
        .expect("Timed out waiting for the bundle to queue")
        .expect("Storage wrapper gone");

    // Arm the poll: it recovers the queued bundle and pushes it twice.
    arm_tx.send(()).expect("Storage wrapper gone");
    tokio::time::timeout(
        tokio::time::Duration::from_secs(10),
        injected_rx.recv_async(),
    )
    .await
    .expect("Timed out waiting for the duplicate injection")
    .expect("Storage wrapper gone");

    // The first copy wins the dequeue claim and is delivered (and held).
    tokio::time::timeout(
        tokio::time::Duration::from_secs(10),
        started_rx.recv_async(),
    )
    .await
    .expect("Timed out waiting for the delivery to start")
    .expect("Holding service gone");

    // Register the marker service: its registration poll pushes the parked
    // marker bundle into the dispatch queue strictly after the injected
    // duplicate (the injection completed above), so once the marker's
    // delivery starts, the duplicate has been dequeued into its own claim
    // task while the first delivery is verifiably still held; the claim's
    // resolution itself is enforced by the shutdown barrier below, which
    // joins the processing pool.
    let registered_marker = Registered::empty();
    let (service, marker_started_rx, marker_release_tx) =
        CountingHoldService::factory(registered_marker.clone());
    drop(marker_release_tx);
    bpa.register_service(Some(ServiceId::Ipn(8)), Box::new(service))
        .await
        .unwrap();
    let marker_svc = registered_marker.get();
    tokio::time::timeout(
        tokio::time::Duration::from_secs(10),
        marker_started_rx.recv_async(),
    )
    .await
    .expect("Timed out waiting for the marker delivery")
    .expect("Marker service gone");

    // Only now release the held delivery and drain the pipeline. shutdown()
    // is the barrier: it joins the dispatcher pools, so every spawned
    // delivery has completed (and been counted) by the time it returns — no
    // quiet window is involved.
    drop(release_tx);
    bpa.shutdown().await;

    assert_eq!(
        svc.deliveries.load(Ordering::SeqCst),
        1,
        "a stale poller copy must lose the dequeue claim, not redeliver"
    );
    assert_eq!(marker_svc.deliveries.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// A metadata store that parks one bundle's dequeue claim
// ---------------------------------------------------------------------------

/// Delegates to [`MetadataMemStorage`], parking the dequeue claim
/// (`DispatchPending` → `Dispatching`) of one designated bundle until
/// released, so the test can prove other bundles' claims proceed
/// concurrently.
struct ClaimGate {
    inner: MetadataMemStorage,
    gated: Mutex<Option<Id>>,
    entered_tx: flume::Sender<()>,
    release_rx: flume::Receiver<()>,
}

impl ClaimGate {
    fn new() -> (Arc<Self>, flume::Receiver<()>, flume::Sender<()>) {
        let (entered_tx, entered_rx) = flume::unbounded();
        let (release_tx, release_rx) = flume::unbounded();
        (
            Arc::new(Self {
                inner: MetadataMemStorage::new(None),
                gated: Mutex::new(None),
                entered_tx,
                release_rx,
            }),
            entered_rx,
            release_tx,
        )
    }
}

#[async_trait]
impl MetadataStorage for ClaimGate {
    async fn get(&self, bundle_id: &Id) -> storage::Result<Option<Bundle>> {
        self.inner.get(bundle_id).await
    }

    async fn insert(&self, bundle: &Bundle) -> storage::Result<bool> {
        self.inner.insert(bundle).await
    }

    async fn swap_status(
        &self,
        bundle_id: &Id,
        expected: &BundleStatus,
        status: &BundleStatus,
    ) -> storage::Result<bool> {
        // One-shot: the channel is at-least-once, so a poller-recovered
        // second copy of the gated bundle must not park here too and strand
        // itself past the single release.
        let gate =
            *expected == BundleStatus::DispatchPending && *status == BundleStatus::Dispatching && {
                let mut gated = self.gated.lock().unwrap();
                if gated.as_ref() == Some(bundle_id) {
                    *gated = None;
                    true
                } else {
                    false
                }
            };
        if gate {
            let _ = self.entered_tx.send(());
            let _ = self.release_rx.recv_async().await;
        }
        self.inner.swap_status(bundle_id, expected, status).await
    }

    async fn tombstone_if(&self, bundle_id: &Id, expected: &BundleStatus) -> storage::Result<bool> {
        self.inner.tombstone_if(bundle_id, expected).await
    }

    async fn tombstone(&self, bundle_id: &Id) -> storage::Result<()> {
        self.inner.tombstone(bundle_id).await
    }

    async fn start_recovery(&self) {
        self.inner.start_recovery().await
    }

    async fn confirm_exists(
        &self,
        bundle_id: &Id,
    ) -> storage::Result<Option<(BundleMetadata, BundleStatus)>> {
        self.inner.confirm_exists(bundle_id).await
    }

    async fn remove_unconfirmed(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        self.inner.remove_unconfirmed(stream).await
    }

    async fn reset_peer_queue(&self, peer: u32) -> storage::Result<u64> {
        self.inner.reset_peer_queue(peer).await
    }

    async fn reset_peer_ack_pending(&self, peer: u32) -> storage::Result<u64> {
        self.inner.reset_peer_ack_pending(peer).await
    }

    async fn reset_service_queue(&self, service: &Eid) -> storage::Result<u64> {
        self.inner.reset_service_queue(service).await
    }

    async fn poll_expiry(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        self.inner.poll_expiry(stream).await
    }

    async fn poll_waiting(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        self.inner.poll_waiting(stream).await
    }

    async fn poll_service_waiting(
        &self,
        source: Eid,
        stream: &dyn Sender<Bundle>,
    ) -> storage::Result<()> {
        self.inner.poll_service_waiting(source, stream).await
    }

    async fn poll_adu_fragments(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
    ) -> storage::Result<()> {
        self.inner.poll_adu_fragments(stream, status).await
    }

    async fn poll_pending(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
        limit: usize,
    ) -> storage::Result<()> {
        self.inner.poll_pending(stream, status, limit).await
    }
}

/// The dequeue claim runs inside the pooled processing task, so one
/// bundle's slow claim write must not serialize the whole dispatch queue:
/// a second bundle is claimed and delivered while the first claim is still
/// in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_claim_does_not_serialize_dispatch() {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let (metadata_store, claim_entered_rx, claim_release_tx) = ClaimGate::new();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .metadata_storage(metadata_store.clone())
        .build();
    bpa.start(false).await;

    // Originate and CLA arrivals route at their doors, so the dispatch
    // queue belongs to the re-dispatch paths: originate to not-yet-
    // registered services (parking WaitingForService), then register them
    // — each registration poll pushes its bundle through dispatch_bundle
    // into the queue.
    let registered_originator = Registered::empty();
    let (service, _originator_started_rx, originator_release_tx) =
        CountingHoldService::factory(registered_originator.clone());
    drop(originator_release_tx);
    bpa.register_service(Some(ServiceId::Ipn(9)), Box::new(service))
        .await
        .unwrap();
    let originator = registered_originator.get();

    let (bundle_a, data_a) =
        Builder::new("ipn:0.1.9".parse().unwrap(), "ipn:0.1.7".parse().unwrap())
            .with_lifetime(Duration::from_secs(3600))
            .with_payload(Cow::Borrowed(b"slow claim".as_slice()))
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");
    *metadata_store.gated.lock().unwrap() = Some(bundle_a.primary.id);
    originator
        .sink
        .send(&mut Bytes::from(data_a))
        .await
        .expect("raw origination failed");
    let (_, data_b) = Builder::new("ipn:0.1.9".parse().unwrap(), "ipn:0.1.8".parse().unwrap())
        .with_lifetime(Duration::from_secs(3600))
        .with_payload(Cow::Borrowed(b"overtakes".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    originator
        .sink
        .send(&mut Bytes::from(data_b))
        .await
        .expect("raw origination failed");

    // Both services complete deliveries immediately. Registering A's
    // service queues A, whose dequeue claim parks at the gate.
    let registered_a = Registered::empty();
    let (service, a_started_rx, a_release_tx) = CountingHoldService::factory(registered_a.clone());
    drop(a_release_tx);
    bpa.register_service(Some(ServiceId::Ipn(7)), Box::new(service))
        .await
        .unwrap();
    let svc_a = registered_a.get();
    tokio::time::timeout(
        tokio::time::Duration::from_secs(10),
        claim_entered_rx.recv_async(),
    )
    .await
    .expect("Timed out waiting for A's claim to park")
    .expect("Storage wrapper gone");

    // B's registration queues B while A's claim is verifiably still held:
    // its delivery starting is the proof that claims overlap. (The timeout
    // only bounds a regression — an inline claim would serialize B behind
    // A.)
    let registered_b = Registered::empty();
    let (service, b_started_rx, b_release_tx) = CountingHoldService::factory(registered_b.clone());
    drop(b_release_tx);
    bpa.register_service(Some(ServiceId::Ipn(8)), Box::new(service))
        .await
        .unwrap();
    let svc_b = registered_b.get();
    tokio::time::timeout(
        tokio::time::Duration::from_secs(10),
        b_started_rx.recv_async(),
    )
    .await
    .expect("Timed out waiting for B's delivery while A's claim is held")
    .expect("Service B gone");

    // Release A and drain: shutdown joins the pools, so A's delivery has
    // completed by the time it returns.
    claim_release_tx.send(()).expect("Storage wrapper gone");
    tokio::time::timeout(
        tokio::time::Duration::from_secs(10),
        a_started_rx.recv_async(),
    )
    .await
    .expect("Timed out waiting for A's delivery")
    .expect("Service A gone");
    bpa.shutdown().await;

    assert_eq!(svc_a.deliveries.load(Ordering::SeqCst), 1);
    assert_eq!(svc_b.deliveries.load(Ordering::SeqCst), 1);
}
