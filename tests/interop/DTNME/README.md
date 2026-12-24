# DTNME Interoperability Test

Bidirectional BPv7 bundle exchange between Hardy and
[DTNME](https://github.com/nasa/DTNME) over TCPCLv4.

## Quick Start

```bash
# Full build + test
./tests/interop/DTNME/test_dtnme_ping.sh

# Skip Hardy rebuild
./tests/interop/DTNME/test_dtnme_ping.sh --skip-build

# Custom ping count
./tests/interop/DTNME/test_dtnme_ping.sh --skip-build --count 10
```

## What the Test Does

**Test 1 — Hardy pings DTNME:** Hardy sends BPv7 echo requests to
`ipn:2.7` via TCPCLv4.  DTNME's `echo_me` service responds.  Hardy
verifies round-trip delivery and reports RTT statistics.

**Test 2 — DTNME pings Hardy:** DTNME's `ping_me` tool sends BPv7
echo requests to `ipn:1.7` via TCPCLv4.  Hardy's echo service
responds.

**Tests 3, 4 and 5:** Test 1 with 64 KiB and 1 MiB bundles, and Test 1 waiting for DTNME's delivery reports.

**Test 6 — Hardy pings DTNME over mutual TLS:** Test 1 with each side presenting a certificate and verifying the other's. `bp ping --tls-ca` requires TLS and verifies DTNME's certificate as `localhost`; `--tls-cert` and `--tls-key` answer DTNME's certificate request. The test first checks that DTNME refuses a client certificate signed by a CA it does not trust, with an `UnknownCA` TLS alert, so the pings pass only on a certificate DTNME has verified. It then dials without a client certificate and logs whether DTNME accepts it, without judging the outcome.

**Test 7 — DTNME pings Hardy over mutual TLS:** Test 2 with Hardy's listener requiring TLS and a client certificate (`client-auth = "required"`). DTNME's link presents its certificate and verifies Hardy's against the test CA.

## Architecture

### Test 1 — Hardy pings DTNME

```mermaid
flowchart LR
    BP["bp ping"] -- "TCPCLv4" --> DTNME["DTNME daemon"]
    DTNME --> ECHO["echo_me<br/>svc 7"]
    ECHO --> DTNME
    DTNME -- "TCPCLv4" --> BP
```

### Test 2 — DTNME pings Hardy

```mermaid
flowchart LR
    PING["ping_me"] --> DTNME["DTNME daemon"]
    DTNME -- "TCPCLv4" --> BPA["bpa-server"]
    BPA --> ECHO["Echo Service<br/>svc 7"]
    ECHO --> BPA
    BPA -- "TCPCLv4" --> DTNME
```

### Mutual TLS

The script generates a test CA, and a certificate and key for each node signed by it, with `openssl` on every run (`lib/tls.sh`); each side trusts only the CA. A second CA, trusted by neither side, signs the certificate of Test 6's refusal check. Each certificate names its node as `DNS:localhost`, which Hardy verifies when it dials a loopback address, as `IP:127.0.0.1`, and in an `id-on-bundleEID` subject alternative name (RFC 9174 Section 4.4.1). DTNME checks none of the names: it verifies the certificate chain and logs the subject alternative names.

The entrypoint passes `TLS_CERT_FILE`, `TLS_KEY_FILE` and `TLS_CA_FILE` to the interface as `tls_iface_cert_file`, `tls_iface_private_key_file` and `tls_iface_verify_cert_file`, and to the link as the matching `tls_link_*` options, both with `tls_enabled=true require_tls=true`. The files are mounted into the container read-only at `/tls`. DTNME's TLS uses wolfSSL and only TLS 1.3. As a listener it requests a client certificate and verifies one that is presented, but it never sets `SSL_VERIFY_FAIL_IF_NO_PEER_CERT`.

DTNME compiles TLS only with `--with-wolfssl`, and does not ship wolfSSL. The image clones wolfSSL (`WOLFSSL_REF`), builds it with `third_party/aaa_build_wolfssl.sh`, and configures DTNME with `--with-wolfssl`; the build fails if the daemon lacks TLS. A `dtnme-interop` image built without it fails Tests 6 and 7 until the image is rebuilt with `--refresh`.

## DTNME Modifications

One line, for TLS. The image adds wolfSSL and deletes `#include <openssl/evp.h>` from `servlib/bundling/BundleDaemon.h`. No DTNME source uses that include, and it collides with wolfSSL's OpenSSL compatibility layer in `TCPConvergenceLayer.cc`, so `--with-wolfssl` does not compile while it is there. Otherwise DTNME runs unmodified from upstream.

### Storage configuration

DTNME uses BerkeleyDB for bundle storage.  The database and payload
directories are pointed at `/dev/shm/dtnme/` (tmpfs) to avoid disk
I/O during benchmarks.

### Known workaround

Hardy must use `--no-payload-crc` when pinging DTNME, as DTNME
rejects bundles with payload CRC validation failures.

## Prerequisites

- Docker (builds the DTNME container image)
- `openssl` (generates the TLS identities of Tests 6 and 7)
- Hardy `bp` and `hardy-bpa-server` binaries built

## Configuration

| Parameter | Value | Notes |
|-----------|-------|-------|
| DTNME node | `ipn:2.0` | Configurable via `NODE_ID` env var |
| Hardy node | `ipn:1.0` | |
| Echo service | 7 | Standard BPv7 echo service |
| TCPCLv4 port | 4556 | IANA standard; used by DTNME in Tests 1 and 6, Hardy in Tests 2 and 7 |
| TLS | Tests 6 and 7 only | Mutual, TLS 1.3, certificates signed by a per-run test CA |
| Payload CRC | Disabled | `--no-payload-crc` (DTNME compatibility) |
| Storage | `/dev/shm` | tmpfs — avoids disk I/O in benchmarks |

## File Layout

```
DTNME/
  test_dtnme_ping.sh         # Test runner
  start_dtnme.sh             # Interactive launcher (build + run)
  docker/
    Dockerfile                # Multi-stage DTNME build from upstream
    start_dtnme               # Container entrypoint (generates runtime config)
    dtnme.cfg.template        # Reference config template
```
