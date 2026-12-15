# Hardy-to-Hardy Interoperability Test

Baseline test: two Hardy BPA instances exchanging bundles over TCPCLv4.

This test establishes a performance and correctness baseline for the interop
suite. Both nodes are Hardy, so any failure here indicates a Hardy bug rather
than a cross-implementation compatibility issue.

## Quick Start

```bash
./tests/interop/hardy/test_hardy_ping.sh
./tests/interop/hardy/test_hardy_ping.sh --skip-build --count 10
./tests/interop/hardy/test_hardy_mutual_peers.sh
./tests/interop/hardy/test_hardy_mutual_peers.sh --native
```

## What the Test Does

**Test 1 — Node 1 pings Node 2:** Node 1's `bp ping` sends echo requests
to Node 2's echo service via TCPCLv4.

**Test 2 — Node 2 pings Node 1:** Node 2's `bp ping` sends echo requests
to Node 1's echo service via TCPCLv4.

No Docker containers are needed — both nodes run as local processes.

## Mutual Static Peers

`test_hardy_mutual_peers.sh` runs two Hardy TCPCLv4 entities that dial each other (IOP-13). Each node is a `hardy-bpa-server` with the gRPC `cla` service and a `hardy-tcpclv4-server` sidecar whose `peers` lists the other node's sidecar. The CLA built into `hardy-bpa-server` never dials, so the sidecars are what make both ends dial.

The pings come from `bp`, run as a third node that connects to one sidecar and sends with `--via` through that node to the other node's echo service, so every ping crosses the link between the sidecars. Each BPA has a static route back to the `bp` node on the other side.

**Test 1 — one adjacency each:** each BPA holds one TCPCLv4 peer for the other node, at the address its own sidecar dialled, and each sidecar withholds the session the other one dialled in. Read from the BPA's `Added new peer`, `Removed peer` and `Unregistered CLA` lines and the sidecar's `Withholding` line.

**Test 2 — dialled session each way:** pings succeed through each node, and each sidecar's `Forwarding bundle to TCPCLv4 peer at` lines name the other sidecar's listening address, never the session it dialled in.

**Test 3 — redial after restart:** node 2's sidecar is stopped and started again. Node 1's sidecar logs `No session left to peer`, dials again, and Tests 1 and 2 are repeated on the lines logged since.

The BPAs and sidecars run at `debug` log level, which is where those lines are logged. Every log line the checks read is a `LOG_*` variable in one block at the top of `test_hardy_mutual_peers.sh`, with the crate and function that logs it; a change to one of those events updates that block. Interop tests do not run on pull requests, so the nightly run is the first to fail when that block is not updated.

By default the four nodes run in Docker, each in its own container on a Docker network named `hardy-mutual-peers`, from the `hardy-bpa-server-interop` and `hardy-tcpclv4-server-interop` images built from the production Dockerfiles with pinned bases. Each sidecar lists the other by container name. The script builds `bp` and both images unless given `--skip-build`, and `--refresh` builds the images without the Docker cache. With `--native`, the nodes run as local processes from the release binaries instead. `bp` runs on the host in both modes.

`run_all.sh` builds both images, runs this test with `--skip-build`, and lists its three tests as `Hardy mutual peers` in the results.

## Configuration

| Parameter | Value |
|-----------|-------|
| Node 1 | `ipn:1.0`, TCPCLv4 port 4560 |
| Node 2 | `ipn:2.0`, TCPCLv4 port 4561 |
| Echo service | 7 (standard) |
| Mutual peers: node 1 | `ipn:1.0`, sidecar on host port `127.0.0.1:4570`; with `--native`, gRPC `[::1]:50071` |
| Mutual peers: node 2 | `ipn:2.0`, sidecar on host port `127.0.0.1:4571`; with `--native`, gRPC `[::1]:50072` |
| Mutual peers in Docker | gRPC port 50051 and TCPCLv4 port 4556 inside each container |
| Mutual peers: `bp` nodes | `ipn:3.0` through node 1, `ipn:4.0` through node 2 |

## File Layout

```
hardy/
  test_hardy_ping.sh         # Test runner (builds + runs both tests)
  run_hardy_ping_test.sh     # Single-direction ping helper
  test_hardy_mutual_peers.sh # Two entities that dial each other (IOP-13)
  mutual_peers_docker.sh     # Its Docker backend (default)
  mutual_peers_native.sh     # Its local process backend (--native)
```
