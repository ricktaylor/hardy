# Routing Design

This document describes the routing infrastructure in the Bundle Protocol Agent (BPA), including the RIB, peer management, and forwarding decisions.

## Related Documents

- **`BundleStatus`** (rustdoc in `bpa/src/bundle/status.rs`): Bundle status transitions; crash recovery is in [Storage Subsystem Design](storage_subsystem_design.md#crash-recovery)
- **[Filter Subsystem Design](filter_subsystem_design.md)**: Filter hooks that run during routing and forwarding
- **[Policy Subsystem Design](policy_subsystem_design.md)**: Flow classification and queue management
- **[Storage Subsystem Design](storage_subsystem_design.md)**: Bundle and metadata persistence

## Overview

The BPA routing system consists of two interconnected components, driven by pluggable **Routing Agents** that push routes into the RIB via the `RoutingAgent` / `RoutingSink` trait pair (see `bpa/src/routing/agent/mod.rs`):

| Component | Purpose | Key Structure |
|-----------|---------|---------------|
| **RIB** | Unified pattern-based route storage and lookup | Priority-ordered BTreeMap of EidPatterns to Actions |
| **Peer Table** | Reachable neighbors via CLAs | Per CLA, a HashMap of ClaAddress to (NodeIds, peer_id) |

All routes — admin endpoints, service registrations, CLA peers, static routes, TVR contacts, and drop rules — live in a single priority-ordered table. There is no separate local table or FIB. Forwarding decisions are recorded in bundle metadata as `BundleStatus::ForwardPending { peer, queue, next_hop }`.

## Architecture Diagram

```
                          ┌─────────────────────────────────────────────┐
                          │                    RIB                      │
                          │                                             │
┌──────────────────┐      │         ┌─────────────────────────┐         │
│ Route Sources    │      │         │   Unified Route Table   │         │
│                  │      │         │                         │         │
│  - Admin EPs     │      │         │ Priority →              │         │
│    (built-in)    │─────►│         │   Pattern →             │         │
│  - Services      │      │         │     Actions             │         │
│    (register)    │      │         │                         │         │
│  - CLA peers     │      │         │ - Drop(reason)          │         │
│    (add_peer)    │      │         │ - AdminEndpoint         │         │
│  - StaticRoutes  │      │         │ - Local(service)        │         │
│  - TVR contacts  │      │         │ - Forward(peer)         │         │
│  - Routing Agents│      │         │ - Reflect               │         │
└──────────────────┘      │         │ - Via(Eid)              │         │
                          │         └────────────┬────────────┘         │
                          │                      │                      │
                          │                      ▼                      │
                          │              ┌─────────────┐                │
                          │              │   find()    │                │
                          │              └─────────────┘                │
                          │                      │                      │
                          └──────────────────────│──────────────────────┘
                                                 │
                                                 ▼
                      ┌─────────────────────────────────────────────────────┐
                      │                    DispatchAction                   │
                      │                                                     │
                      │ AdminEndpoint / Deliver(svc) / Forward(peer) / Drop |
                      └─────────────────────────────────────────────────────┘
                                                │
                                                ▼
                          ┌─────────────────────────────────────────────┐
                          │              Peer Table                     │
                          │                                             │
                          │    peer_id → Peer { controller, queues }    │
                          │                                             │
                          │    CLA Registry:                            │
                          │    Cla → ClaAddress → (NodeIds, peer_id)    │
                          └─────────────────────────────────────────────┘
```

## RIB (Routing Information Base)

### Data Structures

The RIB uses a single unified route table: `BTreeMap<priority, BTreeMap<EidPattern, BTreeSet<Entry>>>`. Lower priority numbers are checked first. Within a priority level, patterns are ordered by specificity score (most specific first), so the first matching pattern is always the best match.

Each route entry contains an action and a source identifier for debugging (e.g., "services", "neighbours", "static_routes").

### Route Actions

The internal `Action` enum covers all route types:

| Action | Description | Source |
|--------|-------------|--------|
| `Drop` | Discard bundle with optional reason code | Routing agents, static routes |
| `AdminEndpoint` | Deliver to the administrative endpoint | Built-in (priority 0) |
| `Local(service)` | Deliver to a registered local service | Service registration (configurable priority, default 1) |
| `Forward(peer)` | Forward to a CLA peer | CLA peer discovery (priority 0) |
| `Reflect` | Return to sender: the peer the CLA announced, else the Previous Node block's node, else the source | Routing agents, static routes |
| `Via(Eid)` | Forward toward the specified EID (recursive lookup) | Routing agents, static routes |

When multiple entries exist under the same pattern, precedence follows enum ordering: Drop > AdminEndpoint > Local > Forward > Reflect > Via. Terminal actions (Drop, AdminEndpoint, Local, Reflect) return immediately. Multiple Forward and Via entries under the same pattern accumulate next-hop peers for ECMP selection. Patterns are evaluated in specificity order (most specific first); once a pattern matches and yields any result, no further patterns are consulted.

Routing agents (via the `RoutingSink` trait) can only create `Drop`, `Reflect`, and `Via` actions. `AdminEndpoint`, `Local`, and `Forward` are internal actions managed by the BPA itself.

### Route Priority Assignments

| Route Source | Default Priority | Configurable |
|-------------|-----------------|--------------|
| Admin endpoints | 0 | No |
| CLA peer forwards | 0 | No |
| Service registrations | 1 | Yes (`service-priority`) |
| Static routes | 100 | Yes (per-file `priority`) |
| TVR contacts | Agent-defined | Yes (`default_priority`) |

The `service-priority` configuration controls where service routes sit in the priority order. The default of 1 means services are checked after admin endpoints and CLA peers (priority 0) but before static routes (default priority 100). Operators can adjust this to allow higher-priority routing rules to override local service delivery — for example, to redirect traffic for a service range to another node.

### Default-to-Wait Behaviour

When no route matches a bundle's destination, the bundle waits for a future opportunity rather than being dropped. A destination on one of this node's own service EIDs with no registered service is retained as `BundleStatus::WaitingForService`, recovered by `poll_service_waiting()` when a service registers on that EID; any other destination is retained as `BundleStatus::Waiting`, re-dispatched by `poll_waiting()` when the route table changes.

A retention cannot miss a route change that lands while the bundle is in flight, invisible to that change's poll. A forward or delivery attempt takes a `RibSnapshot` as it begins (`Rib::table_snapshot`; every RIB mutation publishes a fresh table, so identity is the change test), and `Dispatcher::retain_bundle`, after winning the retention, re-dispatches the bundle once if `Rib::table_changed_since` that snapshot. The re-check is loop-free: one re-dispatch per retention, never a spin.

Operators who want specific service ranges to be rejected rather than deferred can configure explicit `Drop` rules via static routes or TVR contact plans at a priority that will be checked before the (absent) service route.

## Peer Table

### Structure

The peer table maps auto-incrementing peer IDs to `Peer` structs. Each peer holds its own FlowController (which owns queue assignment) and one queue poller per policy queue, sharing the peer's lanes (see [Policy Subsystem Design](policy_subsystem_design.md#one-controller-per-peer-draining-into-lanes)).

### CLA Registry Mapping

Each registered CLA keeps its own address map, `ClaAddress → (NodeIds, peer_id)`: the CL address keys the adjacency, one address may carry several node IDs (a node known under more than one, such as an `ipn` and a `dtn` node ID), and each node ID gets a `Forward` route to the peer. A multi-homed node, one node at several addresses, is several adjacencies, and the routes for its node ID form one ECMP group across them.

### Peer Registration Flow

```
CLA discovers neighbor
        │
        ▼
Sink::add_peer(node_id, cla_addr)
        │
        ▼
┌───────────────────────────────┐
│  CLA Registry::add_peer()     │
│                               │
│  1. Create Peer struct        │
│  2. Allocate peer_id          │
│  3. Map: NodeId/ClaAddr → id  │
│  4. Start queue pollers       │
│  5. Add local forward route   │
└───────────────────────────────┘
        │
        ▼
RIB::add_forward(node_id, peer_id)
        │
        ▼
Route table: NodeId pattern → Forward(peer_id) at priority 0
```

## Route Lookup Algorithm

### Entry Point

`RIB::find(&bundle) -> Option<DispatchAction>`

### Algorithm

The lookup key is the bundle's Classifier-set `route_key` when its classification record carries one, otherwise the destination EID; a record naming any `route_table` other than the default is a strict no-match, and the bundle waits (see [`routing_table_redesign.md`](routing_table_redesign.md)).

1. **Search unified route table by priority**
   - Iterate priorities low to high (0, 1, 100, ...)
   - Within each priority, patterns are ordered by specificity score (descending)
   - The first matching pattern is the most specific match
   - Terminal actions (Drop, AdminEndpoint, Local, Reflect) return immediately
   - Forward and Via entries under the same pattern accumulate ECMP peers
   - Once a pattern matches and yields any result, no further patterns are consulted

2. **Handle Via(eid) recursively**
   - Recursive lookup on the via EID
   - Collects all reachable peers
   - An unresolvable next-hop — no matching route, or a loop detected by the trail set — is skipped, and the lookup falls through to less-specific patterns and lower priorities (see "Unresolvable next-hops" below)

3. **ECMP selection** (if multiple peers)
   - Hash of: bundle source + destination — the conversation only: the lookup's `route_key`/`route_table` select the ECMP group, never the member, and policy-injected entropy belongs to the egress flow-label input, not this hash
   - Uses a per-instance `RandomState` (seeded once at RIB creation) for deterministic peer selection within a BPA instance

### Specificity Scoring

EID patterns have a Harmonized Specificity Score (see `eid-patterns` crate) that determines pattern ordering within a priority level. The score follows the formula `(IsExact × 256) + LiteralLength`, where IsExact is 1 if the pattern contains no wildcards, and LiteralLength measures the information content (bit depth for IPN, character count for DTN).

This gives a two-axis route selection model analogous to IP routing:

| Axis | Mechanism | Analogy |
|------|-----------|---------|
| **Primary** | Priority (lower = checked first) | Administrative distance |
| **Secondary** | Specificity score (higher = preferred) | Longest prefix match |

Priority provides inter-agent ordering (static routes vs DPP vs SAND). Specificity provides intra-priority ordering (more specific patterns win). An operator's explicit `Drop` at a low priority number overrides all learned routes regardless of specificity — a feature not available in IP routing without policy routing.

Patterns with non-monotonic structure (e.g., union sets) receive a specificity score of 0, sorting them with the broadest patterns.

### DispatchAction

The `DispatchAction` enum indicates the routing decision: `AdminEndpoint` for administrative bundles, `Deliver` for local services, `Forward` with the selected peer ID and the resolved next-hop EID for remote destinations, or `Drop` with an optional reason code.

### Recursion and Via Resolution

When a route specifies `Via(eid)`, the lookup recurses:

```
Destination: ipn:200.42
Route: ipn:200.* via dtn://tunnel1

1. Match pattern ipn:200.*
2. Action: Via(dtn://tunnel1)
3. Recursive lookup: dtn://tunnel1
4. Priority 0: dtn://tunnel1 → Forward(peer_id=5)
5. Result: Forward(5), next_hop=dtn://tunnel1
```

The resolved `next_hop` rides the `ForwardPending { peer, queue, next_hop }` assignment record into the peer's queue, and the Egress chain receives it as invocation context (`RewriteContext::Egress { next_hop }`).

### Unresolvable Next-Hops

A `Via(eid)` is only usable if its next-hop resolves, recursively, to a concrete `Forward(peer)`. When it does not — because no route currently matches the next-hop, or because resolving it would revisit an EID already on the current resolution path (a loop, caught by the trail set) — that `Via` yields no usable next-hop and is skipped. The lookup then continues in the normal precedence order: less-specific patterns at the same priority, then lower priorities. If no route yields a peer, the lookup returns `None` and the bundle waits (status `Waiting`) until the topology changes and the lookup is retried — it is not dropped. Only an explicit operator `Drop` rule drops.

This makes next-hop availability a **runtime** property. A route is neither validated nor invalidated by the static shape of the table; it is usable only when its next-hop can be resolved against the table's *current* contents, which change as CLA peers connect and disconnect and as agents add or withdraw routes. A self-matching catch-all such as `ipn:*.* via <gateway>` (or `*:** via <gateway>`) is therefore legitimate: it resolves whenever `<gateway>` has a more-specific route or a connected peer, and when it does not, the trail breaks the self-recursion and the bundle waits. Such routes are accepted at commit time precisely because their usability cannot be decided from a static snapshot.

This mirrors IP routing, where a route whose next-hop fails recursive resolution is treated as inactive and traffic falls back to the next-best route — typically a less-specific one such as the default. The difference is mechanism, not behaviour: rather than precomputing next-hop validity into a FIB in a control plane, the RIB resolves each lookup on demand. Network-wide forwarding loops are bounded separately by the Bundle Hop Count block — the DTN analogue of IP TTL — incremented on each forward; the trail set bounds only the *local* recursive resolution.

A `Via` whose next-hop resolves to a **terminal** action (`Drop`, `Deliver`, `AdminEndpoint`, `Reflect`) is distinct from an unresolvable one: the terminal result propagates up and short-circuits the lookup rather than falling through.

## Forwarding Path

### Bundle Status Transitions

The bundle status tracks where a bundle is in the processing pipeline. See the `BundleStatus` rustdoc (`bpa/src/bundle/status.rs`) for complete state transition details and [Storage Subsystem Design](storage_subsystem_design.md#crash-recovery) for crash recovery semantics.

```
              │ arrival: Ingress chain in the admission checks (in memory)
              │ single insert — the first persisted status
              ▼
       ┌─────────────┐
       │ Dispatching │
       └──────┬──────┘
              │ Rib::decide() — in the admission checks for fresh arrivals (again at the commit if the table changed), in process_bundle() on re-dispatch
              │
    ┌─────────┼─────────┬──────────┐
    ▼         ▼         ▼          ▼
┌───────┐ ┌───────┐ ┌────────┐ ┌─────────────────┐
│ Drop  │ │Deliver│ │Waiting │ │ ForwardPending  │
└───────┘ └───┬───┘ └───┬────┘ │ { peer, queue } │
              │         │      └────────┬────────┘
              │         │               │
     Deliver  │  route  │               │ queue poller
     filter → │  change │               │ dequeues
     service  │         │               │
              ▼         │               ▼
                        │        ┌─────────────────────────────┐
                        └───────►│ Egress filter + CLA.forward │
                                 └─────────────────────────────┘
```

### Queue Assignment

When `DispatchAction::Forward { peer, next_hop }` is returned, the bundle enters the policy subsystem. See [Policy Subsystem Design](policy_subsystem_design.md) for full details.

1. Policy classifies bundle → queue_id (classification arrives with the policy tranche; today every bundle takes the default queue)
2. Bundle sent to queue channel (fast path) or storage (slow path with backpressure)
3. Status: `ForwardPending { peer, queue, next_hop }` — the resolved adjacency rides the queue-assignment record
4. Queue poller receives bundle
5. **Egress filters run**, then the per-hop writes (see [Filter Subsystem Design](filter_subsystem_design.md))
6. CLA forwards to peer

### Route Change Handling

When routes change, affected bundles are re-routed: `Store::reset_peer_queue` sweeps a peer's queued bundles back to `Waiting`, and the waiting poll re-dispatches them.

```mermaid
flowchart TD
    A["RIB::add() or RIB::remove()"] --> B["Find impacted peers (via find_peers)"]
    B --> C["Store::reset_peer_queue(peer)"]
    C --> D["ForwardPending { peer, _ } → Waiting"]
    D --> E["Rib::request_poll()"]
    E --> F["Dispatcher::poll_waiting()"]
    F --> G["Re-run process_bundle() with new routes"]
```

## Example: Complete Forwarding Flow

See also: the `BundleStatus` rustdoc (`bpa/src/bundle/status.rs`) for detailed state transitions and [Filter Subsystem Design](filter_subsystem_design.md) for filter hook details.

```
1. INGRESS
   Bundle arrives via tcpclv4
   Destination: ipn:200.42
   Ingress chain in the admission checks (in memory); the single insert persists it as Dispatching

2. ROUTE LOOKUP (in the admission checks; the commit executes it, deciding
   again if the table changed during the drain)
   Rib::decide() searches unified table:
   - priority 0: no match (admin endpoints, CLA peers)
   - priority 100: ipn:200.* via dtn://tunnel1

3. VIA RESOLUTION
   Recursive lookup: dtn://tunnel1
   - priority 0: Forward(peer_id=5)

4. ECMP
   Only one peer, select peer_id=5
   Resolved next hop: dtn://tunnel1

5. QUEUE ASSIGNMENT
   Policy: no classification → queue=0 (default)
   Send to peer 5's default queue
   Status: ForwardPending { peer: 5, queue: 0, next_hop: dtn://tunnel1 }

6. QUEUE POLLER (forward_bundle)
   Dequeue bundle
   Claim it: ForwardPending → ForwardAckPending (a duplicate copy loses)
   Load the stored bundle; its headers become resident
   Run the Egress chain (registered Rewriters)
   Update: Previous Node, Hop Count, Bundle Age

7. CLA FORWARD
   Lookup ClaAddress for peer 5
   Cla::forward(lane, cla_addr, bundle_id, total_len, stream)

8. COMPLETION
   Success: delete bundle, send forwarded report
   Failure: bundle → Waiting (a NoNeighbour answer also runs reset_peer_queue(5));
            a deferred Failed transfer outcome re-dispatches the bundle
```

## Routing Agent API

External routing protocols interact with the RIB through the `RoutingAgent` / `RoutingSink` trait pair defined in `bpa/src/routing/agent/mod.rs`. This follows the same bidirectional Sink pattern used by CLAs and Services.

### Trait Overview

| Trait | Direction | Methods |
|-------|-----------|---------|
| `RoutingAgent` | BPA → Agent | `on_register(sink, node_ids)`, `on_unregister()` |
| `RoutingSink` | Agent → BPA | `add_route(pattern, action, priority)`, `remove_route(...)`, `unregister()` |

The Sink automatically injects the agent's registered name as the route `source`, so each agent can only manage its own routes. When the Sink is dropped, the BPA removes all routes from that agent.

### Registration Flow

```mermaid
sequenceDiagram
    participant Agent
    participant BPA
    Agent->>BPA: register_routing_agent()
    Note right of BPA: create Agent + Sink
    BPA->>Agent: on_register(sink, ids)
    Agent->>BPA: sink.add_route(...)
    Note right of BPA: RIB::add()
```

### Built-in Agents

- **`StaticRoutingAgent`** — installs a fixed set of routes on registration. Used by the `ping` tool; `bpa-server/static_routes` implements its own file-driven `StaticRoutesAgent` over the same trait pair.

### gRPC Support

Remote routing agents connect via `routing.proto` (bidirectional streaming), with server and client implementations in `proto/src/server/routing.rs` and `proto/src/client/routing.rs`.

## Synchronization

### Lock Strategy

| Component | Lock Type | Rationale |
|-----------|-----------|-----------|
| RIB | `ArcSwap` snapshot + `Mutex` | Lock-free readers (lookups load the published table), rare writers (route changes mutate under the mutex and publish a fresh snapshot) |
| PeerTable | `spin::RwLock` | O(1) operations, minimal contention |
| CLA Registry | `spin::Mutex` | O(1) lookups, short critical sections |

### Notification Flow

Route changes trigger re-routing through a notification mechanism. When `add_route()` or `remove_route()` is called, affected peers have their queues reset via `reset_peer_queue()`, and `Rib::request_poll()` counts the request and wakes the background task. The dispatcher's `poll_waiting()` then re-evaluates bundles with the updated routes. The task reads the request count before each poll, so a wakeup whose requests an earlier poll already covered — the permit `Notify` stores for a request landing between that poll's wakeup and its read — skips the redundant scan.
