//! The console `init`, built without `otlp`, with `RUST_LOG` unset.

#![cfg(not(feature = "otlp"))]

mod common;

use common::EnvGuard;
use hardy_otel::init;
use serial_test::serial;
use tracing::{Level, enabled};

#[test]
#[serial]
fn logs_at_the_configured_level() {
    let _rust_log = EnvGuard::remove("RUST_LOG");

    let _guard = init("console-init-test", "0.0.0", Level::WARN.into()).unwrap();

    assert!(enabled!(Level::WARN));
    assert!(!enabled!(Level::INFO));
    assert!(!enabled!(target: "tonic", Level::WARN));
}
