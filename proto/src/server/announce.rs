//! The rendezvous between a bundle the BPA offers and the call that collects
//! it.
//!
//! The BPA offers a bundle through a trait call (`on_deliver`, `forward`) that
//! borrows the segment stream, and the client collects it through a separate
//! call (`Receive`, `Forward`) that names the bundle by id. [`Announcements`]
//! joins the two: the offering side announces the id, sends the event that
//! offers it and waits; the collecting call presents the id, passes its request
//! stream to the announcer and returns the response stream the announcer
//! writes. See `proto/docs/design.md`, "Announce-and-collect delivery".

use std::collections::{HashMap, hash_map::Entry};

use hardy_async::sync::spin::Mutex;
// `bundle::Id` is written `BundleId` across the workspace (C20).
use hardy_bpv7::bundle::Id as BundleId;
use thiserror::Error;
use tokio::sync::{
    mpsc::{self, OwnedPermit},
    oneshot,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

use crate::{
    chunking::BUFFERED_CHUNKS,
    timeouts::{Stage, Timeouts},
};

/// A permit reserved on a collecting call's response channel for the message
/// the call ends with.
///
/// A client that stops reading fills the channel, and the status that reports
/// it is the message the call then needs. The guard is created with the
/// announcement. Dropped, it ends the call with `ABORTED`: an exchange
/// abandoned before or after the client collected it must not end as a
/// completed transfer. [`disarm`](CollectionGuard::disarm) returns the permit
/// to the caller, which ends the call with a status sent through it or, by
/// dropping it unused, with `OK`.
pub struct CollectionGuard<Rsp>(Option<OwnedPermit<Result<Rsp, Status>>>);

impl<Rsp> CollectionGuard<Rsp> {
    /// Reserves the permit on `responses_tx`.
    ///
    /// # Panics
    ///
    /// Panics if the channel is full, which a channel nothing has written to
    /// cannot be.
    fn reserve(responses_tx: &mpsc::Sender<Result<Rsp, Status>>) -> Self {
        Self(Some(
            responses_tx
                .clone()
                .try_reserve_owned()
                .expect("a freshly created channel has spare capacity"),
        ))
    }

    /// Consumes the guard and returns the reserved permit, for the caller to
    /// end the call with.
    pub fn disarm(mut self) -> OwnedPermit<Result<Rsp, Status>> {
        self.0
            .take()
            .expect("the permit is only taken by `disarm`, which consumes the guard")
    }
}

impl<Rsp> Drop for CollectionGuard<Rsp> {
    fn drop(&mut self) {
        if let Some(permit) = self.0.take() {
            permit.send(Err(Status::aborted("the bundle was withdrawn")));
        }
    }
}

/// The ends of a collecting call, as the announcer receives them.
pub struct Collection<Rsp, Req> {
    /// The call's request stream, carrying the client's `ack`, result or
    /// `cancel`.
    pub requests: Streaming<Req>,
    /// The sending end of the call's response channel.
    pub responses_tx: mpsc::Sender<Result<Rsp, Status>>,
    /// The permit reserved for the message the call ends with.
    pub guard: CollectionGuard<Rsp>,
}

/// An error from [`Announcements::announce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AnnounceError {
    /// The bundle id is announced and not yet collected.
    #[error("the bundle is already announced")]
    AlreadyAnnounced,
    /// The session ended, or the claim bound elapsed, before the bundle was
    /// collected.
    #[error("the bundle was not collected")]
    Uncollected,
}

/// The ends an announcement holds for the call that collects it.
struct Pending<Rsp, Req> {
    responses_rx: mpsc::Receiver<Result<Rsp, Status>>,
    requests_tx: oneshot::Sender<Streaming<Req>>,
}

/// A session's announced, uncollected bundles.
///
/// An announcement is keyed by bundle id and collected once: the first
/// collection removes it, so a second `Receive` or `Forward` for the bundle
/// finds nothing. A duplicate announcement is refused while the first is
/// pending, and an announcement nobody collects is removed when the
/// announcer's call ends.
pub struct Announcements<Rsp, Req> {
    // The BPA offers one bundle at a time per endpoint or peer, so the map
    // holds a few entries and a spin lock suffices.
    entries: Mutex<HashMap<BundleId, Pending<Rsp, Req>>>,
}

impl<Rsp, Req> Default for Announcements<Rsp, Req> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<Rsp, Req> Announcements<Rsp, Req> {
    /// Announces `bundle_id`, offers it to the client with `offer`, and waits
    /// under the [`Claim`](Stage::Claim) bound of `timeouts` for the call that
    /// collects it.
    ///
    /// The entry is made before `offer` runs, so a client that collects as
    /// soon as it reads the event finds it, and is removed when this future
    /// completes or is dropped. The response channel belongs to the announcer
    /// from the start, so a collecting call that arrives as the entry is
    /// removed is ended with `ABORTED` by the guard.
    ///
    /// # Errors
    ///
    /// Returns [`AnnounceError::AlreadyAnnounced`] if `bundle_id` is announced
    /// and not yet collected, and [`AnnounceError::Uncollected`] if `offer`
    /// fails, the session ends or the claim bound elapses first.
    pub async fn announce(
        &self,
        timeouts: &Timeouts,
        bundle_id: &BundleId,
        offer: impl AsyncFnOnce() -> Result<(), Status>,
    ) -> Result<Collection<Rsp, Req>, AnnounceError> {
        // One permit beyond the chunk depth is reserved for the message the
        // call ends with.
        let (responses_tx, responses_rx) = mpsc::channel(BUFFERED_CHUNKS + 1);
        let (requests_tx, requests_rx) = oneshot::channel();
        match self.entries.lock().entry(bundle_id.clone()) {
            Entry::Occupied(_) => return Err(AnnounceError::AlreadyAnnounced),
            Entry::Vacant(entry) => {
                entry.insert(Pending {
                    responses_rx,
                    requests_tx,
                });
            }
        }
        let guard = CollectionGuard::reserve(&responses_tx);
        let mut withdrawal = Withdrawal {
            announcements: self,
            bundle_id,
            requests_rx,
        };

        // An offer the client never received ends like a claim it never made.
        offer().await.map_err(|_| AnnounceError::Uncollected)?;
        let requests = timeouts
            .bound(Stage::Claim, async {
                (&mut withdrawal.requests_rx)
                    .await
                    .map_err(|_| Status::unavailable("registration closed"))
            })
            .await
            .map_err(|_| AnnounceError::Uncollected)?;

        Ok(Collection {
            requests,
            responses_tx,
            guard,
        })
    }

    /// Collects the announcement for `bundle_id`, passing `requests` to the
    /// announcer, and returns the response stream of the collecting call.
    ///
    /// Returns `None` if `bundle_id` is not announced, was collected already,
    /// or was removed first.
    pub fn collect(
        &self,
        bundle_id: &BundleId,
        requests: Streaming<Req>,
    ) -> Option<ReceiverStream<Result<Rsp, Status>>> {
        let Pending {
            responses_rx,
            requests_tx,
        } = self.take(bundle_id)?;
        requests_tx.send(requests).ok()?;
        Some(ReceiverStream::new(responses_rx))
    }

    /// Removes and returns the entry for `bundle_id`.
    fn take(&self, bundle_id: &BundleId) -> Option<Pending<Rsp, Req>> {
        self.entries.lock().remove(bundle_id)
    }
}

/// Removes an announcement when the future that made it completes or is
/// dropped.
///
/// The entry is made before the client is told of the bundle, so it must be
/// removed even when the BPA drops the wait, and `Drop` is where that runs.
struct Withdrawal<'a, Rsp, Req> {
    announcements: &'a Announcements<Rsp, Req>,
    bundle_id: &'a BundleId,
    requests_rx: oneshot::Receiver<Streaming<Req>>,
}

impl<Rsp, Req> Drop for Withdrawal<'_, Rsp, Req> {
    fn drop(&mut self) {
        let mut entries = self.announcements.entries.lock();
        // Closing `requests_rx` under the lock closes this announcement's
        // `requests_tx`, and only it, so the removal cannot take a later
        // announcement of the same id.
        self.requests_rx.close();
        if entries
            .get(self.bundle_id)
            .is_some_and(|pending| pending.requests_tx.is_closed())
        {
            entries.remove(self.bundle_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use core::{
        future::Future,
        pin::{Pin, pin},
        task::{Context, Waker},
        time::Duration,
    };

    use hardy_async::CancellationToken;
    use hardy_bpv7::creation_timestamp::CreationTimestamp;
    use tonic::Code;

    use super::*;
    use crate::{server::Limits, timeouts::Stage};

    type Table = Announcements<(), ()>;

    fn timeouts() -> Timeouts {
        Timeouts::new(Limits::default(), CancellationToken::new())
    }

    fn bundle_id(n: u32) -> BundleId {
        BundleId {
            source: format!("ipn:{n}.1").parse().unwrap(),
            timestamp: CreationTimestamp::now(),
            fragment_info: None,
        }
    }

    // An offer the client reads at once.
    async fn offer() -> Result<(), Status> {
        Ok(())
    }

    fn is_pending<F: Future>(mut future: Pin<&mut F>) -> bool {
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    }

    #[tokio::test]
    async fn a_collect_is_single_use() {
        let timeouts = timeouts();
        let announcements = Table::default();
        let bundle_id = bundle_id(1);
        let mut announce = pin!(announcements.announce(&timeouts, &bundle_id, offer));
        assert!(
            is_pending(announce.as_mut()),
            "the announcement must wait to be collected"
        );

        assert!(announcements.take(&bundle_id).is_some());
        assert!(
            announcements.take(&bundle_id).is_none(),
            "a collect is single-use"
        );
    }

    #[tokio::test]
    async fn an_abandoned_announcement_releases_its_id() {
        let timeouts = timeouts();
        let announcements = Table::default();
        let bundle_id = bundle_id(1);
        {
            let mut announce = pin!(announcements.announce(&timeouts, &bundle_id, offer));
            assert!(
                is_pending(announce.as_mut()),
                "the announcement must wait to be collected"
            );
        }

        assert!(
            announcements.take(&bundle_id).is_none(),
            "an abandoned announcement must be removed"
        );
        let mut announce = pin!(announcements.announce(&timeouts, &bundle_id, offer));
        assert!(
            is_pending(announce.as_mut()),
            "an abandoned announcement must leave its id free"
        );
        let pending = announcements
            .take(&bundle_id)
            .expect("the id must be announced");
        assert!(
            !pending.requests_tx.is_closed(),
            "a collection must reach the live announcement, not the abandoned one"
        );
    }

    #[tokio::test]
    async fn a_collection_racing_a_withdrawal_is_aborted() {
        let timeouts = timeouts();
        let announcements = Table::default();
        let bundle_id = bundle_id(1);
        // The announcement ends after the collection took the entry and before
        // the collection could use it.
        let mut pending = {
            let mut announce = pin!(announcements.announce(&timeouts, &bundle_id, offer));
            assert!(
                is_pending(announce.as_mut()),
                "the announcement must wait to be collected"
            );

            announcements
                .take(&bundle_id)
                .expect("the id must be announced")
        };

        assert!(
            pending.requests_tx.is_closed(),
            "a withdrawn announcement must not accept a collection"
        );
        let Ok(Err(status)) = pending.responses_rx.try_recv() else {
            panic!("a collection the announcer abandoned must be told so");
        };
        assert_eq!(status.code(), Code::Aborted);
    }

    #[tokio::test]
    async fn a_duplicate_announcement_is_refused() {
        let timeouts = timeouts();
        let announcements = Table::default();
        let bundle_id = bundle_id(1);
        let mut announce = pin!(announcements.announce(&timeouts, &bundle_id, offer));
        assert!(
            is_pending(announce.as_mut()),
            "the announcement must wait to be collected"
        );

        let Err(error) = announcements.announce(&timeouts, &bundle_id, offer).await else {
            panic!("a second announcement under a live id must be refused");
        };
        assert_eq!(error, AnnounceError::AlreadyAnnounced);
        assert!(
            announcements.take(&bundle_id).is_some(),
            "a refused duplicate must not disturb the live entry"
        );
    }

    #[tokio::test]
    async fn an_announcement_the_client_is_never_told_of_is_withdrawn() {
        let timeouts = timeouts();
        let announcements = Table::default();
        let bundle_id = bundle_id(1);

        let Err(error) = announcements
            .announce(&timeouts, &bundle_id, async || {
                Err(Status::unavailable("registration closed"))
            })
            .await
        else {
            panic!("an offer that cannot be sent leaves nobody to collect");
        };
        assert_eq!(error, AnnounceError::Uncollected);
        assert!(
            announcements.take(&bundle_id).is_none(),
            "an announcement the client never received must be removed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_uncollected_announcement_stalls_at_the_claim_stage() {
        let timeouts = Timeouts::new(
            Limits {
                claim: Duration::ZERO,
                ..Limits::default()
            },
            CancellationToken::new(),
        );
        let announcements = Table::default();
        let bundle_id = bundle_id(1);

        let Err(error) = announcements.announce(&timeouts, &bundle_id, offer).await else {
            panic!("an offer nobody collects must end the announcement");
        };
        assert_eq!(error, AnnounceError::Uncollected);
        assert_eq!(
            timeouts.timed_out().await,
            Stage::Claim,
            "the stall must be recorded against the claim stage"
        );
    }
}
