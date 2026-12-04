//! An `https` OTLP exporter trusts the certificates in the PEM file that
//! `OTEL_EXPORTER_OTLP_CERTIFICATE` names.

mod common;

use common::export_over_tls;
use serial_test::serial;

#[test]
#[serial]
fn an_https_exporter_trusts_the_certificate_file_named_for_it() {
    assert_eq!(
        export_over_tls("OTEL_EXPORTER_OTLP_CERTIFICATE"),
        Some(b"h2".to_vec())
    );
}
