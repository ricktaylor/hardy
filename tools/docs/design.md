# hardy-tools Design

Command-line diagnostic and testing tools for Bundle Protocol networks.

## Design Goals

- **Self-contained operation.** Operate independently without requiring a full BPA deployment. Every subcommand embeds minimal BPA functionality with no persistent storage, enabling quick tests without infrastructure setup.

- **Exercising a peer's forwarding.** Originate one bundle, route it through a peer node, and observe its fate, so that an operator or an interoperability partner can test the peer's routing and convergence layers rather than only its echo service. `bp send` is that tool.

- **Network diagnostics.** Measure round-trip times and verify end-to-end connectivity for troubleshooting. Provides IP ping-style statistics (min/avg/max/stddev RTT and packet loss percentage) that network operators expect.

- **Path visibility.** When status reports are available, display the bundle's path through the network with timing at each hop. This reveals store-and-forward delays and helps identify where bundles are being dropped.

- **Round-trip integrity by default.** Each reflected payload is compared byte-for-byte against what was sent, detecting corruption in transit. This needs no key management and works against any conformant echo, which is not required to reflect BPSec blocks.

- **Interoperability.** Compatible with any "dumb reflector" echo service that preserves payloads unchanged. No special protocol or coordination required with the echo endpoint.

## Architecture Overview

Every subcommand embeds a minimal BPA and a TCPCLv4 CLA:

```mermaid
graph TD
    subgraph bp["bp ping / bp send"]
        subgraph bpa["hardy-bpa (no storage)"]
            ping["PingService (Service trait)"]
            send["Application (Application trait)"]
            tcpclv4["hardy-tcpclv4 (direct TCP connection)"]
        end
    end
    tcpclv4 -- "TCPCLv4" --> peer["peer node"]
```

This architecture enables testing without deploying a full BPA server. The BPA has no storage backend - bundles exist only transiently during the operation.

## Key Design Decisions

### Embedded BPA Rather Than Client

`bp` embeds a full BPA in each subcommand rather than acting as a client to an external one. This avoids deployment complexity - users can test connectivity without configuring a server. The BPA handles all bundle processing, routing, and CLA integration internally.

An alternative would be to connect to a running BPA via an API — for `bp send`, registering as an application over the gRPC application API — but this would require:

- A running BPA instance
- An administrative interface to inject test bundles
- Coordination between the client and server for statistics

The embedded approach trades code reuse for operational simplicity. It needs nothing configured on the peer beyond the convergence layer any peer already exposes, and it is the same command whether the peer is `hardy-bpa-server`, another implementation, or a node reached through an external CLA binary.

The embedded BPA has no store, so neither subcommand can hold a bundle until a route appears: anything unroutable is dropped at the originate door by a catch-all route with reason 6.

### `bp send`

`bp send` exists for the case `bp ping` cannot cover: a bundle that must pass through a peer's routing and convergence layers, with no echo service at the far end to answer it.

The `Application` trait rather than `Service` is the right level here. The BPA parses administrative records itself and hands the application typed status notifications, and `bp send` needs nothing from a bundle beyond those and a delivered payload.

The payload is read before the runtime is built. `--payload` carries text from the command line, `--file` a path, and `--file -` standard input; both doors are blocking reads, and standard input waits on whoever is writing it, so reading the payload first keeps a runtime, a BPA and a connection to the peer from being held open while an operator has not finished typing.

The command ends on the first event that decides the bundle's fate: a delivery or deletion report for the bundle it sent, or any bundle delivered to its source endpoint, which is what an echo service sends back. Nothing correlates that bundle with the one sent — the payload is the operator's and an echo is not required to reflect anything identifying — so a bundle that arrives at the source endpoint for some other reason ends the wait too. Reception and forwarding reports are printed but do not end the wait, since more are expected.

The exit status answers the question the command is run to ask, which is what the network did with the bundle:

| Status | Meaning |
| :--- | :--- |
| `0` | The bundle was sent, and no node other than this one reported deleting it. A wait that expires lands here too: the bundle was accepted and its fate is simply not yet known. |
| `1` | Another node reported deleting the bundle, so a script reads "no known route at a hop" without parsing the output. |
| `2` | The bundle never left this node, or the peer could not be reached. |
| `130` | Ctrl+C arrived before the bundle's fate was known. |

The distinction between `1` and `2` is what makes the status worth reading. A bundle this command's own BPA drops at the door, or deletes and reports to itself, has not been offered to the peer at all, so it says nothing about what the peer would have done with it — reporting that as `1` would let a peer-forwarding check pass without the bundle ever reaching the wire. Both cases therefore exit `2` and say on standard error that the bundle never left this node.

Each report line carries two times and at most one reason code. The elapsed time is measured at this end, from the send to the report arriving, so it needs no clock agreement with the reporting node; the node's own status time is printed beside it as the node gave it, since RFC 9171 does not require two nodes to agree on the time, and the gap between two of a node's own times is the delay at that node rather than the round trip. The reason code is shown against a deletion alone: Section 6.1.1 carries one reason code for the whole report and Table 1 lists reasons a bundle was deleted, so a reception asserted in the same report as a deletion would otherwise read as having failed for the deletion's reason.

A report can reach the application before the send that produced the bundle has returned its id, which a delivery by the embedded BPA itself does almost every time. The record of the sent bundle is therefore locked for the whole send, so a notification handler matching a report against it waits until the id is there rather than discarding the report as another bundle's. The match is on the subject's source and creation timestamp alone: RFC 9171 Section 6.1.1 identifies a fragment's subject by those plus the fragment's offset and length, so a hop that fragments the bundle reports an id the sent one does not equal.

### Routing Beyond the Peer

The peer a subcommand dials is reachable through the adjacency its CLA registers on connection, and nothing else is. A destination that is not the peer's own node is therefore routed explicitly: `--via` names the next hop, and the static route it installs resolves through that adjacency. Without `--via` the destination is routed to its own node, which is what a peer that is itself the destination needs.

Only the forward direction is arranged this way. Beyond the first hop, a reply or a status report has to find its way back to the node id the command runs as, which is the network's business and not this command's: a multi-hop run gives `-S` a node id the network already routes back through the peer.

The alternative — discovering a route rather than being told one — would mean running a routing agent against a network the command has just joined for one bundle, and would make the common one-hop case wait for something to converge. A static route named on the command line is what a diagnostic tool can honestly offer.

### Arguments Parsed Into What the BPA Is Given

The command line is parsed into the types the embedded BPA is handed, rather than into strings checked later: `-S` into a source carrying both the node id the BPA runs as and the service the command registers on, the destination and `--via` into an endpoint and a node id a route can be built from, and `--cla` and the peer address together into a transport — either the built-in adapter with the address it dials, or the path of an external binary that dials its own peers. An EID naming no node, a source naming a node's administrative endpoint rather than a service, an unknown built-in CLA name, a built-in adapter with no peer address, and a peer address given to an external CLA that has no use for one are all refused before a BPA is built, a runtime is started or a child process is spawned. Nothing downstream re-checks them, so there is no state in which a command is running with an argument that cannot be used, and no code that has to answer for a built-in CLA with no address to dial. Each refusal is a variant of the argument type's own parse error, so the message a reader sees is written beside the rule that produced it.

The peer address lives with `--cla` in the shared node options rather than beside each subcommand's destination, so the pair that decides the transport is read in one place and `transport()` is total over it: two of the four combinations are a transport and two are a message. Clap cannot express the rule — `required_if_eq` does not fire for a value that came from a `default_value`, and a matched `required_unless_present` overrides it — so clap is left with the common case, a missing peer with no `--cla` at all, and the type settles the rest.

The rejected alternative is the usual one: accept strings, build the BPA, and report the problem when the value is first used. That is how the peer address and the CLA name were handled before, and it cost a started BPA and a connection attempt to learn that an argument was unusable. It also hid a subtler case — a source that named no service was registered dynamically, but the bundle was still sourced at the administrative endpoint the operator gave, so replies and reports went to an endpoint the command was not listening on. A type that cannot hold that value removes the state rather than papering over it.

Two further states are removed the same way. `--report all` is resolved into the four flags it names while the arguments are read, so the kinds a bundle requests are four booleans rather than a list a reader has to re-interpret, and no caller can ask whether a bundle requested "all". And the BPA, its convergence layer and the destination route are built in one step, so there is no BPA started but not yet connected, and the command either holds a node that can send or has already failed.

### Service Trait for Raw Bundle Access

The ping service implements `Service` rather than `Application`. The `Application` trait provides a higher-level ADU (Application Data Unit) interface, but ping needs raw bundle access for:

- Payload extraction and byte-for-byte round-trip comparison
- Administrative-record (status report) parsing
- Full control over bundle structure and flags

### Local RTT Calculation

RTT is calculated using locally stored timestamps, not payload timestamps:

```
RTT = receive_time - sent_times[sequence_number]
```

This approach requires no clock synchronization between nodes and avoids serialization overhead in measurements. The alternative of embedding timestamps in the payload would require synchronized clocks and add parsing overhead to the critical measurement path.

### Round-Trip Integrity

The client retains the payload it sent for each sequence number and compares it byte-for-byte against the payload reflected by the echo. Any mismatch is counted as a corrupted response. This needs no BPSec, no per-bundle key, and no clock synchronization, and it works against any echo that reflects the payload unchanged — as the echo-service draft (`draft-taylor-dtn-echo-service`) requires. The draft does not require an echo to reflect BPSec blocks, so a BIB-based check would fail against conformant foreign echoes; local comparison does not.

The `--no-payload-crc` option is orthogonal: it disables the CRC on the payload block (keeping it on the primary block) to work around DTNME, which rejects bundles on payload-CRC validation failure despite not validating the CRC itself.

### Status Report Path Tracking

When status reports are enabled on the network, the ping tool collects them to build a picture of the bundle's path. Each status report type provides different information:

- **Received**: The node received the bundle
- **Forwarded**: The node passed the bundle to the next hop
- **Delivered**: The bundle reached its destination
- **Deleted**: The bundle was dropped (with reason code)

The time gap between "received" and "forwarded" at a node reveals store-and-forward delay, which is valuable in DTN networks where bundles may be held for extended periods waiting for contact opportunities.

On successful reply, the path is displayed with all status times:

```
path: ipn:3.0 (rcv 230ms, fwd 234ms) -> ipn:4.0 (rcv 450ms, fwd 456ms) -> ipn:2.7 (dlv 567ms)
```

For lost bundles (no reply received), the summary shows the last known location based on status reports received. This helps diagnose where bundles are being dropped or delayed. Note that status reporting is off by default on most BPA implementations, so this information may not always be available.

The summary also counts, per status assertion, the pings that a remote node reported, each ping once however many reports repeat it:

```
pings reported by remote nodes: 5 received, 0 forwarded, 5 delivered, 0 deleted
```

A delivered count equal to the pings sent means the destination reported the delivery of every ping; the interop suite checks this (IOP-07). A report can arrive after the reply it accompanies, and with `--count` the session ends once every ping is replied to, so such a report would be missed. `--wait-for-delivery-reports` makes a ping count as answered only once both its reply and its delivery report have arrived, still bounded by `--wait`.

### Dumb Echo, Smart Client

Per the Bundle Protocol ping design principles, all intelligence belongs in the client:

- The echo service is a simple reflector that preserves payloads unchanged
- RTT calculation, statistics, and validation are client-side
- Session disambiguation uses unique endpoint IDs (not payload fields)

This design enables interoperability with any conformant echo service without coordination.

### Bundle Lifetime Calculation

Bundle lifetime is calculated from session parameters rather than using a fixed default. For finite ping sessions (`-c N`), the lifetime covers the entire session plus wait time. For infinite sessions, the timeout or a reasonable default (5 minutes) is used.

A 1-day default lifetime would cause bundles to persist in the network long after the ping session ended, wasting network resources and potentially causing confusion with status reports.

## Integration

### With hardy-bpa

The tool instantiates a `Bpa` with minimal configuration and no storage backend. Two routes are added: a catch-all that drops anything unroutable with reason 6, since there is no store to hold it in, and one for the destination through its next hop. `bp ping` requests status reports on every ping, since the path it prints is built from them; `bp send` requests only the kinds `--report` names, and none at all by default. Either way the receiver decides whether to generate them.

### With hardy-tcpclv4

TCPCLv4 is embedded for direct peer connection. The tool establishes a single connection to the specified peer address, sends ping bundles, and receives responses. TLS is supported via `--tls-insecure` and `--tls-ca` options, and mutual TLS by presenting `--tls-cert` and `--tls-key` to a peer that requests client authentication.

### With hardy-proto

An external CLA binary, named by `--cla` as a path, registers with the embedded BPA over gRPC: the command serves the CLA service on `--grpc-listen` and spawns the binary as a child process. The built-in TCPCLv4 CLA needs none of this.

### With hardy-bpv7

Uses the `Service` trait for raw bundle access: payload extraction, administrative-record (status report) parsing, and round-trip payload comparison. Bundle construction via `builder::Builder` with optional HopCount extension blocks.

## Standards Compliance

The echo-service draft (`draft-ietf-dtn-echo-service`) defines no payload wire format — the echo reflects the payload unchanged and never parses it. The structure below is the client's own internal format, carried only so responses can be matched to requests and to pad for MTU probing:

```cbor
[
  <sequence>,     // uint: Monotonically increasing counter
  <options>       // map: Optional fields (padding for MTU testing)
]
```

This format is compact (3 bytes minimum), self-describing, and extensible for future options.

The HopCount extension block (`--ttl` option) follows RFC 9171 Section 4.3, providing functionality analogous to IP TTL for limiting bundle propagation.

## Echo Service Interoperability

The ping tool works with any "dumb reflector" echo service that preserves payloads unchanged:

| Echo Service | Compatible | Notes |
|--------------|------------|-------|
| Hardy `echo-service` | Yes | Reference implementation |
| HDTN echo | Yes | Validated interoperability |
| dtn7-rs `dtnecho2` | Yes | Verified reflector |
| uD3TN `aap_echo` | Yes | Verified reflector |
| ION `bpecho` | **Partial** | Returns fixed response; breaks payload verification |
