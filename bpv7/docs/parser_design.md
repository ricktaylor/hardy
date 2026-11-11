# bpv7 Parse & Validation Pipeline Design

How `hardy-bpv7` turns received wire bytes into a validated, optionally-rewritten bundle, and why the work is split the way it is. This is also the canonical reference for the `§A`–`§E` section labels the code carries (`A1`/`A2`/`A3`, `B`/`B6`, `C7`, `C8`, `D`, `E`).

## Design Goals

The pipeline turns untrusted wire bytes into a validated bundle while keeping three concerns strictly separated, so the BPA ingress path, the CLI tools, the fuzz harness, and the integration tests all share one implementation rather than each re-deriving it.

- **Wire truth vs operational meaning.** bpv7 decides only what the bytes *are* — structure and BPSec validity. What they *mean* operationally — hop-limit enforcement, which failures should reject a bundle, whether to accept or merely verify a security operation — is the consumer's business. Keeping that line sharp is what lets bpv7 be reused unchanged by very different callers.
- **Mechanism, not policy.** The validation helpers are fact-producers: they report outcomes (decrypted / NoKey / decrypt-failed, block coverage, unsupported-block classification) and never themselves decide accept-or-reject. The consumer layers policy on top of the facts. None changes a byte of the bundle, though `Parsed::check` records what it learns in the parse it checks.
- **Composability.** Each of the four stages below is an entry point a caller uses on its own (`parse::parse`, `Parsed::classification`, `Parsed::check`, `rewrite::apply_rewrites`). The keyed steps (§B, §C8, §C7) are private to `Parsed::check`, so callers get their required ordering from that one entry point rather than re-composing it (and diverging).

## Architecture Overview

A bundle moves through four stages, lowest to highest. The lower three are pure bpv7 mechanism; policy sits above them in the consumer, primarily the BPA's keyed parse pipelines (`bpa/src/bundle/parse.rs`).

1. **Structural parse** (`parse::parse`) — keyless. Decodes the CBOR into a `Bundle` (primary block plus a map of canonical blocks), the BPSec OperationSets, and the Previous Node, Bundle Age and Hop Count blocks (`Parsed::per_hop`): the value of each one no BCB covers, and the BCB that covers each of the others, rejecting one whose data does not decode (RFC 9171 §5.6 Step 3), and a bundle without a creation time that carries no Bundle Age block (§4.4.2). Having no keys, it cannot read the target list of a BCB-encrypted BIB, so it conservatively marks every block such a BIB *might* cover as "maybe covered": the BCB-covered blocks but a Previous Node or Bundle Age block (see *Eager "maybe" coverage*).
2. **Keyless classification** (`Parsed::classification`, in `finish`) — §A: the blocks this node cannot process, `Type::Unrecognised` blocks (A1), BCBs (A2) and plaintext BIBs (A3) with an unsupported security operation, classified by their flags, with the deletion one of them may demand.
3. **Keyed check** (`bpsec::checks`, `Parsed::check`) — the §B–§C steps: the security operations checked in this node's roles on each block, the acceptor's decryption, §B by necessity and §C8, the verifier's decryption of its own block into the cache, §C8, and the integrity checks, §C7, in one pass.
4. **Rewrite application** (`rewrite::apply_rewrites`) — §E: applies block removals and canonical re-emits through the BPSec-aware editor cascade, returning the new wire bytes.

The §-sections, in execution order:

| § | Stage | Keys? | What it establishes |
|---|---|---|---|
| A1 / A2 / A3 | classify unrecognised blocks / unsupported BCBs / unsupported BIBs | no | which blocks this node cannot process (delete/report facts; a hard error on `delete_bundle_on_failure`). An unrecognised block (A1) is every receiver's; an unsupported security operation (A2, A3) is its acceptor's, which `check` records as `Unsupported` outcomes, never processed, and which elsewhere travels untouched |
| B | decrypt & validate the BCB-encrypted BIBs under a BCB from an accepted block's security source | yes | the real targets of those BIBs, replacing "maybe" coverage |
| B6 | resolve residual "maybe" coverage | no | finalised coverage of a block under a BCB from an accepted block's source, once every encrypted BIB under that source's BCBs is accounted for, and of every block once every encrypted BIB is |
| C8 | decrypt the blocks the consumer accepts, the per-hop blocks at a receiver | yes | plaintext block bodies in the cache (or NoKey / decrypt-failed) |
| C7 | verify every BIB | yes | the integrity of each covered block |
| D | decode the per-hop blocks §C8 decrypted | reads the cache | their values in `Parsed::per_hop`, and a bundle without a creation time whose Bundle Age stays encrypted, for lack of a key or under a BCB in an unsupported security context, refused |
| E | apply rewrites | yes | the rewritten wire bytes |

The letters are stage *names*, not a strict numeric sequence — the numbering is historical (from the original step list), which is why `C8` runs before `C7`.

## Key Design Decisions

### Policy-free fact-producers

`bpsec::checks` returns facts rather than verdicts because the same security outcome means different things to different callers: at BPA ingress a block that fails to decrypt may mean "drop the corrupt block", at delivery it means "drop the bundle", and in the fuzz harness it means nothing at all. Encoding any one of those choices into bpv7 would force the others to work around it. Returning the raw outcome (and leaving `accept`/`reject`/`ignore` to the caller) is also what enables the BPA's Verifier/Acceptor role model. The check changes no byte of the bundle: what it learns, the coverage an encrypted BIB reveals and the plaintext it decrypts, it writes into its own `Parsed` (`check` takes `&mut self`), so a later pass over the same parse reads it rather than decrypting again.

No policy verdict is bpv7's. A failed target is discarded, but a bundle cannot lose its primary block, its payload (RFC 9171 §4.1), or, without a creation time, its Bundle Age (§4.4.2): the consumer deletes the bundle for those, as their fate, from the same outcomes; bpv7 records them. A Bundle Age that stays encrypted on a bundle without a creation time, for lack of a key or because its BCB is in a security context this node does not support, is no policy matter: the bundle breaks RFC 9171 (§4.4.2, §5.4, §5.5) at this node, so `Parsed::check` refuses it with `Error::MissingBundleAge`, as the parse refuses one without the block.

### Eager "maybe" coverage, resolved after decryption

The structural parser cannot read a BCB-encrypted BIB's target list, so at parse time it cannot determine which blocks that BIB covers. Rather than fail, guess, or demand keys at the structural layer, it marks every candidate `BibCoverage::Maybe` but a Previous Node or Bundle Age block, which no valid bundle has under an encrypted BIB (only the forwarder that inserted one can source an operation on it, and RFC 9172 §3.9 forbids it a BIB and then a BCB on one target), so a reader without the BIB's key treats either as covered by none; §B, run by the BIB's acceptor, then decrypts the BIB and rewrites those marks to the real `BibCoverage::Some(bib)`, and §B6 collapses a leftover `Maybe` to `None` once every encrypted BIB that could cover the block is resolved: those under a BCB from the block's own BCB's source, since only such a BIB covers it in a valid bundle (RFC 9172 §3.9), or, for a block under a BCB from a source §B did not read, every encrypted BIB. A node that is not the BIB's acceptor leaves it encrypted and the marks in place: RFC 9172 §3.9 forbids checking a BIB that is the target of a BCB. An editor given a key source (`Editor::with_key_source`) resolves a `Maybe` itself when an operation meets one, decrypting the encrypted BIBs until one lists the block. The practical consequence is a safety rule: a `Maybe` block must not be removed before resolution, because a still-hidden BIB might depend on it.

### Execution order §B → §C8 → §C7

Verification (§C7) reads plaintext recovered earlier: encrypted BIB bodies from §B and encrypted blocks from §C8, through the one cache (`bpsec::Decrypted`) that the decryptions fill and the integrity checks read. Because a BIB may cover an encrypted block, decryption has to precede verification, so `Parsed::check` runs them in that order in one pass, over the roles the consumer names by block number (`bpsec::Roles`), confidentiality's role deciding how a block is decrypted, as an acceptor's with the blocks coupled to it or as a verifier's alone, and an integrity role, either one, which BIB operations are checked; the call's `others` is this node's roles on every block the map does not name, so a verifier of everything readable names none. §B runs only by necessity: when a block this node accepts, or verifies for confidentiality and checks for integrity, is BCB-covered beside an encrypted BIB, which may carry an operation on it (on a Previous Node or Bundle Age block, only in an invalid bundle, which the decryption proves and the check records as conflicting). Which blocks a node accepts is the consumer's to say: the BPA's header pass names every Previous Node and Bundle Age block and a Hop Count it holds the key for, and its admission checks name the blocks its filters announce, known after the header pass; a caller inspecting the bundle with its user's keys removes the encryption it accepts with `BPSecEditor::remove_encryption`, which decrypts and checks the BIBs coupled to it.

### Extension-field decode (§D)

A Previous Node, Bundle Age or Hop Count block's data is wire truth as far as RFC 9171 §4.4 defines it, so the parse decodes the plaintext ones once, into `Parsed::per_hop` beside the `Bundle`, and rejects data that does not decode. For an encrypted one it records the BCB that covers it (`ExtensionBlock::Encrypted`). What the values mean, the hop limit, the expiry, the previous node to reflect to, is the consumer's. A block §C8 decrypts is decoded by `Parsed::check` (§D) with the parse's own decoder, `PerHopFields::decode`, so `Parsed::per_hop` holds its value from then on.

### The keyless / keyed seam

Classification (§A), run in `finish`, and the per-OperationSet structural checks (`bpsec::{bib,bcb}::OperationSet::check`) need no keys and are the structural parser's; decrypt/verify (§B/§C7/§C8) and the edit cascade need a `KeySource`. Splitting helpers at that key boundary means a caller can run the keyless checks with no key material at all, and the structural parser and the keyed pass can share one source of truth for the structural rules.

## Integration

bpv7 supplies the mechanism; the BPA's `bundle::parse` module (`bpa/src/bundle/parse.rs`) composes it with BPA policy — the NoKey disposition, which failures reject, the §D field cache, and the status-report reason mapping. The bpv7 CLI tools (`bpv7/tools`), the fuzz harness (`bpv7/fuzz`), and the integration tests (`bpv7/tests`) compose the same sections for their own purposes. The BPSec edit cascade that §E drives lives in `bpsec::edit`, layered over the keyless `editor`.

## Standards Compliance

- **RFC 9171** — bundle and block structure, and the canonical-form rules (deterministic CBOR with indefinite-length items permitted) the structural parse enforces.
- **RFC 9172** — BPSec processing. §3.8 (a BCB targeting a BIB must share a target with it) and §3.9 (a BIB whose target is BCB-encrypted must itself be BCB-encrypted) are enforced per-OperationSet in §B and the structural checks; the §5.1.1 failure handling is a *policy* applied by the consumer to the §B/§C8 facts, not by bpv7.
- **RFC 9173** — the BCB-AES-GCM and BIB-HMAC-SHA2 security contexts whose decrypt/verify operations §B, §C7, and §C8 drive.

## Testing

- `bpv7/tests/parse.rs` — the structural parser's public-API acceptance and rejection decisions on wire bytes (truncation, trailing data, canonical-form rules, CRC types).
- `bpv7/tests/checks.rs` — §A–§E pipeline composition and the BPSec removal cascade.
- `bpv7/tests/rfc9173.rs` — RFC 9173 security-context test vectors (sign / encrypt / verify / decrypt).
- `bpv7/fuzz` — structural and validation fuzzing with a rewrite-convergence assertion.
