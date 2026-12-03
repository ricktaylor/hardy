use core::{fmt, mem::take, num::NonZeroUsize};

use hardy_async::{async_trait, sync::Mutex};
use hardy_bpv7::{bundle::Id, eid::Eid};
use lru::LruCache;
use time::OffsetDateTime;
use tracing::{info, warn};

use super::{ConfirmResponse, MetadataStorage, Result};
use crate::{
    bundle::{Bundle, BundleStatus},
    stream::Sender,
};

const DEFAULT_MAX_BUNDLES: NonZeroUsize = NonZeroUsize::new(1_048_576).unwrap();

// Detected under the lock, logged after it is released.
enum Edge {
    Enter { live: usize },
    Exit { live: usize, evicted_live: u64 },
}

// A tombstone keeps the deleted bundle's expiry so duplicates are refused
// for as long as one could still arrive.
enum Entry {
    Live(Box<Bundle>),
    Tombstone(OffsetDateTime),
}

impl Entry {
    fn live(&self) -> Option<&Bundle> {
        match self {
            Self::Live(bundle) => Some(bundle),
            Self::Tombstone(_) => None,
        }
    }
}

struct Inner {
    entries: LruCache<Id, Entry>,
    live: usize,
    tombstones: usize,
    near_capacity: bool,
    evicted_live: u64,
}

impl Inner {
    // An expired tombstone is demoted to the LRU tail, as a late duplicate
    // of an expired bundle is refused by the ingress expiry check anyway; a
    // fresh one lands at the MRU end to shield a burst of duplicates.
    fn upsert(&mut self, key: Id, value: Entry) {
        // A live entry never replaces a tombstone: an unconditional write
        // racing a deletion would re-install the deleted bundle.
        if matches!(&value, Entry::Live(_))
            && matches!(self.entries.peek(&key), Some(Entry::Tombstone(_)))
        {
            return;
        }

        let demote = match &value {
            Entry::Live(_) => {
                self.live += 1;
                false
            }
            Entry::Tombstone(expiry) => {
                self.tombstones += 1;
                *expiry <= OffsetDateTime::now_utc()
            }
        };

        match self.entries.push(key.clone(), value) {
            Some((k, prev)) if k == key => match prev {
                Entry::Live(_) => self.live -= 1,
                Entry::Tombstone(_) => self.tombstones -= 1,
            },
            Some((_, evicted)) => match evicted {
                // Discarding an expired bundle is housekeeping, not data loss.
                Entry::Live(bundle) if bundle.has_expired() => {
                    self.live -= 1;
                    metrics::counter!("bpa.mem_metadata.evictions", "kind" => "expired")
                        .increment(1);
                }
                Entry::Live(_) => {
                    self.live -= 1;
                    self.evicted_live += 1;
                    metrics::counter!("bpa.mem_metadata.evictions", "kind" => "live").increment(1);
                }
                Entry::Tombstone(_) => {
                    self.tombstones -= 1;
                    metrics::counter!("bpa.mem_metadata.evictions", "kind" => "tombstone")
                        .increment(1);
                }
            },
            None => {}
        }

        if demote {
            self.entries.demote(&key);
        }

        metrics::gauge!("bpa.mem_metadata.entries").set(self.live as f64);
        metrics::gauge!("bpa.mem_metadata.tombstones").set(self.tombstones as f64);
    }

    fn check_watermark(&mut self, high: usize, low: usize) -> Option<Edge> {
        if !self.near_capacity && self.live >= high {
            self.near_capacity = true;
            Some(Edge::Enter { live: self.live })
        } else if self.near_capacity && self.live < low {
            self.near_capacity = false;
            Some(Edge::Exit {
                live: self.live,
                evicted_live: take(&mut self.evicted_live),
            })
        } else {
            None
        }
    }
}

/// An in-memory [`MetadataStorage`] backed by a bounded LRU cache.
///
/// Nothing is persisted. Deletions are remembered as tombstones so
/// duplicates of a deleted bundle are refused for as long as one could
/// still arrive.
pub struct MetadataMemStorage {
    inner: Mutex<Inner>,
    max_bundles: NonZeroUsize,
    high_watermark: usize,
    low_watermark: usize,
}

impl fmt::Debug for MetadataMemStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("MetadataMemStorage")
            .field("max_bundles", &self.max_bundles)
            .field("live", &inner.live)
            .field("tombstones", &inner.tombstones)
            .finish_non_exhaustive()
    }
}

impl MetadataMemStorage {
    /// Creates a store holding at most `max_bundles` entries (live bundles
    /// plus tombstones); `None` applies the store's own default.
    pub fn new(max_bundles: Option<NonZeroUsize>) -> Self {
        let max_bundles = max_bundles.unwrap_or(DEFAULT_MAX_BUNDLES);
        warn!(
            "Using in-memory metadata storage (max {max_bundles} bundles): bundle metadata will NOT survive a restart",
        );

        let max = max_bundles.get();

        Self {
            inner: Mutex::new(Inner {
                entries: LruCache::new(max_bundles),
                live: 0,
                tombstones: 0,
                near_capacity: false,
                evicted_live: 0,
            }),
            max_bundles,
            // 95% and 90%, computed subtractively so the arithmetic cannot
            // overflow usize on 32-bit targets.
            high_watermark: max - max / 20,
            low_watermark: max - max / 10,
        }
    }

    fn log_edge(&self, edge: Option<Edge>) {
        match edge {
            Some(Edge::Enter { live }) => info!(
                "In-memory metadata storage is nearly full: {live} of {} entries are live bundles",
                self.max_bundles
            ),
            Some(Edge::Exit {
                live,
                evicted_live: 0,
            }) => info!(
                "In-memory metadata storage is no longer nearly full: {live} of {} entries are live bundles",
                self.max_bundles
            ),
            Some(Edge::Exit { live, evicted_live }) => info!(
                "In-memory metadata storage is no longer nearly full: {live} of {} entries are live bundles; {evicted_live} live bundles were evicted while nearly full",
                self.max_bundles
            ),
            None => {}
        }
    }

    #[cfg(test)]
    fn near_capacity(&self) -> bool {
        self.inner.lock().near_capacity
    }

    #[cfg(test)]
    fn evicted_live(&self) -> u64 {
        self.inner.lock().evicted_live
    }
}

#[async_trait]
impl MetadataStorage for MetadataMemStorage {
    async fn get(&self, bundle_id: &Id) -> Result<Option<Bundle>> {
        Ok(self
            .inner
            .lock()
            .entries
            .peek(bundle_id)
            .and_then(Entry::live)
            .cloned())
    }

    async fn insert(&self, bundle: &Bundle) -> Result<bool> {
        let key = bundle.id().clone();
        let edge = {
            let mut inner = self.inner.lock();
            // `contains` leaves the LRU order untouched, so a duplicate does
            // not promote a tombstone off the tail.
            if inner.entries.contains(&key) {
                return Ok(false);
            }
            inner.upsert(key, Entry::Live(Box::new(bundle.clone())));
            inner.check_watermark(self.high_watermark, self.low_watermark)
        };
        self.log_edge(edge);
        Ok(true)
    }

    async fn swap_status(
        &self,
        bundle_id: &Id,
        expected: &BundleStatus,
        status: &BundleStatus,
    ) -> Result<bool> {
        let mut inner = self.inner.lock();
        // `peek_mut` leaves the LRU order untouched on a miss.
        let swapped = match inner.entries.peek_mut(bundle_id) {
            Some(Entry::Live(bundle)) if bundle.status == *expected => {
                bundle.status = status.clone();
                true
            }
            _ => false,
        };
        if swapped {
            inner.entries.promote(bundle_id);
        }
        Ok(swapped)
    }

    async fn tombstone_if(&self, bundle_id: &Id, expected: &BundleStatus) -> Result<bool> {
        let edge = {
            let mut inner = self.inner.lock();
            // `peek` leaves the LRU order untouched on a miss.
            let expiry = match inner.entries.peek(bundle_id) {
                Some(Entry::Live(bundle)) if bundle.status == *expected => bundle.expiry(),
                _ => return Ok(false),
            };
            inner.upsert(bundle_id.clone(), Entry::Tombstone(expiry));
            inner.check_watermark(self.high_watermark, self.low_watermark)
        };
        self.log_edge(edge);
        Ok(true)
    }

    async fn tombstone(&self, bundle_id: &Id) -> Result<()> {
        let edge = {
            let mut inner = self.inner.lock();
            // A tombstone for an id already evicted would evict a live bundle
            // from a full cache, and the protection it gave is already gone.
            let expiry = match inner.entries.peek(bundle_id) {
                None => return Ok(()),
                Some(Entry::Live(bundle)) => bundle.expiry(),
                Some(Entry::Tombstone(expiry)) => *expiry,
            };
            inner.upsert(bundle_id.clone(), Entry::Tombstone(expiry));
            inner.check_watermark(self.high_watermark, self.low_watermark)
        };
        self.log_edge(edge);
        Ok(())
    }

    async fn start_recovery(&self) -> Result<()> {
        Ok(())
    }

    async fn confirm_exists(&self, _bundle_id: &Id) -> Result<Option<ConfirmResponse>> {
        Ok(None)
    }

    async fn remove_unconfirmed(&self, _stream: &dyn Sender<Bundle>) -> Result<()> {
        Ok(())
    }

    async fn reset_peer_queue(&self, peer: u32) -> Result<u64> {
        let mut updated = 0;
        for (_, v) in self.inner.lock().entries.iter_mut() {
            if let Entry::Live(v) = v
                && let BundleStatus::ForwardPending { peer: p, .. } = v.status
                && p == peer
            {
                v.status = BundleStatus::Waiting;
                updated += 1;
            }
        }
        Ok(updated)
    }

    async fn reset_peer_ack_pending(&self, peer: u32) -> Result<u64> {
        let mut updated = 0;
        for (_, v) in self.inner.lock().entries.iter_mut() {
            if let Entry::Live(v) = v
                && let BundleStatus::ForwardAckPending { peer: p } = v.status
                && p == peer
            {
                v.status = BundleStatus::Waiting;
                updated += 1;
            }
        }
        Ok(updated)
    }

    async fn reset_service_queue(&self, service: &Eid) -> Result<u64> {
        let mut updated = 0;
        for (_, v) in self.inner.lock().entries.iter_mut() {
            if let Entry::Live(v) = v
                && let BundleStatus::DeliverPending { service: s } = &v.status
                && s == service
            {
                v.status = BundleStatus::WaitingForService {
                    service: service.clone(),
                };
                updated += 1;
            }
        }
        Ok(updated)
    }

    async fn poll_expiry(&self, stream: &dyn Sender<Bundle>) -> Result<()> {
        let mut entries: Vec<Bundle> = self
            .inner
            .lock()
            .entries
            .iter()
            .filter_map(|(_, v)| v.live())
            .filter(|v| v.status != BundleStatus::New)
            .cloned()
            .collect();

        entries.sort_unstable_by_key(|b| b.expiry());

        for e in entries {
            if stream.send(e).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn poll_waiting(&self, stream: &dyn Sender<Bundle>) -> Result<()> {
        let mut entries: Vec<Bundle> = self
            .inner
            .lock()
            .entries
            .iter()
            .filter_map(|(_, v)| v.live())
            .filter(|b| b.status == BundleStatus::Waiting)
            .cloned()
            .collect();

        entries.sort_unstable_by_key(|b| b.metadata.received_at());

        for bundle in entries {
            if stream.send(bundle).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn poll_service_waiting(&self, source: Eid, stream: &dyn Sender<Bundle>) -> Result<()> {
        let mut entries: Vec<Bundle> = self
            .inner
            .lock()
            .entries
            .iter()
            .filter_map(|(_, v)| v.live())
            .filter(|b| {
                matches!(&b.status, BundleStatus::WaitingForService { service } if service == &source)
            })
            .cloned()
            .collect();

        entries.sort_unstable_by_key(|b| b.metadata.received_at());

        for bundle in entries {
            if stream.send(bundle).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn poll_adu_fragments(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
    ) -> Result<()> {
        let mut entries: Vec<(u64, Bundle)> = self
            .inner
            .lock()
            .entries
            .iter()
            .filter_map(|(_, v)| v.live())
            .filter(|v| &v.status == status)
            .filter_map(|v| {
                v.id()
                    .fragment_info
                    .as_ref()
                    .map(|fi| (fi.offset, v.clone()))
            })
            .collect();

        entries.sort_unstable_by_key(|(offset, _)| *offset);

        for (_, e) in entries {
            if stream.send(e).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn poll_pending(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
        limit: usize,
    ) -> Result<()> {
        let mut entries: Vec<Bundle> = self
            .inner
            .lock()
            .entries
            .iter()
            .filter_map(|(_, v)| v.live())
            // Queue-identity match: a ForwardPending record carries its own
            // per-bundle adjacency, which the caller's key cannot name.
            .filter(|v| v.status.same_queue(status))
            .cloned()
            .collect();

        entries.sort_unstable_by_key(|b| b.metadata.received_at());

        for e in entries.into_iter().take(limit) {
            if stream.send(e).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::tests::{test_bundle, test_expired_bundle};

    fn small(max_bundles: usize) -> MetadataMemStorage {
        MetadataMemStorage::new(NonZeroUsize::new(max_bundles))
    }

    fn make_bundle(n: u32) -> Bundle {
        test_bundle(&format!("ipn:0.{n}.1"), "ipn:0.99.1")
    }

    fn make_expired_bundle(n: u32) -> Bundle {
        test_expired_bundle(&format!("ipn:0.{n}.1"), "ipn:0.99.1")
    }

    #[tokio::test]
    async fn expired_tombstone_evicted_before_live() {
        let storage = small(3);
        let (a, b, c, d) = (
            make_expired_bundle(1),
            make_bundle(2),
            make_bundle(3),
            make_bundle(4),
        );

        assert!(storage.insert(&a).await.unwrap());
        assert!(storage.insert(&b).await.unwrap());
        assert!(storage.insert(&c).await.unwrap());

        storage.tombstone(a.id()).await.unwrap();

        assert!(storage.insert(&d).await.unwrap());
        assert!(storage.get(b.id()).await.unwrap().is_some());
        assert!(storage.get(c.id()).await.unwrap().is_some());
        assert!(storage.get(d.id()).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn fresh_tombstone_shields_duplicates_over_live() {
        let storage = small(3);
        let (a, b, c, d) = (
            make_bundle(1),
            make_bundle(2),
            make_bundle(3),
            make_bundle(4),
        );

        assert!(storage.insert(&a).await.unwrap());
        assert!(storage.insert(&b).await.unwrap());
        assert!(storage.insert(&c).await.unwrap());

        storage.tombstone(a.id()).await.unwrap();

        assert!(storage.insert(&d).await.unwrap());
        assert!(storage.get(b.id()).await.unwrap().is_none());
        assert!(storage.get(c.id()).await.unwrap().is_some());

        assert!(!storage.insert(&a).await.unwrap());
    }

    #[tokio::test]
    async fn oldest_live_evicted_when_no_tombstones() {
        let storage = small(2);
        let (a, b, c) = (make_bundle(1), make_bundle(2), make_bundle(3));

        assert!(storage.insert(&a).await.unwrap());
        assert!(storage.insert(&b).await.unwrap());
        assert!(storage.insert(&c).await.unwrap());

        assert!(storage.get(a.id()).await.unwrap().is_none());
        assert!(storage.get(b.id()).await.unwrap().is_some());
        assert!(storage.get(c.id()).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn reinsert_of_tombstoned_id_refused_without_promotion() {
        let storage = small(3);
        let (a, b, c, d) = (
            make_expired_bundle(1),
            make_bundle(2),
            make_bundle(3),
            make_bundle(4),
        );

        assert!(storage.insert(&a).await.unwrap());
        assert!(storage.insert(&b).await.unwrap());
        assert!(storage.insert(&c).await.unwrap());

        storage.tombstone(a.id()).await.unwrap();
        assert!(!storage.insert(&a).await.unwrap());

        assert!(storage.insert(&d).await.unwrap());
        assert!(storage.get(b.id()).await.unwrap().is_some());

        assert!(storage.insert(&a).await.unwrap());
    }

    #[tokio::test]
    async fn tombstone_of_absent_id_does_not_evict_live() {
        let storage = small(2);
        let (a, b, c) = (make_bundle(1), make_bundle(2), make_bundle(3));

        assert!(storage.insert(&a).await.unwrap());
        assert!(storage.insert(&b).await.unwrap());
        assert!(storage.insert(&c).await.unwrap());
        assert!(storage.get(a.id()).await.unwrap().is_none());

        storage.tombstone(a.id()).await.unwrap();

        assert!(storage.get(b.id()).await.unwrap().is_some());
        assert!(storage.get(c.id()).await.unwrap().is_some());
        assert!(storage.insert(&a).await.unwrap());
    }

    #[tokio::test]
    async fn expired_eviction_is_not_data_loss() {
        let storage = small(2);
        let (a, b, c, d) = (
            make_expired_bundle(1),
            make_bundle(2),
            make_bundle(3),
            make_bundle(4),
        );

        assert!(storage.insert(&a).await.unwrap());
        assert!(storage.insert(&b).await.unwrap());

        assert!(storage.insert(&c).await.unwrap());
        assert_eq!(storage.evicted_live(), 0);

        assert!(storage.insert(&d).await.unwrap());
        assert_eq!(storage.evicted_live(), 1);
    }

    #[tokio::test]
    async fn watermark_edges_are_hysteretic() {
        // The high watermark is 19 live bundles and the low one 18.
        let storage = small(20);
        let bundles: Vec<Bundle> = (1..=19).map(make_bundle).collect();

        for b in &bundles[..18] {
            storage.insert(b).await.unwrap();
            assert!(!storage.near_capacity());
        }
        storage.insert(&bundles[18]).await.unwrap();
        assert!(storage.near_capacity(), "19 of 20 live crosses 95%");

        storage.tombstone(bundles[0].id()).await.unwrap();
        assert!(storage.near_capacity());

        storage.tombstone(bundles[1].id()).await.unwrap();
        assert!(!storage.near_capacity());
    }

    #[tokio::test]
    async fn swap_status_is_conditional() {
        let storage = MetadataMemStorage::new(None);
        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 7 };
        assert!(storage.insert(&bundle).await.unwrap());

        assert!(
            !storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::Waiting,
                    &BundleStatus::Dispatching,
                )
                .await
                .unwrap()
        );

        assert!(
            storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::ForwardAckPending { peer: 7 },
                    &BundleStatus::Dispatching,
                )
                .await
                .unwrap()
        );
        assert_eq!(
            storage.get(bundle.id()).await.unwrap().unwrap().status,
            BundleStatus::Dispatching
        );

        assert!(
            !storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::ForwardAckPending { peer: 7 },
                    &BundleStatus::Dispatching,
                )
                .await
                .unwrap()
        );

        storage.tombstone(bundle.id()).await.unwrap();
        assert!(
            !storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::Dispatching,
                    &BundleStatus::Waiting,
                )
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn tombstone_if_is_conditional() {
        let storage = MetadataMemStorage::new(None);
        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 7 };
        assert!(storage.insert(&bundle).await.unwrap());

        assert!(
            !storage
                .tombstone_if(bundle.id(), &BundleStatus::Waiting)
                .await
                .unwrap()
        );
        assert!(storage.get(bundle.id()).await.unwrap().is_some());

        assert!(
            storage
                .tombstone_if(bundle.id(), &BundleStatus::ForwardAckPending { peer: 7 },)
                .await
                .unwrap()
        );
        assert!(storage.get(bundle.id()).await.unwrap().is_none());

        assert!(
            !storage
                .tombstone_if(bundle.id(), &BundleStatus::ForwardAckPending { peer: 7 },)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn tombstone_is_never_downgraded() {
        let storage = MetadataMemStorage::new(None);
        let bundle = make_bundle(1);
        assert!(storage.insert(&bundle).await.unwrap());
        storage.tombstone(bundle.id()).await.unwrap();

        assert!(
            !storage.insert(&bundle).await.unwrap(),
            "an insert must not resurrect a tombstone"
        );
        assert!(storage.get(bundle.id()).await.unwrap().is_none());
    }
}
