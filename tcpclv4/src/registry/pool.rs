use std::{
    collections::HashMap,
    net::SocketAddr,
    slice::from_ref,
    sync::{Arc, Mutex},
};

use hardy_bpa::{
    Bytes,
    cla::{ClaAddress, Sink, TransferOutcome},
};
use hardy_bpv7::eid::NodeId;
use rand::seq::IteratorRandom as _;
use tokio::{sync::oneshot, task::yield_now};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, warn};

use crate::registry::{OnBusy, Origin, SessionHandle, SessionTx};

pub(super) struct SessionPoolInner {
    pub(super) active: HashMap<SocketAddr, SessionTx>,
    pub(super) idle: Vec<SessionHandle>,
    /// True once a dialled session has joined the pool.
    pub(super) dialable: bool,
    /// The first node ID a session in the pool announced.
    ///
    /// A later session naming another node joins the pool without an adjacency
    /// of its own.
    pub(super) node: Option<NodeId>,
    /// Changed only under the registry's membership lock.
    pub(super) advertised: bool,
}

pub(super) struct SessionPool {
    pub(super) inner: Mutex<SessionPoolInner>,
    pub(super) sink: Arc<dyn Sink>,
    pub(super) max_idle: usize,
    pub(super) remote_addr: ClaAddress,
}

impl SessionPool {
    pub(super) fn new(
        session: SessionHandle,
        origin: Origin,
        sink: Arc<dyn Sink>,
        remote_addr: SocketAddr,
        max_idle: usize,
    ) -> Self {
        metrics::gauge!("tcpclv4.pool.idle").increment(1.0);
        Self {
            inner: Mutex::new(SessionPoolInner {
                active: HashMap::new(),
                idle: vec![session],
                dialable: origin == Origin::Dialled,
                node: None,
                advertised: false,
            }),
            sink,
            max_idle,
            remote_addr: ClaAddress::Tcp(remote_addr),
        }
    }

    pub(super) fn idle_count(&self) -> usize {
        self.inner
            .lock()
            .trace_expect("Failed to lock mutex")
            .idle
            .len()
    }

    pub(super) fn add(&self, session: SessionHandle, origin: Origin) {
        let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
        inner.idle.push(session);
        inner.dialable |= origin == Origin::Dialled;
        metrics::gauge!("tcpclv4.pool.idle").increment(1.0);
    }

    pub(super) fn name_node(&self, node_id: Option<NodeId>) -> Option<NodeId> {
        let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
        match (&inner.node, node_id) {
            (None, node_id) => inner.node = node_id,
            (Some(node), Some(node_id)) if *node != node_id => {
                warn!(
                    "A session at {} names {node_id}, but its pool's adjacency names {node}",
                    self.remote_addr
                );
            }
            _ => {}
        }
        inner.node.clone()
    }

    /// The pool's node, whether it can be dialled, and whether the BPA holds
    /// its adjacency.
    pub(super) fn adjacency(&self) -> (Option<NodeId>, bool, bool) {
        let inner = self.inner.lock().trace_expect("Failed to lock mutex");
        (inner.node.clone(), inner.dialable, inner.advertised)
    }

    /// Returns `true` if the BPA added the adjacency.
    ///
    /// A refusal or an error leaves the pool not advertised. Called under the
    /// registry's membership lock.
    #[cfg_attr(feature = "instrument", instrument(skip(self), fields(addr = %self.remote_addr)))]
    pub(super) async fn advertise(&self, node: &NodeId) -> bool {
        let held = match self
            .sink
            .add_peer(self.remote_addr.clone(), from_ref(node))
            .await
        {
            Ok(true) => true,
            Ok(false) => {
                warn!(
                    "The BPA refused the adjacency for {node} at {}",
                    self.remote_addr
                );
                false
            }
            Err(e) => {
                warn!(
                    "Failed to add the adjacency for {node} at {}: {e}",
                    self.remote_addr
                );
                false
            }
        };
        self.inner
            .lock()
            .trace_expect("Failed to lock mutex")
            .advertised = held;
        held
    }

    /// The pool counts as advertised until the BPA has answered.
    ///
    /// A withdrawal that fails for a pool still in the registry is tried again
    /// at the node's next membership change; a departing pool gets no second
    /// attempt, as with both production sinks its withdrawal fails only once
    /// the CLA's registration is gone. Called under the membership lock.
    #[cfg_attr(feature = "instrument", instrument(skip(self), fields(addr = %self.remote_addr)))]
    pub(super) async fn withdraw(&self, node: &NodeId) {
        let withdrawn = match self.sink.remove_peer(&self.remote_addr).await {
            Ok(true) => true,
            Ok(false) => {
                debug!(
                    "The BPA held no adjacency for {node} at {} to withdraw",
                    self.remote_addr
                );
                true
            }
            Err(e) => {
                warn!(
                    "Failed to withdraw the adjacency for {node} at {}: {e}",
                    self.remote_addr
                );
                false
            }
        };
        self.inner
            .lock()
            .trace_expect("Failed to lock mutex")
            .advertised = !withdrawn;
    }

    /// Returns `true` if the pool is now empty.
    pub(super) fn remove(&self, local_addr: &SocketAddr) -> bool {
        let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
        inner.active.remove(local_addr);
        let before = inner.idle.len();
        inner.idle.retain(|c| &c.local_addr != local_addr);
        let count = before - inner.idle.len();
        if count > 0 {
            metrics::gauge!("tcpclv4.pool.idle").decrement(count as f64);
        }
        inner.active.is_empty() && inner.idle.is_empty()
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle)))]
    pub(super) async fn try_send(
        &self,
        bundle: Bytes,
        on_busy: OnBusy,
    ) -> Result<TransferOutcome, Bytes> {
        // The pool can change at every await, so the search repeats; the cap
        // stops a peer whose sessions accept and then fail from wedging the
        // forward.
        const MAX_RETRIES: usize = 3;
        let mut retries = 0;
        loop {
            while let Some(session) = {
                let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
                let session = inner.idle.pop();
                if let Some(session) = &session {
                    inner.active.insert(session.local_addr, session.tx.clone());
                    metrics::gauge!("tcpclv4.pool.idle").decrement(1.0);
                    metrics::counter!("tcpclv4.pool.reused").increment(1);
                }
                session
            } {
                let (tx, rx) = oneshot::channel();
                if session.tx.send((bundle.clone(), tx)).await.is_ok() {
                    if let Ok(r) = rx.await {
                        let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
                        inner.active.remove(&session.local_addr);
                        if inner.idle.len() + inner.active.len() < self.max_idle {
                            inner.idle.push(session);
                            metrics::gauge!("tcpclv4.pool.idle").increment(1.0);
                        }
                        return Ok(r);
                    }
                    debug!("Session failed to transfer bundle");
                }

                self.inner
                    .lock()
                    .trace_expect("Failed to lock mutex")
                    .active
                    .remove(&session.local_addr);
            }

            // Concurrent forwards may overshoot the bound; the idle-return
            // check sheds the excess.
            if on_busy == OnBusy::Dial && {
                let inner = self.inner.lock().trace_expect("Failed to lock mutex");
                inner.dialable
                    && (self.max_idle == 0 || inner.active.len() + inner.idle.len() < self.max_idle)
            } {
                return Err(bundle);
            }

            while let Some((local_addr, conn_tx)) = {
                self.inner
                    .lock()
                    .trace_expect("Failed to lock mutex")
                    .active
                    .iter()
                    .choose(&mut rand::rng())
                    .map(|(l, c)| (*l, c.clone()))
            } {
                let (tx, rx) = oneshot::channel();
                if conn_tx.send((bundle.clone(), tx)).await.is_ok() {
                    if let Ok(r) = rx.await {
                        return Ok(r);
                    }
                    debug!("Session failed to transfer bundle");
                }

                self.inner
                    .lock()
                    .trace_expect("Failed to lock mutex")
                    .active
                    .remove(&local_addr);
            }

            retries += 1;
            if retries >= MAX_RETRIES {
                return Err(bundle);
            }
            // Lets a session returning to idle reach the pool before the next
            // pass.
            yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::{Duration, timeout};

    use super::*;
    use crate::{
        registry::tests::{addr, handle, make_busy, serve_completed},
        session::tests::MockSink,
    };

    #[tokio::test]
    async fn dials_when_under_capacity_and_all_sessions_busy() {
        let (handle, _rx) = handle(1);
        let pool = SessionPool::new(
            handle,
            Origin::Dialled,
            Arc::new(MockSink::new(false, None)),
            addr(4556),
            6,
        );
        make_busy(&pool);

        // The timeout only bounds a regression.
        let r = timeout(
            Duration::from_secs(5),
            pool.try_send(Bytes::from_static(b"bundle"), OnBusy::Dial),
        )
        .await
        .expect("try_send queued on a busy session instead of signalling a dial");
        assert_eq!(r, Err(Bytes::from_static(b"bundle")));
    }

    // An inclusive comparison would keep signalling dials past the bound.
    #[tokio::test]
    async fn queues_on_busy_session_at_capacity() {
        let (first, rx1) = handle(1);
        let (second, rx2) = handle(2);
        serve_completed(rx1);
        serve_completed(rx2);

        let pool = SessionPool::new(
            first,
            Origin::Dialled,
            Arc::new(MockSink::new(false, None)),
            addr(4556),
            2,
        );
        make_busy(&pool);
        pool.inner
            .lock()
            .unwrap()
            .active
            .insert(second.local_addr, second.tx);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn queues_on_busy_session_over_capacity() {
        let (first, rx1) = handle(1);
        let (second, rx2) = handle(2);
        serve_completed(rx1);
        serve_completed(rx2);

        // Two busy sessions against a `max_idle` of 1: over capacity.
        let pool = SessionPool::new(
            first,
            Origin::Dialled,
            Arc::new(MockSink::new(false, None)),
            addr(4556),
            1,
        );
        make_busy(&pool);
        pool.inner
            .lock()
            .unwrap()
            .active
            .insert(second.local_addr, second.tx);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn excess_session_is_shed_on_return() {
        let (first, rx1) = handle(1);
        let (second, _rx2) = handle(2);
        serve_completed(rx1);

        let pool = SessionPool::new(
            first,
            Origin::Dialled,
            Arc::new(MockSink::new(false, None)),
            addr(4556),
            1,
        );
        pool.inner
            .lock()
            .unwrap()
            .active
            .insert(second.local_addr, second.tx);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));

        let inner = pool.inner.lock().unwrap();
        assert!(
            inner.idle.is_empty(),
            "the excess session must be shed, not returned to idle"
        );
        assert_eq!(inner.active.len(), 1);
    }

    #[tokio::test]
    async fn try_send_gives_up_after_bounded_retries() {
        let (handle, _rx) = handle(1);
        let pool = SessionPool::new(
            handle,
            Origin::Dialled,
            Arc::new(MockSink::new(false, None)),
            addr(4556),
            6,
        );
        pool.inner.lock().unwrap().idle.clear();

        // The timeout only bounds a regression.
        let r = timeout(
            Duration::from_secs(5),
            pool.try_send(Bytes::from_static(b"bundle"), OnBusy::Queue),
        )
        .await
        .expect("try_send must give up after bounded retries");
        assert_eq!(r, Err(Bytes::from_static(b"bundle")));
    }

    #[tokio::test]
    async fn no_dial_forward_queues_on_busy_session() {
        let (handle, rx) = handle(1);
        serve_completed(rx);

        let pool = SessionPool::new(
            handle,
            Origin::Dialled,
            Arc::new(MockSink::new(false, None)),
            addr(4556),
            6,
        );
        make_busy(&pool);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Queue)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn busy_pool_of_accepted_sessions_queues_instead_of_dialling() {
        let (handle, rx) = handle(1);
        serve_completed(rx);

        let pool = SessionPool::new(
            handle,
            Origin::Accepted,
            Arc::new(MockSink::new(false, None)),
            addr(50000),
            6,
        );
        make_busy(&pool);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn dialled_session_makes_its_pool_dialable() {
        let (first, _rx1) = handle(1);
        let (second, _rx2) = handle(2);
        let pool = SessionPool::new(
            first,
            Origin::Accepted,
            Arc::new(MockSink::new(false, None)),
            addr(4556),
            6,
        );
        pool.add(second, Origin::Dialled);
        make_busy(&pool);
        make_busy(&pool);

        // The timeout only bounds a regression.
        let r = timeout(
            Duration::from_secs(5),
            pool.try_send(Bytes::from_static(b"bundle"), OnBusy::Dial),
        )
        .await
        .expect("try_send queued on a busy session instead of signalling a dial");
        assert_eq!(r, Err(Bytes::from_static(b"bundle")));
    }
}
