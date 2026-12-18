# Changelog

All notable changes to `hardy-bpa-server` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- With the `otel` feature, startup logs at `info` the OTLP endpoint each signal is exported to.

### Changed
- `--upgrade-store` (`-u`) runs recovery too, as `--recover-store` does: an upgrade can remove records for recovery to rebuild from the bundle data, so an upgrade on its own would strand that data until the next recovery. Its help says the upgrade runs in place and cannot be undone, and `--recover-store`'s says it reconciles the metadata store with the bundle store, where it claimed to recover damaged records.
- Logging is set up by `hardy-otel` in every build: `log-level` is parsed by its `LogLevel`, and the console-only subscriber used without the `otel` feature is its `init`. Configuration files are unchanged. A refused `log-level` is reported as `invalid log level '<value>'` followed by the accepted values, and a serialized `log-level` is the lowercase name (`info` where it was `INFO`). In every build, the console turns off `reqwest`, `tonic`, `tower`, `h2` and `hyper_util` unless `RUST_LOG` names them.
- A malformed `OTEL_EXPORTER_OTLP_*` variable, such as an endpoint that is not a URI, is a startup error naming the setting instead of a panic.
- With the `otel` feature, exported spans carry `hardy-bpa-server` as their instrumentation scope, as its metrics do, instead of `tracing-otel-subscriber`.
- The `max-bundle-size` config key is a `u64` byte count (was bounded by the platform's pointer width), so a 32-bit node accepts the same configuration file as a 64-bit one; a value beyond the target's addressable bound is clamped by the library. A configured tcpclv4 CLA's transfer MRU is declared to the BPA at registration, so the effective size cap the CLA advertises to peers folds both limits.
- The `rfc9171-validity` checks are enforced by the BPA itself at the ingress gate (mapped onto `BpaBuilder::primary_block_integrity`/`bundle_age_required`) instead of a registered filter; the config keys and their defaults are unchanged, and a rejected bundle is now dropped before its payload is received or stored.
- Command-line parsing uses clap: the version flag is `-V`/`--version`, and lowercase `-v` no longer prints the version.
- `status-reports`, `poll-channel-depth`, `processing-pool-size`, `storage.lru-capacity`, `storage.max-cached-bundle-size`, the `type: "memory"` backend knobs (`max-bundles`, `capacity`, `min-bundles`), the `rfc9171-validity` checks, and the `static-routes` keys (`routes-file`, `priority`, `protocol-id`) are optional: absent keys defer to the library's own defaults (previously restated by this crate) instead of being written into the loaded configuration. The storage backend schemas (`memory`, `sqlite`, `postgres`, `localdisk`, `s3`) and the `rfc9171-validity` schema are owned by this crate (previously deserialized through the storage crates' and `hardy-bpa`'s types); the keys are unchanged (except the `postgres` pool timings, next bullet), and an `s3` entry without a `bucket` is now a parse error instead of a startup error, a `postgres` entry with `max-connections: 0` and a memory bundle entry with `min-bundles: 0` are parse errors, and an `s3` `multipart-threshold` below the part size is a startup error (previously an unenforced doc claim), while one above the S3 5 GiB `PutObject` limit, or a `multipart-part-size` outside the S3 part bounds, is a parse error.
- **BREAKING**: the `postgres` pool timings are the duration keys `connect-timeout`, `idle-timeout`, and `max-lifetime`, written as duration strings (e.g. `30s`, `10m`, `1h 30m`, or ISO 8601 `PT30S`; days, weeks, months and years are refused) and required to be greater than zero, replacing the unit-suffixed integer keys `connect-timeout-secs`, `idle-timeout-mins`, and `max-lifetime-mins`.
- **BREAKING**: `type: "tcpclv4"` entries in the `clas` list follow `hardy-tcpclv4`'s reshaped `config::Config` schema, the one `hardy-tcpclv4-server` reads. Absent keys defer to the library's defaults instead of restating them. The `address` key is replaced by `listeners`, a list with one entry per listening element: absent listens on the IANA-registered `[::]:4556`, and an empty list is the dial-only spelling that `address: null` used to be. An explicit `keepalive-interval: null` is refused at parse with the replacement named (`0` disables keepalives). Out-of-range values are startup errors instead of warnings: `contact-timeout` must be 1 to 60 seconds (RFC 9174 Section 4.2), and `segment-mru`, `transfer-mru`, and `connection-rate-limit` must be greater than zero.
- **BREAKING**: unknown keys in a `type: "tcpclv4"` CLA entry and its `tls` block are refused at parse with the known keys listed (previously they were silently ignored), so the removed `address` key, or a typo, cannot quietly leave the default wildcard listener in force. A malformed entry of a known CLA type is now a startup error: previously its parse error was swallowed by the unknown-CLA-type fallback and the entry was ignored with a warning, which also silently defeated the `keepalive-interval: null` refusal. Entries of genuinely unknown CLA types are still tolerated and ignored with a warning.
- **BREAKING**: the whole config-file schema now refuses unknown keys with the known keys listed, extending the tcpclv4-entry strictness to every section: the top level, the storage backends and cache knobs, the `grpc` block, `bpsec` and its bindings, `rfc9171-validity`, `static-routes`, and `built-in-services`. A section this build was compiled without (e.g. `grpc` in a build without the feature) is now a parse error instead of being silently ignored. Entries of unknown CLA types and unknown `policies` types remain the deliberate extension points and are still tolerated. The same strictness applies to the environment: a stray `HARDY_BPA_SERVER_*` variable is a startup error, while `HARDY_BPA_SERVER_CONFIG_FILE` remains the loader's own interface and is never treated as a schema key.
- **BREAKING**: the `tls` block of a tcpclv4 CLA entry is restructured, in lockstep with `hardy-tcpclv4-server`. `required` replaces the entry-level `require-tls`, so requiring TLS without configuring it cannot be written. The certificate and key move into an `identity` object (`identity.cert-file`/`identity.key-file`; a lone half is a parse error, and `private-key-file` remains an alias for `key-file`). The new `client-auth` key (`off` | `optional` | `required`) enables mutual TLS for inbound connections. The trust anchor is mandatory and spelled directly in the block: `ca-certs`, or the deliberately loud `insecure-skip-verify` (replacing the `debug.accept-self-signed` flag), which overrides `ca-certs` with a startup warning naming both keys rather than silently ignoring it. The TLS rules are judged by the library, with errors in the config's own vocabulary.
- The `node-ids` configuration key is renamed `admin-endpoints`, naming what it always stored: the node's administrative endpoints, at most one per scheme (`ipn:[A.]B.0` or `dtn://node/`). `node-ids` remains accepted as an alias.
- **BREAKING**: the `ipn-legacy-filter` cargo feature is removed and the `ipn-legacy-nodes` config key is always available (previously feature-gated; a build without the feature refused the key). The key now drives the BPA's built-in per-hop re-encode (`BpaBuilder::ipn_legacy_peers`) instead of registering the standalone `IpnLegacyFilter`, which had become inert — nothing populates the `BundleMetadata::next_hop` field it reads. The built-in rewrites the transmitted wire form only and never replaces the stored bundle's primary block.
- A watched static-routes file that is deleted keeps the installed routes. A deletion used to withdraw every route, and so did a file absent for longer than the watcher's debounce. To withdraw them, leave the file with no routes: empty, blank, or with every line commented out. A file missing at startup is logged as a warning, not an error.
- Each static-routes load logs how many routes it added, removed and left unchanged, and a reload that withdraws every route because the file contains none logs a warning naming the file.

### Fixed
- A static-routes parse error shows its line cut to a window around the caret, counted in characters. An error past column 65,535 used to panic while its caret was built, and a file whose lines end in a carriage return alone reports the right line number. A message is cut to 200 characters. A line terminator or other control character in a diagnostic is shown escaped, as `\r` for a carriage return, so each diagnostic is three lines, and a tab on the shown line is a space, so the caret stays under its character.
- A word in the static-routes file that starts with a keyword, such as `dropped`, is reported where the word starts, not as `drop` followed by `ped`.
- A refused static-routes value is reported at the value with its own message, such as `invalid priority: number too large to fit in target type`. The messages for a bad EID pattern, next hop, reason code and priority were never shown: the parser's generic `found … expected …` text replaced each of them, so `drop 255` read `found '2' expected inline whitespace, priority, newline, or end of input`. Every refused value in the file is reported, until the parser meets a line it cannot read at all, and a load shows at most 20 diagnostics followed by a count of the rest.
- A watched static-routes file that fails to read or parse on reload keeps the installed routes. Previously the error became an empty route list, so one bad edit withdrew every static route, operator `drop` routes included.
- An edit that only names the default priority on a static route, or drops it, no longer withdraws and re-adds the route.
- With the `otel` feature, a `RUST_LOG` directive for `reqwest`, `tonic`, `tower`, `h2`, or `hyper_util` reaches the console. It used to be replaced by `=off`, so `RUST_LOG=tonic=debug` logged nothing.
- With the `otel` feature, exported spans follow `log-level` and `RUST_LOG`, and the gRPC crates' own spans are no longer exported. Every span used to be exported whatever the level, and every `trace!` and `debug!` call site was enabled.
- With the `otel` feature, the OTLP exporter's own warnings are no longer exported as log records.

## [0.2.0]

### Added
- BPSec key configuration: EID-pattern key bindings with role-gated key release.
- `service-priority` is now configurable through the config file.

### Changed
- Default to persistent storage (SQLite metadata + localdisk bundles) instead of in-memory.
- Routing: dedicated routing table with fine-grained route actions, and a restructured routing module layout.
- Explicit gRPC server lifecycle (build then serve) via `hardy-proto`'s `GrpcServer`.
- Use the shared `hardy-async` file watcher; reorganised static-routes handling; flattened the module structure (build moved to `main`, config split out).
- Track the `hardy-bpa` `filters` → `filter` module rename.
- Raised all internal `hardy-*` dependency requirements to the v0.2.0 release line.
- Raised the minimum supported Rust version (MSRV) to 1.95.

### Fixed
- Surface route-validation errors through `Result` from the RIB.
- Refuse to start when the configured default storage backend is compiled out.

Releases before this version predate this changelog; see the git history for details.
