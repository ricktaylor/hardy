# Test Plan: Bundle Echo Service

| Document Info | Details |
| :--- | :--- |
| **Functional Area** | Bundle Echo Service |
| **Module** | `echo-service` |
| **Implements** | `hardy_bpa::services::Service` trait |
| **Standard** | [draft-ietf-dtn-echo-service](https://datatracker.ietf.org/doc/html/draft-ietf-dtn-echo-service-00) |
| **Requirements Ref** | None (application-level service, no LLRs) |
| **Test Suite ID** | PLAN-ECHO-01 |
| **Version** | 1.1 |

## 1. Introduction

This document details the testing strategy for the `echo-service` crate. This service implements draft-ietf-dtn-echo-service: it receives bundles at a well-known endpoint, builds a fresh response bundle with the bpv7 `Builder` that reflects the payload to the request's source, and sends it back through the BPA pipeline.

## 2. Requirements Mapping

This crate implements draft-ietf-dtn-echo-service. There are no formal LLRs assigned to this crate. Correct behaviour is verified in isolation through the `Service` trait and end-to-end through interop testing.

## 3. Test Coverage

### Interop Tests

The echo service is registered by `bpa-server` and exercised by the interop test suite. All 7 interoperating implementations send bundles to Hardy's echo service endpoint and verify the response, confirming correct bundle reflection through the full BPA pipeline.

See [`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md) for test scenarios and [`tests/interop/README.md`](../../tests/interop/README.md) for run instructions.

### Integration Tests (`tests/echo.rs`)

The service is registered with a `ServiceSink` that records every bundle it sends, and a request bundle is delivered through `Service::on_deliver`.

| Test Scenario | Test Function | Input | Expected Output |
| ----- | ----- | ----- | ----- |
| **Null source** | `no_response_to_the_null_source` | A request from `dtn:none` | No response is sent. |
| **Administrative record** | `no_response_to_an_administrative_record` | A request with `is_admin_record` set | No response is sent. |
| **Endpoint swap and payload** | `the_response_swaps_the_endpoints_and_reflects_the_payload` | A request from `ipn:1.1` to the service's endpoint with a 7200 s lifetime | One response from the endpoint to `ipn:1.1`, with the request's payload, lifetime, and default flags. |
| **Report flags and report-to** | `the_response_mirrors_the_report_flags_and_report_to` | A request asking for delivery reports with status time, report-to `ipn:9.9` | The response asks for the same reports and reports to `ipn:9.9`. |
| **Payload block CRC type** | `the_response_payload_block_takes_the_request_payload_crc_type` | One request per CRC type (none, CRC-16 X.25, CRC-32C) on the payload block | The response payload block has the request's CRC type and the request's payload. |
| **Primary block CRC type** | `the_response_primary_block_keeps_crc32c` | A request with CRC-16 X.25 on the primary block and no CRC on the payload block | The response primary block has CRC-32C. |
| **Encrypted payload** | `no_response_to_an_encrypted_payload` | A request whose payload block is encrypted under a BCB-AES-GCM operation with a generated key | No response is sent. |
| **Well-known echo source** | `no_response_to_a_request_from_the_well_known_echo_service_number` | A request from `ipn:1.128` | No response is sent. |
| **Registered echo source** | `no_response_to_a_request_from_the_registered_echo_service_number` | A request from `ipn:1.7` to a service registered on `ipn:2.7` | No response is sent. |
| **Registered echo source, dtn** | `no_response_to_a_request_from_the_registered_echo_service_name` | A request from `dtn://other/echo` to a service registered on `dtn://node/echo` | No response is sent. |
| **Own creation timestamp** | `the_response_has_its_own_creation_timestamp` | A request with a clocked creation timestamp | The response's creation timestamp differs from the request's. |

### Unit Tests (`src/response.rs`)

The flag derivation is private to the `response` module, so its tests are inline.

| Test Scenario | Test Function | Expected Output |
| ----- | ----- | ----- |
| **Any report flag requests reports** | `requested_status_reports_is_true_for_any_report_flag` | False for default flags; true when any one of the four report flags is set. |
| **No report request** | `response_flags_without_a_report_request_mirror_only_do_not_fragment` | Only `do_not_fragment` mirrors; status time, admin record, and app ack take the default. |
| **Report request** | `response_flags_with_a_report_request_mirror_the_report_flags` | The report flags and `report_status_time` mirror the request individually. |

## 4. Execution Strategy

* **Crate Tests:** `cargo test -p hardy-echo-service`

* **Interop Tests:** `tests/interop/<implementation>/test_*_ping.sh` (see [`PLAN-INTEROP-01`](../../tests/interop/docs/test_plan.md))
