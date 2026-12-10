use core::mem::take;

use time::{Duration, OffsetDateTime};

use crate::HashMap;

/// The time after a node's last adjacency goes down within which its return
/// is a quick return.
///
/// The second quick return in a row starts a reconnect loop.
pub(crate) const RECONNECT_WINDOW: Duration = Duration::seconds(30);

/// The level at which a change of a peer's adjacency is logged.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Info,
    /// The node is in a reconnect loop.
    ///
    /// The epoch identifies the reconnect that [`PeerChurn::settle`] ends the
    /// loop on.
    Debug(u64),
}

/// The adjacencies of each peer node, used to log a node that reconnects in a
/// loop at info once and then at debug until it stays up (L22).
#[derive(Default)]
pub(crate) struct PeerChurn {
    nodes: HashMap<String, Churn>,
}

#[derive(Default)]
struct Churn {
    adjacencies: u32,
    down_at: Option<OffsetDateTime>,
    /// The number of quick returns in a row.
    returns: u32,
    /// The node is in a reconnect loop, and its changes are logged at debug.
    quiet: bool,
    reconnects: u32,
    /// The number of the latest reconnect in the loop.
    epoch: u64,
}

impl PeerChurn {
    pub(crate) fn add(&mut self, node: &str, now: OffsetDateTime) -> Level {
        self.nodes.retain(|_, churn| {
            churn.adjacencies > 0
                || churn.quiet
                || churn.down_at.is_some_and(|at| now - at < RECONNECT_WINDOW)
        });
        let churn = self.nodes.entry(node.to_string()).or_default();
        let quick_return =
            churn.adjacencies == 0 && churn.down_at.is_some_and(|at| now - at < RECONNECT_WINDOW);
        churn.adjacencies += 1;
        if !quick_return {
            churn.returns = 0;
        } else {
            churn.returns += 1;
            if churn.returns > 1 {
                churn.quiet = true;
                churn.reconnects += 1;
                churn.epoch += 1;
            }
        }
        churn.level()
    }

    pub(crate) fn remove(&mut self, node: &str, now: OffsetDateTime) -> Level {
        let Some(churn) = self.nodes.get_mut(node) else {
            return Level::Info;
        };
        churn.adjacencies = churn.adjacencies.saturating_sub(1);
        if churn.adjacencies == 0 {
            churn.down_at = Some(now);
        }
        churn.level()
    }

    /// Ends the reconnect loop of `node` if its reconnect `epoch` still has an
    /// adjacency.
    ///
    /// Returns the number of reconnects in the loop, or `None` if the loop has
    /// had a later reconnect, has no adjacency, or has already ended.
    pub(crate) fn settle(&mut self, node: &str, epoch: u64) -> Option<u32> {
        let churn = self.nodes.get_mut(node)?;
        if !churn.quiet || churn.epoch != epoch || churn.adjacencies == 0 {
            return None;
        }
        churn.quiet = false;
        churn.returns = 0;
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

    const NODE: &str = "ipn:2.0";

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + Duration::seconds(seconds)
    }

    #[test]
    fn a_peer_that_returns_after_the_window_is_logged_at_info() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.add(NODE, at(0)), Level::Info);
        assert_eq!(churn.remove(NODE, at(1)), Level::Info);
        assert_eq!(churn.add(NODE, at(2)), Level::Info);
        assert_eq!(churn.remove(NODE, at(3)), Level::Info);
        assert_eq!(churn.add(NODE, at(33)), Level::Info);
    }

    #[test]
    fn a_peer_restarted_once_is_logged_at_info() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.add(NODE, at(0)), Level::Info);
        assert_eq!(churn.remove(NODE, at(1)), Level::Info);
        assert_eq!(churn.add(NODE, at(5)), Level::Info);
    }

    #[test]
    fn a_reconnect_loop_is_logged_at_debug_from_its_second_return() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.add(NODE, at(0)), Level::Info);
        assert_eq!(churn.remove(NODE, at(1)), Level::Info);
        assert_eq!(churn.add(NODE, at(2)), Level::Info);
        assert_eq!(churn.remove(NODE, at(3)), Level::Info);
        assert_eq!(churn.add(NODE, at(4)), Level::Debug(1));
        assert_eq!(churn.remove(NODE, at(5)), Level::Debug(1));
        assert_eq!(churn.add(NODE, at(6)), Level::Debug(2));
    }

    #[test]
    fn settle_ends_the_loop_with_its_reconnect_count() {
        let mut churn = PeerChurn::default();
        churn.add(NODE, at(0));
        churn.remove(NODE, at(1));
        churn.add(NODE, at(2));
        churn.remove(NODE, at(3));
        churn.add(NODE, at(4));
        churn.remove(NODE, at(5));
        let Level::Debug(epoch) = churn.add(NODE, at(6)) else {
            panic!("the second quick return is not logged at debug");
        };
        assert_eq!(churn.settle(NODE, epoch), Some(2));
        assert_eq!(churn.remove(NODE, at(40)), Level::Info);
        assert_eq!(churn.add(NODE, at(41)), Level::Info);
    }

    #[test]
    fn settle_ignores_a_reconnect_that_went_down_again() {
        let mut churn = PeerChurn::default();
        churn.add(NODE, at(0));
        churn.remove(NODE, at(1));
        churn.add(NODE, at(2));
        churn.remove(NODE, at(3));
        let Level::Debug(epoch) = churn.add(NODE, at(4)) else {
            panic!("the second quick return is not logged at debug");
        };
        churn.remove(NODE, at(5));
        assert_eq!(churn.settle(NODE, epoch), None);
        churn.add(NODE, at(6));
        assert_eq!(churn.settle(NODE, epoch), None);
    }

    #[test]
    fn a_second_adjacency_to_a_node_that_is_up_is_logged_at_info() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.add(NODE, at(0)), Level::Info);
        assert_eq!(churn.remove(NODE, at(1)), Level::Info);
        assert_eq!(churn.add(NODE, at(2)), Level::Info);
        assert_eq!(churn.add(NODE, at(3)), Level::Info);
        assert_eq!(churn.remove(NODE, at(4)), Level::Info);
    }
}
