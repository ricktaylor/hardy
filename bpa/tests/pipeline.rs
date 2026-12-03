use core::{
    num::{NonZeroU8, NonZeroU32, NonZeroU64},
    time::Duration,
};
use std::{
    borrow::Cow,
    collections::VecDeque,
    env::consts::ARCH,
    fs::read_to_string,
    slice::from_ref,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::available_parallelism,
};

use futures::future::pending;
use hardy_async::{channel, sync::spin::Once};
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    builder::BpaBuilder,
    bundle::Bundle,
    cla::{self, Acceptance, Cla, ClaAddress, ClaInit, ForwardBundleResult, Sink, TransferOutcome},
    filter::{
        Classifier, ClassifyContext, RewriteContext, Rewriter, Verdict, pack::FilterPack,
        slots::MetadataDelta,
    },
    node_ids::NodeIds,
    policy::{EgressQueue, EgressQueueSet, FlowController, FlowControllerFactory},
    routing::{RouteAction, RoutingAgent, RoutingSink, StaticRoutingAgent},
    services::{
        self, Application, ApplicationSink, SendOptions, Service, ServiceSink, StatusNotify,
    },
    storage::{BundleMemStorage, BundleStorage, MetadataMemStorage, MetadataStorage},
    stream::{self, RecvError, Segment, buffer_stream},
};
// Aliased: the EID service number, beside the `Service` trait imported above.
use hardy_bpv7::eid::Service as ServiceId;
use hardy_bpv7::{
    block::{Flags as BlockFlags, Type},
    builder::Builder,
    bundle::{Flags, FragmentInfo, Id},
    crc::CrcType,
    creation_timestamp::CreationTimestamp,
    dtn_time::DtnTime,
    editor::{Chunk, Editor},
    eid::{Eid, IpnNodeId, NodeId},
    hop_info::HopInfo,
    parse::{Parsed, parse},
    reader::Availability,
    status_report::{AdministrativeRecord, BundleStatusReport, ReasonCode, StatusAssertion},
};
// Aliased: the key type, beside the block `Type` imported above.
#[cfg(feature = "rfc9173")]
use hardy_bpv7::bpsec::{
    encryptor::{Context as EncryptContext, Encryptor},
    key::{EncAlgorithm, Key, Operation, Type as KeyType},
};
// Aliased: the CBOR byte string and parser, beside the bundle `Bytes` and
// `parse` imported above.
use hardy_cbor::{
    decode::{parse as cbor_parse, skip_value},
    encode::{Bytes as CborBytes, Raw, emit, emit_array},
};
#[cfg(feature = "rfc9173")]
use rand::{TryRng, rngs::SysRng};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    runtime::Handle,
    spawn,
    time::{Instant, timeout},
};

struct PipelineCla {
    sink: Once<Box<dyn Sink>>,
    forwarded_tx: flume::Sender<Bytes>,
}

impl PipelineCla {
    fn new() -> (Arc<Self>, flume::Receiver<Bytes>) {
        let (tx, rx) = flume::bounded(16);
        (
            Arc::new(Self {
                sink: Once::new(),
                forwarded_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl Cla for PipelineCla {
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
        _bundle_id: &Id,
        total_len: u64,
        stream: &mut dyn stream::Receiver<Segment>,
    ) -> cla::Result<ForwardBundleResult> {
        let bundle = buffer_stream(stream, total_len).await?;
        let _ = self.forwarded_tx.send(bundle);
        Ok(ForwardBundleResult::Sent)
    }
}

struct CapturingApp {
    sink: Once<Box<dyn ApplicationSink>>,
    received_tx: flume::Sender<(Eid, Bytes)>,
}

impl CapturingApp {
    fn new() -> (Arc<Self>, flume::Receiver<(Eid, Bytes)>) {
        let (tx, rx) = flume::bounded(16);
        (
            Arc::new(Self {
                sink: Once::new(),
                received_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl Application for CapturingApp {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ApplicationSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        total_len: u64,
        stream: &mut dyn stream::Receiver<Segment>,
    ) -> services::Result<()> {
        let payload = buffer_stream(stream, total_len).await?;
        self.received_tx
            .send((bundle_id.source.clone(), payload))
            .map_err(|e| services::Error::Internal(e.into()))
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

struct EchoService {
    sink: Once<Box<dyn ServiceSink>>,
}

impl EchoService {
    fn new() -> Arc<Self> {
        Arc::new(Self { sink: Once::new() })
    }
}

#[async_trait]
impl Service for EchoService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn ServiceSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn stream::Receiver<Segment>,
    ) -> services::Result<()> {
        let data = buffer_stream(stream, total_len).await?;
        let Some(sink) = self.sink.get() else {
            return Ok(());
        };

        let Ok(Parsed {
            data, bundle: raw, ..
        }) = parse(data)
        else {
            return Ok(());
        };
        let Ok(editor) = Editor::new(&raw, &data).with_source(raw.primary.destination.clone())
        else {
            return Ok(());
        };
        let Ok(editor) = editor.with_destination(raw.primary.id.source.clone()) else {
            return Ok(());
        };
        let Ok(chunks) = editor.rebuild() else {
            return Ok(());
        };

        let mut reply = Chunk::flatten_bytes(chunks, data);
        sink.send(&mut reply).await.map(|_| ())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

struct TimedCla {
    sink: Once<Box<dyn Sink>>,
    arrival_tx: flume::Sender<Instant>,
}

impl TimedCla {
    fn new() -> (Arc<Self>, flume::Receiver<Instant>) {
        let (tx, rx) = flume::bounded(4096);
        (
            Arc::new(Self {
                sink: Once::new(),
                arrival_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl Cla for TimedCla {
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
        _bundle_id: &Id,
        _total_len: u64,
        _stream: &mut dyn stream::Receiver<Segment>,
    ) -> cla::Result<ForwardBundleResult> {
        let _ = self.arrival_tx.send(Instant::now());
        Ok(ForwardBundleResult::Sent)
    }
}

fn print_system_info() {
    if let Ok(cpuinfo) = read_to_string("/proc/cpuinfo")
        && let Some(model) = cpuinfo
            .lines()
            .find(|l| l.starts_with("model name"))
            .and_then(|l| l.split(':').nth(1))
    {
        eprintln!("CPU: {}", model.trim());
    }

    let cores = available_parallelism().map(|n| n.get()).unwrap_or(0);
    eprintln!("Cores: {cores}");

    if let Ok(meminfo) = read_to_string("/proc/meminfo")
        && let Some(total) = meminfo
            .lines()
            .find(|l| l.starts_with("MemTotal"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
    {
        eprintln!("RAM: {} GB", total / 1_048_576);
    }

    if let Ok(release) = read_to_string("/etc/os-release")
        && let Some(pretty) = release
            .lines()
            .find(|l| l.starts_with("PRETTY_NAME"))
            .and_then(|l| l.split('=').nth(1))
    {
        eprintln!("OS: {}", pretty.trim_matches('"'));
    }

    eprintln!("Arch: {}", ARCH);

    let runtime_metrics = Handle::current().metrics();
    eprintln!("Tokio workers: {}", runtime_metrics.num_workers());
    eprintln!(
        "Profile: {}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    eprintln!(
        "Date: {}",
        OffsetDateTime::now_utc().format(&Rfc3339).unwrap()
    );
}

fn build_bundle(source: &Eid, destination: &Eid, payload: &[u8]) -> Bytes {
    let (_, data) = Builder::new(source.clone(), destination.clone())
        .with_payload(Cow::Borrowed(payload))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    Bytes::from(data)
}

// INT-BPA-01: App-to-CLA Routing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_to_cla_routing() {
    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, &[remote_node])
        .await
        .unwrap();

    let (app, _app_rx) = CapturingApp::new();
    let source_eid = bpa
        .register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let destination: Eid = "ipn:0.2.99".parse().unwrap();
    app.sink
        .get()
        .unwrap()
        .send(
            destination.clone(),
            Bytes::from_static(b"Hello remote"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for forwarded bundle")
        .expect("Channel closed");

    let Parsed {
        bundle: parsed_bundle,
        ..
    } = parse(forwarded).expect("Failed to parse forwarded bundle");

    assert_eq!(parsed_bundle.primary.id.source, source_eid);
    assert_eq!(parsed_bundle.primary.destination, destination);

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_removal_applied_at_egress() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, &[remote])
        .await
        .unwrap();

    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();
    let inbound = with_deletable_unknown(&build_bundle(&source, &destination, b"payload"));

    let Parsed {
        bundle: crafted, ..
    } = parse(inbound.clone()).expect("crafted bundle parses");
    assert!(
        crafted
            .blocks
            .values()
            .any(|b| b.block_type == Type::Unrecognised(999)),
        "the unknown block is present as ingressed"
    );

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut inbound.clone())
            .await
            .unwrap(),
        Acceptance::Accepted,
        "an unknown deletable block is accepted, not refused"
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("timeout waiting for the forwarded bundle")
        .expect("channel closed");

    let Parsed {
        bundle: forwarded, ..
    } = parse(forwarded).expect("forwarded bundle parses");
    assert!(
        forwarded
            .blocks
            .values()
            .all(|b| b.block_type != Type::Unrecognised(999)),
        "the deferred removal is applied at the egress door"
    );
    assert!(forwarded.blocks.contains_key(&1), "the payload survives");

    bpa.shutdown().await;
}

struct CapturingService {
    sink: Once<Box<dyn ServiceSink>>,
    delivered_tx: flume::Sender<Bytes>,
}

impl CapturingService {
    fn new() -> (Arc<Self>, flume::Receiver<Bytes>) {
        let (delivered_tx, rx) = flume::unbounded();
        (
            Arc::new(Self {
                sink: Once::new(),
                delivered_tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl Service for CapturingService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn ServiceSink>) {
        self.sink.call_once(|| sink);
    }
    async fn on_unregister(&self) {}
    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn stream::Receiver<Segment>,
    ) -> services::Result<()> {
        let data = buffer_stream(stream, total_len).await?;
        let _ = self.delivered_tx.send(data);
        Ok(())
    }
    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_removal_applied_at_delivery() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (service, delivered_rx) = CapturingService::new();
    let endpoint = bpa
        .register_service(ServiceId::Ipn(7), service)
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let inbound = with_deletable_unknown(&build_bundle(&source, &endpoint, b"payload"));

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut inbound.clone())
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    let delivered = timeout(Duration::from_secs(5), delivered_rx.recv_async())
        .await
        .expect("timeout waiting for the delivered bundle")
        .expect("channel closed");

    let Parsed {
        bundle: delivered, ..
    } = parse(delivered).expect("delivered bundle parses");
    assert!(
        delivered
            .blocks
            .values()
            .all(|b| b.block_type != Type::Unrecognised(999)),
        "the deferred removal is applied at the deliver door"
    );
    assert!(delivered.blocks.contains_key(&1), "the payload survives");

    bpa.shutdown().await;
}

fn with_deletable_unknown(base: &Bytes) -> Bytes {
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64);
        a.emit(&2u64);
        a.emit(&0x10u64); // flags: delete_block_on_failure
        a.emit(&0u64);
        a.emit(&CborBytes(&[0xDE, 0xAD]));
    });
    assert_eq!(base[0], 0x9F, "bundle is an indefinite array");
    let (_, primary_len) = skip_value(&base[1..], 16).expect("skip primary");
    let insert = 1 + primary_len;
    let mut modified = Vec::with_capacity(base.len() + unknown.len());
    modified.extend_from_slice(&base[..insert]);
    modified.extend_from_slice(&unknown);
    modified.extend_from_slice(&base[insert..]);
    Bytes::from(modified)
}

struct ScheduledBlockObserver {
    saw_scheduled: Arc<AtomicBool>,
}

impl Rewriter for ScheduledBlockObserver {
    fn rewrite(&self, cx: &mut RewriteContext<'_>) {
        if cx
            .bundle()
            .blocks
            .values()
            .any(|b| b.block_type == Type::Unrecognised(999))
        {
            self.saw_scheduled.store(true, Ordering::SeqCst);
        }
        // A refused insert is a no-match, never a panic: a panicking filter
        // aborts the node.
        let _ = cx.editor().insert(
            INSERTED,
            BlockFlags::default(),
            CrcType::None,
            emit(&42u64).0.into(),
        );
    }
}

fn assert_insert_survives(data: Bytes) {
    let out = parse(data).expect("the bundle parses");
    assert!(
        out.bundle
            .blocks
            .values()
            .all(|b| b.block_type != Type::Unrecognised(999)),
        "the scheduled removal is applied"
    );
    let inserted = out
        .bundle
        .blocks
        .values()
        .find(|b| b.block_type == INSERTED)
        .expect("the Rewriter's insert survives the removal");
    assert_eq!(inserted.payload(&out.data), Some(emit(&42u64).0.as_slice()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_removal_precedes_the_egress_rewriters() {
    let saw_scheduled = Arc::new(AtomicBool::new(false));
    let mut pack = FilterPack::new("test");
    pack.egress_rewriter(
        "observer",
        ScheduledBlockObserver {
            saw_scheduled: saw_scheduled.clone(),
        },
    );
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
        .add_filters(pack)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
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

    let inbound = with_deletable_unknown(&build_bundle(
        &"ipn:0.9.1".parse().unwrap(),
        &"ipn:0.2.99".parse().unwrap(),
        b"payload",
    ));
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut inbound.clone())
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("timeout waiting for the forwarded bundle")
        .expect("channel closed");

    assert!(
        !saw_scheduled.load(Ordering::SeqCst),
        "the Rewriter never sees the scheduled block"
    );
    assert_insert_survives(forwarded);

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_removal_precedes_the_deliver_chain() {
    let saw_scheduled = Arc::new(AtomicBool::new(false));
    let mut pack = FilterPack::new("test");
    pack.deliver_rewriter(
        "observer",
        ScheduledBlockObserver {
            saw_scheduled: saw_scheduled.clone(),
        },
    );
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
        .add_filters(pack)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (service, delivered_rx) = CapturingService::new();
    let endpoint = bpa
        .register_service(ServiceId::Ipn(7), service)
        .await
        .unwrap();
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let inbound = with_deletable_unknown(&build_bundle(
        &"ipn:0.9.1".parse().unwrap(),
        &endpoint,
        b"payload",
    ));
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut inbound.clone())
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    let delivered = timeout(Duration::from_secs(5), delivered_rx.recv_async())
        .await
        .expect("timeout waiting for the delivered bundle")
        .expect("channel closed");

    assert!(
        !saw_scheduled.load(Ordering::SeqCst),
        "the Rewriter never sees the scheduled block"
    );
    assert_insert_survives(delivered);

    bpa.shutdown().await;
}

// INT-BPA-02: Echo Round-Trip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn echo_round_trip() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let echo = EchoService::new();
    bpa.register_service(ServiceId::Ipn(7), echo).await.unwrap();

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let echo_dest: Eid = "ipn:0.1.7".parse().unwrap();
    let mut inbound = build_bundle(&remote_source, &echo_dest, b"ping");

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for echo reply")
        .expect("Channel closed");

    let Parsed {
        bundle: parsed_bundle,
        ..
    } = parse(forwarded).expect("Failed to parse echo reply");

    assert_eq!(
        parsed_bundle.primary.destination, remote_source,
        "Echo reply destination should be the original source"
    );
    assert_eq!(
        parsed_bundle.primary.id.source, echo_dest,
        "Echo reply source should be the echo service"
    );

    bpa.shutdown().await;
}

async fn streamed_originate_setup() -> (Bpa, Arc<EchoService>, flume::Receiver<Bytes>, Eid) {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let service = EchoService::new();
    bpa.register_service(ServiceId::Ipn(7), service.clone())
        .await
        .unwrap();

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    (bpa, service, forwarded_rx, "ipn:0.1.7".parse().unwrap())
}

// INT-BPA-12: streamed service originate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_originate_forwards() {
    let (bpa, service, forwarded_rx, source_eid) = streamed_originate_setup().await;

    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&source_eid, &destination, b"streamed-originate");

    let third = data.len() / 3;
    let (tx, mut rx) = channel::bounded(4);
    tx.send(Segment::Next(data.slice(..third))).await.unwrap();
    tx.send(Segment::Next(data.slice(third..2 * third)))
        .await
        .unwrap();
    tx.send(Segment::Final(data.slice(2 * third..)))
        .await
        .unwrap();
    drop(tx);

    let id = service
        .sink
        .get()
        .unwrap()
        .send(&mut rx)
        .await
        .expect("streamed send failed");
    assert_eq!(id.source, source_eid);

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for forwarded bundle")
        .expect("Channel closed");

    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id, id);
    assert_eq!(parsed.bundle.primary.destination, destination);

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_cancel_stores_nothing() {
    let (bpa, service, forwarded_rx, source_eid) = streamed_originate_setup().await;

    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&source_eid, &destination, b"cancelled");

    let (tx, mut rx) = channel::bounded(4);
    tx.send(Segment::Next(data.slice(..data.len() / 2)))
        .await
        .unwrap();
    drop(tx);

    let result = service.sink.get().unwrap().send(&mut rx).await;
    assert!(matches!(result, Err(services::Error::StreamCancelled)));

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "a cancelled stream must not originate a bundle"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_unregister_cancels_parked_send() {
    let (bpa, service, _forwarded_rx, source_eid) = streamed_originate_setup().await;

    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&source_eid, &destination, b"parked");

    // The second send completes only once the consumer has pulled the first.
    let (tx, mut rx) = channel::bounded(1);
    tx.send(Segment::Next(data.slice(..data.len() / 3)))
        .await
        .unwrap();

    let parked = {
        let service = service.clone();
        spawn(async move { service.sink.get().unwrap().send(&mut rx).await })
    };
    tx.send(Segment::Next(data.slice(data.len() / 3..data.len() / 2)))
        .await
        .unwrap();

    service.sink.get().unwrap().unregister().await;

    // The timeout only bounds a regression.
    let result = timeout(Duration::from_secs(5), parked)
        .await
        .expect("parked send was not woken by unregistration")
        .expect("task panicked");
    assert!(matches!(result, Err(services::Error::StreamCancelled)));
    drop(tx);

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_send_rejects_spoofed_source() {
    let (bpa, service, _forwarded_rx, _source_eid) = streamed_originate_setup().await;

    let spoofed: Eid = "ipn:0.1.99".parse().unwrap();
    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&spoofed, &destination, b"spoofed");

    let (tx, mut rx) = channel::bounded(1);
    tx.send(Segment::Final(data)).await.unwrap();
    drop(tx);

    let result = service.sink.get().unwrap().send(&mut rx).await;
    assert!(matches!(
        result,
        Err(services::Error::InvalidDestination(_))
    ));

    bpa.shutdown().await;
}

#[cfg(feature = "rfc9173")]
async fn originate_raw_and_forward(
    service: &EchoService,
    forwarded_rx: &flume::Receiver<Bytes>,
    data: Bytes,
) -> Parsed {
    let (tx, mut rx) = channel::bounded(1);
    tx.send(Segment::Final(data)).await.unwrap();
    drop(tx);
    service
        .sink
        .get()
        .unwrap()
        .send(&mut rx)
        .await
        .expect("origination admits the bundle");
    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("timeout waiting for the forwarded bundle")
        .expect("channel closed");
    parse(forwarded).expect("the forwarded bundle parses")
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_send_accepts_an_undecryptable_hop_count() {
    let (bpa, service, forwarded_rx, source_eid) = streamed_originate_setup().await;

    // The key's value is immaterial and generated (T22).
    let mut key_bytes = vec![0u8; 32];
    SysRng.try_fill_bytes(&mut key_bytes).unwrap();
    let key = Key {
        key_type: KeyType::octet_sequence(key_bytes),
        key_algorithm: None,
        enc_algorithm: Some(EncAlgorithm::A256GCM),
        operations: Some([Operation::Encrypt].into_iter().collect()),
        id: None,
        key_use: None,
    };
    let (built, data) = Builder::new(source_eid.clone(), "ipn:0.2.1".parse().unwrap())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 0,
        })
        .with_payload(b"undecryptable hop count".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let hop_count = *built
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::HopCount)
        .expect("the builder emitted the Hop Count block")
        .0;
    let encrypted = parse(Bytes::from(
        Encryptor::new(&built, &data)
            .encrypt_block(
                hop_count,
                EncryptContext::AES_GCM(Default::default()),
                source_eid,
                &key,
            )
            .map_err(|(_, e)| e)
            .expect("encrypt the Hop Count block")
            .rebuild()
            .expect("rebuild the encrypted bundle"),
    ))
    .unwrap();

    let out = originate_raw_and_forward(&service, &forwarded_rx, encrypted.data.clone()).await;
    let before = &encrypted.bundle.blocks[&hop_count];
    let after = out
        .bundle
        .blocks
        .values()
        .find(|b| b.block_type == Type::HopCount)
        .expect("the Hop Count block travels");
    assert!(after.bcb.is_some(), "the block stays encrypted");
    assert_eq!(
        after.payload(&out.data),
        before.payload(&encrypted.data),
        "the encrypted block travels unchanged"
    );

    bpa.shutdown().await;
}

// INT-BPA-03: Local Delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_delivery() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let mut inbound = build_bundle(&remote_source, &local_dest, b"Hello local");

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    let (source, payload) =
        // The timeout only bounds a regression.
        timeout(Duration::from_secs(5), app_rx.recv_async())
            .await
            .expect("Timeout waiting for local delivery")
            .expect("Channel closed");

    assert_eq!(source, remote_source, "Delivered source should match");
    assert_eq!(
        payload.as_ref(),
        b"Hello local",
        "Delivered payload should match"
    );

    bpa.shutdown().await;
}

fn splice_unrecognised_bcb(data: &[u8]) -> Bytes {
    let result_val = [0x41u8, 0xAA];
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let mut asb = emit(&[1u64]).0;
    asb.extend(emit(&99u64).0);
    asb.extend(emit(&0u64).0);
    asb.extend(emit(&source).0);
    asb.extend(emit_array(Some(1), |results| {
        results.emit_array(Some(1), |target_results| {
            target_results.emit(&(1u64, Raw(&result_val)));
        });
    }));

    let bcb_block = emit_array(Some(5), |a| {
        a.emit(&12u64);
        a.emit(&2u64);
        a.emit(&0x03u64); // flags: must_replicate | report_on_failure
        a.emit(&0u64);
        a.emit(&CborBytes(&asb));
    });

    assert_eq!(data[0], 0x9F, "Bundle should start with indefinite array");
    let (_, primary_len) = skip_value(&data[1..], 16).expect("Should skip primary block");
    let insert = 1 + primary_len;
    let mut modified = Vec::with_capacity(data.len() + bcb_block.len());
    modified.extend_from_slice(&data[..insert]);
    modified.extend_from_slice(&bcb_block);
    modified.extend_from_slice(&data[insert..]);
    modified.into()
}

// RFC 9172 Section 7.1: the `UnknownSecurityOperation` reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reception_report_carries_unknown_security_operation() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();
    let (_, data) = Builder::new(remote_source.clone(), destination.clone())
        .with_flags(Flags {
            receipt_report_requested: true,
            ..Default::default()
        })
        .with_payload(Cow::Borrowed(b"opaque"))
        .build(CreationTimestamp::now())
        .unwrap();
    let mut inbound = splice_unrecognised_bcb(&data);

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    let mut report = None;
    let mut original = None;
    for _ in 0..2 {
        // The timeout only bounds a regression.
        let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
            .await
            .expect("Timeout waiting for forwarded bundle")
            .expect("Channel closed");
        let parsed = parse(forwarded).expect("Failed to parse forwarded");
        if parsed.bundle.primary.flags.is_admin_record {
            report = Some(parsed);
        } else {
            original = Some(parsed);
        }
    }

    let original = original.expect("Original bundle should be forwarded");
    assert_eq!(original.bundle.primary.destination, destination);
    assert!(
        original
            .bundle
            .blocks
            .values()
            .any(|b| matches!(b.block_type, Type::BlockSecurity)),
        "Forwarded bundle should still carry the BCB"
    );

    let report = report.expect("Reception report should be emitted");
    assert_eq!(report.bundle.primary.destination, remote_source);
    let body = report
        .bundle
        .blocks
        .get(&1)
        .expect("Report has a payload block")
        .payload(&report.data)
        .expect("Report payload in bundle");
    let record = cbor_parse::<AdministrativeRecord>(body)
        .expect("Report payload is an administrative record");
    let AdministrativeRecord::BundleStatusReport(status) = record;
    assert_eq!(status.reason, ReasonCode::UnknownSecurityOperation);
    assert!(status.received.is_some(), "Reception assertion present");
    assert_eq!(status.bundle_id.source, remote_source);

    bpa.shutdown().await;
}

// INT-BPA-12: streamed CLA ingress.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_streamed_ingress_delivers() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, b"streamed ingress");

    let third = inbound.len() / 3;
    let (tx, mut rx) = channel::bounded(1);
    let segments = vec![
        Segment::Next(inbound.slice(..third)),
        Segment::Next(inbound.slice(third..2 * third)),
        Segment::Final(inbound.slice(2 * third..)),
    ];
    let producer = spawn(async move {
        for segment in segments {
            tx.send(segment).await.unwrap();
        }
    });

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut rx)
            .await
            .unwrap(),
        Acceptance::Accepted
    );
    producer.await.unwrap();

    let (source, payload) =
        // The timeout only bounds a regression.
        timeout(Duration::from_secs(5), app_rx.recv_async())
            .await
            .expect("Timeout waiting for streamed delivery")
            .expect("Channel closed");
    assert_eq!(source, remote_source);
    assert_eq!(payload.as_ref(), b"streamed ingress");

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_unregister_cancels_parked_stream() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    // A real bundle prefix: the gate parses eagerly and rejects arbitrary bytes.
    let inbound = build_bundle(&remote_source, &local_dest, b"parked");
    // The second send completes only once the consumer has pulled the first.
    let (tx, mut rx) = channel::bounded(1);
    tx.send(Segment::Next(inbound.slice(..inbound.len() / 3)))
        .await
        .unwrap();

    let parked = {
        let cla = cla.clone();
        spawn(async move { cla.sink.get().unwrap().dispatch(None, None, &mut rx).await })
    };
    tx.send(Segment::Next(
        inbound.slice(inbound.len() / 3..inbound.len() / 2),
    ))
    .await
    .unwrap();

    cla.sink.get().unwrap().unregister().await;

    // The timeout only bounds a regression.
    let result = timeout(Duration::from_secs(5), parked)
        .await
        .expect("parked stream was not woken by unregistration")
        .expect("task panicked");
    assert!(matches!(result, Err(cla::Error::Disconnected)));
    drop(tx);

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_streamed_ingress_truncation_is_refused() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, b"truncated");

    let (tx, mut rx) = channel::bounded(4);
    tx.send(Segment::Next(inbound.slice(..inbound.len() / 2)))
        .await
        .unwrap();
    drop(tx);

    let result = cla.sink.get().unwrap().dispatch(None, None, &mut rx).await;
    assert_eq!(result.unwrap(), Acceptance::Refused);

    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "a truncated stream must not deliver");
}

async fn abandoned_transfer_setup() -> (
    Bpa,
    Arc<CapturingApp>,
    flume::Receiver<(Eid, Bytes)>,
    Arc<PipelineCla>,
) {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    (bpa, app, app_rx, cla)
}

async fn dispatch_abandoned(cla: &PipelineCla, segments: Vec<Segment>) -> Acceptance {
    let (tx, mut rx) = channel::bounded(segments.len());
    for segment in segments {
        tx.send(segment).await.unwrap();
    }
    drop(tx);

    cla.sink
        .get()
        .unwrap()
        .dispatch(None, None, &mut rx)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_complete_at_head_without_final_is_refused() {
    let (bpa, _app, app_rx, cla) = abandoned_transfer_setup().await;

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, b"abandoned");

    assert_eq!(
        dispatch_abandoned(&cla, vec![Segment::Next(inbound)]).await,
        Acceptance::Refused
    );

    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "an abandoned transfer must not deliver");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_segmented_without_final_is_refused() {
    let (bpa, _app, app_rx, cla) = abandoned_transfer_setup().await;

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, &vec![0xA5_u8; 20_000]);

    let segments = inbound
        .chunks(1000)
        .map(|chunk| Segment::Next(Bytes::copy_from_slice(chunk)))
        .collect();
    assert_eq!(
        dispatch_abandoned(&cla, segments).await,
        Acceptance::Refused
    );

    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "an abandoned transfer must not deliver");
}

struct SegmentReceiver {
    segments: Mutex<VecDeque<Segment>>,
}

impl SegmentReceiver {
    fn new(data: &[u8], chunk: usize) -> Self {
        let mut segments = VecDeque::new();
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + chunk).min(data.len());
            let piece = Bytes::copy_from_slice(&data[offset..end]);
            segments.push_back(if end == data.len() {
                Segment::Final(piece)
            } else {
                Segment::Next(piece)
            });
            offset = end;
        }
        Self {
            segments: Mutex::new(segments),
        }
    }

    fn remaining(&self) -> usize {
        self.segments.lock().unwrap().len()
    }
}

#[async_trait]
impl stream::Receiver<Segment> for SegmentReceiver {
    async fn recv(&mut self) -> Result<Segment, RecvError> {
        self.segments.lock().unwrap().pop_front().ok_or(RecvError)
    }
}

struct ParkedReceiver {
    segments: VecDeque<Segment>,
}

impl ParkedReceiver {
    fn new(data: &[u8], chunk: usize, count: usize) -> Self {
        Self {
            segments: data
                .chunks(chunk)
                .take(count)
                .map(|c| Segment::Next(Bytes::copy_from_slice(c)))
                .collect(),
        }
    }
}

#[async_trait]
impl stream::Receiver<Segment> for ParkedReceiver {
    async fn recv(&mut self) -> Result<Segment, RecvError> {
        match self.segments.pop_front() {
            Some(segment) => Ok(segment),
            None => pending().await,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn segmented_payload_local_delivery() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let payload = vec![0xA5_u8; 20_000];
    let inbound = build_bundle(&remote_source, &local_dest, &payload);

    let mut stream = SegmentReceiver::new(&inbound, 1000);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut stream)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    let (source, delivered) =
        // The timeout only bounds a regression.
        timeout(Duration::from_secs(5), app_rx.recv_async())
            .await
            .expect("Timeout waiting for streamed local delivery")
            .expect("Channel closed");
    assert_eq!(source, remote_source, "Delivered source should match");
    assert_eq!(
        delivered.as_ref(),
        payload.as_slice(),
        "Full streamed payload should be delivered intact"
    );

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_arrival_never_awaits_the_payload() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let payload = vec![0xA5_u8; 20_000];
    let inbound = build_bundle(&remote_source, &local_dest, &payload);

    let mut stream = SegmentReceiver::new(&inbound, 1000);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut stream)
            .await
            .unwrap(),
        Acceptance::Accepted
    );
    // The timeout only bounds a regression.
    timeout(Duration::from_secs(5), app_rx.recv_async())
        .await
        .expect("Timeout waiting for first delivery")
        .expect("Channel closed");

    // The timeout only bounds a regression.
    let mut replay = ParkedReceiver::new(&inbound, 1000, 3);
    let acceptance = timeout(
        Duration::from_secs(5),
        cla.sink.get().unwrap().dispatch(None, None, &mut replay),
    )
    .await
    .expect("Timeout: the duplicate arrival awaited its parked payload")
    .unwrap();
    assert_eq!(
        acceptance,
        Acceptance::Accepted,
        "a committed duplicate is acked so the peer stops resending"
    );

    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "the duplicate must not deliver");
}

fn build_expired_bundle(source: &Eid, destination: &Eid, payload: &[u8]) -> Bytes {
    let past = OffsetDateTime::now_utc() - Duration::from_secs(3600);
    let timestamp = CreationTimestamp::from_parts(Some(DtnTime::saturating_from(past)), 1);
    let (_, data) = Builder::new(source.clone(), destination.clone())
        .with_lifetime(Duration::from_secs(60))
        .with_payload(Cow::Borrowed(payload))
        .build(timestamp)
        .expect("Failed to build expired bundle");
    Bytes::from(data)
}

fn build_hop_exhausted_bundle(source: &Eid, destination: &Eid, payload: &[u8]) -> Bytes {
    let hop = HopInfo {
        limit: NonZeroU8::new(1).unwrap(),
        count: 2,
    };
    let (_, data) = Builder::new(source.clone(), destination.clone())
        .with_hop_count(&hop)
        .with_payload(Cow::Borrowed(payload))
        .build(CreationTimestamp::now())
        .expect("Failed to build hop-exhausted bundle");
    Bytes::from(data)
}

// RFC 9171 Section 5.4: the early-reject gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn segmented_gate_drops_before_draining_payload() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let sink = || cla.sink.get().unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let payload = vec![0xA5_u8; 20_000];

    let expired = build_expired_bundle(&remote_source, &local_dest, &payload);
    let mut stream = SegmentReceiver::new(&expired, 1000);
    assert_eq!(
        sink().dispatch(None, None, &mut stream).await.unwrap(),
        Acceptance::Accepted
    );
    assert!(
        stream.remaining() > 0,
        "expired bundle must be dropped before the payload tail is drained"
    );

    let hopped = build_hop_exhausted_bundle(&remote_source, &local_dest, &payload);
    let mut stream = SegmentReceiver::new(&hopped, 1000);
    assert_eq!(
        sink().dispatch(None, None, &mut stream).await.unwrap(),
        Acceptance::Accepted
    );
    assert!(
        stream.remaining() > 0,
        "hop-exhausted bundle must be dropped before the payload tail is drained"
    );

    let valid = build_bundle(&remote_source, &local_dest, &payload);
    let mut stream = SegmentReceiver::new(&valid, 1000);
    assert_eq!(
        sink().dispatch(None, None, &mut stream).await.unwrap(),
        Acceptance::Accepted
    );
    assert_eq!(
        stream.remaining(),
        0,
        "a valid bundle drains its whole payload"
    );

    let (_src, delivered) =
        // The timeout only bounds a regression.
        timeout(Duration::from_secs(5), app_rx.recv_async())
            .await
            .expect("Timeout waiting for the valid control bundle")
            .expect("Channel closed");
    assert_eq!(delivered.as_ref(), payload.as_slice());
    assert!(
        app_rx.is_empty(),
        "neither gated bundle should have been delivered"
    );

    bpa.shutdown().await;
}

// RFC 9171 Sections 5.6 and 5.10: one record asserts reception and deletion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_reports_hop_exhaustion_but_not_expiry() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();
    let report_flags = Flags {
        receipt_report_requested: true,
        delete_report_requested: true,
        ..Default::default()
    };

    let (_, data) = Builder::new(remote_source.clone(), destination.clone())
        .with_flags(report_flags.clone())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(1).unwrap(),
            count: 2,
        })
        .with_payload(Cow::Borrowed(b"opaque".as_slice()))
        .build(CreationTimestamp::now())
        .unwrap();
    let mut inbound = Bytes::from(data);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for a status report")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(
        parsed.bundle.primary.flags.is_admin_record,
        "only status reports may leave the node for a gated bundle"
    );
    assert_eq!(parsed.bundle.primary.destination, remote_source);
    let body = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&parsed.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        cbor_parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, remote_source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::HopLimitExceeded);

    let past = OffsetDateTime::now_utc() - Duration::from_secs(3600);
    let timestamp = CreationTimestamp::from_parts(Some(DtnTime::saturating_from(past)), 1);
    let (_, data) = Builder::new(remote_source.clone(), destination)
        .with_flags(report_flags)
        .with_lifetime(Duration::from_secs(60))
        .with_payload(Cow::Borrowed(b"opaque".as_slice()))
        .build(timestamp)
        .unwrap();
    let mut inbound = Bytes::from(data);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "an expired-at-arrival bundle must produce no reports at all"
    );
}

// RFC 9171 Sections 5.6 and 5.10: one record asserts reception and deletion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_failure_reports_reception_then_deletion() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();

    let (_, data) = Builder::new(remote_source.clone(), destination)
        .with_flags(Flags {
            receipt_report_requested: true,
            delete_report_requested: true,
            ..Default::default()
        })
        .with_payload(Cow::Owned(vec![0xA5_u8; 50_000]))
        .build(CreationTimestamp::now())
        .unwrap();
    let mut data = data.into_vec();
    let corrupt_at = data.len() - 100; // inside the payload body, before its CRC field
    data[corrupt_at] ^= 0xFF;

    let mut stream = SegmentReceiver::new(&data, 1000);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut stream)
            .await
            .unwrap(),
        Acceptance::Accepted,
        "a complete-but-corrupt transfer is accepted and terminated, never refused"
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for a status report")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(
        parsed.bundle.primary.flags.is_admin_record,
        "only status reports may leave the node for a drain-dropped bundle"
    );
    assert_eq!(parsed.bundle.primary.destination, remote_source);
    let body = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&parsed.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        cbor_parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, remote_source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnintelligible);

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
}

// RFC 9171 Section 5.6 Step 4: the delete-bundle case.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn header_failure_reports_reception_then_deletion() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();

    let (_, data) = Builder::new(remote_source.clone(), destination)
        .with_flags(Flags {
            receipt_report_requested: true,
            delete_report_requested: true,
            ..Default::default()
        })
        .with_payload(Cow::Borrowed(b"opaque"))
        .build(CreationTimestamp::now())
        .unwrap();
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64);
        a.emit(&2u64);
        a.emit(&0x04u64); // flags: delete_bundle_on_failure
        a.emit(&0u64);
        a.emit(&CborBytes(&[0xDE, 0xAD]));
    });
    assert_eq!(data[0], 0x9F, "bundle is an indefinite array");
    let (_, primary_len) = skip_value(&data[1..], 16).expect("skip primary");
    let insert = 1 + primary_len;
    let mut modified = Vec::with_capacity(data.len() + unknown.len());
    modified.extend_from_slice(&data[..insert]);
    modified.extend_from_slice(&unknown);
    modified.extend_from_slice(&data[insert..]);
    let mut inbound = Bytes::from(modified);

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted,
        "a complete-but-unsupported bundle is accepted and terminated, never refused"
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for a status report")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(
        parsed.bundle.primary.flags.is_admin_record,
        "only status reports may leave the node for a rejected bundle"
    );
    assert_eq!(parsed.bundle.primary.destination, remote_source);
    let body = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&parsed.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        cbor_parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, remote_source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
}

// RFC 9171 Section 5.6 Step 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step4_block_flag_report_survives_delete_bundle() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();

    let base = build_bundle(&remote_source, &destination, b"payload");
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64);
        a.emit(&2u64);
        a.emit(&0x06u64); // flags: report_on_failure | delete_bundle_on_failure
        a.emit(&0u64);
        a.emit(&CborBytes(&[0xDE, 0xAD]));
    });
    assert_eq!(base[0], 0x9F, "bundle is an indefinite array");
    let (_, primary_len) = skip_value(&base[1..], 16).expect("skip primary");
    let insert = 1 + primary_len;
    let mut modified = Vec::with_capacity(base.len() + unknown.len());
    modified.extend_from_slice(&base[..insert]);
    modified.extend_from_slice(&unknown);
    modified.extend_from_slice(&base[insert..]);
    let mut inbound = Bytes::from(modified);

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted,
        "a complete-but-unsupported bundle is accepted and terminated, never refused"
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for the block-flag reception report")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(
        parsed.bundle.primary.flags.is_admin_record,
        "only the status report may leave the node"
    );
    let body = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&parsed.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        cbor_parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, remote_source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_none(), "no deletion report was requested");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
}

// RFC 9171 Section 5.6 Step 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reception_only_reject_carries_step4_reason() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();

    let (_, data) = Builder::new(remote_source.clone(), destination)
        .with_flags(Flags {
            receipt_report_requested: true,
            ..Default::default()
        })
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(1).unwrap(),
            count: 2,
        })
        .with_payload(Cow::Borrowed(b"opaque"))
        .build(CreationTimestamp::now())
        .unwrap();
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64);
        a.emit(&3u64); // the builder's Hop Count block takes 2
        a.emit(&0x02u64); // flags: report_on_failure
        a.emit(&0u64);
        a.emit(&CborBytes(&[0xDE, 0xAD]));
    });
    assert_eq!(data[0], 0x9F, "bundle is an indefinite array");
    let (_, primary_len) = skip_value(&data[1..], 16).expect("skip primary");
    let insert = 1 + primary_len;
    let mut modified = Vec::with_capacity(data.len() + unknown.len());
    modified.extend_from_slice(&data[..insert]);
    modified.extend_from_slice(&unknown);
    modified.extend_from_slice(&data[insert..]);
    let mut inbound = Bytes::from(modified);

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for a status report")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(parsed.bundle.primary.flags.is_admin_record);
    assert_eq!(parsed.bundle.primary.destination, remote_source);
    let body = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&parsed.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        cbor_parse(body).expect("report payload is an admin record");
    assert!(status.received.is_some(), "reception asserted");
    assert!(
        status.deleted.is_none(),
        "no deletion asserted without the request flag"
    );
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
}

// RFC 9171 Section 5.6 Step 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step4_block_flag_alone_forces_reception_report() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();

    let base = build_bundle(&remote_source, &destination, b"payload");
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64);
        a.emit(&2u64);
        a.emit(&0x02u64); // flags: report_on_failure
        a.emit(&0u64);
        a.emit(&CborBytes(&[0xDE, 0xAD]));
    });
    assert_eq!(base[0], 0x9F, "bundle is an indefinite array");
    let (_, primary_len) = skip_value(&base[1..], 16).expect("skip primary");
    let insert = 1 + primary_len;
    let mut modified = Vec::with_capacity(base.len() + unknown.len());
    modified.extend_from_slice(&base[..insert]);
    modified.extend_from_slice(&unknown);
    modified.extend_from_slice(&base[insert..]);
    let mut inbound = Bytes::from(modified);

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    let mut report = None;
    let mut original = None;
    for _ in 0..2 {
        // The timeout only bounds a regression.
        let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
            .await
            .expect("Timeout waiting for a forwarded bundle")
            .expect("Channel closed");
        let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
        if parsed.bundle.primary.flags.is_admin_record {
            report = Some(parsed);
        } else {
            original = Some(parsed);
        }
    }

    let original = original.expect("original bundle forwarded");
    assert!(
        original
            .bundle
            .blocks
            .values()
            .any(|b| b.block_type == Type::Unrecognised(999)),
        "the unrecognised block rides on unchanged"
    );

    let report = report.expect("block-demanded reception report emitted");
    assert_eq!(report.bundle.primary.destination, remote_source);
    let body = report
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&report.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        cbor_parse(body).expect("report payload is an admin record");
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_none(), "nothing was deleted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    bpa.shutdown().await;
}

// RFC 9171 Section 4.2.3: a null report-to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step4_forced_report_suppressed_for_null_report_to() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let destination: Eid = "ipn:0.2.99".parse().unwrap();

    let (_, data) = Builder::new(remote_source.clone(), destination.clone())
        .with_report_to("dtn:none".parse().unwrap())
        .with_payload(Cow::Borrowed(b"payload"))
        .build(CreationTimestamp::now())
        .unwrap();
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64);
        a.emit(&2u64);
        a.emit(&0x02u64); // flags: report_on_failure
        a.emit(&0u64);
        a.emit(&CborBytes(&[0xDE, 0xAD]));
    });
    assert_eq!(data[0], 0x9F, "bundle is an indefinite array");
    let (_, primary_len) = skip_value(&data[1..], 16).expect("skip primary");
    let insert = 1 + primary_len;
    let mut modified = Vec::with_capacity(data.len() + unknown.len());
    modified.extend_from_slice(&data[..insert]);
    modified.extend_from_slice(&unknown);
    modified.extend_from_slice(&data[insert..]);
    let mut inbound = Bytes::from(modified);

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for the forwarded bundle")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(
        !parsed.bundle.primary.flags.is_admin_record,
        "no report may be addressed to the null endpoint"
    );
    assert_eq!(parsed.bundle.primary.destination, destination);

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one bundle leaves the node"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_bundle_in_one_final_is_reported() {
    assert_short_final_is_reported(short_bundle(), None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_bundle_in_segments_is_reported() {
    assert_short_final_is_reported(short_bundle(), Some(1000)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_final_short_within_one_parser_chunk_is_reported() {
    let full = reporting_bundle(10_000);
    assert_short_final_is_reported(full.slice(..full.len() - 100), None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandoned_short_transfer_is_refused_and_unreported() {
    let (bpa, _app, app_rx, cla, forwarded_rx) = short_final_setup().await;
    let segments = short_bundle()
        .chunks(1000)
        .map(|chunk| Segment::Next(Bytes::copy_from_slice(chunk)))
        .collect();
    assert_eq!(
        dispatch_abandoned(&cla, segments).await,
        Acceptance::Refused
    );

    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "an abandoned transfer must not deliver");
    assert!(
        forwarded_rx.is_empty(),
        "an abandoned transfer is never reported"
    );
}

fn reporting_bundle(payload_len: usize) -> Bytes {
    let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.1.42".parse().unwrap())
        .with_flags(Flags {
            receipt_report_requested: true,
            delete_report_requested: true,
            ..Default::default()
        })
        .with_payload(Cow::Owned(vec![0xA5_u8; payload_len]))
        .build(CreationTimestamp::now())
        .unwrap();
    Bytes::from(data)
}

fn short_bundle() -> Bytes {
    reporting_bundle(20_000).slice(..8_000)
}

async fn short_final_setup() -> (
    Bpa,
    Arc<CapturingApp>,
    flume::Receiver<(Eid, Bytes)>,
    Arc<PipelineCla>,
    flume::Receiver<Bytes>,
) {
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
        .build()
        .await
        .unwrap();
    bpa.start(false).await;
    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            ClaAddress::Private("peer".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();
    (bpa, app, app_rx, cla, forwarded_rx)
}

async fn assert_short_final_is_reported(short: Bytes, chunk: Option<usize>) {
    let mut stream = SegmentReceiver::new(&short, chunk.unwrap_or(short.len()));
    assert_rejected_with_one_report(&mut stream).await;
}

async fn assert_rejected_with_one_report(stream: &mut SegmentReceiver) {
    let (bpa, _app, app_rx, cla, forwarded_rx) = short_final_setup().await;

    // The timeout only bounds a regression.
    let result = timeout(
        Duration::from_secs(5),
        cla.sink.get().unwrap().dispatch(None, None, stream),
    )
    .await
    .expect("a complete transfer must not hang the ingress task");
    assert_eq!(
        result.unwrap(),
        Acceptance::Accepted,
        "an invalid bundle in a complete transfer is accepted and dropped"
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for the status report")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(
        parsed.bundle.primary.flags.is_admin_record,
        "only the status report may leave the node"
    );
    let body = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&parsed.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        cbor_parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, "ipn:0.2.1".parse::<Eid>().unwrap());
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnintelligible);

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
    assert!(
        app_rx.is_empty(),
        "the invalid bundle must not be delivered"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_crc_mismatch_is_reported_however_it_arrives() {
    let mut bad = reporting_bundle(1000).to_vec();
    // The trailer is `44 c0 c1 c2 c3 FF`.
    let last_crc_byte = bad.len() - 2;
    bad[last_crc_byte] ^= 0xFF;
    let bad = Bytes::from(bad);

    assert_short_final_is_reported(bad.clone(), None).await;

    let mut stream = SegmentReceiver {
        segments: Mutex::new(VecDeque::from([
            Segment::Next(bad),
            Segment::Final(Bytes::new()),
        ])),
    };
    assert_rejected_with_one_report(&mut stream).await;
}

// R-04: the ingress size cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_size_cap_refuses_oversized_bundle() {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, &vec![0xA5_u8; 20_000]);

    {
        let bpa = Bpa::builder()
            .node_ids(node_ids.clone())
            .max_bundle_size(NonZeroU64::new(256).unwrap())
            .build()
            .await
            .unwrap();
        bpa.start(false).await;
        let (cla, _forwarded_rx) = PipelineCla::new();
        bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
            .await
            .unwrap();
        let mut stream = SegmentReceiver::new(&inbound, 1000);
        assert_eq!(
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut stream)
                .await
                .unwrap(),
            Acceptance::Refused,
            "header-phase over-cap must be refused"
        );
        bpa.shutdown().await;
    }

    // The timeout only bounds a regression.
    {
        let bpa = Bpa::builder()
            .node_ids(node_ids.clone())
            .max_bundle_size(NonZeroU64::new(10_000).unwrap())
            .build()
            .await
            .unwrap();
        bpa.start(false).await;
        let (cla, _forwarded_rx) = PipelineCla::new();
        bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
            .await
            .unwrap();
        let mut stream = ParkedReceiver::new(&inbound, 1000, 3);
        // The timeout only bounds a regression.
        assert_eq!(
            timeout(
                Duration::from_secs(5),
                cla.sink.get().unwrap().dispatch(None, None, &mut stream)
            )
            .await
            .expect("Timeout: the declared over-cap refusal must not wait for the payload")
            .unwrap(),
            Acceptance::Refused,
            "declared over-cap must be refused pre-drain"
        );
        bpa.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_disposes_of_a_payload_declared_to_u64_max() {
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
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let good = build_bundle(&remote_source, &local_dest, b"x");
    let block_start = parse(good.clone())
        .expect("built bundle parses")
        .bundle
        .blocks
        .get(&1)
        .expect("payload block")
        .extent
        .start;
    // extent.end = block_start + header(14) + len + crc_trailer(5) = u64::MAX
    let len = u64::MAX - block_start - 19;
    let mut crafted = good[..usize::try_from(block_start).unwrap()].to_vec();
    crafted.extend_from_slice(&[0x86, 0x01, 0x01, 0x04, 0x02, 0x5b]);
    crafted.extend_from_slice(&len.to_be_bytes());

    // The timeout only bounds a regression.
    let mut stream = ParkedReceiver::new(&crafted, crafted.len(), 1);
    assert_eq!(
        timeout(
            Duration::from_secs(5),
            cla.sink.get().unwrap().dispatch(None, None, &mut stream)
        )
        .await
        .expect("Timeout: the rejection must not wait for the payload")
        .unwrap(),
        Acceptance::Accepted,
    );

    bpa.shutdown().await;
}

// PERF-01, REQ-13: forwarding throughput, reported rather than gated.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn throughput() {
    print_system_info();
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (cla, arrival_rx) = TimedCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let src: Eid = "ipn:0.3.1".parse().unwrap();
    let dst: Eid = "ipn:0.2.99".parse().unwrap();
    let count = 1000usize;

    let warmup_bundles: Vec<_> = (0..10)
        .map(|_| build_bundle(&src, &dst, b"warmup"))
        .collect();
    let test_bundles: Vec<_> = (0..count)
        .map(|_| build_bundle(&src, &dst, b"throughput"))
        .collect();

    for (i, mut bundle) in warmup_bundles.into_iter().enumerate() {
        assert_eq!(
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut bundle)
                .await
                .unwrap(),
            Acceptance::Accepted
        );
        // The timeout only bounds a regression.
        timeout(Duration::from_secs(5), arrival_rx.recv_async())
            .await
            .unwrap_or_else(|_| panic!("Timeout waiting for warmup bundle {i}"))
            .unwrap();
    }

    let start = Instant::now();
    let mut last_arrival = start;
    for (i, mut bundle) in test_bundles.into_iter().enumerate() {
        assert_eq!(
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut bundle)
                .await
                .unwrap(),
            Acceptance::Accepted
        );
        last_arrival =
            // The timeout only bounds a regression.
            timeout(Duration::from_secs(5), arrival_rx.recv_async())
                .await
                .unwrap_or_else(|_| {
                    panic!("Timeout waiting for throughput bundle {i} (of {count})")
                })
                .unwrap();
    }
    let elapsed = last_arrival - start;

    let bundles_per_sec = count as f64 / elapsed.as_secs_f64();
    eprintln!("Throughput: {count} bundles in {elapsed:.2?} = {bundles_per_sec:.0} bundles/sec",);

    // The BPA is leaked: 1000 ForwardPending bundles make the poller re-poll
    // indefinitely during shutdown.
}

// PERF-LAT-01: forwarding latency.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forwarding_latency() {
    print_system_info();
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (cla, arrival_rx) = TimedCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let src: Eid = "ipn:0.3.1".parse().unwrap();
    let dst: Eid = "ipn:0.2.99".parse().unwrap();
    let count = 100usize;

    let warmup_bundles: Vec<_> = (0..10)
        .map(|_| build_bundle(&src, &dst, b"warmup"))
        .collect();
    let test_bundles: Vec<_> = (0..count)
        .map(|_| build_bundle(&src, &dst, b"latency"))
        .collect();

    for (i, mut bundle) in warmup_bundles.into_iter().enumerate() {
        assert_eq!(
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut bundle)
                .await
                .unwrap(),
            Acceptance::Accepted
        );
        // The timeout only bounds a regression.
        timeout(Duration::from_secs(5), arrival_rx.recv_async())
            .await
            .unwrap_or_else(|_| panic!("Timeout waiting for warmup bundle {i}"))
            .unwrap();
    }

    let mut latencies = Vec::with_capacity(count);

    for (i, mut bundle) in test_bundles.into_iter().enumerate() {
        let dispatched = Instant::now();
        assert_eq!(
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut bundle)
                .await
                .unwrap(),
            Acceptance::Accepted
        );
        let arrived =
            // The timeout only bounds a regression.
            timeout(Duration::from_secs(5), arrival_rx.recv_async())
                .await
                .unwrap_or_else(|_| panic!("Timeout waiting for bundle {i} (of {count})"))
                .unwrap();
        latencies.push(arrived - dispatched);
    }

    latencies.sort();
    let p50 = latencies[latencies.len() / 2];
    let p95 = latencies[latencies.len() * 95 / 100];
    let p99 = latencies[latencies.len() * 99 / 100];

    eprintln!("Forwarding latency ({count} bundles): P50={p50:.2?} P95={p95:.2?} P99={p99:.2?}");

    // Dropping the receiver unblocks a poller parked on `send_async`.
    drop(arrival_rx);
    bpa.shutdown().await;
}

const INSERTED: Type = Type::Unrecognised(200);

struct ExtentCheckRewriter {
    mismatch: Arc<Mutex<Option<String>>>,
}

impl Rewriter for ExtentCheckRewriter {
    fn rewrite(&self, cx: &mut RewriteContext<'_>) {
        let reader = cx.reader();
        let mut mismatch = self.mismatch.lock().unwrap();

        match reader.block(1) {
            Some((_, Availability::Available(payload))) if payload.as_ref() == b"Hello remote" => {}
            Some((_, Availability::Available(payload))) => {
                *mismatch = Some(format!("payload extent skewed: {:?}", payload.as_ref()))
            }
            Some((_, unavailable)) => {
                *mismatch = Some(format!("payload unavailable: {unavailable:?}"))
            }
            None => *mismatch = Some("no payload block".to_string()),
        }

        if let Err(e) = cx.editor().insert(
            INSERTED,
            BlockFlags::default(),
            CrcType::None,
            emit(&42u64).0.into(),
        ) {
            *mismatch = Some(format!("the insert was refused: {e}"));
        }
    }
}

// INT-BPA-06: egress filter bundle/data consistency.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_filter_sees_consistent_extents() {
    let mismatch = Arc::new(Mutex::new(None));
    let mut pack = FilterPack::new("test");
    pack.egress_rewriter(
        "extent-check",
        ExtentCheckRewriter {
            mismatch: mismatch.clone(),
        },
    );
    let bpa = Bpa::builder().add_filters(pack).build().await.unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, &[remote_node])
        .await
        .unwrap();

    let (app, _app_rx) = CapturingApp::new();
    let source = bpa
        .register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    app.sink
        .get()
        .unwrap()
        .send(
            "ipn:0.2.99".parse().unwrap(),
            Bytes::from_static(b"Hello remote"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for forwarded bundle")
        .expect("Channel closed");

    assert_eq!(
        *mismatch.lock().unwrap(),
        None,
        "Egress filter saw an inconsistent (bundle, data) pair"
    );

    let out = parse(forwarded).expect("the transmitted bundle parses");
    let block = |block_type: Type| {
        out.bundle
            .blocks
            .values()
            .find(|b| b.block_type == block_type)
            .expect("the block is transmitted")
    };
    assert_eq!(
        block(INSERTED).payload(&out.data),
        Some(emit(&42u64).0.as_slice()),
        "the Rewriter's insert"
    );
    let Eid::Ipn { fqnn, .. } = source else {
        panic!("the node has an ipn identity");
    };
    assert_eq!(
        block(Type::PreviousNode)
            .extract::<Eid>(&out.data)
            .expect("the Previous Node decodes")
            .expect("the Previous Node is resident"),
        Eid::Ipn {
            fqnn,
            service_number: 0
        },
        "this node's admin endpoint"
    );
    assert_eq!(
        out.bundle.blocks[&1].payload(&out.data),
        Some(b"Hello remote".as_slice())
    );

    bpa.shutdown().await;
}

struct KeyingClassifier;

impl Classifier for KeyingClassifier {
    fn classify(&self, cx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let mut delta = MetadataDelta::default();
        if let Eid::Ipn { fqnn, .. } = &cx.bundle().primary.destination
            && fqnn.node_number == 3
        {
            delta.route_key = Some("ipn:0.2.1".parse().unwrap());
        }
        Verdict::Continue(delta)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn classifier_route_key_drives_the_lookup() {
    let mut pack = FilterPack::new("test");
    pack.originate_classifier("keyer", KeyingClassifier);
    let bpa = Bpa::builder().add_filters(pack).build().await.unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            ClaAddress::Private("peer".as_bytes().into()),
            &[remote_node],
        )
        .await
        .unwrap();

    let (app, _app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    app.sink
        .get()
        .unwrap()
        .send(
            "ipn:0.3.99".parse().unwrap(),
            Bytes::from_static(b"Keyed onward"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for the keyed bundle to forward")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert_eq!(
        parsed.bundle.primary.destination,
        "ipn:0.3.99".parse::<Eid>().unwrap()
    );

    bpa.shutdown().await;
}

struct LocalKeyingClassifier;

impl Classifier for LocalKeyingClassifier {
    fn classify(&self, cx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let mut delta = MetadataDelta::default();
        if cx.bundle().primary.destination == "ipn:0.1.77".parse().unwrap() {
            delta.route_key = Some("ipn:0.2.1".parse().unwrap());
        }
        Verdict::Continue(delta)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keyed_local_destination_waits_for_its_key_route() {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier("keyer", LocalKeyingClassifier);
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .add_filters(pack)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    let (bundle, data) = Builder::new("ipn:0.3.1".parse().unwrap(), "ipn:0.1.77".parse().unwrap())
        .with_payload(Cow::Borrowed(b"Keyed away".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut Bytes::from(data))
            .await
            .unwrap(),
        Acceptance::Accepted
    );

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

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout: the keyed bundle must wait for its key's route")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id, bundle.primary.id);

    bpa.shutdown().await;
}

struct FailingApp {
    sink: Once<Box<dyn ApplicationSink>>,
    completed_tx: flume::Sender<()>,
}

impl FailingApp {
    fn new() -> (Arc<Self>, flume::Receiver<()>) {
        let (tx, rx) = flume::bounded(16);
        (
            Arc::new(Self {
                sink: Once::new(),
                completed_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl Application for FailingApp {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ApplicationSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        _total_len: u64,
        _stream: &mut dyn stream::Receiver<Segment>,
    ) -> services::Result<()> {
        let err = services::Error::Internal("test: simulated delivery failure".into());
        let _ = self.completed_tx.send(());
        Err(err)
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

// INT-BPA-05: the dispatcher tolerates `on_deliver` returning `Err`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatcher_handles_on_deliver_err() {
    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    let (sender, _sender_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(43), sender.clone())
        .await
        .unwrap();

    let (failing, completed_rx) = FailingApp::new();
    let receiver_eid = bpa
        .register_application(ServiceId::Ipn(42), failing.clone())
        .await
        .unwrap();

    sender
        .sink
        .get()
        .unwrap()
        .send(
            receiver_eid,
            Bytes::from_static(b"payload"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    // The timeout only bounds a regression.
    timeout(Duration::from_secs(5), completed_rx.recv_async())
        .await
        .expect("dispatcher must call on_deliver")
        .unwrap();

    failing.sink.get().unwrap().unregister().await;
    let (receiver, received_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), receiver.clone())
        .await
        .unwrap();

    // The timeout only bounds a regression.
    let (_source, payload) = timeout(Duration::from_secs(5), received_rx.recv_async())
        .await
        .expect("parked bundle must be re-delivered on re-registration")
        .unwrap();
    assert_eq!(payload, Bytes::from_static(b"payload"));

    bpa.shutdown().await;
}

struct DeferringCla {
    sink: Once<Box<dyn Sink>>,
    offers_tx: flume::Sender<Id>,
    remaining_accepts: AtomicUsize,
}

impl DeferringCla {
    fn new(accepts: usize) -> (Arc<Self>, flume::Receiver<Id>) {
        let (tx, rx) = flume::bounded(16);
        (
            Arc::new(Self {
                sink: Once::new(),
                offers_tx: tx,
                remaining_accepts: AtomicUsize::new(accepts),
            }),
            rx,
        )
    }

    fn sink(&self) -> &dyn Sink {
        self.sink.get().unwrap().as_ref()
    }
}

#[async_trait]
impl Cla for DeferringCla {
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
        let _ = self.offers_tx.send(bundle_id.clone());
        if self
            .remaining_accepts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Ok(ForwardBundleResult::Accepted)
        } else {
            Ok(ForwardBundleResult::Sent)
        }
    }
}

async fn deferring_setup(
    accepts: usize,
    peer_node_number: u32,
) -> (Bpa, Arc<DeferringCla>, flume::Receiver<Id>) {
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

    let (cla, offers_rx) = DeferringCla::new(accepts);
    bpa.register_cla(
        format!("deferring-{peer_node_number}"),
        cla.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .unwrap();
    cla.sink()
        .add_peer(
            ClaAddress::Private(format!("peer-{peer_node_number}").into_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: peer_node_number,
            })],
        )
        .await
        .unwrap();

    (bpa, cla, offers_rx)
}

async fn expect_offer(rx: &flume::Receiver<Id>) -> Id {
    // The timeout only bounds a regression.
    timeout(Duration::from_secs(5), rx.recv_async())
        .await
        .expect("Timeout waiting for CLA offer")
        .expect("Channel closed")
}

// INT-BPA-07: a `Failed` deferred outcome re-enters dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_outcome_failed_redispatches() {
    let (bpa, cla, offers_rx) = deferring_setup(1, 2).await;

    assert_eq!(
        cla.sink()
            .dispatch(
                None,
                None,
                &mut build_bundle(
                    &"ipn:0.3.1".parse().unwrap(),
                    &"ipn:0.2.99".parse().unwrap(),
                    b"deferred-fail",
                ),
            )
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    let id = expect_offer(&offers_rx).await;
    cla.sink()
        .transfer_outcome(&id, TransferOutcome::Failed)
        .await
        .unwrap();

    let id2 = expect_offer(&offers_rx).await;
    assert_eq!(id, id2, "Re-offer must be the same bundle");

    bpa.shutdown().await;
}

// INT-BPA-08: a `Completed` deferred outcome resolves the transfer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_outcome_completed_resolves() {
    let (bpa, cla, offers_rx) = deferring_setup(1, 2).await;

    let mut data = build_bundle(
        &"ipn:0.3.1".parse().unwrap(),
        &"ipn:0.2.99".parse().unwrap(),
        b"deferred-ok",
    );
    assert_eq!(
        cla.sink()
            .dispatch(None, None, &mut data.clone())
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    let id = expect_offer(&offers_rx).await;
    cla.sink()
        .transfer_outcome(&id, TransferOutcome::Completed)
        .await
        .unwrap();

    cla.sink()
        .transfer_outcome(&id, TransferOutcome::Failed)
        .await
        .unwrap();

    assert_eq!(
        cla.sink().dispatch(None, None, &mut data).await.unwrap(),
        Acceptance::Accepted
    );

    bpa.shutdown().await;
    assert!(
        offers_rx.is_empty(),
        "a resolved transfer is neither re-offered nor re-forwarded"
    );
}

// INT-BPA-09: peer removal resolves a deferred outcome as unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_outcome_peer_removal_resolves_unknown() {
    let (bpa, cla, offers_rx) = deferring_setup(1, 2).await;

    assert_eq!(
        cla.sink()
            .dispatch(
                None,
                None,
                &mut build_bundle(
                    &"ipn:0.3.1".parse().unwrap(),
                    &"ipn:0.2.99".parse().unwrap(),
                    b"outcome-unknown",
                ),
            )
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    let id = expect_offer(&offers_rx).await;

    let peer_addr = ClaAddress::Private("peer-2".as_bytes().into());
    let peer_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    assert!(cla.sink().remove_peer(&peer_addr).await.unwrap());
    assert!(
        cla.sink()
            .add_peer(peer_addr, from_ref(&peer_node))
            .await
            .unwrap()
    );

    let id2 = expect_offer(&offers_rx).await;
    assert_eq!(id, id2, "Re-offer must be the same bundle");

    bpa.shutdown().await;
}

// INT-BPA-10: only the owning CLA may resolve a transfer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_outcome_ignores_wrong_cla() {
    let (bpa, cla_a, offers_a) = deferring_setup(1, 2).await;

    let (cla_b, offers_b) = DeferringCla::new(0);
    bpa.register_cla(
        "deferring-b".to_string(),
        cla_b.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .unwrap();
    cla_b
        .sink()
        .add_peer(
            ClaAddress::Private("peer-b".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 4,
            })],
        )
        .await
        .unwrap();

    assert_eq!(
        cla_a
            .sink()
            .dispatch(
                None,
                None,
                &mut build_bundle(
                    &"ipn:0.3.1".parse().unwrap(),
                    &"ipn:0.2.99".parse().unwrap(),
                    b"wrong-cla",
                ),
            )
            .await
            .unwrap(),
        Acceptance::Accepted
    );

    let id = expect_offer(&offers_a).await;

    let unknown = Id {
        source: "ipn:0.9.9".parse().unwrap(),
        timestamp: CreationTimestamp::now(),
        fragment_info: None,
    };
    cla_b
        .sink()
        .transfer_outcome(&unknown, TransferOutcome::Completed)
        .await
        .unwrap();

    cla_b
        .sink()
        .transfer_outcome(&id, TransferOutcome::Completed)
        .await
        .unwrap();

    cla_a
        .sink()
        .transfer_outcome(&id, TransferOutcome::Failed)
        .await
        .unwrap();
    let id2 = expect_offer(&offers_a).await;
    assert_eq!(id, id2, "Re-offer must be the same bundle");

    bpa.shutdown().await;
    assert!(
        offers_a.is_empty(),
        "the wrong CLA's outcome must not re-offer the bundle"
    );
    assert!(offers_b.is_empty(), "CLA B is never offered the bundle");
}

// INT-BPA-11, expiry during a CLA-owned transfer, is covered by
// tests/forward_expiry.rs.

struct BlockingCla {
    sink: Once<Box<dyn Sink>>,
    offered_tx: flume::Sender<Id>,
    release_rx: flume::Receiver<()>,
    first: AtomicBool,
}

impl BlockingCla {
    fn new() -> (Arc<Self>, flume::Receiver<Id>, flume::Sender<()>) {
        let (offered_tx, offered_rx) = flume::bounded(16);
        let (release_tx, release_rx) = flume::bounded(1);
        (
            Arc::new(Self {
                sink: Once::new(),
                offered_tx,
                release_rx,
                first: AtomicBool::new(true),
            }),
            offered_rx,
            release_tx,
        )
    }
}

#[async_trait]
impl Cla for BlockingCla {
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
        let _ = self.offered_tx.send_async(bundle_id.clone()).await;
        if self.first.swap(false, Ordering::SeqCst) {
            let _ = self.release_rx.recv_async().await;
            return Err(cla::Error::StreamCancelled);
        }
        Ok(ForwardBundleResult::Sent)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forward_failure_park_recheck_redispatches() {
    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    let (cla, offered_rx, release_tx) = BlockingCla::new();
    bpa.register_cla(
        "blocking".to_string(),
        cla.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .unwrap();
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            ClaAddress::Private("peer-a".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    let (app, _app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(90), app.clone())
        .await
        .unwrap();
    let id = app
        .sink
        .get()
        .unwrap()
        .send(
            "ipn:0.2.7".parse().unwrap(),
            Bytes::from_static(b"recheck"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    // The timeout only bounds a regression.
    let offered = timeout(Duration::from_secs(5), offered_rx.recv_async())
        .await
        .expect("Timeout waiting for the first offer")
        .unwrap();
    assert_eq!(offered, id);

    cla.sink
        .get()
        .unwrap()
        .add_peer(
            ClaAddress::Private("peer-b".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    release_tx.send(()).expect("CLA gone");
    // The timeout only bounds a regression.
    let offered = timeout(Duration::from_secs(5), offered_rx.recv_async())
        .await
        .expect("The park's recheck must re-dispatch the bundle")
        .unwrap();
    assert_eq!(offered, id);

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forward_failure_never_resurrects_resolved_bundle() {
    let metadata_store = Arc::new(MetadataMemStorage::new(None));
    let bpa = Bpa::builder()
        .metadata_storage(metadata_store.clone())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, offered_rx, release_tx) = BlockingCla::new();
    bpa.register_cla(
        "blocking".to_string(),
        cla.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .unwrap();
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            ClaAddress::Private("peer-a".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    let (app, _app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(91), app.clone())
        .await
        .unwrap();
    let id = app
        .sink
        .get()
        .unwrap()
        .send(
            "ipn:0.2.7".parse().unwrap(),
            Bytes::from_static(b"resolve me"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    // The timeout only bounds a regression.
    let offered = timeout(Duration::from_secs(5), offered_rx.recv_async())
        .await
        .expect("Timeout waiting for the offer")
        .unwrap();
    assert_eq!(offered, id);

    metadata_store.tombstone(&id).await.unwrap();

    release_tx.send(()).expect("CLA gone");
    bpa.shutdown().await;

    assert!(
        metadata_store.get(&id).await.unwrap().is_none(),
        "a resolved bundle was resurrected by a failed transfer's park"
    );
    let (live_tx, live_rx) = channel::bounded(4);
    metadata_store.poll_waiting(&live_tx).await.unwrap();
    drop(live_tx);
    assert!(
        live_rx.recv().await.is_err(),
        "a resolved bundle re-entered Waiting"
    );
}

async fn dispatch_inbound(cla: &PipelineCla, data: Bytes) {
    let (tx, mut rx) = channel::bounded(1);
    let producer = spawn(async move {
        tx.send(Segment::Final(data)).await.unwrap();
    });
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut rx)
            .await
            .unwrap(),
        Acceptance::Accepted
    );
    producer.await.unwrap();
}

async fn gate_fixture(
    configure: impl FnOnce(BpaBuilder) -> BpaBuilder,
) -> (Bpa, Arc<PipelineCla>, flume::Receiver<(Eid, Bytes)>) {
    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let bpa = configure(Bpa::builder().node_ids(node_ids))
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (app, app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

    (bpa, cla, app_rx)
}

fn unprotected_primary_bundle() -> Bytes {
    let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.1.42".parse().unwrap())
        .with_crc_type(CrcType::None)
        .with_payload(Cow::Borrowed(b"no integrity".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    Bytes::from(data)
}

fn clockless_ageless_bundle() -> Bytes {
    let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.1.42".parse().unwrap())
        .with_payload(Cow::Borrowed(b"no clock".as_slice()))
        .build(CreationTimestamp::default())
        .expect("Failed to build bundle");
    Bytes::from(data)
}

// RFC 9171 Section 4.3.1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_rejects_unprotected_primary_block() {
    let (bpa, cla, app_rx) = gate_fixture(|b| b).await;

    dispatch_inbound(&cla, unprotected_primary_bundle()).await;

    bpa.shutdown().await;
    assert!(
        app_rx.is_empty(),
        "an unprotected primary block must be rejected at the gate"
    );
}

// RFC 9171 Section 4.3.1, relaxed by `primary_block_integrity(false)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relaxed_gate_admits_unprotected_primary_block() {
    let (bpa, cla, app_rx) = gate_fixture(|b| b.primary_block_integrity(false)).await;

    dispatch_inbound(&cla, unprotected_primary_bundle()).await;

    // The timeout only bounds a regression.
    let (_, payload) = timeout(Duration::from_secs(5), app_rx.recv_async())
        .await
        .expect("Timeout waiting for delivery")
        .expect("Channel closed");
    assert_eq!(payload.as_ref(), b"no integrity");

    bpa.shutdown().await;
}

// RFC 9171 Section 4.4.2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_rejects_clockless_bundle_without_age() {
    let (bpa, cla, app_rx) = gate_fixture(|b| b).await;

    dispatch_inbound(&cla, clockless_ageless_bundle()).await;

    bpa.shutdown().await;
    assert!(
        app_rx.is_empty(),
        "a clockless bundle without a Bundle Age block must be rejected at the gate"
    );
}

// RFC 9171 Section 4.4.2, relaxed by `bundle_age_required(false)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relaxed_gate_admits_clockless_bundle_without_age() {
    let (bpa, cla, app_rx) = gate_fixture(|b| b.bundle_age_required(false)).await;

    dispatch_inbound(&cla, clockless_ageless_bundle()).await;

    // The timeout only bounds a regression.
    let (_, payload) = timeout(Duration::from_secs(5), app_rx.recv_async())
        .await
        .expect("Timeout waiting for delivery")
        .expect("Channel closed");
    assert_eq!(payload.as_ref(), b"no clock");

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_removed_mid_construction_is_withdrawn() {
    struct ParkedPolicy {
        entered_tx: flume::Sender<()>,
        release_rx: flume::Receiver<()>,
    }

    struct DefaultController {
        queue: Arc<dyn EgressQueue>,
    }

    #[async_trait]
    impl FlowController for DefaultController {
        fn queue_for(&self) -> u32 {
            0
        }

        async fn forward(&self, _queue: u32, bundle: Bundle) {
            self.queue.forward(bundle).await
        }
    }

    #[async_trait]
    impl FlowControllerFactory for ParkedPolicy {
        fn queue_count(&self) -> NonZeroU32 {
            NonZeroU32::MIN
        }

        async fn new_controller(&self, queues: EgressQueueSet) -> Arc<dyn FlowController> {
            let _ = self.entered_tx.send(());
            let _ = self.release_rx.recv_async().await;
            Arc::new(DefaultController {
                queue: queues.next_free,
            })
        }
    }

    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (entered_tx, entered_rx) = flume::unbounded();
    let (release_tx, release_rx) = flume::bounded::<()>(1);
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        Some(Arc::new(ParkedPolicy {
            entered_tx,
            release_rx,
        })),
        ClaInit::default(),
    )
    .await
    .unwrap();

    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });

    let add = {
        let cla = cla.clone();
        let peer_addr = peer_addr.clone();
        let remote_node = remote_node.clone();
        spawn(async move {
            cla.sink
                .get()
                .unwrap()
                .add_peer(peer_addr, from_ref(&remote_node))
                .await
        })
    };
    // The timeout only bounds a regression.
    timeout(Duration::from_secs(5), entered_rx.recv_async())
        .await
        .expect("Timeout waiting for controller construction to start")
        .expect("Policy gone");

    assert!(
        cla.sink
            .get()
            .unwrap()
            .remove_peer(&peer_addr)
            .await
            .expect("remove_peer failed"),
        "the claimed address is removable mid-construction"
    );

    drop(release_tx);
    let added = add
        .await
        .expect("add task panicked")
        .expect("add_peer failed");
    assert!(!added, "a removed claim must not complete as an added peer");

    assert!(
        cla.sink
            .get()
            .unwrap()
            .add_peer(peer_addr, from_ref(&remote_node))
            .await
            .expect("add_peer failed"),
        "a fresh add on the freed address succeeds"
    );

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_route_drop_never_awaits_the_payload() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();
    bpa.register_routing_agent(
        "drop-routes".to_string(),
        Arc::new(StaticRoutingAgent::new(&[
            (
                "ipn:0.9.99".parse().unwrap(),
                RouteAction::Drop(Some(ReasonCode::NoKnownRouteToDestinationFromHere)),
                1,
            ),
            ("ipn:0.9.98".parse().unwrap(), RouteAction::Drop(None), 1),
        ])),
    )
    .await
    .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let oversized = |destination: &str| {
        let (_, data) = Builder::new(remote_source.clone(), destination.parse().unwrap())
            .with_flags(Flags {
                receipt_report_requested: true,
                delete_report_requested: true,
                ..Default::default()
            })
            .with_payload(Cow::Owned(vec![0x5A_u8; 50_000]))
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");
        data
    };

    // The timeout only bounds a regression.
    let data = oversized("ipn:0.9.99");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    assert_eq!(
        timeout(
            Duration::from_secs(5),
            cla.sink
                .get()
                .unwrap()
                .dispatch(Some(&remote_node), None, &mut stream)
        )
        .await
        .expect("Timeout: the route drop must not wait for the payload")
        .unwrap(),
        Acceptance::Accepted,
        "a route-dropped bundle is accepted and terminated, never refused"
    );
    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for the status report")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(parsed.bundle.primary.flags.is_admin_record);
    assert_eq!(parsed.bundle.primary.destination, remote_source);
    let body = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&parsed.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        cbor_parse(body).expect("report payload is an admin record");
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::NoKnownRouteToDestinationFromHere);

    // The timeout only bounds a regression.
    let data = oversized("ipn:0.9.98");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    assert_eq!(
        timeout(
            Duration::from_secs(5),
            cla.sink
                .get()
                .unwrap()
                .dispatch(Some(&remote_node), None, &mut stream)
        )
        .await
        .expect("Timeout: the silent route drop must not wait for the payload")
        .unwrap(),
        Acceptance::Accepted
    );

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "a reasonless Drop route emits nothing"
    );
}

struct SinkAgent {
    sink: Once<Box<dyn RoutingSink>>,
}

#[async_trait]
impl RoutingAgent for SinkAgent {
    async fn on_register(&self, sink: Box<dyn RoutingSink>, _node_ids: &[NodeId]) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_route_changed_during_the_drain_is_decided_again() {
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

    let (old_cla, old_rx) = PipelineCla::new();
    bpa.register_cla("old".to_string(), old_cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    old_cla
        .sink
        .get()
        .unwrap()
        .add_peer(
            ClaAddress::Private("old".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            })],
        )
        .await
        .unwrap();
    let (new_cla, new_rx) = PipelineCla::new();
    bpa.register_cla("new".to_string(), new_cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    new_cla
        .sink
        .get()
        .unwrap()
        .add_peer(
            ClaAddress::Private("new".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 4,
            })],
        )
        .await
        .unwrap();

    let agent = Arc::new(SinkAgent { sink: Once::new() });
    bpa.register_routing_agent("swap".to_string(), agent.clone())
        .await
        .unwrap();
    let routes = agent.sink.get().unwrap();
    let old_via = RouteAction::Via("ipn:0.2.0".parse().unwrap());
    let new_via = RouteAction::Via("ipn:0.4.0".parse().unwrap());
    assert!(
        routes
            .add_route("ipn:0.3.*".parse().unwrap(), old_via.clone(), 1)
            .await
            .unwrap()
    );

    let (bundle, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.3.1".parse().unwrap())
        .with_payload(Cow::Owned(vec![0x5A_u8; 50_000]))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let data = Bytes::from(data);
    let start = usize::try_from(bundle.blocks[&1].payload_range().start).unwrap();

    // Each send completes only once the previous segment has been pulled, so
    // the gate's lookup is done before the route moves.
    let (tx, mut rx) = channel::bounded(1);
    let arrival = old_cla.clone();
    let dispatch = spawn(async move {
        arrival
            .sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut rx)
            .await
    });
    tx.send(Segment::Next(data.slice(..start))).await.unwrap();
    tx.send(Segment::Next(data.slice(start..start + 1000)))
        .await
        .unwrap();
    tx.send(Segment::Next(data.slice(start + 1000..start + 2000)))
        .await
        .unwrap();

    assert!(
        routes
            .add_route("ipn:0.3.*".parse().unwrap(), new_via, 1)
            .await
            .unwrap()
    );
    assert!(
        routes
            .remove_route(&"ipn:0.3.*".parse().unwrap(), &old_via, 1)
            .await
            .unwrap()
    );
    tx.send(Segment::Final(data.slice(start + 2000..)))
        .await
        .unwrap();
    drop(tx);

    // The timeout only bounds a regression.
    assert_eq!(
        timeout(Duration::from_secs(5), dispatch)
            .await
            .expect("Timeout waiting for the arrival to settle")
            .unwrap()
            .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), new_rx.recv_async())
        .await
        .expect("Timeout: the bundle must leave by the route in force at the commit")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id, bundle.primary.id);

    bpa.shutdown().await;
    assert!(old_rx.is_empty(), "the withdrawn route carries nothing");
}

struct BlockingNotifyApp {
    sink: Once<Box<dyn ApplicationSink>>,
    entered_tx: flume::Sender<()>,
    release_rx: flume::Receiver<()>,
}

#[async_trait]
impl Application for BlockingNotifyApp {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ApplicationSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        _total_len: u64,
        _stream: &mut dyn stream::Receiver<Segment>,
    ) -> services::Result<()> {
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
        let _ = self.entered_tx.send(());
        let _ = self.release_rx.recv_async().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_record_does_not_hold_the_arriving_cla() {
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

    let (entered_tx, entered_rx) = flume::bounded(1);
    let (release_tx, release_rx) = flume::bounded(1);
    bpa.register_application(
        ServiceId::Ipn(42),
        Arc::new(BlockingNotifyApp {
            sink: Once::new(),
            entered_tx,
            release_rx,
        }),
    )
    .await
    .unwrap();
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();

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
    let (_, data) = Builder::new("ipn:0.2.0".parse().unwrap(), "ipn:0.1.0".parse().unwrap())
        .with_flags(Flags {
            is_admin_record: true,
            ..Default::default()
        })
        .with_payload(Cow::Owned(record))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");

    // The timeout only bounds a regression.
    assert_eq!(
        timeout(
            Duration::from_secs(5),
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut Bytes::from(data))
        )
        .await
        .expect("Timeout: the admin record must not hold the arriving CLA")
        .unwrap(),
        Acceptance::Accepted
    );

    // The timeout only bounds a regression.
    timeout(Duration::from_secs(5), entered_rx.recv_async())
        .await
        .expect("Timeout waiting for the status notification")
        .expect("Channel closed");
    release_tx.send(()).unwrap();

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originate_route_drop_never_awaits_the_payload() {
    let (bpa, service, forwarded_rx, source_eid) = streamed_originate_setup().await;
    bpa.register_routing_agent(
        "drop-routes".to_string(),
        Arc::new(StaticRoutingAgent::new(&[
            (
                "ipn:0.9.99".parse().unwrap(),
                RouteAction::Drop(Some(ReasonCode::NoKnownRouteToDestinationFromHere)),
                1,
            ),
            ("ipn:0.9.98".parse().unwrap(), RouteAction::Drop(None), 1),
        ])),
    )
    .await
    .unwrap();

    let oversized = |destination: &str| {
        let (_, data) = Builder::new(source_eid.clone(), destination.parse().unwrap())
            .with_flags(Flags {
                receipt_report_requested: true,
                delete_report_requested: true,
                ..Default::default()
            })
            .with_payload(Cow::Owned(vec![0x5A_u8; 50_000]))
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");
        data
    };

    // The timeout only bounds a regression.
    let data = oversized("ipn:0.9.99");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    let result = timeout(
        Duration::from_secs(5),
        service.sink.get().unwrap().send(&mut stream),
    )
    .await
    .expect("Timeout: the route drop must not wait for the payload");
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(
            ReasonCode::NoKnownRouteToDestinationFromHere
        )))
    ));

    // The timeout only bounds a regression.
    let data = oversized("ipn:0.9.98");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    let result = timeout(
        Duration::from_secs(5),
        service.sink.get().unwrap().send(&mut stream),
    )
    .await
    .expect("Timeout: the silent route drop must not wait for the payload");
    assert!(matches!(result, Err(services::Error::Dropped(None))));

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "an originate rejection must not emit status reports"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adu_originate_refuses_a_zero_lifetime() {
    let (bpa, _service, forwarded_rx, _) = streamed_originate_setup().await;
    let (app, _app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let result = app
        .sink
        .get()
        .unwrap()
        .send(
            "ipn:0.2.1".parse().unwrap(),
            Bytes::from_static(b"expired"),
            Duration::ZERO,
            None,
        )
        .await;
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(ReasonCode::LifetimeExpired)))
    ));

    // The timeout only bounds a regression.
    let mut stream = ParkedReceiver::new(b"expired", 7, 0);
    let result = timeout(
        Duration::from_secs(5),
        app.sink.get().unwrap().send_streamed(
            "ipn:0.2.1".parse().unwrap(),
            7,
            &mut stream,
            Duration::ZERO,
            None,
        ),
    )
    .await
    .expect("Timeout: the expired send must not pull the payload");
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(ReasonCode::LifetimeExpired)))
    ));

    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "nothing was admitted");
}

// RFC 9171 Sections 4.3.1 and 4.4.2 at the raw originate door.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_originate_applies_the_admission_gates() {
    let (bpa, service, forwarded_rx, source_eid) = streamed_originate_setup().await;
    let destination: Eid = "ipn:0.2.1".parse().unwrap();

    let (_, data) = Builder::new(source_eid.clone(), destination.clone())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(1).unwrap(),
            count: 2,
        })
        .with_payload(Cow::Borrowed(b"exhausted".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let result = service
        .sink
        .get()
        .unwrap()
        .send(&mut Bytes::from(data))
        .await;
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(ReasonCode::HopLimitExceeded)))
    ));

    let (_, data) = Builder::new(source_eid.clone(), destination.clone())
        .with_crc_type(CrcType::None)
        .with_payload(Cow::Borrowed(b"no integrity".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let result = service
        .sink
        .get()
        .unwrap()
        .send(&mut Bytes::from(data))
        .await;
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(
            ReasonCode::BlockUnintelligible
        )))
    ));

    let (_, data) = Builder::new(source_eid.clone(), destination)
        .with_payload(Cow::Borrowed(b"no clock".as_slice()))
        .build(CreationTimestamp::default())
        .expect("Failed to build bundle");
    let result = service
        .sink
        .get()
        .unwrap()
        .send(&mut Bytes::from(data))
        .await;
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(ReasonCode::LifetimeExpired)))
    ));

    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "nothing was admitted");
}

// RFC 9171 Section 5.8: fragmentation is a forwarding-time action.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_originate_rejects_a_fragment() {
    let (bpa, service, forwarded_rx, source_eid) = streamed_originate_setup().await;
    let destination: Eid = "ipn:0.2.1".parse().unwrap();

    let (_, data) = Builder::new(source_eid, destination)
        .with_payload(Cow::Borrowed(b"a piece of an adu".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let Parsed {
        bundle: raw, data, ..
    } = parse(Bytes::from(data)).expect("parse the built bundle");
    let editor = Editor::new(&raw, &data)
        .with_fragment_info(Some(FragmentInfo {
            offset: 0,
            total_adu_length: 1024,
        }))
        .map_err(|(_, e)| e)
        .expect("set fragment info");
    let chunks = editor.rebuild().expect("rebuild the fragment");
    let mut fragment = Chunk::flatten_bytes(chunks, data);

    let result = service.sink.get().unwrap().send(&mut fragment).await;
    assert!(matches!(result, Err(services::Error::FragmentedBundle)));

    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "the fragment must not be admitted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_originate_duplicate_surfaces_to_the_caller() {
    let (bpa, service, forwarded_rx, source_eid) = streamed_originate_setup().await;

    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&source_eid, &destination, b"send once");

    let mut first = data.clone();
    let id = service
        .sink
        .get()
        .unwrap()
        .send(&mut first)
        .await
        .expect("first send admits");

    // The timeout only bounds a regression.
    let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for forwarded bundle")
        .expect("Channel closed");
    assert_eq!(
        parse(forwarded).expect("parse forwarded").bundle.primary.id,
        id
    );

    let mut second = data;
    let result = service.sink.get().unwrap().send(&mut second).await;
    assert!(matches!(result, Err(services::Error::DuplicateBundle)));

    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "the duplicate must not forward");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_originate_duplicate_never_awaits_the_payload() {
    let (bpa, service, forwarded_rx, source_eid) = streamed_originate_setup().await;

    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    // 20 KB, so the replay streams past its headers.
    let payload = vec![0x5A_u8; 20_000];
    let data = build_bundle(&source_eid, &destination, &payload);

    let mut first = data.clone();
    service
        .sink
        .get()
        .unwrap()
        .send(&mut first)
        .await
        .expect("first send admits");
    // The timeout only bounds a regression.
    timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for forwarded bundle")
        .expect("Channel closed");

    // The timeout only bounds a regression.
    let mut replay = ParkedReceiver::new(&data, 1000, 3);
    let result = timeout(
        Duration::from_secs(5),
        service.sink.get().unwrap().send(&mut replay),
    )
    .await
    .expect("Timeout: the duplicate origination awaited its parked payload");
    assert!(
        matches!(result, Err(services::Error::DuplicateBundle)),
        "the parked replay must surface DuplicateBundle without the payload"
    );

    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "the duplicate must not forward");
}

async fn restart_setup(
    metadata: Arc<MetadataMemStorage>,
    bundles: Arc<BundleMemStorage>,
) -> (
    Bpa,
    Arc<EchoService>,
    Arc<PipelineCla>,
    flume::Receiver<Bytes>,
) {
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
        .metadata_storage(metadata)
        .bundle_storage(bundles)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;
    let service = EchoService::new();
    bpa.register_service(ServiceId::Ipn(7), service.clone())
        .await
        .unwrap();
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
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
    (bpa, service, cla, forwarded_rx)
}

async fn stored_bundles(bundles: &BundleMemStorage) -> usize {
    let (tx, rx) = channel::unbounded();
    bundles.recover(&tx).await.unwrap();
    drop(tx);
    let mut count = 0;
    while rx.recv().await.is_ok() {
        count += 1;
    }
    count
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_duplicate_after_a_restart_is_refused_at_the_insert() {
    let metadata = Arc::new(MetadataMemStorage::new(None));
    let bundles = Arc::new(BundleMemStorage::new(None, None));
    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    let arrival = build_bundle(&"ipn:0.3.1".parse().unwrap(), &destination, b"arrives once");
    let raw = build_bundle(&"ipn:0.1.7".parse().unwrap(), &destination, b"sent once");

    // The timeouts only bound a regression.
    let (bpa, service, cla, forwarded_rx) = restart_setup(metadata.clone(), bundles.clone()).await;
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut arrival.clone())
            .await
            .unwrap(),
        Acceptance::Accepted
    );
    service
        .sink
        .get()
        .unwrap()
        .send(&mut raw.clone())
        .await
        .expect("the first raw send admits");
    for _ in 0..2 {
        // The timeout only bounds a regression.
        timeout(Duration::from_secs(5), forwarded_rx.recv_async())
            .await
            .expect("Timeout waiting for a first-life forward")
            .expect("Channel closed");
    }
    bpa.shutdown().await;

    let held = stored_bundles(&bundles).await;
    let (bpa, service, cla, forwarded_rx) = restart_setup(metadata, bundles.clone()).await;
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut arrival.clone())
            .await
            .unwrap(),
        Acceptance::Accepted
    );
    let result = service.sink.get().unwrap().send(&mut raw.clone()).await;
    assert!(matches!(result, Err(services::Error::DuplicateBundle)));

    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "neither duplicate forwards");
    assert_eq!(
        stored_bundles(&bundles).await,
        held,
        "neither duplicate's spooled data is kept"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_originate_refuses_before_the_payload() {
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
        .max_bundle_size(NonZeroU64::new(2048).unwrap())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let service = EchoService::new();
    bpa.register_service(ServiceId::Ipn(7), service.clone())
        .await
        .unwrap();
    let (app, _app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    // The timeout only bounds a regression.
    let (_, data) = Builder::new("ipn:0.1.7".parse().unwrap(), "ipn:0.2.1".parse().unwrap())
        .with_payload(Cow::Owned(vec![0x5A_u8; 50_000]))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    let result = timeout(
        Duration::from_secs(5),
        service.sink.get().unwrap().send(&mut stream),
    )
    .await
    .expect("Timeout: the raw size refusal must not wait for the payload");
    match result {
        Err(services::Error::PayloadTooLarge { size, max }) => {
            assert_eq!(size, data.len() as u64, "the declared wire size");
            assert_eq!(max, 2048);
        }
        other => panic!("expected PayloadTooLarge, got {other:?}"),
    }

    let payload = vec![0u8; 50_000];
    let mut stream = ParkedReceiver::new(&payload, 1000, 3);
    let result = timeout(
        Duration::from_secs(5),
        app.sink.get().unwrap().send_streamed(
            "ipn:0.2.1".parse().unwrap(),
            50_000,
            &mut stream,
            Duration::from_secs(60),
            None,
        ),
    )
    .await
    .expect("Timeout: the ADU size refusal must not wait for the payload");
    match result {
        Err(services::Error::PayloadTooLarge { size, max }) => {
            assert!(size >= 50_000, "a declared size, got {size}");
            assert_eq!(max, 2048);
        }
        other => panic!("expected PayloadTooLarge, got {other:?}"),
    }

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adu_originate_refuses_headers_over_the_cap() {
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
        .max_bundle_size(NonZeroU64::new(2048).unwrap())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (app, _app_rx) = CapturingApp::new();
    let source = bpa
        .register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    let lifetime = Duration::from_secs(60);

    let payload = vec![0u8; 2040];
    let creation_time = DtnTime::now();
    let twins: Vec<u64> = [0, 24, 256, 65_536]
        .into_iter()
        .map(|sequence_number| {
            let (_, data) = Builder::new(source.clone(), destination.clone())
                .with_lifetime(lifetime)
                .with_payload(Cow::Borrowed(&payload))
                .build(CreationTimestamp::from_parts(
                    Some(creation_time),
                    sequence_number,
                ))
                .expect("Failed to build bundle");
            data.len() as u64
        })
        .collect();
    assert!(
        twins.iter().all(|&size| size > 2048),
        "the headers carry every twin over the cap: {twins:?}"
    );

    // The timeout only bounds a regression.
    let mut stream = ParkedReceiver::new(&payload, 1000, 0);
    let result = timeout(
        Duration::from_secs(5),
        app.sink
            .get()
            .unwrap()
            .send_streamed(destination, 2040, &mut stream, lifetime, None),
    )
    .await
    .expect("Timeout: the size refusal must not wait for the payload");
    match result {
        Err(services::Error::PayloadTooLarge { size, max }) => {
            assert!(
                twins.contains(&size),
                "expected one of {twins:?}, got {size}"
            );
            assert_eq!(max, 2048);
        }
        other => panic!("expected PayloadTooLarge, got {other:?}"),
    }

    bpa.shutdown().await;
}

#[tokio::test]
async fn configured_endpoints_activate_at_start() {
    struct ProbeCla {
        registered: Once<()>,
    }

    #[async_trait]
    impl Cla for ProbeCla {
        async fn on_register(
            &self,
            _sink: Box<dyn Sink>,
            _node_ids: &[NodeId],
            _max_bundle_size: Option<NonZeroU64>,
        ) {
            self.registered.call_once(|| ());
        }

        async fn on_unregister(&self) {}

        async fn forward(
            &self,
            _lane: Option<u32>,
            _cla_addr: &ClaAddress,
            _bundle_id: &Id,
            _total_len: u64,
            _stream: &mut dyn stream::Receiver<Segment>,
        ) -> cla::Result<ForwardBundleResult> {
            Ok(ForwardBundleResult::Sent)
        }
    }

    let probe = Arc::new(ProbeCla {
        registered: Once::new(),
    });
    let bpa = Bpa::builder()
        .cla("probe", probe.clone(), None, ClaInit::default())
        .build()
        .await
        .unwrap();
    assert!(
        probe.registered.get().is_none(),
        "a configured CLA must not go live before start"
    );

    bpa.start(false).await;
    assert!(
        probe.registered.get().is_some(),
        "start activates the configured CLA"
    );

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_send_streamed_matches_whole_buffer_send() {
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

    let (app, _app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let destination: Eid = "ipn:0.2.1".parse().unwrap();
    let payload = vec![0xB7_u8; 9000];

    let (tx, mut rx) = channel::bounded(8);
    for chunk in payload.chunks(2000) {
        tx.send(Segment::Next(Bytes::copy_from_slice(chunk)))
            .await
            .unwrap();
    }
    tx.send(Segment::Final(Bytes::new())).await.unwrap();
    drop(tx);
    let streamed_id = app
        .sink
        .get()
        .unwrap()
        .send_streamed(
            destination.clone(),
            payload.len() as u64,
            &mut rx,
            Duration::from_secs(3600),
            None,
        )
        .await
        .expect("streamed send failed");

    let buffered_id = app
        .sink
        .get()
        .unwrap()
        .send(
            destination.clone(),
            Bytes::from(payload.clone()),
            Duration::from_secs(3600),
            None,
        )
        .await
        .expect("whole-buffer send failed");

    // The timeouts only bound a regression.
    let mut parsed = Vec::new();
    for _ in 0..2 {
        let forwarded = timeout(Duration::from_secs(5), forwarded_rx.recv_async())
            .await
            .expect("Timeout waiting for forwarded bundle")
            .expect("Channel closed");
        parsed.push(parse(forwarded).expect("forwarded bundle parses"));
    }
    parsed.sort_by_key(|p| p.bundle.primary.id != streamed_id);
    let (streamed, buffered) = (&parsed[0], &parsed[1]);

    assert_eq!(streamed.bundle.primary.id, streamed_id);
    assert_eq!(buffered.bundle.primary.id, buffered_id);
    assert_eq!(streamed.bundle.primary.destination, destination);
    assert_eq!(streamed.bundle.primary.flags, buffered.bundle.primary.flags);
    assert_eq!(
        streamed.bundle.blocks.len(),
        buffered.bundle.blocks.len(),
        "same block structure"
    );
    let after_primary = |p: &Parsed| {
        let end = usize::try_from(p.bundle.blocks[&0].extent.end).unwrap();
        p.data.slice(end..)
    };
    assert_eq!(after_primary(streamed), after_primary(buffered));
    assert_eq!(
        streamed.bundle.blocks[&1]
            .payload(&streamed.data)
            .expect("streamed payload resident"),
        payload.as_slice()
    );

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_send_streamed_producer_drop_cancels() {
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

    let (app, _app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();

    let (tx, mut rx) = channel::bounded(2);
    tx.send(Segment::Next(Bytes::from(vec![0u8; 1000])))
        .await
        .unwrap();
    drop(tx);

    let result = app
        .sink
        .get()
        .unwrap()
        .send_streamed(
            "ipn:0.2.1".parse().unwrap(),
            5000,
            &mut rx,
            Duration::from_secs(3600),
            None,
        )
        .await;
    assert!(matches!(result, Err(services::Error::StreamCancelled)));

    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "a cancelled streamed send must not originate a bundle"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_send_streamed_enforces_the_declared_length() {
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

    let (app, _app_rx) = CapturingApp::new();
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla("test".to_string(), cla.clone(), None, ClaInit::default())
        .await
        .unwrap();
    let peer_addr = ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    cla.sink
        .get()
        .unwrap()
        .add_peer(peer_addr, from_ref(&remote_node))
        .await
        .unwrap();
    let destination: Eid = "ipn:0.2.1".parse().unwrap();

    let (tx, mut rx) = channel::bounded(2);
    tx.send(Segment::Final(Bytes::from(vec![0u8; 2000])))
        .await
        .unwrap();
    drop(tx);
    let result = app
        .sink
        .get()
        .unwrap()
        .send_streamed(
            destination.clone(),
            1000,
            &mut rx,
            Duration::from_secs(3600),
            None,
        )
        .await;
    assert!(matches!(
        result,
        Err(services::Error::PayloadTooLarge { max: 1000, .. })
    ));

    let (tx, mut rx) = channel::bounded(2);
    tx.send(Segment::Final(Bytes::from(vec![0u8; 1000])))
        .await
        .unwrap();
    drop(tx);
    let result = app
        .sink
        .get()
        .unwrap()
        .send_streamed(
            destination.clone(),
            2000,
            &mut rx,
            Duration::from_secs(3600),
            None,
        )
        .await;
    assert!(matches!(
        result,
        Err(services::Error::PayloadUnderrun {
            size: 1000,
            expected: 2000
        })
    ));

    let mut stream = ParkedReceiver::new(&[], 1, 0);
    let result = timeout(
        Duration::from_secs(5),
        app.sink.get().unwrap().send_streamed(
            destination,
            u64::MAX,
            &mut stream,
            Duration::from_secs(3600),
            None,
        ),
    )
    .await
    .expect("Timeout: the size refusal must not wait for the payload");
    assert!(matches!(
        result,
        Err(services::Error::PayloadTooLarge { size: u64::MAX, .. })
    ));

    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "nothing was originated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_send_streamed_default_buffers_and_delegates() {
    struct RecordingSink(flume::Sender<Bytes>);

    #[async_trait]
    impl ApplicationSink for RecordingSink {
        async fn unregister(&self) {}

        async fn send(
            &self,
            _destination: Eid,
            data: Bytes,
            _lifetime: Duration,
            _options: Option<SendOptions>,
        ) -> services::Result<Id> {
            self.0.send(data).unwrap();
            Ok(Id::default())
        }
    }

    let (tx, sent_rx) = flume::bounded(1);
    let sink = RecordingSink(tx);

    let payload = vec![0x11_u8; 3000];
    let (seg_tx, mut rx) = channel::bounded(4);
    for chunk in payload.chunks(1024) {
        seg_tx
            .send(Segment::Next(Bytes::copy_from_slice(chunk)))
            .await
            .unwrap();
    }
    seg_tx.send(Segment::Final(Bytes::new())).await.unwrap();
    drop(seg_tx);
    ApplicationSink::send_streamed(
        &sink,
        "ipn:0.2.1".parse().unwrap(),
        payload.len() as u64,
        &mut rx,
        Duration::from_secs(60),
        None,
    )
    .await
    .expect("default send_streamed delegates");
    assert_eq!(sent_rx.recv().unwrap().as_ref(), payload.as_slice());

    let (seg_tx, mut rx) = channel::bounded(2);
    seg_tx
        .send(Segment::Final(Bytes::from(vec![0u8; 100])))
        .await
        .unwrap();
    drop(seg_tx);
    let result = ApplicationSink::send_streamed(
        &sink,
        "ipn:0.2.1".parse().unwrap(),
        500,
        &mut rx,
        Duration::from_secs(60),
        None,
    )
    .await;
    assert!(matches!(
        result,
        Err(services::Error::PayloadUnderrun {
            size: 100,
            expected: 500
        })
    ));
    assert!(sent_rx.is_empty(), "a violating stream never reaches send");
}
