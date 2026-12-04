# hardy-proto Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-proto` |
| **Crate version** | `0.3.0` |
| **Standard** | n/a (the wire uses RFC 9171 vocabulary; format and BPA compliance are verified by `hardy-bpv7` and `hardy-bpa`) |
| **Test Plans** | [`COMP-GRPC-01`](component_test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

4 of 5 LLRs pass; **18.2.4** is not tested because authentication is not implemented.

The LLRs are those of the [process integration APIs (18.2)](../../docs/requirements.md#process-integration-apis-182) under [REQ-18](../../docs/requirements.md#req-18-comprehensive-technical-documentation-and-examples). The routing and CLA LLRs the test plan also exercises (**6.1.6**, **6.1.12**, **6.1.18**) are owned by `hardy-bpa` and counted in its report.

| LLR | Feature | Result | Test | Part 4 Ref |
| :--- | :--- | :--- | :--- | :--- |
| **18.2.1** | CLAs, services and routing agents attachable over gRPC, behaving as in-process | Pass | `application.rs::client_sdk_roundtrip`, `service.rs::client_sdk_roundtrip`, `cla.rs::client_sdk_roundtrip`, `routing.rs::client_sdk_roundtrip` | 18.2 |
| **18.2.2** | Application API (payloads) and Service API (whole bundles) | Pass | `application.rs::send_to_self_roundtrip`, `service.rs::send_to_self_roundtrip`, plus plan suites `APP` and `SVC` | 18.2 |
| **18.2.3** | Registration and unregistration at runtime | Pass | `unregister_ends_the_session_and_invalidates_the_token` in `application.rs`, `service.rs`, `cla.rs` and `routing.rs`; `lifecycle.rs::a_client_unregister_round_trips` | 18.2 |
| **18.2.4** | Clients authenticate before registering; credentials rotatable and revocable | Not tested | Not implemented (plan §1) | 18.2 |
| **18.2.5** | Components receive the administrative records they handle | Pass | `application.rs::a_delivery_report_reaches_the_sending_application`, `service.rs::a_delivery_report_reaches_the_sending_service` (bundle status reports, the one administrative record type RFC 9171 defines) | 18.2 |

### Functional areas

The crate's own verification is organised by functional area; every area except the status mapping has tests that pass. Three areas carry an `#[ignore]`d test: those scenarios assert a promise the v1 wire makes that depends on BPA behaviour not yet merged, so they are not verified today, and [`TODO.md`](TODO.md) names the BPA change each one waits on.

| Area | Result | Test |
| :--- | :--- | :--- |
| The chunked-transfer grammar, chunk-size negotiation, token minting and redaction, and timestamp conversion | Pass | Plan suite `UNT`, e.g. `chunking/mod.rs::only_the_last_chunk_of_a_final_segment_is_final`, `token.rs::the_cleartext_prefix_cannot_size_the_token` |
| The stall defences: idle rule, rate floor, first-timeout record, handshake bound | Pass | Plan suites `WDG` and `BDG`, `RCV-01` to `RCV-03`, and the zero-limit wire tests `application.rs::a_client_that_stops_feeding_stalls_at_the_feed_stage`, `application.rs::a_subscribe_that_never_registers_times_out_the_handshake`, `cla.rs::an_uncollected_forwarding_expires_its_claim_and_ends_the_session` |
| The announce-and-collect rendezvous, the bounded writer, and the bounded reader's checks | Pass | Plan suite `RVZ`, e.g. `announce.rs::a_collect_is_single_use`, `sender.rs::a_transfer_completes_once_the_client_has_taken_the_last_chunk`; `RCV-04` to `RCV-10` |
| Session event path, weak-sender retirement, slot release, and the ack bound | Pass | Plan suite `SES`, e.g. `endpoint/application.rs::an_event_pending_on_a_full_channel_is_refused_by_teardown`, `endpoint/mod.rs::a_client_that_takes_the_last_chunk_and_never_acks_stalls_at_the_ack_stage` |
| The server's bounds and the per-session footprint | Pass | `limits.rs::the_defaults_are_the_ones_documented`, `limits.rs::the_session_footprint_is_the_one_documented`, `application.rs::an_api_at_its_ceiling_refuses_a_further_session`, `application.rs::a_registration_announces_the_sizes_the_session_runs_at` |
| The negotiated chunk size as a bound on both directions | Pass | `application.rs::a_chunk_above_the_negotiated_size_is_refused`, `application.rs::a_receive_is_chunked_at_the_negotiated_size`, `service.rs::the_negotiated_chunk_size_is_announced_and_enforced` |
| The opening of every call: handshake timeout, wrong first message, missing or malformed fields | Pass | `APP-40` to `APP-45`, `CLA-06` to `CLA-08`, `CLA-18`, `CLA-19`, `CLA-26`, `RTE-03`, `RTE-04` |
| The status a BPA refusal ends a call with (`server/status.rs`) | Not tested | Plan suite `STS`; the arms a wire scenario reaches are exercised only through it |
| Application API (`hardy.application.v1`) against a real BPA | Pass | Plan suite `APP` (`application.rs::re_registration_re_announces_many_parked_deliveries` is `#[ignore]`d) |
| Service API (`hardy.service.v1`) against a real BPA | Pass | Plan suite `SVC` |
| CLA API (`hardy.cla.v1`) against a real BPA, including the deferred outcome | Pass | Plan suite `CLA` (`cla.rs::an_abandoned_forwarding_stays_queued` is `#[ignore]`d) |
| Routing API (`hardy.routing.v1`) against a real BPA | Pass | Plan suite `RTE` |
| Client SDK (`BpaClient`) end to end | Pass | Plan suite `LIF` (`lifecycle.rs::deliveries_collect_concurrently` is `#[ignore]`d), plus the eleven `client`-gated tests in the four wire suites |

## 2. Test Inventory

172 tests plus 5 doctests, counted on the branch as `#[test]` and `#[tokio::test]` attributes under `src/` and `tests/`. The inventory is regenerated with `cargo test -p hardy-proto --all-features -- --list`; the per-test descriptions live in the [test plan](component_test_plan.md) and are not duplicated here.

### Unit tests

59 inline tests in `#[cfg(test)]` modules under `src/`, listed by file. Each module is inline because it reads something crate-private; the plan's **Placement** paragraph says what.

| File | Tests | Plan suite | Scope |
| :--- | ---: | :--- | :--- |
| `chunking/mod.rs` | 10 | `UNT-01` to `UNT-10` | Chunk-size negotiation and the chunking rule |
| `token.rs` | 4 | `UNT-11`, `UNT-12`, `UNT-16`, `UNT-17` | Token minting, truncation, length and equality |
| `timestamp.rs` | 2 | `UNT-14`, `UNT-18` | Timestamp conversion (`client` feature) |
| `lib.rs` | 1 | `UNT-15` | The redacting `Debug` on messages carrying a token |
| `timeouts.rs` | 6 | `WDG` | The first-timeout record and the session wake-up |
| `chunking/budget.rs` | 6 | `BDG` | The transfer budget: idle ceiling and rate floor |
| `chunking/receiver.rs` | 10 | `RCV` | The bounded reader's checks and the ending it keeps |
| `server/announce.rs` | 6 | `RVZ-01` to `RVZ-05`, `RVZ-10` | The announcement table |
| `chunking/sender.rs` | 4 | `RVZ-06` to `RVZ-09` | The bounded writer |
| `server/services/endpoint/application.rs` | 6 | `SES-01` to `SES-06` | The session event path and the session slot |
| `server/services/endpoint/mod.rs` | 1 | `SES-07` | The ack bound of a delivery |
| `limits.rs` | 3 | `LIM` | The shipped defaults and the session footprint |
| **Total** | **59** | | |

### Component tests

113 integration tests under `tests/`, each binary mounting a real server on a real `Bpa` and driving it with the generated tonic client or the SDK.

| Binary | Tests | Plan suite | Scope |
| :--- | ---: | :--- | :--- |
| `tests/application.rs` | 46 | `APP` | Application API over the wire (5 through the SDK) |
| `tests/service.rs` | 16 | `SVC` | Service API over the wire (2 through the SDK) |
| `tests/cla.rs` | 27 | `CLA` | CLA API over the wire (3 through the SDK) |
| `tests/routing.rs` | 11 | `RTE` | Routing API over the wire (1 through the SDK) |
| `tests/lifecycle.rs` | 13 | `LIF` | SDK registration lifecycle, SDK only |
| **Total** | **113** | | |

### Doctests

5 doctests: the two crate-level examples in `lib.rs` (one per feature), the hosting example in `server/mod.rs`, the `Limits` example in `limits.rs`, and the `BpaClient` example in `client/bpa_client.rs`. Four are `no_run` and verify that the documented code compiles against the public API; the `Limits` example runs.

### Ignored tests

Three tests are `#[ignore]`d: `application.rs::re_registration_re_announces_many_parked_deliveries` (`APP-23`), `cla.rs::an_abandoned_forwarding_stays_queued` (`CLA-03`) and `lifecycle.rs::deliveries_collect_concurrently` (`LIF-10`). A full-feature run therefore executes 169 and ignores 3, plus 5 doctests.

### What each feature set runs

The `default` build is the wire contract alone: it runs 1 test (`UNT-15`, which needs only the generated types) and no doctests. `--features server` compiles 146 of the 172 (144 executed) plus 3 doctests: 57 in the library, 41 in `tests/application.rs`, 24 in `tests/cla.rs`, 10 in `tests/routing.rs`, 14 in `tests/service.rs`, and none in `tests/lifecycle.rs`; it leaves out the two `client`-gated timestamp units, the eleven SDK-driven tests in the four wire suites, and the lifecycle binary. `--all-features` executes the full inventory and is what CI runs.

### Fuzz tests

No fuzz targets exist for this crate. The parsers it exposes to the network are prost's generated decoders plus the domain parsers of `hardy-bpv7` and `hardy-eid-patterns`, which have their own fuzz plans.

## 3. Coverage vs Plan

| Section | Suite | Planned | Implemented | Status |
| :--- | :--- | ---: | ---: | :--- |
| Plan §3 UNT | Pure units | 17 | 17 | Complete |
| Plan §3 WDG | The session timeouts | 6 | 6 | Complete |
| Plan §3 BDG | The transfer budget | 6 | 6 | Complete |
| Plan §3 RCV | The bounded reader | 10 | 10 | Complete |
| Plan §3 RVZ | Rendezvous primitives | 10 | 10 | Complete |
| Plan §3 SES | Session event path | 7 | 7 | Complete |
| Plan §3 LIM | The server's bounds | 3 | 3 | Complete |
| Plan §3 STS | The status mapping | 1 | 0 | 1/1 remaining |
| Plan §3 APP | Application API | 46 | 46 | Complete |
| Plan §3 SVC | Service API | 16 | 16 | Complete |
| Plan §3 CLA | CLA API | 27 | 27 | Complete |
| Plan §3 RTE | Routing API | 11 | 11 | Complete |
| Plan §5 LIF | SDK lifecycle | 13 | 13 | Complete |
| Plan §5 | Deferred scenarios | 3 | 0 | 3/3 remaining |
| | **Total (implemented scope)** | **172** | **172** | **100%** |
| | **Total (including STS and deferred)** | **176** | **172** | **98%** |

`APP-23`, `CLA-03` and `LIF-10` are implemented but `#[ignore]`d, as Section 2 records. The three deferred scenarios need a transport that can be killed or silenced, or a long single-connection run, which the in-process suite does not have.

## 4. Line Coverage

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The `hardy-proto` row corresponds to the crate version at the commit that includes it, so it lags the inventory above until the script is next run.

To regenerate for this crate alone:

```
cargo llvm-cov test --package hardy-proto --all-features --lcov --output-path lcov.info --html
lcov --summary lcov.info
```

The figure includes the integration tests under `tests/` and the doctests; `--all-features` is required, because without `server` almost nothing compiles, and without `client` the lifecycle binary and 13 further tests do not run.

Two anomalies show in any figure generated here. The generated prost and tonic code is compiled into the crate and is largely `Debug`, `Default` and encoder impls that no test touches, which depresses the line figure against hand-written code; and the `client` and `server` halves are near-disjoint, so a single-feature run reports the other half as entirely uncovered.

### What the executed tests reach

- **On every full-feature run:** the four APIs' `subscribe` handlers and the session task each one runs; every data-plane and unary door including its rejection arms (`UNAUTHENTICATED`, `NOT_FOUND`, `INVALID_ARGUMENT`, `ALREADY_EXISTS`, `FAILED_PRECONDITION`, `ABORTED`, `CANCELLED`, `RESOURCE_EXHAUSTED`, `DEADLINE_EXCEEDED`); the handshake bound on `Subscribe` and `Send`, and the first-message and required-field checks of every door; all five stages, each reached both in a unit suite and over the wire, and the timeout a bounded transfer records through `Timeouts::time_out`; the announcement table and the slot held back for the ending; the negotiated sizes, the `Registration` that carries them, and the negotiated chunk size enforced on a `Send` and applied to a `Receive`; a CLA's declared `max_bundle_size` echoed and enforced before any byte; token minting, resolution and redaction in `Debug`; the declared-size check in all three of its outcomes; the ack-gated commit in every arm; the forwarding commit in its `sent`, `accepted` then `completed`, and `accepted` then `failed` arms; the `ChunkReceiver`'s chunk, last-chunk, cancel, stray-message and truncation arms, the `BoundedChunkReceiver`'s rate, chunk-size and declared-size checks, and the `BoundedChunkSender` on both the delivery and the forward direction; the delivery-report event path end to end; and the chunk grammar, directly and through multi-chunk transfers.
- **With `--all-features` only:** the SDK's handshake, event loops, sinks, streaming writers and pull path for all four APIs; its decline-then-redelivery path, a reply issued through the sink from inside a pulled delivery, its deferred forwarding-outcome path, the registration-time rejections it surfaces (`NoDtnNodeId`, an over-declared lane count, the reserved drop reason), and its disconnection paths on both a server pool shutdown and a killed transport.
- **Not reached by any test:** `server/status.rs` driven directly, so only the arms a wire scenario happens to hit execute; the SDK's `DuplicateBundle` and `Dropped` arms of `transfer_error`; the per-session `MAX_INBOUND_TRANSFERS` and `MAX_OUTBOUND_FORWARDINGS` waits; a withdrawal racing a collection over a live connection, which `RVZ-10` pins as a unit but no wire test observes; the `Reflect` route-action conversion; and the transmission-flag `SendOptions` conversions beyond the delivery-report flag.

## 5. Test Infrastructure

- **Shared fixtures live in `tests/common/mod.rs`,** used by the five wire binaries: `timeout` (a 10 second bound on an event-driven wait, as a regression failsafe), `ipn1`, `build_bundle`, `build_bpa`, `serve`, and `UnregisterWatch` with `wait_unregistered`. `UnregisterWatch` is a `BpaRegistration` decorator that broadcasts once the BPA has run a component's `on_unregister`, which is what lets a test re-register a service id without racing its predecessor's release. The inline suites keep their own copies of `timeout`, `ipn1`, `build_bpa` and `serve` in the `#[cfg(test)]` module of `server/services/mod.rs`, because an integration-test helper module is not reachable from `src/`.
- **Per-binary harness, no shared harness type:** each wire binary defines its own `Harness` holding the `Arc<Bpa>`, the `TaskPool`, a connected generated client, the bound address and the `UnregisterWatch`, built by `harness()` and, where a test needs to reach a stage or read back a bound, `harness_with_limits()` (the application binary also has `harness_with()` for a different node id set). Each builds a real `Bpa` on `ipn:1` with in-memory storage, mounts the server behind a tonic server on a port-0 listener, and connects a client. The application and service binaries enable status reports because their delivery-report tests need them; the CLA, routing and lifecycle binaries disable them.
- **The RFC 9171 validity checks are relaxed on the `Bpa` builder** (`primary_block_integrity(false)`, `bundle_age_required(false)`), so no policy check sits between the wire and the assertions. The gRPC servers, not ingress policy, are the subject under test.
- **Per-binary helpers wrap the doors.** Each wire binary has a `register` helper that runs the handshake and returns the session's token and announced sizes, one helper per door it drives (send, collect, dispatch, forward, add and remove peers and routes, report an outcome), and a helper that re-registers and collects or forwards again, for the deferral assertions. `drain_undelivered` (application and service) and `assert_never_forwards` (CLA) are the negative-assertion helpers: each reads its stream to the `UNAVAILABLE` ending and asserts no announcement arrived, rather than proving absence with a quiet window.
- **Timing discipline:** the timeouts suite, the budget suite, the bounded reader's rate-rule tests (`RCV-01` to `RCV-03`) and `SES-07` are the only places a real duration appears, and they run on a paused clock (`start_paused`), racing the timeout against a `sleep` inside a `select!` so that the clock advances to whichever fires first. Every wire test that reaches a stage sets that stage's limit to `Duration::ZERO`, and the two handshake tests set `handshake` to zero. Everything else is event-driven, with `timeout()` used only as a regression failsafe. Wire tests run on the multi-threaded runtime (`worker_threads = 2`), including most zero-limit stall tests; the two exceptions, `APP-26` and `APP-27`, and the inline units run current-thread, apart from the two endpoint tests that mount a server.
- **Fakes are minimal and local:** `ParkedBpa` and `ParkedSink` in the application binary park inside `register_application` so that a test can abandon an rpc inside the commit window; `SinkOnly` there originates a bundle in-process so that a zero `idle` bound is not also applied to the `Send`; `StalledProducer` in the lifecycle binary is a segment source that never yields; `killable_proxy` there interposes a TCP proxy a test can kill. The SDK test components (`SdkApp`, `DecliningApp`, `EchoApp`, `SdkService`, `AcceptingCla`, `SdkCla`, `OverLanedCla`, `SdkAgent`, `ReportingCla`, `SlowApplication`, and `LifecycleApplication` with its four delivery modes) store their sink and report observations over a channel, following the same event-driven pattern.

## 6. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| Transport | A long run of small calls on one connection is never issued | Medium | The h2 small-frame budget failure closes a whole connection at around the 100th short call. No scenario issues enough calls on one channel to see it, so the suite cannot catch a regression of it |
| Session bounds | The per-session `MAX_INBOUND_TRANSFERS` and `MAX_OUTBOUND_FORWARDINGS` waits are untested | Medium | No test opens four concurrent `Send` or `Dispatch` calls on one session and shows that a fifth waits, nor four concurrent forwardings; the bounds are pinned only arithmetically through `SESSION_FOOTPRINT` and `CLA_SESSION_FOOTPRINT` (`LIM-02`) |
| Client SDK | `transfer_error` mappings partially tested | Medium | The `StreamCancelled` and disconnection arms execute; the `DuplicateBundle` (`ALREADY_EXISTS`) and `Dropped` (`FAILED_PRECONDITION`) arms do not, because no scenario sends a duplicate or filter-refused bundle through the SDK. The carried-whole session ending is pinned only on the application API (`LIF-08`), so the identical CLA and routing paths are unexercised |
| Lifecycle | Silent transport death unpinned | Medium | Needs a transport that can go quiet without closing. The proxy kills connections outright (`LIF-08`) but cannot leave one silently half-open, which is what keepalive-bounded detection needs |
| Status mapping | `server/status.rs` has no test of its own | Low | The arms a wire scenario reaches execute through it. The arms with no BPA path to them (`DtnInvalidServiceName`, `NoIpnNodeId`, `NoDtnNodeId`, which the BPA never constructs) and the arms no scenario reaches (`AdministrativeEndpoint`, `PayloadUnaddressable`, `Dropped`, `DuplicateBundle`, `NullNextHop`, `ViaOwnNode`) are unexercised, so their code and message are pinned by nothing (plan `STS-01`) |
| Data plane | Mid-transfer withdrawal untested over the wire | Low | `RVZ-06` pins the `ABORTED` the writer breaks with and `RVZ-10` the collection that races a withdrawal, both as units. No wire test expires or deletes a bundle under a live collection |
| Lifecycle | CLA vanished-client mid-`Forward` residue unpinned | Low | Abandonment and dropped-session teardown are pinned (`CLA-03`, `CLA-16`); a client vanishing with the rendezvous claimed and chunks in flight should be pinned end to end once a killable transport reaches the CLA binary |
| Wire options | `Reflect` route action and non-report `SendOptions` flags unasserted | Low | The remaining route-action conversion and the transmission flags beyond the delivery-report flag have no test |

## 7. Conclusion

The crate carries 172 tests and 5 doctests: 59 inline units and 113 integration tests, of which 11 drive the client SDK against the servers from the four wire suites and 13 more are the SDK lifecycle binary. 169 execute; the three that do not each assert a promise the v1 wire makes and the BPA does not yet keep, and [`TODO.md`](TODO.md) names the change that enables each one. Every planned scenario is implemented except the status-mapping unit (`STS-01`) and the three deferred scenarios that need infrastructure the in-process suite does not have, which is 98% of the plan. Line coverage per the generated summary is 80.4%. 4 of 5 LLRs are verified; **18.2.4** waits on authentication. The strength is uniformity: every wire test runs the real wire against a real `Bpa`, every API pins its registration, its token discipline, its truncation-never-commits rule and its abandonment-defers-work rule, the ack-gated delivery commit and the deferred forwarding outcome are pinned in every arm, every bound the server announces is pinned against what it enforces in both directions, every door's opening is pinned to the status it fails with, and all five stages are pinned twice, once in units over a paused clock and once over the wire with a zero limit. The primary gap is the one the suite structurally cannot see today: a connection that fails after a long run of small calls. Below that sit the untested per-session transfer and forwarding bounds, the SDK's `DuplicateBundle` and `Dropped` mappings, the killable-transport lifecycle scenarios, and the status mapping's unreached arms.
