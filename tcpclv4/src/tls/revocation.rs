//! Certificate revocation (RFC 9174 Section 4.4.4.1, RFC 5280 Section
//! 6.1.3): the CRLs loaded from a directory, and the policy both verifiers
//! check a peer's certificate path against them under.

// `StdError` is the trait; `Error` is this module's TLS error.
use std::{
    error::Error as StdError,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use rustls::{
    CertRevocationListError, RootCertStore,
    client::{ServerCertVerifierBuilder, WebPkiServerVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateRevocationListDer, pem::PemObject},
    server::{ClientCertVerifierBuilder, VerifierBuilderError},
};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use tracing::{debug, info};
use x509_cert::{certificate::Rfc5280, crl::CertificateList, der::Decode as _};

use super::{Error, Result};

/// Which certificates of a peer's path are checked against the CRLs.
///
/// With the `serde` feature it (de)serializes as `chain` or `end-entity`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum RevocationDepth {
    /// Check every certificate in the path but the trust anchor, so a
    /// revoked issuing CA fails every certificate it issued.
    #[default]
    Chain,
    /// Check only the end-entity certificate.
    EndEntity,
}

/// What a certificate whose issuer has no CRL in the directory counts as.
///
/// With the `serde` feature it (de)serializes as `deny` or `allow`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum UnknownRevocationStatus {
    /// Fail the certificate: a missing CRL is a configuration error.
    #[default]
    Deny,
    /// Treat the certificate as not revoked.
    Allow,
}

/// The CRL directory and the policy its CRLs are checked under.
#[derive(Debug, Clone)]
pub struct Revocation {
    pub dir: PathBuf,
    pub depth: RevocationDepth,
    pub unknown_status: UnknownRevocationStatus,
    pub enforce_expiry: bool,
}

// The two rustls verifier builders share these method names but no trait,
// so one macro body serves both and the two directions cannot diverge.
macro_rules! add_revocation {
    ($revocation:expr, $crls:expr, $builder:expr) => {{
        let revocation = $revocation;
        let mut builder = $builder.with_crls($crls.iter().cloned());
        if revocation.depth == RevocationDepth::EndEntity {
            builder = builder.only_check_end_entity_revocation();
        }
        if revocation.unknown_status == UnknownRevocationStatus::Allow {
            builder = builder.allow_unknown_revocation_status();
        }
        if revocation.enforce_expiry {
            builder = builder.enforce_revocation_expiration();
        }
        builder
    }};
}

impl Revocation {
    /// Adds `crls` and the policy to a client-certificate verifier.
    pub fn add_to_client(
        &self,
        crls: &[CertificateRevocationListDer<'static>],
        builder: ClientCertVerifierBuilder,
    ) -> ClientCertVerifierBuilder {
        add_revocation!(self, crls, builder)
    }

    /// Adds `crls` and the policy to a server-certificate verifier.
    pub fn add_to_server(
        &self,
        crls: &[CertificateRevocationListDer<'static>],
        builder: ServerCertVerifierBuilder,
    ) -> ServerCertVerifierBuilder {
        add_revocation!(self, crls, builder)
    }
}

/// Loads every CRL, PEM or DER, from the files in `dir`.
///
/// A file holding no CRL is skipped. Each CRL is parsed by rustls on its
/// own, so a CRL it rejects names its file in the error.
pub fn load_crls(
    dir: &Path,
    store: &Arc<RootCertStore>,
    provider: &Arc<CryptoProvider>,
) -> Result<Vec<CertificateRevocationListDer<'static>>> {
    if !dir.exists() {
        return Err(Error::CrlsMissing {
            path: dir.to_path_buf(),
        });
    }
    if !dir.is_dir() {
        return Err(Error::CrlsNotADirectory {
            path: dir.to_path_buf(),
        });
    }

    let entries = fs::read_dir(dir).map_err(|source| Error::ReadCrls {
        path: dir.to_path_buf(),
        source,
    })?;

    let mut crls = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|source| Error::ReadCrls {
                path: dir.to_path_buf(),
                source,
            })?
            .path();
        if path.is_dir() {
            continue;
        }

        for crl in read_crls(&path)? {
            WebPkiServerVerifier::builder_with_provider(store.clone(), provider.clone())
                .with_crls([crl.clone()])
                .build()
                .map_err(|source| Error::InvalidCrl {
                    path: path.clone(),
                    source,
                })?;
            crls.push(crl);
        }
    }

    if crls.is_empty() {
        return Err(Error::CrlsEmpty {
            path: dir.to_path_buf(),
        });
    }
    info!(path = %dir.display(), crls.loaded = crls.len(), "CRLs loaded");
    Ok(crls)
}

// The CRLs in the file at `path`: its PEM CRL sections or, failing those,
// the whole file as one DER CRL. Empty when the file cannot be read or
// holds neither; an error when it holds a PEM CRL section that does not
// decode, as a CRL copied in part does.
fn read_crls(path: &Path) -> Result<Vec<CertificateRevocationListDer<'static>>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            debug!(path = %path.display(), error = &e as &dyn StdError, "file skipped, not readable");
            return Ok(Vec::new());
        }
    };

    match CertificateRevocationListDer::pem_slice_iter(&bytes)
        .collect::<std::result::Result<Vec<_>, _>>()
    {
        Ok(crls) if !crls.is_empty() => return Ok(crls),
        Err(_)
            if bytes
                .windows(PEM_CRL_LABEL.len())
                .any(|window| window == PEM_CRL_LABEL) =>
        {
            return Err(unparsable(path));
        }
        _ => {}
    }
    if CertificateList::<Rfc5280>::from_der(&bytes).is_ok() {
        return Ok(vec![CertificateRevocationListDer::from(bytes)]);
    }
    debug!(path = %path.display(), "file skipped, not a CRL");
    Ok(Vec::new())
}

// The encapsulation boundary of a PEM CRL section (RFC 7468 Section 5).
const PEM_CRL_LABEL: &[u8] = b"-----BEGIN X509 CRL-----";

// The error for a CRL in the file at `path` that does not parse, in the
// words rustls uses for one it rejects.
fn unparsable(path: &Path) -> Error {
    Error::InvalidCrl {
        path: path.to_path_buf(),
        source: VerifierBuilderError::InvalidCrl(CertRevocationListError::ParseError),
    }
}

#[cfg(test)]
mod tests {
    //! Real handshakes against CRLs minted for each test, with the
    //! material built from a [`TlsConfig`], so each `tls` key is exercised
    //! from the configuration through to the verifier.

    use std::path::PathBuf;

    // `Error` is the TLS error from `super::*`; rustls's is aliased.
    use rustls::{AlertDescription, CertificateError, Error as RustlsError};
    use tempfile::{TempDir, tempdir};
    use time::{Duration, OffsetDateTime};

    use super::*;
    use crate::{
        config::{Identity, TlsConfig},
        tls::{
            ClientAuth, Tls,
            tests::{Pki, SERVER_NAME, handshake_errors},
        },
    };

    const REVOKED: Option<RustlsError> =
        Some(RustlsError::InvalidCertificate(CertificateError::Revoked));

    // A PEM CRL section that rustls cannot parse.
    const MALFORMED_CRL: &str = "-----BEGIN X509 CRL-----\nAAAA\n-----END X509 CRL-----\n";

    fn config(ca_certs: PathBuf, (cert_file, key_file): (PathBuf, PathBuf)) -> TlsConfig {
        TlsConfig {
            ca_certs: Some(ca_certs),
            identity: Some(Identity {
                cert_file,
                key_file,
            }),
            ..Default::default()
        }
    }

    fn tomorrow() -> OffsetDateTime {
        OffsetDateTime::now_utc() + Duration::days(1)
    }

    // A CRL directory holding one CRL from `pki` that revokes `revoked`.
    fn crls(pki: &Pki, revoked: &[&Path]) -> TempDir {
        let dir = tempdir().unwrap();
        pki.crl(&dir.path().join("ca.crl"), revoked, tomorrow());
        dir
    }

    // RFC 9174 Section 4.4.4.1: the dialer fails the handshake on a
    // revoked server certificate. rustls sends `certificate_revoked`, not
    // the `bad_certificate` the RFC names.
    #[tokio::test]
    async fn dialer_rejects_a_revoked_server_certificate() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let crls = crls(&pki, &[&server_identity.0]);

        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity)).unwrap();
        let client = Tls::try_from(TlsConfig {
            crls: Some(crls.path().to_path_buf()),
            ..config(pki.ca_certs("p"), client_identity)
        })
        .unwrap();
        assert_eq!(
            handshake_errors(&server, &client).await,
            (
                Some(RustlsError::AlertReceived(
                    AlertDescription::CertificateRevoked
                )),
                REVOKED
            )
        );
    }

    #[tokio::test]
    async fn listener_rejects_a_revoked_client_certificate() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let crls = crls(&pki, &[&client_identity.0]);

        let server = Tls::try_from(TlsConfig {
            client_auth: ClientAuth::Required,
            crls: Some(crls.path().to_path_buf()),
            ..config(pki.ca_certs("p"), server_identity)
        })
        .unwrap();
        let client = Tls::try_from(config(pki.ca_certs("p"), client_identity)).unwrap();
        assert_eq!(handshake_errors(&server, &client).await.0, REVOKED);
    }

    // RFC 5280 Section 6.1.3: a revoked issuing CA fails the certificates
    // it issued, unless only the end-entity certificate is checked.
    #[tokio::test]
    async fn revoked_issuing_ca_fails_the_chain_but_not_the_end_entity() {
        let root = Pki::new("root");
        let (issuing, issuing_ca) = root.intermediate("issuing");
        let server_identity = issuing.identity("server", SERVER_NAME);
        let client_identity = root.identity("client", "client.dtn.example.com");
        let crls = crls(&root, &[&issuing_ca]);
        issuing.crl(&crls.path().join("issuing.crl"), &[], tomorrow());

        let server = Tls::try_from(config(root.ca_certs("root"), server_identity)).unwrap();
        for (depth, expected) in [
            (RevocationDepth::Chain, REVOKED),
            (RevocationDepth::EndEntity, None),
        ] {
            let client = Tls::try_from(TlsConfig {
                crls: Some(crls.path().to_path_buf()),
                revocation_depth: depth,
                ..config(root.ca_certs("root"), client_identity.clone())
            })
            .unwrap();
            assert_eq!(
                handshake_errors(&server, &client).await.1,
                expected,
                "{depth:?}"
            );
        }
    }

    #[tokio::test]
    async fn certificate_without_a_crl_for_its_issuer_fails_unless_allowed() {
        let pki = Pki::new("p");
        let other = Pki::new("other");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let crls = crls(&other, &[]);

        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity)).unwrap();
        for (status, expected) in [
            (
                UnknownRevocationStatus::Deny,
                Some(RustlsError::InvalidCertificate(
                    CertificateError::UnknownRevocationStatus,
                )),
            ),
            (UnknownRevocationStatus::Allow, None),
        ] {
            let client = Tls::try_from(TlsConfig {
                crls: Some(crls.path().to_path_buf()),
                unknown_revocation_status: status,
                ..config(pki.ca_certs("p"), client_identity.clone())
            })
            .unwrap();
            assert_eq!(
                handshake_errors(&server, &client).await.1,
                expected,
                "{status:?}"
            );
        }
    }

    #[tokio::test]
    async fn crl_past_its_next_update_fails_only_when_expiry_is_enforced() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let crls = tempdir().unwrap();
        let next_update = OffsetDateTime::now_utc() - Duration::hours(1);
        pki.crl(&crls.path().join("ca.crl"), &[], next_update);

        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity)).unwrap();
        let client = |enforce_crl_expiry| {
            Tls::try_from(TlsConfig {
                crls: Some(crls.path().to_path_buf()),
                enforce_crl_expiry,
                ..config(pki.ca_certs("p"), client_identity.clone())
            })
            .unwrap()
        };
        assert_eq!(handshake_errors(&server, &client(false)).await.1, None);
        let error = handshake_errors(&server, &client(true)).await.1;
        assert!(
            matches!(
                error,
                Some(RustlsError::InvalidCertificate(
                    CertificateError::ExpiredRevocationListContext { .. }
                ))
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_der_crl_is_loaded() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let pem = crls(&pki, &[&server_identity.0]);
        let der = tempdir().unwrap();
        let crl = CertificateRevocationListDer::from_pem_file(pem.path().join("ca.crl")).unwrap();
        fs::write(der.path().join("ca.der"), crl.as_ref()).unwrap();

        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity)).unwrap();
        let client = Tls::try_from(TlsConfig {
            crls: Some(der.path().to_path_buf()),
            ..config(pki.ca_certs("p"), client_identity)
        })
        .unwrap();
        assert_eq!(handshake_errors(&server, &client).await.1, REVOKED);
    }

    // Each role's next handshake checks against the reloaded set: the
    // server's first, then the client's.
    #[tokio::test]
    async fn reloaded_crls_apply_to_the_next_handshake() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let crls = crls(&pki, &[]);

        let server = Tls::try_from(TlsConfig {
            client_auth: ClientAuth::Required,
            crls: Some(crls.path().to_path_buf()),
            ..config(pki.ca_certs("p"), server_identity.clone())
        })
        .unwrap();
        let client = Tls::try_from(TlsConfig {
            crls: Some(crls.path().to_path_buf()),
            ..config(pki.ca_certs("p"), client_identity.clone())
        })
        .unwrap();
        assert_eq!(handshake_errors(&server, &client).await, (None, None));

        pki.crl(
            &crls.path().join("ca.crl"),
            &[&client_identity.0],
            tomorrow(),
        );
        server.reload_crls().unwrap();
        assert_eq!(handshake_errors(&server, &client).await.0, REVOKED);

        pki.crl(
            &crls.path().join("ca.crl"),
            &[&server_identity.0],
            tomorrow(),
        );
        client.reload_crls().unwrap();
        assert_eq!(handshake_errors(&server, &client).await.1, REVOKED);
    }

    #[tokio::test]
    async fn a_crl_set_that_fails_to_load_leaves_the_previous_set_in_use() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let crls = crls(&pki, &[&server_identity.0]);

        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity)).unwrap();
        let client = Tls::try_from(TlsConfig {
            crls: Some(crls.path().to_path_buf()),
            ..config(pki.ca_certs("p"), client_identity)
        })
        .unwrap();
        let path = crls.path().join("malformed.crl");
        fs::write(&path, MALFORMED_CRL).unwrap();

        let err = client.reload_crls().unwrap_err();
        assert!(
            matches!(&err, Error::InvalidCrl { path: file, .. } if *file == path),
            "{err:?}"
        );
        assert_eq!(handshake_errors(&server, &client).await.1, REVOKED);
    }

    #[test]
    fn a_crl_rustls_rejects_names_its_file() {
        let pki = Pki::new("p");
        let crls = crls(&pki, &[]);
        let path = crls.path().join("malformed.crl");
        fs::write(&path, MALFORMED_CRL).unwrap();

        let err = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .crls(crls.path().to_path_buf())
            .build()
            .unwrap_err();
        assert!(
            matches!(&err, Error::InvalidCrl { path: file, .. } if *file == path),
            "{err:?}"
        );
    }

    // The CA certificate is the one file in the directory and holds no
    // CRL, so it is skipped and the directory counts as empty.
    #[test]
    fn a_directory_without_a_crl_is_refused() {
        let pki = Pki::new("p");
        let dir = pki.ca_certs("p");

        let err = Tls::builder()
            .ca_certs(dir.clone())
            .crls(dir.clone())
            .build()
            .unwrap_err();
        assert!(
            matches!(&err, Error::CrlsEmpty { path } if *path == dir),
            "{err:?}"
        );
    }

    #[test]
    fn a_missing_crl_directory_is_refused() {
        let pki = Pki::new("p");
        let dir = pki.ca_certs("p").join("missing");

        let err = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .crls(dir.clone())
            .build()
            .unwrap_err();
        assert!(
            matches!(&err, Error::CrlsMissing { path } if *path == dir),
            "{err:?}"
        );
    }
    // A PEM CRL section whose base64 does not decode, as from a copy cut
    // short, fails the load rather than being skipped as a file without a
    // CRL.
    #[test]
    fn a_pem_crl_that_does_not_decode_names_its_file() {
        let pki = Pki::new("p");
        let crls = crls(&pki, &[]);
        let path = crls.path().join("cut-short.crl");
        fs::write(
            &path,
            "-----BEGIN X509 CRL-----\n!!!!\n-----END X509 CRL-----\n",
        )
        .unwrap();

        let err = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .crls(crls.path().to_path_buf())
            .build()
            .unwrap_err();
        assert!(
            matches!(&err, Error::InvalidCrl { path: file, .. } if *file == path),
            "{err:?}"
        );
    }
}
