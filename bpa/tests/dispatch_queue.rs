use core::time::Duration;
use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

// `Sender` and `Receiver` are the BPA stream traits below; flume's channel
// ends are aliased (C20).
use flume::{Receiver as FlumeReceiver, Sender as FlumeSender, bounded, unbounded};
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    bundle::{Bundle, BundleMetadata, BundleStatus},
    node_ids::NodeIds,
    services,
    storage::{self, MetadataMemStorage, MetadataStorage},
    stream::{Receiver, Segment, SendError, Sender},
};
// The EID service number is aliased beside the `services` module (C20).
use hardy_bpv7::{
    builder::Builder,
    bundle::Id,
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnNodeId, NodeId, Service as ServiceId},
    status_report::ReasonCode,
};
use time::OffsetDateTime;
use tokio::time::timeout;

// Event-driven wait; the timeout only bounds a regression.
async fn recv<T>(rx: &FlumeReceiver<T>, what: &str) -> T {
    timeout(Duration::from_secs(10), rx.recv_async())
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for {what}"))
        .unwrap_or_else(|_| panic!("Channel gone waiting for {what}"))
}

#[derive(Default)]
struct VecSink(Mutex<Vec<Bundle>>);

impl VecSink {
    fn into_inner(self) -> Vec<Bundle> {
        self.0.into_inner().unwrap()
    }
}

#[async_trait]
impl Sender<Bundle> for VecSink {
    async fn send(&self, item: Bundle) -> Result<(), SendError<Bundle>> {
        self.0.lock().unwrap().push(item);
        Ok(())
    }
}

struct InjectingStorage {
    inner: MetadataMemStorage,
    queued_tx: FlumeSender<()>,
    arm_rx: FlumeReceiver<()>,
    injected_tx: FlumeSender<()>,
    injected: AtomicBool,
}

impl InjectingStorage {
    fn new() -> (
        Arc<Self>,
        FlumeReceiver<()>,
        FlumeSender<()>,
        FlumeReceiver<()>,
    ) {
        let (queued_tx, queued_rx) = unbounded();
        let (arm_tx, arm_rx) = unbounded();
        let (injected_tx, injected_rx) = unbounded();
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

    async fn start_recovery(&self) -> storage::Result<()> {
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

struct CountingHoldService {
    sink: Once<Box<dyn services::ServiceSink>>,
    deliveries: AtomicUsize,
    started_tx: FlumeSender<()>,
    release_rx: FlumeReceiver<()>,
}

impl CountingHoldService {
    fn new() -> (Arc<Self>, FlumeReceiver<()>, FlumeSender<()>) {
        let (started_tx, started_rx) = unbounded();
        let (release_tx, release_rx) = bounded(1);
        (
            Arc::new(Self {
                sink: Once::new(),
                deliveries: AtomicUsize::new(0),
                started_tx,
                release_rx,
            }),
            started_rx,
            release_tx,
        )
    }
}

#[async_trait]
impl services::Service for CountingHoldService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn services::ServiceSink>) {
        // Dropping the sink unregisters the service.
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        self.deliveries.fetch_add(1, Ordering::SeqCst);
        let _ = self.started_tx.send(());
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
        _kind: services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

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
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .metadata_storage(metadata_store)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (originator, _originator_started_rx, originator_release_tx) = CountingHoldService::new();
    drop(originator_release_tx);
    bpa.register_service(ServiceId::Ipn(9), originator.clone())
        .await
        .unwrap();

    let (_, data) = Builder::new("ipn:0.1.9".parse().unwrap(), "ipn:0.1.7".parse().unwrap())
        .with_lifetime(Duration::from_secs(3600))
        .with_payload(Cow::Borrowed(b"deliver me once".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    originator
        .sink
        .get()
        .unwrap()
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
        .get()
        .unwrap()
        .send(&mut Bytes::from(marker_data))
        .await
        .expect("raw origination failed");

    let (svc, started_rx, release_tx) = CountingHoldService::new();
    bpa.register_service(ServiceId::Ipn(7), svc.clone())
        .await
        .unwrap();
    recv(&queued_rx, "the bundle to queue").await;

    arm_tx.send(()).expect("Storage wrapper gone");
    recv(&injected_rx, "the duplicate injection").await;

    recv(&started_rx, "the delivery to start").await;

    let (marker_svc, marker_started_rx, marker_release_tx) = CountingHoldService::new();
    drop(marker_release_tx);
    bpa.register_service(ServiceId::Ipn(8), marker_svc.clone())
        .await
        .unwrap();
    recv(&marker_started_rx, "the marker delivery").await;

    // shutdown() joins the pools: the barrier for the counts below.
    drop(release_tx);
    bpa.shutdown().await;

    assert_eq!(
        svc.deliveries.load(Ordering::SeqCst),
        1,
        "a stale poller copy must lose the dequeue claim, not redeliver"
    );
    assert_eq!(marker_svc.deliveries.load(Ordering::SeqCst), 1);
}

struct ClaimGate {
    inner: MetadataMemStorage,
    gated: Mutex<Option<Id>>,
    entered_tx: FlumeSender<()>,
    release_rx: FlumeReceiver<()>,
}

impl ClaimGate {
    fn new() -> (Arc<Self>, FlumeReceiver<()>, FlumeSender<()>) {
        let (entered_tx, entered_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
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

    async fn start_recovery(&self) -> storage::Result<()> {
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
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (originator, _originator_started_rx, originator_release_tx) = CountingHoldService::new();
    drop(originator_release_tx);
    bpa.register_service(ServiceId::Ipn(9), originator.clone())
        .await
        .unwrap();

    let (bundle_a, data_a) =
        Builder::new("ipn:0.1.9".parse().unwrap(), "ipn:0.1.7".parse().unwrap())
            .with_lifetime(Duration::from_secs(3600))
            .with_payload(Cow::Borrowed(b"slow claim".as_slice()))
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");
    *metadata_store.gated.lock().unwrap() = Some(bundle_a.primary.id);
    originator
        .sink
        .get()
        .unwrap()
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
        .get()
        .unwrap()
        .send(&mut Bytes::from(data_b))
        .await
        .expect("raw origination failed");

    let (svc_a, a_started_rx, a_release_tx) = CountingHoldService::new();
    drop(a_release_tx);
    bpa.register_service(ServiceId::Ipn(7), svc_a.clone())
        .await
        .unwrap();
    recv(&claim_entered_rx, "A's claim to park").await;

    let (svc_b, b_started_rx, b_release_tx) = CountingHoldService::new();
    drop(b_release_tx);
    bpa.register_service(ServiceId::Ipn(8), svc_b.clone())
        .await
        .unwrap();
    recv(&b_started_rx, "B's delivery while A's claim is held").await;

    claim_release_tx.send(()).expect("Storage wrapper gone");
    recv(&a_started_rx, "A's delivery").await;
    bpa.shutdown().await;

    assert_eq!(svc_a.deliveries.load(Ordering::SeqCst), 1);
    assert_eq!(svc_b.deliveries.load(Ordering::SeqCst), 1);
}
