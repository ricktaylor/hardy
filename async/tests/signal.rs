#![cfg(feature = "signal")]

use core::time::Duration;

use hardy_async::{TaskPool, signal::listen_for_cancel};
use tokio::time::timeout;

// `shutdown()` completes without any OS signal arriving: the handler's
// `cancelled()` arm ends `wait_for_signal`, so the tracked task finishes
// and the pool drains.
#[tokio::test]
async fn shutdown_unblocks_signal_handler() {
    let pool = TaskPool::new();
    listen_for_cancel(&pool);

    // The timeout only bounds a regression; correct code completes at once.
    timeout(Duration::from_secs(5), pool.shutdown())
        .await
        .expect("shutdown hung waiting for the signal handler task");
}
