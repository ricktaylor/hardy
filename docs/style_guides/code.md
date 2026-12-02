# Rust Code Style Guide

**Scope.** Project-specific Rust conventions for every Hardy crate; read before changing Rust code. When in doubt, match the surrounding module. Existing code does not all comply: bring a file into line only when already changing it for another reason, keep tidy-ups proportionate, never make style-only sweeps. A `**Check.**` line gives a rule's mechanical check; rules without one are verified by reading.

## Idioms

Default to idiomatic, community-standard Rust; this guide records only project-specific conventions. For everything else follow [The Rust API Guidelines](https://rust-lang.github.io/api-guidelines/), [The Rust Style Guide](https://doc.rust-lang.org/style-guide/), [The Rust Book](https://doc.rust-lang.org/book/), and [Rust by Example](https://doc.rust-lang.org/rust-by-example/). Clippy enforces most of these idioms, and under `-D warnings` (see [Linting](#linting)) its suggestions are not optional.

### C1 Express flow with iterators and `Option`/`Result` combinators where that reads more clearly

`map`, `and_then`, `ok_or`, and `?` in place of manual index loops and nested `match`es.

### C2 Implement the standard conversion and formatting traits instead of bespoke `to_x` / `from_x` methods

`From` / `TryFrom`, `Display`, `FromStr`, `Default`, and `Iterator`; release resources via `Drop` (RAII).

**Why.** Types that implement the standard traits compose with the ecosystem.

### C3 Accept borrowed types in signatures and return owned values

Parameters are `&str`, `&[T]`, `impl AsRef<…>`; do not take `String` / `Vec<T>` by value just to read from it.

### C4 Give wire and domain values distinct newtypes

Do not thread raw integers around in their place.

### C5 Avoid needless `clone()` and intermediate allocations on hot paths

## Toolchain

`rust-toolchain.toml` pins `channel = "stable"` with `rustfmt` and `clippy`. The edition and MSRV are defined once in the workspace [`Cargo.toml`](../../Cargo.toml) (`[workspace.package]` `edition` and `rust-version`).

### C6 Inherit edition, MSRV, and shared package metadata from the workspace

`edition`, `rust-version`, `license`, and `repository` are inherited with `.workspace = true` (`edition.workspace = true` / `rust-version.workspace = true`).

**Check.** `grep -L 'edition.workspace = true' $(git ls-files '*Cargo.toml')` lists only the root `Cargo.toml` and manifests outside the workspace (`tests/interop/mtcp`, `patches/`).

### C7 Do not use nightly-only features

A feature counts as available only if the stable toolchain at the workspace MSRV provides it.

## Formatting

`rustfmt` runs with default settings — there is no `rustfmt.toml`. CI runs `cargo fmt --check`; a mismatch fails the build.

### C8 Let `rustfmt` decide formatting; never hand-format to deviate from it

Run `cargo fmt`.

**Check.** `cargo fmt --check`

## Linting

CI runs:

```bash
cargo clippy --locked --all-targets --all-features -- -D warnings
```

There is no `[workspace.lints]` table; lint levels are Clippy's defaults under `-D warnings`.

### C9 Fix a lint rather than suppressing it

**Exceptions.** A lint that genuinely does not apply may be allowed with a narrowly-scoped `#[allow(...)]` on the specific item (never crate-wide) and a `//` comment explaining why.

**Check.** `cargo clippy --locked --all-targets --all-features -- -D warnings`

### C10 Do not add per-crate lint configuration without discussing it first

## Naming

### C11 Use the standard Rust case conventions

`snake_case` for functions, methods, variables, modules, and crate features; `UpperCamelCase` for types, traits, and enum variants; `SCREAMING_SNAKE_CASE` for constants and statics.

### C12 Name crates `hardy-<name>` on disk and `hardy_<name>` when imported

### C13 Prefer descriptive names over abbreviations, but keep RFC domain terms intact

RFC terms such as `eid`, `cla`, `bpsec`, `bib`, and `bcb` stay as the RFCs spell them.

**Why.** The RFC terms are the vocabulary of the codebase.

## Imports

### C14 Organise `use` statements into up to three blank-line-separated blocks: standard library, third-party, local

Block 1: `std::…`, `core::…`, and `alloc::…` together (`no_std` crates use `core`/`alloc` in place of `std`). Block 2: third-party crates. Block 3: `self::…`, `super::…`, and `crate::…` together, in the order `rustfmt` sorts them. Omit a block that has no imports; never leave an empty one. `rustfmt` sorts within a block and keeps the blank lines but neither reorders nor merges blocks, so the block order is manual.

**Why.** This is the layout the `rustfmt` option `group_imports = "StdExternalCrate"` produces; `cargo fmt` cannot enforce it today because that option is unstable.

**Do.**

```rust
use core::num::NonZeroUsize;

use thiserror::Error;

use crate::{bundle::Bundle, eid::Eid};
```

### C15 Collapse imports that share a leading path into one nested `use`

Factor out the shared prefix and group the divergent tails in braces.

**Why.** This is the layout the `rustfmt` option `imports_granularity = "Crate"` produces; `cargo fmt` does not merge imports under its default (`Preserve`).

**Do.**

```rust
use crate::{bundle::Bundle, eid::Eid};
```

**Don't.**

```rust
// repeats the `crate` prefix
use crate::bundle::Bundle;
use crate::eid::Eid;
```

### C16 Avoid glob imports; `use super::*;` is the one sanctioned glob and only in leaf and unit-test modules

**Why.** A glob hides where each name comes from: an upstream rename surfaces as an undefined symbol with no hint which glob supplied it, and a new upstream item can silently clash with another glob's.

**Exceptions.** `use super::*;` is permitted only in a **leaf module** — one logical module split across several deeply-interrelated files that legitimately share the parent's imports — or in a **unit-test module**, where `#[cfg(test)] mod tests { use super::*; … }` is the idiom (see [Tests](#tests)).

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r grep -n -E '^\s*use .*::\*;' | grep -v 'super::\*'` prints nothing for the files you changed.

### C17 Don't glob enum variants into scope; spell `SomeEnum::Variant` in full

`match` arms included; no local rename is worth losing the visible type.

**Why.** Globbing hides the variants' type and can obscure that an enum is being handled at all.

**Check.** `git ls-files '*.rs' | xargs -r grep -n -E 'use .*\b[A-Z][A-Za-z0-9]*::\*;'` prints nothing.

### C18 Keep `use` at module scope, never inside a function body

**Why.** A reader should find every path a function depends on in one place, and a function-local `use` — an alias especially — hides where a name really comes from.

### C19 Import every item and refer to it by its bare name; no multi-segment path at the use site

Applies to every type, trait, function, enum variant, and constant; a multi-segment path in an expression, a type position, or a signature is a defect.

**Why.** An inline path scatters the "where does this come from" answer across every call instead of gathering it in the `use` block.

**Do.**

```rust
// names imported, body reads clean
use core::num::NonZeroU32;
use std::sync::Arc;

use hardy_bpa::cla::Registry;

fn build(&self) -> Arc<Registry> {
    let n = NonZeroU32::new(self.lanes)?;
    Arc::new(Registry::with_lanes(n))
}
```

**Don't.**

```rust
// paths spelled inline
fn build(&self) -> std::sync::Arc<hardy_bpa::cla::Registry> {
    let n = core::num::NonZeroU32::new(self.lanes)?;
    std::sync::Arc::new(hardy_bpa::cla::Registry::with_lanes(n))
}
```

**Exceptions.** A **name collision** between two imports, handled as C20 describes. Exempt because they carry no import to hoist: **trait-method calls** (`value.method()`, `<Type as Trait>::method()`); **macro invocation paths** (`tracing::debug!(...)`, `serde_json::json!(...)`); and **`Type::assoc` on an already-imported type** (with `NonZeroU32` in scope, `NonZeroU32::new(n)` and `NonZeroU32::MAX`; likewise `Self::MAX` and `Duration::from_secs(1)`).

### C20 Resolve an import name collision by aliasing; write a multi-segment path only where the alias reads worse, and comment it

When two imports would introduce the same identifier (a `bpsec::Error` alongside a `cbor::Error`, or two `Config`s), import the more-central one plainly and alias the other (`use hardy_cbor::decode::Error as CborError;`). Write the multi-segment path (`hardy_cbor::decode::Error`) only where the alias reads worse at the point of use, with a one-line comment there.

**Why.** The comment tells the next reader the path is deliberate, not an un-hoisted import.

### C21 Name child modules through `self::` when importing or re-exporting from them

**Why.** The explicit `self::` distinguishes the child module from a same-named dependency, so introducing a crate called `foo` later cannot silently change what the path resolves to.

**Do.**

```rust
mod config;
mod error;

pub use self::config::Config;
pub use self::error::Error;
```

## Visibility

### C22 Set an item's visibility at its own definition, never indirectly through re-exports

Write `pub` or `pub(crate)` on the item itself; re-exports and wrapper modules elsewhere neither widen nor restrict it.

**Why.** The keyword on the declaration is the single source of truth for how visible something is.

### C23 Inside a private or `pub(crate)` module, write plain `pub`, not `pub(crate)`

**Why.** The enclosing module already caps visibility, so `pub(crate)` is redundant (the codebase does not rely on `unreachable_pub`).

### C24 Re-export public API at the crate root where it aids discoverability, but document each item at its definition

## Errors

### C25 Define error types as `thiserror` enums with an `#[error("…")]` message and a `///` doc line on every variant

Each crate and subsystem defines its own error enum with [`thiserror`](https://docs.rs/thiserror).

**Do.**

```rust
#[derive(Error, Debug)]
pub enum Error {
    /// Indicates that the bundle protocol version is unsupported.
    #[error("Unsupported bundle protocol version {0}")]
    InvalidVersion(u64),
}
```

### C26 Expose a local `Result` alias per module

`pub type Result<T> = core::result::Result<T, Error>;`

### C27 Prefer focused, leaf error types for self-contained sub-parsers over reusing a crate-root `Error`

**Why.** A small parser returning the whole crate's error enum leaks unrelated variants into its signature.

### C28 Propagate with `?` and convert between error types with `#[from]` or `map_err`, never by stringifying

### C29 Avoid `.unwrap()` / `.expect()` on fallible paths in library code

**Exceptions.** Where an invariant guarantees success, use `.expect("reason the invariant holds")` so the message documents the invariant. Tests may unwrap freely.

### C30 Never `panic!` in response to malformed wire input

**Why.** This is a security property, verified by fuzzing.

## 32-bit safety

Hardy targets 32-bit platforms, so `usize` may be 32 bits wide. Wire formats carry 64-bit lengths and offsets.

### C31 Never cast a wire-derived `u64` to `usize` with `as`; compare in `u64`, then `try_from`

Handle the `try_from` error.

**Why.** A silent `as usize` truncation on a 32-bit target is a parsing bug and a potential vulnerability.

**Do.**

```rust
if len > MAX_LEN as u64 {
    return Err(Error::TooLong(len));
}
let len = usize::try_from(len).map_err(|_| Error::TooLong(len))?;
```

## `no_std` and features

### C32 Keep the core libraries `no_std`-compatible with an allocator

The core libraries are `hardy-cbor`, `hardy-bpv7`, and `hardy-bpa`.

**Do.**

```rust
#![cfg_attr(not(feature = "std"), no_std)]
extern crate alloc;
```

### C33 Import from `core` and `alloc`, not `std`, in `no_std` crates

**Check.** `grep -rn -B1 --include='*.rs' -E '^\s*use std::' cbor/src bpv7/src bpa/src` shows every hit under `#[cfg(feature = "std")]` (C34).

### C34 Gate anything requiring the standard library behind a `std` feature and propagate it to dependencies

### C35 Keep features additive; code must compile with `--all-features` and with default features

Additive: enabling one feature must not break another. CI builds with `--all-features`.

### C36 Document every feature flag in the crate-level doc comment

Format: the [rustdoc guide](rustdoc.md).

## Comments

### C37 Document public items with doc comments; private and `pub(crate)` items do not require them

Doc comments are `///` and `/*! */`; their content follows the [rustdoc guide](rustdoc.md).

### C38 Use `//` line comments for non-obvious private logic and surprising trait-impl behaviour

### C39 Comments describe the present state of the code, not its history

No "moved from X", "replaces the old Y", "now takes Z" porting narration.

**Why.** Git holds that history, and stale migration notes mislead.

### C40 Explain *why*, not *what*, when the *what* is already clear from the code

## Async and concurrency

### C41 Use the runtime-agnostic primitives in `hardy-async` rather than reaching for `tokio` directly

`TaskPool` / `BoundedTaskPool` for spawning, the `spawn!` macro for tracing-instrumented tasks, and cancellation tokens for shutdown.

### C42 Use spin locks for O(1) critical sections only; never hold one across an `.await`

The spin locks are `hardy_async::sync::spin::{Mutex, RwLock, Once}`; anything that awaits or does real work takes an async-aware lock.

### C43 Shape new pluggable components on the Trait + Sink pattern

The pattern, as CLAs, services, and routing agents follow it: a trait with `on_register(sink, …)` / `on_unregister()`, a `Sink` back-channel, and automatic unregistration when the `Sink` is dropped.

## Cryptography

### C44 Verify MACs, tags, and signatures in constant time, never with `==`

Use the primitive's own verify API (`Mac::verify_slice`, an AEAD's built-in tag check); if none exists, compare through `subtle::ConstantTimeEq`.

**Why.** A short-circuiting comparison leaks how many leading bytes matched.

### C45 Take cryptographic randomness from the OS-backed RNG only

The OS-backed RNG is `rand::rngs::SysRng`.

**Exceptions.** A non-cryptographic PRNG (`SmallRng`) is permitted only for values with no security role (public identifiers, cache sampling), and the use site MUST carry a comment saying so.

**Check.** `git ls-files '*.rs' | xargs -r grep -n 'SmallRng'` lists every PRNG site; each carries the comment.

### C46 Plaintext key material MUST NOT transit unzeroized buffers

Allocate the buffer inside `zeroize::Zeroizing` before any plaintext is written into it.

**Why.** Every exit path (including `?` and unwind) then wipes the buffer in `Drop`, and no conversion can strand an unwiped copy on the heap.

## Logging

### C47 Log through the `tracing` macros, not `println!` / `eprintln!`, in library or server code

Events and spans alike: `tracing::debug!`, `error!`, `#[instrument]`.

### C48 Keep log levels meaningful; don't log per-bundle at `info!` on hot paths

`error!` is for faults needing attention; `debug!`/`trace!` are for diagnostics.

### C49 Secrets never reach `Display`, `Debug`, or logs

No exceptions. Raw symmetric key bytes live only in `bpsec::key::SecretBytes` (self-redacting `Debug`, no `Display`, zeroized on drop), so containers embedding it can derive `Debug`. Secret types owned by other crates (session tokens, credentials) MUST have a redacting `Debug` (the length or the key id, never the bytes), MUST NOT be interpolated into error messages or log lines, and MUST wrap raw bytes in `zeroize::Zeroizing`.

## Dependencies

There is no `[workspace.dependencies]` table — dependencies are declared per crate.

### C50 Keep dependency versions consistent with what the rest of the workspace already uses

Check the lockfile or a sibling crate before bumping.

### C51 Keep dependencies minimal and justified

New third-party crates pass through the security-audit CI workflow (`rustsec/audit-check` in `.github/workflows/security.yml`).

## Tests

Where a test lives, how it synchronises, and what makes it trustworthy: the [test style guide](tests.md). The overall approach across unit, integration, fuzz, and interop levels: the [test strategy](../test_strategy.md).

## Before handing back

- [ ] Does `cargo fmt --check` pass, with no hand-formatting that deviates from `rustfmt`? (C8)
- [ ] Does Clippy pass under `-D warnings`, with every `#[allow(...)]` scoped to one item and commented? (C9)
- [ ] Are `use` statements in up to three blocks (std, third-party, local), same-prefix imports collapsed, and no glob beyond a sanctioned `use super::*;`? (C14, C15, C16)
- [ ] Is every referenced item imported and used by its bare name, with any multi-segment path justified by a name collision and commented? (C19, C20)
- [ ] Is visibility set at each item's definition, with plain `pub` inside private or `pub(crate)` modules? (C22, C23)
- [ ] Are errors `thiserror` enums with an `#[error]` message and doc line per variant, and does no parser `panic!` on malformed wire input? (C25, C30)
- [ ] Is every wire-derived `u64` length compared in `u64` and converted with `try_from`, never `as usize`? (C31)
- [ ] Do comments describe the present code, with no porting narration? (C39)
- [ ] Is every MAC/tag/signature check constant-time, cryptographic randomness from `SysRng`, key material in `Zeroizing`, and no secret reaching `Display`, `Debug`, logs, or error messages? (C44, C45, C46, C49)
- [ ] For every test touched, has the [test style guide](tests.md) checklist been run?
