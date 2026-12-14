//! `TlsBuilder::build()` takes the process-default rustls `CryptoProvider`.
//! The default is process-wide, so this binary holds the one test that
//! installs it.

use std::fs;

use hardy_tcpclv4::tls::{Error, Tls};
use rcgen::{CertificateParams, KeyPair};
use rustls::crypto::{CryptoProvider, aws_lc_rs::default_provider};
use tempfile::tempdir;

#[test]
fn a_provider_without_tls_suites_is_unsupported() {
    CryptoProvider {
        cipher_suites: Vec::new(),
        ..default_provider()
    }
    .install_default()
    .unwrap();

    // Without an identity, only the dialing role's configuration is built.
    let err = Tls::builder()
        .dangerous()
        .insecure_skip_verify()
        .build()
        .unwrap_err();
    assert!(matches!(err, Error::UnsupportedProvider(_)), "{err:?}");

    // With an identity, the accepting role's configuration is built first.
    let dir = tempdir().unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let cert_file = dir.path().join("cert.pem");
    let key_file = dir.path().join("key.pem");
    fs::write(&cert_file, cert.pem()).unwrap();
    fs::write(&key_file, key.serialize_pem()).unwrap();
    let err = Tls::builder()
        .dangerous()
        .insecure_skip_verify()
        .identity(cert_file, key_file)
        .build()
        .unwrap_err();
    assert!(matches!(err, Error::UnsupportedProvider(_)), "{err:?}");
}
