# Dial-on-Demand Plan (DRAFT)

> **Status: draft for review.** Moving name resolution and dial-on-demand out of CLA registration and the forward path into a self-contained subsystem of the BPA: one resolver turns a name into candidate convergence-layer endpoints through which its node can be reached, the node's own or a relay's, and each CLA that can dial registers that ability for its own CL protocol. DNS resolution itself comes from the proposed `hardy-dns` crate, beneath `bpa-server`'s resolver. **Nothing here is implemented yet.** Once implemented, this folds into [`design.md`](design.md) and the CLA design documents, and the draft retires.

## Motivation

### `ClaAddress` does four jobs

- **Adjacency key.** A CLA reports each adjacency with `Sink::add_peer(ClaAddress, node IDs)` and withdraws it with `remove_peer`. Every CLA keeps its own address map ([`routing_subsystem_design.md`](routing_subsystem_design.md#cla-registry-mapping)), so an address means something only to the CLA that reported it.
- **Forward target.** `Cla::forward` names the adjacency by its `ClaAddress`.
- **Ingress provenance.** The CLA that delivers a bundle names the sending adjacency (`peer_addr`), and the BPA persists it in the bundle's metadata.
- **Dial-on-demand handler key.** `ClaInit::address_type` (over gRPC, `RegisterClaRequest.address_type`) registers a CLA as the handler for addresses of a `ClaAddressType`, in a map the RIB keeps.

The fourth job conflates two kinds of address: one a CLA can resolve and dial (an IP address and port, or a DNS name), and one that is local to a CLA and cannot be dialled (`ClaAddress::Private`: a `file-cla` peer's inbox directory, a `bibe` decapsulation endpoint). Keyed by type, two CLAs that both registered `Private` would contend for one slot, and the last to register would win. Nothing consults the map: no route can name an address (route actions are drop, via and reflect, and the RIB's vocabulary is EIDs throughout, [`routing_table_redesign.md`](routing_table_redesign.md)), so the handler role is a seam with no caller.

### `ClaAddressType` exists for that job alone

`ClaAddress` is an enum over `ClaAddressType`'s families, `Tcp(SocketAddr)` and `Private(Bytes)`, and the family is what the handler map is keyed by. Nothing else in the BPA reads it. The BPA uses an adjacency's address only as a key in the reporting CLA's own map, as provenance stored beside that CLA's name, and as text in logs; no BPA code matches on the variants. The typed `Tcp` variant serves only the CLAs that build and parse it, and its name implies a dialability the BPA never acts on. The family's other uses, the `(ClaAddressType, Bytes)` wire encoding and the `tcp:`/`private:` display prefix, follow from the type rather than from any need for it. A closed enum of families also cannot describe what discovery returns: one variant per convergence layer (TCP, UDP, QUIC, and whatever follows) in the BPA's core interface and wire format, for a distinction only the dialling CLA acts on.

### Dialling happens in the wrong places

- **Inside `forward`.** `tcpclv4` dials a TCP address it has dialled before: to grow a busy pool, and for an in-flight transfer whose pool has died. A pool of inbound sessions, keyed by the peer's ephemeral source port, is never dialled ([tcpclv4 Peer identity](../../tcpclv4/docs/design.md#peer-identity)). Reachability is probed per bundle: the deferred-`Failed` loop in [`design.md`](design.md#deferred-cla-transfer-outcomes) is, by design, the only probe a plan-less static route has, and it runs un-damped.
- **In an application.** `tcpclv4-server` resolves each configured peer by DNS, dials the first address only, and dials it again whenever no session to it remains, with dials of one peer at least 5 seconds apart. `bpa-server` has no dial targets: its TCPCLv4 sessions are all inbound. `bp ping` calls `Tcpclv4::connect` directly and then sleeps, because nothing reports when the session's adjacency exists.
- **Nowhere, for EID resolution.** Requirement 6.1.4 ([`requirements.md`](../../docs/requirements.md)) asks for an API that resolves EIDs to available CLA addresses, for example by DNS for TCPCLv4. None exists.

### What DNS can say about reaching a node

- **SRV under ipn.arpa.** [draft-ek-dtn-ipn-arpa-03](https://datatracker.ietf.org/doc/html/draft-ek-dtn-ipn-arpa-03) gives each ipn FQNN a DNS base name, `N.A.ipn.arpa.`, built from the allocator and node numbers alone, and specifies TCPCLv4 discovery by SRV records at `_dtn-bundle._tcp.N.A.ipn.arpa.` (Section 3.2), under the `dtn-bundle` service name that RFC 9174 Section 8.1 registers for TCP. A lookup with no usable SRV record yields no candidate: there is no fallback to the base name's address records, and a Target of "." means the service is unavailable. This is the one DNS binding specified today.
- **Relays.** An SRV target need not be the destination. In the draft's shared-ingress model (Section 3.3.3) an allocator lists the same relays for many of its nodes, each relay a BP node with a node ID of its own, and discovery supplies no expected peer node ID (Section 5.3).
- **SVCB (RFC 9460), for later bindings.** A binding for another CL may use SVCB, with the ALPN naming the CL protocol (`qbcl` for QUBICLE), and a proposed `eid` SvcParam in a targetless record would carry the `ipn:` node ID of a node also named by a `dtn:` authority. Neither is specified. The draft fixes no order across CLs (Section 3.5), and priorities from separate lookups are not comparable, so the order across CL protocols is local policy. No DNS procedure yet finds the CL endpoints of a node named only by a `dtn:` node-name.
- **Local-scope names.** A single-label or private-use name (`rover-alpha`, `habitat.local`) resolves by local means (mDNS, a hosts table, a pre-shared manifest). [RFC 6762 Section 22.1](https://www.rfc-editor.org/rfc/rfc6762.html#section-22.1) says a resolver SHOULD NOT send `.local` names to its unicast DNS servers; Hardy's resolver never sends any local-scope name to global DNS.
- **Without DNS.** The same bindings can come from configuration or from a manifest loaded before a contact, so the resolver is not DNS-only. The DTN Peering Protocol is not such a source: its routes name gateway EIDs, and reaching a gateway is a resolution like any other ([DPP -02 Section 7.9](https://datatracker.ietf.org/doc/html/draft-taylor-dtn-dpp-02#section-7.9)).

An answer is therefore a set of candidates, several per CL protocol and possibly relays rather than the node itself; dialling any one of them is the business of the CLA that speaks its CL protocol.

## Target shape

### One resolver

The BPA holds at most one registered resolver. It answers a query for an EID, or for the name a `dtn:` authority carries, with a **resolution**:

- **Candidates, in attempt order.** Each is one advertised target: a CL protocol identifier, a target name and port, and that target's own addresses. Addresses stay grouped under their target, so a target that publishes three addresses does not outweigh one that publishes one. The resolver orders the candidates afresh for each query: within one SRV RRset by priority and weighted random selection ([RFC 2782](https://www.rfc-editor.org/rfc/rfc2782.html)), and across CL protocols and sources by its configured preference.
- **The node's EIDs**, where the source binds them: its alternate names (the queried `dtn:` authority and the `ipn:` node ID that a configured binding or a future SVCB `eid` parameter gives, for example). An ipn.arpa answer binds none beyond the FQNN queried.
- **Lifetimes.** Each candidate's lifetime is the earliest expiry among the records it rests on (any aliases, its SRV RRset, its address records), so one target's expiry leaves the others usable ([draft-ek-dtn-ipn-arpa-03 Section 4.2](https://datatracker.ietf.org/doc/html/draft-ek-dtn-ipn-arpa-03#section-4.2)). An EID binding has a lifetime separate from the candidates': a binding from a record lasts until the record's TTL expires, a configured one until it is removed. It bounds how long demand for one of the node's EIDs may be met by an adjacency announcing another ([Alternate EIDs](#alternate-eids)).

A query can also end with no candidates, or fail. No candidates is an answer (NXDOMAIN, NODATA, an SRV Target of ".") carrying the negative-caching TTL, before which the subsystem does not ask again for that EID. A failure (a timeout, SERVFAIL, an answer that fails DNSSEC validation) is not an answer, and the subsystem backs off before asking again ([draft-ek-dtn-ipn-arpa-03 Section 4.1](https://datatracker.ietf.org/doc/html/draft-ek-dtn-ipn-arpa-03#section-4.1)). Neither invalidates forwarding information from other sources.

Composition is the resolver's job, not the BPA's: the BPA has no basis for ranking or merging answers from several sources, so a deployment that wants DNS, mDNS and configured bindings composes them into one resolver, which owns the precedence (local-scope names never to global DNS; across CL protocols, the deployment's preference). The resolver is pulled: the BPA asks when it needs an answer, and it registers and unregisters through the same registration-and-Sink lifecycle as the other components. `bpa` defines the trait and the resolution type and stays `no_std`; `bpa-server` implements the resolver.

### DNS beneath the resolver

`bpa-server`'s resolver takes its DNS answers from `hardy-dns`, a proposed crate shared with Hardy's other DNS users (the DPP speaker, the HTTP gateway). `hardy-dns` owns the DNS work: queries and alias chains; DNSSEC validation, with a distinct state for each record a candidate depends on; one bounded cache per resolver context, coalescing identical concurrent queries; SRV selection, as a step separate from lookup; and the ipn.arpa naming and TCPCLv4 binding. The resolver applies the deployment's DNSSEC acceptance policy to what `hardy-dns` returns, so the BPA receives only accepted candidates and no DNS evidence type crosses into `bpa`. That is also why `hardy-dns` need not be `no_std`.

Two kinds of "local" meet here. Locally served ipn.arpa zones, for Allocator Identifier zero and the Experimental Use allocators that draft-ek-dtn-ipn-arpa-03 keeps out of the public DNS (Sections 4.3 and 7.2), are ordinary DNS from a configured local server, and `hardy-dns` resolves them. Local-scope names resolve by mDNS, a hosts table or a manifest; composing them is the resolver's job, and mDNS stays out of `hardy-dns` until a deployment needs it.

### Dial capabilities, per CL protocol

A CLA that can establish adjacencies on request registers a dial capability with the subsystem, naming the CL protocol identifiers it serves (`tcpcl` for `tcpclv4`, `qbcl` for a QUBICLE CLA). This registration stands beside the CLA's own and is separate from it: a CLA with nothing to dial (`file-cla`, `bibe`) registers none, and no CLA registration declares an address type.

Dialling a resolution walks its candidates in the order given, hands each to the capability for its CL protocol, skips a protocol with no capability, and stops at the first adjacency. A resolution can thus offer TCP, QUIC and UDP endpoints, and the CLAs this node runs decide which are usable. The subsystem does not race candidates: their order already encodes the zone's priorities and weights, which RFC 2782 has a client follow. A capability owns the addresses within its candidate, and may try them in turn or race them in the manner of Happy Eyeballs ([RFC 8305](https://www.rfc-editor.org/rfc/rfc8305.html)). A later dial policy may race candidates the same way, starting each one a Connection Attempt Delay (RFC 8305 Section 5) after the one before it, so that the resolution's order still sets the preference; a resolution already carries every candidate, so the resolver interface does not change for it.

A candidate is not a `ClaAddress`: a candidate is something to dial, while a `ClaAddress` is what a CLA reports for an adjacency that exists. CL protocol identifiers belong to candidates and capabilities, and nowhere else in the BPA. A candidate carries its target name as well as its addresses, because the name is the connection's identity context. For TCPCLv4 it is the TLS `server_name` (RFC 9174 Section 4.4.3), the DNS-ID reference identifier when policy requires network-level authentication (Section 4.4.4.2), and the name by which a passive entity hosting several nodes picks among them (Section 3.4). `Tcpclv4::connect` takes a socket address alone today, so the `tcpcl` capability takes more than it does.

**A dial completes with an adjacency.** A capability's dial returns once the CLA has reported the resulting adjacency through its ordinary `add_peer`, or once it has failed, so a caller can rely on the adjacency existing when the dial succeeds (`bp ping` then needs no sleep). The node the adjacency names is whatever the convergence layer learns. For TCPCLv4 that is SESS_INIT's node ID: RFC 9174 Section 4.6 lets a session whose node ID differs from the one the dial intended be established, and if it is, associates the session with the node ID it announced. If that node is not the one demand was raised for, the dial has reached a relay.

### Relays

A dial made for demand on node D can yield an adjacency announcing another node, P: in the shared-ingress model, D's zone lists P's host as an ingress for D. The subsystem then installs a route of its own from D's node pattern to `Via` the node ID P announced (for D = `ipn:978879.2.0` and a relay announcing `ipn:974848.7.0`, the route `ipn:978879.2.*` → `Via(ipn:974848.7.0)`). D's waiting bundles are then dispatched through P by the RIB's ordinary Via recursion. The route names P's node ID, not the adjacency, so the RIB's vocabulary stays EIDs throughout.

The route lives while P has an adjacency. It is withdrawn when P's last adjacency goes, so that the next lookup for D that finds no adjacency raises demand for D rather than for P: P's own name need not lead to the host that D's zone listed, and a fresh resolution for D may select another relay. It is also withdrawn when a fresh resolution for D, asked as that candidate's lifetime ends, no longer lists it, because copying a candidate into a forwarding table does not refresh it ([draft-ek-dtn-ipn-arpa-03 Section 4.2](https://datatracker.ietf.org/doc/html/draft-ek-dtn-ipn-arpa-03#section-4.2)); whether it outlives a refresh that fails is open (open question 9). Withdrawal closes no session: expiry of DNS data affects later connection attempts, not established sessions (the same section).

One relay carrying all of D's bundles is consistent with the zone: SRV priority and weight choose which server a client contacts (RFC 2782), not a share of traffic. `Via(P)` resolves to whichever adjacency to P the RIB's ECMP selection picks, not only the one the dial produced; that is acceptable, since P is the same node over each. The exposure is identity: until node IDs are authenticated ([tcpclv4 Peer identity](../../tcpclv4/docs/design.md#peer-identity)), whatever answers at a candidate's address names the P through which D's bundles go (open question 7).

### Alternate EIDs

A node may carry one node ID per URI scheme, an `ipn:` and a `dtn:` name for the same node. A resolution that binds several EIDs to one node tells the BPA that demand for any of them is met by an adjacency announcing any of them: a bundle for `dtn://rover.mars.dtn/` waits for the adjacency that announces `ipn:1.42.0`. The same resolver serves origination-time binding, where an application resolves a name to the EID it places in a bundle; the BPA never rewrites a bundle's destination in flight.

**DNS locates; it does not authenticate.** A resolution's candidates locate peers, and its EIDs are zone data: DNSSEC attests that the zone published them, not that the zone is entitled to them. Authenticating a candidate's target name (RFC 9174 Section 4.4.4.2) authenticates the host, not the node ([draft-ek-dtn-ipn-arpa-03 Section 5.3](https://datatracker.ietf.org/doc/html/draft-ek-dtn-ipn-arpa-03#section-5.3)). Which node a session has reached is proven only by the convergence layer's own authentication (a NODE-ID certificate, RFC 9174 Section 4.4.4.3). Until NODE-ID certificates can be issued and validated (the planned ACME support), Hardy routes on unauthenticated node IDs ([tcpclv4 Peer identity](../../tcpclv4/docs/design.md#peer-identity)).

### Triggers

- **Keep-up targets** from configuration, the successor of `tcpclv4-server`'s `peers` and new for `bpa-server`: resolved and dialled at start, and redialled with backoff whenever no adjacency runs through them.
- **Demand.** A RIB lookup that finds no adjacency for a bundle's destination, or for a Via route's target, raises demand for that EID; the bundle waits as today, and the subsystem resolves and dials. When the adjacency appears, its `add_peer` wakes the waiting bundles, as does the installation of a relay route. Because demand is raised for the unresolved next hop, a bundle behind a configured gateway resolves the gateway, never its own destination. Demand is debounced per EID: one resolution and dial in flight at a time, a failed one retried after a back-off interval, and one that found no candidates retried once its negative-caching TTL has passed, so many bundles for one unreachable EID cost one lookup. The subsystem caches no successful resolution: it asks the resolver for each dial, and the resolver answers from `hardy-dns`'s cache with a fresh attempt order, so SRV weights apply to each attempt rather than one order being replayed for a TTL.
- **Explicit requests**, from an administration API or the tools.

### `forward` never dials

It sends over an adjacency that exists, and refuses an address with no live session. Growing an existing adjacency's session pool stays inside the CLA, and only for a pool whose address was dialled: a pool of inbound sessions is never dialled ([tcpclv4 Peer identity](../../tcpclv4/docs/design.md#peer-identity)). A transfer whose session dies mid-flight reports `Failed`, and the BPA routes the bundle again.

### `ClaAddress` becomes an opaque handle, and `ClaAddressType` goes

The BPA needs three things from an adjacency's address: equality within one CLA's map, a stable encoding for provenance and the wire, and a readable form for logs and inspection. It needs no family. The handle is therefore the CLA's own canonical rendering of the address, compared exactly: a socket address for `tcpclv4`, an inbox path for `file-cla`, an EID for `bibe`. Each CLA maps it to its internal key (`tcpclv4`'s pools stay keyed by `SocketAddr`), and `forward` refuses a handle the CLA cannot interpret, as `tcpclv4` refuses a `Private` address today. The proto `ClaAddress` message changes with it. Stored provenance written in today's form still decodes: it is never consulted for a decision, so the legacy `Tcp` and `Private` forms map to the handle's form, losslessly for `Tcp`.

### Reachability probing moves to the subsystem

Once `forward` stops dialling, the peer of a plan-less static route is probed by the subsystem's keep-up redial, with backoff, rather than by a dial cycle per bundle (open question 1).

## Relationship to peer identity

- A dialled session makes a dialable pool; an inbound one does not. Which of a node's pools the BPA sees stays a rule local to `tcpclv4` (its registry's `reconcile`), and a subsystem dial must go through `Tcpclv4::connect`, which gives the address the dial lock that pool growth needs.
- Demand for a node is met by an adjacency announcing one of its EIDs, or through the relay route the subsystem installs when a dial for the node reached another ([Relays](#relays)). A session that announces another node is that node's adjacency, whichever node the dial intended.
- **Neighbour to peer (BP-ARP).** A dial can produce an adjacency whose node ID is not known until the convergence layer learns it, and a node's IDs can change. The `cla::Sink` lacks that seam: `add_peer` with an empty node-ID list records a neighbour, but nothing promotes it, because `add_peer` on an address that is already claimed is refused and an adjacency's node IDs cannot be updated.

## Alternatives rejected

- **The address-type handler map** (today's `ClaInit::address_type`). A CLA registration keyed by address type conflates "reports adjacencies at addresses of this kind" with "can dial addresses of this kind", and `Private` addresses, which only their own CLA can interpret, cannot be keyed by type at all.
- **One `ClaAddressType` variant per convergence layer** (`Udp`, `Quic` beside `Tcp`), made mandatory at CLA registration, with resolved `ClaAddress` values matched to CLAs by type. It grows the BPA's core interface and wire format by one variant per CL protocol, though the set of CL protocols is open-ended and named by ALPN and service names the BPA need not enumerate, and it keeps CLA registration doubling as dial dispatch.
- **`connect()` on the `Cla` trait**, with a default that fails. Dialling is a capability some CLAs have and others do not; a separate registration keeps CLA registration to adjacency reporting and names the CL protocols a dialler serves.
- **Several resolvers ranked by the BPA.** The BPA has no basis for merging their answers; the one resolver composes its sources with the context to order them.
- **Keeping the typed `ClaAddress` for display.** It would leave a family the BPA never acts on in every CLA's interface and on the wire, with `Tcp` still suggesting the BPA can dial it; a CLA's own rendering reads as well in logs.
- **Dialling inside `forward`** (today's `tcpclv4`). It couples reachability probing to bundle flow, one un-damped probe per bundle, though only to an address a dialled session has already reached.
- **Routes that name CL addresses** (`via tcp://host:port`) or adjacency handles. They would put CLA addresses into the RIB, whose vocabulary is EIDs throughout; bindings from EIDs to dial targets belong to the resolver, and a relay is named by its node ID ([Relays](#relays)).
- **A flat, priority-ordered list of addresses.** Flattening every target's addresses into one list gives a target that publishes more addresses a larger share of attempts, against the weights the zone set, and one lifetime for the whole list discards every candidate when any one record expires.
- **Caching successful resolutions in the subsystem.** It would freeze one weighted order for a TTL and duplicate the DNS cache beneath the resolver; the subsystem keeps only what every source needs: one request in flight per EID, back-off after failure, and a hold on an EID that found no candidates.
- **A relay route that outlives P's adjacencies**, kept while any candidate advertising P is fresh, with the adjacency deciding only whether the route resolves. The RIB already skips a Via route whose target has no adjacency, but the lookup then raises demand for P and none for D, so D's other relays go untried while P is down ([Relays](#relays)). Dialling D's candidate again to meet demand for P would need the subsystem to remember which candidate reached P: the cached resolution rejected above.
- **A routing agent for DNS discovery.** A routing agent pushes routes; it sees neither the RIB's misses nor dial capabilities nor the moment an adjacency appears, so demand-driven resolution cannot live behind the `RoutingAgent` trait.

## Implementation programme

- **P1, `ClaAddressType` and the dead registration role.** Remove `ClaInit::address_type`, the CLA registry's address-type registration, `Rib`'s `address_types` map and `ClaAddressType`; reshape `ClaAddress` into the opaque handle, with stored provenance in today's form still decoding; reserve `RegisterClaRequest.address_type` and reshape the proto `ClaAddress` message. Forwarding behaviour does not change (open question 2).
- **P2, the subsystem (`bpa`).** The resolver trait and its single-slot registration; the dial-capability registry keyed by CL protocol identifier; resolutions with their candidates, EIDs and lifetimes; per-EID request coalescing and failure back-off; keep-up targets with redial and backoff; relay routes (open question 9).
- **P3, `tcpclv4`.** The `tcpcl` dial capability (today's `Tcpclv4::connect`), taking a candidate's target name as well as its addresses and completing once the adjacency is reported; `forward` refuses an address with no session; pool growth only for dialled pools. `bp ping` dials through the subsystem and drops its sleep.
- **P4, the servers.** In `bpa-server`, a resolver over `hardy-dns` (ipn.arpa SRV for TCPCLv4; configured bindings; local-scope names never to global DNS) and keep-up target configuration; `tcpclv4-server`'s `peers` moved onto the subsystem.
- **P5, gRPC.** A resolver proxy, and carrying a remote CLA's dial capability (open question 4).
- **P6, demand.** The RIB's demand signal on a lookup that finds no adjacency, relay routes meeting it, and alternate EIDs meeting it (open questions 7 and 8).

P2–P4 depend on `hardy-dns`'s resolver and its SRV and ipn.arpa helpers, which need no change to `bpa`; the resolution type in P2 should take its shape from them.
- **Documentation, as each step lands:** `design.md`'s rationale for the un-damped deferred-`Failed` loop; `tcpclv4`'s Deferred forward outcomes; the proto component test plan's CLA-CLI-01; requirement 6.1.4's row in the requirements coverage report.

## Open questions

1. **Who probes a plan-less static route's peer.** The deferred-`Failed` loop is un-damped because it is the only probe such a route has ([`design.md`](design.md#deferred-cla-transfer-outcomes)). Once `forward` stops dialling, the subsystem's keep-up redial is that probe, with backoff; whether the loop's rationale then retires, leaving the loop to cover only transfers whose session died mid-flight, needs a ruling.
2. **When P1 lands.** It changes no forwarding behaviour but breaks the `bpa` CLA API and the CLA proto. Landing it before `cla.proto` is frozen as v1 keeps a family the BPA never acts on out of the frozen API, at the cost of a breaking change ahead of the subsystem.
3. **The handle's representation.** Text, as above, or bytes with a separate display form. Text reads directly in logs and inspection, and every in-tree CLA's address has a canonical text form; bytes suit a CLA whose addresses have no natural text, at the price of a second field or hex in logs.
4. **The gRPC shape of a dial capability.** Messages on the existing CLA stream, or a service of its own.
5. **The CL protocol identifiers.** ALPN where one exists (`qbcl`); TCPCL has none, and its one specified binding names it by SRV service and transport (`_dtn-bundle._tcp`, draft-ek-dtn-ipn-arpa-03 Section 3.2). Whether TCPCL gets an ALPN or stays SRV-only, and whether one SVCB RRset may mix CL protocols over different transports, are for bindings not yet written.
6. **The order across CL protocols.** Within one SRV RRset the order is the zone's; across CL protocols and sources no specification gives one, and priorities from separate lookups are not comparable. Whether the resolver's preference is one configured list of CL protocols, or per destination, is undecided.
7. **Trust in what a dial reaches.** Two cases. A relay route sends D's bundles to whatever node ID the session at a discovered candidate announced; until node IDs are authenticated, whether a deployment must opt in to relay routes from public DNS, or require DNSSEC-secure candidates for them, is a policy ruling. An alternate EID (a configured binding, or a future SVCB `eid` parameter) asserts that two names denote one node; ipn.arpa now has no reverse mapping against which to check such a claim, so whether demand for one name may be met by an adjacency announcing the other on the resolver's word alone needs a ruling too.
8. **The demand signal.** What the RIB emits for a lookup that finds no adjacency, how the back-off intervals are set, and how demand treats a resolution whose candidates all fail.
9. **A relay route whose refresh fails.** When the fresh resolution for D at a candidate's expiry fails rather than answers, draft-ek-dtn-ipn-arpa-03 Section 4.2 leaves continued use of the expired candidate to explicit operational policy. Whether the relay route then stays until P's last adjacency goes, or is withdrawn at the expiry, needs a ruling.

## Related documents

- [`design.md`](design.md#deferred-cla-transfer-outcomes): deferred CLA transfer outcomes, and the loop open question 1 concerns
- [`routing_subsystem_design.md`](routing_subsystem_design.md#peer-table): the peer table and the CLA's address map
- [`routing_table_redesign.md`](routing_table_redesign.md): the EID-only routing vocabulary
- [`../../tcpclv4/docs/design.md`](../../tcpclv4/docs/design.md#peer-identity): pools, node identity and the dialable-pool rule
- [draft-ek-dtn-ipn-arpa-03](https://datatracker.ietf.org/doc/html/draft-ek-dtn-ipn-arpa-03): the ipn.arpa namespace and the TCPCLv4 SRV binding
- The `hardy-dns` proposal (rev 0.1, 16 November 2026; not yet in the repository): the shared DNS crate beneath `bpa-server`'s resolver
