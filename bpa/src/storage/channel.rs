//! Hybrid memory/storage channel with backpressure.
//!
//! Provides a fast path (in-memory [`hardy_async::closeable`] channel) and a
//! slow path (storage lookup) for bundle queuing. When the in-memory buffer
//! fills, sends spill to storage and a background poller drains them back
//! into the buffer.
//!
//! # Delivery contract
//!
//! This channel does **not** persist bundles. The caller is responsible for
//! having already inserted the bundle (blob + metadata) into the storage
//! subsystem before invoking [`Sender::send`]; the channel only moves the
//! metadata `status` column to its configured target status, via the
//! conditional [`Store::swap_status`](super::store::Store::swap_status) from
//! the caller's snapshot. The swap is fail-stop: on storage error the
//! process aborts via `trace_expect`, so by the time a bundle is offered to
//! the in-memory channel its status is durably persisted. A lost swap drops
//! the send: the channels themselves deliver at-least-once, so a duplicate
//! copy of a bundle that has already moved on (claimed in-flight by the
//! egress path, swept, or resolved) must lose its move here rather than
//! stomp the live assignment and re-enter circulation.
//!
//! Given that precondition, the channel guarantees **at-least-once**
//! delivery from `Sender::send` to `Receiver::recv`:
//!
//! - On the fast path (in-memory buffer has space), the bundle is enqueued
//!   directly. A subsequent poller cycle may *also* pull it from storage
//!   and re-deliver it.
//! - On the slow path (buffer full), the in-memory copy is dropped on the
//!   floor and the poller recovers it via `MetadataStorage::poll_pending`
//!   filtered by the channel's target status. The drop is safe because the
//!   bundle's status is already persisted (see above).
//!
//! Consumers therefore **must claim each received bundle out of the
//! channel's target status** (a conditional `swap_status` from the received
//! copy's snapshot) before acting on it, and drop copies that lose the
//! swap. The target status must mean exactly "queued in this channel":
//! while a bundle keeps it, the poller treats the bundle as recoverable and
//! will re-push it. The dispatch queue claims `DispatchPending` →
//! `Dispatching` on dequeue; the egress queues claim `ForwardPending` →
//! `ForwardAckPending` before offering the transfer to a CLA.
//!
//! # State Machine
//!
//! ```text
//!     ┌──────────┐  channel full   ┌──────────┐  drain complete  ┌──────────┐
//!     │   Open   │ ───────────────►│ Draining │ ────────────────►│   Open   │
//!     └──────────┘                 └────┬─────┘                  └──────────┘
//!                                       │ new bundle arrives
//!                                       ▼
//!                                  ┌───────────┐
//!                                  │ Congested │ ──► (poller loops)
//!                                  └───────────┘
//!
//!     Any state ──► Closing (shutdown)
//! ```
//!
//! Uses lock-free CAS operations for state transitions on the hot path.

use core::result::Result;

use futures::{FutureExt, pin_mut, select_biased};
use hardy_async::{Notify, closeable::TrySendError, time::sleep};
use portable_atomic::{AtomicUsize, Ordering};
use time::Duration;
use trace_err::*;
use tracing::debug;

use super::store::Store;
use crate::{
    Arc,
    bundle::{Bundle, BundleStatus},
};

/// Channel state machine states (`#[repr(usize)]` for lock-free atomics).
#[repr(usize)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ChannelState {
    /// Fast path is available. Senders try to send directly to the in-memory channel.
    Open = 0,

    /// Fast path is closed. The background poller is draining bundles from
    /// persistent storage into the in-memory channel.
    Draining = 1,

    /// New bundles arrived while the poller was draining. This signals to the
    /// poller that it should loop again after completing the current drain.
    Congested = 2,

    /// Channel is shutting down. No more bundles accepted; poller should exit.
    Closing = 3,
}

impl ChannelState {
    /// Convert from raw usize to ChannelState.
    ///
    /// # Panics
    /// Panics if the value doesn't correspond to a valid state. This should
    /// never happen since we control all writes to the atomic.
    #[inline]
    const fn from_usize(value: usize) -> Self {
        match value {
            0 => Self::Open,
            1 => Self::Draining,
            2 => Self::Congested,
            3 => Self::Closing,
            // ChannelState atomic only written with valid enum values 0-3
            _ => unreachable!(),
        }
    }

    /// Convert to raw usize for atomic operations.
    #[inline]
    const fn as_usize(self) -> usize {
        self as usize
    }
}

/// Shared state between Sender and the background poller task.
struct Shared {
    state: AtomicUsize,
    tx: hardy_async::closeable::Sender<Bundle>,
    status: BundleStatus,
    notify: Arc<Notify>,
    // Test-only state-transition signal: the state machine is otherwise
    // unobservable without polling, and the test style guide requires
    // synchronizing on the event itself.
    #[cfg(test)]
    state_notify: Notify,
    /// Drain cycles the poller has completed (storage had nothing more to
    /// load), signalled through `drain_notify` for tests to wait on.
    #[cfg(test)]
    drain_cycles: AtomicUsize,
    #[cfg(test)]
    drain_notify: Notify,
}

impl Shared {
    /// Atomically load the current state.
    #[inline]
    fn load_state(&self, ordering: Ordering) -> ChannelState {
        ChannelState::from_usize(self.state.load(ordering))
    }

    /// Atomically store a new state.
    #[inline]
    fn store_state(&self, state: ChannelState, ordering: Ordering) {
        self.state.store(state.as_usize(), ordering);
        #[cfg(test)]
        self.state_notify.notify_one();
    }

    /// Atomically compare-and-swap: if current == expected, set to new.
    ///
    /// Returns `Ok(expected)` if the swap succeeded, or `Err(actual)` if the
    /// current value didn't match expected.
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

/// Sender handle for a hybrid channel.
#[derive(Clone)]
pub struct Sender {
    store: Arc<Store>,
    shared: Arc<Shared>,
}

#[cfg(test)]
impl Sender {
    // Expose the current channel state for test assertions.
    fn state(&self) -> ChannelState {
        self.shared.load_state(Ordering::Acquire)
    }
}

/// Error returned when a bundle cannot be sent.
#[derive(Debug)]
pub struct SendError(pub Bundle);

impl Sender {
    /// Offer a bundle to the channel, updating its persistent status to
    /// match the channel's target status.
    ///
    /// The bundle's blob and metadata must already be persisted in the
    /// storage subsystem; see the module-level [delivery
    /// contract](self#delivery-contract). This method updates the metadata
    /// status (fail-stop on storage error) and then either enqueues the
    /// bundle into the in-memory buffer (fast path) or relies on the
    /// background poller to recover it from storage (slow path).
    ///
    /// Returns `Err(SendError(bundle))` only when the channel is closing or
    /// the receiver has been dropped; in both cases the caller may recover
    /// ownership of the bundle. A `Full` buffer is **not** an error from
    /// the caller's perspective — the bundle is in storage and will be
    /// drained by the poller.
    // SendError deliberately carries the bundle so the caller recovers
    // ownership; boxing it to shrink the Err variant would tax every send.
    #[allow(clippy::result_large_err)]
    pub async fn send(&self, bundle: Bundle) -> Result<(), SendError> {
        let status = self.shared.status.clone();
        self.send_to(bundle, status).await
    }

    /// The channel's target status — its queue identity. A queue whose
    /// assignment record carries per-bundle payload (`ForwardPending`'s
    /// `next_hop`) holds a placeholder there; [`send_to`](Self::send_to)
    /// supplies each bundle's real record.
    pub fn queue_status(&self) -> &BundleStatus {
        &self.shared.status
    }

    /// Whether the channel is closing or closed.
    pub fn is_closing(&self) -> bool {
        self.shared.load_state(Ordering::Acquire) == ChannelState::Closing
    }

    #[cfg(test)]
    pub(crate) async fn wait_idle(&self) {
        // The startup poll raises one signal before any bundle arrives; once
        // it completes its cycle and returns the fast path to Open, sends queue
        // in memory without re-waking the poller.
        while self.shared.drain_cycles.load(Ordering::Relaxed) < 1 {
            self.shared.drain_notify.notified().await;
        }
        while self.state() != ChannelState::Open {
            self.shared.state_notify.notified().await;
        }
    }

    /// Offer a bundle with its full per-bundle assignment record; `status`
    /// must name this channel's queue
    /// ([`same_queue`](BundleStatus::same_queue)). See
    /// [`send`](Self::send), which uses the channel's own target status.
    // SendError deliberately carries the bundle so the caller recovers
    // ownership; boxing it to shrink the Err variant would tax every send.
    #[allow(clippy::result_large_err)]
    pub async fn send_to(&self, mut bundle: Bundle, status: BundleStatus) -> Result<(), SendError> {
        debug_assert!(
            status.same_queue(&self.shared.status),
            "send_to status names a different queue"
        );

        // Conditional move into this queue from the sender's snapshot: a
        // duplicate copy of a bundle that has already moved on must lose
        // here, not stomp the live assignment (see the delivery contract)
        if !self.store.swap_status(&mut bundle, &status).await {
            debug!("Bundle already moved on, dropping duplicate send");
            return Ok(());
        }

        self.enqueue(bundle)
    }

    /// Enqueue a bundle whose metadata was already persisted with this
    /// channel's target status (`same_queue`), skipping the conditional
    /// `swap_status` write.
    ///
    /// Returns `Err(SendError(bundle))` only if the channel is closing or
    /// disconnected; a full in-memory buffer spills to storage and notifies
    /// the poller, returning `Ok(())`.
    #[allow(clippy::result_large_err)]
    pub fn enqueue(&self, bundle: Bundle) -> Result<(), SendError> {
        debug_assert!(
            bundle.status.same_queue(&self.shared.status),
            "enqueue bundle status names a different queue"
        );

        // State can change between load and CAS - this is fine, CAS handles races
        let state = self.shared.load_state(Ordering::Acquire);

        match state {
            // Fast path is open, try to send directly to the in-memory channel.
            ChannelState::Open => {
                match self.shared.tx.try_send(bundle) {
                    // Success! The bundle is sent, and we can return immediately.
                    Ok(()) => return Ok(()),

                    Err(TrySendError::Disconnected(b)) => {
                        // Wake up the poller task so it can exit
                        self.shared.notify.notify_one();
                        return Err(SendError(b));
                    }

                    Err(TrySendError::Full(_dropped)) => {
                        // Intentional drop: the bundle's status is already
                        // durably persisted in this queue's target status, so
                        // the poller can recover it via `poll_pending`. See
                        // the module-level delivery contract.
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
                // Signal new work arrived during drain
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

        // Notify the poll_queue task that it has work to do on the slow path.
        self.shared.notify.notify_one();
        Ok(())
    }

    /// Close the channel, preventing further sends.
    /// Cancels the underlying `closeable` channel so the receiver wakes
    /// up and returns `Disconnected` once any buffered bundles have drained.
    pub fn close(&self) {
        self.shared
            .store_state(ChannelState::Closing, Ordering::Release);
        // Cancel the closeable channel — receiver will drain then disconnect.
        self.shared.tx.close();
        self.shared.notify.notify_one();
    }
}

/// How often the poller re-checks a buffer still above the re-open threshold
/// once storage has drained: the consumer's progress raises no notification.
const REOPEN_TICK: Duration = Duration::milliseconds(50);

/// Whether the poller should re-open the fast path, given the number of
/// bundles currently buffered in memory and the channel capacity.
///
/// The fast path re-opens once the buffer has drained to half capacity or
/// less. The bound is inclusive so a `cap == 1` channel — whose half
/// capacity rounds down to 0 — can still re-open when its buffer is empty.
#[inline]
fn should_reopen(buffered: usize, cap: usize) -> bool {
    buffered <= cap / 2
}

impl Store {
    /// Create a hybrid channel with the given target status and memory
    /// capacity. The returned receiver's `recv()` reports `Disconnected`
    /// once the buffer has drained after [`Sender::close`].
    pub fn channel(
        self: &Arc<Self>,
        status: BundleStatus,
        cap: usize,
    ) -> (Sender, hardy_async::closeable::Receiver<Bundle>) {
        let (tx, rx) = hardy_async::closeable::bounded::<Bundle>(cap);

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

        // Signal initial poll to pick up any pre-existing bundles in storage
        shared.notify.notify_one();

        (
            Sender {
                store: self.clone(),
                shared,
            },
            rx,
        )
    }

    /// Background poller: drains storage into memory channel when congested.
    async fn poll_queue(self: Arc<Self>, shared: Arc<Shared>, cap: usize) {
        let cancel = self.tasks.cancel_token().clone();

        // Wait for the initial signal, or bail if the store is shutting down.
        // The poller is spawned on the store task pool, so it must honour that
        // pool's cancellation — otherwise store.shutdown() (which awaits every
        // task) would hang on an idle poller waiting on `notify`.
        select_biased! {
            _ = shared.notify.notified().fuse() => {}
            _ = cancel.cancelled().fuse() => return,
        }

        loop {
            // Transition to Draining from any state except Closing.
            // CAS loop: load current, bail if Closing, otherwise try to write Draining.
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

            // Drain storage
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

            // Re-open the fast path once the buffer has drained to half
            // capacity or less. The consumer's progress raises no
            // notification, so while the buffer sits above the threshold
            // the check must repeat on a short tick; parking on `notify`
            // alone would leave the fast path closed until the next send.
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
                // Congested, or new work arrived while the buffer drained:
                // loop again without waiting.
                continue;
            }

            // Wait for new work, or bail if the store is shutting down.
            select_biased! {
                _ = shared.notify.notified().fuse() => {}
                _ = cancel.cancelled().fuse() => return,
            }
        }
    }

    async fn poll_once(self: &Arc<Self>, shared: &Arc<Shared>, cap: usize) -> Result<bool, ()> {
        let (stream, inner_rx) = hardy_async::channel::bounded::<Bundle>(cap);
        let shared_cloned = shared.clone();
        let cancel = self.tasks.cancel_token().clone();

        let h = hardy_async::spawn!(self.tasks, "poll_pending_once", async move {
            let mut pushed_one = false;
            while let Ok(bundle) = inner_rx.recv().await {
                // Just do some checks. Queue-identity match: a recovered
                // bundle's record may carry per-bundle payload the channel's
                // target status cannot name.
                if !bundle.has_expired() && bundle.status.same_queue(&shared_cloned.status) {
                    // Send into queue. A closeable send already parked on a full
                    // buffer is not woken by the channel's own close(), so race it
                    // against pool shutdown — otherwise store.shutdown() (which
                    // awaits this task) would hang. The dropped bundle stays
                    // persisted and is recovered on restart.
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
        // Drop the stream so the consumer task sees disconnect and exits.
        drop(stream);

        h.await.trace_expect("Failed to join task")
    }
}

#[cfg(test)]
mod tests {
    use hashbrown::HashSet;

    use super::*;
    use crate::{
        bundle::tests::{test_bundle, test_expired_bundle},
        storage::{BundleMemStorage, MetadataMemStorage},
    };

    fn make_store() -> Arc<Store> {
        Arc::new(Store::new(
            core::num::NonZeroUsize::new(16).unwrap(),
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

    // The channel key's adjacency is a placeholder, exactly as the peer
    // queues configure it.
    const STATUS: BundleStatus = BundleStatus::ForwardPending {
        peer: 1,
        queue: 0,
        next_hop: hardy_bpv7::eid::Eid::Null,
    };

    // The delivery contract requires the bundle to already exist in metadata
    // storage before it is offered to the channel; insert it with the
    // caller-side snapshot status, as every production sender does.
    #[allow(clippy::result_large_err)] // mirrors Sender::send's signature
    async fn send(tx: &Sender, bundle: Bundle) -> Result<(), SendError> {
        tx.store.insert_metadata(&bundle).await;
        tx.send(bundle).await
    }

    // Await the channel reaching `target`, synchronized on the state
    // machine's transition signal; the timeout only bounds a regression.
    // `notify_one` stores a permit, so a transition landing between the
    // state check and the await is never lost.
    async fn wait_for_state(tx: &Sender, target: ChannelState) {
        tokio::time::timeout(tokio::time::Duration::from_secs(30), async {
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

    // Await the poller completing `n` drain cycles, synchronized on its
    // signal; the timeout only bounds a regression.
    async fn wait_for_drain_cycles(tx: &Sender, n: usize) {
        tokio::time::timeout(tokio::time::Duration::from_secs(30), async {
            while tx.shared.drain_cycles.load(Ordering::Relaxed) < n {
                tx.shared.drain_notify.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for drain cycle {n}"))
    }

    // A drain cycle can end with the buffer above half capacity: storage has
    // nothing left to deliver, but the buffer still holds bundles the consumer
    // has not taken. The consumer draining them raises no notification and no
    // further send arrives, yet the fast path must re-open.
    #[tokio::test(start_paused = true)]
    async fn the_fast_path_reopens_once_the_consumer_drains() {
        let store = make_store();
        let cap = 4;
        let (tx, rx) = store.channel(STATUS, cap);
        // The poller's initial cycle, over empty storage.
        wait_for_drain_cycles(&tx, 1).await;

        // Fill the buffer, then tombstone its bundles: they are the
        // consumer's now, and storage holds nothing to re-deliver.
        for i in 1..=cap as u32 {
            let bundle = make_bundle(i);
            let id = bundle.id().clone();
            send(&tx, bundle).await.unwrap();
            store.tombstone_metadata(&id).await;
        }
        // Overflow with a bundle already expired, which the poller filters
        // out: the send moves the channel to Draining and wakes the poller,
        // whose drain cycle then delivers nothing and ends with the buffer
        // full.
        send(&tx, make_expired_bundle(cap as u32 + 1))
            .await
            .unwrap();
        assert_eq!(tx.state(), ChannelState::Draining);
        wait_for_drain_cycles(&tx, 2).await;
        assert_eq!(rx.len(), cap, "the drain cycle ended with the buffer full");

        // The consumer drains the buffer; no further send arrives.
        for _ in 0..cap {
            rx.recv().await.expect("a buffered bundle");
        }
        wait_for_state(&tx, ChannelState::Open).await;

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // The fast path must re-open after draining even for tiny capacities.
    #[test]
    fn reopen_threshold_handles_small_caps() {
        // cap=1: half capacity rounds down to 0, so the fast path re-opens
        // only when the buffer is empty.
        assert!(should_reopen(0, 1));
        assert!(!should_reopen(1, 1));
        // cap=2: re-open at or below one buffered bundle.
        assert!(should_reopen(1, 2));
        assert!(!should_reopen(2, 2));
        // Larger caps re-open at half capacity.
        assert!(should_reopen(8, 16));
        assert!(!should_reopen(9, 16));
    }

    // Fill the memory channel beyond capacity to trigger Draining state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_fast_path_saturation() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);

        // Wait for the poller's initial cycle to complete
        wait_for_state(&tx, ChannelState::Open).await;

        // Fill channel to capacity
        send(&tx, make_bundle(1)).await.unwrap();
        send(&tx, make_bundle(2)).await.unwrap();

        // Channel is full — next send triggers Draining
        send(&tx, make_bundle(3)).await.unwrap();

        let state = tx.state();
        assert!(
            state == ChannelState::Draining || state == ChannelState::Congested,
            "Should be Draining or Congested after overflow, got {state:?}"
        );

        // close() is sync and non-blocking (it only cancels the cancel_token),
        // so the receiver-then-sender ordering no longer matters for
        // correctness — but it mirrors how producers and consumers actually
        // wind down in production.
        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // Send while Draining triggers Congested state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_congestion_signal() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);

        // Wait for poller's initial cycle
        wait_for_state(&tx, ChannelState::Open).await;

        // Fill + overflow to enter Draining
        send(&tx, make_bundle(1)).await.unwrap();
        send(&tx, make_bundle(2)).await.unwrap();
        send(&tx, make_bundle(3)).await.unwrap();

        // Another send while Draining should push to Congested
        send(&tx, make_bundle(4)).await.unwrap();

        let state = tx.state();
        assert!(
            state == ChannelState::Draining || state == ChannelState::Congested,
            "Should be Draining or Congested, got {state:?}"
        );

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // After draining completes and channel is <50% full, fast path re-opens.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_hysteresis_recovery() {
        let store = make_store();
        // Large cap so hysteresis threshold (cap/2=8) is easily cleared
        // after draining 5 bundles + duplicates.
        let cap = 16;
        let (tx, rx) = store.channel(STATUS, cap);

        // Wait for the poller's initial cycle before overflowing the buffer.
        wait_for_state(&tx, ChannelState::Open).await;

        // Now send enough to overflow: one more than the buffer holds.
        let bundles = cap + 1;
        for i in 1..=bundles as u32 {
            send(&tx, make_bundle(i)).await.unwrap();
        }

        // Drain until every unique bundle has been delivered and
        // tombstoned; each recv is event-driven, the timeout only bounds a
        // regression.
        let mut seen = HashSet::new();
        while seen.len() < bundles {
            let b = tokio::time::timeout(tokio::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("Timed out waiting for a bundle delivery")
                .expect("Channel closed mid-drain");
            store.tombstone_metadata(b.id()).await;
            seen.insert(b.id().clone());
        }
        assert_eq!(
            seen.len(),
            bundles,
            "Should have seen all {bundles} bundles"
        );

        // The poller re-opens once metadata is empty and the buffer is
        // below half capacity; duplicate deliveries may still be in
        // flight, so keep draining them while awaiting the transition.
        // The timeout only bounds a regression.
        tokio::time::timeout(tokio::time::Duration::from_secs(30), async {
            loop {
                let notified = tx.shared.state_notify.notified();
                if tx.state() == ChannelState::Open {
                    break;
                }
                tokio::select! {
                    _ = notified => {}
                    r = rx.recv() => {
                        // The sender stays alive until after this loop, so a
                        // recv error means the channel died mid-test; fail
                        // immediately rather than spinning on a ready Err arm
                        // until the outer timeout.
                        let b = r.expect("Channel disconnected while awaiting re-open");
                        store.tombstone_metadata(b.id()).await;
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

    // Expired bundles should be filtered out during poll_once and not delivered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_lazy_expiry() {
        let store = make_store();
        let cap = 4; // Large enough that poller doesn't block
        let (tx, rx) = store.channel(STATUS, cap);

        // Send a valid bundle and an expired one
        send(&tx, make_bundle(1)).await.unwrap();
        send(&tx, make_expired_bundle(2)).await.unwrap();

        // The valid bundle should arrive on the fast path
        let received = rx.recv().await;
        assert!(received.is_ok(), "Valid bundle should be received");

        // The expired bundle was also sent on the fast path (expiry filtering
        // only happens in poll_once for the slow path). On the fast path,
        // expired bundles still arrive — the dispatcher handles expiry later.
        // This test verifies the bundle at least doesn't crash the channel.

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // Sends should fail with SendError after close.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_close_safety() {
        let store = make_store();
        let cap = 4;
        let (tx, _rx) = store.channel(STATUS, cap);

        // Let poller complete its initial cycle
        wait_for_state(&tx, ChannelState::Open).await;

        tx.close();

        // `close()` sets Closing synchronously, and the poller never moves the
        // state out of Closing, so the assertion needs no wait.
        assert_eq!(tx.state(), ChannelState::Closing);

        let result = send(&tx, make_bundle(1)).await;
        assert!(result.is_err(), "Send after close should fail");

        store.shutdown().await;
    }

    // Bundles that overflow the fast path should eventually arrive via the poller.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_drop_to_storage_integrity() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);

        // Send 3 bundles — 2 fit in channel, 3rd overflows to storage
        send(&tx, make_bundle(1)).await.unwrap();
        send(&tx, make_bundle(2)).await.unwrap();
        send(&tx, make_bundle(3)).await.unwrap();

        // Receive all 3, tombstoning each to prevent re-delivery.
        let mut seen = HashSet::new();
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
        while seen.len() < 3 {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(b)) => {
                    store.tombstone_metadata(b.id()).await;
                    seen.insert(b.id().clone());
                }
                _ => break,
            }
        }

        assert_eq!(
            seen.len(),
            3,
            "All 3 bundles (including overflow) should arrive"
        );

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // All sent bundles should arrive when the consumer tombstones them promptly.
    // The channel may re-deliver fast-path bundles via the poller (at-least-once),
    // but tombstoning prevents repeated re-delivery.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_hybrid_duplication() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);

        let total = 4u32;
        for i in 1..=total {
            send(&tx, make_bundle(i)).await.unwrap();
        }

        // Consume bundles and tombstone each so the poller won't re-send.
        let mut seen = HashSet::new();
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
        while seen.len() < total as usize {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(b)) => {
                    store.tombstone_metadata(b.id()).await;
                    seen.insert(b.id().clone());
                }
                _ => break,
            }
        }

        assert_eq!(
            seen.len(),
            total as usize,
            "All {total} bundles should arrive"
        );

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // Bundles sent in sequence should all arrive, preserving the set.
    // Strict FIFO is guaranteed on the fast path (in-memory channel) and by received_at
    // ordering on the slow path, but the concurrent poller makes strict
    // ordering non-deterministic across paths in a test environment.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_ordering_preservation() {
        let store = make_store();
        let cap = 4;
        let (tx, rx) = store.channel(STATUS, cap);

        let src1: hardy_bpv7::eid::Eid = "ipn:0.1.1".parse().unwrap();
        let src2: hardy_bpv7::eid::Eid = "ipn:0.2.1".parse().unwrap();

        send(&tx, make_bundle(1)).await.unwrap();
        send(&tx, make_bundle(2)).await.unwrap();

        // Collect unique bundles until we've seen both
        let mut seen = HashSet::new();
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
        while seen.len() < 2 {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(b)) => {
                    store.tombstone_metadata(b.id()).await;
                    seen.insert(b.id().source.clone());
                }
                _ => break,
            }
        }

        assert!(seen.contains(&src1), "Bundle 1 should arrive");
        assert!(seen.contains(&src2), "Bundle 2 should arrive");

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // Bundles with mismatched status should be filtered during poll_once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_status_consistency() {
        let store = make_store();
        let cap = 2;
        let (tx, rx) = store.channel(STATUS, cap);

        // Send a bundle — this updates its status to ForwardPending{peer:1}
        send(&tx, make_bundle(1)).await.unwrap();

        // The bundle should arrive normally; verify it has the correct status
        let b = rx.recv().await.unwrap();
        assert_eq!(b.status, STATUS);

        drop(rx);
        tx.close();
        store.shutdown().await;
    }

    // After closing, the receiver should eventually see Disconnected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_zombie_task_leak() {
        let store = make_store();
        let cap = 4;
        let (tx, rx) = store.channel(STATUS, cap);

        send(&tx, make_bundle(1)).await.unwrap();
        tx.close();

        // Drain until we see Disconnected or timeout
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
        let mut got_disconnected = false;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(_)) => continue, // data bundle, keep draining
                Ok(Err(_)) => {
                    got_disconnected = true;
                    break;
                }
                Err(_) => break, // timeout
            }
        }

        assert!(got_disconnected, "Should receive Disconnected after close");

        drop(rx);
        store.shutdown().await;
    }
}
