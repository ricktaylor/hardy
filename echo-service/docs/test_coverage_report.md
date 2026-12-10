# Echo Service Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-echo-service` |
| **Crate version** | `0.2.0` |
| **Standard** | [draft-ietf-dtn-echo-service](https://datatracker.ietf.org/doc/html/draft-ietf-dtn-echo-service-00) |
| **Test Plans** | [`PLAN-ECHO-01`](test_plan.md), [`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md) |

## 1. Functional Coverage Summary

This crate implements a simple echo service that reflects a request's payload in a fresh bundle addressed to the request's source. It has no assigned LLRs. Correctness is verified in isolation by 14 tests through the `Service` trait and the private flag derivation, and end-to-end by interop tests across all 7 DTN implementations.

## 2. Test Inventory

### Integration Tests (`tests/echo.rs`)

11 tests through `Service::on_deliver`, with a recording `ServiceSink`.

| Test Function | Scope |
| :--- | :--- |
| `no_response_to_the_null_source` | A request from the null endpoint gets no response |
| `no_response_to_an_administrative_record` | An administrative record gets no response |
| `the_response_swaps_the_endpoints_and_reflects_the_payload` | Source and destination swapped; payload, lifetime, and default flags |
| `the_response_mirrors_the_report_flags_and_report_to` | Report flags and report-to mirrored when the request asked for reports |
| `the_response_payload_block_takes_the_request_payload_crc_type` | Payload block CRC type mirrored for none, CRC-16 X.25, and CRC-32C |
| `the_response_primary_block_keeps_crc32c` | Primary block CRC-32C whatever the request's blocks carried |
| `no_response_to_an_encrypted_payload` | A BCB-protected payload gets no response |
| `no_response_to_a_request_from_the_well_known_echo_service_number` | A request from ipn service 128 gets no response |
| `no_response_to_a_request_from_the_registered_echo_service_number` | A request from the registered ipn service on another node gets no response |
| `no_response_to_a_request_from_the_registered_echo_service_name` | A request from the registered dtn service on another node gets no response |
| `the_response_has_its_own_creation_timestamp` | The response's creation timestamp is not the request's |

### Unit Tests (`src/response.rs`)

3 tests of the private flag derivation.

| Test Function | Scope |
| :--- | :--- |
| `requested_status_reports_is_true_for_any_report_flag` | Any of the four report flags requests reports |
| `response_flags_without_a_report_request_mirror_only_do_not_fragment` | Only `do_not_fragment` mirrors without a report request |
| `response_flags_with_a_report_request_mirror_the_report_flags` | The report flags and status time mirror with one |

### End-to-End Verification

| Test | Location | Scope |
| :--- | :--- | :--- |
| Interop tests | `tests/interop/` | All 7 peer implementations (dtn7-rs, HDTN, DTNME, ud3tn, ION, ESA BP, NASA cFS) send bundles to Hardy's echo service and verify the response. See [`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md) |

## 3. Coverage vs Plan

Coverage is measured against [`PLAN-ECHO-01`](test_plan.md).

| Scope | Tests | Status |
| :--- | :--- | :--- |
| Echo contract through the `Service` trait | 11 | Complete |
| Flag derivation | 3 | Complete |
| End-to-end reflection | 7 (interop) | Verified via `bpa-server` + interop tests |
| **Total** | **21** | **100%** |

## 4. Line Coverage

Line coverage has not been measured for this crate. To measure it:

```
cargo llvm-cov test --package hardy-echo-service --lcov --output-path lcov.info --html
lcov --summary lcov.info
```

## 5. Key Gaps

| Area | Gap | Severity | Notes |
| :--- | :--- | :--- | :--- |
| Edge cases | A request with no payload block, and a failed send, are not tested in isolation | Low | Both paths return without a response; the BPA validates bundles before service dispatch |

## 6. Conclusion

The echo service is verified in isolation by 11 tests through the `Service` trait, which pin the requests that get no response, what the response reflects, and the CRC type of each block, and by 3 tests of the flag derivation; and end-to-end by interop tests with all 7 DTN implementations (registered by `bpa-server`). The BPA pipeline test `echo_round_trip` uses an inline echo implementation for self-containment, not this crate.
