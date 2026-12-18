# Unit Test Plan: hardy-async

| Document Info | Details |
| ----- | ----- |
| **Functional Area** | Async Runtime Abstraction |
| **Module** | `hardy-async` |
| **Parent Plan** | N/A — internal infrastructure, no LLR traceability |
| **Test Suite ID** | UTP-ASYNC-01 |
| **Version** | 1.0 |

## 1. Introduction

This document details the unit test cases for the `hardy-async` module. This crate provides runtime-agnostic async primitives used throughout Hardy — task pools, synchronisation primitives, signal handling, and time utilities. Tests target the correctness of lifecycle management, concurrency limiting, and synchronisation semantics.

## 2. Test Cases

### 2.1 TaskPool Lifecycle

*Objective: Verify task spawning, cancellation tokens, and graceful shutdown.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Spawn and Shutdown** | Spawn a cancellation-aware task, shutdown pool, verify task was cancelled. | `tests/task_pool.rs` | `TaskPool::new()`, spawn, `shutdown().await` | Task's cancel token is triggered; shutdown completes. |
| **Child Token Independence** | Cancel a child token without affecting the parent pool. | `tests/task_pool.rs` | `child_token()`, cancel child | Child cancelled; parent pool still operational. |
| **Parent Cancels Child** | Shutdown parent pool and verify child token is also cancelled. | `tests/task_pool.rs` | Spawn on parent, `shutdown().await` | Both parent and child cancel tokens triggered. |
| **Spawn After Shutdown** | Spawn once `shutdown()` has returned. | `tests/task_pool.rs` | `shutdown().await`, then spawn | The task still runs and its handle resolves; a `shutdown()` that already returned did not wait for it. |

### 2.2 BoundedTaskPool Concurrency

*Objective: Verify semaphore-based concurrency limiting.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Concurrency Limit** | Spawn 10 tasks with limit 2 that rendezvous in pairs. | `tests/bounded_task_pool.rs` | `BoundedTaskPool::new(2)`, a barrier of 2 | Peak concurrency == 2, forced by the barrier and capped by the pool. |
| **Default Parallelism** | The default limit is `available_parallelism`. | `tests/bounded_task_pool.rs` | `BoundedTaskPool::default()`, 2N tasks behind a barrier of N | Peak concurrency == N. |
| **Child Token Independence** | Cancel a child token without affecting the pool. | `tests/bounded_task_pool.rs` | `child_token()`, cancel child | Child cancelled; pool still operational. |
| **Parent Cancels Child** | Shutdown the pool and verify the child token is cancelled. | `tests/bounded_task_pool.rs` | `shutdown().await` | Both cancel tokens triggered. |
| **Shutdown Completion** | Spawn 4 tasks that await cancellation, then shutdown. | `tests/bounded_task_pool.rs` | `BoundedTaskPool::new(4)`, `shutdown().await` | Exactly 4 tasks completed when `shutdown` returns. |

### 2.3 sync::Mutex

*Objective: Verify async-aware mutex semantics (wraps `tokio::sync::Mutex` or `std::sync::Mutex`).*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Basic Lock** | Lock, read, modify value. | `tests/sync.rs` | `Mutex::new(42)` | Value readable and writable through guard. |
| **Try Lock** | Non-blocking lock attempt, held vs available. | `tests/sync.rs` | Lock held, try_lock | Returns `None` when held, `Some` when available. |
| **Into Inner** | Consume mutex, extract value. | `tests/sync.rs` | `Mutex::new(99)`, `into_inner()` | Returns 99. |
| **Get Mut** | Mutable reference via exclusive access. | `tests/sync.rs` | `Mutex::new(0)`, `get_mut()` | Value modifiable through `&mut`. |

### 2.4 sync::RwLock

*Objective: Verify reader-writer lock semantics.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Basic Read/Write** | Multiple readers, exclusive writer. | `tests/sync.rs` | `RwLock::new(0)`, read + write | Concurrent reads OK; write exclusive. |
| **Try Locks** | Non-blocking read/write attempts, mutual exclusion. | `tests/sync.rs` | `try_read()`, `try_write()` with locks held | Correct mutual exclusion behaviour. |
| **Into Inner** | Consume rwlock, extract value. | `tests/sync.rs` | `RwLock::new(42)`, `into_inner()` | Returns 42. |
| **Get Mut** | Mutable reference via exclusive access. | `tests/sync.rs` | `RwLock::new(0)`, `get_mut()` | Value modifiable through `&mut`. |

### 2.5 sync::spin::Mutex and sync::spin::RwLock

*Objective: Verify spin-based lock semantics (for O(1) critical sections).*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Spin Mutex Basic** | Lock, read, modify value. | `tests/sync.rs` | `spin::Mutex::new(42)` | Value readable and writable through guard. |
| **Spin Mutex Try Lock** | Non-blocking lock attempt. | `tests/sync.rs` | Lock held, try_lock | Returns `None` when held. |
| **Spin RwLock Basic** | Read and write locks. | `tests/sync.rs` | `spin::RwLock::new(0)` | Read/write semantics correct. |
| **Spin RwLock Try Locks** | Non-blocking read/write attempts. | `tests/sync.rs` | `try_read()`, `try_write()` | Correct mutual exclusion. |

### 2.6 sync::spin::Once

*Objective: Verify one-time initialisation cell semantics.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Basic Init** | Initialise, verify state transitions and value access. | `tests/sync.rs` | `Once::new()`, `call_once()`, `get()` | Value set once, accessible after init. |
| **Idempotent Init** | Second `call_once` does not overwrite. | `tests/sync.rs` | `call_once(10)`, `call_once(20)`, `get()` | Returns 10 (first value). |
| **Default** | Default constructor creates uninitialised cell. | `tests/sync.rs` | `Once::default()`, `get()` | Returns `None`. |
| **Debug Format** | Debug output for uninitialised and initialised states. | `tests/sync.rs` | `format!("{:?}", once)` | `Once(<uninitialized>)`, then `Once(42)`. |
| **Wait When Initialised** | `wait()` on an initialised cell. | `tests/sync.rs` | `call_once(42)`, `wait()` | Returns 42 at once. |
| **Wait Across Threads** | `wait()` races another thread's `call_once`. | `tests/sync.rs` | A barrier releases both threads together | The waiter returns 42 once the other thread initialises. |

### 2.7 Channels

*Objective: Verify the `channel` and `closeable` contracts: ordering, disconnection, fullness, and `close`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Unbounded Never Full** | 10,000 `try_send`s on an unbounded channel. | `tests/channel.rs` | `unbounded()` | Every send accepted; messages drain in FIFO order. |
| **Send After Receiver Dropped** | `send` and `try_send` once the receiver has been dropped. | `tests/channel.rs` | drop `rx` | `SendError(msg)` and `TrySendError::Disconnected(msg)`. |
| **Zero Capacity Rendezvous** | A bounded(0) channel pairs each send with a receive. | `tests/channel.rs` | `bounded(0)` | `try_send` is `Full`; an awaited send is pending until a receive is in progress. |
| **Drain Then Disconnect** | Buffered messages survive the sender's drop. | `tests/channel.rs` | two sends, drop `tx` | Both received, then `RecvError::Disconnected`. |
| **Error Variants Return the Message** | `Full` and `Disconnected` hand the message back. | `tests/channel.rs` | `bounded(1)` | `TrySendError::Full(2)`, then `Disconnected(3)` after the receiver drops. |
| **Round Trip** | Send two, receive two. | `tests/closeable.rs` | `bounded(4)` | Received in order. |
| **Close Rejects Sends** | `send` and `try_send` after `close`. | `tests/closeable.rs` | `close()` on one clone | `SendError(1)`, `TrySendError::Disconnected(1)` on another clone. |
| **Buffered Drain After Close** | Messages buffered before `close` are delivered. | `tests/closeable.rs` | three sends, `close()` | All three received, then `Disconnected`. |
| **Close Visible To Clones** | Every clone sees the close. | `tests/closeable.rs` | `close()` on one of three clones | The others' sends fail. |
| **Close Is Idempotent** | Repeated `close` on other clones changes nothing. | `tests/closeable.rs` | `close()` three times | The buffered message is received once, then `Disconnected` on every `recv`. |
| **Full Is Not Disconnected** | A full buffer reports `Full`. | `tests/closeable.rs` | `bounded(2)`, three `try_send`s | `TrySendError::Full(3)`. |
| **Receiver Drop Disconnects** | Sends fail once the receiver is dropped. | `tests/closeable.rs` | drop `rx` | `send` fails; `try_send` is `Disconnected`. |
| **Recv After Close, Empty** | `recv` on a closed, empty channel. | `tests/closeable.rs` | `close()` | `RecvError::Disconnected`. |
| **Recv After Senders Dropped** | `recv` once every sender has been dropped. | `tests/closeable.rs` | drop `tx` | `RecvError::Disconnected`. |
| **Parked Send Survives Close** | A send parked on a full buffer is not interrupted by `close`. | `tests/closeable.rs` | `bounded(1)`, park a send, `close()`, then `recv` | The parked send completes and its message is received before `Disconnected`. |
| **Len Reports Fill** | `len()` on both ends. | `tests/closeable.rs` | two `try_send`s, one `recv` | 2, then 1, on both ends. |

### 2.8 Notify

*Objective: Verify which notifications are stored and which wake only a registered waiter.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **notify_one Stores a Permit** | `notify_one` before any waiter. | `tests/notify.rs` | `notify_one()`, then poll `notified()` | Ready on the first poll. |
| **notify_waiters Is Lost** | `notify_waiters` before any waiter. | `tests/notify.rs` | `notify_waiters()`, then poll `notified()` | Pending. |
| **notify_waiters Wakes a Registered Waiter** | A waiter created before the call. | `tests/notify.rs` | poll `notified()`, `notify_waiters()` | Pending, then ready. |

### 2.9 time::sleep

*Objective: Verify `sleep` on the paused clock.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Zero and Negative Return at Once** | No timer is registered. | `tests/time.rs` | `sleep(ZERO)`, `sleep(-1s)` under `start_paused` | The paused clock has not moved. |
| **Positive Sleeps the Duration** | The timer fires at the deadline, not before. | `tests/time.rs` | `sleep(5s)`, advance 4 s, then 1 s | Pending after 4 s; ready after 5 s. |

### 2.10 Signal Handling

*Objective: Verify the signal handler task does not hold up shutdown.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Shutdown Unblocks the Handler** | `shutdown()` with no OS signal. | `tests/signal.rs` | `listen_for_cancel(&pool)`, `shutdown().await` | Completes; the timeout only bounds a regression. |

### 2.11 File Watcher

*Objective: Verify the watcher's change filter and its treatment of a rescan, its one callback per debounced batch, and the loop's cancel exit, without a filesystem.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Change Filter** | `is_change_to` on single events. | `watcher.rs` | create and remove of the `Any` and `File` kinds, a data modify, a rename naming the file second, a rename naming it first; an access open; another file's removal | The first seven are changes; the last two are not. |
| **Rescan** | `is_change_to` on a rescan. | `watcher.rs` | an `Other` event flagged `Rescan`, naming no path; an `Other` event without the flag | The first is a change; the second is not. |
| **One Reload per Batch** | Batches through `watch_loop`, then `tx` dropped, which ends the loop. | `watcher.rs` | a deletion; a removal with its re-creation; a directory write-time change beside the file's creation and another file's; a directory write-time change, another file's creation and an access to the file | The callback runs once for each of the first three batches and never for the last. |
| **Ends on Cancel** | The cancel arm with a live sender. | `watcher.rs` | token pre-cancelled | The loop returns. |

### 2.12 spawn! Instrumentation

*Objective: Verify that, with the `instrument` feature, the task's span survives the `info` span filter that hardy-otel's span export applies by default.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Task Span at Info** | Spawn through `spawn!` under a subscriber that enables `info` and coarser, and read the current span inside the task. | `tests/spawn.rs` | `LevelFilter::INFO`, `spawn!(pool, "task", …)` | The task runs inside an enabled span at level `info`. |
| **Task Span with Fields at Info** | As above, through the arm of `spawn!` that takes span fields. | `tests/spawn.rs` | `LevelFilter::INFO`, `spawn!(pool, "task", (n = 1), …)` | The task runs inside an enabled span at level `info`. |

### 2.13 Modules Tested Indirectly

These modules are type aliases with no independent logic to unit-test. They are verified by the tests above and by consuming crates.

| Module | Verified By |
| ----- | ----- |
| `CancellationToken` (type alias) | TaskPool tests (§2.1) |
| `JoinHandle` (type alias) | TaskPool and BoundedTaskPool tests (§2.1, §2.2) |

## 3. Execution & Pass Criteria

* **Command:** `cargo test -p hardy-async --all-features`

* **Pass Criteria:** All 60 tests must return `ok`.

* **Feature Requirements:** The public API tests live under `tests/`, one binary per module. The task pool, channel, Notify and sleep binaries are gated on `tokio`; the general locks in `tests/sync.rs` on `std`; `tests/signal.rs` on `signal`; `tests/spawn.rs` on `instrument`, through `required-features`. The spin locks and `Once` are `no_std` compatible. The watcher tests are inline in `watcher.rs`, since `is_change_to` and `watch_loop` are private, and need `watcher` and `tokio`.
