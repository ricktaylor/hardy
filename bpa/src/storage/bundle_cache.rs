//! An LRU cache in front of a [`BundleStorage`] backend.

use alloc::sync::Arc;
use core::{fmt, num::NonZeroUsize};

use hardy_async::{async_trait, sync::spin::Mutex};
use lru::LruCache;

use super::{BundleStorage, RecoveryResponse, Result};
use crate::{Bytes, stream::Sender};

const DEFAULT_LRU_CAPACITY: NonZeroUsize = NonZeroUsize::new(1024).unwrap();

const DEFAULT_MAX_CACHED_BUNDLE_SIZE: NonZeroUsize = NonZeroUsize::new(16 * 1024).unwrap();

/// A [`BundleStorage`] backend behind an in-memory LRU cache of the bundles
/// smaller than `max_bundle_size`.
pub struct CachedBundleStorage {
    inner: Arc<dyn BundleStorage>,
    lru: Mutex<LruCache<Arc<str>, Bytes>>,
    max_bundle_size: usize,
}

impl fmt::Debug for CachedBundleStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedBundleStorage")
            .field("lru_capacity", &self.lru.lock().cap())
            .field("max_bundle_size", &self.max_bundle_size)
            .finish_non_exhaustive()
    }
}

impl CachedBundleStorage {
    /// Wraps `inner` with an LRU cache holding at most `lru_capacity`
    /// entries, caching bundles up to `max_bundle_size` bytes. `None` for
    /// either knob applies the cache's own default.
    pub fn new(
        inner: Arc<dyn BundleStorage>,
        lru_capacity: Option<NonZeroUsize>,
        max_bundle_size: Option<NonZeroUsize>,
    ) -> Self {
        Self {
            inner,
            lru: Mutex::new(LruCache::new(lru_capacity.unwrap_or(DEFAULT_LRU_CAPACITY))),
            max_bundle_size: max_bundle_size
                .unwrap_or(DEFAULT_MAX_CACHED_BUNDLE_SIZE)
                .into(),
        }
    }

    fn is_cacheable(&self, data: &[u8]) -> bool {
        data.len() < self.max_bundle_size
    }
}

#[async_trait]
impl BundleStorage for CachedBundleStorage {
    async fn recover(&self, stream: &dyn Sender<RecoveryResponse>) -> Result<()> {
        self.inner.recover(stream).await
    }

    /// A hit pops the entry, so the returned [`Bytes`] is usually uniquely
    /// owned and an editor can mutate it in place; the inner backend's copy
    /// keeps the load non-destructive, which is why a miss does not
    /// re-populate the cache.
    async fn load(&self, storage_name: &str) -> Result<Option<Bytes>> {
        if let Some(data) = self.lru.lock().pop(storage_name) {
            metrics::counter!("bpa.store.cache.hits").increment(1);
            return Ok(Some(data));
        }

        metrics::counter!("bpa.store.cache.misses").increment(1);

        self.inner.load(storage_name).await
    }

    async fn save(&self, data: Bytes) -> Result<Arc<str>> {
        let storage_name = self.inner.save(data.clone()).await?;

        if self.is_cacheable(&data) {
            self.lru.lock().put(storage_name.clone(), data);
        } else {
            metrics::counter!("bpa.store.cache.oversized").increment(1);
        }

        Ok(storage_name)
    }

    async fn delete(&self, storage_name: &str) -> Result<()> {
        self.lru.lock().pop(storage_name);
        self.inner.delete(storage_name).await
    }
}
