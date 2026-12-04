//! The console `init`, built without `otlp`, with `RUST_LOG` set.

#![cfg(not(feature = "otlp"))]

use std::env::set_var;

use hardy_otel::init;
use tracing::{Level, enabled};

#[test]
fn rust_log_overrides_the_configured_level() {
    // SAFETY: this binary's only test sets the variable before it
    // installs the subscriber, so no other thread reads the environment
    // concurrently.
    unsafe { set_var("RUST_LOG", "error") };

    let _guard = init("console-init-test", "0.0.0", Level::TRACE.into()).unwrap();

    assert!(enabled!(Level::ERROR));
    assert!(!enabled!(Level::WARN));
}
