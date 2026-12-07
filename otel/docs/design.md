# hardy-otel Design

Consolidated OpenTelemetry integration providing logs, traces, and metrics export for all Hardy applications.

## Design Goals

- **Single telemetry library.** Provide one library that all Hardy applications use for observability. This ensures consistent telemetry configuration across the project and avoids duplicating OpenTelemetry setup code in each application.

- **Unified observability.** Connect all three telemetry signals (logs, traces, metrics) to an OpenTelemetry collector. Operators get a consistent view of system behaviour through standard tooling.

- **Hide complexity.** OpenTelemetry's Rust ecosystem involves multiple crates with non-trivial configuration. This library encapsulates the complexity into a single `init()` function.

- **One logging setup, with or without export.** The `log-level` setting, its `RUST_LOG` override, and the console layer come from this crate whether or not telemetry is exported, so binaries own none of them.

- **Guard-based lifecycle.** Telemetry still pending at exit must be exported and every provider shut down. Dropping the `OtelGuard` does both when the application exits.

## Architecture Overview

The library bridges Rust's telemetry crates to OpenTelemetry exporters:

```mermaid
graph LR
    TE["tracing events"] --> Bridge["OpenTelemetryTracingBridge"] --> LE["LogExporter"]
    TS["tracing spans"] --> Layer["OpenTelemetryLayer"] --> SE["SpanExporter"]
    MF["metrics facade"] --> Rec["OpenTelemetryRecorder"] --> ME["MetricExporter"]
    LE --> OTLP["OTLP/gRPC"]
    SE --> OTLP
    ME --> OTLP
```

Each signal type has its own SDK provider:
- **SdkTracerProvider** - Span collection and export
- **SdkMeterProvider** - Metrics aggregation and export
- **SdkLoggerProvider** - Log record export

All providers use OTLP export over gRPC (via tonic) to a collector at `localhost:4317` by default, configurable via `OTEL_EXPORTER_OTLP_ENDPOINT`. Once the subscriber is installed, `init()` logs at `info` the endpoint each signal's exporter dials, so an operator can see where telemetry is going.

## Key Design Decisions

### Single init() Entry Point

Rather than requiring applications to configure each provider separately, `init()` sets up all three signal types with sensible defaults. It returns an `OtelGuard` that the caller must keep alive; dropping the guard shuts down each provider, which exports what is pending. An exporter that refuses its `OTEL_EXPORTER_OTLP_*` configuration (an endpoint that is not a URI, say) is an `InitError` for the binary to report at startup; `init()` builds all three exporters before it installs anything global, so the error leaves no state behind. Installing a second subscriber or `metrics` recorder is a caller's bug, and panics.

This trades flexibility for simplicity - most Hardy applications need identical telemetry configuration. The `level` parameter (a `LogLevel`) sets the default level of logs and exported spans, which can be overridden at runtime via the `RUST_LOG` environment variable (e.g. `RUST_LOG=debug` or `RUST_LOG=hardy_bpa=trace`).

### tracing as the Instrumentation Framework

Hardy uses the `tracing` crate exclusively for instrumentation. It provides both structured logging (events) and span-based tracing in a single API. The `tracing` macros (`info!`, `debug!`, `#[instrument]`) are used throughout the codebase.

The library connects `tracing` to OpenTelemetry in two ways:
- **OpenTelemetryTracingBridge** - Routes tracing events to the log exporter
- **OpenTelemetryLayer** - Exports spans to the trace exporter

### metrics Crate Facade

For metrics, Hardy uses the `metrics` crate facade. The `OpenTelemetryRecorder` implements `metrics::Recorder`, translating `metrics!` macro calls to OpenTelemetry instrument operations.

Instruments are lazily created and cached using `DashMap` for thread-safe concurrent access. Counter, gauge, and histogram types are supported.

### Gauge State Tracking via AtomicU64

The `metrics` crate's `GaugeFn` trait requires `increment(f64)` and `decrement(f64)`, but OpenTelemetry gauges only support `record(absolute_value)`. The recorder bridges this gap by maintaining an `AtomicU64` (storing `f64` bits via `to_bits()`/`from_bits()`) per gauge instrument. A compare-exchange loop atomically updates the value and calls `gauge.record()` with the result. `Relaxed` ordering is sufficient since gauges are observational snapshots, not synchronization primitives.

**Known race condition:** The CAS update of `current` and the subsequent `gauge.record()` call are not atomic together. Under concurrent updates, a thread could record a stale value after a newer value has already been recorded by another thread. The internal `current` state is always correct (the CAS guarantees this), but the OTEL-exported value could momentarily reflect a previous state. This self-corrects on the next gauge operation — the race window is nanoseconds versus the typical 60-second OTEL export interval. A future improvement would be to use an OTEL observable gauge (pull model), where a callback reads `current` at export time, eliminating the race entirely.

### Telemetry Loop Prevention

A common problem with OpenTelemetry integration is telemetry-induced-telemetry: the OTLP exporter uses HTTP/gRPC, which generates its own logs and traces, which get exported, creating an infinite loop.

The OpenTelemetry bridge layer's `EnvFilter` turns off the crates the exporters use: `reqwest`, `tonic`, `tower`, `h2` and `hyper_util` (the HTTP/gRPC stack), and `opentelemetry-otlp` and `opentelemetry_sdk`, the targets those two log under. The trade-off is that a binary's own gRPC logs are not exported either.

The console layer turns the same crates off, and `opentelemetry`, which matches every `opentelemetry*` target, so that the HTTP/gRPC stack and the exporters' own failures stay off the console at `debug`. The console cannot loop, so a `RUST_LOG` directive that names one of these targets keeps its level there: an `EnvFilter` keeps the directive added last for a target, and the console filter adds `RUST_LOG`'s directives again after the `=off` directives. The console-only build applies the same filter, so a binary's own gRPC server logs the same way with or without `otlp`.

### Span Export Filtering

The `OpenTelemetryLayer` (span → trace export) has the same filter as the log bridge: the configured level, or `RUST_LOG` when set, with the exporters' crates off. A layer without a filter reports no maximum level, which raises the subscriber's to `TRACE`: every `trace!` and `debug!` call site in the binary and its dependencies would be enabled, and every span built and exported, including the spans the gRPC crates create for each export.

Hardy's own spans exist only with the opt-in `instrument` cargo feature, and all of them are at `info`. They are the spans of `#[cfg_attr(feature = "instrument", instrument(...))]` on over a hundred functions, at the attribute's default level, and the span `hardy_async::spawn!` and TCPCLv4's session tasks open around each task, which begins a trace linked by `follows_from` to the span that spawned it. A span the filter drops is not exported, and neither are its links, so a task span below the `#[instrument]` spans' level would leave each task's spans in a trace with no link to its spawner. At level `info` or finer all of Hardy's spans are exported; at `warn` or `error` none are. Trace volume beyond that is controlled at the collector (via sampling or filtering pipelines), or in the application through the `SdkTracerProvider` builder's `with_sampler`.

The longer-term intent is to support programmatic per-bundle tracing, where a filter inspects bundle content and sets metadata to mark individual bundles for tracing. Only marked bundles generate trace spans as they flow through the processing pipeline. This selective approach avoids the overhead of blanket instrumentation while providing full end-to-end visibility for bundles of interest. Every span of a marked bundle must reach the collector without being sampled away, so the span layer then needs a filter of its own that passes them, in place of the log bridge's.

### Batch vs Periodic Export

Export strategies differ by signal type:
- **Traces and logs** use batch export - events accumulate and are sent in batches to reduce overhead
- **Metrics** use periodic export - aggregated values are sent at regular intervals

### Light Core, OTLP Behind a Feature

The crate has two layers. The core, always built, is `LogLevel` and a console-only `init()`: every Hardy server binary needs a `log-level` setting and a subscriber, including builds that export nothing, and those should not compile the OpenTelemetry and tonic stack. The `otlp` feature swaps in the exporting `init()` described above. Without it no `metrics` recorder is installed, so the `metrics` macros in the BPA and the servers record nothing.

Both builds expose the same `init`, which returns a `Result` holding a guard; without `otlp` the guard holds nothing and `init` never fails. A binary therefore calls `init()` unconditionally and holds the guard, with no `cfg` of its own: whether telemetry is exported is decided only by which hardy-otel features are enabled. Splitting by feature rather than by crate keeps both subscribers in one crate, starting from the same `LogLevel` filter; the export build's console layer adds only the directives described under Telemetry Loop Prevention. CI lints and tests the crate without `otlp` as well as with it, because Cargo unifies features across a workspace build: any build that includes a binary with `otel` on compiles `hardy-otel` with `otlp`, and only a build of a single crate without it, such as `cargo fuzz` on the BPA harness, gets the core alone.

`LogLevel` wraps `tracing::Level` rather than exposing it so the config spelling has one owner, in parsing and in writing, and it defaults to `info`, so a config struct needs only `#[serde(default)]`.

## Integration

hardy-bpa-server, hardy-tcpclv4-server, and hardy-tvr each depend on hardy-otel unconditionally for `LogLevel` and `init()`, and carry an `otel` feature that enables `hardy-otel/otlp`, on by default in hardy-bpa-server. Each calls `init()` at startup with its configured `log-level` and holds the guard for its lifetime. Building with `--no-default-features` (plus whichever other features are wanted) leaves the OpenTelemetry stack out and logs to the console only.

The mtcp interop CLA uses the core alone.

## Standards Compliance

This package does not implement a specific RFC or IETF standard. It integrates the [OpenTelemetry Specification](https://opentelemetry.io/docs/specs/otel/) (v1.x) for telemetry export, using the OTLP wire protocol over gRPC. The OTEL SDK crate versions (0.31.x) track the upstream specification.

## Dependencies

| Crate | Purpose |
|-------|---------|
| opentelemetry | Core OpenTelemetry API |
| opentelemetry-sdk | Provider implementations |
| opentelemetry-otlp | OTLP/gRPC exporters |
| tracing-opentelemetry | Span export bridge |
| opentelemetry-appender-tracing | Log export bridge |
| tracing-subscriber | Subscriber configuration and filtering |
| metrics | Metrics facade |
| dashmap | Thread-safe instrument caching |

## Testing

- [Unit Test Plan](unit_test_plan.md) - Metrics recorder bridge correctness for all three instrument types (counter, gauge, histogram), tested at the trait level, recorder level, and via `metrics::*!()` macros.
