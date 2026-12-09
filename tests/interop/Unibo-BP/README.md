# Unibo-BP Interoperability Test

Bidirectional BPv7 bundle exchange between Hardy and [Unibo-BP](https://gitlab.com/unibo-dtn/unibo-bp) (University of Bologna) over TCPCLv4.

## Quick Start

```bash
# Full build + test
./tests/interop/Unibo-BP/test_unibo_bp_ping.sh

# Skip Hardy rebuild
./tests/interop/Unibo-BP/test_unibo_bp_ping.sh --skip-build

# Custom ping count
./tests/interop/Unibo-BP/test_unibo_bp_ping.sh --skip-build --count 10
```

## What the Test Does

**Test 1 — Hardy pings Unibo-BP:** Hardy sends BPv7 echo requests to `ipn:2.7` via TCPCLv4. Unibo-BP's `unibo-bp-echo` service returns them over the same session. Hardy verifies round-trip delivery and reports RTT statistics.

**Test 2 — Unibo-BP pings Hardy:** Unibo-BP's `unibo-bp-ping` tool sends BPv7 echo requests to `ipn:1.7` over a TCPCLv4 outduct to Hardy. Hardy's echo service responds.

## Architecture

### Test 1 — Hardy pings Unibo-BP

```mermaid
flowchart LR
    BP["bp ping"] -- "TCPCLv4" --> UBP["unibo-bp + unibo-bp-tcpcl"]
    UBP --> ECHO["unibo-bp-echo<br/>svc 7"]
    ECHO --> UBP
    UBP -- "TCPCLv4" --> BP
```

### Test 2 — Unibo-BP pings Hardy

```mermaid
flowchart LR
    PING["unibo-bp-ping"] --> UBP["unibo-bp + unibo-bp-tcpcl"]
    UBP -- "TCPCLv4" --> BPA["bpa-server"]
    BPA --> ECHO["Echo Service<br/>svc 7"]
    ECHO --> BPA
    BPA -- "TCPCLv4" --> UBP
```

## Unibo-BP Modifications

None. Unibo-BP runs unmodified from upstream, pinned to commit `f1337d35`, the first with TCPCLv4. Upstream publishes no tags or releases.

### Node configuration

Unibo-BP has no configuration file. The container entrypoint (`docker/start_unibo_bp`) starts the `unibo-bp` daemon and the separate `unibo-bp-tcpcl` CLA daemon, then configures the node with `unibo-bp-admin`:

- a TCPCL induct, which accepts TCPCLv3 or TCPCLv4 depending on the peer's contact header;
- both nodes registered in the home region and one contact from Unibo-BP to Hardy, open for 24 hours: Unibo-BP sends to a neighbour only while a contact to it is open;
- a static route to Hardy's node, `ipn:1.0`, which picks the next hop without CGR (CGR would also need ranges);
- in Test 2 only, a TCPCLv4 outduct to Hardy (`--tcpcl-version 4`).

Every Unibo-BP tool finds the node through `$UNIBO_BP`, which the image sets to `/dev/shm/unibo-bp` (tmpfs). The node log is `$UNIBO_BP/unibo-bp.log`, which the entrypoint follows, so `docker logs` shows it.

### unibo-bp-ping output

`unibo-bp-ping` labels its RTT summary `min/avg/max/mdev` but prints the values in the order min/max/avg/mdev. `run_all.sh` takes RTT statistics from Test 1 only, so the order does not affect the results table.

## Prerequisites

- Docker (builds the Unibo-BP container image)
- Hardy `bp` and `hardy-bpa-server` binaries built

## Configuration

| Parameter | Value | Notes |
|-----------|-------|-------|
| Unibo-BP node | `ipn:2.0` | Configurable via `NODE_ID` env var |
| Hardy node | `ipn:1.0` | `bp ping --source ipn:1.12345` in Test 1, to match the static route |
| Echo service | 7 | Standard BPv7 echo service |
| TCPCLv4 port | 4556 | IANA standard; Unibo-BP's induct in Test 1, Hardy's listener in Test 2 |
| Unibo-BP induct (Test 2) | 4557 | Unused by the test; the induct is always configured |
| TLS | Disabled | Unibo-BP is built without `WITH_TCPCL_TLS` |
| Storage | `/dev/shm` | tmpfs, mmap storage of 16 MB |

## File Layout

```
Unibo-BP/
  test_unibo_bp_ping.sh       # Test runner
  start_unibo_bp.sh           # Interactive launcher (build + run)
  docker/
    Dockerfile                # Multi-stage Unibo-BP build from upstream
    start_unibo_bp            # Container entrypoint (configures the node)
```
