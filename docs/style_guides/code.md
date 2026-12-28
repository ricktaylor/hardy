# Rust Code Style Guide

**Scope.** Project-specific Rust conventions for every Hardy crate; read before changing Rust code. When in doubt, match the surrounding module. Existing code does not all comply: bring a file into line only when already changing it for another reason, and never make style-only sweeps. A rule names its source or says "project rule"; a `**Check.**` line is its mechanical check, and a rule without one is verified by reading.

## Idioms

Default to idiomatic Rust: the [API Guidelines](https://rust-lang.github.io/api-guidelines/), the [Style Guide](https://doc.rust-lang.org/style-guide/), and the [Book](https://doc.rust-lang.org/book/). Clippy under `-D warnings` (see [Linting](#linting)) enforces most of it.

### C1 SHOULD express flow with iterators and `Option`/`Result` combinators where that reads more clearly

Iterators and combinators say what is computed rather than how the loop runs (Book ch. 13). Clippy's `needless_range_loop` and `manual_map` catch the common cases.

### C2 SHOULD implement the standard conversion and formatting traits where one fits

The traits are `From`, `TryFrom`, `AsRef`, `AsMut`, `Display`, `FromStr`, `Default`, `Iterator`, and `Drop` (C-CONV-TRAITS); Clippy's `should_implement_trait` flags a method that shadows one. The `as_`, `to_`, `into_` methods and `from_<what>` constructors remain for conversions no trait expresses (C-CONV, C-CTOR).

### C66 MUST implement `Debug` on every public type, and the common traits wherever they hold

`Debug` is unconditional (C-DEBUG); `Clone`, `PartialEq`, `Eq`, `Hash`, `Default`, `PartialOrd`, and `Ord` follow wherever the type's semantics allow them (C-COMMON-TRAITS). A type that holds a secret writes its `Debug` by hand (C49).

**Why.** Only the defining crate can implement them.

### C77 MUST NOT mark a type `#[non_exhaustive]`

Project rule. Every public enum and struct is exhaustive, so adding a variant or a field is a breaking change, recorded as one in the crate's CHANGELOG.

**Why.** A new variant or field then fails to compile at every `match` and every struct literal that has to handle it, and those errors are the list of places to update. `#[non_exhaustive]` makes code in another crate add a wildcard arm, which hides a new variant from it without an error. The reasoning is in [btpu/docs/design.md](../../btpu/docs/design.md) ("Enum extensibility follows the trust boundary") and [bpa/docs/policy_subsystem_redesign.md](../../bpa/docs/policy_subsystem_redesign.md). An enum decoded from the wire takes values the RFC may assign later as a faithful `Unknown` variant, not with the attribute.

**Check.** `git ls-files '*.rs' | xargs grep -nE '^\s*#\[non_exhaustive\]'` prints nothing.

### C3 MUST accept borrowed types in signatures

Parameters are `&str`, `&[T]`, or `impl AsRef<…>`, never `&String`, `&Vec<T>`, or an owned value taken only to read it (C-GENERIC; Clippy `ptr_arg`, `needless_pass_by_value`).

### C4 SHOULD give wire and domain values distinct newtypes

A raw integer carries no meaning the compiler can check (C-NEWTYPE). A duration is a `Duration`, never `timeout_ms`; a byte count is `len`, never `size_bytes`.

### C5 SHOULD NOT clone to satisfy the borrow checker when a borrow or a move compiles

A clone that only silences the borrow checker hides an ownership question the code should answer (Book ch. 4). Clippy's `redundant_clone` catches the simplest case.

### C71 SHOULD name a local closure only for a predicate the function applies more than once

Project rule. A closure bound to a name costs the reader a lookup, so it has to earn its place. A predicate applied once is written inline where it applies, with its comment; a predicate two functions share is a private function of the module, its comment stated once rather than a closure written again in each. A closure takes no boolean parameter (`encrypted(true)` says nothing at the call site), returns no `Option` its callers read only through `is_some`, and takes no `&&T` parameter shaped for `.filter`: write the `.filter(|x| …)` inline instead. Closures that are the thing itself stay: a key provider, a sort key, a `map_err` conversion, a constructor handed to a combinator.

**Do.** `ops.iter().filter(|op| op.is_unsupported())`

**Don't.** `let unsupported = |op: &&Operation| op.is_unsupported();` applied once; `let encrypted = |covered: bool| …;` called as `encrypted(true)`

## Toolchain

`rust-toolchain.toml` pins `stable`. The edition and MSRV live once in the workspace [`Cargo.toml`](../../Cargo.toml).

### C6 MUST inherit edition, MSRV, and shared package metadata from the workspace

A crate manifest writes `edition.workspace = true`, and the same for `rust-version`, `license`, and `repository`, so the values live once (Cargo book, workspaces).

**Check.** `grep -LE 'edition(\.workspace = true| = \{ *workspace = true *\})' $(git ls-files '*Cargo.toml')` lists only the root manifest and the crates outside the workspace.

### C7 MUST NOT use nightly-only features

Available means available on stable at the workspace MSRV.

## Formatting

### C8 MUST let `rustfmt` decide formatting, never hand-format to deviate from it

Default settings; there is no `rustfmt.toml`.

**Check.** `cargo fmt --check`

## Linting

There is no `[workspace.lints]` table; lint levels are Clippy's defaults under `-D warnings`.

### C9 MUST fix a lint rather than suppressing it

**Exceptions.** A lint that does not apply is suppressed on the specific item with `#[expect(lint, reason = "…")]`, never crate-wide and never with a bare `#[allow]` (Clippy `allow_attributes_without_reason`). `#[allow(lint, reason = "…")]` only where the lint fires under some features and not others.

**Check.** `cargo clippy --locked --all-targets --all-features -- -D warnings`

### C10 MUST NOT set lint levels for one crate

Project rule: every crate builds at the same levels, so code that passes in one crate passes in any other. No crate root carries `#![warn]`, `#![deny]`, `#![forbid]`, `#![allow]` or `#![expect]`, and no crate manifest has a `[lints]` table; a lint that does not apply is suppressed on its item (C9). A change of level is made for the whole workspace, in a `[workspace.lints]` table every crate inherits.

**Check.** `git ls-files '*/src/lib.rs' '*/src/main.rs' | xargs grep -nE '^#!\[(warn|deny|forbid|allow|expect)\('` and `git ls-files '*/Cargo.toml' | xargs grep -n '^\[lints'` print nothing for the files you changed.

## Naming

A name reads as `std` would write it; where `std` has no such value, as the crate that owns the type writes it, tokio for a runtime value, serde for a format one; and where both are silent, as this workspace already writes it. That is also the order to search in (C13): a name is found, not coined. Source: the [API Guidelines naming chapter](https://rust-lang.github.io/api-guidelines/naming.html) and Clippy's naming lints; the rules below measure `std`'s practice, and a count over `std` says nothing about a value `std` does not have.

### C11 MUST use the standard Rust case conventions

Functions, methods, variables, and modules are `snake_case`; types, traits, and variants are `UpperCamelCase`; constants and statics are `SCREAMING_SNAKE_CASE` (C-CASE). An all-caps acronym is one word: `Eid`, `Cla`, `Bib`, `Bcb`, never `EID`. A term the RFC writes in mixed case keeps the RFC's spelling: `BPSec`, so `BPSecConfig` and `BPSecEditor` stay. A single letter is never a `snake_case` word except at the end: `btree_map`, `PI_2`. As a project rule, a Cargo feature is kebab-case, as the workspace already writes them.

### C12 MUST name crates `hardy-<name>` on disk and `hardy_<name>` when imported

The hyphen-to-underscore mapping is Cargo's; the prefix is a project rule.

### C13 MUST search the workspace, `std`, and the RFCs for an existing name before coining one

Project rule. A new concept needs a name; an existing one has one already. One concept, one name: a bundle is never a message, an EID never an address, a CLA never a transport. Abbreviations are the ones `std` and the RFCs use. Measured over `core`, `alloc`, and `std`, the common ones are `len`, `buf`, `ptr`, `src`, `dst`, `idx`, `res`, `ret`, `msg`, `iter`, `cfg`, and `fmt`; `cnt` and `tmp` do not occur. A `task::Context` is `cx`, as every `poll` signature in `std` writes it; any other context is `ctx`, the name the ecosystem and this workspace's filter engine use, and the two are never swapped. The channel vocabulary is `std::sync::mpsc`'s: `tx`, `rx`, `send`, `recv`. The RFCs add `eid`, `cla`, `adu`, `bib`, `bcb`.

### C61 MUST NOT name a type with a noise word; name it for what it is or what it adds

`std`'s practice, measured over its 458 named types: none ends in `Manager`, `Wrapper`, `Util`, `Object`, `Base`, or `Data`, and `Impl` and `Helper` appear only on a handful of private items. A type that wraps another to add one behaviour is named for the behaviour. Project rule: no `utils`, `helpers`, `misc`, `types`, or `models` module either; a module is named for what it holds.

**Do.** `Wrapping<T>`, `Reverse<T>`, `Peekable<I>`

**Don't.** `IntWrapper`, `OrderingHelper`, `IteratorManager`

**Check.** `git ls-files '*.rs' | xargs grep -nE '\bpub(\([a-z]+\))? (struct|enum|trait) [A-Za-z]+(Manager|Helper|Utils?|Wrapper|Impl|Object|Base|Data)\b'` prints nothing for the files you changed.

### C62 MUST NOT name a function with a vague verb; name it for its effect or its result

`std`'s practice, measured over its 3,170 functions: `do_` and `handle_` open two each, `perform_`, `process_`, `execute`, and `manage` none. The verb is what happens to the object, as in `parse`, `push`, `flush`, `split_off`; `handle_` and `process_` only when the object is the thing handled (Book ch. 21, `handle_connection`). A predicate is `is_` (137 in `std`), `has_` (5), or `contains`. A constructor is `new`, `with_<what>`, `from_<what>`, `try_<what>`, or the domain verb (`open`, `connect`, `bind`; C-CTOR). A callback is `on_<event>`.

**Do.** `parse`, `flush`, `is_empty`, `with_capacity`, `open`

**Don't.** `do_work`, `perform_step`, `manage_queue`

**Check.** `git ls-files '*.rs' | xargs grep -nE '\bfn (manage|perform|do)_'` prints nothing for the files you changed.

### C63 MUST follow the API Guidelines for getters, conversions, iterators, and error names

A field accessor is the field's name, never `get_<field>` (C-GETTER); the container family `get`, `get_mut`, `get_unchecked`, `get_or_init` stays. Conversions are `as_` (free, borrowed), `to_` (costly, borrowed), `into_` (consuming) (C-CONV; Clippy `wrong_self_convention`). Iterators are `iter`, `iter_mut`, `into_iter`, their types `Iter`, `IterMut`, `IntoIter` (C-ITER). A standalone error type is verb-object-`Error`, as in `ParseIntError` (C-WORD-ORDER). Project rule: a variant of a module's `Error` enum names the fault without repeating `Error`; Clippy's `enum_variant_names` does not check public enums.

**Do.** `fn len(&self)`, `as_str`, `into_iter`, `Error::InvalidDigit`

**Don't.** `fn get_len(&self)`, `to_str_value`, `Error::InvalidDigitError`

**Check.** `git ls-files '*.rs' | xargs grep -nE '\bfn get_[a-z_]+\(&self\)' | grep -vE 'fn get_(mut|ref|unchecked|or_init|or_insert[a-z_]*|key_value)\('` prints nothing for the files you changed.

### C64 MUST NOT name a variable for its type or with a vague word; name it for its meaning

`std`'s practice, measured over its 2,020 `let` bindings: a type suffix (`_vec`, `_str`, `_flag`) occurs once, `my_` never, `tmp` once. Words `std` uses freely stay: `res`, `ret`, `result`, `val`, `data`, `len`, `new_len`, `s1`/`s2`. A transformed value shadows its source: `let guess: u32 = guess.trim().parse()?;` (Book ch. 2). A single letter is common in `std` for a loop index, a closure or short function's parameter (`f`, `s`, `v`, `n`), a generic `T`, or a lifetime `'a`; anything that lives longer than a few lines is a word.

A value whose kind Rust or a dependency already names takes that name, never a paraphrase of it. Before renaming a binding the check below flags, look for the name rather than coin one: first in the workspace, for another binding of the same type or call, then in the defining crate's docs. Four kinds account for most invented names. A future held for a later poll takes the name of the call that made it, shadowing the call where it is the same word, as tokio's docs write `let sleep = sleep(d); tokio::pin!(sleep);`: `recv`, `send`, `sleep`; the name is the call because the future is that call, not a value the call returned, so the exemption reaches no further (C73). A lock guard or other RAII value is `guard`, as `std` writes `let guard = mutex.lock()?;`, or `_guard` when it is only held; never `_`, which drops it at once. A spawned task's handle is `handle`. A `tower::Service` is `service`, after the trait, however it is built and whatever it wraps.

**Do.** `let guess: u32 = guess.trim().parse()?;`, `let recv = rx.recv(); pin_mut!(recv);`, `let guard = RemoveOnDrop::new(&path);`

**Don't.** `let parsed_guess = …`, `let lines_vec = …`, `let tmp = read_lines()`, `let recv_fut = rx.recv()`, `let receiving = rx.recv()`, `let removal = RemoveOnDrop::new(&path)`, `let accept = ServiceBuilder::new()…`

**Check.** `git ls-files '*.rs' | xargs grep -nE '\blet (mut )?([a-z_]+_(vec|str|string|arr|opt|flag|fut|future|guard)|tmp|temp|my_[a-z]+)\b'` prints nothing for the files you changed.

### C73 MUST name a binding for what the value is, never for the operation that produced it or the role it plays

Project rule, refining C64. `parsed`, `decoded`, `forwarded`, `written` name a value by its provenance, the verb that made it, and `watched`, `verified`, `claimed` by its role in the scenario; both leave the thing itself unnamed, and the reader supplies it. Rust has a place for each of those facts already: provenance is the call on the right of the `=` and the shadowing that keeps the noun as the value changes form (`let guess: u32 = guess.trim().parse()`, Book ch. 2), the type names what it is (`let parsed: Parsed`), and the role is the parameter the value is passed to. So the binding is the noun, as std's own bindings are (`path`, `buf`, `src`, `dst`, `len`): `let bundle = parse(bytes)?`, `let path = PathBuf::from(…)` beside `let sibling = …`. A bare verb is the same defect with the ending dropped: `let accept = ServiceBuilder::new()…` names the call the value makes rather than the value, which is a `service` (C64). The one exemption is a future, which takes the name of the call that made it because it is that call; anywhere else the verb belongs on the right of the `=`. A qualifier is a noun that tells two values of one kind apart (`src`/`dst`, `inner`/`outer`), not the verb that made one of them. The assertion pair `expected` and `actual` stays, as std's docs write it.

**Do.** `let path = PathBuf::from("/tmp/watched/config.toml");`, `let bundle = parse(bytes)?;`, `let (mut bundle, mut buffer) = (…)` where a later `bundle` shadows the first

**Don't.** `let watched = PathBuf::from(…);`, `let decoded = parse(bytes)?;`, `let forwarded = cla.take();`, `let mut accept = ServiceBuilder::new()…;` for a `service`, `let accepted = listener.accept().await?;` for a `connection`, a parameter `watch_file: &Path` for a `path`

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r grep -nE '\blet (mut )?([a-z_]*[a-z](ed|en)|accept|send|recv|read|write|connect|listen|bind|spawn|flush|close|shutdown|serve|dispatch|forward|parse|encode|decode)\s*(=|:[^:])' | grep -vE '\b(expected|[a-z_]*(len|token)|sched)\b'` prints only shadowings, type-named values and futures named for the call that made them, for the files you changed.

### C65 MUST NOT prefix a field or a variant with the name of its enclosing type

The type's name is already in the path: `entry.path`, not `entry.entry_path`; `Ordering::Less`, not `Ordering::OrderingLess`. `std`'s practice: none of its 438 struct fields repeats the struct's name, and its boolean fields are states or adjectives (`poisoned`, `mutable`, `signed`), with the `is_` form kept for the predicate method. Clippy's `enum_variant_names` and `struct_field_names` check this only on private items. An RFC or JWK term that repeats the type's name keeps its spelling (`block_type`, `key_type`; C13, C75).

**Check.** `git ls-files '*.rs' | xargs awk '/^[ \t]*pub (struct|enum) [A-Z]/{n=$3; sub(/[^A-Za-z0-9].*/,"",n); p=""; while (match(n,/[A-Z][a-z0-9]*/)) {p=p (p==""?"":"_") tolower(substr(n,RSTART,RLENGTH)); n=substr(n,RSTART+RLENGTH)} p=p "_"; b=1; next} b && /^[ \t]*}/{b=0} b && tolower($0) ~ ("^[ \\t]*(pub )?" p) {print FILENAME":"FNR": "$0}' | grep -vE '\b(block_type|key_(type|use|algorithm))\b'` prints nothing for the files you changed. The type name is split on its camel-case boundaries, so `ExtensionItem` forbids `extension_item_`; lowercasing it whole would look for `extensionitem_`, which no field can be called.

### C75 MUST spell a field with the word the RFC gives it, even where that repeats the type's name

C65's carve-out, as a rule of its own, because the sibling fields are what show that it applies. RFC 9174 Section 4.8 names an extension item's fields "Item Flags", "Item Type", "Item Length" and "Item Value", so the struct writes `item_flags`, `item_type` and `item_value`; write `flags` for one of the three and it is the one field a reader cannot match to the figure. The carve-out is per field and the RFC decides it, not the sibling: XFER_SEGMENT is "Message Flags", "Transfer ID", "Data Length" and "Data Contents" (Section 5.2.1), so `TransferSegmentMessage` writes `message_flags` beside `transfer_id` and `data`, and neither C65 nor this rule moves either one. A field the RFC does not name takes the C65 spelling.

**Do.** `struct ExtensionItem { item_flags, item_type, item_value }`

**Don't.** `struct ExtensionItem { flags, item_type, item_value }`

**Check.** `git ls-files '*.rs' | xargs awk '/^[ \t]*pub (struct|enum) [A-Z][A-Za-z0-9]*[ \t]*[{]/{n=$3; sub(/[^A-Za-z0-9].*/,"",n); nw=0; delete w; while (match(n,/[A-Z][a-z0-9]*/)) {w[++nw]=tolower(substr(n,RSTART,RLENGTH)); n=substr(n,RSTART+RLENGTH)} nf=0; delete f; b=1; s=FNR; next} b && /^[ \t]*}/{for(i=1;i<=nw;i++){c=0; for(j=1;j<=nf;j++) if(index(f[j],w[i]"_")==1) c++; if(c>1 && c<nf) print FILENAME":"s": " w[i]"_ on "c" of "nf" fields"} b=0; next} b && match($0,/^[ \t]*(pub(\([a-z]+\))? )?[a-z_][a-z0-9_]*:/){t=$0; sub(/^[ \t]*(pub(\([a-z]+\))? )?/,"",t); sub(/:.*/,"",t); f[++nf]=t}'` prints only structs whose odd field out the RFC genuinely names without the word, for the files you changed.

### C67 MUST NOT rename a Rust concept; call it, and what happens to it, what the Reference and the Book call it

Applies to text that describes a Rust construct, wherever it is written: an identifier, a comment, rustdoc, a log or error message, a commit subject, a design document. Protocol and domain text keeps the RFC's words. The dictionaries are the [Rust Reference](https://doc.rust-lang.org/reference/) and its [glossary](https://doc.rust-lang.org/reference/glossary.html), the [Rust Book](https://doc.rust-lang.org/book/), and the docs of the crate that owns the concept (tokio for task, future, spawn, await point; serde for serialize and deserialize). Where Rust has a word, a synonym from another language is a defect, for the thing and for the clear cases of what happens to it: a future is awaited or pending, not blocked, which is what a thread is; a value is dropped, not freed or destroyed; a task is spawned, not started as a thread. A thing is named by its type (`Once`, `oneshot::Sender`), not by a role word (slot, handle, holder). A word that is another format's or protocol's own term keeps it: JSON `null`, a YAML object, a TLS session, the RFC's contact and transfer.

**Do.** closure, trait, trait object, associated function, method, field, variant, module, crate, generic parameter, lifetime, reference, borrow, move, drop, shadow, slice, `Vec`, `HashMap`, `Option` and `None`, `Result` and `Err`, panic, await point, task, future; `// Dropping each queued oneshot::Sender returns the bundle to the pool.`

**Don't.** lambda, interface, base class, static method, member or property, enum value, namespace, package for a crate, template, pointer for a reference, lease for a borrow, copy for a move, destroy or free for a drop, array or list for a `Vec`, dictionary for a `HashMap`, null for `None`, exception or throw for `Err` or a panic, thread for a task, callback for a future, object for a value; `// The sink slot is consumed.`, `// The session exits.`, `// while this blocks`


## Imports

`cargo fmt` sorts within a block; everything else here is written by hand, because `group_imports` and `imports_granularity` are nightly-only. For every item a file names, in order:

1. Defined in this file or module: the name alone.
2. Defined elsewhere: add it to the `use` block (C14, C15) and write the name (C19).
3. The name would collide with another import: two role-named items or two modules' `Error`/`Result` go through their modules (C52); anything else is aliased `<Origin><Name>` (C20).
4. A trait used only for its methods: `use path::Trait as _;` (C53).

```rust
use std::sync::Arc;

use hardy_bpa::{
    cla, routing,
    service::{self, Application, Service},
};
// `Service` is the trait above; the EID service number is aliased (C20).
use hardy_bpv7::eid::{Eid, Service as ServiceId};
use sqlx::Connection as _;

struct Node {
    // Two role-named `Sink` traits are written through their modules (C52).
    cla_sink: Box<dyn cla::Sink>,
    agent_sink: Arc<dyn routing::Sink>,
    // A name imported once is written unqualified (C19).
    application: Arc<dyn Application>,
    service: Arc<dyn Service>,
}

// Two modules' `Result` aliases are qualified by module (C52).
fn attach(node: &Node, id: ServiceId) -> cla::Result<Eid> { /* … */ }
fn detach(node: &Node) -> service::Result<()> { /* … */ }
```

### C14 MUST organise `use` statements into up to three blank-line-separated blocks: standard library, third-party, local

Block 1: `std`, `core`, `alloc`. Block 2: external crates. Block 3: `self`, `super`, `crate`, in `rustfmt`'s order. Omit an empty block. This is the layout of `group_imports = "StdExternalCrate"`.

**Do.**

```rust
use core::num::NonZeroUsize;
use std::sync::Arc;

use serde::Deserialize;
use tracing::{debug, warn};

use self::parse::Parser;
use super::Config;
use crate::{Result, error::Error};
```

### C15 MUST collapse imports that share a leading path into one nested `use`

One nested `use` per crate or local root; the layout of `imports_granularity = "Crate"`.

**Do.** `use std::{collections::HashMap, sync::Arc};`

**Don't.** `use std::collections::HashMap;` and `use std::sync::Arc;` on two lines

### C16 SHOULD NOT use a glob import beyond the four allowed here

A glob hides where a name comes from, so the Book (ch. 7) and Clippy's `wildcard_imports` reserve globs for tests and preludes.

**Exceptions.**

| Glob | Where |
|------|-------|
| `use super::*;` | a `#[cfg(test)] mod tests`, or a module split across files |
| `use <dep>::prelude::*;` | `chumsky`, `base64`, `rand` |
| `use trace_err::*;` | anywhere; extension traits only |
| `use proto::<file>::*;` | inside `hardy-proto`, over generated modules |

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r grep -nE '^\s*use .*::\*;' | grep -vE 'super::\*|prelude::\*|trace_err::\*|proto::[a-z_]+::\*'` prints nothing.

### C17 MUST NOT glob enum variants into scope; spell `SomeEnum::Variant` in full

This includes `match` arms; the visible type is worth the extra characters (Clippy `enum_glob_use`).

**Check.** `git ls-files '*.rs' | xargs -r grep -nE 'use .*\b[A-Z][A-Za-z0-9]*::\*;'` prints nothing.

### C18 MUST keep `use` at module scope, never inside a function body

A reader finds every path a file depends on in one place. This is a project rule.

### C19 MUST import every item and write its name at the use site; only a C52 collision is module-qualified, and macro paths and `Type::assoc` need no import of their own

Project rule, functions included, which departs from the Book's `module::function()` (ch. 7).

**Do.**

```rust
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

fn shared() -> Arc<Mutex<HashMap<String, u64>>> {
    Arc::new(Mutex::new(HashMap::new()))
}
```

**Don't.** `fn shared() -> std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>`

**Exceptions.** A name collision (C20, C52). Trait-method calls, macro paths (`tracing::debug!`), and `Type::assoc` on an imported type (`NonZeroU32::new`, `Duration::from_secs`) need no `use` of their own.

### C20 MUST resolve an import name collision by aliasing the less-central import `<Origin><Name>`, with a comment at the import

`use hardy_cbor::decode::Error as CborError;`, or `use std::net::TcpListener as StdTcpListener;` beside tokio's `TcpListener`, never the path spelled at the use site. Reuse the workspace's alias for an item: `eid::Service` is `ServiceId`; `Error` is `CborError`, `Bpv7Error`, `ClaError`, `EditorError`; storage's `Result` is `StorageResult`; `hardy_bpv7::Bundle` is `Bpv7Bundle`; flags are `BlockFlags`, `BundleFlags`. The alias form is the Book's (ch. 7); requiring it, and the comment, is a project rule.

**Exceptions.** Two role-named items or two modules' `Error`/`Result`: C52.

### C52 MUST write two role-named items, or two modules' `Error`/`Result`, through their modules when they collide

A role-named item (`cla::Sink`, `routing::Sink`, `routing::Agent`, `cla::Address`) is imported and written bare like any other (C19) until a file needs two of them; then both modules are imported and both uses qualified, with no alias and no comment. The same for two modules' `Error`/`Result`, as `std` writes `io::Result` beside `fmt::Result`.

**Do.** `Box<dyn cla::Sink>` beside `Arc<dyn routing::Sink>`; `cla::Result<()>` beside `service::Result<Eid>`; a lone `Sink` imported bare

**Don't.** `use hardy_bpa::cla::Sink as ClaSink;`; `cla::Sink` in a file that imports only one `Sink`

### C53 MUST import a trait used only for its methods as `_`

The Reference's underscore import; requiring it is a project rule.

**Do.** `use sqlx::Connection as _;`

### C21 MUST name child modules through `self::` when importing or re-exporting from them

As `std` writes `pub use self::{…}`.

**Do.** `pub use self::config::Config;`

### C24 MUST re-export only at a module root for its private submodules and at the crate root for public-API dependency types

A module root re-exports its private submodules' items (`pub use self::address::Address;`); the crate root re-exports a dependency type that appears in its public API (`pub use hardy_async::async_trait;`). Project rule: nothing else re-exports, and an item is documented at its definition.

**Don't.** `pub use crate::io::Error;` from a `net` module

## Visibility

### C22 MUST set an item's visibility at its own definition, never indirectly through re-exports

Project rule: `pub` or `pub(crate)` on the item is the single source of truth.

### C23 MUST write plain `pub`, not `pub(crate)`, inside a private or `pub(crate)` module

The enclosing module already caps visibility (Clippy `redundant_pub_crate`).

**Exceptions.** A method on a type that escapes the module: C72.

### C72 MUST mark a method `pub(crate)` on a type that escapes its private module, unless the method is public API

Project rule. A private module caps only the paths that name an item. A type that escapes it through a public signature, as an enum variant's payload, a public field, or a return type, carries its methods with it, so a `pub` method on it can be called wherever a value of the type can be reached. Its associated functions, which need the type's path, stay plain `pub` (C23).

## Errors

### C25 MUST define error types as `thiserror` enums with an `#[error("…")]` message and a `///` doc line on every variant

Per library crate and subsystem; `anyhow` is for binaries only. The message is a concise lowercase sentence without trailing punctuation, as `std`'s are.

**Do.**

```rust
#[derive(Error, Debug)]
pub enum Error {
    /// The bundle protocol version is not one this crate parses.
    #[error("unsupported bundle protocol version {0}")]
    InvalidVersion(u64),
}
```

**Don't.** `#[error("Unsupported bundle protocol version {0}.")]`; `Box<dyn Error>` or `anyhow::Result` in a library signature

**Check.** `git ls-files '*.rs' | xargs grep -nE '#\[error\("([A-Z]|[^"]*[.!]")'` prints nothing for the files you changed.

### C26 MUST expose a local `Result` alias per module that defines an `Error`

The alias is `pub type Result<T> = core::result::Result<T, Error>;`, as `std` does with `io::Result` and `fmt::Result`.

### C27 SHOULD give a self-contained sub-parser a focused, leaf error type rather than the crate-root `Error`

As `std` has `ParseIntError`, `Utf8Error`, `AddrParseError` rather than one shared error.

### C28 MUST propagate with `?` and convert between error types with `#[from]` or `map_err`, never by stringifying

### C76 MUST NOT both write an error's source into its message and return it from `source()`

The Rust error handling project group: an error that wraps another either returns it from `source()` or includes its message in its own, never both, so that a report walking the chain prints each cause once (L15). A variant with `#[source]`, `#[from]` or a field named `source` leaves that field out of its `#[error("…")]` message; `#[error(transparent)]` forwards both and is unaffected. A site that sends an error to a peer as text, such as a `tonic::Status` message, sends its message and logs the error with its causes at `debug!` (L15, L20). The change that takes a cause out of an error's message also changes every site that formats that error with `{}` or `to_string()` to record it as an error (L15) or keep it as a source, so that no log line loses the cause.

**Do.** `#[error("cannot read the routes file")] Read(#[from] io::Error)`

**Don't.** `#[error("cannot read the routes file: {0}")] Read(#[from] io::Error)`, which prints the `io::Error` twice in a report that walks `source()` without skipping a repeat, such as `anyhow`'s `{:#}`.

**Exception.** Until Hardy's own `trace_expect` replaces that of `trace-err` ([#961](https://github.com/ricktaylor/hardy/issues/961)), an error that can reach `trace_expect` keeps its cause in its message, since `trace-err` prints the error with `Debug` and never walks `source()`.

**Check.** From the repository root, `{ git diff --name-only --diff-filter=d "$(git merge-base origin/HEAD HEAD)" -- '*.rs'; git ls-files --others --exclude-standard -- '*.rs'; } | xargs -r rg -nUP '#\[error\("[^"]*\{(?:\d+|source)(?::[^}]*)?\}[^"]*"\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:struct\s+)?\w+\s*[({][^)}]*?(?:#\[(?:from|source)\]|\bsource\s*:)|#\[error\("[^"]*\{(\w+)(?::[^}]*)?\}[^"]*"\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:struct\s+)?\w+\s*\{[^}]*#\[(?:from|source)\]\s*(?:pub(?:\([^)]*\))?\s+)?\1\s*:'` prints nothing but a variant whose interpolated positional field is not its source.

### C29 SHOULD NOT call `.unwrap()` or `.expect()` on a fallible path in library code

**Exceptions.** An invariant that guarantees success: `trace_expect(reason)` in `bpa` and plain `.expect(reason)` in `bpv7`, with the reason stating the invariant that holds (`"the payload block exists"`). Tests may unwrap freely.

### C30 MUST NOT `panic!` in response to malformed wire input

A security property, verified by fuzzing.

## 32-bit safety

Hardy targets 32-bit platforms; wire formats carry 64-bit lengths.

### C31 MUST NOT cast a `u64` read from the wire to `usize` with `as`; compare in `u64`, then `try_from`

Handle the `try_from` error (Clippy `cast_possible_truncation`).

**Do.**

```rust
if len > MAX_LEN as u64 {
    return Err(Error::TooLong(len));
}
let len = usize::try_from(len).map_err(|_| Error::TooLong(len))?;
```

## `no_std` and features

The `no_std` crates are `cbor`, `bpv7`, `bpa`, `eid-patterns`, `btpu`, and `bibe`.

### C32 MUST keep the `no_std` crates `no_std`-compatible with an allocator

**Do.**

```rust
#![cfg_attr(not(feature = "std"), no_std)]
extern crate alloc;
```

### C33 MUST import from `core` and `alloc`, not `std`, in `no_std` crates

`core::result::Result`, `alloc::vec::Vec`, and so on; anything `std`-only sits behind the `std` feature (C34).

**Check.** `grep -rn -B1 --include='*.rs' -E '^\s*use std::' cbor/src bpv7/src bpa/src eid-patterns/src btpu/src bibe/src` shows every hit under `#[cfg(feature = "std")]`.

### C34 MUST gate anything requiring the standard library behind a `std` feature and propagate it to dependencies

### C35 MUST keep features additive; code must compile with `--all-features` and with default features

Enabling one feature never breaks another (Cargo book, features).

### C36 MUST document every feature flag in the crate-level doc comment

The format is in the [rustdoc guide](rustdoc.md).

## Comments

Form follows the [Style Guide](https://doc.rust-lang.org/style-guide/#comments); `unsafe` follows Clippy `undocumented_unsafe_blocks`. Doc comments are the [rustdoc guide](rustdoc.md)'s subject; this group covers `//`.

### C37 MUST document an item with `///` or `//!`, never with `//`

Outer `///` goes on items and `//!` only on crate and module docs. A private item gets `///` only for a contract its signature does not show.

### C38 MUST NOT write a comment that says what the code says; comment only what it cannot

Project rule. What the code cannot say: an invariant, why this way rather than the obvious way, what breaks if it changes, a trait impl that behaves unexpectedly, the RFC section or design decision it implements. The default is no comment: write the code without any, then add one only where a reviewer would ask why. A panic's reason goes in the `expect` or `unreachable!` message; a magic number becomes a named `const`.

**Why.** A reader, human or agent, reads the comment in place of the code and trusts it, and nothing but a reader checks it.

**Do.** `// SAFETY: the pointer came from Box::into_raw and has not been freed.`, `// Non-inlined part of drop.`, `// The index is within bounds: len was checked above.`

**Don't.** `// Check if the path exists` above `if path.exists()`; `// First, …` `// Now, …`

**Check.** `git ls-files '*.rs' | xargs grep -nE '^\s*// (First|Now|Then|Next|Finally|Here we|This (function|method|loop|block)|Check (if|whether)|Get the|Set the|Return the|Increment|Decrement|Loop over|Iterate|Create a|Initiali[sz]e)\b'` prints nothing for the files you changed.

### C54 MUST write `// SAFETY:` immediately above every `unsafe` block or `unsafe impl`, stating why its invariants hold

Nothing between the comment and the `unsafe`. The one comment that is always required.

**Check.** `cargo clippy --locked --all-targets --all-features -- -W clippy::undocumented_unsafe_blocks` reports nothing for the files you changed.

### C55 MUST write a comment as `//` lines in the present tense, without first person, lead-ins, block comments, banners, or end markers

The form is `//`, one space, a capital, a full stop, within 80 columns, identifiers in backticks (Style Guide). It describes the present state of the code, never its history or plans. Project rules beyond std: no first person (std writes "we"; here a comment reads the same whoever wrote it), no lead-in (`Note that`, `In order to`, `This is because`, `Basically`, `Important:`), no rhetorical question, no `/* */` block, no banner (`// ------`), no end-of-block marker (`} // end match`). Length is C57's.

**Do.** `// The index is within bounds: len was checked above.`

**Don't.** `// Note that in order to avoid a race, here we take the lock first.`, `// This used to be a Vec`, `// ---- helpers ----`

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r grep -nE '^\s*(/\*[^!*]|// *[-=*#]{4,}|//.*(\bNote that\b|\bIn order to\b|This is because|\bBasically\b|\bImportant\b|\b(we|our)\b|\?\s*$))'` prints nothing for the files you changed.

### C70 SHOULD shape a comment as std does: one sentence that opens with its subject or its condition

Measured over std's own comments, three in four are one sentence. It opens with its subject, a noun or an identifier, or with the condition (`If the buffer is empty, …`); an imperative opens only a step whose intent the code does not show. An invariant is a plain modal statement: `must`, `always`, `never`, `cannot`. A reason follows only where a reader would ask for it, as a clause or a second sentence with whatever connective fits; a reference sits in parentheses or a `See` sentence. Its words are the identifiers in scope, the RFC's terms, and Rust's (C67), never a word the comment alone defines. The comment names the code by identifier, not by position. One shape repeated across a file means the comments were written to a template.

**Do.** `// If the buffer is empty, the read returns zero bytes.`, `// The writer task keeps sending keepalives while this call is pending.`

**Don't.** `// X holds, so Y` as the shape of every comment in a file, `// the function below must be called first`

### C74 MUST write prose in the words std, the owning crate or the RFC uses for the thing, with no metaphor, idiom or coinage

Project rule, the prose counterpart of C13 and C67. A comment, a doc, a log message or a design sentence names each thing with the word the reader can look up: std's for a Rust value (`buffer`, `slice`, `queue`, `front`, `guard`, `mutex`), the owning crate's for its own concept (tokio's `task`, `waker`, `read half`; chumsky's `parser`, `span`), the RFC's for a protocol object (`bundle`, `block`, `contact`, `transfer`). Where a crate coins a term for a concept none of them names, the crate docs define it once where it is introduced, and after that it is used like an identifier, never varied. Plain English carries the rest: a thing is `granted`, `released`, `closed` or `pending`, not given room, handed back, gone for good or somewhere to go. A metaphor or an idiom passes every other rule and names nothing a reader can check.

The violations come in one pattern: a comment written in the register of a design document. Its marks are a fact followed by its justification in the same sentence (`…, so that …`, `…, which is how …`), a mechanism described by a metaphor (room, lends, the head of the line), a value named by its role or given intentions (a layer that learns, a caller that has gone off, whoever moves it), and three clauses joined by semicolons. std's comment is one plain declarative sentence per fact, in the type's words. The reason, where a reader would ask for it, is a second sentence (C70); the argument for the design belongs in the design doc.

**Why.** A reviewer reads a comment in place of the code and trusts it; a word that names nothing in std, the crate or the RFC cannot be checked against anything, and each reader expands it differently.

**Do.** `// The permit releases the buffer when it is dropped.`, `// Reservations are granted in the order they were first polled.`, `// A closed link grants no more reservations.`, `/// Transmit and receive traits for the frame layers under Hardy's convergence layers.`

**Don't.** `// Dropping a permit returns its room.`, `// wakes the head of the line`, `// a link that has closed for good`, `// so a packed PDU always has somewhere to go`, `// nothing is copied on the way down`, `// an async fn in all but name`, `/// Traits for the transmit and receive halves of a frame layer, so that the frame layers under Hardy's convergence layers stack on one another.`, `/// Closing is not an error: a closed layer grants no more reservations, and its user learns of the closure from the receive stream ending or from its own shutdown.`

**Check.** `git diff --name-only HEAD -- '*.rs' '*.md' | xargs -r grep -nE '\b(for good|somewhere to go|on the way (down|up)|gone off|in all but name|under the hood|out of turn|boils down|the head of the line)\b'` prints nothing for the files you changed; the list is the idioms found so far, and the rule is the reading. `git diff --name-only HEAD -- '*.rs' | xargs -r awk '/^[[:space:]]*\/\/[\/!][^\/]/ && !prev {print FILENAME":"FNR": "$0} {prev = /^[[:space:]]*\/\/[\/!]/}' | grep -E 'so that|, which '` prints nothing: the first line of a doc comment carries no purpose clause.

### C57 SHOULD move a comment longer than three lines to the item's rustdoc or the design doc, and leave a one-line pointer

Project rule: rustdoc is checked by `cargo doc`; a `//` block is checked by nobody.

**Exceptions.** A `// SAFETY:` argument (C54) runs as long as the invariants need, as std's do.

### C58 MUST name the issue or the crate's `docs/TODO.md` entry a `TODO` or `FIXME` tracks; never leave a bare one

The form is `// TODO(#123): …`. Never commit `todo!()`; `unimplemented!("why")` is for a case the item's docs state is unsupported.

**Check.** `git ls-files '*.rs' | xargs grep -nE '//.*\b(TODO|FIXME|XXX|HACK)\b' | grep -vE '#[0-9]+|TODO\.md'` prints nothing.

### C59 MUST NOT leave commented-out code

Delete it; git holds it.

**Check.** `git ls-files '*.rs' | xargs grep -nE '^\s*//\s*(let |fn |use |[a-z_.]+\(.*\);\s*$)'` prints nothing for the files you changed.

### C60 MUST NOT write a comment about the task, the conversation, the author, or the tool

**Don't.** `// As requested, …`, `// Simplified for now`, `// Note to reviewer: …`, `// Added by Claude`

**Check.** `git ls-files '*.rs' | xargs grep -nE '^\s*//[^/!]' | grep -iE '\b(as requested|per the (task|spec|review)|note to|added by|generated by|claude|copilot|in a real)\b'` prints nothing.

<!-- C39 retired: merged into C55 -->
<!-- C40 retired: merged into C38 -->
<!-- C56 retired: merged into C55 -->
<!-- C68 retired: merged into C67 -->
<!-- C69 retired: merged into C55 -->

## Async and concurrency

### C41 SHOULD use the runtime-agnostic primitives in `hardy-async` rather than reaching for `tokio` directly

The primitives are `TaskPool` and `BoundedTaskPool` for spawning, the `spawn!` macro for instrumented tasks, and cancellation tokens for shutdown. A crate that uses `tokio` directly by design, as `hardy-tcpclv4` does, says why at the site.

### C42 MUST use spin locks for O(1) critical sections only; never hold one across an `.await`

The spin locks are `hardy_async::sync::spin::{Mutex, RwLock, Once}`; anything that awaits or does real work takes an async-aware lock.

### C43 SHOULD shape new pluggable components on the Trait + Sink pattern

A trait with `on_register(sink, …)` / `on_unregister()`, a `Sink` back-channel, and unregistration when the `Sink` drops, as CLAs, services, and routing agents do.

## Cryptography

### C44 MUST NOT compare a MAC, tag, or signature with `==`; use the primitive's constant-time verify

Use `Mac::verify_slice`, an AEAD's own tag check, or `subtle::ConstantTimeEq`. A `==` comparison short-circuits and leaks how many leading bytes matched.

### C45 MUST NOT draw cryptographic randomness from anything but the OS-backed RNG

The OS-backed RNG is `rand::rngs::SysRng`.

**Exceptions.** `SmallRng` for a value with no security role (a public identifier, cache sampling), with a comment at the site saying so.

**Check.** `git ls-files '*.rs' | xargs -r grep -n 'SmallRng'` lists every site; each carries the comment.

### C46 MUST NOT let plaintext key material transit an unzeroized buffer

Allocate inside `zeroize::Zeroizing` before any plaintext is written, so every exit path wipes it; `rfc9173::key_wrap::unwrap` is the pattern.

## Logging

Levels, the events that must be logged, field names, and message shape: the [logging style guide](logging.md).

<!-- C47 retired: replaced by L11, L17 and L21 -->
<!-- C48 retired: replaced by L3 -->

### C49 MUST NOT let a secret reach `Display`, `Debug`, or a log

Raw key bytes live only in `bpsec::key::SecretBytes`. Any other secret type has a redacting `Debug` (length or key id), is never interpolated into an error or log, and wraps its bytes in `zeroize::Zeroizing`.

## Dependencies

There is no `[workspace.dependencies]` table; dependencies are declared per crate.

### C50 MUST keep dependency versions consistent with what the rest of the workspace already uses

### C51 MUST keep dependencies minimal and justified

A new crate passes the security-audit workflow (`rustsec/audit-check`).

## Tests

Placement, synchronisation, and assertions: the [test style guide](tests.md). The overall approach: the [test strategy](../test_strategy.md).

## Checklist

- [ ] Do `cargo fmt --check` and Clippy under `-D warnings` pass, with every suppression an `#[expect(lint, reason = "…")]` on one item and no lint level set for a whole crate? (C8, C9, C10)
- [ ] Is every name a word from `std`, the RFCs, or this crate, with no noise-word type, vague-verb function, type-prefixed field, or type-named variable? (C13, C61, C62, C64, C65)
- [ ] Is every type exhaustive, with no `#[non_exhaustive]`? (C77)
- [ ] Is every named local closure a predicate the function applies more than once? (C71)
- [ ] Are `use` statements in three ordered blocks, one nested `use` per crate, none inside a function, and every glob one of the four allowed? (C14, C15, C16, C18)
- [ ] Is every item imported and written by name, every collision aliased `<Origin><Name>` or, for a role-named pair or two modules' `Error`/`Result`, written through its module, and every methods-only trait imported as `_`? (C19, C20, C52, C53)
- [ ] Is visibility set at each definition, with plain `pub` inside private modules except a method on a type that escapes one, and every re-export at a module or crate root? (C22, C23, C24, C72)
- [ ] Are errors `thiserror` enums with a lowercase `#[error]` message and a doc line per variant, and does no parser `panic!` on wire input, and does no error both write its source into its message and return it from `source()`? (C25, C30, C76)
- [ ] Is every `u64` read from the wire compared in `u64` and converted with `try_from`, never `as usize`? (C31)
- [ ] Does every comment say something the code cannot, as a sentence about the present code, with `// SAFETY:` above each `unsafe` and each `TODO` naming its tracker? (C38, C54, C55, C57, C58, C67, C70)
- [ ] Is every word in a comment std's, the owning crate's or the RFC's, with the crate's own terms defined where they are introduced and no metaphor or idiom? (C67, C74)
- [ ] Is every MAC check constant-time, randomness from `SysRng`, key material in `Zeroizing`, and no secret in `Display`, `Debug`, or a log? (C44, C45, C46, C49)
- [ ] For every `tracing` event or span touched, has the [logging style guide](logging.md) checklist been run?
- [ ] For every test touched, has the [test style guide](tests.md) checklist been run?
