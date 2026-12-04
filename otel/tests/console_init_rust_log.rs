//! The console `init`, built without `otlp`, with `RUST_LOG` set.

#![cfg(not(feature = "otlp"))]

mod common;

use common::EnvGuard;
use hardy_otel::init;
use serial_test::serial;
use tracing::{Level, enabled};

#[test]
#[serial]
fn rust_log_overrides_the_configured_level() {
    let _rust_log = EnvGuard::set("RUST_LOG", "error");

    let _guard = init("console-init-test", "0.0.0", Level::TRACE.into()).unwrap();

    assert!(enabled!(Level::ERROR));
    assert!(!enabled!(Level::WARN));
}
