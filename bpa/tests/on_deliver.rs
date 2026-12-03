use core::{num::NonZeroU64, time::Duration};
use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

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
// `Duration` is core's above; time's is aliased (C20).
use time::{Duration as TimeDuration, OffsetDateTime};
use tokio::time::timeout;

enum Event {
    Received(Id, Bytes),
    Streamed {
        bundle_id: Id,
        segments: Vec<Segment>,
        total_len: u64,
    },
    Failed,
}

struct StreamingService {
    sink: Once<Box<dyn services::ServiceSink>>,
    events_tx: Sender<Event>,
    failing: AtomicBool,
}

impl StreamingService {
    fn new(failing: bool) -> (Arc<Self>, FlumeReceiver<Event>) {
        let (tx, rx) = bounded(16);
        (
            Arc::new(Self {
                sink: Once::new(),
                events_tx: tx,
                failing: AtomicBool::new(failing),
            }),
            rx,
        )
    }
}

#[async_trait]
impl services::Service for StreamingService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn services::ServiceSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        if self.failing.load(Ordering::SeqCst) {
            let _ = self.events_tx.send(Event::Failed);
            return Err(services::Error::StreamCancelled);
        }
        let mut segments = Vec::new();
        loop {
            match stream.recv().await {
                Ok(segment @ Segment::Next(_)) => segments.push(segment),
                Ok(segment @ Segment::Final(_)) => {
                    segments.push(segment);
                    break;
                }
                Err(_) => {
                    let _ = self.events_tx.send(Event::Failed);
                    return Err(services::Error::StreamCancelled);
                }
            }
        }
        let _ = self.events_tx.send(Event::Streamed {
            bundle_id: bundle_id.clone(),
            segments,
            total_len,
        });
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

struct BufferedService {
    sink: Once<Box<dyn services::ServiceSink>>,
    events_tx: Sender<Event>,
}

impl BufferedService {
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
impl services::Service for BufferedService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn services::ServiceSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        let data = buffer_stream(stream, total_len).await?;
        let _ = self
            .events_tx
            .send(Event::Received(bundle_id.clone(), data));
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

struct HoldingService {
    sink: Once<Box<dyn services::ServiceSink>>,
    failing: bool,
    started_tx: Sender<()>,
    release_rx: FlumeReceiver<()>,
}

impl HoldingService {
    fn new(failing: bool) -> (Arc<Self>, FlumeReceiver<()>, Sender<()>) {
        let (started_tx, started_rx) = bounded(1);
        let (release_tx, release_rx) = bounded(1);
        (
            Arc::new(Self {
                sink: Once::new(),
                failing,
                started_tx,
                release_rx,
            }),
            started_rx,
            release_tx,
        )
    }
}

#[async_trait]
impl services::Service for HoldingService {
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
        // A sync flume send here would park a runtime worker if a regression
        // ever produced a duplicate delivery, wedging the runtime's timers.
        let _ = self.started_tx.send_async(()).await;
        let _ = self.release_rx.recv_async().await;
        if self.failing {
            return Err(services::Error::StreamCancelled);
        }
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

fn build_bundle(source: &Eid, destination: &Eid, payload: &[u8]) -> Bytes {
    let (_, data) = Builder::new(source.clone(), destination.clone())
        .with_payload(Cow::Borrowed(payload))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    Bytes::from(data)
}

fn bundle_id_of(data: &Bytes) -> Id {
    parse(data.clone())
        .expect("Failed to parse built bundle")
        .bundle
        .primary
        .id
}

async fn feed(segments: Vec<Segment>) -> channel::Receiver<Segment> {
    let (tx, rx) = channel::bounded(segments.len().max(1));
    for segment in segments {
        channel::Sender::send(&tx, segment).await.unwrap();
    }
    rx
}

// Event-driven wait; the timeout only bounds a regression.
async fn recv<T>(rx: &FlumeReceiver<T>, secs: u64, what: &str) -> T {
    timeout(Duration::from_secs(secs), rx.recv_async())
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for {what}"))
        .unwrap_or_else(|_| panic!("Channel gone waiting for {what}"))
}

async fn bpa_with_inbound(payload: &[u8]) -> (Bpa, Bytes) {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let inbound = build_bundle(
        &"ipn:0.2.1".parse().unwrap(),
        &"ipn:0.1.7".parse().unwrap(),
        payload,
    );

    let cla = IngressCla::new();
    bpa.register_cla(
        "ingress".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut inbound.clone())
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    (bpa, inbound)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_service_receives_single_final_segment() {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (svc, events_rx) = StreamingService::new(false);
    bpa.register_service(ServiceId::Ipn(7), svc.clone())
        .await
        .unwrap();

    let cla = IngressCla::new();
    bpa.register_cla(
        "ingress".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(
                None,
                None,
                &mut build_bundle(
                    &"ipn:0.2.1".parse().unwrap(),
                    &"ipn:0.1.7".parse().unwrap(),
                    b"ping",
                ),
            )
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let Event::Streamed {
        bundle_id,
        segments,
        total_len,
    } = recv(&events_rx, 5, "a service event").await
    else {
        panic!("Expected the streamed door, got another event");
    };
    assert_eq!(segments.len(), 1);
    let Segment::Final(data) = &segments[0] else {
        panic!("Expected a single Final segment");
    };
    assert_eq!(total_len, data.len() as u64);

    let parsed = parse(data.clone()).expect("Failed to parse delivered bundle");
    assert_eq!(bundle_id, parsed.bundle.primary.id);
    assert_eq!(
        parsed.bundle.primary.id.source,
        "ipn:0.2.1".parse().unwrap()
    );
    assert_eq!(
        parsed.bundle.primary.destination,
        "ipn:0.1.7".parse().unwrap()
    );

    assert!(events_rx.is_empty());
    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_service_receives_whole_bundle() {
    let (bpa, _inbound) = bpa_with_inbound(b"pong").await;

    let (svc, events_rx) = BufferedService::new();
    bpa.register_service(ServiceId::Ipn(7), svc.clone())
        .await
        .unwrap();

    let Event::Received(bundle_id, data) = recv(&events_rx, 5, "a service event").await else {
        panic!("Expected the buffering service to assemble the bundle");
    };
    let parsed = parse(data.clone()).expect("Failed to parse delivered bundle");
    assert_eq!(bundle_id, parsed.bundle.primary.id);
    assert_eq!(
        parsed.bundle.primary.destination,
        "ipn:0.1.7".parse().unwrap()
    );

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_streamed_delivery_parks_and_redelivers() {
    let (bpa, _inbound) = bpa_with_inbound(b"park me").await;

    let (failing_svc, failing_rx) = StreamingService::new(true);
    bpa.register_service(ServiceId::Ipn(7), failing_svc.clone())
        .await
        .unwrap();
    assert!(matches!(
        recv(&failing_rx, 5, "a service event").await,
        Event::Failed
    ));

    failing_svc.sink.get().unwrap().unregister().await;

    let (svc, events_rx) = StreamingService::new(false);
    bpa.register_service(ServiceId::Ipn(7), svc.clone())
        .await
        .unwrap();
    let Event::Streamed { segments, .. } = recv(&events_rx, 10, "a service event").await else {
        panic!("Expected re-delivery through the streamed door");
    };
    assert!(matches!(segments.last(), Some(Segment::Final(_))));

    bpa.shutdown().await;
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
// pass ran past A's earlier expiry while A's delivery was still held.
async fn expiry_mid_delivery_rig(
    holding_fails: bool,
) -> (
    Bpa,
    Arc<MetadataMemStorage>,
    FlumeReceiver<Event>,
    Sender<()>,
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

    let (reports, reports_rx) = StreamingService::new(false);
    bpa.register_service(ServiceId::Ipn(9), reports.clone())
        .await
        .unwrap();

    let (failing_svc, failing_rx) = StreamingService::new(true);
    bpa.register_service(ServiceId::Ipn(7), failing_svc.clone())
        .await
        .unwrap();

    let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.1.7".parse().unwrap())
        .with_report_to("ipn:0.1.9".parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .with_lifetime(Duration::from_millis(2000))
        .with_payload(Cow::Borrowed(b"expire me".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");

    let cla = IngressCla::new();
    bpa.register_cla(
        "ingress".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut Bytes::from(data))
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    assert!(matches!(
        recv(&failing_rx, 5, "a service event").await,
        Event::Failed
    ));

    failing_svc.sink.get().unwrap().unregister().await;
    let (svc, started_rx, release_tx) = HoldingService::new(holding_fails);
    bpa.register_service(ServiceId::Ipn(7), svc.clone())
        .await
        .unwrap();

    recv(&started_rx, 5, "the delivery to start").await;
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
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut Bytes::from(data))
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let Event::Streamed { segments, .. } = recv(&reports_rx, 10, "a service event").await else {
        panic!("Expected the companion's deletion report at report_to");
    };
    let status = decode_report(&segments);
    assert_eq!(
        status.bundle_id.source,
        "ipn:0.2.2".parse::<Eid>().unwrap(),
        "first report must be the never-commenced companion's, not the held delivery's"
    );
    assert!(status.deleted.is_some(), "expected a deletion assertion");
    assert_eq!(status.reason, ReasonCode::LifetimeExpired);

    (bpa, metadata_store, reports_rx, release_tx)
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
async fn expiry_mid_delivery_resolves_once() {
    let (bpa, metadata_store, reports_rx, release_tx) = expiry_mid_delivery_rig(false).await;

    release_tx.send(()).expect("Holding service gone");
    let Event::Streamed { segments, .. } = recv(&reports_rx, 10, "a service event").await else {
        panic!("Expected the completed delivery's deletion report at report_to");
    };
    let status = decode_report(&segments);
    assert_eq!(status.bundle_id.source, "ipn:0.2.1".parse::<Eid>().unwrap());
    assert!(status.deleted.is_some(), "expected a deletion assertion");
    assert!(status.received.is_none() && status.delivered.is_none());
    assert_eq!(
        status.reason,
        ReasonCode::NoAdditionalInformation,
        "a consumed delivery must not be reported as expired"
    );

    assert_fully_resolved(bpa, &metadata_store, &reports_rx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_delivery_expires_honestly() {
    let (bpa, metadata_store, reports_rx, release_tx) = expiry_mid_delivery_rig(true).await;

    release_tx.send(()).expect("Holding service gone");
    let Event::Streamed { segments, .. } = recv(&reports_rx, 10, "a service event").await else {
        panic!("Expected the deferred bundle's deletion report at report_to");
    };
    let status = decode_report(&segments);
    assert_eq!(status.bundle_id.source, "ipn:0.2.1".parse::<Eid>().unwrap());
    assert!(status.deleted.is_some(), "expected a deletion assertion");
    assert!(status.received.is_none() && status.delivered.is_none());
    assert_eq!(status.reason, ReasonCode::LifetimeExpired);

    assert_fully_resolved(bpa, &metadata_store, &reports_rx).await;
}

fn expiry() -> OffsetDateTime {
    OffsetDateTime::now_utc() + TimeDuration::hours(1)
}

#[tokio::test]
async fn buffering_service_concats_multi_segment_stream() {
    let (svc, events_rx) = BufferedService::new();
    let data = build_bundle(
        &"ipn:0.1.1".parse().unwrap(),
        &"ipn:0.2.99".parse().unwrap(),
        b"payload",
    );
    let (head, tail) = (data.slice(..10), data.slice(10..));
    let mut rx = feed(vec![Segment::Next(head), Segment::Final(tail)]).await;

    services::Service::on_deliver(
        &*svc,
        &bundle_id_of(&data),
        expiry(),
        data.len() as u64,
        &mut rx,
    )
    .await
    .unwrap();

    let Ok(Event::Received(received_id, received)) = events_rx.try_recv() else {
        panic!("Expected the buffering service to get the reassembled bundle");
    };
    assert_eq!(received_id, bundle_id_of(&data));
    assert_eq!(received, data);
}

#[tokio::test]
async fn buffering_service_is_zero_copy_for_single_final() {
    let (svc, events_rx) = BufferedService::new();
    let data = build_bundle(
        &"ipn:0.1.1".parse().unwrap(),
        &"ipn:0.2.99".parse().unwrap(),
        b"payload",
    );
    let mut rx = feed(vec![Segment::Final(data.clone())]).await;

    services::Service::on_deliver(
        &*svc,
        &bundle_id_of(&data),
        expiry(),
        data.len() as u64,
        &mut rx,
    )
    .await
    .unwrap();

    let Ok(Event::Received(received_id, received)) = events_rx.try_recv() else {
        panic!("Expected the buffering service to get the bundle");
    };
    assert_eq!(received_id, bundle_id_of(&data));
    assert_eq!(received.as_ptr(), data.as_ptr());
}

#[tokio::test]
async fn buffering_service_truncated_stream_is_cancelled() {
    let (svc, events_rx) = BufferedService::new();
    let data = build_bundle(
        &"ipn:0.1.1".parse().unwrap(),
        &"ipn:0.2.99".parse().unwrap(),
        b"payload",
    );
    let mut rx = feed(vec![Segment::Next(data.slice(..4))]).await;

    let Err(err) = services::Service::on_deliver(
        &*svc,
        &bundle_id_of(&data),
        expiry(),
        data.len() as u64,
        &mut rx,
    )
    .await
    else {
        panic!("Expected a truncated stream to fail");
    };
    assert!(matches!(err, services::Error::StreamCancelled));
    assert!(events_rx.is_empty());
}

#[tokio::test]
async fn buffering_service_rejects_under_delivering_stream() {
    let (svc, events_rx) = BufferedService::new();
    let data = build_bundle(
        &"ipn:0.1.1".parse().unwrap(),
        &"ipn:0.2.99".parse().unwrap(),
        b"payload",
    );
    let short = data.slice(..data.len() - 1);
    let mut rx = feed(vec![Segment::Final(short.clone())]).await;

    let Err(err) = services::Service::on_deliver(
        &*svc,
        &bundle_id_of(&data),
        expiry(),
        data.len() as u64,
        &mut rx,
    )
    .await
    else {
        panic!("Expected an under-delivering stream to fail");
    };
    assert!(matches!(
        err,
        services::Error::PayloadUnderrun { size, expected }
            if size == short.len() as u64 && expected == data.len() as u64
    ));
    assert!(events_rx.is_empty());
}

#[tokio::test]
async fn buffering_service_rejects_stream_exceeding_total_len() {
    let (svc, events_rx) = BufferedService::new();
    let data = build_bundle(
        &"ipn:0.1.1".parse().unwrap(),
        &"ipn:0.2.99".parse().unwrap(),
        b"payload",
    );
    let mut rx = feed(vec![Segment::Final(data.clone())]).await;

    let Err(err) =
        services::Service::on_deliver(&*svc, &bundle_id_of(&data), expiry(), 4, &mut rx).await
    else {
        panic!("Expected an oversize stream to fail");
    };
    assert!(matches!(
        err,
        services::Error::PayloadTooLarge { size, max: 4 } if size > 4
    ));
    assert!(events_rx.is_empty());
}
