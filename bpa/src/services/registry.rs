use alloc::sync::{Arc, Weak};
use core::{
    cmp::Ordering,
    hash::{Hash, Hasher},
    time::Duration,
};

use hardy_async::{CancellationToken, TaskPool, async_trait, sync::spin::Mutex};
// Aliased: the registry's own `Service` is the registration.
use hardy_bpv7::{
    bundle::Id,
    eid::{Eid, Service as ServiceId},
    status_report::ReasonCode,
};
// Aliased: `core::cmp::Ordering` orders the registrations.
use portable_atomic::{AtomicU32, Ordering as AtomicOrdering};
use time::OffsetDateTime;
use tracing::{error, info};

use crate::{
    Bytes, HashMap,
    bundle::Bundle,
    dispatcher::Dispatcher,
    node_ids::{NodeIds, service_is_admin_endpoint},
    routing::Rib,
    services::{self, Application, ApplicationSink, SendOptions, ServiceSink, StatusNotify},
    storage::channel::{self, SendError},
    stream::{CancellableReceiver, Receiver, Segment},
};

/// A low-level service or a payload-level application.
pub enum ServiceImpl {
    /// A service with full bundle access.
    LowLevel(Arc<dyn services::Service>),
    /// An application receiving only payloads.
    Application(Arc<dyn Application>),
}

/// A registration: a reachable `Service` always carries its live delivery
/// queue and its canonical EID.
pub struct Service {
    pub service: ServiceImpl,
    pub service_id: ServiceId,
    // Cancelled at unregistration, failing every in-flight stream of the
    // registration at once.
    pub cancel: CancellationToken,
    eid: Eid,
    tx: channel::Sender,
}

impl Service {
    pub fn new(
        service: ServiceImpl,
        service_id: ServiceId,
        eid: Eid,
        tx: channel::Sender,
    ) -> Arc<Self> {
        Arc::new(Self {
            service,
            service_id,
            cancel: CancellationToken::new(),
            eid,
            tx,
        })
    }

    /// Queues a bundle for delivery; `Err(bundle)` hands it back for parking
    /// once the queue has closed at unregistration.
    #[expect(
        clippy::result_large_err,
        reason = "the bundle rides back to the caller; boxing it would tax every call site"
    )]
    pub async fn deliver(&self, bundle: Bundle) -> core::result::Result<(), Bundle> {
        self.tx.send(bundle).await.map_err(|SendError(b)| b)
    }

    /// The canonical registration EID.
    pub fn eid(&self) -> &Eid {
        &self.eid
    }

    fn close_queue(&self) {
        self.tx.close();
    }

    pub async fn on_status_notify(
        &self,
        bundle_id: &Id,
        from: &Eid,
        kind: StatusNotify,
        reason: ReasonCode,
        timestamp: Option<OffsetDateTime>,
    ) {
        match &self.service {
            ServiceImpl::LowLevel(svc) => {
                svc.on_status_notify(bundle_id, from, kind, reason, timestamp)
                    .await
            }
            ServiceImpl::Application(app) => {
                app.on_status_notify(bundle_id, from, kind, reason, timestamp)
                    .await
            }
        }
    }
}

impl PartialEq for Service {
    fn eq(&self, other: &Self) -> bool {
        self.service_id == other.service_id
    }
}

impl Eq for Service {}

impl PartialOrd for Service {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Service {
    fn cmp(&self, other: &Self) -> Ordering {
        self.service_id.cmp(&other.service_id)
    }
}

impl Hash for Service {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.service_id.hash(state);
    }
}

impl core::fmt::Debug for Service {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Service")
            .field("eid", &self.service_id)
            .finish_non_exhaustive()
    }
}

struct Sink {
    service: Weak<Service>,
    eid: Eid,
    registry: Arc<ServiceRegistry>,
    rib: Arc<Rib>,
    dispatcher: Arc<Dispatcher>,
}

impl Sink {
    async fn unregister_inner(&self) {
        if let Some(service) = self.service.upgrade()
            && let Err(e) = self.registry.unregister(service, &self.rib).await
        {
            error!("Failed to unregister service: {e}");
        }
    }
}

#[async_trait]
impl ServiceSink for Sink {
    async fn unregister(&self) {
        self.unregister_inner().await
    }

    async fn send(&self, stream: &mut dyn Receiver<Segment>) -> services::Result<Id> {
        let service = self
            .service
            .upgrade()
            .ok_or(services::Error::Disconnected)?;

        // A service that unregisters mid-send must not originate its bundle:
        // the registration's token races every pull, so teardown wakes a
        // stream parked behind a stalled producer.
        let mut stream = CancellableReceiver {
            inner: stream,
            token: service.cancel.clone(),
        };
        self.dispatcher.originate_raw(&self.eid, &mut stream).await
    }
}

#[async_trait]
impl ApplicationSink for Sink {
    async fn unregister(&self) {
        self.unregister_inner().await
    }

    async fn send(
        &self,
        destination: Eid,
        data: Bytes,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> services::Result<Id> {
        self.service
            .upgrade()
            .ok_or(services::Error::Disconnected)?;

        self.dispatcher
            .originate(self.eid.clone(), destination, data, lifetime, options)
            .await
    }

    async fn send_streamed(
        &self,
        destination: Eid,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> services::Result<Id> {
        let service = self
            .service
            .upgrade()
            .ok_or(services::Error::Disconnected)?;

        let mut stream = CancellableReceiver {
            inner: stream,
            token: service.cancel.clone(),
        };
        self.dispatcher
            .originate_streamed(
                self.eid.clone(),
                destination,
                total_len,
                &mut stream,
                lifetime,
                options,
            )
            .await
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        if let Some(service) = self.service.upgrade() {
            let registry = self.registry.clone();
            let rib = self.rib.clone();
            hardy_async::spawn!(self.registry.tasks, "sink_drop_cleanup", async move {
                if let Err(e) = registry.unregister(service, &rib).await {
                    error!("Failed to unregister service: {e}");
                }
            });
        }
    }
}

type ServiceMap = HashMap<ServiceId, Arc<Service>>;

pub struct ServiceRegistryBuilder {
    services: Vec<(ServiceId, ServiceImpl)>,
}

impl ServiceRegistryBuilder {
    pub fn new() -> Self {
        Self {
            services: Default::default(),
        }
    }

    pub fn insert(&mut self, service_id: ServiceId, service: ServiceImpl) -> services::Result<()> {
        if service_is_admin_endpoint(&service_id) {
            return Err(services::Error::AdministrativeEndpoint(
                service_id.to_string(),
            ));
        }
        if self.services.iter().any(|(id, _)| *id == service_id) {
            return Err(services::Error::ServiceIdInUse(service_id.to_string()));
        }
        info!("Inserted service: {service_id}");
        self.services.push((service_id, service));
        Ok(())
    }

    /// Builds the registry with its registrations parked until
    /// [`ServiceRegistry::start`]; the configuration errors surface here,
    /// where the build can fail.
    pub fn build(self, node_ids: &NodeIds) -> services::Result<Arc<ServiceRegistry>> {
        for (service_id, _) in &self.services {
            node_ids.resolve_eid(service_id)?;
        }
        Ok(Arc::new(ServiceRegistry {
            services: Mutex::new(Default::default()),
            pending: Mutex::new(self.services),
            next_dynamic: AtomicU32::new(DYNAMIC_SERVICE_BASE),
            tasks: TaskPool::new(),
        }))
    }
}

// High, so dynamically assigned ipn service numbers never collide with
// explicitly assigned ones.
const DYNAMIC_SERVICE_BASE: u32 = 0x8000_0000;

pub struct ServiceRegistry {
    // A spin lock: every critical section is an O(1) map operation, and the
    // dynamic-id counter is read outside it (C42).
    services: Mutex<ServiceMap>,
    pending: Mutex<Vec<(ServiceId, ServiceImpl)>>,
    next_dynamic: AtomicU32,
    tasks: TaskPool,
}

impl ServiceRegistry {
    /// Activates the parked registrations in configuration order; called
    /// once storage recovery has completed, which a live registration would
    /// race.
    pub async fn start(
        self: &Arc<Self>,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) {
        let pending = core::mem::take(&mut *self.pending.lock());
        for (service_id, service) in pending {
            if let Err(e) = self
                .register(&service_id, service, node_ids, rib, dispatcher)
                .await
            {
                error!("Failed to activate configured service {service_id}: {e}");
            }
        }
    }

    pub async fn shutdown(&self, rib: &Arc<Rib>) {
        let services = self
            .services
            .lock()
            .drain()
            .map(|(_, v)| v)
            .collect::<Vec<_>>();

        if !services.is_empty() {
            metrics::gauge!("bpa.service.registered").decrement(services.len() as f64);
        }

        for service in services {
            if let Err(e) = self.unregister_service(service, rib).await {
                error!("Failed to unregister service: {e}");
            }
        }

        self.tasks.shutdown().await;
    }

    pub async fn register_service(
        self: &Arc<Self>,
        service_id: ServiceId,
        service: Arc<dyn services::Service>,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> services::Result<Eid> {
        self.register(
            &service_id,
            ServiceImpl::LowLevel(service),
            node_ids,
            rib,
            dispatcher,
        )
        .await
    }

    pub async fn register_application(
        self: &Arc<Self>,
        service_id: ServiceId,
        application: Arc<dyn Application>,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> services::Result<Eid> {
        self.register(
            &service_id,
            ServiceImpl::Application(application),
            node_ids,
            rib,
            dispatcher,
        )
        .await
    }

    pub async fn register_dynamic_service(
        self: &Arc<Self>,
        service: Arc<dyn services::Service>,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> services::Result<Eid> {
        let service_id = self.allocate_dynamic_id();
        self.register_service(service_id, service, node_ids, rib, dispatcher)
            .await
    }

    pub async fn register_dynamic_application(
        self: &Arc<Self>,
        application: Arc<dyn Application>,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> services::Result<Eid> {
        let service_id = self.allocate_dynamic_id();
        self.register_application(service_id, application, node_ids, rib, dispatcher)
            .await
    }

    fn allocate_dynamic_id(&self) -> ServiceId {
        let id = self.next_dynamic.fetch_add(1, AtomicOrdering::Relaxed);
        ServiceId::Ipn(id)
    }

    async fn register(
        self: &Arc<Self>,
        service_id: &ServiceId,
        service: ServiceImpl,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> services::Result<Eid> {
        if service_is_admin_endpoint(service_id) {
            return Err(services::Error::AdministrativeEndpoint(
                service_id.to_string(),
            ));
        }
        let eid = node_ids.resolve_eid(service_id)?;

        // The service is built complete, then published atomically with the
        // duplicate check, so the RIB only ever sees a deliverable service.
        let (tx, rx) = dispatcher.new_delivery_channel(&eid);
        let service = Service::new(service, service_id.clone(), eid.clone(), tx);
        {
            let mut services = self.services.lock();
            if services.contains_key(service_id) {
                // The channel spawns its storage poller at creation, and
                // dropping the sender does not close it.
                service.close_queue();
                return Err(services::Error::ServiceIdInUse(service_id.to_string()));
            }
            services.insert(service_id.clone(), service.clone());
        }
        dispatcher.start_delivery_queue(service.clone(), rx);

        let _ = rib.add_service(eid.clone(), service.clone()).await;

        let sink = Sink {
            service: Arc::downgrade(&service),
            eid: eid.clone(),
            registry: self.clone(),
            rib: rib.clone(),
            dispatcher: dispatcher.clone(),
        };
        match &service.service {
            ServiceImpl::LowLevel(s) => s.on_register(&eid, Box::new(sink)).await,
            ServiceImpl::Application(a) => a.on_register(&eid, Box::new(sink)).await,
        }
        // Spawned, never awaited inline: a sink whose event buffer drains
        // only after registration returns, the gRPC-bridge shape, would
        // deadlock registration against its own announcements.
        {
            let dispatcher = dispatcher.clone();
            let eid = eid.clone();
            hardy_async::spawn!(self.tasks, "post_registration_poll", async move {
                dispatcher.poll_service_waiting(&eid).await;
            });
        }
        metrics::gauge!("bpa.service.registered").increment(1.0);
        Ok(eid)
    }

    async fn unregister(&self, service: Arc<Service>, rib: &Arc<Rib>) -> services::Result<()> {
        let service = self.services.lock().remove(&service.service_id);

        if let Some(service) = service {
            metrics::gauge!("bpa.service.registered").decrement(1.0);
            self.unregister_service(service, rib).await?;
        }
        Ok(())
    }

    async fn unregister_service(
        &self,
        service: Arc<Service>,
        rib: &Arc<Rib>,
    ) -> services::Result<()> {
        service.cancel.cancel();

        // The consumer finishes its in-flight delivery and exits; the RIB
        // removal sweeps the queued bundles to WaitingForService.
        service.close_queue();

        let eid = service.eid().clone();
        rib.remove_service(&eid, service.clone()).await;

        match &service.service {
            ServiceImpl::LowLevel(svc) => svc.on_unregister().await,
            ServiceImpl::Application(app) => app.on_unregister().await,
        }

        info!("Unregistered service: {eid}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hardy_async::sync::spin::Once;
    use hardy_bpv7::eid::{IpnNodeId, NodeId};

    use super::*;
    use crate::bpa::{Bpa, BpaRegistration};

    struct TestApp {
        sink: Once<Box<dyn ApplicationSink>>,
    }

    impl TestApp {
        fn new() -> Self {
            Self { sink: Once::new() }
        }
    }

    #[async_trait]
    impl Application for TestApp {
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
            _stream: &mut dyn Receiver<Segment>,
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
        }
    }

    struct TestService;

    #[async_trait]
    impl services::Service for TestService {
        async fn on_register(&self, _endpoint: &Eid, _sink: Box<dyn ServiceSink>) {}

        async fn on_unregister(&self) {}

        async fn on_deliver(
            &self,
            _bundle_id: &Id,
            _expiry: OffsetDateTime,
            _total_len: u64,
            _stream: &mut dyn Receiver<Segment>,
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
        }
    }

    async fn node_7_bpa() -> Bpa {
        let node_ids = NodeIds::try_from(
            [NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 7,
            })]
            .as_slice(),
        )
        .unwrap();
        let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
        bpa.start(false).await;
        bpa
    }

    #[tokio::test]
    async fn a_second_registration_of_a_service_id_is_refused() {
        let bpa = node_7_bpa().await;

        let eid = bpa
            .register_application(ServiceId::Ipn(42), Arc::new(TestApp::new()))
            .await
            .unwrap();
        assert_eq!(eid, "ipn:0.7.42".parse::<Eid>().unwrap());

        let result = bpa
            .register_application(ServiceId::Ipn(42), Arc::new(TestApp::new()))
            .await;
        assert!(
            matches!(result, Err(services::Error::ServiceIdInUse(ref id)) if id == "42"),
            "got: {result:?}"
        );

        bpa.shutdown().await;
    }

    #[tokio::test]
    async fn an_unregistered_service_id_can_be_registered_again() {
        let bpa = node_7_bpa().await;

        let app = Arc::new(TestApp::new());
        bpa.register_application(ServiceId::Ipn(99), app.clone())
            .await
            .unwrap();
        app.sink.get().expect("the sink is set").unregister().await;

        let eid = bpa
            .register_application(ServiceId::Ipn(99), Arc::new(TestApp::new()))
            .await
            .unwrap();
        assert_eq!(eid, "ipn:0.7.99".parse::<Eid>().unwrap());

        bpa.shutdown().await;
    }

    // RFC 9758 Section 5.7: ipn service 0 and the zero-length dtn demux are
    // the administrative endpoint.
    #[test]
    fn admin_endpoint_service_ids_are_rejected() {
        let mut builder = ServiceRegistryBuilder::new();
        assert!(matches!(
            builder.insert(
                ServiceId::Ipn(0),
                ServiceImpl::LowLevel(Arc::new(TestService)),
            ),
            Err(services::Error::AdministrativeEndpoint(_))
        ));
        assert!(matches!(
            builder.insert(
                ServiceId::Dtn("".into()),
                ServiceImpl::LowLevel(Arc::new(TestService)),
            ),
            Err(services::Error::AdministrativeEndpoint(_))
        ));
        builder
            .insert(
                ServiceId::Ipn(1),
                ServiceImpl::LowLevel(Arc::new(TestService)),
            )
            .unwrap();
    }
}
