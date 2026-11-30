# Changelog

All notable changes to `hardy-async` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `signal` feature: gates the `signal` module and enables tokio's signal handling. Implies `tokio`.

### Changed
- **BREAKING:** `signal::listen_for_cancel` now requires the `signal` feature; callers must enable it. The `tokio` feature no longer enables tokio's `signal` feature, so builds without `signal` no longer pull in tokio's signal driver and mio.
- A build with no runtime backend feature enabled now reports a `compile_error!` naming the missing feature ahead of the unresolved-item errors. The API does not vary with the backend: every module is declared whenever any backend is.

### Fixed
- The file watcher calls back when the watched file is created or deleted, whichever `notify` backend reports it. Previously it accepted only the `File` create and remove kinds that inotify reports, so the poll backend (`WatchMode::Poll`) and Windows, which report `Any`, missed a file created or restored after startup and a deletion, and kqueue (macOS) missed the deletion of a file it found after startup. Under those backends a deletion now calls back, as it already did under inotify, and static routes and TVR log it and keep what is installed. Each debounced batch of events triggers at most one callback, so a file deleted and written again within one debouncer tick reloads once rather than once per event.
- The file watcher makes a relative path absolute against the current directory. Previously a relative path never matched the absolute paths that inotify, kqueue and Windows report, so under `WatchMode::Native` a BPSec key file or TVR contact plan configured by a relative path was never reloaded. A bare file name, whose parent is the empty path, was reloaded under neither mode, since the poll backend cannot watch the empty path. Static routes were unaffected: the server makes their path absolute before watching it.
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
