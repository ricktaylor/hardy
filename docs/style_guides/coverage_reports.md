# Test Coverage Report Style Guide

**Scope.** The per-crate `test_coverage_report.md` documents and the root-level report that summarises them. A coverage report records the current state of test verification against requirements — what is tested, how, and what remains — for reviewers assessing compliance and engineers planning test work. Read it when writing or updating one.

## What belongs

### CR1 Report the current state of verification and keep the report current

A coverage report is a living document, updated when tests are added, not a snapshot frozen in time: git history is the record of changes (CR8), and there is no freeze or "uprev, don't rewrite" ceremony. Anchor each report to the crate version it reflects rather than to a review date.

**Why.** The V-model review gates (TRR/VRR) concluded at v0.1.0, so Hardy is in continuous-improvement mode and the reports are maintained alongside the code.

### CR2 Include the LLR verification status: which requirements are verified and by which tests

### CR3 Include the test inventory: what tests exist, where they are, and what they cover

### CR4 Include line coverage metrics from `cargo llvm-cov` / `lcov`

CR38 governs how Section 4 presents them.

### CR5 Include a gap analysis: what is not yet tested and why

### CR6 Record the tests in other crates that verify requirements assigned to this crate

Mark them per CR11 and CR13.

## What does not belong

### CR7 Link to the test plans instead of duplicating their test descriptions

### CR8 Do not include bug reports or change history

**Why.** Coverage reports track current state, not history.

### CR9 Do not explain how the code works

**Why.** The design doc does that.

### CR10 Report what is covered, not what coverage should be

## Cross-crate references

These rules apply when a crate delegates verification to another crate.

### CR11 Mark a delegated LLR `Verified (other-crate)` in the LLR table and cite the specific test

CR33 writes the Section 1 Result for the same case as `Pass (<crate>)`.

### CR12 Mark a plan section covered by another crate `Delegated to <crate>` and show in-scope versus total

In Coverage vs Plan (Section 3), use `—` for the Planned and Implemented counts and `Delegated to <crate>` in Status, with the explanation there; adjust the totals to show "in-scope" vs "total".

### CR13 Count a cross-crate verification only in the report of the crate that owns the LLR

If a test in crate A verifies an LLR assigned to crate B, only crate B's report counts it as verified; crate A's report notes it as `Verified (crate B)` (CR11) without inflating its own counts.

## Formatting

### CR14 Align the header table with `| :--- | :--- |`

**Check.** `grep -c '^| :--- | :--- |$' docs/test_coverage_report.md` prints at least 1.

### CR15 Write dates as `YYYY-MM-DD`

### CR16 Write test function names as `<file>::<function_name>`

**Do.** `parse.rs::ccsds_compliance`

### CR17 Bold the ID in every LLR reference

**Do.** `**1.1.30**`

**Check.** `grep -nE '^\| [0-9]+\.[0-9]+\.[0-9]+ \|' docs/test_coverage_report.md` prints nothing (it lists unbolded IDs in a table's first column).

### CR18 Give line coverage to one decimal place and plan coverage to none

**Do.** 78.2% for line coverage; 92% for plan coverage.

### CR19 Write source paths relative to `src/` and test script paths relative to the crate root

### CR20 Link a plan reference to the plan file and bracket the plan's Test Suite ID

**Do.** `[UTP-BPV7-01]`

## Root-level report

The root-level report is `docs/test_coverage_report.md`.

### CR21 List every test plan with its crate and status

### CR22 Aggregate test counts across unit, fuzz, component, and interop tests

### CR23 Summarise PICS compliance

### CR24 Identify gaps that cut across crates

### CR25 Link to the per-crate reports rather than duplicating their content

## Requirements traceability

The coverage reports form part of the deliverable verification chain defined in [requirements.md](../requirements.md):

```
Part 2: Top-level Requirements (REQ-1, REQ-2, ...)
    │
Part 4: Verification Matrix (mid-level: 1.1, 1.2, 3.1, 3.2, ...)
    │
    ├── "compliance verification matrix" (1.1, 3.1, ...) → PICS Proforma / RFC compliance docs
    │
    └── "test verification report" (1.2, 3.2, ...) → Coverage Report §1 LLR table
            │
Part 3: Low-Level Requirements (LLR 1.1.1, 1.1.2, ...)
            │
            └── Individual test functions → Pass/Fail
```

### CR26 Map Part 4 mid-level requirements to the crate-level reports that satisfy them in the root-level report

## Report outline

Every coverage report follows this skeleton (CR27). The header template and per-section outlines below are the template; the rules that govern each section follow under [Section-by-Section Rules](#rules-per-section).

```markdown
# <Crate Name> Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `<crate-name>` |
| **Standard** | <RFC or spec reference, if applicable> |
| **Test Plans** | [links to unit, component, fuzz test plans] |
```

**Section 1: LLR Coverage Summary (Requirements Verification Matrix).** This section serves as the **test verification report** referenced by the [Part 4 Requirements Verification Matrix](../requirements.md#part-4-requirements-verification-matrix), providing end-to-end traceability from top-level requirements through LLRs to individual test results. It is a table mapping every LLR assigned to this crate to its verification status and result (CR28–CR33):

```markdown
| LLR | Feature | Result | Test | Part 4 Ref |
| :--- | :--- | :--- | :--- | :--- |
| **1.1.25** | Valid canonical bundle generation | Pass | `builder.rs::test_builder` + CLI CREATE-01..03 | 1.2 |
| **1.1.33** | Bundle Age for expiry | N/A | Enforced by BPA, not parser | 1.2 |
```

The Part 4 matrix defines two types of mid-level requirement:

- **Compliance matrix** (e.g., 1.1, 3.1): "deliver a compliance verification matrix" — satisfied by the PICS proforma or RFC compliance matrix documents
- **Test verification** (e.g., 1.2, 3.2): "demonstrate support via a test verification report" — satisfied by this LLR table, where every row with `Result = Pass` is evidence of verification

**Section 2: Test Inventory.** All tests, grouped by type (CR34–CR35):

- **Unit tests**: table with columns `Test Function | File | Plan Section | Scope`
- **Component/integration tests**: separate subsection with test script path and suite breakdown
- **Fuzz tests**: table with `Target | File | Status`

**Section 3: Coverage vs Plan.** A table cross-referencing test plan sections against implementation status (CR12, CR36–CR37), where **Planned** is the number of scenarios in the test plan and **Implemented** is the number with passing tests:

```markdown
| Section | Scenario | Planned | Implemented | Status |
```

**Section 4: Line Coverage.** A short pointer to the generated coverage figures, not a number dump (CR38–CR43): a link to the generated summary and the live dashboards, a note of what the numbers exclude, and any anomalies explained in prose. The underlying measurement (for reference) is `cargo llvm-cov test --package <name> --lcov` + `lcov --summary`, which `scripts/run_lcov.sh` runs for you. For crates with fuzz targets, a **Fuzz Coverage** subsection shows how to generate fuzz coverage from the corpus:

````markdown
### Fuzz Coverage

```
cargo +nightly fuzz coverage <target>
cargo +nightly cov -- export --format=lcov ...
lcov --summary ./fuzz/coverage/<target>/lcov.info
```
````

**Section 5: Test Infrastructure.** A brief description of how tests are structured: what test helpers/fixtures exist (e.g., `make_store()`, `Bpa::builder()`), what mock types are used and where they live, runtime requirements (e.g., `multi_thread` for concurrent tests), and patterns that future test authors should follow. Optional for simple crates with straightforward tests (CR27).

**Section 6: Key Gaps.** A table of remaining coverage gaps (CR44–CR46):

```markdown
| Area | Gap | Severity | Notes |
```

**Section 7: Conclusion.** A single paragraph summarising: total test count and plan coverage percentage; line coverage percentage; how many LLRs are verified (the headline metric); key strengths (what's well-tested); primary remaining gaps (if any); other test layers that contribute (fuzz, interop, CLI).

## Rules per section

### CR27 Follow the skeleton in order and omit a section only when it is genuinely not applicable

**Exceptions.** A section that is genuinely not applicable (e.g., no fuzz targets); Section 5 (Test Infrastructure) for simple crates with straightforward tests; Section 4 (Line Coverage) per CR42.

### CR28 Lead Section 1 with a one-line summary of LLR results

**Do.** "All LLRs verified (N pass, M N/A)" or "N of M LLRs pass".

### CR29 List every LLR assigned to the crate in the Section 1 table, even if N/A or not tested

**Do.** `| **1.1.33** | Bundle Age for expiry | N/A | Enforced by BPA, not parser | 1.2 |`

### CR30 Use only the four Result values in Section 1

The Result column holds `Pass` (test exists and passes), `Fail` (test exists and fails), `N/A` (not applicable to this crate), or `Not tested` (no test exists).

### CR31 Cite specific test function names, not just file paths, in the Section 1 Test column

**Do.** `` `builder.rs::test_builder` + CLI CREATE-01..03 ``

### CR32 Fill the Section 1 Part 4 Ref column with the mid-level requirement the LLR traces to

The ID comes from the [Part 4 matrix](../requirements.md#part-4-requirements-verification-matrix).

**Why.** The LLR table closes the loop from Part 4 "test verification report" requirements to individual test results, and this column makes that traceability explicit.

**Do.** `1.2` for "demonstrate support via a test verification report of 1.1".

### CR33 Name the verifying crate in the Section 1 Result when another crate's tests verify an LLR

Write `Pass (<crate>)`, cite the specific test, and keep the Part 4 Ref tracing to the top-level requirement. CR11 writes the same case as `Verified (other-crate)`.

**Do.** `Pass (bpv7)`

### CR34 Give a total count for each test group in Section 2

### CR35 Say so in Section 2 when a crate has no unit tests, and point to the test plan's rationale

The test plan should explain why — thin wrapper, logic verified end-to-end, or backend-specific scenarios that would test third-party library semantics; do not duplicate the rationale in both documents.

**Do.** "No unit tests are implemented" followed by "see `PLAN-FOO-01` §4 for rationale".

### CR36 Use only the three Status values in Section 3

The Status column holds `Complete`, `N/M remaining`, or `Delegated to <crate>` (CR12).

### CR37 End the Section 3 table with a total row that gives the percentage

### CR38 Point Section 4 at the generated coverage summary instead of pasting figures

`scripts/run_lcov.sh` measures every crate and writes the unit and fuzz line/function figures to [`docs/coverage_summary.md`](../coverage_summary.md), the single source of truth; CI/CFLite publish the live dashboards. Link to both. CR4 asks for the metrics themselves.

**Why.** Pasted figures drift.

### CR39 Do not hand-maintain per-file breakdown tables in Section 4

Link to the live HTML coverage if a per-file view is needed.

**Why.** They go stale fastest.

### CR40 State in Section 4 what the numbers exclude

**Do.** "unit tests only" or "includes integration tests".

### CR41 Explain coverage anomalies in Section 4 prose

Unlike the figures (CR38), this prose is written by hand.

**Do.** Generic monomorphisation inflating function counts, Display impls at 0%, storage backends verified via the harness.

### CR42 Give the command block in Section 4 when line coverage has not been measured

Include the command block so the reader can run it, and leave space for results to be added.

**Do.**

```
cargo llvm-cov test --package <name> --lcov --output-path lcov.info --html
lcov --summary lcov.info
```

**Don't.** "has not been run"

**Exceptions.** If line coverage is genuinely not applicable (e.g., thin wrapper with no unit tests and all verification via external harness), state why and omit the section.

### CR43 Include a Fuzz Coverage subsection in Section 4 for crates with fuzz targets

Show how to generate fuzz coverage from the corpus (the sub-outline under Document Structure); it measures which code paths the fuzzer has discovered. When both unit and fuzz coverage are available, say so and explain what each layer contributes.

**Why.** Unit tests verify correctness against known inputs; fuzz verifies robustness against adversarial input.

### CR44 List only genuine gaps in Section 6, not items covered by other crates

### CR45 Use only the three Severity values in Section 6

The Severity column holds High (LLR unverified), Medium (significant code path untested), or Low (edge case or defence-in-depth).

### CR46 Say so explicitly in Section 6 when no gaps remain

**Do.** "All LLRs verified. No significant gaps remain."

## Before handing back

- [ ] Does the report follow the skeleton in order, with a section omitted only when genuinely not applicable? (CR27)
- [ ] Is every assigned LLR in the Section 1 table, each with one of the four Result values and a specific test function cited? (CR29, CR30, CR31)
- [ ] Does the test inventory reflect the tests that exist now, with a total count per group? (CR1, CR3, CR34)
- [ ] Are cross-crate references accurate: verifying crate named, specific test cited, nothing double-counted? (CR11, CR13, CR33)
- [ ] Are delegated plan sections marked `Delegated to <crate>`, with totals showing in-scope vs total? (CR12, CR36)
- [ ] Would a reviewer know exactly what is and isn't verified: a one-line LLR summary, only genuine gaps listed, or "no gaps remain" stated explicitly? (CR28, CR44, CR46)
- [ ] Does Section 4 link to the generated summary rather than pasting figures or per-file tables? (CR38, CR39)
- [ ] Are LLR IDs bold, test names `<file>::<function_name>`, plan references bracketed, and the header table aligned `| :--- | :--- |`? (CR14, CR16, CR17, CR20)
