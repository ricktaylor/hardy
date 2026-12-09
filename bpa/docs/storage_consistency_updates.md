# Storage Consistency Updates (DRAFT / RFC)

> **Status: draft for review.** Captures the node-state-ledger and policy-epoch design settled in the design dialogues of 2026-09-04 — the epoch as a filter-declared chain fingerprint, salted by an operator break-glass flag — and harvests the storage shutdown & recovery items from the project backlog (clean-shutdown markers, clock tamper detection). The clean-shutdown record and the recovery it decides are designed in [Recovery on Demand](storage_subsystem_design.md#recovery-on-demand-proposal); this document gives that record its home in the ledger, and owns the clock baseline and the response to a clock that has moved backwards. It amends the restart re-admission story in [`filter_subsystem_design.md`](filter_subsystem_design.md) — the "every restart conservatively re-admits everything" rule is superseded by operator-declared reevaluation — and completes the freshness story that [`policy_subsystem_redesign.md`](policy_subsystem_redesign.md) and [`routing_table_redesign.md`](routing_table_redesign.md) lean on. Of the mechanisms described here, only the per-bundle `PolicyEpoch` stamp, the persisted `route_table` / `route_key` routing inputs, and `clear_classification` exist in code today; everything else is design.

## Motivation

Three otherwise-separate needs converge on the same missing object — a durable record of facts about the store *as a whole*, rather than about any one bundle:

- **The policy epoch needs one durable ingredient.** The filter redesign settled lazy re-classification: every persisted classification value (annotation slots, `route_table` and `route_key`, later `class`) is a cache of a pure derivation, stamped with the policy epoch that produced it and re-derived when the stamp goes stale. The epoch itself is content-addressed — a digest of the chain's declared behaviour, recomputed at every startup and needing no storage (see below) — but its *operator override* is durable state: a forced reevaluation must survive restarts and crashes mid-sweep, or the sweep is silently half-applied, and the salt that expresses the override is the ingredient that needs a home.
- **Clean-shutdown detection.** The backlog's "clean shutdown markers" item: a record of whether each store was closed in order, so that restart can tell "resume" from "recover". [Recovery on Demand](storage_subsystem_design.md#recovery-on-demand-proposal) designs it; in the metadata store it needs a home.
- **Clock tamper detection.** The backlog's sibling item: detecting that the clock has moved backwards across a restart (which corrupts bundle-age and lifetime arithmetic) requires a persisted last-known-time baseline to compare against.

None of these facts is per-bundle, and the metadata schema has no home for any of them. This document gives them one.

## The node-state ledger

**A small singleton record inside the metadata store.** Each metadata-storage backend persists a tiny set of node-scoped facts alongside the bundle records it already holds — a row in SQLite/PostgreSQL, a process-scoped value in the memory backend.

**Placement inside the metadata store is fate-sharing, not convenience.** The salt is half of the epoch the stamps were issued under; the two must travel together. When an operator restores a metadata-store backup, the salt arrives with the stamps it governs and the comparison stays coherent: a forced sweep in progress at backup time resumes correctly, and no restore can silently cancel or spuriously repeat one. A sidecar file in a configuration directory can desync from a restored store, splitting the epoch from its stamps.

**Tenants and ownership split.** The ledger has four foreseen tenants of Hardy's own, with two distinct owners, and keeps other components' facts beside them:

| Fact | Owner | Crosses the storage trait? |
| --- | --- | --- |
| reevaluation salt (the policy epoch's operator override) | BPA (semantic state) | yes — typed accessors |
| clean-shutdown record | the storage implementation | as an answer only: each store says at open whether it was closed in order, and keeps the record however it likes |
| clock baseline | BPA (future) | yes, when it lands |
| store type | the storage implementation | no — checked when the store is built, before any migration |
| other components' facts (`extensions`) | each component, under its own key | no |

The BPA-owned facts cross `MetadataStorage` as narrow typed accessors, not a generic key-value bag: the ledger holds a handful of known facts, and a stringly surface on a public extension trait invites exactly the out-of-contract coupling the metadata visibility rules exist to prevent. The clean-shutdown record itself never crosses the trait: each backend, bundle-data stores included, keeps its own, in whatever representation suits its consistency mechanism. What crosses is the answer each store gives when it opens, and the shutdown call that asks it to write the record ([Recovery on Demand](storage_subsystem_design.md#recovery-on-demand-proposal)).

**One row: typed columns for Hardy's facts, one JSON column for everyone else's.** In SQLite and PostgreSQL the ledger is a single row. Each of Hardy's own facts is a typed column, so the typed accessors read and write columns, and a new fact arrives by migration as any schema change does. Facts kept by other software that uses the same database beside the node, such as a tool or a wrapper working at the database level, go in one JSON column, `extensions`. Hardy never interprets it, and it does not cross `MetadataStorage`. In PostgreSQL, for illustration:

```sql
CREATE TABLE node_ledger (
    one             BOOLEAN PRIMARY KEY DEFAULT true CHECK (one),
    store_type      TEXT    NOT NULL DEFAULT 'hardy',
    closed_in_order BOOLEAN NOT NULL DEFAULT false,
    policy_salt     BYTEA,
    clock_baseline  TIMESTAMPTZ,
    extensions      JSONB NOT NULL DEFAULT '{}'
);
```

The key column `one` can only be true, so the table holds at most one row. In SQLite `extensions` is a `TEXT` column holding JSON, read and written with SQLite's JSON functions. Three rules let several components share it:

- Each component keeps all its facts under one top-level key named for itself.
- A writer merges its key in (`jsonb_set` or `||` in PostgreSQL, `json_set` in SQLite) and never rewrites the whole document.
- A reader ignores keys it does not know.

**The row names the store's type.** `store_type` supports other variations of storage that reuse Hardy's storage crates. Such a variation can keep data of its own in the same database, and a stock build must not open that database as a plain Hardy store. Each SQL backend's builder takes the type it expects, `"hardy"` by default, and refuses a database whose ledger names another before it runs any migration. A database with no ledger yet, fresh or from before the ledger's migration, is taken as Hardy's: a builder expecting `"hardy"` carries on, and the migration writes the row with `'hardy'`, while a builder expecting any other type refuses it. A migration is fixed SQL and always writes `'hardy'`, so a variation converts a database by setting the type once Hardy's migrations have run. A build from before the ledger refuses such a database anyway, because its schema history check finds a migration it does not know.

**Trait additions are non-breaking, and degradation is graceful *and correct*.** The accessors get default implementations that signal "unsupported". A backend without a durable ledger loses nothing on the automatic path — the chain fingerprint needs no storage at all — and degrades only the operator override: a forced reevaluation holds only while the flag stays set (each flagged start mints a fresh in-memory salt), rather than persisting on its own until the sweep drains. Durability is an upgrade a backend opts into, never a correctness precondition, and out-of-tree backends keep compiling.

## The policy epoch — a fingerprint of the chain, salted by the operator

The per-bundle side is already settled and partly built ([`filter_subsystem_design.md`](filter_subsystem_design.md), "Restart re-admission"): each bundle's classification group carries the `PolicyEpoch` it was last derived under, a mismatch against the current epoch triggers lazy re-derivation at the Dispatch block, and zero is reserved so that records from before the mechanism (or with the field elided) are always stale. This document settles the other side: what the current epoch *is*, and when it changes.

**The epoch is a fingerprint of the running chain, declared by the filters themselves.** The question "has this filter's behaviour changed in any way that matters?" is answerable only by the filter's author — no other party can see inside a closed classifier — so the declaration rides the code that changes: every registered input filter supplies a behaviour version, and the engine folds those versions, the chain order (last-writer-wins makes order behaviour-relevant), the hook structure and slot registrations, and the config-gated built-ins' settings into one stable 64-bit digest, using a fixed platform-stable hash (never the standard library's per-process randomly-keyed one). The digest is a pure function of the running chain: recomputed identically at every startup, it needs no storage, no bump protocol, and no ordering discipline. This is the honest key for what the classification group already is — a cache of a pure derivation, keyed by a digest of the deriving function, the build-system action-key shape — and it makes policy changes self-announcing: the stock `[classes]` provider declares the hash of its compiled rule set, so editing classification configuration reevaluates stored bundles with no operator action at all. It also makes reverts free: a bundle classified under chain *F* that sat parked through a chain-*G* era reads as fresh again when the deployment reverts to *F*, correctly, because its cached classification really is *F*'s output. The author guidance is one sentence, recorded in the registration rustdoc: version the *behaviour*, not the build — a filter that declares its crate version reevaluates the world on every release; the rule-hash is the model.

**An unversioned filter means "assume changed".** The declaration defaults to unversioned, and an unversioned filter poisons the composite with a per-boot value: a chain containing one drops that deployment to conservative reevaluate-every-restart — the filter doc's original rule, safe by default — and precision becomes an upgrade each filter earns by declaring itself. The opposite default (some stable constant) would silently convert every forgotten version bump into stale classification, which is the failure this mechanism exists to prevent.

**The operator keeps a break-glass lever, and it is the one durable thing: the salt.** The lookup epoch is a digest of (chain fingerprint, salt). The salt lives in the node-state ledger and changes only when the operator passes the `reevaluate_policy` flag — the database-upgrade idiom — which rotates and persists it, making every stored bundle stale at once regardless of what the filters declared. This covers the two honest residuals of self-declaration: an author who shipped a behaviour change without bumping their version, and reevaluation forced for its own sake (suspected corruption, belt-and-braces after an incident). The salt must be durable because the override's promise must survive restarts: a salt mixed in for one boot only would revert on the next start, and bundles the forced sweep had not yet reached would silently read fresh again — a half-applied sweep with no record that one was in flight.

The filter doc's original rule — bump on *every* restart, because behaviour-change detection is impossible — is thereby resolved rather than merely replaced: detection was being asked of the wrong party. It is impossible for the platform and trivial for the author. Self-declaration keeps the old conservatism as the *default* (unversioned filters retain it) instead of the only mode, and shrinks the operator's obligation from "know when to reevaluate" to "hold the break-glass flag". The accepted residual is stated plainly: a behaviour change shipped without a version bump leaves stored bundles stale until the operator notices and pulls the flag — the same failure the release-notes obligation carried, relocated to a code-review-visible constant beside the code that changed.

**Crash safety is four small properties, not a protocol.**

- **Recomputation, not recovery.** The fingerprint half of the epoch is derived from the running chain at every start. A crash cannot desync it from the policy it describes, because they are not separate facts.
- **Rotate-before-use.** The salt is the only durable write and carries the only ordering rule: a flagged start persists the rotated salt *before any bundle is processed*, so no stamp is ever issued under a salt that did not survive.
- **Single-record atomicity.** A stamp and the classification it guards live in one metadata record, mutated in memory and persisted in one write — a crash leaves either the old coherent record or the new one, never a fresh stamp over stale values.
- **Interrupted sweeps resume by construction.** A crash mid-reevaluation leaves some records re-stamped with the new epoch and the rest still carrying the old one. Every subsequent start recomputes (or re-reads) the same new epoch, so the stragglers still mismatch and the sweep simply continues, lazily, across any number of restarts until it drains. Nothing records "a sweep is in progress" because nothing needs to: the stamps themselves are the progress ledger.

**Restart already is the sweep.** No walk machinery is added. Every recovered population re-enters `process_bundle` on its own existing trigger — the restart walk re-dispatches checkpointed bundles directly, transfer checkpoints reset to Waiting and follow through the waiting poll, delivery checkpoints re-park as `WaitingForService`, which transits when its service re-registers, fragments via the reassembly poll. The staleness check sits at the top of `process_bundle`, upstream of every consumer of classification on the re-entry paths (the route lookup, the class read), so laziness is sound: no decision is ever taken on a stale cache. A fresh CLA arrival routed at the ingress gate, or an origination routed at its door, needs no check: its classification was computed moments earlier under the current policy. Fresh arrivals are stamped with the current generation when their input chain runs, so they never pay a spurious re-derivation at their first re-dispatch.

**Rejected alternatives**, and why:

- **A per-lookup re-derivation hook** (a "Forward Classifier" re-running key selection at every dispatch entry) was litigated in the routing dialogue and dropped: it cannot actually escape the epoch — its inputs are annotation slots, which are themselves epoch-stamped caches, so it re-derives stale values deterministically — and it forks the one-classification-pass model while paying chain cost on the waiting-sweep hot path. See [`routing_table_redesign.md`](routing_table_redesign.md).
- **A standing generation number in configuration.** Durability for free (the config file), but it makes the epoch a value the operator must manage and never reuse; a one-shot imperative flag has no reuse hazard and matches the existing upgrade idiom. Its content-hash variant returns in the settled design at the correct locus — declared by each filter over its own rules, rather than computed by the operator over configuration files.
- **An operator-declared counter as the *only* trigger** (this dialogue's interim ruling). Workable, but it relocates the unanswerable question to the party least equipped to answer it: the operator must learn from release notes what the filter author already knew. It survives demoted, as the salt behind the break-glass flag.
- **Deriving the generation by scanning stamps** (`max + 1`). Unsound: when the newest-stamped bundles all depart, the scan rolls the generation back, and stragglers classified under genuinely old policy read as fresh.
- **A node-local counter outside the store** (state file beside the config). Breaks fate-sharing with restored backups, as above.

**What this settles for routing.** With the epoch durable and operator-declared, the routing lookup's inputs are persisted classification like everything else in the group — honest caches under the stamp, re-derived by the same lazy pass. The lookup resolves `{table, key}` entirely from the bundle's record — `route_table.unwrap_or(default)`, `route_key.unwrap_or(destination)`, both freshened by the Dispatch-block check before any consumer reads them. No separate lookup-time classification seat exists, no `ClassPolicy` property feeds the lookup, and the RIB reads no policy — the record is its only input ([`routing_table_redesign.md`](routing_table_redesign.md)).

## Clean-shutdown detection

In SQLite and PostgreSQL the clean-shutdown record of [Recovery on Demand](storage_subsystem_design.md#recovery-on-demand-proposal) is the ledger row's `closed_in_order` column. That section designs the record, when recovery runs and what it reports; this one records only how it meets the epoch.

**Skipping the walk cannot break the epoch.** The staleness check lives at `process_bundle`, not inside the restart walk, so a start that skips the walk changes nothing about re-derivation: whatever moves, transits; whatever transits, gets checked. The two mechanisms compose without either knowing the other exists.

## Clock tamper detection — the third tenant

Bundle lifetime arithmetic trusts the local clock; a clock that moves backwards across a restart can resurrect expired bundles or extend lifetimes, and one that leaps forward can mass-expire traffic in custody. Detection requires only a persisted baseline — the ledger records a recent wall-clock high-water mark, and a start that finds `now` before the baseline knows the clock has been tampered with or lost. The response is to warn and carry on. A node whose clock may be wrong at every power-up, one with no battery-backed clock, loses more by refusing to store bundles than a stale clock costs it. Detection is the BPA's alone, from the baseline in the ledger. No store checks the clock: the local-disk store's recovery walk decides by file name, not file time, so a clock that steps backwards can no longer make it report nothing ([localdisk-storage design](../../localdisk-storage/docs/design.md#recovery-independent-of-the-clock)).

## Integration

- **The filter registration surface** gains the behaviour-version declaration for input filters (the kinds whose outputs persist — Classifiers and Verifiers; egress Rewriters persist nothing and declare nothing), defaulting to unversioned. The stock `[classes]` provider declares its rule-set hash.
- **`MetadataStorage`** gains the typed ledger accessors for the BPA-owned facts (the salt now; the clock baseline later), with default-unsupported implementations (the graceful-degradation contract above). SQLite, PostgreSQL, and the in-memory backend implement them. Both storage traits also gain the answer at open and the shutdown call of [Recovery on Demand](storage_subsystem_design.md#recovery-on-demand-proposal), which every backend implements, bundle-data stores included.
- **The SQLite and PostgreSQL builders** gain the store type they expect, `"hardy"` by default, and refuse a database whose ledger names another before running any migration.
- **The Builder/config** gains the `reevaluate_policy` flag. Startup ordering is the one rule: store online → compute the chain fingerprint, read the salt (rotate-and-persist if flagged; per-boot if unsupported) → the resolved epoch reaches the engine before recovery and bundle processing begin.
- **The filter engine** computes the composite digest at build, holds the epoch for the run, and performs the Dispatch-block check and stamp-at-classification; the re-derivation pass itself (provenance-selected input chain, bounded head read from storage per [`streaming_pipeline_design.md`](streaming_pipeline_design.md)) is the already-settled Phase 3 machinery, unchanged.
- **Document amendments carried by this design**: the filter doc's re-admission section (restart no longer auto-bumps; the stamp is an opaque digest compared by equality, not a monotonic counter; the version-the-behaviour guidance), and the routing/policy docs' key-selection paragraphs (the persisted `route_key` cache under the epoch, in place of both the original derive-once wording and the interim lookup-time framing).

## Open questions

1. **Runtime policy pushes.** When the centralized policy manager lands, a push that swaps the agent classifier's rule snapshot changes that classifier's declared version, and the engine recomputes the composite with no ledger write — lazy convergence follows automatically. Whether the engine re-reads declarations dynamically or the push drives an explicit recompute, and the push protocol's version encoding, are the policy tranche's questions.
2. **Accessor and declaration shape.** Per-fact ledger methods versus one small node-state struct; whether the salt is opaque bytes or a bare integer at the trait surface; per-filter version method versus a registration parameter; and the fixed digest algorithm.

## Related documents

- [`filter_subsystem_design.md`](filter_subsystem_design.md) — the classification group, the per-bundle `PolicyEpoch` stamp, restart re-admission and the bounded head read; its every-restart-bumps rule is superseded by this document
- [`policy_subsystem_redesign.md`](policy_subsystem_redesign.md) — the `ClassPolicy` snapshot, class membership as the one persisted classification fact, the policy manager whose pushes will drive runtime bumps
- [`routing_table_redesign.md`](routing_table_redesign.md) — the `{table, key}` lookup decomposition this document's epoch ruling completes
- [`streaming_pipeline_design.md`](streaming_pipeline_design.md) — the sequential `load` whose early receiver drop implements the bounded head read
- [`storage_subsystem_design.md`](storage_subsystem_design.md#recovery-on-demand-proposal) — Recovery on Demand: the clean-shutdown record, when recovery runs, and what it reports
- [`localdisk-storage/docs/design.md`](../../localdisk-storage/docs/design.md#recovery-independent-of-the-clock) — the local-disk store's `.clean` mark and its clock-independent recovery walk
