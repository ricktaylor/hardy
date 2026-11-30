//! File watcher with debouncing.
//!
//! Monitors a single file for changes (create, modify, remove) and calls
//! a callback. Supports native OS events and periodic polling (for Docker).

use core::{future::Future, time::Duration};
use std::path::{Path, PathBuf, absolute};

use flume::{Receiver, Sender, unbounded};
use futures::FutureExt;
use notify::{Config, Event, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher};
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
/// The debouncer ticks every 250 ms and, at each tick, passes on as one
/// batch the events that arrived at least one second earlier. `on_change`
/// is called at most once per batch, so writes spread over more than one
/// tick can call it more than once.
///
/// One batch can report both the removal of the file and its re-creation,
/// as when it is deleted and written again within one debouncer tick. So
/// `on_change` must read the file as it is when called, and treat a
/// missing file as a change.
///
/// The watcher monitors the file's parent directory (non-recursive) and
/// filters events to only the target file. A watch on the file itself
/// would end when a rename replaces the file. A relative `path` is made
/// absolute against the current directory when `watch` is called. Runs
/// until `cancel` is triggered.
pub async fn watch<F, Fut>(path: &Path, mode: WatchMode, cancel: CancellationToken, on_change: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (path, dir) = file_and_dir(path);
    let (tx, rx) = unbounded();

    // A debouncer stops watching when it is dropped, so each arm holds its
    // own until the loop ends.
    match mode {
        WatchMode::Native => {
            let _debouncer = debouncer::<RecommendedWatcher>(&dir, Config::default(), tx);
            watch_loop(&path, &rx, &cancel, &on_change).await;
        }
        WatchMode::Poll => {
            let config = Config::default().with_poll_interval(Duration::from_secs(2));
            let _debouncer = debouncer::<PollWatcher>(&dir, config, tx);
            watch_loop(&path, &rx, &cancel, &on_change).await;
        }
    }
}

/// Starts watching `dir` with a `W` watcher behind a debouncer that sends
/// each batch of events to `tx`.
fn debouncer<W: Watcher>(
    dir: &Path,
    config: Config,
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

    let mut debouncer = new_debouncer_opt::<_, W, RecommendedCache>(
        Duration::from_secs(1),
        None,
        callback,
        RecommendedCache::new(),
        config,
    )
    .trace_expect("Failed to create file watcher");

    debouncer
        .watch(dir, RecursiveMode::NonRecursive)
        .trace_expect("Failed to watch directory");

    debouncer
}

/// Returns `path` made absolute, and its parent directory.
///
/// The native backends report events under the absolute form of the
/// watched directory, so a relative `path` would match no event. A bare
/// file name has the empty path as its parent, which the poll backend
/// cannot watch.
fn file_and_dir(path: &Path) -> (PathBuf, PathBuf) {
    let path = absolute(path).trace_expect("Failed to make the watched file's path absolute");
    let dir = path
        .parent()
        .expect("watched file has no parent directory")
        .to_owned();
    (path, dir)
}

async fn watch_loop<F, Fut>(
    path: &Path,
    rx: &Receiver<Vec<DebouncedEvent>>,
    cancel: &CancellationToken,
    on_change: &F,
) where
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
                    if events.iter().any(|e| is_change_to(e, path)) {
                        on_change().await;
                    }
                }
            },
            _ = cancel.cancelled().fuse() => break,
        }
    }
}

/// Returns `true` if `event` reports `path` being created, modified or
/// removed.
///
/// Any create or remove kind counts: inotify reports `File`, while the poll
/// and Windows backends report `Any`, as kqueue does for removals. Access
/// events never count, so the reload's own opening of the file does not
/// trigger another reload.
///
/// A rescan counts as well: a backend sends one, naming no path, when it
/// has dropped events, as inotify does when its queue overflows.
fn is_change_to(event: &Event, path: &Path) -> bool {
    if event.need_rescan() {
        return true;
    }

    // Every kind is named, so a kind added to `EventKind` does not compile
    // until it is placed.
    match event.kind {
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
            event.paths.iter().any(|p| p == path)
        }
        EventKind::Access(_) | EventKind::Any | EventKind::Other => false,
    }
}

#[cfg(all(test, feature = "tokio"))]
mod tests {
    use core::cell::Cell;
    use std::{
        env::current_dir,
        fs::{File, remove_file},
        time::Instant,
    };

    use notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind,
        RenameMode,
    };
    use tempfile::tempdir;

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

    async fn reloads(path: &Path, batches: Vec<Vec<DebouncedEvent>>) -> usize {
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
        watch_loop(path, &rx, &CancellationToken::new(), &on_change).await;
        count.get()
    }

    // The poll watcher also reports the directory's own changes, which are skipped.
    fn next_event_for(rx: &Receiver<notify::Result<Event>>, path: &Path) -> Event {
        loop {
            // the timeout only bounds a regression
            let event = rx
                .recv_timeout(Duration::from_secs(30))
                .expect("no event from the poll watcher")
                .expect("poll watcher reported an error");
            if event.paths.iter().any(|p| p == path) {
                return event;
            }
        }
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
            assert!(is_change_to(&event(kind, file), file), "{kind:?}");
        }

        // Renaming a file created before the debounce window over the
        // watched one reports both paths, the watched file second.
        let rename = event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            Path::new("/watched/routes.new"),
        )
        .add_path(file.to_path_buf());
        assert!(is_change_to(&rename, file));

        let access = EventKind::Access(AccessKind::Open(AccessMode::Any));
        assert!(!is_change_to(&event(access, file), file));

        let other = event(
            EventKind::Remove(RemoveKind::Any),
            Path::new("/watched/other"),
        );
        assert!(!is_change_to(&other, file));
    }

    #[test]
    fn rescan_is_a_change() {
        let file = Path::new("/watched/routes");

        // inotify reports a queue overflow as a rescan that names no path.
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert!(is_change_to(&rescan, file));

        assert!(!is_change_to(&Event::new(EventKind::Other), file));
    }

    #[tokio::test]
    async fn one_batch_triggers_one_reload() {
        let dir = Path::new("/watched");
        let file = Path::new("/watched/routes");
        let other = Path::new("/watched/routes.tmp");

        let deletion = batch([event(EventKind::Remove(RemoveKind::Any), file)]);
        assert_eq!(reloads(file, vec![deletion]).await, 1);

        let replacement = batch([
            event(EventKind::Remove(RemoveKind::Any), file),
            event(EventKind::Create(CreateKind::Any), file),
        ]);
        assert_eq!(reloads(file, vec![replacement]).await, 1);

        // A poll scan reports the directory's new write time beside the
        // file's creation.
        let scan = batch([
            event(
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
                dir,
            ),
            event(EventKind::Create(CreateKind::Any), file),
        ]);
        assert_eq!(reloads(file, vec![scan]).await, 1);

        let noise = batch([
            event(EventKind::Create(CreateKind::Any), other),
            event(
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                file,
            ),
        ]);
        assert_eq!(reloads(file, vec![noise]).await, 0);
    }

    #[tokio::test]
    async fn watch_loop_ends_on_cancel_with_live_sender() {
        let (tx, rx) = unbounded();
        let cancel = CancellationToken::new();
        cancel.cancel();

        watch_loop(Path::new("/watched/routes"), &rx, &cancel, &|| async {}).await;
        drop(tx);
    }

    #[test]
    fn poll_watcher_create_and_remove_are_changes() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("routes");

        let (tx, rx) = unbounded();
        let handler = move |res: notify::Result<Event>| {
            let _ = tx.send(res);
        };
        let mut watcher =
            PollWatcher::new(handler, Config::default().with_manual_polling()).unwrap();
        watcher
            .watch(dir.path(), RecursiveMode::NonRecursive)
            .unwrap();

        File::create(&file).unwrap();
        watcher.poll().unwrap();
        let creation = next_event_for(&rx, &file);
        assert_eq!(creation.kind, EventKind::Create(CreateKind::Any));
        assert!(is_change_to(&creation, &file));

        remove_file(&file).unwrap();
        watcher.poll().unwrap();
        let removal = next_event_for(&rx, &file);
        assert_eq!(removal.kind, EventKind::Remove(RemoveKind::Any));
        assert!(is_change_to(&removal, &file));
    }

    #[test]
    fn relative_path_is_made_absolute() {
        let cwd = current_dir().unwrap();
        assert_eq!(
            file_and_dir(Path::new("conf/routes.toml")),
            (cwd.join("conf/routes.toml"), cwd.join("conf"))
        );
        assert_eq!(
            file_and_dir(Path::new("routes.toml")),
            (cwd.join("routes.toml"), cwd)
        );
    }
}
