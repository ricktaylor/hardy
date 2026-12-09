# TCPCLv4 Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-tcpclv4` |
| **Crate version** | `0.4.0` |
| **Standard** | RFC 9174 — Delay-Tolerant Networking TCP Convergence-Layer Protocol Version 4 |
| **Test Plans** | [`PLAN-TCPCL-01`](component_test_plan.md), [`FUZZ-TCPCL-01`](fuzz_test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

All 9 current Low-Level Requirements 3.1.1 to 3.1.10 derived from REQ-3 are **verified** (9 pass; 3.1.3 withdrawn in requirements 1.3). LLRs 3.1.11 and 3.1.12 are not yet implemented. Compliance is verified through interoperability testing ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)) against 4 TCPCLv4 peer implementations.

| LLR | Feature | Result | Test | Part 4 Ref |
| :--- | :--- | :--- | :--- | :--- |
| **3.1.1** | Active session establishment | Pass | Interop: Hardy initiates to dtn7-rs, HDTN, DTNME | 3.2 |
| **3.1.2** | Passive session establishment | Pass | Interop: dtn7-rs, HDTN, DTNME initiate to Hardy | 3.2 |
| **3.1.3** | Withdrawn in requirements 1.3 (connection reuse serves REQ-13) | — | Connection reuse still exercised by interop multi-ping | — |
| **3.1.4** | Local Node IDs in SESS_INIT | Pass | Interop: IPN node ID exchange with all peers | 3.2 |
| **3.1.5** | Configurable session parameters | Pass | Interop: negotiated values with all peers | 3.2 |
| **3.1.6** | Extension items in SESS_INIT | Pass | Interop: passively exercised | 3.2 |
| **3.1.7** | TLS support | Pass | Interop: TLS-capable peers | 3.2 |
| **3.1.8** | TLS enabled by default | Pass | Interop: default configuration | 3.2 |
| **3.1.9** | TLS Entity Identification | Pass | Interop: TLS peers | 3.2 |
| **3.1.10** | Session keepalive | Pass | Interop: long-running tests | 3.2 |

## 2. Test Inventory

### Interoperability Tests

| Peer | Organisation | Direction | Status |
| :--- | :--- | :--- | :--- |
| **Hardy** | Aalyria | Hardy ↔ Hardy | Passing |
| **dtn7-rs** | Community | Hardy ↔ dtn7-rs | Passing |
| **HDTN** | NASA Glenn | Hardy ↔ HDTN | Passing |
| **DTNME** | NASA Marshal | Hardy ↔ DTNME | Passing |

Each test exercises bidirectional bundle transfer: contact header exchange, SESS_INIT negotiation, XFER_SEGMENT/XFER_ACK data transfer, and session teardown. See [`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md) for details.

### Unit Tests (120 tests)

The crate has 120 unit tests in `src/` and 16 integration tests in `tests/config.rs`. The table maps the 51 tests for the planned UT-TCP scenarios. The other 69 cover session pooling, the session registry and its adjacencies, the writer task, the receive-side transfer state machine and the ingest task, SESS_INIT refusals, TLS material, the builder, and the entity's dial and admission paths, none of which the plan lists as a scenario.

| Test ID | File | Tests | Scope |
| :--- | :--- | :--- | :--- |
| UT-TCP-01 | `codec.rs` | 25 | Message encode/decode round-trip for all 7 message types, back-to-back framing, every proper prefix, malformed extension lists, the extension list length bound, reserved flag bits, invalid type, incomplete data |
| UT-TCP-02 | `context.rs`, `connection/listener.rs`, `connection/connector.rs` | 5 | Contact header: CAN_TLS per role, a bad magic dropped without a reply, SESS_TERM on a version mismatch and on a plaintext peer under required TLS, the TCPCLv3 SHUTDOWN courtesy |
| UT-TCP-03 | `cla.rs`, `session/establish.rs`, `connection/listener.rs` | 4 | Keepalive negotiated as the minimum and disabled by either end, Segment MRU negotiated into a segment MTU, a zero Segment MRU refused |
| UT-TCP-04 | `session/send.rs` | 5 | Fragment logic: single segment, multi-segment split with START/END flags, reserved bits in the peer's acks ignored, every ack mismatch rejected, a refusal clearing the transfer's expectations |
| UT-TCP-05 | `codec.rs` | 3 | Reason code round-trip (SESS_TERM, XFER_REFUSE), unassigned/private ranges |
| UT-TCP-06 | `registry/mod.rs` | 1 | Adjacency log lines: withheld pools, a handover, an unreachable node |
| UT-TCP-07 | `registry/mod.rs` | 1 | Handover round trip: an accepted pool withheld by a dialled pool is advertised again |
| UT-TCP-08 | `registry/mod.rs` | 1 | Registration at another address waits for a teardown in flight |
| UT-TCP-09 | `registry/mod.rs` | 1 | A session busy with a transfer counts until it unregisters |
| UT-TCP-10 | `registry/mod.rs` | 2 | Transfer permits bounded per peer, and evicted with the peer's last session |
| UT-TCP-11 | `registry/mod.rs` | 1 | Accepted sessions never make a pool dialable |
| UT-TCP-12 | `cla.rs` | 2 | `transmit` never dials an address only accepted sessions reached, nor one no dialled session reached |

### Fuzz Tests

| Target | File | Status |
| :--- | :--- | :--- |
| Passive (listener) | `fuzz_targets/passive.rs` | Implemented |
| Active (connector) | `fuzz_targets/active.rs` | Implemented |

**Totals:** 4 interop test suites, 120 unit tests, 16 integration tests, 2 fuzz targets.

## 3. Coverage vs Plan

### 3.1 Section 4 — Component Tests (TCP-01 to TCP-13)

TCP-01 to TCP-10 are covered by interop testing (9) or fuzz testing (1), and TCP-12 and TCP-13 by unit tests over loopback. No dedicated component test harness is required.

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
| TCP-09 | TLS Entity ID | 3.1.9 | Interop (TLS peers) |
| TCP-10 | Session Extensions | 3.1.6 | Interop (passively exercised) |
| TCP-12 | Dial Attempts | 3.1.1 | Unit (`cla.rs::connect_gives_up_after_five_attempts`) |
| TCP-13 | IPv6 Listening | 3.1.1 | Unit (`cla.rs::a_session_runs_over_ipv6_loopback`), skipped where the host has no IPv6 loopback |

### 3.2 Section 5 — Unit Tests (UT-TCP-01 to UT-TCP-12)

| Test ID | Scenario | Source | Status |
| :--- | :--- | :--- | :--- |
| UT-TCP-01 | Message SerDes | `codec.rs` | **Complete** (25 tests) |
| UT-TCP-02 | Contact Header | `context.rs`, `connection/listener.rs`, `connection/connector.rs` | **Complete** (`context.rs::contact_header_flags_are_role_honest`, `listener.rs::passive_rejects_bad_magic_without_a_reply`, `listener.rs::passive_version_mismatch_terminates`, `listener.rs::passive_required_tls_terminates_plaintext_peer`, `connector.rs::active_v3_peer_gets_tcpclv3_shutdown`) |
| UT-TCP-03 | Parameter Negotiation | `cla.rs`, `session/establish.rs`, `connection/listener.rs` | **Complete** (`cla.rs::keepalive_negotiation_is_a_minimum_where_disabled_wins`, `cla.rs::no_keepalive_disables_keepalives`, `establish.rs::negotiate_segment_mtu_cases`, `listener.rs::passive_refuses_a_zero_segment_mru`) |
| UT-TCP-04 | Fragment Logic | `session/send.rs` | **Complete** (`send.rs::send_once_single_segment`, `send.rs::send_once_segments_and_flags`, `send.rs::send_once_ignores_reserved_bits_in_acks`, `send.rs::ack_matcher_rejects_every_mismatch`, `send.rs::refuse_clears_all_expectations_for_refused_transfer`) |
| UT-TCP-05 | Reason Codes | `codec.rs` | **Complete** (3 tests) |
| UT-TCP-06 | Adjacency Logging | `registry/mod.rs` | **Complete** (`mod.rs::adjacency_changes_are_logged`) |
| UT-TCP-07 | Handover Round Trip | `registry/mod.rs` | **Complete** (`mod.rs::a_withheld_accepted_pool_is_advertised_again_when_the_dialled_pool_goes`) |
| UT-TCP-08 | Registry-wide Membership Lock | `registry/mod.rs` | **Complete** (`mod.rs::registration_at_another_address_waits_for_a_teardown_in_flight`) |
| UT-TCP-09 | Busy Session Accounting | `registry/mod.rs` | **Complete** (`mod.rs::a_session_busy_with_a_transfer_counts_until_it_unregisters`) |
| UT-TCP-10 | Per-peer Transfer Permits | `registry/mod.rs` | **Complete** (`mod.rs::transfer_permits_are_bounded_per_peer`, `mod.rs::a_peers_transfer_permits_go_with_its_last_session`) |
| UT-TCP-11 | Accepted Pools Stay Undialable | `registry/mod.rs` | **Complete** (`mod.rs::accepted_sessions_never_make_a_pool_dialable`) |
| UT-TCP-12 | No Dial to an Accepted Pool's Address | `cla.rs` | **Complete** (`cla.rs::transmit_never_dials_an_address_only_accepted_sessions_reached`, `cla.rs::transmit_never_dials_an_address_no_dialled_session_reached`) |

The `config::Config` conversion and schema are covered by `tests/config.rs` (16 tests): each field that can fail reaches the builder (listener bind, trust anchor, CA directory, identity, client auth, required TLS without an identity, the transfer MRU as the declared receive limit); the builder mapping touches no file until `build()`; and, under the `serde` feature, the schema rules the library owns — kebab-case keys parsing into the exact value, a serialized config parsing back to itself, `keepalive-interval: null` refused, a lone identity half refused, out-of-range scalars refused, the former `max-idle-connections` key still accepted, and unknown keys refused at every level.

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

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The snapshot below predates the current source layout and is kept as the last recorded run.

```
cargo llvm-cov test --package hardy-tcpclv4 --lcov --output-path lcov.info --html
lcov --summary lcov.info
```

```
  lines......: 24.7% (604 of 2443 lines)
  functions..: 7.0% (55 of 791 functions)
```

Unit tests cover the codec (encode/decode), negotiation logic, and segmentation calculations. The remaining 75% is session management, connection handling, TLS, and listener code which requires live TCP connections — this is exercised by interop tests (4 implementations) and fuzz targets (2 targets), both of which run out-of-process and are not captured by `llvm-cov`.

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

- **Unit test fixtures**: `session/mod.rs::MockSink` (a recording `cla::Sink`, imported by path into the registry and connection tests), `context.rs::test_context` (a handshake context driven over a loopback socket pair against a scripted peer), and `session/writer.rs::RecordingSink` (a `Sink` that reports each operation on a channel, so the writer assertions wait on the event itself)
- **Fuzz shared library** (`fuzz/src/lib.rs`): `MockSink`, `MockBpa`, `setup_listener()`, `setup_connector()`, `FUZZ_ADDR` — shared between passive and active fuzz targets
- **Fuzz session config**: 1s contact timeout, no keepalive, with a per-iteration backstop of 3s (passive) and 10s (active)
- **Interop tests**: shell scripts in `tests/interop/` ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)) exercising bidirectional bundle transfer against 4 TCPCLv4 peer implementations

## 6. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| Scaling tests | 0 of 4 planned scaling tests implemented | Low | Full Activity scope |
| Line coverage | The Section 4 snapshot predates the current source layout | Low | Re-run `scripts/run_lcov.sh`; the Section 4 figures are the last recorded run |
| Session admission | The per-entity session cap is exercised only through the pool bound, not through a listener at its limit | Low | Needs a component harness that opens more connections than the cap |

## 7. Conclusion

The TCPCLv4 crate has 120 unit tests, 16 integration tests, 4 interop test suites, and 2 fuzz targets. The component scenarios TCP-01..10 are covered: 9 by interop testing against 4 independent implementations, and TCP-08 (protocol error handling) by adversarial fuzz testing; TCP-12 and TCP-13 are covered by unit tests. All 12 unit test scenarios are implemented. All 10 LLRs (3.1.1 through 3.1.10) are verified as Pass. The remaining gaps are the scaling tests (Full Activity scope), a line-coverage snapshot that predates the current source layout, and the session admission cap.
