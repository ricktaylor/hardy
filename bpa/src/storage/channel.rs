//! Hybrid memory/storage channel with backpressure.
//!
//! A fast path (an in-memory [`closeable`] channel) and a slow path (storage)
//! for bundle queuing: when the buffer fills, sends spill to storage and a
//! background poller drains them back into the buffer.
//!
//! # Delivery contract
//!
//! The channel does not persist bundles. The caller has already inserted
//! the bundle into the storage subsystem; [`Sender::send`] only moves its
//! status to the channel's target status, through the conditional
//! [`Store::swap_status`] from the caller's snapshot, so a duplicate copy of
//! a bundle that has already moved on loses its move instead of re-entering
//! circulation.
//!
//! Delivery is at least once: a fast-path bundle may also be delivered by a
//! later poller cycle, and a bundle dropped by a full buffer is recovered
//! from storage through `MetadataStorage::poll_pending`. A consumer claims
//! each received bundle out of the target status with a conditional
//! `swap_status` before acting on it, and drops a copy that loses the swap.
//! The target status means exactly "queued in this channel": while a bundle
//! keeps it, the poller re-pushes it.

use alloc::sync::Arc;
use futures::{FutureExt, pin_mut, select_biased};
use hardy_async::{
    Notify, channel,
    closeable::{self, TrySendError},
    time::sleep,
};
use portable_atomic::{AtomicUsize, Ordering};
use time::Duration;
use trace_err::*;
use tracing::debug;

use super::store::Store;
use crate::bundle::{Bundle, BundleStatus};

/// The channel's state, stored in an atomic.
#[repr(usize)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ChannelState {
    /// Senders send directly to the in-memory channel.
    Open = 0,

    /// The poller is draining storage into the in-memory channel.
    Draining = 1,

    /// Bundles arrived during the drain, so the poller drains again.
    Congested = 2,

    /// No more bundles are accepted and the poller exits.
    Closing = 3,
}

impl ChannelState {
    #[inline]
    const fn from_usize(value: usize) -> Self {
        match value {
            0 => Self::Open,
            1 => Self::Draining,
            2 => Self::Congested,
            3 => Self::Closing,
            _ => panic!("the state atomic is written only with ChannelState values"),
        }
    }

    #[inline]
    const fn as_usize(self) -> usize {
        self as usize
    }
}

// Shared by the senders and the poller task.
struct Shared {
    state: AtomicUsize,
    tx: closeable::Sender<Bundle>,
    status: BundleStatus,
    notify: Arc<Notify>,
    // The state machine is otherwise unobservable without polling (T2).
    #[cfg(test)]
    state_notify: Notify,
    #[cfg(test)]
    drain_cycles: AtomicUsize,
    #[cfg(test)]
    drain_notify: Notify,
}

impl Shared {
    #[inline]
    fn load_state(&self, ordering: Ordering) -> ChannelState {
        ChannelState::from_usize(self.state.load(ordering))
    }

    #[inline]
    fn store_state(&self, state: ChannelState, ordering: Ordering) {
        self.state.store(state.as_usize(), ordering);
        #[cfg(test)]
        self.state_notify.notify_one();
    }

    #[inline]
    fn compare_exchange_state(
        &self,
        expected: ChannelState,
        new: ChannelState,
        success: Ordering,
        failure: Ordering,
    ) -> Result<ChannelState, ChannelState> {
        let r = self
            .state
            .compare_exchange(expected.as_usize(), new.as_usize(), success, failure)
            .map(ChannelState::from_usize)
            .map_err(ChannelState::from_usize);
        #[cfg(test)]
        if r.is_ok() {
            self.state_notify.notify_one();
        }
        r
    }
}

/// The sending half of a hybrid channel.
#[derive(Clone)]
pub struct Sender {
    store: Arc<Store>,
    shared: Arc<Shared>,
}

#[cfg(test)]
impl Sender {
    fn state(&self) -> ChannelState {
        self.shared.load_state(Ordering::Acquire)
    }
}

/// The bundle a closing channel, or one whose receiver is gone, hands back
/// to its caller.
#[derive(Debug)]
pub struct SendError(pub Bundle);

impl Sender {
    /// Offers a bundle to the channel, moving its persistent status to the
    /// channel's target status (see the [delivery
    /// contract](self#delivery-contract)).
    ///
    /// Returns `Err(SendError(bundle))` only when the channel is closing or
    /// the receiver has been dropped. A full buffer is not an error: the
    /// bundle is in storage, and the poller drains it.
    #[expect(
        clippy::result_large_err,
        reason = "SendError carries the bundle so the caller recovers it; a Box would tax every send"
    )]
    pub async fn send(&self, bundle: Bundle) -> Result<(), SendError> {
        let status = self.shared.status.clone();
        self.send_to(bundle, status).await
    }

    /// The channel's target status, with a placeholder for any per-bundle
    /// field; [`send_to`](Self::send_to) supplies each bundle's real record.
    pub fn queue_status(&self) -> &BundleStatus {
        &self.shared.status
    }

    /// Offers a bundle with its full per-bundle assignment record; `status`
    /// must name this channel's queue ([`same_queue`](BundleStatus::same_queue)).
    #[expect(
        clippy::result_large_err,
        reason = "SendError carries the bundle so the caller recovers it; a Box would tax every send"
    )]
    pub async fn send_to(&self, mut bundle: Bundle, status: BundleStatus) -> Result<(), SendError> {
        debug_assert!(
            status.same_queue(&self.shared.status),
            "send_to status names a different queue"
        );

        if !self.store.swap_status(&mut bundle, &status).await {
            debug!("Bundle already moved on, dropping duplicate send");
            return Ok(());
        }

        let state = self.shared.load_state(Ordering::Acquire);

        match state {
            ChannelState::Open => {
                match self.shared.tx.try_send(bundle) {
                    Ok(()) => return Ok(()),

                    Err(TrySendError::Disconnected(b)) => {
                        self.shared.notify.notify_one();
                        return Err(SendError(b));
                    }

                    Err(TrySendError::Full(_dropped)) => {
                        // The swap above has persisted the status, so the
                        // poller recovers the dropped bundle.
                        let _ = self.shared.compare_exchange_state(
                            ChannelState::Open,
                            ChannelState::Draining,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        );
                    }
                }
            }
            ChannelState::Draining => {
                let _ = self.shared.compare_exchange_state(
                    ChannelState::Draining,
                    ChannelState::Congested,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
            }
            ChannelState::Congested => {}
            ChannelState::Closing => return Err(SendError(bundle)),
        }

        self.shared.notify.notify_one();
        Ok(())
    }

    /// Closes the channel: further sends fail, and the receiver returns
    /// `Disconnected` once the buffered bundles have drained.
    pub fn close(&self) {
        self.shared
            .store_state(ChannelState::Closing, Ordering::Release);
        self.shared.tx.close();
        self.shared.notify.notify_one();
    }
}

// The consumer's progress raises no notification, so the poller re-checks a
// buffer above the re-open threshold on this tick.
const REOPEN_TICK: Duration = Duration::milliseconds(50);

// Inclusive, so a channel of capacity 1, whose half rounds down to 0, still
// re-opens on an empty buffer.
#[inline]
fn should_reopen(buffered: usize, cap: usize) -> bool {
    buffered <= cap / 2
}

impl Store {
    /// Creates a hybrid channel with the given target status and memory
    /// capacity.
    pub fn channel(
        self: &Arc<Self>,
        status: BundleStatus,
        cap: usize,
    ) -> (Sender, closeable::Receiver<Bundle>) {
        let (tx, rx) = closeable::bounded::<Bundle>(cap);

        let shared = Arc::new(Shared {
            state: AtomicUsize::new(ChannelState::Open.as_usize()),
            tx,
            status: status.clone(),
            notify: Arc::new(Notify::new()),
            #[cfg(test)]
            state_notify: Notify::new(),
            #[cfg(test)]
            drain_cycles: AtomicUsize::new(0),
            #[cfg(test)]
            drain_notify: Notify::new(),
        });

        let store = self.clone();
        let shared_cloned = shared.clone();
        hardy_async::spawn!(self.tasks, "channel_queue_poll", (?status), async move {
            Self::poll_queue(store, shared_cloned, cap).await
        });

        shared.notify.notify_one();

        (
            Sender {
                store: self.clone(),
                shared,
            },
            rx,
        )
    }

    async fn poll_queue(self: Arc<Self>, shared: Arc<Shared>, cap: usize) {
        let cancel = self.tasks.cancel_token().clone();

        // `Store::shutdown` awaits every task of the pool, so an idle poller
        // that ignored the pool's cancellation would hang it.
        select_biased! {
            _ = shared.notify.notified().fuse() => {}
            _ = cancel.cancelled().fuse() => return,
        }

        loop {
            let mut current = shared.load_state(Ordering::Acquire);
            loop {
                if current == ChannelState::Closing {
                    break;
                }
                match shared.compare_exchange_state(
                    current,
                    ChannelState::Draining,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => current = actual,
                }
            }
            if current == ChannelState::Closing {
                break;
            }

            loop {
                match self.poll_once(&shared, cap).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(_) => {
                        debug!("Poll queue {:?} complete", shared.status);
                        return;
                    }
                }
            }
            #[cfg(test)]
            {
                shared.drain_cycles.fetch_add(1, Ordering::Relaxed);
                shared.drain_notify.notify_one();
            }

            let reopened = loop {
                if should_reopen(shared.tx.len(), cap) {
                    break shared
                        .compare_exchange_state(
                            ChannelState::Draining,
                            ChannelState::Open,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        )
                        .is_ok();
                }
                select_biased! {
                    _ = shared.notify.notified().fuse() => break false,
                    _ = cancel.cancelled().fuse() => return,
                    _ = sleep(REOPEN_TICK).fuse() => {}
                }
            };
            if !reopened {
                continue;
            }

            select_biased! {
                _ = shared.notify.notified().fuse() => {}
                _ = cancel.cancelled().fuse() => return,
            }
        }
    }

    async fn poll_once(self: &Arc<Self>, shared: &Arc<Shared>, cap: usize) -> Result<bool, ()> {
        let (stream, inner_rx) = channel::bounded::<Bundle>(cap);
        let shared_cloned = shared.clone();
        let cancel = self.tasks.cancel_token().clone();

        let consumer = hardy_async::spawn!(self.tasks, "poll_pending_once", async move {
            let mut pushed_one = false;
            while let Ok(bundle) = inner_rx.recv().await {
                if !bundle.has_expired() && bundle.status.same_queue(&shared_cloned.status) {
                    // A send parked on a full buffer is not woken by the
                    // channel's own close(), so it races the pool's shutdown,
                    // which awaits this task.
                    let send = shared_cloned.tx.send(bundle);
                    pin_mut!(send);
                    select_biased! {
                        r = send.fuse() => r.map_err(|_| ())?,
                        _ = cancel.cancelled().fuse() => return Ok(pushed_one),
                    }

                    pushed_one = true;
                }
            }
            Ok(pushed_one)
        });

        self.metadata_storage
            .poll_pending(&stream, &shared.status, cap)
            .await
            .trace_expect("Failed to poll store for pending bundles");
        drop(stream);

        consumer.await.trace_expect("Failed to join task")
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use hardy_bpv7::eid::Eid;
    use hashbrown::HashSet;
    // `time::Duration` is the re-open tick's; the regression bounds are tokio's.
    use tokio::time::{Duration as TokioDuration, timeout};

    use super::*;
    use crate::{
        bundle::tests::{test_bundle, test_expired_bundle},
        storage::{BundleMemStorage, MetadataMemStorage},
    };

    // The timeouts only bound a regression (T3).
    const REGRESSION_BOUND: TokioDuration = TokioDuration::from_secs(30);

    fn make_store() -> Arc<Store> {
        Arc::new(Store::new(
            NonZeroUsize::new(16).unwrap(),
            Arc::new(MetadataMemStorage::new(None)),
            Arc::new(BundleMemStorage::new(None, None)),
        ))
    }

    fn make_bundle(n: u32) -> Bundle {
        test_bundle(&format!("ipn:0.{n}.1"), "ipn:0.99.1")
    }

    fn make_expired_bundle(n: u32) -> Bundle {
        test_expired_bundle(&format!("ipn:0.{n}.1"), "ipn:0.99.1")
    }

    // The adjacency is a placeholder, as the peer queues configure it.
    const STATUS: BundleStatus = BundleStatus::ForwardPending {
        peer: 1,
        queue: 0,
        next_hop: Eid::Null,
    };

    // The delivery contract requires the bundle to be in metadata storage
    // before it is offered.
    #[expect(
        clippy::result_large_err,
        reason = "the helper mirrors Sender::send's signature"
    )]
    async fn send(tx: &Sender, bundle: Bundle) -> Result<(), SendError> {
        tx.store.insert_metadata(&bundle).await;
        tx.send(bundle).await
    }

    // `notify_one` stores a permit, so a transition landing between the state
    // check and the await is never lost; the timeout only bounds a regression.
    async fn wait_for_state(tx: &Sender, target: ChannelState) {
        timeout(REGRESSION_BOUND, async {
            while tx.state() != target {
                tx.shared.state_notify.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Timed out waiting for state {target:?}, got {:?}",
                tx.state()
            )
        })
    }

    // The timeout only bounds a regression.
    async fn wait_for_drain_cycles(tx: &Sender, n: usize) {
        timeout(REGRESSION_BOUND, async {
            while tx.shared.drain_cycles.load(Ordering::Relaxed) < n {
                tx.shared.drain_notify.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for drain cycle {n}"))
    }

    // Tombstoning stops the poller delivering the bundle again; the timeout
    // only bounds a regression.
    async fn recv_and_tombstone(store: &Store, rx: &closeable::Receiver<Bundle>) -> Bundle {
        let bundle = timeout(REGRESSION_BOUND, rx.recv())
            .await
            .expect("Timed out waiting for a bundle delivery")
            .expect("the channel is open");
        store.tombstone_metadata(bundle.id()).await;
        bundle
    }

    // The consumer draining the buffer raises no notification and no further
    // send arrives.
    #[tokio::test(start_paused = true)]
    async fn the_fast_path_reopens_once_the_consumer_drains() {
        let store = make_store();
        let cap = 4;
        let (tx, rx) = store.channel(STATUS, cap);
        wait_for_drain_cycles(&tx, 1).await;

        // Tombstoned, the buffered bundles cannot be re-delivered.
        for i in 1..=cap as u32 {
            let bundle = make_bundle(i);
            let id = bundle.id().clone();
            send(&tx, bundle).await.unwrap();
            store.tombstone_metadata(&id).await;
        }
        // The poller filters the expired overflow out, so its drain cycle
        // delivers nothing and ends with the buffer full.
        send(&tx, make_expired_bundle(cap as u32 + 1))
            .await
            .unwrap();
        assert_eq!(tx.state(), ChannelState::Draining);
        wait_for_drain_cycles(&tx, 2).await;
        assert_eq!(rx.len(), cap, "the drain cycle ended with the buffer full");

        for _ in 0..cap {
            rx.recv().await.expect("a buffered bundle");
        }
        wait_for_state(&tx, ChannelState::Open).await;

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    #[test]
    fn reopen_threshold_handles_small_caps() {
        assert!(should_reopen(0, 1));
        assert!(!should_reopen(1, 1));
        assert!(should_reopen(1, 2));
        assert!(!should_reopen(2, 2));
        assert!(should_reopen(8, 16));
        assert!(!should_reopen(9, 16));
    }

    // The buffer is never read, so the poller's drain parks on it and the
    // state stays where the overflowing send left it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overflowing_send_closes_the_fast_path() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);
        wait_for_drain_cycles(&tx, 1).await;
        wait_for_state(&tx, ChannelState::Open).await;

        send(&tx, make_bundle(1)).await.unwrap();
        send(&tx, make_bundle(2)).await.unwrap();
        assert_eq!(tx.state(), ChannelState::Open);

        send(&tx, make_bundle(3)).await.unwrap();
        assert_eq!(tx.state(), ChannelState::Draining);

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_during_the_drain_marks_the_channel_congested() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);
        wait_for_drain_cycles(&tx, 1).await;
        wait_for_state(&tx, ChannelState::Open).await;

        send(&tx, make_bundle(1)).await.unwrap();
        send(&tx, make_bundle(2)).await.unwrap();
        send(&tx, make_bundle(3)).await.unwrap();
        assert_eq!(tx.state(), ChannelState::Draining);

        send(&tx, make_bundle(4)).await.unwrap();
        assert_eq!(tx.state(), ChannelState::Congested);

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fast_path_reopens_below_half_capacity() {
        let store = make_store();
        let cap = 16;
        let (tx, rx) = store.channel(STATUS, cap);
        wait_for_state(&tx, ChannelState::Open).await;

        let bundles = cap + 1;
        for i in 1..=bundles as u32 {
            send(&tx, make_bundle(i)).await.unwrap();
        }

        let mut seen = HashSet::new();
        while seen.len() < bundles {
            let bundle = recv_and_tombstone(&store, &rx).await;
            seen.insert(bundle.id().clone());
        }

        // Duplicate deliveries may still be in flight, so they are drained
        // while awaiting the transition; the timeout only bounds a regression.
        timeout(REGRESSION_BOUND, async {
            loop {
                let notified = tx.shared.state_notify.notified();
                if tx.state() == ChannelState::Open {
                    break;
                }
                tokio::select! {
                    _ = notified => {}
                    r = rx.recv() => {
                        let bundle = r.expect("Channel disconnected while awaiting re-open");
                        store.tombstone_metadata(bundle.id()).await;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Timed out waiting for the fast path to re-open, got {:?}",
                tx.state()
            )
        });

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // Expiry is filtered only on the slow path, in `poll_once`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fast_path_delivers_an_expired_bundle() {
        let store = make_store();
        let cap = 4;
        let (tx, rx) = store.channel(STATUS, cap);
        wait_for_drain_cycles(&tx, 1).await;
        wait_for_state(&tx, ChannelState::Open).await;

        let live = make_bundle(1);
        let expired = make_expired_bundle(2);
        send(&tx, live.clone()).await.unwrap();
        send(&tx, expired.clone()).await.unwrap();

        assert_eq!(recv_and_tombstone(&store, &rx).await.id(), live.id());
        assert_eq!(recv_and_tombstone(&store, &rx).await.id(), expired.id());

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_after_close_hands_the_bundle_back() {
        let store = make_store();
        let cap = 4;
        let (tx, _rx) = store.channel(STATUS, cap);
        wait_for_state(&tx, ChannelState::Open).await;

        tx.close();

        // The poller never moves the state out of Closing.
        assert_eq!(tx.state(), ChannelState::Closing);

        let bundle = make_bundle(1);
        let Err(SendError(returned)) = send(&tx, bundle.clone()).await else {
            panic!("a send after close must fail");
        };
        assert_eq!(returned.id(), bundle.id());

        store.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overflowing_bundle_arrives_through_the_poller() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);

        for i in 1..=3 {
            send(&tx, make_bundle(i)).await.unwrap();
        }

        let mut seen = HashSet::new();
        while seen.len() < 3 {
            seen.insert(recv_and_tombstone(&store, &rx).await.id().clone());
        }

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_bundle_arrives_when_each_is_tombstoned_on_receipt() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);

        let total = 4u32;
        for i in 1..=total {
            send(&tx, make_bundle(i)).await.unwrap();
        }

        let mut seen = HashSet::new();
        while seen.len() < total as usize {
            seen.insert(recv_and_tombstone(&store, &rx).await.id().clone());
        }

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // The order across the two paths is not deterministic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bundles_from_two_sources_both_arrive() {
        let store = make_store();
        let cap = 4;
        let (tx, rx) = store.channel(STATUS, cap);

        let src1: Eid = "ipn:0.1.1".parse().unwrap();
        let src2: Eid = "ipn:0.2.1".parse().unwrap();

        send(&tx, make_bundle(1)).await.unwrap();
        send(&tx, make_bundle(2)).await.unwrap();

        let mut seen = HashSet::new();
        while seen.len() < 2 {
            seen.insert(recv_and_tombstone(&store, &rx).await.id().source.clone());
        }

        assert!(seen.contains(&src1));
        assert!(seen.contains(&src2));

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delivered_bundle_carries_the_queue_status() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);

        send(&tx, make_bundle(1)).await.unwrap();

        let bundle = recv_and_tombstone(&store, &rx).await;
        assert_eq!(bundle.status, STATUS);

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_receiver_disconnects_once_closed_and_drained() {
        let store = make_store();
        let cap = 4;
        let (tx, rx) = store.channel(STATUS, cap);

        send(&tx, make_bundle(1)).await.unwrap();
        tx.close();

        // The timeout only bounds a regression.
        timeout(REGRESSION_BOUND, async { while rx.recv().await.is_ok() {} })
            .await
            .expect("the receiver must disconnect after close");

        drop(rx);
        store.shutdown().await;
    }
}
