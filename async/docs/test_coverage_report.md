# hardy-async Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-async` |
| **Crate version** | `0.2.0` |
| **Standard** | N/A -- internal infrastructure |
| **Test Plans** | [`UTP-ASYNC-01`](unit_test_plan.md) |

## 1. Functional Coverage Summary

The `hardy-async` crate has no formal LLRs -- it is internal infrastructure. The table below maps functional areas to their verification status. All functional areas verified (17 pass).

| Area | Feature | Result | Test |
| :--- | :--- | :--- | :--- |
| **TaskPool** | Spawn and graceful shutdown | Pass | `tests/task_pool.rs::shutdown_cancels_and_joins_a_spawned_task` |
| **TaskPool** | Spawn after shutdown still runs | Pass | `tests/task_pool.rs::spawn_after_shutdown_still_runs_the_task` |
| **TaskPool** | Child token independent cancellation | Pass | `tests/task_pool.rs::cancelling_a_child_token_leaves_the_pool_running` |
| **TaskPool** | Parent cancellation cascades to child | Pass | `tests/task_pool.rs::shutdown_cancels_the_child_tokens` |
| **BoundedTaskPool** | Concurrency limit enforced | Pass | `tests/bounded_task_pool.rs::the_pool_admits_at_most_its_limit` |
| **BoundedTaskPool** | Default uses available parallelism | Pass | `tests/bounded_task_pool.rs::the_default_limit_is_the_available_parallelism` |
| **BoundedTaskPool** | Graceful shutdown completes all tasks | Pass | `tests/bounded_task_pool.rs::shutdown_waits_for_every_task` |
| **BoundedTaskPool** | Child and parent cancellation | Pass | `tests/bounded_task_pool.rs::cancelling_a_child_token_leaves_the_pool_running`, `shutdown_cancels_the_child_tokens` |
| **channel** | FIFO, disconnection, rendezvous, error variants | Pass | `tests/channel.rs::unbounded_try_send_never_full`, `unbounded_send_fails_after_receiver_dropped`, `bounded_zero_is_rendezvous`, `recv_disconnects_after_drain`, `try_send_error_variants_return_the_message` |
| **closeable** | Close semantics, drain, fullness, `len` | Pass | `tests/closeable.rs::send_recv_round_trip`, `close_rejects_subsequent_send`, `close_rejects_subsequent_try_send`, `buffered_messages_drain_then_disconnect`, `close_visible_to_clones`, `close_is_idempotent_across_clones`, `try_send_full_distinct_from_disconnected`, `dropping_receiver_disconnects_sender`, `recv_disconnects_on_close_with_empty_buffer`, `recv_disconnects_when_all_senders_dropped`, `parked_send_survives_close`, `len_reports_buffer_fill` |
| **sync::Mutex** | Lock, try\_lock, into\_inner, get\_mut | Pass | `tests/sync.rs::general::mutex_basic`, `mutex_try_lock`, `mutex_into_inner`, `mutex_get_mut` |
| **sync::RwLock** | Read, write, try\_read, try\_write, into\_inner, get\_mut | Pass | `tests/sync.rs::general::rwlock_basic`, `rwlock_try_locks`, `rwlock_into_inner`, `rwlock_get_mut` |
| **sync::spin::Mutex / RwLock** | Spinlock lock, try\_lock, read, write, into\_inner, get\_mut | Pass | `tests/sync.rs::spin::mutex_basic`, `mutex_try_lock`, `mutex_into_inner`, `mutex_get_mut`, `rwlock_basic`, `rwlock_try_locks`, `rwlock_into_inner`, `rwlock_get_mut` |
| **sync::spin::Once** | Initialisation, idempotency, default, debug, wait | Pass | `tests/sync.rs::spin::once_basic`, `once_multiple_calls`, `once_default`, `once_debug`, `once_wait_returns_immediately_when_initialized`, `once_wait_returns_value_initialized_by_another_thread` |
| **Notify** | Stored and lost notifications, registered waiter | Pass | `tests/notify.rs::notify_one_before_waiter_stores_permit`, `notify_waiters_before_waiter_is_lost`, `notify_waiters_wakes_registered_waiter` |
| **time::sleep** | Early return, exact deadline | Pass | `tests/time.rs::sleep_zero_and_negative_return_without_sleeping`, `sleep_positive_sleeps_for_the_requested_duration` |
| **signal** | Shutdown does not wait for a signal | Pass | `tests/signal.rs::shutdown_unblocks_signal_handler` |
| **watcher** | Change filter, rescan, one callback per batch, poll backend kinds, cancel exit, relative path | Pass | `watcher.rs::create_and_remove_of_any_kind_are_changes`, `rescan_is_a_change`, `one_batch_triggers_one_reload`, `poll_watcher_create_and_remove_are_changes`, `watch_loop_ends_on_cancel_with_live_sender`, `relative_path_is_made_absolute` |

## 2. Test Inventory

### Integration Tests (`tests/`)

54 test functions in 8 binaries, one per module, through the public API.

| Binary | Tests | Scope |
| :--- | :--- | :--- |
| `tests/task_pool.rs` | 4 | Spawn and shutdown, spawn after shutdown, child token independence, parent cancels child |
| `tests/bounded_task_pool.rs` | 5 | Concurrency limit and default limit measured behind a barrier, shutdown completion, child token independence, parent cancels child |
| `tests/channel.rs` | 5 | Unbounded never full, send after receiver dropped, zero-capacity rendezvous, drain then disconnect, error variants return the message |
| `tests/closeable.rs` | 12 | Round trip, close rejects sends, buffered drain after close, close visible to clones and idempotent, full is not disconnected, receiver drop, recv after close or after senders dropped, parked send survives close, `len` |
| `tests/sync.rs` | 22 | The lock contract (basic, try, into\_inner, get\_mut) for `sync::Mutex`/`RwLock` and `sync::spin::Mutex`/`RwLock` through one macro; `Once` initialisation, idempotency, default, debug, and `wait` on and across threads |
| `tests/notify.rs` | 3 | `notify_one` stores a permit, `notify_waiters` is lost without a waiter, `notify_waiters` wakes a registered waiter |
| `tests/time.rs` | 2 | Zero and negative durations return without a timer; a positive sleep is ready exactly at its deadline, on the paused clock |
| `tests/signal.rs` | 1 | `shutdown()` completes without an OS signal |

### Unit Tests

6 test functions, inline in `watcher.rs` because `is_change_to`, `watch_loop` and `file_and_dir` are private: `create_and_remove_of_any_kind_are_changes`, `rescan_is_a_change`, `one_batch_triggers_one_reload`, `poll_watcher_create_and_remove_are_changes`, `watch_loop_ends_on_cancel_with_live_sender`, `relative_path_is_made_absolute`.

### Modules Without Tests

| Module | Reason |
| :--- | :--- |
| `spawn.rs` | Macro -- exercised indirectly by `signal.rs` and all consuming crates |
| `cancellation_token.rs` | Type alias -- tested through TaskPool tests |
| `join_handle.rs` | Type alias -- tested through TaskPool and BoundedTaskPool tests |

## 3. Coverage vs Plan

Cross-reference against [`UTP-ASYNC-01`](unit_test_plan.md):

| Area | Tests | Status |
| :--- | :--- | :--- |
| TaskPool lifecycle (spawn, cancel, shutdown) | 4 | Complete |
| Hierarchical cancellation | 4 | Complete |
| Bounded concurrency | 3 | Complete |
| Channels (`channel`, `closeable`) | 17 | Complete |
| sync::Mutex | 4 | Complete |
| sync::RwLock | 4 | Complete |
| sync::spin::Mutex | 4 | Complete |
| sync::spin::RwLock | 4 | Complete |
| sync::spin::Once | 6 | Complete |
| Notify | 3 | Complete |
| time::sleep | 2 | Complete |
| Signal handling | 1 | Complete |
| File watcher | 6 | Complete |
| spawn! macro | 0 | Indirect (via consumers) |
| **Total** | **60** | |

## 4. Line Coverage

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The snapshot below is from the crate version in the header.

```
cargo llvm-cov test --package hardy-async --lcov --output-path lcov.info --html
lcov --summary lcov.info
```

Results (from the workspace-wide run):

```
  lines......: 76.1% (534 of 702 lines)
  functions..: 6.7% (139 of 2065 functions)
```

Line coverage is for production code only (test modules excluded). Function count is inflated by generic monomorphisation.

Per-file breakdown:

| File | Covered | Total | Coverage | Notes |
| :--- | :--- | :--- | :--- | :--- |
| `lib.rs` | 3 | 3 | 100% | Re-exports only |
| `sync/mod.rs` | 102 | 105 | 97% | Mutex + RwLock wrappers |
| `bounded_task_pool.rs` | 138 | 142 | 97% | Semaphore-based pool |
| `sync/spin.rs` | 112 | 124 | 90% | Spin-based Mutex, RwLock, Once |
| `task_pool.rs` | 66 | 76 | 87% | Core task pool + cancel token |
| `notify.rs` | 0 | 12 | 0% | Tests in `tests/notify.rs` postdate this run |
| `signal.rs` | 0 | 19 | 0% | `tests/signal.rs` postdates this run; signal delivery itself needs a process |
| `time.rs` | 0 | 8 | 0% | Tests in `tests/time.rs` postdate this run |
| `watcher.rs` | 0 | 71 | 0% | The watcher tests postdate this run |

The figures predate the tests under `tests/` and the watcher tests; rerun the command block above to refresh them.

## 5. Test Infrastructure

The public API tests live under `tests/`, one binary per module, and see the crate as a consumer does; the watcher's tests are inline because `is_change_to`, `watch_loop` and `file_and_dir` are private. No external test helpers, fixtures, or mock types are used.

- The task pool, channel, Notify and sleep binaries are gated on the `tokio` feature; `tests/signal.rs` on `signal`; the general locks in `tests/sync.rs` on `std`. The spin locks and `Once` are `no_std` compatible.
- Every wait synchronises on the event itself: pool tests rendezvous on a barrier and await cancellation; channel, Notify and sleep tests poll pinned futures; the sleep tests run on the paused clock.
- The poll backend test watches a `tempfile` directory and calls `PollWatcher::poll` by hand, so it never waits on the poll interval.
- The dev-dependency on tokio adds `rt-multi-thread`, which the doctests' `Runtime::new()` needs, and `test-util`, which the paused clock needs.

## 6. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| spawn! macro | No direct tests | Low | Macro is exercised by `signal.rs` and all consuming crates |
| Signal delivery | The handler's reaction to a real SIGTERM or Ctrl+C is not tested | Low | Needs a process-level harness; `tests/signal.rs` covers shutdown without a signal |
| Panic abort behaviour | Not tested | Low | TaskPool aborts on task panic; testing would require process-level harness |

## 7. Conclusion

The `hardy-async` crate has 60 tests: 54 under `tests/` through the public API and 6 inline for the watcher's private `is_change_to`, `watch_loop` and `file_and_dir`. Every module with logic of its own is covered: the task pools' shutdown and concurrency bound, both channel flavours' close and disconnection contracts, the locks and `Once`, `Notify`'s stored and lost notifications, `sleep`'s early return and exact deadline, shutdown with the signal handler installed, and the watcher's change filter, its treatment of a rescan, its one callback per batch, the poll backend's event kinds and the absolute path it watches for a relative one. The last measured line coverage, 76.1% (534/702 lines), predates the channel, Notify, sleep, signal and watcher tests.
