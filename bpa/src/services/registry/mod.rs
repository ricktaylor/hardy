use alloc::vec::Vec;

use hardy_async::{async_trait, sync::spin::Mutex};
// `Service` is this registry's record; the EID service number is aliased.
use hardy_bpv7::eid::{Eid, Service as ServiceId};
use portable_atomic::{AtomicU32, Ordering};
use trace_err::*;
use tracing::{error, info};

pub use self::record::{Service, ServiceImpl};
use self::{
    register::resolve_endpoints,
    sink::{Sink, SinkHandle},
};
use crate::{
    Arc, Bytes, Weak,
    claim_table::ClaimTable,
    dispatcher::{self, Dispatcher},
    node_ids::{self, NodeIds},
    routing::{self, Rib},
    services::{self, Application, factory::BoxFactory},
};

mod record;
mod register;
mod sink;

/// A configured registration, made on all of its ids or none.
type PendingService = (Vec<ServiceId>, BoxFactory);

pub struct ServiceRegistryBuilder {
    services: Vec<PendingService>,
}

impl ServiceRegistryBuilder {
    pub fn new() -> Self {
        Self {
            services: Default::default(),
        }
    }

    /// Refuses every id set that activation would refuse (an empty set, the
    /// administrative endpoint, a scheme with no node id, an id taken by this
    /// or an earlier registration), so a configuration error fails the build
    /// instead of surfacing in `start`, after storage recovery.
    pub fn insert(
        &mut self,
        service_ids: Vec<ServiceId>,
        factory: BoxFactory,
        node_ids: &NodeIds,
    ) -> services::Result<()> {
        resolve_endpoints(&service_ids, node_ids)?;
        if let Some(taken) = service_ids.iter().find(|service_id| {
            self.services
                .iter()
                .any(|(ids, _)| ids.contains(service_id))
        }) {
            return Err(services::Error::ServiceIdInUse(taken.to_string()));
        }
        for service_id in &service_ids {
            info!(%service_id, "inserted service");
        }
        self.services.push((service_ids, factory));
        Ok(())
    }

    pub fn build(self) -> Arc<ServiceRegistry> {
        Arc::new(ServiceRegistry {
            services: ClaimTable::new(),
            pending: Mutex::new(self.services),
            next_dynamic: AtomicU32::new(DYNAMIC_SERVICE_BASE),
            tasks: hardy_async::TaskPool::new(),
        })
    }
}

/// Base for dynamically assigned IPN service numbers.
/// Starts high to avoid collisions with explicitly assigned IDs.
const DYNAMIC_SERVICE_BASE: u32 = 0x8000_0000;

pub struct ServiceRegistry {
    services: ClaimTable<ServiceId, Arc<Service>>,
    pending: Mutex<Vec<PendingService>>,
    next_dynamic: AtomicU32,
    tasks: hardy_async::TaskPool,
}

impl ServiceRegistry {
    /// Builds and activates the builder-configured registrations, in
    /// configuration order. Called by `Bpa::start` once storage recovery
    /// has completed: a registration going live earlier would race the
    /// consistency check.
    pub async fn start(
        self: &Arc<Self>,
        node_ids: &node_ids::NodeIds,
        rib: &Arc<routing::Rib>,
        dispatcher: &Arc<dispatcher::Dispatcher>,
    ) {
        let pending = core::mem::take(&mut *self.pending.lock());
        for (service_ids, factory) in pending {
            // The ids were validated at build, so a failure here is a
            // factory refusing its endpoints, or an id a runtime
            // registration claimed first.
            if let Err(e) = self
                .register(&service_ids, factory, node_ids, rib, dispatcher)
                .await
            {
                error!(?service_ids, error = %e, "failed to activate configured service");
            }
        }
    }
    pub async fn shutdown(&self, rib: &Arc<routing::Rib>) {
        let services = self.services.drain();

        if !services.is_empty() {
            metrics::gauge!("bpa.service.registered").decrement(services.len() as f64);
        }

        for (_, service) in services {
            if let Err(e) = self.unregister_service(service, rib).await {
                error!("Failed to unregister service: {e}");
            }
        }

        self.tasks.shutdown().await;
    }

    pub async fn register_service(
        self: &Arc<Self>,
        service_id: hardy_bpv7::eid::Service,
        service: Arc<dyn services::Service>,
        node_ids: &node_ids::NodeIds,
        rib: &Arc<routing::Rib>,
        dispatcher: &Arc<dispatcher::Dispatcher>,
    ) -> services::Result<Eid> {
        self.register(
            &[service_id],
            BoxFactory::service(service),
            node_ids,
            rib,
            dispatcher,
        )
        .await
        .map(single_eid)
    }

    pub async fn register_application(
        self: &Arc<Self>,
        service_id: hardy_bpv7::eid::Service,
        application: Arc<dyn services::Application>,
        node_ids: &node_ids::NodeIds,
        rib: &Arc<routing::Rib>,
        dispatcher: &Arc<dispatcher::Dispatcher>,
    ) -> services::Result<Eid> {
        self.register(
            &[service_id],
            BoxFactory::application(application),
            node_ids,
            rib,
            dispatcher,
        )
        .await
        .map(single_eid)
    }

    /// Registers one service on every id in `service_ids`, all or none.
    pub async fn register_service_endpoints(
        self: &Arc<Self>,
        service_ids: &[ServiceId],
        service: Arc<dyn services::Service>,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> services::Result<Vec<Eid>> {
        self.register(
            service_ids,
            BoxFactory::service(service),
            node_ids,
            rib,
            dispatcher,
        )
        .await
    }

    /// Registers one application on every id in `service_ids`, all or none.
    pub async fn register_application_endpoints(
        self: &Arc<Self>,
        service_ids: &[ServiceId],
        application: Arc<dyn Application>,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> services::Result<Vec<Eid>> {
        self.register(
            service_ids,
            BoxFactory::application(application),
            node_ids,
            rib,
            dispatcher,
        )
        .await
    }

    /// Register a service with a dynamically assigned IPN service number.
    pub async fn register_dynamic_service(
        self: &Arc<Self>,
        service: Arc<dyn services::Service>,
        node_ids: &node_ids::NodeIds,
        rib: &Arc<routing::Rib>,
        dispatcher: &Arc<dispatcher::Dispatcher>,
    ) -> services::Result<Eid> {
        let service_id = self.allocate_dynamic_id();
        self.register_service(service_id, service, node_ids, rib, dispatcher)
            .await
    }

    /// Register an application with a dynamically assigned IPN service number.
    pub async fn register_dynamic_application(
        self: &Arc<Self>,
        application: Arc<dyn services::Application>,
        node_ids: &node_ids::NodeIds,
        rib: &Arc<routing::Rib>,
        dispatcher: &Arc<dispatcher::Dispatcher>,
    ) -> services::Result<Eid> {
        let service_id = self.allocate_dynamic_id();
        self.register_application(service_id, application, node_ids, rib, dispatcher)
            .await
    }

    fn allocate_dynamic_id(&self) -> hardy_bpv7::eid::Service {
        let id = self.next_dynamic.fetch_add(1, Ordering::Relaxed);
        hardy_bpv7::eid::Service::Ipn(id)
    }

    async fn unregister(
        &self,
        service: Arc<Service>,
        rib: &Arc<routing::Rib>,
    ) -> services::Result<()> {
        // Only this registration: a stale sink must not take a later
        // registration under the same id.
        let service = self
            .services
            .remove_if(&service.service_id, |filed| Arc::ptr_eq(filed, &service));

        if let Some(service) = service {
            metrics::gauge!("bpa.service.registered").decrement(1.0);
            self.unregister_service(service, rib).await?;
        }
        Ok(())
    }

    async fn unregister_service(
        &self,
        service: Arc<Service>,
        rib: &Arc<routing::Rib>,
    ) -> services::Result<()> {
        // First: wake every in-flight stream of this registration.
        service.cancel.cancel();

        // Close the delivery queue: the consumer finishes its in-flight
        // delivery and exits; queued bundles are swept to WaitingForService
        // by the RIB removal below.
        service.close_queue();

        let eid = service.eid().clone();
        rib.remove_service(&eid, service.clone()).await;

        match &service.service {
            ServiceImpl::LowLevel(svc) => svc.on_unregister(&eid).await,
            ServiceImpl::Application(app) => app.on_unregister(&eid).await,
        }

        info!("Unregistered service: {eid}");
        Ok(())
    }
}

/// The one EID a single-id registration resolved to.
fn single_eid(mut eids: Vec<Eid>) -> Eid {
    eids.pop()
        .trace_expect("a single-id registration resolves exactly one EID")
}

#[cfg(test)]
mod tests {
    use crate::{
        bpa::Bpa,
        registration::BpaRegistration,
        services::{ServiceContext, ServiceFactory},
    };

    struct TestApp {
        sink: hardy_async::sync::spin::Once<Box<dyn services::ApplicationSink>>,
    }

    impl TestApp {
        fn new() -> Self {
            Self {
                sink: hardy_async::sync::spin::Once::new(),
            }
        }
    }

    use super::*;

    #[async_trait]
    impl services::Application for TestApp {
        async fn on_register(
            &self,
            _source: &hardy_bpv7::eid::Eid,
            sink: Box<dyn services::ApplicationSink>,
        ) {
            self.sink.call_once(|| sink);
        }
        async fn on_unregister(&self, _endpoint: &Eid) {}
        async fn on_deliver(
            &self,
            _endpoint: &Eid,
            _bundle_id: &hardy_bpv7::bundle::Id,
            _expiry: time::OffsetDateTime,
            _ack_requested: bool,
            _total_len: u64,
            _stream: &mut dyn crate::stream::Receiver<crate::stream::Segment>,
        ) -> services::Result<()> {
            Ok(())
        }
        async fn on_status_notify(
            &self,
            _bundle_id: &hardy_bpv7::bundle::Id,
            _from: &hardy_bpv7::eid::Eid,
            _kind: services::StatusNotify,
            _reason: hardy_bpv7::status_report::ReasonCode,
            _timestamp: Option<time::OffsetDateTime>,
        ) {
        }
    }

    // Registering two applications with the same explicit IPN service number should fail.
    #[tokio::test]
    async fn test_duplicate_reg() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;

        let svc_id = hardy_bpv7::eid::Service::Ipn(42);

        // First registration should succeed
        let app1 = Arc::new(TestApp::new());
        let result = bpa.register_application(svc_id.clone(), app1).await;
        assert!(result.is_ok(), "First registration should succeed");

        // Second registration with the same service number should fail
        let app2 = Arc::new(TestApp::new());
        let result = bpa.register_application(svc_id, app2).await;
        assert!(
            matches!(result, Err(services::Error::ServiceIdInUse(ref id)) if id == "42"),
            "Duplicate registration should return ServiceIdInUse, got: {result:?}"
        );

        bpa.shutdown().await;
    }

    // After an application drops its sink (unregisters), the service ID should be freed
    // for re-registration.
    #[tokio::test]
    async fn test_cleanup() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;

        let svc_id = hardy_bpv7::eid::Service::Ipn(99);

        // Register
        let app1 = Arc::new(TestApp::new());
        let result = bpa.register_application(svc_id.clone(), app1.clone()).await;
        assert!(result.is_ok());

        // Unregister via the sink
        app1.sink
            .get()
            .expect("Sink should be set")
            .unregister()
            .await;

        // Small yield to let the unregister propagate
        tokio::task::yield_now().await;

        // Re-registration with the same service number should now succeed
        let app2 = Arc::new(TestApp::new());
        let result = bpa.register_application(svc_id, app2).await;
        assert!(
            result.is_ok(),
            "Re-registration after cleanup should succeed, got: {result:?}"
        );

        bpa.shutdown().await;
    }

    // A minimal low-level service: registration-shape tests never exercise
    // delivery.
    struct TestService;

    #[async_trait]
    impl services::Service for TestService {
        async fn on_register(
            &self,
            _endpoint: &hardy_bpv7::eid::Eid,
            _sink: Box<dyn services::ServiceSink>,
        ) {
        }

        async fn on_unregister(&self, _endpoint: &Eid) {}

        async fn on_deliver(
            &self,
            _endpoint: &Eid,
            _bundle_id: &hardy_bpv7::bundle::Id,
            _expiry: time::OffsetDateTime,
            _total_len: u64,
            _stream: &mut dyn crate::stream::Receiver<crate::stream::Segment>,
        ) -> services::Result<()> {
            Ok(())
        }

        async fn on_status_notify(
            &self,
            _bundle_id: &hardy_bpv7::bundle::Id,
            _from: &hardy_bpv7::eid::Eid,
            _kind: services::StatusNotify,
            _reason: hardy_bpv7::status_report::ReasonCode,
            _timestamp: Option<time::OffsetDateTime>,
        ) {
        }
    }

    // Sends whether the service id is claimed, seen through a free lock,
    // while the factory runs.
    struct ProbeFactory {
        registry: Weak<ServiceRegistry>,
        seen_tx: flume::Sender<Option<bool>>,
    }

    impl ServiceFactory for ProbeFactory {
        fn build(self, _cx: ServiceContext) -> services::Result<Arc<dyn services::Service>> {
            let registry = self
                .registry
                .upgrade()
                .expect("the registry outlives the build");
            let _ = self.seen_tx.send(registry.services.is_building(&ID));
            Ok(Arc::new(TestService))
        }
    }

    const ID: ServiceId = ServiceId::Ipn(42);

    async fn register_probe(bpa: &Bpa) -> (services::Result<Eid>, Option<Option<bool>>) {
        let (registry, node_ids, rib, dispatcher) = bpa.service_registry();
        let (seen_tx, seen_rx) = flume::bounded(1);
        let factory = BoxFactory::service(ProbeFactory {
            registry: Arc::downgrade(registry),
            seen_tx,
        });
        let result = registry
            .register(&[ID], factory, node_ids, rib, dispatcher)
            .await
            .map(single_eid);
        (result, seen_rx.try_recv().ok())
    }

    #[tokio::test]
    async fn the_factory_runs_against_a_claim_outside_the_lock() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;
        let (result, seen) = register_probe(&bpa).await;
        result.expect("registration should succeed");
        assert_eq!(seen, Some(Some(true)), "claimed, through a free lock");
        bpa.shutdown().await;
    }

    #[tokio::test]
    async fn a_taken_service_id_is_refused_before_the_build() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;
        bpa.register_service(ID, Arc::new(TestService))
            .await
            .unwrap();
        let (result, seen) = register_probe(&bpa).await;
        assert!(
            matches!(result, Err(services::Error::ServiceIdInUse(ref id)) if id == "42"),
            "{result:?}"
        );
        assert_eq!(seen, None, "the factory must never run");
        bpa.shutdown().await;
    }

    // The admin endpoint's service ids cannot be claimed: ipn service 0 and
    // the zero-length dtn demux are rejected at registration instead of
    // being silently shadowed by the admin route's precedence
    // (RFC 9758 Section 5.7).
    #[test]
    fn admin_endpoint_service_ids_are_rejected() {
        let node_ids = NodeIds::default();
        let mut builder = ServiceRegistryBuilder::new();
        for admin in [ServiceId::Ipn(0), ServiceId::Dtn("".into())] {
            let service = BoxFactory::service(Arc::new(TestService));
            assert!(matches!(
                builder.insert(vec![admin], service, &node_ids),
                Err(services::Error::AdministrativeEndpoint(_))
            ));
        }

        // The neighbouring non-zero id remains registrable.
        let service = BoxFactory::service(Arc::new(TestService));
        builder
            .insert(vec![ServiceId::Ipn(1)], service, &node_ids)
            .expect("ipn service 1 is not the admin endpoint");
    }
}
