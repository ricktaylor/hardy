# Tools Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-tools` |
| **Crate version** | `0.2.0` |
| **Standard** | — |
| **Test Plans** | [`PLAN-TOOLS-01`](test_plan.md), [`COMP-BPV7-CLI-01`](../../bpv7/docs/component_test_plan.md), [`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

This crate provides the `bp` CLI binary (ping, bundle, cbor subcommands). CLI integration tests are defined in `bpv7/tools/tests/bundle_tools_test.sh` (26 tests). The `bp ping` subcommand is exercised by the interop test suite ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)).

| Part 4 Ref | Requirement | Result | Verified By |
| :--- | :--- | :--- | :--- |
| 19.2 | Tools for testing correct functioning of the solution | **Pass** | 26 CLI integration tests + interop ping tests |
| 19.2.1 | Rate-controlled bundle sending | **Pass** | Interop test scripts (`bp ping -c N -i DURATION`) |
| 19.2.3 | Round-trip time reporting | **Pass** | Interop test scripts (`bp ping` RTT output) |
| 19.2.4 | Tools do not rely on status reports | **Pass** | Design review — `bp ping` uses an echo service, not reports; `bp send`'s reports are opt-in (`--report`), and `a_wait_that_expires_still_succeeds` pins that a report that never comes exits `0` |
| 19.2.5 | Tools run without a local BPA | **Pass** | Design review — standalone binary with an embedded BPA |

## 2. Test Inventory

### Unit Tests

Four inline tests cover `bp send`'s report resolution, nine what its arguments resolve to, six the argument types both subcommands share and the refusals they make before a BPA is built, and one runs clap's own checks over the derived command line — see [`PLAN-TOOLS-01`](test_plan.md) §4.

### `bp send` Integration Tests

Test file: [`tools/tests/send.rs`](../tests/send.rs) — 8 tests running the `bp` binary against one in-process peer node it dials over TCPCLv4: a deletion report from the next hop (reason 6, exit status 1), a delivery report from a destination that sends nothing back, a reply ending a wait asked for without any report, a send without reports, a destination the command cannot route, dropped at the originate door (exit status 2, since the bundle never left this node, with the `--via` hint on standard error), a payload read from standard input with `--file -`, a wait that expires with nothing to report (exit status 0), and a deleting hop whose reception and deletion share one report, where only the deletion carries the reason code and both lines carry the node's own status time.

### CLI Integration Tests

Test script: [`bpv7/tools/tests/bundle_tools_test.sh`](../../bpv7/tools/tests/bundle_tools_test.sh) — 26 tests exercising the `bundle` and `cbor` CLI tools. These tests drive the `bp` binary (built from this crate's dependencies) and verify end-to-end bundle operations.

| Suite | Tests | Coverage |
| :--- | :--- | :--- |
| Bundle Creation | 3 | CREATE-01..03: create, inspect, extract payload |
| Block Manipulation | 3 | add-block (hop-count, age), remove-block |
| Security (BIB) | 5 | Sign, verify, remove-integrity |
| Security (BCB) | 6 | Encrypt, inspect encrypted, extract with keys, remove-encryption |
| Validation | 2 | Validate plain + encrypted bundles |
| Rewrite & Canonicalization | 1 | Rewrite valid bundle |
| Pipeline Operations | 3 | create-sign-encrypt, decrypt-extract |
| Primary Block Security | 1 | Sign primary block with CRC |
| Error Handling | 1 | Reject invalid arguments |
| **Total** | **26** | |

## 3. Coverage vs Plan

Coverage is measured against [`PLAN-TOOLS-01`](test_plan.md). The CLI tests are also defined in the bpv7 component test plan and primarily verify bpv7 library behaviour through the CLI tool layer.

| Scope | Planned | Implemented | Status |
| :--- | :--- | :--- | :--- |
| CLI integration (via bpv7 component plan) | 26 | 26 | Complete |
| Unit tests (report resolution, argument resolution, argument types, command-line validity) | 20 | 20 | Complete |
| Unit tests (privilege checks) | — | 0 | No plan exists |

## 4. Line Coverage

Line coverage is not useful for this crate. The `bp` binary is ~100 lines of CLI dispatch code. All substantive logic lives in `hardy-bpa`, `hardy-bpv7`, and `hardy-tcpclv4`, which have their own coverage reports.

## 5. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| CLI wrappers | No unit tests for privilege checks | Low | Thin wrapper; logic verified end-to-end by CLI integration tests |
| Ping subcommand | No dedicated test coverage for `bp ping` | Low | Exercised by interop tests |

## 6. Conclusion

26 CLI integration tests verify end-to-end bundle operations through the `bp` tool, covering creation, inspection, signing, encryption, validation, rewriting, and pipeline workflows. These tests are attributed to the bpv7 component test plan and provide evidence for bpv7 LLR verification. `bp send` adds 8 integration tests against an in-process peer, and 20 unit tests cover what the arguments resolve to and the refusals they make before a BPA is built. Line coverage is not applicable.
