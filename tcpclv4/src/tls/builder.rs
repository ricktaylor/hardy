// Construction of [`Tls`]: certificate and key loading via rustls's own
// PEM API and CA-directory scanning.
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use hardy_async::{sync::RwLock, watcher::WatchMode};
use rustls::{
    RootCertStore,
    crypto::{CryptoProvider, aws_lc_rs::default_provider},
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    sign::CertifiedKey,
};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use tokio::sync::watch::Sender;
use tracing::{debug, info, warn};

use super::{
    Error, NodeIdAuth, Result, RevocationDepth, Tls, UnknownRevocationStatus, material::Material,
    revocation::Revocation,
};

/// The accept side's client-certificate policy: whether dialers must
/// present a certificate chaining to the trust anchors (mutual TLS).
///
/// With the `serde` feature it (de)serializes as `off`, `optional`, or
/// `required`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum ClientAuth {
    /// Never request a client certificate; dialers are unauthenticated.
    #[default]
    Off,
    /// Request a certificate and verify one when presented, but accept
    /// dialers without one: the migration step towards [`Required`](Self::Required).
    Optional,
    /// Refuse dialers without a certificate chaining to the trust anchors
    /// (the RFC 9174 Section 4.4.3 baseline).
    Required,
}

/// Deliberately insecure trust policies, kept behind
/// [`TlsBuilder::dangerous`] so the hazard is spelled out at every call
/// site.
#[must_use = "choose a trust policy to return to the TlsBuilder"]
pub struct DangerousTlsBuilder(TlsBuilder);

impl DangerousTlsBuilder {
    /// Accept any peer certificate chain, self-signed included, with no
    /// trust validation: the connection is encrypted, but the peer is
    /// unauthenticated. Testing only. The name is deliberately the loud,
    /// widely recognised spelling of this hazard, and configuration
    /// surfaces are expected to spell it out the same way. Overrides
    /// [`ca_certs`](TlsBuilder::ca_certs) when both are chained; the
    /// override is warned at build time, and the ignored CA certificates
    /// are never loaded.
    pub fn insecure_skip_verify(mut self) -> TlsBuilder {
        self.0.insecure_skip_verify = true;
        self.0
    }
}

/// Builder for [`Tls`]. Obtain one from [`Tls::builder`]; chain the inputs
/// that apply, then hand the builder to
/// [`Tcpclv4Builder::tls`](crate::builder::Tcpclv4Builder::tls), whose
/// `build()` loads it, or load it alone with [`build()`](Self::build).
/// A trust anchor is the one mandatory input: chain [`ca_certs`](Self::ca_certs),
/// or [`dangerous`](Self::dangerous) for the loudly marked insecure path.
#[must_use = "a TlsBuilder does nothing unless `build()` is called"]
pub struct TlsBuilder {
    required: bool,

    // The dialing role's trust anchor. rustls installs a single verifier
    // per config, so `insecure_skip_verify` overrides `ca_certs` rather
    // than combining with it, and having neither is a build error.
    ca_certs: Option<PathBuf>,
    insecure_skip_verify: bool,

    identity: Option<(PathBuf, PathBuf)>,
    client_auth: ClientAuth,
    node_id_auth: NodeIdAuth,
    server_name: Option<String>,

    crls: Option<PathBuf>,
    revocation_depth: RevocationDepth,
    unknown_revocation_status: UnknownRevocationStatus,
    enforce_crl_expiry: bool,
    watch_crls: Option<WatchMode>,
}

impl TlsBuilder {
    pub(super) fn new() -> Self {
        Self {
            required: false,
            ca_certs: None,
            insecure_skip_verify: false,
            identity: None,
            client_auth: ClientAuth::default(),
            node_id_auth: NodeIdAuth::default(),
            server_name: None,
            crls: None,
            revocation_depth: RevocationDepth::default(),
            unknown_revocation_status: UnknownRevocationStatus::default(),
            enforce_crl_expiry: false,
            watch_crls: Some(WatchMode::Native),
        }
    }

    /// Refuse sessions that do not negotiate TLS (RFC 9174 Section 4.3
    /// "Contact Failure"). Default: `false`, where sessions negotiate TLS
    /// when the peer also advertises it and plaintext peers are still
    /// accepted. Combining listeners with an identity-less required-TLS
    /// policy is rejected at build time.
    pub fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// Verify peers against the CA certificates found in this directory of
    /// PEM files: the secure path.
    pub fn ca_certs(mut self, dir: PathBuf) -> Self {
        self.ca_certs = Some(dir);
        self
    }

    /// Gateway to trust policies that disable verification. Nothing behind
    /// this gateway is fit for production.
    pub fn dangerous(self) -> DangerousTlsBuilder {
        DangerousTlsBuilder(self)
    }

    /// The node's identity: the PEM certificate presented to peers and its
    /// private key (PKCS#8, PKCS#1, or SEC1). One pair serves both roles:
    /// the server certificate when accepting, and the client certificate
    /// when a dialed peer requests one (RFC 9174 Section 4.4.2 profiles a
    /// single end-entity certificate per node). Taking both halves in one
    /// call makes a lone certificate or key unrepresentable.
    pub fn identity(mut self, cert_file: PathBuf, key_file: PathBuf) -> Self {
        self.identity = Some((cert_file, key_file));
        self
    }

    /// The accept side's client-certificate policy. Anything other than
    /// [`ClientAuth::Off`] requires an identity to serve with and CA trust
    /// anchors to verify against.
    pub fn client_auth(mut self, policy: ClientAuth) -> Self {
        self.client_auth = policy;
        self
    }

    /// The policy for authenticating a peer's SESS_INIT node ID against the
    /// NODE-ID in its certificate (RFC 9174 Section 4.4.4.3), on both
    /// sides of a session. Anything other than [`NodeIdAuth::Off`] requires
    /// CA trust anchors, and a session without TLS has no certificate, so
    /// [`NodeIdAuth::Required`] ends it. Default: [`NodeIdAuth::Off`].
    pub fn node_id_auth(mut self, policy: NodeIdAuth) -> Self {
        self.node_id_auth = policy;
        self
    }

    /// Check peers' certificates, on both sides of a session, against the
    /// CRLs (PEM or DER) found in this directory (RFC 9174 Section
    /// 4.4.4.1). Requires CA trust anchors. Default: unset, where no
    /// certificate is checked for revocation.
    pub fn crls(mut self, dir: PathBuf) -> Self {
        self.crls = Some(dir);
        self
    }

    /// Which certificates of a peer's path are checked against the
    /// [`crls`](Self::crls). Default: [`RevocationDepth::Chain`].
    pub fn revocation_depth(mut self, depth: RevocationDepth) -> Self {
        self.revocation_depth = depth;
        self
    }

    /// What a certificate whose issuer has no CRL among the
    /// [`crls`](Self::crls) counts as. Default:
    /// [`UnknownRevocationStatus::Deny`].
    pub fn unknown_revocation_status(mut self, status: UnknownRevocationStatus) -> Self {
        self.unknown_revocation_status = status;
        self
    }

    /// Fail a certificate checked against a CRL past its nextUpdate time.
    /// Default: `false`, so a node that has been out of contact, and holds
    /// CRLs past their nextUpdate, can still reach its peers.
    pub fn enforce_crl_expiry(mut self, enforce: bool) -> Self {
        self.enforce_crl_expiry = enforce;
        self
    }

    /// How the [`crls`](Self::crls) directory is watched once the entity is
    /// registered: a change to it loads the CRLs again, and a set that
    /// fails to load leaves the previous set in use. `None` loads them only
    /// at build. Default: [`WatchMode::Native`].
    pub fn watch_crls(mut self, mode: Option<WatchMode>) -> Self {
        self.watch_crls = mode;
        self
    }

    /// Override the SNI name presented when dialing (for certificates
    /// issued to domain names).
    pub fn server_name(mut self, name: String) -> Self {
        self.server_name = Some(name);
        self
    }

    /// Loads and validates the TLS material described by the chained
    /// inputs.
    ///
    /// Both roles use the process-default
    /// [`rustls::crypto::CryptoProvider`], and aws-lc-rs's is installed as
    /// the default when none is; an application that needs another
    /// provider installs it before calling this.
    ///
    /// # Errors
    ///
    /// Returns an [`enum@Error`] when no trust anchor was chained, when
    /// client verification lacks an identity or CA trust anchors, when node
    /// ID authentication or CRLs lack CA trust anchors, when certificate
    /// material or a CRL fails to load or validate, or when the crypto
    /// provider supports neither TLS 1.2 nor TLS 1.3.
    pub fn build(self) -> Result<Tls> {
        // The trust and cross-input rules are judged before any file is
        // touched; an overridden `ca_certs` is never loaded.
        let ca_certs = if self.insecure_skip_verify {
            if self.ca_certs.is_some() {
                warn!(
                    "insecure-skip-verify overrides ca-certs: the CA certificates are \
                    IGNORED and any peer certificate is accepted"
                );
            }
            None
        } else {
            Some(self.ca_certs.ok_or(Error::NoTrustAnchor)?)
        };

        if self.client_auth != ClientAuth::Off {
            if self.identity.is_none() {
                return Err(Error::ClientAuthWithoutIdentity);
            }
            if ca_certs.is_none() {
                return Err(Error::ClientAuthWithoutAnchors);
            }
        }

        // A NODE-ID in a certificate that nothing verified proves nothing.
        if self.node_id_auth != NodeIdAuth::Off && ca_certs.is_none() {
            return Err(Error::NodeIdAuthWithoutAnchors);
        }
        if self.crls.is_some() && ca_certs.is_none() {
            return Err(Error::CrlsWithoutAnchors);
        }
        if self.node_id_auth == NodeIdAuth::Required
            && self.identity.is_some()
            && self.client_auth == ClientAuth::Off
        {
            warn!(
                "node-id-auth is required but client-auth is off: dialers present no \
                certificate, so a listener ends every session it accepts"
            );
        }

        // The process-default provider applies, and aws-lc-rs becomes the
        // default when none is installed, so one provider serves the process.
        let _ = default_provider().install_default();
        let provider = CryptoProvider::get_default()
            .cloned()
            .expect("a process-default provider is installed");

        // The trust anchors serve both directions: judging the peer's
        // certificate when dialing and, when client verification is
        // enabled, judging dialers' certificates when accepting.
        let anchors = match ca_certs {
            Some(dir) => {
                let certs = Self::load_ca_certs(&dir)?;
                if certs.is_empty() {
                    return Err(Error::CaCertsEmpty { path: dir });
                }

                let mut store = RootCertStore::empty();
                for (file, cert) in certs {
                    store
                        .add(cert)
                        .map_err(|source| Error::AddTrustAnchor { path: file, source })?;
                }
                info!(
                    "Successfully loaded CA certificate(s) from directory (total in store: {})",
                    store.len()
                );
                Some((dir, Arc::new(store)))
            }
            None => None,
        };

        // The identity is loaded once and presented by both roles.
        let identity = if let Some((cert_path, key_path)) = self.identity {
            let certs = CertificateDer::pem_file_iter(&cert_path)
                .and_then(|iter| iter.collect::<std::result::Result<Vec<_>, _>>())
                .map_err(|source| Error::LoadCertificate {
                    path: cert_path.clone(),
                    source,
                })?;
            let key = PrivateKeyDer::from_pem_file(&key_path).map_err(|source| {
                Error::LoadPrivateKey {
                    path: key_path.clone(),
                    source,
                }
            })?;
            let identity = CertifiedKey::from_der(certs, key, &provider).map_err(|source| {
                Error::InvalidIdentity {
                    path: cert_path,
                    source,
                }
            })?;
            Some(Arc::new(identity))
        } else {
            None
        };

        let material = Material {
            provider,
            anchors,
            identity,
            client_auth: self.client_auth,
            revocation: self.crls.map(|dir| Revocation {
                dir,
                depth: self.revocation_depth,
                unknown_status: self.unknown_revocation_status,
                enforce_expiry: self.enforce_crl_expiry,
            }),
        };
        let crls = material.load_crls()?;
        let configs = material.configs(&crls)?;

        Ok(Tls {
            required: self.required,
            node_id_auth: self.node_id_auth,
            server_name: self.server_name,
            watch_crls: self.watch_crls,
            material,
            configs: RwLock::new(configs),
            crl_reloads: Sender::new(0),
        })
    }

    // Scan `dir` for PEM certificates, pairing each with the file it came
    // from so a later trust-store rejection stays attributable. Reports
    // filesystem problems with the directory; the caller decides what an
    // empty result and trust-store rejections mean.
    fn load_ca_certs(dir: &Path) -> Result<Vec<(PathBuf, CertificateDer<'static>)>> {
        if !dir.exists() {
            return Err(Error::CaCertsMissing {
                path: dir.to_path_buf(),
            });
        }

        if !dir.is_dir() {
            return Err(Error::CaCertsNotADirectory {
                path: dir.to_path_buf(),
            });
        }

        debug!("Loading CA certificates from directory: {}", dir.display());

        let entries = fs::read_dir(dir).map_err(|source| Error::ReadCaCerts {
            path: dir.to_path_buf(),
            source,
        })?;

        let mut certs = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| Error::ReadCaCerts {
                path: dir.to_path_buf(),
                source,
            })?;

            let file_path = entry.path();

            if file_path.is_dir() {
                continue;
            }

            // Try to parse certificates - skip files that cannot be read or
            // parsed, they might be other files like .srl, .key, .csr, etc.
            let parsed = match CertificateDer::pem_file_iter(&file_path)
                .and_then(|iter| iter.collect::<std::result::Result<Vec<_>, _>>())
            {
                Ok(parsed) => parsed,
                Err(e) => {
                    debug!(
                        "Skipping file {} (not a valid certificate file: {e})",
                        file_path.display()
                    );
                    continue;
                }
            };

            certs.extend(parsed.into_iter().map(|cert| (file_path.clone(), cert)));
        }

        Ok(certs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A trust anchor is the one mandatory input, judged before any file
    // IO happens.
    #[test]
    fn a_trust_anchor_is_mandatory() {
        let err = Tls::builder().build().unwrap_err();
        assert!(matches!(err, Error::NoTrustAnchor));
    }

    // insecure_skip_verify overrides ca_certs rather than conflicting with
    // it. The ca_certs path is bogus on purpose: the build succeeding
    // proves the ignored certificates are never loaded.
    #[test]
    fn insecure_skip_verify_overrides_ca_certs() {
        Tls::builder()
            .ca_certs("/nonexistent/ca".into())
            .dangerous()
            .insecure_skip_verify()
            .build()
            .expect("insecure-skip-verify wins; ca-certs is not loaded");
    }

    // Client verification without an identity is rejected before any file
    // IO happens.
    #[test]
    fn client_auth_requires_identity() {
        let err = Tls::builder()
            .dangerous()
            .insecure_skip_verify()
            .client_auth(ClientAuth::Required)
            .build()
            .unwrap_err();
        assert!(matches!(err, Error::ClientAuthWithoutIdentity));
    }

    // Client verification against insecure trust has no anchors to verify
    // with and is rejected before any file IO happens.
    #[test]
    fn client_auth_requires_anchors() {
        let err = Tls::builder()
            .dangerous()
            .insecure_skip_verify()
            .identity("cert.pem".into(), "key.pem".into())
            .client_auth(ClientAuth::Optional)
            .build()
            .unwrap_err();
        assert!(matches!(err, Error::ClientAuthWithoutAnchors));
    }

    // Node ID authentication against insecure trust has no anchors to
    // verify the NODE-ID's certificate with and is rejected before any file
    // IO happens.
    #[test]
    fn node_id_auth_requires_anchors() {
        for policy in [NodeIdAuth::Optional, NodeIdAuth::Required] {
            let err = Tls::builder()
                .dangerous()
                .insecure_skip_verify()
                .node_id_auth(policy)
                .build()
                .unwrap_err();
            assert!(matches!(err, Error::NodeIdAuthWithoutAnchors), "{policy:?}");
        }
    }
}
