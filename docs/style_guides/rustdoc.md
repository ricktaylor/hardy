# Rustdoc Style Guide

**Scope.** Conventions for rustdoc comments across Hardy crates, based on patterns established in `hardy-cbor`, `hardy-bpv7`, `hardy-bpa`, and `hardy-async`.

## Crate-level docs

### RD1 Give every library crate a crate-level doc comment at the top of `lib.rs`

**Exceptions.** Binary crates (`main.rs`) do not need one.

### RD2 Write the crate-level doc as a `/*! ... */` block comment

**Exceptions.** `/* */` blocks cannot contain `*/`, even inside backticks; if the text includes a glob such as `*/S` or `dtn://**`, use `//!` line comments instead.

### RD3 Include the summary, overview, key entry points, and feature flags in the crate-level doc

1. **One-line summary**: what the crate does
2. **Overview paragraph**: context, relationship to other crates, relevant standards
3. **Key modules or types**: brief list linking to the main entry points
4. **Feature flags**: if any, with descriptions

**Do.**

```rust
/*!
RFC 8949 compliant CBOR encoder/decoder for the Hardy DTN Router.

This crate provides low-level CBOR primitives used by [`hardy-bpv7`] for
bundle parsing and generation. It is `no_std` compatible with an allocator.

# Key Types

- [`decode`] — streaming CBOR decoder with byte-range tracking
- [`encode`] — canonical CBOR encoder

# Feature Flags

- `std` — enables `std::io` integration (default)
*/
```

## Public items

### RD4 Document every public item that is part of the published API

Public items are `pub fn`, `pub struct`, `pub enum`, `pub trait`, and `pub type`. Confirm that the item is reachable through a public module path before adding rustdoc. On items outside the published API, use `//` comments if the logic needs explaining.

**Exceptions.** Items outside the published API do not need rustdoc:

- Private items (`fn`, `struct`, etc. without `pub`)
- `pub(crate)` items: visible within the crate but not to consumers
- `pub` items inside private modules (`mod foo`, not `pub mod foo`)

### RD5 Document a simple item with a single `///` line

**Do.**

```rust
/// The bundle's creation timestamp.
pub timestamp: CreationTimestamp,
```

### RD6 Document what a function does, not how

Include parameters only when their purpose is not obvious from name and type.

**Do.**

```rust
/// Registers a CLA with the BPA under the given name.
///
/// Returns an error if a CLA with the same name is already registered.
pub async fn register_cla(&self, name: String, ...) -> Result<()> {
```

### RD7 Use structured sections for an item with non-trivial behaviour

The sections and their order are in RD8.

**Do.**

```rust
/// A cancellable pool of async tasks with panic propagation.
///
/// Tasks spawned on the pool are cancelled when the pool is dropped.
/// If any task panics, the panic is propagated to the next `join()` call.
///
/// # Examples
///
/// ```rust,no_run
/// let pool = TaskPool::new();
/// pool.spawn(async { /* ... */ });
/// pool.join().await;
/// ```
///
/// # Panics
///
/// `join()` panics if any spawned task panicked.
```

## Sections

### RD8 Use only the standard sections, in this order

| Section | When to use |
|---------|-------------|
| `# Examples` | Complex APIs where usage is not obvious |
| `# Panics` | When the function can panic in normal use |
| `# Errors` | When returning `Result` — describe error conditions |
| `# Safety` | `unsafe` functions only |

### RD9 Do not add a section that repeats the summary

If a function's error conditions are obvious from the `Result` type, omit `# Errors`.

## Examples

### RD10 Fence an example that needs a runtime or network as `rust,no_run`

### RD11 Use `rust,ignore` only for incomplete snippets

### RD12 Keep examples minimal: show the API call, not the setup

### RD13 Make every example compile

CI checks this.

**Check.** `cargo test --doc --package <crate>`

## RFC references

### RD14 Reference the RFC section an item implements, as a reference-style link at the bottom of the comment

**Do.**

```rust
/// Parses the primary block fields defined in [RFC 9171 Section 4.3.1].
///
/// [RFC 9171 Section 4.3.1]: https://datatracker.ietf.org/doc/html/rfc9171#section-4.3.1
```

## Cross-references

### RD15 Link to other types and modules with rustdoc link syntax

**Do.**

```rust
/// Returns the [`Bundle`] parsed from the given bytes.
///
/// See [`BundleBuilder`] for constructing bundles programmatically.
```

### RD16 Use the full path when referencing an item in another crate

**Do.**

```rust
/// Uses [`hardy_cbor::decode`] for CBOR parsing.
```

## Configuration structs

### RD17 Document every field of a `serde` `Config` struct, with its default where one exists

**Do.**

```rust
/// BPA server configuration.
pub struct Config {
    /// gRPC listen address. Default: `[::]:50051`.
    pub address: String,

    /// Maximum bundle size eligible for LRU caching, in bytes.
    pub max_cached_bundle_size: NonZeroUsize,
}
```

## Traits

### RD18 Describe a trait's contract, not its implementation

1. What implementors must provide
2. What callers can expect
3. Lifecycle (if registration/unregistration is involved)

**Do.**

```rust
/// A convergence layer adapter that can send and receive bundles.
///
/// Implementors register with a [`Bpa`] via [`Bpa::register_cla`] and
/// receive a [`ClaSink`] for forwarding received bundles. Dropping the
/// sink unregisters the CLA.
pub trait Cla: Send + Sync + 'static {
```

## Trait implementations

### RD19 Do not add `///` docs to trait impl methods; explain the approach with a `//` comment

**Do.**

```rust
impl BundleStorage for Storage {
    // Atomic write: temp file + rename + dir fsync
    async fn store(&self, id: &str, data: Bytes) -> Result<()> {
```

**Exceptions.** An implementation whose behaviour is surprising or deviates from the trait documentation.

## What not to document

### RD20 Do not document re-exports, derived-trait impls, test code, or hidden items

- Re-exports (document at the source)
- `impl` blocks for derived traits (`Debug`, `Clone`, etc.)
- Test modules and test helper functions (T20)
- Items behind `#[doc(hidden)]`

Trait impl methods: RD19.

## Correctness

### RD21 Perform a correctness pass against the code whenever docs are written or code is refactored

The checks are the [Before handing back](#before-handing-back) list.

**Why.** Documentation that describes wrong behaviour is worse than no documentation.

**Check.** `cargo doc --no-deps --package <crate> 2>&1 | grep "warning"`

## Before handing back

Commands for the pass:

```bash
# Check for missing docs on public items
cargo doc --no-deps --package <crate> 2>&1 | grep "warning"

# Build docs for the whole workspace
cargo doc --no-deps --workspace

# Verify examples compile
cargo test --doc --package <crate>
```

- [ ] Do parameter types and return types in the docs match the code (RD21)?
- [ ] Do documented default values match the `Default` impl (RD17, RD21)?
- [ ] Does every cross-reference point to a type or method that still exists (RD15, RD21)?
- [ ] Do the examples compile against the current API (RD13, RD21)?
- [ ] Are the feature flags the docs reference still valid (RD3, RD21)?
- [ ] Does the code do what the doc says it does (RD21)?
- [ ] Does every public item reachable through a public module path have a doc comment, and no item outside the published API (RD4)?
- [ ] Do only the standard sections appear, in order, with none repeating the summary (RD8, RD9)?
- [ ] Is every RFC reference a reference-style link at the bottom of the comment, never an inline URL (RD14)?
- [ ] Is every field of a `serde` `Config` struct documented (RD17)?
