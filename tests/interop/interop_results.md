# DTN Implementation Ping Benchmark

_Generated 2026-12-08 16:22:55 by `tests/interop/run_all.sh` — do not edit by hand._

| Implementation | Version | Min | Avg | Max | Stddev | Loss | Pings | vs Hardy |
|----------------|---------|-----|-----|-----|--------|------|-------|----------|
| Hardy | v0.2.0-705-g8b965c62 | 1ms 302us 783ns | 1ms 987us | 5ms 996us 489ns | 872us | 0% | 100/100 | baseline |
| dtn7-rs | v0.21.0-20-g7e2ae44 | 41ms 332us 354ns | 43ms 709us | 48ms 607us 694ns | 1ms 604us | 0% | 100/100 | 2199% (slower) |
| HDTN | v3.0.0 | 41ms 504us 339ns | 43ms 790us | 49ms 385us 732ns | 1ms 673us | 0% | 100/100 | 2203% (slower) |
| DTNME | 1cbc081 (declared: 1.3.3-2026-10-05) | 41ms 792us 655ns | 45ms 560us | 54ms 56us 827ns | 2ms 412us | 0% | 100/100 | 2292% (slower) |
| ION | ion-open-source-4.2.0 (declared: 4.2.0) | 2ms 414us 355ns | 3ms 654us | 12ms 705us 500ns | 1ms 391us | 0% | 100/100 | 183% (slower) |
| ud3tn | v0.15.2 | 43ms 133us 963ns | 46ms 195us | 53ms 668us 284ns | 2ms 48us | 0% | 100/100 | 2324% (slower) |
| NASA cFS | cFS=v7.0.1 bpnode=v7.0.5 bplib=v7.0.5 | 1ms 865us 435ns | 7ms 297us | 15ms 589us 319ns | 3ms 183us | 0% | 100/100 | 367% (slower) |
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

## Notes

- **Pings**: Received/Transmitted count
- **vs Hardy**: Percentage relative to Hardy baseline (100% = same, >100% = slower)
- **Verdict**: Known failures are listed, with their reasons, in `KNOWN_FAILURES` in `tests/interop/lib/gate.sh`
- Hardy, dtn7-rs, HDTN, DTNME use TCPCLv4; ud3tn uses MTCP; ION, ESA-BP, NASA cFS use STCP via client CLA
- All implementations, including the Hardy baseline, run in Docker on the pinned trixie base, so container/bridge overhead is common to every row
- The TCPCLv4 rows are directly comparable; MTCP/STCP rows carry an extra mtcp-cla bridge hop, so 'vs Hardy' reflects transport as well as implementation for those
