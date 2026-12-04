# Changelog

All notable changes to `hardy-tools` (the `bp` CLI) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- Tracing diagnostics (`-v`) are written to standard error, leaving standard output to the lines a caller reads.
- `bp ping -S, --source` must name a service: a node's administrative endpoint, such as `ipn:1.0`, is refused while the command line is parsed. A source that named none was registered dynamically but still sent its pings from the administrative endpoint, so replies and reports came back to an endpoint `bp ping` was not listening on.
- `bp ping`'s peer address is required unless `--cla` names an external CLA binary, which dials its own peers, and is parsed as `ip:port`; it was previously accepted and rejected after the BPA had started.
- A `--cla` value that is neither `tcpclv4` nor a path is refused while the command line is parsed, rather than at CLA startup.
- The "External CLA started" notice is a tracing log line (`-v=info`), not an unconditional one on standard error.
- `bp ping` no longer sleeps after connecting the built-in TCPCLv4 CLA: `Tcpclv4::connect` returns once the session is registered.
- `bp ping`'s duration arguments (`--interval`, `--timeout`, `--wait`, `--lifetime`) are parsed with `jiff`, replacing the unmaintained `humantime`. Days and weeks count as 24-hour multiples; months and years, which have no fixed length, are refused. Printed durations (RTTs, the wait notice) are whole days plus the rest balanced up to hours.
- `bp ping`'s built-in TCPCLv4 CLA declares its transfer MRU to the BPA at registration, folding it into the negotiated size cap.
- `bp ping --tls-insecure` and `--tls-ca` now conflict at argument parsing (previously both were accepted and rejected later at CLA startup), and problems with the CA directory are reported through the TCPCLv4 TLS loader's messages.

### Fixed
- `bp ping --count` now waits for the replies. Each ping requests deletion reports with report-to set to the client, and the embedded BPA reported every ping deleted the moment it was forwarded (the `hardy-bpa` fix for a completed hand-off), which released the ping's termination permit as it was sent: the run ended one interval after the last ping whatever `--wait` said, and a reply that arrived later counted as lost. A ping now resolves on its reply, a payload mismatch, or a deletion by a hop that dropped it, so `--wait` bounds the wait for replies as documented.

## [0.2.0]

### Changed
- Track the `hardy-bpa` routing restructure (dedicated routing table + fine-grained route actions) and the explicit `hardy-proto` gRPC server lifecycle.
- Raised all internal `hardy-*` dependency requirements to the v0.2.0 release line.
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
