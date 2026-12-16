# Changelog

All notable changes to `hardy-tcpclv4-server` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- The `log-format` config key (`HARDY_TCPCLV4_LOG_FORMAT`) selects the console log layout: `pretty` (default), the existing coloured text on stdout, or `json`, one JSON object per event on stderr with `timestamp`, `level`, `target`, `message` and the event's fields as top-level keys. The key exists in builds with the `otel` feature; a build without it refuses the key as unknown.

### Changed
- The configuration file in use is logged at info, as `loaded configuration` with a `config_file` field, once logging is set up, instead of being printed to stderr before it; with `log-format: json` it is a JSON record like every other line.
- An error that stops the server after logging is set up is logged at error and the process exits with status 1, instead of the error being returned from `main` and printed to stderr as `Error: …`; with `log-format: json` it is a JSON record like every other line.
- Static `peers` are kept connected: the server dials each again whenever no session to it remains, at most once every 5 seconds, until it is cancelled (a name lookup or dial in progress included) or unregisters from the BPA. It used to dial a peer only until the first session was up.
- A static peer that stays unreachable is logged at warn when the outage starts and at info when it ends, with the number of failed attempts; the redials in between log at debug. Every redial used to log an info and a warn line.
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
