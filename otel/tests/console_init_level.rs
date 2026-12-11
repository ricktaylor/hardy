//! The console `init`, built without `otlp`, with `RUST_LOG` unset.

#![cfg(not(feature = "otlp"))]

use std::env::remove_var;

use hardy_otel::init;
use tracing::{Level, enabled};

#[test]
fn logs_at_the_configured_level() {
    // SAFETY: this binary's only test clears the variable before it
    // installs the subscriber, so no other thread reads the environment
    // concurrently.
    unsafe { remove_var("RUST_LOG") };

    let _guard = init("console-init-test", "0.0.0", Level::WARN.into()).unwrap();

    assert!(enabled!(Level::WARN));
    assert!(!enabled!(Level::INFO));
}
