//! Bounded task pool for managing tasks with concurrency limits.
//!
//! This module provides [`BoundedTaskPool`], which extends [`TaskPool`] with
//! a concurrency limit via an internal [`Semaphore`]. Tasks are spawned only
//! after acquiring a permit, providing backpressure when the pool is at
//! capacity. It names no runtime type: spawning goes through [`TaskPool`] and
//! the limit through [`Semaphore`], so it follows them to any backend.
//!
//! # Pattern
//!
//! The bounded task pool is useful when you want to limit the number of
//! concurrent tasks to prevent resource exhaustion. Common use cases:
//!
//! - Processing a stream of items with bounded parallelism
//! - Rate-limiting expensive operations
//! - Preventing unbounded memory growth from queued tasks
//!
//! # Example
//!
//! ```no_run
//! use core::num::NonZeroUsize;
//!
//! use hardy_async::bounded_task_pool::BoundedTaskPool;
//!
//! # tokio::runtime::Runtime::new().unwrap().block_on(async {
//! // Create a pool with at most 4 concurrent tasks
//! let pool = BoundedTaskPool::new(NonZeroUsize::new(4).unwrap());
//!
//! for i in 0..100 {
//!     // spawn() waits if 4 tasks are already running
//!     pool.spawn(async move {
//!         println!("Processing item {}", i);
//!     }).await;
//! }
//!
//! pool.shutdown().await;
//! # });
//! ```

use core::{future::Future, num::NonZeroUsize};

use crate::{
    CancellationToken, available_parallelism, join_handle::JoinHandle, semaphore::Semaphore,
    task_pool::TaskPool,
};

/// A task pool with bounded concurrency.
///
/// `BoundedTaskPool` wraps a [`TaskPool`] and adds a [`Semaphore`] to limit
/// the number of concurrent tasks. The [`spawn`](BoundedTaskPool::spawn) method
/// is async and will wait for a permit before spawning if the pool is at
/// capacity.
///
/// # Concurrency Limit
///
/// `max_concurrent` bounds the tasks running at once. At the bound, `spawn()`
/// waits for a running task to complete.
///
/// # Default Implementation
///
/// The [`Default`] implementation uses [`crate::available_parallelism()`]
/// to set the concurrency limit, matching the number of CPU cores (or 1 in no_std).
///
/// # Shutdown
///
/// Like [`TaskPool`], shutdown is graceful:
/// 1. The cancellation token is triggered
/// 2. No new tasks can be spawned
/// 3. All running tasks are awaited to completion
#[derive(Clone)]
pub struct BoundedTaskPool {
    inner: TaskPool,
    semaphore: Semaphore,
}

impl BoundedTaskPool {
    /// Creates a new bounded task pool with the specified concurrency limit.
    ///
    /// # Arguments
    ///
    /// * `max_concurrent` - Maximum number of tasks that can run simultaneously
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hardy_async::bounded_task_pool::BoundedTaskPool;
    ///
    /// // Allow up to 8 concurrent tasks
    /// let pool = BoundedTaskPool::new(core::num::NonZeroUsize::new(8).unwrap());
    /// ```
    pub fn new(max_concurrent: NonZeroUsize) -> Self {
        Self {
            inner: TaskPool::new(),
            semaphore: Semaphore::new(max_concurrent),
        }
    }

    /// Spawns a task, waiting for a permit if at capacity.
    ///
    /// This method is async because it may need to wait for a running task
    /// to complete before the new task can be spawned. The permit is held
    /// for the duration of the task and automatically released when the
    /// task completes.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use hardy_async::bounded_task_pool::BoundedTaskPool;
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let pool = BoundedTaskPool::new(core::num::NonZeroUsize::new(2).unwrap());
    ///
    /// // These two spawn immediately
    /// pool.spawn(async { /* task 1 */ }).await;
    /// pool.spawn(async { /* task 2 */ }).await;
    ///
    /// // This waits until task 1 or 2 completes
    /// pool.spawn(async { /* task 3 */ }).await;
    /// # });
    /// ```
    pub async fn spawn<F>(&self, task: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let permit = self.semaphore.acquire_owned().await;

        self.inner.spawn(async move {
            let result = task.await;
            drop(permit);
            result
        })
    }

    /// Returns a reference to the cancellation token.
    ///
    /// Use this to check cancellation status or pass to tasks that need
    /// to listen for shutdown signals.
    #[inline]
    pub fn cancel_token(&self) -> &CancellationToken {
        self.inner.cancel_token()
    }

    /// Creates a child cancellation token for hierarchical cancellation.
    ///
    /// Child tokens can be cancelled independently without affecting the parent
    /// pool. However, when the parent pool is cancelled, all child tokens are
    /// also cancelled.
    #[inline]
    pub fn child_token(&self) -> CancellationToken {
        self.inner.cancel_token().child_token()
    }

    /// Initiates graceful shutdown and waits for all tasks to complete.
    ///
    /// This method:
    /// 1. Cancels all tasks via the cancellation token
    /// 2. Closes the tracker to prevent new tasks from being spawned
    /// 3. Waits for all currently running tasks to complete
    ///
    /// Tasks are expected to check the cancellation token and exit gracefully.
    pub async fn shutdown(&self) {
        self.inner.shutdown().await;
    }

    /// Checks if shutdown has been requested.
    ///
    /// Returns `true` if [`shutdown()`](BoundedTaskPool::shutdown) has been
    /// called or if the cancellation token has been cancelled manually.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

impl Default for BoundedTaskPool {
    /// Creates a pool whose limit is
    /// [`available_parallelism()`](crate::available_parallelism).
    fn default() -> Self {
        Self::new(available_parallelism())
    }
}
