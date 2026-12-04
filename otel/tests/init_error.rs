//! `init` with an OTLP exporter configuration it refuses.

use std::{
    env::{remove_var, set_var},
    ffi::OsStr,
    io::ErrorKind,
};

use hardy_otel::{InitError, LogLevel, init};
use serial_test::serial;
use tempfile::tempdir;
use tokio::runtime::Builder;

const HTTPS_ENDPOINT: &str = "https://collector.invalid:4317";

struct EnvGuard(&'static str);

impl EnvGuard {
    fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        // SAFETY: every test in this binary is #[serial], so no other
        // thread reads or writes the environment.
        unsafe { set_var(key, value) };
        Self(key)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: every test in this binary is #[serial], so no other
        // thread reads or writes the environment.
        unsafe { remove_var(self.0) };
    }
}

// Every test expects `init` to fail, which installs nothing global, so
// the tests can share one process.
fn init_error() -> InitError {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    runtime
        .block_on(async { init("init-error-test", "0.0.0", LogLevel::default()) })
        .expect_err("init refuses the configuration")
}

#[test]
#[serial]
fn a_malformed_endpoint_is_an_exporter_error() {
    let _endpoint = EnvGuard::set("OTEL_EXPORTER_OTLP_ENDPOINT", "not a uri");

    assert!(matches!(
        init_error(),
        InitError::Exporter {
            signal: "traces",
            ..
        }
    ));
}

#[test]
#[serial]
fn a_missing_certificate_file_is_a_certificate_error() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("missing.pem");
    let _endpoint = EnvGuard::set("OTEL_EXPORTER_OTLP_ENDPOINT", HTTPS_ENDPOINT);
    let _certificate = EnvGuard::set("OTEL_EXPORTER_OTLP_CERTIFICATE", &path);

    match init_error() {
        InitError::Certificate {
            signal,
            var,
            path: actual,
            source,
        } => assert_eq!(
            (signal, var, actual, source.kind()),
            (
                "traces",
                "OTEL_EXPORTER_OTLP_CERTIFICATE",
                path,
                ErrorKind::NotFound
            )
        ),
        error => panic!("expected a certificate error, got {error:?}"),
    }
}

#[test]
#[serial]
fn a_signal_certificate_variable_overrides_the_general_one() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("traces.pem");
    let _endpoint = EnvGuard::set("OTEL_EXPORTER_OTLP_ENDPOINT", HTTPS_ENDPOINT);
    let _general = EnvGuard::set(
        "OTEL_EXPORTER_OTLP_CERTIFICATE",
        dir.path().join("general.pem"),
    );
    let _traces = EnvGuard::set("OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE", &path);

    match init_error() {
        InitError::Certificate {
            var, path: actual, ..
        } => assert_eq!(
            (var, actual),
            ("OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE", path)
        ),
        error => panic!("expected a certificate error, got {error:?}"),
    }
}

#[test]
#[serial]
fn a_unix_endpoint_reads_no_certificate_file() {
    let dir = tempdir().unwrap();
    let _traces_endpoint = EnvGuard::set(
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "unix:///run/otel.sock",
    );
    let _endpoint = EnvGuard::set("OTEL_EXPORTER_OTLP_ENDPOINT", HTTPS_ENDPOINT);
    let _certificate = EnvGuard::set(
        "OTEL_EXPORTER_OTLP_CERTIFICATE",
        dir.path().join("missing.pem"),
    );

    // The traces exporter is built first; with its `unix:` endpoint it
    // reads no certificate file, so the metrics exporter reports it.
    assert!(matches!(
        init_error(),
        InitError::Certificate {
            signal: "metrics",
            ..
        }
    ));
}
