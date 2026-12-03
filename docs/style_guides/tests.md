# Test Style Guide

**Scope.** How tests in the Hardy workspace synchronise, where they live, and what makes them trustworthy; read before writing or changing a test. The [test strategy](../test_strategy.md) covers the overall approach. A rule names its source or says "project rule". Apply the rules to tests you are writing or changing; never sweep the suite.

## Synchronisation

### T1 MUST NOT order two operations with a sleep or timing margin; synchronise on the event itself

Project rule. No `tokio::time::sleep`, no `std::thread::sleep`, no duration of any size as a way of waiting for another task. In order of preference: a signal the code under test raises (a channel, `watch`, `Notify`, oneshot); a capacity-1 channel rendezvous; a `Barrier`; for a server, binding the listener before spawning it.

**Why.** A delay guesses how long another task takes instead of observing that it finished.

**Do.**

```rust
// The task completes the oneshot when its work is done.
let (done_tx, done_rx) = oneshot::channel();
tokio::spawn(async move {
    worker.run().await;
    done_tx.send(()).unwrap();
});
done_rx.await.unwrap();
assert_eq!(store.len(), 1);
```

**Don't.**

```rust
tokio::spawn(async move { worker.run().await });
tokio::time::sleep(Duration::from_millis(100)).await;
assert_eq!(store.len(), 1);
```

**Exceptions.** `sleep` on a paused clock (T5) is not a wait; it moves virtual time.

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r grep -nE '\b(time::|thread::)?sleep\('` prints nothing outside a `start_paused` test.

### T2 SHOULD expose an otherwise unobservable private transition through a minimal `#[cfg(test)]` hook

Project rule. An accessor or a signal channel on the type under test, such as a `#[cfg(test)]` method exposing an atomic state so a test can wait for it.

### T3 MUST use `timeout()` only as a generous regression bound on an event-driven wait, and say so in a comment

Project rule. Generous means seconds, so it cannot fire on correct code on a slow machine; a timeout sized so a step "should finish in time" is a sleep in another type. The comment is `the timeout only bounds a regression`.

**Do.**

```rust
// The timeout only bounds a regression; correct code completes at once.
let event = tokio::time::timeout(Duration::from_secs(5), events_rx.recv_async())
    .await
    .expect("delivery event never arrived")
    .unwrap();
```

### T4 MUST assert absence only after a real barrier, never after a fixed delay

Project rule. A barrier is a completed operation after which everything the code was going to do has happened: `shutdown().await`, a channel drained to disconnect. A delay proves only that the delay was too short.

### T5 MUST drive time-dependent behaviour on the paused clock

`#[tokio::test(start_paused = true)]`; move the clock with `tokio::time::sleep`, which tokio recommends over `advance` when timers must fire in order, or with `advance` for a single jump. Never let a real timeout elapse.

**Do.**

```rust
#[tokio::test(start_paused = true)]
async fn keepalive_fires_at_the_interval() {
    // On a paused clock, sleep advances the clock to the next timer.
    tokio::time::sleep(KEEPALIVE_INTERVAL).await;
    // Assert that the keepalive was sent at exactly this instant.
}
```

## Isolation

### T6 MUST NOT share state between tests

Tests run in parallel threads (Book ch. 11); the namespaces that bite are ports (T7), the filesystem (T8), and environment variables (T9).

### T7 MUST bind ports with `:0` and read back the OS-assigned port

A fixed port collides with a concurrent test; std's own `TcpListener::local_addr` example binds `:0`.

### T8 MUST use a per-process temp directory, never a fixed path

`env::temp_dir()` plus a unique name, as std's test helpers do; here, a `std::process::id()` suffix or a `tempfile::tempdir` handle. A path literal that is only parsed as input is not a violation.

**Check.** `git grep -nE '(File::create|create_dir(_all)?|fs::write)\(\s*"/tmp/' -- '*.rs'` prints nothing.

### T9 MUST set and clear a process-global env var through an RAII guard in a `#[serial]` test

`set_var` and `remove_var` are `unsafe` because another thread may be reading the environment; `#[serial]` serialises only the tests that carry it. The precondition is therefore that every test in the binary touching the environment is `#[serial]`, and the guard restores the variable even when an assertion panics.

**Do.**

```rust
struct EnvGuard(&'static str);
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: every test in this binary that reads or writes the
        // environment is #[serial], so no other thread touches it.
        unsafe { std::env::remove_var(self.0) };
    }
}
```

## Assertions

### T10 MUST write only tests that a single-line mutation of the production code would fail

Project rule. Name the mutation that would make the behaviour wrong and confirm the test fails on it; if none does, do not write the test. "It did not panic" is not a behaviour.

### T11 MUST exercise the real production path, never a re-implementation of it

Project rule. A test that mirrors the code passes in lockstep with a bug.

### T12 MUST assert the exact value or typed error variant, not its shape

Project rule, stricter than the Book's `assert!(value.is_err())` (ch. 11). Shape means a bare `is_err()`/`is_some()` or `to_string().contains(…)`. If the variant is buried in an opaque wrapper, give the error type a reachable variant rather than match strings.

**Do.** `assert_eq!(*err.kind(), IntErrorKind::InvalidDigit);`

**Don't.** `assert!("abc".parse::<i32>().is_err());`, which also passes for `Empty` and `PosOverflow`

**Exceptions.** `is_err()`/`is_some()`/`is_none()` when the variant is the whole behaviour: a one-variant error type, or presence of an `Option` field.

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r grep -n 'to_string().contains('` prints nothing.

### T13 MUST assert the field under test

Neither "something arrived" nor a non-zero count asserts a field that can differ in more than one way.

## Placement

### T14 MUST put tests of the public API in the crate's `tests/` directory

Book ch. 11: integration tests are external to the library and see only its public API.

### T15 MUST use an inline `#[cfg(test)] mod tests` only for tests that need private access

Book ch. 11: a `tests` module at the bottom of the file, with `use super::*;`, the one expected glob.

### T16 MUST NOT create a dedicated test or fixture file under `src/`

Project rule; std does the opposite with sibling `tests.rs` files. No `src/tests.rs`, `src/test_util.rs`, or `*_tests.rs`. A grown test module moves its public-API tests to `tests/` (T14) and keeps the internal ones inline.

**Exceptions.** A crate that exists solely as a reusable test harness.

**Check.** `git ls-files '*/src/tests.rs' '*/src/test_util.rs' '*/src/*_tests.rs'` prints nothing.

### T17 MUST keep shared fixtures in an inline `#[cfg(test)] pub mod tests`, cross-imported by path

Project rule. A crate-wide fixture lives in `lib.rs`'s tests module; a behaviour-specific one in the tests module of the file that owns the behaviour.

**Do.** `use crate::session::tests::MockSink;`

### T18 MUST put fixtures shared between integration-test binaries in `tests/common/mod.rs`

Book ch. 11: subdirectories of `tests/` are not compiled as test crates. Each binary declares `mod common;`; head the module with `#![allow(dead_code, reason = "each test binary uses a subset of the fixtures")]` (C9); an `#[expect]` would fire in a binary that uses every fixture.

## Conventions

### T19 MUST name test functions in `snake_case` after the scenario under test

`snake_case` is C-CASE; naming after the scenario is a project rule.

### T20 MUST NOT add rustdoc to test functions or test helpers

Project rule: rustdoc is never built for test code. Existing `///` on tests is left until touched. A `//` comment in a test follows C38: the name states the behaviour, so a comment is for the RFC section or requirement the test verifies, or for a setup step whose reason is not visible. Never `// Arrange` / `// Act` / `// Assert` labels, and never a restatement of the assertion.

**Do.** `// RFC 9171 §4.4.3: a hop count past the limit deletes the bundle.`

**Don't.** `// Arrange`, `// create a bundle`, `// assert the count is one`

### T21 SHOULD give new wire-facing parsing code a fuzz target

Project rule. Parsers and protocol stream handlers; targets live under the crate's `fuzz/`.

## Cryptographic values

### T22 MUST NOT hard-code a cryptographic value, except a key pinned by bytes produced outside the test; generate the rest with the crate's randomness helper

Project rule. No literal key, IV, or salt anywhere, `#[cfg(test)]` included. An immaterial value is one the assertion does not depend on; generate it at the length the algorithm requires.

**Exceptions.** A key whose expected bytes were produced outside the test with that exact key (a spec appendix, a conformance vector, an interop capture) is pinned data and stays verbatim. There is no third case.

### T23 MUST pass a generated value explicitly to every path that must agree on it; generate and `assert_ne!` values that must differ

Project rule. Bind a key once and pass it to both paths; never memoise a generating fixture into a process-global, which is the shared state T6 forbids. Two values that must differ are both generated and `assert_ne!`d, never two literals.

## Checklist

- [ ] Does every wait synchronise on the event itself, with no sleep or timing margin outside a paused clock? (T1, T2)
- [ ] Is every `timeout()` a generous hang failsafe with the "only bounds a regression" comment? (T3)
- [ ] Does every absence assertion follow a real barrier, not a fixed delay? (T4)
- [ ] Does time-dependent behaviour run under `start_paused`, with no timeout tested in real time? (T5)
- [ ] Are ports bound with `:0`, temp directories per-process, and env vars RAII-guarded in `#[serial]` tests? (T7, T8, T9)
- [ ] Does the test call the real production path and assert the exact value or typed variant of the field under test? (T11, T12, T13)
- [ ] Are public-API tests in `tests/`, private-access tests inline, and no new test or fixture file under `src/`? (T14, T15, T16)
- [ ] Does new wire-facing parsing code have a fuzz target? (T21)
- [ ] Is every literal key pinned to bytes produced outside the test, with no literal IV or salt at all? (T22)
- [ ] Are values that must agree passed explicitly, and values that must differ generated and `assert_ne!`d? (T23)
