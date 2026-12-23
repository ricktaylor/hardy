# hardy-tools

Bundle Protocol diagnostic and testing tools.

Part of the [Hardy](https://github.com/ricktaylor/hardy) DTN Bundle Protocol implementation.

## Quick Start

```bash
# Build the tools
cargo build --release -p hardy-tools

# Ping a remote DTN node via TCPCLv4
bp ping ipn:2.0 192.168.1.10:4556

# Ping with a specific source EID
bp ping -S ipn:1.42 ipn:2.0 192.168.1.10:4556

# Send one bundle to a peer node and wait for its fate
bp send -p hello -r all ipn:2.7 192.168.1.10:4556
```

## Subcommands

### `bp ping`

Send ping bundles to a destination endpoint and measure round-trip times.
Embeds a minimal BPA and establishes a CLA connection (TCPCLv4 by default).
Round-trip integrity is checked by comparing each reflected payload against
what was sent. Press Ctrl+C to stop and show statistics.

```
bp ping [OPTIONS] <DESTINATION> [PEER]
```

**Examples:**

```bash
# Send 10 pings at 500ms intervals
bp ping -c 10 -i 500ms ipn:2.0 192.168.1.10:4556

# Ping with 1KB payload (MTU testing)
bp ping -s 1024 ipn:2.0 192.168.1.10:4556

# Ping with a 30-second timeout, quiet mode (summary only)
bp ping -q -w 30s ipn:2.0 192.168.1.10:4556

# Use an external CLA binary instead of built-in TCPCLv4
bp ping --cla /usr/bin/my-cla --cla-args "--port 5000" ipn:2.0

# Verbose output for debugging
bp ping -v=debug ipn:2.0 192.168.1.10:4556
```

**Options:**

| Option | Default | Description |
|--------|---------|-------------|
| `-c, --count` | unlimited | Number of pings to send |
| `-i, --interval` | `1s` | Interval between pings |
| `-s, --size` | -- | Target bundle size in bytes |
| `-w, --timeout` | -- | Total time limit for the session |
| `-W, --wait` | -- | Time to wait for responses after last ping |
| `--wait-for-delivery-reports` | -- | With `--count`, also wait for each ping's delivery status report |
| `-q, --quiet` | -- | Only show summary statistics |
| `-v, --verbose` | -- | Verbose output (`trace`, `debug`, `info`, `warn`, `error`) |
| `-t, --ttl` | -- | Hop limit (like IP TTL) |
| `--lifetime` | auto | Bundle lifetime |
| `-S, --source` | random ipn endpoint, service 256–32767 | Source EID, which must name a service |
| `--via` | destination's node | Node id of the next hop to route the destination through |
| `--lax-rfc9171` | -- | Relax RFC 9171 ingress checks on received bundles |
| `--cla` | `tcpclv4` | The built-in `tcpclv4`, or a path to an external CLA binary |
| `--cla-args` | -- | Arguments for external CLA binary |
| `--grpc-listen` | `[::1]:50051` | gRPC listen address for external CLAs |
| `--no-payload-crc` | -- | Disable CRC on payload block (DTNME compat) |
| `--tls-insecure` | -- | Accept self-signed TLS certificates |
| `--tls-ca` | -- | CA bundle directory for TLS |
| `--tls-cert`, `--tls-key` | -- | Certificate and private key presented when the peer requests client authentication (mutual TLS); need `--tls-ca` or `--tls-insecure` |

### `bp send`

Send one bundle to a destination endpoint and print the status reports that come back. Embeds a minimal BPA and establishes a CLA connection to the peer node, the same way `bp ping` does, sends the payload, then waits until the bundle is reported delivered or deleted, a bundle is delivered in reply, the wait expires, or Ctrl+C.

A node generates a status report only when it has status reporting enabled and the bundle requested that kind with `--report`.

```
bp send [OPTIONS] <DESTINATION> [PEER]
```

**Examples:**

```bash
# Send text and return as soon as the bundle is away
bp send -p hello ipn:2.7 192.168.1.10:4556

# Ask the next hop to report what it does with a bundle it cannot route
bp send --via ipn:2.0 -r all -W 30s -p hello ipn:3.0 192.168.1.10:4556

# Send a file from ipn:1.5, with a 2-day lifetime
bp send -S ipn:1.5 -l 2d -f payload.bin ipn:2.1 192.168.1.10:4556

# Send a payload read from standard input
echo hello | bp send -f - ipn:2.7 192.168.1.10:4556

# Send to an echo service and print the reply
bp send -W 5s -p hello ipn:2.7 192.168.1.10:4556
```

**Options:**

| Option | Default | Description |
|--------|---------|-------------|
| `-S, --source` | random ipn endpoint, service 256–32767 | Source EID, which must name a service |
| `--via` | destination's node | Node id of the next hop to route the destination through |
| `-l, --lifetime` | `1h` | Bundle lifetime |
| `-r, --report` | none | Status report kind to request (`received`, `forwarded`, `delivered`, `deleted`, `all`); repeatable |
| `-W, --wait` | `10s` with `-r`, else none | Time to wait for reports or a reply after sending |
| `--do-not-fragment` | -- | Set the "do not fragment" bundle processing control flag |
| `-p, --payload` | empty payload | Payload text |
| `-f, --file` | -- | Read the payload from a file (`-` for stdin), rather than `--payload` |
| `--lax-rfc9171` | -- | Relax RFC 9171 ingress checks on received bundles |
| `-v, --verbose` | -- | Verbose output (`trace`, `debug`, `info`, `warn`, `error`) |
| `--cla` | `tcpclv4` | The built-in `tcpclv4`, or a path to an external CLA binary |
| `--cla-args` | -- | Arguments for external CLA binary |
| `--grpc-listen` | `[::1]:50051` | gRPC listen address for external CLAs |
| `--tls-insecure` | -- | Accept self-signed TLS certificates |
| `--tls-ca` | -- | CA bundle directory for TLS |
| `--tls-cert`, `--tls-key` | -- | Certificate and private key presented when the peer requests client authentication (mutual TLS); need `--tls-ca` or `--tls-insecure` |

The peer address is required with a built-in CLA, and refused with an external one, which dials peers of its own.

`--via` names the next hop when the peer is not the destination's own node, which is what an interoperability check against a deployed BPA needs: the bundle is routed through the peer, and the peer decides what becomes of it. Only the way out is arranged that way: beyond the first hop, a reply or a status report has to find its way back to the node ID the command runs as, so `-S` should name a node ID the network already routes back through the peer.

Exit status is `0` when the bundle was sent and no other node reported deleting it, which includes a wait that expired with its fate still unknown, `1` when another node reported deleting it, `2` when the bundle never left this node or an error stopped the command, and `130` when Ctrl+C arrived before the bundle's fate was known.

## Documentation

- [Design](docs/design.md)
- [Test Coverage](docs/test_coverage_report.md)
- [Changelog](CHANGELOG.md)
- [User Documentation](https://ricktaylor.github.io/hardy/operations/tools/)

## Licence

Apache 2.0 -- see [LICENSE](../LICENSE)
