//! `init` with only the metrics endpoint malformed, so the traces
//! exporter is built before the metrics exporter is refused.

use std::env::set_var;

use hardy_otel::{InitError, LogLevel, Signal, init};
use metrics::{NoopRecorder, set_global_recorder};
use opentelemetry::{
    global,
    trace::{Span as _, Tracer as _},
};
use tokio::runtime::Builder;
use tracing::dispatcher::has_been_set;

#[test]
fn a_malformed_metrics_endpoint_installs_nothing() {
    // SAFETY: this binary's only test sets the variable before the runtime
    // starts, so no other thread reads the environment concurrently.
    unsafe { set_var("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "not a uri") };
    // The traces exporter, built first, spawns its gRPC channel's task.
    let runtime = Builder::new_multi_thread().enable_all().build().unwrap();

    let err = runtime
        .block_on(async { init("init-error-test", "0.0.0", LogLevel::default()) })
        .unwrap_err();

    assert!(matches!(
        err,
        InitError::Exporter {
            signal: Signal::Metrics,
            ..
        }
    ));
    assert!(!has_been_set());
    assert!(set_global_recorder(NoopRecorder).is_ok());
    assert!(
        !global::tracer("init-error-test")
            .start("span")
            .span_context()
            .is_valid()
    );
}
