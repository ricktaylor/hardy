# Changelog

All notable changes to `hardy-tools` (the `bp` CLI) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `bp send [OPTIONS] DESTINATION [PEER]` sends one bundle to a destination endpoint and prints the status reports that come back, exiting when the bundle is reported delivered or deleted, a bundle is delivered to the source endpoint, the wait expires, or on Ctrl+C. It embeds a BPA and dials one peer as `bp ping` does, and takes the same CLA and TLS options. The payload is `-p, --payload TEXT` or `-f, --file PATH` (`-` for standard input), and is empty when neither is given. The exit status is `1` when another node reported deleting the bundle, which is how a peer's "unroutable destination" test reads: the hop with no route deletes the bundle and reports reason 6 (RFC 9171 §5.4.2, §5.10). A bundle that never left this node — dropped at the originate door, or deleted by this node's own BPA — exits `2` instead, since it says nothing about what the peer would have done with it. Each report line carries the time elapsed at this end and, when the node gave one, its own status time; the reason code is shown against a deletion alone, because RFC 9171 §6.1.1 carries one reason code for the whole report and its Table 1 lists reasons a bundle was deleted.
- `--via NODE` names the next hop to route the destination through, for both `bp ping` and `bp send`. Only the way out is arranged: beyond the first hop, a reply or a status report needs the network to route back to the node ID the command runs as, so give `-S` a node ID the peer knows the way to.

### Changed
- Tracing diagnostics (`-v`) are written to standard error, leaving standard output to the lines a caller reads.
- `-S, --source` must name a service: a node's administrative endpoint, such as `ipn:1.0`, is refused while the command line is parsed. `bp ping` previously registered a service dynamically for such a source but still sent its pings from the administrative endpoint, so replies and reports came back to an endpoint it was not listening on.
- The peer address is a positional argument rather than `--peer`, is parsed as `ip:port`, and is required with a built-in CLA and refused with an external one, which dials peers of its own; it was previously accepted and rejected after the BPA had started, and an address given alongside an external CLA was silently unused.
- A `--cla` value that is neither `tcpclv4` nor a path is refused while the command line is parsed, rather than at CLA startup.
- The "External CLA started" notice is a tracing log line (`-v=info`), not an unconditional one on standard error.
- `bp ping` no longer sleeps after connecting the built-in TCPCLv4 CLA: `Tcpclv4::connect` returns once the session is registered.
- `bp ping`'s duration arguments (`--interval`, `--timeout`, `--wait`, `--lifetime`) are parsed with `jiff`, replacing the unmaintained `humantime`. Days and weeks count as 24-hour multiples; months and years, which have no fixed length, are refused. Printed durations (RTTs, the wait notice) are whole days plus the rest balanced up to hours.
- Tracks the `hardy-bpa` service registration change: `bp ping`'s service and `bp send`'s application register with `Lanes::Serial` (serial delivery).
- `bp ping`'s built-in TCPCLv4 CLA declares its transfer MRU to the BPA at registration, folding it into the negotiated size cap.
- `bp ping --lax-rfc9171` relaxes only the primary-block integrity check: `hardy-bpa`'s parse now refuses a bundle without a creation time and without a Bundle Age block, which RFC 9171 §4.4.2 makes malformed, so the option no longer admits one.
- `bp ping --tls-insecure` and `--tls-ca` now conflict at argument parsing (previously both were accepted and rejected later at CLA startup), and problems with the CA directory are reported through the TCPCLv4 TLS loader's messages.

### Fixed
- `bp ping` and `bp send` draw the default source's service number from the Private Use range 256–32767 (RFC 9758 §9.3) instead of 1–127, which contains 7, the number legacy echo services and every Hardy interop configuration use. An echo service that follows draft-ietf-dtn-echo-service-00 §3.3.1 answers no request from an echo service endpoint, so one run in 127 got no responses.
- `bp ping --count` now waits for the replies. Each ping requests deletion reports with report-to set to the client, and the embedded BPA reported every ping deleted the moment it was forwarded (the `hardy-bpa` fix for a completed hand-off), which released the ping's termination permit as it was sent: the run ended one interval after the last ping whatever `--wait` said, and a reply that arrived later counted as lost. A ping now resolves on its reply, a payload mismatch, or a deletion by a hop that dropped it, so `--wait` bounds the wait for replies as documented.
- `bp ping` sends from a host whose clock reads before 2000-01-01, such as a board without a real-time clock before its first time sync. Its pings carry a creation time of zero, which RFC 9171 §4.2.6 defines as unknown, and the Bundle Age block §4.4.2 then requires; every ping previously failed with "Failed to convert creation time".

## [0.2.0]

### Changed
- Track the `hardy-bpa` routing restructure (dedicated routing table + fine-grained route actions) and the explicit `hardy-proto` gRPC server lifecycle.
- Raised all internal `hardy-*` dependency requirements to the v0.2.0 release line.
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
