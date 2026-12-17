# Design: Streaming Bundle Pipeline

| Document Info | Details |
| --- | --- |
| **Component** | BPA — Bundle data I/O, spool-based streaming |
| **Scope** | Streaming ingress and egress, spool commit model, sequential-only storage |
| **Status** | Living doc — partially implemented (streaming parser, CLA segment delivery, unified ingress pipeline with the admission checks + `ValidatingReceiver` payload validation, acceptance at ingress, streamed forwarding and delivery landed; streaming storage and the egress cryptographic stages pending) |
| **Related** | `queue_architecture.md`, `storage_subsystem_design.md`, Editor (`bpv7/src/editor.rs`) |

## Implementation status (2026-12-08)

This is a living document: the sections below mix shipped behaviour with design targets.

**Landed**

- Streaming parser — `bpv7::parse::BundleParser` (`push` / `finish`), `ParserProgress::{NeedMore, Ready, Partial}`, one-shot sugar `bpv7::parse::parse(Bytes) -> Parsed`. `Partial { consumed, tail: PayloadTail }` is the deferred-payload signal: `push` returns it at the payload boundary and the caller drains the remaining payload through `PayloadTail` (CRC + termination + anti-smuggling checks) without re-buffering headers. Non-canonical CBOR is a hard parse error (§5.2.2). Keyless BPSec structural checks are `bpsec::{bib,bcb}::OperationSet::check`.
- CLA segment delivery — `cla::Segment::{Next, Final}` and the streamed-only `Sink::dispatch(&mut dyn Receiver<Segment>)` (the buffered/streamed trait pairs were collapsed; no `Bytes` variant remains). Stream traits `Sender<T>` / `Receiver<T>` live in `bpa::stream` with adapters over `hardy_async::channel`.
- Streamed ingress drain — `dispatcher::ingress` drives the parser per `Segment` and drains the bundle through a `ValidatingReceiver` (below, yielding the resident head first so one receiver carries the whole bundle) into one `Store::save(&mut dyn Receiver<Segment>)` call: the store owns the spool, so the pipeline already assumes an asynchronous streaming store, and a rejected bundle already fails the drain before its `Final`, so nothing is committed, as the streaming contract requires.
- Admission checks — `bundle::arrival::parse_headers` + `Headers::admission_reason`: lifetime/hop/expiry rejection, the config-gated RFC 9171 validity check, and the Ingress filter chain all run on the accumulation buffer before the payload drain (§5.4's early reject in interim form; link-layer reach-back per §1.3 uses the CLA's streaming dispatch path). An admission drop is pre-custody and never persisted. The RIB lookup also runs in the admission checks as the routing decision of record — an explicit Drop route rejects here before the drain begins, with nothing spooled, and the commit executes the carried decision, deciding again if the table changed during the drain (§5.7's routing-at-commit, both halves).
- `ValidatingReceiver` payload validation (§5.5's pull-through) — the dispatcher's shared `Receiver<Segment>` decorator, wrapped by each reception over its arrival stream: as each segment flows through it feeds the sync `PayloadTail` checks (payload CRC, block/outer breaks, anti-smuggling) plus one incremental digest per deferred payload BIB, then yields the same segment onward. Every verdict settles as the stream's `Final` arrives — the tail's completion, the payload's tags and deferred BIBs — and a failure fails that pull, so the store never sees a rejected bundle end and commits nothing; the categorised verdict (`Truncated` / `Invalid` / `IntegrityFailed` / `DecryptionFailed`) is read from `finish()` after the drain returns. Layering is as designed: `PayloadTail` and the digest framing are `bpv7`'s (no_std, sans-IO), the async wrapper is bpa's — and validation belongs to reception, so the store drain (`Store::save`) stays validation-blind and any reception can drive it (the originate receptions decorate their own streams).
- Deferred payload-BIB verification is streaming — the header pass begins a `bpsec::bib::Verifier` (bpv7's `bib::Operation::begin_verify`) per BIB the header verify deferred, *in `parse_headers`' keyed pass* (`Headers::deferred_verifiers`), each owning the keyed digest state the drain feeds. The pass derives the arrival's one key source (`Headers::keys`) and keeps what it decrypted in the parse's plaintext cache (`Parsed::decrypted`), which the Ingress chain's reader is seeded from, so no block is decrypted twice; there is no whole-payload verification and no second key derivation.
- Unified ingress pipeline, one metadata write — the CLA, reassembly, and restart in-feeds share `process_received_bundle`; the single `insert_metadata` at `Dispatching` carries the Ingress chain's classifier deltas (`New` is an in-memory marker that never persists), and the admission checks' routing decision then executes on the arriving task — a fresh arrival does not transit the dispatch queue (`DispatchPending` belongs to the re-dispatch paths), except the admin-endpoint and fragment arms, which queue for the processing pool.
- A received bundle is stored as received, less the RFC 9172 §5.1.1 failure-drops and unrecognised-deletable removals the header pass schedules, and with its per-hop blocks' accepted security operations removed (§5.5): once the admission checks admit it, CLA ingress rebuilds its resident headers and splices the rebuilt region into the drain (`RebuiltHeaders`), so both precede the Egress Rewriters and the Deliver chain. A bundle from a raw originate leaves as its service built it: the removals are reception processing. At the bundle's destination the payload is stored in plaintext: the admission checks begin its decrypt and verify stages, the drain decrypts and checks it as it streams into the save, and the rewrite frames it without its BCB and BIB (§5.5). Elsewhere the captured payload-BCB op-sets are never used at ingress.
- Parse-mode collapse (§9.3) — the three `parse_{preserve,canonicalize,full}_with_provider` pipelines are gone; call sites compose the primitives (`bpa::bundle::arrival`).
- Decoded per-hop blocks — the parse's `PerHopFields`, recorded at ingress in `BundleMetadata` (§2.3's open choice is resolved; the filter redesign partitions them as the **wire cache** group). The rich `bpa::Bpv7Bundle` view is replaced by structural `hardy_bpv7::Bundle` + metadata.
- `RewrittenBundle` and the `Checked` / `Rewritten` / `Parsed` taxonomy removed from `bpv7`.
- Streamed egress without cryptographic stages (§6.3) — `forward_bundle` opens the stored bundle with `Store::load`, which reads it as a stream, and holds it only until the bytes held reach the payload's data (`dispatcher::output::pull_headers`): every header the output stages edit or read is then resident. One editor over those bytes serves the attempt — the Egress Rewriters and the per-hop writes — and rebuilds once, and the rebuild reaches `Cla::forward` as segments (`rebuilt_headers::RebuiltHeaders` over the `dispatcher::output::LoadedBundle` stream): the rebuilt header region, then the stored payload block as it stands, the resident part and the rest of the load stream. The rebuild is `Editor::rebuild`'s chunk plan, with no block index built, and `total_len` is the rebuilt header region's length plus the stored bundle's length from its payload block on. Nothing on the egress path parses or flattens the whole bundle.
- Streamed delivery (§6.6) — `deliver_bundle` holds the stored bundle until its headers and any declared Deliver peek are resident; one editor serves the Deliver Rewriters and the Deliver Verifiers; a raw service receives the rebuilt header region, or the stored bundle when nothing edited, with the payload streaming on from the load, and an Application receives the payload's data as it streams. Delivery does no keyed work.
- Lanes — a CLA or a service declares `lanes::Lanes` (`Serial`, `Limited(n)` or `Unlimited`): a peer keeps up to its egress lanes of forwards in flight, shared by its policy queues and bounded by `egress-lane-cap`, and a service up to its delivery lanes of deliveries, bounded by `delivery-lane-cap`. Both claim a queued bundle before loading it.

**Interim (works, not yet the target shape)**

- The spool's destination is still RAM: `Store::save` accumulates its segment stream (bounded by `max_bundle_size`) and commits via `BundleStorage::save(Bytes)` on the final segment. The interim body now lives *inside the store wrapper*, behind the target signature — one `Receiver<Segment>` in, storage name out — so the storage-spool tranche swaps `Store::save`'s body (and the backend trait) for the streamed write (§3) without touching pipeline code: every stage upstream already sees a plain `Receiver<Segment>`, and a bundle whose validation fails already fails the drain before its `Final`, so it is never committed (the abort half of the contract).
- The drain follows the admission decisions: reception drains its decorated stream through one `Store::save` call only once the chain and the route lookup have settled, and a rejected arrival spools nothing (§5.7's ordering, landed); a Classifier-set storage QoS that the spool must honour is a policy-tranche target. What remains interim is only the spool's RAM destination above.
- The load's source is RAM too: `Store::load` loads the whole buffer through `BundleStorage::load` and yields it as one `Final`, so the resident bytes are the whole stored bundle and an Egress Rewriter reads the payload. Forwarding and delivery already pull only through the header region and any declared Deliver peek, so the storage-spool tranche swaps `Store::load`'s body without touching pipeline code.

**Pending**

- Streaming storage (§3 — `BundleStorage` still exposes `save(Bytes)` / `load -> Result<Option<Bytes>>`; swapping `Store::save`'s RAM accumulator for the backend's streamed `store()`, and `Store::load`'s whole-buffer body for the backend's streamed load, are the remaining prerequisites for the payload-never-in-RAM property §2.5), the egress cryptographic stages (§6.1.1), the §10 phases.

Where a section below still describes the pre-implementation shape, the API names in this block are authoritative.

## 1. Background

Hardy 0.1.0 was released as a working in-memory BPA: bundles arrive on the CLA, are reassembled into a contiguous `Bytes`, parsed, stored, optionally filtered and rewritten, then forwarded. The pipeline is correct, but the data path is single-shot — every stage receives the bundle as a complete `Bytes`, and the parser, filters, storage backends, and CLAs all materialise the whole payload in RAM before doing their work. For small bundles in laboratory traffic this is fine.

After the 0.1.0 release, the Aqueduct project surfaced three pressures that the single-shot model cannot meet under realistic deployment conditions. These are the problems the streaming pipeline is here to solve.

### 1.1. Internal Prioritisation and Flow Control

With whole-bundle ingress and egress, a single large bundle in transit holds the pipeline against anything behind it — the BPA cannot make a scheduling decision until the bundle is fully received, parsed, and queued. Once bundles flow as streams of chunks, the BPA can interleave them, schedule chunks from higher-priority bundles ahead of lower-priority ones, and apply per-source / per-destination flow control by managing channel depths. A 1GB low-priority bundle stops being a wall that the urgent bundle behind it has to wait behind.

For Hardy's intended deployments (mixed-priority space DTN links, multi-tenant gateways) this is the dominant pressure, even though it is the least visible. It is also the reason channels appear at the per-call, per-bundle grain rather than at the per-CLA grain — see §5.1.

### 1.2. The 1GB Bundle as a Memory Ceiling

The single-shot pipeline materialised the whole bundle in RAM at every stage. For payloads of many MB this is not acceptable, and in space DTN it is not even close to acceptable. §2.5 catalogues the materialisation points and which remain (storage write/read and egress); peak per-bundle resident memory drops to the size of the header blocks (kilobytes) while the payload spools sequentially from CLA to disk on ingress and from disk to CLA on egress.

### 1.3. Early Reject Reaches the Link Layer

Rejecting after the header parse and before the payload arrives does not just save the BPA work — it propagates back to the wire. A TCPCLv4 CLA can issue XFER_REFUSE and reclaim the TCP transfer slot; a UDPCLv2 CLA stops accepting datagrams for the bundle in question; on a constrained radio link, an aware CLA can back off or tear the link down.

On a space DTN where bandwidth and energy are both scarce, this is not a micro-optimisation — it is the difference between burning a contact window on rejected traffic and not. This is what makes the admission checks (§5.4) load-bearing rather than convenient.

## 2. Architecture

### 2.1. The BPA Does Not Pass Bundles Around

The BPA is a stateless pipeline over durable state. Bundle data and metadata both live in storage backends. The pipeline passes keys and lightweight metadata views — indices into durable state, not the state itself. Processing blocks dequeue a key, read what they need from storage, make a decision, and enqueue the key to the next queue.

The total data under management may far exceed available RAM. Design proposals should be evaluated against this model: if a concept requires in-memory ownership of bundle data, it does not fit.

### 2.2. The Metadata/Data Split Is Preserved

`MetadataStorage` owns bundle identity, status, and queue assignment. `BundleStorage` owns raw bytes. These remain separate traits with independent implementations.

### 2.3. Bundle as PrimaryBlock plus Block Index

The `Bundle` struct is **concrete** — a decoded `PrimaryBlock` alongside a `HashMap<u64, Block>` recording the structural index of extension blocks (byte extents, block types, flags, CRC types). The `PrimaryBlock` fields (source EID, destination EID, creation timestamp, lifetime, report-to EID, flags, CRC type) are decoded by the parser and live in `Bundle::primary` — they are the BPA's authoritative view of the bundle's identity and routing information, and the extra cost of carrying them parsed (rather than re-decoding from the wire bytes on demand) is warranted given how often the BPA needs them. Extension-block content is **not** decoded into the `Bundle`. Where the BPA pipeline needs decoded extension-block values, they are pre-parsed at ingress into `BundleMetadata` — the choice is resolved: `PreviousNode`, `BundleAge`, and `HopCount` are cached there (the filter redesign's **wire cache** group — a parser-derived cache of the stored bytes, never invalidated because stored bytes are immutable); anything else is decoded on demand from the block's byte extent.

`BundleMetadata` is the BPA-internal pipeline-state structure; `filter_subsystem_design.md` partitions it into provenance / wire cache / classification / infrastructure groups with per-group visibility. The design intent is unchanged: it does not duplicate primary-block fields, which the BPA reads from `Bundle::primary`.

Extension-block edits (the per-hop blocks, a Rewriter's edits) are planned against the block index and applied to the resident header region; the payload streams past untouched. The only stages that transform the byte stream are the hard-coded cryptographic ones (§6.1). Full struct details and crypto readiness in §7.

### 2.4. Sequential Write, Sequential Read

Bundle data I/O is fully sequential in both directions:

- **Write (ingress)**: bytes arrive from the CLA in order and are written to storage sequentially. This is a **spool** — data flows through, is committed atomically, and is never modified in place.
- **Read (egress)**: stored bytes are read sequentially. The edited header region is emitted first, then the payload streams through untouched — passing the hard-coded cryptographic stages where this node adds BPSec, which capture header data as it flows past (CRC computation, BPSec IPPT/AAD construction). No random access is required.

Sequential writes are the best-case I/O pattern for every backend (disk, SSD, NOR flash, S3). The sequential write model also enables **early drop**: the BPA can parse headers from the accumulation buffer and run the admission checks before the payload arrives. If rejected, the CLA cancels the transfer mid-stream — the payload is never received or stored (§5.4).

### 2.5. Memory Impact

The 1GB memory ceiling (§1.2) is the most concrete demonstration of the architecture's effect. The tables below catalogue where Hardy's existing pipeline materialises bundle data in RAM, and what changes once the streaming architecture is in place.

#### 2.5.1. Bottlenecks

| # | Stage | Bottleneck | Memory | State |
|---|-------|-----------|--------|-------|
| 1 | CLA reception | reassemble entire bundle before dispatch | 1GB alloc | resolved — segment streaming (§5.1) |
| 2 | Parse | whole-buffer parse needs complete `&[u8]` | 1GB resident | resolved — streamed parser (§5.2) |
| 3 | Storage write | `BundleStorage::save(Bytes)` — bundle in RAM through the write | 1GB I/O | remains — §3 / Phase A |
| 4 | Reject timing | cannot reject until fully received and stored | wasted | resolved — admission checks (§5.4) |
| 5 | Storage read | `BundleStorage::load()` reads the whole bundle back | 1GB alloc | remains in the backends — §3 / Phase B; the per-attempt header rewrite already pulls only its header region through `Store::load` |
| 6 | Editor flatten | `flatten`/`flatten_inplace()` may need a second buffer | 1-2GB | resolved at the per-attempt header rewrites — only the rebuilt header region is flattened, and the payload streams through, to a CLA (§6.3) and to a raw service; an Application's payload is taken from the stored bundle, never a rebuild |
| 7 | CLA forward | `Cla::forward` receives the loaded bundle as one whole-buffer segment, and buffering CLAs hold it while transmitting | 1GB resident | partly resolved — the bundle arrives as segments with a plan-derived `total_len` (§6.2); buffering CLAs still hold it (`INTERIM BUFFERING`, Phase B) |

#### 2.5.2. With This Design

| # | Stage | Change | Memory |
|---|-------|--------|--------|
| 1 | CLA reception | Chunks arrive via channel, no reassembly | Bounded |
| 2 | Parse headers | Streamed parser, headers only | Kilobytes |
| 3 | Admission checks | Runs after headers, before payload | — |
| 4 | Payload to storage | Spools from CLA through pipeline to disk | Bounded |
| 5 | Egress | Stored bytes stream to the CLA, through the cryptographic stages where BPSec is added | Bounded |
| 6 | CLA forward | Chunks via channel, no contiguous buffer | Bounded |

**Peak memory for 1GB bundle: kilobytes** (header blocks in the parser's accumulation buffer or cache). The payload spools sequentially from CLA to disk at ingress and from disk to CLA at egress.

### 2.6. Pipeline Stages

```mermaid
flowchart TD
    CLA["CLA: Sink::dispatch"] --> HP
    SVC["Service or Application: send"] -->|source pass| HP
    RE["Reassembled bundle"] -->|second arrival| HP
    subgraph Reception
        HP["Header pass<br/>parse, keyed header check,<br/>per-hop acceptance"] --> AC["Admission checks<br/>built-in checks, Ingress chain,<br/>route lookup, announced roles"]
        AC --> RW["Ingress rewrite, CLA ingress only<br/>accepted operations and<br/>scheduled removals leave"]
        RW --> PV["Payload validation<br/>CRC, deferred BIBs,<br/>the destination's decryption"]
        PV --> SV["Store::save, insert_metadata<br/>one stored generation"]
    end
    AC -->|reject or Drop route| DROP["Reported drop<br/>nothing stored"]
    PV -->|failed verdict| DROP
    SV --> D["Dispatch"]
    D -->|forward| FWD["Per-attempt header rewrite<br/>up to the peer's egress lanes"]
    FWD --> OUT["Cla::forward<br/>rebuilt headers, payload<br/>streamed from the store"]
    D -->|local delivery| DLV["Delivery<br/>up to the service's delivery lanes"]
    DLV --> SOUT["Service or Application<br/>payload streamed from the store"]
    D -->|fragment| RA["Reassembly"]
    RA -.-> RE
```

Reception parses and checks the headers, settles the admission decisions and accepts what this node must accept before any payload byte is stored (§5.2–§5.5), then drains the payload through payload validation into one save (§5.7). The bundle is stored once, in its accepted form (§5.6). Forwarding and delivery each load the stored bundle only until its headers are resident, edit them with one editor and stream the payload on from the store (§6.3, §6.6); a CLA or service that declares lanes takes several bundles at once. An origination is checked in the source role and stored as its service built it (§5.3), and a reassembled bundle re-enters reception as a second arrival ([`fixing_fragmentation.md`](fixing_fragmentation.md) item 6).

## 3. BundleStorage Trait

### 3.1. Trait Surface

The trait defines three primitives — store, load, delete — using the stream traits from §4:

```rust
#[async_trait]
trait BundleStorage {
    /// Pull bundle bytes from `stream` into a new spool. The receiver
    /// yields `Ok(Segment::Next(bytes))` for non-final payload
    /// segments and `Ok(Segment::Final(bytes))` for the final segment
    /// (which may be zero-length); on `Final`, commit the spool and
    /// return the assigned storage name. A stream that ends without
    /// `Final` (the producer dropped, or a decorator stopped it) is an
    /// abort: the staged data is discarded and `Ok(None)` returned. See
    /// §3.2 for the full Segment contract.
    async fn store(
        &self,
        stream: &dyn Receiver<Segment>,
    ) -> Result<Option<Arc<str>>>;

    /// Open the stored bundle bytes for `storage_name` as a segment
    /// stream, in order and ending in `Segment::Final`, or `Ok(None)`
    /// if absent. A consumer that has what it needs drops the stream,
    /// and the backend stops reading.
    async fn load(
        &self,
        storage_name: &str,
    ) -> Result<Option<Box<dyn Receiver<Segment>>>>;

    /// Delete stored bundle data.
    async fn delete(&self, storage_name: &str) -> Result<()>;
}
```

A storage call succeeds or the node stops ([storage_subsystem_design.md](storage_subsystem_design.md#storage-traits)): a backend recovers from a transient failure inside the call and returns one it cannot recover from as an error, and the BPA stops the process on any storage error. A load's stream is held to the same contract: a read the backend cannot recover is a storage error like any other, which stops the node, so the stream `Store::load` returns yields exactly the stored bytes, ending in its `Final`. The load stream a per-attempt header rewrite pulls therefore never fails. A forward attempt may still abort its own output stream to a CLA for a reason of its own; that abort is the BPA's, not the store's.

Both `store` and `load` are fully sequential: every backend (local disk, SSD, NOR flash, S3, tape) handles these primitives naturally. The stream traits (§4) decouple the byte channel from the trait surface — each backend wraps whatever transport is most convenient.

A **bounded head read needs no extra primitive**: the consumer calls `load` and drops its receiver once it has the bytes it needs (headers plus any declared payload peek), and the backend stops reading. Restart re-admission uses exactly this shape to re-supply filter invocation data (`filter_subsystem_design.md`), so the sequential-only model holds there too.

The `store` / `load` names match Hardy's existing storage convention and are unambiguous because the BPA is always the caller. The CLA byte-streaming surfaces keep their established verbs rather than the §4 `write` / `read` convention: egress is the streamed `Cla::forward` (§6.2), ingress the streamed `Sink::dispatch` (§5.1.3).

### 3.2. Commit and Abort

The spool needs to distinguish "producer finished, commit this" from "producer abandoned the write, throw it away". The distinction is carried in-band at the trait surface by a small enum threaded through the receiver's item type:

```rust
pub enum Segment {
    Next(Bytes),
    Final(Bytes),  // the final segment; may be zero-length
}
```

A trait method that takes `&dyn Receiver<Segment>` is declaring that its producer marks the final item with `Final(bytes)` (which may carry payload data or be empty), and that a bare disconnect (the producer dropped without ever sending `Final`) is to be treated as abort. Every byte stream on the trait surfaces carries `Segment`, `BundleStorage::load`'s included, so a stream that ends without `Final` is never mistaken for the end of the data.

The consumer pattern is uniform — *append until `Final`, then commit*:

```rust
loop {
    match stream.recv().await {
        Ok(Segment::Next(bytes)) => /* append, keep going */,
        Ok(Segment::Final(bytes)) => { /* append (may be empty), commit */; break },
        Err(Disconnected)      => break /* abort: producer dropped */,
    }
}
```

There is no explicit `Abort` variant — `Err(Disconnected)` is the abort signal. The producer aborts by simply dropping (or closing) its sender without first sending `Segment::Final`. Folding the terminator into a data-carrying variant means the producer doesn't have to make a separate "I'm done" round-trip for the trailing bytes; the common case (last network segment, last edited block) sends one fewer item, and the degenerate case (no trailing data) is just `Final(Bytes::new())`.

The trait surface stays implementation-agnostic. Internally, the producer side typically holds a `closeable::Sender<Segment>` and follows the convention "send `Segment::Final(_)` then drop to commit; drop without `Final` to abort" — but a trait implementer is free to choose any transport that yields the right sequence at the receiver. No wrapping guard type is needed: the `Sender` itself enforces the commit/abort distinction by virtue of the protocol.

Abort's operational use is the failed drain: a stream that ends without `Final` — the producer cancelled, or a pull failed the drain's validation — commits nothing. A verdict that can only settle once the whole payload has streamed past — a payload BIB, or an AES-GCM tag — settles as the `Final` arrives and fails that pull, so it aborts the same way (§5.7).

## 4. Stream Traits: Sender and Receiver

> **Landed state (2026-08).** The pull-side foundations of this section are now real, with the landed shape diverging from the sketch below in naming and location, not substance: `Receiver<T>`, `RecvError` (a unit struct), `Segment`, and the interim `concat_stream` (size-capped, truncation-as-error) live in `bpa::stream` rather than `hardy-async`, with blanket impls on the `hardy_async` channel endpoints in place of adapter types. The trait entry points are `cla::Sink::dispatch` and `services::ServiceSink::send` (streamed-only since the buffered/streamed pairs were collapsed; a caller holding a whole buffer passes `&mut Bytes` directly — `Bytes` implements `Receiver<Segment>`, draining as a single `Final` segment), not the `write()` naming sketched in this section. A producer death before `Segment::Final` is a truncation error surfaced to reception (`StreamCancelled` — a CLA withholds its transfer ack), reassembly is bounded by `BpaBuilder::max_bundle_size` (`max-bundle-size` in bpa-server config), and registration liveness is enforced per segment by sink-side receiver wrappers. The forward design below is otherwise unchanged and still governs the remaining work.

The pipeline streams items between components without coupling the trait surface to a specific channel implementation. The storage subsystem already establishes the **`Sender<T>` pattern** for this — see [storage_subsystem_design.md](storage_subsystem_design.md) §"Streaming results via `Sender<T>`" for the canonical definition and rationale. This section reuses that pattern across the BPA's storage, CLA, and filter trait surfaces.

The push-side trait is `Sender<T>`, already in storage:

```rust
/// Push-side stream: producer drives delivery item-by-item.
#[async_trait]
pub trait Sender<T>: Send + Sync {
    /// Returns `Err(SendError(item))` when the consumer has
    /// gone away. Producers should treat this as a definitive
    /// "stop streaming" signal, not a transient error. The rejected
    /// item is returned so the producer can recover ownership.
    async fn send(&self, item: T) -> Result<(), SendError<T>>;
}
```

The pull-side dual is `Receiver<T>` — reserved name in the storage docs, defined here for the byte-streaming pipeline:

```rust
/// Pull-side stream: consumer drives.
#[async_trait]
pub trait Receiver<T>: Send {
    /// Returns `Ok(item)` for each value, or
    /// `Err(RecvError::Disconnected)` once the producer has finished
    /// (last `Sender` dropped or `close()` called) and the buffer is
    /// drained.
    async fn recv(&mut self) -> Result<T, RecvError>;
}

pub enum RecvError {
    Disconnected,
}
```

The `Result`-based shape (not `Option`) mirrors `closeable::Receiver` in `hardy-async` directly. Trait surfaces that need to distinguish graceful end from abort do so by carrying a `Segment` item type (§3.2); for those, `Err(Disconnected)` means "producer dropped without sending `Segment::Final`" — i.e. abort.

The two traits are deliberately asymmetric in their receivers: `send` takes `&self` (fills commute — concurrent producers may share a sink), while `recv` takes `&mut self` (a receiver is a drain — each pull is a state transition of the one consumer's totally-ordered view, so exclusive access is the semantic contract, and implementors need no interior mutability). They are passed as `&dyn Sender<T>` / `&mut dyn Receiver<T>`, preserving object safety on the traits that consume them (`BundleStorage`, `MetadataStorage`, `Cla` — all held as `Arc<dyn ...>` chosen at runtime). The cost of `dyn` is one indirect call per item, negligible relative to underlying transport work.

Channel adapters live separately from the traits. The storage subsystem provides `ChannelSender<T>` wrapping `hardy_async::channel::Sender<T>`; the mirror `ChannelReceiver<T>` wraps `hardy_async::channel::Receiver<T>`. Tests use `Mutex<Vec<T>>`-backed collectors. None of these adapters appear in the trait surface.

Byte streams use `Receiver<Segment>` directly — no specialised aliases.

**`Closeable` as the implementation primitive.** The `Sender<T>` / `Receiver<T>` pair is the natural abstraction over `Closeable` in `hardy-async`, which combines a channel with a cancellation token behind a single interface. Implementations that want cancellable cleanup — the registry's reconciler task (§5.1.2), per-call streaming receivers passed into `Sink::dispatch_streamed`, anywhere a `select_biased!(cancel | recv)` pattern would otherwise be hand-rolled — compose naturally on top of `Closeable` without re-exposing the cancellation primitive in their trait surface.

**Direction conventions for trait method parameters:**

- A method that takes `&dyn Sender<T>` *pushes items into it*; the caller holds the receiving end. Example: `BundleStorage::recover(stream: &dyn Sender<RecoveryResponse>)` — storage pushes entries; the caller wraps a channel receiver and reads from it.
- A method that takes `&dyn Receiver<T>` *pulls items from it*; the caller holds the producing end. Example: `BundleStorage::store(stream: &dyn Receiver<Segment>)` — storage pulls bytes; the caller wraps a channel sender and writes into it.
- A method that returns a `Receiver<T>` hands the caller a stream to pull. Example: `BundleStorage::load(_) -> Result<Option<Box<dyn Receiver<Segment>>>>` — the caller pulls the stored bytes at its own pace and drops the stream to stop.

**Method naming on symmetric trait surfaces.** When a trait surface is implemented on either side of a connection (CLA traits, filter traits), `stream_in()` / `stream_out()` are ambiguous — "in" relative to whom? These traits use `write()` for the push direction and `read()` for the pull direction, naming what the *caller of the method* is doing. A CLA that calls `sink.write(stream)` is writing bytes; the BPA that calls `cla.write(stream)` is also writing bytes. The trait surface is identical; only the direction of data flow differs by use site.

Storage avoids the ambiguity entirely because the BPA is always the caller — `store()` / `load()` therefore stay with their existing Hardy names.

## 5. Ingress: CLA to Storage

### 5.1. Sink Pattern and CLA Segment Delivery

#### 5.1.1. Sink as Factory for Per-Bundle Channels

The Sink stays as a `dyn Trait` — the abstraction boundary that lets the proto crate substitute a gRPC-streaming implementation for the local registry implementation invisibly to the CLA. What changes is the shape of the data-plane methods: rather than receiving complete bundles in memory, the Sink **manufactures a fresh per-bundle channel inside each `dispatch_streamed()` call**, which lives only for the duration of that bundle. The Sink itself is not a long-lived channel; it is a factory that produces ephemeral ones on demand.

This framing matters for a handful of decisions that fall out of it:

- **Control-plane methods stay as `async fn -> Result<T>`.** `add_peer`, `remove_peer`, and other helper operations on the Sink are infrequent, need typed replies, and have no streaming or backpressure requirement. Channelising them adds tax without benefit.
- **Per-call channel granularity preserves priority and per-stream fan-out.** A single shared channel per CLA would head-of-line block on multi-priority egress (`Cla::forward(lane, ...)` — see §6.2) because ordering is cemented before the CLA implementation sees the bundle, and on multi-peer ingress because concurrent sessions serialise through one consumer. Per-call channels avoid both: priority is honoured because the BPA selects which call goes to the CLA next, and multi-peer ingress fans out naturally because each session manufactures its own channel.
- **Each call carries its own cancellation token** (passed to `write()` or `forward()`), scoped to one bundle's worth of work. There is no cancellation hierarchy mirroring the Sink's lifetime; the Sink's own lifecycle is handled separately (§5.1.2).

#### 5.1.2. Sink Lifecycle and Ownership

The Sink trait and its ownership stay. The registry holds the registration (`Arc<Cla>`, `Arc<Service>`; the RIB tracks routing agents by name), the component owns the `Box<dyn Sink>` it receives in `on_register`, and the Sink refers back to the registration — a `Weak` that each call upgrades, or the RIB's agent lookup — so a call after unregistration fails `Disconnected`. Dropping the Sink unregisters the component, so a component keeps its Sink for as long as it stays registered. The piece that needs rework is how that drop is delivered: each Sink's `Drop` impl spawns the async cleanup, the well-known spawn-from-Drop anti-pattern.

The target shape:

- **Liveness signal via sync drop, async reconciler.** Each concrete Sink holds a small drop-detector struct whose only job is to push its `ComponentId` onto an `mpsc::UnboundedSender<ComponentId>` when the Sink is dropped. Unbounded because `send()` must never block — it is called from `Drop`. The receiver lives in the registry, drained by a long-lived reconciler task that calls the internal unregistration path. This removes the spawn-from-drop anti-pattern (Drop is plain sync code that pushes one ID and returns), fires exactly once when the component drops its Sink, and composes cleanly with the explicit happy path: if `unregister()` was already called, the reconciler sees a stale ID and no-ops.

- **Explicit `unregister()` stays the documented happy path.** `sink.unregister().await` runs the unregistration path directly; subsequent calls on the Sink fail `Disconnected`, and the component's later drop of the Sink finds nothing to do.

- **BPA-initiated shutdown.** `registry.shutdown()` unregisters every remaining entry (calling each `component.on_unregister()`), then drains the reconciler before the registry's task pool shuts down. Components see `Disconnected` on subsequent calls.

- **Proto crate impact is minimal.** The remote Sink impl in proto already holds its own state and lifecycle; the same drop-detector pattern lives inside it, with the reconciler closing the gRPC stream when the local-side Sink is dropped. The split reader/writer `RpcProxy` is largely unchanged.

The reconciler loop uses `Closeable` (§4) rather than a hand-rolled `select_biased!(cancel | recv)` shape. The same lifecycle design applies uniformly to `ServiceSink`, `ApplicationSink`, and `RoutingSink` — one pattern across all registries.

Inverting the ownership — the component holding `Arc<dyn Sink>` and the registry a `Weak<dyn Sink>`, with one `alive: AtomicBool` replacing the per-call `Weak::upgrade()` — was considered and rejected: the component owns its Sink.

#### 5.1.3. CLA Segment Delivery API

Landed differently than sketched below: the buffered `Sink::dispatch(Bytes)` was **not** retained — the buffered/streamed trait pairs collapsed into a single streamed-only `Sink::dispatch(&mut dyn Receiver<Segment>)` (see the Implementation status block). The `Segment` pattern from §3.2 carries the same commit-versus-abort requirement as storage write (end-of-bundle is `Segment::Final`; a mid-transfer abort such as TCPCLv4 XFER_REFUSE is a bare disconnect). Original sketch:

```rust
trait Sink {
    // Existing — full bundle in memory
    async fn dispatch(&self, data: Bytes, ...) -> Result<()>;

    // New — streaming dispatch. CLA passes a Receiver<Segment>;
    // BPA pulls `Segment::Next(bytes)` chunks until `Segment::Final`
    // (commit, dispatch the bundle) or `Err(Disconnected)` (abort,
    // discard any staged ingress state).
    async fn dispatch_streamed(
        &self,
        stream: &dyn Receiver<Segment>,
        ...
    ) -> Result<()>;
}
```

Streaming CLAs (e.g., TCPCLv4) construct a bounded channel, spawn a task that pushes each transfer segment as `Segment::Next` into the sender, and call `sink.dispatch_streamed(&stream, ...)` to drive ingest. Backpressure propagates naturally through the bounded channel to TCP flow control. End of bundle is signalled by the CLA sending `Segment::Final`; the BPA observes it and finalises ingress. If the transfer is aborted (e.g., TCPCLv4 XFER_REFUSE arrives mid-stream), the CLA drops the sender without sending `Final` — the BPA sees `Err(Disconnected)` and discards the staged ingress state.

If the BPA stops reading mid-stream — an admission rejection, or an early acceptance that needs no further bytes (a duplicate identified from the headers) — `dispatch()` returns early and the CLA's pushing task sees `SendError` on its next push. That is only "stop pushing": the verdict rides `dispatch()`'s returned `Acceptance` — `Accepted` = acknowledge the transfer (on TCPCLv4 a still-open wire transfer is refused as already-complete rather than acknowledged); `Refused` = withhold the acknowledgement and tear down the wire transfer (e.g., XFER_REFUSE). An `Err` is never a verdict — it means the sink itself has failed.

The BPA core only implements the streaming ingress path. (Implemented as the streamed-only `Sink::dispatch`; the §4 `write`/`read` naming convention was not adopted for this ingress method — it kept the `dispatch` family. The buffered `dispatch(Bytes, ..)` convenience existed as a provided default while the pair coexisted, and was removed when the pairs collapsed — callers pass whole buffers directly, `Bytes` being a `Receiver<Segment>`. The CLA egress method likewise kept `forward` (§6.2), and filters take no byte streams (§5.3).)

**Streamed-only surfaces.** Neither `Sink::dispatch` nor `Cla::forward` (§6.2) has a buffered variant: every CLA reads from a network stream, so a whole-bundle method would only make it materialise the bundle artificially. A CLA that genuinely needs a contiguous bundle buffers explicitly with `stream::buffer_stream`.

### 5.2. Streamed Parser

The parser lives in `bpv7::parse` as `BundleParser` and exposes a two-phase API:

```rust
pub enum ParserProgress {
    NeedMore(usize),
    Ready(Bytes),
    /// Headers and all BPSec blocks parsed, but the payload body exceeds
    /// the buffer. `consumed` is everything received so far; `tail` is a
    /// synchronous continuation (payload CRC, block/outer termination,
    /// anti-smuggling checks) the caller feeds while draining the rest.
    Partial { consumed: Bytes, tail: PayloadTail },
}

impl BundleParser {
    pub fn new(chunk_size: usize) -> Self;

    /// Phase 1: push each incoming chunk. Returns `NeedMore(n)` while
    /// the header region is short, `Ready(bytes)` once the bundle is
    /// complete and its payload trailer verified (`bytes` = the full
    /// concatenation, ready to relay into the spool in one piece), or
    /// `Partial` once the payload block's header has parsed and the
    /// rest, with its verdict, is the tail's (drain via `PayloadTail`).
    pub fn push(&mut self, data: Bytes) -> Result<ParserProgress, Error>;

    /// Phase 2: run the BPSec cross-block structural validation against
    /// the final byte buffer, returning the parsed `Bundle` index, the
    /// authoritative `Bytes`, and the pre-parsed BIB and BCB
    /// OperationSets, bundled as `Parsed`.
    pub fn finish(self, data: Bytes) -> Result<Parsed, Error>;
}

/// Output of `finish` / `parse`: the authoritative byte buffer alongside
/// the structural bundle and decoded BPSec OperationSets.
pub struct Parsed {
    pub data: Bytes,
    pub bundle: Bundle,
    pub bcbs: HashMap<u64, bcb::OperationSet>,
    pub bibs: HashMap<u64, bib::OperationSet>,
}

/// One-shot sugar over the streaming primitives (tools, tests, round-trips).
pub fn parse(data: Bytes) -> Result<Parsed, Error>;
```

Internally a small state machine (`Start → PrimaryBlock → Blocks → Done`) drives the walk. Inner CBOR parsing functions operate on `&[u8]` slices of the accumulation buffer. Header blocks are retained in the buffer until `finish()` returns; the buffer is the random-access substrate for CRC validation and early-filter inspection without storage I/O.

Splitting the structural walk (`push`) from BPSec validation (`finish`) lets the admission checks validate the resident headers — BPSec structure and, with keys, header BIBs — before any payload is drained, so an invalid or policy-rejected bundle is rejected having spooled nothing, and the keyed pass runs inside one synchronous scope.

#### 5.2.1. BPSec Verification in the Admission Checks

**Keyed** BPSec operations (BIB hash verification, BCB decryption / tag verification) are **not** performed by the parser. They run in the admission checks as fixed, KeyProvider-driven machinery, keeping key material and security policy out of the parser.

**Keyless** structural validation of BPSec blocks **is** performed by the parser. RFC 9172 defines a set of inter-block structural rules — BCB MUST NOT target the primary block (§3.7), BCB MUST NOT target another BCB (§3.7), BIB MUST NOT target a BCB (§3.9), each block at most one BCB target (§3.9), BCBs MUST NOT set `delete_block_on_failure` (§3.7), BCBs targeting the payload MUST set `must_replicate` (§3.7), security operations unique per `(service, target)` (§2.6), every targeted block number must exist in the bundle — that are pure functions of the parsed `Bundle` index plus the Abstract Security Block contents of each BIB/BCB. No keys, no policy, no I/O.

The parser handles BIBs and BCBs asymmetrically during the walk (zero cost for bundles with no security blocks):

- **BCBs** are decoded inline during the block walk. The ASB (which describes what the BCB encrypts) is itself plaintext, so the parser parses each BCB's `OperationSet` as it sees it.
- **BIBs** are recorded by block number in a pending list and decoded by `finish()`. The deferral is necessary because a BIB may itself be a BCB target — in which case its body is ciphertext until the BCB is decrypted. `finish()` parses every BIB whose body is plaintext; BIBs whose bodies are BCB-protected are skipped (their target blocks get `BibCoverage::Maybe`, deferred to the keyed verification step, except a Previous Node or Bundle Age block, which no valid encrypted BIB covers and which never reads `Maybe`; `refactor_plan.md`, "Per-hop BPSec and acceptance at ingress").

`finish()` returns the `Bundle` index along with the pre-parsed BIB and BCB `OperationSet` maps, so downstream filters don't re-decode. The cross-block rules are applied here; on violation, `finish()` returns `Err` and the bundle is rejected in the header pass, before the admission checks and with nothing spooled. This is the earliest a structurally-malformed bundle can be rejected. The structural validators (`bpsec::{bib,bcb}::OperationSet::check`) run inside bpv7's structural parse, so offline tooling gets the same checks by parsing, without constructing a filter pipeline.

The parser also classifies the blocks this node cannot process by their flags, the unrecognised blocks and the security blocks with an operation in a context it does not implement (`Parsed::classification`), so the header pass reports and deletes as RFC 9171 §5.6 Step 4 says without a key. The keyed step is bpv7's `Parsed::check`, one pass in this node's roles on each block (`bpsec::Roles`, acceptor or verifier per service): the acceptors' decryption with the §3.9 coupling, the verifiers' decryption of their own block, and the integrity checks over the plaintext just cached, each operation reported as a fact for the BPA's policy. The header pass names the per-hop blocks this node accepts and verifies every readable BIB; the admission checks name the roles the Ingress chain announced, the destination's acceptance of every operation and the kept Hop Count, in one pass over one map (`bundle::arrival::fate::check_announced`), and the fate the flags decide for a failure is bpa's (`bundle::arrival::fate`). The keyed step has access to the accumulation buffer (all header blocks in memory) and the `Bundle` block index for structural navigation. Header-block BIBs are verified immediately. Payload-block BIBs require payload data — they are verified incrementally as the payload drains, the `ValidatingReceiver` feeding each chunk to the deferred verifiers (§5.7).

A fragment's own security operations are the reassembled bundle's to process (RFC 9172 §5.2): `Parsed::check` defers every one of them; the admission checks ignore every role the chain announced on a fragment and the destination's acceptance; and the fragment is stored with its own operations untouched. Reassembly restores the payload under fragment 0's security blocks (`Editor::restore_block`), and the whole re-enters this pipeline, where its destination accepts the payload's operations.

The split — keyless-structural in the parser, keyed-cryptographic in the admission checks' verification step — is the cleanest mapping of "what changes between deployments" onto layer boundaries. The structural rules are RFC-mandated and identical for every implementation; keys, key sources, and security policy vary by deployment.

#### 5.2.2. Strict Canonicalisation

The streaming parser **rejects** non-canonical CBOR as a hard parse error (`Error::NotCanonical`). There is no flag-and-defer mechanism and no late-stage canonicalisation filter: a bundle that doesn't already conform to RFC 9171 canonical encoding fails parse in the admission checks before any spool is opened.

Rejection is chosen over the alternative — flag non-canonical blocks at parse and rewrite them after commit — for three reasons:

- **Spool model fit.** Once bytes are committed, rewriting them in place is exactly the operation the spool model is trying to avoid.
- **Implementation simplicity.** Non-canonical handling required a parallel code path on the hot path; rejection collapses it.
- **Operational reality.** Well-behaved implementations produce canonical CBOR. Non-canonical bundles are an implementation bug at the source, not a workload to accommodate downstream.

There is no `RewrittenBundle` rewrite plan and no `Checked` / `Rewritten` / `Parsed` mode taxonomy in the parse surface (§9.3).

**A parse failure is reported only when a CRC protects the primary block.** The status-report flow needs the primary-block fields (source EID, bundle ID, report-to EID), and a bundle that failed to parse is trusted to supply them only when its primary block parsed and a CRC protects it: a primary block without a CRC may rely on a BIB among the blocks that failed (RFC 9171 §4.3.1). The streaming parser holds the primary block from the push that parses it (`BundleParser::primary`), and `finish` returns it with its error, so the header pass reports such a failure as it reports a rejection after the parse: reception, then deletion citing "Block unintelligible". A bundle whose primary block fails to parse, or has no CRC, is dropped unreported. There is no best-effort primary-block recovery for corrupted bundles.

A planned future capability will let the BPA **encapsulate** a parse-failed bundle as an opaque payload inside a fresh, BPA- originated bundle addressed to a configured **quarantine EID**, for post-mortem analysis. Until that lands, parse-failed bundles are dropped from the live pipeline and not processed further.

#### 5.2.3. Header Segment Write Constraint

The first chunk pushed into `BundleStorage::store()` MUST contain the **complete header segment** — primary block through all extension blocks — at its start, as a single contiguous run of bytes. This ensures header blocks are stored contiguously at the start of the bundle data.

The first chunk MAY extend past the header segment into the payload. The parser's `push()` returns the full concatenation of bytes it consumed while reaching the payload-header boundary (`ParserProgress::Ready(Bytes)`); whatever the parser had accumulated when it identified the payload block is what flows into the spool's first chunk. For small bundles that arrive in a single CLA chunk, the first (and only) spool chunk is the entire bundle — header + full payload. For large bundles where the payload arrives across many subsequent chunks, the first spool chunk is the headers plus whatever payload prefix happened to sit in the same accumulation buffer.

The contiguity guarantee is "headers contiguous at the start of stored data," not "headers exactly fill the first chunk." This matches what the parser naturally produces and avoids the BPA having to slice the returned bytes at `header_len`.

Payload bytes that arrived after the parser completed continue to stream as subsequent chunks. This means that during egress the header blocks come first, so they can be edited and captured before the payload arrives.

The `Span` model is **not needed at ingress** — it is internal to the Editor. At ingress, the accumulation buffer is never mutated — the bundle is stored exactly as received; the parser is pure and can be tested independently.

### 5.3. Filters in the Streaming Pipeline

Filter design — kinds, hooks, registration, metadata, restart re-admission — is owned by [`filter_subsystem_design.md`](filter_subsystem_design.md). What matters to the byte pipeline is the shape of the contract: all three kinds (parallel **Verifier**; sequential **Classifier** at the input hooks; extension-block **Rewriter** at the output hooks) need no payload to decide (a filter may still read a resident payload), and each boundary has exactly one single-pass hook — Ingress in the admission checks (§5.4), Originate pre-store, Egress in ClaSend before the per-hop writes, which precede outbound BPSec, Deliver before payload decrypt.

The byte contract keeps filters off the streaming path entirely:

- An invocation receives its kind's context: the wire bundle, a reader over the resident prefix — the headers and whatever of the payload has arrived, at least the first min(P, payload length) payload bytes the admission checks hold for a declared peek (§5.4) — and `payload_peek` for those bytes. A block body not resident reads as the reader's `NotResident`.
- No filter receives a byte stream, holds a stream open, or blocks the drain: the hook runs on the accumulation buffer in the admission checks, and the payload spools past untouched.
- Classifiers return a `MetadataDelta` that the engine applies — annotation slots, plus the named fields that arrive with their tranches (the `route_table` / `route_key` routing inputs; the traffic `class`, which drives the dispatch enqueue once the policy tranche lands). Filters never mutate stored bytes — the egress Rewriter edits extension blocks per transmission attempt, in memory, so §6.4's read-only forward path holds by construction.
- The originate-raw path (`Dispatcher::originate_raw`, bundles from services via gRPC) runs the same strict parser and admission checks as ingress — non-canonical service-provided bytes are rejected at parse (§5.2.2), never canonicalised — with the header pass in the source role (`Pass::Source`): the bundle must carry no Previous Node block and no BIB or BCB on a per-hop block, since this node's egress rewrites those at once; it runs none of the next hop's processing; an unprocessable block is carried whatever its flags; and any failed security check refuses it to the service, as nothing is scheduled for removal.

Built-in checks (validity, rfc9171 strictness) are pipeline code gated by `Config`, upstream of any registered filter; BPSec verification and the RFC 9172 §5.1.1 failure-drop are fixed machinery (§5.2.1), never filters.

### 5.4. Admission Checks

After all header blocks are parsed and before the payload arrives, the admission checks run: built-in checks, BPSec header verification, then the Ingress hook (Verifiers in parallel, then Classifiers), then the route lookup — the routing decision of record (§5.7).

If the admission checks **reject** (a built-in check, a registered Ingress filter per `filter_subsystem_design.md`, or an explicit Drop route): the BPA returns from `Sink::dispatch()` without commencing a spool. The CLA's pushing task sees `SendError` on its next push and stops; the verdict itself is `dispatch()`'s returned `Acceptance` (the stream closing carries none) — a policy rejection of an invalid-by-headers bundle is *accepted-and-dropped* with reports, while a size-cap trip is `Refused`, from which the CLA cancels the wire transfer (e.g., TCPCLv4 XFER_REFUSE, UDPCLv2 stops accepting datagrams). For a 1GB payload from a rejected source, the BPA has received only the header blocks. Zero wasted I/O.

This is the mechanism behind the **link-layer-reach** motivator (§1.3): the BPA's reject decision propagates back to the wire, the CLA cancels the transfer mid-stream, and the link layer reclaims its resources without ever delivering the payload bytes. It is also effectively **DDoS protection**. Without the admission checks, a DTN node is trivially DoS-able: an attacker sends oversized bundles with forged sources, and the victim must receive, parse, store, and process the entire payload before deciding to reject. With it, the BPA inspects headers (~hundreds of bytes), rejects, and the CLA refuses the transfer mid-stream. The attacker pays for a few KB of headers; the victim pays nothing for the payload. This is critical for space DTN links where bandwidth is extremely scarce.

If the admission checks **accept**: open a spool via `BundleStorage::store()`, push the accumulated header bytes as the first chunk, then forward subsequent CLA chunks through the drain's checks into the spool channel.

With a registered payload peek (`filter_subsystem_design.md`: P > 0), the hook runs once min(P, payload length) payload bytes have accumulated — a bounded extension of the same admission checks: the header pass pulls segments until they arrive, feeding each through the payload's tail. The peek bytes sit on the invocation side of the spool boundary and are never cached or persisted; an Ingress chain with no peek declared holds none.

### 5.5. Encrypted Bundles and Durability

The node's BPSec roles (RFC 9172 §1.4) are settled at ingress: it is the **verifier** of every plaintext BIB it holds a key for and of the operations an Ingress Classifier names it the verifier of, and the **acceptor** of the per-hop blocks' operations, of the operations a Classifier names it the acceptor of, and, at the bundle's destination, of every operation (`MetadataDelta::roles`, per block and per service); where it adds security of its own, it is a security **source** on egress. A bundle is stored as received but for that acceptance and the scheduled removals (§5.6): a BCB-protected payload spools as ciphertext everywhere but at its destination, or where a Classifier names this node the acceptor of its confidentiality.

| Stage | BPSec work |
| --- | --- |
| Header pass | Verifies every BIB over a header block it can read; accepts the per-hop blocks' operations |
| Admission checks | Fills the verifier and acceptor roles the Ingress Classifiers name, and at the destination accepts every operation; begins the payload's decrypt and verify stages where this node accepts the payload |
| Ingress rewrite | Removes the accepted operations and the scheduled removals before the bundle is first stored |
| Payload validation | Verifies the deferred payload BIBs as the payload streams; where this node accepts the payload, decrypts it and checks its BIBs over the plaintext |
| Per-attempt header rewrite, delivery | None: both read the stored, accepted form and hold no key. Outbound BPSec, as a security source (§6.1.1), and a gateway's per-attempt acceptance (Phase D) are pending |

- **Ingress and originate — verifier, and the per-hop blocks' acceptor.** The node decrypts, in memory, the BCB-protected extension blocks it needs to process the bundle. These sit in the resident header region and are handled in the admission checks by the KeyProvider-driven machinery (§5.2.1). It is the acceptor of every operation on a Previous Node or Bundle Age block, which it must replace (RFC 9171 §5.4), and on a Hop Count it can read and check: CLA ingress writes each in plaintext without those operations before the bundle is first stored, so a local Service reads the Previous Node (RFC 9171 §4.4.1) and the forwarder's per-hop writes meet no protection. A Hop Count under a BIB it holds no key for is not its to accept, nor one with an operation in a security context it does not support, nor one whose acceptance takes BCB operations it does not accept with it (RFC 9172 §3.9): those on an encrypted BIB it cannot read, or on one that also covers another block, unless it accepts every block that BIB covers. A block an Ingress Classifier names this node the acceptor of (`MetadataDelta::roles`) is accepted the same way in the admission checks, service by service, after the chain and the route, in one pass over every block the chain announced (`bundle::arrival::fate::check_announced`): its BCB operation where confidentiality is accepted, with the BCB operations coupled to it (RFC 9172 §3.9), each on a block accepted for confidentiality too or the acceptance fails, and its BIB operation where integrity is accepted, the BIB over a block accepted for confidentiality alone staying in plaintext, checked where the key is held; a block encrypted here cannot be accepted for integrity alone, its BIB being encrypted with it. So is every block an operation targets where the admission checks deliver the bundle here, now or once its service registers, since the destination is the acceptor of every operation (RFC 9172 §1.4); a fragment's wait for reassembly. A block a Classifier names this node the verifier of is checked and left as received: for integrity, it must carry an integrity operation this arrival checked and found good, the header pass's, the admission checks' for a block it also verifies for confidentiality, over the plaintext that verification caches, or the drain's for a streaming payload; for confidentiality, its ciphertext is authenticated by decrypting it, the plaintext dropped, in the admission checks for an extension block and in the drain for the payload, whose bytes pass through as received. A verification this node cannot make, for lack of a key, in a security context it does not support, or of the integrity of a block encrypted here, since nothing is decrypted to reach a BIB, is a failed verification meeting the same fate as a failed acceptance, and a block that carries no operation of a service announced for it is discarded, or deletes the bundle where it is the payload or its flags say so ("Missing security operation"). The per-hop blocks are outside the announcements, and the destination's acceptance of every operation outranks any verification announced. One this node cannot accept meets the same fate, the payload deleting the bundle whatever its flags, and a BIB on the primary block is verified and removed, the primary stored as received (RFC 9171 §4.3.1). The payload's operations are its destination's, and a Classifier may announce them too, as a node that is not the destination processes a BCB where its security policy directs it (RFC 9172 §5.1.1); a fragment's are ignored, for acceptance after reassembly. The acceptor of the payload accepts them as the payload streams: the admission checks resolve the keys and begin the stages, a missing key deleting the bundle there (Block unsupported) before anything is stored; the drain's decrypt stage decrypts the payload, its Verify stage checks each BIB over it against the plaintext (RFC 9172 §3.9: the BCB first, the BIB second), or against the data of a payload received in plaintext, and the payload is stored in plaintext, its BCB and BIB removed, its CRC type as received and the CRC computed over the plaintext. The plaintext streams into the save as the decrypt stage produces it, and a tag or BIB that fails at the stream's end fails the drain before its `Final`, so nothing is stored, and deletes the bundle (Failed security operation). A block whose encrypted BIB also covers the payload is accepted with it: its BCB operation goes with the payload's (§3.9), and its BIB operation is checked over its plaintext in the admission checks. An operation in a security context this node does not support is its acceptor's: where this node accepts it, its target is a failed acceptance and its security block one this node cannot process (RFC 9171 §5.6 Step 4, "Unknown security operation"), whose flags decide; elsewhere it travels untouched and unreported. Every other block keeps its ciphertext and its BCB. It treats a Previous Node or Bundle Age block it holds no key for as a failed acceptance: the block is one it cannot process (RFC 9171 §5.6 Step 4, "Block unsupported"), discarded with its operations unless its flags delete the bundle, and a clocked bundle that loses its Bundle Age so, or to a failed operation, is marked for egress to write a fresh one from the clock; an encrypted Hop Count it holds no key for travels unchanged. The decoded per-hop values (`previous_node`, `bundle_age`, `hop_count`) are cached in the metadata in plaintext, deliberately: they are low-sensitivity, and the node needs them to forward the bundle (expiry, the hop limit). A relay's drain carries only the `ValidatingReceiver`'s checks into the spool, its payload as received.
- **Egress and deliver — acceptor.** Where this node is the security acceptor of a block it did not accept at ingress, as a security gateway whose policy decides per attempt, the forward or delivery attempt decrypts it as a streamed cryptographic stage (§6.1) and removes the BCB from the outgoing header region, per attempt. At the bundle's destination there is none left: ingress accepted every operation, the payload's included.
- **Egress — source.** Where this node adds a BIB or BCB by policy, it stores the bundle as received — plaintext included — and applies the operation in outbound BPSec, per attempt (§6.1.1). The service begins at the source, and the source's own storage is inside its trust boundary: BPSec protects data travelling over the DTN, not the computing resources of the nodes at its ends (RFC 9172 §1). Storage outside the node's trust boundary (an object store or database on another host, removable media) needs encryption at rest for every bundle — plaintext ones this node merely forwards included — which is a property of the storage backend, not a BPSec role.

**AES-GCM streaming decryption**: AES-GCM uses CTR mode internally and can decrypt chunk by chunk. Authentication tag verification is deferred until the final chunk, so the attempt withholds the stream's end until the tag verifies: the receiving CLA or Service never sees a complete bundle built from unauthenticated plaintext. On failure the attempt cancels the stream and discards the bundle — RFC 9172 §5.1.1 requires it for a payload whose ciphertext cannot be authenticated, and the stored ciphertext would fail every later attempt the same way.

**Durability.** In space DTN scenarios, bundle data is extremely precious. Once the CLA receives the last byte, the BPA must not lose it. The spool task writes through to a temp file as data arrives; every byte is on disk as it's written (sequential append). When the producer channel closes, `store()` performs `fsync` + rename and returns, and the bundle is durable. Because the spool holds the bundle as received, ciphertext included, the commit never waits on a key or a tag.

### 5.6. Stored Bundles Are Never Rewritten

A bundle has one stored generation, written once: the bytes as received, less the scheduled RFC 9172 §5.1.1 removals and the security operations this node accepted at ingress, the per-hop blocks', those an Ingress Classifier named it the acceptor of, and every operation at the destination, which CLA ingress applies as it stores them (§5.5, §5.7), then held unchanged — encrypted or not. Every other per-node change is applied in the per-attempt header rewrites and never written back — the per-hop blocks, a Rewriter's edits, a security gateway's decryption, and any BPSec this node adds in outbound BPSec.

Restart is simpler for it: `storage_name` always names the one stored copy, so recovery has no generation to reconcile and no interrupted rewrite to rerun.

**Acceptance precedes first persistence.** The security operations this node processes at ingress are processed before the bundle is first stored, so restart has none to repeat: it re-checks the stored bytes with the structural parse alone — CRCs and the per-hop blocks included, as egress parses them — and holds no keys, so a key that has since rotated away cannot cause a stored bundle's deletion.

The ADU reassembly partial ([`fragment_reassembly_redesign.md`](fragment_reassembly_redesign.md), not yet built), a bundle this node is assembling rather than one it received, keeps the rule: each fragment merge writes the merged partial as a new object and retires the previous one, so nothing is rewritten in place. The completed bundle is then held unchanged like any other.

### 5.7. Complete Ingress Flow

```
CLA wire
  | transfer segments (or a whole bundle as one Bytes)
  v
Sink::dispatch(stream: &mut dyn Receiver<Segment>) -> Acceptance
  | CLA pushes Segment::Next(bytes); Segment::Final(bytes) ends the bundle;
  | a stream that ends without Final is a truncation (Refused)
  v
Reception (process_received_bundle)
  |-- Headers: parse_headers accumulates + parses the primary and
  |     extension blocks (non-canonical CBOR: hard parse error, §5.2.2),
  |     runs keyed BPSec header verification, and begins the deferred
  |     payload-BIB verifiers
  |
  |-- Admission checks
  |     built-in checks (lifetime/hop/expiry, config-gated RFC 9171 validity)
  |     Ingress chain on the resident prefix — Verifiers ∥, then
  |       Classifiers (MetadataDelta: slots, route_table, route_key)
  |     route lookup — the routing decision of record
  |
  |     REJECT / Drop route --> reported drop; nothing spooled or stored
  |                             (Accepted: the transfer itself succeeded)
  |
  |-- Acceptance: the accepted blocks' operations are processed; at the
  |     destination the payload's decrypt and verify stages are begun
  |     missing key / failed operation --> flags' fate; nothing stored
  |
  |-- Rewrite, when operations are accepted or removals scheduled: the
  |     accepted blocks are written in plaintext without their operations,
  |     then the RFC 9172 §5.1.1 failure-drops and deletable-block
  |     removals leave the resident headers through the Editor's BPSec
  |     cascade; RebuiltHeaders splices the rebuilt header region into the
  |     drain (an accepted payload's header region ends at its rebuilt
  |     block header, the trailer framing its plaintext), and the record
  |     takes the rebuilt block map
  |     invalid BIB the cascade decrypts --> reported drop; nothing stored
  |
  |-- Drain (pull-through): reception wraps the arrival in a
  |     ValidatingReceiver (resident head first, then payload segments;
  |     payload CRC, block and outer breaks, trailing data; each payload
  |     chunk fed to the deferred verifiers, or, for an accepted payload,
  |     through the decrypt stage to its verifiers and the trailer) and
  |     drains it through one Store::save; as the stream's Final
  |     arrives the decorator settles the tail, the deferred payload-BIB
  |     verdicts, and an accepted payload's tag and BIB verdicts, before
  |     yielding it
  |     failing pull --> nothing saved (truncation / over-cap: Refused;
  |                      invalid content, failed tag or BIB: reported drop)
  |
  |-- Settle: ValidatingReceiver::finish() — the categorised verdict
  |
  |-- insert_metadata: the one metadata write, at Dispatching
  |     (the authoritative duplicate check — a duplicate deletes its save)
  |
  '-- execute the admission checks' routing decision, decided again if
        the table changed (the admin-endpoint and fragment arms queue for
        the pool)
```

The admission decisions — the Ingress chain, then the routing lookup — settle before a payload byte spools. This ordering is load-bearing, not incidental: a verdict can reject the bundle before any payload is drained, and it is the seat where a Classifier-set storage QoS will shape the save once the policy tranche gives classes one; and the route lookup needs only headers + metadata, so running it in the admission checks costs the payload nothing while letting an explicit Drop route reject with zero spool I/O.

A structural failure in the streamed bytes (payload CRC, block or outer break, trailing data) fails the pull that carries it, so nothing is saved; a payload-BIB or AES-GCM tag failure can only settle once the whole payload has streamed past, so the decorator settles it as the stream's `Final` arrives and fails that pull: the drain never yields the bundle's end, and the store commits nothing. The payload's bytes have still been spooled, so this wastes some I/O, but it is necessary: the BPA has accepted custody from the CLA once the bundle passes the admission checks, so the drain runs to its verdict. A post-admission drop is a decision about a bundle the BPA already owns.

## 6. Egress: Storage to CLA

### 6.1. Egress Byte Processing

A BPA is a router and does not manipulate bundle payloads: where payload inspection or rewriting is needed, a separate CLA or Service (e.g. BIBE) is the pattern, taking the bundle off the hot path rather than adding mangle functionality to it. No registered code touches the byte stream. Egress processes bytes at two fixed points:

- **Header edits** — the per-hop blocks, a Rewriter's extension-block edits, and any BIB or BCB this node adds over a header target — are applied by the Editor to the resident header region before the stream starts. Header blocks are small and held in full.
- **Cryptographic functions** — BPSec integrity and confidentiality over the payload, and payload decryption where this node is the security acceptor (§5.5) — are hard-coded and keyed through the `KeyProvider`. They process the payload incrementally as it streams (§6.1.1).

The egress executor spawns `load()`, emits the edited header region, then streams the stored payload through any cryptographic stage into `Cla::write()`'s channel (§6.2). Without a payload cryptographic stage the payload bytes pass through unchanged, never buffered whole.

#### 6.1.1. Cryptographic Stages

The cryptographic stages compose by encapsulation over the outgoing stream — the edited header region, then the stored payload:

```
Confidentiality stage
  └─ Integrity stage
       └─ (edited header region, then stored payload bytes)
```

Each stage has full structural knowledge before the first byte moves — the `Bundle` index and the resident header region:

- The **Editor** applies the header edits to the resident header region, yielding the updated `Bundle` index.
- The **integrity stage** computes header-target BIBs on the resident header region and inserts them through the Editor. For a payload target it captures the IPPT fields from the primary block and computes the HMAC incrementally as the payload streams past; §6.1.2 covers where that BIB lands.
- The **confidentiality stage** works the same way — AAD from the primary block, header targets encrypted in the resident region, the payload encrypted as it streams (Phase D) — and inserts its BCB.

`Signer` and `Encryptor` stay as bpv7's public whole-bundle utilities — for the `bundle` tool, tests, and any caller holding a bundle in memory. The egress stages reuse them where the targets are resident (header targets) and drive the same incremental primitives (§6.1.3) for the streamed payload, which the whole-bundle utilities do not cover. The Editor likewise remains a general-purpose library component.

The executor touches only the outermost stage: stored bytes in, CLA-ready bytes out. How the stages nest is invisible to it.

#### 6.1.2. Streaming Payload Crypto

Header-target crypto (BIB/BCB on extension blocks) is applied to the resident header region — header blocks are small and held in full.

Payload-target crypto has a **wire-format ordering constraint**: the BIB/BCB is an extension block that must appear before the payload block (RFC 9171 requires payload last), but its content (the HMAC digest or authentication tag) can only be computed after reading the entire payload. This is inherent to BPv7.

**Payload BIB (HMAC) — two-pass at egress.** If outbound BPSec adds a payload BIB at egress, the executor must read the stored bundle twice:

1. *First pass*: stream the payload through the integrity stage to compute the HMAC incrementally (`mac.update()` is push-ready); nothing is emitted.
2. *Second pass*: with the HMAC in hand, the executor emits the header region with the BIB (carrying the HMAC value) inserted, then passes the payload through to the CLA.

For local disk / NOR flash, the second read is essentially free (OS page cache). For S3, it is a second full GET — but this case is narrow (security gateway adding payload BIB at egress).

Computing the HMAC at ingress instead, while the payload streams into the spool, is not done: a security source applies its operations at egress (§5.5), and the stored bundle is never rewritten (§5.6).

**Payload BCB (AES-GCM)** has the same ordering constraint but is deferred to Phase D (security gateway). Decrypting a payload BCB, at its acceptor's ingress drain or in a gateway's forward attempt (§5.5), has no such constraint — removing the BCB is decided before the payload streams — but the tag verifies only at the end, so the stage withholds the stream's end until it does. AES-GCM requires a streaming wrapper built on the low-level `aes` + `ghash` crates (§7.3).

#### 6.1.3. BPSec Low-Level API Surface

The BPSec crypto primitives are reusable building blocks for the BPSec machinery. They remain a low-level library, currently in `bpv7/src/bpsec/` (moving to `hardy-bundle` if and when that crate split lands — see §9.1):

**IPPT/AAD construction** — the core of both signing and encryption. Constructs the integrity or authentication input from scope flags, primary block bytes, and target/security block header fields. The construction is a sequence of incremental updates:

```
scope_flags → [primary block bytes] → [target header fields]
  → [security header fields] → target payload bytes
```

Each step is a `mac.update()` or AAD accumulation call. The stage provides these pieces as the bytes stream past — primary block captured early, target block header fields from the `Bundle` index, payload bytes streamed incrementally.

**Crypto operations:**

- `bib_hmac_sha2` — HMAC computation. Already incremental (`hmac` crate's `mac.update()`). Push-ready for the streamed stages.
- `bcb_aes_gcm` — AES-GCM encryption/decryption. Currently requires contiguous buffer (`aes-gcm` crate). Streaming wrapper deferred to Phase D.

**Key management** — `KeySource` trait, `Key` struct, AES key wrapping. Already clean and filter-agnostic.

**Operation result types** — `Parameters`, `Results`, `OperationSet`. These are the CBOR serialization format for BIB/BCB block payloads. The machinery uses them to encode the BIB/BCB data that the Editor inserts.

**Whole-bundle utilities** — `Signer` (add a BIB) and `Encryptor` (add a BCB), built on the primitives above (§6.1.1).

### 6.2. CLA Egress: Cla::forward and Cla::write

> **Landed state.** There is no buffered/streamed pair: `Cla::forward` is the one, streamed-only method (keeping `forward`'s `bundle_id` correlation parameter, which the sketch predates), and the buffering adapter the sketch describes is the public helper `stream::buffer_stream` — it buffers the stream via `concat_stream`, enforces `total_len` exactly (with a `usize` pre-flight for 32-bit targets), and maps truncation to `StreamCancelled`, overrun to `PayloadTooLarge`, and short delivery to `PayloadUnderrun`. CLAs that need a contiguous bundle call it explicitly (marked `INTERIM BUFFERING` at each site). The dispatcher forwards the egress rebuild through `Cla::forward` as segments (`rebuilt_headers::RebuiltHeaders` over `dispatcher::output::LoadedBundle`: the rebuilt header region, then the stored payload block streaming on from `Store::load`), with the plan-derived `total_len` below: the rebuilt header region's length plus the stored bundle's from its payload block on. The egress cryptographic stages and the streamed storage `load` remain pending.

Original sketch — a buffered `Cla::forward(Bytes)` for CLAs that expect a complete bundle in memory, beside a streaming variant that takes a `Receiver<Segment>` from which the CLA pulls chunks, mirroring the §5.1.3 sketch:

```rust
trait Cla {
    // Existing — full bundle in memory
    async fn forward(
        &self, queue: Option<u32>,
        cla_addr: &ClaAddress,
        data: Bytes,
    ) -> Result<ForwardBundleResult>;

    // New — streaming forward. BPA passes a Receiver<Segment>;
    // CLA pulls Segment::Next(bytes) until Segment::Final (transfer
    // complete, finalise on the wire) or Err(Disconnected) (BPA
    // aborted, tear down any in-flight transfer without delivering
    // a partial bundle).
    async fn write(
        &self, queue: Option<u32>,
        cla_addr: &ClaAddress,
        stream: &dyn Receiver<Segment>,
        total_len: u64,
    ) -> Result<ForwardBundleResult>;
}
```

CLAs that support streaming implement `write()` directly and `forward()` via a small adapter that wraps the input `Bytes` as a single-`Final(bytes)` `Receiver<Segment>`. For non-streaming CLAs, the BPA wraps them in an adapter that collects `Segment::Next` items into a contiguous `Bytes`, appends the `Segment::Final` bytes, then calls `forward()` (or discards the buffer on `Err(Disconnected)`).

Internally, the BPA always uses `write()`. The egress executor reads sequentially from storage, emits the edited header region, streams the payload through any cryptographic stages, and feeds the result into the channel backing the CLA's `Receiver`. For streaming CLAs, bytes flow directly to the wire; for adapted non-streaming CLAs, bytes are collected and forwarded as a single `Bytes` once the stream closes.

`total_len` can be computed from the plan (original bundle size adjusted for block additions/removals). Needed by CLAs that must frame the transfer (e.g., TCPCLv4 XFER_SEGMENT length).

### 6.3. The Common Forward Path

For the hot forward path (no BPSec added at this node, no egress filter edits), no cryptographic stage runs. The per-attempt header rewrite pulls the stored bundle until its header region is resident, and the attempt's one editor writes the per-hop blocks over the record's block index, from the extension values cached at ingress (§9.3 — the Bundle does not carry decoded extension-block fields). The rebuild reaches the CLA as segments:

1. The rebuilt header region, as one segment: the primary block, the updated previous_node (~30B), hop_count (~15B) and bundle_age (~15B) blocks as new bytes, and the remaining extension blocks unchanged
2. The stored payload block, passed through unchanged: the resident part as a slice, then the rest of the load stream

No crypto. No random access. Sequential read from storage to the CLA. Peak memory: the resident header region plus the read buffer.

### 6.4. Read-Only Storage on the Forward Path

The egress output goes directly to the CLA — it is never written back to storage. The original bundle data remains untouched until `delete()`.

This means:

- **Header segment growth is not a problem.** The Editor may add blocks, the integrity stage may insert BIBs — but the output streams to the CLA, not back to storage.
- **No rewrite of the stored copy.** Stored bytes are never rewritten (§5.6): the forward path is read-once, stream to the CLA, delete.

### 6.5. Failure Handling

If CLA transmission fails, `Cla::write()` returns `Err`; the BPA cancels the producer task feeding its `Receiver`. The original bundle data is still on disk. The bundle stays in its queue for retry. The next attempt re-applies the egress edits and cryptographic stages from scratch over a fresh channel.

### 6.6. Delivery: Storage to Service

Delivery follows the forward path's shape (§6.3). It claims the bundle, opens it with `Store::load` and holds it until its header region and any declared Deliver peek are resident (`dispatcher::output::pull_headers`). One editor over the record's block index serves the Deliver Rewriters, and the Deliver Verifiers read that editor as the Rewriters left it. A raw service receives the rebuilt header region, or the stored bundle when nothing edited, with the payload streaming on from the load; an Application receives its payload's data as it streams (`dispatcher::output::PayloadReceiver`), and the load is never read past the data's end. Delivery makes no per-hop writes and does no keyed work: the destination accepted every operation at ingress (§5.5), so the stored payload is plaintext, and a record still under a BCB is dropped as Block unsupported. A service that declares lanes (`lanes::Lanes`) takes up to that many deliveries at once, bounded by the `delivery-lane-cap` setting; a serial one takes them in queue order.

## 7. Bundle Struct Reference

### 7.1. Bundle and BundleMetadata

The `Bundle` struct (introduced in §2.3) carries a decoded `PrimaryBlock` alongside the extension-block index:

```rust
pub struct Bundle {
    pub primary: PrimaryBlock,
    pub blocks: HashMap<u64, Block>,
}

pub struct PrimaryBlock {
    pub flags: bundle::Flags,
    pub id: bundle::Id,            // source EID + creation timestamp + fragment info
    pub crc_type: crc::CrcType,
    pub destination: eid::Eid,
    pub report_to: eid::Eid,
    pub lifetime: core::time::Duration,
}
```

Each extension `Block` records structural metadata only: byte extent in the wire data (`Range<u64>`), block type, flags, CRC type, BPSec coverage state (BIB / BCB references), and data range within the block extent. `u64` (rather than `usize`) is used so offsets remain valid on 32-bit targets where bundle storage may exceed `usize::MAX`. There is no `dyn Bundle` trait: the concrete `Bundle` index is the one structural representation — what the parser produces, and what the `Editor` and `ExtensionEditor` take and return. Payload access is abstracted separately, by bpv7's `Reader` trait (a block's header and its payload `Availability`, by block number). Its implementations differ only in where the payload bytes come from: `PlainReader` (the raw wire body of an in-memory bundle), `bpsec::DecryptingReader` (BCB targets decrypted on demand), and the internal overlays of the editor and the BPSec checks (staged rewrites, in-progress decryptions). A block outside the resident bytes reads as `Availability::NotResident` — the headers-only, streaming case.

`BundleMetadata` is the BPA's pipeline-state structure, separate from `Bundle`. It carries the metadata partition of `filter_subsystem_design.md`: provenance / wire cache / classification / infrastructure groups with per-group visibility (`WritableMetadata` and `flow_label` are gone — classification replaced them). `status` is a field of the BPA's bundle record outside the metadata (queue assignment, interim shape), and the resolved next hop rides the `ForwardPending` queue-assignment record. Decoded primary-block fields are read from `Bundle::primary`, never duplicated in metadata.

Clean separation: `bpv7` owns wire-format structure plus the authoritative decoded primary block; `bpa` owns pipeline state and operational semantics.

### 7.2. Parser Output

The parser returns the concrete `Bundle` (decoded `PrimaryBlock` plus extension-block index) along with the pre-parsed BIB and BCB `OperationSet` maps. It validates CBOR structure, decodes the primary block in full, records extension-block extents, and rejects non-canonical encoding as a hard error (`Error::NotCanonical`; see §5.2.2). It does not decode extension-block content beyond what is needed for structural validation. The `RewrittenBundle` enum is eliminated, as is the broader `Checked`/`Rewritten`/`Parsed` taxonomy — see §9.3 for the full collapse of parse modes into streaming primitives + a single in-memory sugar function.

### 7.3. Incremental Crypto Readiness

| Component | Crate | Already Incremental | Streaming Difficulty |
|-----------|-------|--------------------|----|
| CRC-16/32 | `crc` v3 | Yes (`digest.update()`) | **Low** — calling convention change |
| BIB HMAC-SHA2 | `hmac` v0.13 | Yes (`mac.update()`) | **Low** — initialise with headers, push payload |
| BCB AES-GCM | `aes-gcm` v0.11 | No (contiguous only) | **High** — need streaming wrapper or crate swap |

AES-GCM is AES-CTR + GHASH, both inherently streamable. A streaming wrapper built on the low-level `aes` + `ghash` crates is feasible but deferred to the security gateway phase. The confidentiality stage processes payload bytes incrementally as they flow from storage to the CLA, so the wrapper slots in without changing the executor.

## 8. Storage Segmentation and Caching

### 8.1. Headers vs Payload

Bundle data is logically segmented:

- **Header segment**: primary block + all extension blocks (including BIB/BCB). Typically a few hundred bytes to a few KB. Always needed for block-level operations.
- **Payload segment**: payload block data. Variable size, potentially very large. Only needed for delivery, crypto target processing, or verbatim forwarding.

### 8.2. Cache Strategy

With sequential-only storage access, the cache simplifies back to what Hardy already has: an **LRU cache of small bundles**. No layout awareness, no header segment extraction, no split caching strategy.

| Bundle size | Cache strategy |
|------------|----------------|
| Small (< threshold) | LRU cache, take() on load (single refcount, `try_into_mut()`) |
| Large (> threshold) | Not cached; stream from backend on each access |

The cache is populated only on `store()` — never on `load()`. Load takes from the cache (single refcount for in-place mutation). This write-on-store, take-on-load model means the cache acts as a single-use buffer bridging the `store()` → `load()` handoff.

No header segment caching is needed — egress does not require random access to headers. The header region is resident and flows out first, captured as needed.

### 8.3. Backend Considerations

| Backend | Sequential I/O | Notes |
|---------|---------------|-------|
| Local disk | Natural (read/write syscalls) | Optimal for append + sequential scan |
| SSD | Natural | No seek penalty regardless |
| NOR flash (space) | Natural | Sequential read is the native primitive |
| S3 / object store | `PUT` / `GET` | Single request per operation, no range requests needed |

Every backend handles the trait natively without adaptation layers.

Backends differ in preferred **concurrency**, not just I/O pattern: S3 benefits from parallel streams, a single spinning disk wants few and sequential (N concurrent sequential streams degrade to seek thrash), and NOR flash is read-fast/write-slow. Concurrent stream count is therefore a scheduling input, not a backend-internal detail — the backend supplies **directional lane counts** (read lanes / write lanes, each `Option<NonZeroUsize>` with `None` = no preferred limit; in the policy doc's vocabulary a lane is one bounded-quantum service channel, and a resource's lane count is its honest parallelism) to the scheduling layer (`policy_subsystem_redesign.md`, the storage seat).

## 9. Crate Structure

### 9.1. Crate Responsibilities

**`hardy-async`** — channel primitives:

- `channel::Sender` / `channel::Receiver` (bounded channels)

The `Sender<T>` / `Receiver<T>` stream *traits* currently live in **`bpa::stream`**, with blanket impls on the `hardy_async::channel` endpoints in place of adapter types. Promoting the traits into `hardy-async` is a later option if a non-`bpa` consumer needs them; not done today.

**`bpv7`** — wire format, structural indexing, type definitions:

- CBOR encoding/decoding (`FromCbor`, `ToCbor`)
- Block structures, CRC, EID, bundle types (`Block`, `Flags`, `Id`)
- `Bundle` struct — concrete block index (`HashMap<u64, Block>`)
- Parser — wire bytes → `Bundle` index (strict canonical, §5.2.2); streaming `push`/`finish` + `PayloadTail`

**`hardy-bundle`** (optional split, deferred) — bundle manipulation and the cryptographic stages:

- `Editor` — plans against the `Bundle` index, edits the resident header region
- `Span` — internal to the Editor (not exposed)
- `Signer` / `Encryptor` — whole-bundle BIB/BCB utilities
- BPSec low-level crypto APIs (IPPT/AAD construction, HMAC, AES-GCM, key management, operation result types)

The Editor, `Signer`, `Encryptor` and crypto primitives are reusable library components; the BPSec egress stages in the `bpa` crate build on them.

Whether to split `hardy-bundle` from `bpv7` is deferred until the cryptographic stage interfaces stabilise. The Editor is tightly coupled to `bpv7` types; the split becomes a straightforward refactor once the boundary is clear.

**`bpa`** — infrastructure and execution:

- Egress executor — spawns `BundleStorage::load()`, emits the edited header region, streams the payload through any cryptographic stages, feeds `Cla::write()`'s `Receiver`
- Storage traits and backends (`store()` / `load()` / `delete()`)
- Cache (small bundle caching, take semantics)
- Dispatcher, routing, queues, reaper
- CLA/service registries; the streamed `Sink::dispatch()` / `Cla::forward()` surfaces
- `BundleMetadata` — BPA-internal state (provenance, wire cache, classification, infrastructure — the partition in `filter_subsystem_design.md`)
- Filter traits and frozen per-hook chains (`filter_subsystem_design.md` — no byte streams)
- BPSec egress machinery (integrity, confidentiality stages) — uses the Editor on the header region + crypto primitives to produce the cryptographic stages

### 9.2. Dependency Graph

```
hardy-async ← bpv7 ← [hardy-bundle] ← bpa
(Sender,    (wire    (Editor,         (filter chains,
 Receiver,    types,   crypto stages,  outbound BPSec,
 channels)     Bundle   BPSec crypto    BundleMetadata,
               index,   primitives)     egress executor,
               Parser)                  storage,
                                        cache,
                                        Sink::dispatch,
                                        Cla::forward)
                            ↑                ↑
                        Services          CLAs
                     (Builder, Editor) (transport only)
```

- `hardy-bundle` (if split) depends on `bpv7` for wire types and `hardy-async` for stream traits, not on `bpa`.
- **Services** depend on `hardy-bundle` (Builder, Editor, types) and `bpa` (Service trait).
- **CLAs** depend on `bpa` (Cla trait, Sink) and `hardy-async` (Receiver for byte streaming) but not on `hardy-bundle` — they are pure transport, delivering wire bytes to the BPA.
- **BPSec machinery** (in `bpa`) uses `hardy-bundle` for the Editor and crypto primitives — built-in pipeline implementations, not separate public APIs.

### 9.3. Library/Application Responsibility Split

The crate boundary follows a single principle: **`bpv7` owns wire-format truth; `bpa` owns operational meaning.** `bpv7` exposes the smallest set of building blocks that lets every consumer assemble what it needs. Consumer-specific helpers — anything that bakes in *how* a particular caller will interpret, route, or report on wire data — live at the call site, not in the library.

**Concrete consequences:**

- **Whether a parse failure is reported is the BPA's decision.** The streaming parser does not try to recover information from a corrupted bundle: it hands back the primary block it parsed, with its CRC and flags checked (`BundleParser::primary`, and the primary block in `finish`'s error), and the BPA reports the failure only when a CRC protects that primary block (§5.2.2 explains why, and notes the planned quarantine-EID encapsulation capability for post-mortem). Status reports otherwise cover bundles whose parse succeeded but were rejected by a filter, policy, or egress failure; in those cases the `PrimaryBlock` is known-valid and the BPA already has the source / report-to EIDs in hand. `bpv7` exposes no best-effort parse helper for corrupt-bundle recovery.

- **A reason code is decided where its meaning is.** The reason a `bpv7` error carries is wire-format truth — RFC 9171 §5.6 Steps 3 and 4 and RFC 9172 §7.1 fix it — so `bpv7` maps it (`ReasonCode: From<&Error>`). The reason for a filter or policy outcome is a policy decision about how to interpret a rejection for reporting purposes, so it lives at the BPA call site. The `status_report::ReasonCode` enum itself is `bpv7`'s, part of the wire format for status report payloads.

- **Decoded extension-block fields live outside `Bundle`.** `Bundle` carries the decoded `PrimaryBlock` plus the structural index of extension blocks only (§7.1). The parse decodes the `PreviousNode` / `BundleAge` / `HopCount` blocks no BCB covers into `Parsed::per_hop`, beside the `Bundle`, and ingress decodes those it decrypts; it records them in `BundleMetadata` (the filter redesign's wire-cache group). Anything else is decoded on demand from the block's byte extent. Adding a new extension block type is not a `bpv7` change.

- **There is no parse-mode taxonomy.** Mode variants (canonicalise? drop unsupported blocks? validate BPSec?) would encode dispatcher decisions as parser variants; those decisions belong to pipeline configuration. `bpv7`'s in-memory parse surface is a single sugar function over the streaming primitives, returning the structural `Parsed` for tools, tests, and builder round-trips; production callers compose the primitives (`bpa::bundle::parse`).

- **Reusable pipeline policy lives in `bpa`, not `bpv7`.** The per-hop mutations (hop count, bundle age, previous-node) and validity checks are `bpa` pipeline code against `bpv7`'s lean `Bundle` index. They depend on `bpv7` for wire-format primitives but are not themselves `bpv7` types — which keeps `bpv7` consumable by non-Hardy callers (CLA debug tools, external utilities) without dragging dispatcher policy along.

**The acceptance test** for whether something belongs in `bpv7` or `bpa`: *if BPA needs to query, route, or report by it, it's operational meaning and lives in `bpa`; if it's purely structural (byte extents, CBOR shapes, RFC-defined field decodings), it lives in `bpv7`.* An error's reason code passes it, being RFC-defined, so `bpv7` maps it; the reason for a policy outcome fails it, being BPA's specific need, and stays in `bpa`.

**`bpv7`'s public parse surface** after the refactor is roughly:

```rust
// Streaming primitives (hot path; BPA + tests)
pub use parse::{BundleParser, ParserProgress, Parsed};

// One-shot sugar over the streaming primitives (tools, tests, round-trips)
pub fn parse(data: Bytes) -> Result<Parsed, Error>;   // bpv7::parse::parse
```

Two entry points, each with a one-sentence purpose. `Parsed` is structural (decoded `PrimaryBlock` + extension-block index + decoded BPSec OperationSets), plus the decoded per-hop blocks no BCB covers (`Parsed::per_hop`), which the BPA records with those it decrypts in the wire-cache group of `BundleMetadata` (§2.3). The filter implementations, the reasons for policy outcomes, and the operational policy that wraps these primitives all live in `bpa`.

## 10. Implementation Phasing

> **Landed state (2026-08).** The pull-side foundations and the streamed entry points, with the service twin, are landed — now as the streamed-only `Sink::dispatch` and `ServiceSink::send` after the buffered/streamed pairs collapsed — with the interim whole-buffer accumulation in `bpa::stream::concat_stream` (and the exact-`total_len` `stream::buffer_stream` over it) standing in until Phase A's storage streaming.

Landed work is recorded in the implementation-status block at the top; the phases below cover what remains, in dependency order. The filter subsystem is deliberately absent: filters receive no byte streams (§5.3), so that work proceeds independently (`refactor_plan.md`).

### Phase A: Streaming Storage Write

1. Add the streaming write to `BundleStorage` (§3.1 `store(&dyn Receiver<Segment>)`) across `bundle_mem`, `localdisk`, and `s3`, plus the `CachedBundleStorage` decorator
2. Swap `Store::save`'s RAM accumulator for the backend's streamed write — the one interface left to change (status block)
3. Recovery cleanup for uncommitted spool temp files

Result: the payload-never-in-RAM property (§2.5) on ingress.

### Phase B: Streaming Egress

1. Replace `BundleStorage::load -> Result<Option<Bytes>>` with the streaming `load(&str) -> Result<Option<Box<dyn Receiver<Segment>>>>` across backends, behind `Store::load`: the per-attempt header rewrite already pulls only its header region and streams the rest
2. Retire the `INTERIM BUFFERING` sites: CLAs consume `Cla::forward`'s stream segment-at-a-time rather than calling `stream::buffer_stream` (§6.2)
3. BPSec egress stages (integrity; confidentiality for header targets) as the hard-coded cryptographic stages, keyed through the `KeyProvider` (§6.1.1), reusing `Signer` / `Encryptor` for resident header targets

### Phase C: Tee'd Ingress — dropped

The ingress/originate tee (streaming to the CLA from ingress data before spool commit) was implemented, then removed: the filters decide the bundle's storage priority and behaviour as it is saved, so the drain cannot run in parallel with them — it strictly follows the chain and the route lookup (§5.7). Phase D keeps its letter.

### Phase D: Security Gateway

1. Streaming AES-GCM wrapper for payload BCB (§7.3)
2. Streamed payload decrypt at egress where a security gateway's policy decides per attempt, the stream's end withheld until the tag verifies (§5.5); acceptance at ingress is built, at the ingress drain, for the destination and for a payload a Classifier announces

### Queue integration

Wiring Ingest and ClaSend into the queue model (class-driven FlowControllers) belongs to the queue/policy tranche — see `policy_subsystem_redesign.md`. Two couplings created by this design land there rather than here. **Storage bandwidth becomes a scheduled resource**: once `store()`/`load()` stream (Phases A/B), ingress spooling, egress streaming, and reassembly contend for disk bandwidth — egress drain rate becomes min(link rate, storage read rate) — and the split, most acutely receive-versus-transmit during a bidirectional contact, is a discipline decision, not an accident of task scheduling (the policy doc's "second link" section; the admission checks' ability to decline the payload drain, pushing queueing back into link-layer flow control, is one of that discipline's levers). **The log-jam invariant**: a small high-priority bundle must never wait behind a giant low-priority one, so every shared resource serves at bounded quantum — chunks for byte resources, items for count resources. The per-call channels of §5.1.1 and the sequential spool are what make chunk-quantum service *possible*; the policy tranche's disciplines (and, where a convergence layer cannot interleave an in-flight transfer, per-peer lanes via the `queue` parameter — the lane index, in the policy doc's queue/lane vocabulary) are what make it *hold* end to end.

## 11. Type Safety and Bundle Ownership

RAII falls out naturally from `closeable::Sender<Segment>` (§3.2): an uncommitted spool write is aborted by dropping the producer without first sending `Segment::Final`, and the spool task discards the temp file on `Err(Disconnected)`. No dedicated guard type is needed — the Sender carries the contract, and Drop carries the abort path.

For bundle data and metadata themselves, RAII does not apply: both live in storage backends, the pipeline passes keys (not handles), and `Drop` is synchronous while storage operations are async. An orphaned bundle is bounded by its lifetime field; the reaper expires it, recovery reconciles it.

Typestate within processing blocks (ensuring a bundle passes through required stages before enqueue) is valid in the durable queue model but deferred — each processing block is compact and the machinery cost exceeds the safety benefit at the current codebase size.

## 12. What This Does Not Change

- **MetadataStorage** — bundle identity, status, queue assignment, polling, recovery all remain as-is. The existing `Sender<Bundle>` surface for poll methods is unchanged.
- **BPSec header crypto primitives** — unchanged; BIB/BCB on extension blocks are now driven by the cryptographic stages.
- **Dispatch, FlowController, Deliver, Admin, Reassemble** — these processing blocks work on `BundleMetadata`, not raw bytes.
- **Recovery protocol** — three-phase recovery continues; in-flight spool task temp files (no metadata reference) are cleaned up on startup.
- **Reaper** — operates on expiry indexes in `MetadataStorage`, deleting from `BundleStorage` as ground truth.
- **Bundle data cache** — remains an LRU cache of small bundles (`CachedBundleStorage`); no header-segment caching (§8.2).
