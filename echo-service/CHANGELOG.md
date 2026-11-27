# Changelog

All notable changes to `hardy-echo-service` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `EchoService` implements `Debug`.

### Changed
- The `instrument` feature puts a `tracing` span on each delivery, carrying the bundle id; it enabled `tracing`'s attribute macros and nothing used them.
- The response payload block carries the request payload block's CRC type, including no CRC, instead of CRC-32C unconditionally, so a peer that omits the payload CRC it cannot verify receives a response without one. The primary block keeps CRC-32C.
- One `EchoService` serves every endpoint it is registered on, keeping a sink per endpoint and answering each request from the endpoint that was pinged.

### Fixed
- A request whose source is an echo service endpoint, either ipn service 128 or the service of the endpoint the request was delivered to, gets no response, as draft-ietf-dtn-echo-service-00 Section 3.3.1 requires. Such a request is a response from another echo service, and answering it let two echo services exchange the responses to one forged request without end.
- A request whose payload block is under a Block Confidentiality Block gets no response, instead of a response carrying the ciphertext in an unprotected payload block.
- The crate builds standalone again: the `hardy-bpa` dependency now enables `tokio` explicitly (previously only workspace feature unification made any configuration compile). Temporary until hardy-bpa's no_std build is complete.

## [0.2.0]

### Changed
- **BREAKING:** raised the `hardy-bpa`/`hardy-bpv7`/`hardy-async` requirements to their incompatible releases. `EchoService` implements `hardy_bpa::services::Service`, so consumers must move to `hardy-bpa` 0.2 in lockstep.
- Build echo replies via the chunked zero-copy Editor output, reusing the inbound buffer when possible to avoid an extra payload copy.
- Raised the minimum supported Rust version (MSRV) to 1.95.

### Fixed
- Propagate delivery/send failures from `on_receive` instead of swallowing them.

Releases before this version predate this changelog; see the git history for details.
