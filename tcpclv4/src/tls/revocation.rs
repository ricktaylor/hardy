//! Certificate revocation (RFC 9174 Section 4.4.4.1, RFC 5280 Section
//! 6.1.3): the CRLs loaded from a directory, and the policy both verifiers
//! check a peer's certificate path against them under.

use core::{cmp::Ordering, time::Duration};
// `StdError` is the trait; `Error` is this module's TLS error.
use std::{
    collections::BTreeMap,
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
use tracing::{debug, info, warn};
use x509_cert::{
    certificate::Rfc5280,
    crl::CertificateList,
    der::{
        Decode as _, Encode as _,
        oid::{AssociatedOid as _, ObjectIdentifier},
    },
    ext::pkix::CrlNumber,
};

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

/// Loads the CRLs, PEM or DER, from the files in `dir`, keeping the newest
/// CRL of each scope.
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

    let mut files = Vec::new();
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
            files.push(CrlFile::new(path.clone(), crl)?);
        }
    }

    let crls = newest_per_scope(files)?;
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

// id-ce-issuingDistributionPoint (RFC 5280 Section 5.2.5). x509-cert 0.3.1
// gives `IssuingDistributionPoint` the OID of subjectInfoAccess instead.
const ID_CE_ISSUING_DISTRIBUTION_POINT: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("2.5.29.28");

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

// What webpki matches a CRL to a certificate by: the issuer's name and the
// issuingDistributionPoint extension (RFC 5280 Section 5.2.5). Of two CRLs
// with one scope, webpki checks a certificate against the first it is
// given.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CrlScope {
    issuer: Vec<u8>,
    issuing_distribution_point: Option<Vec<u8>>,
}

// A CRL, the file it was read from, and what orders it among the CRLs of
// its scope.
#[derive(Debug)]
struct CrlFile {
    path: PathBuf,
    crl: CertificateRevocationListDer<'static>,
    scope: CrlScope,
    // Big-endian, without leading zeros, so a longer number is greater.
    crl_number: Option<Vec<u8>>,
    this_update: Duration,
}

impl CrlFile {
    fn new(path: PathBuf, crl: CertificateRevocationListDer<'static>) -> Result<Self> {
        let Ok(list) = CertificateList::<Rfc5280>::from_der(&crl) else {
            return Err(unparsable(&path));
        };
        let tbs = list.tbs_cert_list;
        let Ok(issuer) = tbs.issuer.to_der() else {
            return Err(unparsable(&path));
        };
        let extensions = tbs.crl_extensions.unwrap_or_default();
        let extension = |oid| {
            extensions
                .iter()
                .find(|extension| extension.extn_id == oid)
                .map(|extension| extension.extn_value.as_bytes())
        };
        let crl_number = match extension(CrlNumber::OID).map(CrlNumber::from_der) {
            Some(Ok(number)) => Some(number.0.as_bytes().to_vec()),
            Some(Err(_)) => return Err(unparsable(&path)),
            None => None,
        };
        let scope = CrlScope {
            issuer,
            issuing_distribution_point: extension(ID_CE_ISSUING_DISTRIBUTION_POINT)
                .map(<[u8]>::to_vec),
        };
        Ok(Self {
            path,
            crl,
            scope,
            crl_number,
            this_update: tbs.this_update.to_unix_duration(),
        })
    }

    // Orders two CRLs of one scope by CRL number (RFC 5280 Section 5.2.3)
    // or, where either has none, by thisUpdate.
    fn issue_order(&self, other: &Self) -> Ordering {
        match (&self.crl_number, &other.crl_number) {
            (Some(number), Some(other_number)) => number
                .len()
                .cmp(&other_number.len())
                .then_with(|| number.cmp(other_number)),
            _ => self.this_update.cmp(&other.this_update),
        }
    }
}

// The newest CRL of each scope. A CRL superseded by another of its scope
// is logged and left out, since webpki would otherwise check against
// whichever comes first in directory order and could miss a revocation
// the newer one adds. Two different CRLs of one scope that neither
// supersedes are an error.
fn newest_per_scope(mut files: Vec<CrlFile>) -> Result<Vec<CertificateRevocationListDer<'static>>> {
    // Sorted by path so that the result and the error do not depend on
    // directory order.
    files.sort_by(|file, other| file.path.cmp(&other.path));
    let mut scopes = BTreeMap::<CrlScope, Vec<CrlFile>>::new();
    for file in files {
        scopes.entry(file.scope.clone()).or_default().push(file);
    }

    let mut crls = Vec::new();
    for files in scopes.into_values() {
        let mut newest = 0;
        for (index, file) in files.iter().enumerate() {
            if file.issue_order(&files[newest]) == Ordering::Greater {
                newest = index;
            }
        }
        let newest = &files[newest];
        for file in &files {
            if file.crl == newest.crl {
                continue;
            }
            if file.issue_order(newest) == Ordering::Equal {
                return Err(Error::AmbiguousCrls {
                    path: newest.path.clone(),
                    other: file.path.clone(),
                });
            }
            warn!(
                path = %file.path.display(),
                newer = %newest.path.display(),
                "CRL superseded by a newer CRL of the same scope, not used"
            );
        }
        crls.push(newest.crl.clone());
    }
    Ok(crls)
}

#[cfg(test)]
mod tests {
    //! Real handshakes against CRLs minted for each test, with the
    //! material built from a [`TlsConfig`], so each `tls` key is exercised
    //! from the configuration through to the verifier.

    use std::path::PathBuf;

    // `Error` is the TLS error from `super::*`; rustls's is aliased.
    use rcgen::{
        CertificateRevocationListParams, CrlDistributionPoint, CrlIssuingDistributionPoint,
        CrlScope as RcgenCrlScope, SerialNumber,
    };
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

    // Two CRL directories, each holding what `first` and `second` write
    // into it, in each order, so a test covers whatever order a filesystem
    // lists the files in.
    fn in_both_orders(first: &dyn Fn(&Path), second: &dyn Fn(&Path)) -> [TempDir; 2] {
        let forward = tempdir().unwrap();
        first(forward.path());
        second(forward.path());
        let reverse = tempdir().unwrap();
        second(reverse.path());
        first(reverse.path());
        [forward, reverse]
    }

    // The error a dialer presenting `client_identity`, with the CRLs in
    // `crls`, fails its handshake with `server` on.
    async fn dialer_error(
        pki: &Pki,
        server: &Tls,
        client_identity: (PathBuf, PathBuf),
        crls: &Path,
    ) -> Option<RustlsError> {
        let client = Tls::try_from(TlsConfig {
            crls: Some(crls.to_path_buf()),
            ..config(pki.ca_certs("p"), client_identity)
        })
        .unwrap();
        handshake_errors(server, &client).await.1
    }

    fn issuing_distribution_point(scope: RcgenCrlScope) -> Option<CrlIssuingDistributionPoint> {
        Some(CrlIssuingDistributionPoint {
            distribution_point: CrlDistributionPoint {
                uris: vec!["http://crl.dtn.example.com/ca.crl".to_string()],
            },
            scope: Some(scope),
        })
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
    // RFC 5280 Section 5.2.3: of two CRLs of one scope, the one with the
    // greater CRL number is used, whichever the directory lists first. The
    // older CRL's name sorts first, so a load that kept both would hand it
    // to webpki first.
    #[tokio::test]
    async fn the_crl_with_the_greater_number_is_used() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity.clone())).unwrap();
        let older = pki.crl_params(&[], tomorrow());
        let newer = CertificateRevocationListParams {
            crl_number: SerialNumber::from(2),
            ..pki.crl_params(&[&server_identity.0], tomorrow())
        };

        for crls in in_both_orders(
            &|dir| pki.write_crl(&dir.join("ca-1.crl"), &older),
            &|dir| pki.write_crl(&dir.join("ca-2.crl"), &newer),
        ) {
            assert_eq!(
                dialer_error(&pki, &server, client_identity.clone(), crls.path()).await,
                REVOKED
            );
        }
    }

    #[tokio::test]
    async fn a_crl_without_a_number_is_ordered_by_this_update() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity.clone())).unwrap();
        let newer = pki.crl_params(&[&server_identity.0], tomorrow());
        let older = CertificateRevocationListParams {
            this_update: newer.this_update - Duration::days(1),
            ..pki.crl_params(&[], tomorrow())
        };

        for crls in in_both_orders(
            &|dir| pki.write_crl_without_number(&dir.join("ca-1.crl"), &older),
            &|dir| pki.write_crl(&dir.join("ca-2.crl"), &newer),
        ) {
            assert_eq!(
                dialer_error(&pki, &server, client_identity.clone(), crls.path()).await,
                REVOKED
            );
        }
    }

    // A CA may partition its CRLs by issuingDistributionPoint; a CRL for
    // CA certificates does not supersede one for end-entity certificates.
    #[tokio::test]
    async fn crls_of_different_scopes_are_all_used() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity.clone())).unwrap();
        let end_entities = CertificateRevocationListParams {
            issuing_distribution_point: issuing_distribution_point(RcgenCrlScope::UserCertsOnly),
            ..pki.crl_params(&[&server_identity.0], tomorrow())
        };
        let cas = CertificateRevocationListParams {
            crl_number: SerialNumber::from(2),
            issuing_distribution_point: issuing_distribution_point(RcgenCrlScope::CaCertsOnly),
            ..pki.crl_params(&[], tomorrow())
        };

        for crls in in_both_orders(
            &|dir| pki.write_crl(&dir.join("end-entities.crl"), &end_entities),
            &|dir| pki.write_crl(&dir.join("cas.crl"), &cas),
        ) {
            assert_eq!(
                dialer_error(&pki, &server, client_identity.clone(), crls.path()).await,
                REVOKED
            );
        }
    }

    #[test]
    fn two_different_crls_with_one_number_are_refused() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let crls = crls(&pki, &[&server_identity.0]);
        let first = crls.path().join("ca.crl");
        let second = crls.path().join("other.crl");
        pki.crl(&second, &[], tomorrow());

        let err = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .crls(crls.path().to_path_buf())
            .build()
            .unwrap_err();
        assert!(
            matches!(&err, Error::AmbiguousCrls { path, other } if *path == first && *other == second),
            "{err:?}"
        );
    }

    // The same CRL, as PEM in one file and DER in another, is one CRL.
    #[tokio::test]
    async fn a_crl_in_two_files_is_used_once() {
        let pki = Pki::new("p");
        let server_identity = pki.identity("server", SERVER_NAME);
        let client_identity = pki.identity("client", "client.dtn.example.com");
        let server = Tls::try_from(config(pki.ca_certs("p"), server_identity.clone())).unwrap();
        let crls = crls(&pki, &[&server_identity.0]);
        let crl = CertificateRevocationListDer::from_pem_file(crls.path().join("ca.crl")).unwrap();
        fs::write(crls.path().join("ca.der"), crl.as_ref()).unwrap();

        assert_eq!(
            dialer_error(&pki, &server, client_identity, crls.path()).await,
            REVOKED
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
