use core::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

use hardy_async::available_parallelism;
use hardy_eid_patterns::EidPattern;
use trace_err::*;

use crate::{
    Arc,
    bpa::Bpa,
    cla::{Cla, ClaInit, peers::EgressConfig, registry::ClaRegistryBuilder},
    dispatcher::{Config as DispatcherConfig, Dispatcher},
    filter::pack::{FilterPack, chains::FilterChains},
    keys::KeyProvider,
    lanes::Lanes,
    node_ids::NodeIds,
    policy::FlowControllerFactory,
    routing::{RibBuilder, RoutingAgent},
    services::{self, Service, registry::ServiceRegistryBuilder},
    storage::{
        BundleMemStorage, BundleStorage, CachedBundleStorage, MetadataMemStorage, MetadataStorage,
        store::Store,
    },
};

/// The default egress seat cap: above one, so a CLA declaring several lanes
/// (TCPCLv4) or no limit (a datagram CL) gets concurrent forwards by default,
/// while eight in-flight offers per peer bound the loaded bundles held.
const DEFAULT_EGRESS_LANE_CAP: NonZeroU32 = NonZeroU32::new(8).unwrap();

/// The default delivery seat cap. Services deliver serially unless they
/// declare more lanes, so this bounds only those that opt in, at the same
/// in-memory cost per lane as the egress cap.
const DEFAULT_DELIVERY_LANE_CAP: NonZeroU32 = NonZeroU32::new(8).unwrap();

/// Builder for constructing a [`Bpa`] with custom configuration, obtained
/// from [`Bpa::builder()`](crate::bpa::Bpa::builder).
///
/// Provides fluent setters for storage backends, processing pool size,
/// node identifiers, bundle cache parameters, and status report generation.
/// Call [`build()`](BpaBuilder::build) to produce the final [`Bpa`].
///
/// Defaults: in-memory storage (never cached), status reports disabled,
/// processing pool = 4x available parallelism, egress and delivery lane
/// caps = 8. A configured bundle storage is cached unless
/// [`no_cache()`](BpaBuilder::no_cache) is called.
#[must_use = "a builder does nothing until build() is called"]
pub struct BpaBuilder {
    status_reports: bool,
    poll_channel_depth: NonZeroUsize,
    processing_pool_size: NonZeroUsize,
    egress_lane_cap: NonZeroU32,
    delivery_lane_cap: NonZeroU32,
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
    ipn_legacy_peers: Vec<EidPattern>,
}

const DEFAULT_POLL_CHANNEL_DEPTH: NonZeroUsize = NonZeroUsize::new(16).unwrap();

impl BpaBuilder {
    // The one constructor: reachable only through Bpa::builder().
    pub(crate) fn new() -> Self {
        let poll_channel_depth = DEFAULT_POLL_CHANNEL_DEPTH;
        let processing_pool_size = NonZeroUsize::new(available_parallelism().get() * 4)
            .trace_expect("the available parallelism is non-zero");

        Self {
            poll_channel_depth,
            processing_pool_size,
            egress_lane_cap: DEFAULT_EGRESS_LANE_CAP,
            delivery_lane_cap: DEFAULT_DELIVERY_LANE_CAP,
            key_provider: Arc::new(crate::keys::NullKeyProvider),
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
            ipn_legacy_peers: Vec::new(),
        }
    }

    pub fn bundle_storage(mut self, bundle_storage: Arc<dyn BundleStorage>) -> Self {
        self.bundle_storage = Some(bundle_storage);
        self
    }

    pub fn metadata_storage(mut self, metadata_storage: Arc<dyn MetadataStorage>) -> Self {
        self.metadata_storage = Some(metadata_storage);
        self
    }

    pub fn status_reports(mut self, v: bool) -> Self {
        self.status_reports = v;
        self
    }

    pub fn poll_channel_depth(mut self, v: NonZeroUsize) -> Self {
        self.poll_channel_depth = v;
        self
    }

    pub fn processing_pool_size(mut self, v: NonZeroUsize) -> Self {
        self.processing_pool_size = v;
        self
    }

    /// Sets the egress seat cap: the most forwards one peer keeps in flight
    /// at once. Default: 8.
    ///
    /// A peer's queues drain into its effective lanes, from the lanes its
    /// CLA declared ([`ClaInit::lanes`](crate::cla::ClaInit)): one for
    /// [`Lanes::Serial`](crate::lanes::Lanes), the default; the declared
    /// count bounded by this cap for `Limited`; and the whole cap for
    /// `Unlimited`. Each in-flight forward holds its loaded bundle until the
    /// CLA answers, so the cap bounds that memory per peer: up to the cap
    /// times the largest bundle. A cap of 1 forwards to every peer
    /// serially, one bundle at a time in queue order.
    pub fn egress_lane_cap(mut self, v: NonZeroU32) -> Self {
        self.egress_lane_cap = v;
        self
    }

    /// Sets the delivery seat cap: the most deliveries one service keeps in
    /// flight at once. Default: 8.
    ///
    /// A service's delivery queue drains into its effective lanes, from the
    /// [`Lanes`] it declared at registration: one for `Serial`, the
    /// default; the declared count bounded by this cap for `Limited`; and
    /// the whole cap for `Unlimited`. Each in-flight delivery holds its
    /// loaded bundle until the service returns, so the cap bounds that
    /// memory per service: up to the cap times the largest bundle. A cap of
    /// 1 delivers serially to every service, whatever it declared.
    pub fn delivery_lane_cap(mut self, v: NonZeroU32) -> Self {
        self.delivery_lane_cap = v;
        self
    }

    /// Sets the LRU cache capacity, in entries; unset applies the cache's
    /// own default. Has no effect when no bundle storage is configured:
    /// the default memory store is never cached.
    pub fn lru_capacity(mut self, v: NonZeroUsize) -> Self {
        self.lru_capacity = Some(v);
        self
    }

    /// Sets the maximum size, in bytes, of a single bundle at any ingress
    /// door.
    ///
    /// A received or originated bundle accumulates in memory until it is
    /// stored, so this bound stops a runaway or hostile producer growing BPA
    /// memory without limit. An over-cap or truncated CLA transfer is
    /// answered [`Acceptance::Refused`](crate::cla::Acceptance) (the CLA
    /// withholds its acknowledgement); an over-cap origination fails with a
    /// size error to the producer. A cap beyond the target's
    /// addressable bound (`isize::MAX`, relevant on 32-bit targets) is
    /// clamped to it — the clamped value is both enforced and advertised to
    /// CLAs at registration.
    pub fn max_bundle_size(mut self, v: NonZeroU64) -> Self {
        self.max_bundle_size = Some(v);
        self
    }

    /// Sets the largest bundle size eligible for caching, in bytes; unset
    /// applies the cache's own default. Has no effect when no bundle
    /// storage is configured: the default memory store is never cached.
    pub fn max_cached_bundle_size(mut self, v: NonZeroUsize) -> Self {
        self.max_cached_bundle_size = Some(v);
        self
    }

    /// Disables the bundle storage cache entirely.
    pub fn no_cache(mut self) -> Self {
        self.cache_disabled = true;
        self
    }

    pub fn node_ids(mut self, v: NodeIds) -> Self {
        self.node_ids = v;
        self
    }

    pub fn service_priority(mut self, priority: u32) -> Self {
        self.rib_builder.service_priority(priority);
        self
    }

    /// Register a CLA to be initialized when the BPA is built.
    ///
    /// `init` carries the CLA's set-once declarations
    /// ([`ClaInit`]), snapshotted at registration;
    /// its `max_bundle_size` is the CLA's declared receive limit, folded
    /// with the BPA's configured cap into the effective value delivered to
    /// [`Cla::on_register`].
    pub fn cla(
        mut self,
        name: impl Into<String>,
        cla: Arc<dyn Cla>,
        policy: Option<Arc<dyn FlowControllerFactory>>,
        init: ClaInit,
    ) -> Self {
        self.cla_registry_builder
            .insert(name.into(), cla, policy, init)
            .trace_expect("a configured CLA's name is unique");
        self
    }

    /// Register a service to be initialized when the BPA is built.
    ///
    /// `lanes` are the service's delivery lanes, fixed at registration.
    pub fn service(
        mut self,
        service: Arc<dyn Service>,
        service_id: hardy_bpv7::eid::Service,
        lanes: Lanes,
    ) -> Self {
        self.service_registry_builder
            .insert(
                service_id,
                services::registry::ServiceImpl::LowLevel(service),
                lanes,
            )
            .trace_expect("a configured service id is unique and not administrative");
        self
    }

    /// Register a routing agent to be initialized when the BPA is built.
    pub fn routing_agent(mut self, name: impl Into<String>, agent: Arc<dyn RoutingAgent>) -> Self {
        self.rib_builder.insert(name.into(), agent);
        self
    }

    /// Set the key provider for BPSec operations.
    pub fn key_provider(mut self, provider: Arc<dyn KeyProvider>) -> Self {
        self.key_provider = provider;
        self
    }

    /// Sets whether the primary block must carry integrity protection (a CRC,
    /// or BIB coverage): the admission checks refuse a bundle that arrives
    /// without it, and the per-attempt header rewrite one that would leave
    /// without it. RFC 9171 §4.3.1; strict by default. Disable for
    /// interoperability with peers that add neither.
    pub fn primary_block_integrity(mut self, enabled: bool) -> Self {
        self.primary_block_integrity = enabled;
        self
    }

    /// Sets the peers that require legacy 2-element IPN EID encoding: a
    /// bundle forwarded to a next hop matching any of `patterns` has its
    /// `Ipn` source, destination and report-to re-encoded as `LegacyIpn` in
    /// the per-hop rewrite stage, which writes an `Ipn` Previous Node as
    /// `LegacyIpn` too. Only an EID with a non-default allocator changes: a
    /// default-allocator `Ipn` EID is 2-element already. Wire adaptation
    /// only — the stored bundle and its id are untouched. A bundle whose
    /// primary block needs the re-encode and carries a BPSec operation that
    /// covers it, as its target or through its scope (an encrypted BIB
    /// counts whatever its scope, its ciphertext hiding it), cannot be
    /// re-encoded without breaking that operation: it is deleted at such a
    /// next hop, not re-routed, with `UnexpectedSecurityOperation` as the
    /// reason for any deletion report.
    pub fn ipn_legacy_peers(mut self, patterns: Vec<EidPattern>) -> Self {
        self.ipn_legacy_peers = patterns;
        self
    }

    /// Adds a filter pack: its filter registrations are spliced into the
    /// per-hook chains at [`build()`](Self::build), in registration order
    /// within the pack and in `add_filters` call order across packs. The
    /// registrations' diagnostic labels carry the pack's name as a prefix.
    pub fn add_filters(mut self, pack: FilterPack) -> Self {
        self.filter_packs.push(pack);
        self
    }

    /// Consume the builder and construct the BPA with all registered components.
    pub async fn build(self) -> Result<Bpa, Box<dyn core::error::Error + Send + Sync>> {
        // Freeze the filter packs first: the per-hook chains splice in call
        // order, and each input hook's P = the max peek its registrations
        // declare.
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
                delivery_lane_cap: self.delivery_lane_cap,
                max_bundle_size: self.max_bundle_size,
                primary_block_integrity: self.primary_block_integrity,
                ipn_legacy_peers: self.ipn_legacy_peers,
            },
            node_ids.clone(),
            store.clone(),
            rib.clone(),
            self.key_provider,
            filter_chains,
        );

        // Both registries park their configured registrations: activation
        // happens in Bpa::start, after storage recovery.
        let service_registry = self.service_registry_builder.build(&node_ids)?;
        let cla_registry = self.cla_registry_builder.build(
            &node_ids,
            EgressConfig {
                poll_channel_depth: self.poll_channel_depth.into(),
                lane_cap: self.egress_lane_cap,
            },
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
