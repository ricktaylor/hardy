# Crate README Style Guide

**Scope.** The per-crate `README.md` files; read it when writing or updating one. A README is the entry point for someone meeting the crate for the first time and answers what it is, why it exists, and how to use it, for two audiences: crates.io and docs.rs readers deciding whether to use the crate, and Hardy developers placing it in the workspace.

## What belongs

### RM1 MUST open with a one-line description of what the crate does

### RM2 MUST state the crate's role in Hardy

### RM3 MUST list the key features and capabilities

### RM4 MUST give a quick start or usage example in binaries and public API crates

### RM5 MUST give a configuration reference in server binaries

### RM6 MUST link to the design doc, coverage report, API documentation, and user documentation

The user documentation link points at the relevant section of the [user documentation](https://ricktaylor.github.io/hardy/).

### RM19 MUST write every section of the template for the crate's kind, in its order

The templates are for [a library crate](templates/readme_library.md), [a server or binary crate](templates/readme_binary.md), and [a small or internal library crate](templates/readme_small.md), the last for crates under about 200 lines with a single responsibility. Follow its order and drop a section that does not apply; no stub lines. The user documentation link points at the relevant section of the [user documentation](https://ricktaylor.github.io/hardy/).

### RM7 MUST NOT link test plans from the README

**Why.** Test plans are referenced from the coverage report.

**Check.** `grep -n 'test_plan' README.md` prints nothing.

## What does not belong

### RM8 MUST NOT include an exhaustive API reference

It belongs in rustdoc.

### RM9 MUST NOT include design rationale

It belongs in the design doc.

### RM10 MUST NOT include test coverage details

They belong in the coverage report.

### RM11 MUST NOT include TODO lists or known issues

They belong in docs/TODO.md.

## Writing

### RM12 SHOULD keep every section within a screenful; move anything longer to its own doc

**Why.** READMEs should be scannable.

### RM13 SHOULD lead with what the crate does, not how it is built

### RM14 SHOULD give a concrete example rather than a prose description

### RM15 SHOULD link rather than duplicate

Point to docs.rs for API details, design docs for rationale, and user docs for operations (RM8, RM9).

## Naming

### RM16 MUST title the README with the crate name as-is

**Do.** `# hardy-bpv7`

**Don't.** `# BPv7 Library`

**Check.** `diff <(sed -n '1s/^# //p' README.md) <(grep -m1 '^name = ' Cargo.toml | cut -d'"' -f2)` prints nothing.

### RM17 MUST use relative paths for links within the repo

**Do.** `docs/design.md`

**Don't.** An absolute URL to the same file.

**Check.** `grep -n 'github.com/ricktaylor/hardy/\(blob\|tree\)' README.md` prints nothing.

### RM18 SHOULD NOT use images; text describes

**Exceptions.** Images that add significant clarity.

**Check.** `grep -nE '!\[[^]]*\]\(' README.md` lists every image.

## Checklist

- [ ] Is every section of the template for the crate's kind present, in its order? (RM19)
- [ ] Does the README lead with what the crate does, not how it is built? (RM13)
- [ ] Is nothing duplicated from rustdoc, the design doc, the coverage report, or docs/TODO.md? (RM8, RM9, RM10, RM11, RM15)
- [ ] Are concrete examples used where they beat prose, so a crates.io or docs.rs reader can decide? (RM14)
- [ ] Is every section within a screenful? (RM12)
- [ ] Is the title the crate name as-is? (RM16)
- [ ] Do in-repo links use relative paths? (RM17)
- [ ] Do the documentation links follow the template, with no test plan links? (RM7, RM19)
