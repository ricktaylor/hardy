# hardy-echo-service Design

In-process echo service implementing [draft-ietf-dtn-echo-service](https://datatracker.ietf.org/doc/html/draft-ietf-dtn-echo-service-00) for bundle round-trip testing.

## Design Goals

- **Conformance.** Produce, for each request bundle, exactly the response bundle that draft-ietf-dtn-echo-service Section 3.3 specifies, and no other bundle.

- **Interoperability.** Produce a response that the widest range of BPv7 implementations accepts, since the service's purpose is to verify connectivity with peers that may implement less of RFC 9171 than Hardy does.

- **In-process deployment.** Run within the BPA process with no IPC, so that `hardy-bpa-server` embeds the library directly.

- **Minimal footprint.** Keep the service to receiving a bundle, deriving the response from it, and submitting the response to the BPA; routing, extension block handling, and security policy stay with the BPA.

## Architecture Overview

The echo service implements the BPA's `Service` trait. The BPA delivers a bundle addressed to a registered endpoint as a segment stream; the service buffers the stream, parses the bundle, builds a fresh response bundle, and submits it through the `ServiceSink` the BPA gave it for that endpoint at registration.

```
Request bundle                    Echo service                        Response bundle
──────────────                    ────────────                        ───────────────
src: ipn:2.1    ──► on_deliver() ──► parse ──► Builder ──► sink.send() ──► src: ipn:1.7
dst: ipn:1.7        (buffer)                   (fresh                      dst: ipn:2.1
payload: [...]                                  bundle)                    payload: [...]
```

The rules that derive the response from the request live in the crate's `response` module, apart from the sink plumbing in the service itself; the module's `build` function returns the response bytes or the reason there are none. Only the payload is reflected. The response is a bundle the node sources: it has its own creation timestamp, and its primary block fields and control flags are set from the request field by field rather than copied.

## Key Design Decisions

### Service trait rather than Application trait

The service implements `hardy_bpa::services::Service` rather than the higher-level `Application` trait, so it receives the complete request bundle. The response depends on the request's primary block (source, destination, lifetime, report-to, and control flags) and on the payload block's CRC type as well as its content, and the raw bundle is where all of these are read from.

### A fresh bundle rather than an edited copy

The response is built with the `hardy_bpv7` `Builder` from the request's fields, not by editing the request in place. draft-taylor-dtn-echo-service-00 described the response as the request with its endpoints swapped, and an earlier version of this crate edited the request accordingly. Its successor, now draft-ietf-dtn-echo-service-00, forbids reusing the request's creation timestamp, forbids copying the control flags wholesale, and makes reproducing extension blocks optional, so a copy would have to be unpicked field by field; building a new bundle states the response's content directly. The cost is one copy of the payload into the response.

### Which request fields the response takes

Each field follows draft-ietf-dtn-echo-service Section 3.3.2 and Section 3.3.2.1:

- Destination and source are the request's source and the endpoint the request was addressed to.
- The lifetime is the request's, the first option the draft names. The BPA has no local bundle lifetime policy, so the response lives as long as the request asked to.
- The report-to EID and the four status-report-request flags, with the status-time flag, are taken from the request only when the request asked for a status report, so that an observer follows both legs of the exchange; otherwise they take the node-sourced defaults.
- The "bundle must not be fragmented" flag is copied.
- Every other flag takes its default; in particular the administrative record and application acknowledgement flags are never set.

### Encrypted payloads

A request whose payload block is the target of a Block Confidentiality Block gets no response. RFC 9172 Section 1.4 makes the bundle destination the security acceptor of every security block it receives, so the BCB is for this node to process, and the service has no keys with which to do so. The BPA decrypts the payload for the `Application` trait but hands the `Service` trait the bundle as received, so the service would otherwise reflect the ciphertext in an unprotected payload block, bytes the requester never sent. The alternative of asking the BPA for a decrypted payload is a change to the `Service` contract rather than to this crate.

### Requests from echo service endpoints

A request whose source is an echo service endpoint gets no response (draft Section 3.3.1). Only an echo service sources bundles from an echo service endpoint, and then only responses, so such a request is a response from another echo service, usually caused by a request whose source was forged. Answering it would start an exchange between the two echo services that nothing ends, since each response is a new bundle with its own creation timestamp and lifetime. The service recognises ipn service number 128, the first value of the Standards Action range from which the draft asks IANA to assign the echo service number, and the service of the endpoint the request was delivered to, since the node's configuration already names that service as echo. It does not recognise an echo service endpoint on any other service number.

### Payload block CRC type

The response payload block carries the request payload block's CRC type, including no CRC when the request had none; the primary block always carries CRC-32C.

RFC 9171 Section 4.3.2 leaves the CRC of a canonical block optional, and the draft does not constrain it, so either a fixed CRC-32C or a mirrored type conforms. Mirroring is chosen for interoperability: a peer that sends a payload block without a CRC, or with CRC-16 X.25, has shown what it emits, and a peer that cannot verify a CRC-32C may delete a bundle that carries one. The primary block is new content sourced by this node, and RFC 9171 Section 4.3.1 requires its CRC type to be non-zero, so it keeps the builder's CRC-32C.

### Reflection safeguards

Section 5.1 and Section 5.3 of the draft ask that the size of the requests an echo service answers, and the rate at which it answers them, be limited, since a request with a forged source directs the response at a victim. The service sets no size limit of its own. The BPA refuses a bundle above its `max-bundle-size` before any service sees it, a response is the same size as its request, and a path size probe such as `bp ping -s` needs the largest payload the network carries; Section 5.3 says these protections need not be implemented by the echo service itself where the BPA can provide them before requests are delivered. The service does not rate-limit responses, and nothing in Hardy declines requests by rate today, which is what draft Section 4.2 means by rate limiting; the BPA's TBF and HTB egress policies delay a CLA's outgoing bundles but decline none. Draft Sections 4.1 and 5.3 let the BPA provide the limit before delivery, where every service's traffic is visible; that is where it belongs, and it is not implemented yet.

### Permanent and transient failures

A request gets no response for the reasons `response::Error` names: it does not parse, it comes from the null endpoint, it is an administrative record, it comes from an echo service endpoint, it has no payload block, or its payload block is under a Block Confidentiality Block. In each case `on_deliver` returns success so that the BPA does not retry a delivery that cannot succeed. Only a failed submission of the response is returned as an error, since the BPA can retry it.

## Integration

### With hardy-bpa

The service implements `hardy_bpa::services::Service`. One instance may be registered on several endpoints: it keeps the `ServiceSink` it is given in `on_register` for each endpoint in a map under a `hardy_async` spin `Mutex`, and drops it in `on_unregister`. A response goes through the sink of the endpoint the request was delivered to, cloned out of the map so that the lock is not held across the send. It submits responses through `ServiceSink::send`, after which the BPA applies its normal outbound processing. Status notifications are ignored.

### With hardy-bpa-server

When compiled with the `echo` feature, the server instantiates an `EchoService` for each endpoint listed under `built-in-services.echo` in its configuration and registers it with the BPA.

## Standards Compliance

- [draft-ietf-dtn-echo-service-00](https://datatracker.ietf.org/doc/html/draft-ietf-dtn-echo-service-00), Section 3.3: when a response is sent, and the response's primary block, control flags, payload block, and extension blocks. The service reproduces no extension block from the request; the BPA adds those its outbound processing requires.
- [RFC 9171](https://www.rfc-editor.org/rfc/rfc9171.html) Section 4.3.1 and Section 4.3.2: the primary block's CRC type is non-zero, and the payload block's CRC type is the request's.

## Testing

- [Test Plan](test_plan.md) - the echo contract through the `Service` trait, and the flag derivation
- [Test Coverage Report](test_coverage_report.md) - current verification status
