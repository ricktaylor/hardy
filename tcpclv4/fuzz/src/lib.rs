// Shared infrastructure for TCPCLv4 fuzz targets.
//
// Provides a mock BPA and CLA setup that can be used by both the passive
// (listener) and active (connector) fuzz targets.

use std::{net::SocketAddr, sync::Arc};

use hardy_bpa::{
    async_trait, cla,
    registration::BpaRegistration,
    services::{self, Application, Service},
};
// Aliased: `Service` is the trait a service implements.
use hardy_bpv7::eid::{Eid, NodeId, Service as ServiceId};

// A mock CLA Sink that accepts everything and discards it.
//
// Dispatched bundles are silently dropped. Peer add/remove always succeeds.
pub struct MockSink;

#[async_trait]
impl cla::Sink for MockSink {
    async fn unregister(&self) {}

    async fn dispatch(
        &self,
        _peer_node: Option<&NodeId>,
        _peer_addr: Option<&cla::ClaAddress>,
        _stream: &mut dyn hardy_bpa::stream::Receiver<hardy_bpa::cla::Segment>,
    ) -> cla::Result<cla::Acceptance> {
        Ok(cla::Acceptance::Accepted)
    }

    async fn add_peer(
        &self,
        _cla_addr: cla::ClaAddress,
        _node_ids: &[NodeId],
    ) -> cla::Result<bool> {
        Ok(true)
    }

    async fn remove_peer(&self, _cla_addr: &cla::ClaAddress) -> cla::Result<bool> {
        Ok(true)
    }

    async fn transfer_outcome(
        &self,
        _bundle_id: &hardy_bpv7::bundle::Id,
        _outcome: cla::TransferOutcome,
    ) -> cla::Result<()> {
        Ok(())
    }
}

// A mock BPA that registers CLAs by immediately calling `on_register` with a
// `MockSink` and a default node ID.
pub struct MockBpa;

#[async_trait]
impl BpaRegistration for MockBpa {
    async fn register_cla(
        &self,
        _name: String,
        cla: Arc<dyn cla::Cla>,
        _policy: Option<Arc<dyn hardy_bpa::policy::FlowControllerFactory>>,
        _init: cla::ClaInit,
    ) -> cla::Result<Vec<NodeId>> {
        let node_ids = vec![NodeId::Ipn(hardy_bpv7::eid::IpnNodeId {
            allocator_id: 0,
            node_number: 1,
        })];
        cla.on_register(Box::new(MockSink), &node_ids, None).await;
        Ok(node_ids)
    }

    async fn register_routing_agent(
        &self,
        _name: String,
        _agent: Arc<dyn hardy_bpa::routing::RoutingAgent>,
    ) -> hardy_bpa::routing::Result<Vec<NodeId>> {
        unimplemented!("not needed for CLA fuzzing")
    }

    async fn register_service(
        &self,
        _service_id: hardy_bpv7::eid::Service,
        _service: Arc<dyn hardy_bpa::services::Service>,
    ) -> hardy_bpa::services::Result<hardy_bpv7::eid::Eid> {
        unimplemented!("not needed for CLA fuzzing")
    }

    async fn register_application(
        &self,
        _service_id: hardy_bpv7::eid::Service,
        _application: Arc<dyn hardy_bpa::services::Application>,
    ) -> hardy_bpa::services::Result<hardy_bpv7::eid::Eid> {
        unimplemented!("not needed for CLA fuzzing")
    }

    async fn register_service_endpoints(
        &self,
        _service_ids: &[ServiceId],
        _service: Arc<dyn Service>,
    ) -> services::Result<Vec<Eid>> {
        unimplemented!("not needed for CLA fuzzing")
    }

    async fn register_application_endpoints(
        &self,
        _service_ids: &[ServiceId],
        _application: Arc<dyn Application>,
    ) -> services::Result<Vec<Eid>> {
        unimplemented!("not needed for CLA fuzzing")
    }

    async fn register_dynamic_service(
        &self,
        _service: Arc<dyn hardy_bpa::services::Service>,
    ) -> hardy_bpa::services::Result<hardy_bpv7::eid::Eid> {
        unimplemented!("not needed for CLA fuzzing")
    }

    async fn register_dynamic_application(
        &self,
        _application: Arc<dyn hardy_bpa::services::Application>,
    ) -> hardy_bpa::services::Result<hardy_bpv7::eid::Eid> {
        unimplemented!("not needed for CLA fuzzing")
    }
}

// The listen address for the passive (listener) fuzz target. The active target
// binds its own ephemeral port, so this is the only fixed port in the harness.
//
// Defaults to `[::1]:4556`. Override with `FUZZ_LISTEN_ADDR` env var
// to avoid port conflicts in CI or parallel fuzzing (e.g., `FUZZ_LISTEN_ADDR=[::1]:0`).
pub fn fuzz_addr() -> SocketAddr {
    std::env::var("FUZZ_LISTEN_ADDR")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(SocketAddr::V6(std::net::SocketAddrV6::new(
            std::net::Ipv6Addr::LOCALHOST,
            4556,
            0,
            0,
        )))
}

// Builder tuned for fuzzing — the shortest timeouts the builder accepts,
// to keep corpus replay (coverage) fast. `contact_timeout` is in whole
// seconds, so 1 is the floor.
fn fuzz_builder() -> hardy_tcpclv4::builder::Tcpclv4Builder {
    hardy_tcpclv4::Tcpclv4::builder()
        .contact_timeout(
            hardy_tcpclv4::ContactTimeout::new(1).expect("1 second is a valid timeout"),
        )
        .no_keepalive()
}

// Create a TCPCLv4 CLA with default settings, registered against a mock
// BPA, listening on `fuzz_addr()`.
pub async fn setup_listener() -> Arc<hardy_tcpclv4::Tcpclv4> {
    let cla = Arc::new(
        fuzz_builder()
            .listen(fuzz_addr())
            .build()
            .expect("failed to bind the fuzz listener"),
    );

    MockBpa
        .register_cla(
            "fuzz-tcpclv4".to_string(),
            cla.clone(),
            None,
            cla::ClaInit::default(),
        )
        .await
        .expect("CLA registration should not fail");

    cla
}

// Create a TCPCLv4 CLA with no listener (for active/connect fuzzing).
// The CLA is registered against a mock BPA and ready to `connect()`.
pub async fn setup_connector() -> Arc<hardy_tcpclv4::Tcpclv4> {
    let cla = Arc::new(
        fuzz_builder()
            .build()
            .expect("a plaintext build cannot fail"),
    );

    MockBpa
        .register_cla(
            "fuzz-tcpclv4-active".to_string(),
            cla.clone(),
            None,
            cla::ClaInit::default(),
        )
        .await
        .expect("CLA registration should not fail");

    cla
}
