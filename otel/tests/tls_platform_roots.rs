//! An `https` OTLP exporter with no certificate variable set trusts the
//! platform's root certificates, which `SSL_CERT_FILE` overrides.

mod common;

use common::export_over_tls;
use serial_test::serial;

#[test]
#[serial]
fn an_https_exporter_trusts_the_platform_roots() {
    assert_eq!(export_over_tls("SSL_CERT_FILE"), Some(b"h2".to_vec()));
}
