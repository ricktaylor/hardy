# Crate README Style Guide

**Scope.** The per-crate `README.md` files; read it when writing or updating one. A README is the entry point for someone meeting the crate for the first time and answers what it is, why it exists, and how to use it, for two audiences: crates.io and docs.rs readers deciding whether to use the crate, and Hardy developers placing it in the workspace.

## What belongs

### RM1 Open with a one-line description of what the crate does

### RM2 State the crate's role in Hardy

### RM3 List the key features and capabilities

### RM4 Give a quick start or usage example in binaries and public API crates

### RM5 Give a configuration reference in server binaries

### RM6 Link to the design doc, coverage report, API documentation, and user documentation

The user documentation link points at the relevant section of the [user documentation](https://ricktaylor.github.io/hardy/).

### RM7 Do not link test plans from the README

**Why.** Test plans are referenced from the coverage report.

**Check.** `grep -n 'test_plan' README.md` prints nothing.

## What does not belong

### RM8 Do not include an exhaustive API reference

It belongs in rustdoc.

### RM9 Do not include design rationale

It belongs in the design doc.

### RM10 Do not include test coverage details

They belong in the coverage report.

### RM11 Do not include TODO lists or known issues

They belong in docs/TODO.md.

## Writing

### RM12 Be concise

A section longer than a screenful probably belongs in a separate doc.

**Why.** READMEs should be scannable.

### RM13 Lead with what the crate does, not how it is built

### RM14 Prefer a concrete example to a prose description

### RM15 Link, don't duplicate

Point to docs.rs for API details, design docs for rationale, and user docs for operations (RM8, RM9).

## Naming

### RM16 Title the README with the crate name as-is

**Do.** `# hardy-bpv7`

**Don't.** `# BPv7 Library`

**Check.** `diff <(sed -n '1s/^# //p' README.md) <(grep -m1 '^name = ' Cargo.toml | cut -d'"' -f2)` prints nothing.

### RM17 Use relative paths for links within the repo

**Do.** `docs/design.md`

**Don't.** An absolute URL to the same file.

**Check.** `grep -n 'github.com/ricktaylor/hardy/\(blob\|tree\)' README.md` prints nothing.

### RM18 Avoid images; prefer text descriptions

**Exceptions.** Images that add significant clarity.

**Check.** `grep -nE '!\[[^]]*\]\(' README.md` lists every image.

## Templates

Start a new README from the template for its kind: [a library crate](templates/readme_library.md), [a server or binary crate](templates/readme_binary.md), or [a small or internal library crate](templates/readme_small.md), the last for crates under about 200 lines with a single responsibility.

## Before handing back

- [ ] Do the first two sentences say what the crate does and its role in Hardy? (RM1, RM2, RM13)
- [ ] Does a binary or public API crate give a quick start or usage example, and a server binary a configuration reference? (RM4, RM5)
- [ ] Is nothing duplicated from rustdoc, the design doc, the coverage report, or docs/TODO.md? (RM8, RM9, RM10, RM11, RM15)
- [ ] Are the key features listed and concrete examples used, so a crates.io or docs.rs reader can decide? (RM3, RM14)
- [ ] Is the title the crate name as-is? (RM16)
- [ ] Do in-repo links use relative paths? (RM17)
- [ ] Are the design doc, coverage report, API documentation, and user documentation linked, with no test plan links? (RM6, RM7)
