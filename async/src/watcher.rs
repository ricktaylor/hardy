//! File watcher with debouncing.
//!
//! Monitors a single file for changes (create, modify, remove) and calls
//! a callback. Supports native OS events and periodic polling (for Docker).

use core::{future::Future, time::Duration};
use std::path::Path;

use futures::FutureExt;
use notify::{
    EventKind, PollWatcher, RecursiveMode,
    event::{CreateKind, RemoveKind},
};
use notify_debouncer_full::{DebouncedEvent, RecommendedCache, new_debouncer_opt};
use trace_err::*;
use tracing::error;

use crate::CancellationToken;

/// The file change detection strategy.
#[derive(Clone, Copy, Debug)]
pub enum WatchMode {
    /// OS-native events (inotify/kqueue). Fast but does not work across Docker bind mounts.
    Native,
    /// Periodic polling. Works everywhere including Docker bind mounts (~2s latency).
    Poll,
}

/// Watches a file for changes and calls `on_change` when it is created,
/// modified, or removed. Uses a 1-second debounce to coalesce rapid writes.
///
/// The watcher monitors the file's parent directory (non-recursive) and
/// filters events to only the target file. Runs until `cancel` is triggered.
pub async fn watch<F, Fut>(path: &Path, mode: WatchMode, cancel: CancellationToken, on_change: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let dir = path
        .parent()
        .expect("watched file has no parent directory")
        .to_path_buf();
    let path = path.to_path_buf();

    let (tx, rx) = flume::unbounded();
    let callback = move |res| match res {
        Ok(events) => {
            for e in events {
                if tx.send(e).is_err() {
                    break;
                }
            }
        }
        Err(errors) => {
            for e in errors {
                error!("File watch error: {e}");
            }
        }
    };

    let debounce_timeout = Duration::from_secs(1);

    match mode {
        WatchMode::Native => {
            let mut debouncer =
                new_debouncer_opt::<_, notify::RecommendedWatcher, RecommendedCache>(
                    debounce_timeout,
                    None,
                    callback,
                    RecommendedCache::new(),
                    notify::Config::default(),
                )
                .trace_expect("Failed to create file watcher");

            debouncer
                .watch(&dir, RecursiveMode::NonRecursive)
                .trace_expect("Failed to watch directory");

            watch_loop(&path, &rx, &cancel, &on_change).await;
        }
        WatchMode::Poll => {
            let poll_config = notify::Config::default().with_poll_interval(Duration::from_secs(2));
            let mut debouncer = new_debouncer_opt::<_, PollWatcher, RecommendedCache>(
                debounce_timeout,
                None,
                callback,
                RecommendedCache::new(),
                poll_config,
            )
            .trace_expect("Failed to create file watcher");

            debouncer
                .watch(&dir, RecursiveMode::NonRecursive)
                .trace_expect("Failed to watch directory");

            watch_loop(&path, &rx, &cancel, &on_change).await;
        }
    }
}

async fn watch_loop<F, Fut>(
    path: &Path,
    rx: &flume::Receiver<DebouncedEvent>,
    cancel: &CancellationToken,
    on_change: &F,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    loop {
        let recv = rx.recv_async();
        futures::pin_mut!(recv);
        futures::select_biased! {
            res = recv.fuse() => match res {
                Err(_) => break,
                Ok(DebouncedEvent { event, .. }) => {
                    let relevant = matches!(
                        event.kind,
                        EventKind::Create(CreateKind::File)
                        | EventKind::Modify(_)
                        | EventKind::Remove(RemoveKind::File)
                    ) && event.paths.iter().any(|p| p == path);

                    if relevant {
                        on_change().await;
                    }
                }
            },
            _ = cancel.cancelled().fuse() => break,
        }
    }
}

#[cfg(all(test, feature = "tokio"))]
mod tests {
    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Instant,
    };

    use futures::future::{Ready, ready};
    use notify::{
        Event,
        event::{AccessKind, ModifyKind},
    };

    use super::*;

    fn event(kind: EventKind, path: &Path) -> DebouncedEvent {
        DebouncedEvent::new(
            Event::new(kind).add_path(path.to_path_buf()),
            Instant::now(),
        )
    }

    fn counting_callback() -> (Arc<AtomicUsize>, impl Fn() -> Ready<()>) {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        (count, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            ready(())
        })
    }

    // `watch_loop` drains ready events before it polls the cancellation arm,
    // so a preloaded channel and a cancelled token process the whole backlog
    // before the loop returns.
    #[tokio::test]
    async fn watch_loop_filters_kind_and_path() {
        let path = PathBuf::from("/tmp/watched/config.toml");
        let sibling = PathBuf::from("/tmp/watched/other.toml");

        let (tx, rx) = flume::unbounded();

        // Relevant: file create, any modify, and file remove of the watched path.
        tx.send(event(EventKind::Modify(ModifyKind::Any), &path))
            .unwrap();
        tx.send(event(EventKind::Create(CreateKind::File), &path))
            .unwrap();
        tx.send(event(EventKind::Remove(RemoveKind::File), &path))
            .unwrap();

        // Ignored: right kind, wrong path.
        tx.send(event(EventKind::Modify(ModifyKind::Any), &sibling))
            .unwrap();

        // Ignored: wrong kind, right path.
        tx.send(event(EventKind::Access(AccessKind::Any), &path))
            .unwrap();
        tx.send(event(EventKind::Create(CreateKind::Folder), &path))
            .unwrap();
        tx.send(event(EventKind::Remove(RemoveKind::Folder), &path))
            .unwrap();

        let cancel = CancellationToken::new();
        cancel.cancel();

        let (count, on_change) = counting_callback();
        watch_loop(&path, &rx, &cancel, &on_change).await;

        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn watch_loop_ends_when_sender_dropped() {
        let path = PathBuf::from("/tmp/watched/config.toml");

        let (tx, rx) = flume::unbounded();
        tx.send(event(EventKind::Modify(ModifyKind::Any), &path))
            .unwrap();
        drop(tx);

        let (count, on_change) = counting_callback();
        watch_loop(&path, &rx, &CancellationToken::new(), &on_change).await;

        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn watch_loop_ends_on_cancel_with_live_sender() {
        let path = PathBuf::from("/tmp/watched/config.toml");

        let (tx, rx) = flume::unbounded::<DebouncedEvent>();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let (count, on_change) = counting_callback();
        watch_loop(&path, &rx, &cancel, &on_change).await;

        assert_eq!(count.load(Ordering::SeqCst), 0);
        drop(tx);
    }
}
