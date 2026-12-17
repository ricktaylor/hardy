# BPA Server Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-bpa-server` |
| **Crate version** | `0.2.0` |
| **Standard** | — |
| **Test Plans** | [`PLAN-SERVER-01`](test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

All 13 server-specific scenarios pass: 8 configuration, 2 static routes, and 3 lifecycle scenarios verified implicitly. No formal LLRs are assigned to this crate — configuration requirements (3.1.5, 7.1.x, 7.2.x) are passthrough concerns verified by the respective backend crates. Protocol correctness is verified by `hardy-bpa`, `hardy-proto`, and `hardy-tcpclv4` test suites.

| Part 4 Ref | Requirement | Result | Verified By |
| :--- | :--- | :--- | :--- |
| — | Configuration defaults | **Pass** | `empty_config_has_defaults` |
| — | Configuration file parsing (YAML, TOML, JSON) | **Pass** | `yaml_overrides_defaults`, `toml_config`, `json_config` |
| — | Environment variable overrides | **Pass** | `env_overrides_file`, `env_overrides_nested_fields` |
| — | Configuration validation | **Pass** | 7 error-case tests (malformed files, invalid values) |
| — | Storage config | **Pass** | `storage_memory_config` |
| — | CLA config | **Pass** | `cla_list_parsing`, `empty_cla_list` |
| — | BPSec key store & bindings configuration | **Pass** | `bpsec/load.rs` `tests` (10 tests), `bpsec/jwk.rs` `tests` (8 tests), `bpsec_config_parses`, `no_bpsec_config` |
| — | BPSec pattern-based key resolution | **Pass** | `bpsec/mod.rs` `tests` (21 tests) |
| — | Static routes file parsing | **Pass** | `static_routes/loader.rs` (31 tests) |
| — | Static routes reload | **Pass** | `static_routes/agent.rs` (10 tests), `test_static_routes.sh` (7 tests) |
| 3.2 | Process startup | **Pass** | Interop + CI (implicit) |
| 3.2 | BPA gRPC registration | **Pass** | Interop + CI (implicit) |
| 3.2 | Graceful shutdown | **Pass** | Interop + CI (implicit) |

## 2. Test Inventory

### Unit Tests (116 tests)

The configuration tests are listed by name below; the other groups are described by what they cover.

#### Configuration (`config/mod.rs`, `config/storage.rs` — 36 tests)

| Test Function | Plan Ref | Scope |
| :--- | :--- | :--- |
| `empty_config_has_defaults` | CFG-01 | Empty file → valid defaults |
| `yaml_overrides_defaults` | CFG-02 | YAML overrides default values |
| `toml_config` | CFG-02 | TOML file works identically |
| `json_config` | CFG-02 | JSON file works identically |
| `env_overrides_file` | CFG-03 | Env var overrides file value |
| `env_overrides_nested_fields` | CFG-03 | `__` separator for nested fields |
| `config_file_env_var_is_not_a_schema_key` | CFG-03 | `HARDY_BPA_SERVER_CONFIG_FILE` names the file and is not a schema key |
| `missing_config_file_errors` | CFG-04 | Non-existent file → error |
| `invalid_log_level_errors` | CFG-04 | Bad log level → error |
| `zero_pool_size_errors` | CFG-04 | Zero processing pool → error |
| `zero_poll_channel_depth_errors` | CFG-04 | Zero poll depth → error |
| `zero_egress_lane_cap_errors` | CFG-04 | Zero egress lane cap → error |
| `zero_delivery_lane_cap_errors` | CFG-04 | Zero delivery lane cap → error |
| `negative_value_errors` | CFG-04 | Negative unsigned → error |
| `malformed_yaml_errors` | CFG-04 | Invalid YAML → error |
| `malformed_toml_errors` | CFG-04 | Invalid TOML → error |
| `malformed_json_errors` | CFG-04 | Invalid JSON → error |
| `unknown_fields_are_refused` | CFG-04 | Unknown key → error, at the top level and inside a section |
| `storage_memory_config` | CFG-05 | Memory storage type selection |
| `pool_timings_parse_and_round_trip` | CFG-05 | PostgreSQL pool timings parse as durations and serialize back |
| `absent_and_null_timings_are_none` | CFG-05 | Absent or null pool timing → backend default |
| `non_positive_calendar_and_malformed_timings_are_refused` | CFG-05 | Zero, negative, calendar-unit or malformed pool timing → error |
| `cla_list_parsing` | CFG-06 | TCPCLv4 CLA entry |
| `empty_cla_list` | CFG-06 | Empty CLA list valid |
| `cla_tls_block_parsing` | CFG-06 | TCPCLv4 `tls` block: trust anchor, identity, client auth |
| `tcpclv4_address_is_refused` | CFG-06 | Removed `address` key → error naming `listeners` |
| `tcpclv4_empty_listeners_is_dial_only` | CFG-06 | `listeners: []` → dial-only |
| `tcpclv4_keepalive_null_is_refused` | CFG-06 | `keepalive-interval: null` → error |
| `echo_service_parsing` | — | Integer + string service IDs |
| `single_admin_endpoint_via_alias` | — | Single admin endpoint, through the `node-ids` alias |
| `admin_endpoint_per_scheme` | — | Admin endpoint list with IPN + DTN |
| `ipn_legacy_nodes_and_rfc9171_validity_parse` | — | `ipn-legacy-nodes` and `rfc9171-validity` sections |
| `bpsec_config_parses` | — | BPSec section parsed into typed config |
| `no_bpsec_config` | — | Absent BPSec section is valid |
| `example_config_parses` | — | Shipped `config.yaml` parses |
| `examples_config_parses` | — | Shipped `examples/config.yaml` parses |

The three pool timing tests build only with the `postgres-storage` feature, and `example_config_parses` only with `grpc`, `postgres-storage`, `s3-storage` and `tcpclv4` together, so a default build runs 32 of the 36.

#### BPSec Key Configuration (`bpsec/load.rs` and `bpsec/jwk.rs` `tests` — 18 tests)

Validation of the key store and pattern bindings at config-build time: a valid key file and bindings build successfully, and so do the shipped `examples/keys.jwks` under the shipped `config.yaml` bindings; a missing key file, an unknown `kid` reference, a duplicate `kid`, an empty binding, a key without `key_ops`, and a non-symmetric key are each rejected; a key store with no bindings remains valid. A key without an `alg` is rejected, as are a key whose `alg` the BPSec implementation does not support and a key that is not the length its `alg` fixes (each AES key wrap and AES-GCM algorithm); an HMAC key of 16 bytes loads under every HMAC algorithm. A key whose `key_ops` lists an operation its `alg` does not serve is rejected, for each algorithm and each other operation, while one listing the operations of its `alg` loads. A `verifier` binding for `confidentiality` is rejected, as is a binding that lists a key whose `key_ops` lists none of the operations it releases keys for, by its role or its `service`, while bindings of each role that list keys supporting them load. A key-encryption key on a binding that names no `service` is rejected, as is one bound for both services (RFC 9173 Section 6.2), while two bindings of one service load.

#### BPSec Key Resolution (`bpsec/mod.rs` `tests` — 21 tests)

The `PatternKeySource` resolution logic: EID pattern matching (wildcard, specific-overrides-wildcard, most-specific-role-wins), role-based key release by the operation on the target's data (verifier withholds decrypt keys and releases a key-encryption key to verify, source releases only protection keys, integrity-only bindings), operation routing via `key_ops`, a key released by its `key_ops` alone, whatever its `alg` and `use` say, and never without them, every fitting key in binding order, a binding releasing keys only for its `service` and not shadowing a wider binding for the other service, a binding that names its `service` outranking an equally specific one that does not, and missing-`kid` and no-match cases returning `None`. Provider-level tests cover the empty provider, `set` replacing a previous key source, and snapshot isolation. Two end-to-end tests verify role behaviour on real bundles: a verifier forwards a BCB intact, and an acceptor decrypts the payload at delivery.

#### Static Routes (`static_routes/loader.rs` — 31 tests)

Parser tests for the static routes file format: via/drop/reflect actions, priority, comments, blank lines, CRLF, multi-line, error messages, an error past column 65,535, a CR-only file, and a keyword run on into a longer word; each refused value's own message with the caret on the value, a CR LF file, each line terminator, the caret after a multibyte character, a whole rendering, the message cut, escaped control characters, and the cap of 20 diagnostics.

#### Static Routes Reload (`static_routes/agent.rs` — 10 tests)

`reload_routes` through a recording `RoutingSink`: a routes file that is deleted, or fails to parse or to read, keeps the installed routes (no `remove_route`) and returns the matching `LoadError`; a file with no routes withdraws them; a file missing or failing to parse at startup installs nothing. A route that names the default priority is the same route as one that leaves it out, and a route with its own priority is installed at it. A route the RIB rejects stays untracked and is tried again at the next reload, and a route whose withdrawal fails stays tracked.

#### Static Routes Integration (`tests/test_static_routes.sh` — 7 tests)

| Test | Scope |
| :--- | :--- |
| TEST 1: Startup with routes | BPA starts with routes file |
| TEST 2: Hot-reload | Modify routes file, the new route is installed |
| TEST 3: File removal | Delete routes file, routes kept and an error logged |
| TEST 4: Bad edit | A file that fails to parse, routes kept and an error logged |
| TEST 5: Empty file | An empty routes file withdraws both routes |
| TEST 6: File restore | Recreate routes file, the route is installed again |
| TEST 7: Ping echo | BPA functional after reload cycle |

### Cross-Coverage from Other Test Suites

Lifecycle scenarios (startup, registration, shutdown) are exercised by:

- **Interop tests** ([`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md)) — all 7 peer implementations
- **CI pipeline** (`compose.ping-tests.yml`) — Docker container lifecycle

## 3. Coverage vs Plan

| Source | Scope | Planned | Implemented | Status |
| :--- | :--- | :--- | :--- | :--- |
| Configuration (CFG-01..06) | Defaults, parsing, env, validation, storage, CLA | 6 | 6 | Complete (36 tests) |
| BPSec key configuration & resolution | Config validation + `PatternKeySource` | — | 39 | Complete |
| Static routes parser | Parser unit tests | — | 31 | Complete |
| Static routes reload | A missing or bad file keeps routes; an empty file withdraws | — | 10 | Complete |
| Lifecycle (SYS-01..03) | Startup, registration, shutdown | 3 | 3 | Exercised by interop + CI (implicit) |
| Lifecycle (SYS-04) | Crash recovery | — | — | Delegated to bpa + storage harness |
| Lifecycle (SYS-05) | Config reload (static routes) | 1 | 1 | Complete (`test_static_routes.sh`, 7 tests) |
| Observability (OTEL-01..03) | Trace, metric, log export | — | — | Delegated to [`COMP-OTEL-01`](../../otel/docs/component_test_plan.md) |
| Performance, stress, packaging | System-level non-functional | 27 | 0 | Full Activity scope |
| **Total** | | **37** | **27** | **73%** |

## 4. Line Coverage

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The snapshot below is from the crate version in the header.

```
cargo llvm-cov test --package hardy-bpa-server --lcov --output-path lcov.info
lcov --summary lcov.info
```

```
  lines......: 73.1% (1018 of 1393 lines)
  functions..: 72.0% (134 of 186 functions)
```

Unit tests (116) exercise configuration loading and validation, BPSec key configuration and resolution, and static routes parsing and reload.

## 5. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| Performance | System-level throughput/latency not benchmarked | Low | Full Activity scope |

## 6. Conclusion

116 unit tests cover configuration loading (36 tests across YAML, TOML, JSON, env overrides, validation, and error handling), BPSec key configuration and pattern-based key resolution (39 tests), static routes parsing (31 tests), and static routes reload (10 tests). All 6 configuration test scenarios (CFG-01..06) from the test plan are covered. Lifecycle scenarios (startup, registration, shutdown) are verified implicitly by interop and CI tests. 27 of 37 planned scenarios implemented (73%). Crash recovery (SYS-04) is delegated to the bpa and storage harness. OTEL export (OTEL-01..03) is delegated to the hardy-otel crate — all binaries use the same `hardy_otel::init()`. Remaining gap is performance — Full Activity scope.
