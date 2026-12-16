# hardy-tcpclv4 Design

TCP Convergence Layer Protocol Version 4 implementation for DTN bundle transport.

## Design Goals

- **RFC 9174 compliance.** Implement the complete TCPCLv4 specification including contact negotiation, session establishment, bidirectional transfer, and graceful termination.

- **High concurrency.** Handle many simultaneous connections efficiently. Each session runs as an independent async task, preventing slow transfers or network delays from blocking other sessions.

- **Connection reuse.** TCP, TLS, and TCPCLv4 handshakes are expensive. The implementation maintains a pool of idle connections per peer address, reusing established sessions when forwarding bundles to known peers.

- **TLS by default.** RFC 9174 Section 7.11 mandates TLS as mandatory-to-implement. TLS material is built from `tls::Tls::builder()` and attached to the entity builder, and `required(true)` on the TLS builder refuses sessions that do not negotiate TLS.

## Architecture

The implementation follows the RFC's conceptual separation between TCPCL entities, sessions, and transfer streams:

```mermaid
graph TD
    entity["TCPCL Entity (Tcpclv4 struct)"]
    entity --> listener["Passive Listener (connection/listen.rs)"]
    listener --> accepts["Accepts incoming TCP connections"]
    entity --> connector["Active Connector (connection/connect.rs)"]
    connector --> initiates["Initiates outbound TCP connections"]
    entity --> registry["Connection Registry (connection/mod.rs)"]
    registry --> pool["Connection Pool (per peer address)"]
    pool --> sessions["Session Tasks (session.rs)"]
    sessions --> transfers["Transfer Streams (bidirectional)"]
```

### Layered Design

The code separates concerns across four layers:

**CLA Interface Layer** (`lib.rs`, `tcpclv4.rs`): Implements the `hardy_bpa::cla::Cla` trait. Receives forwarding requests from the BPA and manages the overall CLA lifecycle.

**Connection Management Layer** (`connection/mod.rs`): Maps peer addresses to connection pools. Handles connection reuse decisions and peer registration with the BPA.

**Session Layer** (`session.rs`, `connection/{context,connect,listen}.rs`, `transport.rs`): Manages the TCPCLv4 session lifecycle from contact exchange through termination. Each session runs as an isolated async task.

**Codec Layer** (`codec.rs`): Encodes and decodes TCPCLv4 messages using tokio-util's framed I/O.

## Key Design Decisions

### Implicit Session State Machine

RFC 9174 Section 3.1 defines session states: Connecting, Contact Negotiating, Session Negotiating, Established, Ending, Terminated, and Failed. Rather than implementing an explicit state enum, the implementation represents states implicitly through code flow.

The contact exchange and session initialization occur in `Connector::connect()` and `ConnectionContext::new_contact()`. Once complete, control transfers to `Session::run()` which handles the Established state. Termination is handled by `Session::shutdown()` and `Session::on_terminate()`.

This approach was chosen because the state transitions are linear during setup, and the Established state requires different handling (bidirectional transfer loop) that maps naturally to a separate function.

### Connection Pooling Strategy

Each `ConnectionPool` maintains separate sets of idle and active connections. When forwarding a bundle:

1. Try an idle connection first, moving it to the active set
2. If no idle connections exist, the pool's address can be dialled and the pool isn't at capacity, signal the caller to dial the pool's address (a pool of inbound sessions is never dialled: see [Peer identity](#peer-identity))
3. Otherwise, queue to a random active connection
4. If establishing a new connection fails while sessions remain open, queue to a busy session anyway — a peer with asymmetric reachability (RFC 9174 Section 3.3) can hold a session open without being able to accept another

This balances connection reuse against parallelism. The `max_idle_connections` configuration (default: 6) is a soft cap on a pool's sessions, active plus idle: a busy pool under it dials, and a session that finishes a transfer over it is closed rather than returned to the idle set. Concurrent forwards may each signal a dial before the first new session registers, briefly overshooting the bound; excess connections are shed after use when they fail the idle-return check.

### Peer identity

**A pool per remote address.** The registry keys connection pools by the remote socket address: a session joins the pool for the address it was dialled at or accepted from. Once SESS_INIT names the peer, the pool registers one adjacency with the BPA, `add_peer(ClaAddress::Tcp(address), [node ID])`, unless it is an inbound pool for a node a dialled pool already serves (see below), and removes it when its last session ends. A peer that sends an empty node ID gets no adjacency, so the BPA cannot forward to it, even over its live session. Sessions carry transfers in both directions whichever side dialled, so an inbound session carries outbound bundles too.

**Node identity belongs to the BPA.** Adjacencies that announce the same node ID join one ECMP group in the RIB, so more than one adjacency per node is legal:

- A node reachable over several dialled pools appears once per pool. A node that both dials and accepts, which RFC 9174 Section 3.5 anticipates where peers have not agreed which of them initiates, appears once per dialled pool: its inbound pools withhold their adjacencies while a dialled one holds its own (see below).
- A multi-homed node appears once per address, with independent failover.
- Every adjacency has its own egress queues, flow controller and `max_outstanding_transfers` budget, so a node's budget scales with its adjacency count. The budget is kept per address, so a withheld inbound pool's transfers still draw on its own.

**An inbound pool is never dialled.** An inbound pool's address is the peer's source address, normally an ephemeral port that accepts no connections. A pool records whether its address can be dialled: it can once a session this entity dialled has joined it. A busy inbound pool queues on one of its sessions (step 3 of the pooling strategy) rather than waiting out a dial against an address that accepts nothing, and a forward whose pool has gone redials only an address a dialled session has reached, so the registry's dial-lock map holds dialled addresses only.

**A dialled pool is preferred to an inbound one.** An inbound pool cannot grow, since its address is never dialled, so it carries one transfer at a time, while a dialled pool grows to `max_idle_connections` sessions. Were every pool advertised, two nodes that dial each other would each hold one dialled and one inbound adjacency for the other in one ECMP group, and since the BPA hashes all of a flow's bundles to one member with a per-process seed, every restart would re-draw whether the traffic ran at the single inbound session's rate or the dialled pool's (measured on a 4-core bench: 95 MB/s against 215 MB/s). The registry therefore decides which of a node's pools the BPA sees, per node, under the membership lock:

- An inbound pool for node N withholds its adjacency while a dialled pool holds one for N.
- A dialled pool that registers N adds its adjacency, then withdraws any advertised inbound pool for N. The BPA sweeps bundles queued for the withdrawn adjacency back to Waiting and routes them again; an outcome reported for a transfer the withdrawn pool already carried is dropped, and a bundle the peer received anyway is absorbed by its duplicate detection.
- When the last dialled pool for N goes, every withheld inbound pool for N is advertised before the dialled adjacency is withdrawn, so N stays routable over the sessions it opened.

A withheld pool's sessions keep delivering what the peer sends, since ingress needs no adjacency, and complete the transfers already handed to them. A node that cannot dial its peer (a listener-only configuration, or asymmetric reachability) still forwards to it only over the peer's sessions, which the peer opens and closes, at one transfer per session at a time: per-session transfer windows and concurrent receive dispatch ([Future Work](#future-work): outbound transfer pipelining) are the remedy for that case.

**A pool can hold two nodes today.** A pool's adjacency names the node of the first session that named one, and goes on naming it until the pool empties, even after that session has ended. A session whose node ID differs (an address reused by another node, or a peer that changed identity) joins the pool without an adjacency of its own, since the BPA refuses a second adjacency on a claimed address. The second node is then unroutable, while bundles for the first can leave over the second node's session, although RFC 9174 Section 4.6 associates a session with the node ID in its own SESS_INIT. The target: such a session is not pooled with the other node's sessions.

**Registration and teardown are serialized.** Session registration and unregistration take one asynchronous lock, the registry's membership lock, and hold it across the pool decision, the change to the pool map and the BPA's `add_peer` or `remove_peer`. A pool whose last session ends leaves the map and withdraws its adjacency, both under the lock. A session registering at the same address meanwhile waits, then starts a fresh pool, whose adjacency the BPA accepts once the old one is gone. Without the lock, that session would join the departing pool and be dropped with it. Its `add_peer` would be refused against the claim still held or, landing after the removal, leave the BPA an adjacency nothing withdraws: an ECMP member that fails every flow hashed to it. The lock covers the whole registry, because the dialled-pool preference decides across a node's pools, and it needs no lifecycle of its own. Membership changes are rare, one per session established or ended. A forward over an existing session never takes the lock. A forward that dials does wait on it, because its new session must register before the forward can use it, so a slow BPA call delays new sessions, and the forwards that dial them, to every peer. `remove_peer` is the slow call: before it answers, the BPA sweeps the peer's queued and in-flight bundles back to `Waiting` in storage. It runs whenever a pool's last session ends and whenever a dialled pool takes a node over from an accepted one, and new sessions to every peer wait while it does.

**Node IDs are authenticated only under `node-id-auth`.** RFC 9174 Section 4.4.4.3 authenticates a SESS_INIT node ID against the NODE-ID subject alternative names in the peer's certificate, and Hardy does so when the `node-id-auth` TLS policy asks for it (see [Node ID authentication](#node-id-authentication)). Under `required`, a session's node ID is one its peer's certificate names. The default is `off`, and what follows describes it. Hardy then checks certificates against the PKI only: the dialer against the configured server name, `localhost` or the IP address, and the listener through its client-authentication policy. So a verified peer is a member of the PKI, not necessarily the node it names, and Hardy routes on unauthenticated node IDs, against Section 4.6's "SHOULD NOT be used by a BPA for any discovery or routing functions". This is deliberate local policy. Its consequence is that anything that can connect can claim a node ID, and each such session's pool becomes another adjacency in that node's ECMP group, drawing a share of its flows. The exception is a node this entity dials: while a dialled pool holds the node's adjacency, an inbound pool claiming the node withholds its own. That rests on the dialled session coming from the address this entity chose to dial, not on its node ID, which is no better authenticated than any other. Restricting who can connect (TLS client authentication against a private CA, network controls) bounds the exposure; it does not bind the node ID.

**Pools are not coalesced by node ID.** On an unauthenticated node ID, coalescing would let a forged session join its victim's pool unseen. It would also turn the advertised address into a handle that matches no particular socket, move the choice between a node's addresses from the BPA's ECMP into the CLA, and key the registry's locking by node ID. The dialled-pool preference is not coalescing: every pool keeps its own sessions, address and adjacency, and an inbound session joins no other pool. The preference decides which of a node's pools the BPA sees, by a rule that depends only on how each pool was formed. It narrows the exposure above for the nodes this entity dials: while a dialled pool holds a node's adjacency, a forged session claiming that node draws none of the node's forwarded traffic. The choice between a node's dialled addresses stays with the BPA's ECMP. Once node IDs are authenticated, two shapes are open: attaching an inbound session to the outbound pool of the same node, or keying pools by node ID. Resolving neighbours to peers in the BPA (BP-ARP) is the longer-term answer. It needs a seam the `cla::Sink` lacks today, since `add_peer` on a claimed address is refused and a peer's node IDs cannot be updated.

### Tower Service for Listener

The TCP listener wraps connection acceptance as a Tower `Service`, enabling middleware composition:

```rust
tower::ServiceBuilder::new()
    .rate_limit(u64::from(connection_rate_limit.get()), Duration::from_secs(1))
    .service(service_fn(move |()| {
        let listener = listener.clone();
        async move { listener.accept().await }
    }))
```

This limits the rate at which connections are accepted (`connection_rate_limit`, default 64 per second) without modifying the core acceptance logic. Future security layers (IP blocking, authentication gates) can be composed as additional middleware.

Accepted connections are also capped in number (`max_accepted_connections`, default 256). The listener takes a semaphore permit once a connection is accepted and the permit lives as long as the session task, so at the limit the listener holds one further connection and stops accepting, leaving the rest in the kernel's backlog instead of each holding a task, a socket and a reassembly buffer. Connections this entity dials take no permit; they fall under `max_idle_connections`.

A failed `accept(2)` leaves the listening socket usable, so the loop logs the error and accepts again. Linux reports an error pending on the connection being accepted as an error from `accept(2)` itself, so hyper's `is_connection_error` set (`ECONNREFUSED`, `ECONNABORTED`, `ECONNRESET`) and the errors the accept(2) manual lists for TCP that `std::io::ErrorKind` names (`ENETDOWN`, `ENETUNREACH`, `EHOSTUNREACH`) are per connection and retried at once; everything else, such as the `EMFILE` and `ENFILE` process and system descriptor limits, holds across accepts, so the next accept waits a second rather than spinning on the same error.

### TLS Integration

TLS uses rustls with tokio-rustls for async operation. The contact header exchange (RFC 9174 Section 4.2) includes a CAN_TLS flag; if both peers indicate TLS support, the TLS handshake occurs before session initialization.

Server certificate validation supports three modes for the server name:
1. Configured server name (for certificates issued to domain names)
2. "localhost" for loopback connections
3. IP address (may fail if certificate is domain-issued)

### Node ID authentication

RFC 9174 Section 4.4.4.3 has each entity check the node ID in its peer's SESS_INIT against the NODE-IDs in the peer's certificate: otherName subject alternative names of type id-on-bundleEID (1.3.6.1.5.5.7.8.11), each an IA5String holding a URI (Section 4.4.2.1). Both roles capture the peer's end-entity certificate when the TLS handshake completes and run the check once the peer's SESS_INIT has arrived, beside the SESS_INIT checks of Sections 4.7 and 4.8 and before the session is registered. rustls-webpki skips otherName entries, so the subjectAltName is decoded with `x509-cert`. Each NODE-ID is parsed as a `NodeId` and compared with the SESS_INIT node ID as a parsed value, not as text.

The check has the three outcomes of Section 4.4.4:

- **Absent**: there is no certificate (a session without TLS, or a dialer that a listener under `client-auth: optional` admitted without one), no NODE-ID in it, or no node ID in the SESS_INIT.
- **Success**: a NODE-ID matches the SESS_INIT node ID.
- **Failure**: the certificate holds NODE-IDs, and none matches.

A NODE-ID that is not an IA5String or does not parse as a node ID, such as the UTF8String values `rcgen` and OpenBao write, counts as present and unmatched, and so does a certificate or subjectAltName that does not decode. Counting it as Absent would let a peer turn a Failure into an Absent by mis-encoding its claim. A matching NODE-ID beside it still succeeds.

The `node-id-auth` TLS policy (`TlsBuilder::node_id_auth`) decides which outcomes end the session, with Contact Failure:

| Policy | Absent | Success | Failure |
|--------|--------|---------|---------|
| `off` (default) | not checked | not checked | not checked |
| `optional` | proceeds, with a warning | proceeds | ends |
| `required` | ends | proceeds | ends |

`required` is the policy Section 4.4.5 recommends. A NODE-ID is evidence only in a certificate the PKI verified, so any policy but `off` needs `ca-certs`, and the build refuses it with `insecure-skip-verify`. A listener under `required` also needs `client-auth`, since a dialer without a certificate has no NODE-ID: with `client-auth: off` it would end every session it accepts, so the entity build refuses listeners with that combination (`Error::NodeIdAuthWithoutClientAuth`), as it refuses listeners under an identity-less required-TLS policy. The check is made by `Tcpclv4Builder::build` rather than `TlsBuilder::build`, because only the entity knows whether it listens: a dial-only entity may hold an identity to present when dialing and require NODE-ID authentication of the servers it dials, with `client-auth: off`.

The outcome is logged and recorded on the session's pool, beside the node ID it authenticates, by the session that names the pool's node. Nothing reads the record yet except a debug log line; it is there for when pools are keyed or coalesced by authenticated node ID, or the BPA dials by node ID (see [Peer identity](#peer-identity)). A refusal is the peer's doing, so it is logged at `debug!` and counted in `tcpclv4.session.node_id_refused` under its outcome, `absent` or `failure`; a refused dial returns `session::Error::NodeIdRefused`. The exception is a certificate that names another node, logged at `warn!`: it verified against the operator's own trust anchors, so the operator issued it and can revoke it. Under `required` the dialing side still verifies the server name or IP address as well, where Section 4.4.5 would have it ignore network-level identifiers, and the Section 4.4.5 check that an extended key usage, when present, includes id-kp-bundleSecurity is not made; both need a custom rustls verifier. Certificate revocation is checked only under `crls` (see [Certificate revocation](#certificate-revocation)).

### Certificate revocation

RFC 9174 Section 4.4.4.1 requires RFC 5280 certification path validation, which includes checking that no certificate in the path is revoked (RFC 5280 Section 6.1.3). Hardy checks revocation against CRLs read from a local directory, the `crls` TLS key, and checks nothing without one. Both roles check: the dialer the listener's certificate path, and a listener under `client-auth` the dialer's. The CRLs go to rustls's WebPKI verifiers, so the dialing side installs an explicit `WebPkiServerVerifier` in place of the one `with_root_certificates` builds; with `crls` unset the two are the same verifier.

Hardy does not fetch CRLs from the distribution points in certificates, and does not check OCSP. A disconnected node cannot reach a responder or a distribution point during a handshake, which is when it would need one. Getting CRLs onto nodes is left to the deployment. Section 4.4.5 recommends OCSP, but the CA/Browser Forum has since made OCSP optional for publicly trusted CAs while keeping CRLs mandatory. Stapling moves the fetch to the certificate holder, who must then reach the responder every few days: the same connectivity a short-lived certificate needs. rustls's verifier also does not validate a stapled response. Short-lived certificates, where nodes can renew them, and CRLs, where they cannot, cover the same ground.

Three policy keys map onto the rustls verifier builders, and their defaults are rustls's:

- `revocation-depth: chain` checks every certificate in the path but the trust anchor, so revoking an issuing CA cuts off everything it signed, which is how a two-tier CA recovers from a compromised issuing key. `end-entity` checks only the peer's own certificate.
- `unknown-revocation-status: deny` fails a certificate whose issuer has no CRL in the directory, so a missing CRL is a configuration error rather than a pass that nothing reports.
- `enforce-crl-expiry: false` accepts a CRL past its nextUpdate time. A node that has been out of contact holds such CRLs, and enforcing them would cut it off from every peer at the moment it reconnects. A deployment that can guarantee fresh CRLs turns it on.

A CRL is evidence only against a certificate path the PKI verified, so `crls` needs `ca-certs`, and the build refuses it with `insecure-skip-verify`, as it does `client-auth` and `node-id-auth`. A directory with no CRL in it is refused too, as an empty `ca-certs` is: under `deny` it would fail every peer. Files that hold no CRL are skipped, as in `ca-certs`, and each CRL is parsed by rustls on its own while loading, so a CRL it rejects fails the build naming its file, as does a PEM CRL section that does not decode, as from a copy cut short.

rustls-webpki checks a certificate against the first CRL it is given whose scope covers it: the CRL's issuer name and its issuingDistributionPoint extension (RFC 5280 Section 5.2.5). A CRL superseded by a newer one left in the directory, as when CRLs are kept under dated names, would then hide the revocations added since, depending on the order the directory lists its files in. The load therefore keeps, of each scope, only the CRL with the greatest CRL number (RFC 5280 Section 5.2.3) or, where either CRL has none, the latest thisUpdate, and logs each superseded CRL at `warn!` with the file that supersedes it. Two different CRLs of one scope that neither supersedes fail the load, naming both files; the same CRL in two files counts once. A CA that partitions its CRLs by issuingDistributionPoint keeps every partition. The scope does not include the authority key identifier, as rustls-webpki does not match on it: during a CA key rollover with two keys under one name, the CRL of one key is dropped, and certificates under the other key fail on the CRL's signature until the old CA certificate is removed.

rustls fails a revoked certificate with the TLS alert `certificate_revoked`, where Section 4.4.4.1 names `bad_certificate`. The alert is more specific, and a peer acts on either the same way, so Hardy keeps rustls's.

The CRLs are loaded when the entity is built, and again whenever the directory changes once the entity is registered, so an operator who drops a new CRL in does not restart the node and drop every session. The directory is watched with `hardy-async`'s `watch_dir`, as the BPA server watches its static routes file: OS events by default, polling under `watch-crls: poll` for Docker bind mounts, and not at all under `none`. A load builds new rustls configurations for both roles and swaps them in whole, so a handshake reads one CRL set; handshakes already under way finish against the set they started with. A set that fails to load, for any of the reasons that fail the build, is logged and leaves the previous set in use, since a node that dropped its CRLs would accept the certificates they revoke. Swapping configurations means building them again, so the identity is kept as the rustls `CertifiedKey` both roles present, and not as the private key's bytes.

A load also reaches the sessions already up. Each session keeps the certificate path its peer presented, and the name it verified a listener for, and on every load checks the path with the verifier the next handshake of its role would use. A session whose path the new set revokes ends with SESS_TERM (Unknown): RFC 9174 Section 6.1 has no reason code for it, and none of the others fits. It sends SESS_TERM without the exchange of Section 6.1 that finishes the transfers in progress, since that would take more bundles from a peer the PKI has withdrawn. Only a revocation failure ends a session: revoked, unknown revocation status, or a CRL past its nextUpdate under `enforce-crl-expiry`. A path that fails for another reason, such as a certificate that has expired since the handshake, is the subject of no CRL, and the session stays up as it would without a load. A session subscribes to the loads before it reads its rustls configuration, so no load between its handshake and its first check goes unchecked.

The deliberately insecure trust policy (`Tls::builder().dangerous().insecure_skip_verify()`) accepts self-signed certificates for testing, with prominent warnings and the hazard spelled out at every call site.

### TCPCLv3 Interoperability

When connecting to a peer that responds with protocol version 3, the implementation sends a TCPCLv3 SHUTDOWN message (`0x45, 0x01`) before closing. This allows legacy peers to clean up gracefully rather than interpreting the disconnect as an error.

## Session Task Architecture

Each established session runs as three cooperating tasks: the session loop, the writer task, and the ingest task. The split enforces one rule: **the session loop never awaits anything slower than the socket** — not transport writes, not BPA dispatch. Everything else in this section is a consequence of that rule.

```mermaid
graph TD
    reader["Session loop (owns read half)"]
    writer["Writer task (owns write half)"]
    ingest["Ingest task"]
    bpa["BPA Sink"]
    pool["Connection pool"]
    pool -->|"(bundle, result) channel"| reader
    reader -->|"reserve()/Feed: XFER_SEGMENT<br/>Send: SESS_TERM, MSG_REJECT"| writer
    reader -->|"Ack / Dispatch items (bounded FIFO)"| ingest
    ingest -->|"dispatch()"| bpa
    ingest -->|"Feed: XFER_ACK"| writer
```

**Session loop** (`Session::run`): reads and decodes frames, reassembles inbound transfers, matches inbound XFER_ACK/XFER_REFUSE against outstanding segment expectations, and drives outbound transfers accepted from the connection pool.

**Writer task** (`writer.rs`): owns the write half of the transport and sends keepalives when idle, so a stalled BPA or a long transfer can never cause a keepalive timeout. Commands come in two flavours with deliberately different contracts:

- `Send` carries a oneshot result and flushes — used for control messages (SESS_TERM, MSG_REJECT) where the caller needs a synchronous outcome.
- `Feed` is fire-and-forget — used for the data path (segments, acks). Per-message completion would cost an allocation and two task wake-ups per segment, fully serialized, and the completion await could not be safely raced against the reader in a select. Backpressure is the bounded command channel; write errors close the writer, which producers observe as a closed channel on their next command.

The writer flushes when its command queue runs dry, so consecutive segments stream into the transport without intermediate flushes while small tail messages never linger in the codec buffer.

`WriterHandle::reserve()` returns a `FeedPermit`: a cancel-safe, two-phase send. Reservation can be raced in a select (dropping it leaves the channel untouched), and committing the permit is synchronous. This is how the session loop writes segments while still polling the reader.

**Ingest task** (`run_ingest`): the ordered handoff to the BPA. Every XFER_ACK the session emits flows through its FIFO queue — not just final ones. The final segment of a transfer is queued as a `Dispatch` item carrying the reassembled bundle; its ack is only emitted after `sink.dispatch()` returns. Two bounds apply backpressure to the reader: a queue depth for small items, and a semaphore capping how many completed bundles may await dispatch. When either bound is hit the session loop stops draining the socket and backpressure reaches the peer through TCP — through the bounds, never by stalling the protocol loop.

### Why the session loop must not block

**On dispatch (inbound):** dispatch includes a storage write and can block on BPA ingress backpressure. If the reader awaited it inline, three things would stall behind a local disk write: acknowledgments of our own outbound transfers sitting in the TCP buffer, our outbound segment flow, and the remote sender's transfer cycle (which waits on our final ack and would otherwise include our storage latency on every bundle). With the ingest task, a pipelining peer can also stream its next transfer while the previous bundle is being stored.

**On writes (outbound):** `Session::send_segment` reserves writer capacity inside a biased select that keeps processing inbound messages. Without this, two peers sending large transfers simultaneously can fill both directions' socket buffers and deadlock: each side blocked writing, neither side reading, keepalives stopped, no timeout running.

### Transfer acknowledgment semantics

The final XFER_ACK of a transfer is a transfer of responsibility, not a transport receipt. The sending BPA deletes its stored copy of a bundle when the CLA reports the transfer complete, so this implementation interprets RFC 9174 Section 5.2.3's "fully processed" strictly: the final segment is acknowledged only after `sink.dispatch()` has returned, which in hardy-bpa means the bundle is durably stored, dedup-registered, and checkpointed.

Failure inverts safely. If dispatch fails, the ingest task exits without acknowledging, the session terminates, and the peer — which still owns the bundle — retransmits later. A crash after store but before ack produces a retransmission that the BPA's duplicate detection absorbs. The chain is at-least-once delivery with dedup, which composes to effectively exactly-once.

The sender-side matcher's `XferAck` type is named for the RFC 9174 XFER_ACK message it anticipates: each entry is the expected shape of the next acknowledgment (echoed flags, cumulative length), and the queue is popped strictly FIFO against arrivals — the code deliberately keeps the RFC's message vocabulary rather than inventing its own.

Acknowledgments are emitted in segment-arrival order, across transfer boundaries. Our own ack matcher pops expectations strictly FIFO and peers may be equally strict, so an ack for a later transfer's segment must not overtake the dispatch-gated final ack of an earlier transfer. The single FIFO ingest consumer provides this ordering by construction; it is the reason all acks route through the ingest queue rather than only final ones.

At session teardown, every terminal path converges on one epilogue: the ingest queue is closed and drained (dispatching any fully received bundles and flushing their acks), then the writer is closed. A bundle received but not yet dispatched at teardown is still delivered to the BPA; if its ack no longer reaches the peer, the resulting retransmission is deduplicated.

### Deferred forward outcomes

`Cla::forward` answers `Accepted` once the transfer passes admission, and the transfer runs to its terminal state on a spawned task: pooled-session transmit, dialing new connections as the pool allows. The outcome is reported out-of-band via `Sink::transfer_outcome` — `Completed` once the peer has fully acknowledged the transfer, `Failed` otherwise, after which the BPA re-routes the bundle. This is what lets transfers overlap: the per-transfer acknowledgment round trip does not hold the BPA's forward call, so throughput scales with the connection pool rather than being paced at one transfer per round trip.

Admission is a per-peer semaphore (`Tcpclv4Builder::max_outstanding_transfers`) bounding accepted-but-unresolved transfers, which caps the bundle bytes held by in-flight and queued transfers to each peer. When exhausted, `forward` is held unanswered — withholding the verdict is the designed flow control back to the BPA's per-peer egress poller. The scope matters: dial attempts to an unreachable peer can pin a transfer for the full connect-timeout cycle, and a shared bound would let one such peer starve admission for every other. Transfers to the same peer may complete out of order across pooled connections, and the pool's retry of a failed session is at-least-once: both are absorbed by DTN semantics and receiver-side deduplication. An unreachable-but-routed peer is re-probed per bundle — each accepted transfer spends a dial cycle before its deferred `Failed`, and the BPA re-dispatches until the bundle's lifetime expires; see [Deferred CLA Transfer Outcomes](../../bpa/docs/design.md#deferred-cla-transfer-outcomes) for why that loop is deliberately un-damped. A non-TCP address is still refused synchronously with `NoNeighbour`: that is the wrong-queue signal, while dial exhaustion is a probe result reported out-of-band.

## Session Lifecycle

Following RFC 9174 Section 3.2, session establishment proceeds through:

1. **TCP Connection**: Active entity initiates, passive entity accepts
2. **Contact Exchange**: Both peers send the 6-byte contact header ("dtn!" magic, version 4, flags)
3. **TLS Negotiation**: If both peers indicated TLS support, perform TLS handshake
4. **Session Initialization**: Exchange SESS_INIT messages with keepalive interval, segment/transfer MRU, and node ID. A peer's SESS_INIT announcing a Segment MRU or Transfer MRU of 0, which no segment or transfer fits, or a critical extension item ends the session with Contact Failure (RFC 9174 Sections 4.7 and 4.8), and so does a node ID the `node-id-auth` policy refuses (Section 4.4.4.3; see [Node ID authentication](#node-id-authentication))
5. **Established**: Bidirectional bundle transfer via XFER_SEGMENT/XFER_ACK

`contact-timeout` is one deadline over steps 2 to 4, taken once the TCP connection is established. RFC 9174 Section 4.1 bounds only the wait for the contact header; a timeout per step would let a peer renew the wait at every step and hold an accepted connection's permit for a multiple of the configured value.

One task owns an established session from there: it registers the session with the connection registry, runs it, and unregisters it when it ends. On the dialling side `connect` returns once the session is registered, so a forward that dialled finds its own session. A caller that drops `connect` part-way leaves either no session, or one that is registered and unregisters itself when it ends.

Session termination follows RFC 9174 Section 6: send SESS_TERM, continue receiving, await SESS_TERM reply, close. The implementation handles "terminations passing in the night" where both peers initiate termination simultaneously.

## Transfer Protocol

Large bundles are segmented per RFC 9174 Section 5.2.2, respecting the peer's Segment MRU (maximum receive unit). Each segment receives an acknowledgement (XFER_ACK). Transfer IDs are per-session counters; if exhaustion is imminent, the session terminates with ResourceExhaustion rather than risk ID reuse.

Peers may refuse transfers (XFER_REFUSE) for reasons including: already received (Completed), temporary overload (NoResources), or session ending (SessionTerminating). The implementation handles Retransmit by resending the bundle and Completed as a completed transfer; any other refusal fails the transfer and the session stays up, as RFC 9174 Section 5.2.4 passes a refusal up to the BPA, and a peer that is ending the session sends its own SESS_TERM. A refusal matched to the in-flight transfer clears every outstanding acknowledgment expectation for that transfer, because under RFC 9174 Section 5.2.4 the peer refuses the transfer's later segments, and any XFER_ACK it sent before refusing arrives ahead of the refusal, so none follows it. Without this, stale expectations would desynchronise the strict-FIFO ack matcher.

No transfer is longer than the peer's Transfer MRU (RFC 9174 Section 4.6). A session's `ConnectionTx`, the only way a bundle reaches the session, carries the session's Transfer MTU, the Transfer MRU its peer announced, and refuses a longer bundle without offering it to the session; the transfer fails and the session stays in its pool for the bundles it can carry. Ahead of that, `forward` refuses a bundle longer than the smallest Transfer MTU of the sessions in the pool with `cla::Error::PayloadTooLarge` before accepting it: a per-bundle error, so the dispatcher parks that bundle alone and leaves the rest of the peer's queue. A bundle accepted while no session was up fails at the `ConnectionTx` of the session the transfer dials, and the BPA's next forward of it meets the check in `forward` while that session is up. That path goes once dialling moves to the BPA, as `forward` then never accepts a bundle with no session up. The CLA does not fragment a bundle to fit.

## Configuration

`Tcpclv4::builder()` is the construction surface. `config::Config` carries the same inputs as plain data, one `Option` per builder input, and `Tcpclv4::try_from(Config)` maps it onto the builder: an absent field leaves the builder default in force, so no default is restated outside the builder. The library owns this schema and reads no files itself; `hardy-bpa-server` (a `clas:` entry) and `hardy-tcpclv4-server` (its `cla` table) both deserialize it, so the two surfaces cannot drift. The optional `serde` cargo feature adds the `Serialize`/`Deserialize` impls: kebab-case keys, unknown keys refused, and invariants carried by the field types (`NonZero` integers, `ContactTimeout`) so invalid values fail at parse. The builder's defaults are documented on each method, and `From<Config> for Tcpclv4Builder` maps a configuration onto the builder without touching a socket or a file, so `build()` stays the one effectful step. `build()` is where construction happens: listener sockets are bound (bind failures are construction errors; accepting starts at BPA registration), TLS material is loaded, and the runtime skeleton is assembled.

| Builder input | Default | Description |
|--------|---------|-------------|
| `listen(SocketAddr)` / `listen_default()` | no listeners | Adds a passive listening element, zero or more per RFC 9174 Section 2.1, bound eagerly by `build()`; `listen_default()` is the IANA-registered `[::]:4556` (Section 8.1) |
| `segment_mru(NonZeroU64)` | 16384 | Maximum segment payload size to receive, advertised in SESS_INIT; an inbound XFER_SEGMENT declaring more is rejected as it is decoded and ends the session, as is a SESS_INIT or START segment whose extension list is declared longer |
| `transfer_mru(NonZeroU64)` | 1 GiB | Maximum total bundle size to receive (assembled in memory) |
| `max_idle_connections(usize)` | 6 | Soft cap on a pool's sessions, active plus idle, per remote socket address: a busy dialable pool under it dials another session; 0 closes every session after one transfer and dials without limit |
| `max_accepted_connections(NonZeroUsize)` | 256 | Hard cap on the connections accepted at once across every listener, counted from the accept until the session ends; at the limit a listener holds one further connection and stops accepting, and dialled connections are not counted |
| `connection_rate_limit(NonZeroU32)` | 64 | Maximum incoming connections per second |
| `contact_timeout(ContactTimeout)` | 15 s | One deadline for the contact procedure, from the established connection through to SESS_INIT; the type bounds it to 1..=60 seconds (Section 4.1) |
| `keepalive_interval(KeepaliveInterval)` / `no_keepalive()` | 60 s | Keepalive proposal; disabled is the wire zero (Section 4.7) |
| `tls(TlsBuilder)` | plaintext | TLS inputs from `tls::Tls::builder()`, loaded by `build()`; `required(true)` on the TLS builder refuses sessions that do not negotiate TLS |

The keepalive SHOULD range of 30 to 600 seconds (Section 5.1.1) is advisory, so out-of-range intervals are accepted, and `build()` warns once for the interval it builds with.

## Integration

### With hardy-bpa

Implements `hardy_bpa::cla::Cla` trait. The BPA provides a `Sink` for dispatching received bundles and registering discovered peers. When SESS_INIT names the peer, the session's pool registers it as an adjacency via `sink.add_peer()`, keyed by the pool's remote address, unless the pool is an inbound one for a node a dialled pool already serves (see [Peer identity](#peer-identity)).

### With hardy-bpa-server

When compiled with the `tcpclv4` feature, the BPA server runs TCPCLv4 in-process without gRPC overhead.

### With hardy-tcpclv4-server

A standalone application linking this library with hardy-proto for gRPC connectivity to a remote BPA instance.

## Dependencies

| Crate | Purpose |
|-------|---------|
| hardy-bpa | CLA trait definition |
| tokio, tokio-rustls | Async runtime and TLS |
| tokio-util | Framed codec I/O |
| rustls | TLS implementation; PEM certificates and keys parsed via its `pki_types` re-export |
| x509-cert | Decodes the peer certificate's subjectAltName for its NODE-IDs, which rustls-webpki skips, recognises a DER file in the CRL directory as a CRL, and reads each CRL's scope, CRL number and thisUpdate |
| tower | Service pattern for listener middleware |

## Future Work

- **Session Extensions**: Currently rejects all critical extensions per RFC 9174 Section 4.8
- **Transfer Extensions**: No transfer extensions have been published as of RFC 9174; support can be added when specifications emerge
- **Outbound transfer pipelining**: A session completes each outbound transfer (fully acknowledged) before accepting the next, so per-session goodput is bounded by one bundle per round trip, and so is per-peer goodput when the only sessions to a peer are ones it dialled (see [Peer identity](#peer-identity)). RFC 9174 Section 3.7 explicitly permits pipelining transfers without waiting for acknowledgments. A transfer window is blocked on the BPA egress-policy work supplying more than one in-flight forward per peer; the strict-FIFO ack matcher and ingest ordering already generalise across concurrent transfers
- **Priority queues**: Exposing `Cla::queue_count()` priority queues, most likely mapped to parallel sessions per peer — RFC 9174 Section 3.2 names multiple sessions as the interleaving mechanism, and strict priority on a single session would conflict with the no-interleaving rule
- **The refusal cause under native ingress streaming**: The session reassembles a transfer before dispatching it, so a BPA refusal can only mean a bundle over the cap, which it answers with XFER_REFUSE `NotAcceptable`. Once segments dispatch as they arrive, a transfer cut short is refused too, and RFC 9174 Section 5.2.3 gives that case its own code, `Retransmit` (0x03). `cla::Acceptance::Refused` carries no cause, so the session cannot choose between them; the native-streaming leg settles how a cause reaches the CLA
- **Peer identity**: one node per pool, and pools keyed or coalesced by authenticated node ID; see [Peer identity](#peer-identity) and [Node ID authentication](#node-id-authentication)
- **Dialling moves to the BPA's dial subsystem**: `Tcpclv4::connect` becomes the CLA's registered dial capability and `forward` stops dialling an address with no session ([`dial_on_demand_plan.md`](../../bpa/docs/dial_on_demand_plan.md))
- **Peer size limits in routing**: The BPA is told a peer's Transfer MRU only in the error of a refused forward, and retains nothing. Passing it with `add_peer` would let routing pick a peer that can carry the bundle, or fragment it (RFC 9171 Section 5.8); no standard defines how a CLA reports such a limit
- **Uniform writer-task tracking**: The active-side writer task is spawned on the CLA task pool while the passive-side writer is not, so unregistration does not wait for passive writers to finish their final flush

## Standards Compliance

- [RFC 9174](https://www.rfc-editor.org/rfc/rfc9174.html) - Delay-Tolerant Networking TCP Convergence-Layer Protocol Version 4

## Testing

- [Test Plan](test_plan.md) - Session lifecycle and protocol message handling
