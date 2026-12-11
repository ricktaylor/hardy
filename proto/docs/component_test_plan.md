# Component Test Plan: gRPC Proxies

| Document Info | Details |
 | ----- | ----- |
| **Functional Area** | gRPC Proxy Implementation |
| **Module** | `hardy-proto` (Client & Server Proxies) |
| **Requirements Ref** | [REQ-18](../../docs/requirements.md#req-18-comprehensive-technical-documentation-and-examples), [LLR 18.2.x](../../docs/requirements.md#process-integration-apis-182), [LLR 6.1.x](../../docs/requirements.md#cla-apis-61) |
| **Test Suite ID** | COMP-GRPC-01 |
| **Version** | 1.1 |

## 1. Introduction

This document details the component testing strategy for the Hardy gRPC proxy interfaces. These proxies are responsible for abstracting the gRPC streaming complexity and providing transparent local/remote operation for CLAs, Services, Applications, and Routing Agents communicating with the BPA.

**Scope:**

* **Client Proxies:** Verification that client-side Sink implementations correctly translate Rust trait calls to Protobuf messages and deliver callbacks to trait implementations.
* **Server Proxies:** Verification that server-side handler implementations correctly proxy trait calls to remote components and manage lifecycle.
* **Protocol Compliance:** Ensuring Rust method calls translate to correct Protobuf messages.
* **Stream Handling:** Verifying correct handling of bidirectional streams, including graceful close.
* **Unregistration & Shutdown:** Verifying that stream close triggers correct cleanup on both sides for all shutdown scenarios.

**Out of Scope:**

* BPA-internal logic (RIB, dispatcher, storage).
* Network transport reliability (TCP/IP).

**Requirements verified:**

| LLR ID | Description | Verified By |
| :--- | :--- | :--- |
| **18.2.1** | CLAs, services and routing agents attachable to a running BPA over gRPC, behaving as in-process | Suites 1 to 4 (`app_cli_01..06`, `cla_cli_01..05`, `svc_cli_01..05`, `rte_cli_01..03`) |
| **18.2.2** | Application and Service APIs | Suite 1 (`app_cli_*`), Suite 3 (`svc_cli_*`) |
| **18.2.3** | Registration and unregistration at runtime | Suite 6 (`life_01..06`) |
| **6.1.6** | Runtime addition and removal of routes | Suite 4 (`rte_cli_02_add_route`, `rte_cli_03_remove_route`) |
| **6.1.12** | CLAs report adjacent peers as they appear and disappear | Suite 2 (`cla_cli_01..05`) |
| **6.1.18** | Routing agent API over gRPC | Suite 4 (`rte_cli_01..03`) |
| **18.2.4** | gRPC clients authenticate before registering; credentials rotatable and revocable | TODO (not implemented): a client without a valid credential is refused; a client is refused an interface kind its identity does not permit; revoking a credential ends its sessions |

## 2. Test Architecture

The tests utilize a **Mock Server** approach:

1. **Mock Server:** A lightweight `tonic` server runs in a background thread/task. It asserts expectations on received requests and injects specific responses.
2. **Client Under Test:** The actual `hardy-proto` client connects to the mock server via a local loopback address.

## 3. Test Suites

### Suite 1: Application Client Proxy

*Objective: Verify the `ApplicationClient` correctly maps Rust types to `service.proto` messages (Application RPC).*

| Test ID | Scenario | Client Action (Rust) | Mock Server Assertion | Status |
| ----- | ----- | ----- | ----- | ----- |
| **APP-CLI-01** | **Registration (IPN)** | Call `register_ipn(101)` | Receives `RegisterApplicationRequest { service_id: { ipn: 101 } }`.<br>Replies `RegisterApplicationResponse { endpoint_id: "ipn:1.101" }`. | Implemented |
| **APP-CLI-02** | **Registration (DTN)** | Call `register_dtn("sensor")` | Receives `RegisterApplicationRequest { service_id: { dtn: "sensor" } }`. | Implemented |
| **APP-CLI-03** | **Send Bundle** | Call `send("ipn:2.1", payload, lifetime)` | Receives `SendRequest { destination: "ipn:2.1", payload: ..., lifetime: ... }`.<br>Replies `SendResponse`. | Implemented |
| **APP-CLI-04** | **Receive Bundle** | Await `next_message()` | Server injects `ReceiveBundleRequest`.<br>Client yields `AppMsg::ReceiveBundle(...)`. | Implemented |
| **APP-CLI-05** | **Status Notification** | Await `next_message()` | Server injects `StatusNotifyRequest`.<br>Client yields `AppMsg::StatusNotify(...)`. | Implemented |
| **APP-CLI-06** | **Delivery lanes** | Register with `Lanes::Limited(3)`, `Lanes::Unlimited`, then `Lanes::Serial`. | The BPA's `register_application` receives each declaration intact; the default (serial) is sent as an absent `lanes`. | Implemented |

### Suite 2: CLA Client Proxy

*Objective: Verify the `ClaClient` correctly maps Rust types to `cla.proto` messages.*

| Test ID | Scenario | Client Action (Rust) | Mock Server Assertion | Status |
| ----- | ----- | ----- | ----- | ----- |
| **CLA-CLI-01** | **Registration** | Call `register("tcp-1", ClaAddressType::Tcp)` | Receives `RegisterClaRequest { name: "tcp-1", address_type: TCP }`.<br>Replies `RegisterClaResponse`. | Implemented |
| **CLA-CLI-02** | **Dispatch Bundle** | Call `dispatch(bundle_bytes)` | Receives `DispatchBundleRequest { bundle: ... }`.<br>Replies `DispatchBundleResponse`. | Implemented |
| **CLA-CLI-03** | **Forward Bundle** | Await `next_message()` | Server injects `ForwardBundleRequest`.<br>Client yields `ClaMsg::ForwardBundle(...)`. | Implemented |
| **CLA-CLI-04** | **Add Peer** | Call `add_peer(node_id, address)` | Receives `AddPeerRequest`.<br>Replies `AddPeerResponse`. | Implemented |
| **CLA-CLI-05** | **Remove Peer** | Call `remove_peer(node_id)` | Receives `RemovePeerRequest`.<br>Replies `RemovePeerResponse`. | Implemented |
| **CLA-CLI-09** | **Declared lanes bound the client** | Register declaring `available_parallelism + 2` lanes; the server pushes that many forwards to a CLA holding each. | Every forward is in flight at the CLA at once: the client proxy's handler bound grows with the declaration, not the host's core count. | Implemented |

### Suite 3: Service Client Proxy

*Objective: Verify the `ServiceClient` correctly maps Rust types to `service.proto` messages (Service RPC).*

| Test ID | Scenario | Client Action (Rust) | Mock Server Assertion | Status |
| ----- | ----- | ----- | ----- | ----- |
| **SVC-CLI-01** | **Registration (IPN)** | Call `register_service(Some(Ipn(42)))` | Receives `RegisterRequest { service_id: { ipn: 42 } }`.<br>Replies `RegisterResponse { endpoint_id: "ipn:1.42" }`. | Implemented |
| **SVC-CLI-02** | **Send Raw Bundle** | Call `sink.send(bundle_bytes)` | Receives `ServiceSendRequest { data: ... }`.<br>Replies `SendResponse { bundle_id }`. | Implemented |
| **SVC-CLI-03** | **Receive Raw Bundle** | Server injects `ServiceReceiveRequest`. | Client trait receives `on_deliver(bundle_id, stream, expiry, total_len)`. | Implemented |
| **SVC-CLI-04** | **Status Notification** | Server injects `StatusNotifyRequest`. | Client trait receives `on_status_notify(...)`. | Implemented |
| **SVC-CLI-07** | **Delivery lanes** | Register with `Lanes::Limited(6)`, `Lanes::Unlimited`, then `Lanes::Serial`. | The BPA's `register_service` receives each declaration intact; the default (serial) is sent as an absent `lanes`. | Implemented |
| **SVC-CLI-08** | **Delivery lanes end to end** | A remote service declaring `available_parallelism + 2` lanes, holding each delivery, behind a server on a real BPA with the delivery cap raised to match; a local application originates one more bundle than lanes. | That many deliveries are in flight across the wire at once — the client proxy admits them whatever the host's core count — never more; the last starts once one is released. | Implemented |

### Suite 4: Routing Agent Client Proxy

*Objective: Verify the Routing Agent client correctly maps Rust types to `routing.proto` messages.*

| Test ID | Scenario | Client Action (Rust) | Mock Server Assertion | Status |
| ----- | ----- | ----- | ----- | ----- |
| **RTE-CLI-01** | **Registration** | Call `register_routing_agent("tvr", agent)` | Receives `RegisterRoutingAgentRequest { name: "tvr" }`.<br>Replies `RegisterRoutingAgentResponse { node_ids }`. Agent receives `on_register` with sink and node IDs. | Implemented |
| **RTE-CLI-02** | **Add Route** | Call `sink.add_route(pattern, action, priority)` | Receives `AddRouteRequest { pattern, action, priority }`.<br>Replies `AddRouteResponse { added: true }`. | Implemented |
| **RTE-CLI-03** | **Remove Route** | Call `sink.remove_route(pattern, action, priority)` | Receives `RemoveRouteRequest { pattern, action, priority }`.<br>Replies `RemoveRouteResponse { removed: true }`. | Implemented |

### Suite 5: Error Handling & Lifecycle

*Objective: Verify the client handles protocol violations and connection issues gracefully.*

*ERR-CLI-01 (Connection Refused) removed — it only exercised tonic's transport error path, not Hardy-specific logic.*

| Test ID | Scenario | Setup | Expected Behavior | Status |
| ----- | ----- | ----- | ----- | ----- |
| **ERR-CLI-02** | **Premature Stream End** | Server closes stream immediately after handshake. | Client `on_close` fires, delivering synthetic `on_unregister()` to trait impl. | Implemented |
| **ERR-CLI-03** | **Protocol Violation** | Server sends `RegisterRoutingAgentResponse` *twice*. | Client proxy ignores duplicate (no pending entry for msg_id 0), no panic. | Implemented |
| **ERR-CLI-04** | **Invalid Message Sequence** | Server sends `AddRouteResponse` with wrong msg\_id before registration response. | Client handshake returns `Err(Status::aborted("Out of sequence response"))`. | Implemented |

### Suite 6: Unregistration & Lifecycle

*Objective: Verify that unregistration (handled via stream close) triggers correct cleanup on both client and server for all shutdown scenarios.*

Unregistration does not use explicit protocol messages. Closing the stream is the sole unregistration mechanism. The client proxy delivers a synthetic `on_unregister()` callback to the trait implementation via `on_close`. The server proxy removes the component from the BPA and cancels the proxy infrastructure.

| Test ID | Scenario | Setup | Expected Behavior | Status |
| ----- | ----- | ----- | ----- | ----- |
| **LIFE-01** | **Client-initiated unregister** | Client calls `Sink::unregister()`. | Client proxy shuts down, stream closes. Server `on_close` fires: takes sink, calls `sink.unregister()` (BPA removes component), cancels proxy. Client `on_close` delivers synthetic `trait.on_unregister()`. | Implemented |
| **LIFE-02** | **BPA-initiated unregister** | BPA calls `shutdown_agents()` (or equivalent). | Server `on_unregister()` takes sink, calls `proxy.shutdown()`. Stream closes. Client `on_close` delivers synthetic `trait.on_unregister()`. | Implemented |
| **LIFE-03** | **Drop without unregister** | Client drops proxy without calling `unregister()`. | Proxy `Drop` cancels tasks, stream closes. Server `on_close` fires: takes sink, calls `sink.unregister()`, cancels proxy. BPA removes component. | Implemented |
| **LIFE-04** | **Server crash** | Server stream drops unexpectedly. | Client reader detects error/close, `on_close` fires: delivers synthetic `trait.on_unregister()` to trait impl. | Implemented |
| **LIFE-05** | **Race: simultaneous unregister** | Client and BPA unregister concurrently. | `Mutex<Option>.take()` ensures exactly one path takes the sink. No double-unregister, no deadlock. | Implemented |
| **LIFE-06** | **Synthetic on_unregister exactly once** | BPA sends `on_unregister` then stream closes. | Client trait impl receives `on_unregister()` exactly once (from `on_close`), not twice. | Implemented |

### Suite 7: Server Proxy Handlers

*Objective: Verify server-side proxy implementations correctly manage sink ownership and proxy lifecycle.*

*SRV-01 (Registration handshake) removed — covered by every Suite 1–4 registration test.*
*SRV-05 (on\_close cancels proxy) removed — covered by LIFE-03 and LIFE-04.*
*SRV-06 (on\_unregister drains proxy) removed — covered by LIFE-02.*

| Test ID | Scenario | Setup | Expected Behavior | Status |
| ----- | ----- | ----- | ----- | ----- |
| **SRV-02** | **Sink available after register** | `on_register` stores a sink. | `sink()` returns `Ok(Arc<dyn Sink>)`. | Implemented |
| **SRV-03** | **Sink unavailable after unregister** | Sink has been taken. | `sink()` returns `Err(Unavailable)`. | Implemented |
| **SRV-04** | **Spin lock not held across await** | `unregister()` called, BPA callback re-enters `on_unregister()`. | No deadlock. Spin lock released before `sink.unregister().await`. | Implemented |
| **SRV-08** | **Registration error codes** | Map `ServiceIdInUse`, `AdministrativeEndpoint`, a node-id error and `Disconnected`; then raw registrations of a taken id on the service and application endpoints of a server over a real BPA. | `AlreadyExists`, `InvalidArgument`, `InvalidArgument`, `Unavailable`; the raw registrations end the client's stream with `AlreadyExists`. | Implemented |
| **SRV-07** | **Service lanes on the wire** | `RegisterRequest.lanes` absent, `limited` 4, and `limited` 0; then a raw `RegisterRequest` with `limited: 0` on the service and application endpoints of a server over a real BPA. | Absent maps to serial, `limited` 4 to four lanes; `limited` 0 is `InvalidArgument`, and the raw registrations end the client's stream with that status. Nothing registers: the id stays free. | Implemented |

## 4. Execution Strategy

These tests are implemented as integration tests within the `hardy-proto` package.

* **Suite 1 (Application client):** `tests/application_tests.rs` — mock server approach
* **Suite 2 (CLA client):** `tests/cla_tests.rs` — mock server approach
* **Suite 3 (Service client):** `tests/service_tests.rs` — mock server approach
* **Suite 4 (Routing agent client):** `tests/routing_agent_tests.rs` — mock server approach
* **Suite 5 (Error handling):** `src/client/routing.rs` unit tests (ERR-CLI-02/03/04)
* **Suite 6 (Lifecycle):** `tests/lifecycle_tests.rs` — paired mock client/server
* **Suite 7 (Server proxy handlers):** `src/server/routing.rs` unit tests (SRV-02/03/04)
* **Command:** `cargo test -p hardy-proto`
* **Dependencies:** `tokio`, `tonic`, `proptest` (optional for fuzzing inputs).
