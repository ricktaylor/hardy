# hardy-dns Design (DRAFT)

Shared DNS resolution, DNSSEC outcomes, caching and DNS-based service discovery for Hardy components.

> **Status: draft for review.** Proposes a new crate, `hardy-dns`, that gives Hardy components one interface to the DNS, and a first backend for it in a crate of its own, `hardy-dns-hickory`. Nothing here is implemented. The spike that tests the design against Hickory has been run, and this version contains its results. The crate is the DNS layer beneath the resolver of the dial-on-demand subsystem ([`dial_on_demand_plan.md`](../../bpa/docs/dial_on_demand_plan.md)), which owns demand, dialling, relay routes and alternate EIDs; this document does not repeat that design. Once the crate is implemented, this document becomes its design document: the draft marker is removed, and the Implementation Programme, the Open Questions and the Testing list are retired or moved to the test plans.

## Design Goals

Several Hardy components need DNS, and none has a shared way to use it:

- **TCPCLv4 discovery.** [draft-ek-dtn-ipn-arpa-03](https://datatracker.ietf.org/doc/html/draft-ek-dtn-ipn-arpa-03) finds the TCPCLv4 endpoints of an `ipn` node by SRV records under `N.A.ipn.arpa.` (Sections 3.1 and 3.2). Its next revision moves to SVCB records and extends the naming to the `iac` and `imc` schemes. The dial-on-demand plan puts this lookup in `bpa-server`'s resolver, on top of `hardy-dns`.
- **Configured peers.** `tcpclv4-server` resolves each configured peer with the system resolver (`tokio::net::lookup_host`) and dials the first address only. It sees no SRV records, no DNSSEC state and no TTLs.
- **Requirement 6.1.4.** [`requirements.md`](../../docs/requirements.md) asks for an API that resolves EIDs to CLA addresses, for example by DNS for TCPCLv4. None exists.
- **Later consumers.** A DTN Peering Protocol (DPP) speaker needs SVCB discovery and secure TLSA records at an administrative-domain name ([DPP -02](https://datatracker.ietf.org/doc/html/draft-taylor-dtn-dpp-02), Section 4). An HTTP gateway and diagnostic tools need ordinary lookups.

The crate gives these users one implementation of DNSSEC handling, alias processing, caching and SRV selection, so that none of them writes its own.

The design goals are:

- **Generic below, BP-aware above.** A general DNS user never constructs an EID or a CLA address. A BP user never repeats DNSSEC, alias, cache or service-selection code.
- **Honest outcomes.** Every result says what the DNS said (records, NXDOMAIN, NODATA, a declared unavailability) as a typed value, and how far it can be trusted: the DNSSEC evidence that the context's validation mode can give, and no more. A failure is never an empty answer.
- **A small, stable interface over a replaceable backend.** An existing DNS implementation does the message processing and validation. Backend types do not appear in the crate's public interface, so a backend upgrade does not break Hardy's API.
- **Bounded work.** A lookup, and every dependent lookup it starts, share one set of constraints: a limit on time now, and other limits when experience shows the need.

The constraints are:

- **`std` and Tokio.** The crate is not `no_std`. `bpa` defines the resolver trait of the dial-on-demand subsystem and stays `no_std`; `bpa-server` implements that trait over `hardy-dns`, so no DNS type crosses into `bpa`.
- **No Hickory dependency in the core.** Only `hardy-dns-hickory` depends on Hickory.
- **No dependency on `hardy-bpa`.** The BP naming module converts from `hardy-bpv7`'s `Eid` and `IpnNodeId` behind an optional feature.
- **32-bit targets.** Hardy targets 32-bit platforms, so wire-derived lengths and counts follow the workspace rule for `u64` conversion.

## Decisions at a glance

1. **A core crate in layers, and a backend crate.** `hardy-dns` holds the record-oriented resolver, the service-discovery helpers, and BP naming with the TCPCLv4 discovery binding. `hardy-dns-hickory` implements its backend trait over Hickory.
2. **Every helper is built on one generic query operation.** It takes any owner name and any record type, and keeps record data it cannot decode.
3. **Each context has a validation mode, each result reports the evidence that mode can give, and each query chooses which results it accepts.** A context validates locally, relies on an upstream validator that it explicitly trusts, or does not validate. Under local validation every lookup is validated, and each result reports the level it reached, from secure to bogus. A query's DNSSEC disposition accepts secure results only ("require secure"); also results that are provably insecure, outside every trust anchor, accepted by local policy, not asserted by a trusted upstream or not validated ("allow insecure", the default); or everything that was received ("ignore"). A result the query does not accept is returned as rejected, with the reason.
4. **Results are candidate sets, and selection is a separate step.** Addresses stay grouped under the service record that produced them. Special target names and discovery outcomes are typed by the service helpers, so a consumer never compares a name with the root to learn what it means.
5. **Validation state and lifetime are kept per dependency and per address family**, so one record's expiry or failure does not discard unrelated candidates, or the other address family of the same target.
6. **One cache per resolver context, in `hardy-dns`.** A backend asks and validates, and keeps no answers of its own. The cache belongs to the provisioning domain, so it stays when the network's resolvers change.
7. **The backend sits behind a trait whose guarantees come from a spike against the real backend.** Hickory is the first backend. The core crate owns every type in its public interface, and the trait promises only what Hickory has been shown to deliver or what its adapter can add.
8. **The BP naming rules live in one module**, keyed by scheme, allocator and number, because the draft that defines them is still changing and will cover `iac` and `imc` names as well as `ipn`.
9. **Location and authorization are separate results**, so that DPP and later users can look up authorization data at a name independent of where the service is.
10. **The wall clock used for validation is injectable, and a wrong clock fails closed.** There is one clock for the process, the crate never loosens validation because the clock may be wrong, and no cached answer outlives the first signature to expire in its chain of trust.
11. **Telemetry goes through the `metrics` and `tracing` facades**, with no query name in any metric label.
12. **Local network changes happen after validation.** Each local zone has its own trust anchor or an explicit policy, and upstream filtering is reported as such. NAT64 synthesis, done locally from validated A records, is deferred: NAT64 networks serve mainly mobile nodes, and Hardy has no portable way to learn their prefix.
13. **One context per provisioning domain.** Candidates record their context, and network-provided settings can change at runtime. A change of resolvers keeps the cache, because a domain gives one consistent view of the network. A change of trust does not keep the levels that rest on it. Running several domains at once is deferred.
14. **Public data does not choose internal targets.** A public name that leads to a name in a local zone, or to an address that is not globally reachable, is refused unless the configuration or the query allows it.

## Architecture Overview

```text
 consumers:  bpa-server resolver   tcpclv4-server   DPP speaker   tools
                     │                   │               │          │
             ┌───────┴───────────────────┴───────────────┴──────────┴───┐
 hardy-dns   │ BP naming + TCPCLv4 discovery binding                    │
             │ service helpers: SRV, SVCB, TLSA, candidate selection    │
             │ resolver context: query, disposition, constraints, cache │
             │ backend trait                                            │
             └───────────────────────────┬──────────────────────────────┘
             ┌───────────────────────────┴──────────────────────────────┐
 hardy-dns-  │ Hickory adapter: runtime provider (clock, sockets),      │
 hickory     │ validation states, trust anchors, upstream exchanges     │
             └───────────────────────────┬──────────────────────────────┘
                                         ▼
                        upstream resolvers / local zones
```

A **resolver context** is the unit of configuration and sharing, and it models one provisioning domain. It has a name, and it holds the upstream servers, the transport settings, the validation mode and trust anchors, the local-zone table, the NAT64 prefix, the usable address families, the cache and the resource limits. `bpa-server` builds one context and passes it, shared, to every in-process consumer, so that CLAs, the dial subsystem and other services share one cache. A component in another process builds its own context. No DNS RPC service is added.

The **query operation** takes a question (an absolute owner name, a record type and a class) and query options (the DNSSEC disposition, the constraints on the work, and the internal targets that the caller allows). It returns an answer with the outcome, the records, the alias chain, the validation level and an expiry, or a typed error that keeps the response code and any Extended DNS Error. "Record-oriented" here means a DNS operation without BP interpretation. It can take several exchanges with upstream servers to follow aliases or to validate.

The **service helpers** compose queries. An SRV lookup queries the service name, then the address records of each target, and returns a candidate set. A TLSA lookup returns the record set at a name the caller supplies. A selection helper turns an SRV candidate set into an attempt order.

The **BP naming module** turns a BP name (a scheme, an allocator and a node or group number) into its DNS name, applies the public-scope rules, and builds the discovery query for a convergence layer. It is the only part of the crate that knows about Bundle Protocol.

The consumers own everything after the lookup: which candidate to dial, how to authenticate the session, which routes to install, and when to look again.

## Key Design Decisions

### A core crate with internal layers, and a backend crate

The resolver, service helpers and BP naming are modules of one crate, `hardy-dns`. No consumer needs one layer without the one below it, so separate crates for the layers would add versioning work and help no one.

The backend is a separate crate, `hardy-dns-hickory`, in `dns-hickory/`, a top-level sibling of `dns/`. `hardy-dns` defines a backend trait, and `hardy-dns-hickory` implements it; `bpa-server` and the other consumers depend on both, build the Hickory backend, and give it to a context. This is the workspace's storage pattern: `bpa` defines the storage traits, and each backend is a crate of its own in a top-level directory beside it, such as `sqlite-storage/`. The split is along the backend boundary, not between layers, for three reasons:

- **The boundary is enforced by the compiler.** `hardy-dns` cannot name a Hickory type, so no Hickory type can reach its public interface. Within one crate, only review would stop one.
- **Hickory upgrades stay in one crate.** Hickory has made breaking changes in most minor releases. An upgrade changes `hardy-dns-hickory` alone, and the core's version and changelog do not move.
- **The test backend is a peer.** The fake backend in the core's tests implements the same public trait that `hardy-dns-hickory` does, so the trait is tested as an interface.

The backend trait is public API from the first release, so its guarantees are settled in D1, after the real backend has shown which records, proofs, failures and lifetimes it can return ([the backend decision](#the-backend-behind-an-adapter-and-owned-public-types)). A fake backend returns whatever its test tells it to, so it can check that the core uses the trait correctly, but it cannot show that a real backend can meet the trait. Where Hickory cannot supply what the trait promises, D1 records the gap and its remedy (a change in the adapter, a change in Hickory upstream, or a weaker promise in the trait) before the API is published.

Rejected alternatives:

- **A crate for each layer.** It allows a consumer to depend on SRV parsing without the network backend, but no such consumer exists.
- **One crate, with the Hickory backend behind a default feature.** It saves a manifest, a README and a changelog, and a consumer that needs only the types still avoids Hickory by turning the feature off. But nothing stops a Hickory type from reaching the public interface, and a later split would move the trait and break every consumer.
- **The backend's name first**, as the storage crates do (`hardy-sqlite-storage` in `sqlite-storage/`), which would give `hardy-hickory-dns` in `hickory-dns/`. Hickory DNS is the upstream project's own name, so that name reads as a fork of Hickory, not an adapter for it. The core's name comes first instead.

### A generic query beneath every helper

The base operation accepts any owner name and any record type code, including types the crate does not decode, and returns undecoded record data as it arrived. It adds no meaning to the records: a target of `.` is reported as the root name, and its meaning is left to the helper for its record type ([Special target names](#special-target-names-are-typed-by-the-service-helpers)). The helpers for A, AAAA, SRV, SVCB and TLSA all call that operation.

This keeps the cache, the validation logic and the resource bounds in one path. It also lets a later user add a decoder for a new record type (for example a future DPP authorization record, which DPP -02 Appendix C discusses but does not specify) without a change to the resolver or the cache.

Each query carries constraints on the work that it may cause, and every dependent query that it starts draws on the same constraints. The first version limits time only. Time alone does not bound the data that the exchanges bring or the signatures that validation checks, so a later version can add a limit on each without a change to existing callers. For validation, a count of signature checks is a better limit than processor time, because a test can repeat it. A backend refuses a query whose constraints it cannot enforce, and never ignores one. When one caller's constraints end its wait, a shared exchange continues for the others. Hickory 0.26.4 bounds the signatures and the key-tag collisions that it accepts for one RRset, but it does not count the checks of a whole lookup, so a limit on them needs a change in Hickory.

A literal single-message exchange, which sends one query to one server and returns the raw response, is not part of this operation. A diagnostic tool that needs one can have it as a separate function later.

### Validation mode, evidence and disposition

Three things are kept apart. The context's **validation mode** says who establishes the DNSSEC state of a result. The **level** that a result reports is the evidence that this mode can give. The query's **disposition** says which levels it accepts.

A context has one of three modes:

- **Local validation.** The context has trust anchors, and the backend validates. It validates every lookup, whatever the caller asked for.
- **Trusted upstream validation.** The context relies on an upstream validating resolver. The trust is explicit configuration of the context, never a default, and the upstream is reached over a protected channel (RFC 4035 Section 4.9.3). The crate does not check signatures itself.
- **Validation disabled.** The context has no trust anchors, its local zones included, and trusts no upstream.

The mode belongs to the context. A local-zone entry says how its own answers are trusted. An entry with a trust anchor of its own is validated locally, also in a context that relies on a trusted upstream, and its answers carry the levels of local validation ([Local namespaces](#local-namespaces-are-context-configuration)).

Under **local validation**, each RRset carries a validation state, and each answer and each candidate carries the level it reached: the weakest state among the records it depends on. The states are those of RFC 4035 Section 4.3, with two additions:

- **Secure, insecure and bogus**, as RFC 4035 Section 4.3 defines them.
- **Indeterminate**, in the sense of RFC 4035 Section 4.3: a trust anchor covers the name, but the resolver could not obtain the DNSSEC records it needed to decide whether the RRset should be signed.
- **No trust anchor**: the validator knows that no configured trust anchor covers the name. RFC 4033 Section 5 also calls this case indeterminate, and describes it as the default mode. The crate keeps it apart because its risk is different. With a root trust anchor it does not occur; it occurs only for a name outside the private trust anchors of a context with no root anchor. The level is reserved for a known absence of coverage, and it is never inferred from missing evidence.
- **Local policy**: unsigned data from a local zone that the context accepts by explicit policy ([Local namespaces](#local-namespaces-are-context-configuration)). It is not the result of successful validation, and it is kept apart from every validation state.

Under **trusted upstream validation**, the upstream's AD bit is the only evidence. A response with the AD bit set gives the level "asserted secure": the upstream asserts, under its own policy, that the RRsets in the Answer and Authority sections are authentic (RFC 4035 Section 3.2.3, RFC 6840 Section 5.8). The assertion says nothing about the Additional section, so an address that arrives there is not covered by it. The result keeps the source of the assertion (the upstream server and the context) and its scope (the sections it covers), and the cache entry keeps them too, so a later reader of the entry still knows which server made the assertion. A response with the AD bit clear gives the level "not asserted": the upstream made no assertion. The crate does not infer from a clear AD bit that no trust anchor covers the name, that the name is provably insecure, or that validation failed in a particular way. Queries to the upstream set the AD bit, which asks for it in the response (RFC 6840 Section 5.7). An AD bit from an upstream that the context does not trust, or that arrives over an unprotected channel, is not evidence, and the crate ignores it (RFC 4035 Section 4.9.3). Setting the DO bit only asks for DNSSEC records.

With **validation disabled**, every result has the level "not validated": validation was not performed.

Each query carries a DNSSEC disposition, which is a threshold on the level. The level is the lowest disposition that would accept the result. Under local validation:

| Disposition | Secure | Insecure | No trust anchor | Local policy | Indeterminate | Bogus |
| --- | --- | --- | --- | --- | --- | --- |
| Require secure | accept | reject | reject | reject | reject | reject |
| Allow insecure (the default) | accept | accept | accept | accept | reject | reject |
| Ignore | accept | accept | accept | accept | accept | accept |

Under the other two modes:

| Disposition | Asserted secure | Not asserted | Not validated |
| --- | --- | --- | --- |
| Require secure | accept | reject | capability error |
| Allow insecure (the default) | accept | accept | accept |
| Ignore | accept | accept | accept |

The context's explicit trust in an upstream is what makes the upstream's assertion evidence (RFC 4035 Section 4.9.3), so an asserted-secure result satisfies "require secure" with no local trust anchor. This is validation "through a trusted validating resolver", which draft-ek-dtn-ipn-arpa-03 Section 5.2.1 allows when "the resolver and the channel to it" meet the trust requirements of RFC 4035 Section 4.9.3. RFC 6698 Section 4.1 accepts the same for TLSA records, provided that the channel to the validator is secure, and a DPP speaker that needs secure TLSA records is the main user of "require secure". "Allow insecure" accepts an answer that the trusted upstream did not assert. A validating upstream refuses bogus data itself, so an unasserted answer is what it returns for insecure names and for names outside its trust anchors, which "allow insecure" accepts under local validation too. "Allow insecure" also accepts results from a context with validation disabled, because the deployment chose to disable validation when it chose the mode. A context that cannot establish a secure result answers a "require secure" query with a capability error at once, and makes no lookup.

Under local validation, "allow insecure" is the standard behaviour of a validating resolver. It accepts secure answers, provably insecure answers, and answers that no trust anchor covers. A bogus answer is refused and cached as a failure (RFC 4035 Section 4.7, RFC 9520), and it is never retried without validation. An indeterminate answer is refused as well. Under a covering trust anchor, a forwarder that drops DNSSEC records or an on-path attacker can make those records unobtainable, and accepting that state would let either of them turn validation off. Indeterminate is reported apart from bogus because its usual cause is transient, such as an unreachable server; it is cached as a failure for a short time and then retried.

An operator who knows that a public zone is signed wrongly can add a negative trust anchor for a limited time (RFC 7646 Section 2.1). The resolver never adds one on its own, and never loosens its rules on its own. This matches draft-ek-dtn-ipn-arpa-03 Section 5.2.1: BP agents SHOULD validate, a secure-only policy is not required, and a known validation failure does not lead to automatic acceptance of the same data through an unvalidated path.

Insecure means provably insecure: a signed parent proves by authenticated denial that the child zone has no DS record. Records without signatures in a zone whose parent has a DS record are bogus. Under "allow insecure", stripping the signatures or blocking the DNSSEC records therefore cannot make forged data acceptable, although it can still deny service. A zone signed only with algorithms the validator does not support is treated as unsigned, which makes it insecure (RFC 4035 Section 5.2).

A result below the threshold is not dropped. It is returned apart from the accepted results, as rejected, with its level, the dependency that set it, and its records when they were received and kept. A consumer can then tell "nothing is advertised" from "something is advertised and the policy refused it", which changes how long it waits before it asks again. The threshold can also save work: under "Require secure" the crate does not look up the addresses of a target whose SRV record is already insecure, and reports that candidate as not resolved because it is below the threshold. The threshold never changes the levels that are reported.

Some failures carry no records to inspect. A backend can report an RRset as bogus without returning it, and a trusted upstream reports bogus data as SERVFAIL. Such a failure is a typed error that keeps the response code and, when the response carries one, its Extended DNS Error (RFC 8914), such as "DNSSEC Bogus" or "Signature Expired". The Extended DNS Error explains the failure, and is the only way to tell a bogus answer from other failures behind a trusted upstream. It does not change how the response code is processed (RFC 8914 Section 3), so a SERVFAIL stays a failure whatever its explanation.

"Ignore" exposes only the data that was received. A diagnostic caller uses it to see every level and every rejected record that was kept. It never causes a retry with validation disabled, or with the CD bit set towards a trusted upstream, to obtain data that a failure withheld, because that would accept the same data through an unvalidated path.

A bogus RRset fails what depends on it and nothing more. A bogus SRV or SVCB RRset, or a bogus alias on the way to the service owner name, fails the whole lookup. A bogus address RRset fails one address family of the target it belongs to, and the target's other family and the other candidates stay usable ([per dependency and per address family](#validation-state-and-lifetime-per-dependency-and-address-family)). A validating resolver gives the same result, because it judges each RRset on its own.

The disposition is set per query because one process has users with different needs. TCPCLv4 discovery under ipn.arpa can accept insecure answers. A DPP speaker needs secure TLSA records for key authorization. A diagnostic tool wants to see bogus data and why it failed. A per-context policy would make each of these users build its own context, with its own cache.

Local validation costs extra queries for the DS and DNSKEY records at each zone cut. ipn.arpa lookups share most of them (the root, `arpa.`, `ipn.arpa.` and the allocator's zone), but Hickory 0.26.4 does not keep all of them: in a zone that it has already validated, each lookup that the cache cannot answer still costs two queries in all when the zone is signed, and four when it is not. The adapter therefore keeps the records of the chain for their TTL ([the backend decision](#the-backend-behind-an-adapter-and-owned-public-types)), which makes the cost small once they are held. The query's constraints bound the cost when they are not.

Rejected alternatives:

- **One DNSSEC policy per resolver context.** It is simpler to cache, but it forces a separate context and cache for each policy in one process.
- **Return the levels only, and let each caller filter.** Every caller would repeat the same acceptance rules, and a caller that forgets to filter accepts bogus data. The threshold gives every caller the same rules and a safe default, and the result still reports the levels.
- **Validate only when the query asks for it.** "Ignore" lookups would save the validation queries, but the cache would then hold unvalidated RRsets beside validated ones, and every validating query would have to check which kind it found.
- **Map a trusted upstream's clear AD bit to a local-validation level**, such as "insecure" or "no trust anchor". It reports more than the upstream said: a clear AD bit covers provably insecure names, names outside the upstream's trust anchors, and upstream policy that the crate cannot see.

### An injectable wall clock

Signature validation compares the current time with the inception and expiration times of each RRSIG (RFC 4035 Section 5.3.1). A DTN node may run for long periods without a reliable time source. The wall clock is therefore injectable, with the system clock as the default. It is set once for the process, not for each context, for the reason given below. Hardy has no clock interface to reuse: `bpa` and `hardy-bpv7` read the system clock directly. The crate's clock returns an `OffsetDateTime` from the `time` crate, which the rest of Hardy uses.

A wrong clock breaks more than secure answers. Proving a zone insecure needs the parent's signed denial of a DS record. Once the clock is outside the validity period of the root's signatures, every lookup under that trust anchor is bogus, unsigned zones included. Under "allow insecure", such a node resolves only the local zones that do not depend on that anchor. The crate fails closed in this case: it does not loosen validation on its own. "Ignore" does not help here, because it exposes only the data that was received ([Validation mode](#validation-mode-evidence-and-disposition)): when the backend did not keep the rejected records, or a trusted upstream answered SERVFAIL, there is nothing to expose, and the crate never asks again with validation disabled. An operator who must run without a trustworthy clock chooses a context with validation disabled, explicitly. The warnings for signature validity failures ([Telemetry](#telemetry-through-the-metrics-and-tracing-facades)) make the cause visible.

A cached answer depends on the wall clock as well as on its TTL. A validator caps the TTL of an RRset at the time left before the RRset's own signature expires (RFC 4035 Section 5.3.3). The answer also rests on the signatures above it, those of the DNSKEY and DS records up to the trust anchor, and one of those can expire first. The crate therefore keeps with each entry the earliest signature expiration in the whole chain of trust, and the entry is not used after that time, so the next lookup fetches and validates again. What counts is when the signatures expire, not the TTLs of the DNSKEY and DS records: a key whose TTL has run out has not stopped being valid. The rule covers secure answers, denials, and the denials that prove a zone insecure. It is stricter than RFC 4035, which caps the TTL by the RRset's own signature only. When several signatures cover one RRset, the earliest expiration among the valid ones counts, because Hickory does not report which one it used.

The expiration is a wall-clock time, and the crate compares it with the wall clock each time it uses the entry. An entry therefore ends on time when the clock is slewed or stepped forward. A step has other effects that this comparison does not catch. After a step back, a cached signature can be one that is not yet valid. An answer that was refused under a wrong time stays refused in the cache. Hickory also keeps proofs of its own, which age on the system's monotonic clock. A step of the wall clock in either direction therefore starts a new generation of every context, with an empty cache and a new backend ([provisioning domains](#one-context-per-provisioning-domain)). The crate detects a step by comparing the advance of the wall clock with that of the monotonic clock between lookups. A host that resumes from suspension can look like a step, because the monotonic clock may not advance during suspension. A new generation is the right result there too, because the TTLs did not age either.

Constraints, cache lifetimes, back-off and the other timers that Hardy owns use Tokio's monotonic clock, so tests drive them on the paused clock. The wall clock for signatures is separate.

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

SVCB is the discovery record of the next revision of the ipn.arpa draft, so the SVCB candidate lands with the first discovery work (D2). An SVCB candidate keeps every service parameter, including keys the crate does not decode, as a key number and its value. A BP-specific parameter, such as one that carries the EID of the target, can then be read by the BP naming module before the parameter has an assigned key or a decoder of its own. The candidate keeps the target EID that such a parameter carries, as the prospective identity of the target. The binding stays provisional until the next draft revision is published, because its key and its meaning can change until then. An EID read from a record is zone data with the validation level of its RRset, and three identities stay apart:

- the advertised EID: the node that the zone says is at the target;
- the SESS_INIT claim: the node ID that the peer announces in TCPCLv4 SESS_INIT (RFC 9174 Section 4.6), which is not authenticated by itself;
- the authenticated peer identity: what the convergence layer proves, such as a NODE-ID in the peer certificate (RFC 9174 Section 4.4.4.3).

The crate returns only the advertised EID. DNS-level authentication of the target authenticates only the host name (draft-ek-dtn-ipn-arpa-03 Section 5.3), so the crate makes no claim about the other two, and the consumer compares them.

An advertisement can name a relay. When the zone of destination D lists a target whose advertised EID is another node, P, the target can be an ingress relay for D, as in the shared-ingress model of the dial-on-demand plan, whose relay route follows the node ID that the session at the target announces. The advertisement does not establish that P and D are alternate EIDs of one node, and the crate never reports it as such.

Rejected alternative: a flat list of addresses in priority order. It is simpler to consume, but it distorts the weights and gives the whole list one lifetime.

### Special target names are typed by the service helpers

The generic query reports a target as the record carries it, so a target of `.` is the root name, with no meaning added. That keeps the generic query faithful to what the zone published, which a diagnostic tool needs. The meaning of a special target depends on the record type and, for SVCB, on the mode, so the service helper for that record type interprets it. The helper's results carry the target as a typed value, with one variant for each meaning:

| Record | Target | Typed meaning | What the helper does |
| --- | --- | --- | --- |
| SRV, singleton RRset | `.` | Explicitly unavailable | Returns no candidate, and reports that the zone declares the service "decidedly not available" (RFC 2782). |
| SRV | Any other name | Target name | Looks up the addresses that the name owns. |
| SVCB AliasMode | `.` | Advisorily unavailable | Returns no candidate, and reports the zone's advisory indication that the service is not available (RFC 9460 Section 2.5.1). |
| SVCB AliasMode | Any other name | Alias target | Follows the alias to the SVCB RRset at that name, within the alias bound. |
| SVCB ServiceMode | `.` | Owner name | Uses the record's owner name as the effective target (RFC 9460 Section 2.5.2). |
| SVCB ServiceMode | Any other name | Target name | Uses the name as the effective target. |

A consumer never compares a target name with the root name to learn what it means. The comparison is easy to forget, and its answer differs by record type and mode: the same `.` means "do not connect" in an SRV record, "the zone advises not to connect" in SVCB AliasMode, and "connect to the owner name" in SVCB ServiceMode. A consumer that read `.` as an ordinary name would try to connect to the root.

In Rust each record type's meanings are the variants of an enum, and each variant carries only the data that its meaning has: a target name, an alias target, or the owner name that ServiceMode substitutes. A `match` on an enum must handle every variant or the program does not compile, as if a C compiler's `-Wswitch` warning were an error, so a consumer that names each variant cannot leave a meaning out by accident; a wildcard arm, like a `default` label, would absorb one. The enums are not marked `#[non_exhaustive]`, because that attribute requires every consumer outside the crate to write a wildcard arm, which would absorb a new meaning silently. The meanings come from the RFCs, so a new one is rare, and it should be a breaking change that every consumer handles. The names of the enums and their variants, and what each variant carries, are settled in D2.

The helpers apply the edge rules of each record type:

- **A `.` target among other SRV records** is not a declaration of unavailability, because RFC 2782 gives that meaning to a single record only. The helper reports the record as malformed, apart from the usable records, and uses the others.
- **An SVCB RRset that mixes the modes** is read as AliasMode, and its ServiceMode records are ignored (RFC 9460 Section 2.4.1). When an RRset has several AliasMode records, the helper picks one at random (RFC 9460 Section 2.4.2).
- **The owner name that ServiceMode substitutes** is the owner of the SVCB record that the helper reached, after any alias, not the name it first queried. For a record from a wildcard, it is the owner name synthesized in the response (RFC 9460 Section 2.5.2).
- **An advisory indication** may be ignored: RFC 9460 Section 2.5.1 lets a client connect without SVCB instead, and Section 12 says that a client open to forged answers SHOULD ignore AliasMode `.` records. The helper reports the indication with its validation level, and the consumer decides.

Rejected alternatives:

- **Return the target name, and let each consumer compare it with `.`.** Every consumer would repeat the rules for each record type and mode, and one that forgot would dial the root or miss a declaration of unavailability.
- **Interpret `.` in the generic query.** The generic query also carries record types that it does not decode, and diagnostic users need the records as published. The meaning belongs to the helper that knows the record type.

### Validation state and lifetime per dependency and address family

A candidate depends on several records: the aliases on the way to the service owner name, the SRV RRset, and the address records of its target. Each has its own validation state and expiry, and the crate keeps them per dependency.

A candidate has one selection weight, from its SRV record, and one path for each address family. Each path combines the family's own RRset (A or AAAA) with the dependencies that both families share: the aliases and the SRV RRset. Each path has its own outcome, level and expiry, which is the earliest expiry among the records it depends on. For example, under "require secure", a target whose SRV and A RRsets are secure and whose AAAA RRset is bogus keeps its IPv4 path and reports its IPv6 path as rejected. A bogus SRV RRset fails both paths, because they share it. A candidate can give a summary deadline for its next refresh, the earliest expiry of its paths, but that deadline does not invalidate a path whose own records are still fresh. When one target's address records expire or fail, the other candidates stay usable too.

A secure SRV record does not make its target's address records secure. Addresses from the additional section of a response are not used as secure until they are validated in their own right.

Alias rules depend on the record type and on where the alias sits. The lookup of the SRV owner name may follow CNAME or DNAME redirection (draft-ek-dtn-ipn-arpa-03 Section 3.4). An SRV Target other than `.` must own its address records itself, so CNAME or DNAME redirection at the target is rejected (RFC 2782, RFC 6672 Section 5.1, draft-ek-dtn-ipn-arpa-03 Section 3.4). Every RRset in the alias chain is a dependency: it contributes its validation state to the candidates and bounds their lifetime.

A DNAME redirects the descendants of its owner, which lets an allocator keep its records in a zone of its own (draft-ek-dtn-ipn-arpa-03 Section 4.4). With a DNAME from `974848.ipn.arpa.` to `974848.space-agency.example.`, the query for `_dtn-bundle._tcp.2.974848.ipn.arpa.` continues at `_dtn-bundle._tcp.2.974848.space-agency.example.`. The CNAME that a server synthesizes from a DNAME has no signature of its own. It is accepted only when it matches the suffix substitution under the validated DNAME (RFC 6672 Section 5.3.1, draft-ek-dtn-ipn-arpa-03 Section 5.2), and the DNAME bounds its lifetime. The terminal SRV RRset and the address RRsets are validated independently of the chain. Hickory 0.26.4 reports the synthesized CNAME as bogus, so the adapter makes this check itself. SVCB has alias rules of its own (RFC 9460), which its helper applies.

A denial can also follow an alias. A recursive resolver answers a query for an alias with the whole chain, and the response code and the denial in that response are about the last name (RFC 6604 Section 3, RFC 2308 Section 2.1). Hickory 0.26.4 checks the denial against the queried name instead, and is wrong in both directions: it rejects a genuine denial as bogus, and it accepts a denial whose proof was removed. The first makes a node that advertises nothing, in an allocator range delegated by DNAME, look like an attack. The second lets an on-path attacker hide a service or a TLSA record. The adapter therefore takes no denial from a response that contains an alias. It queries the last name of the chain directly, and that answer decides the outcome and its level. The cost is one more lookup for each such denial.

Rejected alternative: one validation state and one TTL for a whole result, or for a whole candidate. It is simpler, but it either overstates trust or discards good candidates and good address families.

### Distinct outcomes, and no silent truncation

A query result is a positive answer, NXDOMAIN or NODATA. A negative answer keeps its validation state and its negative-caching TTL (RFC 2308). A failure, such as a timeout, a SERVFAIL response, a validation failure, or an exceeded constraint or bound, is a typed error, not an empty result. It keeps the response code and any Extended DNS Error that came with it.

A discovery result is typed in the same way, at two levels. The outcome of the service lookup says what the zone said about the service as a whole. When the lookup yields candidates, each candidate, and each address family of a candidate, also has an outcome of its own. Every outcome carries its validation evidence and the lifetime for which a consumer may rely on it, which is how long it may suppress another lookup:

| Outcome of the service lookup | Meaning | Lifetime |
| --- | --- | --- |
| Candidates | At least one advertisement is usable. | Each candidate's own, per address family. |
| NXDOMAIN | The name at the end of any alias chain from the service name does not exist. | The negative-caching TTL, the lesser of the SOA record's TTL and its MINIMUM field (RFC 2308 Section 5), and no longer than any alias that led to it. |
| NODATA | That name exists, but has no record of the queried type. | As for NXDOMAIN. |
| Explicitly unavailable | A singleton SRV RRset has the Target `.`. | The SRV RRset and every alias on the way to it. |
| Advisorily unavailable | An SVCB AliasMode record has the TargetName `.`. | The SVCB RRset and every alias on the way to it. |
| Unsupported advertisements | Advertisements exist, but none has parameters that the consumer's profile supports, such as a mandatory key or an ALPN that it does not implement. | The RRsets of the advertisements. |
| Policy rejection | The records that decide the outcome are below the query's DNSSEC threshold. They are reported with their level, and with the records when they were kept. | None: it says nothing about absence. |
| Refused target | Advertisements exist, but each one leads to an internal name or address that public data may not choose ([Public data does not choose internal targets](#public-data-does-not-choose-internal-targets)). They are reported with the name or address that was refused. | None: it says nothing about absence. |
| Resolution failure | A timeout, a SERVFAIL response, an exceeded constraint or bound, or a validation failure that returned no records, with the response code and any Extended DNS Error. | None: it says nothing about absence. |

An explicit unavailability is a positive answer, not a negative one, so it lasts as long as the records that make it. A 30-second CNAME that leads to a 600-second SRV RRset therefore allows at most 30 seconds of suppression.

A partial success keeps everything that the lookup found. When some candidates are usable and others failed, were rejected or refused, or are unsupported, the outcome is "candidates", and each failure, rejection, refusal and unsupported advertisement is kept beside the usable candidates with its own evidence and lifetime. When a constraint or a bound stops the work, the result says so; the crate never truncates a candidate set without a mark.

These outcomes refine draft-ek-dtn-ipn-arpa-03 Section 4.1, which separates negative answers, about "the name at the end of any alias chain", from a SERVFAIL, a timeout or another resolution failure, which "gives no answer about service availability". Only NXDOMAIN, NODATA and the two kinds of unavailability speak about absence. A policy rejection, a refused target, an incomplete result and a resolution failure say nothing about it, and a failed or unresolved candidate is never treated as an authenticated statement that a service is absent.

Every outcome is about the queried service: the owner name and record type of the lookup, such as the SRV RRset at `_dtn-bundle._tcp.2.978879.ipn.arpa.` for TCPCLv4. Unavailability of one service says nothing about the node. The node may still be reachable through another convergence layer, another discovery lookup or a configured binding. Whether to try another lookup, whether to ignore an advisory indication, and when to ask again are consumer policy; the crate reports what the zone said and for how long.

As with targets, the outcome of the service lookup is an enum in Rust, with one variant for each row of the table. A consumer matches on what the zone said, and never infers it from an empty candidate list.

### One cache per context, above the backend

Each resolver context has one cache of answers, in `hardy-dns`. A backend asks and validates, and keeps no answers, so no second cache can disagree about what is fresh and what is validated. A backend may keep the DNSKEY, DS and NS records that validation fetches, because no consumer sees them. A small cache of parsed discovery results may sit above the cache of answers, provided that it tracks the records each result depends on and never extends their lifetime.

An entry holds the records with their evidence: the level of each RRset, the upstream server whose assertion a level rests on, and the earliest expiration among the signatures in the chain of trust. The entry lasts for the shortest of its records' TTLs, and no longer than that expiration ([the wall clock](#an-injectable-wall-clock)).

An entry is identified by its question, within one context. The disposition and the allowance for [internal targets](#public-data-does-not-choose-internal-targets) are applied when an entry is read, so they are not part of its identity, and one caller's choice does not change what another caller gets. Two contexts never share entries. Entries stay when the context's network settings change, and are discarded when the trust that their levels rest on changes ([provisioning domains](#one-context-per-provisioning-domain)).

The cache coalesces identical concurrent queries within one generation, so many waiting bundles for one node cause one lookup. It bounds its size, queued work, alias depth, address expansion and active queries. When one caller cancels, work that another caller still waits for continues. Negative answers are cached for their TTL, and bogus answers and resolution failures for a short time (RFC 4035 Section 4.7, RFC 9520). Retry and back-off policy above that belongs to the consumer: draft-ek-dtn-ipn-arpa-03 Section 4.1 leaves retries to the BP agent's policy, and the dial-on-demand subsystem already owns per-EID back-off.

Cache expiry controls the reuse of DNS data only. It does not close a session, withdraw a route or discard a bundle (draft-ek-dtn-ipn-arpa-03 Section 4.2). Each consumer owns those decisions. Because each candidate carries its own expiry, a consumer may tie a relay route's lifetime to the relay's adjacencies, to the expiry of the candidates that advertise the relay, or to both, as the dial-on-demand plan does.

By default a lookup uses fresh data. Continued use of expired data during a disruption is open question 1.

The first public cache surface is configuration (size limits) and a way to clear the cache. Statistics come through the crate's metrics. A pluggable storage trait waits until a second implementation or a persistence need exists. Consumers cannot insert data marked as validated into the cache.

Rejected alternatives:

- **The backend's own cache, with the crate's controls around it.** It saves code, but Hickory 0.26.4's cache does not have the behaviour that this design needs. Under validation it keeps no negative answer, no bogus answer and no SERVFAIL. Clearing it leaves the proofs that the validator holds. It ages on the system's monotonic clock, which a test cannot advance. An entry has no place for the asserting server or for the expiration of the chain, and the cache goes with the backend when the resolvers change.
- **A cache in `hardy-dns` above the backend's cache.** It would double the memory and add a second source of truth for freshness and validation state.

### The backend behind an adapter, and owned public types

An existing DNS implementation does the wire processing, transport and DNSSEC validation, through the backend trait. Hickory is the first backend, in `hardy-dns-hickory`: it is pure Rust, it runs on Tokio, it can read the system resolver configuration, and it implements DNSSEC validation.

The core crate owns the types in its public interface, and the backend trait uses only those types: names, questions, answers, outcomes, validation states, errors, candidates, and decoded A, AAAA, SRV, SVCB and TLSA data. Undecoded record data is kept as type code and bytes, and undecoded SVCB parameters as key number and value. Hickory has made breaking API changes in most minor releases, so exposing its types would make every Hickory upgrade a breaking change for Hardy. The crate decodes only the SVCB parameters that discovery uses (`mandatory`, `alpn`, `port` and the address hints) and keeps the rest raw.

**A backend does not change after it is built.** It has one set of upstream servers, one validation mode and one set of trust anchors. A context has one backend for its upstream servers and one for each local zone, and it replaces a backend when any of these settings change. A late answer therefore always comes from a backend whose settings are known, and the context decides whether that answer may enter the cache.

**The adapter composes the public layers of Hickory, and does not use its `Resolver`.** The backend spike ran Hickory 0.26.4 against signed and unsigned zones on loopback. Its findings are in `dns-hickory/docs/spike_findings.md`, which lands with D1, and each finding names the test that shows it. The tests stay in the crate, so a Hickory version that changes one of these behaviours fails a test. The spike showed that Hickory can support this design, but that neither `Resolver` nor the validating handle beneath it is enough alone. The layers are, starting at the network:

1. **The adapter's connection provider.** It creates the sockets, and sets the CD and AD bits that the validation mode needs. It reads what Hickory drops later: the server that answered, the AD bit, the Extended DNS Error, and the expiration of each signature.
2. **Hickory's name-server pool and retry handle.** The pool also joins identical concurrent queries into one exchange, which completes for the other callers when the caller that started it is dropped.
3. **The adapter's store of the chain of trust.** It keeps the DNSKEY, DS and NS records that validation fetches, with the expirations of their signatures.
4. **Hickory's validating handle**, under local validation only.
5. **The adapter's outcome mapping**, from Hickory's messages and proofs to the levels, denials and errors of the trait.

The spike's tests use layers 1 and 4 and the pool of layer 2. Layers 3 and 5 are not built yet. The table lists where Hickory 0.26.4 differs from what the design needs, and what the design does about it:

| Hickory 0.26.4 | This design |
| --- | --- |
| It checks a denial that follows an alias against the queried name: a genuine denial is bogus, and one without its proof is accepted ([issue 4232](https://github.com/hickory-dns/hickory-dns/issues/4232) and [pull request 4138](https://github.com/hickory-dns/hickory-dns/pull/4138), both open). | The adapter queries the last name of the chain ([aliases](#validation-state-and-lifetime-per-dependency-and-address-family)). |
| It reports a CNAME synthesized from a signed DNAME as bogus. It has no DNAME support ([issue 1098](https://github.com/hickory-dns/hickory-dns/issues/1098), open). | The adapter checks the substitution against the validated DNAME. |
| It reports as bogus a name that no trust anchor covers, and a name whose DNSSEC records cannot be obtained ([issue 3964](https://github.com/hickory-dns/hickory-dns/issues/3964), open). `Proof::Indeterminate` marks only records that were never checked. | The adapter reports "no trust anchor" by comparing the name with the anchors, and "indeterminate" when a query for DNSKEY or DS records failed. |
| It rejects every answer from a zone other than the root when the trust anchors cover only some of the zone's keys ([issue 4196](https://github.com/hickory-dns/hickory-dns/issues/4196), open). | This needs a change in Hickory. Until then, a local zone needs an anchor for each of its keys ([Local namespaces](#local-namespaces-are-context-configuration)). |
| Its validating handle clears the CD bit and sets the AD bit on the queries it sends ([issue 3966](https://github.com/hickory-dns/hickory-dns/issues/3966) and [pull request 4014](https://github.com/hickory-dns/hickory-dns/pull/4014), both open). | Layer 1 sets both bits for the validation mode. |
| It drops the AD bit and the Extended DNS Error of a negative or failed response, and keeps the response code. | Layer 1 reads both. |
| It caps an answer's TTL at the expiration of the answer's own signature, and of no other in the chain. | The adapter reports the earliest expiration in the chain, and the crate applies it ([the wall clock](#an-injectable-wall-clock)). |
| It keeps proofs on the system's monotonic clock, also after its cache is cleared, so a proof can outlive its signature when the wall clock is stepped. | A step starts a new generation, with a new handle. |
| It does not say why a signature failed. | The adapter compares the validity period of the signature with the wall clock. This covers the signature of the answer itself, not one higher in the chain. |
| Under validation it gives no negative TTL, and its cache keeps no negative answer, bogus answer or SERVFAIL. | The adapter takes the negative TTL from the SOA record, and the crate's own cache keeps all three. |
| It fetches part of the chain of trust again for each new name. | Layer 3 keeps those records. |
| Its `Resolver` returns a bogus answer without its records, and without any secure alias beside them. The validating handle returns both. | The adapter uses the handle. |
| Its `Resolver` sends every zone to the same servers. | Each local zone has a backend of its own. |

The trait promises what the spike showed, or what the adapter can add. The second part is a plan until the adapter exists and its tests pass. The spike does not show these points, and D1 tests them with the adapter: TCP and the fallback to it, encrypted transports, NSEC3, unsupported algorithms, key rollover, sockets bound to an interface and not only to a source address, platforms other than Linux, which of several servers sent an answer, how a failed DNSKEY or DS query is matched to its lookup when several run at once, and how layer 3 keeps the signature expirations from earlier lookups.

With DNSSEC validation, the dependency tree of `hardy-dns-hickory` is 98 crates on Linux besides Hardy's own. It added 27 packages to the workspace's lock file, tests included, and changed no existing version. Hickory needs Rust 1.88, and the workspace has 1.95.

Rejected alternatives:

- **Hickory's `Resolver`, with the adapter's connection provider beneath it.** It is less code, on an interface that changes less often than the layers under it. But a bogus answer loses its records, a denial after an alias is judged wrongly, a name that no trust anchor covers gets no answer, and a second cache would be needed above Hickory's.
- **Expose the backend's types.** It is less code, but it couples Hardy's API to the backend's release cycle.
- **The system resolver** (`getaddrinfo`, as `tcpclv4-server` uses now). It returns addresses only: no SRV, no SVCB, no validation state and no TTL.
- **A DNS implementation of Hardy's own.** It would repeat a large and security-sensitive body of work that exists already.

### Telemetry through the `metrics` and `tracing` facades

The crate emits metrics through the `metrics` crate and traces and log events through `tracing`, as `bpa` and `tcpclv4` do. It does not depend on OpenTelemetry or on `hardy-otel`. A binary such as `bpa-server` can install `hardy-otel`, which exports both as OTLP. A facade is a crate that defines the recording calls and leaves the choice of backend to the program, much as SLF4J does in Java; a library that uses one stays usable in a program that exports nothing.

Metric names start with `dns.`, after the crate-prefixed dotted names that Hardy uses (`tcpclv4.session.established`), and their units and descriptions are registered once when a context is built. The metrics count lookups by outcome and validation level, results rejected by the DNSSEC threshold, validation failures, refused internal targets, exceeded constraints and bounds, coalesced requests, and cache hits and misses, and measure cache size and lookup duration. The adapter counts the queries that it sends upstream, by record type. Labels take only values from small fixed sets, such as the disposition, the level, the outcome and the record type.

A query name is never a metric label. Names are unbounded, so as labels they would create an instrument per name, and they reveal which nodes a node communicates with (draft-ek-dtn-ipn-arpa-03 Section 5.4). Names appear only in debug-level trace events.

Each lookup is a span, with a child span for each query it depends on, behind an `instrument` feature as in `tcpclv4`. Three conditions are logged at warn level, with rate limiting:

- **A bogus result**, with the zone that failed. It can be an attack or a signing error, and an operator needs to see either.
- **Signature validity failures across unrelated zones.** A run of signatures that are not yet valid or already expired, from zones that share no signer, points to a wrong wall clock more than to an attack. These failures are also counted apart from other validation failures, so that a dashboard can tell a clock problem from a signing problem.
- **A refused internal target**, with the zone whose data led to it. It can be an attack, or a split-horizon network that needs an exception, and an operator needs to see either.

Hickory emits its own `tracing` events, which reach the same subscriber because the workspace and Hickory use the same `tracing` version. The default log filter keeps them at warn level. Hickory's `metrics` feature stays off. Hickory 0.26.4 uses version 0.24 of the facade and the workspace uses 0.25, and each version has its own global recorder, so Hickory's metrics would never reach the exporter. The crate has its own cache and the adapter its own connection provider, so they count the same events themselves.

Rejected alternative: a dependency on `hardy-otel` in the crate. It would tie every consumer, the out-of-tree ones included, to Hardy's exporter, for no gain over the facades that the exporter already reads.

### Local namespaces are context configuration

draft-ek-dtn-ipn-arpa-03 keeps Allocator Identifier zero and the Experimental Use allocators (`0x40000000` to `0x7FFFFFFF`) out of the public ipn.arpa hierarchy (Section 7.2), and expects operators to serve them from local servers by ordinary DNS administration (Section 4.3). A context therefore has a table of local zones. Each entry names a zone and the servers that answer for it, and has a backend of its own. The context sends a query to the backend of the longest local zone that encloses the name, or to its upstream servers when none does. The entry says how its answers are trusted, in one of two ways (Section 4.3):

- **A signed local zone with a trust anchor of its own.** RFC 6303 Section 7 advises sites that use locally served namespaces to sign them and configure their own trust anchors. The local anchor is nested under the root's anchor, and the validator accepts success through either anchor (RFC 6840 Section 5.10 and Appendix C.2, "Accept Any Success"). Answers can then be secure, so a DPP speaker that requires secure TLSA records works in a deployment under allocator zero. Hickory 0.26.4 validates such a zone only when the anchors cover all of its keys. Until that changes, the operator either configures an anchor for each key, and updates the configuration at each key rollover, or signs the zone with a single key.
- **Unsigned local data accepted by explicit policy.** The context gives such answers the "local policy" level. "Allow insecure" accepts them and "require secure" does not, because acceptance by policy is not successful DNSSEC validation.

A query for a name under a local zone stays within that zone's scope: if local resolution fails, the query fails, and it is never sent to public DNS (Section 4.3). That rule covers a name that the caller asks for. A name in a local zone that public data leads to is a different case, with [a rule of its own](#public-data-does-not-choose-internal-targets).

Local zones do not use negative trust anchors. RFC 7646 Section 2.1 says a negative trust anchor "MUST only be used for a limited duration" and must not be added automatically, so it is an operator's temporary remedy for a public zone, not permanent configuration. With negative trust anchors alone, local data could never be secure.

Local-scope names that are not DNS (mDNS, a hosts table, a pre-shared manifest) stay out of `hardy-dns`. The dial-on-demand plan gives their composition to the resolver in `bpa-server`.

### Public data does not choose internal targets

With dial-on-demand, a bundle can start a lookup and a connection. A bundle's destination with no adjacency makes the node resolve that destination and dial the result. Whoever sends the bundle chooses the name, and whoever owns the zone of that name chooses the target, the address and the port. Without a rule, a remote party can make a Hardy node open connections inside the node's own network, behind its firewall, or to the node itself. It can use this to find out which internal hosts and ports answer. It can also have bundles delivered to an internal service, or to an internal bundle node that trusts the network that the connection comes from. A public alias to a name in a local zone has a further effect: the node queries the operator's own servers for a name that the remote party chose.

DNSSEC does not prevent this. Attackers can sign their own zones, so the answer is secure, and it says what they want it to say. A related attack on web browsers is known as DNS rebinding, and some recursive resolvers can remove private addresses from public answers to prevent it. Such addresses do not belong in public DNS: RFC 1918 Section 3 says that references to them, DNS records included, "should be contained within the enterprise", and RFC 4193 Section 4.4 does not recommend AAAA records for local IPv6 addresses in the global DNS. A check of the port is not enough, because an SRV or SVCB record may name any port, and an internal service can listen on the port of TCPCLv4.

A lookup is **public** when its name is in no local zone. It is **local** when its name is in one, because the operator configured that zone and is responsible for its data. A lookup that starts local becomes public when an alias or a target leads out of the local zones, and stays public. Two rules apply to public data:

- **Names.** An alias, an SRV Target or an SVCB TargetName that leads to a name in a local zone is refused. The crate does not query the local zone for that name, and does not use the records that the public servers returned for it, because the public servers do not answer for the local zone.
- **Addresses.** An address is refused when it is in a block that the IANA special-purpose address registries list without marking it globally reachable (RFC 6890, RFC 8190); the most specific block decides. This covers private, shared, loopback, link-local and unique-local addresses. Multicast addresses and the deprecated site-local addresses (RFC 4291 Section 2.5.7) are refused too. Any other address is accepted. The rule applies to A and AAAA records and to SVCB address hints. It applies as well to an IPv4 address inside an IPv4-mapped address (RFC 4291 Section 2.5.5.2) or inside a NAT64 address with the Well-Known Prefix or the context's own prefix (RFC 6052), because a translator would send the connection to that IPv4 address.

Local data may lead anywhere: a local zone may alias a public name, and may give private addresses.

The rule on names applies to every query, because the crate itself follows aliases. The rule on addresses applies in the helpers that return addresses to connect to. The generic query reports the A and AAAA records that the zone published, so a diagnostic tool still sees them. A refusal affects one target or one address only, and the other candidates stay usable. A refused target or address is reported with the reason, and never as absence ([Distinct outcomes](#distinct-outcomes-and-no-silent-truncation)). A consumer dials the addresses in the candidate and does not resolve the target name again, because a second lookup could give an address that was never checked.

Some deployments need internal targets, and there are three ways to allow them:

- **A local zone.** A network that serves an internal view of a public zone, such as `corp.example.`, adds a local-zone entry for it. The names in that zone are then local, and the rules do not apply to them.
- **Address prefixes in the context's configuration.** The configuration can allow address prefixes that it names, for a closed network whose public names resolve to private addresses. It can also refuse more prefixes than the registries do. An operator whose internal hosts have globally reachable addresses, as is common with IPv6, needs this, because the registries cannot identify those hosts.
- **An allowance on the query.** A consumer that resolves a name which the operator configured, such as a peer of `tcpclv4-server` or a configured gateway, can allow internal targets for that query. The operator chose the name, and such peers often have private addresses. A lookup for a name that comes only from a bundle's destination never has this allowance.

The rules have limits. They do not stop a remote party from making the node connect to a public address and port that it chose. The limits of the dial-on-demand subsystem on dials and back-off bound that, as draft-ek-dtn-ipn-arpa-03 Section 5.5 asks. Before D5, the crate does not know a network's own NAT64 prefix, so an operator on such a network adds it to the refused prefixes. The peer authentication of the convergence layer is still needed, because a refused address protects the internal network and says nothing about who answers at an accepted one.

draft-ek-dtn-ipn-arpa-03 does not cover this case. Its Section 4.3 is about queries for names in a local zone, and its Section 5 does not discuss signed public data that leads to internal names or addresses (open question 7).

Rejected alternatives:

- **Rely on DNSSEC.** It proves who published the data, and not that the data is safe to act on.
- **Leave the check to each consumer.** Each one would repeat the rules, and one that forgot them would expose its network. A consumer also cannot see that an alias passed through a local zone unless it reads the whole chain.
- **Leave the check to the upstream resolver.** Some resolvers can filter private addresses, but many are not configured to, and the node cannot tell which do. The upstream does not know the context's local zones or its exceptions.
- **Follow a public alias into a local zone, and answer from that zone's own servers.** It would give the correct local data, but the remote party would still choose the internal name that the node resolves and dials.

### Local network changes happen after validation

Some networks change DNS answers, and a validating client must not accept a changed answer as validated. The crate never weakens validation for a network. It handles such a network in one of three ways.

**A local transformation after validation.** DNS64 (RFC 6147) synthesizes an AAAA record for a name that has only A records, from the A record and the network's NAT64 prefix (RFC 6052). A synthesized record has no valid signature, so a client that accepted it would see every signed name of that kind as bogus. The crate follows the practice for validating nodes (RFC 6147 Section 5.5, RFC 7050). Under local validation its upstream queries set the CD bit (RFC 6840 Section 5.9), so that a DNS64 server does not synthesize; it validates the real A records, and synthesizes locally. Hickory 0.26.4's validating handle clears the bit on every query it sends, so the adapter's connection provider, beneath that handle, sets it again ([the backend decision](#the-backend-behind-an-adapter-and-owned-public-types)). Under trusted upstream validation the crate clears the CD bit so that the upstream validates, and a DNS64 upstream then synthesizes.

Synthesis happens in the service helpers, when a target is expanded into its addresses, and never in the generic query, which keeps reporting what DNS said. A synthesized address is marked with the A record and the prefix it came from. It has the validation level of the A RRset, and the prefix is a dependency of its own, usually unauthenticated: a PREF64 option in a Router Advertisement (RFC 8781) carries no proof. The [address rule](#public-data-does-not-choose-internal-targets) applies to the A record before synthesis. With the Well-Known Prefix, the crate does not synthesize from the IPv4 addresses that RFC 6052 Section 3.1 excludes; that restriction does not apply to a network-specific prefix. A DNS64 server that ignores the CD bit can still return synthesized AAAA records, and for an unsigned name they validate as insecure. An AAAA address inside the context's known NAT64 prefix, from such a server or from a trusted DNS64 upstream, is therefore marked as synthesized by the network, so a consumer can tell it from a real address. The consumer may race synthesized IPv6 addresses against native IPv4 addresses (RFC 8305 Section 7).

The NAT64 prefix belongs to a network, so it is an input to the context. It comes from configuration, or from the platform, which reads a PREF64 option from the operating system and passes it in, and it can change at runtime. Discovery of the prefix through `ipv4only.arpa` (RFC 7050) is DNS, so the crate can implement it with the context's own resolvers.

This transformation is deferred to D5, with no planned date. NAT64 networks serve mainly mobile nodes, such as phones and laptops, which are not Hardy's first deployments. Hardy also has no portable way to learn the prefix. The PREF64 option reaches the operating system, which has no portable interface that passes it on, and discovery through `ipv4only.arpa` (RFC 7050, RFC 8880) finds the prefix when a context is built but sees a later change only by repeating the query. Until D5, a context has no NAT64 prefix and the crate does not synthesize. Under local validation its queries set the DO and CD bits, so a validating DNS64 server returns the real answers and does not synthesize (RFC 6147 Section 5.5): a target with only A records has no IPv6 path, and its IPv4 path, if the node has IPv4, stays usable. With a DNS64 server that ignores the CD bit, the node behaves as in the rejected alternative below: a synthesized record for a signed name is bogus, so the target's IPv6 path is rejected. Under trusted upstream validation the CD bit is clear, so a DNS64 upstream synthesizes, and the crate cannot tell a synthesized address from a native one, which stops working if the prefix changes. On a network with only IPv6 and NAT64, a node under local validation therefore has no usable address for a target with only A records, unless the DNS64 server ignores the CD bit and the target's zone is unsigned. This is a known limitation until D5.

**An explicit exception in the context.** Some locally served zones are insecure delegations in the public tree by design, such as `home.arpa` (RFC 8375), and their answers validate as insecure with no help. Others conflict with the public tree, such as allocator zero under ipn.arpa, whose absence the signed public zone proves, or a split-horizon view of a signed zone. These need a local-zone entry with a trust anchor of its own or an explicit acceptance policy ([Local namespaces](#local-namespaces-are-context-configuration)). An isolated network that runs its own signed root needs its own trust anchor, which the context holds.

**Upstream interference reported for what it is.** A filtering resolver, a response policy zone or a captive portal rewrites answers, and a rewritten answer fails validation. When a trusted upstream gives the reason in an Extended DNS Error ("Blocked", "Censored" or "Filtered", RFC 8914 Sections 4.16 to 4.18), the crate reports the result as filtered by the network's resolver, apart from bogus results, and keeps the response code. Captive-portal detection (RFC 8910) is not the crate's concern. Whether an upstream is trusted is itself a property of the network, which can announce its resolvers, encrypted ones included, through DNR (RFC 9463) or DDR (RFC 9462).

Rejected alternative: rely on the network's DNS64 synthesis. It needs no prefix, but a synthesized AAAA record fails validation for every signed name, so on a network with only IPv6 and NAT64 those names have no usable IPv6 address under "allow insecure". For an unsigned name, a synthesized record validates as insecure and cannot be told apart from a real AAAA record.

### One context per provisioning domain

A provisioning domain is a consistent set of network configuration: source addresses, resolvers, NAT64 prefix, search domains and trust (RFC 7556). A Hardy node can reach the network through several, for example a ground-station LAN, a satellite modem and a cellular link. Mixing them fails in known ways. A name resolved by one domain's resolver and dialled through another domain's link can reach the wrong host. A NAT64 prefix applied on the wrong link gives addresses that do not route. One cache shared by two split-horizon views gives one view's answers to the other.

A resolver context already isolates configuration and cache, so a context models one provisioning domain. Each context has a stable name. Every candidate records the context it came from, and the name is a metric label, which stays bounded because a node has few domains. The settings that a network provides (resolvers, trust in an upstream's AD bit, the NAT64 prefix, the usable address families) can change at runtime. The wall clock is the only process-wide state.

The name of a context stays the same across such changes, and so does its cache. A domain is a consistent view of the network, so an answer from one of its resolvers stays good when the network replaces that resolver, and a late answer from the old resolver is as good as one from the new. A node that moves to another network has not changed its settings. It has changed its domain, and the new domain has a context and a cache of its own, so a response from the network that the node has just left cannot steer a dial on the network it has joined. When the platform cannot tell whether the domain has changed, it builds a new context, because a cold cache costs queries and a mixed one can reach the wrong host.

A change of trust is different. The validation mode, the trust anchors, trust in an upstream, and the local zones with their acceptance policies decide the level of an answer, and a level reached under the old trust is no evidence under the new. Such a change starts a new generation of the context. The replacement of one trusted upstream by another that the same configuration trusts is a change of resolvers, not of trust. A step of the wall clock also starts a new generation ([the wall clock](#an-injectable-wall-clock)). Cache reuse, the coalescing of queries in flight, the reuse of candidates and the suppression of repeat lookups are each scoped to one generation. A query started under one generation completes for the callers that asked under it and for no one else, and a late answer neither fills the cache of a later generation nor starts a dial or suppresses a lookup under it. For example, when an operator withdraws a trust anchor whose key is compromised, no answer validated with that key is used again. The generation is not a metric label, because it grows without bound. Sessions that were established under an earlier generation are the consumer's concern.

A backend never changes. A new set of resolvers is a new backend beneath the same cache, and a new generation is a new backend beneath an empty cache.

A change to the usable address families changes no DNS answer, and a change to the NAT64 prefix, once D5 adds one, changes only the AAAA records that a DNS64 server synthesized from the old prefix, so both keep the generation and its cache. On a prefix change the crate also discards the cached AAAA records inside the old prefix. The crate drops the candidates derived under the old settings and derives them again from the cached records: it synthesizes from the new prefix, and queries a family that has just become usable. A new generation for these changes would discard the validated cache whenever a link comes or goes, and the node would validate again from a cold cache each time.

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
- **Node identity only.** The service number is not part of the name. `ipn:978879.2.7` and `ipn:978879.2.9` both map to `2.978879.ipn.arpa.`, and lookups and coalescing use the node name. The name comes from the fully qualified node number of the EID, whatever its service number.
- **Refused inputs.** The Null `ipn` URI and LocalNode `ipn` URIs are never looked up (Section 3.1). A `dtn` EID has no DNS mapping in this draft and is refused.
- **Public scope.** In a context with no local zone for them, names under allocator zero or an Experimental Use allocator are not sent to public DNS (Section 7.2).
- **The TCPCLv4 binding.** The service name is `_dtn-bundle._tcp.N.A.ipn.arpa.`. There is no fallback to address records at the base name (Section 3.2).

The next revision of the draft, now in preparation, changes two of these:

- **One allocator numberspace for three schemes.** Proposals for the `iac` (anycast) and `imc` (multicast) URI schemes reuse the `ipn` naming style and keep the `ipn` Allocator Identifier numberspace. Node numbers and group numbers stay independent in each scheme, but an allocator number identifies the same allocator in all three. The module's input is therefore a scheme, an allocator and a node or group number, not an `ipn` node ID alone. Allocator rules, such as the public-scope restriction, are written once and apply to every scheme; the DNS name layout beneath the allocator is per scheme.
- **SVCB in place of SRV.** The TCPCLv4 binding moves to SVCB records, and a record can carry the EID of its target ([Results are candidate sets](#results-are-candidate-sets-and-selection-is-separate)).

The rules live in one module because the draft is being restructured. A change to the draft changes this module and its tests, and nothing below it. General DNS users stay free to query any name.

The conversions from `hardy-bpv7`'s `Eid` sit behind the `bpv7` feature and cover the schemes that crate parses. For an `ipn` EID, in its current form (`Eid::Ipn`) or its legacy two-element form (`Eid::LegacyIpn`), the conversion takes the fully qualified node number, as `Eid::to_node_id` does, discarding the service number. `hardy-bpv7` has no `iac` or `imc` variant yet. Their textual forms do not parse: the only text form for a scheme that `hardy-bpv7` does not know is `unknown(<scheme number>):h'<encoded bytes>'`, and an EID of such a scheme decoded from a bundle keeps only its scheme number and encoded bytes. A caller therefore names those schemes through the module's own input type, which stays the input for any future scheme that `hardy-bpv7` does not model.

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

- **`bpa-server`'s resolver** (dial-on-demand plan, step P4) depends on `hardy-dns` and `hardy-dns-hickory`, builds the Hickory backend and the resolver context from configuration, and implements `bpa`'s resolver trait. It asks `hardy-dns` for the TCPCLv4 candidate set of a node, with the deployment's DNSSEC disposition, and with the allowance for [internal targets](#public-data-does-not-choose-internal-targets) only when the operator's configuration names the node, and turns the candidate set into a resolution with an attempt order. The dial-on-demand plan says that the resolver "applies the deployment's DNSSEC acceptance policy"; under this design it does so by passing the disposition as the threshold, and the result still reports each candidate's level. The handoff to `bpa`'s resolution keeps three distinctions, and no DNS type crosses into `bpa`:
  - **Absence and its lifetime.** An explicit or advisory unavailability and a negative answer each give the time for which the subsystem may hold off another lookup of that service for the EID, bounded as [Distinct outcomes](#distinct-outcomes-and-no-silent-truncation) describes. They are about the TCPCLv4 service only, and do not make the EID unreachable through another convergence layer or source. A policy rejection, a refused target, an incomplete result or a resolution failure is a failure, after which the subsystem backs off, and never an answer that the node has no candidates. Fallback to other sources, and whether to honour an advisory unavailability, stay the resolver's policy.
  - **Per-family paths.** A candidate with one usable address family is still a candidate, and its lifetime is that of its usable paths, not of the earliest record in the whole candidate.
  - **Advertised target EIDs.** An advertised target EID is the prospective identity of the target, which may be a relay for the queried node, and it is never an alternate EID of the queried node. Whether the resolution carries it, and whether it bears on a relay route, is for the dial-on-demand plan to decide.
- **`tcpclv4`** (dial-on-demand plan, step P3) receives a candidate's target name with its addresses. `Tcpclv4::connect` takes a socket address alone today, and its TLS server name is one configured name, `localhost` for loopback, or the IP address. The target name must reach the TLS handshake for RFC 9174 Sections 4.4.3 and 4.4.4.2 to apply. Once several provisioning domains are supported, the dial also needs the domain's source address or interface.
- **`tcpclv4-server`** depends on both crates in the same way, and replaces `lookup_host` for its configured peers, either directly or through the dial-on-demand subsystem when its `peers` move there. These lookups carry the allowance for [internal targets](#public-data-does-not-choose-internal-targets), because the operator chose the names and `lookup_host` accepts private addresses for them today.
- **Configuration.** `bpa-server` gains a DNS section: the context name, upstream servers (by default, the system configuration), trust anchors, local zones with their trust anchors or acceptance policies, the address families to query, a NAT64 prefix with D5, the address prefixes that public names may and may not lead to, cache limits and default constraints. The exact form is decided with the implementation.
- **Network-learned settings.** The platform passes in what the operating system learns from the network, such as which address families have usable addresses, and, with D5, a PREF64 option, and passes in changes as they happen.
- **Telemetry.** `bpa-server` and `tcpclv4-server` install `hardy-otel` when built with their optional `otel` feature, and it then exports the crate's `metrics` and `tracing` output with no further integration.
- **Out-of-tree consumers.** A DPP speaker or an HTTP gateway in the same process shares the `bpa-server` context; in another process it builds its own.

`bpa` gains no dependency on either crate, and no `hardy-proto` change follows from them alone. The trait, gRPC and adjacency changes for dialling are reviewed in the dial-on-demand plan.

## Standards Compliance

- **draft-ek-dtn-ipn-arpa-03.** Naming (Section 3.1), the TCPCLv4 binding (Section 3.2), CNAME and DNAME at the service name but not at a target (Section 3.4), result and failure handling (Section 4.1), caching during disruption (Section 4.2), locally served namespaces (Section 4.3), allocator ranges delegated by DNAME (Section 4.4), DNSSEC for every RRset involved and for CNAMEs synthesized from a DNAME (Section 5.2), DNSSEC validation by BP agents, locally or through a trusted validating resolver (Section 5.2.1), and the publication restrictions (Section 7.2). Section 5.3 states that the DNS-ID check "does not authenticate that Node ID", and that "discovery supplies no expected peer Node ID". The crate therefore returns locations only, and makes no claim about which node a session will reach. The next revision of the draft moves the TCPCLv4 binding to SVCB and shares the allocator numberspace with the `iac` and `imc` schemes; the BP naming module absorbs both.
- **RFC 2782.** SRV selection by priority and weight, the `.` Target of a singleton RRset as a positive declaration that the service is "decidedly not available", typed as explicit unavailability, and the rule that a target is not an alias.
- **RFC 1918, RFC 4193, RFC 6890 and RFC 8190.** Private and unique-local addresses, which do not belong in public DNS (RFC 1918 Section 3, RFC 4193 Section 4.4), and the registries that say which special-purpose addresses are globally reachable. The crate refuses the others when public data leads to them.
- **RFC 2308, RFC 6604 and RFC 9520.** Negative caching, with the negative TTL of RFC 2308 Section 5, a response code and denial that are about the last name of an alias chain (RFC 6604 Section 3), and caching of resolution failures.
- **RFC 4033, 4034 and 4035.** Validation states (RFC 4035 Section 4.3), with RFC 4035's indeterminate (records that could not be obtained) kept apart from RFC 4033 Section 5's (no covering trust anchor), unsupported algorithms treated as unsigned (RFC 4035 Section 5.2), bogus answers cached and not retried without validation (RFC 4035 Section 4.7), the signature validity check against the current time (RFC 4035 Section 5.3.1), the TTL of a validated RRset capped by its signature's expiration (RFC 4035 Section 5.3.3), which the crate extends to every signature in the chain of trust, what an upstream's AD bit asserts (RFC 4035 Section 3.2.3), and the conditions for trusting it (RFC 4035 Section 4.9.3).
- **RFC 6840 Sections 5.7 to 5.9.** The AD bit on queries and replies, and the CD bit on every upstream query of a validating resolver.
- **RFC 6840 Section 5.10 and RFC 6303 Section 7.** Trust anchors of their own for signed local zones, nested under the public root's anchor.
- **RFC 6672 Section 5.3.1.** A CNAME synthesized from a signed DNAME is unsigned, and is checked against the DNAME.
- **RFC 8914.** Extended DNS Errors, the only way to tell a bogus answer from other failures behind a trusted upstream validator, and to tell filtering from a validation failure. They explain a response code but do not change its processing (Section 3), so the crate keeps the response code beside them.
- **RFC 6147, RFC 6052, RFC 7050 and RFC 8781.** DNS64 and its CD-bit behaviour (RFC 6147 Section 5.5), the IPv6 address format for synthesis and the addresses it excludes under the Well-Known Prefix (RFC 6052 Section 3.1), prefix discovery through `ipv4only.arpa` (and RFC 8880, which reserves that name), and the PREF64 Router Advertisement option, all applied in D5.
- **RFC 7556 and RFC 8801.** Provisioning domains, and their discovery, which is deferred.
- **RFC 8375, RFC 9462 and RFC 9463.** `home.arpa` as an insecure delegation, and network-announced resolvers.
- **RFC 7646.** Negative trust anchors, for a limited time and never automatic (Section 2.1); an operator's remedy for a public zone that is signed wrongly, never used for local zones.
- **RFC 6891.** EDNS(0) is the backend's concern. The crate exposes no per-query EDNS options until a consumer needs one (open question 2).
- **RFC 9460.** SVCB and its selection and alias rules, with its own candidate type: an RRset that mixes modes read as AliasMode (Section 2.4.1), one AliasMode record picked at random (Section 2.4.2), an AliasMode TargetName of `.` typed as advisory unavailability (Section 2.5.1) that a client open to forged answers should ignore (Section 12), and a ServiceMode TargetName of `.` typed as the owner name (Section 2.5.2).
- **RFC 6698 and RFC 7671.** TLSA records are returned as data; the consumer matches certificates.
- **RFC 9174 Sections 4.4.3 and 4.4.4.2.** The target name of a TCPCLv4 candidate is the TLS server name and the DNS-ID reference identifier.
- **RFC 9174 Sections 4.4.4.3 and 4.6.** The node ID that a peer announces in SESS_INIT and the NODE-ID that its certificate proves, both kept apart from the EID that a zone advertises.

## Implementation Programme

- **D1, the resolver contract and backend spike.** The spike has been run, and [the backend decision](#the-backend-behind-an-adapter-and-owned-public-types) records its results. What remains is: both crates and the backend trait between them; the Hickory adapter with its two unbuilt layers; generic queries; the three validation modes with their levels, and the disposition as a threshold; the constraints; the injectable wall clock and its Hickory runtime provider; distinct negative outcomes; typed errors that keep the response code and any Extended DNS Error; filtering reported from Extended DNS Errors; the cache in `hardy-dns`; local zones, each with its backend; the rule that a public alias does not lead into a local zone; a named context with generations; and a fake backend for tests. The adapter's tests also cover the points that the spike did not show. A gap that they find is written into this document, with its remedy, before the API is published.
- **D2, discovery and BP naming.** SRV and SVCB candidate sets with state and lifetime per dependency and per address family, typed target meanings and typed discovery outcomes with the lifetime of each, whose names and payloads D2 settles, the rules for internal targets and addresses, with their exceptions, RFC 2782 selection, raw SVCB parameters with a provisional target EID, the BP naming module and the TCPCLv4 binding of draft -03. The tests show each special target meaning and each discovery outcome, equal treatment of equally weighted targets with different address counts, separate outcomes and expiry for the two address families of one target, and conversions from `ipn` EIDs with nonzero service numbers. The SVCB binding of the next draft revision follows once that revision is published.
- **D3, first consumers.** The `bpa-server` resolver of the dial-on-demand plan (its P4) and `tcpclv4-server`'s peers. These land with the dial-on-demand steps they depend on.
- **D4, TLSA and DPP.** TLSA lookups at any owner name and DPP's SVCB discovery at an administrative-domain name, tested with DPP fixtures. A full DPP speaker is not required.
- **D5, NAT64, deferred with no planned date.** A NAT64 prefix as a context input from configuration, local synthesis from validated A records, AAAA records inside the prefix marked as synthesized by the network, a validating DNS64 fixture that does not synthesize for queries with the CD bit set, and prefix changes, which discard the cached AAAA records inside the old prefix. Then, if a deployment needs them, the platform's PREF64 input and discovery through `ipv4only.arpa`, repeated to see changes.

## Open Questions

1. **Stale data during a disruption.** draft-ek-dtn-ipn-arpa-03 Section 4.2 leaves continued use of expired data to operational policy. A DTN node may lose its upstream resolver more often than an Internet host, so a serve-stale mode (RFC 8767) may be needed early. If it is added, a stale answer must be marked stale, and past validation must be kept apart from present validity.
2. **Per-query EDNS options.** An option that changes the answer would have to take part in cache identity, and an option the backend cannot honour would need a capability error. No consumer needs one yet, so this draft defers them. Is there a consumer that does?
3. **Trust-anchor management.** A built-in root trust anchor, a configured one, or both, and whether to follow RFC 5011 rollover.
4. **Discovery for `iac` and `imc` names.** The next draft revision gives these schemes DNS names under the shared allocator numberspace. What a lookup for an anycast or multicast group returns, and how a consumer uses it, is for the draft and its consumers to define; the crate needs only the naming rules and the record types.
5. **Several provisioning domains at once.** How `bpa-server` configures or learns several domains (RFC 8801), how a CLA binds a dial to a domain, and how the resolver orders candidates from different domains.
6. **The form of the exceptions for internal targets.** Whether the configuration allows address prefixes for the whole context or for each public zone, and whether a query's allowance covers names, addresses or both.
7. **Internal targets in the draft.** Whether the next draft revision adds public data that leads to internal names or addresses to its security considerations, and whether its publication restrictions (Section 7.2), which cover names only, also cover addresses that are not globally reachable.
8. **Later constraints.** Which limits to add after time, such as bytes received or signature checks, once there is experience with real lookups.

## Testing

No test plan exists yet; a unit test plan and a component test plan are written with D1. They use local DNS fixtures and a fake backend, never public DNS. The crate's cache and the other timers that Hardy owns run on Tokio's paused clock, and signatures are checked against a controlled wall clock. The fake backend tests the core's use of the trait; the backend's guarantees are tested against the real backend. The plans must cover:

- **Validation modes and dispositions.** Each level under each disposition in each mode, with results below the threshold returned as rejected; a "require secure" query to a context with validation disabled failing with a capability error; an indeterminate result reported apart from bogus and retried; stripped signatures in a zone whose parent has a DS record; validated negative answers.
- **Trusted upstream evidence.** An AD bit from a trusted upstream giving "asserted secure", with its source and scope, and never covering Additional addresses; a clear AD bit giving "not asserted"; an AD bit from an untrusted upstream ignored.
- **Failures and "ignore".** Bogus data with its records kept and with them withheld; SERVFAIL with and without an Extended DNS Error, with the response code kept; filtering reported from an Extended DNS Error; and "ignore" never causing a retry with validation disabled.
- **Bits on the wire.** DO and CD set and AD clear on every upstream query under local validation, and, with D5, a validating DNS64 fixture that does not synthesize for them (RFC 6147 Section 5.5); CD clear and AD set under trusted upstream validation.
- **The wall clock.** Signatures checked against an injected wall clock, including times before inception and after expiration; a wrong clock making unsigned zones under the anchor bogus; an entry that ends at the earliest signature expiration in its chain, when that signature is on a DNSKEY or DS RRset above the answer and every TTL has time left, for a secure answer, a denial and a provably insecure answer; an entry that stays usable when only the TTL of a key above it has run out; and a step of the wall clock forward and back, after which no earlier answer or proof is used.
- **Aliases.** A signed fixture after draft-ek-dtn-ipn-arpa-03 Section 4.4: a query for `_dtn-bundle._tcp.2.974848.ipn.arpa.` through a DNAME from `974848.ipn.arpa.` to `974848.space-agency.example.`, with the synthesized CNAME accepted because it matches the suffix substitution under the validated DNAME, and the terminal SRV and address RRsets validated independently. Negative cases: a synthesized CNAME whose substitution does not match, and an SRV target reached through a CNAME or a DNAME. CNAME chains at the service name, and the lifetime bound of every alias. A denial after an alias, for NXDOMAIN and for NODATA: a genuine one accepted with its level, and one without its NSEC records reported as bogus.
- **Candidates and expiry.** Per-dependency expiry; for one target, a secure SRV RRset and A RRset with a bogus AAAA RRset under "require secure", returning the IPv4 path and the rejected IPv6 outcome, the same with the families reversed and with different TTLs, and a bogus shared SRV RRset failing both paths; SVCB parameters the crate does not decode; partial results; constraints and bounds that mark a result incomplete.
- **Constraints.** One time limit shared by a lookup and its dependent lookups; a caller whose limit ends its wait while a shared exchange completes for the others; and a backend that refuses a constraint it cannot enforce.
- **Special targets.** A singleton SRV Target of `.` typed as explicit unavailability, and a `.` among other SRV records reported as malformed while the others are used; an SVCB AliasMode TargetName of `.` typed as advisory unavailability, and any other AliasMode target typed as an alias target and followed; an SVCB ServiceMode TargetName of `.` typed as the owner name of the record reached, after an alias and from a wildcard; an SVCB RRset that mixes modes read as AliasMode; and the generic query reporting each of these as the root name, without interpretation.
- **Discovery outcomes.** Each outcome of the service lookup (candidates, NXDOMAIN, NODATA, explicit and advisory unavailability, unsupported advertisements, policy rejection, refused target and resolution failure) with its validation evidence and lifetime; unavailability bounded by its RRset and its aliases (a 30-second alias in front of a 600-second SRV RRset allows at most 30 seconds); NXDOMAIN and NODATA held for their RFC 2308 negative TTL; policy rejections, refused targets, incomplete results and resolution failures never reported as absence; and partial successes keeping each failed, rejected, refused and unsupported advertisement beside the usable candidates.
- **Contexts and generations.** Isolation between contexts; request coalescing and cancellation; every candidate recording its context. A change of resolvers: entries from resolver A answer queries after the context switches to resolver B, and A's late answer still enters the cache. A change of trust, as a race: a query starts, a trust anchor is withdrawn, the same query is asked again, and the late answer, positive or negative, then neither fills the new cache nor starts a dial or suppresses a lookup under the new generation.
- **Internal targets.** A public CNAME, DNAME, SRV Target and SVCB TargetName that leads to a name in a local zone, each refused with no query to the local servers and no use of the public answer; the same for a secure answer. An address of each refused kind in A and AAAA records and in SVCB hints, and an internal IPv4 address inside an IPv4-mapped address and a NAT64 address, each refused while the target's other addresses stay usable. Local data that leads to a private address and to a public name; a lookup that leaves a local zone and then leads back into one, refused. Each exception: a local zone for an internal view, an allowed prefix, an added refused prefix, and the allowance on one query, which does not change the result of the next query for the same name.
- **BP naming.** The naming, refused inputs and public-scope rules, applied once for all schemes; `Eid::Ipn` and `Eid::LegacyIpn` with nonzero service numbers mapped from their fully qualified node number; `iac` and `imc` names given through the module's own input type.
- **Location and authorization.** A service target never changing the name used for an authorization lookup; an advertised target EID kept as a provisional prospective identity, and never reported as an alternate EID of the queried node.
- **Telemetry.** No metric label carrying a query name or a generation.
- **Address families.** A and AAAA queries made or skipped by the context's address families, and skipped families recorded on the candidate; an address-family change deriving the candidates again from the cached records, without a new generation; and, before D5 under local validation, an AAAA record that a DNS64 fixture ignoring the CD bit synthesized for a signed name, rejected as bogus while the target's IPv4 path stays usable.
- **NAT64, with D5.** Synthesis from validated A records, with its provenance and the excluded IPv4 ranges; AAAA records inside the prefix marked as synthesized by the network, in both validation modes; A queries on a NAT64 network with only IPv6; and a prefix change deriving the candidates again without a new generation, and discarding the cached AAAA records inside the old prefix, so that none is dialled as a native address.
- **Local zones.** A local zone with its own trust anchor giving secure results, unsigned local data at the "local policy" level, a name under two nested local zones answered by the longer one, and a failed local lookup never sent to public DNS.
