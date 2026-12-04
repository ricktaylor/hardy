# hardy-bpa-server Design

Deployable BPA server application.

## Design Goals

- **Production-ready deployment.** Provide a complete, runnable BPA application that operators can deploy directly. The server handles configuration loading, signal handling, storage backend selection, and graceful shutdown.

- **Flexible configuration.** Support multiple configuration formats (TOML, JSON, YAML) with environment variable overrides. Operators can use whichever format fits their deployment practices.

- **Feature-based composition.** Use Cargo feature flags to control which components are compiled in. Deployments can include or exclude gRPC, inline TCPCLv4, echo service, and storage backends based on requirements.

- **Standards-derived defaults.** Configuration values default to sensible values derived from relevant RFC specifications. Operators only need to override values that differ from standard recommendations.

## Application Architecture

The server is a thin wrapper that assembles components from the Hardy ecosystem:

1. Parse command line and configuration
2. Initialise storage backends based on configuration
3. Create BPA instance with configured storage
4. Load static routes from configuration
5. Register optional services (echo)
6. Register CLAs from configuration
7. Start optional gRPC server
8. Wait for shutdown signal
9. Gracefully shut down all components

### Startup Sequence

```
Config → Storage → BPA → Routes → Services → CLAs → gRPC → Running
```

Each component initialises in dependency order. The BPA needs storage before it can start. Routes and services register with the BPA. CLAs register and begin accepting bundles.

### Shutdown Sequence

Signal handlers listen for SIGTERM and SIGINT. On receipt, the cancellation token is triggered, causing all background tasks to begin graceful shutdown. The server waits for all tasks to complete, then shuts down the BPA (which flushes storage).

## Configuration

Configuration uses the `config` crate, which provides layered configuration from multiple sources:

1. **Default values** - Built into the application
2. **Configuration file** - TOML, JSON, or YAML
3. **Environment variables** - `HARDY_BPA_SERVER_*` prefix

Later sources override earlier ones, so environment variables can override file-based settings without modifying files.

### Configuration File Location

The server searches for configuration in a platform-specific location:
- Unix (Linux and macOS): `/etc/hardy/bpa`, with the file extension naming the format (e.g., `/etc/hardy/bpa.yaml`)
- Windows: `%LOCALAPPDATA%\hardy\bpa`, falling back to the executable's directory

Command line `-c` or `HARDY_BPA_SERVER_CONFIG_FILE` environment variable override the default location.

### Storage Configuration

Storage backends are selected in configuration:

```yaml
storage:
  metadata:
    type: sqlite  # the default; or "memory", "postgres"
  bundle:
    type: localdisk  # the default; or "memory", "s3"
```

Each backend type supports its own configuration options. When no storage is configured, the server defaults to SQLite metadata and local-disk bundle storage; a build without those features has no default and refuses to start until the backends are configured explicitly. The memory backends must be selected explicitly, are useful for testing, and warn at startup that contents do not survive a restart.

## Feature Flags

Cargo features control which components are compiled:

- **grpc** - Include gRPC server for remote CLA/service connections
- **sqlite-storage** - SQLite metadata storage backend
- **localdisk-storage** - Filesystem bundle storage backend
- **postgres-storage** - PostgreSQL metadata storage backend
- **s3-storage** - S3 bundle storage backend
- **tcpclv4** - Inline TCPCLv4 CLA (no separate process needed)
- **file-cla** - File-based CLA for testing and air-gapped transfers
- **echo** - Built-in echo service for testing
- **otel** - OpenTelemetry observability integration

A minimal deployment might use only in-memory storage. A full deployment might include all features for production operation.

## gRPC Server

When the `grpc` feature is enabled, the `grpc` module assembles a `GrpcServer` that hosts the v1 APIs of hardy-proto, one `*ServiceImpl` server each:

- **Application** service for user applications
- **Service** service for system services
- **Cla** service for convergence layer adaptors
- **Routing** service for remote routing agents

The enabled APIs are chosen by the `grpc.services` config list. `GrpcServer::new` composes them onto a tonic router (with message-size caps, HTTP/2 keepalive, the chunk-sized frame cap, a cap on concurrent streams per connection, and an adaptive flow-control window), adds a gRPC health service, and binds the listener eagerly so that a port conflict is a startup error; `serve` runs it until cancelled, then drains open connections up to the configured `grpc.drain-timeout`. Remote components connect to these endpoints, and hardy-proto's servers translate between protobuf messages and BPA trait calls.

## Service Priority

The `service-priority` option controls the routing priority at which local service registrations are inserted into the unified RIB. The default is `1`, placing service routes after admin endpoints and CLA peers (priority 0) but before static routes (default priority 100).

Operators can raise or lower this value to control whether routing rules from agents or static routes can override local service delivery. For example, setting a `Drop` rule at a lower priority number than `service-priority` will reject bundles for those services even if a service is registered.

## Static Routes

File-based static routing with hot-reload support. See [Static Routes Design](static_routes_design.md) for details.

## Validity and Re-encode Configuration

These config sections map onto the BPA's own configuration-gated pipeline checks and built-ins (they are not registered filters — see the bpa crate's [Filter Subsystem Design](../../bpa/docs/filter_subsystem_design.md)).

### RFC 9171 Validity Checks

The server maps the `rfc9171-validity` section onto the BPA's builder toggles, enforced at the ingress gate before anything is stored:

```yaml
rfc9171-validity:
  primary-block-integrity: true  # Require CRC or BIB on primary block
  bundle-age-required: true      # Require Bundle Age when timestamp is zero
```

Both options default to `true`, enforcing RFC 9171 recommendations. Disable `primary-block-integrity` for interoperability with implementations that omit primary block CRCs (e.g., dtn7-rs).

### IPN Legacy Re-encode

When `ipn-legacy-nodes` is configured, the BPA's built-in per-hop rewrite stage re-encodes IPN EIDs on the transmitted wire form to the legacy two-element encoding for bundles whose next hop matches a listed pattern:

```yaml
ipn-legacy-nodes:
  - "ipn:100.*"  # All services on node 100
  - "ipn:200.1"  # Specific endpoint
```

This enables interoperability with implementations that support only RFC 9171's two-element IPN encoding (RFC 9758 §7.2). A bundle carrying a BPSec operation that covers the primary block, as its target or through its scope (RFC 9173's default scope includes it, and an encrypted BIB counts whatever its scope, since its ciphertext hides it), cannot be re-encoded without breaking that operation, so it is deleted at a matching next hop, not re-routed, with a deletion status report giving "Unexpected security operation" if the bundle requests one and status reports are enabled. That is a misconfiguration of the system as a whole, since such a sender and a route through a legacy peer cannot both hold (RFC 9172 §7.1).

## Command Line Options

- `-h, --help` - Display help
- `-V, --version` - Display version
- `-c, --config FILE` - Use specified configuration file
- `-u, --upgrade-store` - Upgrade the stores in place to this build's format, then run recovery; an upgrade cannot be undone
- `-r, --recover-store` - Reconcile the metadata store with the bundle store at startup

Recovery runs only when one of these flags is given. A store whose schema is behind the build is refused until the node runs with `--upgrade-store`.

## Integration

### With hardy-bpa

The server creates a `Bpa` instance and registers components with it. The BPA handles all bundle processing; the server provides configuration and lifecycle management.

### With Storage Backends

Storage trait implementations are created based on configuration and injected into the BPA. The server is the assembly point where concrete implementations meet abstract traits.

### With hardy-otel

When the `otel` feature is enabled, the server initialises OpenTelemetry for logs, traces, and metrics. Observability data flows to configured collectors.

### With hardy-tcpclv4

When the `tcpclv4` feature is enabled, TCPCLv4 can run in-process. This avoids the overhead of gRPC communication for deployments where a separate CLA process isn't needed. A `type: tcpclv4` entry in `clas` deserializes as `hardy-tcpclv4`'s `config::Config`, the schema `hardy-tcpclv4-server` reads too, and converts into the CLA with `Tcpclv4::try_from`.

## Testing

- [Test Plan](test_plan.md) - Application lifecycle, configuration parsing, OCI packaging
