//! The time a transfer may spend waiting for the client.

use core::{future::Future, time::Duration};

use tokio::time::{Instant, sleep};
use tonic::Status;

use crate::{
    limits::Limits,
    timeouts::{Stage, Timeouts},
};

/// The time a transfer may spend waiting for the client, and the rule for
/// when it has run out.
///
/// A transfer starts with [`Limits::grace`] and earns more by moving bytes, at
/// [`Limits::min_rate`]. Only the time it spends waiting for the client is
/// spent out of that: the server's own work between one chunk and the next is
/// not charged to the client. [`Limits::idle`] is the ceiling on any single
/// wait, so a client that stops answering is caught even with time to spare,
/// and the rate rule can only tighten a bound.
///
/// Time is earned only by moving bytes, so a client moving one byte at a time
/// cannot hold a transfer open by resetting `idle`.
pub struct Budget<'a> {
    timeouts: &'a Timeouts,
    /// The stage whose waits this budget bounds.
    stage: Stage,
    /// The time the waits so far have taken.
    spent: Duration,
}

impl<'a> Budget<'a> {
    pub fn new(timeouts: &'a Timeouts, stage: Stage) -> Self {
        Self {
            timeouts,
            stage,
            spent: Duration::ZERO,
        }
    }

    /// Awaits `waiting`, charging the time it takes against the budget the
    /// `moved` bytes so far have earned.
    ///
    /// Only the time spent here is charged, so a caller does its own work
    /// outside it.
    ///
    /// # Errors
    ///
    /// Returns `DEADLINE_EXCEEDED` if the budget runs out first, dropping
    /// `waiting` and recording the session's first timeout at the budget's
    /// stage.
    pub async fn spend<T>(
        &mut self,
        moved: u64,
        waiting: impl Future<Output = T>,
    ) -> Result<T, Status> {
        let Limits {
            idle,
            grace,
            min_rate,
            ..
        } = self.timeouts.limits();
        let start = Instant::now();
        let bound = match min_rate {
            Some(min_rate) => {
                let credit = Duration::from_secs(moved / min_rate.get());
                let balance = grace.saturating_add(credit).saturating_sub(self.spent);
                balance.min(idle)
            }
            None => idle,
        };
        // `sleep` saturates where `Instant + Duration` would overflow, so a
        // host that sets a bound to `Duration::MAX` has disabled it.
        let result = tokio::select! {
            biased;
            value = waiting => Ok(value),
            () = sleep(bound) => Err(self.timeouts.time_out(self.stage)),
        };
        self.spent += start.elapsed();
        result
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use hardy_async::CancellationToken;
    use tokio::time::advance;
    use tonic::Code;

    use super::*;

    // The timeouts of a session holding its clients to a minimum rate.
    fn rated_timeouts() -> Timeouts {
        Timeouts::new(
            Limits {
                idle: Duration::from_secs(30),
                grace: Duration::from_secs(30),
                min_rate: NonZeroU64::new(1024),
                ..Limits::default()
            },
            CancellationToken::new(),
        )
    }

    // Spends `delay` of the budget on a client that has moved `moved` bytes.
    async fn wait(budget: &mut Budget<'_>, moved: u64, delay: Duration) -> Result<(), Status> {
        budget.spend(moved, sleep(delay)).await
    }

    // Asserts that `result` is what a transfer the client outlasted ends with,
    // and that `timeouts` recorded the stall at the feed stage.
    async fn assert_stalled_feeding(result: Result<(), Status>, timeouts: &Timeouts) {
        let status = result.expect_err("the budget must have run out");
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(timeouts.timed_out().await, Stage::Feed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_answering_is_caught_by_the_idle_ceiling() {
        let timeouts = rated_timeouts();
        let mut budget = Budget::new(&timeouts, Stage::Feed);

        let result = wait(&mut budget, 1024 * 1024 * 1024, Duration::from_secs(31)).await;
        assert_stalled_feeding(result, &timeouts).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_disabled_rate_floor_leaves_only_the_idle_rule() {
        let timeouts = Timeouts::new(
            Limits {
                min_rate: None,
                ..rated_timeouts().limits()
            },
            CancellationToken::new(),
        );
        let mut budget = Budget::new(&timeouts, Stage::Feed);

        for _ in 0..60 {
            wait(&mut budget, 1, Duration::from_secs(29))
                .await
                .expect("one byte per wait must satisfy a disabled floor");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_at_one_byte_per_second_is_stalled_once_its_grace_is_spent() {
        let timeouts = rated_timeouts();
        let mut budget = Budget::new(&timeouts, Stage::Feed);

        for second in 0..60 {
            let result = wait(&mut budget, second, Duration::from_secs(1)).await;
            if result.is_err() {
                assert_eq!(second, 30, "a client must survive its grace period");
                assert_stalled_feeding(result, &timeouts).await;
                return;
            }
        }
        panic!("one byte per second must not outlive a 1024 byte/s minimum");
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_sustaining_the_minimum_rate_is_never_stalled() {
        let timeouts = rated_timeouts();
        let mut budget = Budget::new(&timeouts, Stage::Feed);

        for second in 0..600 {
            wait(&mut budget, second * 1024, Duration::from_secs(1))
                .await
                .expect("a client at the minimum rate must not be stalled");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_servers_own_time_is_not_charged_to_the_client() {
        let timeouts = rated_timeouts();
        let mut budget = Budget::new(&timeouts, Stage::Feed);

        for _ in 0..60 {
            wait(&mut budget, 0, Duration::ZERO)
                .await
                .expect("a prompt client must not pay for the server's work");
            // The server takes longer over one chunk than the whole budget.
            advance(Duration::from_secs(60)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_waits_of_a_transfer_are_charged_together() {
        let timeouts = rated_timeouts();
        let mut budget = Budget::new(&timeouts, Stage::Feed);

        for _ in 0..3 {
            wait(&mut budget, 0, Duration::from_secs(10))
                .await
                .expect("ten seconds at a time must fit in a thirty second grace");
        }

        let result = wait(&mut budget, 0, Duration::from_secs(1)).await;
        assert_stalled_feeding(result, &timeouts).await;
    }
}
