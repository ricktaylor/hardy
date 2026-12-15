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
| `egress-lane-cap` | Positive integer | `8` | The most forwards one peer keeps in flight at once. A peer's queues drain into the lanes its CLA declares, bounded by this cap: TCPCLv4 declares one lane per `max-outstanding-transfers`, so takes up to the cap, while file-cla, BIBE, and any gRPC CLA that declares no lanes forward one bundle at a time. Each in-flight forward holds its loaded bundle in memory until the CLA answers, so the worst case per peer is this cap times `max-bundle-size` (512 MiB at the defaults). `1` forwards one bundle at a time, in queue order. |
| `delivery-lane-cap` | Positive integer | `8` | The most deliveries one service keeps in flight at once. A service is delivered to one bundle at a time, in queue order, unless it declares more delivery lanes when it registers (over gRPC, `RegisterRequest.lanes`); this cap bounds what it declares. Each in-flight delivery holds its loaded bundle in memory until the service answers, so the worst case per service is this cap times `max-bundle-size` (512 MiB at the defaults). `1` delivers serially to every service. |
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

The gRPC server enables external components (CLAs, services, routing
agents) to connect to the BPA. It only starts if at least one service
is enabled.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `address` | IP:port string | `[::1]:50051` | Listen address for gRPC connections. |
| `services` | List of service names | `[]` | Services to enable. Server does not start if empty. |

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

The echo service answers each request bundle with a response bundle that carries its payload back to the request's source. It is used for network diagnostics with `bp ping` and for verifying end-to-end connectivity between nodes.

To enable the echo service, register it on one or more service
endpoints:

```yaml
built-in-services:
  echo: [7]
```

This registers the echo service on IPN service number 7, the number legacy echo services use by convention; draft-ietf-dtn-echo-service asks IANA for a well-known number in the range 128 to 255, and the service answers at whichever numbers it is registered on. A bundle sent to `ipn:<node>.7` will be reflected back to the source. For example, if this node is `ipn:1.0`, then `bp ping ipn:1.7 <peer>` will reach the echo service. A request whose own source is an echo service endpoint gets no response, as the draft requires.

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

A missing routes file at startup installs no routes. While the file is watched, a change that leaves it missing, unreadable or unparseable is logged as an error beginning `Keeping the installed static routes`, and the installed routes are kept. To withdraw every route the file installed, leave it with no routes: empty, blank, or with every line commented out. That reload logs a warning, `'<file>' contains no routes: withdrew N static routes`. Each load logs `Static routes loaded: N added, M removed, K unchanged`. To replace the file, write the new routes to a temporary file in the same directory and rename it over the original. A file rewritten in place can be read while it is empty or holds only its first lines, and either is a valid file that withdraws the routes it does not yet name.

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

This controls a SHALL-level requirement from RFC 9171 (§4.3.1) that can be relaxed for interoperability with other implementations. It is the BPA's own configuration-gated check, not a registered filter.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `primary-block-integrity` | `true`, `false` | `true` | Require the primary block to be protected by CRC or BIB, on arrival and when forwarding. Set `false` for interop with dtn7-rs and other implementations that omit CRCs. |

## `ipn-legacy-nodes` — IPN Legacy Re-encode

Rewrites 3-element IPN EIDs (RFC 9758) to legacy 2-element format for peers that require the older encoding: a built-in of the BPA's per-hop rewrite, applied to the transmitted wire form only. Only EIDs with a non-default allocator, such as `ipn:977000.100.1`, change: default-allocator EIDs such as `ipn:10.1` are in the 2-element format already.

A bundle whose primary block needs the re-encode, and that carries a BPSec operation covering that block as its target or through its scope, cannot be re-encoded without breaking that operation. RFC 9173's default scope includes the primary block, so this covers an ordinary signed or encrypted bundle with a non-default-allocator EID in its primary block unless its sender's scope leaves the primary out; an encrypted BIB counts whatever its scope, since its ciphertext hides it. Such a bundle is deleted at a matching next hop, not re-routed, with a deletion status report giving "Unexpected security operation" if the bundle requests one and status reports are enabled. A drop here means the system as a whole is misconfigured: a sender protecting such a primary block and a route through a peer that needs the legacy encoding cannot both hold, so either the sender's security policy should leave the primary out of its scope (which cannot help a bundle whose BIB is encrypted), or the route should avoid the legacy peer. RFC 9172 §7.1 notes that this reason code may identify such a misconfiguration of security policy.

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

## `bpsec` — Bundle Security Keys

The keys the BPA verifies and accepts BPSec operations ([RFC 9172](https://datatracker.ietf.org/doc/html/rfc9172)) with, under the RFC 9173 security contexts BIB-HMAC-SHA2 and BCB-AES-GCM, and the bindings that say which security sources each key serves. Without this section the BPA holds no keys: it verifies no BIB and decrypts no BCB, and forwards both intact.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `keys-file` | File path | *(required)* | A JWK Set ([RFC 7517 §5](https://datatracker.ietf.org/doc/html/rfc7517#section-5)) holding the keys. Restrict it to its owner (mode `0600`): a file that group or others can read is logged as a warning. |
| `watch` | `native`, `poll`, `none` | `native` | Monitor the key file for changes and reload automatically: `native` uses OS file events, `poll` checks periodically (works in Docker), `none` disables reloading. |
| `bindings` | List of bindings | `[]` | Which keys serve which security sources, as below. |

Each binding:

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `match` | EID pattern string | *(required)* | Matches the security source of a BIB or BCB. |
| `role` | `verifier`, `acceptor`, `source` | `verifier` | `verifier` releases keys only to verify BIBs, so BCBs are forwarded encrypted; `acceptor` also releases keys to decrypt BCBs, whose targets are rewritten as plaintext and the BCB removed; `source` releases keys only to sign and encrypt, never to verify or decrypt. |
| `service` | `integrity`, `confidentiality` | both | The security service the binding is for: `integrity` for BIBs, `confidentiality` for BCBs. A binding that lists a key-encryption key must name one. |
| `keys` | List of key ids (`kid`) | *(required)* | The keys the binding releases, in the order they are tried. |

For each BIB or BCB, the binding that decides is the most specific one whose `match` matches the operation's security source and whose `service` covers it. A binding that names its `service` comes before an equally specific one that does not, so two bindings of one pattern can hold the keys of each service; among bindings equal in both, the first in the file decides. Its `role` decides whether it releases keys for the operation at all, and if it does, it releases each of its `keys` whose `key_ops` lists the operation, in the order of `keys`. A security context passes over a released key that does not fit the operation and tries the next; under key wrap it also passes over a key-encryption key that does not unwrap the wrapped key, so a binding can hold an old and a new key-encryption key across a key rollover.

The key file says what each key is and what it may be used for; the bindings say which security sources it serves. Each key in the file is a symmetric key (`"kty": "oct"`) with a `kid`, an `alg` ([RFC 7517 §4.4](https://datatracker.ietf.org/doc/html/rfc7517#section-4.4)) naming the one algorithm it is used with, since RFC 9173 §6.2 forbids one key to be used for different algorithms, and a `key_ops` list ([RFC 7517 §4.3](https://datatracker.ietf.org/doc/html/rfc7517#section-4.3)) of the operations it may be used for. The BPA ignores the key's `use`. A key whose `key_ops` lists `wrapKey` or `unwrapKey` is a key-encryption key: it wraps and unwraps the key of a BIB or BCB (AES key wrap, [RFC 3394](https://datatracker.ietf.org/doc/html/rfc3394)), whichever variant the block names.

| `alg` | Key | Operations | Length |
|-------|-----|------------|--------|
| `HS256`, `HS384`, `HS512` | An HMAC key that signs and verifies BIBs directly, with HMAC 256/256, 384/384 or 512/512. | `sign`, `verify` | Any |
| `A128GCM`, `A256GCM` | An AES-GCM key that encrypts and decrypts BCBs directly. | `encrypt`, `decrypt` | 16 or 32 bytes |
| `A128KW`, `A192KW`, `A256KW` | A key-encryption key. | `wrapKey`, `unwrapKey` | 16, 24 or 32 bytes |

The BPA refuses to start on a key file that holds a key that is not symmetric or is empty, a key without `key_ops`, a key without an `alg` or whose `alg` is not one of those above, a key that is not the length its `alg` fixes, a key whose `key_ops` lists an operation its `alg` does not serve, as above, or two keys with the same `kid`; a key without a `kid` is skipped with a warning. An HMAC key may be any length: RFC 9173's own examples (Appendix A) sign with a 16-byte key. It also refuses a binding that lists no keys or names an unknown `kid`; a `verifier` binding for `confidentiality`, since a verifier releases keys only to verify BIBs; a binding that lists a key whose `key_ops` lists none of the operations the binding releases keys for, which are `verify` and `unwrapKey` for a `verifier`, `verify`, `decrypt` and `unwrapKey` for an `acceptor`, and `sign`, `encrypt` and `wrapKey` for a `source`, a binding that names its `service` keeping only the operation of that service and the key wrap; a binding that lists a key-encryption key without naming its `service`; and a key-encryption key bound for `integrity` by one binding and for `confidentiality` by another: RFC 9173 §6.2 forbids a key-encryption key to encrypt keys for different security contexts.

While the file is watched, a change reloads it and logs `Keys reloaded successfully`. A change that fails any of these checks, or that the BPA cannot read or parse, is logged as an error ending `Keeping previous keys.`, and the keys in force are kept. A bundle already being processed keeps the keys it started with. Only the key file is watched: a change to `bindings` takes effect at the next start.

Example, verifying and decrypting what every IPN node protects, except that node 7's BCBs are forwarded encrypted:

```yaml
bpsec:
  keys-file: /etc/hardy/keys.jwks
  bindings:
    - match: "ipn:*.*"
      role: acceptor
      keys: ["fleet-hmac"]
    - match: "ipn:*.*"
      role: acceptor
      service: confidentiality
      keys: ["fleet-kek"]
    - match: "ipn:7.*"
      role: verifier
      keys: ["fleet-hmac"]
```

with the key file:

```json
{
  "keys": [
    { "kid": "fleet-hmac", "kty": "oct", "k": "…", "alg": "HS384", "key_ops": ["verify"] },
    { "kid": "fleet-kek", "kty": "oct", "k": "…", "alg": "A256KW", "key_ops": ["unwrapKey"] }
  ]
}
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
