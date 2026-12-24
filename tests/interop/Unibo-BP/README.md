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

**Test 6 — Hardy pings Unibo-BP over mutual TLS:** Test 1 with each side presenting a certificate and verifying the other's. `bp ping --tls-ca` requires TLS and verifies Unibo-BP's certificate as `localhost`; `--tls-cert` and `--tls-key` answer Unibo-BP's certificate request. The test first checks that Unibo-BP refuses a dial without a client certificate, with a `CertificateRequired` TLS alert, so the pings pass only on the certificate Hardy presents.

**Test 7 — Unibo-BP pings Hardy over mutual TLS:** Test 2 with Hardy's listener requiring TLS and a client certificate (`client-auth = "required"`). Unibo-BP's outduct presents its certificate and verifies Hardy's against the address it dials, `127.0.0.1`.

Tests 3 and 4 are skipped, because `unibo-bp-echo` drops payloads over 1024 B; Test 5 checks Unibo-BP's delivery reports.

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

### Mutual TLS

The script generates a test CA, and a certificate and key for each node signed by it, with `openssl` on every run (`lib/tls.sh`); each side trusts only the CA. Each certificate names its node as `DNS:localhost`, which Hardy verifies when it dials a loopback address, as `IP:127.0.0.1`, which Unibo-BP verifies when it dials, and in an `id-on-bundleEID` subject alternative name (RFC 9174 Section 4.4.1), which neither side checks.

The entrypoint passes `TLS_CERT_FILE`, `TLS_KEY_FILE` and `TLS_CA_FILE` to the induct and the outduct as `--tls-cert`, `--tls-key` and `--tls-ca`. With `--tls-ca`, Unibo-BP requires and verifies the peer's certificate in both roles (`SSL_VERIFY_PEER | SSL_VERIFY_FAIL_IF_NO_PEER_CERT`). The files are mounted into the container read-only at `/tls`.

The image is built with `WITH_TCPCL_TLS=1`. An `unibo-bp-interop` image built without it has no TLS options, so its configuration fails in Tests 6 and 7 until the image is rebuilt with `--refresh`.

## Unibo-BP Modifications

None. Unibo-BP runs unmodified from upstream, pinned to commit `f1337d35`, the first with TCPCLv4. Upstream publishes no tags or releases.

### Node configuration

Unibo-BP has no configuration file. The container entrypoint (`docker/start_unibo_bp`) starts the `unibo-bp` daemon and the separate `unibo-bp-tcpcl` CLA daemon, then configures the node with `unibo-bp-admin`:

- a TCPCL induct, which accepts TCPCLv3 or TCPCLv4 depending on the peer's contact header;
- both nodes registered in the home region and one contact from Unibo-BP to Hardy, open for 24 hours: Unibo-BP sends to a neighbour only while a contact to it is open;
- a static route to Hardy's node, `ipn:1.0`, which picks the next hop without CGR (CGR would also need ranges);
- in Tests 2 and 7 only, a TCPCLv4 outduct to Hardy (`--tcpcl-version 4`);
- in Tests 6 and 7 only, a certificate, its key and a trust anchor on the induct and the outduct.

Every Unibo-BP tool finds the node through `$UNIBO_BP`, which the image sets to `/dev/shm/unibo-bp` (tmpfs). The node log is `$UNIBO_BP/unibo-bp.log`, which the entrypoint follows, so `docker logs` shows it.

### unibo-bp-ping output

`unibo-bp-ping` labels its RTT summary `min/avg/max/mdev` but prints the values in the order min/max/avg/mdev. `run_all.sh` takes RTT statistics from Test 1 only, so the order does not affect the results table.

## Prerequisites

- Docker (builds the Unibo-BP container image)
- Hardy `bp` and `hardy-bpa-server` binaries built
- `openssl` (generates the TLS identities of Tests 6 and 7)

## Configuration

| Parameter | Value | Notes |
|-----------|-------|-------|
| Unibo-BP node | `ipn:2.0` | Configurable via `NODE_ID` env var |
| Hardy node | `ipn:1.0` | `bp ping --source ipn:1.12345` in Test 1, to match the static route |
| Echo service | 7 | Standard BPv7 echo service |
| TCPCLv4 port | 4556 | IANA standard; Unibo-BP's induct in Tests 1 and 6, Hardy's listener in Tests 2 and 7 |
| Unibo-BP induct (Tests 2 and 7) | 4557 | Unused by the test; the induct is always configured |
| TLS | Tests 6 and 7 only | Mutual TLS, each side requiring and verifying the other's certificate; Tests 1 to 5 run in cleartext |
| Storage | `/dev/shm` | tmpfs, mmap storage of 16 MB |

## File Layout

```
Unibo-BP/
  test_unibo_bp_ping.sh       # Test runner
  start_unibo_bp.sh           # Interactive launcher (build + run)
  docker/
    Dockerfile                # Multi-stage Unibo-BP build from upstream
    start_unibo_bp            # Container entrypoint (configures the node; TLS_* enable mutual TLS)
```
