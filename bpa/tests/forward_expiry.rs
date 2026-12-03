use core::{
    num::{NonZeroU64, NonZeroUsize},
    time::Duration,
};
use std::{borrow::Cow, sync::Arc};

// `Receiver` is the BPA stream trait below; flume's channel end is aliased (C20).
use flume::{Receiver as FlumeReceiver, Sender, bounded};
use hardy_async::{channel, sync::spin::Once};
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    cla,
    node_ids::NodeIds,
    services,
    storage::{MetadataMemStorage, MetadataStorage},
    stream::{Receiver, Segment, buffer_stream},
};
// The EID service number is aliased beside the `services` module (C20).
use hardy_bpv7::{
    builder::Builder,
    bundle::{Flags, Id},
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnNodeId, NodeId, Service as ServiceId},
    parse::parse,
    status_report::{AdministrativeRecord, BundleStatusReport, ReasonCode},
};
// `parse` is bpv7's bundle parser above; the CBOR one is written through
// its module (C52).
use hardy_cbor::decode;
use time::OffsetDateTime;
use tokio::time::timeout;

enum Event {
    Streamed { segments: Vec<Segment> },
}

struct CaptureService {
    sink: Once<Box<dyn services::ServiceSink>>,
    events_tx: Sender<Event>,
}

impl CaptureService {
    fn new() -> (Arc<Self>, FlumeReceiver<Event>) {
        let (tx, rx) = bounded(16);
        (
            Arc::new(Self {
                sink: Once::new(),
                events_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl services::Service for CaptureService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn services::ServiceSink>) {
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
        let mut segments = Vec::new();
        loop {
            match stream.recv().await {
                Ok(segment @ Segment::Next(_)) => segments.push(segment),
                Ok(segment @ Segment::Final(_)) => {
                    segments.push(segment);
                    break;
                }
                Err(_) => return Err(services::Error::StreamCancelled),
            }
        }
        let _ = self.events_tx.send(Event::Streamed { segments });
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

struct AcceptingCla {
    sink: Once<Box<dyn cla::Sink>>,
    accepted_tx: Sender<Id>,
}

impl AcceptingCla {
    fn new() -> (Arc<Self>, FlumeReceiver<Id>) {
        let (tx, rx) = bounded(1);
        (
            Arc::new(Self {
                sink: Once::new(),
                accepted_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl cla::Cla for AcceptingCla {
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
        bundle_id: &Id,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        buffer_stream(stream, total_len).await?;
        let _ = self.accepted_tx.send_async(bundle_id.clone()).await;
        Ok(cla::ForwardBundleResult::Accepted)
    }
}

struct IngressCla {
    sink: Once<Box<dyn cla::Sink>>,
}

impl IngressCla {
    fn new() -> Arc<Self> {
        Arc::new(Self { sink: Once::new() })
    }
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

// Event-driven wait; the timeout only bounds a regression.
async fn recv<T>(rx: &FlumeReceiver<T>, secs: u64, what: &str) -> T {
    timeout(Duration::from_secs(secs), rx.recv_async())
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for {what}"))
        .unwrap_or_else(|_| panic!("Channel gone waiting for {what}"))
}

fn decode_report(segments: &[Segment]) -> BundleStatusReport {
    let Some(Segment::Final(report)) = segments.last() else {
        panic!("Expected a whole report bundle");
    };
    let parsed = parse(report.clone()).expect("Failed to parse report bundle");
    let payload = parsed
        .bundle
        .blocks
        .get(&1)
        .unwrap()
        .payload(&parsed.data)
        .expect("Report payload extent out of bounds");
    let AdministrativeRecord::BundleStatusReport(status) =
        decode::parse(payload).expect("Failed to parse admin record");
    status
}

// Companion B's LifetimeExpired report is the signal that the reaper's
// pass ran past A's earlier expiry while A's transfer was still open.
async fn expiry_mid_transfer_rig() -> (
    Bpa,
    Arc<MetadataMemStorage>,
    FlumeReceiver<Event>,
    Arc<AcceptingCla>,
    Id,
) {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let metadata_store = Arc::new(MetadataMemStorage::new(None));
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .metadata_storage(metadata_store.clone())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (reports, reports_rx) = CaptureService::new();
    bpa.register_service(ServiceId::Ipn(9), reports.clone())
        .await
        .unwrap();

    let (cla, accepted_rx) = AcceptingCla::new();
    bpa.register_cla(
        "accepting".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 3,
            })],
        )
        .await
        .unwrap();

    let ingress = IngressCla::new();
    bpa.register_cla(
        "ingress".to_string(),
        ingress.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let (bundle_a, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.3.1".parse().unwrap())
        .with_report_to("ipn:0.1.9".parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .with_lifetime(Duration::from_millis(2000))
        .with_payload(Cow::Borrowed(b"expire me".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let a_id = bundle_a.primary.id;
    assert_eq!(
        ingress
            .sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut Bytes::from(data))
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let accepted_id = recv(&accepted_rx, 5, "the transfer to be accepted").await;
    assert_eq!(accepted_id, a_id);

    let (_, data) = Builder::new("ipn:0.2.2".parse().unwrap(), "ipn:0.1.6".parse().unwrap())
        .with_report_to("ipn:0.1.9".parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .with_lifetime(Duration::from_millis(2000))
        .with_payload(Cow::Borrowed(b"reap me".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    assert_eq!(
        ingress
            .sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut Bytes::from(data))
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let Event::Streamed { segments } = recv(&reports_rx, 10, "a captured report").await;
    let status = decode_report(&segments);
    assert_eq!(
        status.bundle_id.source,
        "ipn:0.2.2".parse::<Eid>().unwrap(),
        "first report must be the parked companion's, not the open transfer's"
    );
    assert!(status.deleted.is_some(), "expected a deletion assertion");
    assert_eq!(status.reason, ReasonCode::LifetimeExpired);

    (bpa, metadata_store, reports_rx, cla, a_id)
}

// shutdown() joins the pools: the barrier for the absences below.
async fn assert_fully_resolved(
    bpa: Bpa,
    metadata_store: &MetadataMemStorage,
    reports_rx: &FlumeReceiver<Event>,
) {
    bpa.shutdown().await;
    assert!(
        reports_rx.is_empty(),
        "an expired bundle was resolved more than once"
    );
    let (live_tx, live_rx) = channel::bounded(16);
    metadata_store
        .poll_expiry(&live_tx)
        .await
        .expect("Failed to poll metadata store");
    drop(live_tx);
    assert!(
        live_rx.recv().await.is_err(),
        "a resolved bundle left live metadata behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_mid_transfer_resolves_once() {
    let (bpa, metadata_store, reports_rx, cla, a_id) = expiry_mid_transfer_rig().await;

    cla.sink
        .get()
        .unwrap()
        .transfer_outcome(&a_id, cla::TransferOutcome::Completed)
        .await
        .unwrap();
    let Event::Streamed { segments } = recv(&reports_rx, 10, "a captured report").await;
    let status = decode_report(&segments);
    assert_eq!(status.bundle_id.source, "ipn:0.2.1".parse::<Eid>().unwrap());
    assert!(status.deleted.is_some(), "expected a deletion assertion");
    assert_eq!(
        status.reason,
        ReasonCode::NoAdditionalInformation,
        "a completed transfer must not be reported as expired"
    );

    assert_fully_resolved(bpa, &metadata_store, &reports_rx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_transfer_expires_at_dispatch() {
    let (bpa, metadata_store, reports_rx, cla, a_id) = expiry_mid_transfer_rig().await;

    cla.sink
        .get()
        .unwrap()
        .transfer_outcome(&a_id, cla::TransferOutcome::Failed)
        .await
        .unwrap();
    let Event::Streamed { segments } = recv(&reports_rx, 10, "a captured report").await;
    let status = decode_report(&segments);
    assert_eq!(status.bundle_id.source, "ipn:0.2.1".parse::<Eid>().unwrap());
    assert!(status.deleted.is_some(), "expected a deletion assertion");
    assert_eq!(status.reason, ReasonCode::LifetimeExpired);

    assert_fully_resolved(bpa, &metadata_store, &reports_rx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_handoffs_do_not_starve_expiry() {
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
        .status_reports(true)
        .poll_channel_depth(NonZeroUsize::new(2).unwrap())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (reports, reports_rx) = CaptureService::new();
    bpa.register_service(ServiceId::Ipn(9), reports.clone())
        .await
        .unwrap();

    let (cla, accepted_rx) = AcceptingCla::new();
    bpa.register_cla(
        "accepting".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 3,
            })],
        )
        .await
        .unwrap();

    let ingress = IngressCla::new();
    bpa.register_cla(
        "ingress".to_string(),
        ingress.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    for (source, destination) in [("ipn:0.2.1", "ipn:0.3.1"), ("ipn:0.2.2", "ipn:0.3.2")] {
        let (_, data) = Builder::new(source.parse().unwrap(), destination.parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(Cow::Borrowed(b"stuck transfer".as_slice()))
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");
        assert_eq!(
            ingress
                .sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut Bytes::from(data))
                .await
                .unwrap(),
            cla::Acceptance::Accepted
        );
        recv(&accepted_rx, 5, "the transfer to be accepted").await;
    }

    let (_, data) = Builder::new("ipn:0.2.3".parse().unwrap(), "ipn:0.1.6".parse().unwrap())
        .with_report_to("ipn:0.1.9".parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .with_lifetime(Duration::from_millis(3000))
        .with_payload(Cow::Borrowed(b"reap me".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    assert_eq!(
        ingress
            .sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut Bytes::from(data))
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let Event::Streamed { segments } = recv(&reports_rx, 15, "the probe's report").await;
    let status = decode_report(&segments);
    assert_eq!(
        status.bundle_id.source,
        "ipn:0.2.3".parse::<Eid>().unwrap(),
        "the probe behind the deferred hand-offs must still be reaped"
    );
    assert!(status.deleted.is_some(), "expected a deletion assertion");
    assert_eq!(status.reason, ReasonCode::LifetimeExpired);

    bpa.shutdown().await;
}
