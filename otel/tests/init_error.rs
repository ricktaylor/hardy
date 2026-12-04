//! `init` with an OTLP exporter configuration the exporter refuses.

use std::env::set_var;

use hardy_otel::{InitError, LogLevel, init};
use tokio::runtime::Builder;

#[test]
fn a_malformed_endpoint_is_an_exporter_error() {
    // SAFETY: this binary's only test sets the variable before the runtime
    // starts, so no other thread reads the environment concurrently.
    unsafe { set_var("OTEL_EXPORTER_OTLP_ENDPOINT", "not a uri") };
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();

    let result = runtime.block_on(async { init("init-error-test", "0.0.0", LogLevel::default()) });

    assert!(matches!(
        result,
        Err(InitError::Exporter {
            signal: "traces",
            ..
        })
    ));
}
