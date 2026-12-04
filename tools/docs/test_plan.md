# Test Plan: CLI Tools (bp command)

| Document Info | Details |
| :--- | :--- |
| **Functional Area** | CLI Tools |
| **Module** | `hardy-tools` |
| **Requirements Ref** | [REQ-19](../../docs/requirements.md#req-19-a-well-featured-suite-of-management-and-monitoring-tools), [LLR 19.2.x](../../docs/requirements.md#tools-192) |
| **Test Suite ID** | PLAN-TOOLS-01 |
| **Version** | 1.0 |

## 1. Introduction

This document details the testing strategy for the `hardy-tools` crate, which provides the `bp` CLI binary. The `bp` command offers the `ping` subcommand for measuring bundle round-trip time and the `send` subcommand for originating one bundle to a destination endpoint. Both embed a BPA and dial one peer over a convergence layer, so the crate is a thin CLI wrapper over `bpa`, `bpv7` and `tcpclv4`; `bp send` has integration tests, and the rest is exercised by interop test scripts.

## 2. Requirements Mapping

The following requirements from **[requirements.md](../../docs/requirements.md)** are verified by the tests referenced in this plan:

| LLR ID | Description | Test Method |
| :--- | :--- | :--- |
| **19.2.1** | Rate-controlled bundle sending tool. | Interop test scripts. |
| **19.2.2** | Report the response a remote service sends to a received bundle. | Interop test scripts: `bp ping` reports the echo service's reply. |
| **19.2.3** | Round-trip time reporting (`bp ping`). | Interop test scripts. |
| **19.2.4** | Tools do not rely on BPv7 status reports. | Design review: `bp ping` measures round trips against an echo service, not reports; `bp send`'s reports are opt-in with `--report`, and `a_wait_that_expires_still_succeeds` pins that a report that never comes exits `0`. |
| **19.2.5** | Tools run without a local BPA. | Design review (standalone binary with an embedded BPA). |

## 3. Test Coverage

### Bundle Tool Integration Tests

The `bpv7/tools/tests/bundle_tools_test.sh` script provides 26 integration tests covering the underlying bundle manipulation commands (create, inspect, sign, encrypt, validate, pipeline). These verify the `bpv7` tooling that `bp` depends on.

### Interop Tests

The `bp ping` subcommand is exercised by the interop test scripts ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)), which verify end-to-end round-trip against 7 peer implementations.

### `bp send` Integration Tests

`tools/tests/send.rs` runs the built `bp` binary against one in-process `hardy-bpa` node it dials over TCPCLv4, listening on a kernel-assigned port. The peer is node 2 and has no route onward, so anything it cannot deliver locally it deletes with reason 6. The cases are the deletion report from that next hop (exit status 1), a delivery report from a destination that sends nothing back, a reply ending a wait asked for without any report, a send without reports returning at once, a destination the command itself cannot route, which the embedded BPA drops at the originate door (exit status 2, since the bundle never left this node), a payload read from standard input with `--file -` and checked as the echo reflects it, a wait that expires with nothing to report (exit status 0), and a deleting hop whose reception and deletion share one report, where only the deletion carries the reason code and both lines carry the node's own status time. Each case leaves one event able to end the wait, so a report and a reply never race to decide the output.

## 4. Unit Test Cases

The report-resolution logic of `bp send` has four inline tests: a report on another bundle does not end the wait, a report on a fragment of the sent bundle does, the first delivery or deletion report decides the exit status, and a deletion reported by the command's own node is told apart from a peer's. Four cover the report kinds the arguments name: each kind names its own, `all` names every kind, kinds accumulate, and nothing is requested by default. Five cover what the rest of the arguments resolve to: only a report asked for or an explicit wait is waited on, a bundle asking for nothing carries no send options, the payload is the text given or an empty one, a payload file that cannot be read is named in the error, and the news that a bundle never left this node names `--via` only when no next hop was given. Six cover the argument types both subcommands share, each pinning a refusal that would otherwise surface after a BPA had started: a built-in CLA given no peer to dial, an external CLA given a peer it has no use for, an unknown built-in CLA name, a source naming a node's administrative endpoint rather than a service, a destination EID naming no node, and a destination that is no EID at all. One further test runs clap's own checks over the derived command line, which cover a short flag used twice and a default value the argument's own parser would reject. No other unit tests are planned. The crate is otherwise a CLI dispatcher (clap `Parser` + `Subcommand`) that delegates to `bpa` for bundle processing and `bpv7` for bundle construction, both tested independently.

## 5. Execution Strategy

* **Bundle Tool Tests:** `bpv7/tools/tests/bundle_tools_test.sh`
* **`bp send` Tests:** `cargo test -p hardy-tools --test send`
* **Interop Tests:** [`tests/interop/run_all.sh`](../../tests/interop/run_all.sh) (see [`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md))
