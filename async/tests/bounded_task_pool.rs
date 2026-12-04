#![cfg(feature = "tokio")]

use core::{
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use std::sync::Arc;

use hardy_async::{BoundedTaskPool, available_parallelism};
use tokio::{sync::Barrier, time::timeout};

// Spawns `tasks` tasks on `pool` that rendezvous in groups of `group`, and
// returns the peak concurrency: the barrier forces `group` to be reached,
// and the pool's permits keep it from being exceeded.
async fn peak_concurrency(pool: &BoundedTaskPool, tasks: usize, group: usize) -> usize {
    let concurrent = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(group));

    let mut handles = vec![];
    for _ in 0..tasks {
        let concurrent = concurrent.clone();
        let max_concurrent = max_concurrent.clone();
        let barrier = barrier.clone();

        handles.push(
            pool.spawn(async move {
                let current = concurrent.fetch_add(1, Ordering::SeqCst) + 1;
                max_concurrent.fetch_max(current, Ordering::SeqCst);
                barrier.wait().await;
                concurrent.fetch_sub(1, Ordering::SeqCst);
            })
            .await,
        );
    }

    // The timeout only bounds a regression: a pool that admits fewer tasks
    // than `group` never fills the barrier.
    timeout(Duration::from_secs(5), async {
        for handle in handles {
            handle.await.unwrap();
        }
    })
    .await
    .expect("the barrier never filled");

    max_concurrent.load(Ordering::SeqCst)
}

#[tokio::test]
async fn the_pool_admits_at_most_its_limit() {
    let pool = BoundedTaskPool::new(NonZeroUsize::new(2).unwrap());
    assert_eq!(peak_concurrency(&pool, 10, 2).await, 2);
}

#[tokio::test]
async fn the_default_limit_is_the_available_parallelism() {
    let pool = BoundedTaskPool::default();
    let expected: usize = available_parallelism().into();

    assert_eq!(
        peak_concurrency(&pool, expected * 2, expected).await,
        expected
    );

    pool.shutdown().await;
    assert!(pool.is_cancelled());
}

#[tokio::test]
async fn cancelling_a_child_token_leaves_the_pool_running() {
    let pool = BoundedTaskPool::new(NonZeroUsize::new(2).unwrap());
    let child = pool.child_token();

    child.cancel();

    assert!(child.is_cancelled());
    assert!(!pool.is_cancelled());
}

#[tokio::test]
async fn shutdown_cancels_the_child_tokens() {
    let pool = BoundedTaskPool::new(NonZeroUsize::new(2).unwrap());
    let child = pool.child_token();

    pool.shutdown().await;

    assert!(child.is_cancelled());
    assert!(pool.is_cancelled());
}

#[tokio::test]
async fn shutdown_waits_for_every_task() {
    let pool = BoundedTaskPool::new(NonZeroUsize::new(4).unwrap());
    let completions = Arc::new(AtomicUsize::new(0));

    for _ in 0..4 {
        let completions = completions.clone();
        let cancel = pool.cancel_token().clone();

        pool.spawn(async move {
            cancel.cancelled().await;
            completions.fetch_add(1, Ordering::SeqCst);
        })
        .await;
    }

    pool.shutdown().await;

    // `shutdown` returns once every spawned task has observed cancellation
    // and run to completion, so the count is exact, not eventual.
    assert_eq!(completions.load(Ordering::SeqCst), 4);
}
