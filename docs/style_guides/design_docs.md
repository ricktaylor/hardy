# Design Document Style Guide

**Scope.** The per-crate design documents, which record architectural decisions and their rationale for engineers who need to understand the system conceptually before reading the implementation. Read it when writing or updating one.

## What belongs

### DD1 MUST record the design goals and constraints that shaped the implementation

### DD2 MUST record each key architectural decision and the alternatives considered

### DD3 MUST describe the conceptual model: how components interact, the data flows, and the trust boundaries

### DD4 MUST state the trade-offs: what was sacrificed for what benefit

### DD5 MUST describe how the crate integrates with the other crates in the system

### DD6 MUST explain how RFC and specification requirements influenced the design and how they were interpreted

### DD22 MUST write every section of the template, in its order

The template is [templates/design_doc.md](templates/design_doc.md). Follow its order and drop a section that does not apply; no stub lines.

## What does not belong

API reference material, usage examples, and exhaustive enumerations belong in rustdoc.

### DD7 MUST NOT include API reference material

**Don't.** Document struct fields, enum variants, or method signatures.

### DD8 MUST NOT include code snippets showing how to call APIs

Examples that clarify a concept are covered by DD15.

### DD9 MUST NOT include exhaustive lists

**Don't.** List every error type, every flag bit, or every field.

### DD10 MUST NOT include implementation details that do not reflect architectural choices

## Sources

### DD11 SHOULD consult the RFC references and use the specifications' precise language

The RFC references are in `references/ietf/` at the workspace root (the directory containing this repository's checkout). Use the specifications' language when describing protocol behaviour, message formats, or compliance requirements.

### DD12 SHOULD ask the maintainer when the design intent is unclear from the code

Do not guess or document assumptions that may be incorrect.

## Writing

### DD13 SHOULD write complete sentences, each carrying one point

### DD14 SHOULD explain the rationale for every recorded decision

### DD15 SHOULD use concrete examples to clarify a concept, not as API documentation

### DD16 SHOULD cite the section number when linking to an RFC

**Why.** Section numbers give traceability.

### DD17 SHOULD use bullets for lists and paragraphs for rationale

Bullets suit lists of items, options, or requirements; each bullet is a complete thought, not a terse fragment. Rationale and explanations typically read better as paragraphs.

## Reader

### DD18 SHOULD write for a reader familiar with DTN/BPv7 concepts such as the bundle protocol, EIDs, CLAs, and BPSec

### DD19 SHOULD explain a Rust idiom briefly when it is central to a design decision

The reader may have limited Rust experience. When a Rust concept (traits, lifetimes, closures) is integral to a decision, say what the concept achieves rather than assuming the idiom is understood.

**Do.** When writing "we use closures for structural integrity", briefly explain what the closures achieve.

### DD20 SHOULD compare to C, C++, or Java patterns where that clarifies

**Why.** The reader likely has a C, C++, or Java background.

## Test plans

### DD21 MUST link to test plans and MUST NOT duplicate their content

**Do.**

```markdown
## Testing

- [Unit Test Plan](unit_test_plan.md) - brief description of scope
- [Fuzz Test Plan](fuzz_test_plan.md) - brief description of scope
```

## Checklist

- [ ] Are the template's sections present in its order, with any that does not apply dropped rather than stubbed? (DD22)
- [ ] Does every recorded decision carry its rationale? (DD14)
- [ ] Is there no API reference, usage snippet, exhaustive list, or non-architectural implementation detail? (DD7, DD8, DD9, DD10)
- [ ] Was unclear design intent raised with the maintainer rather than guessed? (DD12)
- [ ] Are standards described in the specifications' own language, with RFC links carrying section numbers? (DD11, DD16)
- [ ] Is every sentence complete and carrying one point, with bullets only for lists and paragraphs for rationale? (DD13, DD17)
- [ ] Is every Rust idiom central to a decision briefly explained? (DD19)
- [ ] Are test plans linked rather than duplicated? (DD21)
