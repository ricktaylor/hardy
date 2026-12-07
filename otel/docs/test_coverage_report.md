# OpenTelemetry Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-otel` |
| **Crate version** | `0.3.0` |
| **Standard** | OpenTelemetry Specification v1.x |
| **Test Plans** | [`UTP-OTEL-01`](unit_test_plan.md), [`COMP-OTEL-01`](component_test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

The `hardy-otel` crate has no formal LLRs — it is internal infrastructure. The table below maps functional requirements to their verification status. All functional requirements verified (11 pass). OTEL export (traces, metrics, logs) is verified by the integration test (`tests/test_otel_export.sh`).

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
| `logs_at_the_configured_level` | 2 | With `RUST_LOG` unset, `init` enables the configured level and nothing finer |
| `rust_log_overrides_the_configured_level` | 2 | `RUST_LOG` replaces the configured level |

### Layer Filter Tests (`otlp.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `the_bridge_turns_the_exporters_crates_off` | 5 | The bridge's directives; the exporters' crates off even where `RUST_LOG` names them |
| `the_console_keeps_rust_log_and_turns_opentelemetry_off` | 4 | The console's directives; `RUST_LOG` kept, `opentelemetry*` off |

### Init Error Tests (`tests/init_error.rs`, `tests/init_error_metrics.rs`, `tests/signal.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `a_malformed_endpoint_is_an_exporter_error` | 2 | A malformed `OTEL_EXPORTER_OTLP_ENDPOINT` is `InitError::Exporter` for `Signal::Traces`, with its message, even outside a Tokio runtime |
| `displays_the_lowercase_signal_name` | 3 | Each `Signal` displays as its lowercase name |
| `a_malformed_metrics_endpoint_installs_nothing` | 4 | A malformed metrics endpoint alone is `InitError::Exporter` for `Signal::Metrics`, after which no subscriber is set, a `metrics` recorder can still be installed, and the global tracer is a no-op |

### Logged Endpoint Tests (`otlp.rs`, `otlp` feature)

| Test Function | Assertions | Scope |
| :--- | :--- | :--- |
| `each_signal_reads_its_own_endpoint_first` | 3 | Each signal's own endpoint variable wins over the shared one |
| `the_shared_endpoint_stands_in_for_a_signal_endpoint` | 1 | `OTEL_EXPORTER_OTLP_ENDPOINT` when the signal's variable is unset |
| `without_a_variable_the_endpoint_is_the_grpc_default` | 1 | `http://localhost:4317` when neither is set |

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
| UTP-OTEL-01 §3.0 | `LogLevel` tests | 8 | 8 | Complete |
| UTP-OTEL-01 §3.0.1 | Console `init` tests | 2 | 2 | Complete |
| UTP-OTEL-01 §3.0.2 | Layer filter tests | 2 | 2 | Complete |
| UTP-OTEL-01 §3.0.3 | `init` error and `Signal` tests | 3 | 3 | Complete |
| UTP-OTEL-01 §3.0.4 | Logged endpoint tests | 3 | 3 | Complete |
| OTEL-01..03 | OTLP export integration (traces, metrics, logs) | 3 | 3 | Complete (`test_otel_export.sh`) |
| | **Total** | **49** | **49** | **100%** |

## 4. Line Coverage

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The snapshot below is from the crate version in the header.

```
cargo llvm-cov test --package hardy-otel --all-features --lcov --output-path lcov.info --html
lcov --summary lcov.info
```

```
  lines......: 87.6% (799 of 912 lines)
  functions..: 91.7% (121 of 132 functions)
```

Per-file breakdown, with `--all-features` except `console.rs`, which compiles only without `otlp` (`--no-default-features`). The figures count the inline test modules' lines too:

| File | Lines | Functions | Notes |
| :--- | :--- | :--- | :--- |
| `metrics_otel.rs` | 97.17% (653/672) | 98.86% (87/88) | 8 uncovered lines outside the test module (see below); the other 11 are tests' failure `panic!` arms |
| `lib.rs` | 89.13% (41/46) | 92.86% (13/14) | `LogLevel::env_filter`, which only a successful `init` calls under `otlp`; 100.00% (32/32) without `otlp` |
| `otlp.rs` | 54.12% (105/194) | 70.00% (21/30) | `init`'s success path and the guard (see below) |
| `console.rs` | 91.67% (11/12) | 50.00% (1/2) | The no-op `force_flush` |

The provider initialisation in `otlp.rs` is not unit-testable in isolation — it sets global state and requires an OTLP endpoint — and is verified by the OTEL export integration test (`tests/test_otel_export.sh`). `console.rs` sets global state too, so each of its tests is the only one in its binary. `LogLevel`, in `lib.rs`, is unit-tested by `tests/log_level.rs`.

### Uncovered Lines

The 8 uncovered lines outside the test module of `metrics_otel.rs`:

| Line | Code | Reason |
| :--- | :--- | :--- |
| 71 | `otel_unit` passthrough (`other => other.into()`) | `metrics::Unit` is an enum — all variants are mapped explicitly. This branch exists as a forward-compatibility fallback if the `metrics` crate adds new variants. |
| 98, 128, 159 | A described counter, gauge, or histogram with no unit | Every test that describes an instrument gives it a unit. |
| 101, 131, 162 | A described counter, gauge, or histogram with an empty description | Every test that describes an instrument gives it a description. |
| 224 | CAS retry loop body (`compare_exchange_weak` failure path) | Only triggered under concurrent contention. The CAS pattern is well-established; correctness of the transform function is verified by single-threaded tests. |

## 5. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| Counter/histogram | No readable state for assertions | Low | OTEL SDK owns aggregation; verified via no-panic + registration cache presence |

Note: `otlp.rs`'s success path is not unit-tested but is fully covered by the OTEL export integration test ([`COMP-OTEL-01`](component_test_plan.md)). This is by design — it requires an OTLP endpoint and sets global state. Its error path, which installs nothing, is tested by `tests/init_error.rs` and `tests/init_error_metrics.rs`.

## 6. Conclusion

28 unit tests verify the `metrics_otel.rs` recorder bridge across all three instrument types at three levels: direct trait calls, `Recorder` API, and `metrics::*!()` macros, with the values, attributes, units and descriptions read back through an in-memory exporter. The gauge state tracking (AtomicU64 CAS loop) has 7 dedicated unit tests plus 5 macro-level tests. The `otlp.rs` initialisation and OTLP export path is verified by the OTEL export integration test (`tests/test_otel_export.sh`), which confirms traces (spans), metrics (counters, gauges, histograms), and structured logs reach an OTLP collector. This integration test covers all server binaries — bpa-server, tcpclv4-server, and tvr all use the same `hardy_otel::init()` call.
