use core::hash::BuildHasher;

use arc_swap::ArcSwap;
use foldhash::quality::RandomState;
use futures::{FutureExt, select_biased};
use hardy_async::{
    Notify, TaskPool,
    sync::{Mutex, spin},
};
use hardy_bpv7::{
    bundle::Bundle as Bpv7Bundle,
    eid::{Eid, NodeId},
    status_report::ReasonCode,
};
use hardy_eid_patterns::EidPattern;
use portable_atomic::{AtomicUsize, Ordering};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use tracing::{debug, info, trace};

#[cfg(feature = "instrument")]
use tracing::instrument;

use super::{
    Error, Result, RoutingAgent, TableId,
    action::{Action, InternalAction, RouteAction},
    agent::sink::Sink,
    table::{Entry, LookupResult, RouteTable, Trail},
};
use crate::{
    Arc, HashMap, HashSet,
    bundle::BundleMetadata,
    cla::{ClaAddressType, registry::Cla},
    dispatcher::Dispatcher,
    hash_map::Entry as HashMapEntry,
    node_ids::NodeIds,
    services::registry::Service,
    storage::store::Store,
};

/// The resolved inputs of a RIB lookup — the `{table, key}` pair
/// [`Rib::decide`] reads from the bundle's own record at every lookup.
///
/// `None` means the default in both halves: the default table, and the
/// bundle's destination EID as the lookup key. Classifiers fill the halves
/// through the delta's `route_table`/`route_key` fields; a bundle whose
/// chain expressed no opinion looks up with the defaults.
///
/// Contract for key producers, recorded ahead of the first producer: the key
/// replaces the destination for the *entire* walk, deciding node-level
/// disposition — so a Classifier must never emit a key that resolves locally
/// for a bundle that must forward (the segment-routing skip-self discipline;
/// `docs/routing_table_redesign.md`, "Key selection").
///
/// The pair's influence ends at route selection: it picks the ECMP *group*
/// (the route the walk resolves), never the *member* within it — member
/// selection hashes the conversation `(source, destination)` only, the
/// packet-entropy/lookup-state split every ECMP implementation observes. An
/// explicit default in either half — the default table, or a key equal to
/// the destination — is indistinguishable from unset.
///
/// Persisted in the bundle's classification group as the cache of the
/// Classifier chain's last derivation; every lookup resolves from the
/// record, so the persisted shape and the lookup input are one type by
/// construction.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct RoutingKey {
    /// The routing table to walk. `None` selects the default table, and an
    /// explicit [`TableId::DEFAULT`] is indistinguishable from `None`.
    /// Naming any other table is a strict no-match while only the default
    /// exists — the bundle Waits for its topology rather than leaking onto
    /// another (wait-not-drop).
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub table: Option<TableId>,
    /// The lookup key. `None` keys the walk on the bundle's destination.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub key: Option<Eid>,
}

impl RoutingKey {
    /// Whether both halves are unset — the serde skip predicate that keeps
    /// unkeyed records byte-identical to the prior at-rest shape.
    #[cfg(feature = "serde")]
    pub fn is_unset(&self) -> bool {
        self.table.is_none() && self.key.is_none()
    }

    /// The table the pair names, when it is not the default: while only the
    /// default exists, a strict no-match that no route or registration can
    /// satisfy.
    pub fn unknown_table(&self) -> Option<&TableId> {
        self.table
            .as_ref()
            .filter(|&table| *table != TableId::DEFAULT)
    }

    /// The EID the walk looks up: the key, else the bundle's `destination`.
    pub fn lookup_eid<'a>(&'a self, destination: &'a Eid) -> &'a Eid {
        self.key.as_ref().unwrap_or(destination)
    }
}

#[derive(Debug)]
pub enum DispatchAction {
    AdminEndpoint,
    Deliver(Arc<Service>),
    Forward {
        /// The selected CLA peer.
        peer: u32,
        /// The adjacency EID whose forward entry the lookup matched —
        /// carried into the peer queue's assignment record.
        next_hop: Eid,
    },
    Drop(Option<ReasonCode>),
}

/// An opaque identity token for a point-in-time route table, captured by
/// [`Rib::table_snapshot`] or carried in a [`Decision`], and compared by
/// [`Rib::table_changed_since`].
pub struct RibSnapshot(Arc<RouteTable>);

/// A routing decision and the table it was made against, from
/// [`Rib::decide`].
pub struct Decision {
    /// The lookup's result: `None` when no opportunity matched.
    pub action: Option<DispatchAction>,
    /// The table the lookup walked. A retention re-checks it to close the
    /// retain-vs-poll window.
    pub seen: RibSnapshot,
}

pub struct Rib {
    snapshot: ArcSwap<RouteTable>,
    table: Mutex<RouteTable>,
    address_types: spin::Mutex<HashMap<ClaAddressType, Arc<Cla>>>,
    agents: spin::Mutex<HashMap<String, Arc<dyn RoutingAgent>>>,
    node_ids: Arc<NodeIds>,
    // Fixed per-instance seed for deterministic ECMP peer selection.
    // Random across BPA instances (unpredictable), but consistent within
    // an instance so the same bundle always selects the same peer.
    ecmp_hash_state: RandomState,
    pub(crate) tasks: TaskPool,
    poll_waiting_notify: Arc<Notify>,
    // Waiting-poll requests raised so far (wrapping). The poll task records
    // the count each poll covers, so a wakeup with nothing new — the permit
    // `Notify` stores for a request that lands after a poll woke but before
    // it read the count — skips the redundant scan.
    poll_requests: AtomicUsize,
    #[cfg(test)]
    polls_covered: AtomicUsize,
    #[cfg(test)]
    polls_covered_notify: Notify,
    store: Arc<Store>,
    service_priority: u32,
}

pub struct RibBuilder {
    agents: Vec<(String, Arc<dyn RoutingAgent>)>,
    service_priority: u32,
}

impl RibBuilder {
    pub fn new() -> Self {
        Self {
            agents: Vec::new(),
            service_priority: 1,
        }
    }

    pub fn insert(&mut self, name: String, agent: Arc<dyn RoutingAgent>) {
        self.agents.push((name, agent));
    }

    pub fn service_priority(&mut self, priority: u32) {
        self.service_priority = priority;
    }

    pub async fn build(self, node_ids: Arc<NodeIds>, store: Arc<Store>) -> Result<Arc<Rib>> {
        let rib = Arc::new(Rib::new(node_ids, store, self.service_priority));
        for (name, agent) in self.agents {
            rib.register_agent(name, agent).await?;
        }
        Ok(rib)
    }
}

impl Rib {
    const FORWARDS_NAME: &str = "neighbours";
    const SERVICES_NAME: &str = "services";

    fn new(node_ids: Arc<NodeIds>, store: Arc<Store>, service_priority: u32) -> Self {
        let table = RouteTable::new(node_ids.clone());
        Self {
            snapshot: ArcSwap::from_pointee(table.clone()),
            table: Mutex::new(table),
            address_types: Default::default(),
            agents: Default::default(),
            node_ids,
            ecmp_hash_state: RandomState::default(),
            tasks: TaskPool::new(),
            poll_waiting_notify: Arc::new(Notify::new()),
            poll_requests: AtomicUsize::new(0),
            #[cfg(test)]
            polls_covered: AtomicUsize::new(0),
            #[cfg(test)]
            polls_covered_notify: Notify::new(),
            store,
            service_priority,
        }
    }

    pub(crate) fn start(self: &Arc<Self>, dispatcher: Arc<Dispatcher>) {
        let cancel_token = self.tasks.cancel_token().clone();
        let rib = self.clone();
        hardy_async::spawn!(self.tasks, "poll_waiting_task", async move {
            let mut covered = 0;
            loop {
                select_biased! {
                    _ = cancel_token.cancelled().fuse() => {
                        break;
                    }
                    _ = rib.poll_waiting_notify.notified().fuse() => {
                        // Read before scanning: every request counted here
                        // made its change first, so this poll sees it.
                        let requested = rib.poll_requests.load(Ordering::Acquire);
                        if requested != covered {
                            dispatcher.poll_waiting(cancel_token.clone()).await;
                            covered = requested;

                            #[cfg(test)]
                            {
                                rib.polls_covered.store(covered, Ordering::Release);
                                rib.polls_covered_notify.notify_one();
                            }
                        }
                    },
                }
            }
            debug!("Poll waiting task complete");
        });

        self.request_poll();
    }

    // Wakes the poll task to re-dispatch Waiting bundles. Callers make their
    // routing or queue change first: the poll task reads the count before
    // scanning, so a counted request's change is visible to that scan.
    fn request_poll(&self) {
        self.poll_requests.fetch_add(1, Ordering::Release);
        self.poll_waiting_notify.notify_one();
    }

    /// Waits until the poll task has finished a poll covering every request
    /// raised so far, so a test can order a bundle's arrival in Waiting after
    /// the polls its own setup triggered.
    #[cfg(test)]
    pub async fn poll_waiting_idle(&self) {
        // The poll task's notify_one stores a permit if it lands between the
        // check and the await, so no completion is missed.
        while self.polls_covered.load(Ordering::Acquire)
            != self.poll_requests.load(Ordering::Acquire)
        {
            self.polls_covered_notify.notified().await;
        }
    }

    pub async fn shutdown(&self) {
        self.tasks.shutdown().await;
    }

    /// Routes `bundle`, with the `metadata` the Classifier chain wrote for
    /// it, against the current table, pairing the result with the table it
    /// walked.
    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.primary.id)))]
    pub fn decide(&self, bundle: &Bpv7Bundle, metadata: &BundleMetadata) -> Decision {
        let table = self.snapshot.load_full();
        Decision {
            action: self.find(&table, bundle, metadata),
            seen: RibSnapshot(table),
        }
    }

    fn find(
        &self,
        table: &RouteTable,
        bundle: &Bpv7Bundle,
        metadata: &BundleMetadata,
    ) -> Option<DispatchAction> {
        // The lookup inputs are the record's own: the {table, key} the
        // Classifier chain derived, destination-in-default-table when unset.
        let key = metadata.routing_key();

        // Only the default table exists until the tables tranche: a lookup
        // naming any other table is a strict no-match, and the bundle Waits
        // for its topology rather than leaking onto this one. An explicit
        // default is the default — the same normalisation as the key.
        if let Some(table_id) = key.unknown_table() {
            debug!("Lookup names unknown table {table_id:?}: no match");
            return None;
        }

        let result = table.find_recurse(
            key.lookup_eid(&bundle.primary.destination),
            true,
            &mut Trail::new(),
        )?;

        let previous;
        let result = if matches!(result, LookupResult::Reflect) {
            previous = metadata.previous_node(&bundle.primary);
            table.find_recurse(&previous, false, &mut Trail::new())?
        } else {
            result
        };

        match result {
            LookupResult::AdminEndpoint => Some(DispatchAction::AdminEndpoint),
            LookupResult::Deliver(service) => Some(DispatchAction::Deliver(service)),
            LookupResult::Drop(reason) => Some(DispatchAction::Drop(reason)),
            LookupResult::Forward(peer, next_hop) => Some(DispatchAction::Forward {
                peer,
                next_hop: next_hop.clone(),
            }),
            LookupResult::ForwardEcmp(peers) => self.select_peer(peers, bundle),
            LookupResult::Reflect => None,
        }
    }

    /// Capture an identity token for the current route table contents.
    ///
    /// Every table mutation publishes a fresh `Arc` (and no-op mutations
    /// publish nothing), so comparing tokens detects whether *any* routing
    /// change — route, peer, or service registration — landed in between.
    /// The token holds the table alive, so the comparison is ABA-free.
    pub fn table_snapshot(&self) -> RibSnapshot {
        RibSnapshot(self.snapshot.load_full())
    }

    /// Whether the route table has changed since `seen` was captured.
    pub fn table_changed_since(&self, seen: &RibSnapshot) -> bool {
        !Arc::ptr_eq(&seen.0, &self.snapshot.load_full())
    }

    pub fn find_service(&self, to: &Eid) -> Option<Arc<Service>> {
        self.snapshot.load().find_service(to)
    }

    fn find_peers(&self, to: &Eid) -> Option<HashSet<u32>> {
        self.snapshot.load().find_peers(to)
    }

    fn select_peer(
        &self,
        mut peers: Vec<(u32, &Eid)>,
        bundle: &Bpv7Bundle,
    ) -> Option<DispatchAction> {
        if peers.is_empty() {
            debug_assert!(false, "Empty Forward result from find_recurse");
            return None;
        }

        trace!(peers = ?peers, "Forward to CLA peers");

        // Member selection hashes the conversation only. The RoutingKey's
        // influence was spent selecting the group (the route the walk
        // resolved): hashing lookup state here would split a conversation
        // whose classification varies per bundle across members — the
        // reordering ECMP affinity exists to prevent. Packet entropy picks
        // the member; policy-injected entropy is the egress flow-label
        // input's seat, not this one.
        let idx = if peers.len() > 1 {
            (self
                .ecmp_hash_state
                .hash_one((&bundle.primary.id.source, &bundle.primary.destination))
                % (peers.len() as u64)) as usize
        } else {
            0
        };
        let (peer, next_hop) = peers.swap_remove(idx);
        Some(DispatchAction::Forward {
            peer,
            next_hop: next_hop.clone(),
        })
    }

    pub(crate) async fn add(
        &self,
        pattern: EidPattern,
        source: String,
        action: Action,
        priority: u32,
    ) -> Result<bool> {
        let pattern = self.expand_pattern(pattern);
        let action = self.expand_action(action);

        // Mutate the authoritative table in place, then publish a clone
        // to the snapshot for readers. The deep copy is acceptable here:
        // route mutations are management-plane, not per-bundle.
        let vias = {
            let mut table = self.table.lock();

            let entry = Entry {
                action: action.clone(),
                source: source.clone(),
            };
            if !table.insert(pattern.clone(), entry, priority)? {
                return Ok(false);
            }

            let vias = table.impacted_vias(&pattern, priority);
            self.snapshot.store(Arc::new(table.clone()));

            debug!("Adding route {pattern} => {action}, priority {priority}, source '{source}'");
            metrics::gauge!("bpa.rib.entries", "source" => source).increment(1.0);

            vias
        };

        if matches!(action, Action::Route(_)) {
            // Preempt any queues now resolving through the new route
            for v in vias {
                if let Some(peers) = self.find_peers(&v) {
                    self.reset_peer_queues(peers).await;
                }
            }
        }

        // notify if not AdminEndpoint
        if !matches!(action, Action::Internal(InternalAction::AdminEndpoint)) {
            self.request_poll();
        }

        Ok(true)
    }

    pub(crate) async fn remove(
        &self,
        pattern: &EidPattern,
        source: &str,
        action: Action,
        priority: u32,
    ) -> bool {
        let pattern = self.expand_pattern(pattern.clone());
        let action = self.expand_action(action);

        {
            let mut table = self.table.lock();

            let entry = Entry {
                action: action.clone(),
                source: source.to_string(),
            };
            if !table.remove(&pattern, &entry, priority) {
                return false;
            }

            self.snapshot.store(Arc::new(table.clone()));
        }

        debug!("Removed route {pattern} => {action}, priority {priority}, source '{source}'");
        metrics::gauge!("bpa.rib.entries", "source" => source.to_string()).decrement(1.0);

        match action {
            Action::Route(RouteAction::Via(ref to)) => {
                if let Some(peers) = self.find_peers(to)
                    && self.reset_peer_queues(peers).await
                {
                    self.request_poll();
                }
            }
            Action::Internal(InternalAction::Forward(peer)) => {
                // The peer adjacency itself is going: queued bundles re-route,
                // and transfers already accepted by the CLA resolve as
                // outcome-unknown and re-route too.
                let queued = self.store.reset_peer_queue(peer).await;
                let in_flight = self.store.reset_peer_ack_pending(peer).await;
                if queued || in_flight {
                    self.request_poll();
                }
            }
            Action::Internal(InternalAction::Local(ref service)) => {
                // The service is going: bundles queued in its delivery
                // channel are retained again to await the next registration
                // (the local analogue of the peer sweeps above). In-flight
                // deliveries (DeliveryAckPending) are untouched — they
                // resolve themselves.
                self.store.reset_service_queue(service.eid()).await;
                self.request_poll();
            }
            _ => {}
        }
        true
    }

    pub async fn remove_by_source(&self, source: &str) {
        let (vias, forward_peers, has_local, removed_count) = {
            let mut table = self.table.lock();
            let result = table.remove_by_source(source);
            self.snapshot.store(Arc::new(table.clone()));
            result
        };

        if removed_count == 0 {
            return;
        }

        debug!("Removed all routes from source '{source}'");
        metrics::gauge!("bpa.rib.entries", "source" => source.to_string())
            .decrement(removed_count as f64);

        let mut changed = has_local;
        for v in vias {
            if let Some(peers) = self.find_peers(&v)
                && self.reset_peer_queues(peers).await
            {
                changed = true;
            }
        }
        for peer in forward_peers {
            if self.store.reset_peer_queue(peer).await {
                changed = true;
            }
            if self.store.reset_peer_ack_pending(peer).await {
                changed = true;
            }
        }
        if changed {
            self.request_poll();
        }
    }

    pub async fn add_forward(&self, node_id: NodeId, peer: u32) -> Result<bool> {
        let pattern: EidPattern = node_id.into();
        self.add(
            pattern,
            Self::FORWARDS_NAME.into(),
            Action::Internal(InternalAction::Forward(peer)),
            0,
        )
        .await
    }

    pub async fn remove_forward(&self, node_id: NodeId, peer: u32) -> bool {
        let pattern: EidPattern = node_id.into();
        self.remove(
            &pattern,
            Self::FORWARDS_NAME,
            Action::Internal(InternalAction::Forward(peer)),
            0,
        )
        .await
    }

    pub async fn add_service(&self, eid: Eid, service: Arc<Service>) -> Result<bool> {
        self.add(
            eid.into(),
            Self::SERVICES_NAME.into(),
            Action::Internal(InternalAction::Local(service)),
            self.service_priority,
        )
        .await
    }

    pub async fn remove_service(&self, eid: &Eid, service: Arc<Service>) -> bool {
        let pattern: EidPattern = eid.clone().into();
        self.remove(
            &pattern,
            Self::SERVICES_NAME,
            Action::Internal(InternalAction::Local(service)),
            self.service_priority,
        )
        .await
    }

    pub(crate) async fn register_agent(
        self: &Arc<Self>,
        name: String,
        agent: Arc<dyn RoutingAgent>,
    ) -> Result<Vec<NodeId>> {
        {
            let mut agents = self.agents.lock();
            let HashMapEntry::Vacant(e) = agents.entry(name.clone()) else {
                return Err(Error::AlreadyExists(name));
            };
            e.insert(agent.clone());
        }

        info!("Registered new routing agent: {name}");
        metrics::gauge!("bpa.rib.agents").increment(1.0);

        let node_ids: Vec<NodeId> = (&*self.node_ids).into();

        agent
            .on_register(Box::new(Sink::new(name, self.clone())), &node_ids)
            .await;

        Ok(node_ids)
    }

    pub(crate) async fn unregister_agent(&self, name: &str) {
        let agent = self.agents.lock().remove(name);

        if let Some(agent) = agent {
            metrics::gauge!("bpa.rib.agents").decrement(1.0);
            agent.on_unregister().await;
            self.remove_by_source(name).await;
            info!("Unregistered routing agent: {name}");
        }
    }

    pub(crate) async fn shutdown_agents(&self) {
        let agents = {
            let mut locked = self.agents.lock();
            let mut v = Vec::with_capacity(locked.len());
            v.extend(locked.drain());
            v
        };

        if !agents.is_empty() {
            metrics::gauge!("bpa.rib.agents").decrement(agents.len() as f64);
        }

        for (name, agent) in agents {
            agent.on_unregister().await;
            self.remove_by_source(&name).await;
            info!("Unregistered routing agent: {name}");
        }
    }

    pub fn add_address_type(&self, address_type: ClaAddressType, cla: Arc<Cla>) {
        self.address_types.lock().insert(address_type, cla);
    }

    pub fn remove_address_type(&self, address_type: &ClaAddressType) {
        self.address_types.lock().remove(address_type);
    }

    pub(super) fn has_agent(&self, name: &str) -> bool {
        self.agents.lock().contains_key(name)
    }

    fn expand_pattern(&self, pattern: EidPattern) -> EidPattern {
        if let Some(ipn) = &self.node_ids.ipn {
            pattern.expand_local_node(ipn).unwrap_or(pattern)
        } else {
            pattern
        }
    }

    fn expand_action(&self, action: Action) -> Action {
        match action {
            Action::Route(RouteAction::Via(eid)) => Action::Route(RouteAction::Via(
                self.node_ids.expand_local_node(&eid).unwrap_or(eid),
            )),
            other => other,
        }
    }

    async fn reset_peer_queues(&self, peers: HashSet<u32>) -> bool {
        let mut updated = false;
        for p in peers {
            if self.store.reset_peer_queue(p).await {
                updated = true;
            }
        }
        updated
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use hardy_bpv7::{
        block::ExtensionBlock,
        eid::{IpnNodeId, Service as EidService},
    };

    use super::*;
    use crate::bundle::{Bundle, tests::test_bundle};
    use crate::filter::slots::MetadataDelta;
    use crate::lanes::Lanes;
    use crate::services::registry::ServiceImpl;
    use crate::services::tests::NullService;
    use crate::storage::{BundleMemStorage, MetadataMemStorage};

    fn make_store() -> Arc<Store> {
        Arc::new(Store::new(
            NonZeroUsize::new(16).unwrap(),
            Arc::new(MetadataMemStorage::new(None)),
            Arc::new(BundleMemStorage::new(None, None)),
        ))
    }

    fn make_rib_from(store: Arc<Store>) -> Arc<Rib> {
        let node_ids = Arc::new(NodeIds {
            ipn: Some(IpnNodeId {
                allocator_id: 0,
                node_number: 1,
            }),
            dtn: None,
        });

        Arc::new(Rib::new(node_ids, store, 1))
    }

    fn make_rib() -> Arc<Rib> {
        make_rib_from(make_store())
    }

    // A complete `Service` for route entries: `Service::new` requires the
    // delivery queue and canonical EID, so the test wires a real channel.
    fn make_service(store: &Arc<Store>, eid: &str) -> Arc<Service> {
        let eid: Eid = eid.parse().unwrap();
        let (tx, _rx) = store.channel(
            crate::bundle::BundleStatus::DeliverPending {
                service: eid.clone(),
            },
            1,
        );
        Service::new(
            ServiceImpl::LowLevel(Arc::new(NullService)),
            EidService::Ipn(42),
            eid,
            tx,
            Lanes::Serial,
        )
    }

    fn add_route(rib: &Rib, pattern: &str, source: &str, action: Action, priority: u32) {
        let pattern: EidPattern = pattern.parse().unwrap();
        let entry = Entry {
            action,
            source: source.to_string(),
        };
        let mut table = rib.table.lock();
        table.insert(pattern, entry, priority).unwrap();
        rib.snapshot.store(Arc::new(table.clone()));
    }

    fn add_local_forward(rib: &Rib, node_id: NodeId, peer: u32) {
        let pattern: EidPattern = node_id.into();
        add_route(
            rib,
            &pattern.to_string(),
            "forward",
            Action::Internal(InternalAction::Forward(peer)),
            0,
        )
    }

    fn make_bundle(destination: &str) -> Bundle {
        test_bundle("ipn:0.99.1", destination)
    }

    fn ipn_node(n: u32) -> NodeId {
        NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: n,
        })
    }

    // Writes the routing inputs the way production does: through the
    // classification group's delta-apply write path.
    fn set_routing(bundle: &mut Bundle, table: Option<TableId>, key: Option<&str>) {
        bundle.metadata.apply(MetadataDelta {
            route_table: table,
            route_key: key.map(|k| k.parse().unwrap()),
            ..Default::default()
        });
    }

    #[test]
    fn test_exact_match() {
        let rib = make_rib();
        add_local_forward(&rib, ipn_node(2), 42);

        let bundle = make_bundle("ipn:0.2.1");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(matches!(
            result,
            Some(DispatchAction::Forward { peer: 42, .. })
        ));
    }

    #[test]
    fn test_default_route() {
        let rib = make_rib();
        add_route(
            &rib,
            "ipn:0.50.*",
            "default",
            Action::Route(RouteAction::Via("ipn:0.10.0".parse().unwrap())),
            1000,
        );
        add_local_forward(&rib, ipn_node(10), 99);

        let bundle = make_bundle("ipn:0.50.1");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(matches!(
            result,
            Some(DispatchAction::Forward { peer: 99, .. })
        ));
    }

    #[test]
    fn test_via_chain_next_hop_is_adjacent_neighbour() {
        let rib = make_rib();

        // Two levels of via indirection ending at a directly-connected neighbour:
        //   ipn:0.50.* -> via ipn:0.40.0 -> via ipn:0.3.0 -> Forward(77)
        add_route(
            &rib,
            "ipn:0.50.*",
            "chain",
            Action::Route(RouteAction::Via("ipn:0.40.0".parse().unwrap())),
            10,
        );
        add_route(
            &rib,
            "ipn:0.40.*",
            "chain",
            Action::Route(RouteAction::Via("ipn:0.3.0".parse().unwrap())),
            10,
        );
        add_local_forward(&rib, ipn_node(3), 77);

        let bundle = make_bundle("ipn:0.50.1");
        let Some(DispatchAction::Forward { peer: 77, next_hop }) =
            rib.decide(&bundle.bpv7, &bundle.metadata).action
        else {
            panic!("Via chain must resolve to the adjacent neighbour's peer");
        };

        // The next-hop carried into the queue assignment must be the adjacent
        // neighbour (ipn:0.3.0), not the first intermediate gateway
        // (ipn:0.40.0).
        assert_eq!(next_hop, "ipn:0.3.0".parse().unwrap());
    }

    #[test]
    fn test_no_route() {
        let rib = make_rib();
        let bundle = make_bundle("ipn:0.50.1");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(result.is_none());
    }

    #[test]
    fn test_recursion_loop() {
        let rib = make_rib();
        add_route(
            &rib,
            "ipn:0.2.*",
            "loop",
            Action::Route(RouteAction::Via("ipn:0.3.0".parse().unwrap())),
            10,
        );
        add_route(
            &rib,
            "ipn:0.3.*",
            "loop",
            Action::Route(RouteAction::Via("ipn:0.2.0".parse().unwrap())),
            10,
        );

        let bundle = make_bundle("ipn:0.2.1");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            result.is_none(),
            "Recursive route should return None (wait), not Drop"
        );
    }

    #[test]
    fn test_reflection() {
        let rib = make_rib();
        add_route(
            &rib,
            "ipn:0.5.*",
            "reflect",
            Action::Route(RouteAction::Reflect),
            10,
        );
        add_local_forward(&rib, ipn_node(4), 77);

        let mut bundle = make_bundle("ipn:0.5.1");
        bundle.metadata.per_hop.previous_node =
            ExtensionBlock::Decoded("ipn:0.4.0".parse().unwrap());
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(matches!(
            result,
            Some(DispatchAction::Forward { peer: 77, .. })
        ));
    }

    // The peer the CLA announced is the node the bundle came from, so
    // `Reflect` prefers it to the Previous Node block, which it falls back to
    // only where the CLA announced none, and that to the bundle's source.
    #[test]
    fn test_reflection_prefers_the_cla_peer() {
        let rib = make_rib();
        add_route(
            &rib,
            "ipn:0.5.*",
            "reflect",
            Action::Route(RouteAction::Reflect),
            10,
        );
        add_local_forward(&rib, ipn_node(3), 33);
        add_local_forward(&rib, ipn_node(4), 77);
        add_local_forward(&rib, ipn_node(99), 99);

        let mut bundle = make_bundle("ipn:0.5.1");
        let block: Eid = "ipn:0.4.0".parse().unwrap();
        for (peer_node, previous_node, expected) in [
            (
                Some(ipn_node(3)),
                ExtensionBlock::Decoded(block.clone()),
                33,
            ),
            (None, ExtensionBlock::Decoded(block), 77),
            (None, ExtensionBlock::Absent, 99),
        ] {
            bundle.metadata = BundleMetadata::ingress("test".into(), peer_node, None);
            bundle.metadata.per_hop.previous_node = previous_node;
            assert!(
                matches!(
                    rib.decide(&bundle.bpv7, &bundle.metadata).action,
                    Some(DispatchAction::Forward { peer, .. }) if peer == expected
                ),
                "expected peer {expected}"
            );
        }
    }

    #[test]
    fn test_reflection_no_double() {
        let rib = make_rib();
        add_route(
            &rib,
            "ipn:0.5.*",
            "r",
            Action::Route(RouteAction::Reflect),
            10,
        );
        add_route(
            &rib,
            "ipn:0.4.*",
            "r",
            Action::Route(RouteAction::Reflect),
            10,
        );

        let mut bundle = make_bundle("ipn:0.5.1");
        bundle.metadata.per_hop.previous_node =
            ExtensionBlock::Decoded("ipn:0.4.0".parse().unwrap());
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(result.is_none());
    }

    #[test]
    fn test_ecmp_hashing() {
        let rib = make_rib();
        add_route(
            &rib,
            "ipn:0.50.*",
            "ecmp_a",
            Action::Route(RouteAction::Via("ipn:0.10.0".parse().unwrap())),
            10,
        );
        add_route(
            &rib,
            "ipn:0.50.*",
            "ecmp_b",
            Action::Route(RouteAction::Via("ipn:0.11.0".parse().unwrap())),
            10,
        );
        add_local_forward(&rib, ipn_node(10), 10);
        add_local_forward(&rib, ipn_node(11), 11);

        let bundle = make_bundle("ipn:0.50.1");
        let result1 = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        let peer1 = match result1 {
            Some(DispatchAction::Forward { peer: p, .. }) => p,
            other => panic!("Expected Forward, got {other:?}"),
        };

        let mut bundle2 = make_bundle("ipn:0.50.1");
        bundle2.bpv7.primary.id = bundle.id().clone();
        let result2 = rib.decide(&bundle2.bpv7, &bundle2.metadata).action;
        let peer2 = match result2 {
            Some(DispatchAction::Forward { peer: p, .. }) => p,
            other => panic!("Expected Forward, got {other:?}"),
        };

        assert_eq!(peer1, peer2, "ECMP selection must be deterministic");
        assert!(
            peer1 == 10 || peer1 == 11,
            "Peer must be one of the ECMP targets, got {peer1}"
        );
    }

    #[test]
    fn test_ecmp_key_selects_group_not_member() {
        let rib = make_rib();
        add_route(
            &rib,
            "ipn:0.50.*",
            "ecmp_a",
            Action::Route(RouteAction::Via("ipn:0.10.0".parse().unwrap())),
            10,
        );
        add_route(
            &rib,
            "ipn:0.50.*",
            "ecmp_b",
            Action::Route(RouteAction::Via("ipn:0.11.0".parse().unwrap())),
            10,
        );
        add_local_forward(&rib, ipn_node(10), 10);
        add_local_forward(&rib, ipn_node(11), 11);

        // A keyed walk reaches the ECMP group even when the destination has
        // no route of its own — the key selects the group.
        let mut bundle = make_bundle("ipn:0.60.1");
        set_routing(&mut bundle, None, Some("ipn:0.50.7"));
        let keyed_off_destination = match rib.decide(&bundle.bpv7, &bundle.metadata).action {
            Some(DispatchAction::Forward { peer, .. }) => peer,
            other => panic!("Expected Forward, got {other:?}"),
        };
        assert!(
            keyed_off_destination == 10 || keyed_off_destination == 11,
            "Peer must be one of the ECMP targets, got {keyed_off_destination}"
        );

        // Member selection hashes the conversation only: the same
        // (source, destination) selects the same member whatever the
        // RoutingKey, provided the walks resolve to the same group. This
        // holds for every hash seed — lookup state is not hash input.
        let bundle = make_bundle("ipn:0.50.1");
        let expected = match rib.decide(&bundle.bpv7, &bundle.metadata).action {
            Some(DispatchAction::Forward { peer, .. }) => peer,
            other => panic!("Expected Forward, got {other:?}"),
        };
        let mut keyed = make_bundle("ipn:0.50.1");
        keyed.bpv7.primary.id = bundle.id().clone();
        set_routing(&mut keyed, Some(TableId::DEFAULT), Some("ipn:0.50.7"));
        let keyed = match rib.decide(&keyed.bpv7, &keyed.metadata).action {
            Some(DispatchAction::Forward { peer, .. }) => peer,
            other => panic!("Expected Forward, got {other:?}"),
        };
        assert_eq!(
            expected, keyed,
            "The RoutingKey must not perturb member selection within a group"
        );
    }

    #[test]
    fn test_ecmp_direct_forwards() {
        let rib = make_rib();

        // Two direct forward peers for the same node (redundant CLA links)
        add_local_forward(&rib, ipn_node(2), 42);
        add_local_forward(&rib, ipn_node(2), 43);

        // find_peers returns both
        let peers = rib.find_peers(&"ipn:0.2.1".parse().unwrap());
        assert_eq!(peers, Some([42, 43].into()));

        // find resolves deterministically to one of them
        let bundle = make_bundle("ipn:0.2.1");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        let peer = match result {
            Some(DispatchAction::Forward { peer: p, .. }) => p,
            other => panic!("Expected Forward, got {other:?}"),
        };
        assert!(
            peer == 42 || peer == 43,
            "Peer must be one of the direct forwards, got {peer}"
        );

        // Same bundle deterministically picks the same peer
        let mut bundle2 = make_bundle("ipn:0.2.1");
        bundle2.bpv7.primary.id = bundle.id().clone();
        let result2 = rib.decide(&bundle2.bpv7, &bundle2.metadata).action;
        let peer2 = match result2 {
            Some(DispatchAction::Forward { peer: p, .. }) => p,
            other => panic!("Expected Forward, got {other:?}"),
        };
        assert_eq!(peer, peer2, "ECMP selection must be deterministic");
    }

    #[test]
    fn test_key_overrides_destination() {
        let rib = make_rib();
        add_local_forward(&rib, ipn_node(2), 42);

        // No route exists for the destination; the key routes the bundle.
        let mut bundle = make_bundle("ipn:0.50.1");
        set_routing(&mut bundle, None, Some("ipn:0.2.1"));
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            matches!(result, Some(DispatchAction::Forward { peer: 42, .. })),
            "The key must drive the walk when the destination has no route, got {result:?}"
        );

        // The override is total: a key with no route waits, even though the
        // destination itself has one.
        let mut bundle = make_bundle("ipn:0.2.1");
        set_routing(&mut bundle, None, Some("ipn:0.60.1"));
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            result.is_none(),
            "A keyed lookup must not fall back to the destination, got {result:?}"
        );
    }

    #[test]
    fn test_unknown_table_waits() {
        let rib = make_rib();
        add_local_forward(&rib, ipn_node(2), 42);

        let mut bundle = make_bundle("ipn:0.2.1");
        set_routing(&mut bundle, Some(TableId::new(1)), None);
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            result.is_none(),
            "A lookup naming a table that does not exist must wait, not fall through, got {result:?}"
        );

        // An explicit default table is the default table (per-field
        // last-writer-wins overwrites the stored table).
        set_routing(&mut bundle, Some(TableId::DEFAULT), None);
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            matches!(result, Some(DispatchAction::Forward { peer: 42, .. })),
            "An explicit default table must walk as None does, got {result:?}"
        );
    }

    #[test]
    fn test_admin_endpoint_lookup() {
        let rib = make_rib();
        let bundle = make_bundle("ipn:0.1.0");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            matches!(result, Some(DispatchAction::AdminEndpoint)),
            "Admin EID should resolve to AdminEndpoint, got {result:?}"
        );
    }

    #[test]
    fn test_unregistered_local_waits() {
        let rib = make_rib();
        let bundle = make_bundle("ipn:0.1.99");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            result.is_none(),
            "Unregistered local service should wait (no route), got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_concrete_service_matches() {
        let store = make_store();
        let rib = make_rib_from(store.clone());
        add_route(
            &rib,
            "ipn:0.1.42",
            "services",
            Action::Internal(InternalAction::Local(make_service(&store, "ipn:0.1.42"))),
            1,
        );

        let bundle = make_bundle("ipn:0.1.42");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            matches!(result, Some(DispatchAction::Deliver(_))),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_concrete_service_ignores_remote_eid() {
        let store = make_store();
        let rib = make_rib_from(store.clone());
        add_route(
            &rib,
            "ipn:0.1.42",
            "services",
            Action::Internal(InternalAction::Local(make_service(&store, "ipn:0.1.42"))),
            1,
        );

        let bundle = make_bundle("ipn:0.2.42");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            result.is_none(),
            "Remote EID should not match local service route, got {result:?}"
        );
    }

    #[test]
    fn test_admin_endpoint_matches_concrete() {
        let rib = make_rib();
        let bundle = make_bundle("ipn:0.1.0");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            matches!(result, Some(DispatchAction::AdminEndpoint)),
            "got {result:?}"
        );
    }

    #[test]
    fn test_explicit_drop_overrides_wait() {
        let rib = make_rib();
        add_route(
            &rib,
            "ipn:0.1.*",
            "policy",
            Action::Route(RouteAction::Drop(Some(
                ReasonCode::DestinationEndpointIDUnavailable,
            ))),
            10,
        );

        let bundle = make_bundle("ipn:0.1.99");
        let result = rib.decide(&bundle.bpv7, &bundle.metadata).action;
        assert!(
            matches!(
                result,
                Some(DispatchAction::Drop(Some(
                    ReasonCode::DestinationEndpointIDUnavailable
                )))
            ),
            "Explicit drop rule should override default wait, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_reject_null_next_hop() {
        let rib = make_rib();
        let result = rib
            .add(
                "ipn:0.2.*".parse().unwrap(),
                "test".into(),
                Action::Route(RouteAction::Via(Eid::Null)),
                10,
            )
            .await;
        assert!(
            matches!(result, Err(Error::NullNextHop)),
            "Via null endpoint should be rejected, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_reject_via_own_node() {
        let rib = make_rib();
        let result = rib
            .add(
                "ipn:0.99.*".parse().unwrap(),
                "test".into(),
                Action::Route(RouteAction::Via("ipn:0.1.0".parse().unwrap())),
                10,
            )
            .await;
        assert!(
            matches!(result, Err(Error::ViaOwnNode(_))),
            "Via own node should be rejected, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_allow_default_route() {
        let rib = make_rib();
        let result = rib
            .add(
                "*:**".parse().unwrap(),
                "test".into(),
                Action::Route(RouteAction::Via("ipn:0.2.0".parse().unwrap())),
                10,
            )
            .await;
        assert!(
            matches!(result, Ok(true)),
            "Default route should be accepted, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_route_add_wakes_waiting_poller() {
        let rib = make_rib();

        // A connected but idle peer for ipn:0.2.0 — no queued bundles, so
        // reset_peer_queues() flips nothing.
        add_local_forward(&rib, ipn_node(2), 42);

        let mut notified = core::pin::pin!(rib.poll_waiting_notify.notified());
        assert!(futures::poll!(notified.as_mut()).is_pending());

        rib.add(
            "ipn:0.7.*".parse().unwrap(),
            "test".into(),
            Action::Route(RouteAction::Via("ipn:0.2.0".parse().unwrap())),
            10,
        )
        .await
        .unwrap();

        assert!(
            futures::poll!(notified.as_mut()).is_ready(),
            "Route add must wake the Waiting poller even when no peer queue was preempted"
        );
    }
}
