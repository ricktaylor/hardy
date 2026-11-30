//! CLA client proxy tests (CLA-CLI-01 through CLA-CLI-06).
//!
//! Verify the CLA client correctly maps Rust trait calls to cla.proto
//! messages via the gRPC proxy.

mod common;

use common::{MockBpa, Registered};
use core::num::{NonZeroU32, NonZeroU64};
use hardy_bpa::async_trait;
use hardy_bpa::bpa::BpaRegistration as _;
use hardy_bpa::cla::{
    self, Address, ClaInit, Context, Factory, ForwardOutcome, Sink, Terms, factory_fn,
};
use hardy_bpa::node_ids::NodeIds;
use hardy_bpv7::eid::NodeId;
use hardy_proto::client::RemoteBpa;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

// A mock CLA that records the context it was built from and the forward
// requests the BPA pushes at it.
struct MockCla {
    sink: Arc<dyn Sink>,
    node_ids: Arc<NodeIds>,
    terms: Terms,
    forwarded: AtomicBool,
    // Answer Accepted (deferring the outcome) instead of Sent.
    defer: bool,
}

impl MockCla {
    // A mock answering every forward terminally.
    fn factory(registered: Arc<Registered<Self>>) -> impl Factory {
        Self::build(ClaInit::default(), false, registered)
    }

    // A mock declaring `init`, for the registration round trip.
    fn declaring(init: ClaInit, registered: Arc<Registered<Self>>) -> impl Factory {
        Self::build(init, false, registered)
    }

    // A mock answering every forward Accepted, resolving the transfer
    // later through the sink.
    fn deferring(registered: Arc<Registered<Self>>) -> impl Factory {
        Self::build(ClaInit::default(), true, registered)
    }

    fn build(init: ClaInit, defer: bool, registered: Arc<Registered<Self>>) -> impl Factory {
        factory_fn(init, move |cx: Context| {
            let cla = Arc::new(Self {
                sink: cx.sink,
                node_ids: cx.node_ids,
                terms: cx.terms,
                forwarded: AtomicBool::new(false),
                defer,
            });
            registered.set(&cla);
            Ok(cla)
        })
    }

    fn is_forwarded(&self) -> bool {
        self.forwarded.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl cla::Cla for MockCla {
    async fn forward(
        &self,
        _queue: Option<u32>,
        _cla_addr: &Address,
        _bundle_id: &hardy_bpv7::bundle::Id,
        _total_len: u64,
        _stream: &mut dyn hardy_bpa::stream::Receiver<hardy_bpa::cla::Segment>,
    ) -> cla::Result<ForwardOutcome> {
        self.forwarded.store(true, Ordering::Relaxed);
        Ok(if self.defer {
            ForwardOutcome::Accepted
        } else {
            ForwardOutcome::Sent
        })
    }
}

// CLA-CLI-01: Register CLA, receive node IDs.
#[tokio::test]
async fn cla_cli_01_registration() {
    let bpa = Arc::new(MockBpa::new());
    let (grpc_addr, server_tasks) = common::start_server(&bpa, &["cla"]).await;

    let registered = Registered::empty();
    RemoteBpa::new(grpc_addr)
        .register_cla("test-cla", Box::new(MockCla::factory(registered.clone())))
        .await
        .expect("registration should succeed");
    let cla = registered.get();

    assert!(
        !Vec::<NodeId>::from(cla.node_ids.as_ref()).is_empty(),
        "should receive at least one node ID"
    );

    // Clean up
    cla.sink.unregister().await;
    server_tasks.shutdown().await;
}

// CLA-CLI-02: Dispatch bundle from CLA to BPA.
#[tokio::test]
async fn cla_cli_02_dispatch_bundle() {
    let bpa = Arc::new(MockBpa::new());
    let (grpc_addr, server_tasks) = common::start_server(&bpa, &["cla"]).await;

    let registered = Registered::empty();
    RemoteBpa::new(grpc_addr)
        .register_cla("test-cla", Box::new(MockCla::factory(registered.clone())))
        .await
        .expect("registration should succeed");
    let cla = registered.get();

    let mut bundle_data = hardy_bpa::Bytes::from_static(b"\x9f\x89\x07\x00\x00\x82\x01\x00");
    assert_eq!(
        cla.sink
            .dispatch(None, None, &mut bundle_data)
            .await
            .expect("dispatch should succeed"),
        hardy_bpa::cla::Acceptance::Accepted
    );

    // Clean up
    cla.sink.unregister().await;
    server_tasks.shutdown().await;
}

// CLA-CLI-03: Forward bundle from BPA to CLA.
//
// The BPA calls `forward()` on the server-side RemoteCla, which
// proxies the request to the client-side MockCla.
#[tokio::test]
async fn cla_cli_03_forward_bundle() {
    let bpa = Arc::new(MockBpa::new());
    let (grpc_addr, server_tasks) = common::start_server(&bpa, &["cla"]).await;

    let registered = Registered::empty();
    RemoteBpa::new(grpc_addr)
        .register_cla("test-cla", Box::new(MockCla::factory(registered.clone())))
        .await
        .expect("registration should succeed");
    let cla = registered.get();

    assert!(!cla.is_forwarded());

    // The BPA pushes a forward request via the server-side CLA proxy
    let server_cla = bpa
        .last_cla
        .lock()
        .clone()
        .expect("BPA should have the server-side CLA");

    let addr = Address::Tcp("127.0.0.1:4556".parse().unwrap());
    let mut bundle = hardy_bpa::Bytes::from_static(b"\x9f\x89\x07\x00\x00");
    let total_len = bundle.len() as u64;
    let bundle_id = hardy_bpv7::bundle::Id {
        source: "ipn:0.9.1".parse().unwrap(),
        timestamp: hardy_bpv7::creation_timestamp::CreationTimestamp::now(),
        fragment_info: None,
    };
    let result = server_cla
        .forward(None, &addr, &bundle_id, total_len, &mut bundle)
        .await
        .expect("forward should succeed");

    assert!(
        matches!(result, ForwardOutcome::Sent),
        "forward should return Sent"
    );
    assert!(
        cla.is_forwarded(),
        "MockCla should have received the forward request"
    );

    // Clean up
    cla.sink.unregister().await;
    server_tasks.shutdown().await;
}

// CLA-CLI-04: Add peer.
#[tokio::test]
async fn cla_cli_04_add_peer() {
    let bpa = Arc::new(MockBpa::new());
    let (grpc_addr, server_tasks) = common::start_server(&bpa, &["cla"]).await;

    let registered = Registered::empty();
    RemoteBpa::new(grpc_addr)
        .register_cla("test-cla", Box::new(MockCla::factory(registered.clone())))
        .await
        .expect("registration should succeed");
    let cla = registered.get();

    let addr = Address::Tcp("192.168.1.1:4556".parse().unwrap());
    let peer_node: NodeId = "ipn:2.0".parse().unwrap();
    let added = cla
        .sink
        .add_peer(addr, &[peer_node])
        .await
        .expect("add_peer should succeed");

    assert!(added, "peer should be added");

    // Clean up
    cla.sink.unregister().await;
    server_tasks.shutdown().await;
}

// CLA-CLI-05: Remove peer.
#[tokio::test]
async fn cla_cli_05_remove_peer() {
    let bpa = Arc::new(MockBpa::new());
    let (grpc_addr, server_tasks) = common::start_server(&bpa, &["cla"]).await;

    let registered = Registered::empty();
    RemoteBpa::new(grpc_addr)
        .register_cla("test-cla", Box::new(MockCla::factory(registered.clone())))
        .await
        .expect("registration should succeed");
    let cla = registered.get();

    let addr = Address::Tcp("192.168.1.1:4556".parse().unwrap());
    let removed = cla
        .sink
        .remove_peer(&addr)
        .await
        .expect("remove_peer should succeed");

    assert!(removed, "peer should be removed");

    // Clean up
    cla.sink.unregister().await;
    server_tasks.shutdown().await;
}

// CLA-CLI-06: Deferred transfer outcome round trip.
// A CLA answers Accepted to a forward and later resolves the transfer with
// a TransferOutcomeRequest carrying the same bundle id.
#[tokio::test]
async fn cla_cli_06_deferred_outcome() {
    let bpa = Arc::new(MockBpa::new());
    let (grpc_addr, server_tasks) = common::start_server(&bpa, &["cla"]).await;

    let registered = Registered::empty();
    RemoteBpa::new(grpc_addr)
        .register_cla("test-cla", Box::new(MockCla::deferring(registered.clone())))
        .await
        .expect("registration should succeed");
    let cla = registered.get();

    let server_cla = bpa
        .last_cla
        .lock()
        .clone()
        .expect("BPA should have the server-side CLA");

    // The forward is answered Accepted: ownership transferred, no outcome yet.
    let addr = Address::Tcp("127.0.0.1:4556".parse().unwrap());
    let mut bundle = hardy_bpa::Bytes::from_static(b"\x9f\x89\x07\x00\x00");
    let total_len = bundle.len() as u64;
    let bundle_id = hardy_bpv7::bundle::Id {
        source: "ipn:0.9.2".parse().unwrap(),
        timestamp: hardy_bpv7::creation_timestamp::CreationTimestamp::now(),
        fragment_info: None,
    };
    let result = server_cla
        .forward(None, &addr, &bundle_id, total_len, &mut bundle)
        .await
        .expect("forward should succeed");
    assert!(
        matches!(result, ForwardOutcome::Accepted),
        "forward should return Accepted"
    );
    let sink = bpa
        .last_cla_sink
        .lock()
        .clone()
        .expect("BPA should have the CLA sink");
    assert!(
        sink.outcomes().is_empty(),
        "No outcome should have been reported yet"
    );

    // The CLA resolves the transfer; the outcome arrives at the BPA sink
    // keyed by the same bundle id. The call is correlated, so the outcome is
    // recorded by the time it returns.
    cla.sink
        .report_transfer(&bundle_id, cla::TransferOutcome::Completed)
        .await
        .expect("report_transfer should succeed");

    assert_eq!(
        sink.outcomes(),
        vec![(bundle_id, cla::TransferOutcome::Completed)],
        "The BPA should have received the outcome"
    );

    // Clean up
    cla.sink.unregister().await;
    server_tasks.shutdown().await;
}

// CLA-CLI-07: the registration declarations round-trip the wire: the whole
// `ClaInit` (address type, lane count, and declared limit) reaches the
// BPA's registrar, and the terms the BPA settles come back in the response
// and reach the CLA's context. Declared and settled limits are distinct
// values, so a relay that echoes the wrong side cannot pass.
#[tokio::test]
async fn cla_cli_07_declarations_round_trip() {
    let lanes = NonZeroU32::new(4).unwrap();
    let declared = NonZeroU64::new(1024 * 1024).unwrap();
    let settled = NonZeroU64::new(512 * 1024).unwrap();

    let bpa = Arc::new(MockBpa::with_max_bundle_size(settled));
    let (grpc_addr, server_tasks) = common::start_server(&bpa, &["cla"]).await;

    let registered = Registered::empty();
    RemoteBpa::new(grpc_addr)
        .register_cla(
            "test-cla",
            Box::new(MockCla::declaring(
                ClaInit {
                    address_type: Some(cla::AddressType::Tcp),
                    lane_count: Some(lanes),
                    max_bundle_size: Some(declared),
                },
                registered.clone(),
            )),
        )
        .await
        .expect("registration should succeed");
    let cla = registered.get();

    let init = (*bpa.declared_init.lock()).expect("The BPA should have seen a declaration");
    assert_eq!(init.address_type, Some(cla::AddressType::Tcp));
    assert_eq!(init.lane_count, Some(lanes));
    assert_eq!(init.max_bundle_size, Some(declared));

    assert_eq!(
        cla.terms,
        Terms {
            lane_count: Some(lanes),
            max_bundle_size: Some(settled),
        },
        "The CLA should receive the terms the BPA settled"
    );

    // Clean up
    cla.sink.unregister().await;
    server_tasks.shutdown().await;
}

// CLA-CLI-08: an empty `ClaInit` round-trips as absent in both directions:
// every declaration reaches the BPA as None, and a BPA that settles no
// limit reaches the CLA as None (the same decode an old, pre-field BPA's
// response produces).
#[tokio::test]
async fn cla_cli_08_absent_declarations_round_trip_as_none() {
    let bpa = Arc::new(MockBpa::new());
    let (grpc_addr, server_tasks) = common::start_server(&bpa, &["cla"]).await;

    let registered = Registered::empty();
    RemoteBpa::new(grpc_addr)
        .register_cla("test-cla", Box::new(MockCla::factory(registered.clone())))
        .await
        .expect("registration should succeed");
    let cla = registered.get();

    let init = (*bpa.declared_init.lock()).expect("The BPA should have seen a declaration");
    assert_eq!(init.address_type, None);
    assert_eq!(init.lane_count, None);
    assert_eq!(init.max_bundle_size, None);

    assert_eq!(
        cla.terms,
        Terms::default(),
        "The CLA should see no settled terms"
    );

    // Clean up
    cla.sink.unregister().await;
    server_tasks.shutdown().await;
}
