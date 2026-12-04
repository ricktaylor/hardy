# OpenTelemetry Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-otel` |
| **Crate version** | `0.2.0` |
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
| `serializes_the_lowercase_name_and_parses_back` | 10 | `serde`: each level writes its lowercase name and parses back |
| `an_unknown_name_is_refused` | 1 | `serde`: refusal carries the parse error |

**Total: 7 tests (2 under the `serde` feature).**

### Init Error Tests (`tests/init_error.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `a_malformed_endpoint_is_an_exporter_error` | 1 | A malformed `OTEL_EXPORTER_OTLP_ENDPOINT` is `InitError::Exporter` for `traces` |
| `a_missing_certificate_file_is_a_certificate_error` | 1 | A missing `OTEL_EXPORTER_OTLP_CERTIFICATE` file is `InitError::Certificate` with its variable, path and `NotFound` source |
| `a_signal_certificate_variable_overrides_the_general_one` | 1 | `OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE` is read before `OTEL_EXPORTER_OTLP_CERTIFICATE` |
| `a_unix_endpoint_reads_no_certificate_file` | 1 | A `unix:` endpoint gets no TLS configuration |

**Total: 4 tests.**

### TLS Unit Tests (`tls.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `an_https_scheme_is_tls_in_any_case_and_whatever_insecure_says` | 3 | `https` in either case is TLS, insecure or not |
| `http_and_unix_schemes_are_not_tls` | 2 | `http` and `unix` endpoints are not TLS |
| `an_endpoint_without_a_scheme_is_tls_unless_insecure` | 3 | A schemeless endpoint is TLS unless insecure; `://` after a path delimiter is not a scheme |
| `the_default_endpoint_is_not_tls` | 1 | No endpoint set means `http://localhost:4317` |
| `a_file_without_a_pem_certificate_is_invalid_data` | 1 | `ErrorKind::InvalidData` for a file with no certificate |
| `a_pem_certificate_file_loads_as_written` | 1 | A certificate file loads its PEM bytes |

**Total: 6 tests.**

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

Uses a minimal OpenTelemetry Collector (contrib image) with file exporters. Test harness (`tests/otel_export_test.rs`) initialises `hardy_otel::init()`, emits telemetry, and verifies output via `jq`.

## 3. Coverage vs Plan

| Section | Scenario | Planned | Implemented | Status |
| :--- | :--- | :--- | :--- | :--- |
| UTP-OTEL-01 | Metrics bridge unit tests | 28 | 28 | Complete |
| UTP-OTEL-01 §3.0 | `LogLevel` tests | 7 | 7 | Complete |
| UTP-OTEL-01 §3.0.1 | `init` error tests | 4 | 4 | Complete |
| UTP-OTEL-01 §3.0.2 | OTLP TLS tests | 8 | 8 | Complete |
| OTEL-01..03 | OTLP export integration (traces, metrics, logs) | 3 | 3 | Complete (`test_otel_export.sh`) |
| | **Total** | **50** | **50** | **100%** |

## 4. Line Coverage

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The snapshot below is from the crate version in the header.

```
cargo llvm-cov test --package hardy-otel --lcov --output-path lcov.info --html
lcov --summary lcov.info
```

```
  lines......: 78.7% (439 of 558 lines)
  functions..: 53.3% (64 of 120 functions)
```

Per-file breakdown (from HTML report):

| File | Lines | Functions | Notes |
| :--- | :--- | :--- | :--- |
| `metrics_otel.rs` | 99.57% (458/460) | 100.00% (63/63) | 2 uncovered lines (see §4) |
| `lib.rs` | 0.00% (0/92) | 0.00% (0/11) | Integration-only code (see below) |

The subscriber and provider initialisation (`otlp.rs`, and `console.rs` without `otlp`) is not unit-testable in isolation — it sets global state, and `otlp.rs` requires an OTLP endpoint. `otlp.rs` is verified by the OTEL export integration test (`tests/test_otel_export.sh`). `LogLevel`, in `lib.rs`, is unit-tested by `tests/log_level.rs`.

### Uncovered Lines

The 2 uncovered lines in `metrics_otel.rs`:

| Line | Code | Reason |
| :--- | :--- | :--- |
| 70 | `otel_unit` passthrough (`other => other.into()`) | `metrics::Unit` is an enum — all variants are mapped explicitly. This branch exists as a forward-compatibility fallback if the `metrics` crate adds new variants. |
| 220 | CAS retry loop body (`compare_exchange_weak` failure path) | Only triggered under concurrent contention. The CAS pattern is well-established; correctness of the transform function is verified by single-threaded tests. |

## 5. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| Counter/histogram | No readable state for assertions | Low | OTEL SDK owns aggregation; verified via no-panic + registration cache presence |
| Console `init` | No test | Low | `console.rs` installs a global subscriber, which a test binary can do only once; CI lints the build without `otlp` |

Note: `otlp.rs`'s success path is not unit-tested but is fully covered by the OTEL export integration test ([`COMP-OTEL-01`](component_test_plan.md)). This is by design — it requires an OTLP endpoint and sets global state. Its error path, which installs nothing, is tested by `tests/init_error.rs`, and its success path with an `https` endpoint by the two TLS handshake tests, one binary each.

## 6. Conclusion

28 unit tests verify the `metrics_otel.rs` recorder bridge across all three instrument types at three levels: direct trait calls, `Recorder` API, and `metrics::*!()` macros, with the values, attributes, units and descriptions read back through an in-memory exporter. The gauge state tracking (AtomicU64 CAS loop) has 7 dedicated unit tests plus 5 macro-level tests. The `otlp.rs` initialisation and OTLP export path is verified by the OTEL export integration test (`tests/test_otel_export.sh`), which confirms traces (spans), metrics (counters, gauges, histograms), and structured logs reach an OTLP collector. This integration test covers all server binaries — bpa-server, tcpclv4-server, and tvr all use the same `hardy_otel::init()` call. TLS to an `https` endpoint is verified by a handshake with a loopback listener for each source of trust anchors, and the choice of endpoints that get TLS by unit tests and `init` error tests.
