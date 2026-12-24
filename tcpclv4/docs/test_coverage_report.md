# TCPCLv4 Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-tcpclv4` |
| **Crate version** | `0.4.0` |
| **Standard** | RFC 9174 — Delay-Tolerant Networking TCP Convergence-Layer Protocol Version 4 |
| **Test Plans** | [`PLAN-TCPCL-01`](component_test_plan.md), [`FUZZ-TCPCL-01`](fuzz_test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

8 of the 9 current Low-Level Requirements 3.1.1 to 3.1.10 derived from REQ-3 pass, and 3.1.9 is not tested (3.1.3 withdrawn in requirements 1.3): its Network Address method is not exercised (see §6). LLRs 3.1.11 and 3.1.12 are not yet implemented. Compliance is verified through interoperability testing ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)) against 5 other TCPCLv4 implementations.

| LLR | Feature | Result | Test | Part 4 Ref |
| :--- | :--- | :--- | :--- | :--- |
| **3.1.1** | Active session establishment | Pass | Interop: Hardy initiates to dtn7-rs, HDTN, DTNME, Unibo-BP, ION `master` | 3.2 |
| **3.1.2** | Passive session establishment | Pass | Interop: dtn7-rs, HDTN, DTNME, Unibo-BP, ION `master` initiate to Hardy | 3.2 |
| **3.1.3** | Withdrawn in requirements 1.3 (connection reuse serves REQ-13) | — | Connection reuse still exercised by interop multi-ping | — |
| **3.1.4** | Local Node IDs in SESS_INIT | Pass | Interop: IPN node ID exchange with all peers | 3.2 |
| **3.1.5** | Configurable session parameters | Pass | Interop: negotiated values with all peers | 3.2 |
| **3.1.6** | Extension items in SESS_INIT | Pass | Interop: passively exercised | 3.2 |
| **3.1.7** | TLS support | Pass | Interop: mutual TLS with Unibo-BP, DTNME and ION `master`, Hardy dialling and listening (IOP-14) | 3.2 |
| **3.1.8** | TLS enabled by default | Pass | Interop: default configuration | 3.2 |
| **3.1.9** | TLS Entity Identification | Not tested | Interop: the DNS Name method only, Hardy dialling Unibo-BP, DTNME or ION `master` verifies the name `localhost` (IOP-14); the Network Address method is not exercised (see §6) | 3.2 |
| **3.1.10** | Session keepalive | Pass | Interop: long-running tests | 3.2 |

## 2. Test Inventory

### Interoperability Tests

| Peer | Organisation | Direction | Status |
| :--- | :--- | :--- | :--- |
| **Hardy** | Aalyria | Hardy ↔ Hardy | Passing |
| **dtn7-rs** | Community | Hardy ↔ dtn7-rs | Passing |
| **HDTN** | NASA Glenn | Hardy ↔ HDTN | Passing |
| **DTNME** | NASA Marshal | Hardy ↔ DTNME | Passing |
| **Unibo-BP** | University of Bologna | Hardy ↔ Unibo-BP | Passing |
| **ION `master`** | NASA JPL | Hardy ↔ ION `master`, mutual TLS only (IOP-14) | Passing |

Each test exercises bidirectional bundle transfer: contact header exchange, SESS_INIT negotiation, XFER_SEGMENT/XFER_ACK data transfer, and session teardown. See [`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md) for details.

### Unit Tests (133 tests)

The crate has 133 unit tests in `src/` and 15 integration tests in `tests/config.rs`. The table maps the tests for the planned UT-TCP scenarios. The rest cover session pooling, the connection registry and its adjacencies, the writer task, the receive-side transfer state machine and the ingest task, TLS material, the builder, the entity's dial path, the TLS handshake and the SESS_TERM reply under the contact deadline, none of which the plan lists as a scenario.

| Test ID | File | Tests | Scope |
| :--- | :--- | :--- | :--- |
| UT-TCP-01 | `codec.rs` | 28 | Message encode/decode round-trip for all 7 message types, back-to-back framing, every proper prefix, malformed extension lists, the segment MRU bound, the encoder's length derivation and its U16 item bound, an item overrunning its list before its value arrives, a failed encode leaving the send buffer as it found it, reserved flag bits, invalid type, incomplete data |
| UT-TCP-02 | `connection/context.rs`, `connection/connect.rs` | 7 | Contact header: CAN_TLS per role, a bad magic dropped without a reply, SESS_TERM on a version mismatch and on a plaintext peer under required TLS, the TCPCLv3 SHUTDOWN courtesy, and one contact deadline spanning every step on each side |
| UT-TCP-03 | `session.rs` | 6 | Keepalive negotiation (local/peer min), segment MRU negotiation, disabled cases |
| UT-TCP-04 | `session.rs` | 6 | Fragment logic: single segment, exact MTU, 10-segment split, remainder, START/END flags, reserved bits in the peer's acks ignored |
| UT-TCP-05 | `codec.rs` | 3 | Reason code round-trip (SESS_TERM, XFER_REFUSE), unassigned/private ranges |
| UT-TCP-06 | `connection/mod.rs` | 1 | Adjacency log lines: withheld pools, a handover, an unreachable node |
| UT-TCP-07 | `connection/mod.rs` | 1 | Handover round trip: an accepted pool withheld by a dialled pool is advertised again |
| UT-TCP-08 | `connection/mod.rs` | 1 | Registration at another address waits for a teardown in flight |
| UT-TCP-09 | `connection/mod.rs` | 1 | A session busy with a transfer counts until it unregisters |
| UT-TCP-10 | `connection/mod.rs` | 2 | Transfer permits bounded per peer, and evicted with the peer's last session |
| UT-TCP-11 | `connection/mod.rs` | 1 | Accepted sessions never make a pool dialable |
| UT-TCP-12 | `tcpclv4.rs` | 1 | `transmit` never dials an address only accepted sessions reached |
| UT-TCP-13 | `connection/context.rs`, `connection/connect.rs` | 2 | A peer announcing a Segment MRU or Transfer MRU of 0 is terminated with Contact Failure, on the passive and the active side |
| UT-TCP-14 | `connection/mod.rs`, `tcpclv4.rs` | 7 | `forward` refuses a bundle longer than the peer's Transfer MRU over a dialled and an accepted session; a session's `ConnectionTx` refuses it, idle, busy, or dialled by the transfer itself, and the session stays up; a bundle of exactly the limit delivered; the pool's limit the smallest of the sessions it holds |
| UT-TCP-15 | `session.rs` | 1 | A peer's XFER_REFUSE, with each reason code but Completed and Retransmit, fails the transfer and leaves the session up |

### Fuzz Tests

| Target | File | Status |
| :--- | :--- | :--- |
| Passive (listener) | `fuzz_targets/passive.rs` | Implemented |
| Active (connector) | `fuzz_targets/active.rs` | Implemented |

**Totals:** 6 interop test suites, 133 unit tests, 15 integration tests, 2 fuzz targets.

## 3. Coverage vs Plan

### 3.1 Section 4 — Component Tests (TCP-01 to TCP-13)

TCP-01 to TCP-10 are covered by interop testing (9, TCP-09 only in part) or fuzz testing (1), and TCP-12 and TCP-13 by unit tests over loopback. No dedicated component test harness is required.

| Test ID | Scenario | LLR | Covered By |
| :--- | :--- | :--- | :--- |
| TCP-01 | Active/Passive Handshake | 3.1.1, 3.1.2 | Interop (every test) |
| TCP-02 | Session Parameters | 3.1.4, 3.1.5 | Interop (node ID + params) |
| TCP-03 | Data Segmentation | — | Interop (bundle transfer) |
| TCP-04 | Keepalive | 3.1.10 | Interop (long-running tests) |
| TCP-05 | TLS Handshake (Default) | 3.1.7, 3.1.8 | Interop (TLS-capable peers) |
| TCP-06 | TLS Disabled | 3.1.8 | Interop (`--no-tls` config) |
| TCP-07 | Connection Pooling | — (REQ-13) | Interop (multi-ping reuse) |
| TCP-08 | Protocol Error | — | Fuzz (adversarial byte streams) |
| TCP-09 | TLS Entity ID | 3.1.9 | Interop, in part: the DNS Name method only (IOP-14); the Network Address method is not exercised |
| TCP-10 | Session Extensions | 3.1.6 | Interop (passively exercised) |
| TCP-12 | Dial Attempts | 3.1.1 | Unit (`tcpclv4::connect_gives_up_after_five_attempts`) |
| TCP-13 | IPv6 Listening | 3.1.1 | Unit (`tcpclv4::a_session_runs_over_ipv6_loopback`), skipped where the host has no IPv6 loopback |

### 3.2 Section 5 — Unit Tests (UT-TCP-01 to UT-TCP-15)

| Test ID | Scenario | Source | Status |
| :--- | :--- | :--- | :--- |
| UT-TCP-01 | Message SerDes | `src/codec.rs` | **Complete** (28 tests) |
| UT-TCP-02 | Contact Header | `src/connection/context.rs`, `src/connection/connect.rs` | **Complete** (`context.rs::contact_header_flags_are_role_honest`, `context.rs::passive_rejects_bad_magic_without_a_reply`, `context.rs::passive_version_mismatch_terminates`, `context.rs::passive_required_tls_terminates_plaintext_peer`, `connect.rs::active_v3_peer_gets_tcpclv3_shutdown`, `context.rs::the_contact_deadline_spans_every_step`, `connect.rs::the_dialled_contact_deadline_spans_every_step`) |
| UT-TCP-03 | Parameter Negotiation | `src/session.rs` | **Complete** (6 tests) |
| UT-TCP-04 | Fragment Logic | `src/session.rs` | **Complete** (6 tests) |
| UT-TCP-05 | Reason Codes | `src/codec.rs` | **Complete** (3 tests) |
| UT-TCP-06 | Adjacency Logging | `src/connection/mod.rs` | **Complete** (`connection::adjacency_changes_are_logged`) |
| UT-TCP-07 | Handover Round Trip | `src/connection/mod.rs` | **Complete** (`connection::a_withheld_accepted_pool_is_advertised_again_when_the_dialled_pool_goes`) |
| UT-TCP-08 | Registry-wide Membership Lock | `src/connection/mod.rs` | **Complete** (`connection::registration_at_another_address_waits_for_a_teardown_in_flight`) |
| UT-TCP-09 | Busy Session Accounting | `src/connection/mod.rs` | **Complete** (`connection::a_session_busy_with_a_transfer_counts_until_it_unregisters`) |
| UT-TCP-10 | Per-peer Transfer Permits | `src/connection/mod.rs` | **Complete** (`connection::transfer_permits_are_bounded_per_peer`, `connection::a_peers_transfer_permits_go_with_its_last_session`) |
| UT-TCP-11 | Accepted Pools Stay Undialable | `src/connection/mod.rs` | **Complete** (`connection::accepted_sessions_never_make_a_pool_dialable`) |
| UT-TCP-12 | No Dial to an Accepted Pool's Address | `src/tcpclv4.rs` | **Complete** (`tcpclv4::transmit_never_dials_an_address_only_accepted_sessions_reached`) |
| UT-TCP-13 | Zero MRU Refused | `src/connection/context.rs`, `src/connection/connect.rs` | **Complete** (`context.rs::passive_terminates_a_peer_announcing_a_zero_mru`, `connect.rs::active_terminates_a_peer_announcing_a_zero_mru`) |
| UT-TCP-14 | Peer Transfer MRU | `src/connection/mod.rs`, `src/tcpclv4.rs` | **Complete** (`connection::pool_transfer_mtu_is_the_smallest_of_its_sessions`, `tcpclv4::forward_refuses_a_bundle_over_the_peers_transfer_mru`, `tcpclv4::forward_refuses_a_bundle_over_the_transfer_mru_of_a_peer_that_dialled`, `connection::connection_tx_refuses_a_bundle_over_its_transfer_mtu`, `connection::forward_fails_a_bundle_over_the_sessions_transfer_mtu`, `connection::queued_bundle_over_the_sessions_transfer_mtu_fails`, `tcpclv4::transmit_fails_a_bundle_over_the_transfer_mru_of_the_session_it_dialled`) |
| UT-TCP-15 | Peer Refusal | `src/session.rs` | **Complete** (`session::forward_to_peer_fails_a_refused_transfer_and_stays_up`) |

The `config::Config` conversion and schema are covered by `tests/config.rs` (15 tests): each field that can fail reaches the builder (listener bind, trust anchor, CA directory, identity, client auth, required TLS without an identity, the transfer MRU as the declared receive limit); the builder mapping touches no file until `build()`; and, under the `serde` feature, the schema rules the library owns — kebab-case keys parsing into the exact value, a serialized config parsing back to itself, `keepalive-interval: null` refused, a lone identity half refused, out-of-range scalars refused, and unknown keys refused at every level.

### 3.4 Section 6 — Scaling Tests (TCPCL-SCALE-01 to TCPCL-SCALE-04)

| Test ID | Scenario | Status |
| :--- | :--- | :--- |
| TCPCL-SCALE-01 | 100 concurrent sessions | Not implemented (interop is sequential) |
| TCPCL-SCALE-02 | 1000 concurrent sessions | Not implemented |
| TCPCL-SCALE-03 | Connection churn (100 conn/sec) | Not implemented |
| TCPCL-SCALE-04 | TLS handshake throughput | Not implemented |

These are performance/stress tests — appropriate for Full Activity, not initial phase.

### 3.5 Fuzz Tests (FUZZ-TCPCL-01)

| Target | File | Status |
| :--- | :--- | :--- |
| Passive (Listener) | `fuzz_targets/passive.rs` | **Implemented** — spawns listener with mock BPA, connects via loopback TCP, writes fuzz bytes |
| Active (Connector) | `fuzz_targets/active.rs` | **Implemented** — binds fake server, triggers CLA `connect()`, writes fuzz bytes as server response |

Target B (structured service logic fuzzing) was deprecated in v1.1 of the fuzz plan — the raw byte targets already exercise the session state machine through coverage-guided mutation.

## 4. Line Coverage

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The snapshot below is from the crate version in the header.

```
cargo llvm-cov test --package hardy-tcpclv4 --lcov --output-path lcov.info --html
lcov --summary lcov.info
```

```
  lines......: 24.7% (604 of 2443 lines)
  functions..: 7.0% (55 of 791 functions)
```

Unit tests cover the codec (encode/decode), negotiation logic, and segmentation calculations. The remaining 75% is session management, connection handling, TLS, and listener code which requires live TCP connections — this is exercised by interop tests (5 other implementations) and fuzz targets (2 targets), both of which run out-of-process and are not captured by `llvm-cov`.

### Fuzz Coverage

```
cargo +nightly fuzz coverage passive
cargo +nightly cov -- export --format=lcov ...
lcov --summary ./fuzz/coverage/passive/lcov.info

cargo +nightly fuzz coverage active
cargo +nightly cov -- export --format=lcov ...
lcov --summary ./fuzz/coverage/active/lcov.info
```

| Target | Line Coverage | Function Coverage |
| :--- | :--- | :--- |
| `passive` | 49.0% (1071/2187) | 49.5% (94/190) |
| `active` | 47.5% (1049/2208) | 47.4% (91/192) |

Both targets achieve similar coverage (~48%) as they now exercise the full session paths. The `passive` target (listener acceptance) and `active` target (connector session) are complementary. Combined with unit tests (24.7%), the crate has broad coverage across codec, negotiation, and session management.

## 5. Test Infrastructure

- **Unit test fixtures**: `session::tests::MockSink` (a recording `cla::Sink`, imported by path into the connection tests), `connection::context::tests::test_context` (a handshake context driven over a loopback socket pair against a scripted peer), and `writer::tests::RecordingSink` (a `Sink` that reports each operation on a channel, so the writer assertions wait on the event itself)
- **Fuzz shared library** (`fuzz/src/lib.rs`): `MockSink`, `MockBpa`, `setup_listener()`, `setup_connector()`, `FUZZ_ADDR` — shared between passive and active fuzz targets
- **Fuzz session config**: 2s contact timeout, no keepalive, tuned for per-iteration timeout (5s passive, 15s active)
- **Interop tests**: shell scripts in `tests/interop/` ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)) exercising bidirectional bundle transfer against 5 other TCPCLv4 implementations

## 6. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| TLS Entity Identification (3.1.9) | The Network Address method is not exercised: every interop test dials a loopback address, for which Hardy verifies the name `localhost` | High | Needs a dial to a non-loopback address whose certificate names it by IP address |
| Scaling tests | 0 of 4 planned scaling tests implemented | Low | Full Activity scope |

## 7. Conclusion

The TCPCLv4 crate has 133 unit tests, 15 integration tests, 6 interop test suites, and 2 fuzz targets. The component scenarios TCP-01..10 are covered: 9 by interop testing against 5 other implementations, TCP-09 only in part (the DNS Name method), and TCP-08 (protocol error handling) by adversarial fuzz testing; TCP-12 and TCP-13 are covered by unit tests. All 15 unit test scenarios are implemented. 8 of the 9 current LLRs 3.1.1 through 3.1.10 pass; 3.1.9 is not tested, as its Network Address method is not exercised. The remaining gaps are that method and the scaling tests (Full Activity scope).
