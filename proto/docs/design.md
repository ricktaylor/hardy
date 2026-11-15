# hardy-proto Design

gRPC protocol definitions and Rust proxy implementations for distributed BPA deployment.

## Design Goals

- **Multi-process deployment.** Enable CLAs and application services to run as separate processes from the BPA, communicating over gRPC. This allows independent scaling, fault isolation, and deployment flexibility.

- **Language-agnostic interface.** The protobuf specifications serve as an open interface that can be implemented in any language with gRPC support. External systems can integrate with Hardy without using Rust.

- **Transparent proxying.** Rust clients use the same traits (`Cla`, `Sink`, `Application`, `Service`) whether communicating in-process or over gRPC. The proxy layer handles protocol translation invisibly.

## Architecture Overview

The package provides two main components:

```
┌─────────────────────────────────────────────────────────────┐
│  Proto Definitions (*.proto)                                │
│  ├── cla.proto      - CLA ↔ BPA bidirectional streaming     │
│  ├── service.proto  - Application/Service ↔ BPA streaming   │
│  └── routing.proto  - RoutingAgent ↔ BPA streaming          │
└─────────────────────────────────────────────────────────────┘
                              │
                              ▼
┌─────────────────────────────────────────────────────────────┐
│  Rust Proxy Module                                          │
│  ├── proxy.rs       - Split reader/writer RpcProxy          │
│  ├── server/        - BPA-side gRPC service implementations │
│  │   ├── cla.rs     - Implements hardy_bpa::cla::{Cla,Sink} │
│  │   ├── routing.rs - Implements routing::RoutingAgent      │
│  │   ├── service.rs - Implements services::Service          │
│  │   └── application.rs - Implements services::Application  │
│  └── client/        - Remote-side proxy implementations     │
│      ├── cla.rs     - register_cla()                        │
│      ├── routing.rs - register_routing_agent()              │
│      ├── service.rs - register_endpoint_service()           │
│      └── application.rs - register_application_service()    │
└─────────────────────────────────────────────────────────────┘
```

All protocols use bidirectional streaming with message correlation, enabling asynchronous request/response patterns over a single gRPC stream.

## Key Design Decisions

### Bidirectional Streaming with Message Correlation

Rather than separate RPC calls for each operation, all protocols use a single bidirectional stream per connection. The stream is established via a `Register()` RPC and remains open for the session lifetime.

**Stream message structure:**

```protobuf
message ClaToBpa {
  uint32 msg_id = 1;           // Correlation ID
  oneof msg {
    google.rpc.Status status = 2;  // Error response
    RegisterClaRequest register = 3;
    DispatchBundleRequest dispatch = 4;
    // ... other message types
  }
}
```

Each direction has a wrapper message containing:

- `msg_id` - Correlation identifier for request/response matching
- `oneof msg` - The actual payload, one of several message types

**Protocol flow:**

```mermaid
sequenceDiagram
    participant Client
    participant Server

    Client->>Server: Register() RPC
    Note over Client,Server: Bidirectional Stream established

    Client->>Server: RegisterRequest (msg_id=0)
    Server->>Client: RegisterResponse (msg_id=0)

    Client->>Server: DispatchBundle (msg_id=1)
    Note right of Client: Client-initiated (concurrent)
    Client->>Server: AddPeer (msg_id=3)
    Server->>Client: DispatchResponse (msg_id=1)
    Server->>Client: AddPeerResponse (msg_id=3)

    Server->>Client: ForwardBundleRequest (msg_id=2)
    Note left of Server: Server-initiated
    Client->>Server: ForwardBundleResponse (msg_id=2)
```

The first message must always be a registration request with `msg_id=0`. After registration succeeds, either side can initiate messages. The sender assigns a unique `msg_id` from its own parity — the client odd, the server even, as HTTP/2 does for stream ids — and the receiver echoes it in the response, allowing the sender to match responses to requests even when multiple operations are in flight: an inbound id found in a side's own pending map is unambiguously a response, never a colliding request from the peer.

**Unregister vs OnUnregister:**

Each protocol defines two unregistration message pairs:

- `Unregister` — Client-initiated: client sends `UnregisterRequest`, server responds with `UnregisterResponse`
- `OnUnregister` — Server-initiated (BPA shutdown): server sends `OnUnregisterRequest`, client responds with `OnUnregisterResponse`

Both use standard msg_id correlation.

**Mapping to Component/Sink traits:**

The bidirectional stream directly mirrors the BPA's Component/Sink trait pattern (see [BPA design](../../bpa/docs/design.md#component-registry-and-sink-pattern)):

| Direction | In-Process | Over gRPC |
|-----------|------------|-----------|
| BPA → Component | Component trait methods (`on_register`, `forward`) | Server-initiated stream messages |
| Component → BPA | Sink trait methods (`dispatch`, `add_peer`) | Client-initiated stream messages |

This symmetry allows the proxy module to implement the same traits used for in-process components, making deployment topology transparent to the component implementation.

### RpcProxy: Split Reader/Writer Architecture

The `RpcProxy` struct manages the bidirectional stream using independent reader and writer tasks, following the pattern established by TCPCLv4:

```
                 ┌─────────────────────┐
                 │    Writer Task      │
 write_tx ──────►│  write_rx → stream  │──► gRPC outbound
                 └─────────────────────┘
                        ▲
                        │ write_tx.send()
                        │
                 ┌──────┴──────────────┐
                 │    Reader Task      │
 gRPC inbound ──►│  stream → dispatch  │
                 │                     │
                 │  if response:       │
                 │    complete oneshot │
                 │  if request:        │
                 │    spawn handler    │──► TaskPool
                 └─────────────────────┘
```

**Writer task**: Dedicated task owning the outbound stream direction. Anyone sends by cloning `write_tx`. Exits on proxy cancellation or when all senders drop.

**Reader task**: Owns the inbound stream. Responses are matched to pending callers via msg_id oneshots. Requests spawn handler tasks on the proxy's own `TaskPool`; each handler acquires its concurrency permit inside its task, never on the read path, so a handler waiting on a response cannot stall the reader that delivers it.

**msg_id correlation**: `call()` allocates a msg_id, registers a oneshot in a shared pending map (`Arc<Mutex<Option<HashMap>>>`), sends via `write_tx`, and awaits the oneshot. The reader completes the oneshot when it sees the matching response.

**Per-proxy task pool**: `run()` creates a `TaskPool` owned by the proxy, hosting its reader, writer, and request handlers. `cancel()` cancels that pool without waiting (safe from inside a handler), `shutdown()` cancels and awaits it, and dropping the proxy cancels it; none of these affects sibling proxies.

**Connection loss winds the proxy down**: When the reader exits (stream closed by remote), it cancels the proxy's pool, so "reader exited" implies "cancelled" and a re-entrant `shutdown()` from `on_close`/`on_unregister` returns instead of awaiting its own task. It then closes the pending map (`Option` → `None`), failing every in-flight `call()` with `cancelled` so handlers parked on a response unblock, and invokes the handler's `on_close`. Future `call()` attempts see the closed pending map and return immediately.

**Spin Mutex**: The pending map uses `hardy_async::sync::spin::Mutex` — all operations are O(1) HashMap insert/remove/lookup with no blocking or I/O — and the msg_id counter is an `AtomicU32`.

### Spawned Handshake Pattern

The `register()` gRPC method must return the response stream immediately so tonic can establish the bidirectional channel. The registration handshake (receive request, register with BPA, send response, start proxy) runs in a spawned task:

```rust
async fn register(&self, request: ...) -> Result<Response<RegisterStream>> {
    let (channel_sender, rx) = mpsc::channel(size);
    let channel_receiver = request.into_inner();

    // Spawn — return stream immediately
    hardy_async::spawn!(self.session_tasks, "session", async move {
        run_session(channel_sender, channel_receiver, bpa, &tasks).await;
    });

    Ok(Response::new(ReceiverStream::new(rx)))
}
```

Session tasks are spawned on the server's `TaskPool`, tracked for graceful shutdown. A registration the handshake rejects — an invalid declaration such as a `limited` lane count of 0, or an error from the BPA's `register_*` — is sent to the client as the stream's terminal status, so the client sees the server's own status code rather than a closed stream.

The registration requests carry their component's set-once declarations: `RegisterClaRequest` the CLA's `ClaInit` (address type, lanes, declared receive limit), and the service and application `RegisterRequest` the registration's delivery `Lanes`. Both carry the same `lanes.Lanes` message (`lanes.proto`: a `oneof` of `serial`, `limited`, `unlimited`), and an absent one is serial on both: a CLA or service that declares nothing is forwarded or delivered to one bundle at a time. Every client omits a serial declaration rather than sending `serial`, so its request reads the same to a server that predates the field — which ignores a declared one, delivering serially. A rejected service or application registration carries an actionable code: `AlreadyExists` for a taken id, `InvalidArgument` for an id or scheme the node cannot register or an invalid declaration, `Unavailable` for a BPA shutting down.

Each client proxy bounds how many inbound requests it handles at once. A component declaring `Lanes::Limited(n)` — a CLA's forward lanes, a service's delivery lanes — gets handlers for that many concurrent forwards or deliveries plus the host's available parallelism for its other requests (`proxy::handlers_for_lanes`); everything else, serial or unlimited, gets the available parallelism alone, which caps an unlimited component's concurrent remote calls at its host's core count.

### Interfaces Not Exposed via gRPC

Two BPA interfaces are intentionally kept in-process only:

**Filter interface**: Filters run in the bundle processing hot path. The latency of gRPC serialization would impact throughput unacceptably. Filters must be compiled into the BPA process.

**Storage interface**: Storage backends that need remote access (PostgreSQL, S3) already provide their own protocols. Adding a gRPC layer would introduce unnecessary overhead. Storage implementations link directly into the BPA.

### Two Service API Levels

The service protocol exposes both the Application API (payload-only) and Service API (full bundle access) described in the [BPA design](../../bpa/docs/design.md). The gRPC messages mirror the trait method signatures, with the BPA validating all service-constructed bundles as a security boundary.

### Trust Model

The gRPC layer is where the BPA's trust boundary sits. Two deployment modes exist:

**In-process components** (CLAs, services, filters compiled into the BPA) are fully trusted. They share the same process—if compromised, the entire BPA is compromised. No authorization checks are performed on in-process calls.

**Remote components** (connecting via gRPC) are not yet authenticated: the gRPC front end has no transport security and no client authentication, so any client that can reach its address can register CLAs, services, applications, or routing agents, limited only by the services the configuration enables. It binds to the loopback address (`[::1]:50051`) by default; deploy it there, or on a network whose clients are trusted. Client authentication, and the registration checks it enables, are designed in [BPA gRPC Client Authentication](../../bpa/docs/bpa-grpc-auth-design.md).

**Resource ownership** is enforced structurally by the Sink pattern (see [BPA design](../../bpa/docs/design.md#authorization-and-ownership)). Each gRPC connection receives a Sink bound to its own resources—a client cannot affect another client's registrations because it has no reference to them.

The `bpa/` crate remains security-agnostic: authentication and authorization belong to the gRPC front end.

### Error Handling via google.rpc.Status

Errors are embedded in the stream as `google.rpc.Status` messages rather than terminating the stream. This allows granular error reporting for individual operations. Fatal errors (like registration failure) close the stream.

## Protocol Definitions

The `.proto` files define the wire format for each interface:

- **`cla.proto`** - CLA registration, bundle dispatch/forwarding, peer management, and unregistration. Maps to the `Cla` and `cla::Sink` traits.

- **`service.proto`** - Endpoint registration, send/receive, status notifications, and unregistration. Defines separate message types for Application API (payload-only) and Service API (full bundle). Maps to the `Application`, `Service`, and corresponding Sink traits.

- **`routing.proto`** - Routing agent registration, route add/remove, and unregistration. Maps to the `RoutingAgent` and `RoutingSink` traits.

## Proxy Module

The `client` module provides Rust implementations of BPA traits that communicate over gRPC:

- `register_cla()` - Connect a CLA implementation to a remote BPA
- `register_routing_agent()` - Connect a RoutingAgent to a remote BPA
- `register_application_service()` - Connect an Application to a remote BPA
- `register_endpoint_service()` - Connect a Service to a remote BPA

Internal traits abstract over message handling:

- `SendMsg` - Compose messages with correlation IDs
- `RecvMsg` - Extract message content and handle status errors
- `ProxyHandler` - Handle incoming notifications and manage lifecycle

The `RpcProxy` struct manages the bidirectional stream via split reader/writer tasks, correlating requests with responses via a closeable pending map.

## Integration

### With hardy-bpa

The BPA library defines the traits (`Cla`, `Sink`, `Application`, `Service`, `RoutingAgent`, `RoutingSink`). hardy-proto provides gRPC-based implementations that proxy method calls over the network.

### With hardy-bpa-server

hardy-proto's `server` module implements the gRPC service handlers, translating between protobuf messages and BPA trait calls and managing stream lifecycle and error propagation; the server builds a `GrpcServer` from its `grpc` configuration section and runs it on its own task pool. Session tasks run on the `GrpcServer`'s task pool and are shut down with it; each proxy owns its own pool.

### With External Clients

Any gRPC client can implement these protocols. Python, Go, or C++ applications can register as services, CLAs, or routing agents without depending on Rust code. The `.proto` files serve as the authoritative interface specification.

## Dependencies

| Crate | Purpose |
|-------|---------|
| hardy-bpa | Trait definitions being proxied |
| hardy-bpv7 | EID and bundle types |
| hardy-async | TaskPool, spawn macro, spin Mutex |
| tonic | gRPC server/client framework |
| prost | Protocol buffer serialization |
| tokio-stream | Async stream utilities |

## Testing

- [Component Test Plan](component_test_plan.md) - gRPC streaming interface verification
- ION interoperability tests (`tests/interop/ION/`) - end-to-end via STCP

### Test Coverage Gaps

The following unit tests would improve confidence in the proxy mechanism:

- **Registration handshake** — all four server types complete without deadlock
- **Client-initiated unregister** — `Unregister` request/response with msg_id correlation
- **BPA-initiated unregister** — `OnUnregister` request/response with msg_id correlation
- **Concurrent handler messages** — handler sends through proxy while another message is being processed
- **Slow handler doesn't block reader** — reader continues correlating responses while a handler is blocked
- **Clean shutdown** — `cancel()`, `shutdown()`, and drop complete without hanging
