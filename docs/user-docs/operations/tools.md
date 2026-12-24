# CLI Tools

Hardy includes command-line tools for network diagnostics and bundle
manipulation. These are built from source — see the
[GitHub README](https://github.com/ricktaylor/hardy#getting-started)
for build instructions.

CLI tools are also available via the `ghcr.io/ricktaylor/hardy/hardy-tools` container
image, which includes `bp`, `bundle`, and `cbor`.

All tools support `--help` for detailed usage information:

```bash
bp --help             # List bp subcommands
bp ping --help        # Full bp ping options
bp send --help        # Full bp send options

bundle --help         # List bundle subcommands
bundle create --help  # Full create options
bundle sign --help    # Full sign options

cbor --help           # List cbor subcommands
cbor inspect --help   # Full inspect options
```

## bp ping

Send Bundle Protocol ping bundles to a destination endpoint and measure
round-trip times. Provides network diagnostics similar to IP `ping`,
including RTT statistics and packet loss percentage.

`bp ping` embeds a minimal BPA and establishes a direct TCPCLv4
connection — no external BPA deployment is required.

### Usage

```
bp ping [OPTIONS] DESTINATION [PEER]
```

| Argument | Description |
|----------|-------------|
| `DESTINATION` | Destination EID of the echo service, e.g. `ipn:2.7` |
| `PEER` | TCPCLv4 peer address as `IP:PORT`, e.g. `192.168.1.1:4556`. Required with a built-in CLA, and refused with an external one, which dials peers of its own |

### Core Options

*DUR* is a number and a unit, from nanoseconds to weeks: `500ms`, `2s`, `1h 30m`, `2d`. Days and weeks count as 24 hours and 7 days; months and years have no fixed length and are refused.

| Option | Description | Default |
|--------|-------------|---------|
| `-c`, `--count` *N* | Stop after sending *N* pings. | Continuous |
| `-i`, `--interval` *DUR* | Wait between pings. | `1s` |
| `-s`, `--size` *BYTES* | Target total bundle size (padding added). | Minimal |
| `-w`, `--timeout` *DUR* | Session deadline. | No limit |
| `-W`, `--wait` *DUR* | Wait for responses after last ping (with `-c`). | No limit |
| `-q`, `--quiet` | Suppress per-ping output; show only summary. | Off |
| `-v`, `--verbose`[=*LEVEL*] | Enable verbose output (`trace`, `debug`, `info`, `warn`, `error`). | Off |

### DTN Options

| Option | Description | Default |
|--------|-------------|---------|
| `-t`, `--ttl` *N* | Hop count limit (like IP TTL). | No limit |
| `--lifetime` *DUR* | Bundle lifetime (time-based expiry). | Auto-calculated |
| `--no-payload-crc` | Disable CRC on the payload block only. Use for DTNME compatibility. | CRC enabled |
| `--lax-rfc9171` | Relax the RFC 9171 ingress validity checks on received bundles: accept a bundle whose primary block has no CRC or BIB, and one with an unclocked creation timestamp and no Bundle Age block. | Off |
| `--via` *NODE* | Node ID of the next hop to route the destination through. Needed whenever the peer is not the destination's own node. | The destination's own node |
| `-S`, `--source` *EID* | Source EID. It must name a service: its node ID is the embedded BPA's node ID, and its service is the endpoint the pings are sent from. | A random ipn endpoint whose service number is in the Private Use range 256–32767 (RFC 9758 §9.3), clear of 7 and of the range 128–255 from which the well-known echo service number will come |

Beyond the first hop, a reply has to find its way back to the node ID `bp ping` runs as, which is the network's business: give `-S` a node ID the network already routes back through the peer.

### CLA Options

By default `bp ping` uses an embedded TCPCLv4 CLA and connects directly
to the peer address. For testing with external CLAs (e.g. a standalone
`hardy-tcpclv4-server` or a custom CLA binary), the following options
are available:

| Option | Description | Default |
|--------|-------------|---------|
| `--cla` *NAME_OR_PATH* | CLA to use: `tcpclv4` (built-in) or the path to an external CLA binary. Any other value is refused when the command line is parsed. | `tcpclv4` |
| `--cla-args` *ARGS* | Arguments to pass to the external CLA binary. | *(none)* |
| `--grpc-listen` *ADDR* | gRPC listen address for external CLA registration. | `[::1]:50051` |

When using an external CLA, `bp ping` starts a gRPC server on
`--grpc-listen` and launches the CLA binary as a child process. The CLA
registers with the embedded BPA via gRPC, just as it would with a full
`hardy-bpa-server` deployment.

Example (using an external CLA binary, configured by its own file; see
[Standalone CLA Servers](../configuration/convergence-layers.md#standalone-cla-servers)
for the `hardy-tcpclv4-server` keys: `bpa-address` matching
`--grpc-listen`, and `peers` naming the TCPCLv4 address of the node to
ping):

```bash
bp ping --cla /usr/local/bin/hardy-tcpclv4-server \
        --cla-args "--config /etc/hardy/tcpclv4.yaml" \
        --grpc-listen "[::1]:50051" \
        ipn:2.7
```

### TLS Options

These options apply to the built-in TCPCLv4 CLA only.

| Option | Description |
|--------|-------------|
| `--tls-insecure` | Accept self-signed certificates (testing only). |
| `--tls-ca` *DIR* | Directory containing CA certificates (PEM). |
| `--tls-cert` *FILE*, `--tls-key` *FILE* | Certificate and private key (PEM) presented when the peer requests client authentication (mutual TLS). Both are needed, with `--tls-ca` or `--tls-insecure`. |

### Output

Successful responses:

```
Reply from ipn:2.7: seq=0 rtt=1.234s
```

With status reports enabled on the network, path visibility is shown:

```
Reply from ipn:2.7: seq=0 rtt=1.234s
  path: ipn:3.0 (fwd 234ms, rcv 230ms) -> ipn:4.0 (fwd 456ms, rcv 450ms) -> ipn:2.7 (dlv 567ms)
```

Summary statistics (on completion or Ctrl+C):

```
--- ipn:2.7 ping statistics ---
5 bundles transmitted, 4 received, 20% loss
rtt min/avg/max/stddev = 1.234s/2.567s/4.891s/1.203s
```

### Examples

Ping a node:

```bash
bp ping ipn:2.7 192.168.1.1:4556
```

Send 10 pings at 500ms intervals:

```bash
bp ping -c 10 -i 500ms ipn:2.7 192.168.1.1:4556
```

Test with 1 KB bundles for MTU probing:

```bash
bp ping -s 1024 ipn:2.7 192.168.1.1:4556
```

Quiet mode with 30-second timeout:

```bash
bp ping -q -w 30s ipn:2.7 192.168.1.1:4556
```

### Interoperability

`bp ping` works with any echo service that reflects bundles unchanged:

| Implementation | Compatible | Notes |
|---------------|------------|-------|
| Hardy echo-service | Yes | |
| HDTN echo | Yes | |
| dtn7-rs dtnecho2 | Yes | |
| uD3TN aap_echo | Yes | |
| ION bpecho | Partial | Returns a fixed response rather than reflecting the request payload, so responses do not pass the round-trip integrity check |

### Exit Status

| Code | Meaning |
|------|---------|
| `0` | At least one response received. |
| `1` | No responses received, or an error occurred. |

## bp send

Send one bundle to a destination endpoint and print the status reports that
come back. Like `bp ping`, `bp send` embeds a minimal BPA and attaches a CLA
to a peer node: it sends the payload, then waits until the bundle is
reported delivered or deleted, a bundle is delivered in reply, the wait
expires, or Ctrl+C.

A node generates a status report only when it has status reporting enabled
and the bundle requested that kind with `--report`. BPv7 has no "forwarding
failed" report: a node that declares forwarding failed for want of a route
deletes the bundle (RFC 9171 §5.4.2) and reports the deletion with reason 6,
"No known route to destination from here", so `--report deleted` is what
shows an unroutable destination.

The embedded BPA has no store to hold a bundle in until a route appears, so
a destination it cannot route is dropped at the door rather than queued.
Give `--via` the next hop whenever the peer is not the destination's own
node; without it the bundle is routed to the destination's node, which only
the peer itself can be.

Only the way out is arranged that way. Beyond the first hop, a reply or a status report has to find its way back to the node ID the command runs as, which is the network's business: give `-S` a node ID the network already routes back through the peer.

### Usage

```
bp send [OPTIONS] DESTINATION [PEER]
```

| Argument | Description |
|----------|-------------|
| `DESTINATION` | Destination EID, e.g. `ipn:2.7` |
| `PEER` | Peer address, `ip:port`, for built-in CLAs. Required with a built-in CLA, and refused with an external one, which dials peers of its own. |

### Options

*DUR* is as for `bp ping`: a number and a unit from nanoseconds to weeks.

| Option | Description | Default |
|--------|-------------|---------|
| `-S`, `--source` *EID* | Source EID. It must name a service: its node ID is the embedded BPA's node ID, and its service is the endpoint the bundle is sent from and the reports come back to. A node's administrative endpoint, such as `ipn:1.0`, is refused. | A random ipn endpoint whose service number is in the Private Use range 256–32767 (RFC 9758 §9.3), clear of 7 and of the range 128–255 from which the well-known echo service number will come |
| `--via` *NODE* | Node ID of the next hop to route the destination through. | The destination's own node |
| `-l`, `--lifetime` *DUR* | Bundle lifetime. | `1h` |
| `-r`, `--report` *KIND* | Status report kind to request: `received`, `forwarded`, `delivered`, `deleted` or `all`. Repeatable. | None |
| `-W`, `--wait` *DUR* | Wait for reports or a reply after sending. | `10s` with `--report`, otherwise none |
| `--do-not-fragment` | Set the "do not fragment" bundle processing control flag. | Off |
| `-p`, `--payload` *TEXT* | Payload text. | An empty payload |
| `-f`, `--file` *PATH* | Read the payload from a file; `-` reads stdin. Conflicts with `--payload`. | -- |
| `--lax-rfc9171` | Relax the RFC 9171 ingress validity checks on received bundles, as for `bp ping`. | Off |
| `-v`, `--verbose`[=*LEVEL*] | Enable verbose output (`trace`, `debug`, `info`, `warn`, `error`). | Off |
| `--cla` *NAME\|PATH* | CLA to use: the built-in `tcpclv4`, or the path to an external CLA binary. Any other value is refused when the command line is parsed. | `tcpclv4` |
| `--cla-args` *ARGS* | Arguments for the external CLA binary. | -- |
| `--grpc-listen` *ADDR* | gRPC listen address for an external CLA's registration. | `[::1]:50051` |
| `--tls-insecure` | Accept self-signed TLS certificates (TCPCLv4 only). | Off |
| `--tls-ca` *DIR* | CA certificate directory for TLS (TCPCLv4 only). | -- |
| `--tls-cert` *FILE*, `--tls-key` *FILE* | Certificate and private key presented for mutual TLS (TCPCLv4 only); as for `bp ping`. | -- |

### Output

The send line names the bundle, then each report as it arrives, timed from
the send:

```
Sent [ipn:1.5 @ 2026-12-04 17:07:44.857 +00:00:00 seq 600498]: 5 bytes from ipn:1.5 to ipn:3.0, lifetime 1h
Waiting up to 10s for status reports...
Received at ipn:2.0 after 3ms (2026-12-04 17:07:44.860 +00:00:00)
Deleted at ipn:2.0 after 4ms (2026-12-04 17:07:44.861 +00:00:00): NoKnownRouteToDestinationFromHere
```

The time in brackets is the elapsed time at this end, from the send to the
report arriving.
The time in parentheses is the reporting node's own status time, by its own
clock, which it includes when the bundle asks for a report; the gap between
two of a node's own times is the delay at that node, where the elapsed times
also carry the round trip.
A reason code is shown against the deletion alone: RFC 9171 Section 6.1.1
carries one reason code for the whole report, and Table 1 lists reasons a
bundle was deleted, so a reception asserted in the same report has not
itself failed.

A wait that expires says so and leaves the exit status at `0`, since the
bundle was accepted and its fate is simply not yet known:

```
No report of delivery or deletion within 10s
```

A bundle delivered to the command, such as an echo service's reply, is
printed with its payload when it is valid UTF-8:

```
Reply from ipn:2.7: 5 bytes [ipn:2.7 @ 2026-12-04 17:07:44.893 +00:00:00 seq 100858]
  hello
```

### Examples

Ask a peer what it does with a bundle it has no route for:

```bash
bp send --via ipn:2.0 -r all -W 30s -p hello ipn:3.0 192.168.1.10:4556
```

Send to an echo service on the peer and print the reply:

```bash
bp send -W 5s -p hello ipn:2.7 192.168.1.10:4556
```

Send a file from a fixed source EID with a two-day lifetime:

```bash
bp send -S ipn:1.5 -l 2d -f payload.bin ipn:2.1 192.168.1.10:4556
```

### Exit Status

| Code | Meaning |
|------|---------|
| `0` | The bundle was sent and no other node reported deleting it. A wait that expires lands here too. |
| `1` | Another node reported deleting the bundle. |
| `2` | The bundle never left this node, or the peer could not be reached. |
| `130` | Ctrl+C arrived before the bundle's fate was known. |

A bundle the embedded BPA drops at the door, or deletes and reports to itself, exits `2` and not `1`: it was never offered to the peer, so it says nothing about what the peer would have done with it. The line on standard error says the bundle never left this node, and names `--via` when no next hop was given.

## bundle

A comprehensive tool for creating, inspecting, and manipulating BPv7
bundles. Supports BPSec signing and encryption operations.

For full documentation, see the
[bundle tool README](https://github.com/ricktaylor/hardy/blob/main/bpv7/tools/README.md).

### Key Commands

| Command | Description |
|---------|-------------|
| `bundle create` | Create a new bundle with payload. |
| `bundle inspect` | Display bundle contents (markdown, JSON, or pretty-printed). |
| `bundle validate` | Verify bundle correctness. |
| `bundle rewrite` | Clean and canonicalise a bundle. |
| `bundle extract` | Extract payload or block data, with optional decryption. |
| `bundle sign` | Sign blocks with BIB-HMAC-SHA2. |
| `bundle verify` | Verify integrity signatures. |
| `bundle encrypt` | Encrypt blocks with BCB AES-GCM. |
| `bundle add-block` | Add extension blocks (hop-count, bundle-age, etc.). |
| `bundle update-block` | Modify block payload, flags, or CRC. |
| `bundle update-primary` | Modify primary block fields. |
| `bundle remove-block` | Remove extension blocks. |
| `bundle remove-integrity` | Remove BIB protection. |
| `bundle remove-encryption` | Decrypt and remove BCB protection. |

### Example Workflow

Create a bundle, sign it, and inspect:

```bash
echo "Hello DTN" | bundle create -s ipn:1.0 -d ipn:2.0 - \
  | bundle sign -k key.jwk - \
  | bundle inspect -
```

## cbor

A tool for inspecting and converting CBOR (Concise Binary Object
Representation) data, including CBOR Diagnostic Notation (CDN) support.

For full documentation, see the
[cbor tool README](https://github.com/ricktaylor/hardy/blob/main/cbor/tools/README.md).

### Key Commands

| Command | Description |
|---------|-------------|
| `cbor inspect` | Display CBOR data in CDN, JSON, or hex format. |
| `cbor compose` | Convert CDN or JSON text to CBOR binary. |

### Example

Inspect a bundle's CBOR structure with embedded CBOR decoding:

```bash
cbor inspect -e bundle.cbor
```
