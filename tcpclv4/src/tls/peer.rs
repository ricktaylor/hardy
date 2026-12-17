//! A live session's peer certificate path, checked again against each CRL
//! set loaded after the handshake (RFC 9174 Section 4.4.4.1), so a peer
//! revoked while its session is up loses the session.

use core::future::pending;
// `StdError` is the trait, beside rustls's `Error`.
use std::{error::Error as StdError, sync::Arc};

// rustls's `Error` is aliased, as this crate has its own.
use rustls::{
    CertificateError, Error as RustlsError,
    client::danger::ServerCertVerifier as _,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio::sync::watch::Receiver;
use tracing::debug;

use super::Tls;

/// The role the peer played in the handshake, which picks the verifier its
/// path is checked with.
#[derive(Debug, Clone)]
pub enum PeerRole {
    /// The peer accepted this entity's dial, and its certificate was
    /// verified for this name.
    Server(ServerName<'static>),
    /// The peer dialled this entity.
    Client,
}

/// The certificate path a peer presented in the handshake, kept for the
/// length of its session.
#[derive(Debug)]
pub struct PeerPath {
    tls: Arc<Tls>,
    end_entity: CertificateDer<'static>,
    intermediates: Vec<CertificateDer<'static>>,
    role: PeerRole,
    crl_reloads: Receiver<u64>,
}

impl PeerPath {
    /// Keeps the path in `certs`, end-entity certificate first, as rustls
    /// reports it; `None` when the peer presented none.
    ///
    /// `crl_reloads` is subscribed before the handshake read its
    /// configuration, so no CRL set loaded after the handshake goes
    /// unchecked.
    pub fn new(
        tls: Arc<Tls>,
        certs: Option<&[CertificateDer<'_>]>,
        role: PeerRole,
        crl_reloads: Receiver<u64>,
    ) -> Option<Self> {
        let (end_entity, intermediates) = certs?.split_first()?;
        Some(Self {
            tls,
            end_entity: end_entity.clone().into_owned(),
            intermediates: intermediates
                .iter()
                .map(|cert| cert.clone().into_owned())
                .collect(),
            role,
            crl_reloads,
        })
    }

    pub fn end_entity(&self) -> &CertificateDer<'static> {
        &self.end_entity
    }

    /// Returns once a CRL set loaded after the handshake revokes the path;
    /// pending for as long as none does.
    pub async fn revoked(&mut self) {
        while self.crl_reloads.changed().await.is_ok() {
            match self.check() {
                Err(e) if revokes(&e) => return,
                Err(e) => {
                    debug!(
                        error = &e as &dyn StdError,
                        "peer certificate path fails a check other than revocation, session kept"
                    );
                }
                Ok(()) => {}
            }
        }
        // The sender lives in `tls`, which this path holds.
        pending().await
    }

    // Checks the path with the verifier its role's handshake would use now.
    fn check(&self) -> Result<(), RustlsError> {
        let configs = self.tls.configs.read();
        let now = UnixTime::now();
        match (
            &self.role,
            &configs.server_verifier,
            &configs.client_verifier,
        ) {
            (PeerRole::Server(name), Some(verifier), _) => verifier
                .verify_server_cert(&self.end_entity, &self.intermediates, name, &[], now)
                .map(drop),
            (PeerRole::Client, _, Some(verifier)) => verifier
                .verify_client_cert(&self.end_entity, &self.intermediates, now)
                .map(drop),
            // No verifier checked the path at the handshake either.
            _ => Ok(()),
        }
    }
}

// Whether `error` is a revocation failure, which ends the session. A path
// that fails for another reason, as when its certificate has expired since
// the handshake, is the subject of no CRL and keeps its session.
fn revokes(error: &RustlsError) -> bool {
    matches!(
        error,
        RustlsError::InvalidCertificate(
            CertificateError::Revoked
                | CertificateError::UnknownRevocationStatus
                | CertificateError::ExpiredRevocationList
                | CertificateError::ExpiredRevocationListContext { .. }
        )
    )
}

#[cfg(test)]
mod tests {
    //! Each check polls `revoked()` once after a reload: the reload has
    //! already changed the CRL set, so the one poll checks the path and
    //! either returns or waits for the next reload.

    use std::path::Path;

    use futures::FutureExt as _;
    use rustls::pki_types::pem::PemObject;
    use tempfile::{TempDir, tempdir};
    use time::{Duration, OffsetDateTime};

    use super::*;
    use crate::tls::{
        ClientAuth,
        tests::{Pki, SERVER_NAME},
    };

    fn tomorrow() -> OffsetDateTime {
        OffsetDateTime::now_utc() + Duration::days(1)
    }

    // A CRL directory holding one CRL from `pki` that revokes nothing.
    fn crls(pki: &Pki) -> TempDir {
        let dir = tempdir().unwrap();
        pki.crl(&dir.path().join("ca.crl"), &[], tomorrow());
        dir
    }

    // The path in `cert_file`, end-entity certificate first.
    fn chain(cert_file: &Path) -> Vec<CertificateDer<'static>> {
        CertificateDer::pem_file_iter(cert_file)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    // Whether a peer at `role` presenting `cert_file` is revoked by the
    // reload of a CRL from `pki` that revokes `revoked`.
    fn revoked_by_reload(
        tls: &Arc<Tls>,
        cert_file: &Path,
        role: PeerRole,
        pki: &Pki,
        crls: &Path,
        revoked: &[&Path],
    ) -> bool {
        let mut path = PeerPath::new(
            tls.clone(),
            Some(&chain(cert_file)),
            role,
            tls.crl_reloads(),
        )
        .unwrap();
        pki.crl(&crls.join("ca.crl"), revoked, tomorrow());
        tls.reload_crls().unwrap();
        path.revoked().now_or_never().is_some()
    }

    #[test]
    fn a_reload_revoking_the_server_revokes_its_path() {
        let pki = Pki::new("p");
        let (server, _) = pki.identity("server", SERVER_NAME);
        let (other, _) = pki.identity("other", "other.dtn.example.com");
        let crls = crls(&pki);
        let tls = Arc::new(
            Tls::builder()
                .ca_certs(pki.ca_certs("p"))
                .crls(crls.path().to_path_buf())
                .build()
                .unwrap(),
        );
        let role = PeerRole::Server(ServerName::try_from(SERVER_NAME).unwrap());

        assert!(!revoked_by_reload(
            &tls,
            &server,
            role.clone(),
            &pki,
            crls.path(),
            &[&other]
        ));
        assert!(revoked_by_reload(
            &tls,
            &server,
            role,
            &pki,
            crls.path(),
            &[&server]
        ));
    }

    #[test]
    fn a_reload_revoking_the_client_revokes_its_path() {
        let pki = Pki::new("p");
        let (server, key) = pki.identity("server", SERVER_NAME);
        let (client, _) = pki.identity("client", "client.dtn.example.com");
        let crls = crls(&pki);
        let tls = Arc::new(
            Tls::builder()
                .ca_certs(pki.ca_certs("p"))
                .identity(server.clone(), key)
                .client_auth(ClientAuth::Required)
                .crls(crls.path().to_path_buf())
                .build()
                .unwrap(),
        );

        assert!(!revoked_by_reload(
            &tls,
            &client,
            PeerRole::Client,
            &pki,
            crls.path(),
            &[&server]
        ));
        assert!(revoked_by_reload(
            &tls,
            &client,
            PeerRole::Client,
            &pki,
            crls.path(),
            &[&client]
        ));
    }

    #[test]
    fn a_peer_without_a_certificate_has_no_path() {
        let pki = Pki::new("p");
        let tls = Arc::new(Tls::builder().ca_certs(pki.ca_certs("p")).build().unwrap());

        assert!(PeerPath::new(tls.clone(), None, PeerRole::Client, tls.crl_reloads()).is_none());
        assert!(
            PeerPath::new(tls.clone(), Some(&[]), PeerRole::Client, tls.crl_reloads()).is_none()
        );
    }

    #[test]
    fn only_a_revocation_failure_revokes() {
        for (error, expected) in [
            (CertificateError::Revoked, true),
            (CertificateError::UnknownRevocationStatus, true),
            (CertificateError::ExpiredRevocationList, true),
            (CertificateError::Expired, false),
            (CertificateError::UnknownIssuer, false),
        ] {
            assert_eq!(
                revokes(&RustlsError::InvalidCertificate(error.clone())),
                expected,
                "{error:?}"
            );
        }
        assert!(!revokes(&RustlsError::DecryptError));
    }
}
