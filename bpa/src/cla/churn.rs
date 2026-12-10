use core::mem::take;

use time::{Duration, OffsetDateTime};

use crate::HashMap;

/// The time after a peer's previous return within which its next return is
/// part of a reconnect loop.
pub(crate) const RECONNECT_WINDOW: Duration = Duration::seconds(30);

/// The level at which a change of a peer's adjacency is logged.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Info,
    /// The peer is in a reconnect loop.
    ///
    /// The epoch identifies the reconnect that [`PeerChurn::settle`] ends the
    /// loop on.
    Debug(u64),
}

/// The adjacencies of each peer, used to log a peer that reconnects in a loop
/// at info once and then at debug until it stays up (L22).
#[derive(Default)]
pub(crate) struct PeerChurn {
    peers: HashMap<String, Churn>,
}

#[derive(Default)]
struct Churn {
    adjacencies: u32,
    /// When the peer last went from no adjacency to one.
    returned_at: Option<OffsetDateTime>,
    /// The peer is in a reconnect loop, and its changes are logged at debug.
    quiet: bool,
    reconnects: u32,
    /// The number of the latest reconnect in the loop.
    epoch: u64,
}

impl PeerChurn {
    pub(crate) fn add(&mut self, peer: &str, now: OffsetDateTime) -> Level {
        self.peers.retain(|_, churn| {
            churn.adjacencies > 0
                || churn
                    .returned_at
                    .is_some_and(|at| now - at < RECONNECT_WINDOW)
        });
        let churn = self.peers.entry(peer.to_string()).or_default();
        churn.adjacencies += 1;
        if churn.adjacencies > 1 {
            return churn.level();
        }
        let quick_return = churn
            .returned_at
            .is_some_and(|at| now - at < RECONNECT_WINDOW);
        churn.returned_at = Some(now);
        if quick_return {
            churn.quiet = true;
            churn.reconnects += 1;
            churn.epoch += 1;
        }
        churn.level()
    }

    pub(crate) fn remove(&mut self, peer: &str) -> Level {
        let Some(churn) = self.peers.get_mut(peer) else {
            return Level::Info;
        };
        churn.adjacencies = churn.adjacencies.saturating_sub(1);
        churn.level()
    }

    /// Ends the reconnect loop of `peer` if its reconnect `epoch` still has an
    /// adjacency.
    ///
    /// Returns the number of reconnects in the loop, or `None` if the loop has
    /// had a later reconnect, has no adjacency, or has already ended.
    pub(crate) fn settle(&mut self, peer: &str, epoch: u64) -> Option<u32> {
        let churn = self.peers.get_mut(peer)?;
        if !churn.quiet || churn.epoch != epoch || churn.adjacencies == 0 {
            return None;
        }
        churn.quiet = false;
        Some(take(&mut churn.reconnects))
    }
}

impl Churn {
    fn level(&self) -> Level {
        if self.quiet {
            Level::Debug(self.epoch)
        } else {
            Level::Info
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: &str = "tcp-a ipn:2.0";

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + Duration::seconds(seconds)
    }

    #[test]
    fn a_peer_restarted_once_is_logged_at_info() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.add(PEER, at(0)), Level::Info);
        assert_eq!(churn.remove(PEER), Level::Info);
        assert_eq!(churn.add(PEER, at(30)), Level::Info);
    }

    #[test]
    fn a_return_within_the_window_of_the_previous_one_is_logged_at_debug() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER);
        assert_eq!(churn.add(PEER, at(29)), Level::Debug(1));
        assert_eq!(churn.remove(PEER), Level::Debug(1));
        assert_eq!(churn.add(PEER, at(58)), Level::Debug(2));
    }

    #[test]
    fn two_restarts_an_hour_apart_are_each_logged_at_info() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER);
        assert_eq!(churn.add(PEER, at(100)), Level::Info);
        assert_eq!(churn.remove(PEER), Level::Info);
        assert_eq!(churn.add(PEER, at(3700)), Level::Info);
    }

    #[test]
    fn settle_ends_the_loop_with_its_reconnect_count() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER);
        churn.add(PEER, at(10));
        churn.remove(PEER);
        let Level::Debug(epoch) = churn.add(PEER, at(20)) else {
            panic!("a quick return is not logged at debug");
        };
        assert_eq!(churn.settle(PEER, epoch), Some(2));
        assert_eq!(churn.remove(PEER), Level::Info);
    }

    #[test]
    fn settle_ignores_a_reconnect_that_went_down_again() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER);
        let Level::Debug(epoch) = churn.add(PEER, at(10)) else {
            panic!("a quick return is not logged at debug");
        };
        churn.remove(PEER);
        assert_eq!(churn.settle(PEER, epoch), None);
        churn.add(PEER, at(20));
        assert_eq!(churn.settle(PEER, epoch), None);
    }

    #[test]
    fn a_return_after_the_window_ends_a_loop_that_never_settled() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER);
        churn.add(PEER, at(10));
        churn.remove(PEER);
        assert_eq!(churn.add(PEER, at(100)), Level::Info);
    }

    #[test]
    fn a_second_adjacency_to_a_peer_that_is_up_is_logged_at_info() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.add(PEER, at(0)), Level::Info);
        assert_eq!(churn.add(PEER, at(1)), Level::Info);
        assert_eq!(churn.remove(PEER), Level::Info);
    }
}
