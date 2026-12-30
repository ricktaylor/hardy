# Component Test Plan: TCP Convergence Layer v4 (TCPCLv4)

| Document Info | Details |
| :--- | :--- |
| **Functional Area** | Convergence Layer (Transport) |
| **Module** | `tcpclv4` |
| **Implements** | `hardy_bpa::cla::Cla` |
| **Parent Plan** | [`PLAN-CLA-01`](../../bpa/docs/cla_integration_test_plan.md) |
| **Requirements Ref** | [REQ-3](../../docs/requirements.md#req-3-full-compliance-with-rfc9174), [LLR 3.1.x](../../docs/requirements.md#tcpclv4-31) |
| **Test Suite ID** | `PLAN-TCPCL-01` |
| **Version** | 1.3 |

## 1. Introduction

This document details the testing strategy for the `tcpclv4` crate. This crate provides a concrete implementation of the `Cla` trait using the TCP Convergence Layer Protocol Version 4, as specified in **RFC 9174**.

## 2. Testing Strategy

The verification strategy combines three layers:

1. **Generic Trait Compliance:** The `tcpclv4` implementation is verified against the `Cla` trait contract ([`PLAN-CLA-01`](../../bpa/docs/cla_integration_test_plan.md)).
2. **Protocol Compliance:** Verified through interoperability testing ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)) against 4 independent TCPCLv4 implementations (Hardy, dtn7-rs, HDTN, DTNME). This provides stronger verification than an in-process harness, as it exercises the full protocol stack including TCP, TLS, and session negotiation against real peers.
3. **Robustness:** Fuzz testing ([`FUZZ-TCPCL-01`](fuzz_test_plan.md)) with adversarial byte streams verifies that malformed input (including protocol errors like bad magic, invalid messages, and truncated frames) is handled without panics or hangs.

A `duplex`-based in-process harness was originally planned but is not needed — interop tests cover 9 of 10 component scenarios against real implementations, and fuzz tests cover the remaining scenario (TCP-08: protocol error handling) by verifying clean termination on arbitrary malformed input.

## 3. Generic Test Coverage

The following suites from the parent plan ([`PLAN-CLA-01`](../../bpa/docs/cla_integration_test_plan.md)) are executed against `tcpclv4` to verify its compliance with the `Cla` trait:

* **Suite A: Lifecycle** (Register/Unregister)
* **Suite B: Forwarding** (Forward Success/Failure)
* **Suite C: Reception** (Receive Bundle/Corrupt Data)
* **Suite D: Peer Management** (Peer Discovery/Loss)

## 4. Specific TCPCLv4 Tests

These scenarios verify RFC 9174 protocol logic. All are covered by interop testing or fuzz testing — no dedicated component test harness is required.

| Test ID | Scenario | LLR Ref | Covered By |
| :--- | :--- | :--- | :--- |
| **TCP-01** | **Active/Passive Handshake** | 3.1.1, 3.1.2 | Interop: every test exercises both roles |
| **TCP-02** | **Session Parameters** | 3.1.4, 3.1.5 | Interop: node ID + parameter exchange with all peers |
| **TCP-03** | **Data Segmentation** | — | Interop: every bundle transfer exercises segmentation |
| **TCP-04** | **Keepalive** | 3.1.10 | Interop: long-running tests |
| **TCP-05** | **TLS Handshake (Default)** | 3.1.7, 3.1.8 | Interop: TLS-capable peers |
| **TCP-06** | **TLS Disabled** | 3.1.8 | Interop: `--no-tls` configuration |
| **TCP-07** | **Connection Pooling** | — (REQ-13) | Interop: multi-ping connection reuse |
| **TCP-08** | **Protocol Error** | — | Fuzz: adversarial byte streams (bad magic, invalid messages, truncated frames) |
| **TCP-09** | **TLS Entity ID** | 3.1.9 | Interop: TLS peers with certificate validation |
| **TCP-10** | **Node ID Authentication** | 3.1.11 | Unit tests over loopback TLS, both roles (`src/connection/connect.rs`, `src/connection/context.rs`): under `required` a session whose peer's certificate holds a matching NODE-ID is established, and one whose NODE-ID names another node, is a UTF8String, or is missing, or whose dialer presented no certificate, is ended with Contact Failure; `optional` admits the missing NODE-ID and missing certificate and ends the mismatch; `off` admits the mismatch. Outcome classification and policy in `src/tls/node_id.rs` |
| **TCP-11** | **Retransmittable Refusal** | 3.1.12 | TODO (not implemented): a transfer the BPA refuses as incomplete is answered with an XFER_REFUSE reason that permits retransmission |
| **TCP-10** | **Session Extensions** | 3.1.6 | Interop: passively exercised (peers send extensions) |
| **TCP-12** | **Dial Attempts** | 3.1.1 | Unit test over loopback: a peer that never answers the contact header gets five connections before `connect` gives up with a timeout |
| **TCP-13** | **IPv6 Listening** | 3.1.1 | Unit test over IPv6 loopback, skipped where the host has none: a session establishes to a `[::1]` listener and both sides record the adjacency |
| **TCP-14** | **Certificate Revocation** | 3.1.13 | Unit tests over in-memory TLS handshakes (`src/tls/revocation.rs`), with CRLs minted per test: under `crls` the dialer refuses a revoked server certificate and a listener under `client-auth` a revoked client certificate; a revoked issuing CA fails the handshake under `revocation-depth: chain` and passes under `end-entity`; a certificate whose issuer has no CRL fails under `unknown-revocation-status: deny` and passes under `allow`; a CRL past its nextUpdate passes by default and fails under `enforce-crl-expiry: true`; a DER CRL is loaded; a CRL rustls rejects, or a PEM CRL section that does not decode, fails the build naming its file, and a missing directory or one without a CRL is refused. Of two CRLs of one scope, written in either order, the one with the greater CRL number is used, and a CRL without one is ordered by thisUpdate; CRLs partitioned by issuingDistributionPoint are all used; the same CRL in two files counts once; and two different CRLs with one number are refused, naming both files. A reloaded CRL set applies to the next handshake of each role, and a set that fails to load leaves the previous set in use. An entity test (`src/tcpclv4.rs`) renames a CRL into the watched directory after registration and waits for the reload, which then fails the handshake. A session's kept path (`src/tls/peer.rs`) is revoked by a reload that revokes its certificate, in each role, and not by one that revokes another; only a revocation failure ends a session. Over loopback TLS, a dialled session (`src/connection/connect.rs`) and an accepted one (`src/connection/context.rs`) end with SESS_TERM (Unknown) once a reload revokes the peer. With `crls` unset, TCP-05 and TCP-09 cover the unchanged behaviour |

## 5. Unit Test Coverage

*Scope: Internal logic verification without network I/O.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Message SerDes (UT-TCP-01)** | Verify encoding and decoding of all TCPCL message types. | `src/codec.rs` | Bytes of `SESS_INIT`, `XFER_SEGMENT`, etc. | Decoded structs match input / Encoded bytes match spec. |
| **Contact Header (UT-TCP-02)** | Verify validation of the magic string and version. | `src/connect.rs` | `dtn!` + Version 4. | Handshake proceeds. |
| **Parameter Negotiation (UT-TCP-03)** | Verify negotiation of Keepalive and Segment Size. | `src/session.rs` | Local: 60s, Peer: 30s. | Negotiated: 30s (Min). |
| **Fragment Logic (UT-TCP-04)** | Verify splitting payload into segments. | `src/session.rs` | Payload: 1000B, MTU: 100B. | 10 `XFER_SEGMENT` messages sent. |
| **Reason Codes (UT-TCP-05)** | Verify mapping of internal errors to reason codes. | `src/session.rs` | `Error::StorageFull`. | `SESS_TERM` with `ResourceExhaustion`. |
| **Adjacency Logging (UT-TCP-06)** | Verify each adjacency change logs one line, at the level its meaning calls for. | `src/connection/mod.rs` | Withheld accepted pools, a handover to an accepted pool, a failed advertise leaving the node unreachable. | One `info!` per withheld pool or handover; `warn!` for the failed advertise and the unreachable node. |
| **Handover Round Trip (UT-TCP-07)** | Verify an accepted pool withheld by a dialled pool is advertised again when the dialled pool goes. | `src/connection/mod.rs` | Accepted pool, then a dialled pool for the same node, then the dialled session ends. | The accepted adjacency is withdrawn, then added again before the dialled one is withdrawn. |
| **Registry-wide Membership Lock (UT-TCP-08)** | Verify a registration at another address waits for a teardown in flight. | `src/connection/mod.rs` | A teardown parked in `remove_peer`; a registration at another address, for another node. | The registration completes only after the teardown. |
| **Busy Session Accounting (UT-TCP-09)** | Verify a session carrying a transfer still counts, and unregistering it empties its pool. | `src/connection/mod.rs` | A forward in flight on the pool's only session, then that session unregisters. | The session is active while the transfer runs; afterwards the pool and its adjacency are gone. |
| **Per-peer Transfer Permits (UT-TCP-10)** | Verify transfer permits are bounded per peer and go with the peer's last session. | `src/connection/mod.rs` | A bound of 2 with both permits held; a peer's last session ending with a permit in flight. | A third acquire is refused and another peer is unaffected; after the session ends the peer gets a fresh semaphore and the in-flight permit stays held. |
| **Accepted Pools Stay Undialable (UT-TCP-11)** | Verify accepted sessions never make a pool dialable, including one that joins an existing pool. | `src/connection/mod.rs` | Two accepted sessions at one address, both busy, then a forward that may dial. | No dial lock for the address; the forward queues on a busy session instead of asking for a dial. |
| **No Dial to an Accepted Pool's Address (UT-TCP-12)** | Verify `transmit` never dials an address that only accepted sessions reached. | `src/tcpclv4.rs` | An accepted session registers at a listening address and ends; then a forward to that address. | The transfer fails, and nothing connected to the address. |
| **Zero MRU Refused (UT-TCP-13)** | Verify a peer announcing an MRU of zero gets no session (RFC 9174 Section 4.7). | `src/connection/context.rs`, `src/connection/connect.rs` | A peer's SESS_INIT with a Segment MRU of 0, then one with a Transfer MRU of 0, on each side. | SESS_TERM with Contact Failure; the dial fails with `InvalidProtocol`. |
| **Peer Transfer MRU (UT-TCP-14)** | Verify no transfer longer than the peer's Transfer MRU is offered to a session, and `forward` refuses one before accepting it (RFC 9174 Section 4.6). | `src/connection/mod.rs`, `src/tcpclv4.rs` | A peer announcing a Transfer MRU of 8 bytes and a Segment MRU of 4, over a session each side dialled, with bundles of 8 and 9 bytes; a transfer of 9 bytes that dials the session itself; sessions announcing 8 bytes, idle and busy; three sessions in one pool announcing 100, 50 and 80 bytes, one busy, then the 50 leaving. | The 8-byte bundle is delivered in two segments; `forward` returns `PayloadTooLarge { size: 9, max: 8 }` for the 9-byte bundle. The transfer that dialled fails with no segment sent, and the session stays up. A 9-byte bundle never reaches a session announcing 8, which then carries an 8-byte one. The pool's limit is 50, then 80. |
| **Peer Refusal (UT-TCP-15)** | Verify a peer's XFER_REFUSE fails the transfer and leaves the session up (RFC 9174 Section 5.2.4). | `src/session.rs` | An XFER_REFUSE for the transfer in flight with each reason code but Completed and Retransmit. | The transfer's outcome is `Failed`, and `forward_to_peer` returns `Ok`, so the session loop goes on. |

## 6. Connection Scaling Tests

*Objective: Verify TCPCL performance with many concurrent connections. These tests are scoped for the Full Activity phase.*

| Test ID | Scenario | Procedure | Pass Criteria |
| :--- | :--- | :--- | :--- |
| **TCPCL-SCALE-01** | **Concurrent Sessions (100)** | Establish 100 simultaneous TCPCL connections. Send bundles on each. | All connections stable. Per-connection throughput > 10% of single-connection baseline. |
| **TCPCL-SCALE-02** | **Concurrent Sessions (1000)** | Establish 1000 simultaneous TCPCL connections. Measure system resource usage. | All connections accepted. CPU < 80%. Memory < configured limit. |
| **TCPCL-SCALE-03** | **Connection Churn** | Continuously connect/disconnect at 100 conn/sec for 10 minutes. | No connection failures. No resource leaks. |
| **TCPCL-SCALE-04** | **TLS Handshake Throughput** | Measure TLS session establishment rate. | > 500 TLS handshakes/sec (single core). |

## 7. Deprecated: `duplex` Test Harness

The original v1.0 plan proposed a `tokio::io::duplex`-based in-process harness to simulate a peer and inspect the byte stream for TCP-01 through TCP-10. This has been superseded by:

- **Interop tests** (TCP-01..07, 09, 10): testing against 4 real TCPCLv4 implementations provides stronger verification than an in-process simulation, as it exercises the full TCP/TLS stack and real SESS_INIT negotiation.
- **Fuzz tests** (TCP-08): adversarial byte streams exercise the same error-handling paths that crafted protocol frames would, with broader input coverage.

The duplex harness is not planned for implementation.

## 8. Execution Strategy

* **Unit Tests:** `cargo test -p hardy-tcpclv4`
* **Interop Tests:** `./tests/interop/run_all.sh`
