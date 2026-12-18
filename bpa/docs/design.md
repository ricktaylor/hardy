# hardy-bpa Design

Core bundle processing agent library implementing RFC 9171.

## Design Goals

- **Library-first architecture.** The BPA is a library, not an application. Applications like hardy-bpa-server embed the library and provide configuration, network binding, and integration with external systems. This separation allows the same BPA logic to run in different deployment contexts.

- **Trait-based extensibility.** Storage backends, convergence layer adaptors, application services, and egress policies are all defined as traits. Concrete implementations are injected at runtime, allowing operators to swap components without modifying core BPA code.

- **Parallel pipeline processing.** Bundle processing is parallelised across a bounded task pool. The pool size limits concurrent processing to prevent resource exhaustion while ensuring bundles don't queue indefinitely behind slow operations.

- **Crash-resilient storage.** Bundles must not be lost due to crashes or restarts. The storage subsystem persists bundle data before acknowledging receipt, uses status checkpoints to track processing progress, and recovers in-flight bundles on restart. This ensures bundles are never silently dropped, even during unexpected termination.

- **Zero-copy bundle handling.** Bundle payloads can be large (megabytes). The BPA uses `Bytes` (reference-counted byte buffers) throughout the pipeline, enabling bundle data to flow from ingress through storage to egress without copying. Slicing creates views into the same underlying buffer.

- **Dynamic runtime reconfiguration.** Routes, CLAs, and services can be registered and unregistered at runtime without restart. This enables the BPA to adapt to changing network conditions—scheduled contacts, new peer discovery, and policy updates—without service interruption. Filters are the deliberate exception: they are construction-frozen, link-time policy code (see [Filter Subsystem](filter_subsystem_design.md)).

## Architecture Overview

The BPA processes bundles through a pipeline with several stages. Each bundle flows from ingress through routing decisions to either local delivery or forwarding.

```mermaid
graph LR
    Ingress --> Validation --> Filtering --> Routing --> Storage/Dispatch --> Egress
```

The `Bpa` struct coordinates the major subsystems:

- **Store** coordinates data and metadata persistence with caching
- **RIB** maintains routing rules and triggers re-evaluation on changes
- **Dispatcher** the central processing hub (see below)
- **Registries** manage CLAs and services; the key provider and the filter chains are fixed at construction

### Dispatcher as Central Hub

The `Dispatcher` is the central coordinator that orchestrates all bundle processing. It holds the storage, routing, CLA, filter, and key-provider subsystems — registered services are reached through the RIB's local-delivery entries — and routes bundles through the appropriate stages based on their state and destination.

```
                              ┌────────────────────────────────────┐
                              │            Dispatcher              │
                              │                                    │
   CLA Ingress ──────────────►│  ┌─────────┐      ┌─────────────┐  │
                              │  │ Filter  │      │  Node IDs   │  │
   Service Egress ───────────►│  │ Chains  │      │             │  │
                              │  └─────────┘      └─────────────┘  │
                              │                                    │
                              │  ┌─────────┐      ┌─────────────┐  │
   Storage ◄─────────────────►│  │  Store  │      │ RIB: routes │  │
                              │  └─────────┘      │ + services  │  │
                              │                   └─────────────┘  │
                              │  ┌─────────┐      ┌─────────────┐  │
   CLA Egress ◄───────────────┤  │   CLA   │      │     Key     │  │
                              │  │Registry │      │  Provider   │  │
                              │  └─────────┘      └─────────────┘  │
                              └────────────────────────────────────┘
```

This centralised design ensures consistent bundle handling across all paths (CLA ingress, service egress, restart recovery) while keeping subsystems decoupled from each other.

### Bundle Flow

A bundle entering from a CLA follows this path:

1. **Ingress**: CLA calls `Sink::dispatch()` with raw bytes and peer information
2. **Validation**: `process_received_bundle()` parses the header chain off the stream with keyed BPSec verification before the payload drains. Invalid bundles are dropped internally with status reports — errors are never returned to the CLA
3. **Filtering**: the Ingress chain (Verifiers, then Classifiers) runs at the pre-drain gate on the resident prefix (the headers and whatever of the payload has arrived, at least the declared peek), and may drop or annotate the bundle
4. **Routing**: the RIB lookup at the gate is the routing decision of record — local delivery, admin endpoint, forwarding, or a drop that rejects the bundle before anything is stored
5. **Storage**: the payload drains through `Store::save_stream` with its CRC and deferred payload BIBs verified as it flows, the bundle data is stored exactly as received, and the finished record is written once to metadata storage with `Dispatching` status
6. **Dispatch**: the gate's routing decision executes on the arriving task, made again if the routing table changed during the drain — fresh arrivals do not transit the dispatch queue, except the admin-endpoint and fragment arms, which queue for the processing pool
7. **Egress**: Bundle queued to CLA for transmission, egress filters applied

Locally-originated bundles (from services) run the Originate chain pre-store, store with `Dispatching` status, and skip the Ingress chain. Fragment reassembly shares the same `process_received_bundle()` path as CLA ingress, ensuring reassembled bundles get full-mode parsing and validation.

Failed bundles generate status reports where requested and permitted.

## Subsystem Design

The BPA's complexity is distributed across several subsystems, each documented separately:

- **[Storage Subsystem](storage_subsystem_design.md)** - Dual storage model with separate data and metadata backends, LRU caching, crash recovery, and expiration monitoring
- **`BundleStatus`** (rustdoc in `bpa/src/bundle/status.rs`) - Bundle lifecycle states and transitions that serve as crash recovery checkpoints; recovery itself is in [Storage Subsystem Design](storage_subsystem_design.md#crash-recovery)
- **[Routing](routing_subsystem_design.md)** - RIB structure, pattern matching, route priorities, and forwarding decisions
- **[Filter Subsystem](filter_subsystem_design.md)** - Hook points, filter ordering, and traffic modification
- **[Policy Subsystem](policy_subsystem_design.md)** - Egress queue management, traffic classification, and rate limiting

## Key Design Decisions

### Dual Storage Model

Bundle data and metadata are stored in separate backends with fundamentally different characteristics:

| Aspect | Metadata Storage | Bundle Storage |
|--------|------------------|----------------|
| Access pattern | Frequent queries, updates | Rare access (forward/deliver) |
| Data model | Relational (indexed by status, expiry, queue) | Blob (keyed by storage name) |
| Size | Small (hundreds of bytes per bundle) | Large (potentially megabytes) |
| Examples | hardy-sqlite-storage, hardy-postgres-storage | hardy-localdisk-storage, hardy-s3-storage |

This separation enables independent backend selection optimised for each access pattern. Metadata benefits from relational indexing for efficient status queries and queue management. Bundle data benefits from blob storage with optional memory mapping for large payloads.

See the storage backend packages for production implementations:

- [hardy-sqlite-storage](../../sqlite-storage/docs/design.md) - SQLite-based metadata storage
- [hardy-postgres-storage](../../postgres-storage/docs/design.md) - PostgreSQL metadata storage
- [hardy-localdisk-storage](../../localdisk-storage/docs/design.md) - Filesystem-based bundle storage
- [hardy-s3-storage](../../s3-storage/docs/design.md) - Amazon S3 bundle storage

### Streamed Bundle Ingestion (interim accumulation)

Both bundle input doors accept a bundle as a pull-driven stream of `stream::Segment`s: `cla::Sink::dispatch` (CLA ingress) and `services::ServiceSink::send` (service origination); the application door streams its payload the same way (`services::ApplicationSink::send_streamed`, with a declared `total_len`), and the BPA builds the bundle around it as it flows. A caller holding a whole buffer passes it directly — `Bytes` implements `stream::Receiver`, draining as a single `Segment::Final` through the same path — so each door has one pipeline.

Completion is explicit: `Final` marks a clean end, and a producer that drops its sender earlier has truncated the bundle — the CLA door answers `Acceptance::Refused` (the service door fails with `StreamCancelled`) rather than success, so a CLA withholds its transfer acknowledgement and the peer retransmits. Reassembly currently accumulates in memory (`stream::concat_stream`) bounded by `BpaBuilder::max_bundle_size` (default 64 MiB, `max-bundle-size` in bpa-server configuration) — a custody-admission bound sized for the in-memory interim. Registration liveness is enforced per segment: a CLA or service that unregisters mid-stream fails the next pull and never lands its bundle.

### Ingress Status Reports

RFC 9171 pins the reception report's reason code: §5.6 Step 2 prescribes "No additional information" (Step 4's "Block unsupported" is the only other reception-report reason), and a parse/CRC failure routes through the §5.10 Bundle Deletion procedure, whose deletion report is what cites "Block unintelligible". Every ingress reject with a recoverable bundle id — the keyed header pass, the payload drain (a `ValidationFailure` (`src/dispatcher/validate.rs`) carries its reason via `reason_code()`), and the pre-drain gates (lifetime/hop, RFC 9171 validity, Ingress chain drop) — emits the conforming §5.6/§5.10 reports as a **single** status report bundle: one §6.1.1 record asserts both reception and deletion (the coalescing ION also performs), each assertion gated on its own request flag, the record's reason citing the deletion. The two reportless cases are deliberate and lawful: a refused transfer (truncation, size cap) is never reported, and a bundle whose primary block never parsed has no id to report — the §4.1 MAY-discard, outside the reception state machine. The pair is the §5.6-Step-3 → §5.10 normative shape; of the major implementations (ION, HDTN, µD3TN, DTNME, ESA-BP, cFS BPNode), only DTNME reports these failures at all (the same pair) — the rest drop them silently.

§5.6 Step 4's block-flag-alone trigger is honoured: an unprocessable block flagged `report_on_failure` forces the reception report (`ReceptionReport::Demanded`) even when the bundle requests no reception reporting — the trigger ION, µD3TN, and DTNME also implement, with ION and DTNME sharing our "Block unsupported" reason (µD3TN says "Block unintelligible"; the RFC leaves "cannot process" undefined, so that split is implementation choice). The §4.2.4 admin-record/anonymous carve-outs are rejected at parse, a report whose report-to is the null endpoint is suppressed at the dispatch seam, and the §5.1.1 failure-drop facts stay bundle-flag-gated (RFC 9172 keeps that reporting at requested-MAY level).

Duplicates: RFC 9171 specifies no duplicate-bundle processing at all (the word does not appear), so §5.6 read literally reports reception on every arrival, including replays. Decision: duplicates SHOULD get a reception report — a sender may be intentionally repeating a bundle probing for status-report ACKs. Adopted: ingress reports reception before the duplicate check, both at the gate's early duplicate probe and after the spool.

Expired arrivals are the deliberate exception, and a named SHOULD-level deviation: §5.5 makes deletion of an expired bundle a MUST (via §5.10, whose deletion report is SHOULD when flagged), and we instead treat a bundle that arrives already expired as if it never arrived — no reception report, no deletion report, no metadata entry — rather than amplifying already-dead traffic into report bundles. The silence rides §5.1's blanket discretion ("the decision on whether or not to generate a requested status report is left to the discretion of the BPA"); it is also the field-minority position — ION, µD3TN, DTNME, and ESA-BP all accept-then-report expired arrivals, only HDTN doesn't check. The pre-drain early gate implements this silence for the lifetime case (hop-exhaustion still emits the combined reception + deletion report). Bundles that expire *in custody* are unaffected: the dispatch, forward, and deliver expiry checkpoints and the reaper resolve them through `drop_bundle`, which generates §5.10 deletion reports citing "Lifetime expired".

### Application vs Service APIs

Two levels of service integration exist:

**Application** is the high-level API. Applications receive decoded payloads and send data that the BPA wraps in bundles. The Application API hides bundle structure, suitable for most user services.

**Service** is the low-level API. Services receive raw bundle bytes and construct bundles themselves using the Builder. The BPA still validates outbound bundles (services are not trusted), but this API enables system services like echo that need to inspect or modify bundle structure.

### Component Registry and Sink Pattern

External components (CLAs, services, routing agents) are managed through a consistent architectural pattern combining Registries with paired traits.

#### Registry Pattern

Each component type has a dedicated Registry that manages registration, lifecycle coordination, and component-specific state. Registries create Sinks with weak back-references to avoid reference cycles.

| Registry | Component Trait | Sink Trait | Purpose |
|----------|-----------------|------------|---------|
| `cla::registry::ClaRegistry` | `Cla` | `cla::Sink` | Convergence layer adapters |
| `services::registry::ServiceRegistry` | `Service` | `ServiceSink` | Low-level bundle services |
| `services::registry::ServiceRegistry` | `Application` | `ApplicationSink` | High-level payload services |
| `routing::Rib` (via `routing::agent`) | `RoutingAgent` | `RoutingSink` | Dynamic routing protocols |

BPSec key management is not a registry: the embedding application injects a single `KeyProvider` through `BpaBuilder::key_provider`.

#### Bidirectional Sink Pattern

Components communicate with the BPA through paired traits: a primary trait implemented by the component, and a corresponding Sink trait provided by the BPA. The Sink provides methods to interact with the BPA (dispatch bundles, send data, manage state) without holding direct references to BPA internals. This indirection creates a stable interface that enables independent evolution, isolated testing, and transparent local/remote operation via the [`BpaRegistration`] trait.

#### Lifecycle

The Registry holds a strong reference to registered components. Disconnection is bidirectional: components can call `sink.unregister()` or drop their Sink, and the BPA can initiate shutdown calling `on_unregister()`. After disconnection, the Sink returns `Disconnected` errors for all operations.

See the [`BpaRegistration`] trait documentation for implementation requirements and recommended patterns.

[`BpaRegistration`]: ../src/bpa.rs

#### Authorization and Ownership

The Sink pattern provides **structural authorization enforcement**. Each component receives a Sink bound to its own resources, preventing cross-component interference without explicit authorization tokens.

**How it works:**

1. **Per-registration Sink**: Each registered component gets its own Sink instance containing weak references to that component's resources (e.g., `Weak<Service>`, the CLA's peer map).

2. **Scoped operations**: Sink methods operate only on the bound resources:
   - `ServiceSink::unregister()` unregisters only the service it was created for
   - `cla::Sink::remove_peer()` operates on the CLA's own peer map

3. **No cross-access possible**: A component cannot affect another component's resources because it has no reference to them.

This design means **no authorization token is required** for ownership enforcement—it's enforced by the object reference graph. A malicious or buggy component can only affect its own registrations.

For deployments requiring additional authorization (namespace restrictions, audit logging), the gRPC layer can add identity validation at registration time. See the [hardy-proto design](../../proto/docs/design.md#trust-model) for details.

### Deferred CLA Transfer Outcomes

A reliable convergence layer natively learns whether each transfer succeeded (TCPCLv4 transfer acknowledgments, LTP session reports). The CLA contract expresses that signal without holding a call open: `forward` may answer `Accepted` — the CLA has taken ownership of the bundle — and report the real outcome later, out-of-band, via `Sink::transfer_outcome`.

Holding the forward call until the outcome is known pins a slot in the bounded processing pool (and, in the gRPC deployment, a proxy handler permit) for the full transfer duration, collapsing throughput to pool-size-per-round-trip on high bandwidth-delay-product links. Answering `Sent` early loses the failure signal entirely: the BPA deletes on `Sent`, so a late convergence-layer failure becomes silent end-to-end loss. Splitting acceptance from outcome removes the hold while keeping the store honest:

```mermaid
sequenceDiagram
    participant BPA
    participant CLA
    BPA->>CLA: forward(bundle_id, bundle)
    CLA-->>BPA: Accepted
    Note over BPA: bundle retained,<br/>status ForwardAckPending
    Note over CLA: transfer proceeds<br/>(segments, acks, retries…)
    CLA->>BPA: transfer_outcome(bundle_id, Completed | Failed)
    Note over BPA: Completed → report forwarded, discard<br/>Failed → re-dispatch
```

`Sent` and `NoNeighbour` keep their terminal semantics: deferral is a per-transfer choice made by the CLA on each forward — fire-and-forget CLAs like `file-cla` are untouched, and there is no registration-level capability flag or proxy negotiation state. A BPA that predates the extension maps the unknown `accepted` variant to a call error and re-queues the bundle, so version skew degrades safely. The reverse direction is a version floor, not a degradation: the proto CLA client requires `bundle_id` on every forward and rejects requests without one, so a CLA built against the extension requires a BPA that sends it.

**The correlation key is the bundle ID** — the same `hardy_bpv7::bundle::Id` the Application trait already uses for status notifications, with the same key encoding on the wire. RFC 9171 bundle IDs are globally unique (fragments included), and a bundle in `ForwardAckPending` is not eligible for re-dispatch until its outcome resolves, so the BPA never has more than one transfer of a bundle outstanding. `forward` passes the ID alongside the bundle bytes for the CLA to echo back opaquely; a CLA-minted transfer ID would only add mint-and-map bookkeeping on both sides that a store lookup replaces. Three other alternatives were rejected. A failure-only signal, with no `Completed`, would force the BPA to retain every forwarded bundle until lifetime expiry — the success leg is what makes retention affordable. Reusing the proxy's RPC correlation `msg_id` would tie bundle accounting to transport plumbing: those IDs are connection-internal, per-parity, and released when a response lands. An unbounded or configurable proxy handler pool treats the symptom, not the semantics: the BPA would still delete on `Sent`, so a late failure could not be reported at all.

Every `Accepted` resolves in exactly one of three ways:

- **`Completed`** — what `Sent` does today: report forwarded, then discard the bundle (RFC 9171 §5.4 Step 5 and §5.11: a completed hand-off removes the retention constraint; it is not a §5.10 deletion, so no deletion report is sent).
- **`Failed`** — re-enqueued to Dispatch for a fresh routing decision, per-bundle: a deferred failure is bundle-scoped evidence about one transfer, not link-scoped evidence about the peer, so it does not reset the peer queue. A deferred failure does not assert non-delivery — the far end may hold the bundle with only the acknowledgment lost — and receiver-side deduplication absorbs the re-forward. It targets Dispatch rather than `Waiting`, whose meaning is "routed and found nowhere to go" — not this bundle's situation — and parking there would need the RIB gate fired, re-sweeping every waiting bundle for one failure.
- **CLA unregistration** (including gRPC stream teardown) — every unresolved transfer is outcome-unknown, reset to `Waiting` and re-forwarded at the next opportunity.
- **Bundle lifetime expiry** — expiry wins, as everywhere else in the store: because an accepted transfer cannot be recalled from the wire, the reaper defers a `ForwardAckPending` bundle and a lifetime that expires mid-transfer is enforced when the outcome arrives.

The deferred `Failed` retry loop is deliberately un-damped. An unreachable-but-routed peer cycles accept → probe → `Failed` → re-dispatch at the convergence layer's failure-discovery latency (for `tcpclv4`, a full dial cycle), bounded only by bundle lifetime. This is store-and-forward liveness for deployments without contact knowledge: with no route change and no inbound contact to wake `Waiting`, the loop is the only unilateral contact probe a plan-less static route has, and receiver-side deduplication absorbs any re-forwards it produces. Deployments with contact knowledge (contact plans, TVR) never run it — withdrawing the route parks the queue quietly. The churn is isolated per peer by the CLA's admission bound, and its pacing is a policy concern: retry damping is deferred to the policy subsystem with the rest of retry policy, and peer-health evidence feeding the RIB is routing-redesign work. The wrong-queue signal is unaffected: an address the CLA does not serve is still refused synchronously with `NoNeighbour` (whole-queue reset), and a removed peer's queues are swept event-driven at removal — dial exhaustion is the one case that moved, from link-scoped `NoNeighbour` to bundle-scoped `Failed`, because it is a probe result, not a queue-assignment error.

An outcome is honoured only if the named bundle is currently `ForwardAckPending` via a peer of the reporting CLA; anything else — already resolved, expired, another CLA's transfer — is logged and dropped. The check is enforced with a status-conditioned compare-and-swap on the persisted status (`MetadataStorage::swap_status`; the terminal `Completed` arm uses the conditional-tombstone form, `tombstone_if`, so a resolving bundle never transits a status another queue's poller could recover), so an outcome racing the peer sweep, the expiry reaper, or a duplicate of itself loses the swap and is dropped. Bundle lifetime is meant to bound retention even for a CLA that never resolves a transfer: a BPA-side guard timer times such a transfer out as outcome-unknown once its lifetime plus a grace period has passed, returning it to `Waiting`, where the dispatch expiry checkpoint drops it as a visible, attributable expiry. The guard timer is not yet built ([`TODO.md`](TODO.md)); until it is, a CLA that sits on a transfer holds it until its peer is removed or it unregisters, when the sweep resets it to `Waiting`.

`ForwardAckPending { peer }` is persisted metadata status like any other, and is a holding state, not a queue (see [queue_architecture.md](queue_architecture.md)): bundles leave it only via the keyed outcome or a sweep (peer loss, or restart replay resetting it to `Waiting` exactly as `ForwardPending`, since registrations do not survive a restart) — the reaper defers it, because an accepted transfer cannot be recalled from the wire. The persisted status is the only state — outcome resolution is a metadata lookup by bundle ID. The retention cost is explicit: a bundle stays in the store from acceptance to outcome, bounded by the transfer duration and, for a CLA that never resolves it, by the life of the peer's registration — the price of honest reliability accounting, and how BP/LTP stacks already behave. So is a per-forward write cost: the claim persists `ForwardAckPending` before every offer, for every CLA — one extra metadata write per bundle even on the non-deferring path (a terminal `Sent` deletes it moments later) — unavoidable because an outcome can arrive before `forward` returns.

Verdict timing doubles as flow control: a CLA at admission capacity simply withholds its next verdict. Each peer queue is drained by a single egress poller, so one withheld verdict pauses that peer's drain at the cost of a single pool slot while every accepted transfer pipelines — depth is governed by the CLA's admission policy, with no BPA-side concurrency changes. `tcpclv4` adopts exactly this shape (`max-outstanding-transfers`), and the TestCla tool's reliable channel emulation is the design's motivating consumer ([`docs/test-cla-design.md`](../../docs/test-cla-design.md) §4.3). BTP-U-based CLAs need it most: a gated, intermittent link can stall emission for long periods, so holding a call per transfer is untenable, and accepting to a staging depth then withholding the next verdict while the link is dark is exactly this flow-control idiom.

The wire mirror lives in `cla.proto`: `ForwardBundleRequest.bundle_id` (the RFC 9171 key form, opaque to the CLA), an `accepted` result variant, and the CLA→BPA `TransferOutcomeRequest` whose `failed` arm carries a `google.rpc.Status` so a failure reason travels opaquely.

### Routing Information Base

The RIB maintains routing rules as a priority-ordered collection of EID patterns mapping to actions. When a route changes, the RIB notifies a background task to re-evaluate bundles in `Waiting` status. This ensures bundles aren't stranded when new routes become available.

Routes are keyed by `(priority, pattern, action, source)` allowing multiple routes to the same destination through different CLAs. Priority ordering ensures deterministic selection when multiple routes match.

### Bounded Processing Pool

The `BoundedTaskPool` provides concurrency control for dispatch queue consumers (filter chains run inline on the invoking task — see [Filter Subsystem](filter_subsystem_design.md)). Bundle ingress runs inline in the caller's context rather than being spawned into the pool, through to the execution of its routing decision — except the admin endpoint and fragment reassembly, whose cost scales with embedder status-notify callbacks or the ADU, which go through the dispatch queue to the pool. Backpressure for CLA ingress therefore comes from the CLA's own session concurrency and, for gRPC CLAs, from the RpcProxy's handler pool, which limits concurrent gRPC handler tasks.

This layered backpressure model means CLAs that receive bundles faster than the BPA can process them experience slowdown at the gRPC dispatch call, which propagates to their network handling.

### Storage-Backed Queues

Internal queues (dispatch queue, per-peer egress queues) use a hybrid architecture that combines in-memory channels with persistent storage fallback:

```
┌──────────────────┐
│  Fast Path       │  In-memory bounded channel
│  (channel open)  │  Sub-millisecond latency
└────────┬─────────┘
         │ channel full
         ▼
┌──────────────────┐
│  Slow Path       │  Spill to metadata storage
│  (draining)      │  Background poller refills channel
└──────────────────┘
```

When the in-memory channel has capacity, sends complete immediately. When full, bundles are persisted to metadata storage with appropriate `BundleStatus` (e.g., `ForwardPending { peer, queue }`). A background task drains storage back into the channel when space becomes available.

This design provides:

- **Bounded memory usage**: Queue depth is limited regardless of bundle arrival rate
- **Crash recovery**: Queued bundles survive restarts via their persisted status
- **Backpressure**: Storage insertion rate naturally limits ingress when overwhelmed
- **Low latency**: the fast path hands a bundle over in memory, saving the storage re-read (every send still pays its status write)

See [Policy Subsystem Design](policy_subsystem_design.md#hybrid-channel-architecture) for implementation details.

## Integration

### With hardy-bpv7

The BPA parses through its `bundle::parse` layer over hardy-bpv7, in three shapes:

- `parse_headers` for CLA ingress, fragment reassembly, and raw service input (untrusted: a streamed header pass with keyed BPSec verification before the payload drains; the payload CRC and deferred payload BIBs verify as it drains, and the bundle is stored exactly as received, its RFC 9172 block removals riding the metadata to the output doors)
- `parse_validate_with_provider` for restart recovery (one-shot keyed validation with no block removal or rewriting)
- `extract_from_built` for bundles the BPA builds itself — status reports, and application payloads built as they stream (`Builder::build_stream`) — which are valid by construction

### With Storage Backends

Storage traits (`BundleStorage`, `MetadataStorage`) are injected by the embedding application. The library includes in-memory implementations for testing. Production backends include hardy-sqlite-storage and hardy-postgres-storage for metadata, and hardy-localdisk-storage and hardy-s3-storage for bundle data. The trait-based design allows additional backends without BPA changes.

### With hardy-proto

The gRPC interfaces defined in hardy-proto enable distributed deployment where CLAs and services run as separate processes communicating with the BPA over gRPC.

### Observability

The BPA is instrumented for observability through two mechanisms:

**Tracing**: The `instrument` feature enables `#[instrument]` attributes on key methods, providing structured span data for distributed tracing. The embedding application (e.g., hardy-bpa-server with hardy-otel) configures the tracing subscriber.

**Metrics**: The `metrics` crate provides hooks for counters, gauges, and histograms. Key processing events emit metrics that the embedding application can export to monitoring systems. Current coverage is foundational; expanding metric coverage across all subsystems is ongoing work.

This separation keeps the BPA library independent of specific observability backends while providing the hooks needed for production monitoring.

## Configuration

`BpaBuilder` setters control BPA behaviour:

| Option | Default | Purpose |
|--------|---------|---------|
| `status_reports` | `false` | Enable RFC 9171 bundle status report generation |
| `poll_channel_depth` | 16 | Capacity of internal dispatch channels before falling back to storage |
| `processing_pool_size` | 4 × CPU cores | Maximum concurrent dispatch-queue tasks (re-dispatch, polls, and the admin-endpoint and fragment arms of fresh arrivals) |
| `lru_capacity`, `max_cached_bundle_size` | 1024 entries, 16 KiB | Bundle-data LRU cache settings (`no_cache` disables the cache) |
| `node_ids` | — | Local node identifiers (IPN and/or DTN schemes) |

Storage backends (`metadata_storage`, `bundle_storage`) are injected programmatically rather than configured, allowing the embedding application to select appropriate backends for its deployment context.

### Configured registrations

`BpaBuilder::cla`, `service`, `application` and `routing_agent` configure the components the BPA registers, beside the setters. Each takes a factory for its kind of component: `cla::Factory`, `services::ServiceFactory`, `services::ApplicationFactory` or `routing::AgentFactory`. When the BPA registers the component it runs the factory's `build` with a context holding what the BPA settled for it:

- **CLA:** the sink, the node ids, and the `cla::Terms` negotiated from the factory's `request()` declarations (a `ClaInit`) against the BPA's own cap.
- **Service or application:** the sink and the endpoint its service id resolves to.
- **Routing agent:** the sink and the node ids.

The context's sink is the same channel `on_register` delivers next, so a component that takes its sink at construction needs no set-once cell, and one written for `on_register` ignores the context. An already-built component is a factory whose `build` returns it: any `Arc<S>` for a service, application or agent, and `cla::Prebuilt` (a built CLA paired with its `ClaInit`) for a CLA. A CLA has no blanket impl, because it would register with no declarations; `Tcpclv4` and the file CLA implement `cla::Factory` themselves, declaring their own.

A build is wiring only. Anything that can fail on the environment, such as binding a listener or loading TLS material, happens before the factory reaches the builder, so the embedder sees the error where it configures the component (bpa-server builds each configured CLA from its config, then hands it over). `build()` validates the configuration and returns a duplicate CLA name, a refused service id (taken, the administrative endpoint, or a scheme with no node id), or a routing agent failure as a typed `builder::Error` naming the component, never a panic. CLAs, services and applications are built and activated in `Bpa::start`, after storage recovery; routing agents are built and registered in `build()`. A factory refusing its context at start is logged against the component's name, and the name stays free.

A registration claims its name or service id before the factory runs and files the built component against that claim. A taken name is therefore refused before anything is built, the factory runs outside the registry's lock, and a failed build releases its claim. A sink handed to a factory acts only once its component is filed, so the sink of a failed build never acts under a name registered afterwards. A shutdown that overtakes a running build drops the claim, and the built component is dropped unreached.

The builder is for components known when the BPA is constructed. `BpaRegistration::register_*` remains the path for a component registering afterwards, such as a remote CLA over gRPC or a service created at runtime. It takes a built component and goes through the same factory path inside the registry. The two never share a name: the builder's methods configure, `register_*` registers.

### Multi-endpoint services

One Service or Application may be registered on several endpoints, through `BpaRegistration::register_service_endpoints` / `register_application_endpoints`, or `BpaBuilder::service_endpoints` / `application_endpoints`. The factory is built once, and its context lists every endpoint with that endpoint's sink, in the order the ids were given; a single-id registration is the same with a list of one. Each endpoint is then its own registration, exactly as if registered alone: its own delivery queue, its own route, and its own sink, which originates bundles only from that endpoint. The service learns of each separately. `on_register` is called once per endpoint, every `on_deliver` names the endpoint the bundle was delivered to, and `on_unregister` names the endpoint that went away, so dropping one endpoint's sink unregisters that endpoint alone.

A multi-endpoint registration is all or none. The local registry resolves every id and claims the whole set before the factory runs, so an id that is taken, repeated, the administrative endpoint, or has no node id for its scheme refuses the set before anything is built. The built registrations are filed against the claims together, so none goes live unless all do. A gRPC stream carries one endpoint, so `RemoteBpa` registers one stream per id instead; it cannot be atomic at the BPA, and on a failed id it closes the endpoints it already registered before returning the error, so the service sees `on_register` and then `on_unregister` for each of them. Carrying several endpoints on one stream is a `service.proto` change, rejected for now in favour of keeping the wire protocol unchanged.

## Future Work

### Key Provider Infrastructure

The `keys` module provides the `KeyProvider` trait for BPSec key management; the embedding application injects a single provider through `BpaBuilder::key_provider` (the default supplies no keys). hardy-bpa-server implements it over configuration-driven EID-pattern key bindings that hot-reload while bundles are processed. Future work includes:

- Integration with external key management systems (HSMs, Vault)
- Key rotation and expiration handling

### Dial on Demand

Name resolution and dialling move into a subsystem of their own, with which a CLA registers its ability to dial, separate from CLA registration and from the forward path; `forward` then sends only over adjacencies that exist, and `ClaAddress` becomes an opaque handle scoped to its CLA, with no address family. See [`dial_on_demand_plan.md`](dial_on_demand_plan.md).

### Storage Priority and Eviction

When storage capacity is exhausted, bundles must be evicted. The planned shape is an eviction-rank property of the bundle's traffic class, assigned by ingress classification (see [Filter Subsystem](filter_subsystem_design.md) and [`policy_subsystem_redesign.md`](policy_subsystem_redesign.md)). This infrastructure is not yet implemented.

## Dependencies

The library is written for `no_std` with a heap allocator, though full support is currently blocked by `metrics`, which requires `std`. See the crate documentation for embedded target requirements.

Feature flags control optional functionality:

- **`tokio`** (default): Tokio async runtime. Implies `std`.
- **`rfc9173`**: RFC 9173 default security contexts via hardy-bpv7.
- **`std`**: Standard library support for time and collections.
- **`serde`**: Serialization support for configuration and metadata.
- **`instrument`**: Span instrumentation for async tasks.

Key external dependencies:

| Crate | Purpose |
|-------|---------|
| hardy-async | Async runtime abstraction |
| hardy-bpv7 | Bundle protocol implementation |
| hardy-eid-patterns | EID pattern matching for routing |
| lru | LRU cache for bundle data |
| time | Timestamp handling |
| tracing | Instrumentation |
| metrics | Performance metrics |

## Testing

- [Unit Test Plan](unit_test_plan.md) - BPA internal algorithms (routing, policy)
- [Component Test Plan](component_test_plan.md) - Pipeline integration, performance benchmarks
- [CLA Integration Tests](cla_integration_test_plan.md) - Generic CLA trait verification
- [Service Integration Tests](service_integration_test_plan.md) - Generic service trait verification
- [Storage Integration Tests](../../tests/storage/docs/test_plan.md) - Generic storage trait verification
- [Fuzz Test Plan](fuzz_test_plan.md) - Async pipeline stability
