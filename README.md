# Hardy

A performant, compliant, and extensible BPv7 DTN solution for the Cloud.

[![Build](https://github.com/ricktaylor/hardy/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/ricktaylor/hardy/actions/workflows/build.yml)
[![Security audit](https://github.com/ricktaylor/hardy/actions/workflows/security_audit.yml/badge.svg)](https://github.com/ricktaylor/hardy/actions/workflows/security_audit.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-2024%20edition-orange.svg)](https://www.rust-lang.org/)

## Overview

Hardy is a modular implementation of the Bundle Protocol Version 7 (BPv7) as defined in [RFC 9171](https://datatracker.ietf.org/doc/html/rfc9171), designed for Delay-Tolerant Networking (DTN) applications. Written in reliable, accessible, asynchronous Rust, many components are rigorously tested using fuzzing to ensure robustness and security.

## Table of Contents

- [Hardy](#hardy)
  - [Overview](#overview)
  - [Table of Contents](#table-of-contents)
  - [Features](#features)
  - [Components](#components)
    - [Core Libraries](#core-libraries)
    - [Storage Engines](#storage-engines)
    - [Convergence Layer Adapters](#convergence-layer-adapters)
    - [Services](#services)
    - [Servers \& Tools](#servers--tools)
  - [Extensions](#extensions)
  - [Getting Started](#getting-started)
    - [Prerequisites](#prerequisites)
    - [Building](#building)
    - [Running the BPA Server](#running-the-bpa-server)
    - [CLI Tools](#cli-tools)
  - [Interoperability](#interoperability)
  - [Documentation](#documentation)
  - [Contributing](#contributing)
  - [License](#license)

## Features

- Full RFC 9171 BPv7 bundle protocol support
- BPSec (RFC 9172/9173) for bundle security with HMAC-SHA and AES-GCM
- RFC 9174 TCPCLv4 convergence layer with TLS
- Pluggable storage backends (local filesystem, SQLite, PostgreSQL, S3)
- Time-Variant Routing with recurring schedule support
- Configurable ingress/egress filter pipeline
- gRPC API for application and CLA integration
- OpenTelemetry integration for observability (traces, metrics, logs)
- Interoperability verified against 8 independent BPv7 implementations
- `no_std` compatible core libraries for embedded use

## Components

### Core Libraries

| Crate | Description |
|-------|-------------|
| [**`hardy-cbor`**](./cbor/) | RFC 8949 compliant Canonical CBOR encoder/decoder with streaming API. `no_std` compatible. |
| [**`hardy-bpv7`**](./bpv7/) | RFC 9171 BPv7 implementation with bundle creation, parsing, and manipulation. Includes BPSec support for integrity (BIB) and confidentiality (BCB) blocks. `no_std` compatible. |
| [**`hardy-bpa`**](./bpa/) | Complete Bundle Processing Agent library implementing DTN routing, dispatching, filter pipeline, RIB management, and CLA/service interfaces. |
| [**`hardy-frame`**](./frame/) | Stackable transmit and receive halves for the frame services (AOS, Space Packets, Ethernet, UDP, QUIC datagrams) below frame-based convergence layers. `no_std` compatible. |
| [**`hardy-eid-patterns`**](./eid-patterns/) | EID pattern parsing and matching for IPN and DTN URI schemes with glob support. |
| [**`hardy-async`**](./async/) | Runtime-agnostic async primitives including TaskPool, sync wrappers (Mutex, RwLock, Once), and cancellation tokens. |
| [**`hardy-proto`**](./proto/) | Protobuf v3 and gRPC API definitions for BPA-to-application and BPA-to-CLA communication. |
| [**`hardy-otel`**](./otel/) | OpenTelemetry integration for distributed tracing, metrics, and structured logging. |

### Storage Engines

| Crate | Description |
|-------|-------------|
| [**`hardy-sqlite-storage`**](./sqlite-storage/) | SQLite-based metadata storage engine with automatic schema migration. |
| [**`hardy-postgres-storage`**](./postgres-storage/) | PostgreSQL-based metadata storage engine. |
| [**`hardy-localdisk-storage`**](./localdisk-storage/) | Filesystem-based bundle storage with configurable fsync and recovery support. |
| [**`hardy-s3-storage`**](./s3-storage/) | S3-compatible object storage for bundle data, supporting AWS S3 and MinIO. |

### Convergence Layer Adapters

| Crate | Description |
|-------|-------------|
| [**`hardy-tcpclv4`**](./tcpclv4/) | RFC 9174 TCPCLv4 implementation with TLS support, session management, and structured logging. |
| [**`hardy-file-cla`**](./file-cla/) | File-system-based CLA for bundle exchange via watched directories. |
| [**`hardy-bibe`**](./bibe/) | Bundle-in-Bundle Encapsulation (BIBE) for tunneling bundles through intermediate networks. |

### Services

| Crate | Description |
|-------|-------------|
| [**`hardy-echo-service`**](./echo-service/) | Echo service for testing and diagnostics - reflects bundles back to sender. |

### Servers & Tools

| Crate | Description |
|-------|-------------|
| [**`hardy-bpa-server`**](./bpa-server/) | Modular BPv7 Bundle Processing Agent server with gRPC API, multiple storage backends, and static routing. |
| [**`hardy-tcpclv4-server`**](./tcpclv4-server/) | Standalone TCPCLv4 listener and session handler. |
| [**`hardy-bpv7-tools`**](./bpv7/tools/) | CLI (`bundle`) for bundle operations: create, inspect, validate, sign, encrypt, and more. |
| [**`hardy-cbor-tools`**](./cbor/tools/) | CLI (`cbor`) for CBOR inspection and conversion between binary, CDN, and JSON formats. |
| [**`hardy-tvr`**](./tvr/) | Time-Variant Routing agent — installs and withdraws routes based on contact schedules (cron, file, gRPC). |
| [**`hardy-tools`**](./tools/) | General DTN utilities including the `bp` command for ping and bundle operations. |

## Extensions

Hardy is extended without changes to this workspace:

- **Over gRPC:** convergence layer adapters, routing agents, services and applications run as separate processes and attach to a stock `hardy-bpa-server` through the APIs in [`hardy-proto`](./proto/).
- **In process:** anything, including filter packs and storage backends, builds against the public traits of the unmodified `hardy-bpa` crate.

Extensions maintained outside the workspace are listed in [Extensions](./docs/extensions.md); an entry there is a pointer, not an endorsement.

## Getting Started

### Prerequisites

- Rust 2024 edition (1.87+)
- Cargo

### Building

```bash
# Build all packages
cargo build --release

# Build the BPA server with all features
cargo build --release -p hardy-bpa-server --all-features

# Run tests
cargo test --workspace
```

### Running the BPA Server

From source:

```bash
./target/release/hardy-bpa-server -c bpa-server/config.yaml
```

Via Docker Compose (with PostgreSQL + RustFS):

```bash
docker compose up --build -d
```

For a lightweight setup with in-memory storage (no PostgreSQL/RustFS):

```bash
docker compose --profile debug up --build hardy-debug
```

The server listens on **gRPC** (50051) and **TCPCLv4** (4556). Configuration is in [`bpa-server/config.yaml`](./bpa-server/config.yaml); edit it to change node settings. See the [bpa-server README](./bpa-server/README.md) for all options.

To send a test ping to the echo service:

```bash
bp ping ipn:1.7 127.0.0.1:4556
```

### CLI Tools

Three command-line tools are available, also bundled in the `ghcr.io/ricktaylor/hardy/hardy-tools:latest` Docker image:

| Tool | Package | Description |
|------|---------|-------------|
| `bp` | [hardy-tools](./tools/) | Network diagnostics — `bp ping` measures RTT, packet loss, and path visibility. |
| `bundle` | [hardy-bpv7-tools](./bpv7/tools/) | Bundle operations — create, inspect, validate, sign, encrypt, and more. |
| `cbor` | [hardy-cbor-tools](./cbor/tools/) | CBOR inspection and conversion between binary, CDN, and JSON. |

From source:

```bash
# Ping a remote node
bp ping ipn:2.7 192.168.1.1:4556

# Inspect a bundle
bundle inspect bundle.cbor

# Create, sign, and inspect a bundle
echo "Hello DTN" | bundle create -s ipn:1.0 -d ipn:2.0 - \
  | bundle sign -k key.jwk - \
  | bundle inspect -

# Inspect CBOR data
cbor inspect data.cbor
```

Via Docker:

```bash
docker run --rm --network host ghcr.io/ricktaylor/hardy/hardy-tools:latest \
  bp ping ipn:2.7 192.168.1.1:4556
```

See the [tools README](./tools/README.md), [bpv7-tools README](./bpv7/tools/README.md), and [cbor-tools README](./cbor/tools/README.md) for full documentation.

## Interoperability

Hardy is tested for bidirectional bundle exchange against multiple BPv7 implementations:

| Implementation | CLA | Source |
|---|---|---|
| Hardy (self-test) | TCPCLv4 | - |
| [dtn7-rs](https://github.com/dtn7/dtn7-rs) | TCPCLv4 | GitHub |
| [NASA HDTN](https://github.com/nasa/HDTN) | TCPCLv4 | GitHub |
| [NASA DTNME](https://github.com/nasa/DTNME) | TCPCLv4 | GitHub |
| [JPL ION](https://github.com/nasa-jpl/ION-DTN) | STCP | GitHub |
| [ud3tn](https://gitlab.com/d3tn/ud3tn) | MTCP | GitLab |
| ESA BP | STCP | ESA ESSR |
| [NASA cFS BPNode](https://github.com/nasa/bp) | STCP | GitHub |
| [Unibo-BP](https://gitlab.com/unibo-dtn/unibo-bp) | TCPCLv4 | GitLab |

Each test verifies ping/echo in both directions. A benchmark script compares RTT across all implementations.

```bash
# Run all interop tests with RTT comparison
./tests/interop/run_all.sh

# Run a single implementation test
./tests/interop/HDTN/test_hdtn_ping.sh
```

See [tests/interop/README.md](./tests/interop/README.md) for details.

## Documentation

| Document | Description |
|----------|-------------|
| [**User Guide**](https://ricktaylor.github.io/hardy/) | Getting started, configuration reference, and deployment guide. |
| [**Architecture Overview**](./docs/design.md) | High-level system architecture and design principles. |
| [**Requirements**](./docs/requirements.md) | High-level and low-level requirements with RFC traceability. |
| [**Test Strategy**](./docs/test_strategy.md) | Overall testing approach including unit, integration, and fuzz testing. |
| [**Test Coverage**](./docs/test_coverage_report.md) | Project-wide test plan inventory and coverage metrics. |
| [**Requirements Coverage**](./docs/requirements_coverage_report.md) | Requirements traceability matrix and LLR verification status. |
| [**Interop Tests**](./tests/interop/README.md) | Interoperability test suite for 8 BPv7 implementations. |
| [**Extensions**](./docs/extensions.md) | Registry of extensions maintained outside the workspace. |

## Contributing

We welcome contributions to the Hardy project! If you would like to contribute, please follow these guidelines:

1. Fork the repository and create a new branch for your contribution.
2. Make your changes and ensure the code follows the [coding style guide](./docs/style_guides/code.md) and passes the CI checks (`cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings`).
3. Write tests to cover your changes and ensure that all existing tests pass.
4. Submit a pull request with a clear description of your changes and the problem they solve.

Before contributing, please familiarize yourself with the [coding style guide](./docs/style_guides/code.md) and the project's [Test Strategy](./docs/test_strategy.md) to understand our conventions and approach to quality. [`AGENTS.md`](./AGENTS.md) summarises the build, test, and style essentials in one place — it is also the file that AI coding assistants load.

By contributing to Hardy, you agree to license your contributions under the project's license.

## License

Hardy is licensed under the [Apache 2.0 License](./LICENSE).
