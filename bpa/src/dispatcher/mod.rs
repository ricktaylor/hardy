use core::num::{NonZeroU64, NonZeroUsize};

use futures::join;
use hardy_async::{
    BoundedTaskPool, TaskPool, channel::bounded, closeable::Receiver, sync::spin::Once,
};
// `Bpv7Bundle` is the wire-format bundle, and `Bpv7Error` its error;
// `Bundle` and `Error` are this crate's.
use hardy_bpv7::{
    Bundle as Bpv7Bundle, Error as Bpv7Error,
    block::Payload,
    bpsec::{DecryptingReader, edit::BPSecEditor as _, key::KeySource},
    editor::{Chunk, Editor},
    eid::Eid,
    parse::{Parsed, parse},
    status_report::ReasonCode,
};
use hardy_eid_patterns::EidPattern;

use super::*;
use crate::{
    bundle::{Bundle, BundleMetadata, BundleStatus},
    cla::registry::ClaRegistry,
    filter::pack::chains::FilterChains,
    keys::KeyProvider,
    node_ids::NodeIds,
    otel_metrics::{reason_label, status_label},
    routing::{Rib, RibSnapshot},
    services::registry::Service,
    storage::{channel::Sender, store::Store},
};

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

// Admission policy while ingress accumulates whole bundles in memory; the
// end state is no policy (`None`).
const DEFAULT_MAX_BUNDLE_SIZE: NonZeroU64 = NonZeroU64::new(64 * 1024 * 1024).unwrap();

// A configured cap is clamped to the allocator's per-allocation limit at
// construction, so the advertised and enforced values are one number and
// the cap always fits a `usize`.
const ADDRESSABLE_CAP: NonZeroU64 = NonZeroU64::new(isize::MAX as u64).unwrap();

/// The dispatcher's plain configuration values, gathered by the builder.
#[derive(Debug)]
pub struct Config {
    /// Whether status reports are generated at all.
    pub status_reports: bool,
    /// The depth of each storage-backed queue's channel.
    pub poll_channel_depth: NonZeroUsize,
    /// The number of bundles processed concurrently.
    pub processing_pool_size: NonZeroUsize,
    /// The largest bundle admitted; `None` takes the private default.
    pub max_bundle_size: Option<NonZeroU64>,
    /// Whether a primary block must carry integrity protection
    /// ([RFC 9171 Section 4.3.1]).
    ///
    /// [RFC 9171 Section 4.3.1]: https://datatracker.ietf.org/doc/html/rfc9171#section-4.3.1
    pub primary_block_integrity: bool,
    /// Whether a clockless bundle must carry a Bundle Age block
    /// ([RFC 9171 Section 4.4.2]).
    ///
    /// [RFC 9171 Section 4.4.2]: https://datatracker.ietf.org/doc/html/rfc9171#section-4.4.2
    pub bundle_age_required: bool,
    /// Peers whose next hop requires the legacy 2-element IPN EID encoding.
    pub ipn_legacy_peers: Vec<EidPattern>,
}

/// The resolution of a hand-off offer, consumed exactly once by
/// `Dispatcher::resolve_offer`. `ForwardAckPending` and `DeliveryAckPending`
/// have no storage poller and the reaper defers their expiry, so a claim
/// left unresolved would be a bundle invisible until restart.
#[must_use = "a hand-off claim must be resolved"]
enum OfferOutcome {
    Completed(Bundle),
    /// Dropped with the reason (reported), or deleted silently when the
    /// filter gave none.
    Dropped(Bundle, Option<ReasonCode>),
    /// Parked under the routing snapshot captured when the flight began.
    Parked(Bundle, BundleStatus, RibSnapshot),
    /// The CLA owns the transfer (`Accepted`) and resolves the claim later
    /// through `transfer_outcome`.
    Detached(Bundle),
    Redispatch(Bundle),
}

enum OfferKind {
    Forward,
    Delivery,
}

pub(crate) struct Dispatcher {
    tasks: TaskPool,
    processing_pool: BoundedTaskPool,
    store: Arc<Store>,
    rib: Arc<Rib>,
    key_provider: Arc<dyn KeyProvider>,
    filters: FilterChains,
    cla_registry: Once<Arc<ClaRegistry>>,
    dispatch_tx: Sender,
    status_reports: bool,
    node_ids: Arc<NodeIds>,
    poll_channel_depth: usize,
    max_bundle_size: Option<NonZeroU64>,
    primary_block_integrity: bool,
    bundle_age_required: bool,
    ipn_legacy_peers: Vec<EidPattern>,
}

impl Dispatcher {
    /// The returned closure wires the CLA registry before it spawns the
    /// dispatch-queue consumer: the channel's storage poller recovers
    /// persisted `DispatchPending` bundles as soon as the consumer drains
    /// them, and processing one dereferences the registry.
    pub fn new(
        config: Config,
        node_ids: Arc<NodeIds>,
        store: Arc<Store>,
        rib: Arc<Rib>,
        key_provider: Arc<dyn KeyProvider>,
        filters: FilterChains,
    ) -> (Arc<Self>, impl FnOnce(Arc<ClaRegistry>)) {
        if config.status_reports {
            warn!("Bundle status reports are enabled");
        }

        let poll_channel_depth: usize = config.poll_channel_depth.into();

        // The consumer claims each bundle to Dispatching on dequeue, so the
        // storage poller, which recovers DispatchPending, never re-queues a
        // bundle already being processed.
        let (dispatch_tx, dispatch_rx) =
            store.channel(BundleStatus::DispatchPending, poll_channel_depth);

        let dispatcher = Arc::new(Self {
            tasks: TaskPool::new(),
            processing_pool: BoundedTaskPool::new(config.processing_pool_size),
            store,
            rib,
            key_provider,
            filters,
            cla_registry: Once::new(),
            dispatch_tx,
            status_reports: config.status_reports,
            node_ids,
            poll_channel_depth,
            max_bundle_size: Some(
                config
                    .max_bundle_size
                    .unwrap_or(DEFAULT_MAX_BUNDLE_SIZE)
                    .min(ADDRESSABLE_CAP),
            ),
            primary_block_integrity: config.primary_block_integrity,
            bundle_age_required: config.bundle_age_required,
            ipn_legacy_peers: config.ipn_legacy_peers,
        });

        let start = {
            let dispatcher = dispatcher.clone();
            move |cla_registry| {
                dispatcher.cla_registry.call_once(|| cla_registry);
                let consumer = dispatcher.clone();
                hardy_async::spawn!(dispatcher.tasks, "dispatch_queue_consumer", async move {
                    consumer.run_dispatch_queue(dispatch_rx).await
                });
            }
        };
        (dispatcher, start)
    }

    /// `None` is no policy.
    pub(crate) fn max_bundle_size(&self) -> Option<NonZeroU64> {
        self.max_bundle_size
    }

    fn max_bundle_size_wire(&self) -> u64 {
        self.max_bundle_size.unwrap_or(ADDRESSABLE_CAP).get()
    }

    // TODO: interim seam; the streaming pipeline derives the whole-bundle
    // length in the u64 domain and spools payloads to storage, removing this
    // usize-domain bound entirely (see docs/streaming_pipeline_design.md).
    fn max_bundle_size_mem(&self) -> usize {
        usize::try_from(self.max_bundle_size_wire())
            .trace_expect("cap clamped to the addressable bound at construction")
    }

    fn cla_registry(&self) -> &Arc<ClaRegistry> {
        self.cla_registry
            .get()
            .trace_expect("CLA registry not initialized")
    }

    pub async fn shutdown(&self) {
        self.dispatch_tx.close();
        self.processing_pool.shutdown().await;
        self.tasks.shutdown().await;
    }

    /// An expired bundle whose data is missing is left to the reaper.
    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn load_data_or_drop(&self, bundle: Bundle) -> Option<(Bundle, Bytes)> {
        let storage_name = bundle
            .metadata
            .storage_name
            .as_ref()
            .trace_expect("Bundle without storage_name reached load_data_or_drop");

        match self.store.load_data(storage_name).await {
            Some(data) => Some((bundle, data)),
            None => {
                if !bundle.has_expired() {
                    self.drop_bundle(bundle, ReasonCode::DepletedStorage).await;
                }
                None
            }
        }
    }

    /// The reaper expires bundles regardless of owner, so any drop can race
    /// it; the loser stays silent rather than contradict the winner's
    /// deletion report. Callers pass a bundle whose metadata is stored, with
    /// a current status snapshot.
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle)))]
    pub async fn drop_bundle(&self, bundle: Bundle, reason: ReasonCode) {
        if !self.store.tombstone_if(&bundle).await {
            debug!(bundle_id = %bundle.id(), "Drop lost the resolution race, ignored");
            return;
        }
        metrics::counter!("bpa.bundle.dropped", "reason" => reason_label(&reason)).increment(1);
        self.report_bundle_deletion(&bundle, reason).await;
        self.delete_bundle(bundle).await
    }

    /// A park must never resurrect a tombstone. If the table changed while
    /// the bundle was in flight, the change's poll cannot have seen this
    /// park, so dispatch re-enters once; a racing poll that did see it
    /// arbitrates through the claim-back swap. The re-dispatch reloads the
    /// persisted record: parks persist status only, and the in-hand copy may
    /// carry in-memory rewrites whose extents no longer index the stored
    /// bytes.
    pub async fn park_bundle(&self, mut bundle: Bundle, parked: BundleStatus, seen: &RibSnapshot) {
        if !self.store.swap_status(&mut bundle, &parked).await {
            debug!("Bundle already resolved, dropping duplicate copy");
            return;
        }

        if self.rib.table_changed_since(seen)
            && self
                .store
                .swap_status(&mut bundle, &BundleStatus::Dispatching)
                .await
        {
            let Some(bundle) = self.store.get_metadata(bundle.id()).await else {
                debug!("Re-dispatch lost the bundle to a concurrent resolution");
                return;
            };
            debug!("Routing changed mid-flight, re-dispatching parked bundle");
            return self.dispatch_bundle(bundle).await;
        }

        self.store.watch_bundle(bundle).await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle)))]
    async fn delete_bundle(&self, bundle: Bundle) {
        if let Some(storage_name) = &bundle.metadata.storage_name {
            self.store.delete_data(storage_name).await;
        }
        self.store.tombstone_metadata(bundle.id()).await;

        metrics::gauge!("bpa.bundle.status", "state" => status_label(&bundle.status))
            .decrement(1.0);
    }

    async fn resolve_offer(&self, kind: OfferKind, outcome: OfferOutcome) {
        match outcome {
            OfferOutcome::Completed(bundle) => {
                // A concurrent resolver may have got there first; the loser
                // stays silent rather than contradict its report.
                if !self.store.tombstone_if(&bundle).await {
                    debug!(
                        bundle_id = %bundle.id(),
                        "Hand-off completion lost the resolution race, ignored"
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
                // Not `drop_bundle`: a completed hand-off is not a dropped
                // bundle.
                self.report_bundle_deletion(&bundle, ReasonCode::NoAdditionalInformation)
                    .await;
                self.delete_bundle(bundle).await
            }
            OfferOutcome::Dropped(bundle, Some(reason)) => self.drop_bundle(bundle, reason).await,
            OfferOutcome::Dropped(bundle, None) => self.delete_bundle(bundle).await,
            OfferOutcome::Parked(bundle, parked, seen) => {
                self.park_bundle(bundle, parked, &seen).await
            }
            OfferOutcome::Detached(bundle) => {
                // The watch stays armed though expiry defers this status: a
                // peer sweep parking the bundle before its expiry still reaps
                // it promptly.
                self.store.watch_bundle(bundle).await
            }
            OfferOutcome::Redispatch(bundle) => self.dispatch_bundle(bundle).await,
        }
    }

    pub fn new_delivery_channel(&self, service_eid: &Eid) -> (Sender, Receiver<Bundle>) {
        self.store.channel(
            BundleStatus::DeliverPending {
                service: service_eid.clone(),
            },
            self.poll_channel_depth,
        )
    }

    pub fn start_delivery_queue(self: &Arc<Self>, service: Arc<Service>, rx: Receiver<Bundle>) {
        let dispatcher = self.clone();
        hardy_async::spawn!(self.tasks, "delivery_queue_poller", async move {
            while let Ok(bundle) = rx.recv().await {
                dispatcher.deliver_bundle(service.clone(), bundle).await;
            }
        });
    }

    pub async fn poll_service_waiting(self: &Arc<Self>, source: &Eid) {
        let (stream, rx) = bounded::<Bundle>(self.poll_channel_depth);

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
                    // Overlapping polls (a re-registering service) must not
                    // deliver the same bundle twice.
                    if !dispatcher
                        .store
                        .swap_status(&mut bundle, &BundleStatus::Dispatching)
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

    fn key_provider(&self) -> impl Fn(&Bpv7Bundle, &[u8]) -> Box<dyn KeySource> + Clone + '_ {
        |bundle, data| self.key_provider.key_source(bundle, data)
    }

    fn key_source(&self, bundle: &Bpv7Bundle, data: &[u8]) -> Box<dyn KeySource> {
        self.key_provider.key_source(bundle, data)
    }

    /// The parse's operation sets hold `Rc` and are `!Send`; they are
    /// dropped here, before any caller's await.
    fn decrypt_payload(&self, data: Bytes) -> Result<Bytes, Bpv7Error> {
        let Parsed {
            data,
            bundle: raw,
            bcbs,
            ..
        } = parse(data)?;
        let key_source = self.key_source(&raw, &data);
        match DecryptingReader::new(&raw.blocks, &data, &bcbs, &*key_source)
            .into_block_data(1)
            .and_then(|payload| payload.ok_or(Bpv7Error::Altered))?
        {
            Payload::Borrowed(payload) => Ok(data.slice_ref(payload)),
            Payload::Decrypted(payload) => Ok(Bytes::from_owner(payload)),
        }
    }

    /// Applies the block removals the ingress gate deferred to one output
    /// attempt's wire form; the stored bundle keeps the blocks. The bytes
    /// were validated at ingress, so a failure here is a BPA bug or storage
    /// corruption, and fatal.
    fn strip_removed_blocks(&self, bundle: &mut Bundle, data: Bytes) -> Bytes {
        if bundle.metadata.to_remove.is_empty() {
            return data;
        }
        let Parsed {
            data, bundle: raw, ..
        } = parse(data).trace_expect("The stored bundle's bytes do not decode");
        let key_source = self.key_source(&raw, &data);
        let to_remove = bundle.metadata.to_remove.iter().copied().collect();
        let (editor, _) = Editor::new(&raw, &data)
            .remove_blocks(to_remove, key_source.as_ref())
            .map_err(|(_, e)| e)
            .trace_expect("The scheduled block removals failed");
        let (stripped, chunks) = editor
            .rebuild_bundle()
            .trace_expect("The scheduled block removals failed to rebuild the bundle");
        bundle.bpv7.blocks = stripped.blocks;
        Chunk::flatten_bytes(chunks, data)
    }
}

#[cfg(test)]
pub mod tests {
    use core::num::NonZeroU64;

    use hardy_bpv7::{
        bpsec::no_keys,
        bundle::Id,
        eid::{IpnNodeId, NodeId},
    };

    use super::*;
    use crate::{
        bundle::parse::parse_validate_with_provider,
        cla::{Cla, ClaAddress, ForwardBundleResult, Segment, Sink},
        keys::NullKeyProvider,
        routing::RibBuilder,
        storage::{BundleMemStorage, BundleStorage, MetadataMemStorage, MetadataStorage},
        stream,
    };

    // A CLA that records each offered bundle id and keeps its sink.
    pub struct RecordingCla {
        pub sink: Once<Box<dyn Sink>>,
        pub offers_tx: flume::Sender<Id>,
    }

    impl RecordingCla {
        pub fn new() -> (Arc<Self>, flume::Receiver<Id>) {
            let (offers_tx, offers_rx) = flume::bounded(16);
            (
                Arc::new(Self {
                    sink: Once::new(),
                    offers_tx,
                }),
                offers_rx,
            )
        }
    }

    #[async_trait]
    impl Cla for RecordingCla {
        async fn on_register(
            &self,
            sink: Box<dyn Sink>,
            _node_ids: &[NodeId],
            _max_bundle_size: Option<NonZeroU64>,
        ) {
            self.sink.call_once(|| sink);
        }

        async fn on_unregister(&self) {}

        async fn forward(
            &self,
            _lane: Option<u32>,
            _cla_addr: &ClaAddress,
            bundle_id: &Id,
            _total_len: u64,
            _stream: &mut dyn stream::Receiver<Segment>,
        ) -> cla::Result<ForwardBundleResult> {
            let _ = self.offers_tx.send(bundle_id.clone());
            Ok(ForwardBundleResult::Sent)
        }
    }

    // Stores `data` and inserts its metadata at `status`, as a stop would
    // leave them.
    pub async fn insert_stored(
        metadata_store: &dyn MetadataStorage,
        data_store: &dyn BundleStorage,
        data: Bytes,
        status: BundleStatus,
    ) -> Bundle {
        let storage_name = data_store.save(data.clone()).await.unwrap();
        let mut metadata = BundleMetadata::originated();
        metadata.storage_name = Some(storage_name);
        let bundle = Bundle {
            bpv7: parse_validate_with_provider(data, no_keys).unwrap(),
            metadata,
            status,
        };
        assert!(metadata_store.insert(&bundle).await.unwrap());
        bundle
    }

    pub async fn dispatcher(
        metadata_store: Arc<MetadataMemStorage>,
        data_store: Arc<BundleMemStorage>,
    ) -> Arc<Dispatcher> {
        let store = Arc::new(Store::new(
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
        let rib = RibBuilder::new()
            .build(node_ids.clone(), store.clone())
            .await
            .unwrap();
        let filters = FilterChains::freeze(Vec::new());
        let (dispatcher, _start) = Dispatcher::new(
            Config {
                status_reports: false,
                poll_channel_depth: NonZeroUsize::new(16).unwrap(),
                processing_pool_size: NonZeroUsize::new(4).unwrap(),
                max_bundle_size: None,
                primary_block_integrity: false,
                bundle_age_required: false,
                ipn_legacy_peers: Vec::new(),
            },
            node_ids,
            store,
            rib,
            Arc::new(NullKeyProvider),
            filters,
        );
        dispatcher
    }
}
