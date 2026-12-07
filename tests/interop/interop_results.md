# DTN Implementation Ping Benchmark

_Generated 2026-12-08 10:11:15 by `tests/interop/run_all.sh` — do not edit by hand._

| Implementation | Version | Min | Avg | Max | Stddev | Loss | Pings | vs Hardy |
|----------------|---------|-----|-----|-----|--------|------|-------|----------|
| Hardy | v0.2.0-694-gf9ce8268 | 1ms 505us 841ns | 2ms 456us | 13ms 685us 86ns | 1ms 709us | 0% | 100/100 | baseline |
| dtn7-rs | v0.21.0-20-g7e2ae44 | 41ms 410us 689ns | 44ms 129us | 52ms 636us 954ns | 1ms 787us | 0% | 100/100 | 1796% (slower) |
| HDTN | v3.0.0 | 1ms 149us 324ns | 41ms 758us | 56ms 43us 871ns | 10ms 315us | 0% | 100/100 | 1700% (slower) |
| DTNME | 1cbc081 (declared: 1.3.3-2026-10-05) | 41ms 733us 316ns | 45ms 347us | 57ms 971us 181ns | 2ms 722us | 0% | 100/100 | 1846% (slower) |
| ION | ion-open-source-4.2.0 (declared: 4.2.0) | 2ms 228us 551ns | 3ms 425us | 10ms 608us 246ns | 1ms 212us | 0% | 100/100 | 139% (slower) |
| ud3tn | v0.15.2 | 43ms 683us 563ns | 47ms 474us | 58ms 321us 347ns | 2ms 436us | 0% | 100/100 | 1932% (slower) |
| NASA cFS | cFS=v7.0.1 bpnode=v7.0.5 bplib=v7.0.5 | 1ms 874us 932ns | 7ms 346us | 12ms 747us 748ns | 2ms 902us | 0% | 100/100 | 299% (slower) |
| ESA-BP | not built | - | - | - | - | N/A | - | - |

## Notes

- **Pings**: Received/Transmitted count
- **vs Hardy**: Percentage relative to Hardy baseline (100% = same, >100% = slower)
- Hardy, dtn7-rs, HDTN, DTNME use TCPCLv4; ud3tn uses MTCP; ION, ESA-BP, NASA cFS use STCP via client CLA
- All implementations, including the Hardy baseline, run in Docker on the pinned trixie base, so container/bridge overhead is common to every row
- The TCPCLv4 rows are directly comparable; MTCP/STCP rows carry an extra mtcp-cla bridge hop, so 'vs Hardy' reflects transport as well as implementation for those
