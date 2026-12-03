use core::{num::NonZeroU64, time::Duration};
use std::{borrow::Cow, sync::Arc};

// `Sender` and `Receiver` are the BPA stream traits below; flume's channel
// ends are aliased (C20).
use flume::{Receiver as FlumeReceiver, Sender as FlumeSender, bounded, unbounded};
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    bundle::{Bundle, BundleMetadata, BundleStatus},
    cla,
    node_ids::NodeIds,
    services,
    storage::{self, MetadataMemStorage, MetadataStorage},
    stream::{Receiver, Segment, Sender},
};
// The EID service number is aliased beside the `services` module (C20).
use hardy_bpv7::{
    builder::Builder,
    bundle::Id,
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnNodeId, NodeId, Service as ServiceId},
    parse::parse,
    status_report::ReasonCode,
};
use time::OffsetDateTime;
use tokio::time::timeout;

struct HoldService {
    sink: Once<Box<dyn services::ServiceSink>>,
    delivered_tx: FlumeSender<Id>,
    started_tx: FlumeSender<()>,
    release_rx: FlumeReceiver<()>,
}

impl HoldService {
    fn new() -> (
        Arc<Self>,
        FlumeReceiver<Id>,
        FlumeReceiver<()>,
        FlumeSender<()>,
    ) {
        let (delivered_tx, delivered_rx) = unbounded();
        let (started_tx, started_rx) = unbounded();
        let (release_tx, release_rx) = bounded(1);
        (
            Arc::new(Self {
                sink: Once::new(),
                delivered_tx,
                started_tx,
                release_rx,
            }),
            delivered_rx,
            started_rx,
            release_tx,
        )
    }
}

#[async_trait]
impl services::Service for HoldService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn services::ServiceSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        _total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        let _ = self.started_tx.send_async(()).await;
        let _ = self.release_rx.recv_async().await;
        loop {
            match stream.recv().await {
                Ok(Segment::Final(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = self.delivered_tx.send_async(bundle_id.clone()).await;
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

struct IngressCla {
    sink: Once<Box<dyn cla::Sink>>,
}

#[async_trait]
impl cla::Cla for IngressCla {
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
        _stream: &mut dyn Receiver<Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        Ok(cla::ForwardBundleResult::Sent)
    }
}

struct PollGate {
    entered_tx: FlumeSender<()>,
    release_rx: FlumeReceiver<()>,
}

#[derive(Debug, PartialEq)]
enum StorageEvent {
    Committed(Id, BundleStatus),
    ServiceQueueReset(Eid),
}

struct ObservedStorage {
    inner: MetadataMemStorage,
    events_tx: FlumeSender<StorageEvent>,
    poll_gate: Option<PollGate>,
}

impl ObservedStorage {
    fn new(poll_gate: Option<PollGate>) -> (Arc<Self>, FlumeReceiver<StorageEvent>) {
        let (events_tx, events_rx) = unbounded();
        (
            Arc::new(Self {
                inner: MetadataMemStorage::new(None),
                events_tx,
                poll_gate,
            }),
            events_rx,
        )
    }
}

#[async_trait]
impl MetadataStorage for ObservedStorage {
    async fn get(&self, bundle_id: &Id) -> storage::Result<Option<Bundle>> {
        self.inner.get(bundle_id).await
    }

    async fn insert(&self, bundle: &Bundle) -> storage::Result<bool> {
        let inserted = self.inner.insert(bundle).await?;
        if inserted {
            let _ = self.events_tx.send(StorageEvent::Committed(
                bundle.bpv7.primary.id.clone(),
                bundle.status.clone(),
            ));
        }
        Ok(inserted)
    }

    async fn swap_status(
        &self,
        bundle_id: &Id,
        expected: &BundleStatus,
        status: &BundleStatus,
    ) -> storage::Result<bool> {
        let swapped = self.inner.swap_status(bundle_id, expected, status).await?;
        if swapped {
            let _ = self
                .events_tx
                .send(StorageEvent::Committed(bundle_id.clone(), status.clone()));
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
        let reset = self.inner.reset_service_queue(service).await?;
        let _ = self
            .events_tx
            .send(StorageEvent::ServiceQueueReset(service.clone()));
        Ok(reset)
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
        if let Some(gate) = &self.poll_gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.recv_async().await;
        }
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

// Event-driven wait; the timeout only bounds a regression.
async fn recv<T>(rx: &FlumeReceiver<T>, what: &str) -> T {
    timeout(Duration::from_secs(5), rx.recv_async())
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for {what}"))
        .unwrap_or_else(|_| panic!("Channel gone waiting for {what}"))
}

async fn await_event(events_rx: &FlumeReceiver<StorageEvent>, expected: &StorageEvent) {
    loop {
        if recv(events_rx, &format!("{expected:?}")).await == *expected {
            return;
        }
    }
}

fn node_ids() -> NodeIds {
    NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap()
}

async fn register_ingress(bpa: &Bpa) -> Arc<IngressCla> {
    let cla = Arc::new(IngressCla { sink: Once::new() });
    bpa.register_cla(
        "ingress".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    cla
}

fn build_bundle(destination: &Eid, payload: &'static [u8]) -> (Id, Bytes) {
    let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), destination.clone())
        .with_lifetime(Duration::from_secs(3600))
        .with_payload(Cow::Borrowed(payload))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let id = parse(Bytes::from(data.clone())).unwrap().bundle.primary.id;
    (id, Bytes::from(data))
}

async fn dispatch(cla: &IngressCla, data: &Bytes) {
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut data.clone())
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unregister_sweeps_queued_deliveries() {
    let (metadata_store, events_rx) = ObservedStorage::new(None);
    let bpa = Bpa::builder()
        .node_ids(node_ids())
        .metadata_storage(metadata_store.clone())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let service_eid: Eid = "ipn:0.1.7".parse().unwrap();
    let (svc_a, delivered_a_rx, started_rx, release_tx) = HoldService::new();
    bpa.register_service(ServiceId::Ipn(7), svc_a.clone())
        .await
        .unwrap();
    let cla = register_ingress(&bpa).await;

    let (_id1, data1) = build_bundle(&service_eid, b"held");
    dispatch(&cla, &data1).await;
    recv(&started_rx, "the held delivery").await;

    let (id2, data2) = build_bundle(&service_eid, b"queued");
    dispatch(&cla, &data2).await;
    await_event(
        &events_rx,
        &StorageEvent::Committed(
            id2.clone(),
            BundleStatus::DeliverPending {
                service: service_eid.clone(),
            },
        ),
    )
    .await;

    svc_a.sink.get().unwrap().unregister().await;
    await_event(
        &events_rx,
        &StorageEvent::ServiceQueueReset(service_eid.clone()),
    )
    .await;
    assert_eq!(
        metadata_store
            .get(&id2)
            .await
            .unwrap()
            .expect("the queued bundle is still stored")
            .status,
        BundleStatus::WaitingForService {
            service: service_eid.clone(),
        }
    );
    release_tx.send(()).expect("Service gone");
    let delivered = recv(&delivered_a_rx, "the held delivery to complete").await;
    assert_ne!(delivered, id2, "the swept bundle must not reach service A");

    let (svc_b, delivered_b_rx, _started_b_rx, release_b_tx) = HoldService::new();
    drop(release_b_tx);
    bpa.register_service(ServiceId::Ipn(7), svc_b.clone())
        .await
        .unwrap();
    let delivered = recv(&delivered_b_rx, "the swept bundle's redelivery").await;
    assert_eq!(
        delivered, id2,
        "the swept bundle is redelivered on registration"
    );

    bpa.shutdown().await;
    assert!(
        delivered_a_rx.is_empty() && delivered_b_rx.is_empty(),
        "no duplicate deliveries"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_does_not_await_the_post_registration_poll() {
    let (entered_tx, entered_rx) = unbounded();
    let (release_tx, release_rx) = bounded::<()>(1);
    let (store, events_rx) = ObservedStorage::new(Some(PollGate {
        entered_tx,
        release_rx,
    }));
    let bpa = Bpa::builder()
        .node_ids(node_ids())
        .metadata_storage(store)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let cla = register_ingress(&bpa).await;
    let service_eid: Eid = "ipn:0.1.9".parse().unwrap();
    let (id, data) = build_bundle(&service_eid, b"parked");
    dispatch(&cla, &data).await;
    await_event(
        &events_rx,
        &StorageEvent::Committed(
            id.clone(),
            BundleStatus::WaitingForService {
                service: service_eid.clone(),
            },
        ),
    )
    .await;

    // The timeout only bounds a regression: an inline await never returns.
    let (svc, delivered_rx, _started_rx, svc_release_tx) = HoldService::new();
    drop(svc_release_tx);
    timeout(
        Duration::from_secs(5),
        bpa.register_service(ServiceId::Ipn(9), svc.clone()),
    )
    .await
    .expect("registration awaited the parked poll: the spawn regressed")
    .unwrap();

    recv(&entered_rx, "the spawned poll to reach storage").await;

    drop(release_tx);
    let delivered = recv(&delivered_rx, "the parked bundle's delivery").await;
    assert_eq!(
        delivered, id,
        "the parked bundle arrives once the poll runs"
    );

    bpa.shutdown().await;
}
