# Changelog

All notable changes to `hardy-echo-service` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- **BREAKING:** `EchoService::factory()` replaces the service's constructor: it is handed to `BpaRegistration::register_application` or `register_service` and the BPA builds and owns the service from it. The service is complete the moment it is built — the sink it replies through arrives in the `ServiceContext` and is an ordinary field, so there is no late-filled cell behind `unregister()` — and the endpoint it answers on is whatever the BPA settles, which an echo service never needs to look at.

## [0.2.0]

### Changed
- **BREAKING:** raised the `hardy-bpa`/`hardy-bpv7`/`hardy-async` requirements to their incompatible releases. `EchoService` implements `hardy_bpa::services::Service`, so consumers must move to `hardy-bpa` 0.2 in lockstep.
- Build echo replies via the chunked zero-copy Editor output, reusing the inbound buffer when possible to avoid an extra payload copy.
- Raised the minimum supported Rust version (MSRV) to 1.95.

### Fixed
- Propagate delivery/send failures from `on_receive` instead of swallowing them.

Releases before this version predate this changelog; see the git history for details.
