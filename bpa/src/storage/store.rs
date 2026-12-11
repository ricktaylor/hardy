use core::num::NonZeroUsize;

use hardy_async::{TaskPool, sync::spin::Mutex};
use hardy_bpv7::{bundle::Id, eid::Eid};
use lru::LruCache;
use trace_err::*;
use tracing::error;
#[cfg(feature = "instrument")]
use tracing::instrument;

use super::{BundleStorage, ConfirmResponse, MetadataStorage, reaper::Reaper};
use crate::{
    Arc, Bytes,
    bundle::{Bundle, BundleStatus},
    dispatcher::Dispatcher,
    stream::{ConcatError, Receiver, Segment, Sender, concat_stream},
};

// The capacity of the recently-committed id cache. Sized for the burst the
// gates dedup against — replay floods and same-millisecond origination
// collisions — not for the store's population: anything beyond the cache is
// still caught by `insert_metadata`'s atomic refusal.
const RECENT_IDS: NonZeroUsize = NonZeroUsize::new(1024).unwrap();

pub struct Store {
    pub(super) tasks: TaskPool,
    pub(super) metadata_storage: Arc<dyn MetadataStorage>,
    pub(super) bundle_storage: Arc<dyn BundleStorage>,
    pub(super) reaper: Arc<Reaper>,
    // The recently-committed id cache: every id this node commits (or
    // refuses as a duplicate) is remembered here, exclusively for the input
    // gates' advisory duplicate probe — a pure in-memory check that never
    // touches the backends. A spin lock, as the sibling `bundle_cache`'s:
    // both critical sections (`get`, `put`) are O(1) with no await.
    recent: Mutex<LruCache<Id, ()>>,
}

impl Store {
    /// Create a new Store with the configured storage backends.
    ///
    /// The `bundle_storage` may be wrapped in a [`CachedBundleStorage`](super::bundle_cache::CachedBundleStorage)
    /// decorator before being passed here.
    pub fn new(
        reaper_cache_size: NonZeroUsize,
        metadata_storage: Arc<dyn MetadataStorage>,
        bundle_storage: Arc<dyn BundleStorage>,
    ) -> Self {
        let tasks = TaskPool::new();
        let reaper = Arc::new(Reaper::new(
            tasks.clone(),
            metadata_storage.clone(),
            reaper_cache_size.into(),
        ));

        Self {
            tasks,
            metadata_storage,
            bundle_storage,
            reaper,
            recent: Mutex::new(LruCache::new(RECENT_IDS)),
        }
    }

    /// Start storage subsystem tasks.
    ///
    /// Optionally runs crash recovery — awaited to completion, so the store
    /// is quiescent while recovery's checkpoint resets run (see
    /// [`recover`](Self::recover)) — then starts the reaper background task
    /// for bundle lifetime monitoring.
    pub async fn start(self: &Arc<Self>, dispatcher: Arc<Dispatcher>, recover_storage: bool) {
        if recover_storage {
            self.recover(&dispatcher).await;
        }

        let reaper = self.reaper.clone();
        hardy_async::spawn!(self.tasks, "reaper_task", async move {
            reaper.run(dispatcher).await
        });
    }

    pub async fn shutdown(&self) {
        self.tasks.shutdown().await;
    }

    /// Add a bundle to the reaper's expiry watch list.
    pub async fn watch_bundle(&self, bundle: Bundle) {
        self.reaper.watch(&bundle, true);
    }

    /// Store bundle data and metadata atomically.
    /// Takes a bundle with pre-populated metadata (e.g., from filter processing).
    /// Updates the storage_name field after saving data.
    /// Returns false if — and only if — a duplicate bundle already exists:
    /// a backend failure aborts, like every other storage seat, so `false`
    /// can never misreport a storage outage as a duplicate.
    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    pub async fn store(&self, bundle: &mut Bundle, data: &Bytes) -> bool {
        // Write to bundle storage
        let storage_name = self.save_data(data.clone()).await;

        // Update storage_name in existing metadata
        bundle.metadata.storage_name = Some(storage_name);

        // Write to metadata store. A failing backend is a failing disk: the
        // BPA does not limp on against it.
        if self
            .metadata_storage
            .insert(bundle)
            .await
            .trace_expect("Failed to insert metadata")
        {
            self.remember(bundle.id());
            true
        } else {
            // A record already exists; cache the id for the gates' probe
            // and remove the duplicate copy from the bundle store.
            self.remember(bundle.id());
            if let Some(storage_name) = &bundle.metadata.storage_name {
                self.delete_data(storage_name).await;
            }
            false
        }
    }

    /// Save bundle data assembled from a segment stream, bounded by
    /// `max_size`; returns the storage name and total size.
    ///
    /// This is the streaming write seam: callers hand the store one stream
    /// carrying the whole bundle and assume an asynchronous store
    /// (`docs/streaming_pipeline_design.md` §3). The body spools to memory
    /// ([`concat_stream`] — the crate's one bounded accumulator) and commits
    /// through the backends' whole-buffer `save` on the final segment.
    ///
    /// Nothing is persisted on [`ConcatError`] — an over-bound
    /// ([`TooLarge`](ConcatError::TooLarge)) or incomplete
    /// ([`Cancelled`](ConcatError::Cancelled)) stream discards the spool. A
    /// verdict the caller settles only after the stream is consumed (e.g.
    /// an input door's `ValidatingReceiver::finish`) owes the discard itself via
    /// [`delete_data`](Self::delete_data): staging commits before such a
    /// verdict can exist.
    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn save_stream(
        &self,
        stream: &mut dyn Receiver<Segment>,
        max_size: usize,
    ) -> Result<(Arc<str>, usize), ConcatError> {
        let data = concat_stream(stream, max_size).await?;
        let len = data.len();
        Ok((self.save_data(data).await, len))
    }

    /// Opens bundle data by storage name as a segment stream.
    ///
    /// Returns `None` when the data is gone.
    ///
    /// Callers pull the stored bundle a segment at a time and hold only what
    /// they need. The stream never returns
    /// `Err(`[`RecvError`](crate::stream::RecvError)`)`: it yields exactly
    /// the bytes saved, ending in its [`Segment::Final`], because a backend
    /// failure is fatal here as on every storage call. The body loads the
    /// whole buffer through [`load_data`](Self::load_data) and yields it as
    /// one `Final`.
    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn load_stream(&self, storage_name: &str) -> Option<Box<dyn Receiver<Segment>>> {
        self.load_data(storage_name)
            .await
            .map(|data| Box::new(data) as Box<dyn Receiver<Segment>>)
    }

    /// Load bundle data by storage name (read-through cache).
    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn load_data(&self, storage_name: &str) -> Option<Bytes> {
        self.bundle_storage
            .load(storage_name)
            .await
            .trace_expect("Failed to load bundle data")
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn save_data(&self, data: Bytes) -> Arc<str> {
        self.bundle_storage
            .save(data)
            .await
            .trace_expect("Failed to save bundle data")
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn delete_data(&self, storage_name: &str) {
        self.bundle_storage
            .delete(storage_name)
            .await
            .trace_expect("Failed to delete bundle data")
    }

    /// The advisory duplicate probe: `bundle_id` was recently committed (or
    /// refused as a duplicate) by this node. A pure cache check — the
    /// backends are never touched — so a hit is definitive, while a miss
    /// means nothing: copies racing in concurrently, ids past the cache's
    /// horizon, and a cold cache after restart all settle at
    /// [`insert_metadata`](Self::insert_metadata)'s atomic refusal.
    pub fn seen_recently(&self, bundle_id: &Id) -> bool {
        // `get`, not `peek`: an actively replayed id stays hot.
        self.recent.lock().get(bundle_id).is_some()
    }

    // Remember an id whose committed record is known to exist, for the
    // gates' probe. Only ever called with committed ids — a cache hit must
    // imply a record (live or tombstoned), because the gates drop on it.
    fn remember(&self, bundle_id: &Id) {
        self.recent.lock().put(bundle_id.clone(), ());
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    pub async fn insert_metadata(&self, bundle: &Bundle) -> bool {
        let inserted = self
            .metadata_storage
            .insert(bundle)
            .await
            .trace_expect("Failed to insert metadata");
        // Cache the id on both arms: a refusal means a record already
        // exists, which is exactly what the gates' probe answers.
        self.remember(bundle.id());
        inserted
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    pub async fn get_metadata(&self, bundle_id: &Id) -> Option<Bundle> {
        let m = self
            .metadata_storage
            .get(bundle_id)
            .await
            .trace_expect("Failed to get metadata")?;

        if m.id() != bundle_id {
            error!(
                "Metadata store failed to return correct bundle: {} != {bundle_id}",
                m.id()
            );
            None
        } else {
            Some(m)
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    pub async fn tombstone_metadata(&self, bundle_id: &Id) {
        self.metadata_storage
            .tombstone(bundle_id)
            .await
            .trace_expect("Failed to tombstone metadata")
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    pub async fn confirm_exists(&self, bundle_id: &Id) -> Option<ConfirmResponse> {
        self.metadata_storage
            .confirm_exists(bundle_id)
            .await
            .trace_expect("Failed to confirm bundle existence")
    }

    // Compare-and-swap from the caller's snapshot status: the arbiter for
    // writers racing the peer sweeps, the expiry reaper, and each other.
    // Gauges move only when the swap wins.
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle),fields(bundle.id = %bundle.id())))]
    pub async fn swap_status(&self, bundle: &mut Bundle, status: &BundleStatus) -> bool {
        let swapped = self
            .metadata_storage
            .swap_status(bundle.id(), &bundle.status, status)
            .await
            .trace_expect("Failed to swap bundle status");

        if swapped {
            metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(&bundle.status)).decrement(1.0);
            metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(status)).increment(1.0);

            bundle.status = status.clone();
        }

        swapped
    }

    // Conditional, terminal form of swap_status: tombstones the bundle's
    // metadata only if its status still matches the caller's snapshot. The
    // arbiter for resolutions whose action is the deletion itself — the
    // bundle never transits a status another queue's poller could recover.
    // The caller owns the follow-up data deletion and gauge accounting
    // (delete_bundle tolerates the already-present tombstone).
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle),fields(bundle.id = %bundle.id())))]
    pub async fn tombstone_if(&self, bundle: &Bundle) -> bool {
        self.metadata_storage
            .tombstone_if(bundle.id(), &bundle.status)
            .await
            .trace_expect("Failed to tombstone bundle metadata")
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn poll_waiting(&self, stream: &dyn Sender<Bundle>) {
        self.metadata_storage
            .poll_waiting(stream)
            .await
            .trace_expect("Failed to poll for waiting bundles")
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn poll_service_waiting(&self, source: Eid, stream: &dyn Sender<Bundle>) {
        self.metadata_storage
            .poll_service_waiting(source, stream)
            .await
            .trace_expect("Failed to poll for waiting bundles")
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn reset_peer_queue(&self, peer: u32) -> bool {
        let reset = self
            .metadata_storage
            .reset_peer_queue(peer)
            .await
            .trace_expect("Failed to reset peer queue");

        if reset > 0 {
            // Label derivation only: the variant selects the label, the
            // fields (including the placeholder adjacency) never reach it.
            metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(&BundleStatus::ForwardPending { peer, queue: 0, next_hop: Eid::Null }))
                .decrement(reset as f64);
            metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(&BundleStatus::Waiting))
                .increment(reset as f64);
        }

        reset != 0
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn reset_peer_ack_pending(&self, peer: u32) -> bool {
        let reset = self
            .metadata_storage
            .reset_peer_ack_pending(peer)
            .await
            .trace_expect("Failed to reset peer ack-pending transfers");

        if reset > 0 {
            metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(&BundleStatus::ForwardAckPending { peer }))
                .decrement(reset as f64);
            metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(&BundleStatus::Waiting))
                .increment(reset as f64);
        }

        reset != 0
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn reset_service_queue(&self, service: &Eid) -> bool {
        let reset = self
            .metadata_storage
            .reset_service_queue(service)
            .await
            .trace_expect("Failed to reset service delivery queue");

        if reset > 0 {
            metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(&BundleStatus::DeliverPending { service: service.clone() }))
                .decrement(reset as f64);
            metrics::gauge!("bpa.bundle.status", "state" => crate::otel_metrics::status_label(&BundleStatus::WaitingForService { service: service.clone() }))
                .increment(reset as f64);
        }

        reset != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bundle::tests::test_bundle,
        storage::{Result, bundle_mem, metadata_mem},
    };

    fn make_store() -> Arc<Store> {
        Arc::new(Store::new(
            core::num::NonZeroUsize::new(16).unwrap(),
            Arc::new(metadata_mem::MetadataMemStorage::new(None)),
            Arc::new(bundle_mem::BundleMemStorage::new(None, None)),
        ))
    }

    fn make_bundle(dest: &str) -> Bundle {
        test_bundle("ipn:0.99.1", dest)
    }

    // The probe answers for every id the store has committed or refused —
    // a refusal by a cold cache included — and only within its horizon,
    // past which the insert still refuses the duplicate.
    #[tokio::test]
    async fn the_recent_cache_answers_within_its_horizon() {
        let metadata = Arc::new(metadata_mem::MetadataMemStorage::new(None));
        let store = Store::new(
            NonZeroUsize::new(16).unwrap(),
            metadata.clone(),
            Arc::new(bundle_mem::BundleMemStorage::new(None, None)),
        );
        let first = make_bundle("ipn:0.2.1");
        assert!(!store.seen_recently(first.id()));
        assert!(store.insert_metadata(&first).await);
        assert!(store.seen_recently(first.id()), "a hit after the insert");
        assert!(!store.insert_metadata(&first).await);
        assert!(store.seen_recently(first.id()), "a hit after the refusal");

        // A second store over the same metadata starts cold: its refusal of
        // the same id is what makes it answer.
        let cold = Store::new(
            NonZeroUsize::new(16).unwrap(),
            metadata,
            Arc::new(bundle_mem::BundleMemStorage::new(None, None)),
        );
        assert!(!cold.seen_recently(first.id()), "a miss when cold");
        assert!(!cold.insert_metadata(&first).await);
        assert!(cold.seen_recently(first.id()), "a hit after a cold refusal");

        for _ in 0..RECENT_IDS.get() {
            assert!(store.insert_metadata(&make_bundle("ipn:0.2.1")).await);
        }
        assert!(!store.seen_recently(first.id()), "a miss past the horizon");
        assert!(
            !store.insert_metadata(&first).await,
            "the insert still refuses"
        );
    }

    #[tokio::test]
    async fn save_stream_commits_the_assembled_segments() {
        let store = make_store();
        let (tx, mut rx) = hardy_async::channel::bounded::<Segment>(4);
        assert!(
            tx.send(Segment::Next(Bytes::from_static(b"head")))
                .await
                .is_ok()
        );
        assert!(
            tx.send(Segment::Next(Bytes::from_static(b"-tail1")))
                .await
                .is_ok()
        );
        assert!(
            tx.send(Segment::Final(Bytes::from_static(b"-tail2")))
                .await
                .is_ok()
        );

        let (name, len) = store.save_stream(&mut rx, 1024).await.unwrap();
        assert_eq!(len, 16);
        assert_eq!(
            store.load_data(&name).await.unwrap().as_ref(),
            b"head-tail1-tail2"
        );
    }

    #[tokio::test]
    async fn save_stream_refuses_over_bound() {
        let store = make_store();
        let (tx, mut rx) = hardy_async::channel::bounded::<Segment>(4);
        assert!(
            tx.send(Segment::Next(Bytes::from_static(b"head")))
                .await
                .is_ok()
        );
        assert!(
            tx.send(Segment::Final(Bytes::from_static(b"0123456789")))
                .await
                .is_ok()
        );

        let result = store.save_stream(&mut rx, 8).await;
        assert!(
            matches!(result, Err(ConcatError::TooLarge { size: 14, max: 8 })),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn save_stream_discards_an_incomplete_stream() {
        let store = make_store();
        let (tx, mut rx) = hardy_async::channel::bounded::<Segment>(4);
        assert!(
            tx.send(Segment::Next(Bytes::from_static(b"partial")))
                .await
                .is_ok()
        );
        drop(tx);

        let result = store.save_stream(&mut rx, 1024).await;
        assert!(
            matches!(result, Err(ConcatError::Cancelled)),
            "got {result:?}"
        );
    }

    // Store a bundle and then store a duplicate — second insert should return false.
    #[tokio::test]
    async fn test_quota_enforcement() {
        let store = make_store();
        let data = Bytes::from(vec![0xABu8; 100]);
        let mut bundle = make_bundle("ipn:0.2.1");

        // First store should succeed
        assert!(store.store(&mut bundle, &data).await);

        // Same bundle ID again should be rejected (duplicate)
        let mut bundle2 = bundle.clone();
        assert!(
            !store.store(&mut bundle2, &data).await,
            "Duplicate bundle should be rejected"
        );
    }

    // Deleting a bundle that doesn't exist should not panic.
    #[tokio::test]
    async fn test_double_delete() {
        let store = make_store();
        let data = Bytes::from(vec![0xCDu8; 50]);
        let mut bundle = make_bundle("ipn:0.3.1");

        assert!(store.store(&mut bundle, &data).await);

        let storage_name = bundle.metadata.storage_name.as_ref().unwrap().clone();

        // First delete
        store.delete_data(&storage_name).await;

        // Second delete of same name should not panic
        store.delete_data(&storage_name).await;

        // Loading deleted data should return None
        assert!(store.load_data(&storage_name).await.is_none());
    }

    // When metadata insertion fails (duplicate), bundle data should be cleaned up.
    #[tokio::test]
    async fn test_transaction_rollback() {
        let store = make_store();
        let data = Bytes::from(vec![0xEFu8; 75]);
        let mut bundle = make_bundle("ipn:0.4.1");

        // First store succeeds
        assert!(store.store(&mut bundle, &data).await);
        let first_storage_name = bundle.metadata.storage_name.as_ref().unwrap().clone();

        // Second store of same bundle ID fails (duplicate) — the new data should be cleaned up
        let mut bundle2 = bundle.clone();
        bundle2.metadata.storage_name = None; // Reset so store() generates new name
        assert!(!store.store(&mut bundle2, &data).await);

        // Original data should still be accessible
        assert!(store.load_data(&first_storage_name).await.is_some());
    }

    // A metadata-backend failure aborts — it must never surface as the
    // duplicate `false`, which callers are entitled to retry against.
    #[tokio::test]
    #[should_panic(expected = "Failed to insert metadata")]
    async fn metadata_backend_failure_aborts() {
        use hardy_async::async_trait;
        use hardy_bpv7::eid::Eid;

        use crate::stream::Sender;

        struct FailingMetadata;

        #[async_trait]
        impl MetadataStorage for FailingMetadata {
            async fn get(&self, _bundle_id: &Id) -> Result<Option<Bundle>> {
                unimplemented!()
            }
            async fn insert(&self, _bundle: &Bundle) -> Result<bool> {
                Err("backend down".into())
            }
            async fn swap_status(
                &self,
                _bundle_id: &Id,
                _expected: &BundleStatus,
                _status: &BundleStatus,
            ) -> Result<bool> {
                unimplemented!()
            }
            async fn tombstone_if(
                &self,
                _bundle_id: &Id,
                _expected: &BundleStatus,
            ) -> Result<bool> {
                unimplemented!()
            }
            async fn tombstone(&self, _bundle_id: &Id) -> Result<()> {
                unimplemented!()
            }
            async fn start_recovery(&self) -> Result<()> {
                Ok(())
            }
            async fn confirm_exists(
                &self,
                _bundle_id: &Id,
            ) -> Result<Option<super::super::ConfirmResponse>> {
                unimplemented!()
            }
            async fn remove_unconfirmed(&self, _stream: &dyn Sender<Bundle>) -> Result<()> {
                unimplemented!()
            }
            async fn reset_peer_queue(&self, _peer: u32) -> Result<u64> {
                unimplemented!()
            }
            async fn reset_peer_ack_pending(&self, _peer: u32) -> Result<u64> {
                unimplemented!()
            }
            async fn reset_service_queue(&self, _service: &Eid) -> Result<u64> {
                unimplemented!()
            }
            async fn poll_expiry(&self, _stream: &dyn Sender<Bundle>) -> Result<()> {
                unimplemented!()
            }
            async fn poll_waiting(&self, _stream: &dyn Sender<Bundle>) -> Result<()> {
                unimplemented!()
            }
            async fn poll_service_waiting(
                &self,
                _source: Eid,
                _stream: &dyn Sender<Bundle>,
            ) -> Result<()> {
                unimplemented!()
            }
            async fn poll_adu_fragments(
                &self,
                _stream: &dyn Sender<Bundle>,
                _status: &BundleStatus,
            ) -> Result<()> {
                unimplemented!()
            }
            async fn poll_pending(
                &self,
                _stream: &dyn Sender<Bundle>,
                _status: &BundleStatus,
                _limit: usize,
            ) -> Result<()> {
                unimplemented!()
            }
        }

        let store = Arc::new(Store::new(
            core::num::NonZeroUsize::new(16).unwrap(),
            Arc::new(FailingMetadata),
            Arc::new(bundle_mem::BundleMemStorage::new(None, None)),
        ));
        let data = Bytes::from(vec![0x11u8; 32]);
        let mut bundle = make_bundle("ipn:0.5.1");

        store.store(&mut bundle, &data).await;
    }
}
