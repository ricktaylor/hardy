//! Runtime-agnostic async primitives for Hardy DTN.
//!
//! This crate provides abstractions over async runtime primitives to enable
//! potential future support for alternative runtimes (smol, Embassy, etc.)
//! while currently using tokio. A runtime backend feature is required: a
//! build that enables none fails to compile.
//!
//! # Key Types
//!
//! - [`TaskPool`] — manages cancellable tasks with graceful shutdown
//! - [`BoundedTaskPool`] — a [`TaskPool`] with concurrency limits via a semaphore
//! - [`Semaphore`] — a permit budget shared between tasks
//! - [`CancellationToken`] and [`JoinHandle`] — the runtime's primitives behind one name
//! - [`Notify`] — task notification primitive
//! - [`channel`] — bounded and unbounded channels
//! - [`time`] — runtime-agnostic `sleep`
//! - [`sync`] — blocking and spin-locked synchronisation primitives
//!
//! # Feature Flags
//!
//! - `tokio` — the Tokio runtime backend; implies `std` (default)
//! - `std` — the flume-backed [`channel`] module, `std`-based locks in [`sync`], and OS thread count queries
//! - `watcher` — the filesystem `watcher` module; implies `std`
//! - `signal` — the `signal` module for full-OS binaries; implies `tokio` and enables tokio's signal handling, which `tokio` alone does not
//! - `instrument` — span instrumentation in the `spawn!` macro via `tracing/attributes`
//!
//! # Examples
//!
//! ```no_run
//! use hardy_async::TaskPool;
//!
//! let pool = TaskPool::new();
//! let cancel = pool.cancel_token().clone();
//!
//! pool.spawn(async move {
//!     loop {
//!         tokio::select! {
//!             _ = do_work() => {}
//!             _ = cancel.cancelled() => break,
//!         }
//!     }
//! });
//!
//! # async fn do_work() {}
//! ```

extern crate alloc;

// The API does not vary with the backend: every runtime-backed module is
// declared unconditionally, so a build with no backend feature is rejected
// here by name, ahead of the items that cannot resolve.
#[cfg(not(feature = "tokio"))]
compile_error!("hardy-async needs a runtime backend: enable the `tokio` feature");

mod spawn;

pub mod bounded_task_pool;
pub mod cancellation_token;
pub mod channel;
pub mod closeable;
pub mod join_handle;
pub mod notify;
pub mod semaphore;
pub mod sync;
pub mod task_pool;
pub mod time;

#[cfg(feature = "signal")]
pub mod signal;

#[cfg(feature = "watcher")]
pub mod watcher;

// Re-export commonly used types at crate root
pub use async_trait::async_trait;

pub use self::bounded_task_pool::BoundedTaskPool;
pub use self::cancellation_token::CancellationToken;
pub use self::join_handle::JoinHandle;
pub use self::notify::Notify;
pub use self::semaphore::{OwnedSemaphorePermit, Semaphore};
pub use self::task_pool::TaskPool;

/// Returns the number of available hardware threads.
///
/// With the `std` feature enabled, this queries the OS via
/// `std::thread::available_parallelism()`. Without `std`, returns 1.
#[cfg(feature = "std")]
#[inline]
pub fn available_parallelism() -> core::num::NonZeroUsize {
    std::thread::available_parallelism().unwrap_or(core::num::NonZeroUsize::new(1).unwrap())
}

/// Returns the number of available hardware threads.
///
/// With the `std` feature enabled, this queries the OS via
/// `std::thread::available_parallelism()`. Without `std`, returns 1.
#[cfg(not(feature = "std"))]
#[inline]
pub fn available_parallelism() -> core::num::NonZeroUsize {
    core::num::NonZeroUsize::new(1).unwrap()
}
