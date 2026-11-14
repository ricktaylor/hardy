# Changelog

All notable changes to `hardy-tools` (the `bp` CLI) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- `bp ping`'s duration arguments (`--interval`, `--timeout`, `--wait`, `--lifetime`) are parsed with `jiff`, replacing the unmaintained `humantime`. Days and weeks count as 24-hour multiples; months and years, which have no fixed length, are refused. Printed durations (RTTs, the wait notice) are whole days plus the rest balanced up to hours.
- `bp ping`'s reply service adapts to the `hardy-bpa` `Service::on_deliver` signature, which gains the delivered bundle's age (unused: the RTT is measured from this node's own send and receive times).
- `bp ping`'s built-in TCPCLv4 CLA declares its transfer MRU to the BPA at registration, folding it into the negotiated size cap.
- `bp ping --tls-insecure` and `--tls-ca` now conflict at argument parsing (previously both were accepted and rejected later at CLA startup), and problems with the CA directory are reported through the TCPCLv4 TLS loader's messages.

## [0.2.0]

### Changed
- Track the `hardy-bpa` routing restructure (dedicated routing table + fine-grained route actions) and the explicit `hardy-proto` gRPC server lifecycle.
- Raised all internal `hardy-*` dependency requirements to the v0.2.0 release line.
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
