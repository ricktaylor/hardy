use core::{
    num::{NonZeroU8, NonZeroU64},
    time::Duration,
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

// `Sender` and `Receiver` are the BPA stream traits below; flume's channel
// ends are aliased (C20).
use flume::{Receiver as FlumeReceiver, Sender as FlumeSender, bounded, unbounded};
use hardy_async::sync::spin::Once;
#[cfg(feature = "rfc9173")]
use hardy_bpa::keys::KeyProvider;
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    builder::BpaBuilder,
    bundle::{Bundle, BundleMetadata, BundleStatus},
    cla,
    filter::{
        Classifier, ClassifyContext, RewriteContext, Rewriter, Verdict, Verifier, VerifyContext,
        pack::FilterPack, slots::MetadataDelta,
    },
    node_ids::NodeIds,
    services,
    storage::{
        BundleMemStorage, BundleStorage, MetadataMemStorage, MetadataStorage, RecoveryResponse,
        Result as StorageResult,
    },
    stream::{Receiver, RecvError, Segment, Sender, buffer_stream},
};
// `Bundle` is the BPA record above; bpv7's is aliased (C20), as is the key
// `Type` beside the block `Type`.
#[cfg(feature = "rfc9173")]
use hardy_bpv7::{
    Bundle as Bpv7Bundle,
    bpsec::{
        encryptor::{self, Encryptor},
        key::{EncAlgorithm, Key, KeyAlgorithm, KeySet, KeySource, Operation, Type as KeyType},
        signer::{self, Signer},
    },
};
// The editor's error is aliased beside the bpv7 `Error` (C20), and the EID
// service number beside the `services` module.
use hardy_bpv7::{
    Error,
    block::{Flags as BlockFlags, Type},
    builder::Builder,
    bundle::{Flags as BundleFlags, FragmentInfo, Id},
    crc::CrcType,
    creation_timestamp::CreationTimestamp,
    editor::{Chunk, Editor},
    eid::{Eid, IpnNodeId, NodeId, Service as ServiceId},
    extension_editor::Error as EditorError,
    hop_info::HopInfo,
    parse::parse,
    reader::Availability,
    status_report::{AdministrativeRecord, BundleStatusReport, ReasonCode},
};
// `parse` is bpv7's bundle parser above; the CBOR one is written through
// its module (C52).
use hardy_cbor::{decode, encode::emit};
#[cfg(feature = "rfc9173")]
use rand::{TryRng, rngs::SysRng};
use time::OffsetDateTime;
use tokio::time::timeout;

const INSERTED: Type = Type::Unrecognised(200);

const SOURCE: &str = "ipn:0.3.1";
const REMOTE: &str = "ipn:0.2.99";
const LOCAL: &str = "ipn:0.1.42";

#[derive(Debug, PartialEq)]
enum InsertOutcome {
    Inserted,
    RefusedInvalidFlags,
    Other(String),
}

struct FlaggedInserter {
    flags: BlockFlags,
    outcomes: Arc<Mutex<Vec<InsertOutcome>>>,
}

fn report_on_failure() -> BlockFlags {
    BlockFlags {
        report_on_failure: true,
        ..Default::default()
    }
}

impl Rewriter for FlaggedInserter {
    fn rewrite(&self, ctx: &mut RewriteContext<'_>) {
        let outcome = match ctx.editor().insert(
            INSERTED,
            self.flags.clone(),
            CrcType::None,
            b"inserted".as_slice().into(),
        ) {
            Ok(_) => InsertOutcome::Inserted,
            Err(EditorError::Invalid(Error::InvalidFlags)) => InsertOutcome::RefusedInvalidFlags,
            Err(e) => InsertOutcome::Other(e.to_string()),
        };
        self.outcomes.lock().unwrap().push(outcome);
    }
}

struct DestinationDropper {
    destination: Eid,
    reason: Option<ReasonCode>,
    dropped_tx: FlumeSender<()>,
}

impl Verifier for DestinationDropper {
    fn verify(&self, ctx: &VerifyContext<'_>) -> Verdict {
        if ctx.bundle().primary.destination != self.destination {
            return Verdict::Continue(());
        }
        let _ = self.dropped_tx.send(());
        Verdict::Drop(self.reason)
    }
}

struct ObservedStorage {
    inner: BundleMemStorage,
    saves: AtomicUsize,
}

impl ObservedStorage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: BundleMemStorage::new(None, None),
            saves: AtomicUsize::new(0),
        })
    }

    fn saves(&self) -> usize {
        self.saves.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BundleStorage for ObservedStorage {
    async fn recover(&self, stream: &dyn Sender<RecoveryResponse>) -> StorageResult<()> {
        self.inner.recover(stream).await
    }

    async fn load(&self, storage_name: &str) -> StorageResult<Option<Bytes>> {
        self.inner.load(storage_name).await
    }

    async fn save(&self, data: Bytes) -> StorageResult<Arc<str>> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        self.inner.save(data).await
    }

    async fn delete(&self, storage_name: &str) -> StorageResult<()> {
        self.inner.delete(storage_name).await
    }
}

struct ObservedMetadata {
    inner: MetadataMemStorage,
    parked_tx: FlumeSender<BundleStatus>,
}

#[async_trait]
impl MetadataStorage for ObservedMetadata {
    async fn get(&self, bundle_id: &Id) -> StorageResult<Option<Bundle>> {
        self.inner.get(bundle_id).await
    }

    async fn insert(&self, bundle: &Bundle) -> StorageResult<bool> {
        self.inner.insert(bundle).await
    }

    async fn swap_status(
        &self,
        bundle_id: &Id,
        expected: &BundleStatus,
        status: &BundleStatus,
    ) -> StorageResult<bool> {
        let swapped = self.inner.swap_status(bundle_id, expected, status).await?;
        if swapped
            && matches!(
                status,
                BundleStatus::Waiting | BundleStatus::WaitingForService { .. }
            )
        {
            let _ = self.parked_tx.send(status.clone());
        }
        Ok(swapped)
    }

    async fn tombstone_if(&self, bundle_id: &Id, expected: &BundleStatus) -> StorageResult<bool> {
        self.inner.tombstone_if(bundle_id, expected).await
    }

    async fn tombstone(&self, bundle_id: &Id) -> StorageResult<()> {
        self.inner.tombstone(bundle_id).await
    }

    async fn start_recovery(&self) -> StorageResult<()> {
        self.inner.start_recovery().await
    }

    async fn confirm_exists(
        &self,
        bundle_id: &Id,
    ) -> StorageResult<Option<(BundleMetadata, BundleStatus)>> {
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

hardy_bpa::slot!(static MARK: u32);

struct SlotWriter(u32);

impl Classifier for SlotWriter {
    fn classify(&self, _ctx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let mut delta = MetadataDelta::default();
        delta.set(&MARK, &self.0);
        Verdict::Continue(delta)
    }
}

struct SlotReader {
    seen_tx: FlumeSender<Option<u32>>,
}

impl Rewriter for SlotReader {
    fn rewrite(&self, ctx: &mut RewriteContext<'_>) {
        let _ = self.seen_tx.send(ctx.metadata().slot(&MARK));
    }
}

struct SendingApp {
    // Dropping the sink unregisters the application.
    sink: Once<Box<dyn services::ApplicationSink>>,
}

#[async_trait]
impl services::Application for SendingApp {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn services::ApplicationSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        buffer_stream(stream, total_len).await?;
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

struct CapturingCla {
    sink: Once<Box<dyn cla::Sink>>,
    forwarded_tx: FlumeSender<Bytes>,
}

#[async_trait]
impl cla::Cla for CapturingCla {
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
        stream: &mut dyn Receiver<cla::Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        let bundle = buffer_stream(stream, total_len).await?;
        let _ = self.forwarded_tx.send(bundle);
        Ok(cla::ForwardBundleResult::Sent)
    }
}

struct CapturingService {
    // Dropping the sink unregisters the service.
    sink: Once<Box<dyn services::ServiceSink>>,
    delivered_tx: FlumeSender<Bytes>,
}

#[async_trait]
impl services::Service for CapturingService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn services::ServiceSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        let bundle = buffer_stream(stream, total_len).await?;
        let _ = self.delivered_tx.send(bundle);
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

fn node(node_number: u32) -> NodeId {
    NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number,
    })
}

async fn setup(builder: BpaBuilder) -> (Bpa, Arc<CapturingCla>, FlumeReceiver<Bytes>) {
    let node_ids = NodeIds::try_from([node(1)].as_slice()).unwrap();
    let bpa = builder.node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (forwarded_tx, forwarded_rx) = bounded(16);
    let cla = Arc::new(CapturingCla {
        sink: Once::new(),
        forwarded_tx,
    });
    bpa.register_cla(
        "test".to_string(),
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
            &[node(2), node(3)],
        )
        .await
        .unwrap();
    (bpa, cla, forwarded_rx)
}

async fn register_service(bpa: &Bpa) -> (Arc<CapturingService>, FlumeReceiver<Bytes>) {
    let (delivered_tx, delivered_rx) = bounded(16);
    let service = Arc::new(CapturingService {
        sink: Once::new(),
        delivered_tx,
    });
    bpa.register_service(ServiceId::Ipn(42), service.clone())
        .await
        .unwrap();
    (service, delivered_rx)
}

async fn arrive(cla: &CapturingCla, source: &str, flags: BundleFlags, destination: &str) -> Id {
    let (built, data) = Builder::new(source.parse().unwrap(), destination.parse().unwrap())
        .with_flags(flags)
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let mut inbound = Bytes::from(data);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&node(2)), None, &mut inbound)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    built.primary.id
}

async fn next<T>(rx: &FlumeReceiver<T>) -> T {
    // Event-driven wait; the timeout only bounds a regression.
    timeout(Duration::from_secs(5), rx.recv_async())
        .await
        .expect("Timeout waiting for the pipeline")
        .expect("Channel closed")
}

async fn next_carries_inserted(rx: &FlumeReceiver<Bytes>) -> bool {
    let parsed = parse(next(rx).await).expect("the bundle leaving the node must parse");
    parsed
        .bundle
        .blocks
        .values()
        .any(|b| b.block_type == INSERTED)
}

async fn next_report(rx: &FlumeReceiver<Bytes>) -> BundleStatusReport {
    let parsed = parse(next(rx).await).expect("the report must parse");
    assert!(
        parsed.bundle.primary.flags.is_admin_record,
        "only a status report may leave the node"
    );
    let body = parsed.bundle.blocks[&1]
        .payload(&parsed.data)
        .expect("the report payload is resident");
    let AdministrativeRecord::BundleStatusReport(report) =
        decode::parse(body).expect("the payload is an administrative record");
    report
}

fn report_requested() -> BundleFlags {
    BundleFlags {
        delete_report_requested: true,
        ..Default::default()
    }
}

#[derive(Clone, Copy)]
enum Hook {
    Ingress,
    Originate,
    Deliver,
}

async fn dropping_setup(
    hook: Hook,
    destination: &str,
    reason: Option<ReasonCode>,
) -> (
    Bpa,
    Arc<CapturingCla>,
    FlumeReceiver<Bytes>,
    FlumeReceiver<()>,
    Arc<ObservedStorage>,
    Arc<MetadataMemStorage>,
) {
    let (dropped_tx, dropped_rx) = unbounded();
    let dropper = DestinationDropper {
        destination: destination.parse().unwrap(),
        reason,
        dropped_tx,
    };
    let mut pack = FilterPack::new("test");
    match hook {
        Hook::Ingress => pack.ingress_verifier("dropper", dropper),
        Hook::Originate => pack.originate_verifier("dropper", dropper),
        Hook::Deliver => pack.deliver_verifier("dropper", dropper),
    };
    let storage = ObservedStorage::new();
    let metadata = Arc::new(MetadataMemStorage::new(None));
    let (bpa, cla, forwarded_rx) = setup(
        Bpa::builder()
            .add_filters(pack)
            .status_reports(true)
            .bundle_storage(storage.clone())
            .no_cache()
            .metadata_storage(metadata.clone()),
    )
    .await;
    (bpa, cla, forwarded_rx, dropped_rx, storage, metadata)
}

// CRIT-1 at Egress.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_rewriter_meets_a_refusal_on_an_admin_record() {
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let mut pack = FilterPack::new("test");
    pack.egress_rewriter(
        "inserter",
        FlaggedInserter {
            flags: report_on_failure(),
            outcomes: outcomes.clone(),
        },
    );
    let (bpa, cla, forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;

    arrive(&cla, SOURCE, BundleFlags::default(), REMOTE).await;
    assert!(next_carries_inserted(&forwarded_rx).await);

    let admin_record = BundleFlags {
        is_admin_record: true,
        ..Default::default()
    };
    arrive(&cla, SOURCE, admin_record, REMOTE).await;
    assert!(!next_carries_inserted(&forwarded_rx).await);

    bpa.shutdown().await;
    assert_eq!(
        *outcomes.lock().unwrap(),
        [InsertOutcome::Inserted, InsertOutcome::RefusedInvalidFlags]
    );
}

// CRIT-1 at Deliver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_rewriter_meets_a_refusal_on_a_null_source() {
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let mut pack = FilterPack::new("test");
    pack.deliver_rewriter(
        "inserter",
        FlaggedInserter {
            flags: report_on_failure(),
            outcomes: outcomes.clone(),
        },
    );
    let (bpa, cla, _forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;
    let (_service, delivered_rx) = register_service(&bpa).await;

    arrive(&cla, SOURCE, BundleFlags::default(), LOCAL).await;
    assert!(next_carries_inserted(&delivered_rx).await);

    // RFC 9171 Sections 4.2.3 and 4.2.4: a null source forbids fragmentation.
    let anonymous = BundleFlags {
        do_not_fragment: true,
        ..Default::default()
    };
    arrive(&cla, "dtn:none", anonymous, LOCAL).await;
    assert!(!next_carries_inserted(&delivered_rx).await);

    bpa.shutdown().await;
    assert_eq!(
        *outcomes.lock().unwrap(),
        [InsertOutcome::Inserted, InsertOutcome::RefusedInvalidFlags]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_drop_with_a_reason_reports_once() {
    let (bpa, cla, forwarded_rx, _dropped_rx, storage, metadata) =
        dropping_setup(Hook::Deliver, LOCAL, Some(ReasonCode::TrafficPared)).await;
    let (_service, delivered_rx) = register_service(&bpa).await;

    let id = arrive(&cla, SOURCE, report_requested(), LOCAL).await;
    let report = next_report(&forwarded_rx).await;
    assert_eq!(report.bundle_id, id);
    assert!(report.deleted.is_some());
    assert_eq!(report.reason, ReasonCode::TrafficPared);

    // The completed shutdown is the barrier for the absences below.
    bpa.shutdown().await;
    assert!(delivered_rx.is_empty(), "a dropped bundle is not delivered");
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
    assert_eq!(storage.saves(), 2, "the arrival and exactly one report");
    assert!(metadata.get(&id).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_drop_without_a_reason_is_silent() {
    let (bpa, cla, forwarded_rx, dropped_rx, storage, metadata) =
        dropping_setup(Hook::Deliver, LOCAL, None).await;
    let (_service, delivered_rx) = register_service(&bpa).await;

    let id = arrive(&cla, SOURCE, report_requested(), LOCAL).await;
    next(&dropped_rx).await;

    // The completed shutdown is the barrier for the absences below.
    bpa.shutdown().await;
    assert!(delivered_rx.is_empty(), "a dropped bundle is not delivered");
    assert!(forwarded_rx.is_empty(), "no report leaves the node");
    assert_eq!(storage.saves(), 1, "the arrival only: no report originated");
    assert!(metadata.get(&id).await.unwrap().is_none());
}

struct PerHopRemover {
    removed: Arc<Mutex<Vec<Type>>>,
}

impl Rewriter for PerHopRemover {
    fn rewrite(&self, ctx: &mut RewriteContext<'_>) {
        let targets: Vec<(u64, Type)> = ctx
            .bundle()
            .blocks
            .iter()
            .filter(|(_, b)| matches!(b.block_type, Type::HopCount | Type::BundleAge))
            .map(|(n, b)| (*n, b.block_type))
            .collect();
        for (block_number, block_type) in targets {
            if ctx.editor().remove(block_number).is_ok() {
                self.removed.lock().unwrap().push(block_type);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_hop_writes_supersede_an_egress_rewriter() {
    let removed = Arc::new(Mutex::new(Vec::new()));
    let mut pack = FilterPack::new("test");
    pack.egress_rewriter(
        "remover",
        PerHopRemover {
            removed: removed.clone(),
        },
    );
    let (bpa, cla, forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;

    // With no creation clock, the Bundle Age block is the only expiry
    // signal, which every forwarder must increase.
    let (_, data) = Builder::new(SOURCE.parse().unwrap(), REMOTE.parse().unwrap())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 3,
        })
        .add_extension_block(Type::BundleAge)
        .unwrap()
        .build(emit(&1000u64).0.into())
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::from_parts(None, 1))
        .unwrap();
    let mut inbound = Bytes::from(data);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&node(2)), None, &mut inbound)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let out = parse(next(&forwarded_rx).await).expect("the forwarded bundle parses");
    let removed = removed.lock().unwrap().clone();
    assert_eq!(removed.len(), 2, "the Rewriter removed two blocks");
    assert!(
        removed.contains(&Type::BundleAge) && removed.contains(&Type::HopCount),
        "the Rewriter's removals were accepted: {removed:?}"
    );
    let block = |block_type: Type| {
        out.bundle
            .blocks
            .values()
            .find(|b| b.block_type == block_type)
            .expect("the per-hop block is transmitted")
    };
    let hop_info = block(Type::HopCount)
        .extract::<HopInfo>(&out.data)
        .expect("the hop count decodes")
        .expect("the hop count is resident");
    assert_eq!(hop_info.count, 4, "this hop's increment");
    let age = block(Type::BundleAge)
        .extract::<u64>(&out.data)
        .expect("the bundle age decodes")
        .expect("the bundle age is resident");
    assert!(age >= 1000, "this hop's age, at least the received {age}");

    bpa.shutdown().await;
}

async fn originate(bpa: &Bpa) -> services::Result<Id> {
    let app = Arc::new(SendingApp { sink: Once::new() });
    bpa.register_application(ServiceId::Ipn(42), app.clone())
        .await
        .unwrap();
    let options = services::SendOptions {
        notify_reception: true,
        notify_deletion: true,
        ..Default::default()
    };
    app.sink
        .get()
        .unwrap()
        .send(
            REMOTE.parse().unwrap(),
            Bytes::from_static(b"payload"),
            Duration::from_secs(3600),
            Some(options),
        )
        .await
}

fn reception_and_deletion_requested() -> BundleFlags {
    BundleFlags {
        receipt_report_requested: true,
        delete_report_requested: true,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_drop_with_a_reason_reports_before_storing() {
    let (bpa, cla, forwarded_rx, _dropped_rx, storage, _metadata) =
        dropping_setup(Hook::Ingress, REMOTE, Some(ReasonCode::TrafficPared)).await;

    let id = arrive(&cla, SOURCE, reception_and_deletion_requested(), REMOTE).await;
    let report = next_report(&forwarded_rx).await;
    assert_eq!(report.bundle_id, id);
    assert!(report.received.is_some());
    assert!(report.deleted.is_some());
    assert_eq!(report.reason, ReasonCode::TrafficPared);

    // The completed shutdown is the barrier for the absences below.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "the bundle is not forwarded");
    assert_eq!(
        storage.saves(),
        1,
        "the report only: the arrival was never stored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_drop_without_a_reason_reports_reception_only() {
    let (bpa, cla, forwarded_rx, _dropped_rx, storage, _metadata) =
        dropping_setup(Hook::Ingress, REMOTE, None).await;

    let id = arrive(&cla, SOURCE, reception_and_deletion_requested(), REMOTE).await;
    let report = next_report(&forwarded_rx).await;
    assert_eq!(report.bundle_id, id);
    assert!(report.received.is_some());
    assert!(
        report.deleted.is_none(),
        "a silent drop asserts no deletion"
    );

    // The completed shutdown is the barrier for the absences below.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "the bundle is not forwarded");
    assert_eq!(
        storage.saves(),
        1,
        "the report only: the arrival was never stored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originate_drop_with_a_reason_returns_it_to_the_sender() {
    let (bpa, _cla, forwarded_rx, _dropped_rx, storage, _metadata) =
        dropping_setup(Hook::Originate, REMOTE, Some(ReasonCode::TrafficPared)).await;

    assert!(matches!(
        originate(&bpa).await,
        Err(services::Error::Dropped(Some(ReasonCode::TrafficPared)))
    ));

    // The completed shutdown is the barrier for the absences below.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "nothing leaves the node");
    assert_eq!(
        storage.saves(),
        0,
        "nothing is stored, no report originated"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originate_drop_without_a_reason_returns_none_to_the_sender() {
    let (bpa, _cla, forwarded_rx, _dropped_rx, storage, _metadata) =
        dropping_setup(Hook::Originate, REMOTE, None).await;

    assert!(matches!(
        originate(&bpa).await,
        Err(services::Error::Dropped(None))
    ));

    // The completed shutdown is the barrier for the absences below.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "nothing leaves the node");
    assert_eq!(
        storage.saves(),
        0,
        "nothing is stored, no report originated"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_slot_reaches_egress_across_the_store() {
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier("writer", SlotWriter(7));
    let (seen_tx, seen_rx) = unbounded();
    pack.egress_rewriter("reader", SlotReader { seen_tx });
    let (parked_tx, parked_rx) = unbounded();
    let metadata = Arc::new(ObservedMetadata {
        inner: MetadataMemStorage::new(None),
        parked_tx,
    });
    let (bpa, cla, forwarded_rx) = setup(
        Bpa::builder()
            .add_filters(pack)
            .metadata_storage(metadata.clone()),
    )
    .await;

    let id = arrive(&cla, SOURCE, BundleFlags::default(), "ipn:0.4.99").await;
    assert_eq!(next(&parked_rx).await, BundleStatus::Waiting);
    let stored = metadata
        .get(&id)
        .await
        .unwrap()
        .expect("the record is stored");
    assert_eq!(
        stored.metadata.slot(&MARK),
        Some(7),
        "the slot is persisted"
    );

    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer4".as_bytes().into()),
            &[node(4)],
        )
        .await
        .unwrap();
    assert_eq!(next(&seen_rx).await, Some(7), "Egress sees the stored slot");
    next(&forwarded_rx).await;

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_rewriter_meets_a_refusal_on_the_raw_report_bit() {
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let mut pack = FilterPack::new("test");
    pack.deliver_rewriter(
        "inserter",
        FlaggedInserter {
            flags: BlockFlags {
                unrecognised: 1 << 1,
                ..Default::default()
            },
            outcomes: outcomes.clone(),
        },
    );
    let (bpa, cla, _forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;
    let (_service, delivered_rx) = register_service(&bpa).await;

    let anonymous = BundleFlags {
        do_not_fragment: true,
        ..Default::default()
    };
    arrive(&cla, "dtn:none", anonymous, LOCAL).await;
    assert!(
        !next_carries_inserted(&delivered_rx).await,
        "the bundle is delivered unedited"
    );

    bpa.shutdown().await;
    assert_eq!(
        *outcomes.lock().unwrap(),
        [InsertOutcome::RefusedInvalidFlags]
    );
}

struct PayloadWitness {
    available_tx: FlumeSender<bool>,
}

impl Verifier for PayloadWitness {
    fn verify(&self, ctx: &VerifyContext<'_>) -> Verdict {
        let available = matches!(ctx.reader().block(1), Some((_, Availability::Available(_))));
        let _ = self.available_tx.send(available);
        Verdict::Continue(())
    }
}

struct Segments(VecDeque<Segment>);

#[async_trait]
impl Receiver<Segment> for Segments {
    async fn recv(&mut self) -> Result<Segment, RecvError> {
        self.0.pop_front().ok_or(RecvError)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_reads_the_payload_whenever_resident() {
    let (available_tx, available_rx) = unbounded();
    let mut pack = FilterPack::new("test");
    pack.ingress_verifier("witness", PayloadWitness { available_tx });
    let (bpa, cla, _forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;
    let build = || {
        let (_, data) = Builder::new(SOURCE.parse().unwrap(), REMOTE.parse().unwrap())
            .with_payload(b"payload".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        Bytes::from(data)
    };

    let mut whole = build();
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&node(2)), None, &mut whole)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    assert!(
        next(&available_rx).await,
        "a bundle that arrived whole shows its payload"
    );

    // The bundle ends in the CRC-32 trailer and outer break
    // (`44 c0 c1 c2 c3 FF`) after the 7-byte body: a `Next` cut 6 bytes from
    // the end holds the whole body, one cut 9 bytes from the end only part.
    for (short_by, resident) in [(6, true), (9, false)] {
        let split = build();
        let cut = split.len() - short_by;
        let mut segments = Segments(VecDeque::from([
            Segment::Next(split.slice(..cut)),
            Segment::Final(split.slice(cut..)),
        ]));
        assert_eq!(
            cla.sink
                .get()
                .unwrap()
                .dispatch(Some(&node(2)), None, &mut segments)
                .await
                .unwrap(),
            cla::Acceptance::Accepted
        );
        assert_eq!(
            next(&available_rx).await,
            resident,
            "the payload is visible exactly when its body is resident (cut {short_by} from the end)"
        );
    }

    bpa.shutdown().await;
}

struct PeekWitness {
    peek_tx: FlumeSender<Option<Vec<u8>>>,
}

impl Classifier for PeekWitness {
    fn classify(&self, ctx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let _ = self.peek_tx.send(ctx.payload_peek().map(<[u8]>::to_vec));
        Verdict::Continue(MetadataDelta::default())
    }
}

async fn arrive_peeked(
    cla: &CapturingCla,
    peek_rx: &FlumeReceiver<Option<Vec<u8>>>,
    forwarded_rx: &FlumeReceiver<Bytes>,
    data: &Bytes,
    stream: &mut dyn Receiver<Segment>,
) -> Option<Vec<u8>> {
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&node(2)), None, stream)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    let found = next(peek_rx).await;
    assert_forwarded_as_sent(forwarded_rx, data).await;
    found
}

async fn send_peeked(
    service: &CapturingService,
    peek_rx: &FlumeReceiver<Option<Vec<u8>>>,
    forwarded_rx: &FlumeReceiver<Bytes>,
    data: &Bytes,
    stream: &mut dyn Receiver<Segment>,
) -> Option<Vec<u8>> {
    service
        .sink
        .get()
        .unwrap()
        .send(stream)
        .await
        .expect("the raw send is accepted");
    let found = next(peek_rx).await;
    assert_forwarded_as_sent(forwarded_rx, data).await;
    found
}

async fn assert_forwarded_as_sent(forwarded_rx: &FlumeReceiver<Bytes>, data: &Bytes) {
    let sent = parse(data.clone()).unwrap();
    let out = parse(next(forwarded_rx).await).unwrap();
    assert_eq!(
        out.bundle.blocks[&1].payload(&out.data),
        sent.bundle.blocks[&1].payload(&sent.data),
        "the bundle is forwarded with its payload as sent"
    );
}

const PEEK: usize = 16;
const SEGMENT: usize = 100;

fn peek_segments(data: &Bytes) -> Segments {
    let start = parse(data.clone()).unwrap().bundle.blocks[&1]
        .payload_range()
        .start as usize;
    let mut segments = VecDeque::from([Segment::Next(data.slice(..start))]);
    let mut at = start;
    while at < data.len() {
        let end = (at + SEGMENT).min(data.len());
        segments.push_back(if end == data.len() {
            Segment::Final(data.slice(at..end))
        } else {
            Segment::Next(data.slice(at..end))
        });
        at = end;
    }
    Segments(segments)
}

async fn peek_through(
    cla: &CapturingCla,
    peek_rx: &FlumeReceiver<Option<Vec<u8>>>,
    forwarded_rx: &FlumeReceiver<Bytes>,
    data: &Bytes,
) -> Option<Vec<u8>> {
    arrive_peeked(cla, peek_rx, forwarded_rx, data, &mut peek_segments(data)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ingress_classifier_reads_its_declared_peek() {
    let payload: Vec<u8> = (0..1000_u32).map(|i| i as u8).collect();
    let (_, data) = Builder::new(SOURCE.parse().unwrap(), REMOTE.parse().unwrap())
        .with_payload(payload.as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let data = Bytes::from(data);

    for peek in [PEEK, 0] {
        let (peek_tx, peek_rx) = unbounded();
        let mut pack = FilterPack::new("test");
        pack.ingress_classifier_with_peek("peek", PeekWitness { peek_tx }, peek);
        let (bpa, cla, forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;

        let found = peek_through(&cla, &peek_rx, &forwarded_rx, &data)
            .await
            .expect("an unencrypted payload has a peek");
        let held = if peek == 0 { 0 } else { SEGMENT };
        assert_eq!(
            found.as_slice(),
            &payload[..held],
            "the peek is the payload's first {held} bytes"
        );
        if peek != 0 {
            // A fresh bundle: the node would settle a resend as a duplicate.
            let (_, whole) = Builder::new(SOURCE.parse().unwrap(), REMOTE.parse().unwrap())
                .with_payload(payload.as_slice().into())
                .build(CreationTimestamp::now())
                .unwrap();
            let whole = Bytes::from(whole);
            let found =
                arrive_peeked(&cla, &peek_rx, &forwarded_rx, &whole, &mut whole.clone()).await;
            assert_eq!(
                found.as_deref(),
                Some(&payload[..]),
                "the whole payload, exactly"
            );
        }

        bpa.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_originate_peek_holds_nothing_at_ingress() {
    let (_, data) = Builder::new(SOURCE.parse().unwrap(), REMOTE.parse().unwrap())
        .with_payload(vec![0xA5_u8; 1000].as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let (available_tx, _available_rx) = unbounded();
    let (peek_tx, peek_rx) = unbounded();
    let mut pack = FilterPack::new("test");
    pack.originate_verifier_with_peek("big", PayloadWitness { available_tx }, 1 << 20)
        .ingress_classifier("peek", PeekWitness { peek_tx });
    let (bpa, cla, forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;

    assert_eq!(
        peek_through(&cla, &peek_rx, &forwarded_rx, &Bytes::from(data)).await,
        Some(Vec::new()),
        "the Ingress gate holds no payload for an Originate peek"
    );

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_first_fragment_has_a_peek() {
    let payload: Vec<u8> = (0..1000_u32).map(|i| i as u8).collect();
    let (built, data) = Builder::new(SOURCE.parse().unwrap(), REMOTE.parse().unwrap())
        .with_payload(payload.as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();

    for (offset, has_peek) in [(0, true), (2000, false)] {
        let chunks = Editor::new(&built, &data)
            .with_fragment_info(Some(FragmentInfo {
                offset,
                total_adu_length: 4000,
            }))
            .map_err(|(_, e)| e)
            .expect("set the fragment info")
            .rebuild()
            .expect("rebuild the fragment");
        let fragment = Bytes::from(Chunk::flatten(chunks, &data).into_vec());

        let (peek_tx, peek_rx) = unbounded();
        let mut pack = FilterPack::new("test");
        pack.ingress_classifier_with_peek("peek", PeekWitness { peek_tx }, PEEK);
        let (bpa, cla, forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;

        let found = peek_through(&cla, &peek_rx, &forwarded_rx, &fragment).await;
        assert_eq!(
            found.as_deref(),
            has_peek.then(|| &payload[..SEGMENT]),
            "offset {offset}: only the first fragment's peek is the payload's prefix"
        );

        bpa.shutdown().await;
    }
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_peek_reaches_the_deferred_payload_bib() {
    struct FixedKeys(Vec<Key>);

    impl KeyProvider for FixedKeys {
        fn key_source(&self, _bundle: &Bpv7Bundle, _data: &[u8]) -> Box<dyn KeySource> {
            Box::new(KeySet::new(self.0.clone()))
        }
    }

    // Generated (T22) and bound once for the signer and the node (T23).
    let mut key_bytes = vec![0u8; 32];
    SysRng.try_fill_bytes(&mut key_bytes).unwrap();
    let key = Key {
        key_type: KeyType::octet_sequence(key_bytes),
        key_algorithm: Some(KeyAlgorithm::HS256),
        enc_algorithm: None,
        operations: Some([Operation::Sign, Operation::Verify].into_iter().collect()),
        id: None,
        key_use: None,
    };
    let payload: Vec<u8> = (0..1000_u32).map(|i| i as u8).collect();
    let (built, data) = Builder::new(SOURCE.parse().unwrap(), REMOTE.parse().unwrap())
        .with_payload(payload.as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let signed = Bytes::from(
        Signer::new(&built, &data)
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(Default::default()),
                SOURCE.parse().unwrap(),
                &key,
            )
            .map_err(|(_, e)| e)
            .expect("sign the payload")
            .rebuild()
            .expect("rebuild the signed bundle"),
    );

    let (peek_tx, peek_rx) = unbounded();
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier_with_peek("peek", PeekWitness { peek_tx }, PEEK);
    let (bpa, cla, forwarded_rx) = setup(
        Bpa::builder()
            .add_filters(pack)
            .key_provider(Arc::new(FixedKeys(vec![key]))),
    )
    .await;

    let found = peek_through(&cla, &peek_rx, &forwarded_rx, &signed)
        .await
        .expect("a signed payload has a peek");
    assert_eq!(
        found.as_slice(),
        &payload[..SEGMENT],
        "the peek holds part of the body, so the BIB is deferred"
    );

    bpa.shutdown().await;
}

#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_encrypted_payload_has_no_peek() {
    // Immaterial key bytes: the node holds no key, so it only has to
    // encrypt; generated (T22).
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
    let (built, data) = Builder::new(SOURCE.parse().unwrap(), REMOTE.parse().unwrap())
        .with_payload(vec![0xA5_u8; 1000].as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let encrypted = Bytes::from(
        Encryptor::new(&built, &data)
            .encrypt_block(
                1,
                encryptor::Context::AES_GCM(Default::default()),
                SOURCE.parse().unwrap(),
                &key,
            )
            .map_err(|(_, e)| e)
            .expect("encrypt the payload")
            .rebuild()
            .expect("rebuild the encrypted bundle"),
    );

    let (peek_tx, peek_rx) = unbounded();
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier_with_peek("peek", PeekWitness { peek_tx }, PEEK);
    let (bpa, cla, forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;

    assert_eq!(
        peek_through(&cla, &peek_rx, &forwarded_rx, &encrypted).await,
        None
    );

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originate_reads_the_payload_whenever_resident() {
    let (available_tx, available_rx) = unbounded();
    let mut pack = FilterPack::new("test");
    pack.originate_verifier("witness", PayloadWitness { available_tx });
    let (bpa, _cla, _forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;
    let (service, _delivered_rx) = register_service(&bpa).await;
    let sink = service.sink.get().unwrap();
    let build = || {
        let (_, data) = Builder::new(LOCAL.parse().unwrap(), REMOTE.parse().unwrap())
            .with_payload(b"payload".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        Bytes::from(data)
    };

    let mut whole = build();
    sink.send(&mut whole)
        .await
        .expect("the raw send is accepted");
    assert!(
        next(&available_rx).await,
        "a bundle sent whole shows its payload"
    );

    // The bundle ends in the CRC-32 trailer and outer break
    // (`44 c0 c1 c2 c3 FF`) after the 7-byte body: a `Next` cut 6 bytes from
    // the end holds the whole body, one cut 9 bytes from the end only part.
    for (short_by, resident) in [(6, true), (9, false)] {
        let split = build();
        let cut = split.len() - short_by;
        let mut segments = Segments(VecDeque::from([
            Segment::Next(split.slice(..cut)),
            Segment::Final(split.slice(cut..)),
        ]));
        sink.send(&mut segments)
            .await
            .expect("the raw send is accepted");
        assert_eq!(
            next(&available_rx).await,
            resident,
            "the payload is visible exactly when its body is resident (cut {short_by} from the end)"
        );
    }

    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_originate_classifier_reads_its_declared_peek() {
    let payload: Vec<u8> = (0..1000_u32).map(|i| i as u8).collect();
    let (_, data) = Builder::new(LOCAL.parse().unwrap(), REMOTE.parse().unwrap())
        .with_payload(payload.as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let data = Bytes::from(data);

    for peek in [PEEK, 0] {
        let (peek_tx, peek_rx) = unbounded();
        let mut pack = FilterPack::new("test");
        pack.originate_classifier_with_peek("peek", PeekWitness { peek_tx }, peek);
        let (bpa, _cla, forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;
        let (service, _delivered_rx) = register_service(&bpa).await;

        let found = send_peeked(
            &service,
            &peek_rx,
            &forwarded_rx,
            &data,
            &mut peek_segments(&data),
        )
        .await
        .expect("an unencrypted payload has a peek");
        let held = if peek == 0 { 0 } else { SEGMENT };
        assert_eq!(
            found.as_slice(),
            &payload[..held],
            "the peek is the payload's first {held} bytes"
        );
        if peek != 0 {
            // A fresh bundle: the node would settle a resend as a duplicate.
            let (_, whole) = Builder::new(LOCAL.parse().unwrap(), REMOTE.parse().unwrap())
                .with_payload(payload.as_slice().into())
                .build(CreationTimestamp::now())
                .unwrap();
            let whole = Bytes::from(whole);
            let found = send_peeked(
                &service,
                &peek_rx,
                &forwarded_rx,
                &whole,
                &mut whole.clone(),
            )
            .await;
            assert_eq!(
                found.as_deref(),
                Some(&payload[..]),
                "the whole payload, exactly"
            );
        }

        bpa.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_adu_doors_hold_the_declared_peek() {
    let payload: Vec<u8> = (0..1000_u32).map(|i| i as u8).collect();

    for peek in [PEEK, 0] {
        let (peek_tx, peek_rx) = unbounded();
        let mut pack = FilterPack::new("test");
        pack.originate_classifier_with_peek("peek", PeekWitness { peek_tx }, peek);
        let (bpa, _cla, forwarded_rx) = setup(Bpa::builder().add_filters(pack)).await;
        let app = Arc::new(SendingApp { sink: Once::new() });
        bpa.register_application(ServiceId::Ipn(42), app.clone())
            .await
            .unwrap();
        let sink = app.sink.get().unwrap();
        let assert_forwarded = |forwarded: Bytes| {
            let out = parse(forwarded).unwrap();
            assert_eq!(
                out.bundle.blocks[&1].payload(&out.data),
                Some(&payload[..]),
                "the bundle is forwarded with the app's payload"
            );
        };

        let mut segments = Segments(
            payload
                .chunks(SEGMENT)
                .enumerate()
                .map(|(i, chunk)| {
                    let chunk = Bytes::copy_from_slice(chunk);
                    if i == payload.len() / SEGMENT - 1 {
                        Segment::Final(chunk)
                    } else {
                        Segment::Next(chunk)
                    }
                })
                .collect(),
        );
        sink.send_streamed(
            REMOTE.parse().unwrap(),
            payload.len() as u64,
            &mut segments,
            Duration::from_secs(60),
            None,
        )
        .await
        .expect("the streamed send is accepted");
        let found = next(&peek_rx).await.expect("an ADU payload has a peek");
        let held = if peek == 0 { 0 } else { SEGMENT };
        assert_eq!(
            found.as_slice(),
            &payload[..held],
            "the streamed door's peek is the app's first {held} bytes"
        );
        assert_forwarded(next(&forwarded_rx).await);

        sink.send(
            REMOTE.parse().unwrap(),
            Bytes::from(payload.clone()),
            Duration::from_secs(60),
            None,
        )
        .await
        .expect("the resident send is accepted");
        let held = if peek == 0 { 0 } else { payload.len() };
        assert_eq!(
            next(&peek_rx).await.as_deref(),
            Some(&payload[..held]),
            "the resident door's payload is one segment: a declared peek holds all of it"
        );
        assert_forwarded(next(&forwarded_rx).await);

        bpa.shutdown().await;
    }
}
