//! Bundle lifetime expiration monitoring (the reaper).
//!
//! The reaper keeps a bounded in-memory cache of the bundles with the
//! soonest expiry and refills it from [`MetadataStorage::poll_expiry`] when
//! it runs dry; see `docs/storage_subsystem_design.md`.

use alloc::sync::Arc;
use core::cmp::Ordering;

use futures::{FutureExt, join, select_biased};
use hardy_async::{JoinHandle, Notify, TaskPool, channel::bounded, sync::Mutex, time::sleep};
use hardy_bpv7::{bundle::Id, eid::Eid, status_report::ReasonCode};
use time::{Duration, OffsetDateTime};
use trace_err::*;
use tracing::debug;

use super::MetadataStorage;
use crate::{
    BTreeSet,
    bundle::{Bundle, BundleStatus},
    dispatcher::Dispatcher,
};

/// A bundle awaiting expiry.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(super) struct CacheEntry {
    expiry: OffsetDateTime,
    id: Id,
    destination: Eid,
}

impl PartialOrd for CacheEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CacheEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.expiry
            .cmp(&other.expiry)
            .then_with(|| self.destination.cmp(&other.destination))
            .then_with(|| self.id.cmp(&other.id))
    }
}

/// Drops bundles as their lifetimes end.
pub(super) struct Reaper {
    tasks: TaskPool,
    metadata_storage: Arc<dyn MetadataStorage>,
    cache: Mutex<BTreeSet<CacheEntry>>,
    wakeup: Notify,
    cache_size: usize,
}

impl Reaper {
    pub fn new(
        tasks: TaskPool,
        metadata_storage: Arc<dyn MetadataStorage>,
        cache_size: usize,
    ) -> Self {
        Self {
            tasks,
            metadata_storage,
            cache: Mutex::new(BTreeSet::new()),
            wakeup: Notify::new(),
            cache_size,
        }
    }

    /// Adds a bundle to the cache. With `cap`, a full cache takes the bundle
    /// only in place of a later entry; without it, the cache grows past
    /// `cache_size`.
    pub fn watch(&self, bundle: &Bundle, cap: bool) {
        let new_entry = CacheEntry {
            expiry: bundle.expiry(),
            id: bundle.id().clone(),
            destination: bundle.primary().destination.clone(),
        };

        let new_expiry = new_entry.expiry;
        let old_expiry = {
            let mut cache = self.cache.lock();
            let old_expiry = cache.first().map(|e| e.expiry);

            if !cap || cache.len() < self.cache_size {
                if !cache.insert(new_entry) {
                    return;
                }
            } else {
                let last_expiry = cache
                    .last()
                    .map(|e| e.expiry)
                    .trace_expect("a full cache has a last entry");
                if new_expiry < last_expiry {
                    cache.pop_last();
                    if !cache.insert(new_entry) {
                        return;
                    }
                } else {
                    return;
                }
            }
            old_expiry
        };

        if old_expiry.is_none_or(|old| new_expiry < old) {
            self.wakeup.notify_one();
        }
    }

    /// Drops each cached bundle as its lifetime ends until the task pool is
    /// cancelled.
    pub async fn run(self: &Arc<Self>, dispatcher: Arc<Dispatcher>) {
        let mut repopulation_task: Option<JoinHandle<()>> = None;

        loop {
            let sleep_duration = self
                .cache
                .lock()
                .first()
                .map(|entry| entry.expiry - OffsetDateTime::now_utc())
                .unwrap_or(Duration::MAX);

            select_biased! {
                _ = self.tasks.cancel_token().cancelled().fuse() => {
                    debug!("Reaper task complete");
                    break;
                }
                _ = self.wakeup.notified().fuse() => {},
                _ = sleep(sleep_duration).fuse() => {},
            }

            let mut dead_bundle_ids = Vec::new();
            let check_store = {
                let mut cache = self.cache.lock();
                let now = OffsetDateTime::now_utc();
                while let Some(entry) = cache.first() {
                    if entry.expiry >= now {
                        break;
                    }
                    dead_bundle_ids.push(
                        cache
                            .pop_first()
                            .trace_expect("the entry was just peeked")
                            .id,
                    );
                }
                cache.is_empty()
            };

            for id in dead_bundle_ids {
                if let Some(bundle) = self
                    .metadata_storage
                    .get(&id)
                    .await
                    .trace_expect("Failed to get metadata from store")
                {
                    // A claimed hand-off cannot be recalled, so expiring it
                    // here would report a deletion that did not happen.
                    if bundle.status.defers_expiry() {
                        debug!("Deferring expiry of in-flight hand-off");
                        continue;
                    }
                    dispatcher
                        .drop_bundle(bundle, ReasonCode::LifetimeExpired)
                        .await;
                }
            }

            if check_store {
                if let Some(handle) = &repopulation_task
                    && !handle.is_finished()
                {
                    continue;
                }

                let reaper = self.clone();
                repopulation_task = Some(hardy_async::spawn!(
                    self.tasks,
                    "refill_cache_task",
                    async move { reaper.refill_cache().await }
                ));
            }
        }
    }

    async fn refill_cache(&self) {
        let cancel_token = self.tasks.cancel_token().clone();
        let (stream, rx) = bounded::<Bundle>(self.cache_size);

        join!(
            async {
                // Without the race, the producer blocks on a full channel
                // after the consumer drops its receiver.
                select_biased! {
                    r = self.metadata_storage.poll_expiry(&stream).fuse() => {
                        r.trace_expect("Failed to poll store for expiry bundles");
                    }
                    _ = cancel_token.cancelled().fuse() => {}
                }
                drop(stream);
            },
            async {
                // A deferred row costs no budget, so deferred hand-offs never
                // starve the cache of the reapable bundles behind them.
                let rx = rx;
                let mut accepted = 0;
                loop {
                    select_biased! {
                        bundle = rx.recv().fuse() => {
                            let Ok(bundle) = bundle else {
                                break;
                            };
                            // The backend contract already excludes `New`.
                            if bundle.status == BundleStatus::New
                                || bundle.status.defers_expiry()
                            {
                                continue;
                            }
                            self.watch(&bundle, false);
                            accepted += 1;
                            if accepted >= self.cache_size {
                                break;
                            }
                        },
                        _ = cancel_token.cancelled().fuse() => {
                            break;
                        }
                    }
                }
            }
        );
    }
}

#[cfg(test)]
mod tests {
    // `time::Duration` is the expiry arithmetic's; the lifetime is core's.
    use core::time::Duration as CoreDuration;

    use super::*;
    use crate::{bundle::tests::test_bundle, storage::MetadataMemStorage};

    fn reaper(cache_size: usize) -> Reaper {
        Reaper::new(
            TaskPool::new(),
            Arc::new(MetadataMemStorage::new(None)),
            cache_size,
        )
    }

    fn bundle(node: u32, lifetime: u64) -> Bundle {
        let mut bundle = test_bundle(&format!("ipn:0.{node}.1"), &format!("ipn:0.{node}.99"));
        bundle.bpv7.primary.lifetime = CoreDuration::from_secs(lifetime);
        bundle
    }

    fn cached_expiries(reaper: &Reaper) -> Vec<OffsetDateTime> {
        reaper.cache.lock().iter().map(|e| e.expiry).collect()
    }

    #[test]
    fn the_cache_orders_entries_by_expiry() {
        let reaper = reaper(16);
        let (later, sooner, middle) = (bundle(1, 300), bundle(2, 60), bundle(3, 180));
        for b in [&later, &sooner, &middle] {
            reaper.watch(b, true);
        }

        assert_eq!(
            cached_expiries(&reaper),
            vec![sooner.expiry(), middle.expiry(), later.expiry()]
        );
    }

    #[test]
    fn a_full_cache_takes_a_sooner_entry_in_place_of_its_latest() {
        let reaper = reaper(3);
        let (e100, e200, e300) = (bundle(1, 100), bundle(2, 200), bundle(3, 300));
        for b in [&e100, &e200, &e300] {
            reaper.watch(b, true);
        }

        let e50 = bundle(4, 50);
        reaper.watch(&e50, true);

        assert_eq!(
            cached_expiries(&reaper),
            vec![e50.expiry(), e100.expiry(), e200.expiry()]
        );
    }

    #[test]
    fn a_full_cache_rejects_a_later_entry() {
        let reaper = reaper(3);
        let (e100, e200, e300) = (bundle(1, 100), bundle(2, 200), bundle(3, 300));
        for b in [&e100, &e200, &e300] {
            reaper.watch(b, true);
        }

        reaper.watch(&bundle(4, 400), true);

        assert_eq!(
            cached_expiries(&reaper),
            vec![e100.expiry(), e200.expiry(), e300.expiry()]
        );
    }

    #[test]
    fn an_uncapped_watch_grows_a_full_cache() {
        let reaper = reaper(1);
        for (node, lifetime) in [(1, 100), (2, 200), (3, 300)] {
            reaper.watch(&bundle(node, lifetime), false);
        }

        assert_eq!(cached_expiries(&reaper).len(), 3);
    }

    #[test]
    fn only_a_sooner_entry_wakes_the_run_loop() {
        let reaper = reaper(16);
        assert!(reaper.wakeup.notified().now_or_never().is_none());

        reaper.watch(&bundle(1, 200), true);
        assert!(
            reaper.wakeup.notified().now_or_never().is_some(),
            "the first entry wakes the loop"
        );

        reaper.watch(&bundle(2, 300), true);
        assert!(
            reaper.wakeup.notified().now_or_never().is_none(),
            "a later entry leaves the loop asleep"
        );

        reaper.watch(&bundle(3, 100), true);
        assert!(
            reaper.wakeup.notified().now_or_never().is_some(),
            "a sooner entry wakes the loop"
        );
    }
}
