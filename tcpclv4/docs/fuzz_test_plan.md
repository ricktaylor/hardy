# Fuzz Test Plan: TCP Convergence Layer v4 (TCPCL)

| Document Info | Details |
 | ----- | ----- |
| **Functional Area** | Network Transport Parsing & State Logic |
| **Module** | `hardy-tcpclv4` |
| **Target Directory** | `tcpclv4/fuzz/fuzz_targets/` |
| **Tooling** | `cargo fuzz` (libFuzzer) |
| **Test Suite ID** | FUZZ-TCPCL-01 |
| **Version** | 1.1 |

## 1. Introduction

This document details the fuzz testing strategy for the `hardy-tcpclv4` module. As the primary network transport for the router, this module must be robust against malicious peers sending malformed frames, protocol violations, or infinite streams of garbage.

**Primary Objective:** Ensure the TCPCL session handler never panics, hangs, or allocates excessive memory when processing untrusted network input.

## 2. Fuzz Target Definitions

Two complementary fuzz targets located in `tcpclv4/fuzz/fuzz_targets/`.

### 2.1 Passive (Listener)

* **Source File:** `passive.rs`
* **Status:** Implemented

* **Input:** Random byte stream (`&[u8]`).

* **Harness:**

  1. Spawn a real TCPCLv4 CLA listener on loopback with a mock BPA (once, at process start).

  2. Connect to the listener via TCP for each fuzz iteration.

  3. Write the random input bytes and close the connection.

* **Goal:** Verify that the **Parser** and **State Machine** handle adversarial client input:

  * Partial/Fragmented headers.
  * Invalid Magic Headers.
  * Unexpected message types (e.g., `XFER_ACK` before `SESS_INIT`).
  * Huge length fields (OOM protection).

### 2.2 Active (Connector)

* **Source File:** `active.rs`
* **Status:** Implemented

* **Input:** Random byte stream (`&[u8]`).

* **Harness:**

  1. Create a TCPCLv4 CLA with no listener and a mock BPA (once, at process start).

  2. Bind a fake server on loopback (once, at process start).

  3. Trigger `cla.connect()` for each fuzz iteration.

  4. Accept the connection and write fuzz bytes as the "server" response.

* **Goal:** Verify that the **Connector** handles adversarial server responses:

  * Garbage contact headers.
  * Invalid SESS_INIT responses.
  * Unexpected messages during handshake.

### 2.3 Deprecated: Service Logic (Structured)

Originally planned as Target B — structured `TcpclMessage` fuzzing bypassing the parser to exercise the session state machine with valid messages in invalid orders.

This target is not needed. The raw byte fuzz targets (§2.1, §2.2) already exercise the session state machine through coverage-guided mutation that naturally discovers valid message sequences. The codec unit tests (UT-TCP-01) independently verify that the parser produces correct message structs from wire bytes.

## 3. Vulnerability Classes & Mitigation

| Vulnerability Class | Description | Mitigation Strategy Verified |
 | ----- | ----- | ----- |
| **Parser OOM** | Header claims 4GB payload length. | Verify parser uses `bytes::Bytes` or streaming, not `Vec::with_capacity(len)`. |
| **State Confusion** | Sending data before handshake. | Verify session drops connection cleanly (or sends `MSG_REJECT`). |
| **Read Loop Hangs** | Input stream provides 1 byte at a time indefinitely. | Verify `async` read loop yields and checks timeouts. |
| **Fragmentation Panic** | `XFER_SEGMENT` logic fails on 0-length segments or overflowing offsets. | Verify checked math on offset calculation. |

## 4. Execution & Configuration

### 4.1 Running the Fuzzer

```bash
# Passive: Listener (Raw Bytes)
cargo +nightly fuzz run passive -- -max_total_time=1800

# Active: Connector (Raw Bytes)
cargo +nightly fuzz run active -- -max_total_time=1800
```

### 4.2 Sanitizer Configuration

AddressSanitizer (ASAN) is critical for detecting buffer over-reads during frame decoding.

```bash
export RUSTFLAGS="-Zsanitizer=address"
cargo +nightly fuzz run passive
```

### 4.3 Coverage

```bash
cargo +nightly fuzz coverage passive
cargo +nightly cov -- export --format=lcov ...
lcov --summary ./fuzz/coverage/passive/lcov.info

cargo +nightly fuzz coverage active
cargo +nightly cov -- export --format=lcov ...
lcov --summary ./fuzz/coverage/active/lcov.info
```

## 5. Pass/Fail Criteria

* **PASS:** Zero crashes (panics) and zero timeouts (>10s hang per iteration).
* **FAIL:**
  * **Panic:** `index out of bounds` in buffer parsing.
  * **Timeout:** `await` on a read future that never completes (deadlock).

## 6. Shared Infrastructure

* **Location:** `tcpclv4/fuzz/src/lib.rs`
* **Provides:** `MockSink`, `MockBpa`, `setup_listener()` (which returns the address the kernel assigned the listener), `setup_connector()`
* **Session config:** 1s contact timeout (the builder's floor), no keepalive, no TLS (tuned for fuzz throughput)
* **Per-iteration timeouts:** 3s passive, 10s active (prevents libfuzzer slow-unit reports)

## 7. Corpus Management

* **Location:** `tcpclv4/fuzz/corpus/{target_name}/`
* **Seed Data:**
  * **Passive:** Valid client contact header (`dtn!\x04\x00`).
  * **Active:** Valid server contact header response.
