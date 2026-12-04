//! `init` with an OTLP endpoint that is not a URI.

mod common;

use common::EnvGuard;
use hardy_otel::{InitError, LogLevel, Signal, init};
use serial_test::serial;

#[test]
#[serial]
fn a_malformed_endpoint_is_an_exporter_error() {
    let _endpoint = EnvGuard::set("OTEL_EXPORTER_OTLP_ENDPOINT", "not a uri");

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
