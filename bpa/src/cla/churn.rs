use time::{Duration, OffsetDateTime};

use super::*;

/// How soon after a node's last adjacency goes down its return counts as a
/// quick return; the second quick return in a row is a reconnect loop.
pub(crate) const RECONNECT_WINDOW: Duration = Duration::seconds(30);

/// The level a change of a peer's adjacency is logged at.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Report {
    Info,
    /// Logged at debug while the node reconnects in a loop; the epoch
    /// identifies the reconnect that [`PeerChurn::settle`] confirms.
    Quiet(u64),
}

/// The adjacencies of each peer node, to log a node reconnecting in a loop
/// once at info and then at debug until it stays up (L22).
#[derive(Default)]
pub(crate) struct PeerChurn {
    nodes: HashMap<String, Churn>,
}

#[derive(Default)]
struct Churn {
    adjacencies: u32,
    down_at: Option<OffsetDateTime>,
    // Quick returns in a row; a node restarted once is logged at info.
    returns: u32,
    quiet: bool,
    reconnects: u32,
    epoch: u64,
}

impl PeerChurn {
    pub(crate) fn added(&mut self, node: &str, now: OffsetDateTime) -> Report {
        self.nodes.retain(|_, churn| {
            churn.adjacencies > 0
                || churn.quiet
                || churn.down_at.is_some_and(|at| now - at < RECONNECT_WINDOW)
        });
        let churn = self.nodes.entry(node.to_string()).or_default();
        let returned =
            churn.adjacencies == 0 && churn.down_at.is_some_and(|at| now - at < RECONNECT_WINDOW);
        churn.adjacencies += 1;
        if !returned {
            churn.returns = 0;
        } else {
            churn.returns += 1;
            if churn.returns > 1 {
                churn.quiet = true;
                churn.reconnects += 1;
                churn.epoch += 1;
            }
        }
        if churn.quiet {
            Report::Quiet(churn.epoch)
        } else {
            Report::Info
        }
    }

    pub(crate) fn removed(&mut self, node: &str, now: OffsetDateTime) -> Report {
        let Some(churn) = self.nodes.get_mut(node) else {
            return Report::Info;
        };
        churn.adjacencies = churn.adjacencies.saturating_sub(1);
        if churn.adjacencies == 0 {
            churn.down_at = Some(now);
        }
        if churn.quiet {
            Report::Quiet(churn.epoch)
        } else {
            Report::Info
        }
    }

    /// Ends a reconnect loop whose last reconnect, `epoch`, is still up,
    /// returning how many reconnects it held.
    pub(crate) fn settle(&mut self, node: &str, epoch: u64) -> Option<u32> {
        let churn = self.nodes.get_mut(node)?;
        if !churn.quiet || churn.epoch != epoch || churn.adjacencies == 0 {
            return None;
        }
        churn.quiet = false;
        churn.returns = 0;
        Some(core::mem::take(&mut churn.reconnects))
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
        assert_eq!(churn.added(NODE, at(0)), Report::Info);
        assert_eq!(churn.removed(NODE, at(5)), Report::Info);
        assert_eq!(churn.added(NODE, at(35)), Report::Info);
    }

    #[test]
    fn a_peer_restarted_once_is_logged_at_info() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.added(NODE, at(0)), Report::Info);
        assert_eq!(churn.removed(NODE, at(1)), Report::Info);
        assert_eq!(churn.added(NODE, at(5)), Report::Info);
    }

    #[test]
    fn a_reconnect_loop_is_logged_at_debug_from_its_second_return() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.added(NODE, at(0)), Report::Info);
        assert_eq!(churn.removed(NODE, at(1)), Report::Info);
        assert_eq!(churn.added(NODE, at(2)), Report::Info);
        assert_eq!(churn.removed(NODE, at(3)), Report::Info);
        assert_eq!(churn.added(NODE, at(4)), Report::Quiet(1));
        assert_eq!(churn.removed(NODE, at(5)), Report::Quiet(1));
        assert_eq!(churn.added(NODE, at(6)), Report::Quiet(2));
    }

    #[test]
    fn settle_ends_the_loop_with_its_reconnect_count() {
        let mut churn = PeerChurn::default();
        churn.added(NODE, at(0));
        churn.removed(NODE, at(1));
        churn.added(NODE, at(2));
        churn.removed(NODE, at(3));
        churn.added(NODE, at(4));
        churn.removed(NODE, at(5));
        let Report::Quiet(epoch) = churn.added(NODE, at(6)) else {
            panic!("the second reconnect is not quiet");
        };
        assert_eq!(churn.settle(NODE, epoch), Some(2));
        assert_eq!(churn.removed(NODE, at(40)), Report::Info);
        assert_eq!(churn.added(NODE, at(41)), Report::Info);
    }

    #[test]
    fn settle_ignores_a_reconnect_that_went_down_again() {
        let mut churn = PeerChurn::default();
        churn.added(NODE, at(0));
        churn.removed(NODE, at(1));
        churn.added(NODE, at(2));
        churn.removed(NODE, at(3));
        let Report::Quiet(epoch) = churn.added(NODE, at(4)) else {
            panic!("the second reconnect is not quiet");
        };
        churn.removed(NODE, at(5));
        assert_eq!(churn.settle(NODE, epoch), None);
        churn.added(NODE, at(6));
        assert_eq!(churn.settle(NODE, epoch), None);
    }

    #[test]
    fn a_second_adjacency_to_a_node_that_is_up_is_logged_at_info() {
        let mut churn = PeerChurn::default();
        assert_eq!(churn.added(NODE, at(0)), Report::Info);
        assert_eq!(churn.added(NODE, at(1)), Report::Info);
        assert_eq!(churn.removed(NODE, at(2)), Report::Info);
    }
}
