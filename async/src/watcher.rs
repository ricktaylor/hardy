//! File watcher with debouncing.
//!
//! Monitors a single file for changes (create, modify, remove) and calls
//! a callback. Supports native OS events and periodic polling (for Docker).

use core::{future::Future, time::Duration};
use std::path::{Path, PathBuf};

use flume::{Receiver, Sender, unbounded};
use futures::{FutureExt, future::Either};
use notify::{
    Event, EventKind, EventKindMask, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher,
};
use notify_debouncer_full::{
    DebounceEventResult, DebouncedEvent, Debouncer, RecommendedCache, new_debouncer_opt,
};
use trace_err::*;
use tracing::error;

use crate::CancellationToken;

/// The file change detection strategy.
#[derive(Clone, Copy, Debug)]
pub enum WatchMode {
    /// OS-native events (inotify, kqueue, or `ReadDirectoryChangesW` on Windows). Fast but
    /// does not work across Docker bind mounts.
    Native,
    /// Periodic polling. Works everywhere including Docker bind mounts (~2s latency).
    Poll,
}

/// Watches a file and calls `on_change` when it is created, modified, or
/// removed, or when the backend has dropped events that may have included
/// such a change.
///
/// The debouncer passes an event on about a second after it arrives, and
/// discards it if a later event of the same kind on the same path arrives
/// within that second. A run of writes therefore calls back once, about a
/// second after the last write. Events passed on together form one batch,
/// and `on_change` is called at most once per batch.
///
/// One batch can report both the removal of the file and its re-creation,
/// as when it is deleted and written again within one debouncer tick. So
/// `on_change` must read the file as it is when called, and treat a
/// missing file as a change.
///
/// The watcher monitors the file's parent directory (non-recursive) and
/// filters events to only the target file. A watch on the file itself
/// would end when a rename replaces the file. Watching starts when this is
/// called, and the returned future runs until `cancel` is triggered.
pub fn watch<F, Fut>(
    path: &Path,
    mode: WatchMode,
    cancel: CancellationToken,
    on_change: F,
) -> impl Future<Output = ()> + use<F, Fut>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let dir = path.parent().expect("watched file has no parent directory");
    watch_events(dir, mode, cancel, path_is(path.to_path_buf()), on_change)
}

/// Watches a directory and calls `on_change` when a file in it is created,
/// modified, or removed, when the directory itself is removed or renamed,
/// or when the backend has dropped events that may have included such a
/// change.
///
/// Events are debounced and batched as for [`watch`], so `on_change` must
/// read the directory as it is when called. The watch is not recursive: a
/// change inside a subdirectory is not reported. A watch on a directory
/// that is removed or renamed ends, and a directory created in its place
/// is not watched. Watching starts when this is called, and the returned
/// future runs until `cancel` is triggered.
pub fn watch_dir<F, Fut>(
    dir: &Path,
    mode: WatchMode,
    cancel: CancellationToken,
    on_change: F,
) -> impl Future<Output = ()> + use<F, Fut>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    watch_events(dir, mode, cancel, path_in(dir.to_path_buf()), on_change)
}

/// Accepts `path` alone.
fn path_is(path: PathBuf) -> impl Fn(&Path) -> bool {
    move |p| p == path
}

/// Accepts `dir` and every path under it.
fn path_in(dir: PathBuf) -> impl Fn(&Path) -> bool {
    move |p| p.starts_with(&dir)
}

/// Starts watching `dir` (non-recursive), and returns the loop that calls
/// `on_change` once for each batch of events that changes a path `watched`
/// accepts.
fn watch_events<P, F, Fut>(
    dir: &Path,
    mode: WatchMode,
    cancel: CancellationToken,
    watched: P,
    on_change: F,
) -> impl Future<Output = ()> + use<P, F, Fut>
where
    P: Fn(&Path) -> bool,
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (tx, rx) = unbounded();
    let debounce_config =
        notify_debouncer_full::Config::default().with_timeout(Duration::from_secs(1));

    // A debouncer stops watching when it is dropped, so each loop holds its
    // own until it ends.
    match mode {
        WatchMode::Native => {
            let debouncer = debouncer::<RecommendedWatcher>(dir, debounce_config, tx);
            Either::Left(async move {
                let _debouncer = debouncer;
                watch_loop(&watched, &rx, &cancel, &on_change).await;
            })
        }
        WatchMode::Poll => {
            let poll_config = notify::Config::default()
                .with_poll_interval(Duration::from_secs(2))
                .with_event_kinds(EventKindMask::CORE);
            let debouncer =
                debouncer::<PollWatcher>(dir, debounce_config.with_notify_config(poll_config), tx);
            Either::Right(async move {
                let _debouncer = debouncer;
                watch_loop(&watched, &rx, &cancel, &on_change).await;
            })
        }
    }
}

/// Starts watching `dir` with a `W` watcher behind a debouncer that sends
/// each batch of events to `tx`.
fn debouncer<W: Watcher>(
    dir: &Path,
    config: notify_debouncer_full::Config,
    tx: Sender<Vec<DebouncedEvent>>,
) -> Debouncer<W, RecommendedCache> {
    let callback = move |res: DebounceEventResult| match res {
        Ok(events) => {
            // The send fails only once the watch loop has stopped.
            let _ = tx.send(events);
        }
        Err(errors) => {
            for e in errors {
                error!("File watch error: {e}");
            }
        }
    };

    let mut debouncer =
        new_debouncer_opt::<_, W, RecommendedCache>(config, callback, RecommendedCache::new())
            .trace_expect("Failed to create file watcher");

    debouncer
        .watch(dir, RecursiveMode::NonRecursive)
        .trace_expect("Failed to watch directory");

    debouncer
}

async fn watch_loop<P, F, Fut>(
    watched: &P,
    rx: &Receiver<Vec<DebouncedEvent>>,
    cancel: &CancellationToken,
    on_change: &F,
) where
    P: Fn(&Path) -> bool,
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    loop {
        futures::select_biased! {
            // `fuse` keeps the receive pollable once every sender is gone,
            // since flume reports a disconnected, empty channel's receive as
            // already terminated and `select_biased!` skips terminated
            // futures.
            res = rx.recv_async().fuse() => match res {
                Err(_) => break,
                Ok(events) => {
                    if events.iter().any(|e| is_change(e, watched)) {
                        on_change().await;
                    }
                }
            },
            _ = cancel.cancelled().fuse() => break,
        }
    }
}

/// Returns `true` if `event` reports a path `watched` accepts being
/// created, modified or removed.
///
/// Any create or remove kind counts: inotify and the poll backend report
/// `File`, while kqueue reports every removal as `Any`, and Windows reports
/// every removal as `Any` and a creation as `Any` when it cannot read the
/// file's metadata. Access events never count, so the reload's own opening
/// of the file does not trigger another reload.
///
/// A rescan counts as well: a backend sends one, naming no path, when it
/// has dropped events, as inotify does when its queue overflows.
fn is_change(event: &Event, watched: impl Fn(&Path) -> bool) -> bool {
    if event.need_rescan() {
        return true;
    }

    // Every kind is named, so a kind added to `EventKind` does not compile
    // until it is placed.
    match event.kind {
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
            event.paths.iter().any(|p| watched(p))
        }
        EventKind::Access(_) | EventKind::Any | EventKind::Other => false,
    }
}

#[cfg(all(test, feature = "tokio"))]
mod tests {
    use core::cell::Cell;
    use std::time::Instant;

    use notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind,
        RenameMode,
    };

    use super::*;

    fn event(kind: EventKind, path: &Path) -> Event {
        Event::new(kind).add_path(path.to_path_buf())
    }

    fn batch(events: impl IntoIterator<Item = Event>) -> Vec<DebouncedEvent> {
        let now = Instant::now();
        events
            .into_iter()
            .map(|e| DebouncedEvent::new(e, now))
            .collect()
    }

    async fn reloads(watched: impl Fn(&Path) -> bool, batches: Vec<Vec<DebouncedEvent>>) -> usize {
        let (tx, rx) = unbounded();
        for b in batches {
            tx.send(b).unwrap();
        }
        // Dropping the sender ends the loop once it has drained the batches.
        drop(tx);

        let count = Cell::new(0);
        let on_change = || {
            count.set(count.get() + 1);
            async {}
        };
        watch_loop(&watched, &rx, &CancellationToken::new(), &on_change).await;
        count.get()
    }

    #[test]
    fn create_and_remove_of_any_kind_are_changes() {
        let file = Path::new("/watched/routes");

        for kind in [
            EventKind::Create(CreateKind::Any),
            EventKind::Create(CreateKind::File),
            EventKind::Remove(RemoveKind::Any),
            EventKind::Remove(RemoveKind::File),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
        ] {
            assert!(
                is_change(&event(kind, file), path_is(file.into())),
                "{kind:?}"
            );
        }

        // Renaming a file created before the debounce window over the
        // watched one reports both paths, the watched file second.
        let rename = event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            Path::new("/watched/routes.new"),
        )
        .add_path(file.to_path_buf());
        assert!(is_change(&rename, path_is(file.into())));

        // Renaming the watched file away reports it first.
        let rename_away = event(EventKind::Modify(ModifyKind::Name(RenameMode::Both)), file)
            .add_path(Path::new("/watched/routes.old").to_path_buf());
        assert!(is_change(&rename_away, path_is(file.into())));

        let access = EventKind::Access(AccessKind::Open(AccessMode::Any));
        assert!(!is_change(&event(access, file), path_is(file.into())));

        let other = event(
            EventKind::Remove(RemoveKind::Any),
            Path::new("/watched/other"),
        );
        assert!(!is_change(&other, path_is(file.into())));
    }

    #[test]
    fn any_file_in_a_watched_directory_is_a_change() {
        let dir = Path::new("/watched/crls");

        // A Kubernetes volume swaps its `..data` link to publish new files.
        let swap = event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            Path::new("/watched/crls/..data_tmp"),
        )
        .add_path(Path::new("/watched/crls/..data").to_path_buf());
        assert!(is_change(&swap, path_in(dir.into())));

        let created = event(
            EventKind::Create(CreateKind::File),
            Path::new("/watched/crls/ca.crl"),
        );
        assert!(is_change(&created, path_in(dir.into())));

        // inotify reports the removal of the watched directory itself.
        let removed = event(EventKind::Remove(RemoveKind::Folder), dir);
        assert!(is_change(&removed, path_in(dir.into())));

        let sibling = event(
            EventKind::Create(CreateKind::File),
            Path::new("/watched/crls.new"),
        );
        assert!(!is_change(&sibling, path_in(dir.into())));

        let access = EventKind::Access(AccessKind::Open(AccessMode::Any));
        let read = event(access, Path::new("/watched/crls/ca.crl"));
        assert!(!is_change(&read, path_in(dir.into())));
    }

    #[test]
    fn rescan_is_a_change() {
        let file = Path::new("/watched/routes");

        // inotify reports a queue overflow as a rescan that names no path.
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert!(is_change(&rescan, path_is(file.into())));

        assert!(!is_change(
            &Event::new(EventKind::Other),
            path_is(file.into())
        ));
    }

    #[tokio::test]
    async fn one_batch_triggers_one_reload() {
        let dir = Path::new("/watched");
        let file = Path::new("/watched/routes");
        let other = Path::new("/watched/routes.tmp");

        let deletion = batch([event(EventKind::Remove(RemoveKind::Any), file)]);
        assert_eq!(reloads(path_is(file.into()), vec![deletion]).await, 1);

        let replacement = batch([
            event(EventKind::Remove(RemoveKind::Any), file),
            event(EventKind::Create(CreateKind::Any), file),
        ]);
        assert_eq!(reloads(path_is(file.into()), vec![replacement]).await, 1);

        // A poll scan reports the directory's new write time beside each
        // file it finds created.
        let scan = batch([
            event(
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
                dir,
            ),
            event(EventKind::Create(CreateKind::File), file),
            event(EventKind::Create(CreateKind::File), other),
        ]);
        assert_eq!(reloads(path_is(file.into()), vec![scan]).await, 1);

        let noise = batch([
            event(
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
                dir,
            ),
            event(EventKind::Create(CreateKind::Any), other),
            event(
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                file,
            ),
        ]);
        assert_eq!(reloads(path_is(file.into()), vec![noise]).await, 0);
    }

    #[tokio::test]
    async fn watch_loop_ends_on_cancel_with_live_sender() {
        let (tx, rx) = unbounded();
        let cancel = CancellationToken::new();
        cancel.cancel();

        watch_loop(
            &path_is("/watched/routes".into()),
            &rx,
            &cancel,
            &|| async {},
        )
        .await;
        drop(tx);
    }
}
