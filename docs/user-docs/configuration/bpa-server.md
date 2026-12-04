# BPA Server Configuration

Core configuration for `hardy-bpa-server` — the Bundle Processing Agent.

## Configuration File

The BPA server reads configuration from a file in YAML, TOML, or JSON
format (auto-detected from the file extension). The file is located
using the following precedence:

1. `--config <file>` command-line argument
2. `HARDY_BPA_SERVER_CONFIG_FILE` environment variable
3. Default path (see below)

The default configuration file is `hardy-bpa-server.yaml` in a
platform-dependent directory:

| Platform | Default path |
|----------|-------------|
| Linux (with `$HOME`) | `$HOME/.config/hardy-bpa-server/hardy-bpa-server.yaml` (XDG) |
| Linux (no `$HOME`) | `/etc/opt/hardy-bpa-server/hardy-bpa-server.yaml` |
| macOS | `$HOME/Library/Application Support/dtn.Hardy.hardy-bpa-server/hardy-bpa-server.yaml` |
| Windows | `C:\Users\<user>\AppData\Roaming\Hardy\hardy-bpa-server\config\hardy-bpa-server.yaml` |

!!! note
    The default path looks specifically for a `.yaml` file. When using
    `--config` or the environment variable, the file extension determines
    the format — `.yaml`, `.toml`, and `.json` are all supported. All
    examples in this guide use YAML.

The schema is strict: an unknown key anywhere in the file is a startup error naming the known keys, so a key from an earlier release, or a typo, cannot silently leave a default in force. The exceptions are the extension points: `clas` entries of unknown `type` and unknown `policies` types are ignored with a warning, so a config can name extensions this build was not compiled with.

Example:

```bash
hardy-bpa-server --config /etc/hardy/config.yaml
```

## Environment Variable Overrides

Any configuration option can be overridden via environment variables
using the `HARDY_BPA_SERVER_` prefix with underscores replacing hyphens
and dots. For example:

| Config key | Environment variable |
|------------|---------------------|
| `log-level` | `HARDY_BPA_SERVER_LOG_LEVEL` |
| `admin-endpoints` | `HARDY_BPA_SERVER_ADMIN_ENDPOINTS` (the former `HARDY_BPA_SERVER_NODE_IDS` still works via the `node-ids` alias) |

## Top-Level Options

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `admin-endpoints` | String or list of EID strings | Random IPN EID | The node's administrative endpoints, at most one per scheme (`ipn:[A.]B.0` or `dtn://node/`); all other node IDs derive from these. `node-ids` is accepted as an alias. |
| `log-level` | `trace`, `debug`, `info`, `warn`, `error` | `info` | Logging verbosity. Also settable via `--log-level` CLI argument. |
| `status-reports` | `true`, `false` | `false` | Whether to generate and dispatch bundle status reports. See warning below. |
| `processing-pool-size` | Positive integer | 4 &times; CPU cores | Maximum concurrent bundle processing tasks. |
| `poll-channel-depth` | Positive integer | `16` | Depth of the internal channel used for polling for new bundles. |
| `max-bundle-size` | Positive integer | `67108864` (64 MiB) | Maximum size in bytes of a single reassembled bundle, enforced where streamed ingress and origination accumulate segments. Streams exceeding it are rejected. Raise this when peers transfer large ADUs. The default is sized for the current in-memory accumulation and will be revisited when storage spooling lands; treat it as a custody-admission bound, not a protocol limit. |
| `service-priority` | Non-negative integer | `1` | Routing priority for service registration routes. See [Route Selection Order](#route-selection-order) for how priority interacts with pattern specificity. |

!!! warning
    RFC 9171 §5.1: *"the requesting of status reports for large numbers
    of bundles could result in an unacceptable increase in the bundle
    traffic in the network. For this reason, the generation of status
    reports MUST be disabled by default and enabled only when the risk
    of excessive network traffic is deemed acceptable."*

Example (single EID):

```yaml
admin-endpoints: "ipn:1.0"
```

Example (multiple EIDs across both schemes):

```yaml
admin-endpoints:
  - "ipn:1.0"
  - "dtn://my-node/"
```

## `grpc` — Management Interface

The gRPC server enables external components (CLAs, services, applications, routing agents) to connect to the BPA. An absent `grpc` section runs no gRPC server; a present section must enable at least one service, or parsing fails.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `address` | IP:port string | `[::1]:50051` | Listen address for gRPC connections; the port is claimed at startup, so a conflict is a startup error. |
| `services` | A list drawn from `cla`, `service`, `application`, `routing`. `service` components exchange whole BPv7 bundles; `application` components exchange payloads (ADUs) | - | Required; list at least one, with no repeats, or parsing fails. A misspelled name is a parse error listing the known ones. |
| `drain-timeout` | duration string, e.g. `5s`, `1m 30s`, `PT30S`; `0s` cuts open connections immediately | `5s` | How long a graceful shutdown waits for open gRPC connections to drain before abandoning them (a client holding an unread response stream can otherwise stall shutdown indefinitely). |

Example (standalone deployment):

```yaml
grpc:
  address: "[::1]:50051"
  services: ["application", "service"]
```

Example (distributed deployment with external CLAs and routing agents):

```yaml
grpc:
  address: "[::]:50051"
  services: ["application", "cla", "service", "routing"]
```

### `grpc.limits` — Stall Defences

Every gRPC service registration is a long-lived session, and the BPA offers a component its deliveries or forwardings one at a time. A component that stops answering therefore blocks a queue rather than a single bundle, and it costs nothing to do so, so each session is bounded. A session that exceeds a bound is closed, its calls in flight end with `DEADLINE_EXCEEDED`, and any bundle it was holding is kept by the BPA and offered again later. These bounds sit above the transport deliberately: a client that answers HTTP/2 keepalive pings while refusing to read or write is invisible to keepalive.

The whole `limits` section is optional, and so is every key in it. Raise the durations on long-RTT links.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `handshake` | duration string; must not be zero | `10s` | How long a new call may take to send its first message: the registration that opens a session, or the metadata that opens a streaming data call. Only that call fails, because no session has been named yet. |
| `idle` | duration string; must not be zero | `30s` | How long a live session may leave any single wait unanswered: the next chunk of an inbound transfer, room for the next chunk of an outbound one, the acknowledgement after the last chunk, or room on the session stream for the next event. A convergence layer whose transmission may take longer than this must accept the transfer and report its outcome afterwards rather than hold the result. |
| `claim` | duration string; must not be zero | `30s` | How long an announced delivery or forwarding waits for the call that collects it. |
| `grace` | duration string; must not be zero | `30s` | How long a transfer runs before `min-rate` starts to apply. Unused when `min-rate` is `0`. |
| `min-rate` | bytes per second; `0` disables the rate floor | `1024` | The rate a transfer must sustain once its grace is spent. Time is earned only by moving bytes, so a client sending one byte at a time cannot hold a transfer open by resetting `idle`. The rule can only tighten a deadline, never extend one past `idle`. |
| `max-sessions` | positive integer | `64` | Live sessions per service. A registration that finds no free slot is refused with `RESOURCE_EXHAUSTED` before it registers anything, and a slot is held for the life of its session. A stalled application or service session holds at most 17 MiB of chunk buffers (four inbound transfers of one 2 MiB message and one 1 MiB chunk each, plus one collection of five 1 MiB chunks), so this cap times that footprint is the memory such a service can have committed to clients that stopped answering. A CLA session holds at most 32 MiB, because the BPA forwards to it on up to four peer queues at once. |

A zero duration is refused at parse time, because it disables the protection rather than relaxing it: a zero `handshake` refuses every registration, a zero `idle` or `claim` closes every session at its first quiet moment, and a zero `grace` puts the rate deadline in the past before a single byte has moved.

```yaml
grpc:
  address: "[::]:50051"
  services: ["application", "cla", "service", "routing"]
  limits:
    idle: "2m"
    claim: "2m"
    min-rate: 0
    max-sessions: 16
```

Available service names:

| Service | Purpose |
|---------|---------|
| `application` | High-level send/receive API for applications |
| `service` | Low-level raw bundle API |
| `cla` | Convergence Layer Adapter registration |
| `routing` | Routing agent registration (for external agents like TVR) |

!!! tip
    For standalone deployments with inline CLAs, you may only need
    `application` and `service`. Enable `cla` and `routing` when running
    separate CLA or routing agent containers.

## `built-in-services` — Application Services

Built-in services are configured as key-value pairs. Each key is a
service name; the value is a list of service identifiers to register on.
Integers are IPN service numbers, strings are DTN service names. Omit a
key entirely to disable that service.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `echo` | List of integers and/or strings | *(disabled)* | Echo service endpoints. `[7]` registers on IPN service 7 only; `[7, "echo"]` also registers on DTN service `echo`. |

### Echo Service

The echo service reflects incoming bundles back to the sender with the
payload unchanged. It is used for network diagnostics with `bp ping`
and for verifying end-to-end connectivity between nodes.

To enable the echo service, register it on one or more service
endpoints:

```yaml
built-in-services:
  echo: [7]
```

This registers the echo service on IPN service number 7, which is the
conventional endpoint for echo. A bundle sent to `ipn:<node>.7` will
be reflected back to the source. For example, if this node is
`ipn:1.0`, then `bp ping ipn:1.7 <peer>` will reach the echo service.

To also register on a DTN service name:

```yaml
built-in-services:
  echo: [7, "echo"]
```

This allows both `ipn:<node>.7` and `dtn://<node>/echo` to reach the
service.

## `static-routes` — File-Based Routing

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `routes-file` | File path | *(none)* | Path to the static routes file. |
| `watch` | `native`, `poll`, `none` | `native` | Monitor the file for changes and reload automatically: `native` uses OS file events, `poll` checks periodically (works in Docker), `none` disables reloading. |
| `priority` | Non-negative integer | `100` | Default priority for routes from this file. Lower values are preferred; `10` takes precedence over `100`. |
| `protocol-id` | String | `static_routes` | Protocol identifier used when registering routes with the RIB. |

### Route File Format

The routes file is line-oriented, one route per line. Lines starting
with `#` are comments. Blank lines are ignored.

```
<eid-pattern> via <next-hop-eid> [priority <n>]
<eid-pattern> drop [<reason-code>]
<eid-pattern> reflect [priority <n>]
```

| Action | Description |
|--------|-------------|
| `via <eid>` | Forward bundles to the next-hop EID for recursive route lookup. |
| `drop [<reason>]` | Discard bundles, optionally with a BPv7 status report reason code. |
| `reflect` | Return bundles to the previous hop. Useful for diagnostics. |

Examples:

```
# Forward all traffic for node 2 via its admin endpoint
ipn:2.*.* via ipn:2.1.0

# Drop traffic to node 9 (maintenance window)
ipn:9.*.* drop

# Forward with explicit priority
ipn:3.*.* via ipn:3.1.0 priority 10

# Reflect all DTN-scheme traffic (diagnostic)
dtn://**/** reflect priority 1200
```

A full example is available at
[`examples/static_routes`](https://github.com/ricktaylor/hardy/blob/main/bpa-server/examples/static_routes).

### Time-Variant Routing (TVR)

For scheduled contact windows (satellite passes, maintenance windows,
recurring links), TVR runs as a separate process and connects to the
BPA as a routing agent via gRPC — ensure `routing` is included in
`grpc.services`.

See the [TVR configuration reference](tvr.md) for configuration,
contact plan format, gRPC service, and hot-reload.

## Route Selection Order

The RIB evaluates routes using a three-level ordering:

1. **Priority** (lower values checked first). Admin endpoints and CLA
   peers are at priority 0, services default to 1 (configurable via
   `service-priority`), static routes default to 100.

2. **Pattern specificity** (most specific first within a priority).
   Exact EIDs score highest, then narrow wildcards, then broad
   catch-alls. For example, `ipn:1.2.3` is checked before `ipn:1.2.*`,
   which is checked before `ipn:*.*.*`.

3. **Action precedence** (within a single pattern). When multiple
   actions exist under the same pattern, precedence is:
   Drop > Local service > Forward > Reflect > Via.

Once a pattern matches and yields any result, no further patterns are
consulted. Multiple `via` or forward entries under the **same pattern**
accumulate as equal-cost next hops for ECMP selection. Entries from
different patterns — even at the same priority — are not combined.

### Unregistered Services and Default-to-Wait

When no route matches, the bundle waits for a future route to appear.
This applies to both forwarding destinations and local services — a
bundle addressed to an unregistered service number will wait until that
service registers.

Operators who want to reject bundles for specific service ranges
(rather than waiting indefinitely) must configure an explicit `drop`
rule at a priority that will be checked before the service route. For
example, to drop all unregistered services on this node:

```
ipn:!.* drop priority 2
```

The `!` matches the local node's IPN node number. This works because
the `drop` rule at priority 2 is checked after registered services
(priority 1 by default), but matches any service EID that no
registered service has claimed.

## `rfc9171-validity` — RFC 9171 Validity Checks

These control SHOULD-level requirements from RFC 9171 that can be
relaxed for interoperability with other implementations. They are the
BPA's own configuration-gated checks, not registered filters.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `primary-block-integrity` | `true`, `false` | `true` | Require the primary block to be protected by CRC or BIB. Set `false` for interop with dtn7-rs and other implementations that omit CRCs. |
| `bundle-age-required` | `true`, `false` | `true` | Require a Bundle Age block when creation timestamp is zero. Set `false` for peers without a clock that omit Bundle Age. |

## `ipn-legacy-nodes` — IPN Legacy Re-encode

Rewrites 3-element IPN EIDs (RFC 9758) to legacy 2-element format for peers that require the older encoding: a built-in of the BPA's per-hop rewrite, applied to the transmitted wire form only.

A bundle carrying a BPSec operation that covers the primary block, as its target or through its scope, cannot be re-encoded without breaking that operation. RFC 9173's default scope includes the primary block, so this covers an ordinary signed or encrypted bundle unless its sender's scope leaves the primary out; an encrypted BIB counts whatever its scope, since its ciphertext hides it. Such a bundle is deleted at a matching next hop, not re-routed, with a deletion status report giving "Unexpected security operation" if the bundle requests one and status reports are enabled. A drop here means the system as a whole is misconfigured: a sender protecting the primary block and a route through a peer that needs the legacy encoding cannot both hold, so either the sender's security policy should leave the primary out of its scope (which cannot help a bundle whose BIB is encrypted), or the route should avoid the legacy peer. RFC 9172 §7.1 notes that this reason code may identify such a misconfiguration of security policy. Separately, a Previous Node or Bundle Age block that this node must update but cannot, because it is encrypted beside an encrypted BIB that may cover it, holds the bundle in `Waiting` until it expires.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `ipn-legacy-nodes` | List of EID pattern strings | `[]` | Patterns matching nodes that require legacy 2-element IPN encoding. |

Example showing the supported pattern types:

```yaml
ipn-legacy-nodes:
  - "ipn:10.*"           # All endpoints on node 10
  - "ipn:20.0"           # Node 20's admin endpoint
  - "ipn:[100-199].*"    # Nodes 100-199 (range pattern)
```

## Private Key Files

Two keys name private-key files: `bpsec.keys-file`, the JWK Set (RFC 7517) holding the BPSec symmetric keys, and `tls.identity.key-file` in a `tcpclv4` CLA entry (see [Convergence Layers](convergence-layers.md)). On Unix, each must be owner-only, mode `0600` or `0400`: a file readable by group or other is refused when the configuration parses, naming the file and its mode, and a `bpsec.keys-file` replaced while `bpsec.watch` is enabled is held to the same rule on reload (a loosened file is refused and the previously loaded keys are kept). A path that does not exist yet passes the check; its absence surfaces when the file is opened.

Kubernetes and Docker mount secrets as mode `0644` by default, which this check refuses. Set `defaultMode: 0400` on the secret volume (Kubernetes) or `mode: 0400` on the secret (Docker Compose) for the files these keys name, and run the container as the user that owns them.

```yaml
volumes:
  - name: bpsec-keys
    secret:
      secretName: hardy-bpsec-keys
      defaultMode: 0400
```

## Complete Example

A production-ready configuration. Its PostgreSQL metadata and S3 bundle backends are not in a default build: build `hardy-bpa-server` with the `postgres-storage` and `s3-storage` features to load it.

```yaml
log-level: info
node-ids:
  - "ipn:42.0"
  - "dtn://ground-station-1/"

grpc:
  address: "[::]:50051"
  services: ["application", "cla", "service", "routing"]

storage:
  lru-capacity: 4096
  max-cached-bundle-size: 65536
  metadata:
    type: postgres
    database-url: "postgresql://hardy:secret@db.internal/hardy"
  bundle:
    type: s3
    bucket: hardy-bundles
    region: eu-west-1

built-in-services:
  echo: [7]

static-routes:
  routes-file: "/etc/hardy/routes"
  watch: native
  priority: 100

clas:
  - name: uplink
    type: tcpclv4
    listeners: ["[::]:4556"]
```

See also:

- [**Storage Backends**](storage.md) -- metadata and bundle storage options
- [**Convergence Layers**](convergence-layers.md) -- TCPCLv4 and TLS configuration
