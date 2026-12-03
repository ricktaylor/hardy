use core::num::{NonZeroU64, NonZeroUsize};

use hardy_async::available_parallelism;
// Aliased: `services::Service` is the trait registered here.
use hardy_bpv7::eid::Service as ServiceId;
use hardy_eid_patterns::EidPattern;

use crate::{
    Arc, Error,
    bpa::Bpa,
    cla::{Cla, ClaInit, registry::ClaRegistryBuilder},
    dispatcher::{Config as DispatcherConfig, Dispatcher},
    filter::pack::{FilterPack, chains::FilterChains},
    keys::{KeyProvider, NullKeyProvider},
    node_ids::NodeIds,
    policy::FlowControllerFactory,
    routing::{RibBuilder, RoutingAgent},
    services::{
        Service,
        registry::{ServiceImpl, ServiceRegistryBuilder},
    },
    storage::{
        BundleMemStorage, BundleStorage, CachedBundleStorage, MetadataMemStorage, MetadataStorage,
        store::Store,
    },
};

/// Builds a [`Bpa`]; obtained from [`Bpa::builder`]. Every setting's
/// default is documented on its method.
#[must_use = "a builder does nothing until build() is called"]
pub struct BpaBuilder {
    status_reports: bool,
    poll_channel_depth: NonZeroUsize,
    processing_pool_size: NonZeroUsize,
    lru_capacity: Option<NonZeroUsize>,
    max_cached_bundle_size: Option<NonZeroUsize>,
    max_bundle_size: Option<NonZeroU64>,
    cache_disabled: bool,
    node_ids: NodeIds,
    metadata_storage: Option<Arc<dyn MetadataStorage>>,
    bundle_storage: Option<Arc<dyn BundleStorage>>,
    key_provider: Arc<dyn KeyProvider>,
    service_registry_builder: ServiceRegistryBuilder,
    cla_registry_builder: ClaRegistryBuilder,
    rib_builder: RibBuilder,
    filter_packs: Vec<FilterPack>,
    primary_block_integrity: bool,
    bundle_age_required: bool,
    ipn_legacy_peers: Vec<EidPattern>,
}

impl BpaBuilder {
    pub(crate) fn new() -> Self {
        let poll_channel_depth = NonZeroUsize::new(16).unwrap();
        let processing_pool_size = NonZeroUsize::new(available_parallelism().get() * 4).unwrap();

        Self {
            poll_channel_depth,
            processing_pool_size,
            key_provider: Arc::new(NullKeyProvider),
            status_reports: false,
            lru_capacity: None,
            max_cached_bundle_size: None,
            max_bundle_size: None,
            cache_disabled: false,
            node_ids: NodeIds::default(),
            metadata_storage: None,
            bundle_storage: None,
            service_registry_builder: ServiceRegistryBuilder::new(),
            cla_registry_builder: ClaRegistryBuilder::new(),
            rib_builder: RibBuilder::new(),
            filter_packs: Vec::new(),
            primary_block_integrity: true,
            bundle_age_required: true,
            ipn_legacy_peers: Vec::new(),
        }
    }

    /// Sets the bundle storage backend; the default is an in-memory store,
    /// which is never cached. A configured backend is cached unless
    /// [`no_cache`](Self::no_cache) is called.
    pub fn bundle_storage(mut self, bundle_storage: Arc<dyn BundleStorage>) -> Self {
        self.bundle_storage = Some(bundle_storage);
        self
    }

    /// Sets the metadata storage backend; the default is an in-memory
    /// store.
    pub fn metadata_storage(mut self, metadata_storage: Arc<dyn MetadataStorage>) -> Self {
        self.metadata_storage = Some(metadata_storage);
        self
    }

    /// Enables or disables status reports (RFC 9171 Section 6.1); disabled
    /// by default.
    pub fn status_reports(mut self, v: bool) -> Self {
        self.status_reports = v;
        self
    }

    /// Sets the depth of the channels the storage pollers feed; the default
    /// is 16.
    pub fn poll_channel_depth(mut self, v: NonZeroUsize) -> Self {
        self.poll_channel_depth = v;
        self
    }

    /// Sets the size of the dispatcher's processing pool; the default is
    /// four times the available parallelism.
    pub fn processing_pool_size(mut self, v: NonZeroUsize) -> Self {
        self.processing_pool_size = v;
        self
    }

    /// Sets the bundle cache's capacity, in entries; unset applies the
    /// cache's own default.
    pub fn lru_capacity(mut self, v: NonZeroUsize) -> Self {
        self.lru_capacity = Some(v);
        self
    }

    /// Sets the maximum size, in bytes, of a single bundle at any ingress
    /// door; unbounded by default.
    ///
    /// An over-cap or truncated CLA transfer is answered
    /// [`Acceptance::Refused`](crate::cla::Acceptance), and an over-cap
    /// origination fails with a size error. A cap beyond `isize::MAX` is
    /// clamped to it, and the clamped value is the one advertised to CLAs
    /// at registration.
    pub fn max_bundle_size(mut self, v: NonZeroU64) -> Self {
        self.max_bundle_size = Some(v);
        self
    }

    /// Sets the largest bundle size eligible for caching, in bytes; unset
    /// applies the cache's own default.
    pub fn max_cached_bundle_size(mut self, v: NonZeroUsize) -> Self {
        self.max_cached_bundle_size = Some(v);
        self
    }

    /// Disables the bundle storage cache.
    pub fn no_cache(mut self) -> Self {
        self.cache_disabled = true;
        self
    }

    /// Sets the node's administrative endpoints; the default is a random
    /// IPN node ID in the Experimental Use allocator range.
    pub fn node_ids(mut self, v: NodeIds) -> Self {
        self.node_ids = v;
        self
    }

    /// Sets the RIB priority of the local-delivery routes service
    /// registrations add; the default is 1.
    pub fn service_priority(mut self, priority: u32) -> Self {
        self.rib_builder.service_priority(priority);
        self
    }

    /// Registers a CLA, initialised when the BPA is built; `init` is its
    /// set-once declarations ([`ClaInit`]).
    ///
    /// # Panics
    ///
    /// Panics if `name` is already registered.
    pub fn cla(
        mut self,
        name: impl Into<String>,
        cla: Arc<dyn Cla>,
        policy: Option<Arc<dyn FlowControllerFactory>>,
        init: ClaInit,
    ) -> Self {
        self.cla_registry_builder
            .insert(name.into(), cla, policy, init)
            .expect("Failed to insert CLA");
        self
    }

    /// Registers a service, initialised when the BPA is built.
    ///
    /// # Panics
    ///
    /// Panics if `service_id` is already registered or denotes the
    /// administrative endpoint.
    pub fn service(mut self, service: Arc<dyn Service>, service_id: ServiceId) -> Self {
        self.service_registry_builder
            .insert(service_id, ServiceImpl::LowLevel(service))
            .expect("Failed to register service");
        self
    }

    /// Registers a routing agent, initialised when the BPA is built.
    pub fn routing_agent(mut self, name: impl Into<String>, agent: Arc<dyn RoutingAgent>) -> Self {
        self.rib_builder.insert(name.into(), agent);
        self
    }

    /// Sets the key provider for BPSec operations; the default provides no
    /// keys.
    pub fn key_provider(mut self, provider: Arc<dyn KeyProvider>) -> Self {
        self.key_provider = provider;
        self
    }

    /// Sets whether an inbound bundle's primary block must carry integrity
    /// protection, a CRC or BIB coverage (RFC 9171 Section 4.3.1); required
    /// by default.
    pub fn primary_block_integrity(mut self, enabled: bool) -> Self {
        self.primary_block_integrity = enabled;
        self
    }

    /// Sets whether an inbound clockless bundle must carry a Bundle Age
    /// block (RFC 9171 Section 4.4.2); required by default.
    pub fn bundle_age_required(mut self, enabled: bool) -> Self {
        self.bundle_age_required = enabled;
        self
    }

    /// Sets the peers that require the legacy 2-element IPN EID encoding: a
    /// bundle forwarded to a next hop matching any of `patterns` has its
    /// `Ipn` source and destination re-encoded as `LegacyIpn` on the wire
    /// only. A bundle whose BPSec operations cover the primary block cannot
    /// be re-encoded and is deleted at such a next hop, reporting
    /// `UnexpectedSecurityOperation`.
    pub fn ipn_legacy_peers(mut self, patterns: Vec<EidPattern>) -> Self {
        self.ipn_legacy_peers = patterns;
        self
    }

    /// Adds a filter pack, whose registrations join the per-hook chains in
    /// registration order within the pack and in call order across packs.
    pub fn add_filters(mut self, pack: FilterPack) -> Self {
        self.filter_packs.push(pack);
        self
    }

    /// Consumes the builder and constructs the BPA.
    ///
    /// # Errors
    ///
    /// Fails when a configured service's ID cannot be resolved against the
    /// node IDs, or a configured routing agent fails to register.
    pub async fn build(self) -> Result<Bpa, Error> {
        let filter_chains = FilterChains::freeze(self.filter_packs);

        let metadata_storage = self
            .metadata_storage
            .unwrap_or_else(|| Arc::new(MetadataMemStorage::new(None)));

        let bundle_storage: Arc<dyn BundleStorage> = match self.bundle_storage {
            Some(raw) if !self.cache_disabled => Arc::new(CachedBundleStorage::new(
                raw,
                self.lru_capacity,
                self.max_cached_bundle_size,
            )),
            Some(raw) => raw,
            None => Arc::new(BundleMemStorage::new(None, None)),
        };

        let store = Arc::new(Store::new(
            self.poll_channel_depth,
            metadata_storage,
            bundle_storage,
        ));

        let node_ids = Arc::new(self.node_ids);
        let rib = self
            .rib_builder
            .build(node_ids.clone(), store.clone())
            .await?;

        let (dispatcher, start_dispatcher) = Dispatcher::new(
            DispatcherConfig {
                status_reports: self.status_reports,
                poll_channel_depth: self.poll_channel_depth,
                processing_pool_size: self.processing_pool_size,
                max_bundle_size: self.max_bundle_size,
                primary_block_integrity: self.primary_block_integrity,
                bundle_age_required: self.bundle_age_required,
                ipn_legacy_peers: self.ipn_legacy_peers,
            },
            node_ids.clone(),
            store.clone(),
            rib.clone(),
            self.key_provider,
            filter_chains,
        );

        // Both registries park their registrations until `Bpa::start`
        // activates them after storage recovery.
        let service_registry = self.service_registry_builder.build(&node_ids)?;
        let cla_registry = self.cla_registry_builder.build(
            &node_ids,
            self.poll_channel_depth.into(),
            &rib,
            &store,
        );

        // TODO: Dispatcher and ClaRegistry still reference each other: the
        // registry holds the dispatcher, and the dispatcher late-binds the
        // registry through its Once cell — readers driven from Rib::start
        // (poll_waiting) rest on a runtime expect rather than the type
        // system. The start closure fixes the wiring order; the cycle
        // itself remains to be dissolved.
        start_dispatcher(cla_registry.clone());

        Ok(Bpa::from_parts(
            node_ids,
            store,
            rib,
            cla_registry,
            service_registry,
            dispatcher,
        ))
    }
}
