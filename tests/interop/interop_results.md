# DTN Implementation Ping Benchmark

_Generated 2026-12-09 17:07:53 by `tests/interop/run_all.sh` — do not edit by hand._

| Implementation | Version | Min | Avg | Max | Stddev | Loss | Pings | vs Hardy |
|----------------|---------|-----|-----|-----|--------|------|-------|----------|
| Hardy | v0.2.0-723-g4bc7f798 | 1ms 877us 47ns | 3ms 728us | 12ms 384us 787ns | 2ms 715us | 0% | 20/20 | baseline |
| dtn7-rs | v0.21.0-20-g7e2ae44 | 41ms 607us 322ns | 43ms 727us | 48ms 28us 162ns | 1ms 498us | 0% | 20/20 | 1172% (slower) |
| HDTN | v3.0.0 | 41ms 416us 598ns | 44ms 84us | 49ms 766us 735ns | 2ms 44us | 0% | 20/20 | 1182% (slower) |
| DTNME | 1cbc081 (declared: 1.3.3-2026-10-05) | 42ms 189us 431ns | 45ms 630us | 54ms 996us 838ns | 3ms 9us | 0% | 20/20 | 1223% (slower) |
| ION | ion-open-source-4.2.0 (declared: 4.2.0) | 2ms 806us 949ns | 4ms 239us | 7ms 121us 704ns | 1ms 319us | 0% | 20/20 | 113% (slower) |
| ud3tn | v0.15.2 | 43ms 567us 774ns | 45ms 994us | 49ms 165us 699ns | 1ms 654us | 0% | 20/20 | 1233% (slower) |
| NASA cFS | cFS=v7.0.1 bpnode=v7.0.5 bplib=v7.0.5 | 2ms 607us 906ns | 7ms 160us | 11ms 975us 405ns | 2ms 943us | 0% | 20/20 | 192% (slower) |
| Unibo-BP | f1337d3 (declared: 1.0.0) | 41ms 712us 785ns | 44ms 247us | 49ms 303us 879ns | 1ms 857us | 0% | 20/20 | 1186% (slower) |
| ESA-BP | not built | - | - | - | - | No source | - | - |

## Results per test

| Implementation | Test | Description | Result | Verdict |
|----------------|------|-------------|--------|---------|
| Hardy | 1 | bp pings the Hardy echo node | PASS | pass |
| Hardy | 3 | bp pings the Hardy echo node, 64 KiB | PASS | pass |
| Hardy | 4 | bp pings the Hardy echo node, 1 MiB | PASS | pass |
| Hardy | 5 | Hardy reports delivery to bp | PASS | pass |
| dtn7-rs | 1 | Hardy pings dtn7-rs | PASS | pass |
| dtn7-rs | 2 | dtn7-rs pings Hardy | PASS | pass |
| dtn7-rs | 3 | Hardy pings dtn7-rs, 64 KiB | FAIL | known failure |
| dtn7-rs | 4 | Hardy pings dtn7-rs, 1 MiB | FAIL | known failure |
| dtn7-rs | 5 | dtn7-rs reports delivery to Hardy | PASS | pass |
| HDTN | 1 | Hardy pings HDTN | PASS | pass |
| HDTN | 2 | HDTN pings Hardy | PASS | pass |
| HDTN | 3 | Hardy pings HDTN, 64 KiB | PASS | pass |
| HDTN | 4 | Hardy pings HDTN, 1 MiB | PASS | pass |
| HDTN | 5 | HDTN reports delivery to Hardy | SKIP | skipped |
| DTNME | 1 | Hardy pings DTNME | PASS | pass |
| DTNME | 2 | DTNME pings Hardy | PASS | pass |
| DTNME | 3 | Hardy pings DTNME, 64 KiB | PASS | pass |
| DTNME | 4 | Hardy pings DTNME, 1 MiB | PASS | pass |
| DTNME | 5 | DTNME reports delivery to Hardy | FAIL | known failure |
| ION | 1 | Hardy pings ION via STCP | PASS | pass |
| ION | 2 | ION pings Hardy via STCP | PASS | pass |
| ION | 3 | Hardy pings ION via STCP, 64 KiB | SKIP | skipped |
| ION | 4 | Hardy pings ION via STCP, 1 MiB | SKIP | skipped |
| ION | 5 | ION reports delivery to Hardy | PASS | pass |
| ud3tn | 1 | Hardy pings ud3tn via MTCP | PASS | pass |
| ud3tn | 2 | ud3tn pings Hardy via MTCP | PASS | pass |
| ud3tn | 3 | Hardy pings ud3tn via MTCP, 64 KiB | PASS | pass |
| ud3tn | 4 | Hardy pings ud3tn via MTCP, 1 MiB | PASS | pass |
| ud3tn | 5 | ud3tn reports delivery to Hardy | FAIL | known failure |
| NASA cFS | 1 | Hardy pings cFS via STCP | PASS | pass |
| NASA cFS | 2 | cFS pings Hardy via ping_app | PASS | pass |
| NASA cFS | 3 | Hardy pings cFS via STCP, 64 KiB | SKIP | skipped |
| NASA cFS | 4 | Hardy pings cFS via STCP, 1 MiB | SKIP | skipped |
| NASA cFS | 5 | cFS reports delivery to Hardy | SKIP | skipped |
| Unibo-BP | 1 | Hardy pings Unibo-BP | PASS | pass |
| Unibo-BP | 2 | Unibo-BP pings Hardy | PASS | pass |
| Unibo-BP | 3 | Hardy pings Unibo-BP, 64 KiB | SKIP | skipped |
| Unibo-BP | 4 | Hardy pings Unibo-BP, 1 MiB | SKIP | skipped |
| Unibo-BP | 5 | Unibo-BP reports delivery to Hardy | PASS | pass |

## Notes

- **Pings**: Received/Transmitted count
- **vs Hardy**: Percentage relative to Hardy baseline (100% = same, >100% = slower)
- **Verdict**: Known failures are listed, with their reasons, in `KNOWN_FAILURES` in `tests/interop/lib/gate.sh`
- Hardy, dtn7-rs, HDTN, DTNME, Unibo-BP use TCPCLv4; ud3tn uses MTCP; ION, ESA-BP, NASA cFS use STCP via client CLA
- All implementations, including the Hardy baseline, run in Docker on the pinned trixie base, so container/bridge overhead is common to every row
- The TCPCLv4 rows are directly comparable; MTCP/STCP rows carry an extra mtcp-cla bridge hop, so 'vs Hardy' reflects transport as well as implementation for those
