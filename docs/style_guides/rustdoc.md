# Rustdoc Style Guide

**Scope.** Conventions for `///` and `//!` comments across Hardy crates; read before documenting a public item. A rule names its source (the rustdoc book, the API Guidelines, RFC 1574, std) or says "project rule".

## Crate-level docs

### RD1 MUST give every library crate a crate-level doc comment at the top of `lib.rs`

The crate docs are the first thing a reader sees (C-CRATE-DOC). Binaries are exempt.

### RD2 MUST write the crate-level doc as `//!` line comments, never as a `/*! ... */` block

The Style Guide prefers line comments for doc comments too, and `//!` cannot collide with a `*/` in the text.

### RD3 MUST include the summary, overview, key entry points, and feature flags in the crate-level doc

Project outline, in that order: a one-line summary, an overview paragraph, a list linking the main modules or types, and the feature flags. A crate that is not a dependency is named as plain code, not linked (RD16).

**Do.**

```rust
//! RFC 8949 compliant CBOR encoder/decoder for the Hardy DTN Router.
//!
//! This crate provides low-level CBOR primitives used by `hardy-bpv7` for
//! bundle parsing and generation. It is `no_std` compatible with an allocator.
//!
//! # Key Types
//!
//! - [`decode`] — streaming CBOR decoder with byte-range tracking
//! - [`encode`] — canonical CBOR encoder
//!
//! # Feature Flags
//!
//! - `std` — enables `std::io` integration (default)
```

## Public items

### RD4 MUST document every public item that is part of the published API

What `missing_docs` covers: `pub` functions, types, traits, modules, constants, statics, fields, and macros reachable from the crate root. No crate sets its own lint levels (code guide C10), so the lint stays off and a gap is found in review, not by `cargo doc`.

**Exceptions.** Private and `pub(crate)` items, `pub` items inside private modules, and an item whose signature says everything (RD23).

### RD5 MUST document a simple item with a single `///` line

The first paragraph is the summary rustdoc lists (Clippy `too_long_first_doc_paragraph`).

**Do.** `/// The bundle's creation timestamp.`

### RD6 MUST document what a function does, not how

The summary is a third-person, present-tense statement of what the item does, as std writes it: "Returns the number of elements", "Creates an empty `String`"; never imperative ("Return the…") or first person. Mention a parameter only when its name and type do not say what it is, and then in the prose: std has no `# Arguments` or `# Returns` section. Rust things take Rust's terms and verbs (code guide C67).

**Do.** `/// Returns the bundle's creation timestamp.`

**Don't.** `/// Get the timestamp.`, `/// This function will return the timestamp.`

### RD22 MUST open a summary with the item's noun or a third-person verb, never with an interrogative

Project rule. `How`, `What`, `When`, `Where`, `Which`, `Why` and `Whether` open an indirect question, which the reader completes into a sentence before it parses. std writes the noun the word stands for, or the verb: a type or field is "The origin of…", "The instant…", "The reason…", "An error from…"; a predicate is "Returns `true` if…"; a boolean field states what is in force when it is set. A `//` comment takes the same shape under C70.

**Do.** `/// Returns `true` if `eid` identifies this node.`, `/// The instant the bundle's lifetime ends.`, `/// An error from [`parse_headers`].`

**Don't.** `/// Whether `eid` identifies this node.`, `/// When the bundle's lifetime ends.`, `/// Why [`parse_headers`] failed.`

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r grep -nE '^\s*(///|//!)\s*(How|What|Why|When|Where|Which|Whether)\b'` prints nothing.

### RD23 MUST state in a summary only what the signature cannot, and omit the summary when that is nothing

Project rule; the measure of RD5 and the exception to RD4. The signature already shows the parameters, the return type and, through their links, what they mean, so a summary that repeats them says nothing. An accessor named for the field it returns has no summary. A constructor names only its non-obvious initial state or precondition; one that stores its arguments has none. A predicate says when it returns `true`. A summary is one sentence with no semicolon; a second claim the signature cannot make is a second paragraph, never a clause.

**Do.** `/// Creates a record whose status is [`New`](BundleStatus::New).`; `pub fn origin(&self) -> &Origin` with no summary; `/// The RFC 9173 Section 4.3.2 variant parameter.` followed by a blank `///` and `/// A foreign wire value is carried as `Unrecognised`.`

**Don't.** `/// Wraps a wire bundle with its metadata; the status starts [`New`].`, `/// Returns the bundle's origin.`, `/// The RFC 9173 Section 4.3.2 variant parameter; a foreign wire value is carried as `Unrecognised`.`

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r awk '/^[[:space:]]*\/\/\/[^\/]/ && !prev {print FILENAME":"FNR": "$0} {prev = /^[[:space:]]*\/\/\//}' | grep ';'` prints nothing: it lists the first line of every doc comment that contains a semicolon.

### RD7 SHOULD use structured sections for an item with non-trivial behaviour

Sections and order: RD8. std's `Vec::with_capacity`:

```rust
/// Constructs a new, empty `Vec<T>` with at least the specified capacity.
///
/// The vector will be able to hold at least `capacity` elements without
/// reallocating. If `capacity` is zero, the vector will not allocate.
///
/// # Panics
///
/// Panics if the new capacity exceeds `isize::MAX` _bytes_.
///
/// # Examples
///
/// ```
/// let mut vec = Vec::with_capacity(10);
/// assert!(vec.capacity() >= 10);
/// ```
```

## Doc sections

### RD8 MUST use the standard section names, with `# Examples` last

RFC 1574 and C-FAILURE name them; Clippy `missing_errors_doc`, `missing_panics_doc`, `missing_safety_doc` look for them. std puts `# Panics`, `# Errors`, `# Safety` before `# Examples`, and adds a heading where it carries information (`# Platform-specific behavior`).

| Section | When |
|---------|------|
| `# Panics` | The function can panic in normal use |
| `# Errors` | A `Result`-returning function whose error conditions the type does not make obvious (RD9) |
| `# Safety` | `unsafe` functions and traits |
| `# Examples` | Where usage is not obvious; a project relaxation of C-EXAMPLE |

### RD9 MUST omit `# Errors` when the error conditions are obvious from the `Result` type, and MUST NOT add a section that only restates the summary

`# Errors` describes the error conditions where the type does not (RD8). A section of any kind that repeats the summary adds nothing.

## Examples

### RD10 MUST fence an example that needs a runtime or network as `no_run`

`no_run` compiles the example without running it (rustdoc book). The fence language defaults to Rust, so write ```` ```no_run ````, not ```` ```rust,no_run ````.

### RD11 MUST mark a non-Rust, failing, or panicking example `text`, `compile_fail`, or `should_panic`; use `ignore` only for an incomplete snippet

Each attribute states the intent; `ignore` states nothing (rustdoc book).

### RD12 SHOULD keep examples minimal: show the API call, not the setup

Hide setup with `# ` lines (rustdoc book). Use `?`, not `unwrap()` (C-QUESTION-MARK), ending with a hidden `# Ok::<(), E>(())`; an async example wraps its body in a hidden runtime call.

**Do.**

```rust
/// ```
/// use std::io;
/// let mut input = String::new();
/// io::stdin().read_line(&mut input)?;
/// # Ok::<(), io::Error>(())
/// ```
```

### RD13 MUST make every example compile

**Check.** `cargo test --doc --package <crate>`

## RFC references

### RD14 MUST reference the RFC section an item implements, as a reference-style link at the bottom of the comment

Project rule.

**Do.**

```rust
/// Parses the primary block fields defined in [RFC 9171 Section 4.3.1].
///
/// [RFC 9171 Section 4.3.1]: https://datatracker.ietf.org/doc/html/rfc9171#section-4.3.1
```

## Cross-references

### RD15 MUST link to other types and modules with rustdoc link syntax

An intra-doc link is checked by `cargo doc`; plain text is not (rustdoc book; C-LINK).

**Do.** `/// Returns the [`Bundle`] parsed from the given bytes.`

### RD16 MUST use the full path when referencing an item in another crate

The crate must be a dependency, or the link does not resolve.

**Do.** `/// Uses [`hardy_cbor::decode`] for CBOR parsing.`

## Configuration structs

### RD17 MUST document every field of a `serde` `Config` struct, with its default where one exists

The field docs are the configuration reference an operator reads. This is a project rule.

**Do.** `/// gRPC listen address. Default: `[::]:50051`.`

## Traits

### RD18 MUST describe a trait's contract, not its implementation

Project rule: what implementors provide, what callers can expect, and the lifecycle where registration is involved.

## Trait implementations

### RD19 SHOULD let a trait-impl method inherit the trait's docs, adding `///` only where the implementation adds information

Rustdoc shows the trait's docs for an undocumented impl method. std adds one where the implementation says something the trait cannot:

```rust
impl Default for String {
    /// Creates an empty `String`.
    fn default() -> String {
```

## What not to document

### RD20 MUST NOT document re-exports, test code, or hidden items

Re-exports: project rule, document at the source. Test code: T20. `#[doc(hidden)]`: C-HIDDEN.

## Correctness

### RD21 MUST perform a correctness pass against the code whenever docs are written or code is refactored

The checks are the list below.

**Check.** `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --package <crate>` succeeds; it catches broken links, not missing docs (RD4).

## Checklist

- [ ] Do parameter and return types in the docs match the code? (RD21)
- [ ] Do documented defaults match the `Default` impl? (RD17, RD21)
- [ ] Does every cross-reference point to an item that still exists? (RD15, RD21)
- [ ] Do the examples compile against the current API? (RD13)
- [ ] Are the feature flags the docs reference still valid? (RD3)
- [ ] Does the code do what the doc says it does? (RD21)
- [ ] Does every public item reachable through a public module path have a doc comment? (RD4)
- [ ] Are the sections the standard ones with `# Examples` last, and does every `Result`-returning function have `# Errors`? (RD8, RD9)
- [ ] Does every summary open with the item's noun or a third-person verb, never with an interrogative? (RD22)
- [ ] Does every summary say only what the signature cannot, with none on an item whose signature says everything? (RD23)
- [ ] Is every word in the docs std's, the owning crate's or the RFC's, with the crate's own terms defined where they are introduced and no metaphor or idiom? (C67, C74)
- [ ] Is every RFC reference a reference-style link at the bottom of the comment? (RD14)
- [ ] Is every field of a `serde` `Config` struct documented? (RD17)
