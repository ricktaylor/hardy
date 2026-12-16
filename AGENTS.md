# Hardy — agent guide

Hardy is a performant, RFC 9171-compliant, extensible BPv7 Delay-Tolerant Networking (DTN) implementation, written in async Rust. It is a Cargo workspace on the **stable** toolchain; the edition and MSRV are defined in the workspace [`Cargo.toml`](./Cargo.toml) (`[workspace.package]`). See [`README.md`](./README.md) for the full feature list and the complete crate inventory.

## Workspace layout

The workspace is split into many small crates. The ones you will touch most often:

- `cbor/` — RFC 8949 canonical CBOR codec (`no_std`).
- `bpv7/` — RFC 9171 bundle format: parsing, building, editing, BPSec (`no_std`).
- `bpa/` — the Bundle Processing Agent library: routing, dispatch, filter pipeline, RIB, storage/CLA/service registries.
- `bpa-server/` — the binary that wires the BPA together; closed-source extensions register against the **unmodified** `bpa` crate via public traits.
- `eid-patterns/`, `async/`, `proto/`, `otel/` — supporting libraries.
- `*-storage/` — pluggable storage backends (localdisk, sqlite, postgres, s3).
- `tcpclv4/`, `file-cla/`, `bibe/` — convergence layers; `tvr/` — Time-Variant Routing agent.
- `tools/`, `bpv7/tools/`, `cbor/tools/` — CLI tools (`bp`, `bundle`, `cbor`).

`tests/interop/mtcp` is excluded from the workspace and built separately.

## Gates

Proto-dependent crates require `protoc` (CI installs `protobuf-compiler`). A change is not done until every gate passes. Run them before handing work back; each must end in a pass summary with no warning or diff:

```bash
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features --workspace
```

## Conventions

**Precedence.** Tooling (`rustfmt`, Clippy under `-D warnings`) decides first. The style guides decide next. For anything they do not cover, follow the [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/) and the [Rust Style Guide](https://doc.rust-lang.org/style-guide/).

**Scope.** Existing code does not all comply. Apply a guide to the files you are already changing for another reason, never as a standalone reformatting sweep. Example code inside a guide is code under the guide.

**Markdown.** One line per paragraph; never hard-wrap.

**Requirement levels.** The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "NOT RECOMMENDED", "MAY", and "OPTIONAL" in the guides are to be interpreted as described in BCP 14 ([RFC 2119](https://www.rfc-editor.org/rfc/rfc2119.html), [RFC 8174](https://www.rfc-editor.org/rfc/rfc8174.html)) when, and only when, they appear in all capitals, as shown here. A departure from a SHOULD or SHOULD NOT carries a comment at the site saying why.

Each guide is one rule per heading with a stable ID (`C19`, `T4`); cite the ID rather than restating the rule. Read the guide whose trigger matches your task:

| Guide | Read it when you are |
|-------|----------------------|
| [code.md](./docs/style_guides/code.md) | writing or changing Rust code |
| [logging.md](./docs/style_guides/logging.md) | adding or changing a `tracing` event or span |
| [tests.md](./docs/style_guides/tests.md) | writing or changing a test, fixture, or fuzz target |
| [rustdoc.md](./docs/style_guides/rustdoc.md) | adding or editing `///` or `//!` documentation |
| [design_docs.md](./docs/style_guides/design_docs.md) | writing a crate's `docs/design.md` |
| [readmes.md](./docs/style_guides/readmes.md) | writing a crate's `README.md` |
| [coverage_reports.md](./docs/style_guides/coverage_reports.md) | writing a test plan's coverage report |
| [commits.md](./docs/style_guides/commits.md) | writing a commit message |

The overall testing approach across unit, integration, fuzz, and interop levels is [`docs/test_strategy.md`](./docs/test_strategy.md), a deliverable document rather than a style guide.

## Rules most easily missed

The rule text lives only in its guide; this is an index.

- **C13** MUST search the workspace, `std`, and the RFCs for an existing name before coining one
- **C14** MUST organise `use` statements into up to three blank-line-separated blocks: standard library, third-party, local
- **C19** MUST import every item and write its name at the use site; only a C52 collision is module-qualified, and macro paths and `Type::assoc` need no import of their own
- **C71** SHOULD name a local closure only for a predicate the function applies more than once
- **C61** MUST NOT name a type with a noise word; name it for what it is or what it adds
- **C62** MUST NOT name a function with a vague verb; name it for its effect or its result
- **C64** MUST NOT name a variable for its type or with a vague word; name it for its meaning
- **C73** MUST name a binding with the noun it holds, never with a bare adjective, participle or verb
- **C65** MUST NOT prefix a field or a variant with the name of its enclosing type
- **C75** MUST spell a field with the word the RFC gives it, even where that repeats the type's name
- **C67** MUST NOT rename a Rust concept; call it, and what happens to it, what the Reference and the Book call it
- **C22** MUST set an item's visibility at its own definition, never indirectly through re-exports
- **C72** MUST mark a method `pub(crate)` on a type that escapes its private module, unless the method is public API
- **C25** MUST define error types as `thiserror` enums with an `#[error("…")]` message and a `///` doc line on every variant
- **C31** MUST NOT cast a `u64` read from the wire to `usize` with `as`; compare in `u64`, then `try_from`
- **C33** MUST import from `core` and `alloc`, not `std`, in `no_std` crates
- **C38** MUST NOT write a comment that says what the code says; comment only what it cannot
- **C44** MUST NOT compare a MAC, tag, or signature with `==`; use the primitive's constant-time verify
- **C45** MUST NOT draw cryptographic randomness from anything but the OS-backed RNG
- **C55** MUST write a comment as `//` lines in the present tense, without first person, lead-ins, block comments, banners, or end markers
- **C70** SHOULD shape a comment as std does: one sentence that opens with its subject or its condition
- **C74** MUST write prose in the words std, the owning crate or the RFC uses for the thing, with no metaphor, idiom or coinage
- **RD22** MUST open a summary with the item's noun or a third-person verb, never with an interrogative
- **RD23** MUST state in a summary only what the signature cannot, and omit the summary when that is nothing
- **C54** MUST write `// SAFETY:` immediately above every `unsafe` block or `unsafe impl`, stating why its invariants hold
- **C60** MUST NOT write a comment about the task, the conversation, the author, or the tool
- **C46** MUST NOT let plaintext key material transit an unzeroized buffer
- **C49** MUST NOT let a secret reach `Display`, `Debug`, or a log
- **L3** MUST log at `info!` only changes of node state, never one line per bundle
- **L6** MUST log every piece of discarded work with its ID and the reason for it
- **L11** MUST record values as fields, never interpolate them into the message
- **L13** MUST identify the work, and any outside party, by an ID an operator can match, never by an internal index
- **L14** MUST record a domain value with `%` (`Display`), and use `?` (`Debug`) only at `trace!`
- **L18** MUST keep an event on one line, and never log raw wire bytes
- **L22** MUST log one change of state once in a process, from the layer that owns it
- **T1** MUST NOT order two operations with a sleep or timing margin; synchronise on the event itself
- **T3** MUST use `timeout()` only as a generous regression bound on an event-driven wait, and say so in a comment
- **T5** MUST drive time-dependent behaviour on the paused clock
- **T6** MUST NOT share state between tests
- **T10** MUST write only tests that a single-line mutation of the production code would fail
- **T12** MUST assert the exact value or typed error variant, not its shape
- **T16** MUST NOT create a dedicated test or fixture file under `src/`
- **T22** MUST NOT hard-code a cryptographic value, except a key pinned by bytes produced outside the test; generate the rest with the crate's randomness helper
- **CM5** MUST write the body as the problem in the present tense, then the change and its reason in the imperative, wrapped at 72 columns
- **CM8** MUST write a message that stands on its own: summarise a discussion, review, or issue in the body rather than point to it

