# Changelog

All notable changes to `hardy-otel` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `LogLevel`, the `log-level` setting every Hardy server binary reads: wraps `tracing::Level`, converting to and from it and comparing equal to it, defaults to `info`, parses `error`/`warn`/`info`/`debug`/`trace` in any case or `1`-`5` (`ParseLogLevelError` otherwise), and displays as the lowercase name. The new `serde` feature adds `Serialize`/`Deserialize`, so a config struct needs only `#[serde(default)]`.
- With `otlp`, `init` logs at `info` the endpoint each signal's exporter dials, once the subscriber is installed.
- `init` and `OtelGuard` exist without the OpenTelemetry stack: built without `otlp`, `init` installs a console `tracing` subscriber at the given level (`RUST_LOG` overriding it), with `reqwest`, `tonic`, `tower`, `h2` and `hyper_util` off unless `RUST_LOG` names them, and the guard holds nothing. A binary calls `init` the same way in both builds.
- With `otlp`, an exporter whose endpoint is `https` connects over TLS (rustls with aws-lc-rs); an endpoint without a scheme is `https` unless `OTEL_EXPORTER_OTLP_INSECURE` is `true`. It trusts the certificates in the PEM file named by `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_CERTIFICATE` or `OTEL_EXPORTER_OTLP_CERTIFICATE`, and otherwise the platform's root certificates, which `SSL_CERT_FILE` and `SSL_CERT_DIR` override. A certificate file that cannot be read, or holds no PEM certificate, is `InitError::Certificate`.

### Changed
- **BREAKING:** the OpenTelemetry exporters and the `metrics` recorder are behind the new `otlp` feature, off by default; enable it for the behaviour of 0.2's `init`.
- **BREAKING:** `init` takes its level as a `LogLevel` instead of a `tracing::Level` (`Level::INFO.into()` converts).
- **BREAKING:** `init` returns `Result<OtelGuard, InitError>`. An OTLP exporter that refuses its `OTEL_EXPORTER_OTLP_*` configuration is an `InitError::Exporter` naming the `Signal` (a new enum) and carrying the exporter's `ExporterBuildError` (re-exported), where `init` used to panic. Without `otlp`, `init` never fails.
- With `otlp`, exported spans carry `pkg_name` as their instrumentation scope, as metrics do, instead of `tracing-otel-subscriber`.

### Fixed
- With `otlp`, a `RUST_LOG` directive for `reqwest`, `tonic`, `tower`, `h2`, or `hyper_util` reaches the console. The console's `=off` directive for each of these crates used to replace it, so `RUST_LOG=tonic=debug` logged nothing; `RUST_LOG`'s directives are now added after them. These crates stay off in the OpenTelemetry bridge, where their logs would loop through the exporter.
- With `otlp`, spans pass the OpenTelemetry log bridge's filter: the configured level, or `RUST_LOG` when set, with the exporters' crates off. The span layer used to have no filter, so every `trace!` and `debug!` call site was enabled whatever the level, and every span was built and exported, including the gRPC crates' spans for each export.
- With `otlp`, the OpenTelemetry bridge turns off the logs of `opentelemetry-otlp`. Its filter named the crate `opentelemetry_otlp`, but the crate logs under its package name, so the exporter's own warnings were exported as log records.
- Dropping the `OtelGuard` exports pending telemetry once. It used to flush each provider and then shut it down, and the metrics reader exported on both, so exit took about twice as long when no collector answers.
- With `otlp`, an empty `OTEL_EXPORTER_OTLP_ENDPOINT` or signal endpoint variable no longer counts as a configured endpoint. The exporters treat it as unset and dial the default, so with no other endpoint variable set the `OtelGuard` no longer reports failed flushes and shutdowns.

## [0.2.0]

### Changed
- Raised the minimum supported Rust version (MSRV) from 1.87 to 1.95 — the reason this release is a minor rather than a patch bump.

### Fixed
- Suppress OTEL flush/shutdown warning logs when no OTLP exporter endpoint is configured, eliminating spurious warnings in deployments that run without OpenTelemetry.

Releases before this version predate this changelog; see the git history for details.
