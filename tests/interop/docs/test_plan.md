# Test Plan: Interoperability

| Document Info | Details |
| :--- | :--- |
| **Functional Area** | System Interoperability |
| **Package** | `tests/interop` |
| **Requirements Ref** | [REQ-20](../../../docs/requirements.md#req-20-interoperability-with-existing-implementations) |
| **Test Suite ID** | PLAN-INTEROP-01 |
| **Version** | 1.4 |

## 1. Introduction

This document defines the interoperability testing strategy for Hardy against existing BPv7 implementations. The goal is to verify that Hardy can participate in a heterogeneous DTN network, correctly exchanging bundles via different convergence layer protocols.

All tests live in the `tests/interop/` directory. Each peer implementation has its own subdirectory with Docker configuration, start scripts, and test scripts. See the [README](../README.md) for run instructions.

## 2. Test Pattern

All implemented tests are built on a bidirectional ping/echo pattern. Every peer script reports the same test numbers, so a number means the same test for every peer:

- **TEST 1 (Hardy → Peer)**: Hardy's `bp ping` sends bundles to the peer's echo service and measures round-trip time.
- **TEST 2 (Peer → Hardy)**: The peer's ping/send tool sends bundles to Hardy's echo service.
- **TEST 3 and TEST 4 (Hardy → Peer, large bundles, IOP-12)**: `bp ping --size` sends 64 KiB and 1 MiB bundles to the peer's echo service and compares each echoed payload byte for byte. Over TCPCLv4, Hardy splits a bundle at the receiver's segment MRU, so these sizes span several segments for every TCPCLv4 peer except DTNME (10 MB segment MRU).
- **TEST 5 (Peer reports delivery, IOP-07)**: `bp ping --wait-for-delivery-reports` requests every status report on each ping and passes when the peer reports the delivery of every ping.
- **TEST 6 and TEST 7 (Mutual TLS, IOP-14)**: TEST 1 and TEST 2 over a TCPCLv4 session in which each entity presents a certificate and requires and verifies the other's. The Unibo-BP and DTNME scripts, and `ION/test_ion_mtls.sh` against ION `master`, run them (see §4).

This pattern verifies session establishment, bundle encoding/decoding, CLA framing and segmentation, echo service compatibility in both directions, and delivery status reports. The Hardy baseline in `run_all.sh` runs TEST 1, TEST 3, TEST 4 and TEST 5 against a Hardy echo node as the Hardy-to-Hardy reference. `run_all.sh` also runs the mutual static peer test (IOP-13) and gates its three tests, without a row in the RTT table.

A peer that cannot run a test reports it as `SKIP`, with the reason in §4. A test that fails because of a peer defect is listed, with the defect, in `KNOWN_FAILURES` in [`lib/gate.sh`](../lib/gate.sh).

## 3. Generic Test Suites

### Suite A: Transport Connectivity

*Objective: Verify Convergence Layer session establishment.*

| Test ID | Scenario | Procedure | Expected Result |
| :--- | :--- | :--- | :--- |
| **IOP-01** | **Session Init** | 1. Start Peer (Passive).<br>2. Start Hardy (Active). | Session established; logs show successful handshake. |
| **IOP-02** | **Keepalive** | 1. Establish Session.<br>2. Idle for 2x Keepalive interval. | Session remains active. |
| **IOP-03** | **Graceful Close** | 1. Stop Hardy service. | Hardy sends termination signal; Peer logs "Session Terminated". |
| **IOP-14** | **Mutual TLS** | 1. Generate a test CA and a certificate for each node signed by it; each side trusts only the CA.<br>2. Start the peer with a TLS listener that requests a client certificate; Hardy pings it with `bp ping --tls-ca --tls-cert --tls-key`, after checking that the peer refuses a dial it should refuse (no certificate for Unibo-BP; a certificate from an untrusted CA for DTNME; both, and a certificate whose `id-on-bundleEID` is not Hardy's Node ID, for ION).<br>3. Start Hardy with `client-auth = "required"`; the peer dials it presenting its certificate and verifying Hardy's, and pings it. | Both pings pass over TLS, each side having verified the other's certificate. Unibo-BP, DTNME and ION `master` (TEST 6 and TEST 7 of `Unibo-BP/test_unibo_bp_ping.sh`, `DTNME/test_dtnme_ping.sh` and `ION/test_ion_mtls.sh`). |
| **IOP-13** | **Mutual Static Peers** | 1. Run two Hardy nodes, each a `hardy-bpa-server` with a `hardy-tcpclv4-server` sidecar that lists the other sidecar as a static peer.<br>2. Ping through each node to the other node's echo service.<br>3. Restart one sidecar and repeat. | Each BPA holds one TCPCLv4 peer for the other node, at the address its own sidecar dialled; bundles each way ride the sender's dialled session; after the restart, the other sidecar dials again and both hold again. Hardy ↔ Hardy only (`hardy/test_hardy_mutual_peers.sh`, run by `run_all.sh`). |

### Suite B: Bundle Exchange

*Objective: Verify basic data transfer.*

| Test ID | Scenario | Procedure | Expected Result |
| :--- | :--- | :--- | :--- |
| **IOP-04** | **Hardy to Peer** | 1. Hardy sends bundle to peer echo service. | Peer receives bundle; echo response returned. |
| **IOP-05** | **Peer to Hardy** | 1. Peer sends bundle to Hardy echo service. | Hardy receives bundle; echo response returned. |
| **IOP-06** | **Bidirectional Load** | 1. Both nodes send 100 bundles simultaneously. | All bundles delivered; no session drops. |
| **IOP-12** | **Large Bundles** | 1. Hardy sends 64 KiB and 1 MiB bundles to the peer's echo service. | Every echo returns with the payload unchanged. |

### Suite C: Administrative Logic

*Objective: Verify Status Reports and Extension Block handling.*

| Test ID | Scenario | Procedure | Expected Result |
| :--- | :--- | :--- | :--- |
| **IOP-07** | **Status Report (Delivered)** | 1. Hardy sends bundle with "Report Delivery" flag. | Peer generates Status Report; Hardy receives it. |
| **IOP-08** | **Hop Count Exceeded** | 1. Hardy sends bundle with Hop Limit = 1 via relay. | Peer drops bundle; sends Hop Limit Exceeded report. |
| **IOP-09** | **Unknown Block** | 1. Hardy sends bundle with custom Extension Block (Critical=False). | Peer accepts bundle; preserves or ignores block. |

### Suite D: BPSec

| Test ID | Scenario | Procedure | Expected Result |
| :--- | :--- | :--- | :--- |
| **IOP-10** | **BPSec Integrity** | 1. Hardy signs bundle (BIB-HMAC-SHA256).<br>2. Send to Peer (configured with same key). | Peer verifies signature and accepts bundle. |

### Suite E: Fragmentation

| Test ID | Scenario | Procedure | Expected Result |
| :--- | :--- | :--- | :--- |
| **IOP-11** | **Reassembly** | 1. Peer fragments a large bundle into chunks.<br>2. Peer sends fragments to Hardy. | Hardy reassembles and delivers complete payload. |

## 4. Implementation Matrix

| Implementation | Transport | Suites Implemented | Status | Directory |
| :--- | :--- | :--- | :--- | :--- |
| **Hardy** | TCPCLv4 | A, B | Passing | `hardy/` |
| **dtn7-rs** | TCPCLv4 | A, B | Passing | `dtn7-rs/` |
| **HDTN** | TCPCLv4 | A, B | Passing | `HDTN/` |
| **DTNME** | TCPCLv4 | A, B | Passing | `DTNME/` |
| **ION** | STCP (via mtcp-cla) | A, B | Passing | `ION/` |
| **ION `master`** | TCPCLv4 | A (IOP-14 only) | Passing | `ION/docker-tcpclv4/`, `ION/test_ion_mtls.sh` |
| **ud3tn** | MTCP (via mtcp-cla) | A, B | Passing | `ud3tn/` |
| **ESA BP** | STCP (via mtcp-cla) | A, B | Passing | `ESA-BP/` |
| **NASA cFS** | STCP (via mtcp-cla) | A, B | Passing | `NASA-cFS/` |
| **Unibo-BP** | TCPCLv4 | A, B | Passing | `Unibo-BP/` |

All 8 peer implementations are merged to main and passing 100/100 at 0% loss.

### Mutual TLS per peer

Unibo-BP, DTNME and ION `master` run TEST 6 and TEST 7. Support for TCPCLv4 mutual TLS in each peer, from its source:

| Implementation | Mutual TLS | Notes |
| :--- | :--- | :--- |
| **Unibo-BP** | Run | Built with `WITH_TCPCL_TLS=1` (OpenSSL). With `--tls-ca`, its induct and outduct require and verify the peer's certificate (`SSL_VERIFY_FAIL_IF_NO_PEER_CERT`), and its outduct checks the certificate against the address it dials. |
| **DTNME** | Run | Built `--with-wolfssl`; TLS 1.3 only. Its listener requests a client certificate and verifies one that is presented, but never sets `SSL_VERIFY_FAIL_IF_NO_PEER_CERT`, so TEST 6 checks that an untrusted certificate is refused and only logs what happens to a dial without one. Neither role checks the peer's name or node ID against the certificate. |
| **HDTN** | Not possible | v3.0.0, and `master` as of 2026-11, verifies the listener's certificate as a dialer but never presents a client certificate, and its listener never requests one. |
| **ION** | Run, `master` only | 4.2.0, which `test_ion_ping.sh` pins, has TCPCLv3 only and no TLS. `master` as of 2026-12-22 adds a TCPCLv4 agent with OpenSSL mutual TLS, behind `--enable-tcpclv4-external` ("demo prototype"), in no release yet; `ION/test_ion_mtls.sh` builds it as a second image. In both roles the agent requires the peer's certificate and its `id-on-bundleEID` to equal the peer's SESS_INIT Node ID, and when dialling it checks the dialled address. |
| **dtn7-rs** | Not possible | No TLS. |
| **ud3tn** | Not possible | TCPCLv3, MTCP, SPP and BIBE only; no TLS. |
| **NASA cFS (BPLib)** | Not possible | UDP and the cFE Software Bus only; no TCPCL. |
| **ESA BP** | Unknown | Closed source; the test uses an STCP element written for it. |

### Large bundles and status reports per peer

| Implementation | TEST 3 and 4 (64 KiB, 1 MiB) | TEST 5 (delivery report) | Peer configuration for these tests |
| :--- | :--- | :--- | :--- |
| **Hardy** | Run | Run | `status-reports = true` |
| **dtn7-rs** | Skip: dtn7-rs announces a Transfer MRU of 64,000 B, and Hardy sends no longer transfer (RFC 9174 §4.6) | Run | `dtnd -g` (reports are off by default), `-j 1s` (reports wait for the janitor, every 10 s by default) |
| **HDTN** | Run | Skip: HDTN generates no BPv7 status reports | None |
| **DTNME** | Run | Known failure: DTNME encodes each status assertion's flag as an integer, not the boolean RFC 9171 §6.1.1 requires, so Hardy cannot parse its reports | `echo_me -p 2000000` (it truncates echoes to 1024 B by default); `param set api_deliver_max_memory_size 2000000` (payloads over 1,000,000 B reach API clients as a file by default) |
| **ION** | Skip: `bpecho` truncates echoes to 1024 B | Run | `m srmode traditional` (ION 4.2.0 generates no status reports by default) |
| **ud3tn** | Run | Known failure: ud3tn gives every status report sequence number 1 and a millisecond creation time, so a bundle's received and delivered reports share a bundle ID and Hardy discards the second as a duplicate | `-r` (reports are off by default); the test's AAP2 echo agent reads and writes the whole payload |
| **NASA cFS** | Skip: bplib caps payloads at 16 KiB | Skip: bplib generates no status reports | None |
| **Unibo-BP** | Skip: `unibo-bp-echo` drops payloads over 1024 B | Run | None |
| **ESA BP** | Not run | Not run | Its capabilities have not been checked |

## 5. Test Topologies

### TCPCLv4 (dtn7-rs, HDTN, DTNME, Unibo-BP)

Uses Hardy's built-in TCPCLv4 CLA. Both nodes on Docker bridge network.

Unibo-BP sends to a neighbour only while a contact to it is open in its contact plan, so its container registers both nodes in the home region, adds a contact to Hardy's node, and adds a static route to it (see [`Unibo-BP/README.md`](../Unibo-BP/README.md)).

### STCP/MTCP (ION, ud3tn, ESA BP, NASA cFS)

Uses Hardy's standalone `mtcp-cla` binary (`tests/interop/mtcp/`), which provides STCP framing (4-byte length prefix) or MTCP framing (CBOR byte string). Both nodes on same host via `--network host`.

### Base images

Every peer builds and runs in Docker on a single digest-pinned base (`debian:trixie-slim`), so OS and glibc are constant across the comparison; ud3tn (`python:3.13-slim`) is the documented exception. The Hardy baseline runs its echo from the shipping distroless `bpa-server` image. See [README § Docker images](../README.md#docker-images).

## 6. Coverage Boundary

### Covered by interop tests

| Area | What is verified |
| :--- | :--- |
| CLA session lifecycle | Handshake, keepalive, graceful close (IOP-01..03) |
| TCPCLv4 static peers | Two Hardy entities that dial each other keep one adjacency each, forward over their own dialled session, and redial after a restart (IOP-13, Hardy ↔ Hardy) |
| Bundle encoding/decoding | Wire format compatibility across implementations (IOP-04..05) |
| Echo service | Round-trip bundle exchange in both directions |
| CLA framing | TCPCLv4, STCP, and MTCP wire protocols |
| Large bundles | Multi-segment TCPCLv4 transfers and large STCP/MTCP frames, Hardy → Peer (IOP-12) |
| TCPCLv4 mutual TLS | Each side presents its certificate and verifies the other's, with Hardy dialling and with Hardy listening under `client-auth = "required"` (IOP-14, Unibo-BP, DTNME and ION `master`) |
| Delivery status reports | Peer reports the delivery of Hardy's bundles (IOP-07) |

### NOT covered — requires dedicated tests

| Area | Why not interop |
| :--- | :--- |
| Hop limit status reports (IOP-08) | Requires Hardy as a relay between two peers; left for later work (DTN-354 or a follow-up) |
| Large bundles, Peer → Hardy | No peer ping tool both sets the payload size and checks the echoed payload |
| Status reports generated by Hardy | Peer ping tools do not report the status reports they receive |
| BPSec (IOP-10) | Requires shared key configuration; few peers support RFC 9173 |
| Fragmentation (IOP-11) | Requires peer-side fragmentation capability |
| Administrative records | Beyond ping/echo pattern |

## 7. Execution

See [README](../README.md) for detailed run instructions, Docker image management, and troubleshooting.

```sh
# Run all tests
./tests/interop/run_all.sh

# Run individual implementation test
./tests/interop/HDTN/test_hdtn_ping.sh
```
