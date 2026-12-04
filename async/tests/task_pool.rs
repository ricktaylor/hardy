#![cfg(feature = "tokio")]

use hardy_async::TaskPool;

#[tokio::test]
async fn shutdown_cancels_and_joins_a_spawned_task() {
    let pool = TaskPool::new();
    let cancel = pool.cancel_token().clone();

    let handle = pool.spawn(async move {
        cancel.cancelled().await;
        42
    });

    pool.shutdown().await;
    assert!(pool.is_cancelled());
    assert_eq!(handle.await.unwrap(), 42);
}

// Spawning after `shutdown()` is not rejected: the task runs and its
// `JoinHandle` completes, though the completed shutdown never waited for it.
#[tokio::test]
async fn spawn_after_shutdown_still_runs_the_task() {
    let pool = TaskPool::new();
    pool.shutdown().await;

    let handle = pool.spawn(async { 42 });
    assert_eq!(handle.await.unwrap(), 42);
}

#[tokio::test]
async fn cancelling_a_child_token_leaves_the_pool_running() {
    let pool = TaskPool::new();
    let child = pool.child_token();

    child.cancel();

    assert!(child.is_cancelled());
    assert!(!pool.is_cancelled());
}

#[tokio::test]
async fn shutdown_cancels_the_child_tokens() {
    let pool = TaskPool::new();
    let child = pool.child_token();

    pool.shutdown().await;

    assert!(child.is_cancelled());
    assert!(pool.is_cancelled());
}
