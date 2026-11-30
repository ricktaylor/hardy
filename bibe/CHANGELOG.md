# Changelog

All notable changes to `hardy-bibe` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `Error::Refused` — the BPA refused the encapsulating (outer) bundle at dispatch; surfaced from the forward path as a per-bundle failure.

### Removed

- `Error::ServiceRegistration`. Registering the decapsulation service is the CLA's act now, so a refusal arrives as `Error::Cla`, which replaces `Error::Dispatch` and covers both registering the CLA and dispatching through it.

### Changed

- `register(&Config, Arc<B>)` makes a single registration: it hands the BPA a factory for the CLA, and the CLA stands the rest up in its `on_register` — every tunnel the configuration lists as a virtual peer, then the decapsulation service, which re-injects through the sink the CLA already holds. The BPA builds and owns both halves, and each is complete the moment it exists: the CLA takes its sink and the settled size cap from the `cla::Context` it is built against, and the decapsulation service takes the CLA's sink as a constructor argument, so neither waits for one to be filled in later. Because all of it happens before `register_cla` returns, a tunnel the BPA will not accept as a peer, or a decapsulation service id it will not grant, undoes the whole registration and surfaces from `register` — there is no longer a window in which a CLA is attached with no service behind it. `register` takes the BPA as an `Arc` so the CLA can keep it.
- An encapsulated outer bundle that exceeds the size cap negotiated at registration is rejected deterministically at `forward` with `PayloadTooLarge` (a per-bundle error, so the peer queue is not swept), instead of being dispatched into a certain rejection. When no cap was negotiated, no pre-check applies.
- Adapted to the `hardy-bpa` `Acceptance` verdict contract, answering per bundle rather than per link. Forwarding: an outer bundle the BPA refuses fails that bundle alone (`Error::Refused`) instead of signalling `NoNeighbour`, which would sweep the whole peer queue back to `Waiting`; a disconnected sink remains the one link-scoped outcome. Receiving: a decapsulated inner bundle the BPA refuses is deterministic for those bytes (the inner cannot outgrow the outer), so the outer bundle is consumed rather than parked for a retry that could never succeed; a transient dispatch fault still parks the outer for retry.

Releases before this version predate this changelog; see the git history for details.
