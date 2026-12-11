# hardy-dns Design (DRAFT)

Shared DNS resolution, DNSSEC outcomes, caching and DNS-based service discovery for Hardy components.

> **Status: draft for review.** Proposes a new crate, `hardy-dns`, that gives Hardy components one interface to the DNS and a first backend behind it. Nothing here is implemented. The crate is the DNS layer beneath the resolver of the dial-on-demand subsystem ([`dial_on_demand_plan.md`](../../bpa/docs/dial_on_demand_plan.md)), which owns demand, dialling, relay routes and alternate EIDs; this document does not repeat that design. Once the crate is implemented, this document becomes its design document: the draft marker is removed, and the Implementation Programme, the Open Questions and the Testing list are retired or moved to the test plans.

## Design Goals

Several Hardy components need DNS, and none has a shared way to use it:

- **TCPCLv4 discovery.** [draft-ek-dtn-ipn-arpa-03](https://datatracker.ietf.org/doc/html/draft-ek-dtn-ipn-arpa-03) finds the TCPCLv4 endpoints of an `ipn` node by SRV records under `N.A.ipn.arpa.` (Sections 3.1 and 3.2). Its next revision moves to SVCB records and extends the naming to the `iac` and `imc` schemes. The dial-on-demand plan puts this lookup in `bpa-server`'s resolver, on top of `hardy-dns`.
- **Configured peers.** `tcpclv4-server` resolves each configured peer with the system resolver (`tokio::net::lookup_host`) and dials the first address only. It sees no SRV records, no DNSSEC state and no TTLs.
- **Requirement 6.1.4.** [`requirements.md`](../../docs/requirements.md) asks for an API that resolves EIDs to CLA addresses, for example by DNS for TCPCLv4. None exists.
- **Later consumers.** A DTN Peering Protocol (DPP) speaker needs SVCB discovery and secure TLSA records at an administrative-domain name ([DPP -02](https://datatracker.ietf.org/doc/html/draft-taylor-dtn-dpp-02), Section 4). An HTTP gateway and diagnostic tools need ordinary lookups.

The crate gives these users one implementation of DNSSEC handling, alias processing, caching and SRV selection, so that none of them writes its own.

The design goals are:

- **Generic below, BP-aware above.** A general DNS user never constructs an EID or a CLA address. A BP user never repeats DNSSEC, alias, cache or service-selection code.
- **Honest outcomes.** Every result says what the DNS said (records, NXDOMAIN, NODATA) and how far it can be trusted (the DNSSEC validation state). A failure is never an empty answer.
- **A small, stable interface over a replaceable backend.** An existing DNS implementation does the message processing and validation. Backend types do not appear in the crate's public interface, so a backend upgrade does not break Hardy's API.
- **Bounded work.** A lookup, and every dependent lookup it starts, runs within one deadline and one work budget.

The constraints are:

- **`std` and Tokio.** The crate is not `no_std`. `bpa` defines the resolver trait of the dial-on-demand subsystem and stays `no_std`; `bpa-server` implements that trait over `hardy-dns`, so no DNS type crosses into `bpa`.
- **No dependency on `hardy-bpa`.** The BP naming module converts from `hardy-bpv7`'s `Eid` and `IpnNodeId` behind an optional feature.
- **32-bit targets.** Hardy targets 32-bit platforms, so wire-derived lengths and counts follow the workspace rule for `u64` conversion.

## Decisions at a glance

1. **One crate, in layers:** a record-oriented resolver, a cache, service-discovery helpers, and BP naming with the TCPCLv4 discovery binding.
2. **Every helper is built on one generic query operation.** It takes any owner name and any record type, and keeps record data it cannot decode.
3. **Every lookup is validated, and each query chooses which results it accepts.** Each result reports the level it reached, from secure to bogus. A query's DNSSEC disposition accepts secure results only ("require secure"); also results that are provably insecure, outside every trust anchor, or accepted by local policy ("allow insecure", the default); or everything ("ignore"). A result the query does not accept is returned as rejected, with the reason.
4. **Results are candidate sets, and selection is a separate step.** Addresses stay grouped under the service record that produced them.
5. **Validation state and lifetime are kept per dependency**, so one record's expiry or failure does not discard unrelated candidates.
6. **One cache per resolver context, which is the backend's own.** The crate adds no second record cache.
7. **The backend sits behind an adapter.** Hickory is the first backend to evaluate. The crate owns its public types.
8. **The BP naming rules live in one module**, keyed by scheme, allocator and number, because the draft that defines them is still changing and will cover `iac` and `imc` names as well as `ipn`.
9. **Location and authorization are separate results**, so that DPP and later users can look up authorization data at a name independent of where the service is.
10. **The wall clock used for validation is injectable, and a wrong clock fails closed.** There is one clock for the process, and the crate never loosens validation because the clock may be wrong.
11. **Telemetry goes through the `metrics` and `tracing` facades**, with no query name in any metric label.
12. **Local network changes happen after validation.** NAT64 synthesis is done locally from validated A records, each local zone has its own trust anchor or an explicit policy, and upstream filtering is reported as such.
13. **One context per provisioning domain.** Candidates record their context, and network-provided settings can change at runtime. Running several domains at once is deferred.

## Architecture Overview

```text
 consumers:  bpa-server resolver   tcpclv4-server   DPP speaker   tools
                     │                   │               │          │
             ┌───────┴───────────────────┴───────────────┴──────────┴───┐
 hardy-dns   │ BP naming + TCPCLv4 discovery binding                    │
             │ service helpers: SRV, SVCB, TLSA, candidate selection    │
             │ resolver context: query, DNSSEC disposition, deadline    │
             │ cache (the backend's), request coalescing, bounds        │
             └───────────────────────────┬──────────────────────────────┘
             backend adapter             │  (Hickory first)
                                         ▼
                        upstream resolvers / local zones
```

A **resolver context** is the unit of configuration and sharing, and it models one provisioning domain. It has a name, and it holds the upstream servers, the transport settings, the trust anchors, the local-zone table, the NAT64 prefix, the usable address families, the cache and the resource limits. `bpa-server` builds one context and passes it, shared, to every in-process consumer, so that CLAs, the dial subsystem and other services share one cache. A component in another process builds its own context. No DNS RPC service is added.

The **query operation** takes a question (an absolute owner name, a record type and a class) and query options (the DNSSEC disposition and a deadline). It returns an answer with the outcome, the records, the alias chain, the validation level and an expiry, or a typed error. "Record-oriented" here means a DNS operation without BP interpretation. It can take several exchanges with upstream servers to follow aliases or to validate.

The **service helpers** compose queries. An SRV lookup queries the service name, then the address records of each target, and returns a candidate set. A TLSA lookup returns the record set at a name the caller supplies. A selection helper turns an SRV candidate set into an attempt order.

The **BP naming module** turns a BP name (a scheme, an allocator and a node or group number) into its DNS name, applies the public-scope rules, and builds the discovery query for a convergence layer. It is the only part of the crate that knows about Bundle Protocol.

The consumers own everything after the lookup: which candidate to dial, how to authenticate the session, which routes to install, and when to look again.

## Key Design Decisions

### One crate with internal layers

The resolver, cache, service helpers and BP naming are modules of one crate. No consumer needs one layer without the one below it, so separate crates would add versioning work and help no one.

Rejected alternative: a crate for each layer. It allows a consumer to depend on SRV parsing without the network backend, but no such consumer exists.

### A generic query beneath every helper

The base operation accepts any owner name and any record type code, including types the crate does not decode, and returns undecoded record data as it arrived. The helpers for A, AAAA, SRV, SVCB and TLSA all call that operation.

This keeps the cache, the validation logic and the resource bounds in one path. It also lets a later user add a decoder for a new record type (for example a future DPP authorization record, which DPP -02 Appendix C discusses but does not specify) without a change to the resolver or the cache.

A literal single-message exchange, which sends one query to one server and returns the raw response, is not part of this operation. A diagnostic tool that needs one can have it as a separate function later.

### Every lookup is validated, and the disposition is a threshold

When the context has trust anchors, it validates every lookup, whatever the caller asked for. Each RRset carries a validation state, and each answer and each candidate carries the level it reached: the weakest state among the records it depends on. The level is the lowest disposition that would accept the result. The states are those of RFC 4035 Section 4.3, with two additions:

- **Secure, insecure and bogus**, as RFC 4035 Section 4.3 defines them.
- **Indeterminate**, in the sense of RFC 4035 Section 4.3: a trust anchor covers the name, but the resolver could not obtain the DNSSEC records it needed to decide whether the RRset should be signed.
- **No trust anchor**: no configured trust anchor covers the name. RFC 4033 Section 5 also calls this case indeterminate, and describes it as the default mode. The crate keeps it apart because its risk is different. With a root trust anchor, it occurs only in a context that has no trust anchors, or for a name outside a context's private trust anchors.
- **Local policy**: unsigned data from a local zone that the context accepts by explicit policy ([Local namespaces](#local-namespaces-are-context-configuration)). It is not the result of successful validation.

Each query carries a DNSSEC disposition, which is a threshold on that level:

| Disposition | Secure | Insecure | No trust anchor | Local policy | Indeterminate | Bogus |
| --- | --- | --- | --- | --- | --- | --- |
| Require secure | accept | reject | reject | reject | reject | reject |
| Allow insecure (the default) | accept | accept | accept | accept | reject | reject |
| Ignore | accept | accept | accept | accept | accept | accept |

"Allow insecure" is the standard behaviour of a validating resolver. It accepts secure answers, provably insecure answers, and answers that no trust anchor covers. A bogus answer is refused and cached as a failure (RFC 4035 Section 4.7, RFC 9520), and it is never retried without validation. An indeterminate answer is refused as well. Under a covering trust anchor, a forwarder that drops DNSSEC records or an on-path attacker can make those records unobtainable, and accepting that state would let either of them turn validation off. Indeterminate is reported apart from bogus because its usual cause is transient, such as an unreachable server; it is cached as a failure for a short time and then retried.

An operator who knows that a public zone is signed wrongly can add a negative trust anchor for a limited time (RFC 7646 Section 2.1). The resolver never adds one on its own, and never loosens its rules on its own. This matches draft-ek-dtn-ipn-arpa-03 Section 5.2.1: BP agents SHOULD validate, a secure-only policy is not required, and a known validation failure does not lead to automatic acceptance of the same data.

Insecure means provably insecure: a signed parent proves by authenticated denial that the child zone has no DS record. Records without signatures in a zone whose parent has a DS record are bogus. Under "allow insecure", stripping the signatures or blocking the DNSSEC records therefore cannot make forged data acceptable, although it can still deny service. A zone signed only with algorithms the validator does not support is treated as unsigned, which makes it insecure (RFC 4035 Section 5.2).

A result below the threshold is not dropped. It is returned apart from the accepted results, as rejected, with its level and the dependency that set it. A consumer can then tell "nothing is advertised" from "something is advertised and the policy refused it", which changes how long it waits before it asks again. The threshold can also save work: under "Require secure" the crate does not look up the addresses of a target whose SRV record is already insecure, and reports that candidate as not resolved because it is below the threshold. The threshold never changes the levels that are reported. A diagnostic caller uses "Ignore" to have everything resolved.

A bogus RRset fails what depends on it and nothing more. A bogus SRV or SVCB RRset, or a bogus CNAME at the query name, fails the whole lookup. A bogus address RRset fails the candidate whose target it belongs to, and the other candidates stay usable. A validating resolver gives the same result, because it judges each RRset on its own.

The disposition is set per query because one process has users with different needs. TCPCLv4 discovery under ipn.arpa can accept insecure answers. A DPP speaker needs secure TLSA records for key authorization. A diagnostic tool wants to see bogus data and why it failed. A per-context policy would make each of these users build its own context, with its own cache.

Validation costs extra queries for the DS and DNSKEY records at each zone cut. ipn.arpa lookups share most of them (the root, `arpa.`, `ipn.arpa.` and the allocator's zone), so the cost is small once the cache is warm, and the deadline and work budget bound the cost when it is cold. A context with no trust anchors does not validate and reports every result at the "no trust anchor" level. A "Require secure" query to such a context fails at once with a capability error.

Validation means that the resolver establishes the validation state itself, or gets it from an upstream validating resolver that the context explicitly trusts, over a protected channel. Setting the DO bit only asks for DNSSEC records. An AD bit from an untrusted upstream is not evidence (RFC 4035 Sections 4.3 and 4.9). When a trusted upstream validates, a bogus answer arrives as SERVFAIL. The crate can tell it apart from other failures only when the upstream sends an Extended DNS Error (RFC 8914), such as "DNSSEC Bogus" or "Signature Expired". A clear AD bit does not say whether the name is provably insecure or outside the upstream's trust anchors. "Allow insecure" accepts both, and the crate reports the weaker, "no trust anchor".

Rejected alternatives:

- **One DNSSEC policy per resolver context.** It is simpler to cache, but it forces a separate context and cache for each policy in one process.
- **Return the levels only, and let each caller filter.** Every caller would repeat the same acceptance rules, and a caller that forgets to filter accepts bogus data. The threshold gives every caller the same rules and a safe default, and the result still reports the levels.
- **Validate only when the query asks for it.** "Ignore" lookups would save the validation queries, but the cache would then hold unvalidated RRsets beside validated ones, and every validating query would have to check which kind it found.

### An injectable wall clock

Signature validation compares the current time with the inception and expiration times of each RRSIG (RFC 4035 Section 5.3.1). A DTN node may run for long periods without a reliable time source. The wall clock is therefore injectable, with the system clock as the default. It is set once for the process, not for each context, for the reason given below. Hardy has no clock interface to reuse: `bpa` and `hardy-bpv7` read the system clock directly. The crate's clock returns an `OffsetDateTime` from the `time` crate, which the rest of Hardy uses.

A wrong clock breaks more than secure answers. Proving a zone insecure needs the parent's signed denial of a DS record. Once the clock is outside the validity period of the root's signatures, every lookup under that trust anchor is bogus, unsigned zones included. Under "allow insecure", such a node resolves only the local zones that do not depend on that anchor. The crate fails closed in this case: it does not loosen validation on its own. An operator who must run without a trustworthy clock chooses "ignore", or a context without trust anchors, explicitly. The warnings for signature validity failures ([Telemetry](#telemetry-through-the-metrics-and-tracing-facades)) make the cause visible.

Cache ageing, deadlines and back-off use Tokio's monotonic clock, so tests drive them on the paused clock.

Hickory reads the validation time from the timer of its runtime provider, and its default timer reads the system clock. The adapter gives Hickory a runtime provider that delegates to Tokio and whose timer reports the crate's clock. The timer reports the time through an associated function: a function that belongs to the type and takes no value, like a C++ static member function. The clock is therefore chosen by type, which gives one wall clock for the process. A test that needs its own clock defines its own timer type, so tests share no state. Hickory also uses this timer for request signing and in its UDP client, so the injected clock reaches those paths too.

Rejected alternative: the system clock only. Tests would need fixtures signed relative to the real time, and a deployment with a better time source than the system clock could not use it for validation.

### Results are candidate sets, and selection is separate

A discovery lookup returns every advertised alternative, with its grouping. An SRV candidate keeps its priority, weight, target name and port, the outcome of its address lookups, and the validation state and expiry of each record it depends on. Addresses stay under the target that produced them. Selection is a separate step that returns an attempt order, and it takes an injectable random source so tests are deterministic.

The grouping matters for SRV weights. For example, this answer has three alternatives, not six:

| Target | Priority | Weight | Addresses |
| --- | ---: | ---: | ---: |
| `relay-a.example.` | 10 | 50 | 3 |
| `relay-b.example.` | 10 | 50 | 1 |
| `backup.example.` | 20 | 0 | 2 |

The two primary targets have equal weight. If their four addresses were flattened into one equally weighted list, `relay-a` would get three attempts in four, against the weights the zone set. Selection follows RFC 2782: priority tiers first, then weighted random choice within a tier, with zero weights handled as the RFC describes. The consumer then tries the addresses of a chosen target, in turn or in the manner of Happy Eyeballs (RFC 8305). Because the consumer gets the whole set, it may also race several candidates under a policy of its own. The dial-on-demand plan walks candidates in order today, and the candidate set leaves room for a racing policy later.

The cache holds the candidate set, not one chosen order. Each selection call makes a new order, so SRV weights apply to every attempt and one order is not replayed for a whole TTL. This matches the dial-on-demand plan, which asks the resolver for a fresh order on each dial.

A candidate carries its target name as well as its addresses, because the name is the identity context of the connection. For TCPCLv4 it is the TLS server name (RFC 9174 Section 4.4.3) and the DNS-ID reference identifier (RFC 9174 Section 4.4.4.2).

SVCB has different selection and alias rules from SRV (RFC 9460), so it has its own candidate type: service priority, effective target, service parameters, and whether each address came from an address record or a hint. The crate does not invent an SRV weight for SVCB. Priorities from different lookups (for example from SRV for TCPCLv4 and SVCB for another convergence layer) are not comparable, so any order across lookups is consumer policy (draft-ek-dtn-ipn-arpa-03 Section 3.5).

SVCB is the discovery record of the next revision of the ipn.arpa draft, so the SVCB candidate lands with the first discovery work (D2). An SVCB candidate keeps every service parameter, including keys the crate does not decode, as a key number and its value. A BP-specific parameter, such as one that carries the EID of the target, can then be read by the BP naming module before the parameter has an assigned key or a decoder of its own. An EID read from a record is zone data with the validation state of its RRset. It tells the consumer which node the zone says is at the target. The consumer checks whether the session reached that node against what the convergence layer reports: the peer certificate or the TCPCLv4 SESS_INIT node ID. DNS-level authentication of the target authenticates only the host name (draft-ek-dtn-ipn-arpa-03 Section 5.3).

Rejected alternative: a flat list of addresses in priority order. It is simpler to consume, but it distorts the weights and gives the whole list one lifetime.

### Validation state and lifetime per dependency

A candidate depends on several records: aliases at the query name, the SRV RRset, and the address records of its target. Each has its own validation state and expiry. The crate keeps them per dependency and gives each candidate the earliest expiry among the records it depends on. When one target's address records expire or fail, the other candidates stay usable.

A secure SRV record does not make its target's address records secure. Addresses from the additional section of a response are not used as secure until they are validated in their own right.

Alias rules depend on the record type. RFC 2782 lets the SRV query name be reached through a CNAME, but does not let an SRV target be an alias. The helpers apply the rule for the record type in use.

Rejected alternative: one validation state and one TTL for a whole result. It is simpler, but it either overstates trust or discards good candidates.

### Distinct outcomes, and no silent truncation

A query result is a positive answer, NXDOMAIN or NODATA. A negative answer keeps its validation state and its negative-caching TTL (RFC 2308). A failure, such as a timeout, a SERVFAIL response, a validation failure or an exceeded bound, is a typed error, not an empty result.

A discovery result distinguishes:

- no advertisement (NXDOMAIN or NODATA at the service name);
- candidates that exist but are below the query's DNSSEC threshold, each with its level;
- a service explicitly declared unavailable (a single SRV record with target `.`, RFC 2782);
- candidates whose parameters the consumer's profile does not support;
- a partial result, where some targets resolved and some failed, with each failure kept beside the usable candidates;
- a lookup failure.

These map onto draft-ek-dtn-ipn-arpa-03 Section 4.1, which separates "no service advertised" from "the lookup did not complete". A failed or unresolved candidate is never treated as an authenticated statement that a service is absent. When a bound stops the work, the result says so; the crate never truncates a candidate set without a mark.

### One cache per context, the backend's own

Each resolver context has one record cache. Where the backend's cache has the required behaviour, the crate wraps its controls and adds no second RRset cache, because two caches can disagree about what is fresh and what is validated. A small cache of parsed discovery results may sit above it, provided that it tracks the records each result depends on and never extends their lifetime.

Cache identity includes the question and the context that gives it meaning: local zones, upstream policy and trust anchors. Two contexts never share entries.

The cache coalesces identical concurrent queries, so many waiting bundles for one node cause one lookup. It bounds its size, queued work, alias depth, address expansion and active queries. When one caller cancels, work that another caller still waits for continues. Negative answers are cached for their TTL, and resolution failures for a short time (RFC 9520). Retry and back-off policy above that belongs to the consumer: draft-ek-dtn-ipn-arpa-03 Section 4.1 leaves retries to the BP agent's policy, and the dial-on-demand subsystem already owns per-EID back-off.

Cache expiry controls the reuse of DNS data only. It does not close a session, withdraw a route or discard a bundle (draft-ek-dtn-ipn-arpa-03 Section 4.2). Each consumer owns those decisions. Because each candidate carries its own expiry, a consumer may tie a relay route's lifetime to the relay's adjacencies, to the expiry of the candidates that advertise the relay, or to both, as the dial-on-demand plan does.

By default a lookup uses fresh data. Continued use of expired data during a disruption is open question 1.

The first public cache surface is configuration (size limits) and a way to clear the cache. Statistics come through the crate's metrics. A pluggable storage trait waits until a second implementation or a persistence need exists. Consumers cannot insert data marked as validated into the cache.

Rejected alternative: a cache in `hardy-dns` above the backend's cache. It would double the memory and add a second source of truth for freshness and validation state.

### The backend behind an adapter, and owned public types

An existing DNS implementation does the wire processing, transport and DNSSEC validation. Hickory is the first backend to evaluate: it is pure Rust, it runs on Tokio, it reads the system resolver configuration, and it implements DNSSEC validation.

The crate owns the types in its public interface: names, questions, answers, outcomes, validation states, errors, candidates, and decoded A, AAAA, SRV, SVCB and TLSA data. Undecoded record data is kept as type code and bytes, and undecoded SVCB parameters as key number and value. Hickory has made breaking API changes in most minor releases, so exposing its types would make every Hickory upgrade a breaking change for Hardy. The crate decodes only the SVCB parameters that discovery uses (`mandatory`, `alpn`, `port` and the address hints) and keeps the rest raw.

The backend spike must show that the backend preserves what this design promises. In particular:

- the validation state of each RRset, through Hickory's `Proof`, including the difference between insecure, bogus and indeterminate;
- which cases Hickory labels `Proof::Indeterminate`, which it ranks below `Proof::Bogus` and uses as its default, and how the adapter tells a name with no covering trust anchor from records that could not be obtained;
- whether Hickory accepts a trust anchor for a local zone nested under the root's, and how it combines their results;
- that the validation time comes from the runtime provider's timer (in Hickory 0.26, `Time::current_time()` on the `Timer` type of `RuntimeProvider`, given to `Resolver::builder_with_config`) on every validation path;
- NXDOMAIN and NODATA as distinct outcomes, with the SOA and the negative TTL;
- that a bogus RRset is reported with its state and does not fail unrelated RRsets of the same lookup;
- whether concurrent identical queries are coalesced, or whether the crate must do it;
- the control it gives over cache size, clearing and per-zone upstreams;
- whether Hickory reports why a signature failed, so that validity-time failures can be counted apart from other validation failures;
- whether Hickory's `metrics` feature and the workspace use the same `metrics` version (0.24 and 0.25 when this was written), which decides whether Hickory's cache metrics are exported;
- that validating queries set the CD bit, so that a DNS64 upstream does not synthesize;
- that the adapter's runtime provider can bind the sockets for upstream queries to a source address or interface;
- that Hickory's own address strategy (`LookupIpStrategy`, for `lookup_ip`) does not affect the A and AAAA queries that target expansion makes;
- dependency size, supported platforms, feature combinations, and the workspace's Rust version.

Rejected alternatives:

- **Expose the backend's types.** It is less code, but it couples Hardy's API to the backend's release cycle.
- **The system resolver** (`getaddrinfo`, as `tcpclv4-server` uses now). It returns addresses only: no SRV, no SVCB, no validation state and no TTL.
- **A DNS implementation of Hardy's own.** It would repeat a large and security-sensitive body of work that exists already.

### Telemetry through the `metrics` and `tracing` facades

The crate emits metrics through the `metrics` crate and traces and log events through `tracing`, as `bpa` and `tcpclv4` do. It does not depend on OpenTelemetry or on `hardy-otel`. A binary such as `bpa-server` can install `hardy-otel`, which exports both as OTLP. A facade is a crate that defines the recording calls and leaves the choice of backend to the program, much as SLF4J does in Java; a library that uses one stays usable in a program that exports nothing.

Metric names start with `dns.`, after the crate-prefixed dotted names that Hardy uses (`tcpclv4.session.established`), and their units and descriptions are registered once when a context is built. The metrics count lookups by outcome and validation level, results rejected by the DNSSEC threshold, validation failures, deadline and bound exhaustion, and coalesced requests, and measure lookup duration. Labels take only values from small fixed sets, such as the disposition, the level, the outcome and the record type.

A query name is never a metric label. Names are unbounded, so as labels they would create an instrument per name, and they reveal which nodes a node communicates with (draft-ek-dtn-ipn-arpa-03 Section 5.4). Names appear only in debug-level trace events.

Each lookup is a span, with a child span for each query it depends on, behind an `instrument` feature as in `tcpclv4`. Two conditions are logged at warn level, with rate limiting:

- **A bogus result**, with the zone that failed. It can be an attack or a signing error, and an operator needs to see either.
- **Signature validity failures across unrelated zones.** A run of signatures that are not yet valid or already expired, from zones that share no signer, points to a wrong wall clock more than to an attack. These failures are also counted apart from other validation failures, so that a dashboard can tell a clock problem from a signing problem.

Hickory emits its own `tracing` events, which reach the same subscriber because the workspace and Hickory use the same `tracing` version. The default log filter keeps them at warn level. Hickory's `metrics` feature counts cache hits and misses, outgoing queries and cache size, which the adapter cannot observe from outside the cache. Each version of the `metrics` facade has its own global recorder, so Hickory's metrics reach the exporter only when Hickory and the workspace use the same version.

Rejected alternative: a dependency on `hardy-otel` in the crate. It would tie every consumer, the out-of-tree ones included, to Hardy's exporter, for no gain over the facades that the exporter already reads.

### Local namespaces are context configuration

draft-ek-dtn-ipn-arpa-03 keeps Allocator Identifier zero and the Experimental Use allocators (`0x40000000` to `0x7FFFFFFF`) out of the public ipn.arpa hierarchy (Section 7.2), and expects operators to serve them from local servers by ordinary DNS administration (Section 4.3). A context therefore has a table of local zones. Each entry names a zone and the servers that answer for it, and says how its answers are trusted, in one of two ways (Section 4.3):

- **A signed local zone with a trust anchor of its own.** RFC 6303 Section 7 advises sites that use locally served namespaces to sign them and configure their own trust anchors. The local anchor is nested under the root's anchor, and the validator accepts success through either anchor (RFC 6840 Section 5.10 and Appendix C.2, "Accept Any Success"). Answers can then be secure, so a DPP speaker that requires secure TLSA records works in a deployment under allocator zero.
- **Unsigned local data accepted by explicit policy.** Answers carry the "local policy" level. "Allow insecure" accepts them and "require secure" does not, because acceptance by policy is not successful DNSSEC validation.

A query for a name under a local zone stays within that zone's scope: if local resolution fails, the query fails, and it is never sent to public DNS (Section 4.3).

Local zones do not use negative trust anchors. RFC 7646 Section 2.1 says a negative trust anchor "MUST only be used for a limited duration" and must not be added automatically, so it is an operator's temporary remedy for a public zone, not permanent configuration. With negative trust anchors alone, local data could never be secure.

Local-scope names that are not DNS (mDNS, a hosts table, a pre-shared manifest) stay out of `hardy-dns`. The dial-on-demand plan gives their composition to the resolver in `bpa-server`.

### Local network changes happen after validation

Some networks change DNS answers, and a validating client must not accept a changed answer as validated. The crate never weakens validation for a network. It handles such a network in one of three ways.

**A local transformation after validation.** DNS64 (RFC 6147) synthesizes an AAAA record for a name that has only A records, from the A record and the network's NAT64 prefix (RFC 6052). A synthesized record has no valid signature, so a client that accepted it would see every signed name of that kind as bogus. The crate follows the practice for validating nodes (RFC 6147 Section 5.5, RFC 7050): it sets the CD bit, so that a DNS64 server does not synthesize, validates the real A records, and synthesizes locally.

Synthesis happens in the service helpers, when a target is expanded into its addresses, and never in the generic query, which keeps reporting what DNS said. A synthesized address is marked with the A record and the prefix it came from. It has the validation level of the A RRset, and the prefix is a dependency of its own, usually unauthenticated: a PREF64 option in a Router Advertisement (RFC 8781) carries no proof. With the Well-Known Prefix, the crate does not synthesize from the IPv4 addresses that RFC 6052 Section 3.1 excludes; that restriction does not apply to a network-specific prefix. A DNS64 server that ignores the CD bit can still return synthesized AAAA records, and for an unsigned name they validate as insecure. An AAAA address inside the context's known NAT64 prefix is therefore marked as synthesized by the network, so a consumer can tell it from a real address. The consumer may race synthesized IPv6 addresses against native IPv4 addresses (RFC 8305 Section 7).

The NAT64 prefix belongs to a network, so it is an input to the context. It comes from configuration, or from the platform, which reads a PREF64 option from the operating system and passes it in, and it can change at runtime. Discovery of the prefix through `ipv4only.arpa` (RFC 7050) is DNS, so the crate can implement it with the context's own resolvers. It is the lowest priority in the programme.

**An explicit exception in the context.** Some locally served zones are insecure delegations in the public tree by design, such as `home.arpa` (RFC 8375), and their answers validate as insecure with no help. Others conflict with the public tree, such as allocator zero under ipn.arpa, whose absence the signed public zone proves, or a split-horizon view of a signed zone. These need a local-zone entry with a trust anchor of its own or an explicit acceptance policy ([Local namespaces](#local-namespaces-are-context-configuration)). An isolated network that runs its own signed root needs its own trust anchor, which the context holds.

**Upstream interference reported for what it is.** A filtering resolver, a response policy zone or a captive portal rewrites answers, and a rewritten answer fails validation. When a trusted upstream gives the reason in an Extended DNS Error ("Blocked", "Censored" or "Filtered", RFC 8914), the crate reports the result as filtered by the network's resolver, apart from bogus results. Captive-portal detection (RFC 8910) is not the crate's concern. Whether an upstream is trusted is itself a property of the network, which can announce its resolvers, encrypted ones included, through DNR (RFC 9463) or DDR (RFC 9462).

Rejected alternative: rely on the network's DNS64 synthesis. It needs no prefix, but a synthesized AAAA record fails validation for every signed name, so on a network with only IPv6 and NAT64 those names have no usable IPv6 address under "allow insecure". For an unsigned name, a synthesized record validates as insecure and cannot be told apart from a real AAAA record.

### One context per provisioning domain

A provisioning domain is a consistent set of network configuration: source addresses, resolvers, NAT64 prefix, search domains and trust (RFC 7556). A Hardy node can reach the network through several, for example a ground-station LAN, a satellite modem and a cellular link. Mixing them fails in known ways. A name resolved by one domain's resolver and dialled through another domain's link can reach the wrong host. A NAT64 prefix applied on the wrong link gives addresses that do not route. One cache shared by two split-horizon views gives one view's answers to the other.

A resolver context already isolates configuration and cache, so a context models one provisioning domain. Each context has a stable name. Every candidate records the context it came from, and the name is a metric label, which stays bounded because a node has few domains. The settings that a network provides (resolvers, trust in an upstream's AD bit, the NAT64 prefix, the usable address families) can change at runtime, and a change clears the cache entries that depend on it. The wall clock is the only process-wide state.

A context also has a setting for the address families it can use, which decides the address queries made when a target is expanded. The crate queries AAAA records when the context has IPv6 connectivity, and A records when it has IPv4 connectivity or a NAT64 prefix: a node with only IPv6 on a NAT64 network still needs A records to synthesize from. The platform works out which families the domain can use, as `getaddrinfo`'s `AI_ADDRCONFIG` flag does from the configured addresses, including whether the operating system allows sockets of a family at all, and passes the result in. Like the NAT64 prefix, the setting can change at runtime.

A candidate records a family that was not queried ("AAAA not queried: the context has no IPv6"), so a consumer can tell an address that does not exist from one that was not asked for. When both families are in use, the crate sends both queries at once, and the order of connection attempts stays with the consumer (RFC 8305). Hickory's own address strategy applies only to its address-lookup operation, which target expansion does not use. Hickory opens every socket through its runtime provider, so the adapter's provider, which already supplies the clock, can also refuse a family the domain lacks; no further abstraction is needed.

A candidate from one domain must be dialled through that domain, so a dial capability binds the connection to the domain's source address or interface. `Tcpclv4::connect` then needs that address or interface as well as the target name. Where several domains can reach a node, the dial-on-demand resolver asks each context and composes the results, as it composes DNS with its other sources. The Hickory runtime provider that supplies the clock also creates the sockets for upstream queries, so it can bind them to a domain's interface.

The first implementation runs one context, built from the host's default network configuration. Running several domains at once, learning them from the operating system (RFC 8801), binding dials to a domain in the CLAs, and composing results across domains are deferred (open question 5). The commitments above are made in the first version because they cost little now and would be expensive to add later.

Rejected alternatives:

- **One context for every link.** It is the simplest, but it mixes resolvers, prefixes and cached views from different networks.
- **Choose the domain after resolution, from the routing table.** The routing table picks a link for the chosen address, but the address may have come from another domain's resolver, prefix or view.

### BP naming rules in one module

The BP naming module holds every rule that comes from the DNS discovery draft. For draft-ek-dtn-ipn-arpa-03 these are:

- **Naming.** An `ipn` node ID with Allocator Identifier A and Node Number N maps to `N.A.ipn.arpa.`, each number in decimal without leading zeroes. The allocator label is always present, so `ipn:16384.345` maps to `16384.0.ipn.arpa.` (Section 3.1).
- **Node identity only.** The service number is not part of the name. `ipn:978879.2.7` and `ipn:978879.2.9` both map to `2.978879.ipn.arpa.`, and lookups and coalescing use the node name.
- **Refused inputs.** The Null `ipn` URI and LocalNode `ipn` URIs are never looked up (Section 3.1). A `dtn` EID has no DNS mapping in this draft and is refused.
- **Public scope.** In a context with no local zone for them, names under allocator zero or an Experimental Use allocator are not sent to public DNS (Section 7.2).
- **The TCPCLv4 binding.** The service name is `_dtn-bundle._tcp.N.A.ipn.arpa.`. There is no fallback to address records at the base name (Section 3.2).

The next revision of the draft, now in preparation, changes two of these:

- **One allocator numberspace for three schemes.** Proposals for the `iac` (anycast) and `imc` (multicast) URI schemes reuse the `ipn` naming style and keep the `ipn` Allocator Identifier numberspace. Node numbers and group numbers stay independent in each scheme, but an allocator number identifies the same allocator in all three. The module's input is therefore a scheme, an allocator and a node or group number, not an `ipn` node ID alone. Allocator rules, such as the public-scope restriction, are written once and apply to every scheme; the DNS name layout beneath the allocator is per scheme.
- **SVCB in place of SRV.** The TCPCLv4 binding moves to SVCB records, and a record can carry the EID of its target ([Results are candidate sets](#results-are-candidate-sets-and-selection-is-separate)).

The rules live in one module because the draft is being restructured. A change to the draft changes this module and its tests, and nothing below it. General DNS users stay free to query any name.

The conversions from `hardy-bpv7`'s `Eid` sit behind the `bpv7` feature and cover the schemes that crate parses. `hardy-bpv7` has no `iac` or `imc` variant yet (such EIDs parse as an unknown scheme), so a caller names those schemes through the module's own input type until it does.

Rejected alternatives:

- **BP naming in `bpa-server`.** It would keep the crate free of BP, but every other BP user (`tcpclv4-server`, tools) would repeat it.
- **A naming function for `ipn` node IDs only.** It matches draft -03, but the next revision would replace it instead of extending it.

### Location and authorization are separate results

DPP -02 uses optional SVCB discovery at `_dpp.<AD-Domain>` and secure TLSA records at the same name to authorize a peer's key. The TLSA lookup uses the peer's administrative-domain identity, independent of the endpoint that discovery found (Section 4). This gives three requirements on the crate, which the decisions above meet:

- service and TLSA helpers accept any owner name, not only names under ipn.arpa;
- a service lookup and an authorization lookup are separate operations with separate results, so their owners and lifetimes are never interchanged, and authorization works when the endpoint comes from configuration;
- unknown record types and data are kept, so a later authorization record format needs only a decoder.

A service alias or SRV target never replaces the name used to look up authorization data. The DPP speaker owns its peer checks, its accepted TLSA usages, certificate matching, session state and revalidation. DPP-specific naming stays in the DPP speaker or an optional profile module, so that the draft can change without a change to the generic interface.

## Integration

- **`bpa-server`'s resolver** (dial-on-demand plan, step P4) builds the resolver context from configuration and implements `bpa`'s resolver trait. It asks `hardy-dns` for the TCPCLv4 candidate set of a node, with the deployment's DNSSEC disposition, and turns the candidate set into a resolution with an attempt order. The dial-on-demand plan says that the resolver "applies the deployment's DNSSEC acceptance policy"; under this design it does so by passing the disposition as the threshold, and the result still reports each candidate's level.
- **`tcpclv4`** (dial-on-demand plan, step P3) receives a candidate's target name with its addresses. `Tcpclv4::connect` takes a socket address alone today, and its TLS server name is one configured name, `localhost` for loopback, or the IP address. The target name must reach the TLS handshake for RFC 9174 Sections 4.4.3 and 4.4.4.2 to apply. Once several provisioning domains are supported, the dial also needs the domain's source address or interface.
- **`tcpclv4-server`** replaces `lookup_host` for its configured peers, either directly or through the dial-on-demand subsystem when its `peers` move there.
- **Configuration.** `bpa-server` gains a DNS section: the context name, upstream servers (by default, the system configuration), trust anchors, local zones with their trust anchors or acceptance policies, a NAT64 prefix, the address families to query, cache limits and default deadlines. The exact form is decided with the implementation.
- **Network-learned settings.** The platform passes in what the operating system learns from the network, such as a PREF64 option or which address families have usable addresses, and passes in changes as they happen.
- **Telemetry.** `bpa-server` and `tcpclv4-server` install `hardy-otel` when built with their optional `otel` feature, and it then exports the crate's `metrics` and `tracing` output with no further integration.
- **Out-of-tree consumers.** A DPP speaker or an HTTP gateway in the same process shares the `bpa-server` context; in another process it builds its own.

`bpa` gains no dependency on `hardy-dns`, and no `hardy-proto` change follows from this crate alone. The trait, gRPC and adjacency changes for dialling are reviewed in the dial-on-demand plan.

## Standards Compliance

- **draft-ek-dtn-ipn-arpa-03.** Naming (Section 3.1), the TCPCLv4 binding (Section 3.2), result and failure handling (Section 4.1), caching during disruption (Section 4.2), locally served namespaces (Section 4.3), DNSSEC validation by BP agents (Section 5.2.1), and the publication restrictions (Section 7.2). Section 5.3 states that network-level authentication of an SRV target "authenticates the host name only" and that discovery "does not supply an expected peer Node ID". The crate therefore returns locations only, and makes no claim about which node a session will reach. The next revision of the draft moves the TCPCLv4 binding to SVCB and shares the allocator numberspace with the `iac` and `imc` schemes; the BP naming module absorbs both.
- **RFC 2782.** SRV selection by priority and weight, the `.` target, and the rule that a target is not an alias.
- **RFC 2308 and RFC 9520.** Negative caching, and caching of resolution failures.
- **RFC 4033, 4034 and 4035.** Validation states (RFC 4035 Section 4.3), with RFC 4035's indeterminate (records that could not be obtained) kept apart from RFC 4033 Section 5's (no covering trust anchor), unsupported algorithms treated as unsigned (RFC 4035 Section 5.2), bogus answers cached and not retried without validation (RFC 4035 Section 4.7), the signature validity check against the current time (RFC 4035 Section 5.3.1), and the conditions for trusting an upstream's AD bit (RFC 4035 Section 4.9).
- **RFC 6840 Section 5.10 and RFC 6303 Section 7.** Trust anchors of their own for signed local zones, nested under the public root's anchor.
- **RFC 8914.** Extended DNS Errors, the only way to tell a bogus answer from other failures behind a trusted upstream validator, and to tell filtering from a validation failure.
- **RFC 6147, RFC 6052, RFC 7050 and RFC 8781.** DNS64 and its CD-bit behaviour (RFC 6147 Section 5.5), the IPv6 address format for synthesis and the addresses it excludes under the Well-Known Prefix (RFC 6052 Section 3.1), prefix discovery through `ipv4only.arpa`, and the PREF64 Router Advertisement option.
- **RFC 7556 and RFC 8801.** Provisioning domains, and their discovery, which is deferred.
- **RFC 8375, RFC 9462 and RFC 9463.** `home.arpa` as an insecure delegation, and network-announced resolvers.
- **RFC 7646.** Negative trust anchors, for a limited time and never automatic (Section 2.1); an operator's remedy for a public zone that is signed wrongly, never used for local zones.
- **RFC 6891.** EDNS(0) is the backend's concern. The crate exposes no per-query EDNS options until a consumer needs one (open question 2).
- **RFC 9460.** SVCB and its selection and alias rules, with its own candidate type.
- **RFC 6698 and RFC 7671.** TLSA records are returned as data; the consumer matches certificates.
- **RFC 9174 Sections 4.4.3 and 4.4.4.2.** The target name of a TCPCLv4 candidate is the TLS server name and the DNS-ID reference identifier.

## Implementation Programme

- **D1, the resolver contract and backend spike.** Generic queries, validation levels with the disposition as a threshold, the injectable wall clock and its Hickory runtime provider, distinct negative outcomes, typed errors, filtering reported from Extended DNS Errors, deadlines and bounds, the cache wrapper, local zones, a named context with settings that can change at runtime, and a fake backend for tests. The spike checks every point in [the backend decision](#the-backend-behind-an-adapter-and-owned-public-types), and its findings are written into this document before D1 merges.
- **D2, discovery and BP naming.** SRV and SVCB candidate sets with per-dependency state and lifetime, RFC 2782 selection, raw SVCB parameters, the BP naming module and the TCPCLv4 binding of draft -03. The tests show equal treatment of equally weighted targets with different address counts. The SVCB binding of the next draft revision follows once that revision is published.
- **D3, first consumers.** The `bpa-server` resolver of the dial-on-demand plan (its P4) and `tcpclv4-server`'s peers. These land with the dial-on-demand steps they depend on.
- **D4, TLSA and DPP.** TLSA lookups at any owner name and DPP's SVCB discovery at an administrative-domain name, tested with DPP fixtures. A full DPP speaker is not required.
- **D5, NAT64.** Local synthesis from a configured or platform-supplied prefix, and last, at the lowest priority, prefix discovery through `ipv4only.arpa`.

## Open Questions

1. **Stale data during a disruption.** draft-ek-dtn-ipn-arpa-03 Section 4.2 leaves continued use of expired data to operational policy. A DTN node may lose its upstream resolver more often than an Internet host, so a serve-stale mode (RFC 8767) may be needed early. If it is added, a stale answer must be marked stale, and past validation must be kept apart from present validity.
2. **Per-query EDNS options.** An option that changes the answer would have to take part in cache identity, and an option the backend cannot honour would need a capability error. No consumer needs one yet, so this draft defers them. Is there a consumer that does?
3. **Trust-anchor management.** A built-in root trust anchor, a configured one, or both, and whether to follow RFC 5011 rollover.
4. **Discovery for `iac` and `imc` names.** The next draft revision gives these schemes DNS names under the shared allocator numberspace. What a lookup for an anycast or multicast group returns, and how a consumer uses it, is for the draft and its consumers to define; the crate needs only the naming rules and the record types.
5. **Several provisioning domains at once.** How `bpa-server` configures or learns several domains (RFC 8801), how a CLA binds a dial to a domain, and how the resolver orders candidates from different domains.

## Testing

No test plan exists yet; a unit test plan and a component test plan are written with D1. They use local DNS fixtures and a fake backend, never public DNS, a paused clock for cache ageing, and a controlled wall clock for signatures. They must cover: each validation level under each disposition, with results below the threshold returned as rejected; an indeterminate result reported apart from bogus and retried; signatures checked against an injected wall clock, including times before inception and after expiration, and a wrong clock making unsigned zones under the anchor bogus; stripped signatures in a zone whose parent has a DS record; validated negative answers; alias chains and the SRV target rule; the `.` target; partial results; bounds that mark a result incomplete; request coalescing and cancellation; isolation between contexts; per-dependency expiry; SVCB parameters the crate does not decode; the BP naming, refused inputs, and public-scope rules applied once for all schemes; that a service target never changes the name used for an authorization lookup; that no metric label carries a query name; NAT64 synthesis from validated A records, with its provenance, the excluded IPv4 ranges, AAAA records inside the prefix marked as synthesized by the network, and a prefix change clearing the cache; A and AAAA queries made or skipped by the context's address families, including A queries on a NAT64 network with only IPv6, and skipped families recorded on the candidate; filtering reported from an Extended DNS Error; a local zone with its own trust anchor giving secure results, unsigned local data at the "local policy" level, and a failed local lookup never sent to public DNS; and that every candidate records its context.
