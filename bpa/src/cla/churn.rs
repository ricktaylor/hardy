use alloc::{
    collections::VecDeque,
    string::{String, ToString},
};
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
///
/// A peer with no adjacency is kept only until its last return is
/// [`RECONNECT_WINDOW`] old, so that every operation does O(1) amortised work
/// under the registry's spin lock.
#[derive(Default)]
pub(crate) struct PeerChurn {
    peers: HashMap<String, Churn>,
    /// Each return and its peer, oldest first.
    returns: VecDeque<(OffsetDateTime, String)>,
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
        self.expire(now);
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
        let level = churn.level();
        self.returns.push_back((now, peer.to_string()));
        level
    }

    pub(crate) fn remove(&mut self, peer: &str, now: OffsetDateTime) -> Level {
        self.expire(now);
        let Some(churn) = self.peers.get_mut(peer) else {
            return Level::Info;
        };
        churn.adjacencies = churn.adjacencies.saturating_sub(1);
        let level = churn.level();
        // A later return cannot be quick once the last one is a window old.
        if churn.adjacencies == 0
            && churn
                .returned_at
                .is_none_or(|at| now - at >= RECONNECT_WINDOW)
        {
            self.peers.remove(peer);
        }
        level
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

    /// Forgets each peer with no adjacency whose last return is a window old.
    fn expire(&mut self, now: OffsetDateTime) {
        while let Some((at, _)) = self.returns.front()
            && now - *at >= RECONNECT_WINDOW
        {
            let Some((at, peer)) = self.returns.pop_front() else {
                break;
            };
            if self
                .peers
                .get(&peer)
                .is_some_and(|churn| churn.adjacencies == 0 && churn.returned_at == Some(at))
            {
                self.peers.remove(&peer);
            }
        }
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.peers.len()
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
        assert_eq!(churn.remove(PEER, at(20)), Level::Info);
        assert_eq!(churn.add(PEER, at(30)), Level::Info);
    }

    #[test]
    fn a_return_less_than_the_window_after_the_previous_one_is_logged_at_debug() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER, at(10));
        assert_eq!(churn.add(PEER, at(29)), Level::Debug(1));
        assert_eq!(churn.remove(PEER, at(40)), Level::Debug(1));
        assert_eq!(churn.add(PEER, at(58)), Level::Debug(2));
    }

    #[test]
    fn two_restarts_an_hour_apart_are_each_logged_at_info() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER, at(50));
        assert_eq!(churn.add(PEER, at(100)), Level::Info);
        assert_eq!(churn.remove(PEER, at(3600)), Level::Info);
        assert_eq!(churn.add(PEER, at(3700)), Level::Info);
    }

    #[test]
    fn settle_ends_the_loop_with_its_reconnect_count() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER, at(5));
        churn.add(PEER, at(10));
        churn.remove(PEER, at(15));
        let Level::Debug(epoch) = churn.add(PEER, at(20)) else {
            panic!("a quick return is not logged at debug");
        };
        assert_eq!(churn.settle(PEER, epoch), Some(2));
        assert_eq!(churn.remove(PEER, at(60)), Level::Info);
    }

    #[test]
    fn settle_ignores_a_reconnect_that_went_down_again() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER, at(5));
        let Level::Debug(epoch) = churn.add(PEER, at(10)) else {
            panic!("a quick return is not logged at debug");
        };
        churn.remove(PEER, at(15));
        assert_eq!(churn.settle(PEER, epoch), None);
        churn.add(PEER, at(20));
        assert_eq!(churn.settle(PEER, epoch), None);
    }

    #[test]
    fn a_return_after_the_window_ends_a_loop_that_never_settled() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER, at(5));
        churn.add(PEER, at(10));
        churn.remove(PEER, at(15));
        assert_eq!(churn.add(PEER, at(100)), Level::Info);
    }

    #[test]
    fn a_second_adjacency_to_a_peer_that_is_up_is_logged_at_info() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.add(PEER, at(0)), Level::Info);
        assert_eq!(churn.add(PEER, at(1)), Level::Info);
        assert_eq!(churn.remove(PEER, at(2)), Level::Info);
    }

    #[test]
    fn a_peer_removed_a_window_after_its_return_is_forgotten_at_once() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER, at(30));
        assert_eq!(churn.tracked(), 0);
    }

    #[test]
    fn a_peer_removed_within_the_window_is_forgotten_once_its_return_expires() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER, at(10));
        assert_eq!(churn.tracked(), 1);
        churn.add("tcp-a ipn:3.0", at(30));
        assert_eq!(churn.tracked(), 1);
    }

    #[test]
    fn an_expired_return_does_not_forget_a_peer_that_returned_since() {
        let mut churn = PeerChurn::default();
        churn.add(PEER, at(0));
        churn.remove(PEER, at(10));
        churn.add(PEER, at(20));
        churn.remove(PEER, at(25));
        churn.add("tcp-a ipn:3.0", at(30));
        assert_eq!(churn.add(PEER, at(40)), Level::Debug(2));
    }
}
