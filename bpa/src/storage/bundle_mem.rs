use alloc::sync::Arc;
use core::{fmt, mem::take, num::NonZeroUsize};

use hardy_async::{async_trait, sync::Mutex};
use lru::LruCache;
use rand::{
    SeedableRng,
    distr::{Alphanumeric, SampleString},
    rngs::{SmallRng, SysRng},
};
use time::OffsetDateTime;
use tracing::{info, warn};

use super::{BundleStorage, RecoveryResponse, Result};
use crate::{Bytes, stream::Sender};

const DEFAULT_CAPACITY: NonZeroUsize = NonZeroUsize::new(256 * 1_048_576).unwrap();

const DEFAULT_MIN_BUNDLES: NonZeroUsize = NonZeroUsize::new(32).unwrap();

// Detected under the lock, logged after it is released.
enum Edge {
    Enter {
        bytes: usize,
    },
    Exit {
        bytes: usize,
        evicted_count: u64,
        evicted_bytes: u64,
    },
}

struct Inner {
    cache: LruCache<String, (OffsetDateTime, Bytes)>,
    capacity: usize,
    rng: SmallRng,
    near_capacity: bool,
    evicted_count: u64,
    evicted_bytes: u64,
}

impl Inner {
    fn evict_to_capacity(&mut self, max_capacity: usize, min_bundles: usize) {
        while self.cache.len() > min_bundles && self.capacity > max_capacity {
            let Some((_, (_, d))) = self.cache.pop_lru() else {
                break;
            };
            self.capacity = self.capacity.saturating_sub(d.len());
            self.evicted_count += 1;
            self.evicted_bytes += d.len() as u64;
            metrics::counter!("bpa.mem_store.evictions").increment(1);
        }
    }

    fn check_watermark(&mut self, high: usize, low: usize) -> Option<Edge> {
        if !self.near_capacity && self.capacity >= high {
            self.near_capacity = true;
            Some(Edge::Enter {
                bytes: self.capacity,
            })
        } else if self.near_capacity && self.capacity < low {
            self.near_capacity = false;
            Some(Edge::Exit {
                bytes: self.capacity,
                evicted_count: take(&mut self.evicted_count),
                evicted_bytes: take(&mut self.evicted_bytes),
            })
        } else {
            None
        }
    }
}

/// An in-memory [`BundleStorage`] bounded by total byte capacity.
///
/// Nothing is persisted, and the store holds the only copy, so evicting a
/// least-recently-used bundle over capacity discards it.
pub struct BundleMemStorage {
    inner: Mutex<Inner>,
    max_capacity: NonZeroUsize,
    min_bundles: usize,
    high_watermark: usize,
    low_watermark: usize,
}

impl fmt::Debug for BundleMemStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("BundleMemStorage")
            .field("max_capacity", &self.max_capacity)
            .field("min_bundles", &self.min_bundles)
            .field("bundles", &inner.cache.len())
            .field("bytes", &inner.capacity)
            .finish_non_exhaustive()
    }
}

impl BundleMemStorage {
    /// Creates a store holding at most `capacity_bytes` of bundle data and
    /// at least `min_bundles` bundles regardless; `None` applies the store's
    /// own default for either.
    pub fn new(capacity_bytes: Option<NonZeroUsize>, min_bundles: Option<NonZeroUsize>) -> Self {
        let capacity = capacity_bytes.unwrap_or(DEFAULT_CAPACITY);
        warn!(
            "Using in-memory bundle storage (capacity {capacity} bytes): stored bundles will NOT survive a restart",
        );

        let inner = Mutex::new(Inner {
            cache: LruCache::unbounded(),
            capacity: 0,
            rng: SmallRng::try_from_rng(&mut SysRng)
                .expect("OS RNG must be available to seed the storage-name PRNG"),
            near_capacity: false,
            evicted_count: 0,
            evicted_bytes: 0,
        });
        let max_capacity = capacity;
        let max = max_capacity.get();

        Self {
            inner,
            max_capacity,
            min_bundles: min_bundles.unwrap_or(DEFAULT_MIN_BUNDLES).get(),
            // 95% and 90%, computed subtractively so the arithmetic cannot
            // overflow usize on 32-bit targets.
            high_watermark: max - max / 20,
            low_watermark: max - max / 10,
        }
    }

    fn log_edge(&self, edge: Option<Edge>) {
        match edge {
            Some(Edge::Enter { bytes }) => info!(
                "In-memory bundle storage is nearly full: {bytes} of {} bytes used",
                self.max_capacity
            ),
            Some(Edge::Exit {
                bytes,
                evicted_count: 0,
                ..
            }) => info!(
                "In-memory bundle storage is no longer nearly full: {bytes} of {} bytes used",
                self.max_capacity
            ),
            Some(Edge::Exit {
                bytes,
                evicted_count,
                evicted_bytes,
            }) => info!(
                "In-memory bundle storage is no longer nearly full: {bytes} of {} bytes used; {evicted_count} bundles ({evicted_bytes} bytes) were evicted while nearly full",
                self.max_capacity
            ),
            None => {}
        }
    }

    #[cfg(test)]
    fn near_capacity(&self) -> bool {
        self.inner.lock().near_capacity
    }

    #[cfg(test)]
    fn evicted_count(&self) -> u64 {
        self.inner.lock().evicted_count
    }
}

#[async_trait]
impl BundleStorage for BundleMemStorage {
    async fn recover(&self, stream: &dyn Sender<RecoveryResponse>) -> Result<()> {
        let snapshot = self
            .inner
            .lock()
            .cache
            .iter()
            .map(|(n, (t, _))| (n.clone().into(), *t))
            .collect::<Vec<_>>();

        for (name, t) in snapshot {
            if stream.send((name, t)).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    /// The entry stays until [`delete`](BundleStorage::delete), so a
    /// forwarding retry can load it again; the retained reference makes an
    /// editor copy rather than rewrite the buffer in place.
    async fn load(&self, storage_name: &str) -> Result<Option<Bytes>> {
        Ok(self
            .inner
            .lock()
            .cache
            .get(storage_name)
            .map(|(_, data)| data.clone()))
    }

    async fn save(&self, data: Bytes) -> Result<Arc<str>> {
        let new_len = data.len();

        let (storage_name, peak_edge, settled_edge) = loop {
            let mut inner = self.inner.lock();
            // Storage names only need to be unique, not unpredictable.
            let storage_name = Alphanumeric.sample_string(&mut inner.rng, 64);
            if inner.cache.contains(&storage_name) {
                continue;
            }

            let old_len = inner
                .cache
                .put(storage_name.clone(), (OffsetDateTime::now_utc(), data))
                .map(|(_, d)| d.len())
                .unwrap_or(0);

            inner.capacity = inner
                .capacity
                .saturating_sub(old_len)
                .saturating_add(new_len);

            // A large overshoot can drop straight through the hysteresis band,
            // so the enter edge is checked before eviction pulls usage down.
            let peak_edge = inner.check_watermark(self.high_watermark, self.low_watermark);
            inner.evict_to_capacity(self.max_capacity.into(), self.min_bundles);
            let settled_edge = inner.check_watermark(self.high_watermark, self.low_watermark);

            metrics::gauge!("bpa.mem_store.bundles").set(inner.cache.len() as f64);
            metrics::gauge!("bpa.mem_store.bytes").set(inner.capacity as f64);

            break (storage_name, peak_edge, settled_edge);
        };

        self.log_edge(peak_edge);
        self.log_edge(settled_edge);

        Ok(storage_name.into())
    }

    async fn delete(&self, storage_name: &str) -> Result<()> {
        let edge = {
            let mut inner = self.inner.lock();
            let Some((_, d)) = inner.cache.pop(storage_name) else {
                return Ok(());
            };
            inner.capacity = inner.capacity.saturating_sub(d.len());
            metrics::gauge!("bpa.mem_store.bundles").set(inner.cache.len() as f64);
            metrics::gauge!("bpa.mem_store.bytes").set(inner.capacity as f64);
            inner.check_watermark(self.high_watermark, self.low_watermark)
        };
        self.log_edge(edge);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small(capacity: usize, min_bundles: usize) -> BundleMemStorage {
        BundleMemStorage::new(NonZeroUsize::new(capacity), NonZeroUsize::new(min_bundles))
    }

    #[tokio::test]
    async fn the_least_recently_used_bundle_is_evicted_over_capacity() {
        let storage = small(100, 1);

        let name1 = storage.save(Bytes::from(vec![1u8; 50])).await.unwrap();
        let name2 = storage.save(Bytes::from(vec![2u8; 50])).await.unwrap();
        let name3 = storage.save(Bytes::from(vec![3u8; 50])).await.unwrap();

        assert!(
            storage.load(&name1).await.unwrap().is_none(),
            "the least recently used bundle is evicted"
        );
        assert!(storage.load(&name2).await.unwrap().is_some());
        assert!(storage.load(&name3).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn load_promotes_against_eviction() {
        let storage = small(100, 1);

        let name1 = storage.save(Bytes::from(vec![0xFFu8; 50])).await.unwrap();
        let name2 = storage.save(Bytes::from(vec![0x00u8; 50])).await.unwrap();

        assert!(storage.load(&name1).await.unwrap().is_some());

        let name3 = storage.save(Bytes::from(vec![0xABu8; 50])).await.unwrap();

        assert!(
            storage.load(&name2).await.unwrap().is_none(),
            "the least recently used entry is evicted"
        );
        assert!(
            storage.load(&name1).await.unwrap().is_some(),
            "the promoted entry survives"
        );
        assert!(storage.load(&name3).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn min_bundles_are_kept_over_capacity() {
        let storage = small(100, 3);

        let name1 = storage.save(Bytes::from(vec![1u8; 50])).await.unwrap();
        let name2 = storage.save(Bytes::from(vec![2u8; 50])).await.unwrap();
        let name3 = storage.save(Bytes::from(vec![3u8; 50])).await.unwrap();

        assert!(
            storage.load(&name1).await.unwrap().is_some(),
            "min_bundles keeps the bundle from eviction"
        );
        assert!(storage.load(&name2).await.unwrap().is_some());
        assert!(storage.load(&name3).await.unwrap().is_some());
    }

    #[test]
    fn a_two_terabyte_capacity_keeps_its_watermarks() {
        let two_tb: usize = 2_000_000_000_000;
        let storage = BundleMemStorage::new(NonZeroUsize::new(two_tb), NonZeroUsize::new(1));
        assert_eq!(storage.max_capacity.get(), two_tb);
        assert_eq!(storage.high_watermark, two_tb - two_tb / 20);
        assert_eq!(storage.low_watermark, two_tb - two_tb / 10);
    }

    #[tokio::test]
    async fn save_survives_its_own_eviction_pass() {
        let storage = small(100, 1);

        let name1 = storage.save(Bytes::from(vec![1u8; 50])).await.unwrap();
        let name2 = storage.save(Bytes::from(vec![2u8; 150])).await.unwrap();

        assert!(storage.load(&name1).await.unwrap().is_none());
        assert!(
            storage.load(&name2).await.unwrap().is_some(),
            "The just-saved bundle must survive its own eviction pass"
        );
    }

    #[tokio::test]
    async fn watermark_edges_are_hysteretic() {
        // The high watermark is 950 bytes and the low one 900.
        let storage = small(1000, 1);

        let _name1 = storage.save(Bytes::from(vec![1u8; 500])).await.unwrap();
        let name2 = storage.save(Bytes::from(vec![2u8; 440])).await.unwrap();
        assert!(!storage.near_capacity(), "940 of 1000 is below 95%");

        let name3 = storage.save(Bytes::from(vec![3u8; 50])).await.unwrap();
        assert!(storage.near_capacity(), "990 of 1000 crosses 95%");

        storage.delete(&name3).await.unwrap();
        assert!(storage.near_capacity());

        storage.delete(&name2).await.unwrap();
        assert!(!storage.near_capacity());
        assert_eq!(storage.evicted_count(), 0);
    }

    #[tokio::test]
    async fn exit_resets_episode_eviction_tally() {
        let storage = small(1000, 1);

        let _name1 = storage.save(Bytes::from(vec![1u8; 320])).await.unwrap();
        let _name2 = storage.save(Bytes::from(vec![2u8; 320])).await.unwrap();
        let _name3 = storage.save(Bytes::from(vec![3u8; 320])).await.unwrap();
        assert!(storage.near_capacity(), "960 of 1000 crosses 95%");

        let name4 = storage.save(Bytes::from(vec![4u8; 320])).await.unwrap();
        assert!(storage.near_capacity());
        assert_eq!(storage.evicted_count(), 1);

        storage.delete(&name4).await.unwrap();
        assert!(!storage.near_capacity());
        assert_eq!(storage.evicted_count(), 0);
    }

    #[tokio::test]
    async fn overshoot_enters_and_exits_in_one_save() {
        let storage = small(1000, 1);

        let _name1 = storage.save(Bytes::from(vec![1u8; 600])).await.unwrap();
        let _name2 = storage.save(Bytes::from(vec![2u8; 600])).await.unwrap();

        assert!(!storage.near_capacity());
        assert_eq!(storage.evicted_count(), 0, "tally consumed by the exit");
    }
}
