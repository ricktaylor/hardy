#[cfg(feature = "rfc9173")]
use core::num::NonZeroU8;
use core::{num::NonZeroU64, time::Duration};
use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

// `Sender` and `Receiver` are the BPA stream traits below; flume's channel
// ends are aliased (C20).
use flume::{Receiver as FlumeReceiver, Sender as FlumeSender, bounded, unbounded};
use hardy_async::{channel, sync::spin::Once};
#[cfg(feature = "rfc9173")]
use hardy_bpa::keys::KeyProvider;
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    bundle::{Bundle, BundleMetadata, BundleStatus},
    cla::{self, Cla, ClaInit},
    node_ids::NodeIds,
    services,
    storage::{self, MetadataMemStorage, MetadataStorage},
    stream::{Receiver, Segment, Sender, buffer_stream},
};
#[cfg(feature = "rfc9173")]
use hardy_bpv7::{
    block,
    bpsec::{
        DecryptingReader,
        encryptor::{self, Encryptor},
        key::{EncAlgorithm, Key, KeyAlgorithm, KeySet, KeySource, Operation, Type},
        rfc9173::ScopeFlags,
        signer::{self, Signer},
    },
    bundle::Flags as BundleFlags,
    checks::verify_all_bibs,
    hop_info::HopInfo,
    parse::Parsed,
    reader::ReaderExt as _,
    status_report::AdministrativeRecord,
};
// `Bundle` is the BPA record above; bpv7's is aliased (C20), and the EID
// service number beside the `services` module.
use hardy_bpv7::{
    builder::Builder,
    bundle::{Bundle as Bpv7Bundle, Id},
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnNodeId, NodeId, Service as ServiceId},
    parse::parse,
    status_report::ReasonCode,
};
#[cfg(feature = "rfc9173")]
use hardy_cbor::encode::emit;
#[cfg(feature = "rfc9173")]
use rand::{TryRng, rngs::SysRng};
use time::OffsetDateTime;
use tokio::time::timeout;

enum Event {
    Forward(Bytes),
    Streamed {
        segments: Vec<Segment>,
        total_len: u64,
    },
    Failed,
}

struct StreamingCla {
    sink: Once<Box<dyn cla::Sink>>,
    events_tx: FlumeSender<Event>,
    flaky: AtomicBool,
}

impl StreamingCla {
    fn new(flaky: bool) -> (Arc<Self>, FlumeReceiver<Event>) {
        let (tx, rx) = bounded(16);
        (
            Arc::new(Self {
                sink: Once::new(),
                events_tx: tx,
                flaky: AtomicBool::new(flaky),
            }),
            rx,
        )
    }
}

#[async_trait]
impl cla::Cla for StreamingCla {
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
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        if self.flaky.swap(false, Ordering::SeqCst) {
            let _ = self.events_tx.send(Event::Failed);
            return Err(cla::Error::StreamCancelled);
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
                    return Err(cla::Error::StreamCancelled);
                }
            }
        }
        let _ = self.events_tx.send(Event::Streamed {
            segments,
            total_len,
        });
        Ok(cla::ForwardBundleResult::Sent)
    }
}

struct BufferedCla {
    sink: Once<Box<dyn cla::Sink>>,
    events_tx: FlumeSender<Event>,
}

impl BufferedCla {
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
impl cla::Cla for BufferedCla {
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
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        let bundle = buffer_stream(stream, total_len).await?;
        let _ = self.events_tx.send(Event::Forward(bundle));
        Ok(cla::ForwardBundleResult::Sent)
    }
}

struct SendOnlyApp {
    sink: Once<Box<dyn services::ApplicationSink>>,
}

impl SendOnlyApp {
    fn new() -> Arc<Self> {
        Arc::new(Self { sink: Once::new() })
    }
}

#[async_trait]
impl services::Application for SendOnlyApp {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn services::ApplicationSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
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
        _kind: services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

fn build_bundle(source: &Eid, destination: &Eid, payload: &[u8]) -> (Bpv7Bundle, Bytes) {
    let (bundle, data) = Builder::new(source.clone(), destination.clone())
        .with_payload(Cow::Borrowed(payload))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    (bundle, Bytes::from(data))
}

async fn feed(segments: Vec<Segment>) -> channel::Receiver<Segment> {
    let (tx, rx) = channel::bounded(segments.len().max(1));
    for segment in segments {
        channel::Sender::send(&tx, segment).await.unwrap();
    }
    rx
}

fn remote_node(node_number: u32) -> NodeId {
    NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number,
    })
}

// Event-driven wait; the timeout only bounds a regression.
async fn recv<T>(rx: &FlumeReceiver<T>, secs: u64, what: &str) -> T {
    timeout(Duration::from_secs(secs), rx.recv_async())
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for {what}"))
        .unwrap_or_else(|_| panic!("Channel gone waiting for {what}"))
}

struct ParkObserver {
    inner: MetadataMemStorage,
    parked_tx: FlumeSender<Id>,
}

impl ParkObserver {
    fn new() -> (Arc<Self>, FlumeReceiver<Id>) {
        let (parked_tx, parked_rx) = unbounded();
        (
            Arc::new(Self {
                inner: MetadataMemStorage::new(None),
                parked_tx,
            }),
            parked_rx,
        )
    }
}

#[async_trait]
impl MetadataStorage for ParkObserver {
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
        if swapped && *status == BundleStatus::Waiting {
            let _ = self.parked_tx.send(bundle_id.clone());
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
        self.inner.poll_pending(stream, status, limit).await
    }
}

async fn originate(app: &SendOnlyApp, payload: &'static [u8]) -> Eid {
    let dest: Eid = "ipn:0.2.99".parse().unwrap();
    app.sink
        .get()
        .unwrap()
        .send(
            dest.clone(),
            Bytes::from_static(payload),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();
    dest
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_cla_receives_single_final_segment() {
    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    let (cla, events_rx) = StreamingCla::new(false);
    bpa.register_cla("stream".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer".as_bytes().into()),
            &[remote_node(2)],
        )
        .await
        .unwrap();

    let app = SendOnlyApp::new();
    let source_eid = bpa
        .register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    let dest = originate(&app, b"Hello remote").await;

    let Event::Streamed {
        segments,
        total_len,
    } = recv(&events_rx, 5, "a CLA event").await
    else {
        panic!("Expected the streamed door, got another event");
    };
    assert_eq!(segments.len(), 1);
    let Segment::Final(data) = &segments[0] else {
        panic!("Expected a single Final segment");
    };
    assert_eq!(total_len, data.len() as u64);

    let parsed = parse(data.clone()).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id.source, source_eid);
    assert_eq!(parsed.bundle.primary.destination, dest);

    assert!(events_rx.is_empty());
    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_cla_receives_whole_bundle() {
    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    let (cla, events_rx) = BufferedCla::new();
    bpa.register_cla(
        "buffered".to_string(),
        cla.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .unwrap();
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer".as_bytes().into()),
            &[remote_node(2)],
        )
        .await
        .unwrap();

    let app = SendOnlyApp::new();
    let source_eid = bpa
        .register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    let dest = originate(&app, b"Hello adapter").await;

    let Event::Forward(data) = recv(&events_rx, 5, "a CLA event").await else {
        panic!("Expected the buffering CLA to assemble the bundle");
    };
    let parsed = parse(data.clone()).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id.source, source_eid);
    assert_eq!(parsed.bundle.primary.destination, dest);

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_streamed_forward_is_requeued_and_retried() {
    let (metadata, parked_rx) = ParkObserver::new();
    let bpa = Bpa::builder()
        .metadata_storage(metadata)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, events_rx) = StreamingCla::new(true);
    bpa.register_cla("flaky".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer-a".as_bytes().into()),
            &[remote_node(2)],
        )
        .await
        .unwrap();

    let app = SendOnlyApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    originate(&app, b"Try again").await;

    assert!(matches!(
        recv(&events_rx, 5, "a CLA event").await,
        Event::Failed
    ));

    // The park into Waiting follows the CLA's failure report; a route
    // change before it would miss the bundle.
    recv(&parked_rx, 5, "the bundle to return to Waiting").await;
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer-b".as_bytes().into()),
            &[remote_node(2)],
        )
        .await
        .unwrap();
    let Event::Streamed { segments, .. } = recv(&events_rx, 5, "the retry").await else {
        panic!("Expected a successful retry through the streamed door");
    };
    assert!(matches!(segments.last(), Some(Segment::Final(_))));

    bpa.shutdown().await;
}

fn direct_call_fixture() -> (
    Arc<BufferedCla>,
    FlumeReceiver<Event>,
    Bpv7Bundle,
    Bytes,
    cla::ClaAddress,
) {
    let (cla, events_rx) = BufferedCla::new();
    let (bundle, data) = build_bundle(
        &"ipn:0.1.1".parse().unwrap(),
        &"ipn:0.2.99".parse().unwrap(),
        b"payload",
    );
    let addr = cla::ClaAddress::Private("x".as_bytes().into());
    (cla, events_rx, bundle, data, addr)
}

#[tokio::test]
async fn buffering_cla_concats_multi_segment_stream() {
    let (cla, events_rx, bundle, data, addr) = direct_call_fixture();
    let (head, tail) = (data.slice(..10), data.slice(10..));
    let mut rx = feed(vec![Segment::Next(head), Segment::Final(tail)]).await;

    let result = cla
        .forward(None, &addr, &bundle.primary.id, data.len() as u64, &mut rx)
        .await
        .unwrap();
    assert!(matches!(result, cla::ForwardBundleResult::Sent));

    let Ok(Event::Forward(received)) = events_rx.try_recv() else {
        panic!("Expected forward to receive the reassembled bundle");
    };
    assert_eq!(received, data);
}

#[tokio::test]
async fn buffering_cla_is_zero_copy_for_single_final() {
    let (cla, events_rx, bundle, data, addr) = direct_call_fixture();
    let mut rx = feed(vec![Segment::Final(data.clone())]).await;

    cla.forward(None, &addr, &bundle.primary.id, data.len() as u64, &mut rx)
        .await
        .unwrap();

    let Ok(Event::Forward(received)) = events_rx.try_recv() else {
        panic!("Expected forward to receive the bundle");
    };
    assert_eq!(received.as_ptr(), data.as_ptr());
}

#[tokio::test]
async fn buffering_cla_truncated_stream_is_cancelled() {
    let (cla, events_rx, bundle, data, addr) = direct_call_fixture();
    let mut rx = feed(vec![Segment::Next(data.slice(..4))]).await;

    let Err(err) = cla
        .forward(None, &addr, &bundle.primary.id, data.len() as u64, &mut rx)
        .await
    else {
        panic!("Expected a truncated stream to fail");
    };
    assert!(matches!(err, cla::Error::StreamCancelled));
    assert!(events_rx.is_empty());
}

#[tokio::test]
async fn buffering_cla_rejects_under_delivering_stream() {
    let (cla, events_rx, bundle, data, addr) = direct_call_fixture();
    let short = data.slice(..data.len() - 1);
    let mut rx = feed(vec![Segment::Final(short.clone())]).await;

    let Err(err) = cla
        .forward(None, &addr, &bundle.primary.id, data.len() as u64, &mut rx)
        .await
    else {
        panic!("Expected an under-delivering stream to fail");
    };
    assert!(matches!(
        err,
        cla::Error::PayloadUnderrun { size, expected }
            if size == short.len() as u64 && expected == data.len() as u64
    ));
    assert!(events_rx.is_empty());
}

#[tokio::test]
async fn buffering_cla_rejects_stream_exceeding_total_len() {
    let (cla, events_rx, bundle, data, addr) = direct_call_fixture();
    let mut rx = feed(vec![Segment::Final(data.clone())]).await;

    let Err(err) = cla
        .forward(None, &addr, &bundle.primary.id, 4, &mut rx)
        .await
    else {
        panic!("Expected an oversize stream to fail");
    };
    assert!(matches!(
        err,
        cla::Error::PayloadTooLarge { size, max: 4 } if size > 4
    ));
    assert!(events_rx.is_empty());
}

async fn legacy_fixture(patterns: &[&str]) -> (Bpa, Arc<SendOnlyApp>, FlumeReceiver<Event>, Eid) {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 1,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .ipn_legacy_peers(patterns.iter().map(|p| p.parse().unwrap()).collect())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, events_rx) = BufferedCla::new();
    bpa.register_cla(
        "buffer".to_string(),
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
                allocator_id: 1,
                node_number: 2,
            })],
        )
        .await
        .unwrap();

    let app = SendOnlyApp::new();
    let source_eid = bpa
        .register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    (bpa, app, events_rx, source_eid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_peer_receives_two_element_encoding() {
    let (bpa, app, events_rx, _) = legacy_fixture(&["ipn:1.2.*"]).await;

    let dest: Eid = "ipn:1.2.99".parse().unwrap();
    app.sink
        .get()
        .unwrap()
        .send(
            dest,
            Bytes::from_static(b"legacy"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    let Event::Forward(data) = recv(&events_rx, 5, "a CLA event").await else {
        panic!("Expected a forwarded bundle");
    };
    let parsed = parse(data).expect("Failed to parse forwarded bundle");
    assert!(
        matches!(parsed.bundle.primary.id.source, Eid::LegacyIpn { .. }),
        "source must be re-encoded 2-element, got {:?}",
        parsed.bundle.primary.id.source
    );
    assert!(
        matches!(parsed.bundle.primary.destination, Eid::LegacyIpn { .. }),
        "destination must be re-encoded 2-element, got {:?}",
        parsed.bundle.primary.destination
    );

    assert!(events_rx.is_empty());
    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_legacy_peer_keeps_canonical_encoding() {
    let (bpa, app, events_rx, source_eid) = legacy_fixture(&["ipn:9.9.*"]).await;

    let dest: Eid = "ipn:1.2.99".parse().unwrap();
    app.sink
        .get()
        .unwrap()
        .send(
            dest.clone(),
            Bytes::from_static(b"canonical"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    let Event::Forward(data) = recv(&events_rx, 5, "a CLA event").await else {
        panic!("Expected a forwarded bundle");
    };
    let parsed = parse(data).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id.source, source_eid);
    assert_eq!(parsed.bundle.primary.destination, dest);

    assert!(events_rx.is_empty());
    bpa.shutdown().await;
}

#[cfg(feature = "rfc9173")]
async fn legacy_relay() -> (Bpa, Arc<BufferedCla>, FlumeReceiver<Event>) {
    let bpa = Bpa::builder()
        .node_ids(NodeIds::try_from([NodeId::Ipn(relay_node(1))].as_slice()).unwrap())
        .ipn_legacy_peers(vec!["ipn:1.2.*".parse().unwrap()])
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;
    let (cla, events_rx) = BufferedCla::new();
    bpa.register_cla("cla".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer".as_bytes().into()),
            &[NodeId::Ipn(relay_node(2))],
        )
        .await
        .unwrap();
    (bpa, cla, events_rx)
}

#[cfg(feature = "rfc9173")]
fn legacy_bound_bundle() -> (Parsed, u64) {
    let (_, data) = Builder::new("ipn:1.3.1".parse().unwrap(), "ipn:1.2.99".parse().unwrap())
        .with_flags(BundleFlags {
            delete_report_requested: true,
            ..Default::default()
        })
        .with_report_to("ipn:1.2.9".parse().unwrap())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 0,
        })
        .with_payload(b"legacy bound".as_slice().into())
        .build(CreationTimestamp::now())
        .expect("build the bundle");
    let built = parse(Bytes::from(data)).unwrap();
    let hop_count = *built
        .bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::HopCount)
        .expect("the bundle carries a Hop Count block")
        .0;
    (built, hop_count)
}

#[cfg(feature = "rfc9173")]
async fn receive(cla: &BufferedCla, received: &Parsed) {
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut received.data.clone())
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
}

#[cfg(feature = "rfc9173")]
async fn assert_dropped_as_unexpected(
    bpa: Bpa,
    events_rx: FlumeReceiver<Event>,
    received: &Parsed,
) {
    let Event::Forward(report) = recv(&events_rx, 5, "the deletion report").await else {
        panic!("Expected the deletion report");
    };
    let report = parse(report).expect("the report parses");
    assert!(
        report.bundle.primary.flags.is_admin_record,
        "only a status report may reach the legacy peer"
    );
    let AdministrativeRecord::BundleStatusReport(report) = report.bundle.blocks[&1]
        .extract::<AdministrativeRecord>(&report.data)
        .expect("the payload is an administrative record")
        .expect("the report payload is resident");
    assert_eq!(report.bundle_id, received.bundle.primary.id);
    assert!(report.deleted.is_some());
    assert_eq!(report.reason, ReasonCode::UnexpectedSecurityOperation);

    // shutdown() joins the pools: the barrier for the absence below.
    bpa.shutdown().await;
    assert!(events_rx.is_empty());
}

#[cfg(feature = "rfc9173")]
async fn assert_forwarded_legacy(
    bpa: Bpa,
    events_rx: FlumeReceiver<Event>,
    received: &Parsed,
) -> Parsed {
    let Event::Forward(data) = recv(&events_rx, 5, "the forwarded bundle").await else {
        panic!("Expected the forwarded bundle");
    };
    let forwarded = parse(data).expect("the forwarded bundle parses");
    assert!(
        !forwarded.bundle.primary.flags.is_admin_record,
        "the bundle itself, not a status report, reaches the peer"
    );
    assert_eq!(
        forwarded.bundle.primary.id.timestamp, received.bundle.primary.id.timestamp,
        "the forwarded bundle is the received one"
    );
    let legacy = |eid: &Eid| match eid {
        Eid::Ipn {
            fqnn,
            service_number,
        } => Eid::LegacyIpn {
            fqnn: *fqnn,
            service_number: *service_number,
        },
        other => panic!("the received bundle carries ipn EIDs, not {other}"),
    };
    assert_eq!(
        forwarded.bundle.primary.id.source,
        legacy(&received.bundle.primary.id.source)
    );
    assert_eq!(
        forwarded.bundle.primary.destination,
        legacy(&received.bundle.primary.destination)
    );
    // shutdown() joins the pools; the deletion report the forward requests
    // follows the bundle unless shutdown() unregisters the CLA first.
    bpa.shutdown().await;
    for event in events_rx.drain() {
        let Event::Forward(data) = event else {
            panic!("only the bundle and its reports leave the node");
        };
        let report = parse(data).expect("the report parses");
        assert!(
            report.bundle.primary.flags.is_admin_record,
            "the bundle leaves once"
        );
    }
    forwarded
}

#[cfg(feature = "rfc9173")]
fn signed(bundle: &Parsed, targets: &[u64], scope: ScopeFlags, key: &Key) -> Parsed {
    let mut signing = Signer::new(&bundle.bundle, &bundle.data);
    for &target in targets {
        signing = signing
            .sign_block(
                target,
                signer::Context::HMAC_SHA2(scope.clone()),
                bundle.bundle.primary.id.source.clone(),
                key,
            )
            .map_err(|(_, e)| e)
            .expect("sign the target");
    }
    parse(Bytes::from(
        signing.rebuild().expect("rebuild the signed bundle"),
    ))
    .unwrap()
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_peer_drops_a_bundle_with_a_signed_primary() {
    let (bpa, cla, events_rx) = legacy_relay().await;
    let (built, hop_count) = legacy_bound_bundle();
    let received = signed(
        &built,
        &[0, hop_count],
        ScopeFlags {
            include_security_header: false,
            ..ScopeFlags::default()
        },
        &sign_key(),
    );
    let block::BibCoverage::Some(bib) = received.bundle.blocks[&0].bib else {
        panic!("the primary is signed");
    };
    assert!(
        matches!(received.bundle.blocks[&hop_count].bib, block::BibCoverage::Some(n) if n == bib),
        "one BIB covers the primary and the Hop Count"
    );

    receive(&cla, &received).await;
    assert_dropped_as_unexpected(bpa, events_rx, &received).await;
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_peer_drops_a_bundle_whose_bib_scopes_the_primary() {
    let (bpa, cla, events_rx) = legacy_relay().await;
    let (built, _) = legacy_bound_bundle();
    let received = signed(&built, &[1], ScopeFlags::default(), &sign_key());

    receive(&cla, &received).await;
    assert_dropped_as_unexpected(bpa, events_rx, &received).await;
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_peer_takes_a_bundle_whose_bib_leaves_the_primary_out() {
    let (bpa, cla, events_rx) = legacy_relay().await;
    let (built, _) = legacy_bound_bundle();
    let key = sign_key();
    let received = signed(
        &built,
        &[1],
        ScopeFlags {
            include_primary_block: false,
            ..ScopeFlags::default()
        },
        &key,
    );

    receive(&cla, &received).await;
    let forwarded = assert_forwarded_legacy(bpa, events_rx, &received).await;
    assert_eq!(forwarded.bibs.len(), 1, "the payload's BIB travels");
    let deferred = verify_all_bibs(
        &forwarded.data,
        &KeySet::new(vec![key]),
        &forwarded.bundle.blocks,
        &forwarded.bibs,
        &Default::default(),
        &Default::default(),
    )
    .expect("the payload's signature verifies after the re-encode");
    assert!(deferred.is_empty(), "every target is resident");
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_peer_drops_a_bundle_whose_bcb_scopes_the_primary() {
    let (bpa, cla, events_rx) = legacy_relay().await;
    let (built, _) = legacy_bound_bundle();
    let key = enc_key();
    let received = parse(Bytes::from(
        Encryptor::new(&built.bundle, &built.data)
            .encrypt_block(
                1,
                encryptor::Context::AES_GCM(ScopeFlags::default()),
                built.bundle.primary.id.source.clone(),
                &key,
            )
            .map_err(|(_, e)| e)
            .expect("encrypt the payload")
            .rebuild()
            .expect("rebuild the encrypted bundle"),
    ))
    .unwrap();

    receive(&cla, &received).await;
    assert_dropped_as_unexpected(bpa, events_rx, &received).await;
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_peer_takes_a_bundle_whose_bcb_leaves_the_primary_out() {
    let (bpa, cla, events_rx) = legacy_relay().await;
    let (built, _) = legacy_bound_bundle();
    let key = enc_key();
    let received = parse(Bytes::from(
        Encryptor::new(&built.bundle, &built.data)
            .encrypt_block(
                1,
                encryptor::Context::AES_GCM(ScopeFlags {
                    include_primary_block: false,
                    ..ScopeFlags::default()
                }),
                built.bundle.primary.id.source.clone(),
                &key,
            )
            .map_err(|(_, e)| e)
            .expect("encrypt the payload")
            .rebuild()
            .expect("rebuild the encrypted bundle"),
    ))
    .unwrap();

    receive(&cla, &received).await;
    let forwarded = assert_forwarded_legacy(bpa, events_rx, &received).await;
    let keys = KeySet::new(vec![key]);
    let payload = DecryptingReader::new(
        &forwarded.bundle.blocks,
        &forwarded.data,
        &forwarded.bcbs,
        &keys,
    )
    .block_data(1)
    .expect("the payload decrypts after the re-encode")
    .expect("the payload is resident");
    assert_eq!(payload.as_ref(), b"legacy bound");
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_peer_takes_a_bundle_whose_only_bib_the_rewrite_removes() {
    let (bpa, cla, events_rx) = legacy_relay().await;
    let (built, hop_count) = legacy_bound_bundle();
    let received = signed(&built, &[hop_count], ScopeFlags::default(), &sign_key());

    receive(&cla, &received).await;
    let forwarded = assert_forwarded_legacy(bpa, events_rx, &received).await;
    assert!(
        !forwarded
            .bundle
            .blocks
            .values()
            .any(|b| b.block_type == block::Type::BlockIntegrity),
        "the emptied BIB went with the rewrite"
    );
}

// Immaterial key bytes, generated (T22).
#[cfg(feature = "rfc9173")]
fn random_key(len: usize) -> Vec<u8> {
    let mut k = vec![0u8; len];
    SysRng.try_fill_bytes(&mut k).unwrap();
    k
}

#[cfg(feature = "rfc9173")]
fn sign_key() -> Key {
    Key {
        key_type: Type::octet_sequence(random_key(32)),
        key_algorithm: Some(KeyAlgorithm::HS256),
        enc_algorithm: None,
        operations: Some([Operation::Sign, Operation::Verify].into_iter().collect()),
        id: None,
        key_use: None,
    }
}

#[cfg(feature = "rfc9173")]
fn enc_key() -> Key {
    Key {
        key_type: Type::octet_sequence(random_key(32)),
        key_algorithm: None,
        enc_algorithm: Some(EncAlgorithm::A256GCM),
        operations: Some(
            [Operation::Encrypt, Operation::Decrypt]
                .into_iter()
                .collect(),
        ),
        id: None,
        key_use: None,
    }
}

#[cfg(feature = "rfc9173")]
fn relay_node(node_number: u32) -> IpnNodeId {
    IpnNodeId {
        allocator_id: 1,
        node_number,
    }
}

#[cfg(feature = "rfc9173")]
fn protected_bundle(sign_key: &Key, enc_key: &Key, encrypt_hop_count: bool) -> Parsed {
    let source: Eid = "ipn:1.3.1".parse().unwrap();
    let (_, data) = Builder::new(source.clone(), "ipn:1.2.99".parse().unwrap())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 1,
        })
        .add_extension_block(block::Type::PreviousNode)
        .expect("add the PreviousNode block")
        .build(emit(&Eid::from(relay_node(4))).0.into())
        .with_payload(b"relay me".as_slice().into())
        .build(CreationTimestamp::now())
        .expect("build the bundle");
    let built = parse(Bytes::from(data)).unwrap();
    let signed = parse(Bytes::from(
        Signer::new(&built.bundle, &built.data)
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(ScopeFlags::default()),
                source.clone(),
                sign_key,
            )
            .map_err(|(_, e)| e)
            .expect("sign the payload")
            .rebuild()
            .expect("rebuild the signed bundle"),
    ))
    .unwrap();
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut encryptor = Encryptor::new(&signed.bundle, &signed.data)
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(flags.clone()),
            source.clone(),
            enc_key,
        )
        .map_err(|(_, e)| e)
        .expect("encrypt the payload (and so its covering BIB)");
    if encrypt_hop_count {
        let hop_count = *signed
            .bundle
            .blocks
            .iter()
            .find(|(_, b)| b.block_type == block::Type::HopCount)
            .expect("the bundle carries a Hop Count block")
            .0;
        encryptor = encryptor
            .encrypt_block(
                hop_count,
                encryptor::Context::AES_GCM(flags),
                source,
                enc_key,
            )
            .map_err(|(_, e)| e)
            .expect("encrypt the Hop Count block");
    }
    parse(Bytes::from(
        encryptor.rebuild().expect("rebuild the encrypted bundle"),
    ))
    .unwrap()
}

#[cfg(feature = "rfc9173")]
struct FixedKeys(Vec<Key>);

#[cfg(feature = "rfc9173")]
impl KeyProvider for FixedKeys {
    fn key_source(&self, _bundle: &Bpv7Bundle, _data: &[u8]) -> Box<dyn KeySource> {
        Box::new(KeySet::new(self.0.clone()))
    }
}

#[cfg(feature = "rfc9173")]
async fn relay(received: &Bytes, keys: Vec<Key>) -> Parsed {
    let bpa = Bpa::builder()
        .node_ids(NodeIds::try_from([NodeId::Ipn(relay_node(1))].as_slice()).unwrap())
        .key_provider(Arc::new(FixedKeys(keys)))
        .build()
        .await
        .unwrap();
    bpa.start(false).await;
    let (ingress, _) = BufferedCla::new();
    bpa.register_cla(
        "ingress".to_string(),
        ingress.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .unwrap();
    let (egress, events_rx) = BufferedCla::new();
    bpa.register_cla(
        "egress".to_string(),
        egress.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .unwrap();
    egress
        .sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer".as_bytes().into()),
            &[NodeId::Ipn(relay_node(2))],
        )
        .await
        .unwrap();

    assert_eq!(
        ingress
            .sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut received.clone())
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let Event::Forward(forwarded) = recv(&events_rx, 5, "the relayed bundle").await else {
        panic!("Expected the relay to forward the bundle");
    };

    // shutdown() joins the pools: the barrier for the absence below.
    bpa.shutdown().await;
    assert!(events_rx.is_empty());
    parse(forwarded).expect("the forwarded bundle parses")
}

#[cfg(feature = "rfc9173")]
fn extension(parsed: &Parsed, block_type: block::Type) -> &block::Block {
    parsed
        .bundle
        .blocks
        .values()
        .find(|b| b.block_type == block_type)
        .expect("the block is present")
}

#[cfg(feature = "rfc9173")]
fn assert_protected_blocks_untouched(received: &Parsed, out: &Parsed) {
    for (n, before) in received.bundle.blocks.iter().filter(|(_, b)| {
        b.bcb.is_some()
            || matches!(
                b.block_type,
                block::Type::BlockIntegrity | block::Type::BlockSecurity
            )
    }) {
        let after = out.bundle.blocks.get(n).expect("the block survives");
        assert_eq!(after.block_type, before.block_type);
        assert_eq!(
            after.payload(&out.data),
            before.payload(&received.data),
            "block {n} must leave the relay untouched"
        );
    }
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyless_relay_forwards_a_signed_then_encrypted_bundle() {
    let enc_key = enc_key();
    let received = protected_bundle(&sign_key(), &enc_key, false);

    let out = relay(&received.data, Vec::new()).await;

    let hop_info = extension(&out, block::Type::HopCount)
        .extract::<HopInfo>(&out.data)
        .expect("the hop count decodes")
        .expect("the hop count is resident");
    assert_eq!(hop_info.count, 2, "the relay bumps the hop count");
    let previous = extension(&out, block::Type::PreviousNode)
        .extract::<Eid>(&out.data)
        .expect("the previous node decodes")
        .expect("the previous node is resident");
    assert_eq!(previous, Eid::from(relay_node(1)), "the relay names itself");

    assert_protected_blocks_untouched(&received, &out);

    let keys = KeySet::new(vec![enc_key]);
    let payload = DecryptingReader::new(&out.bundle.blocks, &out.data, &out.bcbs, &keys)
        .block_data(1)
        .expect("the payload decrypts downstream")
        .expect("the payload is resident");
    assert_eq!(payload.as_ref(), b"relay me");
}

// RFC 9171 Section 4.4.3: the hop count increment is a SHOULD.
#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyless_relay_forwards_an_encrypted_hop_count_unchanged() {
    let enc_key = enc_key();
    let received = protected_bundle(&sign_key(), &enc_key, true);
    assert!(
        extension(&received, block::Type::HopCount).bcb.is_some(),
        "the Hop Count arrives encrypted"
    );

    let out = relay(&received.data, Vec::new()).await;

    assert_protected_blocks_untouched(&received, &out);
    let previous = extension(&out, block::Type::PreviousNode)
        .extract::<Eid>(&out.data)
        .expect("the previous node decodes")
        .expect("the previous node is resident");
    assert_eq!(previous, Eid::from(relay_node(1)), "the relay names itself");
}

// RFC 9171 Section 4.4.3: the hop count increment is a SHOULD.
#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_holding_relay_forwards_a_possibly_signed_hop_count_unchanged() {
    let enc_key = enc_key();
    let received = protected_bundle(&sign_key(), &enc_key, true);

    let out = relay(&received.data, vec![enc_key.clone()]).await;

    assert_protected_blocks_untouched(&received, &out);
    let hop_count = out
        .bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::HopCount)
        .map(|(n, _)| *n)
        .expect("the Hop Count block is present");
    let keys = KeySet::new(vec![enc_key]);
    let hop_info = DecryptingReader::new(&out.bundle.blocks, &out.data, &out.bcbs, &keys)
        .extract::<HopInfo>(hop_count)
        .expect("the hop count decodes")
        .expect("the hop count decrypts downstream");
    assert_eq!(hop_info.count, 1, "the count is not incremented");
}
