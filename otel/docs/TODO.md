# hardy-otel TODO

## Gauge updates are not atomic with their recording

`InnerGauge::update_and_record` (`src/metrics_otel.rs`) updates `current` with a compare-and-swap and then records the new value on the OpenTelemetry gauge as two separate steps. Under concurrent updates a stale value can be recorded after a newer one, so an export taken between them can show a previous value; `current` is always correct and the next operation records it. An OpenTelemetry observable gauge, whose callback reads `current` at export time, would remove the race; `gauge_concurrent_updates_do_not_lose_any` pins the accumulated value and the exported value after a quiescent update until then.
