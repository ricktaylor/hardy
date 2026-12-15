# TCPCLv4 Server Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-tcpclv4-server` |
| **Crate version** | `0.2.0` |
| **Standard** | — |
| **Test Plans** | [`PLAN-TCPCL-SERVER-01`](test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

The tcpclv4-server wraps the `hardy-tcpclv4` library. Protocol-level verification is covered by the library's [coverage report](../../tcpclv4/docs/test_coverage_report.md). This report covers server-specific concerns only.

| Part 4 Ref | Requirement | Result | Verified By |
| :--- | :--- | :--- | :--- |
| 3.2 | Process startup | **Pass** | Interop + CI (implicit) |
| 3.2 | BPA gRPC registration | **Pass** | Interop + CI (implicit) |
| 3.2 | Graceful shutdown (SIGTERM) | **Pass** | Interop + CI (implicit) |
| 3.2 | Configuration defaults | **Pass** | `empty_config_has_defaults` |
| 3.2 | Configuration file parsing (TOML, YAML, JSON) | **Pass** | `toml_overrides_defaults`, `yaml_config`, `json_config` |
| 3.2 | Environment variable overrides | **Pass** | `env_overrides_file`, `env_overrides_nested_fields` |
| 3.2 | Configuration validation | **Pass** | 7 error-case tests |
| 3.2 | Performance (> 1Gbps) | **Not tested** | PERF-SRV-01 |
| 3.2 | OCI image structure | **Not tested** | PKG-OCI-01 |
| 3.2 | Helm chart | **Not tested** | PKG-HELM-01 |

## 2. Test Inventory

### Unit Tests (26 tests in `config.rs`)

| Test Function | Scope |
| :--- | :--- |
| `empty_config_has_defaults` | Empty file → valid defaults (bpa_address, cla_name, registered listener) |
| `toml_overrides_defaults` | TOML overrides all fields |
| `yaml_config` | YAML file works identically |
| `json_config` | JSON file works identically |
| `env_overrides_file` | Env var overrides file value |
| `env_overrides_nested_fields` | `__` separator for the `cla` table and its `tls` section (`HARDY_TCPCLV4_CLA__…`) |
| `config_file_env_var_is_not_a_schema_key` | `HARDY_TCPCLV4_CONFIG_FILE` locates the file and is not refused as a key |
| `missing_config_file_errors` | Non-existent file → error |
| `invalid_log_level_errors` | Bad log level → error |
| `negative_segment_mru_errors` | Negative MRU → error |
| `parse_rejects_invalid_scalars` | Zero MRUs/rate/outstanding-transfers, out-of-range contact-timeout → parse error |
| `invalid_listener_errors` | Bad listener address → error |
| `empty_listeners_is_dial_only` | `listeners: []` parses and builds a dial-only entity |
| `keepalive_zero` | Zero keepalive = disabled |
| `keepalive_null_is_refused` | `keepalive-interval: null` → parse error naming `0` |
| `tls_full_config` | A full TLS section parses into its structured form |
| `private_key_file_alias` | `private-key-file` accepted as `key-file` alias |
| `lone_identity_half_rejected_at_parse` | A cert or key alone → parse error |
| `building_delegates_to_the_library` | A contradiction surfaces as `hardy-tcpclv4`'s typed error; the library's own tests cover the rules |
| `tcpclv4_scalars_are_coerced` | `yes`/`1` for a bool and a quoted number for an integer, in a file and the environment |
| `malformed_toml_errors` | Invalid TOML → error |
| `malformed_yaml_errors` | Invalid YAML → error |
| `unknown_fields_are_refused` | Unknown keys refused at either level with that level's keys listed; an old `address` key names `listeners` |
| `a_flat_tcpclv4_key_points_at_cla` | A TCPCLv4 key at the top level, in a file or the environment, is refused with `cla` named |
| `example_configs_parse` | The shipped `example_config.toml` and `example_config.yaml` load |
| `large_segment_mru` | Large MRU value accepted |

### Unit Tests (4 tests in `server.rs`)

| Test Function | Scope |
| :--- | :--- |
| `server::static_peer_is_redialled_when_its_session_ends` | PEER-01: a cut session to a static peer is dialled again, and cancellation stops the loop |
| `server::static_peer_dialling_stops_once_unregistered` | PEER-02: an unregistered entity's dial is refused before it reaches the peer, and dialling stops |
| `server::static_peer_dialling_stops_when_cancelled_mid_dial` | PEER-03: cancellation stops a dial in progress |
| `server::an_unreachable_static_peer_is_logged_once_per_outage` | PEER-04: an outage is logged at warn when it starts and at info when it ends, with the redials at debug |

### Cross-Coverage from Other Test Suites

Lifecycle scenarios (startup, registration, shutdown) are exercised by:

- **Interop tests** ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)) — 4 TCPCLv4 peer implementations
- **CI pipeline** (`compose.ping-tests.yml`) — Docker container lifecycle

Static peers are also exercised end to end by the interop test IOP-13 ([`test_hardy_mutual_peers.sh`](../../tests/interop/hardy/test_hardy_mutual_peers.sh)): two servers that list each other as static peers, with two `hardy-bpa-server`s, keep one adjacency each, forward over their own dialled session, and redial after one of them restarts. PEER-01..04 cover the dial loop in-process only.

## 3. Coverage vs Plan

| Source | Scope | Planned | Implemented | Status |
| :--- | :--- | :--- | :--- | :--- |
| Configuration (CFG-01..03) | Defaults, multi-format parsing, env overrides, validation | 3 | 3 | Complete (26 tests) |
| Server lifecycle (SYS-01..03) | Startup, registration, shutdown | 3 | 3 | Exercised by interop + CI (implicit) |
| Static peers (PEER-01..04) | Keep-up redial, stop on unregistration and on cancellation mid-dial, outage logging | 4 | 4 | Complete (4 tests) |
| Performance (PERF-SRV-01) | Throughput | 1 | 0 | Full Activity scope |
| Packaging (PKG-OCI-01, PKG-HELM-01) | OCI image, Helm chart | 2 | 0 | Full Activity scope |

## 4. Line Coverage

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The snapshot below is from the crate version in the header.

```
cargo llvm-cov test --package hardy-tcpclv4-server --lcov --output-path lcov.info
lcov --summary lcov.info
```

```
  lines......: 70.9% (180 of 254 lines)
  functions..: 61.1% (22 of 36 functions)
```

Unit tests (16) exercise config loading, multi-format parsing, env override, validation, and error handling.

## 5. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| Packaging | No OCI/Helm verification | Low | Full Activity scope |
| Performance | No throughput test | Low | Full Activity scope |

## 6. Conclusion

26 configuration unit tests cover all 3 planned config scenarios (CFG-01..03) including multi-format parsing (TOML, YAML, JSON), env overrides with nested field support, and comprehensive validation/error handling. Lifecycle scenarios are verified implicitly by interop and CI. Performance and packaging tests remain for Full Activity.
