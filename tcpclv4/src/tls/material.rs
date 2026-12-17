//! The inputs both rustls configurations are built from. They are loaded
//! once, at build, and kept so the configurations can be built again with
//! a new CRL set; the identity is kept as rustls's [`CertifiedKey`], never
//! as the private key's bytes.

use std::{path::PathBuf, sync::Arc};

use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    client::WebPkiServerVerifier,
    crypto::CryptoProvider,
    pki_types::CertificateRevocationListDer,
    server::{WebPkiClientVerifier, danger::ClientCertVerifier},
    sign::{CertifiedKey, SingleCertAndKey},
};
use tracing::warn;

use super::{
    ClientAuth, Error, Result,
    revocation::{Revocation, load_crls},
    verifier::InsecureVerifier,
};

/// The rustls configuration of each role, and the verifiers they were
/// built with, which check a live session's peer against the same CRL set.
#[derive(Debug)]
pub struct Configs {
    /// The passive role's; `None` without an identity to serve with.
    pub server: Option<Arc<ServerConfig>>,
    pub client: Arc<ClientConfig>,
    /// The dialing role's; `None` under the insecure trust policy.
    pub server_verifier: Option<Arc<WebPkiServerVerifier>>,
    /// The passive role's; `None` under [`ClientAuth::Off`].
    pub client_verifier: Option<Arc<dyn ClientCertVerifier>>,
}

#[derive(Debug)]
pub struct Material {
    pub provider: Arc<CryptoProvider>,
    /// The CA certificate directory and the trust anchors read from it;
    /// `None` under the insecure trust policy.
    pub anchors: Option<(PathBuf, Arc<RootCertStore>)>,
    /// Presented by both roles.
    pub identity: Option<Arc<CertifiedKey>>,
    pub client_auth: ClientAuth,
    pub revocation: Option<Revocation>,
}

impl Material {
    /// Loads the CRLs from the configured directory; empty when none is
    /// configured.
    pub fn load_crls(&self) -> Result<Vec<CertificateRevocationListDer<'static>>> {
        match (&self.revocation, &self.anchors) {
            (Some(revocation), Some((_, store))) => {
                load_crls(&revocation.dir, store, &self.provider)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Builds both roles' configurations, checking peers against `crls`.
    pub fn configs(&self, crls: &[CertificateRevocationListDer<'static>]) -> Result<Configs> {
        let server_verifier = self.server_verifier(crls)?;
        let client_verifier = self.client_verifier(crls)?;
        Ok(Configs {
            server: self.server_config(client_verifier.clone())?,
            client: Arc::new(self.client_config(server_verifier.clone())?),
            server_verifier,
            client_verifier,
        })
    }

    fn server_config(
        &self,
        client_verifier: Option<Arc<dyn ClientCertVerifier>>,
    ) -> Result<Option<Arc<ServerConfig>>> {
        let Some(identity) = &self.identity else {
            return Ok(None);
        };
        let base = ServerConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(Error::UnsupportedProvider)?;
        let builder = match client_verifier {
            Some(verifier) => base.with_client_cert_verifier(verifier),
            None => base.with_no_client_auth(),
        };
        let resolver = SingleCertAndKey::from(identity.clone());
        Ok(Some(Arc::new(
            builder.with_cert_resolver(Arc::new(resolver)),
        )))
    }

    fn client_verifier(
        &self,
        crls: &[CertificateRevocationListDer<'static>],
    ) -> Result<Option<Arc<dyn ClientCertVerifier>>> {
        if self.client_auth == ClientAuth::Off {
            return Ok(None);
        }
        let Some((dir, store)) = &self.anchors else {
            // Refused by the builder's cross-input rules.
            return Err(Error::ClientAuthWithoutAnchors);
        };
        let mut verifier =
            WebPkiClientVerifier::builder_with_provider(store.clone(), self.provider.clone());
        if let Some(revocation) = &self.revocation {
            verifier = revocation.add_to_client(crls, verifier);
        }
        if self.client_auth == ClientAuth::Optional {
            verifier = verifier.allow_unauthenticated();
        }
        verifier
            .build()
            .map(Some)
            .map_err(|source| Error::BuildClientVerifier {
                path: dir.clone(),
                source,
            })
    }

    fn server_verifier(
        &self,
        crls: &[CertificateRevocationListDer<'static>],
    ) -> Result<Option<Arc<WebPkiServerVerifier>>> {
        let Some((dir, store)) = &self.anchors else {
            return Ok(None);
        };
        let mut verifier =
            WebPkiServerVerifier::builder_with_provider(store.clone(), self.provider.clone());
        if let Some(revocation) = &self.revocation {
            verifier = revocation.add_to_server(crls, verifier);
        }
        verifier
            .build()
            .map(Some)
            .map_err(|source| Error::BuildServerVerifier {
                path: dir.clone(),
                source,
            })
    }

    fn client_config(
        &self,
        server_verifier: Option<Arc<WebPkiServerVerifier>>,
    ) -> Result<ClientConfig> {
        let base = ClientConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(Error::UnsupportedProvider)?;
        let base = match server_verifier {
            Some(verifier) => base.with_webpki_verifier(verifier),
            // The insecure trust policy, whose verifier replaces this one
            // below.
            None => base.with_root_certificates(RootCertStore::empty()),
        };
        let mut client = match &self.identity {
            // Presented only when a dialed peer requests client
            // authentication; a no-op against peers that do not.
            Some(identity) => {
                base.with_client_cert_resolver(Arc::new(SingleCertAndKey::from(identity.clone())))
            }
            None => base.with_no_client_auth(),
        };
        if self.anchors.is_none() {
            warn!("TLS client: accepting any peer certificate without validation (INSECURE)");
            let verifier = InsecureVerifier::new(client.crypto_provider().clone());
            client
                .dangerous()
                .set_certificate_verifier(Arc::new(verifier));
        }
        Ok(client)
    }
}
