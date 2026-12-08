# DTN Implementation Ping Benchmark

_Generated 2026-12-08 18:11:40 by `tests/interop/run_all.sh` — do not edit by hand._

| Implementation | Version | Min | Avg | Max | Stddev | Loss | Pings | vs Hardy |
|----------------|---------|-----|-----|-----|--------|------|-------|----------|
| Hardy | v0.2.0-708-gc849cd65 | 1ms 538us 185ns | 2ms 651us | 7ms 87us 803ns | 1ms 361us | 0% | 20/20 | baseline |
| dtn7-rs | v0.21.0-20-g7e2ae44 | 41ms 707us 902ns | 43ms 691us | 46ms 584us 580ns | 1ms 316us | 0% | 20/20 | 1648% (slower) |
| HDTN | v3.0.0 | 41ms 823us 378ns | 43ms 863us | 46ms 396us 131ns | 1ms 321us | 0% | 20/20 | 1654% (slower) |
| DTNME | 1cbc081 (declared: 1.3.3-2026-10-05) | 41ms 689us 107ns | 45ms 464us | 50ms 508us 255ns | 2ms 655us | 0% | 20/20 | 1714% (slower) |
| ION | ion-open-source-4.2.0 (declared: 4.2.0) | 2ms 537us 591ns | 3ms 517us | 7ms 949us 215ns | 1ms 111us | 0% | 20/20 | 132% (slower) |
| ud3tn | v0.15.2 | 43ms 494us 243ns | 45ms 985us | 48ms 403us 646ns | 1ms 137us | 0% | 20/20 | 1734% (slower) |
| NASA cFS | cFS=v7.0.1 bpnode=v7.0.5 bplib=v7.0.5 | 2ms 249us 200ns | 7ms 459us | 12ms 140us 53ns | 2ms 883us | 0% | 20/20 | 281% (slower) |
| Unibo-BP | f1337d3 (declared: 1.0.0) | 41ms 695us 27ns | 43ms 971us | 47ms 298us 311ns | 1ms 400us | 0% | 20/20 | 1658% (slower) |
| ESA-BP | not built | - | - | - | - | No source | - | - |

## Results per direction

| Implementation | Test | Direction | Result | Verdict |
|----------------|------|-----------|--------|---------|
| Hardy | 1 | bp pings the Hardy echo node | PASS | pass |
| dtn7-rs | 1 | Hardy pings dtn7-rs | PASS | pass |
| dtn7-rs | 2 | dtn7-rs pings Hardy | PASS | pass |
| HDTN | 1 | Hardy pings HDTN | PASS | pass |
| HDTN | 2 | HDTN pings Hardy | PASS | pass |
| DTNME | 1 | Hardy pings DTNME | PASS | pass |
| DTNME | 2 | DTNME pings Hardy | FAIL | known failure |
| ION | 1 | Hardy pings ION via STCP | PASS | pass |
| ION | 2 | ION pings Hardy via STCP | PASS | pass |
| ud3tn | 1 | Hardy pings ud3tn via MTCP | PASS | pass |
| ud3tn | 2 | ud3tn pings Hardy via MTCP | PASS | pass |
| NASA cFS | 1 | Hardy pings cFS via STCP | PASS | pass |
| NASA cFS | 2 | cFS pings Hardy via ping_app | PASS | pass |
| Unibo-BP | 1 | Hardy pings Unibo-BP | PASS | pass |
| Unibo-BP | 2 | Unibo-BP pings Hardy | PASS | pass |

## Notes

- **Pings**: Received/Transmitted count
- **vs Hardy**: Percentage relative to Hardy baseline (100% = same, >100% = slower)
- **Verdict**: Known failures are listed, with their reasons, in `KNOWN_FAILURES` in `tests/interop/lib/gate.sh`
- Hardy, dtn7-rs, HDTN, DTNME, Unibo-BP use TCPCLv4; ud3tn uses MTCP; ION, ESA-BP, NASA cFS use STCP via client CLA
- All implementations, including the Hardy baseline, run in Docker on the pinned trixie base, so container/bridge overhead is common to every row
- The TCPCLv4 rows are directly comparable; MTCP/STCP rows carry an extra mtcp-cla bridge hop, so 'vs Hardy' reflects transport as well as implementation for those
