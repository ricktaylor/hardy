# DTN Implementation Ping Benchmark

_Generated 2026-12-11 12:10:57 by `tests/interop/run_all.sh` — do not edit by hand._

| Implementation | Version | Min | Avg | Max | Stddev | Loss | Pings | vs Hardy |
|----------------|---------|-----|-----|-----|--------|------|-------|----------|
| Hardy | v0.2.0-747-gc9cef751 | 1ms 717us 250ns | 4ms 183us | 13ms 87us 849ns | 2ms 516us | 0% | 20/20 | baseline |
| dtn7-rs | v0.21.0-20-g7e2ae44 | 41ms 444us 171ns | 44ms 41us | 47ms 178us 994ns | 1ms 682us | 0% | 20/20 | 1052% (slower) |
| HDTN | v3.0.0 | 41ms 629us 745ns | 44ms 303us | 48ms 832us 208ns | 1ms 972us | 0% | 20/20 | 1059% (slower) |
| DTNME | 1cbc081 (declared: 1.3.3-2026-10-05) | 42ms 661us 922ns | 45ms 264us | 52ms 743us 716ns | 2ms 700us | 0% | 20/20 | 1082% (slower) |
| ION | ion-open-source-4.2.0 (declared: 4.2.0) | 2ms 739us 80ns | 4ms 330us | 7ms 648us 87ns | 1ms 296us | 0% | 20/20 | 103% (slower) |
| ud3tn | v0.15.2 | 43ms 659us 406ns | 46ms 648us | 49ms 837us 387ns | 1ms 989us | 0% | 20/20 | 1115% (slower) |
| NASA cFS | cFS=v7.0.1 bpnode=v7.0.5 bplib=v7.0.5 | 3ms 23us 324ns | 8ms 85us | 14ms 277us 941ns | 2ms 955us | 0% | 20/20 | 193% (slower) |
| Unibo-BP | f1337d3 (declared: 1.0.0) | 42ms 635us 47ns | 44ms 866us | 46ms 887us 696ns | 1ms 411us | 0% | 20/20 | 1072% (slower) |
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
| DTNME | 2 | DTNME pings Hardy | PASS | pass |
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
