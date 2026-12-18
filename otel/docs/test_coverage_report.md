# OpenTelemetry Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-otel` |
| **Crate version** | `0.3.0` |
| **Standard** | OpenTelemetry Specification v1.x |
| **Test Plans** | [`UTP-OTEL-01`](unit_test_plan.md), [`COMP-OTEL-01`](component_test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

The `hardy-otel` crate has no formal LLRs — it is internal infrastructure. The table below maps functional requirements to their verification status. All functional requirements verified (16 pass). OTEL export (traces, metrics, logs) is verified by the integration test (`tests/test_otel_export.sh`).

| LLR | Feature | Result | Test | Part 4 Ref |
| :--- | :--- | :--- | :--- | :--- |
| **—** | Gauge increment | Pass | `metrics_otel.rs::gauge_increment`, `metrics_otel.rs::gauge_increment_decrement_sequence`, `metrics_otel.rs::macro_gauge_increment_decrement`, `metrics_otel.rs::macro_gauge_with_labels` | 19.1 |
| **—** | Gauge decrement | Pass | `metrics_otel.rs::gauge_decrement`, `metrics_otel.rs::gauge_increment_decrement_sequence`, `metrics_otel.rs::gauge_decrement_below_zero`, `metrics_otel.rs::macro_gauge_increment_decrement` | 19.1 |
| **—** | Gauge set | Pass | `metrics_otel.rs::gauge_set`, `metrics_otel.rs::gauge_set_overrides_accumulated`, `metrics_otel.rs::macro_gauge_set`, `metrics_otel.rs::macro_gauge_set_overrides_increments` | 19.1 |
| **—** | Gauge with labels | Pass | `metrics_otel.rs::gauge_with_labels`, `metrics_otel.rs::macro_gauge_with_labels`, `metrics_otel.rs::recorder_labeled_gauge`, `metrics_otel.rs::macro_multiple_label_values_are_distinct` | 19.1 |
| **—** | Counter increment | Pass | `metrics_otel.rs::counter_increment`, `metrics_otel.rs::macro_counter`, `metrics_otel.rs::macro_counter_with_labels` | 19.1 |
| **—** | Counter absolute (rejected) | Pass | `metrics_otel.rs::counter_absolute_panics` | 19.1 |
| **—** | Histogram record | Pass | `metrics_otel.rs::histogram_record`, `metrics_otel.rs::macro_histogram` | 19.1 |
| **—** | Recorder registration | Pass | `metrics_otel.rs::recorder_register_gauge_and_use`, `metrics_otel.rs::recorder_describe_then_register`, `metrics_otel.rs::recorder_labeled_gauge` | 19.1 |
| **—** | Export pipeline | Pass | `metrics_otel.rs::counter_increment`, `metrics_otel.rs::histogram_record`, `metrics_otel.rs::macro_gauge_increment_decrement`, `metrics_otel.rs::macro_gauge_set`, `metrics_otel.rs::macro_gauge_with_labels`, `metrics_otel.rs::macro_counter`, `metrics_otel.rs::macro_counter_with_labels`, `metrics_otel.rs::macro_histogram`, `metrics_otel.rs::macro_histogram_with_labels` (in-memory exporter) | 19.1 |
| **—** | Concurrent gauge updates | Pass | `metrics_otel.rs::gauge_concurrent_updates_do_not_lose_any` | 19.1 |
| **—** | Instrument caching | Pass | `metrics_otel.rs::recorder_register_gauge_and_use` (two registrations share state), `metrics_otel.rs::recorder_caches_counters_and_histograms` | 19.1 |
| **—** | Description propagation | Pass | `metrics_otel.rs::recorder_describe_then_register`, `metrics_otel.rs::macro_describe_then_use`, `metrics_otel.rs::describe_after_register_does_not_retroactively_apply` | 19.1 |
| **—** | Label value isolation | Pass | `metrics_otel.rs::macro_multiple_label_values_are_distinct` (same name, different labels → separate instruments) | 19.1 |
| **—** | TLS to an `https` endpoint | Pass | `tls_certificate.rs::an_https_exporter_trusts_the_certificate_file_named_for_it`, `tls_platform_roots.rs::an_https_exporter_trusts_the_platform_roots` | 19.1 |
| **—** | TLS only for an `https` endpoint | Pass | `tls.rs::an_https_scheme_is_tls_in_any_case_and_whatever_insecure_says`, `tls.rs::http_and_unix_schemes_are_not_tls`, `tls.rs::an_endpoint_without_a_scheme_is_tls_unless_insecure`, `tls.rs::the_default_endpoint_is_not_tls`, `init_error.rs::a_unix_endpoint_reads_no_certificate_file` | 19.1 |
| **—** | Trusted certificate file errors | Pass | `init_error.rs::a_missing_certificate_file_is_a_certificate_error`, `init_error.rs::a_signal_certificate_variable_overrides_the_general_one`, `tls.rs::a_file_without_a_pem_certificate_is_invalid_data`, `tls.rs::a_pem_certificate_file_loads_as_written` | 19.1 |

## 2. Test Inventory

| Test Function | File | Assertions | Scope |
| :--- | :--- | :--- | :--- |
| `gauge_set` | `metrics_otel.rs` | 1 | `GaugeFn::set()` absolute value |
| `gauge_increment` | `metrics_otel.rs` | 1 | `GaugeFn::increment()` accumulation |
| `gauge_decrement` | `metrics_otel.rs` | 1 | `GaugeFn::decrement()` from set value |
| `gauge_increment_decrement_sequence` | `metrics_otel.rs` | 1 | Mixed inc/dec sequence |
| `gauge_set_overrides_accumulated` | `metrics_otel.rs` | 1 | `set()` replaces accumulated value |
| `gauge_decrement_below_zero` | `metrics_otel.rs` | 1 | Negative gauge value |
| `gauge_with_labels` | `metrics_otel.rs` | 1 | Labeled `InnerGauge` state tracking |
| `gauge_concurrent_updates_do_not_lose_any` | `metrics_otel.rs` | 3 | 8 threads of increments and decrements; accumulated and exported value |
| `counter_increment` | `metrics_otel.rs` | 2 | `CounterFn::increment()` reaches the exported sum |
| `counter_absolute_panics` | `metrics_otel.rs` | 0 | `CounterFn::absolute()` rejected |
| `histogram_record` | `metrics_otel.rs` | 3 | `HistogramFn::record()` reaches the exported count and sum |
| `recorder_register_gauge_and_use` | `metrics_otel.rs` | 1 | Registration, caching, state via `Recorder` API |
| `recorder_describe_then_register` | `metrics_otel.rs` | 6 | Units and descriptions on the exported instruments, all 3 types |
| `recorder_caches_counters_and_histograms` | `metrics_otel.rs` | 4 | Second registration returns the cached counter and histogram |
| `describe_after_register_does_not_retroactively_apply` | `metrics_otel.rs` | 2 | A late describe leaves the exported unit and description empty |
| `recorder_labeled_gauge` | `metrics_otel.rs` | 4 | Label propagation through `Recorder` API |
| `macro_gauge_increment_decrement` | `metrics_otel.rs` | 1 | `metrics::gauge!()` macro inc/dec |
| `macro_gauge_set` | `metrics_otel.rs` | 1 | `metrics::gauge!()` macro set |
| `macro_gauge_set_overrides_increments` | `metrics_otel.rs` | 1 | `metrics::gauge!()` set overrides |
| `macro_gauge_with_labels` | `metrics_otel.rs` | 1 | `metrics::gauge!()` with labels |
| `macro_counter` | `metrics_otel.rs` | 1 | `metrics::counter!()` macro |
| `macro_counter_with_labels` | `metrics_otel.rs` | 1 | `metrics::counter!()` with labels |
| `macro_histogram` | `metrics_otel.rs` | 1 | `metrics::histogram!()` macro |
| `macro_histogram_with_labels` | `metrics_otel.rs` | 3 | `metrics::histogram!()` with labels |
| `macro_describe_then_use` | `metrics_otel.rs` | 4 | `describe_*!()` then `*!()` all 3 types |
| `macro_use_without_describe` | `metrics_otel.rs` | 1 | All 3 types used without prior `describe_*!()` |
| `otel_unit_mapping` | `metrics_otel.rs` | 17 | All `metrics::Unit` variants → UCUM codes |
| `macro_multiple_label_values_are_distinct` | `metrics_otel.rs` | 2 | Distinct label values → separate instruments |

**Total: 28 unit tests, ~80 assertions** (`otlp` feature).

### Log Level Tests (`tests/log_level.rs`)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `default_is_info` | 1 | `LogLevel::default()` is `info` |
| `names_parse_in_any_case` | 10 | Level names, lower and upper case |
| `numeric_forms_parse` | 5 | `1`..`5` → `ERROR`..`TRACE` |
| `unknown_names_are_refused` | 5 | `ParseLogLevelError` naming the input |
| `display_writes_the_lowercase_name` | 5 | `Display` writes the config spelling |
| `converts_to_and_compares_with_a_level` | 5 | `From<LogLevel> for Level`; `PartialEq<Level>` both ways |
| `serializes_the_lowercase_name_and_parses_back` | 10 | `serde`: each level writes its lowercase name and parses back |
| `an_unknown_name_is_refused` | 1 | `serde`: refusal carries the parse error |

**Total: 8 tests (2 under the `serde` feature).**

### Console Init Tests (`tests/console_init_level.rs`, `tests/console_init_rust_log.rs`, without `otlp`)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `logs_at_the_configured_level` | 3 | With `RUST_LOG` unset, `init` enables the configured level and nothing finer, with `tonic` off |
| `rust_log_overrides_the_configured_level` | 2 | `RUST_LOG` replaces the configured level |

**Total: 2 tests (without `otlp`).**

### Layer Filter Tests (`otlp.rs` with the `otlp` feature, `lib.rs` in every build)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `the_bridge_turns_the_exporters_crates_off` | 5 | The bridge's directives; the exporters' crates off even where `RUST_LOG` names them |
| `the_console_turns_the_exporters_crates_off` | 4 | The console's directives with `RUST_LOG` unset; the exporters' crates and `opentelemetry*` off |
| `a_crate_that_rust_log_names_keeps_its_level_on_the_console` | 4 | The console's directives with `RUST_LOG=info,tonic=debug`; `tonic=debug` kept, the rest off |

**Total: 3 tests.**

### Init Error Tests (`tests/init_error.rs`, `tests/init_error_metrics.rs`, `tests/signal.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `a_malformed_endpoint_is_an_exporter_error` | 2 | A malformed `OTEL_EXPORTER_OTLP_ENDPOINT` is `InitError::Exporter` for `Signal::Traces`, with its message, even outside a Tokio runtime |
| `displays_the_lowercase_signal_name` | 3 | Each `Signal` displays as its lowercase name |
| `a_malformed_metrics_endpoint_installs_nothing` | 4 | A malformed metrics endpoint alone is `InitError::Exporter` for `Signal::Metrics`, after which no subscriber is set, a `metrics` recorder can still be installed, and the global tracer is a no-op |
| `a_missing_certificate_file_is_a_certificate_error` | 2 | A missing `OTEL_EXPORTER_OTLP_CERTIFICATE` file is `InitError::Certificate` for `Signal::Traces` with its variable, path and `NotFound` source, and its message |
| `a_signal_certificate_variable_overrides_the_general_one` | 1 | `OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE` is read before `OTEL_EXPORTER_OTLP_CERTIFICATE` |
| `a_unix_endpoint_reads_no_certificate_file` | 1 | A `unix:` endpoint gets no TLS configuration, so the metrics exporter is the first to fail |

**Total: 6 tests.**

### Logged Endpoint Tests (`otlp.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `each_signal_reads_its_own_endpoint_first` | 3 | Each signal's own endpoint variable wins over the shared one |
| `the_shared_endpoint_stands_in_for_a_signal_endpoint` | 1 | `OTEL_EXPORTER_OTLP_ENDPOINT` when the signal's variable is unset |
| `without_a_variable_the_endpoint_is_the_grpc_default` | 1 | `http://localhost:4317` when neither is set |
| `an_empty_variable_counts_as_unset` | 1 | An empty signal variable falls through to `OTEL_EXPORTER_OTLP_ENDPOINT` |
| `an_endpoint_without_a_scheme_is_https_unless_insecure` | 3 | A schemeless endpoint gets `https://`, or `http://` when `OTEL_EXPORTER_OTLP_INSECURE` is `true` in any case |
| `a_signal_insecure_variable_overrides_the_shared_one` | 2 | The signal's `INSECURE` variable, even empty, overrides the shared one |
| `an_endpoint_with_a_scheme_is_dialled_as_given` | 2 | `unix:` and `https://` endpoints are unchanged whatever `INSECURE` says |
| `an_empty_endpoint_variable_is_not_configured` | 2 | An empty `OTEL_EXPORTER_OTLP_ENDPOINT` is not a configured endpoint, so failed flushes and shutdowns are not reported; a set signal variable is |

**Total: 8 tests.**

### TLS Unit Tests (`tls.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `an_https_scheme_is_tls_in_any_case_and_whatever_insecure_says` | 3 | `https` in either case is TLS, insecure or not |
| `http_and_unix_schemes_are_not_tls` | 2 | `http` and `unix` endpoints are not TLS |
| `an_endpoint_without_a_scheme_is_tls_unless_insecure` | 3 | A schemeless endpoint is TLS unless insecure; `://` after a path delimiter is not a scheme |
| `a_file_without_a_pem_certificate_is_invalid_data` | 1 | `ErrorKind::InvalidData` for a file with no certificate |
| `a_pem_certificate_file_loads_as_written` | 1 | A certificate file loads its PEM bytes |

**Total: 5 tests.**

### TLS Handshake Tests (`tests/tls_certificate.rs`, `tests/tls_platform_roots.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `tls_certificate.rs::an_https_exporter_trusts_the_certificate_file_named_for_it` | 1 | `init` with an `https` endpoint; the exporter completes a handshake with a loopback listener whose CA `OTEL_EXPORTER_OTLP_CERTIFICATE` names |
| `tls_platform_roots.rs::an_https_exporter_trusts_the_platform_roots` | 1 | As above, with the CA in `SSL_CERT_FILE`, read as the platform's root certificates |

**Total: 2 tests, one per binary: each calls `init`, which installs global state.**

### Integration Tests (`tests/test_otel_export.sh`)

| Test | Scope |
| :--- | :--- |
| OTEL-01: Traces | Spans exported to OTLP collector via file exporter |
| OTEL-02: Metrics | Counters, gauges, histograms exported |
| OTEL-03: Logs | Structured log records exported |

**Total: 3 tests.**

Uses a minimal OpenTelemetry Collector (contrib image) with file exporters. Test harness (`tests/otel_export_test.rs`) initialises `hardy_otel::init()`, emits telemetry, and verifies output via `jq`.

## 3. Coverage vs Plan

| Section | Scenario | Planned | Implemented | Status |
| :--- | :--- | :--- | :--- | :--- |
| [UTP-OTEL-01](unit_test_plan.md) §3.1–§3.6 | Metrics bridge unit tests | 28 | 28 | Complete |
| [UTP-OTEL-01](unit_test_plan.md#30-log-level-loglevel) §3.0 | `LogLevel` tests | 8 | 8 | Complete |
| [UTP-OTEL-01](unit_test_plan.md#301-console-init) §3.0.1 | Console `init` tests | 2 | 2 | Complete |
| [UTP-OTEL-01](unit_test_plan.md#302-layer-filters) §3.0.2 | Layer filter tests | 3 | 3 | Complete |
| [UTP-OTEL-01](unit_test_plan.md#303-init-errors) §3.0.3 | `init` error and `Signal` tests | 6 | 6 | Complete |
| [UTP-OTEL-01](unit_test_plan.md#304-logged-endpoints) §3.0.4 | Logged endpoint tests | 8 | 8 | Complete |
| [UTP-OTEL-01](unit_test_plan.md#305-otlp-tls) §3.0.5 | OTLP TLS tests | 7 | 7 | Complete |
| [COMP-OTEL-01](component_test_plan.md) OTEL-01..03 | OTLP export integration (traces, metrics, logs) | 3 | 3 | Complete (`test_otel_export.sh`) |
| | **Total** | **65** | **65** | **100%** |

## 4. Line Coverage

Current figures are generated: see the [coverage summary](../../docs/coverage_summary.md), refreshed by `scripts/run_lcov.sh`, and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The summary measures the crate with `--all-features`, so `console.rs`, which compiles only without `otlp`, is not in its figure.

The provider initialisation in `otlp.rs` is not unit-testable in isolation, because it sets global state and needs an OTLP endpoint; the OTEL export integration test (`tests/test_otel_export.sh`) verifies it, and the two TLS handshake tests run it against a loopback listener, from `init` to the guard's drop. `console.rs` sets global state too, so each of its tests is the only one in its binary. `LogLevel`, in `lib.rs`, is unit-tested by `tests/log_level.rs`.

The lines of `metrics_otel.rs` that its tests leave uncovered are the `otel_unit` passthrough (`other => other.into()`), which no `metrics::Unit` reaches because every variant is mapped explicitly; the branches for a described counter, gauge or histogram with no unit or with an empty description, because every test that describes an instrument gives it both; and the retry body of the gauge's compare-and-swap loop, which runs only under contention, while the single-threaded tests verify the transform it retries.

## 5. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| Counter/histogram | No readable state for assertions | Low | OTEL SDK owns aggregation; verified via no-panic + registration cache presence |

Note: `otlp.rs`'s success path is not unit-tested but is fully covered by the OTEL export integration test ([`COMP-OTEL-01`](component_test_plan.md)). This is by design — it requires an OTLP endpoint and sets global state. Its error path, which installs nothing, is tested by `tests/init_error.rs` and `tests/init_error_metrics.rs`, and its success path with an `https` endpoint by the two TLS handshake tests, one binary each.

## 6. Conclusion

All 65 tests the plans call for are implemented (100%), and all 16 functional requirements in Section 1 pass; the crate has no formal LLRs. 28 unit tests verify the `metrics_otel.rs` recorder bridge across all three instrument types at three levels, direct trait calls, the `Recorder` API and the `metrics::*!()` macros, with the values, attributes, units and descriptions read back through an in-memory exporter; the gauge state tracking (AtomicU64 CAS loop) has 7 dedicated unit tests plus 5 macro-level tests. `LogLevel` has 8 tests of its parsing in any case and in numeric form, its refusals, its default, its display, its conversions to and from `tracing::Level`, and its `serde` form. The console `init`, built without `otlp`, has 2, one per binary because each installs a global subscriber: the configured level applies, with `tonic` off, and `RUST_LOG` replaces it. 3 tests pin the directives of the bridge and console filters, the console's in every build; with `otlp`, 6 cover `InitError::Exporter` for a malformed endpoint, the global state such a failure leaves untouched, `InitError::Certificate` for a certificate file that cannot be loaded, the certificate variables' precedence, and `Signal`'s display, and 8 cover the endpoint `init` logs for each signal, in the exporters' order of precedence and with the scheme the exporter gives an endpoint that has none, and `OtelGuard`'s check that an empty endpoint variable counts as unset. 5 unit tests verify which endpoints get TLS and the loading of a certificate file, and 2 a TLS handshake with a loopback listener for each source of trust anchors. Line coverage is 78.7%, from the [coverage summary](../../docs/coverage_summary.md). The remaining gap is the counter and histogram state, which the OpenTelemetry SDK aggregates and no test can read back. The `otlp.rs` initialisation and OTLP export path is verified by the OTEL export integration test (`tests/test_otel_export.sh`), which confirms traces (spans), metrics (counters, gauges, histograms) and structured logs reach an OTLP collector; it covers all server binaries, as bpa-server, tcpclv4-server and tvr all make the same `hardy_otel::init()` call.
