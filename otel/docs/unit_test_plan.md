# Unit Test Plan: OpenTelemetry Recorder

| Document Info | Details |
| ----- | ----- |
| **Functional Area** | Observability / Metrics Bridge |
| **Module** | `hardy-otel` |
| **Requirements Ref** | [REQ-19](../../docs/requirements.md#req-19-a-well-featured-suite-of-management-and-monitoring-tools) |
| **Standard Ref** | OpenTelemetry Metrics SDK 0.31, `metrics` crate 0.24 |
| **Test Suite ID** | UTP-OTEL-01 |
| **Version** | 1.1 |

## 1. Introduction

This document details the unit testing strategy for the `hardy-otel` module. This module bridges the `metrics` crate facade to OpenTelemetry instruments, allowing BPA and other Hardy components to emit OTEL-compliant metrics using the idiomatic `metrics::counter!()` / `metrics::gauge!()` / `metrics::histogram!()` macros.

**Scope:**

* **Gauge state tracking:** Verifying the `AtomicU64`-based CAS loop correctly tracks gauge values across `increment`, `decrement`, and `set` operations.

* **Counter forwarding:** Verifying counters forward to OTEL without panic, and that `absolute()` is correctly rejected.

* **Histogram forwarding:** Verifying histogram recording forwards to OTEL without panic.

* **Recorder registration:** Verifying instrument caching, description propagation, and label handling.

* **Macro integration:** Verifying the full path from `metrics::*!()` macros through `with_local_recorder` to the OpenTelemetry bridge.

* **OTLP TLS:** Verifying that an exporter with an `https` endpoint completes a TLS handshake with the trust anchors it is configured with, and that one with any other endpoint gets no TLS configuration.

## 2. Requirements Mapping

The following requirements from **[requirements.md](../../docs/requirements.md)** are verified by this plan:

| Requirement | Description | Test Coverage |
| ----- | ----- | ----- |
| **REQ-19** | Management and monitoring tools | OTEL metrics bridge correctness |

## 3. Unit Test Cases

The metrics bridge tests (§3.1 onwards) are located in `otel/src/metrics_otel.rs`, and the bridge filter and endpoint tests in `otel/src/otlp.rs`; both need the `otlp` feature. The console filter tests are in `otel/src/lib.rs` and run in every build. The `LogLevel` tests are in `otel/tests/log_level.rs`. The console `init` tests need a build without `otlp`; `init` installs a global subscriber, so each is the only test in its binary, `otel/tests/console_init_level.rs` and `otel/tests/console_init_rust_log.rs`. The `init` error tests need `otlp` and set the environment: those in `otel/tests/init_error.rs` run one at a time and restore it, and `otel/tests/init_error_metrics.rs`, which installs a `metrics` recorder, is alone in its binary. The `Signal` test, which needs `otlp` too, is in `otel/tests/signal.rs`. The TLS unit tests are in `otel/src/tls.rs`, and the TLS handshake tests, each alone in its binary, in `otel/tests/tls_certificate.rs` and `otel/tests/tls_platform_roots.rs`; all of these need `otlp`.

### 3.0 Log Level (LogLevel)

| Test Scenario | Test Function | Operation | Expected Value |
| ----- | ----- | ----- | ----- |
| **Default** | `default_is_info` | `LogLevel::default()` | `Level::INFO` |
| **Names, any case** | `names_parse_in_any_case` | parse `error`..`trace`, lower and upper case | The matching `Level` |
| **Numeric forms** | `numeric_forms_parse` | parse `1`..`5` | `ERROR`..`TRACE` |
| **Unknown input refused** | `unknown_names_are_refused` | parse `banana`, `""`, `0`, `6`, `warning` | `ParseLogLevelError` naming the input |
| **Display** | `display_writes_the_lowercase_name` | `to_string()` | The lowercase name |
| **Conversion and comparison** | `converts_to_and_compares_with_a_level` | `Level::from`; `==` and `!=` against a `Level`, either side | The wrapped level; equal to it alone |
| **Serialize round trip** (`serde`) | `serializes_the_lowercase_name_and_parses_back` | serialize then parse each level | The lowercase name; the same level back |
| **Deserialize refused** (`serde`) | `an_unknown_name_is_refused` | `"banana"` | The `ParseLogLevelError` message |

### 3.0.1 Console Init

| Test Scenario | Test Function | Operation | Expected Value |
| ----- | ----- | ----- | ----- |
| **Configured level** | `logs_at_the_configured_level` | `init` at `warn`, `RUST_LOG` unset | `WARN` enabled, `INFO` not, `tonic` off |
| **`RUST_LOG` override** | `rust_log_overrides_the_configured_level` | `init` at `trace`, `RUST_LOG=error` | `ERROR` enabled, `WARN` not |

### 3.0.2 Layer Filters

Each filter is checked as a directive string and through `tracing::enabled!` under a scoped subscriber.

| Test Scenario | Test Function | Operation | Expected Value |
| ----- | ----- | ----- | ----- |
| **Bridge** | `the_bridge_turns_the_exporters_crates_off` | `bridge_filter`, `RUST_LOG=info,tonic=debug` | Each suppressed crate `=off` by the target it logs under (`opentelemetry-otlp` hyphenated), replacing `tonic=debug`; `info` kept |
| **Console** | `the_console_turns_the_exporters_crates_off` | `console_filter` at `debug`, `RUST_LOG` unset | Each suppressed crate and every `opentelemetry*` target off; `debug` kept |
| **Console, `RUST_LOG`** | `a_crate_that_rust_log_names_keeps_its_level_on_the_console` | `console_filter`, `RUST_LOG=info,tonic=debug` | `tonic=debug` kept; the other suppressed crates and every `opentelemetry*` target off |

### 3.0.3 Init Errors

| Test Scenario | Test Function | Operation | Expected Value |
| ----- | ----- | ----- | ----- |
| **Malformed endpoint** | `a_malformed_endpoint_is_an_exporter_error` | `init`, outside a runtime, with `OTEL_EXPORTER_OTLP_ENDPOINT=not a uri` | `InitError::Exporter` for `Signal::Traces`, and its message |
| **Signal names** | `displays_the_lowercase_signal_name` | `to_string()` on each `Signal` | `traces`, `metrics`, `logs` |
| **Malformed metrics endpoint** | `a_malformed_metrics_endpoint_installs_nothing` | `init` with only `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT=not a uri` | `InitError::Exporter` for `Signal::Metrics`; no subscriber, `metrics` recorder or tracer provider installed |
| **Missing certificate file** | `a_missing_certificate_file_is_a_certificate_error` | `init` with an `https` endpoint and `OTEL_EXPORTER_OTLP_CERTIFICATE` naming a missing file | `InitError::Certificate` for `Signal::Traces`, naming the variable and the file, with an `ErrorKind::NotFound` source, and its message |
| **Signal certificate variable first** | `a_signal_certificate_variable_overrides_the_general_one` | `init` with an `https` endpoint, and both `OTEL_EXPORTER_OTLP_CERTIFICATE` and `OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE` naming missing files | `InitError::Certificate` naming `OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE` and its file |
| **`unix:` endpoint takes no TLS** | `a_unix_endpoint_reads_no_certificate_file` | `init`, in a runtime, with a `unix:` traces endpoint, an `https` general endpoint, and `OTEL_EXPORTER_OTLP_CERTIFICATE` naming a missing file | `InitError::Certificate` for `Signal::Metrics`: the traces exporter read no certificate file |

### 3.0.4 Logged Endpoints

The endpoint `init` logs for each signal, and whether any endpoint is configured, resolved through a lookup the test supplies in place of the environment.

| Test Scenario | Test Function | Operation | Expected Value |
| ----- | ----- | ----- | ----- |
| **Signal variable first** | `each_signal_reads_its_own_endpoint_first` | Every variable set | Each signal's own `OTEL_EXPORTER_OTLP_<SIGNAL>_ENDPOINT` |
| **Shared fallback** | `the_shared_endpoint_stands_in_for_a_signal_endpoint` | Only `OTEL_EXPORTER_OTLP_ENDPOINT` set | Its value |
| **Default** | `without_a_variable_the_endpoint_is_the_grpc_default` | No variable set | `http://localhost:4317` |
| **Empty is unset** | `an_empty_variable_counts_as_unset` | The signal's variable empty, `OTEL_EXPORTER_OTLP_ENDPOINT` set | The shared value |
| **Schemeless endpoint** | `an_endpoint_without_a_scheme_is_https_unless_insecure` | `collector:4317` with `OTEL_EXPORTER_OTLP_INSECURE` unset, `false`, and `TRUE` | `https://`, `https://`, then `http://` before it |
| **Signal insecure first** | `a_signal_insecure_variable_overrides_the_shared_one` | `OTEL_EXPORTER_OTLP_INSECURE=true`, the metrics variable empty | Metrics `https://`, traces `http://` |
| **Scheme kept** | `an_endpoint_with_a_scheme_is_dialled_as_given` | `unix:` and `https://` endpoints, every `INSECURE` variable `true` | Each endpoint unchanged |
| **Empty is not configured** | `an_empty_endpoint_variable_is_not_configured` | `endpoint_configured` with `OTEL_EXPORTER_OTLP_ENDPOINT` empty, then with only the logs variable set | `false`, then `true` |

### 3.0.5 OTLP TLS

*Objective: Verify which endpoints get a TLS configuration, which trust anchors it holds, and that a handshake with them completes.*

| Test Scenario | Test Function | Operation | Expected Value |
| ----- | ----- | ----- | ----- |
| **`https` scheme** | `an_https_scheme_is_tls_in_any_case_and_whatever_insecure_says` | `is_https` on `https://` and `HTTPS://`, insecure or not | `true` |
| **`http` and `unix` schemes** | `http_and_unix_schemes_are_not_tls` | `is_https` on `http://` and `unix:///` | `false` |
| **No scheme** | `an_endpoint_without_a_scheme_is_tls_unless_insecure` | `is_https` on `collector:4317`, and on `collector:4317/p://q` | `true`, or `false` when insecure |
| **File without a certificate** | `a_file_without_a_pem_certificate_is_invalid_data` | `load_certificate` on a text file | `ErrorKind::InvalidData` |
| **Certificate file** | `a_pem_certificate_file_loads_as_written` | `load_certificate` on a generated certificate's PEM | The PEM bytes |
| **Named certificate file** | `an_https_exporter_trusts_the_certificate_file_named_for_it` | `init` with an `https` endpoint on a loopback TLS listener and `OTEL_EXPORTER_OTLP_CERTIFICATE` naming its CA, then a log export | The listener's handshake agrees ALPN `h2` |
| **Platform roots** | `an_https_exporter_trusts_the_platform_roots` | As above, with `SSL_CERT_FILE` naming the CA and no certificate variable | The listener's handshake agrees ALPN `h2` |

### 3.1 Gauge State Tracking (InnerGauge)

*Objective: Verify the AtomicU64-based CAS loop correctly maintains gauge state for increment, decrement, and set operations.*

| Test Scenario | Test Function | Operation | Expected Value |
| ----- | ----- | ----- | ----- |
| **Set absolute value** | `gauge_set` | `set(42.0)` | 42.0 |
| **Accumulate increments** | `gauge_increment` | `increment(1.0)`, `increment(2.5)` | 3.5 |
| **Decrement from set value** | `gauge_decrement` | `set(10.0)`, `decrement(3.0)` | 7.0 |
| **Mixed increment/decrement** | `gauge_increment_decrement_sequence` | 3x `increment(1.0)`, 1x `decrement(1.0)` | 2.0 |
| **Set overrides accumulated** | `gauge_set_overrides_accumulated` | `increment(5.0)`, `set(100.0)` | 100.0 |
| **Decrement below zero** | `gauge_decrement_below_zero` | `decrement(1.0)` from 0.0 | -1.0 |
| **Gauge with labels** | `gauge_with_labels` | `increment(1.0)` on labeled gauge | 1.0 |
| **Concurrent updates** | `gauge_concurrent_updates_do_not_lose_any` | 8 threads behind a barrier, 1,000 increments of 2.0 or decrements of 1.0 each | 4000.0 accumulated, and 4000.0 exported after one quiescent update |

### 3.2 Counter Forwarding (InnerCounter)

*Objective: Verify counter operations forward correctly and invalid operations are rejected.*

| Test Scenario | Test Function | Operation | Expected Output |
| ----- | ----- | ----- | ----- |
| **Increment** | `counter_increment` | `increment(1)`, `increment(100)` | Exported sum 101 |
| **Absolute rejected** | `counter_absolute_panics` | `absolute(42)` | **Panic** (`absolute() is not supported`) |

### 3.3 Histogram Forwarding (InnerHistogram)

*Objective: Verify histogram recording forwards correctly.*

| Test Scenario | Test Function | Operation | Expected Output |
| ----- | ----- | ----- | ----- |
| **Record** | `histogram_record` | `record(1.5)`, `record(100.0)` | Exported count 2, sum 101.5 |

### 3.4 Recorder Registration & Caching

*Objective: Verify the `OpenTelemetryRecorder` correctly registers, caches, and describes instruments.*

| Test Scenario | Test Function | Verification |
| ----- | ----- | ----- |
| **Register and use gauge** | `recorder_register_gauge_and_use` | Increment/decrement via recorder; verify cached value = 7.0 |
| **Instrument caching** | `recorder_register_gauge_and_use` | Second `register_gauge()` returns same `InnerGauge` (shared state) |
| **Describe then register** | `recorder_describe_then_register` | Descriptions stored before registration reach the exported instruments: unit `1`, `1`, `s` and the three descriptions |
| **Counter and histogram caching** | `recorder_caches_counters_and_histograms` | A second `register_counter()` or `register_histogram()` returns the cached instrument; one entry per key |
| **Late describe is not applied** | `describe_after_register_does_not_retroactively_apply` | A describe after the first register leaves the exported unit and description empty |
| **Labeled gauge registration** | `recorder_labeled_gauge` | Labels propagate to `InnerGauge.labels`; key/value verified |

### 3.5 Unit String Mapping

*Objective: Verify that `metrics::Unit` values are correctly mapped to OTEL/UCUM unit strings.*

| Test Scenario | Test Function | Verification |
| ----- | ----- | ----- |
| **All standard units** | `otel_unit_mapping` | All 17 `metrics::Unit` variants map to correct UCUM codes (e.g. Count→"1", Seconds→"s", Bytes→"By") |

### 3.6 Metrics Macro Integration

*Objective: Verify the full path from `metrics::*!()` macros through `with_local_recorder` to the OpenTelemetry bridge. These tests exercise the exact API that BPA code uses.*

| Test Scenario | Test Function | Macro | Verification |
| ----- | ----- | ----- | ----- |
| **Gauge inc/dec via macro** | `macro_gauge_increment_decrement` | `metrics::gauge!()` | 3x inc - 1x dec = 2.0 |
| **Gauge set via macro** | `macro_gauge_set` | `metrics::gauge!()` | `set(42.0)` → 42.0 |
| **Set overrides inc via macro** | `macro_gauge_set_overrides_increments` | `metrics::gauge!()` | `inc(10.0)`, `set(0.0)` → 0.0 |
| **Labeled gauge via macro** | `macro_gauge_with_labels` | `metrics::gauge!(name, "k" => "v")` | 5.0 - 2.0, then `set(10.0)`: 10.0 exported with the label as its attribute |
| **Counter via macro** | `macro_counter` | `metrics::counter!()` | Exported sum 100 |
| **Labeled counter via macro** | `macro_counter_with_labels` | `metrics::counter!(name, "k" => "v")` | Exported sum 2 with the label as its attribute |
| **Histogram via macro** | `macro_histogram` | `metrics::histogram!()` | Exported count 2, sum 101.5 |
| **Labeled histogram via macro** | `macro_histogram_with_labels` | `metrics::histogram!(name, "k" => "v")` | Exported count 2, sum 1.7, with the label as its attribute |
| **Describe then use (all types)** | `macro_describe_then_use` | `describe_*!()` + `*!()` | Descriptions stored; gauge value correct |
| **Use without describe** | `macro_use_without_describe` | `counter!()`, `gauge!()`, `histogram!()` | No prior `describe_*!()`; instruments register and function correctly |
| **Distinct label values** | `macro_multiple_label_values_are_distinct` | `metrics::gauge!(name, "r" => "a"/"b")` | Separate instruments: a=1.0, b=10.0 |

## 4. Execution & Pass Criteria

* **Command:** `cargo test -p hardy-otel --all-features`, and `cargo test -p hardy-otel` for the `LogLevel` tests without `serde` and the console `init` tests.

* **Pass Criteria:** All 60 tests listed above other than the console `init` tests must return `ok` under `--all-features`, and those 2 without it.

* **Coverage Target:** 100% line coverage for `src/metrics_otel.rs` (all `GaugeFn`, `CounterFn`, `HistogramFn` trait methods and `Recorder` registration methods exercised).
