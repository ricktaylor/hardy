#![cfg(feature = "tokio")]

// The `time` crate's `Duration` is what `sleep` takes; std's drives the
// paused clock.
use core::task::Poll;
use std::time::Duration as StdDuration;

use hardy_async::time::sleep;
use time::Duration;
use tokio::time::{Instant, advance};

// The paused clock only advances when an awaited timer forces it to, so
// an unchanged clock proves the early return registered no timer.
#[tokio::test(start_paused = true)]
async fn sleep_zero_and_negative_return_without_sleep() {
    let start = Instant::now();

    sleep(Duration::ZERO).await;
    sleep(Duration::seconds(-1)).await;

    assert_eq!(Instant::now(), start);
}

#[tokio::test(start_paused = true)]
async fn sleep_positive_sleeps_for_the_requested_duration() {
    let sleep = sleep(Duration::seconds(5));
    futures::pin_mut!(sleep);

    assert_eq!(futures::poll!(sleep.as_mut()), Poll::Pending);

    // Still pending short of the deadline: catches unit-conversion
    // mistakes that shorten the sleep.
    advance(StdDuration::from_secs(4)).await;
    assert_eq!(futures::poll!(sleep.as_mut()), Poll::Pending);

    advance(StdDuration::from_secs(1)).await;
    assert_eq!(futures::poll!(sleep.as_mut()), Poll::Ready(()));
}
