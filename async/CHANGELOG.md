# Changelog

All notable changes to `hardy-async` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `signal` feature: gates the `signal` module and enables tokio's signal handling. Implies `tokio`.
- `watcher::watch_dir` watches a directory, non-recursively, and calls back when a file in it is created, modified or removed, or when the directory itself is removed or renamed. Events are debounced and batched as for `watch`.

### Changed
- `watcher::watch` starts watching when it is called, not when its future is first polled, and the future it returns no longer borrows the path. A change made between spawning the watch and its first poll was previously missed. Callers that `.await` the call are unaffected.
- **BREAKING:** `signal::listen_for_cancel` now requires the `signal` feature; callers must enable it. The `tokio` feature no longer enables tokio's `signal` feature, so builds without `signal` no longer pull in tokio's signal driver and mio.
- A build with no runtime backend feature enabled now reports a `compile_error!` naming the missing feature ahead of the unresolved-item errors. The API does not vary with the backend: every module is declared whenever any backend is.

### Fixed
- The file watcher calls back when the watched file is created or deleted, whichever `notify` backend reports it. Previously it accepted only the `File` create and remove kinds that inotify and the poll backend report, so under kqueue (macOS) and Windows, which report every removal as `Any`, a deletion never called back; Windows also reports a creation as `Any` when it cannot read the new file's metadata. Under those backends a deletion now calls back, as it already did under inotify and the poll backend, and static routes and TVR log it and keep what is installed. Each debounced batch of events triggers at most one callback, so a file deleted and written again within one debouncer tick reloads once rather than once per event.
- The file watcher calls back when the backend reports that it has dropped events, as inotify does when its queue overflows. Previously such a rescan event counted as no change, so a change among the dropped events was never reloaded.

## [0.2.0]

### Added
- `channel` module: runtime-agnostic bounded/unbounded MPMC channels (`Sender`, `Receiver`, `bounded`, `unbounded`) over flume, gated on the `std` feature.
- `closeable` module: an explicitly-closeable channel variant with `close()` and shared error types.
- `watcher` module (new `watcher` feature): runtime-agnostic filesystem watcher (`WatchMode`, `watch()`).
- `Notify::notify_waiters()` to wake all current waiters; `Once::wait()` to spin until a cell is initialised.

### Changed
- **BREAKING:** bumped `spin` 0.10 → 0.12. `sync::spin` re-exports the spin guard types, and `Mutex::lock`/`try_lock` now return `MutexGuard<'_, T, spin::Spin>` — breaking for callers naming the re-exported guard types or pinning `spin`.
- Made the file watcher runtime-agnostic and decoupled its config from the runtime watch mode.
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
