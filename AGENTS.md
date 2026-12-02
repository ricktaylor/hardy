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
python3 scripts/check_style_guides.py   # when a style guide or this file changed
```

## Conventions

**Precedence.** Tooling (`rustfmt`, Clippy under `-D warnings`) decides first. The style guides decide next. For anything they do not cover, follow the [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/) and the [Rust Style Guide](https://doc.rust-lang.org/style-guide/).

**Scope.** Existing code does not all comply. Apply a guide to the files you are already changing for another reason, never as a standalone reformatting sweep.

**Markdown.** One line per paragraph; never hard-wrap.

Each guide is one rule per heading with a stable ID (`C19`, `T4`); cite the ID rather than restating the rule. Read the guide whose trigger matches your task:

| Guide | Read it when you are |
|-------|----------------------|
| [code.md](./docs/style_guides/code.md) | writing or changing Rust code |
| [tests.md](./docs/style_guides/tests.md) | writing or changing a test, fixture, or fuzz target |
| [rustdoc.md](./docs/style_guides/rustdoc.md) | adding or editing `///` or `//!` documentation |
| [design_docs.md](./docs/style_guides/design_docs.md) | writing a crate's `docs/design.md` |
| [readmes.md](./docs/style_guides/readmes.md) | writing a crate's `README.md` |
| [coverage_reports.md](./docs/style_guides/coverage_reports.md) | writing a test plan's coverage report |

The overall testing approach across unit, integration, fuzz, and interop levels is [`docs/test_strategy.md`](./docs/test_strategy.md), a deliverable document rather than a style guide.

## Rules most easily missed

The rule text lives only in its guide; this is an index.

- **C14** Organise `use` statements into up to three blank-line-separated blocks: standard library, third-party, local
- **C19** Import every item and refer to it by its bare name; no multi-segment path at the use site
- **C22** Set an item's visibility at its own definition, never indirectly through re-exports
- **C31** Never cast a wire-derived `u64` to `usize` with `as`; compare in `u64`, then `try_from`
- **C33** Import from `core` and `alloc`, not `std`, in `no_std` crates
- **C39** Comments describe the present state of the code, not its history
- **C46** Plaintext key material MUST NOT transit unzeroized buffers
- **C49** Secrets never reach `Display`, `Debug`, or logs
- **T1** Never order two operations with a sleep or timing margin; synchronise on the event itself
- **T5** Drive time-dependent behaviour on the paused clock
- **T6** Share no ambient state between tests
- **T10** Write only tests that a single-line mutation of the production code would fail
- **T12** Assert the exact value or typed error variant, not its shape
- **T16** Never create a dedicated test or fixture file under `src/`
- **T22** Never hard-code a cryptographic value; generate immaterial ones with the crate's randomness helper
