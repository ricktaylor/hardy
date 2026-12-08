# Unit Test Plan: BPA Logic

| Document Info | Details |
| ----- | ----- |
| **Functional Area** | BPA Internal Logic & Algorithms |
| **Module** | `hardy-bpa` |
| **Requirements Ref** | [REQ-1](../../docs/requirements.md#req-1-full-compliance-with-rfc9171), [REQ-2](../../docs/requirements.md#req-2-full-compliance-with-rfc9172-and-rfc9173), [REQ-6](../../docs/requirements.md#req-6-time-variant-routing-api), [REQ-7](../../docs/requirements.md#req-7-support-for-local-filesystem-for-bundle-and-metadata-storage), [LLR](../../docs/requirements.md#part-3-low-level-requirements-llr) |
| **Parent Plan** | `bpa/docs/component_test_plan.md` |
| **Test Suite ID** | UTP-BPA-01 |
| **Revision** | Rev 3 (2026-04-13) — Source file paths updated; §3.12/§3.13 delegated to bpv7 suite |
| **Version** | 1.1 |

## 1. Introduction

This document details the specific unit test cases for the `hardy-bpa` module. These tests target deterministic "Logic Islands" that can be verified without the full Tokio runtime or complex integration harnesses.

## 2. Requirements Mapping

The following requirements from **[requirements.md](../../docs/requirements.md)** are verified by this plan:

| LLR ID | Description |
| ----- | ----- |
| [**1.1.30**](../../docs/requirements.md#bpv7-bundle-processing-11) | Processing must enforce bundle rewriting rules when discarding unrecognised blocks. |
| [**1.1.33**](../../docs/requirements.md#bpv7-bundle-processing-11) | Processing must use Bundle Age block for expiry if Creation Time is zero. |
| [**2.1.2**](../../docs/requirements.md#bpsec-21) | Correctly remove BPSec target info when targeted block is removed. |
| [**2.1.3**](../../docs/requirements.md#bpsec-21) | Refuse to add BPSec blocks to a fragment. |
| [**6.1.1**](../../docs/requirements.md#eid-patterns-61) | Correctly parse textual representation of `ipn` and `dtn` EID patterns. |
| [**6.1.9**](../../docs/requirements.md#routing-61) | Provide mechanism to prioritise routing rules. |
| [**6.1.10**](../../docs/requirements.md#routing-61) | Implement Equal Cost Multi-Path (ECMP). |
| [**7.3.6**](../../docs/requirements.md#storage-and-recovery-73) | In-memory backend capacity and eviction order. |

The following requirements are also verified by existing tests in this crate that this plan's scenarios do not yet describe. Unless another path is given, tests are in `tests/pipeline.rs`.

| LLR ID | Description | Verified By |
| ----- | ----- | ----- |
| [**1.2.1**](../../docs/requirements.md#bundle-pipeline-12) | Rejected bundles are never stored. | `early_route_drop_never_awaits_the_payload`, `duplicate_arrival_never_awaits_the_payload`, `admission_reports_hop_exhaustion_but_not_expiry` |
| [**1.2.2**](../../docs/requirements.md#bundle-pipeline-12) | Truncated or oversized bundles refused without a report. | `cla_streamed_ingress_truncation_is_refused`, `an_abandoned_short_transfer_is_refused_and_unreported`, `ingress_size_cap_refuses_oversized_bundle` |
| [**1.2.3**](../../docs/requirements.md#bundle-pipeline-12) | Combined reception and deletion report on rejection. | `header_failure_reports_reception_then_deletion`, `drain_failure_reports_reception_then_deletion`, `step4_block_flag_alone_forces_reception_report` |
| [**1.2.5**](../../docs/requirements.md#bundle-pipeline-12) | Expiry in storage deletes with a report. | `src/dispatcher/forward.rs::expired_queued_bundle_is_never_offered`; `tests/on_deliver.rs::deferred_delivery_expires_honestly`, `expiry_mid_delivery_resolves_once` |
| [**1.2.6**](../../docs/requirements.md#bundle-pipeline-12) | Originated bundles validated and filtered like received ones. | `raw_originate_rejects_a_fragment`, `originate_route_drop_never_awaits_the_payload`; `tests/filter_dispositions.rs::an_originate_classifier_reads_its_declared_peek` |
| [**1.2.7**](../../docs/requirements.md#bundle-pipeline-12) | ADU reassembly for local delivery. | `src/storage/adu_reassembly.rs::reassemble_basic_happy_path` and the `reassemble_rejects_*` cases |
| [**1.3.1**](../../docs/requirements.md#bundle-filters-13) | Filter hooks at Ingress, Originate, Egress and Deliver. | `src/filter/engine.rs` tests; `tests/filter_dispositions.rs` |
| [**1.3.2**](../../docs/requirements.md#bundle-filters-13) | Verifiers drop with a reason. | `tests/filter_dispositions.rs::ingress_drop_with_a_reason_reports_before_storing`, `deliver_drop_with_a_reason_reports_once` |
| [**1.3.3**](../../docs/requirements.md#bundle-filters-13) | Classifiers drop or annotate; annotations persist. | `src/filter/engine.rs::classifier_sees_preceding_deltas_and_result_persists`; `classifier_route_key_drives_the_lookup` |
| [**1.3.4**](../../docs/requirements.md#bundle-filters-13) | Rewriters add, replace and remove extension blocks. | `tests/filter_dispositions.rs::egress_rewriter_meets_a_refusal_on_an_admin_record`; `bpv7/tests/editor.rs::extension_editor_materialises_inserts_and_skips_untouched` |
| [**1.3.5**](../../docs/requirements.md#bundle-filters-13) | Filters read blocks and a bounded payload prefix. | `tests/filter_dispositions.rs::an_ingress_classifier_reads_its_declared_peek` |
| [**2.1.6**](../../docs/requirements.md#bpsec-21) | Integrator-supplied key material. | Key-provider fixtures in `tests/forward.rs` and `tests/pipeline.rs` |
| [**2.1.7**](../../docs/requirements.md#bpsec-21) | Keyless forwarding; Bundle Age liveness rule. | `tests/forward.rs::keyless_relay_forwards_a_signed_then_encrypted_bundle`, `keyless_relay_forwards_an_encrypted_hop_count_unchanged`; `src/bundle/parse.rs::nokey_hop_count_passes_ingress_unread` |
| [**2.1.8**](../../docs/requirements.md#bpsec-21) | Verify on reception; RFC 9172 §5.1.1 failure handling. | `src/dispatcher/validate.rs::deferred_bib_verifies_over_stream`, `deferred_bib_tamper_fails` |
| [**2.1.9**](../../docs/requirements.md#bpsec-21) | Decrypted payload never exposed to filters. | `tests/filter_dispositions.rs::an_encrypted_payload_has_no_peek` |
| [**6.1.13**](../../docs/requirements.md#cla-apis-61) | Failed transfer returns to routing. | `deferred_outcome_completed_resolves`, `deferred_outcome_failed_redispatches`, `deferred_outcome_peer_removal_resolves_unknown` |
| [**6.1.14**](../../docs/requirements.md#cla-apis-61) | CLA told of acceptance or refusal. | `cla_streamed_ingress_truncation_is_refused`, `cla_segmented_without_final_is_refused` |
| [**6.1.17**](../../docs/requirements.md#routing-61) | No route means wait, not drop. | `forward_failure_retention_recheck_redispatches`, `a_keyed_local_destination_waits_for_its_key_route` |
| [**7.3.2**](../../docs/requirements.md#storage-and-recovery-73) | Stored bundles resume after restart. | `src/dispatcher/restart.rs::restart_requeues_dispatch_pending_bundle`, `restart_retains_delivery_statuses`, `restart_resets_ack_pending_transfer` |
| [**7.3.4**](../../docs/requirements.md#storage-and-recovery-73) | Storage recovery runs when the operator requests it at start-up. | The same three `restart.rs` tests start the BPA with recovery requested (`Bpa::start(true)`) and assert the recovered state |
| [**13.1.1**](../../docs/requirements.md#egress-scheduling-131) | Selectable scheduling policy. | Custom `FlowControllerFactory` fixture in `tests/pipeline.rs` |
| [**13.1.2**](../../docs/requirements.md#egress-scheduling-131) | FIFO per peer by default. | `src/policy/mod.rs::null_policy_is_one_total_queue` |
| [**13.1.3**](../../docs/requirements.md#egress-scheduling-131) | Scheduler never drops a bundle. | `src/storage/channel.rs::test_hysteresis_recovery` |

## 3. Unit Test Cases

### 3.1 Status Report Generation (RFC 9171 Sec 6.1)

*Objective: Verify that administrative records are generated correctly when bundles fail.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Route Missing** | Generate report for "No Route to Destination". | `src/dispatcher/report.rs` | Mock Bundle + `Reason::NoRoute` | Bundle containing correct Status Report payload & Reason Code. |
| **TTL Expired** | Generate report for "Lifetime Expired". | `src/dispatcher/report.rs` | Mock Bundle + `Reason::LifetimeExpired` | Bundle targeting original sender; "Lifetime Expired" flag set. |

### 3.2 Routing Table Logic (REQ-6)

*Objective: Verify the route lookup algorithms (Static & default routes).*

All 15 tests implemented. ECMP uses per-instance `RandomState` for deterministic peer selection.

| Test Scenario | Description | Source File | Status |
| ----- | ----- | ----- | ----- |
| **Exact Match** | Lookup exact EID match via local forward. | `src/rib/find.rs` | Done |
| **Default Route** | Catch-all `*:**` Via route resolves unknown destinations. | `src/rib/find.rs` | Done |
| **No Route** | No routes installed — returns None (wait for route). | `src/rib/find.rs` | Done |
| **ECMP Hashing** | Deterministic peer selection across lookups (REQ-6.1.10). | `src/rib/find.rs` | Done |
| **Recursion Loop** | Circular Via routes detected → Drop(NoKnownRoute). | `src/rib/find.rs` | Done |
| **Reflection** | Reflect route sends bundle back via previous node's peer (REQ-6.1.8). | `src/rib/find.rs` | Done |
| **No Double Reflect** | Both destination and previous-hop reflect → None. | `src/rib/find.rs` | Done |
| **Local Ephemeral** | Known-local EID with no service → Drop(DestUnavailable). | `src/rib/local.rs` | Done |
| **Action Precedence** | Verify Drop < Reflect < Via ordering. | `src/rib/route.rs` | Done |
| **Local Action Sort** | Verify `Ord` impl for `local::Action`. | `src/rib/local.rs` | Done |
| **Route Entry Sort** | Verify `Ord` impl for `route::Entry` in BTreeSet. | `src/rib/route.rs` | Done |
| **Entry Source Tiebreak** | Same action, different source — sorted alphabetically. | `src/rib/route.rs` | Done |
| **Entry Dedup** | Duplicate entries rejected by BTreeSet. | `src/rib/route.rs` | Done |
| **Implicit Routes** | Verify default routes created on startup. | `src/rib/local.rs` | Done |
| **Impacted Subsets** | Verify `Rib::add` inserts routes at correct priority. | `src/rib/mod.rs` | Done |

*(Note: Expiry/Time math is explicitly excluded here as it is verified in `hardy-bpv7`)*

### 3.3 Egress Policy Logic (QoS)

*Objective: Verify the `FlowControllerFactory`/`FlowController` contract and the null policy (REQ-6, LLR 6.1.9).*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Null Policy** | The null policy declares one queue and releases every bundle to the `next_free` lane directive without rate limiting. | `src/policy/null_policy.rs` | Null policy; CLA with `lanes = Limited(2)` | `queue_count() = 1`; every bundle forwarded with lane `None` |
| **Queue Assignment** | The controller assigns each bundle a queue with `queue_for()`, which takes no per-bundle input; the total queue model means queue 0 always exists. | `src/policy/mod.rs` | Controller: `queue_count() = 2`, `queue_for() -> 1` | Bundle queued on queue 1 |

### 3.4 Service Registry Logic

*Objective: Verify internal state management for local application registrations.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Duplicate Reg** | Attempt to register an active ID. | `src/services/registry.rs` | 1. Reg `ipn:1.1` (Success)<br>2. Reg `ipn:1.1` | Result: `Error(AlreadyRegistered)` |
| **Cleanup** | Verify ID is freed on disconnect. | `src/services/registry.rs` | 1. Reg `ipn:1.1`<br>2. Drop Handle<br>3. Reg `ipn:1.1` | Result: `Success` |

### 3.5 Dispatcher Logic (Reassembly)

*Objective: Verify the fragment reassembly state machine in `dispatcher.rs`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Basic Reassembly** | Reassemble 2 fragments in order. | `src/storage/adu_reassembly.rs` | 1. Frag 1/2 (Offset 0)<br>2. Frag 2/2 (End) | Result: `Some(FullBundle)` |
| **Out-of-Order** | Reassemble fragments arriving reversed. | `src/storage/adu_reassembly.rs` | 1. Frag 2/2<br>2. Frag 1/2 | Result: `Some(FullBundle)` |
| **Duplicate Data** | Handle overlapping/duplicate fragments. | `src/storage/adu_reassembly.rs` | 1. Frag 1/2<br>2. Frag 1/2 | Result: `None` (Pending, no error) |
| **Missing Head** | Detect missing offset 0 fragment. | `src/storage/adu_reassembly.rs` | 1. Frag 2/2 (End) | Result: `None` (Pending) or Log Warning. |
| **Length Mismatch** | Detect fragments claiming different total lengths. | `src/storage/adu_reassembly.rs` | 1. Frag A (Total=100)<br>2. Frag B (Total=200) | Result: `None` (Drop/Error). |

### 3.5a Dispatcher Logic (Hand-off Claims)

*Objective: Verify that forwarding and delivery claim a queued bundle before loading its data, and that the load resolves what it refuses, in `src/dispatcher/`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Duplicate Loses Before Loading** | A duplicate copy of a queued bundle, delivered by the at-least-once channel, loses the claim without loading the bundle's data. | `src/dispatcher/forward.rs`, `src/dispatcher/deliver.rs` | A queued bundle offered (the CLA accepts, holding the claim) or delivered; then its duplicate copy | One load, one offer or delivery; the first copy's claim or resolution stands. |
| **Expired Before the Claim** | An expired queued bundle is dropped before it is claimed or loaded. | `src/dispatcher/forward.rs`, `src/dispatcher/deliver.rs` | An expired `ForwardPending` or `DeliverPending` bundle | No load, no offer or delivery; dropped as `LifetimeExpired`. |
| **Missing Data After the Claim** | A claimed bundle whose data is missing is dropped from its claim, so the claim never dangles. | `src/dispatcher/forward.rs`, `src/dispatcher/deliver.rs` | A queued bundle whose data was deleted | No offer or delivery; dropped with a `DepletedStorage` deletion report. |
| **Expired After the Load** | A claimed bundle found expired once its load returns is dropped, data and all, rather than left to the reaper, which defers the claim — whether or not its data is still there. | `src/dispatcher/mod.rs` | An expired `ForwardAckPending` bundle, with its data, and with its data deleted | Dropped with exactly one `LifetimeExpired` report; data deleted. |
| **Departing Service's Queued Copies** | A delivery consumer whose service has begun unregistering leaves the copies still buffered in its queue: their bundles are the sweep's, or queued again for the next registration. | `src/dispatcher/deliver.rs` | A queued bundle, its registration cancelled | No claim, no load, no delivery; the bundle stays `DeliverPending`. |
| **Peer Removed During the Load** | A forward whose claim a peer removal sweeps while its data loads makes no offer. | `src/dispatcher/forward.rs` | A queued bundle; both peer sweeps run while its load is held | No offer; the bundle stays `Waiting` for the sweep's poll. |
| **Swept Claim** | A claim a sweep moved on during the load is left to the sweep: the drop, conditioned on the claimed status, loses. | `src/dispatcher/mod.rs` | A `ForwardAckPending` bundle reset to `Waiting`, its data deleted | Still `Waiting`; no report. |

### 3.6 Storage Logic (Quotas & Eviction)

*Objective: Verify storage constraints and garbage collection strategies (REQ-7, REQ-13).*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Quota Enforcement** | Attempt to store bundle exceeding total capacity. | `src/storage/store.rs` | Storage: `Max=10MB`, `Used=9.9MB`<br>Input: `Store(200KB Bundle)` | Result: `Error(StorageFull)` or Eviction Triggered |
| **Eviction Policy (FIFO)** | Verify oldest bundle is dropped on full. | `src/storage/bundle_mem.rs` | Storage: `Full`<br>Input: `Store(NewBundle)` | Result: `Success` (Oldest deleted) |
| **Eviction Policy (Priority)** | Verify low priority is dropped for high priority. | `src/storage/bundle_mem.rs` | Storage: `Full` (All Normal prio)<br>Input: `Store(ExpeditedBundle)` | Result: `Success` (Normal bundle deleted) |
| **Double Delete** | Handle deletion of already removed bundle. | `src/storage/store.rs` | 1. `Delete(ID_A)`<br>2. `Delete(ID_A)` | Result: `Ok` (Idempotent) or `Error(NotFound)` |
| **Min Bundles Protection** | Verify `min_bundles` overrides byte quota. | `src/storage/bundle_mem.rs` | Config: `Max=1MB`, `Min=10`<br>Input: 5 bundles of 500KB. | Result: All stored (Over quota, but under count). |
| **Transaction Rollback** | Verify data cleanup on metadata failure. | `src/storage/store.rs` | 1. `SaveData` (Ok)<br>2. `InsertMeta` (Fail/Dup) | Result: `DeleteData` called automatically. |
| **Large Quota Config** | Verify `u64` parsing for >1TB limits. | `src/storage/bundle_mem.rs` | Config: `Max=2TB` (2*10^12) | Result: Parsed correctly (no overflow). |

### 3.7 Channel State Machine (Backpressure)

*Objective: Verify the hybrid memory/storage queue logic in `channel.rs`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Fast Path Saturation** | Fill memory channel to trigger Draining state. | `src/storage/channel.rs` | `Channel(Cap=10)`<br>Input: Send 11 bundles rapidly. | 1. 10 in Channel.<br>2. 11th triggers `Draining`.<br>3. Poller wakes. |
| **Congestion Signal** | Send while Draining to trigger Congested state. | `src/storage/channel.rs` | State: `Draining`<br>Input: `Send(Bundle)` | State becomes `Congested`. Poller loops again. |
| **Hysteresis Recovery** | Verify fast path re-opens only after drain. | `src/storage/channel.rs` | State: `Draining`, Channel: `Empty`<br>Action: Poller finishes. | State becomes `Open` (only when `<= Cap/2`; inclusive, so a capacity-1 channel can re-open). |
| **Lazy Expiry** | Verify expired bundles are dropped during poll. | `src/storage/channel.rs` | Storage: Expired Bundle<br>Action: `poll_once` | Bundle not sent to channel; dropped. |
| **Close Safety** | Verify sends fail when closing. | `src/storage/channel.rs` | Action: `close()`<br>Input: `Send(Bundle)` | Result: `Err(SendError)`. |
| **Drop-to-Storage Integrity** | Verify bundle dropped from memory is retrieved from persistent storage. | `src/storage/channel.rs` | 1. Fill Channel.<br>2. `Send(Bundle X)` (triggers Draining).<br>3. Drain Channel. | Result: `Bundle X` arrives via Poller. |
| **Hybrid Duplication** | Verify bundles already in channel are not re-injected by poller. | `src/storage/channel.rs` | 1. `Send(A)` (Success).<br>2. `Send(B)` (Full -> Draining).<br>3. Poller runs. | Result: Receiver gets `A, B`. (Not `A, A, B`). |
| **Ordering Preservation** | Verify FIFO/Priority is maintained during mode switch. | `src/storage/channel.rs` | 1. `Send(A)` (Fast).<br>2. `Send(B)` (Slow/Drop). | Result: Receiver gets `A` then `B`. |
| **Status Consistency** | Verify bundles with mismatched status are filtered. | `src/storage/channel.rs` | 1. Storage has Bundle Y (Status=Deleted).<br>2. `poll_once` (Target=Queued). | Result: Bundle Y is dropped/ignored. |
| **Zombie Task Leak** | Verify poller task exits when Sender is dropped (or requires explicit close). | `src/storage/channel.rs` | 1. Create Channel.<br>2. Drop `Sender`. | Result: Task terminates (or warn if not). |

### 3.8 CLA Registry & Peer Logic

*Objective: Verify the generic CLA management and peer state machines in `cla/registry/mod.rs` and `cla/peers.rs`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Address Parsing** | Verify `ClaAddress` conversion logic. | `src/cla/mod.rs` | Input: `(Tcp, "127.0.0.1:80")` | Result: `Ok(SocketAddr)`. |
| **Duplicate Registration** | Register CLA with existing name. | `src/cla/registry/mod.rs` | 1. Reg "tcp" (Ok)<br>2. Reg "tcp" | Result: `Error(AlreadyExists)` |
| **Peer Lifecycle** | Verify RIB updates on peer add/remove. | `src/cla/registry/mod.rs` | 1. `add_peer(NodeA)`<br>2. `remove_peer(NodeA)` | 1. RIB contains NodeA.<br>2. RIB does not contain NodeA. |
| **Cascading Cleanup** | Verify unregistering CLA removes peers. | `src/cla/registry/mod.rs` | 1. Reg CLA -> Add Peer A.<br>2. Unregister CLA. | Result: Peer A removed from RIB. |
| **Queue Selection** | Verify the controller's assignment selects the peer queue. | `src/cla/peers.rs` | Controller: `queue_for() -> 1`<br>Policy: 2 queues | Result: Bundle sent via queue 1. |
| **Queue Fallback** | Verify an out-of-range index is clamped to queue 0. | `src/cla/peers.rs` | Controller: `queue_for() -> 99`<br>Policy: 2 queues | Result: Bundle sent via queue 0 (the clamp); warning logged. |
| **Effective Lanes** | A seat's lanes are its resource's hint bounded by the seat cap. | `src/lanes.rs` | Hint `Some(3)`, `Some(12)`, `None`; cap 8 | 3, 8, 8. |
| **Lane Drain** | The bounded drain behind the egress and delivery seats fills its lanes in queue order, leaves the queue alone while they are busy, pulls one item per freed lane (completions may reorder), drains serially with one lane, and once the queue closes returns only after its in-flight hand-offs complete. Queues sharing a budget share its lanes in waiting order, and an idle queue holds none. | `src/lanes.rs` | Queue of 5; 2 lanes; test-completed hand-offs. Two queues on one budget of 2; an idle and a busy queue on a budget of 1. | Items 0 and 1 start, 3 stay queued; completing 1 then 0 starts 2 then 3; after close the drain is pending until the last hand-off completes. Two queues never exceed 2 together; the idle queue leaves the lane to the busy one, and its arrival waits for a free lane. |
| **Peer Poller** | A peer queue's poller pulls no bundle without a free lane, and a closed queue's poller returns only once its forwards have finished. | `src/cla/peers.rs` | Queue of 5, 2 lanes, a holding controller; then queue of 2, closed with both forwards held | 3 bundles stay in the channel while both lanes are held, 2 after one frees; the poller is pending until the last forward finishes. |

### 3.9 Reaper Logic (TTL Scheduling)

*Objective: Verify the bounded priority cache for bundle expiry in `reaper.rs` (REQ-1.1.33).*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Cache Ordering** | Verify `CacheEntry` sorts by time. | `src/storage/reaper.rs` | Input: `[T+10, T+5, T+20]` | Result: `[T+5, T+10, T+20]` |
| **Cache Saturation** | Verify "Keep Soonest" eviction policy. | `src/storage/reaper.rs` | Cache: Full `[T+10...T+20]`<br>Input: `T+5` | Result: `T+20` evicted, `T+5` inserted. |
| **Cache Rejection** | Verify later expiry is ignored if full. | `src/storage/reaper.rs` | Cache: Full `[T+10...T+20]`<br>Input: `T+30` | Result: `T+30` ignored (Cache unchanged). |
| **Wakeup Trigger** | Verify wakeup signal on new soonest expiry. | `src/storage/reaper.rs` | Cache: `[T+10]`<br>Input: `T+5` | Result: `notify` triggered. |

### 3.10 Node ID Logic

*Objective: Verify Node ID configuration validation and admin endpoint resolution in `node_ids.rs`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Single Scheme Enforce** | Verify error on multiple IPN IDs. | `src/node_ids.rs` | Input: `[ipn:1.1, ipn:2.2]` | Result: `Error(MultipleIpnNodeIds)` |
| **Invalid Types** | Verify rejection of Local/Null nodes. | `src/node_ids.rs` | Input: `[dtn:none]` | Result: `Error(NullEndpoint)` |
| **Admin Resolution (IPN)** | Resolve admin EID for IPN destination. | `src/node_ids.rs` | Config: `ipn:1.1`<br>Dest: `ipn:2.1` | Result: `ipn:1.0` |
| **Admin Resolution (DTN)** | Resolve admin EID for DTN destination. | `src/node_ids.rs` | Config: `dtn:node`<br>Dest: `dtn:other/svc` | Result: `dtn:node` |

### 3.11 Bundle Time Math

*Objective: Verify wrapper logic for bundle age and expiry in `bundle.rs`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Age Fallback** | Verify creation time derived from Age. | `src/bundle/core.rs` | TS: `0`, Age: `10s`, Recv: `T=100` | Result: Creation = `T=90`. |
| **Expiry Calculation** | Verify expiry time summation. | `src/bundle/core.rs` | Creation: `T=100`, Life: `50s` | Result: Expiry = `T=150`. |

### 3.12 BPSec Policy Logic (REQ-2)

*Objective: Verify BPA enforcement of security constraints (LLR 2.1.2, 2.1.3).*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Fragment Security** | Reject fragmentation if BPSec blocks present. | `bpv7/src/bpsec/signer.rs` | Bundle with BIB/BCB + Request Fragment | `Error(CannotFragmentSecureBundle)` |
| **Target Cleanup** | Remove security info when target block is dropped. | `src/dispatcher/dispatch.rs` | Bundle with BIB targeting Payload + Drop Payload | Bundle with BIB removed. |
| **Unreadable Hop Count** | A Hop Count block this node has no key for passes the header pass unread: its increment is a SHOULD (RFC 9171 §4.4.3), so the bundle can do without it. | `src/bundle/parse.rs` | Bundle with a BCB-encrypted Hop Count, no keys | Accepted; no cached hop count; the block is kept. |
| **Unaccepted per-hop block** | A Previous Node or Bundle Age block with a security operation this node holds no key for is a failed acceptance, a block it cannot process (RFC 9171 §5.6 Step 4), and an encrypted Hop Count is not: it travels. | `src/bundle/parse.rs` | Bundle with a signed or encrypted Previous Node, Bundle Age or Hop Count, no keys, the block's flags varied | The Previous Node or Bundle Age scheduled for removal, its value unread; a demanded "Block unsupported" report when flagged; rejected "Block unsupported" when flagged to delete the bundle. |
| **Accepted per-hop blocks** | The operations on the per-hop blocks this node holds the keys for are accepted before the bundle is first stored. | `tests/pipeline.rs` | Bundle whose Previous Node and Hop Count the previous node encrypted, and whose Bundle Age it signed, with the keys | The stored bundle carries all three in plaintext, with their received values, and no security block. |
| **Corrupt Hop Count** | A Hop Count block whose ciphertext fails authentication is scheduled for removal with its BCB (RFC 9172 §5.1.1). | `src/bundle/parse.rs` | Bundle with a tampered BCB-encrypted Hop Count | Accepted; the block scheduled for removal; reception report `FailureDropped`. |

**Note:** Fragment Security (LLR 2.1.3) is a constraint on adding BPSec blocks, enforced by the bpv7 `Signer` and `Encryptor` (`FragmentedBundle`) and verified by `tests/bpsec` PICS item 56; the BPA additionally rejects a service-originated fragment (`tests/pipeline.rs::raw_originate_rejects_a_fragment`). Target Cleanup (LLR 2.1.2) is verified by the bpv7 unit tests (`test_bib_removal_and_readd`, `test_bcb_without_bib_removal`). Both scenarios are covered by the bpv7 test suite ([`UTP-BPSEC-01`](../../bpv7/docs/unit_test_plan_bpsec.md)); no separate BPA tests are required.

### 3.13 Bundle Manipulation (Canonicalization)

*Objective: Verify bundle rewriting rules (LLR 1.1.30).*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Unknown Block Drop** | Remove unknown block marked "Discard if Unknown". | `src/dispatcher/dispatch.rs` | Bundle with Unknown Block (Flag=Discard) | Bundle without Block. |
| **Unknown Block Keep** | Keep unknown block NOT marked "Discard". | `src/dispatcher/dispatch.rs` | Bundle with Unknown Block (Flag=Keep) | Bundle with Block preserved. |

**Note (Rev 3):** Unknown block handling (LLR 1.1.30) is implemented by the bpv7 parser and verified by `bpv7/src/bundle/parse.rs::unknown_block_discard` and the CLI integration test REWRITE-01 ([`COMP-BPV7-CLI-01`](../../bpv7/docs/component_test_plan.md)). The BPA delegates to the parser — no separate BPA tests are required.

### 3.14 Filter Subsystem (Engine, Slots)

*Objective: the filter chains run in their documented order and applying rules, a Rewriter's out-of-scope edits are refused through the engine, and annotation slots are named by their declaring path. The Rewriter's editor and the filters' reader are bpv7's `ExtensionEditor` and `DecryptingReader`, whose contracts bpv7's own suites pin. Pipeline-level dispositions are in the component plan (Suite D).*

| Test Scenario | Description | Source File | Status |
| ----- | ----- | ----- | ----- |
| **Classifier Delta Order** | Each Classifier sees its predecessors' applied deltas; the result persists on the record. | `src/filter/engine.rs` | Done |
| **Input Stage Order** | An input hook's Verifiers run before its Classifiers, whatever the registration order. | `src/filter/engine.rs` | Done |
| **Verifier Drop Reason** | A Verifier's `Drop(Some(reason))` becomes the chain's drop reason. | `src/filter/engine.rs` | Done |
| **Boxed and Shared Filters** | A boxed `Verifier` registers and runs; one instance behind an `Arc` serves two hooks. | `src/filter/engine.rs` | Done |
| **Rewriter Edit Consistency** | A Deliver Rewriter's insert reaches the Deliver Verifier after it, which reads the block through the attempt's editor, and the raw service receives the rebuilt bundle with it; without the Rewriter the same Verifier drops. An Egress Rewriter's edit rebuilds to a block map that indexes the rebuilt bytes. | `src/filter/engine.rs`, `tests/filter_dispositions.rs` | Done |
| **Undecodable Output Bytes** | An output chain whose BCB operation set does not decode panics, at Egress and at the Deliver Verifiers, and a stored bundle, or its load stream, that ends short of its headers panics in the per-attempt header rewrites: they were validated at ingress, so the failure is a BPA bug or storage corruption. | `src/filter/engine.rs`, `src/dispatcher/output.rs` | Done |
| **Key Derivation** | A BPSec-free bundle never consults the key provider, at input or output; a BCB-bearing bundle's output attempt derives keys once, over the stored bundle, and only when a stage reads through them (the Rewriters, the Deliver Verifiers): the forward attempt derives none for a BCB-bearing bundle with no Egress Rewriter, and one for a chain of them. No output stage adds a BCB, so nothing re-derives. | `src/dispatcher/forward.rs`, `src/filter/engine.rs` | Done |
| **Scope Refusals** | Primary/payload targets, BIB/BCB types, and absent blocks are refused through the engine, and the bundle passes unedited. | `src/filter/engine.rs` | Done |
| **Editor Refusals** | The `ExtensionEditor`'s call-time refusals — BPSec-covered targets, the forbidden `report_on_failure` flag (RFC 9171 §4.2.3-4/-5), unrecognised CRC types, undecodable well-known bodies, reserved aliases — are bpv7's; the forbidden flag is also pinned end to end. | `bpv7/tests/editor.rs`, `tests/filter_dispositions.rs` | Done |
| **Non-Resident Block** | A block beyond the resident bytes reads as `Availability::NotResident` through the `DecryptingReader`. | `bpv7/tests/reader.rs` | Done |
| **Slot Names** | Same-named slots declared in different modules are distinct slots, each named by its declaring path. | `src/filter/slots/mod.rs` | Done |

### 3.15 Requirements Not Yet Verified (TODO)

*Objective: Record the scenarios that will verify the requirements this crate does not yet test. Some need the behaviour implemented first; the rest need only a test.*

| Test Scenario | Description | Source File | Status |
| ----- | ----- | ----- | ----- |
| **Forwarding and Delivery Reports** (LLR 1.2.4) | A bundle requesting forwarding and delivery reports produces a status report asserting each, addressed to its report-to EID; a bundle not requesting them produces none. | TODO | Implemented; test missing |
| **Bounded Per-Bundle Memory** (LLR 1.2.8) | A bundle much larger than available buffering is received, forwarded and delivered while peak memory stays within a fixed bound. | TODO | Not implemented |
| **Bounded Reassembly** (LLR 1.2.9) | Overlapping fragments reassemble keeping the first bytes received; reassembly stops at the maximum bundle size; a fragment carrying a payload BIB is accepted and the reassembled payload verified. | TODO | Not implemented |
| **Originate and Deliver Drop Reports** (LLR 1.2.10) | An Originate or Deliver filter drop produces the same reception and deletion reports as an ingress drop. | TODO | Not implemented |
| **Re-classification on Filter Change** (LLR 1.3.6) | After the input filter configuration changes, a stored bundle is classified again before it is next routed; one a Verifier now drops gets a deletion report, not a reception report. | TODO | Not implemented |
| **External Inspection** (LLR 1.3.7) | A bundle selected for inspection is released, optionally reclassified, or dropped with a reason, by the external component's verdict. | TODO | Not implemented |
| **Security Source at Egress** (LLR 2.1.11) | With a security policy configured, originated and forwarded bundles leave carrying the BIBs and BCBs the policy requires; a waypoint the policy names as acceptor removes the operations it accepts. | TODO | Not implemented |
| **Delivery After Key Arrival** (LLR 2.1.12) | A bundle at its destination with no decryption key waits, and is delivered once the key becomes available. | TODO | Not implemented |
| **Bounded Payload Crypto** (LLR 2.1.13) | Encrypting or decrypting a large payload uses memory bounded independently of its size; tampered ciphertext is never delivered as complete. | TODO | Not implemented |
| **Security Reason Codes** (LLR 2.1.14) | A bundle discarded by security processing produces a status report with the matching RFC 9172 reason code. | TODO | Not implemented |
| **Configurable Security Policy** (LLR 2.1.15) | The configured policy governs the handling of a failed security operation and the treatment of a block that requires protection but has none. | TODO | Not implemented |
| **EID Resolution** (LLR 6.1.4) | A node EID or name resolves to the CLA addresses at which that node can be reached, for example by DNS for TCPCLv4. | TODO | Not implemented |
| **Adjacencies on Demand** (LLR 6.1.15) | Configured peers are connected at start and reconnected after a loss; a bundle routed to a node with no adjacency causes the node to be resolved and connected. | TODO | Not implemented |
| **Unresolved Transfer** (LLR 6.1.16) | A transfer a CLA accepts but never resolves returns its bundle to routing, and the bundle expires with a status report if its lifetime ends first. | TODO | Not implemented |
| **Multiple Routing Tables** (LLR 6.1.21) | A bundle is routed in the table chosen for it; a miss in that table waits rather than falling through. | TODO | Not implemented |
| **BPA Capacity and Eviction** (LLR 7.3.7) | With a maximum stored total configured, storing past it evicts in the configured order, for each backend. | TODO | Not implemented |
| **Automatic Recovery** (LLR 7.3.9) | After an unclean shutdown, recovery runs at start-up without being requested. | TODO | Not implemented |
| **Recovery Reporting** (LLR 7.3.10) | Recovery reports why it ran, each finding and a summary; the check-only mode repairs nothing and exits with a status reflecting its findings. | TODO | Not implemented |
| **Fair-Queuing Policy** (LLR 13.1.4) | The included fair-queuing policy shares a peer's transmission between competing flows and paces them. | TODO | Not implemented |
| **Traffic Classes** (LLR 13.1.5) | Bundles assigned to different traffic classes receive their classes' scheduling; with none configured, every bundle is in the default class. | TODO | Not implemented |
| **Contact Bandwidth** (LLR 13.1.6) | During a TVR contact, transmission to the peer is held to the contact's bandwidth. | TODO | Not implemented |
| **Administrative Record Delivery** (LLR 18.2.5) | A component registered for an administrative record type receives the records of that type addressed to the node. | TODO | Not implemented |

## 4. Execution & Pass Criteria

* **Command:** `cargo test -p hardy-bpa`

* **Pass Criteria:** All tests listed above must return `ok`.

* **Coverage Target:** > 85% line coverage for `src/rib/`, `src/storage/`, `src/policy/`.
