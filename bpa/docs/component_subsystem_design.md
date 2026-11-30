# Component Subsystem Design (DRAFT / RFC)

> **Status: draft for review.** How the BPA builds, owns, runs and tears down the components an embedder attaches: convergence layer adapters, applications and services, and routing agents. The subsystem itself is implemented — factories, contexts, negotiated terms, the single registration trait and the `on_register`/`on_unregister` hooks are all in the crate. Four of the renames the Migration section proposes are not: the component collections are still `ClaRegistry`, `ServiceRegistry` and `AgentRegistry` rather than `Table`, their record types are `Registration` and `Slot` rather than `Record`, their methods are still `register`/`unregister` rather than `attach`/`detach`, and `Sink::dispatch` and `ClaInit::max_bundle_size` keep their names. The document is written in the proposed vocabulary throughout so it stays internally consistent; the remaining work is sequenced as the component subsystem tranche in [`refactor_plan.md`](refactor_plan.md). Once those names settle, this folds into [`design.md`](design.md) and [`routing_subsystem_design.md`](routing_subsystem_design.md), and the draft retires.

## Design Goals

### Hardy is a framework

Hardy is a library before it is a server, and everything that touches the outside world arrives as a component: a CLA that owns a transport, a service that consumes bundles, a routing agent that installs routes. `bpa-server` is merely the embedder that wires the in-tree components together, and closed-source extensions attach to the unmodified `hardy-bpa` crate through the same public traits.

The governing decision is that **the BPA builds those components itself**. The embedder supplies a name and a factory; the BPA negotiates terms with that factory, constructs the component, owns it, starts it, and stops it. This is inversion of control in its ordinary sense, and the rest of this document follows from it.

Four consequences fall straight out.

A component can be given everything it needs *at construction*, because the BPA is the one calling the constructor. Nothing arrives late, so nothing has to be modelled as absent.

The BPA owns the component outright. There is no shared custody, no question of the embedder starting or stopping something behind the BPA's back, and no defensive checks against it.

There is no act of *registration* performed by an outsider at build time. The embedder states intent; the BPA does the work. The structures that hold components are therefore not registries, and the vocabulary is corrected to match.

The framework can extend what it gives a component without the embedder's cooperation, provided that what it gives is one extensible value rather than a parameter list.

### Properties the subsystem must have

**Attachment is a negotiation, not a declaration.** A component has properties it needs — a CLA's maximum bundle size, its lane count — and the BPA has limits of its own. Neither side can state the outcome alone. The component must be able to ask, the BPA must be able to settle the two against each other, and the component must be told what it got.

**One bounded subsystem per component kind.** Everything about CLAs lives in `cla`, everything about services in `service`, everything about routing agents in `routing`: the public trait, the factory, the sink, the context, the record, the table, the error type. Nothing else in the crate reaches past that boundary, and the subsystem exposes one way in.

**One lifecycle for all three kinds, with as little friction as the job allows.** A CLA, a service and a routing agent differ entirely in what they do and not at all in how they are brought up and torn down. An implementor should have to write a constructor and the methods that carry traffic — nothing else — and a component with no start-up work should write no lifecycle code at all.

**Build-time and runtime attachment are one code path.** Components known when the BPA is assembled are attached on the builder; components that appear later — a CLA dialling in over gRPC, a service an application opens on demand — attach at runtime. Same operation, different ergonomics; they must not become two implementations that can disagree.

**One owner per fact, and no cycles.** A cycle of reference-counted pointers leaks, and a back-reference from a shared structure into a per-component one turns teardown into a search problem. The crate has both today, and they are in the baseline below.

**Teardown is total and race-free.** Everything a component published goes when it goes, and nothing published concurrently with the teardown survives it. The failure mode is not a crash but a silent leak: a route that outlives its CLA is a black hole that swallows bundles.

**Local and remote attachment are the same API.** `hardy-proto`'s `RemoteBpa` presents a BPA across a gRPC connection, and a component must not know which it attached to. This constrains the runtime trait to stay dyn-compatible.

## The Component Baseline

The properties above are the philosophy. This is the philosophy made checkable: nine invariants every component and every subsystem must satisfy, each one naming the smell it outlaws and where `bpa` breaks it today. A change that leaves a cell in the right-hand column non-empty is not finished.

| # | Invariant | What it outlaws | Where `bpa` breaks it today |
|---|---|---|---|
| 1 | The framework constructs the component; the embedder only declares it | An embedder wiring two halves together | `register_cla(name, Arc<dyn Cla>, …)` takes a built component |
| 2 | A component is fully formed the instant it exists | `Once`/`Option` fields filled in later, and the `.expect()` that follows | 7 production `Once<Sink>` cells, `tcpclv4::Inner`, `bibe::cla::Inner` |
| 3 | No subsystem depends on a subsystem that depends on it | Reference cycles, late binding to break them | **Three cycles, one per subsystem** — see below |
| 4 | One owner per fact | Back-references and shadow copies | `Rib::agents` |
| 5 | No state exists only between two calls | Parking queues, `*Pending*` types | `PendingCla`, `ClaRegistry::pending`, three builders |
| 6 | No lock is held across an `await` | Spin locks parked on a worker thread | 22 `spin::Mutex` sites — invariant currently unstated |
| 7 | Errors are small enough to return by value | A lint silenced until it reads as policy | 13 × `clippy::result_large_err`, of two unrelated kinds |
| 8 | Liveness is never expressed by keeping a value alive | `Drop` as a lifecycle event | 3 × `impl Drop for Sink`, one of which spawns a task |
| 9 | Every production panic is a proven impossibility, and the proof is written next to it | `expect` standing in for a type | `ClaRegistry::start`'s drain, whose own comment says the failure is impossible |

Argument bundling is not on this list. Collapsing `forward`'s five parameters into a `Transfer` is worth doing and says nothing about how components are owned, built or torn down — it is ergonomics, not a baseline invariant, and it ships separately.

Rows 1, 2, 4, 5, 8 and 9 are what the rest of this document is about. Three are not, and they need stating.

**Row 3 was three cycles, and they leaked.** `builder.rs` admitted one of them:

> `// TODO: Dispatcher and ClaRegistry still reference each other: the registry holds the dispatcher, and the dispatcher late-binds the registry through its Once cell`

That TODO understates it. The dispatcher/`ClaRegistry` pair was real — the dispatcher holds `Once<Arc<ClaRegistry>>` so dispatch can call `cla_registry.forward(…)`, and each CLA's sink held `Arc<Dispatcher>` so reception could reach ingress. But each subsystem also closed a cycle entirely within itself, because a sink held a strong reference to the very structure that owns the component holding the sink: `ClaRegistry → Arc<Cla> → Arc<dyn cla::Cla> → Sink → Arc<ClaRegistry>`, and the same shape through `ServiceRegistry` and through `Rib`. Dropping a `Bpa` freed none of them — the cycles kept every registry, every record and every component alive for the life of the process. Cutting the dispatcher's edge alone would have fixed none of the three.

The cut is the sinks' back-edges, and it is not a trade-off. `Bpa` owns the dispatcher, both registries and the RIB directly, for the whole life of the BPA, so a strong edge from a sink adds no reachability at all; it only closes the cycle. Every one of them is now `Weak`, and a failed upgrade is the condition the sink traits already name — `Error::Disconnected`. The late-binding `Once` survives the cut, because it was never the cycle: it is construction *order*, and construction injection is what removes it.

**Row 6 is unstated, which is how it will eventually be broken.** `spin::Mutex` is correct for the short, uncontended critical sections the tables and the RIB use, and wrong the moment one is held across an `await` — a spin lock cannot yield, so the executor parks a worker thread burning CPU until the future it is waiting on is polled by a thread that may never get a slot. `attach` being fully synchronous is what makes the table's use of one safe, and `detach` not being synchronous is why its lock must be released before `on_unregister` is awaited. That is a load-bearing property of this design and it currently exists only as a habit.

**Row 7 is a lint that stopped being read**, but not for the reason the count suggests. Thirteen silencings of `clippy::result_large_err` in one crate look like a policy nobody decided on; reading them, they are two unrelated things.

Seven are `Err` used as a hand-back channel — `Peer::forward` and `Service::deliver` return `Result<(), Bundle>`, and `channel::SendError` carries the bundle the same way `tokio::sync::mpsc::error::SendError` does. The `Err` is 624 bytes because a `Bundle` is 624 bytes, and boxing it would allocate on a flow-control path to satisfy a lint about error size on a value that is not an error. Each of these already carried its reasoning in a comment above the attribute, so the decision was made; what was missing was any way for the compiler to retire it. They become `#[expect(…, reason = "…")]`, which fails the build if the lint stops firing.

The other six are a genuinely fat error variant: the arrival path's `Invalid` carries an inline `Bpv7Bundle` alongside its reason, and `Box`ing that payload is the right fix. It is not this change's to make — `bundle/parse.rs` is deleted wholesale by the delivery streaming leg, which re-lands the same shape (and one more instance of it) in `bundle/arrival/`. The fix belongs to whatever that file becomes.

## Subsystem Boundaries

Each component kind is one self-contained subsystem with the same parts and no others:

| Part | `cla` | `service` (application) | `service` (whole bundle) | `routing` |
|---|---|---|---|---|
| Component trait | `Cla` | `Application` | `Service` | `Agent` |
| Factory trait | `Factory` | `ApplicationFactory` | `ServiceFactory` | `Factory` |
| Negotiation | `ClaInit` → `Terms` | endpoint | endpoint | — |
| Context | `Context` | `ApplicationContext` | `ServiceContext` | `Context` |
| Sink trait | `Sink` | `ApplicationSink` | `ServiceSink` | `Sink` |
| Runtime door | `register_cla` | `register_application` | `register_service` | `register_routing_agent` |
| Record | `Record` | ← `service::Record` → | | `Record` |
| Table | `Table` | ← `service::Table` → | | `Table` |
| Error | `Error`, `Result` | ← `service::Error` → | | `Error`, `Result` |

Four public contracts, three subsystems. `cla` and `routing` hold one of every role, so no name there carries a prefix and the module path is the only discriminator. `service` holds two of every role — an application door and a whole-bundle door — in the one module, so each role name carries the contract it serves; the two share the subsystem's table, record and error because they are one subsystem with two front doors, not two subsystems. See [Services and applications](#services-and-applications).

The four runtime doors are four methods on one trait rather than a trait apiece: see [One registration trait, and why the trait exists](#one-registration-trait-and-why-the-trait-exists).

The boundary is enforced by two rules.

**Only the table is reachable from outside the subsystem.** The record, the sink implementation and the context construction are `pub(crate)` at most, so the dispatcher, the RIB and the builder all go through `Table`, and the subsystem can change its internals without a crate-wide edit. The clearest violation today is `Rib`, which holds `agents: HashMap<String, Arc<dyn RoutingAgent>>` — a routing data structure owning another subsystem's components.

**The subsystem owns its whole teardown cascade.** Withdrawing a CLA's peers and their forwarding entries is `cla`'s business, not the dispatcher's; withdrawing an agent's routes is `routing::agent`'s. A caller asks the table to remove a component and is told whether it was there, and nothing more.

## Attachment Is a Negotiation

A CLA knows things the BPA does not. `Tcpclv4::cla_init` reports `max_bundle_size: Some(self.transfer_mru)` — the transfer MRU it advertises to peers in SESS_INIT (RFC 9174 §4.3), configured locally and enforced on every inbound transfer. The BPA has its own configured cap, enforced on ingress. Both are limits on *reception*, they are set by different people in different files, and the value that actually governs is the smaller of the two: neither side can name it alone.

The direction matters, and the declaration's own documentation is where it is carried: the value bounds *reception*, on both sides, and what governs is the smaller of the CLA's and the BPA's. The send-side limit is a different quantity — the *peer's* advertised MRU, genuinely negotiated per session — and it never leaves the CLA. Confusing the two is how someone comes to enforce the wrong one on `forward`.

So attachment runs in two phases:

```
component                               BPA
    |                                    |
    |  1. ClaInit  ───────────────────▶  |   what I need
    |                                    |   settle against my own limits
    |  ◀─────────────────  2. Context    |   the Sink, plus the Terms we agreed
    |                                    |
```

This is why the factory is a trait with two methods rather than a bare closure. The component's properties have to be readable *before* the component exists, because they are an input to the terms the component will be constructed against:

```rust
pub trait Factory: Send {
    /// The CLA's set-once declarations, read once, before construction.
    fn init(&self) -> ClaInit {
        ClaInit::default()
    }

    /// Build the component against the terms the BPA settled.
    ///
    /// Wiring only: no I/O, no spawned tasks, no use of `cx.sink`.
    /// Opening a listener belongs in `Cla::on_register`, which the BPA
    /// calls as soon as this returns.
    ///
    /// Returns `Err` if the settled terms are ones this CLA cannot work
    /// under — the component's half of the negotiation.
    fn build(self: Box<Self>, cx: Context) -> Result<Arc<dyn Cla>>;
}

/// What the component declares. Every field is a preference, not a
/// demand: `None` leaves the BPA's own value governing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClaInit {
    pub address_type: Option<AddressType>,
    pub lane_count: Option<NonZeroU32>,
    pub max_bundle_size: Option<NonZeroU64>,
}

/// What the BPA settled. Delivered in the `Context` and fixed thereafter.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Terms {
    pub lane_count: Option<NonZeroU32>,
    pub max_bundle_size: Option<NonZeroU64>,
}
```

The asymmetry between the two is deliberate, and it follows from who constructs which. `Context` is built by the BPA and only read downstream, so public fields plus `#[non_exhaustive]` is exactly right: a reader destructures nothing it did not ask for, and a new field is not a breaking change. `ClaInit` is built *downstream*, where `#[non_exhaustive]` would be actively hostile — it forbids both a struct literal and `..Default::default()` from another crate, leaving no way to set a field at all. So it is plain public fields over `Default`, and a CLA names the ones it cares about and spreads the rest: `ClaInit { address_type: Some(AddressType::Tcp), ..Default::default() }`. `Terms` is the BPA's answer in the same shape and reads the same way, which is what lets a CLA's own tests mint the terms they want to exercise instead of standing a BPA up to settle them. Both are `Copy`: they are a handful of `Option`s wide and are passed by value everywhere.

A component crate exposes its own factory, so the knowledge of what it needs stays with the component that needs it:

```rust
impl Tcpclv4 {
    pub fn factory(config: &Config) -> impl cla::Factory { … }
}
```

and a component with nothing to ask for uses the closure adapter, which is the shape `hyper::make_service_fn` and `tower::service_fn` established for exactly this:

```rust
cla::factory_fn(ClaInit::default(), |cx| Ok(Arc::new(Echo::new(cx))))
```

The adapter exists because the trait cannot be blanket-implemented for closures: that impl collides with any embedder's own `impl Factory`, and coherence has no way to rule the collision out. A function returning an opaque `impl Factory` has no such problem.

**Negotiation can fail, and either side can fail it.** Settling is a function from `(ClaInit, BPA configuration)` to `Terms`, and the BPA may reject a request outright. But the BPA settles against *its* limits; only the component knows its own, so `build` returns `Result` and the component gets the last word on terms it cannot work under.

Without that, the negotiation would be a request and a settlement: the component would see its `Terms` at the exact moment it had lost the ability to refuse them, and its only recourse would be to construct successfully and then fail in `on_register`. That does work — "I cannot run at all" is precisely what an `Err` from `on_register` means — but it reports a config error one phase late, after the component has been constructed and published. A fallible `build` costs nothing to add, because `attach` already returns `Result`: every way attachment can fail then lands in one place, before anything is visible.

Two things are deliberately *not* negotiated. Node ids are the BPA's own identities: a fact handed over, not a term agreed, so they sit on the `Context` rather than in `Terms`. They are handed over as `Arc<NodeIds>` — the live type the dispatcher already holds — rather than flattened into an `Arc<[NodeId]>`. Today the two are equivalent, because node ids are fixed at `BpaBuilder::node_ids` and never change. But a flattened snapshot in every component's constructor is the single hardest thing in this design to undo later, and work on dynamic reconfiguration is already in flight; passing the owning type costs nothing now and can grow behind its own API without touching a component signature.

The flow-control policy is not declared at all. It governs the BPA's own egress queue feeding this CLA, and which policy suits is a deployment question rather than a property of the transport, so the embedder sets it on the builder against the name the CLA will attach under — `BpaBuilder::egress_policy` — and it applies to a CLA that registers at runtime exactly as it does to a declared one. A name no policy mentions runs unshaped.

Only CLAs have negotiable properties today. A service's one settled value is its endpoint `Eid`, which needs no struct to carry it, and a routing agent has none; both gain a declarations type of their own if they ever acquire one, without disturbing anything else.

## The Workflow

A component takes one path from attachment to running, whichever door it came in by.

```
      BpaBuilder::cla(name, factory)       BpaRegistration::register_cla(name, factory)
                    |                                        |
                    |  (stored, inert)                       |
                    v                                        |
            BpaBuilder::build()                              |
                    |                                        |
                    +---------------> Table::attach <--------+
                                           |
                              1. reserve the name
                              2. factory.init()
                              3. settle it into Terms
                              4. mint the Context (sink, node ids, terms)
                              5. factory.build(cx)
                              6. fill the reserved slot with the Record
                                           |
                    +----------------------+--------------------+
                    |                                           |
         Bpa::start() drives                     on_register() runs
      on_register() for each record            before the call answers
```

`Table::attach` is the single place a component is ever built, and the component is never handed to the table — it is born inside it:

```rust
impl Table {
    pub fn attach(&self, name: &str, factory: Box<dyn Factory>) -> Result<Arc<dyn Cla>> {
        let mut map = self.map.lock();
        let slot = match map.entry(name.to_owned()) {
            Entry::Vacant(slot) => slot,
            Entry::Occupied(slot) => return Err(match slot.get().state {
                State::Attached => Error::DuplicateName(name.to_owned()),
                State::Detaching => Error::Unregistering(name.to_owned()),
            }),
        };

        let terms = self.settle(factory.init())?;
        let cx = Context {
            sink: Arc::new(Sink::new(Arc::downgrade(self), name.to_owned())),
            node_ids: self.node_ids.clone(),
            terms,
        };

        let cla = factory.build(cx)?;
        slot.insert(Record { cla: cla.clone(), terms, token: self.tasks.child_token(), state: State::Attached });
        Ok(cla)
    }
}
```

The order is forced, and it is why the builder cannot make this call itself. The factory needs a `Context`; the `Context` needs a sink; the sink is a `Weak<Table>` plus the key it was filed under. So the table must already exist and the key must already be reserved before the factory can run. A `build()` that called the factory would have to mint the sink, which means knowing the sink's internals and the table's key-reservation protocol — the subsystem's insides leaking into the builder, which is exactly what "only the table is reachable from outside the subsystem" forbids. It would also recreate the thing we deleted: a constructed component sitting outside the table, which is `PendingCla` in a new costume.

`service` is the one subsystem where that order does not hold. Its key is the endpoint, and an endpoint may be *allocated* by the BPA, so for a `None` service number the key is not known until `settle` has run. There the vacancy check moves after settlement: settle first, take the key from the `Terms`, then reserve. The two orders cannot be unified without pretending one subsystem works like the other, so `service::Table::attach` is written with settlement first, and `cla` and `routing` keep the order above, where the key is an input.

The vacant entry is a reservation, not a state. It is taken and filled inside one lock-held synchronous region with no await in it, so no other task can observe the gap — and a sync constructor cannot call its own sink, since every sink method is async. An intermediate that cannot be observed is an implementation detail of one atomic operation, not a state a reader has to learn. (This is also why the record type is `Record` and not `Entry`: `hash_map::Entry` is right here, in the same breath.)

`attach` hands the component back to the door that called it, and the door's last act is to drive its `on_register` before answering `Ok(())`; nothing else comes back out. The two doors differ in exactly one respect: when that whole sequence runs.

### Attaching

The key is always the first argument — the embedder owns the namespace and must be able to resolve a collision between two instances of the same component — and the factory carries everything else:

```rust
let bpa = Bpa::builder()
    .cla("tcp", Tcpclv4::factory(&config))
    .service(Some(service_id), Echo::factory())
    .routing_agent("tvr", Tvr::factory(&config))
    .build()
    .await?;
```

```rust
use hardy_bpa::bpa::BpaRegistration as _;

bpa.register_cla("tcp", Box::new(Tcpclv4::factory(config)?)).await?;
```

A CLA crate imports `BpaRegistration` for its methods and hands over a boxed factory. There is no second line: the peers this entity dials are the ones its configuration named, and it dials them in the `on_register` the registration drives, which is the one moment it is certainly built and certainly live.

A service's key is `Option<Service>`, where `None` asks the BPA to allocate one; the endpoint it settles on arrives in the context like any other agreed term. The dynamic-service case therefore stops being a special entry point.

Construction is synchronous and does nothing but wire the component to its context. It can fail, but only in one way: the component rejecting its terms. Anything that can *block* — binding a listener, dialling a peer, opening a file — belongs in `on_register`, which is async and must tolerate failure internally, because in a delay-tolerant network a link being down at boot is not a start-up error.

This is a contract on implementors, not just a convention, and it is what lets the two doors be one: whoever asks for the registration, the same call builds the component and hands it its registration hook, with nothing running in between. A constructor that spawned a task would be running before the BPA had said so, so `Factory::build`'s documentation says *wiring only* and means it.

### Constructing

`build()` constructs the plumbing in dependency order — store, RIB, peer table, dispatcher — then an empty table for each component kind. The components the embedder declared travel with the BPA as the factories they were declared with, and `Bpa::start` hands each to the table that will hold it once the store is quiescent.

The BPA that comes back is **inert**: no component exists yet, nothing has started, and no route reaches anything. This matters because a component live before the BPA is cannot be reasoned about — a CLA that opened its listener during `build()` could receive a bundle before the dispatcher existed. Separating *constructed* from *started* makes that window impossible rather than unlikely.

### The static path has no intermediate state

A build-time CLA exists in three shapes before it runs today: `ClaRegistryBuilder::clas`, then `ClaRegistry::pending` — a parking queue *inside the running registry* — and finally `ClaRegistry::clas`. `PendingCla` is a third spelling of data the builder already holds, and `ClaRegistry::start` drains the queue into the real map with the comment "the builder pre-checked duplicate names; a failure here is a bug, not a config error": an error path for something already proven impossible, which is a reliable sign that a state is being modelled that should not exist.

The queue exists because `on_register` *activates* the component — tcpclv4 opens its listeners inside it — so it cannot run during `build()`, and must wait until after storage recovery. There is no state between "not constructed" and "running", so one had to be improvised.

The new lifecycle does not need the state, because a declaration stays a factory until the moment it can run. The builder holds a list of them, the BPA carries that list as far as the start that can honour it, and the table itself is empty until a component registers:

```rust
pub struct BpaBuilder {
    clas: Vec<(String, Box<dyn cla::Factory>)>,
    …
}

// in Bpa::start(), once the store has recovered
for (name, factory) in declared.clas {
    if let Err(e) = self.clas.register(&name, factory).await {
        error!("Failed to register declared CLA {name}: {e}");
    }
}
```

`ClaRegistryBuilder`, `PendingCla`, the `pending` mutex and the unreachable error path all delete. A declared component is no different from one that registers while the BPA runs: a declaration settles when a component registers, not how, so the table has one door, and the id allocation, the name checks and the sink wiring exist once.

`attach` is not `insert`, and its partner is `detach`, not `remove`. `HashMap::insert` replaces a duplicate key and returns the old value; this one rejects the duplicate, hands its caller the component it just made rather than one it displaced, and gets there by negotiating terms, running the embedder's constructor and publishing routes. A method that borrows a collection's name inherits its contract, and this one would break all three clauses of it. `attach`/`detach` are the words the rest of this document already uses for the operation, and they are antonyms, which `insert`/`detach` would not be.

**Attaching is synchronous.** Negotiating, minting the context and calling `Factory::build` involve no awaits, so the whole of `attach` runs under one lock and no component is ever half-attached. Today's `register` publishes the record and *then* awaits an `on_register` that carries the sink in, so there is a window in which a published component cannot yet talk back — which is exactly what forces a sink to check whether its own record is still live. Here the sink is inside the component before the record exists, and a synchronous constructor could not call it anyway, since every sink method is async: the question of whether the record is visible yet cannot arise even in principle. The hook that follows the publication therefore runs against a record that is already complete, which is what makes it the right place for a component's own start-up.

**Detaching is not, and cannot be.** `detach` must `await on_unregister()` — as `unregister_cla` does today — so it cannot hold the lock across the call, and the published-but-dying window stays. Naming the two operations as antonyms would otherwise imply they have symmetric guarantees, and they do not: attachment *removes* its window, teardown only *orders* around one.

So the record carries that state explicitly rather than leaving it to be inferred:

```rust
enum State { Attached, Detaching }
```

read and written under the same lock as the map. The tense carries the meaning: attachment has completed, detachment is still running. `detach` sets `Detaching`, releases the lock, awaits `on_unregister()`, then takes the lock again to remove the entry — so the variant marks exactly the window in which the record is published but no longer usable.

It closes two races, which is why it is a state and not a comment. **Double shutdown:** a second `detach` arriving inside the window would otherwise find a live record, clone the same `Arc`, and call `on_unregister()` on a component already shutting down — and both callers would be told they did it. **Resurrection:** if the key were freed at the start of `detach` instead, an `attach` under the same name could succeed while the old component was still inside `on_unregister()`, and two components would briefly both own the listening socket. Holding the name until teardown finishes is what makes `attach`'s rejection truthful.

Neither alternative works. Removing the entry eagerly frees the name too early, which is the resurrection case. Holding the lock across the await needs a `tokio::sync::Mutex`, which makes every forwarding-path lookup async to serialize an operation that happens at reconfiguration time. A one-byte tombstone under the existing synchronous lock costs the hot path nothing.

That leaves `attach` with two refusals to tell apart, and it should not spell them the same way. A duplicate is the caller's mistake and retrying will not help; a detaching name is a race the caller wins by waiting, and the name is about to be free. `Error::DuplicateName` keeps the first and `Error::Unregistering` takes the second, so the distinction is in the type rather than in the log message.

The two remaining intermediate states are therefore the inert BPA between `build()` and `start()`, and a record that is `Detaching`. Both are named, both are documented, and both are the reason the rest of them go away.

### Running and tearing down

`Bpa::start()` brings up the background machinery and then registers every declared component. One door, taken at two moments: the call that builds a component is the call that starts it, whether an embedder made it at runtime or `start` made it on a declaration's behalf.

**A declaration the BPA cannot honour is logged and skipped.**

```rust
pub async fn start(&self, recover_storage: bool);
```

The contract already sends a component that is merely unreachable for now back to retry on its own, so an `Err` out of a registration is a condition the component has declared it cannot run under, which is almost always configuration. There is nobody to hand that back to whom the log does not reach first: `start` is called once, by the embedder that wrote the declarations, and the components declared before the failing one are already running. So the failure is reported where a misconfiguration is actually read, and the BPA comes up with the rest rather than taking a working transport down with a broken one. An embedder that wants a node to be all-or-nothing registers through the runtime door instead, where every call answers for itself, and takes the BPA down through `shutdown` on the first `Err`.

Teardown runs in one order whatever triggered it: trip the component's cancellation token so in-flight operations fail fast, call `on_unregister`, then withdraw everything the component published — a CLA's peers and their forwarding entries, a service's endpoint route, an agent's routes.

**Detachment is final, and the BPA does not supervise.** `Factory::build` consumes the factory, so a detached component cannot be rebuilt: re-attaching means the embedder constructing a new factory and calling the door again. That is deliberate rather than incidental. The BPA cannot know whether a failed `on_register` is transient, and the contract already draws the line for it — a link down at boot is `Ok` and the component's own business to retry, while an `Err` is a condition the component has declared it cannot run under, which is almost always configuration. Retrying configuration in a loop is how a node spends a month failing quietly. Supervision is a policy, it belongs to the embedder that knows its deployment, and the runtime door is the API it already has for it.

## The Traits

Every component kind has the same shape:

| | CLA | Application | Service | Routing agent |
|---|---|---|---|---|
| **Key** | name | `Option<eid::Service>` | `Option<eid::Service>` | name |
| **Negotiated** | lane count, reception cap | endpoint | endpoint | — |
| **Declarations / Terms** | `ClaInit` → `Terms` | — | — | — |
| **Component trait** | `cla::Cla` | `service::Application` | `service::Service` | `routing::Agent` |
| **Factory trait** | `cla::Factory` | `service::ApplicationFactory` | `service::ServiceFactory` | `routing::Factory` |
| **Sink trait** | `cla::Sink` | `service::ApplicationSink` | `service::ServiceSink` | `routing::Sink` |
| **Context** | sink, node ids, terms | sink, endpoint | sink, endpoint | sink, node ids |
| **Build-time door** | `BpaBuilder::cla` | `::application` | `::service` | `::routing_agent` |
| **Runtime door** | `register_cla` | `register_application` | `register_service` | `register_routing_agent` |

The two middle columns share a table; they are four kinds across three subsystems, not four subsystems.

The runtime methods carry the kind rather than overloading one verb, because all four sit on one trait and a bare `register` would be ambiguous at every call site. For the same reason the qualifier is the kind as named *from `Bpa`* — `routing_agent`, not `agent`, which alone does not say which kind it is.

Seven rules hold across all of them.

**Every component trait is dyn-compatible**, because the tables store `Arc<dyn Cla>` and friends. Construction is not a trait method on the component — it is the factory's, which keeps the component trait free of associated types and `Self: Sized` bounds.

**Lifecycle methods are provided, not required.** `on_register` and `on_unregister` have default bodies returning `Ok(())`: most components need one, some need neither, and a provided method costs the implementor nothing.

**Every method on a component trait is prefixed `on_`.** Each one is the BPA calling in to something it owns, at a moment it chose — a registration completing, a bundle arriving, a status report landing. The prefix says that, and it is uniform across every method of every one of the four traits, so it reads as a category rather than a flag. That is the shape the prefix is good for, and the shape `tracing_subscriber::Layer` uses it in: `on_new_span`, `on_event`, `on_enter`, `on_exit`, `on_close`.

That a trait's methods are called by someone else is not on its own a reason to name them for it — `Drop::drop`, `Future::poll`, `Iterator::next` and `Display::fmt` are all invoked by machinery their implementor never sees, and not one of them is prefixed. The difference is what the implementing type is. Those traits are the whole of what their implementor does in the relevant moment; a component is an ordinary type with an ordinary inherent API that *also* happens to be plugged into the BPA. `Tcpclv4` has `start_listeners` and `dial_peers` of its own, called from its own code, and `on_register` sits a few lines away calling both. The prefix is what separates the methods the framework drives from the methods the component drives, in a file where both are present, and that is a fact no signature carries.

The obligation stays in the signature, where it is precise, and the two axes are orthogonal. A method returning `Result<()>` is one the BPA acts on: an `Err` from `on_register` takes the component straight back out of the table and fails the registration. A method returning `()` is one nothing downstream depends on, and `on_status_notify` is that — the BPA has already recorded the report and is telling the component. Required or provided is the other axis: `on_register` and `on_unregister` are defaulted because most components need one and some need neither, while `on_deliver` and `on_status_notify` are required because there is no defensible default for them. A component that registers for an endpoint has by that act said it wants what arrives there, and an empty body would silently discard a bundle the BPA stored, parsed and committed to delivering.

**Bounds sit where the requirement is.** The component traits are `Send + Sync` and nothing more: `'static` is not a property of being a CLA, it is a property of being stored in an `Arc` for the process lifetime, so it is carried at the point of storage — `Factory::build` returns `Arc<dyn Cla>`, and a trait object is `'static` by default — rather than as a supertrait that would rule out implementors who are never stored.

**Every trait is `#[async_trait]`, and none of them hand-rolls a future.** Native `async fn` in traits has been stable since 1.75, well under this workspace's MSRV, but it is not dyn-compatible, and every trait here is stored as `dyn`. The two ways out are the macro or writing `fn forward(&self, …) -> Pin<Box<dyn Future<Output = …> + Send + '_>>` by hand on every method of every implementor. They compile to the same thing; one of them is readable. The cost — a boxed future per call — is already paid everywhere in this crate, and it is noise beside a bundle crossing a network.

**Every context is `#[non_exhaustive]`.** The attribute stops downstream crates destructuring it exhaustively, so the BPA can add a field without breaking a single implementor — which is the whole reason the context is a struct.

**Methods keep plain parameters.** `forward` takes five positional arguments describing one transfer, and the tempting move is to collapse them into a `Transfer<'_>` struct — likewise `Reception`, `Delivery` and `StatusReport`. That is a real improvement and it is deliberately *not* part of this design. It is independent of everything here: it changes no ownership, no lifecycle, no construction order, and it can be done afterwards against a stable set of traits, or never. Folding it in would widen the diff across every CLA, every service and the whole gRPC surface for a reason unrelated to the one this change exists for, and make the two impossible to review or revert separately. One change, one reason.

### Convergence layer adapters

```rust
#[async_trait]
pub trait Cla: Send + Sync {
    async fn on_register(&self) -> Result<()> {
        Ok(())
    }

    async fn on_unregister(&self) -> Result<()> {
        Ok(())
    }

    async fn forward(
        &self,
        lane: Option<u32>,
        address: &Address,
        bundle: &Id,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<ForwardOutcome>;
}

#[non_exhaustive]
pub struct Context {
    pub sink: Arc<dyn Sink>,
    /// The BPA's own identities — a fact, not a negotiated term.
    pub node_ids: Arc<NodeIds>,
    /// What the BPA settled against this CLA's `ClaInit`.
    pub terms: Terms,
}

#[async_trait]
pub trait Sink: Send + Sync {
    async fn receive(
        &self,
        node_id: Option<&NodeId>,
        address: &Address,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<Acceptance>;
    async fn add_peer(&self, address: Address, node_ids: &[NodeId]) -> Result<bool>;
    async fn remove_peer(&self, address: &Address) -> Result<bool>;
    async fn report_transfer(&self, bundle: &Id, outcome: TransferOutcome) -> Result<()>;
    async fn unregister(&self);
}
```

Both lifecycle methods return the subsystem's own `Result`, which costs an implementor nothing — `cla::Error` already has an `Internal(Box<dyn core::error::Error + Send + Sync>)` variant, so a component's own error converts with `?`.

Both borrow for the duration of the call, so neither allocates.

The sink is `Arc<dyn Sink>` rather than `Box<dyn Sink>` because a CLA invariably shares it with its own tasks, and every CLA in the tree converts it today.

`add_peer` and `remove_peer` return `Result<bool>`, where the `bool` means "this changed something" — the same contract as `HashSet::insert`, and what the metrics gauges are gated on. They also take their address the way the set methods do — by value where it is stored, by reference where it is only looked up. `unregister` is the one sink method returning nothing: its postcondition is *this component is not attached*, which already holds in every case that could have been an error.

### Services and applications

```rust
#[async_trait]
pub trait Application: Send + Sync {
    async fn on_register(&self) -> Result<()> {
        Ok(())
    }

    async fn on_unregister(&self) -> Result<()> {
        Ok(())
    }

    /// The payload, with the bundle around it already parsed away.
    async fn on_deliver(
        &self,
        bundle: &Id,
        expiry: OffsetDateTime,
        ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<()>;

    async fn on_status_notify(
        &self,
        bundle: &Id,
        from: &Eid,
        kind: StatusNotify,
        reason: ReasonCode,
        timestamp: Option<OffsetDateTime>,
    );
}
```

`on_deliver` is a command — the BPA is handing the application a payload and acting on the result, exactly as `Cla::forward` hands a CLA a bundle — so the two read alike. `on_status_notify` is the opposite case, and the signature is what says so: it returns nothing, and nothing the BPA does depends on it.

`Service` is the same trait one layer down. It has the same four methods; `on_deliver` loses `ack_requested` and the stream carries the whole bundle, and `ServiceSink::send` takes a bundle the component built rather than a destination and a payload. Nothing is extracted on the way in and nothing is built on the component's behalf on the way out. The two are genuinely different contracts, both public, and a component of either kind attaches to the same table under the same `eid::Service` key and fails with the same `service::Error`. One subsystem, two front doors.

**The payload contract is called `Application`.** RFC 9171 has a word for what sits above the bundle protocol agent and consumes application data units, and that word is the application; in the spec's vocabulary a *service* is the number in an endpoint identifier, not the thing behind it. Naming the payload door after the actor the spec already names puts the contract an embedder should reach for first under the word they will have read first, and the tree shows why that is worth getting right. Of the four production implementors of the full-bundle contract, two need it: `bibe::DecapService`, which decapsulates a bundle from a bundle, and `proto::server`'s low-level surface, which is the raw gRPC door. The other two do not. `tools/src/ping/service.rs` buffers the stream, calls `parse`, and reaches into `bundle.blocks.get(&1)` to recover the payload the BPA already held; `echo-service` is the same shape. Two applications came through the infrastructure door because it was the door they found.

**Both doors carry their contract in the name.** `cla` and `routing` hold one component kind each, so nothing in them is prefixed and the module path is the whole discriminator: `cla::Factory`, `routing::Sink`. `service` holds two, and the entire role-set repeats — factory, context, sink, registration method, twice over. Rust has two answers for that. Sibling modules are one, and std reaches for them where two families each need the same roles: `collections::{hash_map, btree_map}`, each with `Entry`, `Iter` and `Keys`; `tokio::sync::{mpsc, oneshot, broadcast, watch}`, each with `Sender` and `Receiver`. Prefixed names in one module are the other, and `std::net` is that — `TcpStream`, `TcpListener`, `UdpSocket`.

The deciding fact is that these two are not independent families. They share one table, one key space, one error type and one set of registry internals, and a component of either kind occupies a service number against the other, so registering an `Application` on a number a `Service` holds must and does collide. A submodule would draw a boundary through the middle of something that has none, and would then have to re-export the shared half back across it — the table, the record, the error, the key — which is the tell that the boundary was imaginary. Prefixes keep the subsystem whole, and they keep the two doors visibly level: `ApplicationFactory` beside `ServiceFactory`, neither subordinate to the other, neither a special case of the other.

This is the one place the module-relative rule — the rule that turns `ClaAddress` into `cla::Address` — does not apply, and it does not apply because the prefix is not the module name doing duty as a prefix. It is one of the module's two contracts being named, and `ApplicationFactory` sitting beside `ServiceFactory` is the proof: `Application` is a word `service` does not contain. The rule forbids a type restating where it lives. These types state which of two things they are for.

So the paths are flat within the module and the files split by role:

```
service/mod.rs      Application, Service, Error, Result
service/factory.rs  ApplicationFactory, ApplicationContext, ServiceFactory,
                    ServiceContext, and a factory_fn for each
service/sink.rs     ApplicationSink, ServiceSink
service/table.rs    Table, Record, the sink implementations
```

`Table`, `Record` and `Error` stay single, at the parent, which is the measure of how far the duplication reaches: to the door, and no further. `cla` and `routing` are unaffected — one contract each, so one of every name.

**The module loses its plural.** Every subsystem module in the crate is a singular concept noun — `cla`, `routing`, `dispatcher`, `storage`, `filter`, `bundle`, `stream` — and `services` is the only plural among them. In Rust a plural module name means a collection of variants on a theme, as `collections` and `ops` do; a subsystem is singular. (`keys` and `node_ids` are plural too and are the same defect, at crate root rather than here.)

`service::Service` then survives its stutter for the reason `error::Error`, `future::Future` and `hyper::service::Service` do: the module-relative rule forbids a type repeating its module *as a prefix*, never a type *being* its module's concept. It is the whole-bundle contract, and the whole-bundle contract is what the subsystem is about. The collision it does create is with `hardy_bpv7::eid::Service`, the service number, and that one is settled the way the workspace settles every such pair: the less central import is aliased once, as `ServiceId`, with a comment, and the trait keeps the bare name in its own module.

### Routing agents

```rust
#[async_trait]
pub trait Agent: Send + Sync {
    async fn on_register(&self) -> Result<()> {
        Ok(())
    }

    async fn on_unregister(&self) -> Result<()> {
        Ok(())
    }
}
```

The trait has no other methods, and that is the honest shape: a routing agent is a producer. It pushes routes through its sink and the BPA never calls into it except to tell it that it is attached and that it is going. The trait exists so the BPA can own and drive it, which is what a framework trait is for.

### The friction this removes

What an in-tree CLA must write today, and what it must write after:

| Obligation | Today | After |
|---|---|---|
| State what it needs | `pub fn cla_init()`, called by the embedder | `Factory::init`, called by the BPA |
| Learn what it got | an argument of `on_register` | `cx.terms`, at construction |
| Receive the sink | `on_register(sink, node_ids, max)` | constructor argument |
| Store the sink | `spin::Once<Box<dyn Sink>>` field | ordinary field |
| Use the sink | `self.sink.get().expect(…)` at every call site | `self.sink` |
| Keep the sink alive | mandatory — dropping it unregisters the CLA | no rule |
| Guard early use | the component exists before its sink does | unrepresentable |
| Shut down | `on_unregister`, required | provided, override if needed |
| Start up | nowhere to put it | `on_register`, provided |

Six of those rows disappear and two move to where the knowledge already lives. None of them were carrying a domain requirement: they existed to paper over the sink arriving after the component.

## Key Design Decisions

### The sink arrives in the constructor

This is the core change, and every other simplification depends on it.

The shape it replaces constructs the component first and delivers its sink afterwards through `on_register(sink, …)`. That ordering is the direct cause of the table above: the contract is unenforceable, nothing but prose says the sink must be stored, the component's constructor can do nothing that needs the BPA, and `tvr` writes `agent.sink().expect("sink should be set after registration")` in its own `main`.

Returning the sink from the attachment call fixes the unwrap but not the ordering: the component still exists before its sink does, and the embedder must connect the two. Interior mutability moves the unwrap behind a lock.

The one real cost is that a component cannot be built once and attached twice, nor handed over as an already-built `Arc`. Both are correct outcomes — a component bound to one sink was never safe to attach twice — and the factory makes it a compile-time fact rather than a runtime surprise.

### A factory trait, not a factory closure

A closure cannot answer two questions, and attachment asks two: *what do you need?* and *here is what you got, build yourself*. A trait with a provided `init` and a required `build` answers both, keeps the component's properties next to the component that knows them, and leaves the simple case to a `factory_fn` adapter.

The alternative — the embedder passing a properties struct alongside a closure — forces whoever writes the call to restate something the component already knows. `tcpclv4-server` writes `self.cla.cla_init()` today precisely because it has nothing of its own to say about the transfer MRU.

### One registration trait, and why the trait exists

The trait exists for exactly one reason: `hardy-proto`'s `RemoteBpa` is a BPA at the other end of a gRPC connection, and `tcpclv4-server`, `bibe` and `tvr` must attach to either without knowing which. Remove `RemoteBpa` and the trait should go with it — `Bpa` would carry inherent methods and nothing would be lost. That is the test for whether an abstraction has earned its place, and this one passes.

It is one trait, `bpa::BpaRegistration`, carrying one method per door:

```rust
#[async_trait]
pub trait BpaRegistration: Send + Sync {
    async fn register_cla(&self, name: &str, factory: Box<dyn cla::Factory>) -> cla::Result<()>;

    async fn register_application(
        &self,
        id: Option<ServiceId>,
        factory: Box<dyn ApplicationFactory>,
    ) -> service::Result<()>;

    async fn register_service(
        &self,
        id: Option<ServiceId>,
        factory: Box<dyn ServiceFactory>,
    ) -> service::Result<()>;

    async fn register_routing_agent(
        &self,
        name: &str,
        factory: Box<dyn routing::Factory>,
    ) -> routing::Result<()>;
}
```

The alternative is a registrar trait per subsystem, so that a CLA crate takes something that knows only about CLAs. The case for it is real as far as it goes — `tcpclv4` has no business in service vocabulary — and it does not go far enough to pay for itself. What splitting buys is a narrower bound on a handful of `register` functions. What it costs is paid by every implementor and every holder: `RemoteBpa` would implement four traits instead of one, `hardy-proto`'s server would hold four `Arc`s where it holds one — its cla, application, service and routing sub-servers take the same handle today and all four need it to be the *same* BPA — and a test double would grow four impl blocks to say one thing.

The deeper reason is that registering is not four capabilities. A BPA is one object with one name-space discipline, one shutdown, and invariants that run across the four registries rather than within them; `Bpa` implements all four methods or none, and there is no useful type that can register a CLA but not a service. A trait should carve at a joint, and that is not one. Splitting would also not buy the short method names it appears to, since a type implementing all four still has four `register` methods in scope and every one of them still has to say which kind it means.

The name is the act the trait grants rather than an actor, and that is the right choice here for the same reason `std::fmt::Write`, `io::Seek` and `Extend` are. `Bpa` and `RemoteBpa` are the actors; what they have in common is not that either *is* a registrar but that registration can be addressed to them, and a capability named that way is one a type can acquire alongside its real identity — which is what a test double, a decorator or a facade needs. A component crate bounds on it as `B: BpaRegistration + ?Sized`, imports it for its methods alone with `use hardy_bpa::bpa::BpaRegistration as _;`, and names only the one method it calls.

Each method answers in its own subsystem's `Result`, so a failure arrives already typed as the thing that failed and a caller folds it into its own error enum with `?` and a `#[from]`, rather than unwrapping a layer that exists only because the trait spans subsystems.

### Registration hands back nothing

A registration call answers `Result<()>`. The component the BPA built is reachable only through the BPA, and the signature offers the caller no handle to it.

That is a constraint worth taking, because it removes a question rather than postponing it. A returned handle is a second owner of a thing whose lifecycle the BPA controls, and every later use of it has to answer whether the component is still attached: an embedder holding `Arc<Tcpclv4>` after the BPA detached it holds a perfectly live object that is no longer part of anything, and nothing in the type says so. The table is the single authority on liveness — the same reason a sink holds a key rather than a pointer — and handing the component out would have made the embedder the one exception to that rule.

What the handle was wanted for is the work that follows attachment: opening listeners, dialling the peers a configuration file named, starting a server loop. All of it needs the sink, all of it belongs to the component, and none of it was ever the embedder's to sequence. It happens in `on_register`.

The hook can carry that work because of exactly when the BPA calls it. `build` has returned, so the component is fully constructed and holds its context and so its sink; the record is published in the table under its name, so the sink resolves, peers can be added, and a bundle arriving on a listener the hook has just opened finds a live record to arrive at. The BPA holds the component, so there is no window in which the hook runs against a half-attached thing. And the hook is awaited before the door answers, so `Ok(())` means the component's own start-up finished, not that it has been scheduled: `register_cla` returning is the whole of attaching rather than the first half of it. The failure path closes the loop — an `Err` from the hook takes the component straight back out of the table and surfaces as the registration's own error — so there is no state in which a failed start-up leaves something dead behind.

The component keeps whatever handle it needs on itself, which is where it was wanted all along. `Tcpclv4::on_register` calls its own `start_listeners` and `dial_peers`; both are private methods on the type, and neither reads better as an embedder reaching in from outside. An embedder that genuinely wants its own reference — a test asserting on internals — builds the `Arc` inside its own factory and keeps a clone, which is its code and costs the framework nothing.

### Erasure is a plain Box

The factory traits are dyn-compatible as written, so a factory chosen at run time is a `Box<dyn cla::Factory>` and nothing else is needed to carry it.

That is a property designed for rather than stumbled on, and it rests on two choices. `build` consumes the factory — a factory builds once, and the component takes its fields — but a by-value `self` receiver is not dyn-compatible. The receiver that is both is `self: Box<Self>`: it is a pointer, so the call fits a vtable, and it owns, so `build` can move out. The other choice is the return type. `build` answers `Arc<dyn Cla>` rather than an associated `Arc<Self::Component>`, because an associated type is the other thing that costs a trait its dyn compatibility — and since registration hands nothing back, nothing downstream of `build` ever wanted the concrete type.

```rust
pub trait Factory: Send {
    fn init(&self) -> ClaInit {
        ClaInit::default()
    }

    fn build(self: Box<Self>, cx: Context) -> Result<Arc<dyn Cla>>;
}

// An erased factory is a factory, so a `Box<dyn Factory>` chosen at run
// time declares like a concrete one.
impl<F: Factory + ?Sized> Factory for Box<F> {
    fn init(&self) -> ClaInit {
        (**self).init()
    }

    fn build(self: Box<Self>, cx: Context) -> Result<Arc<dyn Cla>> {
        (*self).build(cx)
    }
}
```

The blanket impl is what makes the erasure vanish from everything downstream of it. Without it a `Box<dyn Factory>` is a thing that holds a factory without being one, and every bound in the crate is written twice — once for the concrete factory the builder was handed, once for the erased one the runtime door passes. With it, `Box<dyn Factory>: Factory`, so the table's `attach` takes a `Box<dyn Factory>` and calls `init` and `build` on it exactly as it would on anything else, and `BpaBuilder::cla` stays plainly generic over `F: Factory + 'static` and boxes on the way into its own `Vec`. One code path serves both doors. The `?Sized` is the load-bearing part: without it the impl covers `Box<ConcreteFactory>` and not `Box<dyn Factory>`, which is the only case it exists for.

The two shapes this does *not* need are both wrappers that would have carried the erasure themselves: an `ErasedFactory` trait blanket-implemented for every `Factory`, in the style `erased-serde` made familiar, or a wrapper struct holding a pre-read declaration and a closure, the way `tower::util::BoxService` wraps a service. Each is a public name an embedder has to learn, with no implementor and no job beyond crossing a boundary the trait already crosses on its own. `Box<dyn Factory>` in a signature says what it is without being documented.

The build-time door trades in the same currency. `BpaBuilder` is a concrete type, so its methods can be generic, but what it stores is `Vec<(String, Box<dyn cla::Factory>)>`: declarations have to be homogeneous to sit in a list, and that list is what `Bpa::start` walks. The two doors differ only in when the box is made.

### Lifecycle hooks report back

`on_register` and `on_unregister` return `Result<()>`, because a framework that drives a component must be able to tell whether driving it worked.

The contract is what makes this useful rather than noisy: `Err` from `on_register` means *I cannot run at all*, not *my link is down*. A CLA whose transport is unreachable at boot returns `Ok` and retries — in a delay-tolerant network an absent peer is the normal case, not a failure — while a CLA that cannot bind its listener at all says so. With that line drawn, the BPA can act on the answer: a registration whose hook fails takes its component back out of the table rather than leaving a dead one there for the dispatcher to find later, and the runtime door hands the error to the caller that made the call.

`on_unregister` is reported but never acted on: teardown continues regardless, because nothing useful follows from abandoning it halfway. The value is that the failure reaches logs and metrics instead of vanishing.

### The context is a struct, not a parameter list

Everything the BPA gives a component travels in one owned, `#[non_exhaustive]` struct. A parameter list is what grew into today's `on_register(&self, sink, node_ids, max_bundle_size)`, where each new fact breaks every implementor in and out of tree, including those that ignore it.

The name follows `actix::Context`, which is the same thing in the closest analogous framework: the handle an actor is given to the system running it. It collides with `core::task::Context` in principle, but that type is named only in hand-written `poll` implementations, and call sites qualify as `cla::Context` regardless.

### A component is named, not pointed at

A sink holds its component's key and a weak — non-owning — reference to its table, and re-resolves on every operation, failing with `Disconnected` when the key is gone.

The table is therefore the single authority on liveness, and revocation is one map removal. A weak reference to the record instead would make liveness a question of who still holds a strong reference — exactly the wrong question, since a CLA holding its own record would keep itself "live" after the BPA dropped it.

It also resolves the cycle: the table owns the component, the component owns its context and so its sink, and the sink points back weakly. Nothing leaks, and no component needs a teardown step whose only purpose is to break a cycle.

Dropping a sink consequently means nothing. Today it silently unregisters the component — a rule that exists only to catch a component that failed to store its sink, which can no longer happen. Action at a distance in a destructor is a poor trade in any language and a dangerous one here, where a stray clone dropped on an error path would tear down a live CLA. Detachment becomes explicit.

### One owner per fact

| Structure | Owns | Must not own |
|---|---|---|
| `cla::Table` | CLA records: component, settled terms, cancellation token | Peers, routes, bundles |
| `cla::peers::Table` | Adjacencies, their egress queues, **and the forwarding entries naming them** | Component records |
| `service::Table` | Service and application records | Routes beyond its own withdrawal |
| `routing::Table` | Routing agent records | Routes |
| `Rib` | Routes, the forwarding table, service endpoints | **Any component** |
| `Dispatcher` | Bundles in flight | Component records, adjacencies |

Two rows are corrections rather than descriptions.

The peer table owning its forwarding entries is the first. A peer and the "reach node N through peer P" entry naming it are created together, destroyed together, and meaningless apart; split across two owners, every path that touches one must remember the other, and the path that forgets leaks a route into a dead CLA.

The RIB owning no components is the second, and it is the subsystem boundary stated as ownership: `Rib::agents` is a routing data structure holding another subsystem's components. The agents move to their own table.

### Authority is structural, not checked

A sink is bound to one component and can name nothing else. A CLA's sink adds and removes peers for its own CLA because the key is baked into the sink, not passed as an argument.

This is the cheapest possible authorization model — the reference graph enforces it, so there is no token to validate and no check to forget — and it is why operations live on sinks rather than on tables. An operation taking the component's key as a parameter would need a check; one reading it from `self` cannot be wrong.

### Teardown ordering

Teardown and concurrent publication race, and the race is settled by ordering, not by one lock held across the whole operation: these are asynchronous operations and a lock held across an await is a deadlock waiting to happen.

Teardown runs **cancel, then drain**. Publication runs **publish, then re-check**: a new peer is made reachable, its routes installed, and only then are both revocation authorities — the cancellation token and the table's own map — re-read; if either says the component died mid-construction, the publication undoes itself.

The orders are chosen so whichever runs second sees the other's effect. Neither alone suffices, and together they close a leak the current code has: a peer added concurrently with detachment survives its CLA, taking its forwarding entries with it.

Two smaller rules support this. Peer ids are minted under a reservation — claimed and allocated under one lock, confirmed or released later — so a slow construction cannot have its id reused underneath it. Removal is targeted by id, not by address, so an undo cannot remove a newer peer that has since taken the same address.

### Terms are settled once

The negotiated terms reach the component in its context and never change; the BPA's own cap is what dispatch enforces regardless. A term that can change is one every consumer must re-read on every use, and none of these describe anything that genuinely varies — a CLA whose circumstances change detaches and attaches again, renegotiating from scratch.

The corollary is that a requested property with no consumer is dead weight. The CLA address type reported at registration is read by nothing, and goes.

### Uniform vocabulary, not a shared abstraction

The three subsystems share a shape — a keyed map of records, a negotiation, a context to mint, a lifecycle to drive — which invites a generic `Table<K, V>` with the differences supplied by a trait.

Rejected. The keys differ, the contexts differ, and the teardown cascades differ most of all: a CLA drains peers and their forwards, a service withdraws its endpoint route, an agent withdraws every route carrying its name. A generic would abstract the easy third and leak the hard two-thirds back through trait methods, and a reader would have to hold both the generic and its instantiation in mind to understand either. It would also breach the boundary it appears to respect, since the shared type would have to know each subsystem's teardown.

What the three share instead is **vocabulary**: the same method names, the same lifecycle, the same context shape, the same teardown order — consistency a reader can rely on, with no type parameter in sight.

## Naming and Vocabulary

**A sink is named after the trait it serves, and a lone one of anything takes the bare name.** `cla::Sink` is what a `Cla` is handed, `routing::Sink` what an `Agent` is handed; the pairing is the name's job, so a sink in a module with one component contract never acquires a qualifier its trait does not have. Where a module holds two, every name in the role-set carries the contract it belongs to — which is why `ApplicationSink` sits beside `ServiceSink` and neither is bare.

Every name below is settled by one test: what would a Rust programmer who has never seen this crate expect it to mean, and what do `std` and the crates everyone already depends on call the same thing? Where those two answers agree and a local habit disagrees, the habit loses.

**Types are named relative to their module, and call sites qualify.** The standard library writes `io::Error` and `fmt::Error`, not `IoError`; a module-prefixed type name repeats what the path already says. So `ClaAddress` becomes `cla::Address`, `ClaAddressType` becomes `cla::AddressType`, `RoutingAgent` becomes `routing::Agent`, `RoutingSink` becomes `routing::Sink`, `StaticRoutingAgent` becomes `routing::StaticAgent`. Where two such names collide in one file, the call site qualifies with the module instead of the type carrying a prefix for ever. `cla::Cla` survives unprefixed, but not for the reason `error::Error` does — `error` exists to hold one trait, whereas `cla` is an `io`-shaped module with ten public items, and `std::io` names its traits for the capability (`Read`, `Write`, `Seek`), not the module. The honest reason is narrower: "CLA" is RFC 9171's own word for this component, every implementor and every operator already says it, and `cla::Adapter` — the only candidate that expands correctly, since the A *is* "adapter" — buys a non-stuttering path at the cost of a name nobody in the field uses. Domain vocabulary wins over the house pattern here, and the stutter is confined to one line per file.

**The negotiation is named for its two halves.** `ClaInit` is what the component declares, `Terms` what the BPA settled. The declarations keep the name the subsystem already uses for them, because it is accurate: they are the set-once facts a CLA states about itself at initialisation, read once, before anything is built. `Terms` is the plain word for the other end of a negotiation, and it is a new name because the settled values had no type at all before — they travelled as loose arguments and were never collected anywhere a reader could look at them.

**Factories follow the `MakeService` pattern.** `Factory` is the trait, `factory_fn` the closure adapter, after `hyper::make_service_fn` and `tower::service_fn`. A component crate exposes `Type::factory(…)` returning `impl Factory`. An adapter is named for the trait it builds, with the prefix dropped where the module has only one: `cla::factory_fn` and `routing::factory_fn`, against `service::application_factory_fn` and `service::service_factory_fn`.

**Lifecycle hooks are `on_register` and `on_unregister`, and both return `Result`.** They are named for the moments that raise them — the registration completing, the component being withdrawn — rather than for what a component happens to do in them, which the BPA cannot know and which differs by component: one opens a listener, another dials peers, a third does nothing at all. `Bpa::start` and `Bpa::shutdown` keep their own words, and the difference in spelling is the difference in direction: those are what an embedder calls, these are what the framework calls.

**Registries become tables.** A registry is a directory outsiders write into; these structures build and own what they hold. They are keyed collections of records that their owner also drives — what the codebase already calls a table (`PeerTable`, `RouteTable`). `ClaRegistry` becomes `cla::Table`, `ServiceRegistry` becomes `service::Table`, and routing agents get `routing::Table`.

`routing` is the one subsystem where that name is not free. `routing::TableId` already means the identity of a *route* table — the FIB in `routing/table.rs`, selected by a Classifier through `MetadataDelta::route_table` — so "table" would carry two unrelated meanings one path segment apart. The component collection keeps `Table`, because uniformity across the three subsystems is the point and a routing agent table is the same thing as a CLA table. The route table and its id are what must move, and their own doc comment already says where the answer lands: `docs/routing_table_redesign.md`. Resolving that is a precondition of this rename, not part of it.

**Records are records.** Each table stores one record per component: the component, the terms it was built under, its cancellation token. Those records are named `Cla` and `Service` today, colliding with the traits they hold, which is why code touching both has to alias one. They become `cla::Record` and `service::Record`. (`Entry` is avoided: the insertion path uses `hash_map::Entry` in the same breath.)

**A method that does something is a verb.** In Rust a bare noun method is a getter — `len`, `capacity`, `bytes`, `iter` — so `sink.transfer_outcome(id, outcome)` reads as though it fetches an outcome when in fact it reports one. It becomes `report_transfer`. `Sink::dispatch` becomes `receive`, because the sink *is* the BPA and the BPA is receiving — "dispatch" names what the BPA does afterwards and points the wrong way from the CLA's side. Both are also RFC 9171 §5.6 vocabulary.

**Verbs say which layer they belong to.** The builder takes plain noun setters, the way `tokio::runtime::Builder::worker_threads` and `std::thread::Builder::name` do (`BpaBuilder::cla`); the registration trait *registers*, because at runtime there genuinely is an outside party attaching to a running system; the tables pair `attach` with `detach` for components and keep collection vocabulary (`get`, `len`, `iter`) for plain lookups; tasks are started with `spawn_*`, which in Rust means exactly one thing.

**Constructors are `new`, `with_*` and `from_*`.** That is what `std` does — `Vec::new`, `HashMap::with_capacity`, `String::from_utf8`, `Box::from_raw` — and `new_*` appears nowhere in it. A `new_table` next to a `new` reads as two unrelated namespaces.

**`#[async_trait]` is still required, and it is not free.** Native `async fn` in traits has been stable since 1.75, but it desugars to an RPIT whose type depends on `Self`, so a trait that uses it is not dyn-compatible — and every component trait here is stored as `Arc<dyn …>`. The macro's boxing is the price of the table. Three consequences belong in the rustdoc rather than in a reader's debugging session: the returned futures get a `Send` bound by default, which is what the tables want and which no implementor may opt out of; an implementor must repeat `#[async_trait]` on its own `impl` block, so every trait's doc example shows the attribute; and the macro boxes the future of every method it covers, which is the reason the factory traits are left as ordinary synchronous traits. `init` and `build` do no I/O — they read a struct and wire one up — so there is nothing for them to await, and declaring them async would buy an allocation per registration in exchange for nothing.

**"Dyn-compatible", not "object-safe".** The Rust Reference renamed the concept in the 2024 edition, which this workspace is on; the old term survives only in older prose.

**Everything public is printable.** A type with no `Debug` poisons every struct that holds it and every `assert_eq!` that touches it, so `ClaInit` and `Terms` both derive `Debug, Default, Clone, Copy, PartialEq, Eq`, and `Context`, which holds an `Arc<dyn Sink>` that cannot derive one, writes `Debug` by hand over the fields that can be printed and finishes non-exhaustively. Keys cross the dyn-compatible boundary as `&str`, not `impl Into<String>`, because generics cannot cross `dyn`; the table clones once on insert.

The rule has exactly one exception, and it is forced. `Debug` is deliberately *not* a supertrait of `Cla`, `Application`, `Service` or `Agent` — requiring it of every implementor to buy the BPA a derive is the tail wagging the dog — so `Record`, which holds an `Arc<dyn Cla>`, cannot derive `Debug` and writes it by hand: the key and the terms, with the component elided. That is the right output anyway. A record's identity is its key, and dumping a component's innards into a log line is how secrets escape.

**The verdict types are `#[must_use]`, and named for what they are.** `Acceptance`, `ForwardOutcome` and `TransferOutcome` are all enums an implementor must act on, and all three carry `#[must_use]` with a message — `Acceptance` already does. They are named the way `cmp::Ordering`, `task::Poll` and `ops::ControlFlow` are, for the concept rather than with a uniform `*Outcome` suffix; `Acceptance` keeps its name for the same reason `Ordering` is not `CompareOutcome`. `ForwardOutcome` and `TransferOutcome` share a suffix because they genuinely are a pair — the immediate disposition of a forward and the final outcome of the one that was kept.

**`Acceptance::Accepted` and `ForwardOutcome::Accepted` collide, and stay.** They mean different things in opposite directions: the BPA taking a received bundle, and a CLA taking one to send. Both are always written qualified, the type system cannot confuse them, and inventing a synonym for "accepted" to dodge a collision that cannot actually occur would cost a reader more than it saves.

**`Terms`, not `Config`, `Settings` or `Limits`.** `Config` and `Settings` are what an embedder sets; this is what two parties arrived at, and the distinction is the entire point of the type. `Limits` would cover `max_reception_size` and not `lane_count`. No `std` word fits, so the plain English one is used rather than bending a borrowed one out of shape.

**Names that go.** `ClaInit` sheds the half it was never entitled to, and the settled values it used to carry become `cla::Terms`. `ForwardBundleResult` becomes `cla::ForwardOutcome`, which stops stuttering against `cla::Result` and pairs with the `TransferOutcome` it reports alongside. `ServiceImpl` becomes `Kind`, inside the table that holds it: it is which of the two contracts a record carries, and `Impl` is not a noun. `start_queue_poller` becomes `spawn_queue`. No `*Manager` appears.

**`Sink` stays, and the case against it is real.** Two things are true. `futures::Sink` is the name every async Rust reader has loaded, and this trait is not it — not a poll-based, back-pressured, `Pin`ned item channel but five async methods, of which only `receive` is sink-shaped at all; `add_peer`, `remove_peer`, `report_transfer` and `unregister` are not pushing items anywhere. And `Handle` is the ecosystem's word for a reference into a running subsystem, with `tokio::runtime::Handle` and `tracing_subscriber::reload::Handle` as the model.

It still stays, on one argument. Under module-relative naming this trait is written `cla::Handle`, which reads as *a handle to a CLA* — and a handle to a CLA is precisely what it is not. It is the CLA's handle on the BPA, pointing the other way, and the name would misdirect at every use site. A name that misdirects is worse than a name that echoes a different crate's trait, because the echo is resolved by the path the moment it is written and the misdirection never is. The collision with `futures::Sink` costs a reader one moment at the trait definition; `Handle` would cost them a moment at every call.

**A module root stays in `mod.rs`.** The `cla.rs`-beside-`cla/` layout puts the module's name where a file search can see it, and Rust supports both; the project has no reason to prefer one, and Clippy ships the two restriction lints that enforce them (`self_named_module_files`, `mod_module_files`) with neither on by default, because the language declines to choose. What settles it here is that all thirty-one module roots in the workspace are `mod.rs`: a single `cla.rs` would be the only exception, and a convention worth changing is worth changing everywhere, in a change of its own.

## What Changes

### `cla`

| Today | Becomes | Why |
|---|---|---|
| `Cla::on_register(sink, node_ids, max)` | `cla::Context` at construction | The core change. |
| `Cla::on_unregister` | `on_register` / `on_unregister` → `Result<()>`, both provided | A symmetric, argument-less lifecycle that reports back. |
| `Cla::forward(lane, addr, id, len, stream)` | *unchanged* | Parameter bundling is a separate change. |
| `Sink::dispatch(node, addr, stream)` | `receive(node, addr, len, stream)` | The sink is the BPA, which is receiving; the arguments stay. |
| `Sink::transfer_outcome(id, outcome)` | `report_transfer(id, outcome)` | A method is a verb phrase. |
| `ForwardBundleResult` | `cla::ForwardOutcome` | Stops stuttering against `Result`. |
| `ClaInit`, `Tcpclv4::cla_init()` | `cla::ClaInit`, returned by `cla::Factory::init` | The declarations belong to the component, read by the BPA rather than by the embedder. |
| — | `cla::Terms` on the context | The settlement, told to the component that asked. |
| `ClaInit::max_bundle_size` | `max_reception_size` on both | It bounds reception on both sides; the send limit is the peer's and never leaves the CLA. |
| `on_register` cannot refuse | `Factory::build -> Result<…>` | The component gets the last word on terms only it knows it cannot meet. |
| `ClaInit::address_type` | stays on `cla::ClaInit` for now | The BPA stores nothing for it: the map it fed is gone. Retiring the declaration, the gRPC field and `ClaAddressType` is `dial_on_demand_plan.md`'s P1, not this change. |
| `ClaRegistry` | `cla::Table` | It builds and owns CLAs; it is not a directory. |
| `ClaRegistryBuilder` | *deleted* | Factories live on `BpaBuilder`; the table is built empty in `build()`. |
| `registry::Cla` (record) | `cla::Record` | Frees the name colliding with the trait. |
| `Drop for Sink` ⇒ unregister | *deleted* | Only existed to catch a lost sink, now impossible. |
| `ClaAddress`, `ClaAddressType` | `cla::Address`, `cla::AddressType` | Module-relative naming. |
| `PeerTable` | `cla::peers::Table`, owning its RIB forwards | One owner for a peer and the entry naming it. |
| — | `cla::Factory`, `cla::factory_fn`, `cla::Context`, `cla::Terms` | The new public currency. |
| `cla/mod.rs` (551 lines) | `cla/mod.rs` + `address.rs`, `factory.rs`, `sink.rs`, `table.rs`, `peers.rs`, `queue.rs` | The root keeps the public contract. |

### `service`

| Today | Becomes | Why |
|---|---|---|
| the `services` module | `service` | Every other subsystem module is singular. |
| `Application` (trait) | `service::Application` | Unchanged but for the module: it is RFC 9171's own word for what consumes an ADU. |
| `Service` (trait) | `service::Service` | Unchanged but for the module: full bundle access is the escape hatch, and it keeps the subsystem's own name. |
| `ApplicationSink`, `ServiceSink` | *unchanged* | A sink is named after the trait it serves, and this module serves two. |
| `on_register(endpoint, sink)` on both | `ApplicationContext` / `ServiceContext` at construction | The endpoint is settled before the component exists, and arrives with the sink. |
| `on_register` / `on_unregister` taking arguments | the same two, argument-less, returning `Result<()>`, both provided | One lifecycle across all four component kinds. |
| `on_deliver(id, expiry, len, stream)` | *unchanged* | A command the BPA acts on the result of, already named for the moment that raises it. |
| `on_status_notify(..5 args..)` | *unchanged*, and required | It returns `()` because nothing downstream depends on it, and it is required because registering for an endpoint is asking for it. |
| `register_dynamic_service` | `Option<ServiceId>` on `register_application` and `register_service` | Allocation is part of registering, so it travels in the one call, not a second entry point. |
| `ServiceRegistry`, `ServiceRegistryBuilder` | `service::Table` | As for CLAs; both contracts share it. |
| `registry::Service` (record) | `service::Record` | Frees the name that collides with the trait — the actual cause of the sixteen fully-qualified `eid::Service` uses. |
| `ServiceImpl` enum | `Kind`, inside the table | A record holds one of two contracts and has to say which; `Impl` is not a noun. |
| `tools::ping::Service`, `echo-service` | move to `service::Application` | Both buffer, `parse`, and dig the payload out of `blocks.get(&1)` — work the payload contract already did. |
| `proto::server::{LowLevelService, Application}` | `Service`, `Application` | The gRPC surface genuinely offers both doors; only the names move. |
| — | `ApplicationFactory`, `ApplicationContext`, `ServiceFactory`, `ServiceContext`, and a `factory_fn` for each | The new public currency, once per contract. |
| `services/mod.rs` (488 lines) | `service/mod.rs` + `factory.rs`, `sink.rs`, `table.rs` | The root keeps both contracts, as `cla/mod.rs` keeps `Cla`. |

### `routing`

| Today | Becomes | Why |
|---|---|---|
| `RoutingAgent::on_register(sink, node_ids)` | `routing::Context` at construction | The core change. |
| `Rib::agents` | `routing::Table` | A routing data structure must not own another subsystem's components. |
| `RibBuilder` | *deleted* | The RIB is constructed directly; agents are attached on `BpaBuilder`. |
| `RoutingAgent`, `RoutingSink`, `StaticRoutingAgent` | `routing::Agent`, `routing::Sink`, `routing::StaticAgent` | Module-relative naming. |

### Crate surface

| Today | Becomes | Why |
|---|---|---|
| `BpaRegistration` | *kept*, one method per door | Registering is one capability a BPA has, not four: `Bpa` and `RemoteBpa` implement every door or none. |
| `register_cla(name, Arc<dyn Cla>, policy, init) -> Vec<NodeId>` | `register_cla(name, Box<dyn cla::Factory>) -> cla::Result<()>` | The BPA builds and keeps what it builds: the node ids arrive in the context, the policy is set on the builder, and whatever followed registration happens in `on_register`. |
| `BpaBuilder::cla(name, init, Arc<dyn Cla>, policy)` | `BpaBuilder::cla(name, factory)` | The same two arguments at both doors. |
| Three registry builders, `PendingCla`, `ClaRegistry::pending` | *deleted* | One builder, one door into a table, one place a collision surfaces. |
| `Bpa::start()` | *unchanged* | Registers every declared component once the store is quiescent; one it cannot honour is logged and skipped. |

## What Disappears, and What Does Not

The factory pattern is often sold as "fewer types". It is not, and the honest accounting matters more than the slogan.

**Deleted outright.** Four structs — `ClaRegistryBuilder`, `ServiceRegistryBuilder`, `RibBuilder`, `PendingCla`. One field that exists only to hold a half-attached component: `ClaRegistry::pending`. Three `Drop` impls, one per subsystem sink, each unregistering a component whose sink was dropped and the routing one spawning a task to do it. Eight trait-method signatures: `on_register` on each of the four component traits loses every argument it had, and `on_unregister` on each stops being required. And one error path — `ClaRegistry::start` draining `pending` into the live map, under a comment saying a failure there is a bug rather than a config error.

**Deleted in the component crates.** Two structs that exist only to be the "after `on_register`" half of a component: `tcpclv4::Inner` and `bibe::cla::Inner`. Eight `spin::Once` late-sink cells in production code — `tcpclv4`, `bibe`'s CLA and its service, `file-cla`, `echo-service`, `tvr`, `bpa-server`'s static routing agent, and the BPA's own `StaticRoutingAgent` — plus six more in the test doubles across `bpa.rs`, `cla/registry.rs`, `dispatcher/restart.rs` and `services/registry.rs`. Every `.get().expect(…)` around them goes with them, and so does `Tcpclv4::cla_init` as a public method the embedder must remember to call.

**Added.** Per subsystem: `Factory`, `factory_fn` and `Context` — three names each in `cla` and `routing`, plus `cla::Terms`, because the settlement needs a type of its own where the declarations had been doing double duty. `service` pays twice for all three, because `Application` and `Service` are two public contracts and anything a factory touches has to exist once per contract: `ApplicationFactory`, `ApplicationContext` and `application_factory_fn`, and their three `Service`-prefixed counterparts, six names in the one module. `Table`, `Record` and `Error` stay single, at the parent, which is the measure of how far the duplication reaches: to the door, and no further. Nothing at all is added to carry an erased factory — a `Box<dyn Factory>` is a `Factory`, so the box is the erasure and there is no wrapper type to name. Nor are any argument-bundle types added: `forward`, `receive`, `on_deliver` and `on_status_notify` keep their plain parameters, and collapsing them is a separate change for a separate day.

**So the count of type names goes up.** What goes down is the number of *states* and *code paths*, which is what a reader and a test actually have to hold:

| | Today | After |
|---|---|---|
| Representations of a build-time CLA before it runs | 3 (`ClaRegistryBuilder::clas`, `ClaRegistry::pending`, `ClaRegistry::clas`) | 1 |
| Places a component is constructed | 2 (embedder, then `on_register` fills it in) | 1 (`Table::attach`) |
| Attachment code paths | 2 (builder, runtime door) | 1 |
| Types per subsystem holding components | 2 (builder, registry) | 1 (table) |
| Windows where a component exists without its sink | 1 per component kind | 0 |
| Windows where a published record has no sink | 1 (`register` publishes, then hands the sink to `on_register`) | 0 — the sink is inside the component before the record exists |
| Windows where a record is published but dying | 1 (`unregister` awaits `on_unregister`) | 1, named `Detaching`, and refused by its own error |

The added names are all *contracts* — a trait an embedder implements, a struct the BPA hands over. The deleted ones were all *states* — intermediate representations of a component mid-attachment, which every reader had to learn and every code path had to handle. Trading the second for the first is the point.

## Integration

**`hardy-proto`.** `RemoteBpa` implements `BpaRegistration` over gRPC, so a component attaches identically to a local or a remote BPA. The factory is never sent anywhere: the declarations cross the wire, the terms come back, and `build` runs on the registering side against a context whose sink is a gRPC proxy. The server translates inbound attachments into local `BpaRegistration` calls, through one `Arc<dyn BpaRegistration>` its cla, application, service and routing sub-servers all share — which is the concrete reason the two doors must not diverge, and the concrete reason the trait must stay dyn-compatible.

**Convergence layers.** `tcpclv4`, `file-cla` and `bibe` are the in-tree CLAs and the main consumers of this lifecycle; `bibe` is also a service, so it exercises both. Each loses its `Once` cell and the unwraps around it. `tcpclv4` keeps the knowledge of its transfer MRU and reports it through `Factory::init` instead of through a public `cla_init` its embedder has to remember to call.

**Storage.** Peer ids are process-local, so bundles parked against a peer's egress queue are reset at recovery rather than matched to an id that no longer means anything. Queues are storage-backed and survive a restart even though the task draining one does not; teardown closes the queue before withdrawing its routes, so the sweep that drains it cannot race a send re-entering it.

**Observability.** Component counts are gauges, and every change is gated on the owning table's own report of whether the state actually changed, so a repeated withdrawal cannot drive a gauge negative.

## Standards Compliance

RFC 9171 defines the convergence layer as an abstract adaptation service (§4.1) without specifying its interface, so nothing here is dictated by the standard. The one indirect constraint is that the BPA must express the forwarding decisions of RFC 9171 §5.4, which is why a CLA adjacency and the forwarding entry naming it are modelled as one thing.

The negotiation mirrors one the CLAs already run: RFC 9174 §4.3 settles a TCPCLv4 session's transfer MRU between two peers, and its result is what `tcpclv4` brings to the BPA in its `ClaInit`.

## Testing

- [CLA Integration Test Plan](cla_integration_test_plan.md) — CLA attachment, peer lifecycle, teardown.
- [Service Integration Test Plan](service_integration_test_plan.md) — service and application attachment and delivery.
- [Component Test Plan](component_test_plan.md) — component-level behaviour of the public surface.
- [Unit Test Plan](unit_test_plan.md) — each subsystem's internal invariants, negotiation included.
- [hardy-proto Component Test Plan](../../proto/docs/component_test_plan.md) — the same attachments across gRPC.

Negotiation is a pure function and tests as one: a `ClaInit` and a BPA configuration in, terms or a typed error out. Attachment and teardown are concurrency behaviour, so the tests that matter there are the ordering ones — a peer added concurrently with detachment, a component cancelled mid-construction, a repeated withdrawal. Each one synchronizes on the event it is about — a signal the code raises, a rendezvous, a completed shutdown — because a test that orders two operations with a sleep is testing the scheduler.

## Landing Constraints

The traits in this document are implemented outside `bpa`. `ClaAddress` appears in six crates, `cla::Cla` in seven, the service traits in six, the routing traits in six; `proto` implements all four. The CI gate is workspace-wide, so a commit that changes a trait and fixes only `bpa` does not compile.

**The unit of a change is therefore one concept applied to every crate at once, not one crate.** There is no per-crate migration order, because there is no window in which half the workspace is on the old shape — and deliberately so. A compatibility twin would create exactly that window, and the point of the change is that only one shape exists; carrying both would reintroduce, for the duration, the ambiguity about who owns a component that the design is removing.

What can be split is the change itself, along three seams. **Preparation** — the dead accessor, the error-size lint, the sinks' strong back-edges — is correct on its own terms and mergeable whether or not the rest follows; the cycle belongs here rather than later because it rewires the construction path the tables rewrite, and dissolving it afterwards means touching that wiring twice. **Renaming** carries no behaviour, so it can precede the machinery and leave every later diff written in the final vocabulary. **The machinery** moves one subsystem at a time from a registry a built component is handed to, to a table that builds it, and those are the only changes that alter what the code does. Only after all three does each implementor's deferred-initialization cell become a separate deletion in a separate crate, independent of the others.

The task list, in dependency order, is the component subsystem tranche of [`refactor_plan.md`](refactor_plan.md).

## Open Questions

**Whether the CLA address reshape rides along.** Dial-on-demand turns `cla::Address` into an opaque handle. Renaming now and reshaping later touches the same call sites twice; doing both at once enlarges this change considerably.

**Whether `routing::TableId` moves before or with this change.** `routing::Table` is the agent collection, for symmetry with `cla::Table` and `service::Table`; `routing::TableId` is already the identity of a *route* table, the FIB in `routing/table.rs`. Two unrelated meanings of "table" one path segment apart is not a tolerable end state, and the route side is the one that should move — `routing/mod.rs`'s own doc comment on `TableId` defers the question to `docs/routing_table_redesign.md`. The open part is sequencing: landing that redesign first costs a wait, landing this first means the collision exists in `main` for a while.
