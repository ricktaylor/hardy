//! Semaphore abstraction for runtime-agnostic permit budgets.
//!
//! This module provides [`Semaphore`], which wraps runtime-specific counting
//! semaphores to enable future support for alternative runtimes (Embassy,
//! smol, etc.). Several tasks can share one budget, each holding a clone of
//! the semaphore: a task holds an [`OwnedSemaphorePermit`] for the duration
//! of its work, and dropping the permit releases it.
//!
//! # Example
//!
//! ```no_run
//! use core::num::NonZeroUsize;
//!
//! use hardy_async::Semaphore;
//!
//! # tokio::runtime::Runtime::new().unwrap().block_on(async {
//! let budget = Semaphore::new(NonZeroUsize::new(2).unwrap());
//!
//! let permit = budget.acquire_owned().await;
//! tokio::spawn(async move {
//!     // ... work holding one permit ...
//!     drop(permit);
//! });
//! # });
//! ```

use alloc::sync::Arc;
use core::num::NonZeroUsize;

// This module's types wrap tokio's namesakes, which are aliased.
#[cfg(feature = "tokio")]
use tokio::sync::{OwnedSemaphorePermit as TokioOwnedSemaphorePermit, Semaphore as TokioSemaphore};

/// A counting semaphore: a budget of permits shared between tasks.
///
/// This is a wrapper that abstracts over runtime-specific semaphores.
/// Currently uses `tokio::sync::Semaphore`, but will be feature-gated for
/// alternative runtime support in the future. Clones share one budget. The
/// semaphore is never closed, so acquiring a permit cannot fail.
#[cfg(feature = "tokio")]
#[derive(Clone)]
pub struct Semaphore(Arc<TokioSemaphore>);

/// A permit from a [`Semaphore`], released when dropped.
#[cfg(feature = "tokio")]
pub struct OwnedSemaphorePermit(#[allow(dead_code)] TokioOwnedSemaphorePermit);

#[cfg(feature = "tokio")]
impl Semaphore {
    /// Creates a semaphore with `permits` permits, clamped to the runtime's
    /// maximum.
    pub fn new(permits: NonZeroUsize) -> Self {
        Self(Arc::new(TokioSemaphore::new(
            permits.get().min(TokioSemaphore::MAX_PERMITS),
        )))
    }

    /// Waits for a permit and returns it.
    ///
    /// The permit is held until dropped, independently of this semaphore
    /// handle. Waiters are served in the order they began waiting.
    pub async fn acquire_owned(&self) -> OwnedSemaphorePermit {
        OwnedSemaphorePermit(
            self.0
                .clone()
                .acquire_owned()
                .await
                .expect("the semaphore is never closed"),
        )
    }
}
