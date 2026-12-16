# Convergence Layers

Convergence Layer Adapters (CLAs) handle the transport of bundles
between DTN nodes over underlying network protocols.

## `clas` — CLA Instances

CLAs are defined as a list in the BPA server configuration. Each entry
defines one CLA instance.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `name` | String | *Required* | Unique name for this CLA instance. Used in logging and metrics. |
| `type` | `tcpclv4`, `file` | *Required* | CLA type to configure. |

Multiple CLA instances can be defined (e.g. separate uplink and
downlink interfaces):

```yaml
clas:
  - name: uplink
    type: tcpclv4
    listeners: ["[::]:4556"]

  - name: downlink
    type: tcpclv4
    listeners: ["[::]:4557"]
```

## TCPCLv4

The TCP Convergence Layer Protocol Version 4
([RFC 9174](https://datatracker.ietf.org/doc/html/rfc9174)) provides
reliable bundle transfer over TCP connections.

The schema is strict: an unknown key in a TCPCLv4 section (including its `tls` block) is a startup error naming the known keys, so the removed `address` key of earlier releases, or a typo, cannot silently leave a default in force. Use `listeners` in place of `address`.

### Connection Options

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `listeners` | List of IP:port strings | `["[::]:4556"]` | The listening addresses, one entry per listener. Use `["[::]:4556"]` for all interfaces or `["127.0.0.1:4556"]` for localhost only; absent defaults to the IANA-registered `[::]:4556`, and an empty list (`[]`) disables listening for a dial-only node. |
| `segment-mru` | Positive integer (bytes) | `16384` | Maximum Receive Unit for a single TCP segment payload. Increase to `65536` for high-bandwidth links. Zero is a startup error. |
| `transfer-mru` | Positive integer (bytes) | `1073741824` (1 GiB) | Maximum bundle size that can be received. Zero is a startup error. |
| `max-idle-connections` | Non-negative integer | `6` | Soft cap on the sessions pooled per peer socket address (IP address and port), active plus idle. A busy pool below it dials another session, but only to an address this node has dialled; a session that finishes a transfer above it is closed. `0` closes every session after one transfer and dials without limit. |
| `max-outstanding-transfers` | Positive integer | `16` | Maximum transfers accepted but not yet resolved with an outcome, per peer. Bounds the bundles held in memory by in-flight and queued transfers to each peer; when reached, further forwards to that peer are held unanswered, which is the flow control back to the BPA. Zero is a configuration error. |
| `max-accepted-connections` | Positive integer | `256` | Hard cap on the connections accepted from peers at once, across every listener, counted from the accept until the session ends. At the limit a listener holds one further connection and stops accepting, so the rest wait in the kernel backlog rather than each holding a task, a socket and a reassembly buffer. Connections this node dials are not counted; they fall under `max-idle-connections`. Zero is a startup error. |
| `connection-rate-limit` | Positive integer (per second) | `64` | Maximum incoming connections accepted per second; the listener delays accepts beyond this rate. Zero is a startup error. |

### Session Parameters

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `contact-timeout` | `1` to `60` (seconds) | `15` | One deadline for the whole contact procedure with a peer: the CONTACT header, the TLS handshake and SESS_INIT share it, so a peer that stalls cannot renew it a step at a time. Increase to `30` for high-latency links. RFC 9174 caps the recommendation at 60 seconds; values outside the range are a startup error. |
| `keepalive-interval` | Non-negative integer (seconds) | `60` | Interval for keepalive signals on idle connections. `0` disables; `null` is not accepted. Use `120` for satellite links. |

### Which Sessions Carry Traffic

A TCPCLv4 entity forwards to a peer node over the sessions it dialled whenever it holds one. A session the peer opened then carries no outbound bundles, although it still delivers everything the peer sends. This is expected, not a fault: the BPA is shown only the dialled sessions for that node, and the peer's session takes over if the dialled ones go.

Throughput can differ by direction. A pool of sessions this node dialled grows to `max-idle-connections`, while a session the peer opened carries one transfer at a time. A node that cannot dial its peer, through configuration or a firewall, sends to it only over the peer's sessions, so it sends more slowly than a peer that dials.

The TCPCLv4 CLA embedded in `bpa-server` never dials, so it sends only over the sessions its peers open. The standalone `tcpclv4-server` redials each of its `peers` whenever no session to it remains, at most once every 5 seconds, with no backoff.

### `tls` — TLS Configuration

When a `tls` block is present on a CLA entry, TLS is offered to peers; a
trust anchor must be configured inside the block. With `required: true`,
sessions that do not negotiate TLS are refused.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `required` | `true`, `false` | `false` | Refuse sessions that do not negotiate TLS (RFC 9174 "Contact Failure"). |
| `ca-certs` | Directory path | *(see below)* | Directory of PEM CA certificates used to verify peers' certificates: the standing trust anchor for normal operation. |
| `insecure-skip-verify` | `true`, `false` | `false` | Accept any peer certificate without validation. **Testing only; must not be used in production.** Overrides `ca-certs` when both are set: a startup warning names both keys, and the ignored certificates are never loaded, so a debug session is one line to flip. |
| `identity.cert-file` | File path | *(optional)* | The node's certificate, in PEM format. Presented to dialers when accepting TLS connections, and to dialed peers as the client certificate when one is requested (mutual TLS). |
| `identity.key-file` | File path | *(optional)* | Private key matching `identity.cert-file`, in PEM format (PKCS#8, PKCS#1, or SEC1). The pre-rename key `private-key-file` is still accepted as an alias. |
| `client-auth` | `off`, `optional`, `required` | `off` | Mutual TLS for incoming connections. `required` refuses dialers without a certificate chaining to `ca-certs`; `optional` verifies a certificate when one is presented but accepts dialers without one (useful while migrating a fleet); `off` never requests one. Requires `identity` and `ca-certs`. |
| `node-id-auth` | `off`, `optional`, `required` | `off` | Check the node ID in a peer's SESS_INIT against the NODE-ID subject alternative names in its certificate (RFC 9174 Section 4.4.4.3), on both sides of a session; a refused session ends with Contact Failure. `optional` ends a session whose certificate names another node, or holds a NODE-ID that is not an IA5String or does not parse, and admits a peer with no NODE-ID; `required` also ends a session with no NODE-ID to check, including one without TLS. Requires `ca-certs`. Under `required`, listeners also need `client-auth`, since a dialer without a certificate has no NODE-ID: listeners with `client-auth: off` are a startup error, while a dial-only node may use it. |
| `crls` | Directory path | *(unset)* | Directory of CRL files (PEM or DER) that peers' certificates are checked against, on both sides of a session (RFC 9174 Section 4.4.4.1): the dialer checks the listener's certificate, and a listener under `client-auth` the dialer's. Files that hold no CRL are skipped; a CRL that does not parse, or a directory without one, is a startup error. Of several CRLs from one CA (and one issuing distribution point), only the one with the greatest CRL number, or the latest thisUpdate where a CRL has no number, is used, and each superseded one is logged as a warning; two different CRLs that neither supersedes are a startup error. Requires `ca-certs`. Unset, no certificate is checked for revocation. The CRLs are read at startup, and again when the directory changes (see `watch-crls`). |
| `revocation-depth` | `chain`, `end-entity` | `chain` | Which certificates of a peer's path are checked against `crls`. `chain` checks every certificate but the trust anchor, so a revoked issuing CA fails every certificate it issued; `end-entity` checks only the peer's own. |
| `unknown-revocation-status` | `deny`, `allow` | `deny` | What a certificate whose issuer has no CRL in `crls` counts as: `deny` fails it, so a missing CRL is a configuration error; `allow` treats it as not revoked. |
| `enforce-crl-expiry` | `true`, `false` | `false` | Fail a certificate checked against a CRL past its nextUpdate time. Off by default, so a node that has been out of contact, and holds CRLs past their nextUpdate, can still reach its peers. |
| `watch-crls` | `native`, `poll`, `none` | `native` | Monitor `crls` for changes and reload it, so a new CRL applies to the next handshake without a restart: `native` uses OS file events, `poll` checks every two seconds (works in Docker), `none` reads the CRLs only at startup. A reload that fails for any reason a startup would is logged as an error beginning `CRLs not reloaded`, and the previous CRLs stay in use. A session already up whose peer the new CRLs revoke ends with SESS_TERM, logged as a warning `Session ended: the peer's certificate is revoked`. To replace a CRL, write it to a temporary file beside the directory, on the same filesystem, and rename it into place, so no reload reads it half-written. |
| `server-name` | Hostname string | *(optional)* | Expected server name for SNI verification, presented when dialing. |

A trust anchor is mandatory: `ca-certs`, or `insecure-skip-verify` for
testing. The `identity` object holds the certificate and key as a pair
(a lone half is a configuration error); listeners offer TLS only when an
identity is configured, and dialing needs no identity unless the peer
enforces mutual TLS.

Example:

```yaml
clas:
  - name: secure-link
    type: tcpclv4
    tls:
      required: true
      ca-certs: /etc/hardy/ca
      identity:
        cert-file: /etc/hardy/certs/server.crt
        key-file: /etc/hardy/private/server.key
      server-name: ground-station.example.com
```

## File CLA

The file-based CLA transfers bundles via the filesystem — useful for
air-gapped networks, removable media, or integration with external
transfer mechanisms.

Inbound bundles are picked up from an **outbox** directory (watched for
new files). Outbound bundles are written to per-peer **inbox**
directories.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `outbox` | Directory path | *(optional)* | Directory to watch for inbound bundle files. Each file is dispatched to the BPA and then deleted. If omitted, the CLA will not read bundles from the filesystem. |
| `peers` | Map of NodeId to directory path | *(optional)* | Per-peer inbox directories. Bundles forwarded to a peer are written as files in the corresponding directory. If omitted, the CLA will not write bundles to the filesystem. |

Example:

```yaml
clas:
  - name: file-transfer
    type: file-cla
    outbox: /var/spool/hardy/file-cla/outbox
    peers:
      "ipn:2.0": /var/spool/hardy/file-cla/inbox/node2
      "ipn:3.0": /var/spool/hardy/file-cla/inbox/node3
```

Directories are created automatically if they do not exist.

## Standalone CLA Servers

For distributed deployments, CLAs can run as separate processes
connecting to the BPA via gRPC. See the
[production deployment](../getting-started/docker.md#production-deployment)
guide.

The standalone TCPCLv4 server (`hardy-tcpclv4-server`) uses the
following top-level options, with the TCPCLv4-specific options above
nested beneath them in a `cla` table.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `bpa-address` | URL string | `http://[::1]:50051` | BPA gRPC endpoint to connect to. |
| `cla-name` | String | `hardy-tcpclv4-server` | Name to register with the BPA. |
| `peers` | List of `host:port` strings | *(none)* | Peers to keep connected. Each is resolved via DNS and dialled at startup, and dialled again whenever no session to it remains (the peer restarted, or the link went away), at most once every 5 seconds. Two nodes may list each other: each forwards over the sessions it dialled. |
| `log-level` | `trace`, `debug`, `info`, `warn`, `error` | `info` | Logging verbosity. |
| `cla` | Table | *(all defaults)* | The TCPCLv4 options above. |

The configuration file is given by `--config <file>`, or the
`HARDY_TCPCLV4_CONFIG_FILE` environment variable; without either, the
server reads `tcpclv4` (with a `.yaml`, `.toml` or `.json` extension)
from `/etc/hardy/` on Linux and macOS, or `%LOCALAPPDATA%\hardy\` on
Windows. Environment variable prefix is `HARDY_TCPCLV4_`, with `__`
separating nested keys: `HARDY_TCPCLV4_CLA__KEEPALIVE_INTERVAL` sets
`cla.keepalive-interval`. The schema is strict at both levels: an
unknown key is a startup error naming the keys known at that level, so
a TCPCLv4 option written at the top level is refused with `cla` named.

Example:

```yaml
bpa-address: "http://[::1]:50051"
cla-name: remote-tcpclv4
log-level: info
cla:
  listeners: ["[::]:4556"]
  keepalive-interval: 120
  tls:
    required: true
    ca-certs: /etc/hardy/ca
    identity:
      cert-file: /etc/hardy/certs/server.crt
      key-file: /etc/hardy/private/server.key
```

See also:

- [**BPA Server**](bpa-server.md) -- core BPA configuration
- [**Docker Deployment**](../getting-started/docker.md) -- distributed container setup
