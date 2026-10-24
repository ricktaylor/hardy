#![cfg(feature = "tokio")]

use core::num::NonZeroUsize;

use futures::{pin_mut, poll};
use hardy_async::Semaphore;

// Clones share one budget of permits.
#[tokio::test]
async fn permits_are_held_until_dropped() {
    let budget = Semaphore::new(NonZeroUsize::new(2).unwrap());
    let clone = budget.clone();

    let first = budget.acquire_owned().await;
    let _second = clone.acquire_owned().await;

    let third = budget.acquire_owned();
    pin_mut!(third);
    assert!(poll!(third.as_mut()).is_pending());

    drop(first);
    assert!(poll!(third.as_mut()).is_ready());
}
