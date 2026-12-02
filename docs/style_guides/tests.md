# Test Style Guide

**Scope.** How tests in the Hardy workspace synchronise, where they live, and what makes them trustworthy. The [test strategy](../test_strategy.md) covers the overall approach. A test that breaks a rule is a defect even while it passes. Apply the rules to tests you are writing or changing; never sweep the suite.

## Synchronisation

### T1 Never order two operations with a sleep or timing margin; synchronise on the event itself

Not `tokio::time::sleep`, not `std::thread::sleep`, not any "give it a moment" delay; no duration is acceptable, `10ms` as much as `2s`. Choose from this toolbox, in order of preference:

1. **A signal the code under test raises**: a channel, `watch`, `Notify`, or oneshot that the production code (or a mock it drives) sends at the moment of interest.
2. **A capacity-1 channel rendezvous**: the second send blocks until the consumer has taken the first item, proving the consumer is inside the section under test.
3. **A `Barrier`** when N tasks must all reach a point before any proceeds.
4. **Bind-before-spawn** for servers: bind the listener, then hand the bound socket to the serving task, so no client can connect before the server is listening.

**Why.** A delay encodes a guess about how long another task takes instead of observing that it finished: it fails on a slow machine and wastes wall-clock on a fast one.

**Do.**

```rust
// RIGHT: a capacity-1 rendezvous, the second send returns only once the
// consumer has taken the first item, so it is provably inside sink.send
let (tx, mut rx) = channel::bounded(1);
tx.send(Segment::Next(head)).await.unwrap();
let handle = tokio::spawn(async move { sink.send(&mut rx).await });
tx.send(Segment::Next(tail)).await.unwrap();
registration.unregister().await;
```

**Don't.**

```rust
// WRONG: a fixed delay standing in for "the consumer has parked on the next pull"
let handle = tokio::spawn(async move { sink.send(&mut rx).await });
tokio::time::sleep(Duration::from_millis(100)).await; // hope it parked
registration.unregister().await;
```

**Check.** `grep -rnE '(time::|thread::)sleep\(' --include='*.rs' */tests tests/` prints nothing; search inline `#[cfg(test)]` modules the same way.

### T2 Expose an otherwise unobservable private transition through a minimal `#[cfg(test)]` hook

A hook is an accessor or a signal channel on the type under test. `Sender::state()` in `bpa/src/storage/channel.rs` is the pattern: a `#[cfg(test)]` method exposing the atomic state so a test can wait for it. A decorator that signals on a state write (a metadata-store wrapper firing a channel when a bundle is parked) is the same idea one level up.

### T3 Use `timeout()` only as a generous regression bound on an event-driven wait, and say so in a comment

Applies to `tokio::time::timeout` and any other deadline. Generous means seconds, sized so it cannot fire on correct code on a slow machine. A timeout sized so a step "should finish in time" is forbidden. The comment is `the timeout only bounds a regression`.

**Why.** A timeout whose duration is load-bearing for correctness is a `sleep` wearing a different type.

**Do.**

```rust
// The timeout only bounds a regression; correct code completes at once.
let event = tokio::time::timeout(Duration::from_secs(5), events_rx.recv_async())
    .await
    .expect("delivery event never arrived")
    .unwrap();
```

### T4 Assert absence only after a real barrier, never after a quiet window

A barrier is a completed operation after which everything the code was going to do has happened: `bpa.shutdown().await` joins the worker pool; a channel drained to disconnect is one too. Assert the receiver is empty after the barrier.

**Why.** A quiet window proves only that the window was too short.

### T5 Drive time-dependent behaviour on the paused clock

Time-dependent behaviour is anything that depends on elapsed time: keepalives, idle timeouts, retry backoff, bundle expiry. Use `#[tokio::test(start_paused = true)]` and `tokio::time::advance`; never test a timeout by letting it elapse.

**Why.** `start_paused` freezes the clock and auto-advances it only when every task is idle, so timers fire at an exact virtual instant and the test costs no real time.

**Do.**

```rust
#[tokio::test(start_paused = true)]
async fn keepalive_fires_at_the_interval() {
    // ... set up ...
    tokio::time::advance(KEEPALIVE_INTERVAL).await;
    // assert the keepalive was sent, exactly, instantly
}
```

## Isolation

### T6 Share no ambient state between tests

The namespaces that bite are ports (T7), the filesystem (T8), and process-global environment variables (T9).

**Why.** Tests run concurrently and in-process.

### T7 Bind ports with `:0` and read back the OS-assigned port

**Why.** A fixed port collides with a concurrent test or a leftover process, and in the ephemeral range the collision is silent.

### T8 Use a per-process temp directory, never a fixed path

Suffix the path with `std::process::id()`, or hold a `tempfile::tempdir` handle.

**Why.** A fixed path lets a crashed prior run's state replay into this one, which is especially dangerous with storage backends that recover on startup.

**Check.** `grep -rn --include='*.rs' '"/tmp/' --exclude-dir=target --exclude-dir=.cargo .`; any hit in test code is a violation.

### T9 Set and clear a process-global env var through an RAII guard in a `#[serial]` test

**Why.** Without the guard, a panicking assertion leaks the variable into the next `#[serial]` test.

**Do.**

```rust
struct EnvGuard(&'static str);
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: single-threaded #[serial] test.
        unsafe { std::env::remove_var(self.0) };
    }
}
```

## Assertions

### T10 Write only tests that a single-line mutation of the production code would fail

Before writing the assertions, name the mutation that would make the behaviour wrong and confirm the test then fails; if no mutation fails it, do not write it. "It did not panic" is not a behaviour, and neither is `assert!(expected >= 1)` on a `NonZero`.

**Why.** A test that cannot fail passes while the behaviour it names is broken.

### T11 Exercise the real production path, never a re-implementation of it

A cache-eviction test calls the real cache, not a `BTreeSet` that mimics it; a router test calls the real router.

**Why.** A test that mirrors the code passes in lockstep with a bug.

### T12 Assert the exact value or typed error variant, not its shape

Shape means a bare `is_err()` / `is_some()` or a `to_string().contains("...")` on an error message. If the typed variant is buried in an opaque wrapper, give the error type a reachable variant rather than fall back to string matching.

**Why.** A bare `is_err()` / `is_some()` passes for the wrong error, and a `to_string().contains("...")` passes for any error that shares a word.

**Do.**

```rust
matches!(err, Error::InvalidCrc(_))
```

**Don't.**

```rust
result.is_err()
```

**Check.** `grep -rn --include='*.rs' -E 'assert!\([^;]*\.is_(err|some)\(\)\)|to_string\(\)\.contains\(' --exclude-dir=target --exclude-dir=.cargo .`; any hit in test code is a violation.

### T13 Assert the field under test

When a bundle, message, or struct can differ in more than one way, neither "something arrived" nor a non-zero count asserts the field.

## Placement

### T14 Put tests of the public API in the crate's `tests/` directory

Integration tests are the default; `tests/` is a sibling of `src/`.

**Why.** They compile as separate crates and see only the public surface, which keeps them honest about what the crate exposes.

### T15 Use an inline `#[cfg(test)] mod tests` only for tests that need private access

The module is `#[cfg(test)] mod tests { use super::*; ... }` at the bottom of the source file; this is the one expected `use super::*;`.

### T16 Never create a dedicated test or fixture file under `src/`

Not `src/tests.rs`, `src/test_util.rs`, or a sibling `*_tests.rs`. When a test module grows large, move its public-API tests to `tests/` (T14) and keep the internal ones inline (T15).

**Exceptions.** A dedicated test-harness crate, for example a `tests/` workspace member that exists solely to provide a reusable suite across backends.

**Check.** `find . -path ./target -prune -o -path ./.cargo -prune -o \( -path '*/src/tests.rs' -o -path '*/src/test_util.rs' -o -path '*/src/*_tests.rs' \) -print`; must print nothing.

### T17 Keep shared fixtures in an inline `#[cfg(test)] pub mod tests`, cross-imported by path

A fixture used across the crate (an ephemeral-loopback helper) lives in `lib.rs`'s tests module; a fixture specific to one behaviour (a mock sink, a recording double) lives in the tests module of the file that owns that behaviour.

**Why.** The fixture stays beside the code it doubles without a standalone `src/` test file (T16).

**Do.**

```rust
use crate::session::tests::MockSink;
```

### T18 Put fixtures shared between integration-test binaries in `tests/common/mod.rs`

Each test file that needs them declares `mod common;`. Head the module with `#![allow(dead_code)]` and a comment saying why: each binary uses a different subset of the fixtures.

**Why.** Each file directly under `tests/` compiles as its own crate, so inline fixtures cannot be cross-imported there, while cargo does not treat the `tests/common/` subdirectory as a test binary.

## Conventions

### T19 Name test functions in `snake_case` after the scenario under test

### T20 Do not add rustdoc to test functions or test helpers

### T21 Give new wire-facing parsing code a fuzz target

Wire-facing code is parsers and protocol stream handlers; fuzz targets live under the crate's `fuzz/` directory.

## Cryptographic values

### T22 Never hard-code a cryptographic value; generate immaterial ones with the crate's randomness helper

Literal keys, IVs, and salts are forbidden everywhere, `#[cfg(test)]` modules included. An immaterial value is one the assertion does not depend on (a round trip with whatever key was used, a rejection that fires before the key is read); it MUST be generated at the length the algorithm requires.

**Exceptions.** Exactly one: a key MAY be hard-coded when the expected bytes were produced outside the test with that exact key (a spec appendix, a conformance/PICS vector, an interop capture). Then the key is pinned data and stays verbatim. If the test itself produces everything it checks, nothing pins the key and it MUST be generated. There is no third case.

### T23 Pass a generated value explicitly to every path that must agree on it; generate and `assert_ne!` values that must differ

When two paths must use the same key (sign, then verify), bind it once and pass it to both; helpers take the key as a parameter. Never memoize a generating fixture into a process-global to make ambient calls agree. When a test needs two distinct values (a wrong-key rejection), generate both and `assert_ne!` them; distinctness is structural, never two magic literals.

**Why.** A memoized generating fixture is the shared ambient state T6 forbids, and it hides the dependency.

## Before handing back

- [ ] Does every wait synchronise on the event itself, with no sleep or timing margin (T1, T2)?
- [ ] Is every `timeout()` a generous hang failsafe on an event-driven wait, with the "only bounds a regression" comment (T3)?
- [ ] Does every absence assertion follow a real barrier such as a completed `shutdown().await`, not a quiet window (T4)?
- [ ] Does time-dependent behaviour run under `start_paused` with `tokio::time::advance`, with no timeout tested by letting it elapse (T5)?
- [ ] Are ports bound with `:0`, temp directories per-process, and env vars in `#[serial]` tests RAII-guarded (T7, T8, T9)?
- [ ] Does the test call the real production path and assert the exact value or typed error variant of the field under test (T11, T12, T13)?
- [ ] Are public-API tests in `tests/`, private-access tests inline, and no new test or fixture file under `src/` (T14, T15, T16)?
- [ ] Does new wire-facing parsing code have a fuzz target (T21)?
- [ ] Is every literal key, IV, or salt pinned to bytes produced outside the test with that exact key (T22)?
- [ ] Are generated values that must agree passed explicitly, and values that must differ generated and `assert_ne!`d (T23)?
