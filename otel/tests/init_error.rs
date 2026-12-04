//! `init` with an OTLP endpoint that is not a URI.

use std::env::set_var;

use hardy_otel::{InitError, LogLevel, Signal, init};

#[test]
fn a_malformed_endpoint_is_an_exporter_error() {
    // SAFETY: this binary's only test sets the variable before anything
    // reads it, so no other thread reads the environment concurrently.
    unsafe { set_var("OTEL_EXPORTER_OTLP_ENDPOINT", "not a uri") };

    // No runtime: the endpoint is refused before an exporter spawns a task.
    let err = init("init-error-test", "0.0.0", LogLevel::default()).unwrap_err();

    assert!(matches!(
        err,
        InitError::Exporter {
            signal: Signal::Traces,
            ..
        }
    ));
    assert_eq!(
        err.to_string(),
        "the OTLP traces exporter refused its configuration"
    );
}
