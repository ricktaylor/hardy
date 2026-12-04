# Changelog

All notable changes to `hardy-tcpclv4-server` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- With the `otel` feature, the OTLP exporters reach an `https` collector over TLS. They trust the certificates in the PEM file named by `OTEL_EXPORTER_OTLP_CERTIFICATE` (or, for one signal, `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_CERTIFICATE`), and otherwise the platform's root certificates. A certificate file that cannot be loaded is a startup error naming the variable.

### Changed
- The `otel` feature is on by default, as it is for `hardy-bpa-server`: the server exports traces, metrics, and logs over OTLP/gRPC to `OTEL_EXPORTER_OTLP_ENDPOINT`, or to `localhost:4317` when that is unset, and the `metrics` macros record through OTLP instead of being discarded. Without a collector, export failures during the run are not logged; a failed final metrics export at exit is logged only when an `OTEL_EXPORTER_OTLP_*ENDPOINT` variable is set. Exit waits while the final exports are retried, or until they time out against a collector that never answers. A malformed endpoint variable, such as one that is not a URI, is a startup error naming the setting. Build with `--no-default-features` for console logging only.
- Static `peers` are kept connected: the server dials each again whenever no session to it remains, at most once every 5 seconds, until it is cancelled (a name lookup or dial in progress included) or unregisters from the BPA. It used to dial a peer only until the first session was up.
- A static peer that stays unreachable is logged at warn when the outage starts and at info when it ends, with the number of failed attempts; the redials in between log at debug. Every redial used to log an info and a warn line.
- Logging is set up by `hardy-otel` in every build: `log-level` is parsed by its `LogLevel`, and the console-only subscriber used without the `otel` feature is its `init`. Configuration files are unchanged. A refused `log-level` is reported as `invalid log level '<value>'` followed by the accepted values, and a serialized `log-level` is the lowercase name (`info` where it was `INFO`). In every build, the console turns off `reqwest`, `tonic`, `tower`, `h2` and `hyper_util` unless `RUST_LOG` names them.
- The configured transfer MRU is declared to the BPA at registration, so the effective size cap reported back (and advertised to peers in `SESS_INIT`) folds the BPA's own limit with the MRU.
- **BREAKING**: the TCPCLv4 keys move into a `cla` table beneath the server's own keys (`log-level`, `bpa-address`, `cla-name`, `peers`, which stay at the top level) and follow `hardy-tcpclv4`'s reshaped `config::Config` schema, the one `hardy-bpa-server`'s `clas:` entries read; an old flat key such as a top-level `segment-mru` is refused with `cla` among the keys named. The environment overrides follow the nesting as `HARDY_TCPCLV4_CLA__<KEY>` (`HARDY_TCPCLV4_CLA__TLS__REQUIRED` for a `tls` key; a `listeners` override is not expressible through the environment, as the removed `address` override was). The library's example configuration files (`example_config.toml`/`.yaml`) now live here. Absent keys defer to the library's defaults instead of restating them. The `address` key is replaced by `listeners`, a list with one entry per listening element: absent listens on the IANA-registered `[::]:4556`, and an empty list is the dial-only spelling that `address: null` used to be. An explicit `keepalive-interval: null` is refused at parse with the replacement named (`0` disables keepalives). Out-of-range values are startup errors instead of warnings: `contact-timeout` must be 1 to 60 seconds (RFC 9174 Section 4.2), and `segment-mru`, `transfer-mru`, and `connection-rate-limit` must be greater than zero.
- **BREAKING**: unknown config keys are refused at parse with the known keys listed (previously they were silently ignored), so the removed `address` key, or a typo, cannot quietly leave a default in force: an old `address: "127.0.0.1:4556"` config fails loudly instead of binding the default wildcard listener. The same strictness applies to the environment: a stray `HARDY_TCPCLV4_*` variable is a startup error, while `HARDY_TCPCLV4_CONFIG_FILE` remains the loader's own interface and is never treated as a schema key.
- **BREAKING**: the `tls` section is restructured. `required` replaces the top-level `require-tls`, so requiring TLS without configuring it cannot be written. The certificate and key move into an `identity` object (`identity.cert-file`/`identity.key-file`; a lone half is a parse error, and `private-key-file` remains an alias for `key-file`). The new `client-auth` key (`off` | `optional` | `required`) enables mutual TLS for inbound connections. The trust anchor is mandatory and spelled directly in the section: `ca-certs`, or the deliberately loud `insecure-skip-verify` (replacing the `debug.accept-self-signed` flag), which overrides `ca-certs` with a startup warning naming both keys rather than silently ignoring it, so a debug session is one line to flip. The TLS rules are judged by the library, with errors in the config's own vocabulary.

## [0.2.0]

### Added
- Peer configuration support — statically configured TCPCLv4 peers.

### Changed
- Raised the `hardy-tcpclv4`/`hardy-bpa`/`hardy-proto`/`hardy-async` dependency requirements to the v0.2.0 release line.
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
