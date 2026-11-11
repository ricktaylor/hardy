use core::num::{NonZeroU64, NonZeroUsize};

use futures::join;
use hardy_bpv7::{
    bpsec::edit::BPSecEditor as _,
    editor::{self, Chunk, Editor},
    eid::Eid,
    parse::{Parsed, parse},
    status_report::ReasonCode,
};
use hardy_eid_patterns::EidPattern;

use super::*;
use crate::{HashSet, filter::pack::chains::FilterChains};

mod admin;
mod deliver;
mod dispatch;
mod forward;
mod ingress;
mod originate;
mod reassemble;
mod report;
mod restart;
mod validate;

// The default bound on a single reassembled bundle. Streaming producers
// dissolved the transport-level caps that used to bound ingress implicitly,
// so the concat chokepoint enforces one; sized generously above the old
// 16 MiB wire cap to leave room for large ADUs. The cap is admission
// policy, and the end-state default is "no policy" (`None`) — this default
// exists only while ingress accumulates whole bundles in memory.
const DEFAULT_MAX_BUNDLE_SIZE: NonZeroU64 = NonZeroU64::new(64 * 1024 * 1024).unwrap();

// The allocator's per-allocation limit (`isize::MAX` bytes) is the largest
// bound a single in-memory accumulation can reach, so any configured cap is
// clamped to it once, at construction. The clamp buys two invariants: the
// advertised and enforced values are the same number by construction, and
// narrowing the cap into the `usize` domain cannot fail.
const ADDRESSABLE_CAP: NonZeroU64 = NonZeroU64::new(isize::MAX as u64).unwrap();

/// The dispatcher's plain configuration values, gathered by the builder.
pub struct Config {
    pub status_reports: bool,
    pub poll_channel_depth: NonZeroUsize,
    pub processing_pool_size: NonZeroUsize,
    pub max_bundle_size: Option<NonZeroU64>,
    /// Pre-drain gate: require primary-block integrity protection
    /// (RFC 9171 §4.3.1).
    pub primary_block_integrity: bool,
    /// Peers whose next hop requires legacy 2-element IPN EID encoding in
    /// the per-hop rewrite stage.
    pub ipn_legacy_peers: Vec<EidPattern>,
}

/// The resolution of a hand-off offer: every exit of `offer_to_cla` and
/// `offer_to_service` is one of these variants, consumed exactly once by
/// `Dispatcher::resolve_offer`. `ForwardAckPending`/`DeliveryAckPending`
/// have no storage poller and the reaper defers their expiry, so a claim an
/// offer left unresolved would be a bundle invisible until restart — this
/// return type makes that unwritable.
#[must_use = "a hand-off claim must be resolved"]
enum OfferOutcome {
    /// The hand-off completed: the bundle left the node (transfer) or was
    /// consumed by the service (delivery).
    Completed(bundle::Bundle),
    /// Terminal failure: drop with the reason (reported), or delete
    /// silently when the filter gave none.
    Dropped(bundle::Bundle, Option<ReasonCode>),
    /// Park for a future opportunity, closing the park-vs-poll window
    /// against the routing snapshot captured when the flight began.
    Parked(bundle::Bundle, bundle::BundleStatus, routing::RibSnapshot),
    /// Deliberate detach: the CLA owns the transfer (`Accepted`) and
    /// resolves the claim later via `transfer_outcome`.
    Detached(bundle::Bundle),
    /// Re-enter dispatch for a fresh routing decision.
    Redispatch(bundle::Bundle),
}

/// Which hand-off produced an [`OfferOutcome`] — completion reports and
/// counters differ.
enum OfferKind {
    Forward,
    Delivery,
}

pub(crate) struct Dispatcher {
    tasks: hardy_async::TaskPool,
    processing_pool: hardy_async::BoundedTaskPool,
    store: Arc<storage::store::Store>,
    rib: Arc<routing::Rib>,
    key_provider: Arc<dyn keys::KeyProvider>,
    filters: FilterChains,
    cla_registry: hardy_async::sync::spin::Once<Arc<cla::registry::ClaRegistry>>,

    dispatch_tx: storage::channel::Sender,

    status_reports: bool,
    node_ids: Arc<node_ids::NodeIds>,
    poll_channel_depth: usize,
    max_bundle_size: Option<NonZeroU64>,
    primary_block_integrity: bool,
    ipn_legacy_peers: Vec<EidPattern>,
}

impl Dispatcher {
    /// Construct the dispatcher and return it with a deferred-start closure
    /// for the dispatch-queue consumer.
    ///
    /// The closure demands the CLA registry by value and wires it before
    /// spawning the consumer, because the dispatch channel's storage poller
    /// recovers persisted `DispatchPending` bundles as soon as the consumer
    /// drains them, and processing one dereferences the registry. It owns
    /// the channel receiver, so a second start path cannot exist.
    pub fn new(
        config: Config,
        node_ids: Arc<node_ids::NodeIds>,
        store: Arc<storage::store::Store>,
        rib: Arc<routing::Rib>,
        key_provider: Arc<dyn keys::KeyProvider>,
        filters: FilterChains,
    ) -> (Arc<Self>, impl FnOnce(Arc<cla::registry::ClaRegistry>)) {
        if config.status_reports {
            warn!("Bundle status reports are enabled");
        }

        let poll_channel_depth_usize: usize = config.poll_channel_depth.into();

        // DispatchPending marks "queued": the consumer claims each bundle to
        // Dispatching on dequeue, so the channel's storage poller (which
        // recovers by this status) can never re-queue a bundle that is
        // already being processed.
        let (dispatch_tx, dispatch_rx) = store.channel(
            bundle::BundleStatus::DispatchPending,
            poll_channel_depth_usize,
        );

        let dispatcher = Arc::new(Self {
            tasks: hardy_async::TaskPool::new(),
            processing_pool: hardy_async::BoundedTaskPool::new(config.processing_pool_size),
            store,
            rib,
            key_provider,
            filters,
            cla_registry: hardy_async::sync::spin::Once::new(),
            dispatch_tx,
            status_reports: config.status_reports,
            node_ids,
            poll_channel_depth: poll_channel_depth_usize,
            // Interim: an unset cap takes the private default while ingress
            // buffers in memory; streaming makes "no policy" the default.
            max_bundle_size: Some(
                config
                    .max_bundle_size
                    .unwrap_or(DEFAULT_MAX_BUNDLE_SIZE)
                    .min(ADDRESSABLE_CAP),
            ),
            primary_block_integrity: config.primary_block_integrity,
            ipn_legacy_peers: config.ipn_legacy_peers,
        });

        let d = dispatcher.clone();
        (dispatcher, move |cla_registry| {
            d.cla_registry.call_once(|| cla_registry);
            let dispatcher = d.clone();
            hardy_async::spawn!(d.tasks, "dispatch_queue_consumer", async move {
                dispatcher.run_dispatch_queue(dispatch_rx).await
            });
        })
    }

    // The dispatch size-cap policy, folded into the effective value
    // advertised to CLAs at registration; `None` = no policy.
    pub(crate) fn max_bundle_size(&self) -> Option<NonZeroU64> {
        self.max_bundle_size
    }

    // The cap in the wire domain, where declared lengths are compared: no
    // policy leaves only the allocator's addressable bound, and any
    // configured cap was clamped to it at construction.
    fn max_bundle_size_wire(&self) -> u64 {
        self.max_bundle_size.unwrap_or(ADDRESSABLE_CAP).get()
    }

    // The cap as an in-memory accumulation bound: the wire cap, which the
    // construction-time clamp guarantees fits a `usize`.
    // TODO: interim seam — the streaming pipeline derives the whole-bundle
    // length in the u64 domain and spools payloads to storage, removing this
    // usize-domain bound entirely (see docs/streaming_pipeline_design.md).
    fn max_bundle_size_mem(&self) -> usize {
        usize::try_from(self.max_bundle_size_wire())
            .trace_expect("cap clamped to the addressable bound at construction")
    }

    fn cla_registry(&self) -> &Arc<cla::registry::ClaRegistry> {
        // Other readers (poll_waiting, driven from Rib::start) cannot be
        // proven wired by the type system; this expect is the backstop.
        self.cla_registry
            .get()
            .trace_expect("CLA registry not initialized")
    }

    pub async fn shutdown(&self) {
        self.dispatch_tx.close();
        // The dispatch-queue consumer drains the closed queue into the
        // processing pool, so it is joined first: a bundle it receives after
        // the pool's join would still be processing when shutdown returns.
        self.tasks.shutdown().await;
        self.processing_pool.shutdown().await;
    }

    /// Load bundle data, dropping the bundle with `DepletedStorage` if the
    /// data is missing and the bundle has not yet expired. Expired-and-missing
    /// bundles are left for the reaper to handle (it will drop them with
    /// `LifetimeExpired`).
    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn load_data_or_drop(&self, bundle: bundle::Bundle) -> Option<(bundle::Bundle, Bytes)> {
        let storage_name = bundle
            .metadata
            .storage_name
            .as_ref()
            .trace_expect("Bundle without storage_name reached load_data_or_drop");

        match self.store.load_data(storage_name).await {
            Some(data) => Some((bundle, data)),
            None => {
                if !bundle.has_expired() {
                    // Bundle data was deleted while queued - not reaped
                    self.drop_bundle(bundle, ReasonCode::DepletedStorage).await;
                }
                None
            }
        }
    }

    // Every drop is a terminal resolution, claimed with a conditional
    // tombstone. Callers own their bundle through the pipeline's claim
    // discipline, but the reaper expires bundles regardless of owner, so
    // any drop can race it, and it races them. Losing the claim means
    // another resolver's deletion report has gone out; this one stays
    // silent rather than contradict it. Callers therefore pass a bundle
    // whose metadata is already stored, with a current status snapshot.
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle)))]
    pub async fn drop_bundle(&self, bundle: bundle::Bundle, reason: ReasonCode) {
        if !self.store.tombstone_if(&bundle).await {
            debug!(
                "Drop of bundle {} lost the resolution race, ignored",
                bundle.id()
            );
            return;
        }
        metrics::counter!("bpa.bundle.dropped", "reason" => crate::otel_metrics::reason_label(&reason)).increment(1);
        self.report_bundle_deletion(&bundle, reason).await;
        self.delete_bundle(bundle).await
    }

    /// Park a claimed bundle for a future opportunity, closing the
    /// park-vs-poll window.
    ///
    /// The park is a conditional swap: the reaper or a sweep can resolve the
    /// bundle at any await, and a park must never resurrect a tombstone. On
    /// a win, if the route table changed while the bundle was in flight
    /// (`seen` is captured when the flight begins), the event's poll took
    /// its snapshot before this park was visible and cannot have seen the
    /// bundle — so re-enter dispatch once instead of sleeping. Re-dispatch
    /// only fires when the table actually changed, so a deterministic
    /// failure cannot spin; and a racing poll that *did* see the park
    /// arbitrates through the claim-back CAS, so exactly one side proceeds.
    ///
    /// A re-dispatch discards the in-hand copy and re-enters from the
    /// persisted representation: parks persist status only, and a failure
    /// exit may hand in a bundle carrying in-memory rewrites (hop count,
    /// filter mutations) whose block extents no longer index the stored
    /// bytes. Reloading here keeps that invariant in one place instead of
    /// at every caller's exit.
    pub async fn park_bundle(
        &self,
        mut bundle: bundle::Bundle,
        parked: bundle::BundleStatus,
        seen: &routing::RibSnapshot,
    ) {
        if !self.store.swap_status(&mut bundle, &parked).await {
            debug!("Bundle already resolved, dropping duplicate copy");
            return;
        }

        if self.rib.table_changed_since(seen)
            && self
                .store
                .swap_status(&mut bundle, &bundle::BundleStatus::Dispatching)
                .await
        {
            let Some(bundle) = self.store.get_metadata(bundle.id()).await else {
                // Someone resolved the bundle after the swap (e.g. the
                // reaper dropped it as expired); their resolution stands.
                debug!("Re-dispatch lost the bundle to a concurrent resolution");
                return;
            };
            debug!("Routing changed mid-flight, re-dispatching parked bundle");
            return self.dispatch_bundle(bundle).await;
        }

        self.store.watch_bundle(bundle).await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle)))]
    async fn delete_bundle(&self, bundle: bundle::Bundle) {
        if let Some(storage_name) = &bundle.metadata.storage_name {
            self.store.delete_data(storage_name).await;
        }
        self.store.tombstone_metadata(bundle.id()).await;

        metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(&bundle.status)).decrement(1.0);
    }

    /// Resolve a hand-off offer's outcome — the single consumer of
    /// [`OfferOutcome`], shared by forwarding and delivery.
    async fn resolve_offer(&self, kind: OfferKind, outcome: OfferOutcome) {
        match outcome {
            OfferOutcome::Completed(bundle) => {
                // The terminal claim is a conditional tombstone: a
                // concurrent resolver (a peer sweep mid-transfer, a restart
                // re-park) may have got there first, and losing the claim
                // means its resolution has gone out — this one stays silent
                // rather than contradict it.
                if !self.store.tombstone_if(&bundle).await {
                    debug!(
                        "Hand-off completion for {} lost the resolution race, ignored",
                        bundle.id()
                    );
                    return;
                }
                match kind {
                    OfferKind::Forward => {
                        metrics::counter!("bpa.bundle.forwarded").increment(1);
                        self.report_bundle_forwarded(&bundle).await;
                    }
                    OfferKind::Delivery => {
                        metrics::counter!("bpa.bundle.delivered").increment(1);
                        self.report_bundle_delivery(&bundle).await;
                    }
                }
                // Not drop_bundle(): a completed hand-off removes the bundle's
                // "Forward pending" retention constraint and discards it (RFC
                // 9171 §5.4 Step 5 for a forward, §5.4.2 Step 2 via §5.3 Step 2
                // for a delivery, then §5.11); only a §5.10 deletion reports a
                // deletion.
                self.delete_bundle(bundle).await
            }
            OfferOutcome::Dropped(bundle, Some(reason)) => self.drop_bundle(bundle, reason).await,
            OfferOutcome::Dropped(bundle, None) => self.delete_bundle(bundle).await,
            OfferOutcome::Parked(bundle, parked, seen) => {
                self.park_bundle(bundle, parked, &seen).await
            }
            OfferOutcome::Detached(bundle) => {
                // The counterparty owns the hand-off and resolves the claim
                // later (`transfer_outcome`). The watch stays armed even
                // though the expiry pass defers this status: if a peer
                // sweep parks the bundle before its expiry, the live entry
                // still reaps it promptly.
                self.store.watch_bundle(bundle).await
            }
            OfferOutcome::Redispatch(bundle) => self.dispatch_bundle(bundle).await,
        }
    }

    /// Create a per-service delivery channel: the hybrid storage channel
    /// whose target status is `DeliverPending { service }`. The channel's
    /// creation-time poll recovers any bundle already persisted in that
    /// status for this EID. The sender becomes the `Service`'s constructor
    /// argument; the receiver goes to
    /// [`start_delivery_queue`](Self::start_delivery_queue) once the
    /// service is published.
    pub fn new_delivery_channel(
        &self,
        service_eid: &Eid,
    ) -> (
        storage::channel::Sender,
        hardy_async::closeable::Receiver<bundle::Bundle>,
    ) {
        self.store.channel(
            bundle::BundleStatus::DeliverPending {
                service: service_eid.clone(),
            },
            self.poll_channel_depth,
        )
    }

    /// Spawn a published service's delivery consumer. Mirrors the per-peer
    /// egress queues (`cla::peers`), including their serialization: one
    /// delivery at a time per service, in queue order.
    pub fn start_delivery_queue(
        self: &Arc<Self>,
        service: Arc<services::registry::Service>,
        rx: hardy_async::closeable::Receiver<bundle::Bundle>,
    ) {
        let dispatcher = self.clone();
        hardy_async::spawn!(self.tasks, "delivery_queue_poller", async move {
            while let Ok(bundle) = rx.recv().await {
                dispatcher.deliver_bundle(service.clone(), bundle).await;
            }
        });
    }

    pub async fn poll_service_waiting(self: &Arc<Self>, source: &Eid) {
        let (stream, rx) = hardy_async::channel::bounded::<bundle::Bundle>(self.poll_channel_depth);

        let dispatcher = self.clone();

        join!(
            async {
                self.store
                    .poll_service_waiting(source.clone(), &stream)
                    .await;
                drop(stream);
            },
            async {
                while let Ok(mut bundle) = rx.recv().await {
                    // Claim the bundle out of WaitingForService: overlapping
                    // polls (a re-registering service) or a concurrent cancel
                    // must not dispatch — and potentially deliver — the same
                    // bundle twice
                    if !dispatcher
                        .store
                        .swap_status(&mut bundle, &bundle::BundleStatus::Dispatching)
                        .await
                    {
                        debug!("Service-waiting bundle already claimed, skipping");
                        continue;
                    }
                    dispatcher.dispatch_bundle(bundle).await;
                }
            }
        );
    }

    fn key_provider(
        &self,
    ) -> impl Fn(&hardy_bpv7::Bundle, &[u8]) -> Box<dyn hardy_bpv7::bpsec::key::KeySource> + Clone + '_
    {
        |bundle, data| self.key_provider.key_source(bundle, data)
    }

    fn key_source(
        &self,
        bundle: &hardy_bpv7::Bundle,
        data: &[u8],
    ) -> Box<dyn hardy_bpv7::bpsec::key::KeySource> {
        self.key_provider.key_source(bundle, data)
    }

    /// Applies the block removals ingress scheduled to a bundle's wire form
    /// for one output attempt, ahead of the output filter chain.
    ///
    /// The removals are the RFC 9172 §5.1.1 failure-drops and the
    /// unrecognised blocks flagged `delete_block_on_failure` (RFC 9171 §5.6
    /// Step 4); the stored bundle keeps the blocks. The rebuilt block map
    /// replaces the record's, so the pair stays consistent (the primary is
    /// never replaced). Nothing scheduled costs one branch.
    ///
    /// A removal the cascade refuses stays, logged, and the other removals
    /// go: one that would shrink an encrypted BIB covering a block that
    /// stays, or one an encrypted BIB this node cannot read may cover. The
    /// bytes were validated at ingress, so any other failure is a BPA bug or
    /// storage corruption, and fatal.
    fn strip_removed_blocks(&self, bundle: &mut bundle::Bundle, data: Bytes) -> Bytes {
        if bundle.metadata.to_remove.is_empty() {
            return data;
        }
        let Parsed {
            data, bundle: raw, ..
        } = parse(data).trace_expect("The stored bundle's bytes do not decode");
        let key_source = self.key_source(&raw, &data);
        let mut to_remove: HashSet<u64> = bundle.metadata.to_remove.iter().copied().collect();
        let mut editor = Editor::new(&raw, &data).with_key_source(key_source.as_ref());
        // A refusal returns the editor unchanged but for the coverage its
        // decrypts resolved, so the next attempt starts from it.
        while !to_remove.is_empty() {
            match editor.remove_blocks(&to_remove) {
                Ok((ed, _)) => {
                    editor = ed;
                    break;
                }
                Err((ed, error)) => {
                    editor = ed;
                    match refused_removal(&error).filter(|n| to_remove.remove(n)) {
                        // A block the RFCs require removed stays, and the
                        // bundle travels on with it: the operator should see
                        // that.
                        Some(block) => warn!(
                            bundle.id = %bundle.id(),
                            "Block {block} stays as received, though it must be removed (RFC 9172 §5.1.1, RFC 9171 §5.6): {error}"
                        ),
                        None => Err(error).trace_expect("The scheduled block removals failed"),
                    }
                }
            }
        }
        let (stripped, chunks) = editor
            .rebuild_bundle()
            .trace_expect("The scheduled block removals failed to rebuild the bundle");
        bundle.bpv7.blocks = stripped.blocks;
        Chunk::flatten_bytes(chunks, data)
    }
}

/// Returns the scheduled removal the cascade refused.
///
/// The block stays: one whose removal would shrink an encrypted BIB, or one
/// an encrypted BIB this node cannot read may cover.
fn refused_removal(error: &editor::Error) -> Option<u64> {
    match error {
        editor::Error::ShrinksEncryptedBib { block, .. } | editor::Error::MaybeHasBib(block) => {
            Some(*block)
        }
        _ => None,
    }
}

// Fixtures shared by the dispatcher's submodule tests.
#[cfg(test)]
pub mod tests {
    use hardy_bpv7::eid::{IpnNodeId, NodeId};
    #[cfg(feature = "rfc9173")]
    use hardy_bpv7::{
        block,
        bpsec::{
            encryptor::{self, Encryptor},
            key::{EncAlgorithm, Key, KeyAlgorithm, KeySet, KeySource, Operation, Type},
            rfc9173::ScopeFlags,
            signer::{self, Signer},
        },
        builder::Builder,
        creation_timestamp::CreationTimestamp,
    };
    #[cfg(feature = "rfc9173")]
    use rand::{TryRng, rngs::SysRng};

    use super::*;
    use crate::{
        keys::{KeyProvider, NullKeyProvider},
        node_ids::NodeIds,
        storage::{BundleMemStorage, MetadataMemStorage},
    };

    pub async fn dispatcher(
        metadata_store: Arc<MetadataMemStorage>,
        data_store: Arc<BundleMemStorage>,
    ) -> Arc<Dispatcher> {
        dispatcher_with_key_provider(metadata_store, data_store, Arc::new(NullKeyProvider)).await
    }

    pub async fn dispatcher_with_key_provider(
        metadata_store: Arc<MetadataMemStorage>,
        data_store: Arc<BundleMemStorage>,
        key_provider: Arc<dyn KeyProvider>,
    ) -> Arc<Dispatcher> {
        let store = Arc::new(storage::store::Store::new(
            NonZeroUsize::new(16).unwrap(),
            metadata_store,
            data_store,
        ));
        let node_ids = Arc::new(
            NodeIds::try_from(
                [NodeId::Ipn(IpnNodeId {
                    allocator_id: 0,
                    node_number: 1,
                })]
                .as_slice(),
            )
            .unwrap(),
        );
        let rib = routing::RibBuilder::new()
            .build(node_ids.clone(), store.clone())
            .await
            .unwrap();
        let filters = crate::filter::pack::chains::FilterChains::freeze(Vec::new());
        let (dispatcher, _start) = Dispatcher::new(
            Config {
                status_reports: false,
                poll_channel_depth: NonZeroUsize::new(16).unwrap(),
                processing_pool_size: NonZeroUsize::new(4).unwrap(),
                max_bundle_size: None,
                primary_block_integrity: false,
                ipn_legacy_peers: Vec::new(),
            },
            node_ids,
            store,
            rib,
            key_provider,
            filters,
        );
        dispatcher
    }

    // Immaterial key values: generated per the no-literal-keys rule.
    #[cfg(feature = "rfc9173")]
    fn random_key(len: usize) -> Vec<u8> {
        let mut key = vec![0u8; len];
        SysRng.try_fill_bytes(&mut key).unwrap();
        key
    }

    #[cfg(feature = "rfc9173")]
    fn sign_key() -> Key {
        Key {
            key_type: Type::octet_sequence(random_key(32)),
            key_algorithm: Some(KeyAlgorithm::HS256),
            enc_algorithm: None,
            operations: Some([Operation::Sign, Operation::Verify].into_iter().collect()),
            id: None,
            key_use: None,
        }
    }

    #[cfg(feature = "rfc9173")]
    fn enc_key() -> Key {
        Key {
            key_type: Type::octet_sequence(random_key(32)),
            key_algorithm: None,
            enc_algorithm: Some(EncAlgorithm::A256GCM),
            operations: Some(
                [Operation::Encrypt, Operation::Decrypt]
                    .into_iter()
                    .collect(),
            ),
            id: None,
            key_use: None,
        }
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

    // A received bundle with three unrecognised blocks flagged
    // `delete_block_on_failure`: A, signed with the payload under one BIB and
    // encrypted with it and that BIB; B, with no security operation; and C,
    // signed alone and encrypted with its own BIB. Each encryption is under
    // `enc_key`: (bytes, [A, B, C], C's BIB).
    #[cfg(feature = "rfc9173")]
    fn encrypted_bibs_bundle(enc_key: &Key) -> (Bytes, [u64; 3], u64) {
        let flags = block::Flags {
            delete_block_on_failure: true,
            ..Default::default()
        };
        let (built, data) =
            Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.3.99".parse().unwrap())
                .add_extension_block(block::Type::Unrecognised(200))
                .unwrap()
                .with_flags(flags.clone())
                .build(b"signed with the payload".as_slice().into())
                .add_extension_block(block::Type::Unrecognised(201))
                .unwrap()
                .with_flags(flags.clone())
                .build(b"unprotected".as_slice().into())
                .add_extension_block(block::Type::Unrecognised(202))
                .unwrap()
                .with_flags(flags)
                .build(b"signed alone".as_slice().into())
                .with_payload(b"payload".as_slice().into())
                .build(CreationTimestamp::now())
                .unwrap();
        let [a, b, c] = [200, 201, 202].map(|code| {
            *built
                .blocks
                .iter()
                .find(|(_, b)| b.block_type == block::Type::Unrecognised(code))
                .expect("the builder emitted the block")
                .0
        });

        // Targets share a BIB only when signed with the same key, and only
        // under a scope that leaves the security header out.
        let scope = ScopeFlags {
            include_security_header: false,
            ..ScopeFlags::default()
        };
        let source: Eid = "ipn:0.2.1".parse().unwrap();
        let (shared_key, own_key) = (sign_key(), sign_key());
        let signed = Signer::new(&built, &data)
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(scope.clone()),
                source.clone(),
                &shared_key,
            )
            .map_err(|(_, e)| e)
            .expect("sign the payload")
            .sign_block(
                a,
                signer::Context::HMAC_SHA2(scope.clone()),
                source.clone(),
                &shared_key,
            )
            .map_err(|(_, e)| e)
            .expect("sign A with the payload")
            .sign_block(
                c,
                signer::Context::HMAC_SHA2(scope.clone()),
                source.clone(),
                &own_key,
            )
            .map_err(|(_, e)| e)
            .expect("sign C alone")
            .rebuild()
            .expect("rebuild the signed bundle");
        let signed = parse(Bytes::from(signed)).expect("parse the signed bundle");
        let block::BibCoverage::Some(bib_c) = signed.bundle.blocks[&c].bib else {
            panic!("C is signed");
        };

        // Encrypting a target encrypts the BIB over it and that BIB's other
        // targets too (RFC 9172 §3.9).
        let encrypted = Encryptor::new(&signed.bundle, &signed.data)
            .encrypt_block(
                1,
                encryptor::Context::AES_GCM(scope.clone()),
                source.clone(),
                enc_key,
            )
            .map_err(|(_, e)| e)
            .expect("encrypt the payload")
            .encrypt_block(c, encryptor::Context::AES_GCM(scope), source, enc_key)
            .map_err(|(_, e)| e)
            .expect("encrypt C")
            .rebuild()
            .expect("rebuild the encrypted bundle");
        (Bytes::from(encrypted), [a, b, c], bib_c)
    }

    // `data`, as `strip_removed_blocks` writes it for one output attempt at a
    // node holding `key_provider`'s keys, with `to_remove` scheduled, and the
    // record it leaves.
    #[cfg(feature = "rfc9173")]
    async fn strip(
        key_provider: Arc<dyn KeyProvider>,
        data: &Bytes,
        to_remove: &[u64],
    ) -> (bundle::Bundle, Parsed) {
        let dispatcher = dispatcher_with_key_provider(
            Arc::new(MetadataMemStorage::new(None)),
            Arc::new(BundleMemStorage::new(None, None)),
            key_provider,
        )
        .await;
        let mut metadata = bundle::BundleMetadata::originated();
        metadata.to_remove = to_remove.to_vec();
        let mut bundle = bundle::Bundle {
            bpv7: parse(data.clone()).unwrap().bundle,
            metadata,
            status: bundle::BundleStatus::ForwardAckPending { peer: 7 },
        };
        let data = dispatcher.strip_removed_blocks(&mut bundle, data.clone());
        (bundle, parse(data).expect("the stripped bundle parses"))
    }

    // The block numbers of `bundle`, in order.
    #[cfg(feature = "rfc9173")]
    fn block_numbers(bundle: &hardy_bpv7::Bundle) -> Vec<u64> {
        let mut numbers: Vec<u64> = bundle.blocks.keys().copied().collect();
        numbers.sort_unstable();
        numbers
    }

    // Ingress schedules every unrecognised block flagged
    // `delete_block_on_failure` for removal (RFC 9171 §5.6 Step 4). A node
    // holding no key cannot read the encrypted BIBs that may cover A and C,
    // so those two stay as received and B goes.
    #[cfg(feature = "rfc9173")]
    #[tokio::test]
    async fn a_keyless_strip_keeps_a_block_an_unread_bib_may_cover() {
        let (data, [a, b, c], _) = encrypted_bibs_bundle(&enc_key());
        let received = parse(data.clone()).unwrap();

        let (bundle, stripped) = strip(Arc::new(NullKeyProvider), &data, &[a, b, c]).await;

        let mut expected = block_numbers(&received.bundle);
        expected.retain(|&n| n != b);
        assert_eq!(block_numbers(&stripped.bundle), expected);
        for n in [a, c] {
            assert_eq!(
                stripped.bundle.blocks[&n].payload(&stripped.data),
                received.bundle.blocks[&n].payload(&received.data),
                "block {n} stays as received"
            );
        }
        assert_eq!(bundle.bpv7.blocks, stripped.bundle.blocks);
    }

    // With the key to the encrypted BIBs, C goes with the BIB it alone
    // empties, and its BIB's BCB and its own; A stays as received, since
    // removing it would shrink the encrypted BIB over the payload, which
    // only that BIB's security source may encrypt again.
    #[cfg(feature = "rfc9173")]
    #[tokio::test]
    async fn a_keyed_strip_keeps_a_block_whose_removal_shrinks_an_encrypted_bib() {
        let enc_key = enc_key();
        let (data, [a, b, c], bib_c) = encrypted_bibs_bundle(&enc_key);
        let received = parse(data.clone()).unwrap();
        let gone = [
            b,
            c,
            bib_c,
            received.bundle.blocks[&c].bcb.expect("C is encrypted"),
            received.bundle.blocks[&bib_c]
                .bcb
                .expect("C's BIB is encrypted"),
        ];

        let (bundle, stripped) = strip(Arc::new(FixedKeys(vec![enc_key])), &data, &[a, b, c]).await;

        let mut expected = block_numbers(&received.bundle);
        expected.retain(|n| !gone.contains(n));
        assert_eq!(block_numbers(&stripped.bundle), expected);
        assert_eq!(
            stripped.bundle.blocks[&a].payload(&stripped.data),
            received.bundle.blocks[&a].payload(&received.data),
            "A stays as received"
        );
        assert_eq!(bundle.bpv7.blocks, stripped.bundle.blocks);
    }
}
