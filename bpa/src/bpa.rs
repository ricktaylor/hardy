use hardy_async::{async_trait, sync::spin::Mutex};
// `eid::Service` is the service number inside an EID, not the service
// trait registered here; it is aliased to the word the code already uses
// for it.
use hardy_bpv7::eid::Service as ServiceId;
use tracing::error;
#[cfg(feature = "instrument")]
use tracing::instrument;

// The CLA, service and routing agent tables are all `Table`; each is
// aliased to the subsystem it belongs to.
use crate::{
    Arc,
    builder::BpaBuilder,
    cla::{self, registry::ClaRegistry},
    dispatcher::Dispatcher,
    otel_metrics,
    routing::{self, Rib, agent::registry::AgentRegistry},
    service::{
        self, ApplicationFactory, ServiceFactory,
        registry::{FactoryKind, ServiceRegistry},
    },
    storage::store::Store,
};

/// The core Bundle Processing Agent (RFC 9171).
///
/// Holds the store, the RIB, the CLA table, the service table, the
/// routing agent table and the dispatcher. Construct via [`BpaBuilder`]
/// (obtained from [`Bpa::builder()`]).
///
/// After construction, call [`start()`](Bpa::start) to begin processing and
/// [`shutdown()`](Bpa::shutdown) for ordered teardown.
/// The component factories an embedder handed to the [`BpaBuilder`],
/// each waiting for [`Bpa::start`] to register what it builds.
#[derive(Default)]
pub(crate) struct Factories {
    pub clas: Vec<(String, Box<dyn cla::Factory>)>,
    pub services: Vec<(Option<ServiceId>, FactoryKind)>,
    pub agents: Vec<(String, Box<dyn routing::Factory>)>,
}

pub struct Bpa {
    store: Arc<Store>,
    rib: Arc<Rib>,
    clas: Arc<ClaRegistry>,
    services: Arc<ServiceRegistry>,
    agents: Arc<AgentRegistry>,
    dispatcher: Arc<Dispatcher>,
    // Emptied by `start`, which hands each factory to the table that
    // will hold what it builds.
    factories: Mutex<Factories>,
}

impl Bpa {
    pub(crate) fn from_parts(
        store: Arc<Store>,
        rib: Arc<Rib>,
        clas: Arc<ClaRegistry>,
        services: Arc<ServiceRegistry>,
        agents: Arc<AgentRegistry>,
        dispatcher: Arc<Dispatcher>,
        factories: Factories,
    ) -> Self {
        Self {
            store,
            rib,
            clas,
            services,
            agents,
            dispatcher,
            factories: Mutex::new(factories),
        }
    }

    // The CLA table, for that table's own unit tests: a factory that
    // runs under the table's lock is otherwise unobservable from here.
    #[cfg(test)]
    pub(crate) fn cla_registry(&self) -> &Arc<ClaRegistry> {
        &self.clas
    }

    pub fn builder() -> BpaBuilder {
        BpaBuilder::new()
    }

    /// Starts the BPA's background machinery and registers every
    /// declared component.
    ///
    /// When `recover_storage` is set, storage crash recovery runs to
    /// completion before anything registers: recovery's checkpoint
    /// resets assume a quiescent store.
    ///
    /// A declaration the BPA cannot honour is logged and skipped; the
    /// BPA runs with the components that did register.
    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn start(&self, recover_storage: bool) {
        otel_metrics::init();

        // Start the store, awaiting recovery so the registrations that
        // follow cannot race the consistency check
        self.store
            .start(self.dispatcher.clone(), recover_storage)
            .await;

        // Each declaration takes the door every other component takes:
        // a declaration settles when a component registers, not how.
        // Start-up is teardown's mirror, so the routing agents come up
        // last of the three and go down first. A declaration that fails
        // is logged, and the BPA runs without it.
        let factories = core::mem::take(&mut *self.factories.lock());
        for (name, factory) in factories.clas {
            if let Err(e) = self.clas.register(&name, factory).await {
                error!("Failed to register declared CLA {name}: {e}");
            }
        }
        for (id, factory) in factories.services {
            if let Err(e) = self.services.register(id, factory).await {
                error!("Failed to register declared service: {e}");
            }
        }
        for (name, factory) in factories.agents {
            if let Err(e) = self.agents.register(&name, factory).await {
                error!("Failed to register declared routing agent {name}: {e}");
            }
        }

        // Start the RIB
        self.rib.start(self.dispatcher.clone());
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn shutdown(&self) {
        // Shutdown order is critical for clean termination:
        //
        // 1. Routing agents - Remove dynamic routes (prevents new forwarding decisions)
        // 2. CLAs - Stop external bundle sources (network I/O)
        // 3. Services - Stop internal bundle sources (services calling sink.send())
        // 4. Dispatcher - Drain remaining in-flight bundles (all sources now closed)
        // 5. RIB - No more routing lookups needed
        // 6. Store - No more data access needed
        //
        // Routing agents shut down first so their routes are removed before CLAs
        // drain. CLAs and Services must shut down BEFORE dispatcher because they
        // are bundle sources. The dispatcher's processing pool may have tasks
        // blocked on CLA forwarding or waiting for service responses.

        self.agents.shutdown().await;
        self.clas.shutdown().await;
        self.services.shutdown().await;
        self.dispatcher.shutdown().await;
        self.rib.shutdown().await;
        self.store.shutdown().await;
    }
}

/// Registering components with a BPA: a local [`Bpa`], or a proxy
/// standing in for a remote one.
///
/// Every component arrives through a factory. The BPA builds it with its
/// sink in hand, files it under its name or endpoint, and starts it; an
/// `Ok` return means all three happened. Registration hands back nothing:
/// the BPA owns what it builds, and a component does whatever follows its
/// registration, such as dialing its peers, in its own `on_register`.
#[async_trait]
pub trait BpaRegistration: Send + Sync {
    /// Builds the CLA `factory` makes, files it under `name`, and starts
    /// it.
    async fn register_cla(&self, name: &str, factory: Box<dyn cla::Factory>) -> cla::Result<()>;

    /// Builds the payload-only service `factory` makes, registers it at
    /// `id`, and starts it. `None` asks the BPA to allocate the service
    /// number.
    async fn register_application(
        &self,
        id: Option<ServiceId>,
        factory: Box<dyn ApplicationFactory>,
    ) -> service::Result<()>;

    /// Builds the whole-bundle service `factory` makes, registers it at
    /// `id`, and starts it. `None` asks the BPA to allocate the service
    /// number.
    async fn register_service(
        &self,
        id: Option<ServiceId>,
        factory: Box<dyn ServiceFactory>,
    ) -> service::Result<()>;

    /// Builds the routing agent `factory` makes, files it under `name`,
    /// and starts it.
    async fn register_routing_agent(
        &self,
        name: &str,
        factory: Box<dyn routing::Factory>,
    ) -> routing::Result<()>;
}

#[async_trait]
impl BpaRegistration for Bpa {
    #[cfg_attr(feature = "instrument", instrument(skip(self, factory)))]
    async fn register_cla(&self, name: &str, factory: Box<dyn cla::Factory>) -> cla::Result<()> {
        self.clas.register(name, factory).await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, factory)))]
    async fn register_application(
        &self,
        id: Option<ServiceId>,
        factory: Box<dyn ApplicationFactory>,
    ) -> service::Result<()> {
        self.services
            .register(id, FactoryKind::Application(factory))
            .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, factory)))]
    async fn register_service(
        &self,
        id: Option<ServiceId>,
        factory: Box<dyn ServiceFactory>,
    ) -> service::Result<()> {
        self.services
            .register(id, FactoryKind::Service(factory))
            .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, factory)))]
    async fn register_routing_agent(
        &self,
        name: &str,
        factory: Box<dyn routing::Factory>,
    ) -> routing::Result<()> {
        self.agents.register(name, factory).await
    }
}

// Fixtures shared by the crate's component registration tests.
#[cfg(test)]
pub mod tests {
    use core::time::Duration;

    use hardy_bpv7::{
        bundle::Id,
        eid::{Eid, IpnNodeId, NodeId, Service as ServiceId},
        status_report::ReasonCode,
    };
    use time::OffsetDateTime;
    use tokio::time::timeout;

    use super::*;
    use crate::{
        Bytes,
        service::{
            Application, ApplicationContext, ApplicationFactory, ApplicationSink,
            application_factory_fn,
        },
        stream::{Receiver, Segment},
    };

    /// A slot holding the component a registration built.
    ///
    /// A registration call answers with nothing, so the factory records
    /// what it built here and the test drives the component through this
    /// slot.
    pub struct Registered<T>(Mutex<Option<Arc<T>>>);

    impl<T> Registered<T> {
        /// A slot for the component a registration is about to build.
        pub fn empty() -> Arc<Self> {
            Arc::new(Self(Mutex::new(None)))
        }

        /// Records the component the factory just built.
        pub fn set(&self, component: &Arc<T>) {
            *self.0.lock() = Some(component.clone());
        }

        /// The component the registration built.
        ///
        /// # Panics
        ///
        /// Panics unless the factory has run, which a successful
        /// registration does before it returns.
        pub fn get(&self) -> Arc<T> {
            self.0
                .lock()
                .clone()
                .expect("the registration built the component")
        }
    }

    /// Fails every `forward` call synchronously, without pulling, recording
    /// the bundle each attempt was for.
    struct FailingCla {
        sink: Arc<dyn cla::Sink>,
        attempts_tx: flume::Sender<Id>,
    }

    impl FailingCla {
        fn factory(
            attempts_tx: flume::Sender<Id>,
            registered: Arc<Registered<Self>>,
        ) -> impl cla::Factory {
            cla::factory_fn(cla::ClaInit::default(), move |cx: cla::Context| {
                let cla = Arc::new(Self {
                    sink: cx.sink,
                    attempts_tx,
                });
                registered.set(&cla);
                Ok(cla)
            })
        }
    }

    #[async_trait]
    impl cla::Cla for FailingCla {
        async fn forward(
            &self,
            _lane: Option<u32>,
            _cla_addr: &cla::Address,
            bundle_id: &Id,
            _total_len: u64,
            _stream: &mut dyn Receiver<Segment>,
        ) -> cla::Result<cla::ForwardOutcome> {
            let _ = self.attempts_tx.send(bundle_id.clone());
            Err(cla::Error::StreamCancelled)
        }
    }

    /// Originates bundles; never has any delivered.
    struct SendOnlyService {
        sink: Arc<dyn ApplicationSink>,
    }

    impl SendOnlyService {
        fn factory(registered: Arc<Registered<Self>>) -> impl ApplicationFactory {
            application_factory_fn(move |cx: ApplicationContext| {
                let service = Arc::new(Self { sink: cx.sink });
                registered.set(&service);
                Ok(service)
            })
        }
    }

    #[async_trait]
    impl Application for SendOnlyService {
        async fn on_deliver(
            &self,
            _bundle_id: &Id,
            _expiry: OffsetDateTime,
            _ack_requested: bool,
            _total_len: u64,
            _stream: &mut dyn Receiver<Segment>,
        ) -> service::Result<()> {
            Ok(())
        }

        async fn on_status_notify(
            &self,
            _bundle_id: &Id,
            _from: &Eid,
            _kind: service::StatusNotify,
            _reason: ReasonCode,
            _timestamp: Option<OffsetDateTime>,
        ) {
        }
    }

    /// A synchronous per-transfer failure parks only that bundle, with no
    /// inline retry: a deterministic failure must not spin dispatch →
    /// forward → fail, so exactly one attempt occurs until the next routing
    /// or link event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_forward_does_not_retry_inline() {
        let bpa = Bpa::builder().build();
        bpa.start(false).await;

        let (attempts_tx, attempts_rx) = flume::unbounded();
        let registered_cla = Registered::empty();
        bpa.register_cla(
            "failing",
            Box::new(FailingCla::factory(attempts_tx, registered_cla.clone())),
        )
        .await
        .unwrap();
        let cla = registered_cla.get();
        cla.sink
            .add_peer(
                cla::Address::Private("peer-a".as_bytes().into()),
                &[NodeId::Ipn(IpnNodeId {
                    allocator_id: 0,
                    node_number: 2,
                })],
            )
            .await
            .unwrap();

        let registered_service = Registered::empty();
        bpa.register_application(
            Some(ServiceId::Ipn(42)),
            Box::new(SendOnlyService::factory(registered_service.clone())),
        )
        .await
        .unwrap();
        let service = registered_service.get();

        // Each registration above is a routing change that wakes the Waiting
        // poller; a poll still scanning when the failed bundle parks would
        // re-attempt it for a change that predates it. Let them finish.
        bpa.rib.poll_waiting_idle().await;

        let sent = service
            .sink
            .send(
                "ipn:0.2.99".parse().unwrap(),
                Bytes::from_static(b"One shot"),
                Duration::from_secs(3600),
                None,
            )
            .await
            .unwrap();

        // the timeout only bounds a regression
        let attempt = timeout(Duration::from_secs(5), attempts_rx.recv_async())
            .await
            .expect("Timed out waiting for the forward attempt")
            .expect("Attempt channel closed");
        assert_eq!(attempt, sent);

        // The bundle is back in Waiting; with no routing or link event since,
        // no further attempt may occur. shutdown() is the barrier: it joins
        // the pools, and the CLA records every attempt synchronously inside
        // forward(), so any wrong re-attempt is in attempts_rx by the time it
        // returns. No quiet window is involved.
        bpa.shutdown().await;
        assert!(
            attempts_rx.is_empty(),
            "A synchronous failure must not re-attempt without a routing event"
        );
    }
}
