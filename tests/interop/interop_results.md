# DTN Implementation Ping Benchmark

_Generated 2026-12-23 14:18:57 by `tests/interop/run_all.sh` — do not edit by hand._

| Implementation | Version | Min | Avg | Max | Stddev | Loss | Pings | vs Hardy |
|----------------|---------|-----|-----|-----|--------|------|-------|----------|
| Hardy | v0.2.0-866-g4fc1b848 | 1ms 513us 211ns | 2ms 923us | 9ms 506us 795ns | 2ms 138us | 0% | 20/20 | baseline |
| dtn7-rs | v0.21.0-20-g7e2ae44 | 41ms 66us 871ns | 43ms 428us | 48ms 526us 174ns | 1ms 927us | 0% | 20/20 | 1485% (slower) |
| HDTN | v3.0.0 | 41ms 752us 842ns | 44ms 697us | 51ms 555us 641ns | 2ms 592us | 0% | 20/20 | 1529% (slower) |
| DTNME | 1cbc081 (declared: 1.3.3-2026-10-05) | 41ms 895us 725ns | 44ms 854us | 54ms 609us 287ns | 2ms 902us | 0% | 20/20 | 1534% (slower) |
| ION | ion-open-source-4.2.0 (declared: 4.2.0) | 2ms 292us 196ns | 3ms 704us | 8ms 705us 43ns | 2ms 20us | 0% | 20/20 | 126% (slower) |
| ud3tn | v0.15.2 | 43ms 423us 609ns | 45ms 760us | 49ms 879us 974ns | 1ms 656us | 0% | 20/20 | 1565% (slower) |
| NASA cFS | cFS=v7.0.1 bpnode=v7.0.5 bplib=v7.0.5 | 1ms 788us 247ns | 7ms 362us | 13ms 563us 386ns | 3ms 220us | 0% | 20/20 | 251% (slower) |
| Unibo-BP | f1337d3 (declared: 1.0.0) | 41ms 458us 786ns | 44ms 626us | 48ms 830us 817ns | 2ms 75us | 0% | 20/20 | 1526% (slower) |
| ESA-BP | not built | - | - | - | - | No source | - | - |

## Results per test

| Implementation | Test | Description | Result | Verdict |
|----------------|------|-------------|--------|---------|
| Hardy | 1 | bp pings the Hardy echo node | PASS | pass |
| Hardy | 3 | bp pings the Hardy echo node, 64 KiB | PASS | pass |
| Hardy | 4 | bp pings the Hardy echo node, 1 MiB | PASS | pass |
| Hardy | 5 | Hardy reports delivery to bp | PASS | pass |
| Hardy mutual peers | 1 | one adjacency each | PASS | pass |
| Hardy mutual peers | 2 | dialled session each way | PASS | pass |
| Hardy mutual peers | 3 | redial after restart | PASS | pass |
| dtn7-rs | 1 | Hardy pings dtn7-rs | PASS | pass |
| dtn7-rs | 2 | dtn7-rs pings Hardy | PASS | pass |
| dtn7-rs | 3 | Hardy pings dtn7-rs, 64 KiB | SKIP | skipped |
| dtn7-rs | 4 | Hardy pings dtn7-rs, 1 MiB | SKIP | skipped |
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
| DTNME | 6 | Hardy pings DTNME over mutual TLS | PASS | pass |
| DTNME | 7 | DTNME pings Hardy over mutual TLS | PASS | pass |
| ION | 1 | Hardy pings ION via STCP | PASS | pass |
| ION | 2 | ION pings Hardy via STCP | PASS | pass |
| ION | 3 | Hardy pings ION via STCP, 64 KiB | SKIP | skipped |
| ION | 4 | Hardy pings ION via STCP, 1 MiB | SKIP | skipped |
| ION | 5 | ION reports delivery to Hardy | PASS | pass |
| ION master | 6 | Hardy pings ION over mutual TLS | PASS | pass |
| ION master | 7 | ION pings Hardy over mutual TLS | PASS | pass |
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
| Unibo-BP | 6 | Hardy pings Unibo-BP over mutual TLS | PASS | pass |
| Unibo-BP | 7 | Unibo-BP pings Hardy over mutual TLS | PASS | pass |

## Notes

- **Pings**: Received/Transmitted count
- **vs Hardy**: Percentage relative to Hardy baseline (100% = same, >100% = slower)
- **Verdict**: Known failures are listed, with their reasons, in `KNOWN_FAILURES` in `tests/interop/lib/gate.sh`
- Hardy, dtn7-rs, HDTN, DTNME, Unibo-BP use TCPCLv4; ud3tn uses MTCP; ION, ESA-BP, NASA cFS use STCP via client CLA; ION master runs only the mutual TLS tests (TCPCLv4) and has no benchmark row
- All implementations, including the Hardy baseline, run in Docker on the pinned trixie base, so container/bridge overhead is common to every row
- The TCPCLv4 rows are directly comparable; MTCP/STCP rows carry an extra mtcp-cla bridge hop, so 'vs Hardy' reflects transport as well as implementation for those
