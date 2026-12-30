//! TLS material for the CLA: the loaded rustls configurations for both
//! roles. This module owns certificate material and nothing else; it knows
//! nothing about sockets, sessions, or the handshake. Construction chains
//! from [`Tls::builder`], and the builder is handed to
//! [`Tcpclv4Builder::tls`](crate::builder::Tcpclv4Builder::tls), which
//! loads it at build.
//! The deliberately insecure debug trust policy lives in `verifier`.

// `StdError` is the trait; `Error` is this module's TLS error.
use std::{error::Error as StdError, sync::Arc};

use hardy_async::{
    TaskPool,
    sync::RwLock,
    watcher::{WatchMode, watch_dir},
};
use tokio::sync::watch::{Receiver, Sender};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing::error;

use self::material::{Configs, Material};

mod builder;
mod error;
mod material;
pub(crate) mod node_id;
pub(crate) mod peer;
mod revocation;
mod verifier;

pub use self::builder::{ClientAuth, DangerousTlsBuilder, TlsBuilder};
pub use self::error::{Error, Result};
pub use self::{
    node_id::NodeIdAuth,
    revocation::{RevocationDepth, UnknownRevocationStatus},
};

/// The loaded TLS material, exposed as the two roles a session can play: an
/// acceptor for the passive side (present only when an identity is
/// configured) and a connector for the dialing side (always available).
#[derive(Debug)]
pub struct Tls {
    required: bool,
    node_id_auth: NodeIdAuth,
    server_name: Option<String>,
    watch_crls: Option<WatchMode>,
    material: Material,
    // Replaced whole when the CRLs are loaded again, so a handshake reads
    // one CRL set for both roles.
    configs: RwLock<Configs>,
    // Counts the CRL sets loaded after build.
    crl_reloads: Sender<u64>,
}

impl Tls {
    /// Start building TLS material. The dialing role is always built, so a
    /// trust anchor is the one mandatory input: chain
    /// [`TlsBuilder::ca_certs`] for the secure path, or
    /// [`TlsBuilder::dangerous`] for the loudly marked insecure one. The
    /// node identity, client verification, and the SNI override chain via
    /// [`TlsBuilder::identity`], [`TlsBuilder::client_auth`], and
    /// [`TlsBuilder::server_name`].
    pub fn builder() -> TlsBuilder {
        TlsBuilder::new()
    }

    /// Whether sessions that do not negotiate TLS must be refused, as
    /// chained with [`TlsBuilder::required`].
    pub fn is_required(&self) -> bool {
        self.required
    }

    // Whether an identity is configured: only then can this material
    // serve the TLS server role on the accepting side.
    pub(crate) fn has_identity(&self) -> bool {
        self.material.identity.is_some()
    }

    // Whether this material demands TLS while lacking an identity to
    // serve it: a listener could then accept neither TLS (no server
    // role) nor plaintext (refused by policy).
    pub(crate) fn required_without_identity(&self) -> bool {
        self.required && !self.has_identity()
    }

    // Whether this material requires node ID authentication but never
    // requests a dialer's certificate: a listener would then have no
    // NODE-ID to check and end every session it accepts.
    pub(crate) fn node_id_auth_without_client_auth(&self) -> bool {
        self.node_id_auth == NodeIdAuth::Required && self.material.client_auth == ClientAuth::Off
    }

    // Acceptor for the passive (listener) role; `None` when no identity
    // is configured, which also gates whether the listener offers TLS.
    pub(crate) fn acceptor(&self) -> Option<TlsAcceptor> {
        self.configs.read().server.clone().map(TlsAcceptor::from)
    }

    pub(crate) fn connector(&self) -> TlsConnector {
        TlsConnector::from(self.configs.read().client.clone())
    }

    // Loads the CRLs again and rebuilds both roles' configurations with
    // them, for the handshakes that start afterwards. A set that fails to
    // load leaves the previous set in use.
    pub(crate) fn reload_crls(&self) -> Result<()> {
        let crls = self.material.load_crls()?;
        let configs = self.material.configs(&crls)?;
        *self.configs.write() = configs;
        self.crl_reloads.send_modify(|reloads| *reloads += 1);
        Ok(())
    }

    // Watches the CRL directory, from before this returns until `tasks` is
    // shut down, and loads the CRLs again whenever it changes. Does
    // nothing when no CRL directory is configured or watching is off.
    pub(crate) fn watch_crls(self: &Arc<Self>, tasks: &TaskPool) {
        let (Some(revocation), Some(mode)) = (&self.material.revocation, self.watch_crls) else {
            return;
        };
        let tls = self.clone();
        let watch = watch_dir(
            &revocation.dir,
            mode,
            tasks.cancel_token().clone(),
            move || {
                let tls = tls.clone();
                async move {
                    if let Err(e) = tls.reload_crls() {
                        error!(
                            error = &e as &dyn StdError,
                            "CRLs not reloaded, previous CRLs kept"
                        );
                    }
                }
            },
        );
        tasks.spawn(watch);
    }

    // The CRL sets loaded from now on. A handshake subscribes before it
    // calls `acceptor` or `connector`, so no set loaded after the
    // configuration it read goes unseen by its `PeerPath`.
    pub(crate) fn crl_reloads(&self) -> Receiver<u64> {
        self.crl_reloads.subscribe()
    }

    pub(crate) fn server_name(&self) -> Option<&str> {
        self.server_name.as_deref()
    }

    pub(crate) fn node_id_auth(&self) -> NodeIdAuth {
        self.node_id_auth
    }
}

// `Pki` is shared with the entity tests (T17).
#[cfg(test)]
pub mod tests {
    //! Real mutual-TLS handshakes over an in-memory duplex, driving the
    //! loaded material through its own `acceptor()`/`connector()`. The
    //! session machinery (contact headers, SESS_INIT) is tested
    //! elsewhere; these isolate the one question `client-auth` answers:
    //! does the listener request and verify dialers' certificates, per
    //! policy.

    use std::{
        fs, io,
        path::{Path, PathBuf},
    };

    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, CertificateRevocationListParams, DnType,
        IsCa, Issuer, KeyIdMethod, KeyPair, RevokedCertParams, SerialNumber, SigningKey as _,
    };
    use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
    use time::{Duration, OffsetDateTime};
    use tokio::io::duplex;
    use x509_cert::{
        Certificate as X509Certificate,
        certificate::Rfc5280,
        crl::CertificateList,
        der::{Decode as _, Encode as _, Tag, asn1::BitString, oid::AssociatedOid as _},
        ext::pkix::CrlNumber,
    };

    use super::{ClientAuth, Tls, node_id::tests::subject_alt_name};

    pub const SERVER_NAME: &str = "peer.dtn.example.com";

    // A throwaway PKI in a tempdir: a CA, and leaf certificates it signs
    // on demand. The trust anchor is a directory of PEM files, matching
    // what the builder loads; each identity is a cert+key pair. A PKI made
    // by `intermediate` issues from a CA under its parent's, and appends
    // that CA's certificate to every leaf it writes.
    pub struct Pki {
        dir: tempfile::TempDir,
        issuer: Issuer<'static, KeyPair>,
        // The issuer's key, kept to sign a CRL that rcgen cannot build.
        key: KeyPair,
        chain: String,
    }

    impl Pki {
        pub fn new(name: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let ca_key = KeyPair::generate().unwrap();
            let params = ca_params(name);
            let ca = params.self_signed(&ca_key).unwrap();

            let ca_dir = dir.path().join(format!("{name}-ca"));
            fs::create_dir(&ca_dir).unwrap();
            fs::write(ca_dir.join("ca.pem"), ca.pem()).unwrap();

            Self {
                dir,
                key: copy_key(&ca_key),
                issuer: Issuer::new(params, ca_key),
                chain: String::new(),
            }
        }

        // A PKI whose CA, named `name`, is issued by this one; returns it
        // and the path of its CA certificate.
        pub fn intermediate(&self, name: &str) -> (Self, PathBuf) {
            let key = KeyPair::generate().unwrap();
            let params = ca_params(name);
            let ca = params.signed_by(&key, &self.issuer).unwrap();
            let ca_path = self.dir.path().join(format!("{name}-ca.pem"));
            fs::write(&ca_path, ca.pem()).unwrap();

            let pki = Self {
                dir: tempfile::tempdir().unwrap(),
                key: copy_key(&key),
                issuer: Issuer::new(params, key),
                chain: format!("{}{}", ca.pem(), self.chain),
            };
            (pki, ca_path)
        }

        // Writes to `path` a PEM CRL issued by this CA that revokes the
        // first certificate in each of `revoked`, valid until `next_update`.
        pub fn crl(&self, path: &Path, revoked: &[&Path], next_update: OffsetDateTime) {
            self.write_crl(path, &self.crl_params(revoked, next_update));
        }

        // The parameters of a CRL with number 1 that revokes the first
        // certificate in each of `revoked`, valid for the day until
        // `next_update`.
        pub fn crl_params(
            &self,
            revoked: &[&Path],
            next_update: OffsetDateTime,
        ) -> CertificateRevocationListParams {
            let this_update = next_update - Duration::days(1);
            CertificateRevocationListParams {
                this_update,
                next_update,
                crl_number: SerialNumber::from(1),
                issuing_distribution_point: None,
                revoked_certs: revoked
                    .iter()
                    .map(|cert| RevokedCertParams {
                        serial_number: serial_number(cert),
                        revocation_time: this_update,
                        reason_code: None,
                        invalidity_date: None,
                    })
                    .collect(),
                key_identifier_method: KeyIdMethod::Sha256,
            }
        }

        // Writes to `path` a PEM CRL issued by this CA from `params`.
        pub fn write_crl(&self, path: &Path, params: &CertificateRevocationListParams) {
            let crl = params.signed_by(&self.issuer).unwrap();
            fs::write(path, crl.pem().unwrap()).unwrap();
        }

        // Writes to `path` a DER CRL issued by this CA from `params`, but
        // without the cRLNumber extension, which rcgen always adds.
        pub fn write_crl_without_number(
            &self,
            path: &Path,
            params: &CertificateRevocationListParams,
        ) {
            let crl = params.signed_by(&self.issuer).unwrap();
            let mut list = CertificateList::<Rfc5280>::from_der(crl.der()).unwrap();
            if let Some(extensions) = &mut list.tbs_cert_list.crl_extensions {
                extensions.retain(|extension| extension.extn_id != CrlNumber::OID);
            }
            let signature = self
                .key
                .sign(&list.tbs_cert_list.to_der().unwrap())
                .unwrap();
            list.signature = BitString::from_bytes(&signature).unwrap();
            fs::write(path, list.to_der().unwrap()).unwrap();
        }

        pub fn ca_certs(&self, name: &str) -> PathBuf {
            self.dir.path().join(format!("{name}-ca"))
        }

        // Mint a leaf signed by this CA; returns its (cert, key) paths.
        pub fn identity(&self, name: &str, san: &str) -> (PathBuf, PathBuf) {
            let key = KeyPair::generate().unwrap();
            let params = CertificateParams::new(vec![san.to_string()]).unwrap();
            let cert = params.signed_by(&key, &self.issuer).unwrap();

            self.write(name, &cert, &key)
        }

        // Mint a leaf whose subjectAltName holds `dns_name` and one NODE-ID
        // per claim, each a value of the given tag.
        pub fn identity_claiming(
            &self,
            name: &str,
            dns_name: &str,
            claims: &[(Tag, &str)],
        ) -> (PathBuf, PathBuf) {
            let key = KeyPair::generate().unwrap();
            let mut params = CertificateParams::new(Vec::new()).unwrap();
            params
                .custom_extensions
                .push(subject_alt_name(Some(dns_name), claims));
            let cert = params.signed_by(&key, &self.issuer).unwrap();
            self.write(name, &cert, &key)
        }

        fn write(&self, name: &str, cert: &Certificate, key: &KeyPair) -> (PathBuf, PathBuf) {
            let cert_path = self.dir.path().join(format!("{name}.crt"));
            let key_path = self.dir.path().join(format!("{name}.key"));
            fs::write(&cert_path, format!("{}{}", cert.pem(), self.chain)).unwrap();
            fs::write(&key_path, key.serialize_pem()).unwrap();
            (cert_path, key_path)
        }
    }

    // A CA's parameters. Each CA gets its own subject name, which a CRL is
    // matched to the certificates it covers by.
    fn ca_params(name: &str) -> CertificateParams {
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        params
    }

    fn copy_key(key: &KeyPair) -> KeyPair {
        KeyPair::try_from(key.serialize_der()).unwrap()
    }

    fn serial_number(cert: &Path) -> SerialNumber {
        let der = CertificateDer::from_pem_file(cert).unwrap();
        let cert = X509Certificate::from_der(&der).unwrap();
        SerialNumber::from_slice(cert.tbs_certificate().serial_number().as_bytes())
    }

    // Whether a session is established between `client` dialing and
    // `server` accepting over an in-memory duplex: `Ok` means both sides
    // completed the handshake, an `Err` from either (a refused client
    // certificate, an untrusted server) fails it.
    async fn handshakes(server: &Tls, client: &Tls) -> Result<(), String> {
        let (client_io, server_io) = duplex(16 * 1024);
        let acceptor = server.acceptor().expect("server material has an identity");
        let connector = client.connector();
        let server_name = ServerName::try_from(SERVER_NAME).unwrap();

        let (accepted, connected) = tokio::join!(
            acceptor.accept(server_io),
            connector.connect(server_name, client_io),
        );
        accepted.map_err(|e| format!("accept: {e}"))?;
        connected.map_err(|e| format!("connect: {e}"))?;
        Ok(())
    }

    // The rustls error each side of a handshake between `client` dialing
    // and `server` accepting fails with, as (server, client); `None` for a
    // side that completes it.
    pub async fn handshake_errors(
        server: &Tls,
        client: &Tls,
    ) -> (Option<rustls::Error>, Option<rustls::Error>) {
        let (client_io, server_io) = duplex(16 * 1024);
        let acceptor = server.acceptor().expect("server material has an identity");
        let connector = client.connector();
        let server_name = ServerName::try_from(SERVER_NAME).unwrap();

        let (accepted, connected) = tokio::join!(
            acceptor.accept(server_io),
            connector.connect(server_name, client_io),
        );
        let rustls_error = |e: io::Error| {
            e.into_inner()
                .and_then(|e| e.downcast::<rustls::Error>().ok())
                .map(|e| *e)
                .expect("a failed handshake carries a rustls error")
        };
        (
            accepted.err().map(rustls_error),
            connected.err().map(rustls_error),
        )
    }

    // Server material with an identity, trusting `ca_dir`, at `policy`.
    fn server(ca_dir: &Path, cert: &Path, key: &Path, policy: ClientAuth) -> Tls {
        Tls::builder()
            .ca_certs(ca_dir.to_path_buf())
            .identity(cert.to_path_buf(), key.to_path_buf())
            .client_auth(policy)
            .build()
            .unwrap()
    }

    // A verifying dialer that presents no certificate.
    fn client_without_identity(ca_dir: &Path) -> Tls {
        Tls::builder()
            .ca_certs(ca_dir.to_path_buf())
            .build()
            .unwrap()
    }

    // A dialer that also presents its own identity for mutual TLS.
    fn client_with_identity(ca_dir: &Path, cert: &Path, key: &Path) -> Tls {
        Tls::builder()
            .ca_certs(ca_dir.to_path_buf())
            .identity(cert.to_path_buf(), key.to_path_buf())
            .build()
            .unwrap()
    }

    // Baseline: with client-auth off, any trusting dialer completes,
    // certificate or not.
    #[tokio::test]
    async fn client_auth_off_accepts_any_trusting_dialer() {
        let pki = Pki::new("p");
        let (sc, sk) = pki.identity("server", SERVER_NAME);
        let ca = pki.ca_certs("p");

        let server = server(&ca, &sc, &sk, ClientAuth::Off);
        assert!(
            handshakes(&server, &client_without_identity(&ca))
                .await
                .is_ok(),
            "certless dialer must be accepted when client-auth is off"
        );
    }

    // `optional` verifies a presented certificate but admits a dialer
    // without one: the fleet-migration step.
    #[tokio::test]
    async fn client_auth_optional_admits_certless_and_verifies_presented() {
        let pki = Pki::new("p");
        let (sc, sk) = pki.identity("server", SERVER_NAME);
        let (cc, ck) = pki.identity("client", "client.dtn.example.com");
        let ca = pki.ca_certs("p");

        assert!(
            handshakes(
                &server(&ca, &sc, &sk, ClientAuth::Optional),
                &client_without_identity(&ca),
            )
            .await
            .is_ok(),
            "certless dialer must be admitted under optional"
        );
        assert!(
            handshakes(
                &server(&ca, &sc, &sk, ClientAuth::Optional),
                &client_with_identity(&ca, &cc, &ck),
            )
            .await
            .is_ok(),
            "a valid client certificate must verify under optional"
        );
    }

    // `required` refuses a certless dialer and accepts one whose
    // certificate chains to the trusted CA.
    #[tokio::test]
    async fn client_auth_required_refuses_certless_accepts_valid() {
        let pki = Pki::new("p");
        let (sc, sk) = pki.identity("server", SERVER_NAME);
        let (cc, ck) = pki.identity("client", "client.dtn.example.com");
        let ca = pki.ca_certs("p");

        assert!(
            handshakes(
                &server(&ca, &sc, &sk, ClientAuth::Required),
                &client_without_identity(&ca),
            )
            .await
            .is_err(),
            "a certless dialer must be refused under required"
        );
        assert!(
            handshakes(
                &server(&ca, &sc, &sk, ClientAuth::Required),
                &client_with_identity(&ca, &cc, &ck),
            )
            .await
            .is_ok(),
            "a CA-chained client certificate must be accepted under required"
        );
    }

    // A client certificate from a different CA is refused: presenting a
    // certificate means it must verify, under optional and required alike.
    #[tokio::test]
    async fn client_auth_rejects_untrusted_client_ca() {
        let server_pki = Pki::new("server");
        let other_pki = Pki::new("other");
        let (sc, sk) = server_pki.identity("server", SERVER_NAME);
        let server_ca = server_pki.ca_certs("server");

        // The dialer trusts the server's CA (so it accepts the server)
        // but presents an identity minted by an unrelated CA.
        let (cc, ck) = other_pki.identity("client", "client.dtn.example.com");
        let rogue = Tls::builder()
            .ca_certs(server_ca.clone())
            .identity(cc, ck)
            .build()
            .unwrap();

        for policy in [ClientAuth::Optional, ClientAuth::Required] {
            assert!(
                handshakes(&server(&server_ca, &sc, &sk, policy), &rogue)
                    .await
                    .is_err(),
                "a client certificate from an untrusted CA must be refused under {policy:?}"
            );
        }
    }

    // The dialing side still rejects a server outside its trust anchor:
    // the base (non-mutual) guarantee holds.
    #[tokio::test]
    async fn dialer_rejects_untrusted_server() {
        let server_pki = Pki::new("server");
        let other_pki = Pki::new("other");
        let (sc, sk) = server_pki.identity("server", SERVER_NAME);

        let server = server(&server_pki.ca_certs("server"), &sc, &sk, ClientAuth::Off);
        let client = client_without_identity(&other_pki.ca_certs("other"));
        assert!(
            handshakes(&server, &client).await.is_err(),
            "a server certificate outside the dialer's trust anchor must be refused"
        );
    }
}
