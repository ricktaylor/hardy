//! BPA Pipeline Integration Tests
//!
//! These tests verify end-to-end bundle processing through the BPA,
//! covering the component test plan (PLAN-BPA-01) Suites A and B.

use core::{
    num::{NonZeroU8, NonZeroU32, NonZeroU64},
    ops::Range,
    time::Duration,
};
#[cfg(feature = "rfc9173")]
use hardy_bpa::bundle::{Bundle, BundleMetadata, BundleStatus};
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    cla,
    filter::{
        Classifier, ClassifyContext, RewriteContext, Rewriter, Verdict, pack::FilterPack,
        slots::MetadataDelta,
    },
    node_ids::NodeIds,
    routing::{RouteAction, RoutingAgent, RoutingSink, StaticRoutingAgent},
    services,
    storage::{
        BundleMemStorage, BundleStorage, MetadataMemStorage, MetadataStorage, RecoveryResponse,
        Result as StorageResult,
    },
    stream::{Receiver, Segment, Sender, buffer_stream},
};
// Aliased: this file names several crates' `Error`s.
use hardy_bpv7::{
    Error as Bpv7Error,
    block::{Flags as BlockFlags, Type},
    builder::Builder,
    bundle::{Flags, FragmentInfo, Id},
    crc::CrcType,
    creation_timestamp::CreationTimestamp,
    dtn_time::DtnTime,
    editor::{Chunk, Editor},
    eid::{
        Service, {Eid, IpnNodeId, NodeId},
    },
    hop_info::HopInfo,
    parse::{Parsed, parse},
    reader::{Availability, Reader},
    status_report::{AdministrativeRecord, BundleStatusReport, ReasonCode, StatusAssertion},
};
// Aliased: the key type, beside the block `Type` imported above.
#[cfg(feature = "rfc9173")]
use hardy_bpa::keys::KeyProvider;
#[cfg(feature = "rfc9173")]
use hardy_bpv7::{
    block::{BibCoverage, ExtensionBlock},
    bpsec::{
        Role, Roles, SecurityServices,
        encryptor::{Context as EncryptContext, Encryptor},
        key::{EncAlgorithm, Key, KeyAlgorithm, KeySet, KeySource, Operation, Type as KeyType},
        rfc9173::ScopeFlags,
        signer::{self, Signer},
    },
};
use hardy_cbor::{
    decode::skip_value,
    encode::{Raw, emit, emit_array},
};
#[cfg(feature = "rfc9173")]
use rand::{TryRng, rngs::SysRng};
use std::{
    borrow::Cow,
    collections::VecDeque,
    env,
    slice::from_ref,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::available_parallelism,
};

mod common;

struct PipelineCla {
    sink: hardy_async::sync::spin::Once<Box<dyn cla::Sink>>,
    forwarded_tx: flume::Sender<Bytes>,
}

impl PipelineCla {
    fn new() -> (Arc<Self>, flume::Receiver<Bytes>) {
        let (tx, rx) = flume::bounded(16);
        (
            Arc::new(Self {
                sink: hardy_async::sync::spin::Once::new(),
                forwarded_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl cla::Cla for PipelineCla {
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

// ---------------------------------------------------------------------------
// Test Application — receives delivered bundles via a channel
// ---------------------------------------------------------------------------

struct TestApp {
    sink: hardy_async::sync::spin::Once<Box<dyn services::ApplicationSink>>,
    received_tx: flume::Sender<(Eid, Bytes)>,
}

impl TestApp {
    fn new() -> (Arc<Self>, flume::Receiver<(Eid, Bytes)>) {
        let (tx, rx) = flume::bounded(16);
        (
            Arc::new(Self {
                sink: hardy_async::sync::spin::Once::new(),
                received_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl services::Application for TestApp {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn services::ApplicationSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        bundle_id: &Id,
        _expiry: time::OffsetDateTime,
        _ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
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
        _kind: services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
    }
}

// ---------------------------------------------------------------------------
// Inline Echo Service — swaps source/destination and sends back
// ---------------------------------------------------------------------------

struct EchoService {
    sink: hardy_async::sync::spin::Once<Box<dyn services::ServiceSink>>,
}

impl EchoService {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sink: hardy_async::sync::spin::Once::new(),
        })
    }
}

#[async_trait]
impl services::Service for EchoService {
    async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn services::ServiceSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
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
        let mut editor = Editor::new(&raw, &data);
        let Ok(()) = editor.set_source(raw.primary.destination.clone()) else {
            return Ok(());
        };
        let Ok(()) = editor.set_destination(raw.primary.id.source.clone()) else {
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
        _kind: services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
    }
}

// ---------------------------------------------------------------------------
// Timed CLA — captures arrival time inside forward() for accurate benchmarking
// ---------------------------------------------------------------------------

struct TimedCla {
    sink: hardy_async::sync::spin::Once<Box<dyn cla::Sink>>,
    arrival_tx: flume::Sender<tokio::time::Instant>,
}

impl TimedCla {
    fn new() -> (Arc<Self>, flume::Receiver<tokio::time::Instant>) {
        let (tx, rx) = flume::bounded(4096);
        (
            Arc::new(Self {
                sink: hardy_async::sync::spin::Once::new(),
                arrival_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl cla::Cla for TimedCla {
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
        let _ = self.arrival_tx.send(tokio::time::Instant::now());
        Ok(cla::ForwardBundleResult::Sent)
    }
}

// ---------------------------------------------------------------------------
// Helper: print system info for benchmark context
// ---------------------------------------------------------------------------

fn print_system_info() {
    use std::fs;

    // CPU model
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo")
        && let Some(model) = cpuinfo
            .lines()
            .find(|l| l.starts_with("model name"))
            .and_then(|l| l.split(':').nth(1))
    {
        eprintln!("CPU: {}", model.trim());
    }

    // Logical cores
    let cores = available_parallelism().map(|n| n.get()).unwrap_or(0);
    eprintln!("Cores: {cores}");

    // Total RAM
    if let Ok(meminfo) = fs::read_to_string("/proc/meminfo")
        && let Some(total) = meminfo
            .lines()
            .find(|l| l.starts_with("MemTotal"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
    {
        eprintln!("RAM: {} GB", total / 1_048_576);
    }

    // OS
    if let Ok(release) = fs::read_to_string("/etc/os-release")
        && let Some(pretty) = release
            .lines()
            .find(|l| l.starts_with("PRETTY_NAME"))
            .and_then(|l| l.split('=').nth(1))
    {
        eprintln!("OS: {}", pretty.trim_matches('"'));
    }

    eprintln!("Arch: {}", env::consts::ARCH);

    // Tokio runtime config (from the #[tokio::test] attribute)
    let rt_metrics = tokio::runtime::Handle::current().metrics();
    eprintln!("Tokio workers: {}", rt_metrics.num_workers());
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
        time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    );
}

// ---------------------------------------------------------------------------
// Helper: build a bundle as raw bytes
// ---------------------------------------------------------------------------

fn build_bundle(source: &Eid, destination: &Eid, payload: &[u8]) -> Bytes {
    let (_, data) = Builder::new(source.clone(), destination.clone())
        .with_payload(Cow::Borrowed(payload))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    Bytes::from(data)
}

// ---------------------------------------------------------------------------
// INT-BPA-01: App-to-CLA Routing
// ---------------------------------------------------------------------------

/// A locally-originated bundle addressed to a remote node is forwarded
/// to the correct CLA peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_to_cla_routing() {
    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    // Register CLA and add a peer for the remote node (ipn:0.2)
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    // Register an application to send from
    let (app, _app_rx) = TestApp::new();
    let source_eid = bpa
        .register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    // Send a bundle to the remote node
    let dest: Eid = "ipn:0.2.99".parse().unwrap();
    app.sink
        .get()
        .unwrap()
        .send(
            dest.clone(),
            Bytes::from_static(b"Hello remote"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    // The CLA should forward the bundle
    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for forwarded bundle")
    .expect("Channel closed");

    // Parse and verify the forwarded bundle (structural — no keys).
    let Parsed {
        bundle: parsed_bundle,
        ..
    } = parse(forwarded).expect("Failed to parse forwarded bundle");

    assert_eq!(parsed_bundle.primary.id.source, source_eid);
    assert_eq!(parsed_bundle.primary.destination, dest);

    bpa.shutdown().await;
}

// Bundle storage that hands each saved bundle to the test, so it can see
// what is stored, and each deleted one to `deleted_tx`, where the test asks.
struct SavedBundles {
    inner: BundleMemStorage,
    saved_tx: flume::Sender<Bytes>,
    deleted_tx: Option<flume::Sender<Bytes>>,
}

impl SavedBundles {
    fn new() -> (Arc<Self>, flume::Receiver<Bytes>) {
        let (saved_tx, saved_rx) = flume::unbounded();
        (
            Arc::new(Self {
                inner: BundleMemStorage::new(None, None),
                saved_tx,
                deleted_tx: None,
            }),
            saved_rx,
        )
    }

    // As `new`, handing each deleted bundle to the second receiver too.
    #[cfg(feature = "rfc9173")]
    fn with_deletions() -> (Arc<Self>, flume::Receiver<Bytes>, flume::Receiver<Bytes>) {
        let (saved_tx, saved_rx) = flume::unbounded();
        let (deleted_tx, deleted_rx) = flume::unbounded();
        (
            Arc::new(Self {
                inner: BundleMemStorage::new(None, None),
                saved_tx,
                deleted_tx: Some(deleted_tx),
            }),
            saved_rx,
            deleted_rx,
        )
    }
}

#[async_trait]
impl BundleStorage for SavedBundles {
    async fn recover(&self, stream: &dyn Sender<RecoveryResponse>) -> StorageResult<()> {
        self.inner.recover(stream).await
    }

    async fn load(&self, storage_name: &str) -> StorageResult<Option<Bytes>> {
        self.inner.load(storage_name).await
    }

    async fn save(&self, data: Bytes) -> StorageResult<Arc<str>> {
        let _ = self.saved_tx.send(data.clone());
        self.inner.save(data).await
    }

    async fn delete(&self, storage_name: &str) -> StorageResult<()> {
        if let Some(deleted_tx) = &self.deleted_tx
            && let Some(data) = self.inner.load(storage_name).await?
        {
            let _ = deleted_tx.send(data);
        }
        self.inner.delete(storage_name).await
    }
}

// The first bundle stored from `source`.
async fn stored_from(saved_rx: &flume::Receiver<Bytes>, source: &Eid) -> Parsed {
    loop {
        // Event-driven wait; the timeout only bounds a regression.
        let data = tokio::time::timeout(tokio::time::Duration::from_secs(5), saved_rx.recv_async())
            .await
            .expect("timeout waiting for the stored bundle")
            .expect("channel closed");
        let stored = parse(data).expect("a stored bundle parses");
        if &stored.bundle.primary.id.source == source {
            return stored;
        }
    }
}

// `base` with an unrecognised extension block (type 999, block 2) flagged
// `delete_block_on_failure` inserted between the primary and the payload:
// a block the header pass schedules for removal.
fn with_unknown_deletable_block(base: &[u8]) -> Bytes {
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64); // unrecognised block type
        a.emit(&2u64); // block number
        a.emit(&0x10u64); // flags: delete_block_on_failure
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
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

// A key provider lending the same keys for every bundle.
#[cfg(feature = "rfc9173")]
struct FixedKeys(Vec<Key>);

#[cfg(feature = "rfc9173")]
impl KeyProvider for FixedKeys {
    fn key_source(&self, _bundle: &hardy_bpv7::Bundle, _data: &[u8]) -> Box<dyn KeySource> {
        Box::new(KeySet::new(self.0.clone()))
    }
}

// A signing key and an encryption key. Immaterial key values: generated per
// the no-literal-keys rule.
#[cfg(feature = "rfc9173")]
fn generated_keys() -> (Key, Key) {
    let generated = || {
        let mut k = vec![0u8; 32];
        SysRng.try_fill_bytes(&mut k).unwrap();
        KeyType::octet_sequence(k)
    };
    let sign_key = Key {
        key_type: generated(),
        key_algorithm: Some(KeyAlgorithm::HS256),
        enc_algorithm: None,
        operations: Some([Operation::Sign, Operation::Verify].into_iter().collect()),
        id: None,
        key_use: None,
    };
    let enc_key = Key {
        key_type: generated(),
        key_algorithm: None,
        enc_algorithm: Some(EncAlgorithm::A256GCM),
        operations: Some(
            [Operation::Encrypt, Operation::Decrypt]
                .into_iter()
                .collect(),
        ),
        id: None,
        key_use: None,
    };
    (sign_key, enc_key)
}

// A bundle from `source` to `dest` whose previous node, `previous`, encrypted
// the Previous Node and Hop Count blocks for this hop and signed the Bundle
// Age block (5 s): the bundle, and the keys this node holds for them.
#[cfg(feature = "rfc9173")]
fn with_protected_per_hop_blocks(source: &Eid, dest: &Eid, previous: &Eid) -> (Bytes, Vec<Key>) {
    let (built, data) = Builder::new(source.clone(), dest.clone())
        .add_extension_block(Type::PreviousNode)
        .unwrap()
        .build(emit(previous).0.into())
        .add_extension_block(Type::BundleAge)
        .unwrap()
        .build(emit(&5_000u64).0.into())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 1,
        })
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let number = |block_type: Type| {
        *built
            .blocks
            .iter()
            .find(|(_, b)| b.block_type == block_type)
            .expect("the per-hop block is present")
            .0
    };

    let (sign_key, enc_key) = generated_keys();

    let mut signer = Signer::new(&built, &data);
    signer
        .sign_block(
            number(Type::BundleAge),
            signer::Context::HMAC_SHA2(Default::default()),
            previous.clone(),
            &sign_key,
        )
        .expect("sign the Bundle Age");
    let signed = parse(Bytes::from(
        signer.rebuild().expect("rebuild the signed bundle"),
    ))
    .unwrap();
    let mut encryptor = Encryptor::new(&signed.bundle, &signed.data);
    encryptor
        .encrypt_block(
            number(Type::PreviousNode),
            EncryptContext::AES_GCM(Default::default()),
            previous.clone(),
            &enc_key,
        )
        .expect("encrypt the Previous Node");
    encryptor
        .encrypt_block(
            number(Type::HopCount),
            EncryptContext::AES_GCM(Default::default()),
            previous.clone(),
            &enc_key,
        )
        .expect("encrypt the Hop Count");
    let encrypted = encryptor.rebuild().expect("rebuild the encrypted bundle");
    (Bytes::from(encrypted), vec![sign_key, enc_key])
}

// Ingress accepts the operations on the per-hop blocks this node must
// replace, and on a Hop Count it holds the key for, before the bundle is
// first stored.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn accepted_per_hop_blocks_are_stored_in_plaintext() {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let previous: Eid = "ipn:0.4.0".parse().unwrap();
    let (inbound, keys) =
        with_protected_per_hop_blocks(&source, &"ipn:0.2.99".parse().unwrap(), &previous);

    let (bpa, saved_rx, _) = keyed_node_receiving(keys, None, inbound).await;

    let stored = stored_from(&saved_rx, &source).await;
    assert!(
        stored.bundle.blocks.values().all(|b| b.bcb.is_none()
            && b.bib == BibCoverage::None
            && !matches!(b.block_type, Type::BlockIntegrity | Type::BlockSecurity)),
        "every operation on the per-hop blocks is accepted"
    );
    assert_eq!(
        stored.per_hop.previous_node,
        ExtensionBlock::Decoded(previous)
    );
    assert_eq!(
        stored.per_hop.bundle_age,
        ExtensionBlock::Decoded(5_000.into())
    );
    assert_eq!(
        stored.per_hop.hop_count,
        ExtensionBlock::Decoded(HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 1,
        })
    );

    bpa.shutdown().await;
}

// A bundle without a creation time with a Bundle Age block (5 s), which
// requests a deletion report: its parse and the block's number.
#[cfg(feature = "rfc9173")]
fn unclocked_with_age_block() -> (Parsed, u64) {
    let (_, data) = Builder::new("ipn:0.9.1".parse().unwrap(), REMOTE.parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .with_report_to("ipn:0.2.1".parse().unwrap())
        .add_extension_block(Type::BundleAge)
        .unwrap()
        // Without a CRC, as an RFC 9173 source leaves a target, so an
        // alteration reaches the security check.
        .with_crc_type(CrcType::None)
        .build(emit(&5_000u64).0.into())
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::default())
        .unwrap();
    let built = parse(Bytes::from(data)).unwrap();
    let age = *built
        .bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::BundleAge)
        .expect("the Bundle Age is present")
        .0;
    (built, age)
}

// A bundle without a creation time whose previous node signed or encrypted
// its Bundle Age block, changed after where `altered` so the operation
// fails: the bundle and the key.
#[cfg(feature = "rfc9173")]
fn unclocked_with_protected_bundle_age(signed: bool, altered: bool) -> (Bytes, Key) {
    let previous: Eid = "ipn:0.4.0".parse().unwrap();
    let (built, age) = unclocked_with_age_block();
    let (sign_key, enc_key) = generated_keys();
    let (protected, key) = if signed {
        let mut signer = Signer::new(&built.bundle, &built.data);
        signer
            .sign_block(
                age,
                signer::Context::HMAC_SHA2(Default::default()),
                previous,
                &sign_key,
            )
            .expect("sign the Bundle Age");
        let signed = signer.rebuild().expect("rebuild the signed bundle");
        (signed, sign_key)
    } else {
        let mut encryptor = Encryptor::new(&built.bundle, &built.data);
        encryptor
            .encrypt_block(
                age,
                EncryptContext::AES_GCM(Default::default()),
                previous,
                &enc_key,
            )
            .expect("encrypt the Bundle Age");
        let encrypted = encryptor.rebuild().expect("rebuild the encrypted bundle");
        (encrypted, enc_key)
    };
    let mut inbound = Vec::from(protected);
    if altered {
        // The last byte of the block's data: the value changes, the CBOR
        // still decodes, and a ciphertext no longer authenticates.
        let parsed = parse(Bytes::copy_from_slice(&inbound)).unwrap();
        let last = usize::try_from(parsed.bundle.blocks[&age].payload_range().end).unwrap() - 1;
        inbound[last] ^= 0x01;
    }
    (Bytes::from(inbound), key)
}

// The key a test node holds for a Bundle Age block's operation.
#[cfg(feature = "rfc9173")]
#[derive(Clone, Copy, Debug)]
enum Held {
    No,
    Its,
    Another,
}

// A bundle without a creation time cannot lose its Bundle Age, its only
// expiry signal (RFC 9171 §4.4.2), so an operation on it this node cannot
// accept deletes the bundle. One that stays encrypted, for want of a key or
// under a BCB in a security context this node does not support, fails
// bpv7's check as missing, which is reported as an unintelligible block;
// any other is the fate's, reported as a failed operation where the
// operation failed, and otherwise as a block this node cannot process.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_unclocked_bundle_whose_bundle_age_it_cannot_accept_is_deleted() {
    for (signed, altered, held, reason) in [
        (false, false, Held::No, ReasonCode::BlockUnintelligible),
        (true, false, Held::No, ReasonCode::BlockUnsupported),
        (
            false,
            false,
            Held::Another,
            ReasonCode::FailedSecurityOperation,
        ),
        (false, true, Held::Its, ReasonCode::FailedSecurityOperation),
        (true, true, Held::Its, ReasonCode::FailedSecurityOperation),
    ] {
        let (inbound, key) = unclocked_with_protected_bundle_age(signed, altered);
        let keys = match held {
            Held::No => Vec::new(),
            Held::Its => vec![key],
            Held::Another => vec![generated_keys().1],
        };
        let (bpa, saved_rx, sent_rx) = keyed_node_receiving(keys, None, inbound).await;
        assert_eq!(
            deletion_reason(&sent_rx).await,
            reason,
            "signed {signed}, altered {altered}, {held:?} key"
        );
        bpa.shutdown().await;
        assert_never_stored(&saved_rx, &"ipn:0.9.1".parse().unwrap());
    }

    // A BCB over the Bundle Age in a security context this node does not
    // support.
    let (built, age) = unclocked_with_age_block();
    let inbound = splice_unrecognised_security_block(&built.data, 12, 7, age, 0);
    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(Vec::new(), None, inbound).await;
    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::BlockUnintelligible
    );
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.9.1".parse().unwrap());
}

// A bundle without a creation time whose Bundle Age this node holds the key
// for is admitted, its Bundle Age accepted and stored in plaintext.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_unclocked_bundle_whose_bundle_age_it_accepts_is_admitted() {
    for signed in [false, true] {
        let (inbound, key) = unclocked_with_protected_bundle_age(signed, false);
        let (bpa, saved_rx, _) = keyed_node_receiving(vec![key], None, inbound).await;
        let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
        assert_eq!(
            stored.per_hop.bundle_age,
            ExtensionBlock::Decoded(5_000.into()),
            "signed {signed}"
        );
        bpa.shutdown().await;
    }
}

// A destination behind node 1's peer, and one at node 1, for a service that
// has not registered.
#[cfg(feature = "rfc9173")]
const REMOTE: &str = "ipn:0.2.99";
#[cfg(feature = "rfc9173")]
const LOCAL: &str = "ipn:0.1.99";

// Node 1, storing through `SavedBundles` with a CLA peer for node 2, once it
// has received `inbound` from that CLA: the node, the bundles it stored, and
// those it sent.
#[cfg(feature = "rfc9173")]
async fn keyed_node_receiving(
    keys: Vec<Key>,
    pack: Option<FilterPack>,
    inbound: Bytes,
) -> (Bpa, flume::Receiver<Bytes>, flume::Receiver<Bytes>) {
    let (bpa, saved_rx, _, sent_rx) = keyed_node_receiving_in(keys, pack, inbound, 1).await;
    (bpa, saved_rx, sent_rx)
}

// As `keyed_node_receiving`, the bundle sent in `segments` segments so the
// header pass holds only a prefix of the payload: the node, the bundles it
// stored, those it deleted from storage, and those it sent.
#[cfg(feature = "rfc9173")]
async fn keyed_node_receiving_in(
    keys: Vec<Key>,
    pack: Option<FilterPack>,
    inbound: Bytes,
    segments: usize,
) -> (
    Bpa,
    flume::Receiver<Bytes>,
    flume::Receiver<Bytes>,
    flume::Receiver<Bytes>,
) {
    let (bpa, cla, saved_rx, deleted_rx, forwarded_rx) = keyed_node(keys, pack, None).await;
    receive_in(&cla, inbound, segments).await;
    (bpa, saved_rx, deleted_rx, forwarded_rx)
}

// The node `keyed_node_receiving_in` builds, before it receives anything,
// its metadata in `metadata` where given: the node, its CLA, the bundles it
// stored, those it deleted from storage, and those it sent.
#[cfg(feature = "rfc9173")]
async fn keyed_node(
    keys: Vec<Key>,
    pack: Option<FilterPack>,
    metadata: Option<Arc<dyn MetadataStorage>>,
) -> (
    Bpa,
    Arc<PipelineCla>,
    flume::Receiver<Bytes>,
    flume::Receiver<Bytes>,
    flume::Receiver<Bytes>,
) {
    keyed_node_under(None, keys, pack, metadata).await
}

// `keyed_node` under a bundle size cap.
#[cfg(feature = "rfc9173")]
async fn keyed_node_under(
    max_bundle_size: Option<NonZeroU64>,
    keys: Vec<Key>,
    pack: Option<FilterPack>,
    metadata: Option<Arc<dyn MetadataStorage>>,
) -> (
    Bpa,
    Arc<PipelineCla>,
    flume::Receiver<Bytes>,
    flume::Receiver<Bytes>,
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
    let (saved, saved_rx, deleted_rx) = SavedBundles::with_deletions();
    let mut builder = Bpa::builder()
        .node_ids(node_ids)
        .bundle_storage(saved)
        .status_reports(true)
        .key_provider(Arc::new(FixedKeys(keys)));
    if let Some(metadata) = metadata {
        builder = builder.metadata_storage(metadata);
    }
    if let Some(pack) = pack {
        builder = builder.add_filters(pack);
    }
    if let Some(max_bundle_size) = max_bundle_size {
        builder = builder.max_bundle_size(max_bundle_size);
    }
    let bpa = builder.build().await.unwrap();
    bpa.start(false).await;
    let (cla, forwarded_rx) = PipelineCla::new();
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
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            })],
        )
        .await
        .unwrap();
    (bpa, cla, saved_rx, deleted_rx, forwarded_rx)
}

// `inbound` received through `cla` in `segments` segments, through a bounded
// channel with a spawned producer, so the header pass holds the headers and
// only a prefix of the payload; the transfer is accepted.
#[cfg(feature = "rfc9173")]
async fn receive_in(cla: &PipelineCla, inbound: Bytes, segments: usize) {
    let step = inbound.len().div_ceil(segments);
    let mut split: Vec<Segment> = (0..inbound.len())
        .step_by(step)
        .map(|start| Segment::Next(inbound.slice(start..(start + step).min(inbound.len()))))
        .collect();
    if let Some(Segment::Next(last)) = split.pop() {
        split.push(Segment::Final(last));
    }
    let (tx, mut rx) = hardy_async::channel::bounded(1);
    // An admission rejection returns before draining the rest,
    // which the producer then stops sending.
    let producer = tokio::spawn(async move {
        for segment in split {
            if hardy_async::channel::Sender::send(&tx, segment)
                .await
                .is_err()
            {
                break;
            }
        }
    });
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut rx)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    drop(rx);
    producer.await.unwrap();
}

// Announces `role` on every security operation each block of its types
// carries: the services present on the block.
#[cfg(feature = "rfc9173")]
struct AnnouncesPresent {
    role: Role,
    block_types: Vec<Type>,
}

#[cfg(feature = "rfc9173")]
impl Classifier for AnnouncesPresent {
    fn classify(&self, ctx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let mut delta = MetadataDelta::default();
        for (&n, b) in &ctx.bundle().blocks {
            if !self.block_types.contains(&b.block_type) {
                continue;
            }
            let present = SecurityServices {
                confidentiality: b.bcb.is_some(),
                integrity: b.bib != BibCoverage::None,
            };
            delta.roles.insert(n, Roles::each(self.role, present));
        }
        Verdict::Continue(delta)
    }
}

// Announces the given roles on every block of each type.
#[cfg(feature = "rfc9173")]
struct AnnouncesRoles(Vec<(Type, Roles)>);

#[cfg(feature = "rfc9173")]
impl Classifier for AnnouncesRoles {
    fn classify(&self, ctx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let mut delta = MetadataDelta::default();
        for (&n, b) in &ctx.bundle().blocks {
            if let Some((_, roles)) = self.0.iter().find(|(t, _)| *t == b.block_type) {
                delta.roles.insert(n, *roles);
            }
        }
        Verdict::Continue(delta)
    }
}

// A filter pack announcing this node the acceptor of every security
// operation on every block of `block_types`.
#[cfg(feature = "rfc9173")]
fn accepting(block_types: &[Type]) -> Option<FilterPack> {
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier(
        "accepts",
        AnnouncesPresent {
            role: Role::Acceptor,
            block_types: block_types.to_vec(),
        },
    );
    Some(pack)
}

// A filter pack announcing this node the verifier of every security
// operation on every block of `block_types`.
#[cfg(feature = "rfc9173")]
fn verifying(block_types: &[Type]) -> Option<FilterPack> {
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier(
        "verifies",
        AnnouncesPresent {
            role: Role::Verifier,
            block_types: block_types.to_vec(),
        },
    );
    Some(pack)
}

// A filter pack announcing the given roles on every block of each type.
#[cfg(feature = "rfc9173")]
fn with_roles(roles: &[(Type, Roles)]) -> Option<FilterPack> {
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier("roles", AnnouncesRoles(roles.to_vec()));
    Some(pack)
}

// The first status report the node sends.
#[cfg(feature = "rfc9173")]
async fn sent_status_report(sent_rx: &flume::Receiver<Bytes>) -> BundleStatusReport {
    loop {
        // Event-driven wait; the timeout only bounds a regression.
        let sent = tokio::time::timeout(Duration::from_secs(5), sent_rx.recv_async())
            .await
            .expect("timeout waiting for the status report")
            .expect("channel closed");
        let sent = parse(sent).expect("a sent bundle parses");
        if !sent.bundle.primary.flags.is_admin_record {
            continue;
        }
        let body = sent.bundle.blocks[&1]
            .payload(&sent.data)
            .expect("the report's payload is resident");
        let AdministrativeRecord::BundleStatusReport(status) =
            hardy_cbor::decode::parse(body).expect("the payload is an admin record");
        return status;
    }
}

// Of what the node stored, none is `source`'s: the caller's completed
// shutdown is the barrier.
#[cfg(feature = "rfc9173")]
fn assert_never_stored(saved_rx: &flume::Receiver<Bytes>, source: &Eid) {
    assert!(
        saved_rx.try_iter().all(|data| parse(data)
            .expect("a stored bundle parses")
            .bundle
            .primary
            .id
            .source
            != *source),
        "the deleted bundle is never stored"
    );
}

// A bundle reporting to ipn:0.2.1, which the receiving node routes, with an
// extension block of type 199 and no CRC, so an alteration of its data
// reaches the security checks: the bundle as parsed and the block's number.
#[cfg(feature = "rfc9173")]
fn with_block_199(destination: &str, flags: BlockFlags, bundle_flags: Flags) -> (Parsed, u64) {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let (built, data) = Builder::new(source, destination.parse().unwrap())
        .with_flags(bundle_flags)
        .with_report_to("ipn:0.2.1".parse().unwrap())
        .add_extension_block(Type::Unrecognised(199))
        .unwrap()
        .with_flags(flags)
        .with_crc_type(CrcType::None)
        .build(b"announced".as_slice().into())
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let block = *built
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::Unrecognised(199))
        .expect("the block is present")
        .0;
    (parse(Bytes::from(data)).unwrap(), block)
}

// The scope under which one source's results share one security block:
// without the security header in them.
#[cfg(feature = "rfc9173")]
fn shared_scope() -> ScopeFlags {
    ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    }
}

// `parsed` with `targets` signed by its source, ipn:0.9.1, with `key`, into
// one BIB.
#[cfg(feature = "rfc9173")]
fn signed_by_source(parsed: &Parsed, targets: &[u64], key: &Key) -> Parsed {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let mut signing = Signer::new(&parsed.bundle, &parsed.data);
    for &n in targets {
        signing
            .sign_block(
                n,
                signer::Context::HMAC_SHA2(shared_scope()),
                source.clone(),
                key,
            )
            .expect("sign the target");
    }
    parse(Bytes::from(signing.rebuild().expect("rebuild signed"))).unwrap()
}

// A bundle whose source signed its type 199 block, and the payload too where
// `with_payload`, into one BIB, encrypting nothing: the bundle, the block's
// number, and the signing key.
#[cfg(feature = "rfc9173")]
fn with_signed_block(
    destination: &str,
    flags: BlockFlags,
    with_payload: bool,
    bundle_flags: Flags,
) -> (Bytes, u64, Key) {
    let (parsed, block) = with_block_199(destination, flags, bundle_flags);
    let targets: Vec<u64> = if with_payload {
        vec![block, 1]
    } else {
        vec![block]
    };
    let (sign_key, _) = generated_keys();
    let signed = signed_by_source(&parsed, &targets, &sign_key);
    (signed.data, block, sign_key)
}

// A bundle whose source signed its type 199 block, and the payload too where
// `with_payload`, into one BIB, then encrypted the block and the BIB: the
// bundle, the block's number, and the keys.
#[cfg(feature = "rfc9173")]
fn with_protected_block(
    destination: &str,
    flags: BlockFlags,
    signed: bool,
    with_payload: bool,
) -> (Bytes, u64, Vec<Key>) {
    protected_block(destination, flags, signed, with_payload, false)
}

// As `with_protected_block`, the block's data altered after signing, where
// `altered`, so the BIB's operation on it fails.
#[cfg(feature = "rfc9173")]
fn protected_block(
    destination: &str,
    flags: BlockFlags,
    signed: bool,
    with_payload: bool,
    altered: bool,
) -> (Bytes, u64, Vec<Key>) {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let (parsed, block) = with_block_199(destination, flags, Flags::default());
    let targets: Vec<u64> = if with_payload {
        vec![block, 1]
    } else {
        vec![block]
    };
    let (sign_key, enc_key) = generated_keys();
    let signed = if signed {
        signed_by_source(&parsed, &targets, &sign_key)
    } else {
        parsed
    };
    let signed = if altered {
        // The block carries no CRC, so the altered block still parses and
        // the alteration reaches the security checks.
        let start = usize::try_from(signed.bundle.blocks[&block].payload_range().start).unwrap();
        let mut data = signed.data.to_vec();
        data[start] ^= 0x01;
        parse(Bytes::from(data)).unwrap()
    } else {
        signed
    };
    let mut encrypting = Encryptor::new(&signed.bundle, &signed.data);
    for &n in &targets {
        encrypting
            .encrypt_block(
                n,
                EncryptContext::AES_GCM(shared_scope()),
                source.clone(),
                &enc_key,
            )
            .expect("encrypt the target");
    }
    (
        Bytes::from(encrypting.rebuild().expect("rebuild encrypted")),
        block,
        vec![sign_key, enc_key],
    )
}

// An announced block's BCB, the BCB over its encrypted BIB, and its BIB
// operation are processed and removed in the admission checks, before the
// bundle is first stored.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_block_is_stored_without_its_operations() {
    let (inbound, block, keys) = with_protected_block(REMOTE, BlockFlags::default(), true, false);

    let (bpa, saved_rx, _) =
        keyed_node_receiving(keys, accepting(&[Type::Unrecognised(199)]), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        stored.bundle.blocks.values().all(|b| b.bcb.is_none()
            && b.bib == BibCoverage::None
            && !matches!(b.block_type, Type::BlockIntegrity | Type::BlockSecurity)),
        "every operation on the announced block is accepted"
    );
    assert_eq!(
        stored.bundle.blocks[&block].payload(&stored.data),
        Some(b"announced".as_slice())
    );
    bpa.shutdown().await;
}

// An announced block whose BCB this node holds no key for is a failed
// acceptance, a block it cannot process (RFC 9171 §5.6 Step 4), which its
// flags leave to be discarded with its operations.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_block_without_its_key_is_discarded() {
    let (inbound, block, _) = with_protected_block(REMOTE, BlockFlags::default(), false, false);

    let (bpa, saved_rx, _) =
        keyed_node_receiving(Vec::new(), accepting(&[Type::Unrecognised(199)]), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    assert!(
        stored.bundle.blocks.values().all(|b| b.bcb.is_none()),
        "with its BCB"
    );
    bpa.shutdown().await;
}

// The announcement expects a security operation, so a block without one is
// a failed acceptance, discarded as RFC 9172 §5.1.1 and §5.1.2 recommend,
// and its flags demand the report, "Missing security operation".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_block_without_a_security_operation_is_discarded() {
    let (received, block) = with_block_199(
        REMOTE,
        BlockFlags {
            report_on_failure: true,
            ..BlockFlags::default()
        },
        Flags::default(),
    );

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        Vec::new(),
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Acceptor, SecurityServices::BOTH),
        )]),
        received.data,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    let status = sent_status_report(&sent_rx).await;
    assert!(status.received.is_some(), "reception asserted");
    assert_eq!(status.reason, ReasonCode::MissingSecurityOperation);
    bpa.shutdown().await;
}

// An announced payload that carries no security operation deletes the
// bundle, which cannot lose its payload, reported "Missing security
// operation".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_payload_without_a_security_operation_deletes_the_bundle() {
    let (received, _) = with_block_199(
        REMOTE,
        BlockFlags::default(),
        Flags {
            delete_report_requested: true,
            ..Flags::default()
        },
    );

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        Vec::new(),
        with_roles(&[(
            Type::Payload,
            Roles::each(Role::Acceptor, SecurityServices::BOTH),
        )]),
        received.data,
    )
    .await;

    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::MissingSecurityOperation
    );
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.9.1".parse().unwrap());
}

// The payload's BCB operation goes with the block's, and only the BCB's
// security source may encrypt the BIB again, so the block stays as received
// rather than strip the payload's integrity.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_block_tied_to_the_payload_is_a_failed_acceptance() {
    let (inbound, block, keys) = with_protected_block(REMOTE, BlockFlags::default(), true, true);
    let received = parse(inbound.clone()).unwrap();

    let (bpa, saved_rx, _) =
        keyed_node_receiving(keys, accepting(&[Type::Unrecognised(199)]), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert_eq!(
        stored.bundle.blocks[&block].payload(&stored.data),
        received.bundle.blocks[&block].payload(&received.data),
        "the block stays as received"
    );
    assert!(
        stored
            .bundle
            .blocks
            .values()
            .any(|b| b.block_type == Type::BlockIntegrity),
        "with the BIB"
    );
    assert!(
        stored.bundle.blocks[&1].bcb.is_some(),
        "the payload travels encrypted"
    );
    bpa.shutdown().await;
}

// With the payload announced too, a block whose encrypted BIB also covers
// it is accepted with it at a relay, whether the payload arrives whole or in
// segments: both are stored in plaintext, and no security block remains.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_block_tied_to_an_announced_payload_is_accepted_with_it() {
    for segments in [1, 3] {
        let (inbound, block, keys) =
            with_protected_block(REMOTE, BlockFlags::default(), true, true);
        let pack = accepting(&[Type::Unrecognised(199), Type::Payload]);

        let (bpa, saved_rx, _, _) = keyed_node_receiving_in(keys, pack, inbound, segments).await;

        let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
        assert!(
            stored.bcbs.is_empty() && stored.bibs.is_empty(),
            "{segments} segments: every operation is accepted"
        );
        assert_eq!(
            stored.bundle.blocks[&block].payload(&stored.data),
            Some(b"announced".as_slice()),
            "{segments} segments"
        );
        assert_eq!(
            stored.bundle.blocks[&1].payload(&stored.data),
            Some(b"payload".as_slice()),
            "{segments} segments"
        );
        bpa.shutdown().await;
    }
}

// A block a Classifier designates this node to verify, whose BIB operation
// the header pass checks with the key it holds, travels as received: a
// verifier changes nothing (RFC 9172 §5.1.2).
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_block_this_node_verifies_travels_as_received() {
    let (inbound, block, key) =
        with_signed_block(REMOTE, BlockFlags::default(), false, Flags::default());
    let received = parse(inbound.clone()).unwrap();

    let (bpa, saved_rx, _) =
        keyed_node_receiving(vec![key], verifying(&[Type::Unrecognised(199)]), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert_eq!(
        stored.bundle.blocks[&block].payload(&stored.data),
        received.bundle.blocks[&block].payload(&received.data),
        "the block stays as received"
    );
    assert_eq!(
        stored.bundle.blocks[&block].bib, received.bundle.blocks[&block].bib,
        "under its BIB"
    );
    bpa.shutdown().await;
}

// Without the key, a designated block's verification fails, a block this
// node cannot process (RFC 9171 §5.6 Step 4): its flags discard it with its
// operation and demand the reception report, "Block unsupported".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_block_without_its_key_is_discarded() {
    let (inbound, block, _) = with_signed_block(
        REMOTE,
        BlockFlags {
            report_on_failure: true,
            ..BlockFlags::default()
        },
        false,
        Flags::default(),
    );

    let (bpa, saved_rx, sent_rx) =
        keyed_node_receiving(Vec::new(), verifying(&[Type::Unrecognised(199)]), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    assert!(
        stored
            .bundle
            .blocks
            .values()
            .all(|b| b.block_type != Type::BlockIntegrity),
        "with its BIB"
    );
    let status = sent_status_report(&sent_rx).await;
    assert!(status.received.is_some(), "reception asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);
    bpa.shutdown().await;
}

// If the designated block's flags say "delete bundle if block can't be
// processed", the failed verification deletes the bundle, reported "Block
// unsupported".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_block_without_its_key_deletes_the_bundle_its_flags_protect() {
    let (inbound, _, _) = with_signed_block(
        REMOTE,
        BlockFlags {
            delete_bundle_on_failure: true,
            ..BlockFlags::default()
        },
        false,
        Flags {
            delete_report_requested: true,
            ..Flags::default()
        },
    );

    let (bpa, saved_rx, sent_rx) =
        keyed_node_receiving(Vec::new(), verifying(&[Type::Unrecognised(199)]), inbound).await;

    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::BlockUnsupported
    );
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.9.1".parse().unwrap());
}

// RFC 9172 §5.1.2 recommends discarding a target that policy expected
// integrity on and that carries none; its flags demand the reception report,
// "Missing security operation".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_block_without_an_integrity_operation_is_discarded() {
    let (received, block) = with_block_199(
        REMOTE,
        BlockFlags {
            report_on_failure: true,
            ..BlockFlags::default()
        },
        Flags::default(),
    );

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        Vec::new(),
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Verifier, SecurityServices::INTEGRITY),
        )]),
        received.data,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    let status = sent_status_report(&sent_rx).await;
    assert!(status.received.is_some(), "reception asserted");
    assert_eq!(status.reason, ReasonCode::MissingSecurityOperation);
    bpa.shutdown().await;
}

// A designated payload that carries no integrity operation deletes the
// bundle, which cannot lose its payload, reported "Missing security
// operation".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_payload_without_an_integrity_operation_deletes_the_bundle() {
    let (received, _) = with_block_199(
        REMOTE,
        BlockFlags::default(),
        Flags {
            delete_report_requested: true,
            ..Flags::default()
        },
    );

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        Vec::new(),
        with_roles(&[(
            Type::Payload,
            Roles::each(Role::Verifier, SecurityServices::INTEGRITY),
        )]),
        received.data,
    )
    .await;

    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::MissingSecurityOperation
    );
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.9.1".parse().unwrap());
}

// A BIB in an unsupported security context fails the verification and is a
// block this node cannot process: each block's flags discard it, and the
// BIB's report names "Unknown security operation".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_block_in_an_unsupported_context_is_discarded_with_its_bib() {
    let (received, block) = with_block_199(
        REMOTE,
        BlockFlags {
            report_on_failure: true,
            ..BlockFlags::default()
        },
        Flags::default(),
    );
    // A BIB with an unrecognised security context over the block, flagged
    // to report and to be discarded if it cannot be processed.
    let inbound = splice_unrecognised_security_block(&received.data, 11, 7, block, 0x12);

    let (bpa, saved_rx, sent_rx) =
        keyed_node_receiving(Vec::new(), verifying(&[Type::Unrecognised(199)]), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    assert!(
        !stored.bundle.blocks.contains_key(&7),
        "and the BIB with it"
    );
    let status = sent_status_report(&sent_rx).await;
    assert!(status.received.is_some(), "reception asserted");
    assert_eq!(status.reason, ReasonCode::UnknownSecurityOperation);
    bpa.shutdown().await;
}

// A designated block this node also accepts is verified by its acceptance:
// the designation adds nothing, and the block is stored in plaintext
// without its operations, not discarded for the BCB it arrived under.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_block_this_node_accepts_is_verified_by_its_acceptance() {
    let (inbound, block, keys) = with_protected_block(REMOTE, BlockFlags::default(), true, false);
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier(
        "accepts",
        AnnouncesPresent {
            role: Role::Acceptor,
            block_types: vec![Type::Unrecognised(199)],
        },
    );
    pack.ingress_classifier(
        "verifies",
        AnnouncesPresent {
            role: Role::Verifier,
            block_types: vec![Type::Unrecognised(199)],
        },
    );

    let (bpa, saved_rx, _) = keyed_node_receiving(keys, Some(pack), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert_eq!(
        stored.bundle.blocks[&block].payload(&stored.data),
        Some(b"announced".as_slice()),
        "the block is accepted"
    );
    assert!(
        stored.bundle.blocks.values().all(|b| b.bcb.is_none()
            && b.bib == BibCoverage::None
            && !matches!(b.block_type, Type::BlockIntegrity | Type::BlockSecurity)),
        "without its operations"
    );
    bpa.shutdown().await;
}

// The bundle cannot lose its payload, so a designated payload without its
// key deletes it, "Block unsupported", whether checked resident at the
// header pass or as it streams past to the drain.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_payload_without_its_key_deletes_the_bundle() {
    // Resident: the whole bundle in one segment.
    let (inbound, _, _) = with_signed_block(
        REMOTE,
        BlockFlags::default(),
        true,
        Flags {
            delete_report_requested: true,
            ..Flags::default()
        },
    );
    let (bpa, saved_rx, sent_rx) =
        keyed_node_receiving(Vec::new(), verifying(&[Type::Payload]), inbound).await;
    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::BlockUnsupported,
        "resident payload"
    );
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.9.1".parse().unwrap());

    // Streaming: a 6 KiB payload in segments, of which only a prefix is
    // resident at the header pass.
    let (inbound, _, _) = with_protected_payload(REMOTE, true, false);
    let (bpa, saved_rx, _, sent_rx) =
        keyed_node_receiving_in(Vec::new(), verifying(&[Type::Payload]), inbound, 3).await;
    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::BlockUnsupported,
        "streaming payload"
    );
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.2.1".parse().unwrap());
}

// A designated payload that streams past the header pass is checked by the
// drain with the key this node holds, and the bundle is stored as received.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_payload_is_verified_as_it_streams() {
    let (inbound, plaintext, keys) = with_protected_payload(REMOTE, true, false);

    let (bpa, saved_rx, _, _) = keyed_node_receiving_in(
        vec![keys[0].clone()],
        verifying(&[Type::Payload]),
        inbound,
        3,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
    assert_eq!(
        stored.bundle.blocks[&1].payload(&stored.data),
        Some(plaintext.as_slice()),
        "the payload is stored as received"
    );
    assert!(
        stored
            .bundle
            .blocks
            .values()
            .any(|b| b.block_type == Type::BlockIntegrity),
        "under its BIB"
    );
    bpa.shutdown().await;
}

// A bundle whose source signed extension blocks of types 199 and 200 into
// one BIB and then encrypted them, the BIB with them: the bundle, the two
// blocks' numbers, and the keys.
#[cfg(feature = "rfc9173")]
fn with_blocks_signed_together() -> (Bytes, u64, u64, Vec<Key>) {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let (built, data) = Builder::new(source.clone(), REMOTE.parse().unwrap())
        .add_extension_block(Type::Unrecognised(199))
        .unwrap()
        .build(b"announced".as_slice().into())
        .add_extension_block(Type::Unrecognised(200))
        .unwrap()
        .build(b"unannounced".as_slice().into())
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let number = |block_type| {
        *built
            .blocks
            .iter()
            .find(|(_, b)| b.block_type == block_type)
            .expect("the block is present")
            .0
    };
    let targets = [
        number(Type::Unrecognised(199)),
        number(Type::Unrecognised(200)),
    ];
    let (sign_key, enc_key) = generated_keys();
    // Without the security header in scope, the results share one BIB.
    let scope = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut signing = Signer::new(&built, &data);
    for n in targets {
        signing
            .sign_block(
                n,
                signer::Context::HMAC_SHA2(scope.clone()),
                source.clone(),
                &sign_key,
            )
            .expect("sign the target");
    }
    let signed = parse(Bytes::from(signing.rebuild().expect("rebuild signed"))).unwrap();
    let mut encrypting = Encryptor::new(&signed.bundle, &signed.data);
    for n in targets {
        encrypting
            .encrypt_block(
                n,
                EncryptContext::AES_GCM(scope.clone()),
                source.clone(),
                &enc_key,
            )
            .expect("encrypt the target");
    }
    (
        Bytes::from(encrypting.rebuild().expect("rebuild encrypted")),
        targets[0],
        targets[1],
        vec![sign_key, enc_key],
    )
}

// The unannounced block's BCB operation goes with the announced one's (RFC
// 9172 §3.9) and is not this node's to remove; no RFC requires the announced
// block gone, so it stays as received rather than re-encrypt the BIB.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_block_tied_to_an_unannounced_block_is_a_failed_acceptance() {
    let (inbound, announced, other, keys) = with_blocks_signed_together();
    let received = parse(inbound.clone()).unwrap();

    let (bpa, saved_rx, _) =
        keyed_node_receiving(keys, accepting(&[Type::Unrecognised(199)]), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert_eq!(
        stored.bundle.blocks[&announced].payload(&stored.data),
        received.bundle.blocks[&announced].payload(&received.data),
        "the announced block stays as received"
    );
    assert!(
        stored.bundle.blocks[&other].bcb.is_some(),
        "the other block stays encrypted"
    );
    assert_eq!(
        stored.bundle.blocks[&other].payload(&stored.data),
        received.bundle.blocks[&other].payload(&received.data),
        "with its ciphertext"
    );
    bpa.shutdown().await;
}

// Verifying a block's integrity needs its plaintext, which only the acceptor
// of its BCB operation reads, even where a neighbour's acceptance decrypts
// the shared BIB; both acceptances fail and both blocks are discarded.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_accepted_for_integrity_alone_fails_with_its_coupled_neighbour() {
    let (inbound, both, integrity_only, keys) = with_blocks_signed_together();

    let (bpa, saved_rx, _) = keyed_node_receiving(
        keys,
        with_roles(&[
            (
                Type::Unrecognised(199),
                Roles::each(Role::Acceptor, SecurityServices::BOTH),
            ),
            (
                Type::Unrecognised(200),
                Roles::each(Role::Acceptor, SecurityServices::INTEGRITY),
            ),
        ]),
        inbound,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    for (number, what) in [
        (integrity_only, "the integrity-only block"),
        (both, "its neighbour"),
    ] {
        assert!(
            !stored.bundle.blocks.contains_key(&number),
            "{what} is discarded"
        );
    }
    assert!(
        stored
            .bundle
            .blocks
            .values()
            .all(|b| !matches!(b.block_type, Type::BlockIntegrity | Type::BlockSecurity)),
        "with their security blocks"
    );
    bpa.shutdown().await;
}

// A Hop Count its source signed into one BIB with the payload, in
// plaintext, couples nothing: a relay holding the key accepts it, and stores
// it without its BIB operation, which the payload's keeps.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_accepts_a_hop_count_sharing_a_plaintext_bib_with_the_payload() {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let (built, data) = Builder::new(source.clone(), REMOTE.parse().unwrap())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 1,
        })
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let hop_count = *built
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::HopCount)
        .expect("the Hop Count is present")
        .0;
    let (sign_key, _) = generated_keys();
    // Without the security header in scope, the results share one BIB.
    let scope = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut signing = Signer::new(&built, &data);
    for n in [hop_count, 1] {
        signing
            .sign_block(
                n,
                signer::Context::HMAC_SHA2(scope.clone()),
                source.clone(),
                &sign_key,
            )
            .expect("sign the target");
    }
    let inbound = Bytes::from(signing.rebuild().expect("rebuild signed"));

    let (bpa, saved_rx, _) = keyed_node_receiving(vec![sign_key], None, inbound).await;

    let stored = stored_from(&saved_rx, &source).await;
    assert_eq!(
        stored.bundle.blocks[&hop_count].bib,
        BibCoverage::None,
        "the Hop Count's operation is accepted"
    );
    assert!(
        matches!(stored.bundle.blocks[&1].bib, BibCoverage::Some(_)),
        "the payload's stays"
    );
    bpa.shutdown().await;
}

// A bundle whose source signed its Hop Count and `partner` block into one BIB
// and then encrypted them, the BIB with them: the bundle, the Hop Count's
// number, the partner's, and the signing and encryption keys.
#[cfg(feature = "rfc9173")]
fn with_hop_count_signed_with(partner: Type) -> (Bytes, u64, u64, Key, Key) {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let (built, data) = Builder::new(source.clone(), REMOTE.parse().unwrap())
        // The Hop Count carries no CRC, as RFC 9173 §3.8.1 and §4.8.1 leave a
        // target, so that an alteration of its data reaches the security
        // check rather than the CRC.
        .add_extension_block(Type::HopCount)
        .unwrap()
        .with_flags(BlockFlags {
            report_on_failure: true,
            must_replicate: true,
            ..Default::default()
        })
        .with_crc_type(CrcType::None)
        .build(
            emit(&HopInfo {
                limit: NonZeroU8::new(64).unwrap(),
                count: 1,
            })
            .0
            .into(),
        )
        .add_extension_block(Type::Unrecognised(199))
        .unwrap()
        .with_crc_type(CrcType::None)
        .build(b"partner".as_slice().into())
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let number = |block_type| {
        *built
            .blocks
            .iter()
            .find(|(_, b)| b.block_type == block_type)
            .expect("the block is present")
            .0
    };
    let (hop_count, partner) = (number(Type::HopCount), number(partner));
    let (sign_key, enc_key) = generated_keys();
    // Without the security header in scope, the results share one BIB.
    let scope = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut signing = Signer::new(&built, &data);
    for n in [hop_count, partner] {
        signing
            .sign_block(
                n,
                signer::Context::HMAC_SHA2(scope.clone()),
                source.clone(),
                &sign_key,
            )
            .expect("sign the target");
    }
    let signed = parse(Bytes::from(signing.rebuild().expect("rebuild signed"))).unwrap();
    let mut encrypting = Encryptor::new(&signed.bundle, &signed.data);
    for n in [hop_count, partner] {
        encrypting
            .encrypt_block(
                n,
                EncryptContext::AES_GCM(scope.clone()),
                source.clone(),
                &enc_key,
            )
            .expect("encrypt the target");
    }
    (
        Bytes::from(encrypting.rebuild().expect("rebuild encrypted")),
        hop_count,
        partner,
        sign_key,
        enc_key,
    )
}

// One encrypted BIB covers the Hop Count and the payload, so a relay
// accepting the payload accepts every block that BIB covers: their BCB
// operations go together (RFC 9172 §3.9).
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_accepting_the_payload_accepts_a_hop_count_tied_to_it() {
    for segments in [1, 3] {
        let (inbound, hop_count, _, sign_key, enc_key) = with_hop_count_signed_with(Type::Payload);

        let (bpa, saved_rx, _, _) = keyed_node_receiving_in(
            vec![sign_key, enc_key],
            accepting(&[Type::Payload]),
            inbound,
            segments,
        )
        .await;

        let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
        assert!(
            stored.bcbs.is_empty() && stored.bibs.is_empty(),
            "{segments} segments: every operation is accepted"
        );
        assert_eq!(
            stored.bundle.blocks[&1].payload(&stored.data),
            Some(b"payload".as_slice()),
            "{segments} segments"
        );
        assert!(
            stored.bundle.blocks[&hop_count].bcb.is_none(),
            "{segments} segments: the Hop Count is stored in plaintext"
        );
        bpa.shutdown().await;
    }
}

// Without the signing key, the relay cannot check the Hop Count's operation
// in the BIB it shares with the announced block; removing that block would
// shrink the BIB, so both stay as received, the increment being a SHOULD.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_keeps_a_hop_count_it_cannot_check() {
    let (inbound, hop_count, partner, _, enc_key) =
        with_hop_count_signed_with(Type::Unrecognised(199));

    let (bpa, saved_rx, _) = keyed_node_receiving(
        vec![enc_key],
        accepting(&[Type::Unrecognised(199)]),
        inbound,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        stored.bundle.blocks[&partner].bcb.is_some()
            && stored
                .bundle
                .blocks
                .values()
                .any(|b| b.block_type == Type::BlockIntegrity),
        "the announced block stays as received, with the BIB"
    );
    assert!(
        stored.bundle.blocks[&hop_count].bcb.is_some(),
        "the Hop Count stays as received"
    );
    bpa.shutdown().await;
}

// RFC 9171 §5.6 Step 4 requires the block removed, so a relay with the keys
// removes the shared BIB with it rather than encrypt the BIB again; one
// without them keeps the block, lest the BIB name a block that is gone.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_removes_a_discard_flagged_block_with_its_shared_encrypted_bib() {
    let flags = BlockFlags {
        delete_block_on_failure: true,
        ..BlockFlags::default()
    };
    let (inbound, block, keys) = with_protected_block(REMOTE, flags, true, true);
    let received = parse(inbound.clone()).unwrap();

    let (bpa, saved_rx, _) = keyed_node_receiving(keys, None, inbound.clone()).await;
    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block)
            && !stored
                .bundle
                .blocks
                .values()
                .any(|b| b.block_type == Type::BlockIntegrity),
        "the block is removed with the BIB"
    );
    assert_eq!(
        stored.bundle.blocks[&1].payload(&stored.data),
        received.bundle.blocks[&1].payload(&received.data),
        "the payload keeps its ciphertext"
    );
    bpa.shutdown().await;

    let (bpa, saved_rx, _) = keyed_node_receiving(Vec::new(), None, inbound).await;
    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert_eq!(
        stored.bundle.blocks[&block].payload(&stored.data),
        received.bundle.blocks[&block].payload(&received.data),
        "without the keys the block stays as received"
    );
    bpa.shutdown().await;
}

// A block that fails is discarded with every security block associated with
// it (RFC 9172 §5.1.1): the shared encrypted BIB goes whole, so nothing is
// encrypted again, and the other block keeps its ciphertext.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_discards_an_undecryptable_hop_count_with_its_encrypted_bib() {
    let (inbound, hop_count, partner, sign_key, enc_key) =
        with_hop_count_signed_with(Type::Unrecognised(199));
    let received = parse(inbound.clone()).unwrap();
    let bib = *received
        .bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::BlockIntegrity)
        .expect("one encrypted BIB covers both blocks")
        .0;
    let last = usize::try_from(received.bundle.blocks[&hop_count].payload_range().end).unwrap() - 1;
    let mut tampered = inbound.to_vec();
    tampered[last] ^= 0x01;

    let (bpa, saved_rx, _) =
        keyed_node_receiving(vec![sign_key, enc_key], None, Bytes::from(tampered)).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&hop_count) && !stored.bundle.blocks.contains_key(&bib),
        "the Hop Count is discarded with its BIB"
    );
    assert_eq!(
        stored.bundle.blocks[&partner].payload(&stored.data),
        received.bundle.blocks[&partner].payload(&received.data),
        "the other block keeps its ciphertext"
    );
    bpa.shutdown().await;
}

// A Hop Count with an operation in a security context this node does not
// support is not its to accept: the relay stores it with that operation,
// which it has not checked.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_leaves_a_hop_count_under_an_unsupported_bib() {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let (built, data) = Builder::new(source.clone(), REMOTE.parse().unwrap())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 1,
        })
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let hop_count = *built
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::HopCount)
        .expect("the Hop Count is present")
        .0;
    let inbound = splice_unrecognised_security_block(&data, 11, 9, hop_count, 0);

    let (bpa, saved_rx, _) = keyed_node_receiving(Vec::new(), None, inbound).await;

    let stored = stored_from(&saved_rx, &source).await;
    assert_eq!(
        stored.bundle.blocks[&hop_count].bib,
        BibCoverage::Some(9),
        "the unsupported operation stays"
    );
    bpa.shutdown().await;
}

// The bundle's destination is the acceptor of every security operation in
// it (RFC 9172 §1.4), even with no Classifier and the local service not yet
// registered.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_local_destination_accepts_every_operation() {
    let (inbound, block, keys) = with_protected_block(LOCAL, BlockFlags::default(), true, false);

    let (bpa, saved_rx, _) = keyed_node_receiving(keys, None, inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        stored.bundle.blocks.values().all(|b| b.bcb.is_none()
            && b.bib == BibCoverage::None
            && !matches!(b.block_type, Type::BlockIntegrity | Type::BlockSecurity)),
        "every operation is accepted"
    );
    assert_eq!(
        stored.bundle.blocks[&block].payload(&stored.data),
        Some(b"announced".as_slice())
    );
    bpa.shutdown().await;
}

// A block whose encrypted BIB also covers the payload goes with the payload's
// BCB, all or none (RFC 9172 §3.9), and the BIB's operation on it is checked
// over its plaintext.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_local_destination_accepts_a_block_tied_to_the_payload() {
    for segments in [1, 3] {
        let (inbound, block, keys) = with_protected_block(LOCAL, BlockFlags::default(), true, true);

        let (bpa, saved_rx, _, _) = keyed_node_receiving_in(keys, None, inbound, segments).await;

        let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
        assert!(
            stored.bcbs.is_empty() && stored.bibs.is_empty(),
            "{segments} segments: every operation is accepted"
        );
        assert_eq!(
            stored.bundle.blocks[&block].payload(&stored.data),
            Some(b"announced".as_slice()),
            "{segments} segments"
        );
        assert_eq!(
            stored.bundle.blocks[&1].payload(&stored.data),
            Some(b"payload".as_slice()),
            "{segments} segments"
        );
        bpa.shutdown().await;
    }
}

// A block tied to the payload whose BIB operation fails at the destination
// is a failed security operation on it: its flags discard it, the payload
// still accepted, or delete the bundle, which nothing then stores.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_local_destination_checks_a_block_tied_to_the_payload() {
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    for segments in [1, 3] {
        let (inbound, block, keys) =
            protected_block(LOCAL, BlockFlags::default(), true, true, true);
        let (bpa, saved_rx, _, _) = keyed_node_receiving_in(keys, None, inbound, segments).await;
        let stored = stored_from(&saved_rx, &source).await;
        assert!(
            !stored.bundle.blocks.contains_key(&block),
            "{segments} segments: the block is discarded"
        );
        assert!(
            stored.bcbs.is_empty() && stored.bibs.is_empty(),
            "{segments} segments: with its operations"
        );
        assert_eq!(
            stored.bundle.blocks[&1].payload(&stored.data),
            Some(b"payload".as_slice()),
            "{segments} segments"
        );
        bpa.shutdown().await;

        let flags = BlockFlags {
            delete_bundle_on_failure: true,
            ..BlockFlags::default()
        };
        let (inbound, _, keys) = protected_block(LOCAL, flags, true, true, true);
        let (bpa, saved_rx, deleted_rx, _) =
            keyed_node_receiving_in(keys, None, inbound, segments).await;
        bpa.shutdown().await;
        assert!(
            nothing_left_from(&saved_rx, &deleted_rx, &source),
            "{segments} segments: the bundle is deleted"
        );
    }
}

// A bundle from node 1's peer whose source signed its primary block, and the
// payload too where `with_payload`, under a scope including the primary
// block: the bundle and the signing key.
#[cfg(feature = "rfc9173")]
fn with_signed_primary(with_payload: bool) -> (Bytes, Key) {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let (built, data) = Builder::new(source.clone(), "ipn:0.3.99".parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let (sign_key, _) = generated_keys();
    let mut signing = Signer::new(&built, &data);
    signing
        .sign_block(
            0,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            source.clone(),
            &sign_key,
        )
        .expect("sign the primary block");
    if with_payload {
        signing
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(ScopeFlags::default()),
                source,
                &sign_key,
            )
            .expect("sign the payload");
    }
    (
        Bytes::from(signing.rebuild().expect("rebuild signed")),
        sign_key,
    )
}

// The primary is stored as received (RFC 9171 §4.3.1), its CRC in place, so
// an operation that keeps the primary in its scope, as the payload's BIB does
// under RFC 9173's default scope, still verifies.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_primary_blocks_bib_is_removed_leaving_the_primary_as_received() {
    for with_payload in [false, true] {
        let (inbound, key) = with_signed_primary(with_payload);
        let received = parse(inbound.clone()).expect("the inbound bundle parses");
        let (bpa, saved_rx, _) =
            keyed_node_receiving(vec![key.clone()], accepting(&[Type::Primary]), inbound).await;
        let stored = stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
        assert_eq!(
            stored.bundle.blocks[&0].bib,
            BibCoverage::None,
            "the primary block's BIB is removed (payload signed: {with_payload})"
        );
        assert_ne!(stored.bundle.primary.crc_type, CrcType::None);
        assert_eq!(
            stored.bundle.blocks[&0].payload(&stored.data),
            received.bundle.blocks[&0].payload(&received.data),
            "the primary is stored as received (payload signed: {with_payload})"
        );
        let payload_signed = matches!(stored.bundle.blocks[&1].bib, BibCoverage::Some(_));
        assert_eq!(payload_signed, with_payload);
        common::verify_all_bibs(&stored.data, &KeySet::new(vec![key]))
            .expect("every remaining BIB verifies over the stored primary");
        bpa.shutdown().await;
    }
}

// Without the key, a BIB on the primary block is a verifier's skip, but an
// announced one is a failed acceptance; the primary block has no flags and
// the bundle cannot lose it, so the bundle is deleted.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_announced_primary_block_without_its_key_deletes_the_bundle() {
    let (inbound, _) = with_signed_primary(false);
    let (bpa, saved_rx, _) = keyed_node_receiving(Vec::new(), None, inbound.clone()).await;
    stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
    bpa.shutdown().await;

    let (bpa, saved_rx, sent_rx) =
        keyed_node_receiving(Vec::new(), accepting(&[Type::Primary]), inbound).await;
    // Event-driven wait; the timeout only bounds a regression.
    let sent = tokio::time::timeout(tokio::time::Duration::from_secs(5), sent_rx.recv_async())
        .await
        .expect("timeout waiting for the deletion report")
        .expect("channel closed");
    let report = parse(sent).expect("the report parses");
    let body = report.bundle.blocks[&1]
        .payload(&report.data)
        .expect("the report's payload is resident");
    let AdministrativeRecord::BundleStatusReport(status) =
        hardy_cbor::decode::parse(body).expect("the payload is an admin record");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    // The completed shutdown is the barrier: of what the node stored, only
    // its own report remains, never the deleted bundle.
    bpa.shutdown().await;
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    assert!(
        saved_rx.try_iter().all(|data| parse(data)
            .expect("a stored bundle parses")
            .bundle
            .primary
            .id
            .source
            != source),
        "the deleted bundle is never stored"
    );
}

// A block the admission checks schedule for §E removal, an unrecognised block
// flagged `delete_block_on_failure`, leaves the bundle before it is first
// stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_removal_leaves_before_storage() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let (saved, saved_rx) = SavedBundles::new();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .bundle_storage(saved)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    // A bundle to the remote node carrying an unrecognised block flagged
    // `delete_block_on_failure`.
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let dest: Eid = "ipn:0.2.99".parse().unwrap();
    let inbound = with_unknown_deletable_block(&build_bundle(&source, &dest, b"payload"));

    // The crafted bundle really carries the unrecognised block as it arrives.
    let Parsed { bundle: pre, .. } = parse(inbound.clone()).expect("crafted bundle parses");
    assert!(
        pre.blocks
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
        cla::Acceptance::Accepted,
        "an unknown deletable block is accepted, not refused"
    );

    let stored = stored_from(&saved_rx, &source).await;
    assert!(
        stored
            .bundle
            .blocks
            .values()
            .all(|b| b.block_type != Type::Unrecognised(999)),
        "the scheduled removal is applied before the bundle is stored"
    );
    assert!(
        stored.bundle.blocks.contains_key(&1),
        "the payload survives"
    );

    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("timeout waiting for the forwarded bundle")
    .expect("channel closed");

    let Parsed { bundle: fwd, .. } = parse(forwarded).expect("forwarded bundle parses");
    assert!(
        fwd.blocks
            .values()
            .all(|b| b.block_type != Type::Unrecognised(999)),
        "the transmitted bundle does not carry it"
    );
    assert!(fwd.blocks.contains_key(&1), "the payload survives");

    bpa.shutdown().await;
}

// A low-level (raw-bundle) service that captures each delivered bundle's
// wire bytes.
struct CapturingService {
    sink: hardy_async::sync::spin::Once<Box<dyn services::ServiceSink>>,
    delivered_tx: flume::Sender<Bytes>,
}

impl CapturingService {
    fn new() -> (Arc<Self>, flume::Receiver<Bytes>) {
        let (delivered_tx, rx) = flume::unbounded();
        (
            Arc::new(Self {
                sink: hardy_async::sync::spin::Once::new(),
                delivered_tx,
            }),
            rx,
        )
    }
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
        _expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        let data = buffer_stream(stream, total_len).await?;
        let _ = self.delivered_tx.send(data);
        Ok(())
    }
    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
    }
}

// Once the scheduled removal is applied, the record's block map is the
// rebuilt one, matching the stored bytes. Nothing can forward the bundle, so
// it stays stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_removal_leaves_the_record_describing_the_stored_bundle() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let (saved, saved_rx) = SavedBundles::new();
    let records = Arc::new(MetadataMemStorage::new(None));
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .bundle_storage(saved)
        .metadata_storage(records.clone())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let dest: Eid = "ipn:0.2.99".parse().unwrap();
    let inbound = with_unknown_deletable_block(&build_bundle(&source, &dest, b"payload"));
    let id = parse(inbound.clone())
        .expect("crafted bundle parses")
        .bundle
        .primary
        .id;
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut inbound.clone())
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let stored = stored_from(&saved_rx, &source).await;
    let record = records
        .get(&id)
        .await
        .unwrap()
        .expect("the unforwardable bundle stays stored");
    assert!(
        record
            .bpv7
            .blocks
            .values()
            .all(|b| b.block_type != Type::Unrecognised(999)),
        "the record's block map is the rebuilt one"
    );
    assert_eq!(
        record.bpv7.blocks[&1].extent, stored.bundle.blocks[&1].extent,
        "the record locates the payload where the stored bytes hold it"
    );

    bpa.shutdown().await;
}

// The deliver-side twin of `scheduled_removal_leaves_before_storage`: a
// bundle addressed to a local raw-bundle service, carrying an unrecognised
// `delete_block_on_failure` block, is delivered without that block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_removal_is_absent_at_delivery() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (svc, delivered_rx) = CapturingService::new();
    let endpoint = bpa.register_service(Service::Ipn(7), svc).await.unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    // A bundle to the local service, carrying an unrecognised block (type
    // 999, block 2) flagged `delete_block_on_failure`.
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let base = build_bundle(&source, &endpoint, b"payload");
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64);
        a.emit(&2u64);
        a.emit(&0x10u64); // delete_block_on_failure
        a.emit(&0u64);
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
    });
    let (_, primary_len) = skip_value(&base[1..], 16).expect("skip primary");
    let insert = 1 + primary_len;
    let mut modified = Vec::with_capacity(base.len() + unknown.len());
    modified.extend_from_slice(&base[..insert]);
    modified.extend_from_slice(&unknown);
    modified.extend_from_slice(&base[insert..]);
    let inbound = Bytes::from(modified);

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut inbound.clone())
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let delivered = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        delivered_rx.recv_async(),
    )
    .await
    .expect("timeout waiting for the delivered bundle")
    .expect("channel closed");

    let Parsed { bundle: del, .. } = parse(delivered).expect("delivered bundle parses");
    assert!(
        del.blocks
            .values()
            .all(|b| b.block_type != Type::Unrecognised(999)),
        "the deferred removal is applied at the deliver door"
    );
    assert!(del.blocks.contains_key(&1), "the payload survives");

    bpa.shutdown().await;
}

// Splices an unrecognised block (type 999, block 2) flagged
// `delete_block_on_failure` between `base`'s primary and its first
// canonical block: the ingress gate schedules it for removal.
fn with_deletable_unknown(base: &Bytes) -> Bytes {
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64); // unrecognised block type
        a.emit(&2u64); // block number
        a.emit(&0x10u64); // flags: delete_block_on_failure
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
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

/// Records whether it was handed a block scheduled for removal (type 999),
/// then inserts a block of its own, which the editor numbers from the lowest
/// free block number — the removed block's, when the removal came first.
struct ScheduledBlockObserver {
    saw_scheduled: Arc<AtomicBool>,
}

impl Rewriter for ScheduledBlockObserver {
    fn rewrite(&self, ctx: &mut RewriteContext<'_, '_>) {
        if ctx
            .bundle()
            .blocks
            .values()
            .any(|b| b.block_type == Type::Unrecognised(999))
        {
            self.saw_scheduled.store(true, Ordering::SeqCst);
        }
        // A refusal is a no-match, never a panic (a panicking filter aborts
        // the node); `assert_insert_survives` catches a refused insert.
        let _ = ctx.editor().insert(
            INSERTED,
            BlockFlags::default(),
            CrcType::None,
            emit(&42u64).0.into(),
        );
    }
}

// The bundle carries the Rewriter's insert and not the scheduled block.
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

/// The scheduled removals, applied before the bundle is stored, precede the
/// Egress chain: a Rewriter never sees a block scheduled for removal, and
/// the block it inserts travels, where a removal applied after it could
/// delete an insert that took the removed block's number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_removal_precedes_the_egress_rewriters() {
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
        cla::Acceptance::Accepted
    );

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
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

/// The Deliver twin: the scheduled removals, applied before the bundle is
/// stored, precede the Deliver chain, so a Deliver Rewriter never sees a
/// block scheduled for removal, and the raw-bundle service receives its
/// insert.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_removal_precedes_the_deliver_chain() {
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

    let (svc, delivered_rx) = CapturingService::new();
    let endpoint = bpa.register_service(Service::Ipn(7), svc).await.unwrap();
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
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
        cla::Acceptance::Accepted
    );

    // Event-driven wait; the timeout only bounds a regression.
    let delivered = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        delivered_rx.recv_async(),
    )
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

// INT-BPA-02: echo round trip.

/// A bundle dispatched via CLA to the echo service is reflected back
/// and forwarded out via the CLA with source/destination swapped.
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
    bpa.register_service(Service::Ipn(7), echo).await.unwrap();

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
        cla::Acceptance::Accepted
    );

    // The echo service should reflect the bundle back:
    // source=ipn:0.1.7 (echo), dest=ipn:0.2.1 (remote)
    // BPA routes to CLA peer (ipn:0.2.*)
    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for echo reply")
    .expect("Channel closed");

    // The reply is parsed structurally, with no keys.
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

// INT-BPA-12: Streamed service originate.

// Registers a service and a CLA peer; the returned BPA, service, forwarded
// channel and service EID drive `ServiceSink::send` with multi-segment
// streams.
async fn streamed_originate_setup() -> (Bpa, Arc<EchoService>, flume::Receiver<Bytes>, Eid) {
    streamed_originate_setup_with(None).await
}

// As `streamed_originate_setup`, storing bundles in `bundles` when given.
async fn streamed_originate_setup_with(
    bundles: Option<Arc<dyn BundleStorage>>,
) -> (Bpa, Arc<EchoService>, flume::Receiver<Bytes>, Eid) {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let mut builder = Bpa::builder().node_ids(node_ids);
    if let Some(bundles) = bundles {
        builder = builder.bundle_storage(bundles);
    }
    let bpa = builder.build().await.unwrap();
    bpa.start(false).await;

    // The service only captures its sink; the test drives the sink itself.
    let svc = EchoService::new();
    bpa.register_service(Service::Ipn(7), svc.clone())
        .await
        .unwrap();

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    (bpa, svc, forwarded_rx, "ipn:0.1.7".parse().unwrap())
}

/// A bundle streamed through `ServiceSink::send` in several segments
/// originates identically to a whole-buffer `send`: the returned id matches
/// the built bundle, and the bundle is forwarded to the CLA peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_originate_forwards() {
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup().await;

    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&source_eid, &dest, b"streamed-originate");

    // Two `Next` segments and a `Final`; the channel is sized to hold them
    // all so the producer side completes before the sink pulls.
    let third = data.len() / 3;
    let (tx, mut rx) = hardy_async::channel::bounded(4);
    tx.send(Segment::Next(data.slice(..third))).await.unwrap();
    tx.send(Segment::Next(data.slice(third..2 * third)))
        .await
        .unwrap();
    tx.send(Segment::Final(data.slice(2 * third..)))
        .await
        .unwrap();
    drop(tx);

    let id = svc
        .sink
        .get()
        .unwrap()
        .send(&mut rx)
        .await
        .expect("streamed send failed");
    assert_eq!(id.source, source_eid);

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for forwarded bundle")
    .expect("Channel closed");

    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id, id);
    assert_eq!(parsed.bundle.primary.destination, dest);

    bpa.shutdown().await;
}

/// Dropping the producer before `Final` cancels the send: the caller gets
/// `StreamCancelled` and nothing enters custody (nothing is forwarded).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_cancel_stores_nothing() {
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup().await;

    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&source_eid, &dest, b"cancelled");

    let (tx, mut rx) = hardy_async::channel::bounded(4);
    tx.send(Segment::Next(data.slice(..data.len() / 2)))
        .await
        .unwrap();
    drop(tx); // no Final — the producer aborts

    let result = svc.sink.get().unwrap().send(&mut rx).await;
    assert!(matches!(
        result,
        Err(hardy_bpa::services::Error::StreamCancelled)
    ));

    // Nothing was originated: no forward may arrive.
    assert!(
        // Event-driven wait; the timeout only bounds a regression.
        tokio::time::timeout(
            tokio::time::Duration::from_millis(500),
            forwarded_rx.recv_async(),
        )
        .await
        .is_err(),
        "cancelled stream must not originate a bundle"
    );

    bpa.shutdown().await;
}

/// Unregistering a service wakes its in-flight sends immediately: a consumer
/// parked behind a stalled producer fails with `StreamCancelled` the moment
/// the registration dies, without waiting for the producer's next segment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_unregister_cancels_parked_send() {
    let (bpa, svc, _forwarded_rx, source_eid) = streamed_originate_setup().await;

    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&source_eid, &dest, b"parked");

    // One segment then a stall — the sender stays alive throughout, so only
    // registration teardown can end the stream.
    let (tx, mut rx) = hardy_async::channel::bounded(2);
    hardy_async::channel::Sender::send(&tx, Segment::Next(data.slice(..data.len() / 2)))
        .await
        .unwrap();

    let parked = {
        let svc = svc.clone();
        tokio::spawn(async move { svc.sink.get().unwrap().send(&mut rx).await })
    };

    // The consumer enters the stream and parks on the second pull.
    // Known test-guide deviation (timed quiesce), tracked by the pipeline
    // de-flake pass in `bpa/docs/TODO.md`.
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    svc.sink.get().unwrap().unregister().await;

    let result = tokio::time::timeout(tokio::time::Duration::from_secs(5), parked)
        .await
        .expect("parked send was not woken by unregistration")
        .expect("task panicked");
    assert!(matches!(
        result,
        Err(hardy_bpa::services::Error::StreamCancelled)
    ));
    drop(tx);

    bpa.shutdown().await;
}

/// The raw service door carries a bundle as its service built it: a block
/// CLA ingress would remove is the receiving nodes' to handle by its flags,
/// so it is stored and forwarded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originate_raw_carries_the_bundle_as_built() {
    let (saved, saved_rx) = SavedBundles::new();
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup_with(Some(saved)).await;

    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    let data = with_unknown_deletable_block(&build_bundle(&source_eid, &dest, b"originated"));
    originate_raw(&svc, data)
        .await
        .expect("origination admits the bundle");

    let stored = stored_from(&saved_rx, &source_eid).await;
    assert!(
        stored
            .bundle
            .blocks
            .values()
            .any(|b| b.block_type == Type::Unrecognised(999)),
        "the bundle is stored as built"
    );

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("timeout waiting for the forwarded bundle")
    .expect("channel closed");
    let forwarded = parse(forwarded).expect("the forwarded bundle parses");
    assert!(
        forwarded
            .bundle
            .blocks
            .values()
            .any(|b| b.block_type == Type::Unrecognised(999)),
        "the bundle is forwarded as built"
    );

    bpa.shutdown().await;
}

/// The source-spoof check holds on the streamed path: a bundle whose source
/// is not the registered service endpoint is rejected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_send_rejects_spoofed_source() {
    let (bpa, svc, _forwarded_rx, _source_eid) = streamed_originate_setup().await;

    let spoofed: Eid = "ipn:0.1.99".parse().unwrap();
    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&spoofed, &dest, b"spoofed");

    let (tx, mut rx) = hardy_async::channel::bounded(1);
    tx.send(Segment::Final(data)).await.unwrap();
    drop(tx);

    let result = svc.sink.get().unwrap().send(&mut rx).await;
    assert!(matches!(
        result,
        Err(hardy_bpa::services::Error::InvalidDestination(_))
    ));

    bpa.shutdown().await;
}

// Sends `data` as a raw originate, returning its verdict.
async fn originate_raw(svc: &EchoService, data: Bytes) -> services::Result<Id> {
    let (tx, mut rx) = hardy_async::channel::bounded(1);
    tx.send(Segment::Final(data)).await.unwrap();
    drop(tx);
    svc.sink.get().unwrap().send(&mut rx).await
}

// Sends `data` through the raw service door and returns the bundle the
// CLA forwards: origination admitted it.
async fn originate_raw_and_forward(
    svc: &EchoService,
    forwarded_rx: &flume::Receiver<Bytes>,
    data: Bytes,
) -> Parsed {
    let (tx, mut rx) = hardy_async::channel::bounded(1);
    tx.send(Segment::Final(data)).await.unwrap();
    drop(tx);
    svc.sink
        .get()
        .unwrap()
        .send(&mut rx)
        .await
        .expect("origination admits the bundle");
    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("timeout waiting for the forwarded bundle")
    .expect("channel closed");
    parse(forwarded).expect("the forwarded bundle parses")
}

/// The source's send is a hop: a bundle this node originates leaves with its
/// Hop Count increased by one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originated_bundle_leaves_with_its_hop_count_incremented() {
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup().await;
    let (_, data) = Builder::new(source_eid, "ipn:0.2.1".parse().unwrap())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 0,
        })
        .with_payload(b"originated".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();

    let out = originate_raw_and_forward(&svc, &forwarded_rx, Bytes::from(data)).await;
    let hop_info = out
        .bundle
        .blocks
        .values()
        .find(|b| b.block_type == Type::HopCount)
        .expect("the Hop Count block travels")
        .extract::<HopInfo>(&out.data)
        .expect("the hop count decodes")
        .expect("the hop count is resident");
    assert_eq!(hop_info.count, 1, "the originating node increments");

    bpa.shutdown().await;
}

/// Origination refuses a Hop Count block a BCB covers: this node's egress
/// rewrites the block at once, so no security operation on it could reach
/// its acceptor.
#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_send_refuses_a_protected_hop_count() {
    let (bpa, svc, _forwarded_rx, source_eid) = streamed_originate_setup().await;

    // Immaterial key value: generated per the no-literal-keys rule.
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
    let mut encryptor = Encryptor::new(&built, &data);
    encryptor
        .encrypt_block(
            hop_count,
            EncryptContext::AES_GCM(Default::default()),
            source_eid,
            &key,
        )
        .expect("encrypt the Hop Count block");
    let encrypted = parse(Bytes::from(
        encryptor.rebuild().expect("rebuild the encrypted bundle"),
    ))
    .unwrap();

    assert!(matches!(
        originate_raw(&svc, encrypted.data).await,
        Err(services::Error::ProtectedPerHopBlock(n)) if n == hop_count
    ));

    bpa.shutdown().await;
}

/// Origination refuses a Previous Node block: an originated bundle has no
/// previous node (RFC 9171 §4.4.1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_send_refuses_a_previous_node() {
    let (bpa, svc, _forwarded_rx, source_eid) = streamed_originate_setup().await;

    let (_, data) = Builder::new(source_eid, "ipn:0.2.1".parse().unwrap())
        .add_extension_block(Type::PreviousNode)
        .unwrap()
        .build(emit(&"ipn:0.9.0".parse::<Eid>().unwrap()).0.into())
        .with_payload(b"a previous node".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();

    assert!(matches!(
        originate_raw(&svc, Bytes::from(data)).await,
        Err(services::Error::PreviousNodeBlock)
    ));

    bpa.shutdown().await;
}

// A bundle from `source` to `destination` whose payload `source` signed
// with `key`: the bundle and its BIB's block number.
#[cfg(feature = "rfc9173")]
fn signed_payload_bundle(source: &Eid, destination: &Eid, key: &Key) -> (Bytes, u64) {
    let (built, data) = Builder::new(source.clone(), destination.clone())
        .with_payload(b"signed".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let mut signing = Signer::new(&built, &data);
    signing
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            source.clone(),
            key,
        )
        .expect("sign the payload");
    let signed = parse(Bytes::from(signing.rebuild().expect("rebuild signed"))).unwrap();
    let bib = *signed
        .bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::BlockIntegrity)
        .expect("the signer added a BIB")
        .0;
    (signed.data, bib)
}

/// Origination refuses a bundle addressed to this node that carries a BIB,
/// and stores nothing: the bundle never passes ingress, where its
/// destination would check the BIB. The same bundle for another node
/// originates.
#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_send_refuses_a_bib_for_a_local_destination() {
    let (saved, saved_rx) = SavedBundles::new();
    let (bpa, svc, _forwarded_rx, source_eid) = streamed_originate_setup_with(Some(saved)).await;
    let (sign_key, _) = generated_keys();
    let local: Eid = "ipn:0.1.42".parse().unwrap();
    let remote: Eid = "ipn:0.2.1".parse().unwrap();

    let (data, bib) = signed_payload_bundle(&source_eid, &local, &sign_key);
    assert!(matches!(
        originate_raw(&svc, data).await,
        Err(services::Error::SecurityBlockForLocalDestination(n)) if n == bib
    ));
    let (data, _) = signed_payload_bundle(&source_eid, &remote, &sign_key);
    originate_raw(&svc, data)
        .await
        .expect("a signed bundle for another node originates");

    assert_eq!(
        stored_from(&saved_rx, &source_eid)
            .await
            .bundle
            .primary
            .destination,
        remote,
        "the first bundle stored is the one for another node"
    );
    bpa.shutdown().await;
    assert!(
        saved_rx.try_iter().all(|data| parse(data)
            .expect("a stored bundle parses")
            .bundle
            .primary
            .destination
            != local),
        "the bundle for this node is never stored"
    );
}

/// Origination refuses a bundle for the administrative endpoint whose
/// payload is under a BCB: delivery would drop it still encrypted.
#[cfg(feature = "rfc9173")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_streamed_send_refuses_a_bcb_for_the_administrative_endpoint() {
    let (bpa, svc, _forwarded_rx, source_eid) = streamed_originate_setup().await;
    let (_, enc_key) = generated_keys();
    let (built, data) = Builder::new(source_eid.clone(), "ipn:0.1.0".parse().unwrap())
        .with_payload(b"encrypted".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let mut encrypting = Encryptor::new(&built, &data);
    encrypting
        .encrypt_block(
            1,
            EncryptContext::AES_GCM(ScopeFlags::default()),
            source_eid,
            &enc_key,
        )
        .expect("encrypt the payload");
    let encrypted = parse(Bytes::from(
        encrypting.rebuild().expect("rebuild the encrypted bundle"),
    ))
    .unwrap();
    let bcb = encrypted.bundle.blocks[&1]
        .bcb
        .expect("the payload is encrypted");

    assert!(matches!(
        originate_raw(&svc, encrypted.data).await,
        Err(services::Error::SecurityBlockForLocalDestination(n)) if n == bcb
    ));

    bpa.shutdown().await;
}

// INT-BPA-03: local delivery.

/// A bundle dispatched via CLA addressed to a local application is
/// delivered to that application's on_deliver callback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_delivery() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    // A CLA is needed to dispatch.
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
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
        cla::Acceptance::Accepted
    );

    let (source, payload) =
        // Event-driven wait; the timeout only bounds a regression.
        tokio::time::timeout(tokio::time::Duration::from_secs(5), app_rx.recv_async())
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

// Reception report reason codes (RFC 9172 §7.1).

// Splices a BCB with an unrecognised security context (id 99) targeting the
// payload into `data` as block number 2, flagged must-replicate (required
// for a payload target) and report-on-failure.
fn splice_unrecognised_bcb(data: &[u8]) -> Bytes {
    splice_unrecognised_security_block(data, 12, 2, 1, 0x03)
}

// Splices a security block of type `block_type` (11, a BIB, or 12, a BCB),
// numbered `number`, with an unrecognised security context (id 99), over the
// block numbered `target`, into `data`, with the block flags `flags`.
fn splice_unrecognised_security_block(
    data: &[u8],
    block_type: u64,
    number: u64,
    target: u64,
    flags: u64,
) -> Bytes {
    // ASB CBOR sequence: targets [target], context id 99, context flags 0
    // (no parameters), source EID, then one result list per target.
    let result_val = [0x41u8, 0xAA]; // result value: bytes(0xAA)
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let mut asb = emit(&[target]).0;
    asb.extend(emit(&99u64).0);
    asb.extend(emit(&0u64).0);
    asb.extend(emit(&source).0);
    asb.extend(emit_array(Some(1), |results| {
        results.emit_array(Some(1), |target_results| {
            target_results.emit(&(1u64, Raw(&result_val)));
        });
    }));

    let bcb_block = emit_array(Some(5), |a| {
        a.emit(&block_type);
        a.emit(&number);
        a.emit(&flags);
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&asb));
    });

    assert_eq!(data[0], 0x9F, "Bundle should start with indefinite array");
    let (_, primary_len) = skip_value(&data[1..], 16).expect("Should skip primary block");
    let insert_pos = 1 + primary_len;
    let mut modified = Vec::with_capacity(data.len() + bcb_block.len());
    modified.extend_from_slice(&data[..insert_pos]);
    modified.extend_from_slice(&bcb_block);
    modified.extend_from_slice(&data[insert_pos..]);
    modified.into()
}

// An unsupported operation's flags are its acceptor's, so a relay neither
// acts on them nor reports the operation: the bundle forwards with its BCB
// intact, and the requested reception report carries no reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_leaves_an_unknown_security_operation_unreported() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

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

    // The CLA's peer for ipn:0.2 is the route for both the forwarded bundle
    // and the reception report (report-to defaults to the source).
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    // Inbound transit bundle requesting a reception report.
    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let dest: Eid = "ipn:0.2.99".parse().unwrap();
    let (_, data) = Builder::new(remote_source.clone(), dest.clone())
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
        cla::Acceptance::Accepted
    );

    // Two bundles come back out of the CLA in either order: the reception
    // report (to ipn:0.2.1) and the forwarded original (to ipn:0.2.99).
    let mut report = None;
    let mut original = None;
    for _ in 0..2 {
        // Event-driven wait; the timeout only bounds a regression.
        let forwarded = tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            forwarded_rx.recv_async(),
        )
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

    // The original is forwarded intact, BCB and all: an operation this node
    // cannot understand is left for a downstream security acceptor.
    let original = original.expect("Original bundle should be forwarded");
    assert_eq!(original.bundle.primary.destination, dest);
    assert!(
        original
            .bundle
            .blocks
            .values()
            .any(|b| matches!(b.block_type, Type::BlockSecurity)),
        "Forwarded bundle should still carry the BCB"
    );

    // The reception report goes to the source, and names no operation.
    let report = report.expect("Reception report should be emitted");
    assert_eq!(report.bundle.primary.destination, remote_source);
    let body = report
        .bundle
        .blocks
        .get(&1)
        .expect("Report has a payload block")
        .payload(&report.data)
        .expect("Report payload in bundle");
    let record = hardy_cbor::decode::parse::<AdministrativeRecord>(body)
        .expect("Report payload is an administrative record");
    let AdministrativeRecord::BundleStatusReport(status) = record;
    assert_eq!(status.reason, ReasonCode::NoAdditionalInformation);
    assert!(status.received.is_some(), "Reception assertion present");
    assert_eq!(status.bundle_id.source, remote_source);

    bpa.shutdown().await;
}

// A bundle cannot lose its payload (RFC 9171 §4.1), so a payload under a BCB
// in an unrecognised security context deletes the bundle at its destination,
// "Block unsupported", whatever the payload's flags.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_destination_deletes_a_bundle_whose_payload_it_cannot_accept() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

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
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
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
            cla::ClaAddress::Private("peer".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let (_, data) = Builder::new(remote_source.clone(), "ipn:0.1.99".parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .add_extension_block(Type::Payload)
        .unwrap()
        .with_flags(BlockFlags::default())
        .build(Cow::Borrowed(b"opaque"))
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
        cla::Acceptance::Accepted
    );

    // Event-driven wait; the timeout only bounds a regression.
    let sent = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for the deletion report")
    .expect("Channel closed");
    let report = parse(sent).expect("the report parses");
    let body = report.bundle.blocks[&1]
        .payload(&report.data)
        .expect("the report's payload is resident");
    let AdministrativeRecord::BundleStatusReport(status) =
        hardy_cbor::decode::parse(body).expect("the payload is an admin record");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);
    bpa.shutdown().await;
}

// The destination accepts every operation in the bundle (RFC 9172 §1.4), so
// a BIB in an unrecognised context, flagged `report_on_failure`, reports
// `UnknownSecurityOperation`, and the block it covers is discarded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_destination_reports_an_unknown_security_operation_it_accepts() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

    let node_ids = NodeIds::try_from(
        [NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })]
        .as_slice(),
    )
    .unwrap();
    let (saved, saved_rx) = SavedBundles::new();
    let bpa = Bpa::builder()
        .node_ids(node_ids)
        .bundle_storage(saved)
        .status_reports(true)
        .build()
        .await
        .unwrap();
    bpa.start(false).await;
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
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
            cla::ClaAddress::Private("peer".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    // A bundle for a local service, not yet registered, with an extension
    // block (type 199, block 2) under a BIB (block 3) in context 99, flagged
    // report-on-failure.
    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let (_, data) = Builder::new(remote_source.clone(), "ipn:0.1.99".parse().unwrap())
        .add_extension_block(Type::Unrecognised(199))
        .unwrap()
        .build(b"covered".as_slice().into())
        .with_payload(Cow::Borrowed(b"opaque"))
        .build(CreationTimestamp::now())
        .unwrap();
    let mut inbound = splice_unrecognised_security_block(&data, 11, 3, 2, 0x02);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(Some(&remote_node), None, &mut inbound)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    // Event-driven wait; the timeout only bounds a regression.
    let sent = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for the reception report")
    .expect("Channel closed");
    let report = parse(sent).expect("the report parses");
    let body = report.bundle.blocks[&1]
        .payload(&report.data)
        .expect("the report's payload is resident");
    let AdministrativeRecord::BundleStatusReport(status) =
        hardy_cbor::decode::parse(body).expect("the payload is an admin record");
    assert_eq!(status.reason, ReasonCode::UnknownSecurityOperation);
    assert!(status.deleted.is_none(), "the bundle is kept");

    let stored = stored_from(&saved_rx, &remote_source).await;
    assert!(
        !stored.bundle.blocks.contains_key(&2),
        "the covered block is discarded"
    );
    bpa.shutdown().await;
}

// INT-BPA-12: streamed CLA ingress.

/// A bundle dispatched through `Sink::dispatch` in several segments
/// ingresses identically to the whole-buffer `dispatch`: the reassembled
/// bundle reaches its local application.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_streamed_ingress_delivers() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, b"streamed ingress");

    // Three segments through a bounded channel with a spawned producer, so
    // the pull side is genuinely driving.
    let third = inbound.len() / 3;
    let (tx, mut rx) = hardy_async::channel::bounded(1);
    let segments = vec![
        Segment::Next(inbound.slice(..third)),
        Segment::Next(inbound.slice(third..2 * third)),
        Segment::Final(inbound.slice(2 * third..)),
    ];
    let producer = tokio::spawn(async move {
        for segment in segments {
            hardy_async::channel::Sender::send(&tx, segment)
                .await
                .unwrap();
        }
    });

    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut rx)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    producer.await.unwrap();

    let (source, payload) =
        // Event-driven wait; the timeout only bounds a regression.
        tokio::time::timeout(tokio::time::Duration::from_secs(5), app_rx.recv_async())
            .await
            .expect("Timeout waiting for streamed delivery")
            .expect("Channel closed");
    assert_eq!(source, remote_source);
    assert_eq!(payload.as_ref(), b"streamed ingress");

    bpa.shutdown().await;
}

/// Unregistering a CLA wakes its in-flight streams immediately: a consumer
/// parked behind a stalled producer fails with `StreamCancelled` the moment
/// the registration dies, without waiting for the producer's next segment.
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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    // The sender stays alive, so only registration teardown can end the
    // stream; the segment is a genuine bundle prefix, as the eager ingress
    // parse would reject arbitrary bytes before the consumer parks.
    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, b"parked");
    let (tx, mut rx) = hardy_async::channel::bounded(2);
    hardy_async::channel::Sender::send(&tx, Segment::Next(inbound.slice(..inbound.len() / 2)))
        .await
        .unwrap();

    let parked = {
        let cla = cla.clone();
        tokio::spawn(async move { cla.sink.get().unwrap().dispatch(None, None, &mut rx).await })
    };

    // The consumer enters the stream and parks on the second pull.
    // Known test-guide deviation (timed quiesce), tracked by the pipeline
    // de-flake pass in `bpa/docs/TODO.md`.
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    cla.sink.get().unwrap().unregister().await;

    // The parked pull must fail promptly — the assertion is event-driven;
    // the timeout only bounds a regression. The teardown is reported as the
    // disconnected registration, not a per-bundle refusal.
    let result = tokio::time::timeout(tokio::time::Duration::from_secs(5), parked)
        .await
        .expect("parked stream was not woken by unregistration")
        .expect("task panicked");
    assert!(matches!(result, Err(hardy_bpa::cla::Error::Disconnected)));
    drop(tx);

    bpa.shutdown().await;
}

/// A producer that dies before `Final` is a truncation: the sink refuses
/// acceptance (so a CLA withholds its transfer ack) and nothing is
/// delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_streamed_ingress_truncation_is_refused() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();

    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, b"truncated");

    let (tx, mut rx) = hardy_async::channel::bounded(4);
    hardy_async::channel::Sender::send(&tx, Segment::Next(inbound.slice(..inbound.len() / 2)))
        .await
        .unwrap();
    drop(tx); // no Final

    let result = cla.sink.get().unwrap().dispatch(None, None, &mut rx).await;
    assert!(matches!(result, Ok(cla::Acceptance::Refused)));

    // Known test-guide deviation (quiet-window absence assert), tracked by the
    // pipeline de-flake pass in `bpa/docs/TODO.md`.
    assert!(
        tokio::time::timeout(tokio::time::Duration::from_millis(500), app_rx.recv_async())
            .await
            .is_err(),
        "truncated stream must not deliver"
    );

    bpa.shutdown().await;
}

// A CLA-door node with an application on ipn:0.1.42, for the abandoned
// transfer tests: the BPA, the application's delivery receiver, and the CLA.
async fn abandoned_transfer_setup() -> (
    Bpa,
    Arc<TestApp>,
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

    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    (bpa, app, app_rx, cla)
}

// Sends `segments` (no `Final` among them), drops the producer, and returns
// the sink's verdict.
async fn dispatch_abandoned(cla: &PipelineCla, segments: Vec<Segment>) -> cla::Acceptance {
    let (tx, mut rx) = hardy_async::channel::bounded(segments.len());
    for segment in segments {
        hardy_async::channel::Sender::send(&tx, segment)
            .await
            .unwrap();
    }
    drop(tx); // no Final

    cla.sink
        .get()
        .unwrap()
        .dispatch(None, None, &mut rx)
        .await
        .unwrap()
}

/// A whole bundle sent in `Segment::Next` whose producer then dies before
/// `Final` is an abandoned transfer: the sink refuses it (so a CLA withholds
/// its transfer ack) and nothing is delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_complete_at_head_without_final_is_refused() {
    let (bpa, _app, app_rx, cla) = abandoned_transfer_setup().await;

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, b"abandoned");

    assert_eq!(
        dispatch_abandoned(&cla, vec![Segment::Next(inbound)]).await,
        cla::Acceptance::Refused
    );

    // The completed shutdown is the barrier proving nothing was delivered.
    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "an abandoned transfer must not deliver");
}

/// The same for a bundle segmented past its outer break: the
/// producer dies after the last byte but before `Final`, and the sink refuses
/// the transfer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cla_segmented_without_final_is_refused() {
    let (bpa, _app, app_rx, cla) = abandoned_transfer_setup().await;

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let inbound = build_bundle(&remote_source, &local_dest, &vec![0xA5_u8; 20_000]);

    // Every byte arrives, in 1000-byte `Next` segments, which force `Partial`.
    let segments = inbound
        .chunks(1000)
        .map(|chunk| Segment::Next(Bytes::copy_from_slice(chunk)))
        .collect();
    assert_eq!(
        dispatch_abandoned(&cla, segments).await,
        cla::Acceptance::Refused
    );

    // The completed shutdown is the barrier proving nothing was delivered.
    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "an abandoned transfer must not deliver");
}

// Streamed ingress: a bundle split across segments takes the `Partial` path,
// its payload drained by the `ValidatingReceiver`.

// A `Receiver` that yields a fixed sequence of segments then reports the
// producer is gone — mimics a CLA reassembling a transfer into segments.
struct SegmentReceiver {
    segments: Mutex<VecDeque<cla::Segment>>,
}

impl SegmentReceiver {
    // Splits `data` into `chunk`-byte segments: `Next` for all but the last,
    // which is `Final`.
    fn new(data: &[u8], chunk: usize) -> Self {
        let mut segments = VecDeque::new();
        let mut off = 0;
        while off < data.len() {
            let end = (off + chunk).min(data.len());
            let piece = Bytes::copy_from_slice(&data[off..end]);
            segments.push_back(if end == data.len() {
                cla::Segment::Final(piece)
            } else {
                cla::Segment::Next(piece)
            });
            off = end;
        }
        Self {
            segments: Mutex::new(segments),
        }
    }

    // Segments not yet pulled by the parser. Non-zero after dispatch means the
    // payload tail was never drained.
    fn remaining(&self) -> usize {
        self.segments.lock().unwrap().len()
    }
}

#[async_trait]
impl Receiver<cla::Segment> for SegmentReceiver {
    async fn recv(&mut self) -> Result<cla::Segment, hardy_bpa::stream::RecvError> {
        self.segments
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(hardy_bpa::stream::RecvError)
    }
}

// A segment source that yields a fixed prefix of a bundle's segments and
// then parks forever, so a consumer that returns while it is parked provably
// did not wait for the payload.
struct ParkedReceiver {
    segments: VecDeque<cla::Segment>,
}

impl ParkedReceiver {
    // The first `count` `chunk`-byte segments of `data`, all `Next` — the
    // stream never completes.
    fn new(data: &[u8], chunk: usize, count: usize) -> Self {
        Self {
            segments: data
                .chunks(chunk)
                .take(count)
                .map(|c| cla::Segment::Next(Bytes::copy_from_slice(c)))
                .collect(),
        }
    }
}

#[async_trait]
impl Receiver<cla::Segment> for ParkedReceiver {
    async fn recv(&mut self) -> Result<cla::Segment, hardy_bpa::stream::RecvError> {
        match self.segments.pop_front() {
            Some(seg) => Ok(seg),
            None => futures::future::pending().await,
        }
    }
}

// An inbound bundle with a 20 KB payload, delivered in 1000-byte segments, is
// reassembled and delivered intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn segmented_payload_local_delivery() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let payload = vec![0xA5_u8; 20_000];
    let inbound = build_bundle(&remote_source, &local_dest, &payload);

    // 1000-byte segments force the `Partial` path.
    let mut stream = SegmentReceiver::new(&inbound, 1000);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut stream)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );

    let (source, delivered) =
        // Event-driven wait; the timeout only bounds a regression.
        tokio::time::timeout(tokio::time::Duration::from_secs(5), app_rx.recv_async())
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

// The first copy is committed, and tombstoned once delivered, so the
// replay's duplicate probe fires in the admission checks while its payload
// source is still parked, and the transfer is acked without spooling a byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_arrival_never_awaits_the_payload() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let payload = vec![0xA5_u8; 20_000];
    let inbound = build_bundle(&remote_source, &local_dest, &payload);

    // The original, delivered whole, commits its record and enters its id in
    // the admission checks' recently-committed cache; delivery tombstones the
    // record, but the probe answers from the cached id.
    let mut stream = SegmentReceiver::new(&inbound, 1000);
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut stream)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    // Event-driven wait; the timeout only bounds a regression.
    tokio::time::timeout(tokio::time::Duration::from_secs(5), app_rx.recv_async())
        .await
        .expect("Timeout waiting for first delivery")
        .expect("Channel closed");

    // The replay's payload parks forever, so the admission checks' duplicate
    // probe must settle the transfer without it. The timeout only bounds a
    // regression: a reception that waits for the payload parks forever.
    let mut replay = ParkedReceiver::new(&inbound, 1000, 3);
    let acceptance = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        cla.sink.get().unwrap().dispatch(None, None, &mut replay),
    )
    .await
    .expect("Timeout: the duplicate arrival awaited its parked payload")
    .unwrap();
    assert_eq!(
        acceptance,
        cla::Acceptance::Accepted,
        "a committed duplicate is acked so the peer stops resending"
    );

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "the duplicate must not deliver");
}

// A bundle whose creation time + lifetime is already in the past — expired on
// arrival. Sent in segments, its payload streams as `Partial`.
fn build_expired_bundle(source: &Eid, destination: &Eid, payload: &[u8]) -> Bytes {
    let past = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    let timestamp = CreationTimestamp::from_parts(Some(DtnTime::saturating_from(past)), 1);
    let (_, data) = Builder::new(source.clone(), destination.clone())
        .with_lifetime(Duration::from_secs(60))
        .with_payload(Cow::Borrowed(payload))
        .build(timestamp)
        .expect("Failed to build expired bundle");
    Bytes::from(data)
}

// A bundle carrying a Hop Count block whose count already exceeds its limit.
// Sent in segments, its payload streams as `Partial`.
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

// The RFC 9171 §5.4 early-reject admission checks drop a bundle that fails a
// header-only check before its payload tail is drained, so the CLA never
// spools a gigantic invalid payload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn segmented_admission_drops_before_draining_payload() {
    let node_id = IpnNodeId {
        allocator_id: 0,
        node_number: 1,
    };
    let node_ids = NodeIds::try_from([NodeId::Ipn(node_id)].as_slice()).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;

    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let sink = || cla.sink.get().unwrap();

    let remote_source: Eid = "ipn:0.2.1".parse().unwrap();
    let local_dest: Eid = "ipn:0.1.42".parse().unwrap();
    let payload = vec![0xA5_u8; 20_000];

    // Expired — gated on lifetime; the payload tail must stay un-pulled.
    let expired = build_expired_bundle(&remote_source, &local_dest, &payload);
    let mut stream = SegmentReceiver::new(&expired, 1000);
    assert_eq!(
        sink().dispatch(None, None, &mut stream).await.unwrap(),
        cla::Acceptance::Accepted
    );
    assert!(
        stream.remaining() > 0,
        "expired bundle must be dropped before the payload tail is drained"
    );

    // Hop-exhausted — gated on hop count; same expectation.
    let hopped = build_hop_exhausted_bundle(&remote_source, &local_dest, &payload);
    let mut stream = SegmentReceiver::new(&hopped, 1000);
    assert_eq!(
        sink().dispatch(None, None, &mut stream).await.unwrap(),
        cla::Acceptance::Accepted
    );
    assert!(
        stream.remaining() > 0,
        "hop-exhausted bundle must be dropped before the payload tail is drained"
    );

    // Control: a valid bundle of the same size passes the gate, drains fully,
    // drains fully, and delivers, so the dropped bundles' un-pulled segments
    // are the admission checks at work, not a stalled stream.
    let valid = build_bundle(&remote_source, &local_dest, &payload);
    let mut stream = SegmentReceiver::new(&valid, 1000);
    assert_eq!(
        sink().dispatch(None, None, &mut stream).await.unwrap(),
        cla::Acceptance::Accepted
    );
    assert_eq!(
        stream.remaining(),
        0,
        "a valid bundle drains its whole payload"
    );

    let (_src, delivered) =
        // Event-driven wait; the timeout only bounds a regression.
        tokio::time::timeout(tokio::time::Duration::from_secs(5), app_rx.recv_async())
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

// A hop-exhausted arrival emits the combined RFC 9171 §5.6/§5.10 report, one
// §6.1.1 record; an expired arrival is treated as if it never arrived and
// emits nothing, so that it cannot amplify traffic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_reports_hop_exhaustion_but_not_expiry() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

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

    // A CLA with a peer for the remote node — the route for the reports
    // (report-to defaults to the source).
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let dest: Eid = "ipn:0.2.99".parse().unwrap();
    let report_flags = Flags {
        receipt_report_requested: true,
        delete_report_requested: true,
        ..Default::default()
    };

    // Hop-exhausted, report-requesting transit bundle.
    let (_, data) = Builder::new(remote_source.clone(), dest.clone())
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
        cla::Acceptance::Accepted
    );

    // The single combined status report comes out of the CLA — reception and
    // deletion asserted in one record; the bundle itself must not be
    // forwarded. Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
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
        hardy_cbor::decode::parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, remote_source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::HopLimitExceeded);

    // An already-expired arrival with the same report flags: total silence.
    let past = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    let timestamp = CreationTimestamp::from_parts(Some(DtnTime::saturating_from(past)), 1);
    let (_, data) = Builder::new(remote_source.clone(), dest)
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
        cla::Acceptance::Accepted
    );

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "an expired-at-arrival bundle must produce no reports at all"
    );
}

// A CRC mismatch the drain's `ValidatingReceiver` detects after the header
// pass is reported as an admission drop is (RFC 9171 §5.6, §5.10); the
// transfer is accepted, as resending cannot make the content valid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_failure_reports_reception_then_deletion() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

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

    // A CLA with a peer for the remote node — the route for the reports
    // (report-to defaults to the source).
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let dest: Eid = "ipn:0.2.99".parse().unwrap();

    // A bundle fed in CLA-sized chunks: its payload block is incomplete when
    // its header parses, so the bundle takes the `Partial` route and the
    // payload streams through the validating drain. One
    // corrupt byte deep in the payload body fails the payload CRC there —
    // after the header pass admitted the bundle.
    let (_, data) = Builder::new(remote_source.clone(), dest)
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
        cla::Acceptance::Accepted,
        "a complete-but-corrupt transfer is accepted and terminated, never refused"
    );

    // The single combined status report comes out of the CLA — reception and
    // deletion asserted in one record; the bundle itself must not be
    // forwarded. Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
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
        hardy_cbor::decode::parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, remote_source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnintelligible);

    // The completed shutdown is the barrier proving nothing else left the
    // node — one report bundle, and never the rejected bundle itself.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
}

// A keyed header-pass failure with a recoverable bundle id — here an
// unrecognised extension block flagged `delete_bundle_on_failure`, fatal at
// the §A classify — is reported exactly like a gate or drain drop: one
// status report asserting both reception and deletion, citing
// `BlockUnsupported` (§5.6 Step 4's delete-bundle case). The transfer is
// accepted: the content cannot become valid by resending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn header_failure_reports_reception_then_deletion() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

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

    // A CLA with a peer for the remote node — the route for the reports
    // (report-to defaults to the source).
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let dest: Eid = "ipn:0.2.99".parse().unwrap();

    // A report-requesting bundle carrying an unrecognised block (type 999,
    // block 2) flagged `delete_bundle_on_failure`, spliced between the
    // primary and the payload.
    let (_, data) = Builder::new(remote_source.clone(), dest)
        .with_flags(Flags {
            receipt_report_requested: true,
            delete_report_requested: true,
            ..Default::default()
        })
        .with_payload(Cow::Borrowed(b"opaque"))
        .build(CreationTimestamp::now())
        .unwrap();
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64); // unrecognised block type
        a.emit(&2u64); // block number
        a.emit(&0x04u64); // flags: delete_bundle_on_failure
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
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
        cla::Acceptance::Accepted,
        "a complete-but-unsupported bundle is accepted and terminated, never refused"
    );

    // The single combined status report comes out of the CLA — reception and
    // deletion asserted in one record; the bundle itself must not be
    // forwarded. Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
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
        hardy_cbor::decode::parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, remote_source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    // The completed shutdown is the barrier proving nothing else left the
    // node — one report bundle, and never the rejected bundle itself.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
}

// RFC 9171 §5.6 Step 4 reports, then deletes: the reception report carries
// no deletion assertion, none being requested, and the deletion shows as the
// bundle never leaving the node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step4_block_flag_report_survives_delete_bundle() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let dest: Eid = "ipn:0.2.99".parse().unwrap();

    // No bundle-level report flags; unrecognised block (type 999, block 2)
    // flagged report_on_failure and delete_bundle_on_failure, spliced after
    // the primary.
    let base = build_bundle(&remote_source, &dest, b"payload");
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64); // unrecognised block type
        a.emit(&2u64); // block number
        a.emit(&0x06u64); // flags: report_on_failure | delete_bundle_on_failure
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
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
        cla::Acceptance::Accepted,
        "a complete-but-unsupported bundle is accepted and terminated, never refused"
    );

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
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
        hardy_cbor::decode::parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, remote_source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_none(), "no deletion report was requested");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    // The completed shutdown is the barrier proving nothing else left.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
}

// A rejected bundle that requested only reception reporting (no deletion
// reports) still carries the §5.6 Step-4 facts on its reception-only status
// report: an unrecognised `report_on_failure` block sets the reception
// reason to `BlockUnsupported`, and a hop-exhausted gate drop must not
// squash it to `NoAdditionalInformation` — with no deletion asserted, the
// record's one reason slot belongs to the reception assertion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reception_only_reject_carries_step4_reason() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let dest: Eid = "ipn:0.2.99".parse().unwrap();

    // Hop-exhausted, reception-report-only bundle carrying an unrecognised
    // block (type 999, block 3 — the builder's Hop Count block takes 2)
    // flagged `report_on_failure`.
    let (_, data) = Builder::new(remote_source.clone(), dest)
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
        a.emit(&999u64); // unrecognised block type
        a.emit(&3u64); // block number
        a.emit(&0x02u64); // flags: report_on_failure
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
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
        cla::Acceptance::Accepted
    );

    // One reception-only report: received asserted with the Step-4 reason,
    // no deletion asserted (deletion reports were not requested).
    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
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
        hardy_cbor::decode::parse(body).expect("report payload is an admin record");
    assert!(status.received.is_some(), "reception asserted");
    assert!(
        status.deleted.is_none(),
        "no deletion asserted without the request flag"
    );
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    // The completed shutdown is the barrier proving nothing else left the
    // node — one report bundle, and never the rejected bundle itself.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one report leaves the node"
    );
}

// RFC 9171 §5.6 Step 4: an unrecognised block's `report_on_failure` flag is
// itself the request for a reception report, even when the bundle requests
// no status reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step4_block_flag_alone_forces_reception_report() {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let dest: Eid = "ipn:0.2.99".parse().unwrap();

    // No bundle-level report flags at all; unrecognised block (type 999,
    // block 2) flagged `report_on_failure`, spliced after the primary.
    let base = build_bundle(&remote_source, &dest, b"payload");
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64); // unrecognised block type
        a.emit(&2u64); // block number
        a.emit(&0x02u64); // flags: report_on_failure
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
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
        cla::Acceptance::Accepted
    );

    // Two bundles leave the node in either order: the forced reception
    // report (to the source) and the forwarded original.
    let mut report = None;
    let mut original = None;
    for _ in 0..2 {
        // Event-driven wait; the timeout only bounds a regression.
        let forwarded = tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            forwarded_rx.recv_async(),
        )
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

    // The original forwards intact — a report flag never removes the block.
    let original = original.expect("original bundle forwarded");
    assert!(
        original
            .bundle
            .blocks
            .values()
            .any(|b| b.block_type == Type::Unrecognised(999)),
        "the unrecognised block is forwarded unchanged"
    );

    // The report asserts reception only, citing the Step-4 reason.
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
        hardy_cbor::decode::parse(body).expect("report payload is an admin record");
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_none(), "nothing was deleted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);

    bpa.shutdown().await;
}

// A forced report to `dtn:none` is never sent. A bundle with no
// bundle-level report flags may lawfully carry a null report-to; only the
// RFC 9171 §4.2.3 flag combinations are parse-rejected.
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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let dest: Eid = "ipn:0.2.99".parse().unwrap();

    let (_, data) = Builder::new(remote_source.clone(), dest.clone())
        .with_report_to("dtn:none".parse().unwrap())
        .with_payload(Cow::Borrowed(b"payload"))
        .build(CreationTimestamp::now())
        .unwrap();
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64); // unrecognised block type
        a.emit(&2u64); // block number
        a.emit(&0x02u64); // flags: report_on_failure
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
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
        cla::Acceptance::Accepted
    );

    // Only the original leaves the node.
    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for the forwarded bundle")
    .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(
        !parsed.bundle.primary.flags.is_admin_record,
        "no report may be addressed to the null endpoint"
    );
    assert_eq!(parsed.bundle.primary.destination, dest);

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "exactly one bundle leaves the node"
    );
}

// A short bundle in a delivered `Final` is accepted and dropped, never
// refused, as a custodial peer would resend the same bytes until they
// expire; its headers parsed, the drop is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_bundle_in_one_final_is_reported() {
    assert_short_final_is_reported(short_bundle(), None).await;
}

// The same short bundle in 1000-byte segments: the header pass reaches
// `Partial` on a `Next`, so the short payload ends in the payload drain's
// `Final`, which reports it the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_bundle_in_segments_is_reported() {
    assert_short_final_is_reported(short_bundle(), Some(1000)).await;
}

// A bundle short by less than one parser chunk, in a single `Final`, is
// reported too: the parser does not wait for bytes that never come.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_final_short_within_one_parser_chunk_is_reported() {
    let full = reporting_bundle(10_000);
    assert_short_final_is_reported(full.slice(..full.len() - 100), None).await;
}

// The same short bytes without their `Final` are an abandoned transfer, not a
// reception: refused, so the peer may resend, and never reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandoned_short_transfer_is_refused_and_unreported() {
    let (bpa, _app, app_rx, cla, forwarded_rx) = short_final_setup().await;
    let segments = short_bundle()
        .chunks(1000)
        .map(|chunk| Segment::Next(Bytes::copy_from_slice(chunk)))
        .collect();
    assert_eq!(
        dispatch_abandoned(&cla, segments).await,
        cla::Acceptance::Refused
    );

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(app_rx.is_empty(), "an abandoned transfer must not deliver");
    assert!(
        forwarded_rx.is_empty(),
        "an abandoned transfer is never reported"
    );
}

// A bundle from the remote source to the local application, requesting
// reception and deletion reports.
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

// A 20 KB-payload reporting bundle cut to 8 KB: the payload's byte-string
// header still declares 20 KB, but the body is short.
fn short_bundle() -> Bytes {
    reporting_bundle(20_000).slice(..8_000)
}

// A node that observes how a short transfer ends: status reports on, the
// local application registered, and a peer for the remote source's node —
// the route for the reports (report-to defaults to the source).
async fn short_final_setup() -> (
    Bpa,
    Arc<TestApp>,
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
    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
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
            cla::ClaAddress::Private("peer".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();
    (bpa, app, app_rx, cla, forwarded_rx)
}

// Dispatches `short` in `chunk`-byte segments ending in a `Final` (a single
// `Final` for `None`), and asserts it is rejected with one report.
async fn assert_short_final_is_reported(short: Bytes, chunk: Option<usize>) {
    let mut stream = SegmentReceiver::new(&short, chunk.unwrap_or(short.len()));
    assert_rejected_with_one_report(&mut stream).await;
}

// Dispatches `stream`, a complete transfer of an invalid bundle from
// ipn:0.2.1, and asserts it is accepted, never delivered, and reported once,
// to its report-to, the source: reception and deletion asserted, the
// deletion citing `BlockUnintelligible`.
async fn assert_rejected_with_one_report(stream: &mut SegmentReceiver) {
    use hardy_bpv7::status_report::{AdministrativeRecord, ReasonCode};

    let (bpa, _app, app_rx, cla, forwarded_rx) = short_final_setup().await;

    // The timeout only bounds a regression: a `Final` handed to the payload
    // drain after the header pass took it would await an exhausted stream.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        cla.sink.get().unwrap().dispatch(None, None, stream),
    )
    .await
    .expect("a complete transfer must not hang the ingress task");
    assert!(
        matches!(result, Ok(cla::Acceptance::Accepted)),
        "an invalid bundle in a complete transfer is accepted and dropped: {result:?}"
    );

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(Duration::from_secs(5), forwarded_rx.recv_async())
        .await
        .expect("Timeout waiting for the status report")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert!(
        parsed.bundle.primary.flags.is_admin_record,
        "only the status report may leave the node"
    );
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    assert_eq!(parsed.bundle.primary.destination, source);
    let body = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("report has a payload block")
        .payload(&parsed.data)
        .expect("report payload in bundle");
    let AdministrativeRecord::BundleStatusReport(status) =
        hardy_cbor::decode::parse(body).expect("report payload is an admin record");
    assert_eq!(status.bundle_id.source, source);
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnintelligible);

    // The completed shutdown is the barrier proving nothing else left the
    // node, and that the bundle was never delivered.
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

// A clockless bundle without the Bundle Age block RFC 9171 §4.4.2 requires
// fails its parse after its primary block, which a CRC protects, has parsed:
// the drop is reported from that primary block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parse_failure_after_a_protected_primary_block_is_reported() {
    let ageless = clockless_ageless_bundle(
        "ipn:0.2.1".parse().unwrap(),
        "ipn:0.1.42".parse().unwrap(),
        Flags {
            receipt_report_requested: true,
            delete_report_requested: true,
            ..Default::default()
        },
    );
    let mut stream = SegmentReceiver::new(&ageless, ageless.len());
    assert_rejected_with_one_report(&mut stream).await;
}

// A Bundle Age block whose data is not an unsigned integer makes the bundle
// malformed (RFC 9171 §5.6 Step 3): its parse fails after its primary block,
// which a CRC protects, and the drop is reported from that primary block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_per_hop_block_under_a_protected_primary_block_is_reported() {
    let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.1.42".parse().unwrap())
        .with_flags(Flags {
            receipt_report_requested: true,
            delete_report_requested: true,
            ..Default::default()
        })
        .add_extension_block(Type::BundleAge)
        .unwrap()
        .build(emit(&String::from("five seconds")).0.into())
        .with_payload(Cow::Borrowed(b"malformed".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let bundle = Bytes::from(data);
    let mut stream = SegmentReceiver::new(&bundle, bundle.len());
    assert_rejected_with_one_report(&mut stream).await;
}

// Splices `block` in between the primary block of `data` and its first
// extension block.
fn insert_after_primary(data: &[u8], block: &[u8]) -> Bytes {
    let (_, primary_len) = skip_value(&data[1..], 16).expect("skip primary");
    let primary_end = 1 + primary_len;
    Bytes::from([&data[..primary_end], block, &data[primary_end..]].concat())
}

// A BCB whose operation set ends short of its block's data is malformed: the
// header pass fails on the segment that carries it, rather than waiting for
// more, and the drop is reported from the primary block, which a CRC protects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bcb_whose_operation_set_ends_short_is_reported() {
    let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.1.42".parse().unwrap())
        .with_flags(Flags {
            receipt_report_requested: true,
            delete_report_requested: true,
            ..Default::default()
        })
        .with_payload(Cow::Borrowed(b"short".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    // The operation set's `82` opens a target array of two, which holds one.
    let bcb = emit_array(Some(5), |a| {
        a.emit(&12u64); // block type: BCB
        a.emit(&2u64); // block number
        a.emit(&0u64); // flags
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0x82, 0x01]));
    });
    let bundle = insert_after_primary(&data, &bcb);
    let mut stream = SegmentReceiver::new(&bundle, bundle.len());
    assert_rejected_with_one_report(&mut stream).await;
}

// A report-requesting bundle from ipn:0.2.1 whose creation time and 60-second
// lifetime put its expiry an hour before it arrives.
fn expired_reporting_builder() -> (Builder<'static>, CreationTimestamp) {
    let past = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    let timestamp = CreationTimestamp::from_parts(Some(DtnTime::saturating_from(past)), 1);
    let builder = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.1.42".parse().unwrap())
        .with_flags(Flags {
            receipt_report_requested: true,
            delete_report_requested: true,
            ..Default::default()
        })
        .with_lifetime(Duration::from_secs(60));
    (builder, timestamp)
}

// Dispatches `stream`, a complete transfer of a bundle already expired on
// arrival that its header pass refuses, and asserts the transfer is accepted
// and no report is made: an expired arrival is treated as never having
// arrived, whatever its header pass found. The node has no route for a
// report, so one would stay in the bundle store, where it is saved before the
// dispatch returns.
async fn assert_dropped_unreported(stream: &mut SegmentReceiver) {
    let bundles = Arc::new(BundleMemStorage::new(None, None));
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
        .bundle_storage(bundles.clone())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    // The timeout only bounds a regression.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        cla.sink.get().unwrap().dispatch(None, None, stream),
    )
    .await
    .expect("a complete transfer must not hang the ingress task");
    assert!(
        matches!(result, Ok(cla::Acceptance::Accepted)),
        "an invalid bundle in a complete transfer is accepted and dropped: {result:?}"
    );
    assert_eq!(
        stored_bundles(&bundles).await,
        0,
        "an expired arrival must produce no report"
    );
    bpa.shutdown().await;
}

// A clocked bundle already expired on arrival goes unreported when a block
// fails to parse after its primary block, which a CRC protects: here a Bundle
// Age whose data is not an unsigned integer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_bundle_with_a_malformed_block_is_unreported() {
    let (builder, timestamp) = expired_reporting_builder();
    let (_, data) = builder
        .add_extension_block(Type::BundleAge)
        .unwrap()
        .build(emit(&String::from("five seconds")).0.into())
        .with_payload(Cow::Borrowed(b"expired".as_slice()))
        .build(timestamp)
        .expect("Failed to build bundle");
    let bundle = Bytes::from(data);
    let mut stream = SegmentReceiver::new(&bundle, bundle.len());
    assert_dropped_unreported(&mut stream).await;
}

// A clocked bundle already expired on arrival goes unreported when the header
// pass refuses it for an unrecognised block flagged to delete the bundle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_bundle_with_an_unsupported_block_is_unreported() {
    let (builder, timestamp) = expired_reporting_builder();
    let (_, data) = builder
        .with_payload(Cow::Borrowed(b"expired".as_slice()))
        .build(timestamp)
        .expect("Failed to build bundle");
    let unknown = emit_array(Some(5), |a| {
        a.emit(&999u64); // unrecognised block type
        a.emit(&2u64); // block number
        a.emit(&0x04u64); // flags: delete_bundle_on_failure
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&[0xDE, 0xAD]));
    });
    let bundle = insert_after_primary(&data, &unknown);
    let mut stream = SegmentReceiver::new(&bundle, bundle.len());
    assert_dropped_unreported(&mut stream).await;
}

// A payload CRC mismatch is reported however the bundle arrives: whole in one
// `Final`, or whole in a `Next` that an empty `Final` closes. The payload tail
// checks the trailer in the buffer as it would in a later segment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_crc_mismatch_is_reported_however_it_arrives() {
    let mut bad = reporting_bundle(1000).to_vec();
    // The last byte of the CRC-32 value: the trailer is `44 c0 c1 c2 c3 FF`.
    let last_crc_byte = bad.len() - 2;
    bad[last_crc_byte] ^= 0xFF;
    let bad = Bytes::from(bad);

    assert_short_final_is_reported(bad.clone(), None).await;

    let mut stream = SegmentReceiver {
        segments: Mutex::new(VecDeque::from([
            cla::Segment::Next(bad),
            cla::Segment::Final(Bytes::new()),
        ])),
    };
    assert_rejected_with_one_report(&mut stream).await;
}

// R-04: the ingress size cap refuses at both of `parse_headers`' enforcement
// points, the accumulated header bytes and the declared size, surfacing
// `Acceptance::Refused` so the CLA withholds the transfer ack.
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

    // Header phase: a cap below the first accumulated segment trips
    // `parse_headers` before the header chain even completes.
    {
        let bpa = Bpa::builder()
            .node_ids(node_ids.clone())
            .max_bundle_size(NonZeroU64::new(256).unwrap())
            .build()
            .await
            .unwrap();
        bpa.start(false).await;
        let (cla, _fwd) = PipelineCla::new();
        bpa.register_cla(
            "test".to_string(),
            cla.clone(),
            None,
            cla::ClaInit::default(),
        )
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
            cla::Acceptance::Refused,
            "header-phase over-cap must be refused"
        );
        bpa.shutdown().await;
    }

    // Declared phase: a cap that admits the header chain but not the declared
    // payload refuses before a payload byte is drained, as the source parks
    // forever. The timeout only bounds a regression.
    {
        let bpa = Bpa::builder()
            .node_ids(node_ids.clone())
            .max_bundle_size(NonZeroU64::new(10_000).unwrap())
            .build()
            .await
            .unwrap();
        bpa.start(false).await;
        let (cla, _fwd) = PipelineCla::new();
        bpa.register_cla(
            "test".to_string(),
            cla.clone(),
            None,
            cla::ClaInit::default(),
        )
        .await
        .unwrap();
        let mut stream = ParkedReceiver::new(&inbound, 1000, 3);
        assert_eq!(
            tokio::time::timeout(
                tokio::time::Duration::from_secs(5),
                cla.sink.get().unwrap().dispatch(None, None, &mut stream)
            )
            .await
            .expect("Timeout: the declared over-cap refusal must not wait for the payload")
            .unwrap(),
            cla::Acceptance::Refused,
            "declared over-cap must be refused pre-drain"
        );
        bpa.shutdown().await;
    }
}

// A payload declaration ending at `u64::MAX` leaves no room for the outer
// break, so the header pass rejects it before pulling a payload byte or
// computing the bundle's length, which would overflow.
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
    let (cla, _fwd) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    // The payload block becomes a CRC-32 header (`86 01 01 04 02 5b` and an
    // 8-byte length) whose extent ends at exactly `u64::MAX`:
    // `block_start + header(14) + len + crc_trailer(5)`.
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
    let len = u64::MAX - block_start - 19;
    let mut crafted = good[..usize::try_from(block_start).unwrap()].to_vec();
    crafted.extend_from_slice(&[0x86, 0x01, 0x01, 0x04, 0x02, 0x5b]);
    crafted.extend_from_slice(&len.to_be_bytes());

    // The headers arrive whole and the source then parks forever, so a door
    // that admitted the declaration would wait on the payload. The timeout
    // only bounds a regression.
    let mut stream = ParkedReceiver::new(&crafted, crafted.len(), 1);
    assert_eq!(
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            cla.sink.get().unwrap().dispatch(None, None, &mut stream)
        )
        .await
        .expect("Timeout: the rejection must not wait for the payload")
        .unwrap(),
        cla::Acceptance::Accepted,
    );

    bpa.shutdown().await;
}

// PERF-01: throughput (REQ-13: >1000 bundles/sec).

/// Measures bundle forwarding throughput through the BPA pipeline.
/// Dispatches bundles via CLA, routes to a peer, signals on the other side.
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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    // Bundles are built ahead so construction stays out of the measurement.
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
            cla::Acceptance::Accepted
        );
        // Event-driven wait; the timeout only bounds a regression.
        tokio::time::timeout(tokio::time::Duration::from_secs(5), arrival_rx.recv_async())
            .await
            .unwrap_or_else(|_| panic!("Timeout waiting for warmup bundle {i}"))
            .unwrap();
    }

    // Measure — serial dispatch+receive to avoid backpressure and duplicate issues.
    // Each bundle is dispatched and received before the next is sent.
    let start = tokio::time::Instant::now();
    let mut last_arrival = start;
    for (i, mut bundle) in test_bundles.into_iter().enumerate() {
        assert_eq!(
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut bundle)
                .await
                .unwrap(),
            cla::Acceptance::Accepted
        );
        last_arrival =
            // Event-driven wait; the timeout only bounds a regression.
            tokio::time::timeout(tokio::time::Duration::from_secs(5), arrival_rx.recv_async())
                .await
                .unwrap_or_else(|_| {
                    panic!("Timeout waiting for throughput bundle {i} (of {count})")
                })
                .unwrap();
    }
    let elapsed = last_arrival - start;

    let bundles_per_sec = count as f64 / elapsed.as_secs_f64();
    eprintln!("Throughput: {count} bundles in {elapsed:.2?} = {bundles_per_sec:.0} bundles/sec",);

    // REQ-13 (>1000 bundles/sec, in memory) is measured by the criterion
    // benchmark, not gated: a wall-clock gate here fails under build load.
    // This test pins that every bundle arrives, and reports the rate.

    // `bpa.shutdown()` is not called: 1000 ForwardPending bundles in metadata
    // make the internal poller re-poll indefinitely during shutdown. The BPA
    // is leaked; the runtime cleans up on test exit.
}

// PERF-LAT-01: forwarding latency.

/// Measures per-bundle forwarding latency through the BPA pipeline.
/// Unidirectional: CLA dispatch → BPA route → CLA forward.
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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    // Bundles are built ahead so construction stays out of the measurement.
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
            cla::Acceptance::Accepted
        );
        // Event-driven wait; the timeout only bounds a regression.
        tokio::time::timeout(tokio::time::Duration::from_secs(5), arrival_rx.recv_async())
            .await
            .unwrap_or_else(|_| panic!("Timeout waiting for warmup bundle {i}"))
            .unwrap();
    }

    // The arrival time is sampled inside `forward`, so a latency is the
    // pipeline's processing time, not the channel wait.
    let mut latencies = Vec::with_capacity(count);

    for (i, mut bundle) in test_bundles.into_iter().enumerate() {
        let dispatched = tokio::time::Instant::now();
        assert_eq!(
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut bundle)
                .await
                .unwrap(),
            cla::Acceptance::Accepted
        );
        let arrived =
            // Event-driven wait; the timeout only bounds a regression.
            tokio::time::timeout(tokio::time::Duration::from_secs(5), arrival_rx.recv_async())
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

    // Dropping the receiver ends any poller's pending `send_async`.
    drop(arrival_rx);
    bpa.shutdown().await;
}

// INT-BPA-06: Egress filter bundle and data consistency.

// The block type the extent-checking Rewriter inserts.
const INSERTED: Type = Type::Unrecognised(200);

/// Records any divergence between the Bundle's block extents and the wire
/// data it is handed alongside, observed through the reader's extent-based
/// block access: a stale block map over the bytes reads back shifted
/// garbage. Then inserts a block, shifting the payload extent the per-hop
/// rewrite works over next.
struct ExtentCheckRewriter {
    mismatch: Arc<Mutex<Option<String>>>,
}

impl Rewriter for ExtentCheckRewriter {
    fn rewrite(&self, ctx: &mut RewriteContext<'_, '_>) {
        let reader = ctx.reader();
        let mut guard = self.mismatch.lock().unwrap();

        // The payload extent must index the bytes.
        match reader.block(1) {
            Some((_, Availability::Available(payload))) if payload.as_ref() == b"Hello remote" => {}
            Some((_, Availability::Available(payload))) => {
                *guard = Some(format!("payload extent skewed: {:?}", payload.as_ref()))
            }
            Some((_, unavailable)) => {
                *guard = Some(format!("payload unavailable: {unavailable:?}"))
            }
            None => *guard = Some("no payload block".to_string()),
        }

        if let Err(e) = ctx.editor().insert(
            INSERTED,
            BlockFlags::default(),
            CrcType::None,
            emit(&42u64).0.into(),
        ) {
            *guard = Some(format!("the insert was refused: {e}"));
        }
    }
}

/// The Egress Rewriters see the stored (bundle, data) pair consistently, and
/// hand the per-hop rewrite a consistent rewritten pair: the transmitted
/// bundle carries the Rewriter's insert, this node's Previous Node and the
/// payload, each decoding from its own extent.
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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    // A locally originated bundle has no Previous Node block, so the per-hop
    // rewrite inserts one after the Rewriter's insert.
    let (app, _app_rx) = TestApp::new();
    let source = bpa
        .register_application(Service::Ipn(42), app.clone())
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

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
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

/// Keys traffic for the unrouted ipn:0.3 node onto ipn:0.2.1 — the
/// SR-shaped per-bundle override, honouring the skip-self discipline by
/// keying only a foreign destination.
struct KeyingClassifier;

impl Classifier for KeyingClassifier {
    fn classify(&self, ctx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let mut delta = MetadataDelta::default();
        if let Eid::Ipn { fqnn, .. } = &ctx.bundle().primary.destination
            && fqnn.node_number == 3
        {
            delta.route_key = Some("ipn:0.2.1".parse().unwrap());
        }
        Verdict::Continue(delta)
    }
}

/// A Classifier-written route_key persists in the record's metadata and
/// drives the RIB lookup: a bundle whose destination has no route forwards
/// via the route for its key. Without the key threading the bundle parks
/// Waiting forever, so the forward event is the proof.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn classifier_route_key_drives_the_lookup() {
    let mut pack = FilterPack::new("test");
    pack.originate_classifier("keyer", KeyingClassifier);
    let bpa = Bpa::builder().add_filters(pack).build().await.unwrap();
    bpa.start(false).await;

    // A peer exists for ipn:0.2 only; ipn:0.3 has no route.
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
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
            cla::ClaAddress::Private("peer".as_bytes().into()),
            &[remote_node],
        )
        .await
        .unwrap();

    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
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

    // Event-driven wait; the timeout only bounds a regression.
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for the keyed bundle to forward")
    .expect("Channel closed");

    bpa.shutdown().await;
}

/// Keys traffic for the unregistered local service ipn:0.1.77 onto
/// ipn:0.2.1: a foreign key for a local destination.
struct LocalKeyingClassifier;

impl Classifier for LocalKeyingClassifier {
    fn classify(&self, ctx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let mut delta = MetadataDelta::default();
        if ctx.bundle().primary.destination == "ipn:0.1.77".parse().unwrap() {
            delta.route_key = Some("ipn:0.2.1".parse().unwrap());
        }
        Verdict::Continue(delta)
    }
}

// A bundle is retained under the inputs its lookup walked: one keyed onto a
// foreign EID waits for a route to its key, not for its destination's
// service.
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
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    // A fresh arrival executes its routing decision before the CLA's
    // dispatch returns, so the bundle has parked once it does: nothing
    // routes its key yet.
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
        cla::Acceptance::Accepted
    );

    // The key's route appears.
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            })],
        )
        .await
        .unwrap();

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout: the keyed bundle must wait for its key's route")
    .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id, bundle.primary.id);

    bpa.shutdown().await;
}

// Failing Application — always returns `Err` from `on_deliver`.

struct FailingApp {
    sink: hardy_async::sync::spin::Once<Box<dyn services::ApplicationSink>>,
    /// Fires once on_deliver completes (after constructing the Err), so a
    /// waiter observes the point at which the dispatcher's Err-handling
    /// branch is about to run rather than the point at which it started.
    completed_tx: flume::Sender<()>,
}

impl FailingApp {
    fn new() -> (Arc<Self>, flume::Receiver<()>) {
        let (tx, rx) = flume::bounded(16);
        (
            Arc::new(Self {
                sink: hardy_async::sync::spin::Once::new(),
                completed_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl services::Application for FailingApp {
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
        let err = services::Error::Internal("test: simulated delivery failure".into());
        let _ = self.completed_tx.send(());
        Err(err)
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
    }
}

// INT-BPA-05: the dispatcher tolerates `on_deliver` returning `Err`.

/// When `on_deliver` returns `Err`, the dispatcher must preserve the bundle
/// as `WaitingForService`, not report it delivered and delete it. Proven
/// end-to-end: after the failing receiver rejects the bundle, a fresh working
/// receiver registered on the same service id must have it re-delivered. A
/// regression to the old drop-on-error behaviour makes the re-delivery time
/// out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatcher_handles_on_deliver_err() {
    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    let (sender, _sender_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(43), sender.clone())
        .await
        .unwrap();

    let (failing, completed_rx) = FailingApp::new();
    let receiver_eid = bpa
        .register_application(Service::Ipn(42), failing.clone())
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

    // The failing receiver rejects the bundle from within `on_deliver`.
    // Event-driven wait; the timeout only bounds a regression.
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        completed_rx.recv_async(),
    )
    .await
    .expect("dispatcher must call on_deliver")
    .unwrap();

    // No quiesce is needed: the failed delivery's retention re-checks the routing
    // snapshot, so the bundle reaches the new receiver whether the retention lands
    // before or after this registration's `WaitingForService` poll.
    failing.sink.get().unwrap().unregister().await;
    let (receiver, received_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), receiver.clone())
        .await
        .unwrap();

    // Event-driven wait; the timeout only bounds a regression.
    let (_source, payload) = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        received_rx.recv_async(),
    )
    .await
    .expect("parked bundle must be re-delivered on re-registration")
    .unwrap();
    assert_eq!(payload, Bytes::from_static(b"payload"));

    bpa.shutdown().await;
}

// A CLA that answers Accepted for the first N offers and Sent afterwards,
// reporting every offered bundle id to the test.
struct DeferringCla {
    sink: hardy_async::sync::spin::Once<Box<dyn cla::Sink>>,
    offers_tx: flume::Sender<Id>,
    remaining_accepts: AtomicUsize,
}

impl DeferringCla {
    fn new(accepts: usize) -> (Arc<Self>, flume::Receiver<Id>) {
        let (tx, rx) = flume::bounded(16);
        (
            Arc::new(Self {
                sink: hardy_async::sync::spin::Once::new(),
                offers_tx: tx,
                remaining_accepts: AtomicUsize::new(accepts),
            }),
            rx,
        )
    }

    fn sink(&self) -> &dyn cla::Sink {
        self.sink.get().unwrap().as_ref()
    }
}

#[async_trait]
impl cla::Cla for DeferringCla {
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
        _total_len: u64,
        _stream: &mut dyn Receiver<cla::Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        let _ = self.offers_tx.send(bundle_id.clone());
        if self
            .remaining_accepts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Ok(cla::ForwardBundleResult::Accepted)
        } else {
            Ok(cla::ForwardBundleResult::Sent)
        }
    }
}

// A BPA with a `DeferringCla` registered and a peer for ipn:0.<node>.
async fn deferring_setup(
    accepts: usize,
    peer_node_number: u32,
) -> (hardy_bpa::bpa::Bpa, Arc<DeferringCla>, flume::Receiver<Id>) {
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
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    cla.sink()
        .add_peer(
            cla::ClaAddress::Private(format!("peer-{peer_node_number}").into_bytes().into()),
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
    // Event-driven wait; the timeout only bounds a regression.
    tokio::time::timeout(tokio::time::Duration::from_secs(5), rx.recv_async())
        .await
        .expect("Timeout waiting for CLA offer")
        .expect("Channel closed")
}

// Known test-guide deviation (quiet-window absence helper), tracked by the
// pipeline de-flake pass in `bpa/docs/TODO.md`.
async fn expect_no_offer(rx: &flume::Receiver<Id>) {
    assert!(
        tokio::time::timeout(tokio::time::Duration::from_secs(1), rx.recv_async())
            .await
            .is_err(),
        "Unexpected CLA offer"
    );
}

// INT-BPA-07: deferred outcome — Failed re-enters dispatch per bundle.

/// A transfer answered `Accepted` whose outcome is reported `Failed` gets a
/// fresh routing decision and is re-offered to the CLA; the bundle is never
/// dropped.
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
        cla::Acceptance::Accepted
    );

    let id = expect_offer(&offers_rx).await;
    cla.sink()
        .transfer_outcome(&id, cla::TransferOutcome::Failed)
        .await
        .unwrap();

    // The failed transfer re-enters dispatch and is re-offered (the route is
    // unchanged); the second offer is answered Sent by the mock.
    let id2 = expect_offer(&offers_rx).await;
    assert_eq!(id, id2, "Re-offer must be the same bundle");

    bpa.shutdown().await;
}

// INT-BPA-08: deferred outcome — Completed resolves the transfer.

/// A transfer answered `Accepted` whose outcome is reported `Completed` is
/// complete: no re-offer, a late duplicate outcome is ignored, and a
/// re-arrival of the same bundle is dropped as a duplicate.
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
        cla::Acceptance::Accepted
    );

    let id = expect_offer(&offers_rx).await;
    cla.sink()
        .transfer_outcome(&id, cla::TransferOutcome::Completed)
        .await
        .unwrap();

    // A late duplicate outcome is ignored, not honoured twice.
    cla.sink()
        .transfer_outcome(&id, cla::TransferOutcome::Failed)
        .await
        .unwrap();
    expect_no_offer(&offers_rx).await;

    // The completed bundle's id was committed: a re-arrival of the same
    // bundle is dropped as a duplicate rather than re-forwarded.
    assert_eq!(
        cla.sink().dispatch(None, None, &mut data).await.unwrap(),
        cla::Acceptance::Accepted
    );
    expect_no_offer(&offers_rx).await;

    bpa.shutdown().await;
}

// INT-BPA-09: deferred outcome — peer removal resolves outcome-unknown.

/// Removing the peer while a transfer awaits its outcome resolves it as
/// outcome-unknown: the bundle returns to Waiting and is re-offered when the
/// peer comes back.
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
        cla::Acceptance::Accepted
    );

    let id = expect_offer(&offers_rx).await;

    let peer_addr = cla::ClaAddress::Private("peer-2".as_bytes().into());
    let peer_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });
    assert!(cla.sink().remove_peer(&peer_addr).await.unwrap());
    assert!(
        cla.sink()
            .add_peer(peer_addr, core::slice::from_ref(&peer_node))
            .await
            .unwrap()
    );

    // The unresolved transfer is back in Waiting after the peer removal, and
    // the re-added peer's route re-dispatches it.
    let id2 = expect_offer(&offers_rx).await;
    assert_eq!(id, id2, "Re-offer must be the same bundle");

    bpa.shutdown().await;
}

// INT-BPA-10: deferred outcome — only the owning CLA may resolve a transfer.

/// An outcome reported by a CLA that does not own the transfer's peer is
/// ignored; the owning CLA's subsequent outcome is still honoured. Outcomes
/// for unknown bundles are ignored without error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_outcome_ignores_wrong_cla() {
    let (bpa, cla_a, offers_a) = deferring_setup(1, 2).await;

    // A second CLA with its own peer on a different node.
    let (cla_b, offers_b) = DeferringCla::new(0);
    bpa.register_cla(
        "deferring-b".to_string(),
        cla_b.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    cla_b
        .sink()
        .add_peer(
            cla::ClaAddress::Private("peer-b".as_bytes().into()),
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
        cla::Acceptance::Accepted
    );

    let id = expect_offer(&offers_a).await;

    // An outcome for a bundle the BPA has never seen is ignored without error.
    let unknown = Id {
        source: "ipn:0.9.9".parse().unwrap(),
        timestamp: CreationTimestamp::now(),
        fragment_info: None,
    };
    cla_b
        .sink()
        .transfer_outcome(&unknown, cla::TransferOutcome::Completed)
        .await
        .unwrap();

    // CLA B does not own the transfer's peer: its outcome is ignored.
    cla_b
        .sink()
        .transfer_outcome(&id, cla::TransferOutcome::Completed)
        .await
        .unwrap();
    expect_no_offer(&offers_a).await;

    // The owning CLA's outcome is still honoured.
    cla_a
        .sink()
        .transfer_outcome(&id, cla::TransferOutcome::Failed)
        .await
        .unwrap();
    let id2 = expect_offer(&offers_a).await;
    assert_eq!(id, id2, "Re-offer must be the same bundle");
    expect_no_offer(&offers_b).await;

    bpa.shutdown().await;
}

// INT-BPA-11, expiry during a CLA-owned transfer, is covered by
// `tests/forward_expiry.rs`.

// A CLA that holds its first forward open until released, then fails it
// synchronously with its `failure`; every later offer is answered Sent, and
// every offer is recorded.
struct BlockingCla {
    sink: hardy_async::sync::spin::Once<Box<dyn cla::Sink>>,
    offered_tx: flume::Sender<Id>,
    release_rx: flume::Receiver<()>,
    first: AtomicBool,
    failure: fn() -> cla::Error,
}

// A synchronous failure that retains the bundle: any error but a cancellation.
fn transfer_failed() -> cla::Error {
    cla::Error::Internal("the transfer failed".into())
}

impl BlockingCla {
    fn new(failure: fn() -> cla::Error) -> (Arc<Self>, flume::Receiver<Id>, flume::Sender<()>) {
        let (offered_tx, offered_rx) = flume::bounded(16);
        let (release_tx, release_rx) = flume::bounded(1);
        (
            Arc::new(Self {
                sink: hardy_async::sync::spin::Once::new(),
                offered_tx,
                release_rx,
                first: AtomicBool::new(true),
                failure,
            }),
            offered_rx,
            release_tx,
        )
    }
}

#[async_trait]
impl cla::Cla for BlockingCla {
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
        _total_len: u64,
        _stream: &mut dyn Receiver<Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        let _ = self.offered_tx.send_async(bundle_id.clone()).await;
        if self.first.swap(false, Ordering::SeqCst) {
            let _ = self.release_rx.recv_async().await;
            return Err((self.failure)());
        }
        Ok(cla::ForwardBundleResult::Sent)
    }
}

/// A route event that lands while a transfer is in flight is not missed:
/// the event's poll cannot see the bundle (claimed ForwardAckPending), but
/// the synchronous failure's park re-checks the routing snapshot captured
/// when the flight began and re-enters dispatch — the only path to the
/// second offer, since no further route events occur.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forward_failure_retention_recheck_redispatches() {
    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    let (cla, offered_rx, release_tx) = BlockingCla::new(transfer_failed);
    bpa.register_cla(
        "blocking".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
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
            cla::ClaAddress::Private("peer-a".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(90), app.clone())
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

    // The transfer is in flight, held open by the CLA...
    // (every timeout below only bounds a regression)
    let offered =
        tokio::time::timeout(tokio::time::Duration::from_secs(5), offered_rx.recv_async())
            .await
            .expect("Timeout waiting for the first offer")
            .unwrap();
    assert_eq!(offered, id);

    // A second peer for the same node appears; its route event polls Waiting
    // bundles and cannot see this one.
    cla.sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("peer-b".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    // The synchronous failure retains the bundle, and the retention detects the
    // mid-flight routing change and re-dispatches.
    release_tx.send(()).expect("CLA gone");
    let offered =
        tokio::time::timeout(tokio::time::Duration::from_secs(5), offered_rx.recv_async())
            .await
            .expect("The park's recheck must re-dispatch the bundle")
            .unwrap();
    assert_eq!(offered, id);

    bpa.shutdown().await;
}

/// A synchronous forward failure must not resurrect a bundle that was
/// resolved while its transfer was in flight: the failure's Waiting park is
/// conditional and loses against the terminal claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forward_failure_never_resurrects_resolved_bundle() {
    assert_failure_never_resurrects(transfer_failed).await;
}

/// A cancelled transfer does not resurrect a bundle that was resolved while
/// it was in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_transfer_never_resurrects_resolved_bundle() {
    assert_failure_never_resurrects(|| cla::Error::StreamCancelled).await;
}

// A started BPA whose blocking CLA holds its first transfer in flight: the
// bundle `id` has been offered, and `release_tx` lets the transfer fail with
// the CLA's failure.
struct InFlight {
    bpa: Bpa,
    metadata_store: Arc<MetadataMemStorage>,
    offered_rx: flume::Receiver<Id>,
    release_tx: flume::Sender<()>,
    id: Id,
}

async fn transfer_in_flight(failure: fn() -> cla::Error) -> InFlight {
    let metadata_store = Arc::new(MetadataMemStorage::new(None));
    let bpa = Bpa::builder()
        .metadata_storage(metadata_store.clone())
        .build()
        .await
        .unwrap();
    bpa.start(false).await;

    let (cla, offered_rx, release_tx) = BlockingCla::new(failure);
    bpa.register_cla(
        "blocking".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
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
            cla::ClaAddress::Private("peer-a".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(91), app.clone())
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

    // the timeout only bounds a regression
    let offered =
        tokio::time::timeout(tokio::time::Duration::from_secs(5), offered_rx.recv_async())
            .await
            .expect("Timeout waiting for the offer")
            .unwrap();
    assert_eq!(offered, id);
    InFlight {
        bpa,
        metadata_store,
        offered_rx,
        release_tx,
        id,
    }
}

async fn assert_failure_never_resurrects(failure: fn() -> cla::Error) {
    let InFlight {
        bpa,
        metadata_store,
        offered_rx,
        release_tx,
        id,
    } = transfer_in_flight(failure).await;

    // The transfer is in flight when the bundle is resolved, exactly as the
    // reaper's terminal claim would leave it (delete wins every race).
    metadata_store.tombstone(&id).await.unwrap();

    // The failure's claim (the retention, or the cancellation's re-claim) must lose
    // against the tombstone. `shutdown` joins the egress pollers and the
    // dispatch pool, so the resolution has fully run when it returns.
    release_tx.send(()).expect("CLA gone");
    bpa.shutdown().await;

    assert!(
        metadata_store.get(&id).await.unwrap().is_none(),
        "a resolved bundle was resurrected by a failed transfer"
    );
    assert!(offered_rx.is_empty(), "a resolved bundle was offered again");
    let (live_tx, live_rx) = hardy_async::channel::bounded(4);
    metadata_store.poll_waiting(&live_tx).await.unwrap();
    drop(live_tx);
    assert!(
        live_rx.recv().await.is_err(),
        "a resolved bundle re-entered Waiting"
    );
}

/// A cancellation's re-dispatch yields to a live status another resolver
/// set while the transfer was in flight: with the peer's in-flight transfers
/// reset to Waiting, the re-claim from the status in hand loses, and the
/// bundle stays Waiting rather than being offered again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_transfer_yields_to_a_live_status_change() {
    let InFlight {
        bpa,
        metadata_store,
        offered_rx,
        release_tx,
        id,
    } = transfer_in_flight(|| cla::Error::StreamCancelled).await;

    let BundleStatus::ForwardAckPending { peer } =
        metadata_store.get(&id).await.unwrap().unwrap().status
    else {
        panic!("the offered bundle is awaiting its transfer");
    };
    assert_eq!(
        metadata_store.reset_peer_ack_pending(peer).await.unwrap(),
        1
    );

    // `shutdown` is the barrier: it joins the egress pollers and the
    // dispatch pool, so the cancellation's resolution has fully run.
    release_tx.send(()).expect("CLA gone");
    bpa.shutdown().await;

    assert_eq!(
        metadata_store.get(&id).await.unwrap().unwrap().status,
        BundleStatus::Waiting
    );
    assert!(offered_rx.is_empty(), "the bundle was offered again");
}

// The config-gated RFC 9171 validity check among the admission checks.

/// Feeds `data` to the BPA through the CLA sink as one Final segment.
async fn dispatch_inbound(cla: &PipelineCla, data: Bytes) {
    let (tx, mut rx) = hardy_async::channel::bounded(1);
    let producer = tokio::spawn(async move {
        hardy_async::channel::Sender::send(&tx, Segment::Final(data))
            .await
            .unwrap();
    });
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut rx)
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    producer.await.unwrap();
}

/// Builds a strict-or-relaxed BPA around a local application at ipn:0.1.42,
/// returning the delivery channel.
async fn admission_fixture(
    configure: impl FnOnce(hardy_bpa::builder::BpaBuilder) -> hardy_bpa::builder::BpaBuilder,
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

    let (app, app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    (bpa, cla, app_rx)
}

fn unprotected_primary_bundle() -> Bytes {
    let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.1.42".parse().unwrap())
        .with_crc_type(hardy_bpv7::crc::CrcType::None)
        .with_payload(Cow::Borrowed(b"no integrity".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    Bytes::from(data)
}

// The Builder gives a clockless bundle the Bundle Age block RFC 9171 §4.4.2
// requires of it, so the block is cut out of the encoded bundle.
fn clockless_ageless_bundle(source: Eid, destination: Eid, flags: Flags) -> Bytes {
    let (bundle, data) = Builder::new(source, destination)
        .with_flags(flags)
        .with_payload(Cow::Borrowed(b"no clock".as_slice()))
        .build(CreationTimestamp::new_sequential())
        .expect("Failed to build bundle");
    let extent = &bundle
        .blocks
        .values()
        .find(|block| block.block_type == Type::BundleAge)
        .expect("the Builder adds a Bundle Age block")
        .extent;
    let start = usize::try_from(extent.start).unwrap();
    let end = usize::try_from(extent.end).unwrap();
    [&data[..start], &data[end..]].concat().into()
}

/// RFC 9171 §4.3.1: with the default strict config, a primary block with
/// neither CRC nor BIB coverage is rejected at the pre-drain gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_rejects_unprotected_primary_block() {
    let (bpa, cla, app_rx) = admission_fixture(|b| b).await;

    dispatch_inbound(&cla, unprotected_primary_bundle()).await;

    // Shutdown is the barrier: an admitted bundle would have completed
    // delivery before it returns.
    bpa.shutdown().await;
    assert!(
        app_rx.is_empty(),
        "an unprotected primary block must be rejected at the gate"
    );
}

/// `primary_block_integrity(false)` relaxes the §4.3.1 check: the same
/// bundle is admitted and delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relaxed_admission_admits_unprotected_primary_block() {
    let (bpa, cla, app_rx) = admission_fixture(|b| b.primary_block_integrity(false)).await;

    dispatch_inbound(&cla, unprotected_primary_bundle()).await;

    // Event-driven wait; the timeout only bounds a regression.
    let (_, payload) =
        tokio::time::timeout(tokio::time::Duration::from_secs(5), app_rx.recv_async())
            .await
            .expect("Timeout waiting for delivery")
            .expect("Channel closed");
    assert_eq!(payload.as_ref(), b"no integrity");

    bpa.shutdown().await;
}

// A policy that assigns a bundle to a queue it does not have is a policy
// bug: the peer clamps the assignment to queue 0, which always exists, and
// the bundle reaches the CLA through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_out_of_range_queue_is_clamped_to_queue_0() {
    use hardy_bpa::policy;

    // One queue, every bundle assigned to queue 1; reports the queue each
    // bundle is forwarded from.
    struct OutOfRangePolicy {
        queue_tx: flume::Sender<u32>,
    }

    struct OutOfRangeController {
        queue: Arc<dyn policy::EgressQueue>,
        queue_tx: flume::Sender<u32>,
    }

    #[async_trait]
    impl policy::FlowController for OutOfRangeController {
        fn queue_for(&self) -> u32 {
            1
        }

        async fn forward(&self, queue: u32, bundle: hardy_bpa::bundle::Bundle) {
            let _ = self.queue_tx.send(queue);
            self.queue.forward(bundle).await
        }
    }

    #[async_trait]
    impl policy::FlowControllerFactory for OutOfRangePolicy {
        fn queue_count(&self) -> NonZeroU32 {
            NonZeroU32::MIN
        }

        async fn new_controller(
            &self,
            queues: policy::EgressQueueSet,
        ) -> Arc<dyn policy::FlowController> {
            Arc::new(OutOfRangeController {
                queue: queues.next_free,
                queue_tx: self.queue_tx.clone(),
            })
        }
    }

    let bpa = Bpa::builder().build().await.unwrap();
    bpa.start(false).await;

    let (queue_tx, queue_rx) = flume::unbounded();
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        Some(Arc::new(OutOfRangePolicy { queue_tx })),
        cla::ClaInit::default(),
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
            cla::ClaAddress::Private("peer".as_bytes().into()),
            from_ref(&remote_node),
        )
        .await
        .unwrap();

    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(91), app.clone())
        .await
        .unwrap();
    let id = app
        .sink
        .get()
        .unwrap()
        .send(
            "ipn:0.2.7".parse().unwrap(),
            Bytes::from_static(b"clamped"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();

    // the timeout only bounds a regression
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for the forward")
    .unwrap();
    assert_eq!(parse(forwarded).unwrap().bundle.primary.id, id);
    assert_eq!(queue_rx.try_recv(), Ok(0), "forwarded from queue 0");

    bpa.shutdown().await;
}

// `add_peer` re-checks its claim on the address before installing RIB
// entries, so a concurrent remove wins and the half-added peer is withdrawn.
// The policy's controller construction parks to hold the add mid-flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_removed_mid_construction_is_withdrawn() {
    use hardy_bpa::policy;

    struct ParkedPolicy {
        entered_tx: flume::Sender<()>,
        release_rx: flume::Receiver<()>,
    }

    struct DefaultController {
        queue: Arc<dyn policy::EgressQueue>,
    }

    #[async_trait]
    impl policy::FlowController for DefaultController {
        fn queue_for(&self) -> u32 {
            0
        }

        async fn forward(&self, _queue: u32, bundle: hardy_bpa::bundle::Bundle) {
            self.queue.forward(bundle).await
        }
    }

    #[async_trait]
    impl policy::FlowControllerFactory for ParkedPolicy {
        fn queue_count(&self) -> NonZeroU32 {
            NonZeroU32::MIN
        }

        async fn new_controller(
            &self,
            queues: policy::EgressQueueSet,
        ) -> Arc<dyn policy::FlowController> {
            let _ = self.entered_tx.send(());
            // Parked until the test drops the release sender; the peer is
            // mid-construction for exactly this window.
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
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
    let remote_node = NodeId::Ipn(IpnNodeId {
        allocator_id: 0,
        node_number: 2,
    });

    // The add parks in controller construction.
    let add = {
        let cla = cla.clone();
        let peer_addr = peer_addr.clone();
        let remote_node = remote_node.clone();
        tokio::spawn(async move {
            cla.sink
                .get()
                .unwrap()
                .add_peer(peer_addr, from_ref(&remote_node))
                .await
        })
    };
    // Event-driven wait; the timeout only bounds a regression.
    tokio::time::timeout(tokio::time::Duration::from_secs(5), entered_rx.recv_async())
        .await
        .expect("Timeout waiting for controller construction to start")
        .expect("Policy gone");

    // The removal wins the claim while the add is parked.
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

    // The address is free and a fresh add succeeds (the release sender is
    // dropped, so its construction completes immediately).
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

// A Drop route rejects the bundle in the admission checks before its payload
// is drained. A reasoned Drop reports as any admission drop, with the combined
// reception and deletion record; a silent Drop sends no report at all.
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

    // A peer for the report route (report-to defaults to the source), plus
    // Drop routes: reasoned for one destination, silent for another.
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let oversized = |dest: &str| {
        let (_, data) = Builder::new(remote_source.clone(), dest.parse().unwrap())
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

    // Reasoned Drop: the payload source parks forever, so the verdict
    // returning at all proves the decision never awaited the drain. The
    // timeout only bounds a regression.
    let data = oversized("ipn:0.9.99");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    assert_eq!(
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            cla.sink
                .get()
                .unwrap()
                .dispatch(Some(&remote_node), None, &mut stream)
        )
        .await
        .expect("Timeout: the route drop must not wait for the payload")
        .unwrap(),
        cla::Acceptance::Accepted,
        "a route-dropped bundle is accepted and terminated, never refused"
    );
    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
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
        hardy_cbor::decode::parse(body).expect("report payload is an admin record");
    assert!(status.received.is_some(), "reception asserted");
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::NoKnownRouteToDestinationFromHere);

    // Silent Drop: accepted while the source is parked, no report at all.
    let data = oversized("ipn:0.9.98");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    assert_eq!(
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            cla.sink
                .get()
                .unwrap()
                .dispatch(Some(&remote_node), None, &mut stream)
        )
        .await
        .expect("Timeout: the silent route drop must not wait for the payload")
        .unwrap(),
        cla::Acceptance::Accepted
    );

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "a reasonless Drop route emits nothing"
    );
}

/// A routing agent that hands its sink to the test, which installs and
/// withdraws routes at chosen moments.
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

// The admission checks' routing decision is made again at the commit when
// the table changed during the drain, so a route withdrawn while the payload
// is still arriving does not carry the bundle.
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

    // Two CLAs with one peer each: ipn:0.2 behind the first, ipn:0.4 behind
    // the second.
    let (old_cla, old_rx) = PipelineCla::new();
    bpa.register_cla(
        "old".to_string(),
        old_cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    old_cla
        .sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("old".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            })],
        )
        .await
        .unwrap();
    let (new_cla, new_rx) = PipelineCla::new();
    bpa.register_cla(
        "new".to_string(),
        new_cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    new_cla
        .sink
        .get()
        .unwrap()
        .add_peer(
            cla::ClaAddress::Private("new".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 4,
            })],
        )
        .await
        .unwrap();

    let agent = Arc::new(SinkAgent {
        sink: hardy_async::sync::spin::Once::new(),
    });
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

    // Each send on the one-slot channel completes only once the previous
    // segment has been pulled. The header pass takes the head alone (no
    // filter declares a peek), so the drain pulling the first payload
    // segment proves the gate's lookup is done.
    let (tx, mut rx) = hardy_async::channel::bounded(1);
    let arrival = old_cla.clone();
    let dispatch = tokio::spawn(async move {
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

    // The gate decided on the old route; move it to the new peer while the
    // payload is still arriving.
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
        tokio::time::timeout(tokio::time::Duration::from_secs(5), dispatch)
            .await
            .expect("Timeout waiting for the arrival to settle")
            .unwrap()
            .unwrap(),
        cla::Acceptance::Accepted
    );

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(tokio::time::Duration::from_secs(5), new_rx.recv_async())
        .await
        .expect("Timeout: the bundle must leave by the route in force at the commit")
        .expect("Channel closed");
    let parsed = parse(forwarded).expect("Failed to parse forwarded bundle");
    assert_eq!(parsed.bundle.primary.id, bundle.primary.id);

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(old_rx.is_empty(), "the withdrawn route carries nothing");
}

/// An application whose status notifications block until the test releases
/// them, announcing each as it begins.
struct BlockingNotifyApp {
    sink: hardy_async::sync::spin::Once<Box<dyn services::ApplicationSink>>,
    entered_tx: flume::Sender<()>,
    release_rx: flume::Receiver<()>,
}

#[async_trait]
impl services::Application for BlockingNotifyApp {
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
        _kind: services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
        let _ = self.entered_tx.send(());
        let _ = self.release_rx.recv_async().await;
    }
}

// An arrival's admin-endpoint arm runs on the processing pool, not on the
// arriving CLA's task, so the embedder methods it calls do not hold the
// session's acknowledgement.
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
        Service::Ipn(42),
        Arc::new(BlockingNotifyApp {
            sink: hardy_async::sync::spin::Once::new(),
            entered_tx,
            release_rx,
        }),
    )
    .await
    .unwrap();
    let (cla, _forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();

    // A delivery report, from a remote node's admin endpoint to ours, about
    // a bundle the application sent.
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
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            cla.sink
                .get()
                .unwrap()
                .dispatch(None, None, &mut Bytes::from(data))
        )
        .await
        .expect("Timeout: the admin record must not hold the arriving CLA")
        .unwrap(),
        cla::Acceptance::Accepted
    );

    // Event-driven wait; the timeout only bounds a regression.
    tokio::time::timeout(tokio::time::Duration::from_secs(5), entered_rx.recv_async())
        .await
        .expect("Timeout waiting for the status notification")
        .expect("Channel closed");
    release_tx.send(()).unwrap();

    bpa.shutdown().await;
}

// Originate reception: the validation split, routing, and the error surface.

/// Routing is decided at the originate door: a destination resolving to an
/// explicit Drop route rejects the send before its payload is drained — the
/// stream is left unconsumed and nothing spools. Unlike the CLA gate there
/// is never a status report, report flags notwithstanding: the error return
/// is the originator's notification, and even a reasonless (silent) Drop
/// route surfaces as `Dropped(None)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originate_route_drop_never_awaits_the_payload() {
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup().await;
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

    let oversized = |dest: &str| {
        let (_, data) = Builder::new(source_eid.clone(), dest.parse().unwrap())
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

    // Reasoned Drop: the payload source parks forever, so the error returning
    // at all proves the decision never awaited the drain. The timeout only
    // bounds a regression.
    let data = oversized("ipn:0.9.99");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        svc.sink.get().unwrap().send(&mut stream),
    )
    .await
    .expect("Timeout: the route drop must not wait for the payload");
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(
            ReasonCode::NoKnownRouteToDestinationFromHere
        )))
    ));

    // Silent Drop: the originator still gets an error where the CLA gate
    // drops silently.
    let data = oversized("ipn:0.9.98");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        svc.sink.get().unwrap().send(&mut stream),
    )
    .await
    .expect("Timeout: the silent route drop must not wait for the payload");
    assert!(matches!(result, Err(services::Error::Dropped(None))));

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "an originate rejection must not emit status reports"
    );
}

// The ADU doors refuse a bundle that expires at creation, as the raw door's
// admission gate does: a zero lifetime surfaces as `Dropped(LifetimeExpired)`
// with nothing admitted, whole-buffer or streamed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adu_originate_refuses_a_zero_lifetime() {
    let (bpa, _svc, forwarded_rx, _) = streamed_originate_setup().await;
    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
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

    // The streamed door, the same refusal before the payload is pulled: the
    // source pends forever if pulled. The timeout only bounds a regression.
    let mut stream = ParkedReceiver::new(b"expired", 7, 0);
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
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

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "nothing was admitted");
}

/// The raw door carries the validation the ADU door doesn't: hop-exhausted
/// service bytes trip the lifetime/hop admission check, and the
/// config-gated RFC 9171 validity check (strict by default) now applies to
/// raw sends at the same seat — each surfacing as `Dropped(reason)` to the
/// caller, with nothing admitted. A clockless bundle without a Bundle Age
/// block is malformed, and the parse refuses it as `InvalidBundle`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_originate_applies_the_admission_checks() {
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup().await;
    let dest: Eid = "ipn:0.2.1".parse().unwrap();

    // Hop-exhausted (count past limit): the lifetime/hop admission pair.
    let (_, data) = Builder::new(source_eid.clone(), dest.clone())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(1).unwrap(),
            count: 2,
        })
        .with_payload(Cow::Borrowed(b"exhausted".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let result = svc.sink.get().unwrap().send(&mut Bytes::from(data)).await;
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(ReasonCode::HopLimitExceeded)))
    ));

    // Unprotected primary block (RFC 9171 §4.3.1).
    let (_, data) = Builder::new(source_eid.clone(), dest.clone())
        .with_crc_type(CrcType::None)
        .with_payload(Cow::Borrowed(b"no integrity".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let result = svc.sink.get().unwrap().send(&mut Bytes::from(data)).await;
    assert!(matches!(
        result,
        Err(services::Error::Dropped(Some(
            ReasonCode::BlockUnintelligible
        )))
    ));

    // Clockless without a Bundle Age block: malformed (RFC 9171 §4.4.2),
    // so its parse refuses it.
    let mut data = clockless_ageless_bundle(source_eid.clone(), dest, Flags::default());
    let result = svc.sink.get().unwrap().send(&mut data).await;
    assert!(matches!(
        result,
        Err(services::Error::InvalidBundle(Bpv7Error::MissingBundleAge))
    ));

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "nothing was admitted");
}

/// A service-built fragment is rejected at the raw door: fragmentation is
/// a forwarding-time action (RFC 9171 §5.8), so a source never emits
/// fragments — the send surfaces `FragmentedBundle` and nothing is
/// admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_originate_rejects_a_fragment() {
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup().await;
    let dest: Eid = "ipn:0.2.1".parse().unwrap();

    // A valid bundle rewritten as a self-declared fragment: the editor sets
    // the fragment flag from `fragment_info` and re-emits canonical bytes, so
    // only the fragment can trip the admission checks.
    let (_, data) = Builder::new(source_eid, dest)
        .with_payload(Cow::Borrowed(b"a piece of an adu".as_slice()))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let Parsed {
        bundle: raw, data, ..
    } = parse(Bytes::from(data)).expect("parse the built bundle");
    let mut editor = Editor::new(&raw, &data);
    editor.set_fragment_info(Some(FragmentInfo {
        offset: 0,
        total_adu_length: 1024,
    }));
    let chunks = editor.rebuild().expect("rebuild the fragment");
    let mut fragment = Chunk::flatten_bytes(chunks, data);

    let result = svc.sink.get().unwrap().send(&mut fragment).await;
    assert!(matches!(result, Err(services::Error::FragmentedBundle)));

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "the fragment must not be admitted");
}

/// A duplicate raw send surfaces `DuplicateBundle` to the caller — service
/// bundles carry service-authored ids, so the door cannot retry for them —
/// and the first copy is unaffected: forwarded exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_originate_duplicate_surfaces_to_the_caller() {
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup().await;

    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    let data = build_bundle(&source_eid, &dest, b"send once");

    let mut first = data.clone();
    let id = svc
        .sink
        .get()
        .unwrap()
        .send(&mut first)
        .await
        .expect("first send admits");

    // Event-driven wait; the timeout only bounds a regression.
    let forwarded = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for forwarded bundle")
    .expect("Channel closed");
    assert_eq!(
        parse(forwarded).expect("parse forwarded").bundle.primary.id,
        id
    );

    let mut second = data;
    let result = svc.sink.get().unwrap().send(&mut second).await;
    assert!(matches!(result, Err(services::Error::DuplicateBundle)));

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "the duplicate must not forward");
}

// Once the first send commits, a replayed raw originate is refused
// while its payload source is still parked: the caller's stream is never
// drained for a bundle the node already holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_originate_duplicate_never_awaits_the_payload() {
    let (bpa, svc, forwarded_rx, source_eid) = streamed_originate_setup().await;

    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    // Oversized payload so the replay genuinely streams (headers < payload).
    let payload = vec![0x5A_u8; 20_000];
    let data = build_bundle(&source_eid, &dest, &payload);

    let mut first = data.clone();
    svc.sink
        .get()
        .unwrap()
        .send(&mut first)
        .await
        .expect("first send admits");
    // Event-driven wait; the timeout only bounds a regression.
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        forwarded_rx.recv_async(),
    )
    .await
    .expect("Timeout waiting for forwarded bundle")
    .expect("Channel closed");

    // The duplicate must surface from the admission probe, not from an
    // insert that waited on the whole payload. The timeout only bounds a
    // regression: a reception that waits for the payload parks forever.
    let mut replay = ParkedReceiver::new(&data, 1000, 3);
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        svc.sink.get().unwrap().send(&mut replay),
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

// A node whose storage survives a restart, with a peer for ipn:0.2.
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
    let svc = EchoService::new();
    bpa.register_service(Service::Ipn(7), svc.clone())
        .await
        .unwrap();
    let (cla, forwarded_rx) = PipelineCla::new();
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
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            })],
        )
        .await
        .unwrap();
    (bpa, svc, cla, forwarded_rx)
}

// The number of bundles `bundles` holds.
async fn stored_bundles(bundles: &BundleMemStorage) -> usize {
    let (tx, rx) = hardy_async::channel::unbounded();
    bundles.recover(&tx).await.unwrap();
    drop(tx);
    let mut count = 0;
    while rx.recv().await.is_ok() {
        count += 1;
    }
    count
}

// The metadata insert is the duplicate refusal of record; the recent-id
// cache answers only for what this process committed, so after a restart a
// duplicate passes the cold cache and is refused at the insert.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_duplicate_after_a_restart_is_refused_at_the_insert() {
    let metadata = Arc::new(MetadataMemStorage::new(None));
    let bundles = Arc::new(BundleMemStorage::new(None, None));
    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    let arrival = build_bundle(&"ipn:0.3.1".parse().unwrap(), &dest, b"arrives once");
    let raw = build_bundle(&"ipn:0.1.7".parse().unwrap(), &dest, b"sent once");

    // Before the restart, both forward. The timeouts only bound a regression.
    let (bpa, svc, cla, forwarded_rx) = restart_setup(metadata.clone(), bundles.clone()).await;
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut arrival.clone())
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    svc.sink
        .get()
        .unwrap()
        .send(&mut raw.clone())
        .await
        .expect("the first raw send admits");
    for _ in 0..2 {
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            forwarded_rx.recv_async(),
        )
        .await
        .expect("Timeout waiting for a first-life forward")
        .expect("Channel closed");
    }
    bpa.shutdown().await;

    // After the restart, over the same storage.
    let held = stored_bundles(&bundles).await;
    let (bpa, svc, cla, forwarded_rx) = restart_setup(metadata, bundles.clone()).await;
    assert_eq!(
        cla.sink
            .get()
            .unwrap()
            .dispatch(None, None, &mut arrival.clone())
            .await
            .unwrap(),
        cla::Acceptance::Accepted
    );
    let result = svc.sink.get().unwrap().send(&mut raw.clone()).await;
    assert!(matches!(result, Err(services::Error::DuplicateBundle)));

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "neither duplicate forwards");
    assert_eq!(
        stored_bundles(&bundles).await,
        held,
        "neither duplicate's spooled data is kept"
    );
}

/// An origination declaring more than `max_bundle_size` is refused before a
/// byte spools, at both doors: the raw door from its headers' declared size
/// (the header pass), the ADU door from its declared payload. Both payload
/// sources park after their first segments, so a refusal returning at all
/// proves the door never drained the payload, and each refusal reports a
/// declared size rather than a count of bytes taken.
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

    let svc = EchoService::new();
    bpa.register_service(Service::Ipn(7), svc.clone())
        .await
        .unwrap();
    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    // Raw: the headers declare the whole ~50 KB bundle. The timeout only
    // bounds a regression.
    let (_, data) = Builder::new("ipn:0.1.7".parse().unwrap(), "ipn:0.2.1".parse().unwrap())
        .with_payload(Cow::Owned(vec![0x5A_u8; 50_000]))
        .build(CreationTimestamp::now())
        .expect("Failed to build bundle");
    let mut stream = ParkedReceiver::new(&data, 1000, 3);
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        svc.sink.get().unwrap().send(&mut stream),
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

    // ADU: a 50 KB declared payload, streamed. The timeout only bounds a
    // regression.
    let payload = vec![0u8; 50_000];
    let mut stream = ParkedReceiver::new(&payload, 1000, 3);
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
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

// The source parks on its first pull, so only a refusal before the payload
// is pulled returns. The built bundle's length depends on the sequence
// number's CBOR width, so twins of each width pin the declared size.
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

    let (app, _app_rx) = TestApp::new();
    let source = bpa
        .register_application(Service::Ipn(42), app.clone())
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
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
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

/// A builder-configured CLA goes live at `start`, not at `build`: activation
/// waits for storage recovery, so the quiescent-store contract covers the
/// configuration path exactly as it covers dynamic registrations.
#[tokio::test]
async fn configured_endpoints_activate_at_start() {
    struct ProbeCla {
        registered: hardy_async::sync::spin::Once<()>,
    }

    #[async_trait]
    impl cla::Cla for ProbeCla {
        async fn on_register(
            &self,
            _sink: Box<dyn cla::Sink>,
            _node_ids: &[NodeId],
            _max_bundle_size: Option<NonZeroU64>,
        ) {
            self.registered.call_once(|| ());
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

    let probe = Arc::new(ProbeCla {
        registered: hardy_async::sync::spin::Once::new(),
    });
    let bpa = Bpa::builder()
        .cla("probe", probe.clone(), None, cla::ClaInit::default())
        .build()
        .await
        .unwrap();
    assert!(
        probe.registered.get().is_none(),
        "a configured CLA must not be activated before start"
    );

    bpa.start(false).await;
    assert!(
        probe.registered.get().is_some(),
        "start activates the configured CLA"
    );

    bpa.shutdown().await;
}

// The streamed ADU originate, `ApplicationSink::send_streamed`.

/// A payload streamed through `send_streamed` originates a bundle
/// wire-equivalent to the whole-buffer `send` of the same payload: same
/// source, destination, flags, and payload bytes (the ids differ only by
/// creation timestamp), and the streamed form parses canonically — the CRC
/// computed as the payload flowed is the CRC a resident build writes.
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

    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();

    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    let dest: Eid = "ipn:0.2.1".parse().unwrap();
    let payload = vec![0xB7_u8; 9000];

    // Streamed: several Next segments and a Final.
    let (tx, mut rx) = hardy_async::channel::bounded(8);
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
            dest.clone(),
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
            dest.clone(),
            Bytes::from(payload.clone()),
            Duration::from_secs(3600),
            None,
        )
        .await
        .expect("whole-buffer send failed");

    // Event-driven waits; the timeouts only bound a regression.
    let mut parsed = Vec::new();
    for _ in 0..2 {
        let forwarded = tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            forwarded_rx.recv_async(),
        )
        .await
        .expect("Timeout waiting for forwarded bundle")
        .expect("Channel closed");
        parsed.push(parse(forwarded).expect("forwarded bundle parses"));
    }
    parsed.sort_by_key(|p| p.bundle.primary.id != streamed_id);
    let (streamed, buffered) = (&parsed[0], &parsed[1]);

    assert_eq!(streamed.bundle.primary.id, streamed_id);
    assert_eq!(buffered.bundle.primary.id, buffered_id);
    assert_eq!(streamed.bundle.primary.destination, dest);
    assert_eq!(streamed.bundle.primary.flags, buffered.bundle.primary.flags);
    assert_eq!(
        streamed.bundle.blocks.len(),
        buffered.bundle.blocks.len(),
        "same block structure"
    );
    // Past the primary, which carries each bundle's own id, the two are the
    // same bytes.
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

/// A producer that goes away before its final segment cancels the streamed
/// ADU send: `StreamCancelled`, nothing originated.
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

    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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

    let (tx, mut rx) = hardy_async::channel::bounded(2);
    tx.send(Segment::Next(Bytes::from(vec![0u8; 1000])))
        .await
        .unwrap();
    drop(tx); // no Final — the producer aborts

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

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(
        forwarded_rx.is_empty(),
        "a cancelled streamed send must not originate a bundle"
    );
}

/// The declared-length contract is enforced with nothing persisted: an
/// over-delivering producer is rejected `PayloadTooLarge`, an
/// under-delivering one `PayloadUnderrun`, each carrying the declared
/// total.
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

    let (app, _app_rx) = TestApp::new();
    bpa.register_application(Service::Ipn(42), app.clone())
        .await
        .unwrap();
    let (cla, forwarded_rx) = PipelineCla::new();
    bpa.register_cla(
        "test".to_string(),
        cla.clone(),
        None,
        cla::ClaInit::default(),
    )
    .await
    .unwrap();
    let peer_addr = cla::ClaAddress::Private("peer".as_bytes().into());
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
    let dest: Eid = "ipn:0.2.1".parse().unwrap();

    // Overrun: 2000 bytes against a declaration of 1000.
    let (tx, mut rx) = hardy_async::channel::bounded(2);
    tx.send(Segment::Final(Bytes::from(vec![0u8; 2000])))
        .await
        .unwrap();
    drop(tx);
    let result = app
        .sink
        .get()
        .unwrap()
        .send_streamed(dest.clone(), 1000, &mut rx, Duration::from_secs(3600), None)
        .await;
    assert!(matches!(
        result,
        Err(services::Error::PayloadTooLarge { max: 1000, .. })
    ));

    // Underrun: 1000 bytes against a declaration of 2000.
    let (tx, mut rx) = hardy_async::channel::bounded(2);
    tx.send(Segment::Final(Bytes::from(vec![0u8; 1000])))
        .await
        .unwrap();
    drop(tx);
    let result = app
        .sink
        .get()
        .unwrap()
        .send_streamed(dest.clone(), 2000, &mut rx, Duration::from_secs(3600), None)
        .await;
    assert!(matches!(
        result,
        Err(services::Error::PayloadUnderrun {
            size: 1000,
            expected: 2000
        })
    ));

    // A declaration past `max_bundle_size` is refused before the payload is
    // pulled: `u64::MAX` would otherwise overflow the built bundle's extents.
    // The timeout only bounds a regression.
    let mut stream = ParkedReceiver::new(&[], 1, 0);
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        app.sink.get().unwrap().send_streamed(
            dest,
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

    // The completed shutdown is the barrier proving the absence.
    bpa.shutdown().await;
    assert!(forwarded_rx.is_empty(), "nothing was originated");
}

/// The trait's provided `send_streamed` buffers and delegates to `send`
/// with the same error surface, so third-party sinks (the gRPC bridge
/// included) get the streamed API without implementing it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_send_streamed_default_buffers_and_delegates() {
    struct RecordingSink(flume::Sender<Bytes>);

    #[async_trait]
    impl services::ApplicationSink for RecordingSink {
        async fn unregister(&self) {}

        async fn send(
            &self,
            _destination: Eid,
            data: Bytes,
            _lifetime: Duration,
            _options: Option<services::SendOptions>,
        ) -> services::Result<Id> {
            self.0.send(data).unwrap();
            Ok(Id::default())
        }
    }

    let (tx, sent_rx) = flume::bounded(1);
    let sink = RecordingSink(tx);

    // A clean stream is buffered whole and handed to `send`.
    let payload = vec![0x11_u8; 3000];
    let (seg_tx, mut rx) = hardy_async::channel::bounded(4);
    for chunk in payload.chunks(1024) {
        seg_tx
            .send(Segment::Next(Bytes::copy_from_slice(chunk)))
            .await
            .unwrap();
    }
    seg_tx.send(Segment::Final(Bytes::new())).await.unwrap();
    drop(seg_tx);
    services::ApplicationSink::send_streamed(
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

    // The declared-length contract holds before `send` is ever called.
    let (seg_tx, mut rx) = hardy_async::channel::bounded(2);
    seg_tx
        .send(Segment::Final(Bytes::from(vec![0u8; 100])))
        .await
        .unwrap();
    drop(seg_tx);
    let result = services::ApplicationSink::send_streamed(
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

// A bundle from node 1's peer, so a report to it routes, whose 6 KiB payload
// its source signed where `signed`, then encrypted where `encrypted`, the
// BIB too (RFC 9172 §3.9): the bundle, the payload's plaintext and the keys.
#[cfg(feature = "rfc9173")]
fn with_protected_payload(
    destination: &str,
    signed: bool,
    encrypted: bool,
) -> (Bytes, Vec<u8>, Vec<Key>) {
    protected_payload(destination, signed, encrypted, CrcType::CRC32_CASTAGNOLI)
}

// `with_protected_payload`, the payload carrying no CRC, as RFC 9173
// §3.8.1 and §4.8.1 leave a target, so that a tamper reaches the security
// check rather than the CRC.
#[cfg(feature = "rfc9173")]
fn with_protected_crcless_payload(
    destination: &str,
    signed: bool,
    encrypted: bool,
) -> (Bytes, Vec<u8>, Vec<Key>) {
    protected_payload(destination, signed, encrypted, CrcType::None)
}

#[cfg(feature = "rfc9173")]
fn protected_payload(
    destination: &str,
    signed: bool,
    encrypted: bool,
    crc_type: CrcType,
) -> (Bytes, Vec<u8>, Vec<Key>) {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let plaintext: Vec<u8> = (0..6144u32).map(|i| (i % 239) as u8).collect();
    let (_, data) = Builder::new(source.clone(), destination.parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .add_extension_block(Type::Payload)
        .unwrap()
        .with_flags(BlockFlags {
            delete_bundle_on_failure: true,
            ..Default::default()
        })
        .with_crc_type(crc_type)
        .build(plaintext.as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let (sign_key, enc_key) = generated_keys();
    let mut data = Bytes::from(data);
    if signed {
        let parsed = parse(data).unwrap();
        let mut signer = Signer::new(&parsed.bundle, &parsed.data);
        signer
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(ScopeFlags::default()),
                source.clone(),
                &sign_key,
            )
            .unwrap();
        data = Bytes::from(signer.rebuild().unwrap());
    }
    if encrypted {
        let parsed = parse(data).unwrap();
        let mut encryptor = Encryptor::new(&parsed.bundle, &parsed.data);
        encryptor
            .encrypt_block(
                1,
                EncryptContext::AES_GCM(ScopeFlags::default()),
                source,
                &enc_key,
            )
            .unwrap();
        data = Bytes::from(encryptor.rebuild().unwrap());
    }
    (data, plaintext, vec![sign_key, enc_key])
}

// Returns `true` if node 1 has since deleted every bundle it stored from
// `source`: nothing of the source's is left in storage.
#[cfg(feature = "rfc9173")]
fn nothing_left_from(
    saved_rx: &flume::Receiver<Bytes>,
    deleted_rx: &flume::Receiver<Bytes>,
    source: &Eid,
) -> bool {
    let from = |rx: &flume::Receiver<Bytes>| {
        rx.drain()
            .filter(|data| &parse(data.clone()).unwrap().bundle.primary.id.source == source)
            .count()
    };
    from(saved_rx) == from(deleted_rx)
}

// The first bundle from `source` node 1 forwards. A status report it sends
// first must not assert a deletion: the bundle was deleted, not forwarded.
#[cfg(feature = "rfc9173")]
async fn forwarded_from(sent_rx: &flume::Receiver<Bytes>, source: &Eid) -> Parsed {
    loop {
        // Event-driven wait; the timeout only bounds a regression.
        let sent = tokio::time::timeout(Duration::from_secs(5), sent_rx.recv_async())
            .await
            .expect("timeout waiting for the forwarded bundle")
            .expect("channel closed");
        let sent = parse(sent).expect("a sent bundle parses");
        if sent.bundle.primary.flags.is_admin_record {
            let body = sent.bundle.blocks[&1]
                .payload(&sent.data)
                .expect("the report's payload is resident");
            let AdministrativeRecord::BundleStatusReport(status) =
                hardy_cbor::decode::parse(body).expect("the payload is an admin record");
            assert!(
                status.deleted.is_none(),
                "the bundle was deleted, {:?}, not forwarded",
                status.reason
            );
            continue;
        }
        if &sent.bundle.primary.id.source == source {
            return sent;
        }
    }
}

// The deletion report node 1 sent for a bundle it received: its reason.
#[cfg(feature = "rfc9173")]
async fn deletion_reason(sent_rx: &flume::Receiver<Bytes>) -> ReasonCode {
    let status = sent_status_report(sent_rx).await;
    assert!(status.deleted.is_some(), "deletion asserted");
    status.reason
}

// The destination accepts the payload's operations at ingress (RFC 9172
// §1.4, §5.1.1), so delivery has nothing to decrypt; the stored payload
// keeps its CRC type, its CRC over the plaintext.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_local_destination_stores_an_accepted_payload_in_plaintext() {
    for segments in [1, 3] {
        for (signed, encrypted) in [(false, true), (true, true), (true, false)] {
            let case = format!("{segments} segments, signed {signed}, encrypted {encrypted}");
            let (inbound, plaintext, keys) = with_protected_payload(LOCAL, signed, encrypted);
            let (bpa, saved_rx, _, _) =
                keyed_node_receiving_in(keys, None, inbound, segments).await;
            let stored = stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
            assert_eq!(
                stored.bundle.blocks[&1].payload(&stored.data),
                Some(plaintext.as_slice()),
                "{case}"
            );
            assert!(stored.bcbs.is_empty() && stored.bibs.is_empty(), "{case}");
            assert_eq!(
                stored.bundle.blocks[&1].crc_type,
                CrcType::CRC32_CASTAGNOLI,
                "{case}"
            );
            bpa.shutdown().await;
        }
    }
}

// A node that is not the destination processes a BCB "if directed to do so
// as a matter of security policy" (RFC 9172 §5.1.1): the payload is stored
// in plaintext without its BCB and BIB, its CRC type as received.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_accepts_an_announced_payload() {
    for segments in [1, 3] {
        for (signed, encrypted) in [(false, true), (true, true), (true, false)] {
            let case = format!("{segments} segments, signed {signed}, encrypted {encrypted}");
            let (inbound, plaintext, keys) = with_protected_payload(REMOTE, signed, encrypted);
            let (bpa, saved_rx, _, _) =
                keyed_node_receiving_in(keys, accepting(&[Type::Payload]), inbound, segments).await;
            let stored = stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
            assert_eq!(
                stored.bundle.blocks[&1].payload(&stored.data),
                Some(plaintext.as_slice()),
                "{case}"
            );
            assert!(stored.bcbs.is_empty() && stored.bibs.is_empty(), "{case}");
            assert_eq!(
                stored.bundle.blocks[&1].crc_type,
                CrcType::CRC32_CASTAGNOLI,
                "{case}"
            );
            bpa.shutdown().await;
        }
    }
}

// A fragment's payload is part of the bundle's, whose operations are
// accepted after reassembly: a Classifier's announcement of it is ignored,
// and the fragment is stored as received.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_leaves_an_announced_fragment_payload_as_received() {
    let (inbound, _, keys) = with_protected_payload(REMOTE, true, true);
    let fragment = as_fragment(inbound);

    let (bpa, saved_rx, _) =
        keyed_node_receiving(keys, accepting(&[Type::Payload]), fragment.clone()).await;
    let stored = stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
    assert_eq!(stored.data, fragment, "stored byte for byte as received");
    bpa.shutdown().await;
}

// An acceptor overrides a verification: a Hop Count this node is the acceptor
// of, kept as received because it holds no key for the BIB over it, is not
// discarded for a designation that it be verified.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_hop_count_this_node_cannot_check_is_still_kept() {
    let (inbound, hop_count, _, _, enc_key) = with_hop_count_signed_with(Type::Unrecognised(199));

    let (bpa, saved_rx, _) =
        keyed_node_receiving(vec![enc_key], verifying(&[Type::HopCount]), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        stored.bundle.blocks[&hop_count].bcb.is_some(),
        "the Hop Count stays as received"
    );
    bpa.shutdown().await;
}

// A block whose announced acceptance fails, tied by its encrypted BIB to the
// payload, stays as received: its designation for verification does not
// discard it as a block encrypted here.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_designated_block_stays_as_its_failed_acceptance_leaves_it() {
    let (inbound, block, keys) = with_protected_block(REMOTE, BlockFlags::default(), true, true);
    let received = parse(inbound.clone()).unwrap();
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier(
        "accepts",
        AnnouncesPresent {
            role: Role::Acceptor,
            block_types: vec![Type::Unrecognised(199)],
        },
    );
    pack.ingress_classifier(
        "verifies",
        AnnouncesPresent {
            role: Role::Verifier,
            block_types: vec![Type::Unrecognised(199)],
        },
    );

    let (bpa, saved_rx, _) = keyed_node_receiving(keys, Some(pack), inbound).await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert_eq!(
        stored.bundle.blocks[&block].payload(&stored.data),
        received.bundle.blocks[&block].payload(&received.data),
        "the block stays as received"
    );
    assert!(
        stored.bundle.blocks[&1].bcb.is_some(),
        "the payload travels encrypted"
    );
    bpa.shutdown().await;
}

// `data` with one byte of block `block`'s block-type-specific data flipped,
// so that its ciphertext no longer authenticates.
#[cfg(feature = "rfc9173")]
fn with_byte_flipped(data: &Bytes, block: u64) -> Bytes {
    let parsed = parse(data.clone()).unwrap();
    let start = usize::try_from(parsed.bundle.blocks[&block].payload_range().start).unwrap();
    let mut data = data.to_vec();
    data[start] ^= 0x01;
    Bytes::from(data)
}

// The BIB over a block decrypted here stays, in plaintext, for the next
// node: checked where the signing key is held, and left unchecked, without
// failure, where it is not.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_accepted_for_confidentiality_keeps_its_bib_in_plaintext() {
    let (inbound, block, keys) = with_protected_block(REMOTE, BlockFlags::default(), true, false);
    for held in [keys.clone(), vec![keys[1].clone()]] {
        let case = format!("{} keys held", held.len());
        let (bpa, saved_rx, _) = keyed_node_receiving(
            held,
            with_roles(&[(
                Type::Unrecognised(199),
                Roles::each(Role::Acceptor, SecurityServices::CONFIDENTIALITY),
            )]),
            inbound.clone(),
        )
        .await;

        let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
        let accepted = &stored.bundle.blocks[&block];
        assert_eq!(
            accepted.payload(&stored.data),
            Some(b"announced".as_slice()),
            "the block is stored in plaintext, {case}"
        );
        assert!(accepted.bcb.is_none(), "without its BCB, {case}");
        let BibCoverage::Some(bib) = accepted.bib else {
            panic!("the BIB over it stays, {case}");
        };
        assert!(
            stored.bundle.blocks[&bib].bcb.is_none(),
            "in plaintext, {case}"
        );
        assert!(
            stored
                .bundle
                .blocks
                .values()
                .all(|b| b.block_type != Type::BlockSecurity),
            "and no BCB remains, {case}"
        );
        bpa.shutdown().await;
    }
}

// A block encrypted here cannot be accepted for integrity alone: its BIB is
// encrypted with it, and its operation cannot be removed without accepting
// the BIB's BCB operation. A failed acceptance, "Block unsupported".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_accepted_for_integrity_while_encrypted_is_a_failed_acceptance() {
    let (inbound, block, keys) = with_protected_block(
        REMOTE,
        BlockFlags {
            report_on_failure: true,
            ..BlockFlags::default()
        },
        true,
        false,
    );

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        keys,
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Acceptor, SecurityServices::INTEGRITY),
        )]),
        inbound,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    let status = sent_status_report(&sent_rx).await;
    assert!(status.received.is_some(), "reception asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);
    bpa.shutdown().await;
}

#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_accepted_for_integrity_is_stored_without_its_bib() {
    let (inbound, block, key) =
        with_signed_block(REMOTE, BlockFlags::default(), false, Flags::default());

    let (bpa, saved_rx, _) = keyed_node_receiving(
        vec![key],
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Acceptor, SecurityServices::INTEGRITY),
        )]),
        inbound,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert_eq!(
        stored.bundle.blocks[&block].payload(&stored.data),
        Some(b"announced".as_slice()),
        "the block stays"
    );
    assert!(
        stored
            .bundle
            .blocks
            .values()
            .all(|b| b.block_type != Type::BlockIntegrity),
        "without its BIB"
    );
    bpa.shutdown().await;
}

// A service announced that the block does not carry is missing: a block
// announced for both services, carrying a BIB only, is a failed acceptance,
// discarded, "Missing security operation".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_service_announced_that_the_block_does_not_carry_is_missing() {
    let (inbound, block, key) = with_signed_block(
        REMOTE,
        BlockFlags {
            report_on_failure: true,
            ..BlockFlags::default()
        },
        false,
        Flags::default(),
    );

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        vec![key],
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Acceptor, SecurityServices::BOTH),
        )]),
        inbound,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    let status = sent_status_report(&sent_rx).await;
    assert!(status.received.is_some(), "reception asserted");
    assert_eq!(status.reason, ReasonCode::MissingSecurityOperation);
    bpa.shutdown().await;
}

// A block verified for confidentiality has its ciphertext authenticated
// under the key this node holds, its plaintext discarded, and the
// bundle travels as received, BCB and BIB with it.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_verified_for_confidentiality_travels_as_received() {
    let (inbound, block, keys) = with_protected_block(REMOTE, BlockFlags::default(), true, false);
    let received = parse(inbound.clone()).unwrap();

    let (bpa, saved_rx, _) = keyed_node_receiving(
        keys,
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Verifier, SecurityServices::CONFIDENTIALITY),
        )]),
        inbound,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        stored.bundle.blocks[&block].bcb.is_some(),
        "the block stays encrypted"
    );
    assert_eq!(
        stored.data, received.data,
        "stored byte for byte as received"
    );
    bpa.shutdown().await;
}

// A block verified for both services has the encrypted BIB over it read and
// its integrity checked over the plaintext its verification caches: it
// travels as received, BCB and BIB with it.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_verified_for_both_services_travels_as_received() {
    let (inbound, block, keys) = with_protected_block(REMOTE, BlockFlags::default(), true, false);
    let original = parse(inbound.clone()).unwrap();

    let (bpa, saved_rx, _) = keyed_node_receiving(
        keys,
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Verifier, SecurityServices::BOTH),
        )]),
        inbound,
    )
    .await;

    let bundle = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        bundle.bundle.blocks[&block].bcb.is_some(),
        "the block stays encrypted"
    );
    assert_eq!(
        bundle.data, original.data,
        "stored byte for byte as received"
    );
    bpa.shutdown().await;
}

// A block verified for confidentiality cannot be accepted for integrity: its
// BIB stays encrypted with it, so the operation cannot be removed. A failed
// acceptance, "Block unsupported".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_verified_for_confidentiality_cannot_be_accepted_for_integrity() {
    let (inbound, block, keys) = with_protected_block(
        REMOTE,
        BlockFlags {
            report_on_failure: true,
            ..BlockFlags::default()
        },
        true,
        false,
    );

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        keys,
        with_roles(&[(
            Type::Unrecognised(199),
            Roles {
                confidentiality: Some(Role::Verifier),
                integrity: Some(Role::Acceptor),
            },
        )]),
        inbound,
    )
    .await;

    let bundle = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !bundle.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    let status = sent_status_report(&sent_rx).await;
    assert!(status.received.is_some(), "reception asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);
    bpa.shutdown().await;
}

// A failed verification is a block this node cannot process: discarded,
// "Block unsupported". The block is unsigned, so no encrypted BIB keeps it
// in the bundle.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_verified_for_confidentiality_without_its_key_is_discarded() {
    let (inbound, block, _) = with_protected_block(
        REMOTE,
        BlockFlags {
            report_on_failure: true,
            ..BlockFlags::default()
        },
        false,
        false,
    );

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        Vec::new(),
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Verifier, SecurityServices::CONFIDENTIALITY),
        )]),
        inbound,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    let status = sent_status_report(&sent_rx).await;
    assert!(status.received.is_some(), "reception asserted");
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);
    bpa.shutdown().await;
}

// Ciphertext that does not authenticate is a failed operation: the block
// is discarded with every security block associated with it (RFC 9172
// §5.1.1), the encrypted BIB over it whole.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_block_whose_ciphertext_does_not_authenticate_is_discarded() {
    let (inbound, block, keys) = with_protected_block(REMOTE, BlockFlags::default(), true, false);
    let corrupted = with_byte_flipped(&inbound, block);

    let (bpa, saved_rx, _) = keyed_node_receiving(
        keys,
        with_roles(&[(
            Type::Unrecognised(199),
            Roles::each(Role::Verifier, SecurityServices::CONFIDENTIALITY),
        )]),
        corrupted,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "the block is discarded"
    );
    assert!(
        stored
            .bundle
            .blocks
            .values()
            .all(|b| !matches!(b.block_type, Type::BlockIntegrity | Type::BlockSecurity)),
        "with its security blocks"
    );
    bpa.shutdown().await;
}

// A payload verified for confidentiality is authenticated as it streams,
// its plaintext discarded, and the bundle is stored as received.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_payload_verified_for_confidentiality_is_stored_as_received() {
    let (inbound, _, keys) = with_protected_payload(REMOTE, true, true);
    let source: Eid = "ipn:0.2.1".parse().unwrap();

    let (bpa, saved_rx, _, sent_rx) = keyed_node_receiving_in(
        vec![keys[1].clone()],
        with_roles(&[(
            Type::Payload,
            Roles::each(Role::Verifier, SecurityServices::CONFIDENTIALITY),
        )]),
        inbound.clone(),
        3,
    )
    .await;

    let stored = stored_from(&saved_rx, &source).await;
    assert_eq!(stored.data, inbound, "stored byte for byte as received");
    let forwarded = forwarded_from(&sent_rx, &source).await;
    assert_eq!(forwarded.bundle.primary.id, stored.bundle.primary.id);
    bpa.shutdown().await;
}

// A payload that arrives whole in the header pass leaves resident bytes
// past its data, through its CRC and the breaks; the ciphertext
// authenticated is the payload's alone.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_payload_verified_for_confidentiality_that_arrives_whole_is_stored_as_received() {
    let (inbound, _, keys) = with_protected_payload(REMOTE, true, true);
    let source: Eid = "ipn:0.2.1".parse().unwrap();

    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        vec![keys[1].clone()],
        with_roles(&[(
            Type::Payload,
            Roles::each(Role::Verifier, SecurityServices::CONFIDENTIALITY),
        )]),
        inbound.clone(),
    )
    .await;

    let stored = stored_from(&saved_rx, &source).await;
    assert_eq!(stored.data, inbound, "stored byte for byte as received");
    let forwarded = forwarded_from(&sent_rx, &source).await;
    assert_eq!(forwarded.bundle.primary.id, stored.bundle.primary.id);
    bpa.shutdown().await;
}

// A payload verified for confidentiality without its key deletes the
// bundle, which cannot lose its payload, "Block unsupported".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_payload_verified_for_confidentiality_without_its_key_deletes_the_bundle() {
    let (inbound, _, _) = with_protected_payload(REMOTE, true, true);

    let (bpa, saved_rx, _, sent_rx) = keyed_node_receiving_in(
        Vec::new(),
        with_roles(&[(
            Type::Payload,
            Roles::each(Role::Verifier, SecurityServices::CONFIDENTIALITY),
        )]),
        inbound,
        3,
    )
    .await;

    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::BlockUnsupported
    );
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.2.1".parse().unwrap());
}

// A payload whose ciphertext does not authenticate as it streams deletes
// the bundle, "Failed security operation".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_payload_whose_ciphertext_does_not_authenticate_deletes_the_bundle() {
    let (inbound, _, keys) = with_protected_crcless_payload(REMOTE, true, true);
    let corrupted = with_byte_flipped(&inbound, 1);

    let (bpa, saved_rx, _, sent_rx) = keyed_node_receiving_in(
        vec![keys[1].clone()],
        with_roles(&[(
            Type::Payload,
            Roles::each(Role::Verifier, SecurityServices::CONFIDENTIALITY),
        )]),
        corrupted,
        3,
    )
    .await;

    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::FailedSecurityOperation
    );
    // The ciphertext settles as the stream's `Final` arrives and fails the
    // drain, so nothing is stored; the completed shutdown is the barrier.
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.2.1".parse().unwrap());
}

// A payload accepted for confidentiality alone is decrypted as it streams
// and stored in plaintext without its BCB, the BIB over it staying in
// plaintext, checked here where the key is held.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_payload_accepted_for_confidentiality_keeps_its_bib() {
    let (inbound, plaintext, keys) = with_protected_payload(REMOTE, true, true);

    let (bpa, saved_rx, _, _) = keyed_node_receiving_in(
        keys,
        with_roles(&[(
            Type::Payload,
            Roles::each(Role::Acceptor, SecurityServices::CONFIDENTIALITY),
        )]),
        inbound,
        3,
    )
    .await;

    let stored = stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
    let payload = &stored.bundle.blocks[&1];
    assert_eq!(
        payload.payload(&stored.data),
        Some(plaintext.as_slice()),
        "the payload is stored in plaintext"
    );
    assert!(payload.bcb.is_none(), "without its BCB");
    let BibCoverage::Some(bib) = payload.bib else {
        panic!("the BIB over it stays");
    };
    assert!(stored.bundle.blocks[&bib].bcb.is_none(), "in plaintext");
    bpa.shutdown().await;
}

// The BIB over a block decrypted here is checked in plaintext and stays;
// without the signing key, the designated verification fails, "Block
// unsupported".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_acceptor_of_confidentiality_may_verify_integrity_too() {
    let roles = Roles {
        confidentiality: Some(Role::Acceptor),
        integrity: Some(Role::Verifier),
    };
    let flags = BlockFlags {
        report_on_failure: true,
        ..BlockFlags::default()
    };

    let (inbound, block, keys) = with_protected_block(REMOTE, flags.clone(), true, false);
    let (bpa, saved_rx, _) = keyed_node_receiving(
        keys,
        with_roles(&[(Type::Unrecognised(199), roles)]),
        inbound,
    )
    .await;
    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    let accepted = &stored.bundle.blocks[&block];
    assert!(
        accepted.bcb.is_none() && matches!(accepted.bib, BibCoverage::Some(_)),
        "decrypted, verified, the BIB staying"
    );
    bpa.shutdown().await;

    let (inbound, block, keys) = with_protected_block(REMOTE, flags, true, false);
    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(
        vec![keys[1].clone()],
        with_roles(&[(Type::Unrecognised(199), roles)]),
        inbound,
    )
    .await;
    let stored = stored_from(&saved_rx, &"ipn:0.9.1".parse().unwrap()).await;
    assert!(
        !stored.bundle.blocks.contains_key(&block),
        "unverifiable without the signing key, the block is discarded"
    );
    let status = sent_status_report(&sent_rx).await;
    assert_eq!(status.reason, ReasonCode::BlockUnsupported);
    bpa.shutdown().await;
}

// A fragment's payload is verified after reassembly too: a Classifier's
// designation of it is ignored, and a fragment whose payload this node
// could not verify is stored as received rather than deleted.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_leaves_a_designated_fragment_payload_as_received() {
    let (inbound, _, _) = with_protected_payload(REMOTE, true, true);
    let fragment = as_fragment(inbound);

    let (bpa, saved_rx, _) =
        keyed_node_receiving(Vec::new(), verifying(&[Type::Payload]), fragment.clone()).await;
    let stored = stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
    assert_eq!(stored.data, fragment, "stored byte for byte as received");
    bpa.shutdown().await;
}

// RFC 9171 §5.6 Step 4: without the key for the payload's BCB or BIB, the
// payload, which the bundle cannot lose, deletes the bundle as "Block
// unsupported" before anything is stored.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_local_destination_without_the_payloads_key_deletes_the_bundle() {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    for segments in [1, 3] {
        // The signing key alone, then the encryption key alone.
        for (signed, encrypted, held) in [(false, true, 0), (true, false, 1)] {
            let case = format!("{segments} segments, signed {signed}, encrypted {encrypted}");
            let (inbound, _, keys) = with_protected_payload(LOCAL, signed, encrypted);
            let (bpa, saved_rx, _, sent_rx) =
                keyed_node_receiving_in(vec![keys[held].clone()], None, inbound, segments).await;
            assert_eq!(
                deletion_reason(&sent_rx).await,
                ReasonCode::BlockUnsupported,
                "{case}"
            );
            bpa.shutdown().await;
            assert!(
                saved_rx
                    .drain()
                    .all(|data| parse(data).unwrap().bundle.primary.id.source != source),
                "{case}: nothing is stored for the deleted bundle"
            );
        }
    }
}

// RFC 9172 §5.1.1: a payload tampered with in transit, or whose BIB is
// checked under another key, deletes the bundle as "Failed security
// operation"; the verdict fails the drain before its end, so none is stored.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_local_destination_deletes_a_payload_that_fails_its_check() {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    for segments in [1, 3] {
        for (signed, encrypted, tamper) in [
            (false, true, true),
            (true, false, true),
            (true, false, false),
            (true, true, false),
        ] {
            let case = format!(
                "{segments} segments, signed {signed}, encrypted {encrypted}, tampered {tamper}"
            );
            let (inbound, _, mut keys) = with_protected_crcless_payload(LOCAL, signed, encrypted);
            let inbound = if tamper {
                let parsed = parse(inbound.clone()).unwrap();
                let data = parsed.bundle.blocks[&1].payload_range();
                let mut tampered = inbound.to_vec();
                tampered[usize::try_from(data.start).unwrap() + 100] ^= 0xFF;
                Bytes::from(tampered)
            } else {
                keys[0] = generated_keys().0;
                inbound
            };
            let (bpa, saved_rx, _, sent_rx) =
                keyed_node_receiving_in(keys, None, inbound, segments).await;
            assert_eq!(
                deletion_reason(&sent_rx).await,
                ReasonCode::FailedSecurityOperation,
                "{case}"
            );
            bpa.shutdown().await;
            assert_never_stored(&saved_rx, &source);
        }
    }
}

// A bundle whose source signed then encrypted its payload, as
// `with_protected_payload` does, and whose previous node encrypted its
// Previous Node block under `previous_node_scope`: the bundle and the keys.
#[cfg(feature = "rfc9173")]
fn with_protected_payload_and_previous_node(previous_node_scope: ScopeFlags) -> (Bytes, Vec<Key>) {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let previous: Eid = "ipn:0.2.0".parse().unwrap();
    let plaintext: Vec<u8> = (0..6144u32).map(|i| (i % 239) as u8).collect();
    let (_, data) = Builder::new(source.clone(), LOCAL.parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .add_extension_block(Type::PreviousNode)
        .unwrap()
        .build(emit(&previous).0.into())
        .with_payload(plaintext.as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let (sign_key, enc_key) = generated_keys();
    let parsed = parse(Bytes::from(data)).unwrap();
    let mut signer = Signer::new(&parsed.bundle, &parsed.data);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            source.clone(),
            &sign_key,
        )
        .unwrap();
    let signed = parse(Bytes::from(signer.rebuild().unwrap())).unwrap();
    let mut encryptor = Encryptor::new(&signed.bundle, &signed.data);
    encryptor
        .encrypt_block(
            1,
            EncryptContext::AES_GCM(ScopeFlags::default()),
            source,
            &enc_key,
        )
        .unwrap();
    let encrypted = parse(Bytes::from(encryptor.rebuild().unwrap())).unwrap();
    let previous_node = *encrypted
        .bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::PreviousNode)
        .expect("the Previous Node is present")
        .0;
    let mut encryptor = Encryptor::new(&encrypted.bundle, &encrypted.data);
    encryptor
        .encrypt_block(
            previous_node,
            EncryptContext::AES_GCM(previous_node_scope),
            previous,
            &enc_key,
        )
        .unwrap();
    let data = encryptor.rebuild().unwrap();
    (Bytes::from(data), vec![sign_key, enc_key])
}

// A bundle from ipn:0.2.1 to node 1 whose source signed an extension block
// of type 199 and its 6 KiB payload into one BIB, in plaintext: the bundle,
// the block's number and the keys.
#[cfg(feature = "rfc9173")]
fn with_block_signed_with_the_payload() -> (Bytes, u64, Vec<Key>) {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let plaintext: Vec<u8> = (0..6144u32).map(|i| (i % 239) as u8).collect();
    let (built, data) = Builder::new(source.clone(), LOCAL.parse().unwrap())
        .add_extension_block(Type::Unrecognised(199))
        .unwrap()
        .build(b"signed".as_slice().into())
        .with_payload(plaintext.as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let block = *built
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::Unrecognised(199))
        .expect("the block is present")
        .0;
    let (sign_key, enc_key) = generated_keys();
    // Without the security header in scope, the results share one BIB.
    let scope = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut signing = Signer::new(&built, &data);
    for n in [block, 1] {
        signing
            .sign_block(
                n,
                signer::Context::HMAC_SHA2(scope.clone()),
                source.clone(),
                &sign_key,
            )
            .expect("sign the target");
    }
    (
        Bytes::from(signing.rebuild().expect("rebuild signed")),
        block,
        vec![sign_key, enc_key],
    )
}

// A BIB over a block and the payload is accepted whole or in segments,
// though the header pass holds only a prefix of a segmented payload.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_local_destination_accepts_a_block_signed_with_the_payload() {
    for segments in [1, 3] {
        let (inbound, block, keys) = with_block_signed_with_the_payload();
        let (bpa, saved_rx, _, _) = keyed_node_receiving_in(keys, None, inbound, segments).await;
        let stored = stored_from(&saved_rx, &"ipn:0.2.1".parse().unwrap()).await;
        assert!(stored.bibs.is_empty(), "{segments} segments");
        assert_eq!(
            stored.bundle.blocks[&block].payload(&stored.data),
            Some(b"signed".as_slice()),
            "{segments} segments"
        );
        bpa.shutdown().await;
    }
}

// The admission checks decrypt the BIB over the payload as the payload's
// acceptor, and check it against the plaintext all the same: a BIB that
// fails under another key deletes the bundle.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_local_destination_checks_a_payload_bib_admission_decrypted() {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    for segments in [1, 3] {
        let (inbound, keys) = with_protected_payload_and_previous_node(ScopeFlags::default());
        let (bpa, saved_rx, _, _) = keyed_node_receiving_in(keys, None, inbound, segments).await;
        let stored = stored_from(&saved_rx, &source).await;
        assert!(
            stored.bcbs.is_empty() && stored.bibs.is_empty(),
            "{segments} segments: every operation is accepted"
        );
        bpa.shutdown().await;

        let (inbound, mut keys) = with_protected_payload_and_previous_node(ScopeFlags::default());
        keys[0] = generated_keys().0;
        let (bpa, saved_rx, _, sent_rx) =
            keyed_node_receiving_in(keys, None, inbound, segments).await;
        assert_eq!(
            deletion_reason(&sent_rx).await,
            ReasonCode::FailedSecurityOperation,
            "{segments} segments"
        );
        bpa.shutdown().await;
        assert_never_stored(&saved_rx, &source);
    }
}

// Fragments, whose security is processed after reassembly (RFC 9172 §5.2).

// `data` as fragment 0 of a bundle of 1 MiB, every block as it is.
#[cfg(feature = "rfc9173")]
fn as_fragment(data: Bytes) -> Bytes {
    let parsed = parse(data).unwrap();
    let mut editor = Editor::new(&parsed.bundle, &parsed.data);
    editor.set_fragment_info(Some(FragmentInfo {
        offset: 0,
        total_adu_length: 1 << 20,
    }));
    let chunks = editor.rebuild().expect("rebuild the fragment");
    Chunk::flatten_bytes(chunks, parsed.data)
}

// `data` fragmented `cut` bytes into its payload, every block in both
// fragments: the payload's operations are carried in fragment 0, as RFC 9171
// §5.8 has them, and in fragment 1 as blocks replicated in every fragment.
#[cfg(feature = "rfc9173")]
fn fragments(data: &Bytes, cut: usize) -> (Bytes, Bytes) {
    let parsed = parse(data.clone()).unwrap();
    let payload = parsed.bundle.blocks[&1]
        .payload(&parsed.data)
        .expect("the payload is resident")
        .to_vec();
    let total_adu_length = payload.len() as u64;
    let fragment = |range: Range<usize>| {
        let mut editor = Editor::new(&parsed.bundle, &parsed.data);
        editor.set_fragment_info(Some(FragmentInfo {
            offset: range.start as u64,
            total_adu_length,
        }));
        editor
            .restore_block(1)
            .expect("restore the payload")
            .with_data(payload[range].to_vec().into())
            .rebuild();
        let chunks = editor.rebuild().expect("rebuild the fragment");
        Chunk::flatten_bytes(chunks, parsed.data.clone())
    };
    (fragment(0..cut), fragment(cut..payload.len()))
}

// The first whole bundle, no fragment, stored from `source`.
#[cfg(feature = "rfc9173")]
async fn stored_whole_from(saved_rx: &flume::Receiver<Bytes>, source: &Eid) -> Parsed {
    loop {
        let stored = stored_from(saved_rx, source).await;
        if stored.bundle.primary.id.fragment_info.is_none() {
            return stored;
        }
    }
}

// Metadata storage that reports every fragment retained for reassembly: each
// successful swap into `AduFragment`, by bundle id.
#[cfg(feature = "rfc9173")]
struct FragmentRetentions {
    inner: MetadataMemStorage,
    retained_tx: flume::Sender<Id>,
}

#[cfg(feature = "rfc9173")]
impl FragmentRetentions {
    fn new() -> (Arc<Self>, flume::Receiver<Id>) {
        let (retained_tx, retained_rx) = flume::unbounded();
        (
            Arc::new(Self {
                inner: MetadataMemStorage::new(None),
                retained_tx,
            }),
            retained_rx,
        )
    }
}

#[cfg(feature = "rfc9173")]
#[async_trait]
impl MetadataStorage for FragmentRetentions {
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
        if swapped && matches!(status, BundleStatus::AduFragment { .. }) {
            let _ = self.retained_tx.send(bundle_id.clone());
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

// The next fragment retained for reassembly.
#[cfg(feature = "rfc9173")]
async fn retained(retained_rx: &flume::Receiver<Id>) -> Id {
    // Event-driven wait; the timeout only bounds a regression.
    tokio::time::timeout(Duration::from_secs(5), retained_rx.recv_async())
        .await
        .expect("timeout waiting for the retention")
        .expect("channel closed")
}

// Decides whether this node reassembles every bundle it classifies.
#[cfg(feature = "rfc9173")]
struct Reassembles(Option<bool>);

#[cfg(feature = "rfc9173")]
impl Classifier for Reassembles {
    fn classify(&self, _ctx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
        let mut delta = MetadataDelta::default();
        delta.reassemble = self.0;
        Verdict::Continue(delta)
    }
}

// A filter pack whose Classifier decides reassembly as `decision`.
#[cfg(feature = "rfc9173")]
fn reassembling(decision: Option<bool>) -> Option<FilterPack> {
    let mut pack = FilterPack::new("test");
    pack.ingress_classifier("reassembles", Reassembles(decision));
    Some(pack)
}

// A bundle to `destination` whose `block_type` per-hop block the previous
// node signed where `signed` and encrypted otherwise, the scope leaving the
// primary block out where `primary_excluded`: the bundle and the key.
#[cfg(feature = "rfc9173")]
fn with_protected_per_hop_block(
    destination: &str,
    block_type: Type,
    signed: bool,
    primary_excluded: bool,
) -> (Bytes, Key) {
    let previous: Eid = "ipn:0.2.0".parse().unwrap();
    let scope = ScopeFlags {
        include_primary_block: !primary_excluded,
        ..ScopeFlags::default()
    };
    let body = if block_type == Type::PreviousNode {
        emit(&previous).0
    } else if block_type == Type::BundleAge {
        emit(&5_000u64).0
    } else {
        emit(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 1,
        })
        .0
    };
    let (built, data) = Builder::new("ipn:0.2.1".parse().unwrap(), destination.parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .add_extension_block(block_type)
        .unwrap()
        .build(body.into())
        .with_payload(b"payload".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let number = *built
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block_type)
        .expect("the per-hop block is present")
        .0;
    let (sign_key, enc_key) = generated_keys();
    if signed {
        let mut signer = Signer::new(&built, &data);
        signer
            .sign_block(
                number,
                signer::Context::HMAC_SHA2(scope),
                previous,
                &sign_key,
            )
            .expect("sign the block");
        let signed = signer.rebuild().expect("rebuild the signed bundle");
        (Bytes::from(signed), sign_key)
    } else {
        let mut encryptor = Encryptor::new(&built, &data);
        encryptor
            .encrypt_block(number, EncryptContext::AES_GCM(scope), previous, &enc_key)
            .expect("encrypt the block");
        let encrypted = encryptor.rebuild().expect("rebuild the encrypted bundle");
        (Bytes::from(encrypted), enc_key)
    }
}

// A bundle without a creation time to a destination behind node 1's peer,
// its per-hop blocks under no operation and its 6 KiB payload signed by its
// source: the bundle, the payload and the signing key.
#[cfg(feature = "rfc9173")]
fn with_per_hop_blocks_and_signed_payload() -> (Bytes, Vec<u8>, Key) {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let plaintext: Vec<u8> = (0..6144u32).map(|i| (i % 239) as u8).collect();
    let (built, data) = Builder::new(source.clone(), REMOTE.parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .add_extension_block(Type::PreviousNode)
        .unwrap()
        .build(emit(&"ipn:0.2.0".parse::<Eid>().unwrap()).0.into())
        .add_extension_block(Type::BundleAge)
        .unwrap()
        .build(emit(&5_000u64).0.into())
        .with_hop_count(&HopInfo {
            limit: NonZeroU8::new(64).unwrap(),
            count: 1,
        })
        .with_payload(plaintext.as_slice().into())
        .build(CreationTimestamp::default())
        .unwrap();
    let (sign_key, _) = generated_keys();
    let mut signer = Signer::new(&built, &data);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            source,
            &sign_key,
        )
        .expect("sign the payload");
    let signed = signer.rebuild().expect("rebuild the signed bundle");
    (Bytes::from(signed), plaintext, sign_key)
}

// A bundle without a creation time from ipn:0.9.1 to a local service, its
// Bundle Age (5 s) under no operation and its 6 KiB payload in plaintext,
// reporting to ipn:0.2.1: the bundle and the payload.
#[cfg(feature = "rfc9173")]
fn unclocked_with_bundle_age() -> (Bytes, Vec<u8>) {
    let plaintext: Vec<u8> = (0..6144u32).map(|i| (i % 239) as u8).collect();
    let (_, data) = Builder::new("ipn:0.9.1".parse().unwrap(), LOCAL.parse().unwrap())
        .with_flags(Flags {
            delete_report_requested: true,
            ..Default::default()
        })
        .with_report_to("ipn:0.2.1".parse().unwrap())
        .add_extension_block(Type::BundleAge)
        .unwrap()
        .build(emit(&5_000u64).0.into())
        .with_payload(plaintext.as_slice().into())
        .build(CreationTimestamp::default())
        .unwrap();
    (Bytes::from(data), plaintext)
}

// A BIB over a fragment's payload is checked after reassembly, never against
// the partial payload: fragment 0 carries it (RFC 9171 §5.8), and a relay
// forwards the fragment as received, whole or in segments.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_leaves_a_fragments_plaintext_payload_bib_unchecked() {
    let (inbound, _, keys) = with_protected_payload(REMOTE, true, false);
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let fragment = as_fragment(inbound);

    for segments in [1, 3] {
        let (bpa, saved_rx, _, sent_rx) =
            keyed_node_receiving_in(keys.clone(), None, fragment.clone(), segments).await;
        let stored = stored_from(&saved_rx, &source).await;
        assert_eq!(
            stored.data, fragment,
            "{segments} segments: stored as received"
        );
        let forwarded = forwarded_from(&sent_rx, &source).await;
        assert_eq!(forwarded.bundle.primary.id, stored.bundle.primary.id);
        bpa.shutdown().await;
    }
}

// RFC 9172 §5.2: the reassembled bundle keeps fragment 0's BIB over the
// restored payload and is stored without it once the check passes.
// Fragment 1 is received once fragment 0 is retained for reassembly.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_destination_verifies_a_signed_payload_once_reassembled() {
    let (inbound, plaintext, keys) = with_protected_payload(LOCAL, true, false);
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let (first, second) = fragments(&inbound, 4000);
    let (retentions, retained_rx) = FragmentRetentions::new();
    let (bpa, cla, saved_rx, _, _) = keyed_node(keys, None, Some(retentions)).await;

    receive_in(&cla, first.clone(), 1).await;
    assert_eq!(
        stored_from(&saved_rx, &source).await.data,
        first,
        "fragment 0 is stored as received"
    );
    assert!(retained(&retained_rx).await.fragment_info.is_some());
    receive_in(&cla, second, 3).await;

    let reassembled = stored_whole_from(&saved_rx, &source).await;
    assert_eq!(
        reassembled.bundle.blocks[&1].payload(&reassembled.data),
        Some(plaintext.as_slice())
    );
    assert_eq!(
        reassembled.bibs.len(),
        1,
        "the whole carries fragment 0's BIB over the payload"
    );
    let accepted = stored_whole_from(&saved_rx, &source).await;
    assert_eq!(
        accepted.bundle.blocks[&1].payload(&accepted.data),
        Some(plaintext.as_slice())
    );
    assert!(
        accepted.bibs.is_empty() && accepted.bcbs.is_empty(),
        "the destination accepted the whole's operation"
    );
    bpa.shutdown().await;
}

// A fragment tampered in transit fails the check the destination makes over
// the reassembled whole: the bundle is deleted as it re-enters reception,
// "Failed security operation", and nothing of it is left in storage.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_tampered_fragment_fails_the_check_over_the_reassembled_payload() {
    let (inbound, _, keys) = with_protected_crcless_payload(LOCAL, true, false);
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let (first, second) = fragments(&inbound, 4000);
    // The last byte of the second fragment's payload: the value changes,
    // and the fragment, carrying no CRC, still parses.
    let tampered = {
        let parsed = parse(second).unwrap();
        let mut data = parsed.data.to_vec();
        let last = usize::try_from(parsed.bundle.blocks[&1].payload_range().end).unwrap() - 1;
        data[last] ^= 0x01;
        Bytes::from(data)
    };
    let (retentions, retained_rx) = FragmentRetentions::new();
    let (bpa, cla, saved_rx, deleted_rx, sent_rx) = keyed_node(keys, None, Some(retentions)).await;

    receive_in(&cla, first, 1).await;
    retained(&retained_rx).await;
    receive_in(&cla, tampered, 1).await;

    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::FailedSecurityOperation
    );
    bpa.shutdown().await;
    assert!(nothing_left_from(&saved_rx, &deleted_rx, &source));
}

// The source signs then encrypts the payload, the BIB under the same BCB:
// the reassembled bundle keeps fragment 0's BCB and BIB over the restored
// ciphertext and is stored decrypted and verified, without them.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_destination_decrypts_an_encrypted_payload_once_reassembled() {
    let (inbound, plaintext, keys) = with_protected_payload(LOCAL, true, true);
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let (first, second) = fragments(&inbound, 4000);
    let (retentions, retained_rx) = FragmentRetentions::new();
    let (bpa, cla, saved_rx, _, _) = keyed_node(keys, None, Some(retentions)).await;

    receive_in(&cla, first, 1).await;
    retained(&retained_rx).await;
    receive_in(&cla, second, 3).await;

    let reassembled = stored_whole_from(&saved_rx, &source).await;
    assert!(
        !reassembled.bcbs.is_empty() && reassembled.bundle.blocks[&1].bcb.is_some(),
        "the whole carries fragment 0's BCB over the payload"
    );
    assert_ne!(
        reassembled.bundle.blocks[&1].payload(&reassembled.data),
        Some(plaintext.as_slice()),
        "the restored payload is the ciphertext"
    );
    let accepted = stored_whole_from(&saved_rx, &source).await;
    assert_eq!(
        accepted.bundle.blocks[&1].payload(&accepted.data),
        Some(plaintext.as_slice())
    );
    assert!(accepted.bibs.is_empty() && accepted.bcbs.is_empty());
    bpa.shutdown().await;
}

// A fragment's per-hop blocks are the forwarder's writes to it, so they are
// processed as any bundle's (RFC 9171 §5.4). Acceptance fails without the
// key or when the signature covers the primary block as before fragmentation.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_fragments_per_hop_blocks_are_accepted_as_any_bundles() {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    for (block_type, signed, primary_excluded, held) in [
        (Type::PreviousNode, true, true, true),
        (Type::BundleAge, false, true, true),
        (Type::HopCount, true, true, true),
        (Type::HopCount, false, true, true),
        (Type::PreviousNode, true, true, false),
        (Type::PreviousNode, true, false, true),
    ] {
        let accepted = held && primary_excluded;
        let case = format!(
            "{block_type:?} signed {signed}, primary excluded {primary_excluded}, key held {held}"
        );
        let (inbound, key) =
            with_protected_per_hop_block(REMOTE, block_type, signed, primary_excluded);
        let fragment = as_fragment(inbound);
        let keys = if held { vec![key] } else { Vec::new() };
        let (bpa, saved_rx, sent_rx) = keyed_node_receiving(keys, None, fragment).await;

        let stored = stored_from(&saved_rx, &source).await;
        assert!(stored.bundle.primary.id.fragment_info.is_some(), "{case}");
        assert!(stored.bibs.is_empty() && stored.bcbs.is_empty(), "{case}");
        let block = stored
            .bundle
            .blocks
            .values()
            .find(|b| b.block_type == block_type);
        if accepted {
            let value = block
                .expect("the accepted block stays")
                .payload(&stored.data)
                .expect("the block is resident");
            let received: Vec<u8> = if block_type == Type::PreviousNode {
                emit(&"ipn:0.2.0".parse::<Eid>().unwrap()).0
            } else if block_type == Type::BundleAge {
                emit(&5_000u64).0
            } else {
                emit(&HopInfo {
                    limit: NonZeroU8::new(64).unwrap(),
                    count: 1,
                })
                .0
            };
            assert_eq!(value, received.as_slice(), "{case}");
        } else {
            assert!(block.is_none(), "{case}: the block is discarded");
        }
        let forwarded = forwarded_from(&sent_rx, &source).await;
        assert_eq!(
            forwarded.bundle.primary.id, stored.bundle.primary.id,
            "{case}"
        );
        bpa.shutdown().await;
    }
}

// The source's BIB, under the source's BCB, is not read on the Previous
// Node's account, so it is carried in fragment 0 untouched to reassembly,
// where its BCB can authenticate again.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_fragments_source_bib_is_not_read_on_a_per_hop_blocks_account() {
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let (inbound, keys) = with_protected_payload_and_previous_node(ScopeFlags {
        include_primary_block: false,
        ..ScopeFlags::default()
    });
    let received = parse(inbound.clone()).unwrap();
    let bib = *received
        .bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::BlockIntegrity)
        .expect("the source's BIB is present")
        .0;
    let fragment = as_fragment(inbound);
    let (bpa, saved_rx, _) = keyed_node_receiving(keys, None, fragment).await;

    let stored = stored_from(&saved_rx, &source).await;
    assert!(stored.bundle.primary.id.fragment_info.is_some());
    let previous_node = stored
        .bundle
        .blocks
        .values()
        .find(|b| b.block_type == Type::PreviousNode)
        .expect("the Previous Node is accepted and kept");
    assert!(
        previous_node.bcb.is_none(),
        "the Previous Node is stored in plaintext"
    );
    assert!(
        stored.bundle.blocks[&bib].bcb.is_some(),
        "the source's BIB stays encrypted in the fragment"
    );
    assert!(
        stored.bundle.blocks[&1].bcb.is_some(),
        "the payload stays encrypted in the fragment"
    );
    bpa.shutdown().await;
}

// RFC 9171 §5.4: a transit fragment's per-hop blocks are rewritten as any
// bundle's, and the operation over its payload is left for the node that
// reassembles the bundle to check.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_relay_forwards_a_fragment_with_its_per_hop_blocks_replaced() {
    let (inbound, plaintext, key) = with_per_hop_blocks_and_signed_payload();
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let fragment = as_fragment(inbound);
    let (bpa, saved_rx, sent_rx) = keyed_node_receiving(vec![key], None, fragment.clone()).await;

    assert_eq!(
        stored_from(&saved_rx, &source).await.data,
        fragment,
        "stored as received"
    );
    let forwarded = forwarded_from(&sent_rx, &source).await;
    assert!(forwarded.bundle.primary.id.fragment_info.is_some());
    let block = |block_type: Type| {
        forwarded
            .bundle
            .blocks
            .values()
            .find(|b| b.block_type == block_type)
            .expect("the block is present")
            .payload(&forwarded.data)
            .expect("the block is resident")
    };
    let previous_node: Eid =
        hardy_cbor::decode::parse(block(Type::PreviousNode)).expect("a node ID");
    assert_eq!(
        previous_node,
        "ipn:0.1.0".parse().unwrap(),
        "the Previous Node names this node"
    );
    let age: u64 = hardy_cbor::decode::parse(block(Type::BundleAge)).expect("an age");
    assert!(age >= 5_000, "the Bundle Age advanced: {age}");
    let hops: HopInfo = hardy_cbor::decode::parse(block(Type::HopCount)).expect("a hop count");
    assert_eq!(hops.count, 2, "the Hop Count incremented");
    assert_eq!(
        forwarded.bundle.blocks[&1].payload(&forwarded.data),
        Some(plaintext.as_slice())
    );
    assert!(
        matches!(forwarded.bundle.blocks[&1].bib, BibCoverage::Some(_)),
        "the payload's BIB travels"
    );
    bpa.shutdown().await;
}

// A fragment without a creation time passes the lifetime admission check on
// its Bundle Age, under no operation, to reassembly: the whole, with
// fragment 0's Bundle Age as received, is stored.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn an_unclocked_fragment_passes_admission_to_reassembly() {
    let (inbound, plaintext) = unclocked_with_bundle_age();
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    let (first, second) = fragments(&inbound, 4000);
    let (retentions, retained_rx) = FragmentRetentions::new();
    let (bpa, cla, saved_rx, _, _) = keyed_node(Vec::new(), None, Some(retentions)).await;

    receive_in(&cla, first, 1).await;
    retained(&retained_rx).await;
    receive_in(&cla, second, 1).await;

    let reassembled = stored_whole_from(&saved_rx, &source).await;
    assert!(!reassembled.bundle.primary.id.timestamp.is_clocked());
    assert_eq!(
        reassembled.per_hop.bundle_age,
        ExtensionBlock::Decoded(5_000.into())
    );
    assert_eq!(
        reassembled.bundle.blocks[&1].payload(&reassembled.data),
        Some(plaintext.as_slice())
    );
    bpa.shutdown().await;
}

// An ADU over the size cap is never rebuilt: the whole would be held in
// memory only to be refused by the cap at reception. Each fragment is
// dropped as it arrives, reported as "Depleted storage".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_fragment_of_an_adu_over_the_size_cap_is_dropped() {
    let (inbound, _) = unclocked_with_bundle_age();
    let source: Eid = "ipn:0.9.1".parse().unwrap();
    // Each fragment is under the cap; the 6 KiB ADU is over it.
    let (first, second) = fragments(&inbound, 3072);
    let (bpa, cla, saved_rx, _, sent_rx) =
        keyed_node_under(NonZeroU64::new(4096), Vec::new(), None, None).await;

    receive_in(&cla, first, 1).await;
    let status = sent_status_report(&sent_rx).await;
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::DepletedStorage);

    receive_in(&cla, second, 1).await;
    let status = sent_status_report(&sent_rx).await;
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::DepletedStorage);

    bpa.shutdown().await;
    assert!(
        saved_rx.try_iter().all(|data| {
            let stored = parse(data).expect("a stored bundle parses");
            stored.bundle.primary.id.source != source
                || stored.bundle.primary.id.fragment_info.is_some()
        }),
        "nothing whole is stored"
    );
}

// A rebuilt whole the size cap refuses, its ADU under the cap, is deleted
// and reported as "Depleted storage".
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_reassembled_bundle_over_the_size_cap_is_reported() {
    let (inbound, plaintext) = unclocked_with_bundle_age();
    let (first, second) = fragments(&inbound, 3072);
    // The ADU and each fragment are under the cap; the whole is over it.
    let adu = u64::try_from(plaintext.len()).unwrap();
    let whole = u64::try_from(inbound.len()).unwrap();
    let cap = adu.midpoint(whole);
    let (retentions, retained_rx) = FragmentRetentions::new();
    let (bpa, cla, _, _, sent_rx) =
        keyed_node_under(NonZeroU64::new(cap), Vec::new(), None, Some(retentions)).await;

    receive_in(&cla, first, 1).await;
    retained(&retained_rx).await;
    receive_in(&cla, second, 1).await;
    let status = sent_status_report(&sent_rx).await;
    assert!(status.deleted.is_some(), "deletion asserted");
    assert_eq!(status.reason, ReasonCode::DepletedStorage);

    bpa.shutdown().await;
}

// A Classifier claims a transit fragment set for reassembly here
// (`MetadataDelta::reassemble`): the fragments are held, and the whole is
// rebuilt and forwarded as routed, the operation over its payload untouched.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_classifier_claims_a_transit_fragment_set_for_reassembly() {
    let (inbound, plaintext, keys) = with_protected_payload(REMOTE, true, false);
    let source: Eid = "ipn:0.2.1".parse().unwrap();
    let (first, second) = fragments(&inbound, 4000);
    let (retentions, retained_rx) = FragmentRetentions::new();
    let (bpa, cla, _, _, sent_rx) =
        keyed_node(keys, reassembling(Some(true)), Some(retentions)).await;

    receive_in(&cla, first, 1).await;
    retained(&retained_rx).await;
    receive_in(&cla, second, 1).await;

    let forwarded = forwarded_from(&sent_rx, &source).await;
    assert!(
        forwarded.bundle.primary.id.fragment_info.is_none(),
        "the whole is forwarded"
    );
    assert_eq!(
        forwarded.bundle.blocks[&1].payload(&forwarded.data),
        Some(plaintext.as_slice())
    );
    assert_eq!(forwarded.bibs.len(), 1, "a relay accepts nothing");
    bpa.shutdown().await;
}

// A Classifier declines to reassemble a fragment addressed here: it is
// dropped in the admission checks and reported, and nothing is stored,
// since a raw fragment is never delivered.
#[cfg(feature = "rfc9173")]
#[tokio::test]
async fn a_classifier_declines_a_fragment_addressed_here() {
    let (inbound, _, keys) = with_protected_payload(LOCAL, true, false);
    let fragment = as_fragment(inbound);
    let (bpa, saved_rx, sent_rx) =
        keyed_node_receiving(keys, reassembling(Some(false)), fragment).await;
    assert_eq!(
        deletion_reason(&sent_rx).await,
        ReasonCode::NoAdditionalInformation
    );
    bpa.shutdown().await;
    assert_never_stored(&saved_rx, &"ipn:0.2.1".parse().unwrap());
}
