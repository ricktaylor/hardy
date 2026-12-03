use alloc::sync::Arc;
use hardy_async::async_trait;
// Aliased: `services::Service` is the trait registered here.
use hardy_bpv7::eid::{Eid, NodeId, Service as ServiceId};
#[cfg(feature = "instrument")]
use tracing::instrument;

use crate::{
    builder::BpaBuilder,
    cla::{self, Cla, ClaInit, registry::ClaRegistry},
    dispatcher::Dispatcher,
    node_ids::NodeIds,
    otel_metrics,
    policy::FlowControllerFactory,
    routing::{self, Rib, RoutingAgent},
    services::{self, Application, Service, registry::ServiceRegistry},
    storage::store::Store,
};

/// The registration surface of a BPA, local or remote.
///
/// A component receives its sink in `on_register` and stores it for its
/// active lifetime: a dropped sink unregisters the component. After
/// unregistration every sink operation fails with the surface's
/// `Disconnected` error, so `on_unregister` does the component's own
/// cleanup only. CLAs implement [`cla::Cla`], routing agents
/// [`routing::RoutingAgent`] (or use [`routing::StaticRoutingAgent`]),
/// services [`services::Service`] or [`services::Application`].
#[async_trait]
pub trait BpaRegistration: Send + Sync {
    /// Registers a convergence-layer adapter under the unique `name`, and
    /// returns the BPA's node IDs.
    ///
    /// Implementations drive [`cla::Cla::on_register`] to completion before
    /// returning. `init` is snapshotted at registration; its
    /// `max_bundle_size` is folded with the BPA's own cap into the value
    /// `on_register` delivers, while dispatch enforces the BPA's cap alone.
    async fn register_cla(
        &self,
        name: String,
        cla: Arc<dyn Cla>,
        policy: Option<Arc<dyn FlowControllerFactory>>,
        init: ClaInit,
    ) -> cla::Result<Vec<NodeId>>;

    /// Registers a low-level service, and returns its endpoint ID.
    async fn register_service(
        &self,
        service_id: ServiceId,
        service: Arc<dyn Service>,
    ) -> services::Result<Eid>;

    /// Registers a payload-level application, and returns its endpoint ID.
    async fn register_application(
        &self,
        service_id: ServiceId,
        application: Arc<dyn Application>,
    ) -> services::Result<Eid>;

    /// Registers a low-level service under a dynamically assigned service
    /// ID, and returns its endpoint ID.
    async fn register_dynamic_service(&self, service: Arc<dyn Service>) -> services::Result<Eid>;

    /// Registers a payload-level application under a dynamically assigned
    /// service ID, and returns its endpoint ID.
    async fn register_dynamic_application(
        &self,
        application: Arc<dyn Application>,
    ) -> services::Result<Eid>;

    /// Registers a routing agent under the unique `name`, the source its
    /// routes are recorded under, and returns the BPA's node IDs.
    async fn register_routing_agent(
        &self,
        name: String,
        agent: Arc<dyn RoutingAgent>,
    ) -> routing::Result<Vec<NodeId>>;
}

/// The Bundle Processing Agent (RFC 9171), built by [`BpaBuilder`].
pub struct Bpa {
    node_ids: Arc<NodeIds>,
    store: Arc<Store>,
    rib: Arc<Rib>,
    cla_registry: Arc<ClaRegistry>,
    service_registry: Arc<ServiceRegistry>,
    dispatcher: Arc<Dispatcher>,
}

impl Bpa {
    pub(crate) fn from_parts(
        node_ids: Arc<NodeIds>,
        store: Arc<Store>,
        rib: Arc<Rib>,
        cla_registry: Arc<ClaRegistry>,
        service_registry: Arc<ServiceRegistry>,
        dispatcher: Arc<Dispatcher>,
    ) -> Self {
        Self {
            node_ids,
            store,
            rib,
            cla_registry,
            service_registry,
            dispatcher,
        }
    }

    /// Returns a builder holding the default configuration.
    pub fn builder() -> BpaBuilder {
        BpaBuilder::new()
    }

    /// Starts the BPA.
    ///
    /// With `recover_storage`, storage recovery runs to completion first:
    /// its checkpoint resets assume a quiescent store, so CLAs and services
    /// are registered only after `start` resolves.
    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn start(&self, recover_storage: bool) {
        otel_metrics::init();

        self.store
            .start(self.dispatcher.clone(), recover_storage)
            .await;

        // The configured CLAs and services activate only after recovery, as
        // dynamic registrations may only follow it.
        self.cla_registry.start(&self.dispatcher).await;
        self.service_registry
            .start(&self.node_ids, &self.rib, &self.dispatcher)
            .await;

        self.rib.start(self.dispatcher.clone());
    }

    /// Stops the BPA: the bundle sources (routing agents, CLAs, services)
    /// before the dispatcher drains the in-flight bundles, then the RIB and
    /// the store.
    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn shutdown(&self) {
        self.rib.shutdown_agents().await;
        self.cla_registry.shutdown().await;
        self.service_registry.shutdown(&self.rib).await;
        self.dispatcher.shutdown().await;
        self.rib.shutdown().await;
        self.store.shutdown().await;
    }
}

#[async_trait]
impl BpaRegistration for Bpa {
    #[cfg_attr(feature = "instrument", instrument(skip(self, application)))]
    async fn register_application(
        &self,
        service_id: ServiceId,
        application: Arc<dyn Application>,
    ) -> services::Result<Eid> {
        self.service_registry
            .register_application(
                service_id,
                application,
                &self.node_ids,
                &self.rib,
                &self.dispatcher,
            )
            .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, service)))]
    async fn register_service(
        &self,
        service_id: ServiceId,
        service: Arc<dyn Service>,
    ) -> services::Result<Eid> {
        self.service_registry
            .register_service(
                service_id,
                service,
                &self.node_ids,
                &self.rib,
                &self.dispatcher,
            )
            .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, cla, policy)))]
    async fn register_cla(
        &self,
        name: String,
        cla: Arc<dyn Cla>,
        policy: Option<Arc<dyn FlowControllerFactory>>,
        init: ClaInit,
    ) -> cla::Result<Vec<NodeId>> {
        self.cla_registry
            .register(name, cla, &self.dispatcher, policy, init)
            .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, service)))]
    async fn register_dynamic_service(&self, service: Arc<dyn Service>) -> services::Result<Eid> {
        self.service_registry
            .register_dynamic_service(service, &self.node_ids, &self.rib, &self.dispatcher)
            .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, application)))]
    async fn register_dynamic_application(
        &self,
        application: Arc<dyn Application>,
    ) -> services::Result<Eid> {
        self.service_registry
            .register_dynamic_application(application, &self.node_ids, &self.rib, &self.dispatcher)
            .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, agent)))]
    async fn register_routing_agent(
        &self,
        name: String,
        agent: Arc<dyn RoutingAgent>,
    ) -> routing::Result<Vec<NodeId>> {
        self.rib.register_agent(name, agent).await
    }
}

#[cfg(test)]
mod tests {
    use core::{num::NonZeroU64, time::Duration};

    use flume::{Sender, unbounded};
    use hardy_async::sync::spin::Once;
    use hardy_bpv7::{bundle::Id, eid::IpnNodeId, status_report::ReasonCode};
    use time::OffsetDateTime;
    use tokio::time::timeout;

    use super::*;
    use crate::{
        Bytes,
        stream::{Receiver, Segment},
    };

    struct FailingCla {
        sink: Once<Box<dyn cla::Sink>>,
        attempts_tx: Sender<Id>,
    }

    #[async_trait]
    impl Cla for FailingCla {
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
            _ = self.attempts_tx.send(bundle_id.clone());
            Err(cla::Error::StreamCancelled)
        }
    }

    struct SendOnlyApp {
        sink: Once<Box<dyn services::ApplicationSink>>,
    }

    #[async_trait]
    impl Application for SendOnlyApp {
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

    // A deterministic failure must not spin dispatch, forward, fail: one
    // attempt until the next routing or link event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_forward_does_not_retry_inline() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;

        let (attempts_tx, attempts_rx) = unbounded();
        let cla = Arc::new(FailingCla {
            sink: Once::new(),
            attempts_tx,
        });
        bpa.register_cla("failing".to_string(), cla.clone(), None, ClaInit::default())
            .await
            .unwrap();
        cla.sink
            .get()
            .unwrap()
            .add_peer(
                cla::ClaAddress::Private("peer-a".as_bytes().into()),
                &[NodeId::Ipn(IpnNodeId {
                    allocator_id: 0,
                    node_number: 2,
                })],
            )
            .await
            .unwrap();

        let app = Arc::new(SendOnlyApp { sink: Once::new() });
        bpa.register_application(ServiceId::Ipn(42), app.clone())
            .await
            .unwrap();

        // Each registration wakes the Waiting poller; a poll still scanning
        // when the failed bundle parks would re-attempt it.
        bpa.rib.poll_waiting_idle().await;

        let sent = app
            .sink
            .get()
            .unwrap()
            .send(
                "ipn:0.2.99".parse().unwrap(),
                Bytes::from_static(b"One shot"),
                Duration::from_secs(3600),
                None,
            )
            .await
            .unwrap();

        // The timeout only bounds a regression.
        let attempt = timeout(Duration::from_secs(5), attempts_rx.recv_async())
            .await
            .expect("Timed out waiting for the forward attempt")
            .expect("Attempt channel closed");
        assert_eq!(attempt, sent);

        // shutdown() joins the pools, so any wrong re-attempt is in
        // attempts_rx by the time it returns.
        bpa.shutdown().await;
        assert!(
            attempts_rx.is_empty(),
            "A synchronous failure must not re-attempt without a routing event"
        );
    }
}
