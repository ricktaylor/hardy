//! TLS for the OTLP exporters' gRPC channels, configured from the
//! `OTEL_EXPORTER_OTLP_*` environment variables.
//!
//! opentelemetry-otlp 0.33 gives an `https` endpoint a [`ClientTlsConfig`]
//! with no trust anchors, and every handshake with it fails. [`tls_config`]
//! builds one with trust anchors for the exporter builder to take instead.

use std::{
    env::{var, var_os},
    ffi::OsString,
    fs::read,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use opentelemetry_otlp::{
    OTEL_EXPORTER_OTLP_ENDPOINT, OTEL_EXPORTER_OTLP_INSECURE, OTEL_EXPORTER_OTLP_LOGS_ENDPOINT,
    OTEL_EXPORTER_OTLP_LOGS_INSECURE, OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
    OTEL_EXPORTER_OTLP_METRICS_INSECURE, OTEL_EXPORTER_OTLP_TRACES_ENDPOINT,
    OTEL_EXPORTER_OTLP_TRACES_INSECURE,
    tonic_types::transport::{Certificate, ClientTlsConfig},
};
use rustls_pki_types::{
    CertificateDer,
    pem::{self, PemObject as _},
};

use crate::InitError;

// The OTLP exporter specification's certificate variables, which
// opentelemetry-otlp does not read.
const OTEL_EXPORTER_OTLP_CERTIFICATE: &str = "OTEL_EXPORTER_OTLP_CERTIFICATE";
const OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE: &str = "OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE";
const OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE: &str = "OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE";
const OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE: &str = "OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE";

/// The environment variables that configure one signal's OTLP exporter.
pub struct Signal {
    /// The signal's name: `traces`, `metrics`, or `logs`.
    pub name: &'static str,
    endpoint_var: &'static str,
    insecure_var: &'static str,
    certificate_var: &'static str,
}

pub const TRACES: Signal = Signal {
    name: "traces",
    endpoint_var: OTEL_EXPORTER_OTLP_TRACES_ENDPOINT,
    insecure_var: OTEL_EXPORTER_OTLP_TRACES_INSECURE,
    certificate_var: OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE,
};

pub const METRICS: Signal = Signal {
    name: "metrics",
    endpoint_var: OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
    insecure_var: OTEL_EXPORTER_OTLP_METRICS_INSECURE,
    certificate_var: OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE,
};

pub const LOGS: Signal = Signal {
    name: "logs",
    endpoint_var: OTEL_EXPORTER_OTLP_LOGS_ENDPOINT,
    insecure_var: OTEL_EXPORTER_OTLP_LOGS_INSECURE,
    certificate_var: OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE,
};

/// Returns the TLS configuration for `signal`'s gRPC channel, or `None`
/// when its endpoint is not `https`.
///
/// The trust anchors are the certificates in the PEM file that `signal`'s
/// certificate variable names or, when that is unset,
/// `OTEL_EXPORTER_OTLP_CERTIFICATE`; with neither set, they are the
/// platform's root certificates.
pub fn tls_config(signal: &Signal) -> Result<Option<ClientTlsConfig>, InitError> {
    let endpoint = first_set_var([signal.endpoint_var, OTEL_EXPORTER_OTLP_ENDPOINT])
        .and_then(|(_, endpoint)| endpoint.into_string().ok());
    // An empty insecure variable still overrides the general one, as
    // opentelemetry-otlp reads it.
    let insecure = var(signal.insecure_var)
        .or_else(|_| var(OTEL_EXPORTER_OTLP_INSECURE))
        .is_ok_and(|insecure| insecure.eq_ignore_ascii_case("true"));
    if !is_https(endpoint.as_deref(), insecure) {
        // opentelemetry-otlp applies a TLS configuration to any endpoint,
        // and tonic refuses one for a `unix:` endpoint.
        return Ok(None);
    }

    let config = ClientTlsConfig::new();
    match first_set_var([signal.certificate_var, OTEL_EXPORTER_OTLP_CERTIFICATE]) {
        None => Ok(Some(config.with_enabled_roots())),
        Some((key, path)) => {
            let path = PathBuf::from(path);
            match load_certificate(&path) {
                Ok(certificate) => Ok(Some(config.ca_certificate(certificate))),
                Err(source) => Err(InitError::Certificate {
                    signal: signal.name,
                    var: key,
                    path,
                    source,
                }),
            }
        }
    }
}

/// Returns the first of `keys` whose environment variable is set and not
/// empty, with its value. opentelemetry-otlp reads an empty variable as
/// unset.
fn first_set_var(keys: [&'static str; 2]) -> Option<(&'static str, OsString)> {
    keys.into_iter().find_map(|key| {
        var_os(key)
            .filter(|value| !value.is_empty())
            .map(|value| (key, value))
    })
}

/// Returns whether opentelemetry-otlp 0.33 connects to `endpoint` over TLS.
///
/// `None` stands for its default endpoint, `http://localhost:4317`. An
/// endpoint without a scheme is `https` unless `insecure`, the
/// `OTEL_EXPORTER_OTLP_*INSECURE` setting, is true. The scheme test is
/// opentelemetry-otlp's own.
fn is_https(endpoint: Option<&str>, insecure: bool) -> bool {
    let Some(endpoint) = endpoint else {
        return false;
    };
    match endpoint.split_once("://") {
        Some((scheme, _)) if !scheme.contains(['/', '?', '#']) => {
            scheme.eq_ignore_ascii_case("https")
        }
        _ => !insecure,
    }
}

/// Reads the PEM file at `path` as trust anchors.
///
/// A file that holds no PEM certificate, or a malformed one, is an
/// [`ErrorKind::InvalidData`] error.
fn load_certificate(path: &Path) -> io::Result<Certificate> {
    let pem = read(path)?;
    let certificates = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    if certificates.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            pem::Error::NoItemsFound,
        ));
    }
    Ok(Certificate::from_pem(pem))
}

#[cfg(test)]
mod tests {
    use std::fs::write;

    use rcgen::generate_simple_self_signed;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn an_https_scheme_is_tls_in_any_case_and_whatever_insecure_says() {
        assert!(is_https(Some("https://collector:4317"), false));
        assert!(is_https(Some("HTTPS://collector:4317"), false));
        assert!(is_https(Some("https://collector:4317"), true));
    }

    #[test]
    fn http_and_unix_schemes_are_not_tls() {
        assert!(!is_https(Some("http://collector:4317"), false));
        assert!(!is_https(Some("unix:///run/otel.sock"), false));
    }

    #[test]
    fn an_endpoint_without_a_scheme_is_tls_unless_insecure() {
        assert!(is_https(Some("collector:4317"), false));
        assert!(!is_https(Some("collector:4317"), true));
        // `://` after a path delimiter does not end a scheme.
        assert!(is_https(Some("collector:4317/p://q"), false));
    }

    #[test]
    fn the_default_endpoint_is_not_tls() {
        assert!(!is_https(None, false));
    }

    #[test]
    fn a_file_without_a_pem_certificate_is_invalid_data() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        write(&path, "not a certificate\n").unwrap();

        let error = load_certificate(&path).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn a_pem_certificate_file_loads_as_written() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        let pem = generate_simple_self_signed(["collector".to_string()])
            .unwrap()
            .cert
            .pem();
        write(&path, &pem).unwrap();

        let certificate = load_certificate(&path).unwrap();

        assert_eq!(certificate.get_ref(), pem.as_bytes());
    }
}
