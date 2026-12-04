# Changelog

All notable changes to `hardy-otel` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `LogLevel`, the `log-level` setting every Hardy server binary reads: wraps `tracing::Level`, defaults to `info`, parses `error`/`warn`/`info`/`debug`/`trace` in any case or `1`-`5` (`ParseLogLevelError` otherwise), and displays as the lowercase name. The new `serde` feature adds `Serialize`/`Deserialize`, so a config struct needs only `#[serde(default)]`.
- `init` and `OtelGuard` exist without the OpenTelemetry stack: built without `otlp`, `init` installs a console `tracing` subscriber at the given level (`RUST_LOG` overriding it), and the guard holds nothing. A binary calls `init` the same way in both builds.
- With `otlp`, an exporter whose endpoint is `https` connects over TLS (rustls with aws-lc-rs); an endpoint without a scheme is `https` unless `OTEL_EXPORTER_OTLP_INSECURE` is `true`. It trusts the certificates in the PEM file named by `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_CERTIFICATE` or `OTEL_EXPORTER_OTLP_CERTIFICATE`, and otherwise the platform's root certificates, which `SSL_CERT_FILE` and `SSL_CERT_DIR` override. A certificate file that cannot be read, or holds no PEM certificate, is `InitError::Certificate`.

### Changed
- **BREAKING:** the OpenTelemetry exporters and the `metrics` recorder are behind the new `otlp` feature, off by default; enable it for the behaviour of 0.2's `init`.
- **BREAKING:** `init` takes its level as a `LogLevel` instead of a `tracing::Level` (`Level::INFO.into()` converts).
- **BREAKING:** `init` returns `Result<OtelGuard, InitError>`. An OTLP exporter that refuses its `OTEL_EXPORTER_OTLP_*` configuration is an `InitError::Exporter` naming the signal, carrying the exporter's `ExporterBuildError` (re-exported), where `init` used to panic. Without `otlp`, `init` never fails.

### Fixed
- With `otlp`, the console layer keeps a `RUST_LOG` directive for `reqwest`, `tonic`, `tower`, `h2`, or `hyper_util`. It used to replace it with `=off`, so `RUST_LOG=tonic=debug` logged nothing. These crates stay off in the OpenTelemetry bridge, where their logs would loop through the exporter.
- Dropping the `OtelGuard` exports pending telemetry once. It used to flush each provider and then shut it down, and the metrics reader exported on both, so exit took about twice as long when no collector answers.

## [0.2.0]

### Changed
- Raised the minimum supported Rust version (MSRV) from 1.87 to 1.95 — the reason this release is a minor rather than a patch bump.

### Fixed
- Suppress OTEL flush/shutdown warning logs when no OTLP exporter endpoint is configured, eliminating spurious warnings in deployments that run without OpenTelemetry.

Releases before this version predate this changelog; see the git history for details.
