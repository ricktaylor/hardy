//! The TLS error taxonomy: every failure that concerns a file or
//! directory names it, so certificate problems stay attributable to the
//! exact path that caused them.

use std::{io, path::PathBuf};

use rustls::{pki_types::pem, server::VerifierBuilderError};
use thiserror::Error;

/// Shorthand for results whose error is [`enum@Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Errors from loading or validating TLS material, returned by
/// [`TlsBuilder::build`](super::TlsBuilder::build).
#[derive(Error, Debug)]
pub enum Error {
    /// Reading or parsing the certificate PEM file failed.
    #[error("failed to load certificate from '{}': {source}", .path.display())]
    LoadCertificate {
        path: PathBuf,
        #[source]
        source: pem::Error,
    },

    /// Reading or parsing the private key PEM file failed.
    #[error("failed to load private key from '{}': {source}", .path.display())]
    LoadPrivateKey {
        path: PathBuf,
        #[source]
        source: pem::Error,
    },

    /// The crypto provider has no cipher suite or key-exchange group for TLS 1.2 or 1.3.
    #[error("the crypto provider supports neither TLS 1.2 nor TLS 1.3: {0}")]
    UnsupportedProvider(#[source] rustls::Error),

    /// rustls rejected the private key, or found it does not match the
    /// certificate it is paired with.
    #[error("the private key does not serve the certificate in '{}'", .path.display())]
    InvalidIdentity {
        path: PathBuf,
        #[source]
        source: rustls::Error,
    },

    /// Building the server-certificate verifier from the trust anchors failed.
    #[error("failed to build the server-certificate verifier from '{}'", .path.display())]
    BuildServerVerifier {
        path: PathBuf,
        #[source]
        source: VerifierBuilderError,
    },

    /// Building the client-certificate verifier from the trust anchors failed.
    #[error("failed to build the client-certificate verifier from '{}': {source}", .path.display())]
    BuildClientVerifier {
        path: PathBuf,
        #[source]
        source: VerifierBuilderError,
    },

    /// No trust anchor was chained before building.
    #[error(
        "No TLS trust anchor is configured: set ca-certs, \
        or insecure-skip-verify for testing only"
    )]
    NoTrustAnchor,

    /// Client verification is enabled without an identity to serve with.
    #[error("client-auth requires an identity (certificate and key)")]
    ClientAuthWithoutIdentity,

    /// Client verification is enabled with insecure trust, which has no
    /// anchors to verify dialers against.
    #[error("client-auth requires ca-certs trust anchors: insecure-skip-verify provides none")]
    ClientAuthWithoutAnchors,

    /// Node ID authentication was enabled under the insecure trust policy,
    /// which verifies no certificate a NODE-ID could be read from.
    #[error("node-id-auth requires ca-certs trust anchors: insecure-skip-verify provides none")]
    NodeIdAuthWithoutAnchors,

    /// CRLs were configured under the insecure trust policy, which verifies
    /// no certificate path a CRL could revoke a certificate in.
    #[error("crls requires ca-certs trust anchors: insecure-skip-verify provides none")]
    CrlsWithoutAnchors,

    /// Enumerating the CA certificate directory or one of its entries failed.
    #[error("failed to read CA certificate directory '{}': {source}", .path.display())]
    ReadCaCerts {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// The trust store rejected a parsed CA certificate.
    #[error("failed to add CA certificate from '{}' to the trust store: {source}", .path.display())]
    AddTrustAnchor {
        path: PathBuf,
        #[source]
        source: rustls::Error,
    },

    /// The configured CA certificate directory does not exist.
    #[error("no CA certificate directory at '{}'", .path.display())]
    CaCertsMissing { path: PathBuf },

    /// The configured CA certificate path is not a directory.
    #[error("the CA certificate path '{}' is a file, not a directory", .path.display())]
    CaCertsNotADirectory { path: PathBuf },

    /// The CA certificate directory contained no loadable certificates.
    #[error("no certificates found in CA certificate directory '{}'", .path.display())]
    CaCertsEmpty { path: PathBuf },

    /// Enumerating the CRL directory or one of its entries failed.
    #[error("failed to read CRL directory '{}'", .path.display())]
    ReadCrls {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// rustls rejected a CRL read from the file.
    #[error("invalid CRL in '{}'", .path.display())]
    InvalidCrl {
        path: PathBuf,
        #[source]
        source: VerifierBuilderError,
    },

    /// The configured CRL directory does not exist.
    #[error("no CRL directory at '{}'", .path.display())]
    CrlsMissing { path: PathBuf },

    /// The configured CRL path is not a directory.
    #[error("the CRL path '{}' is a file, not a directory", .path.display())]
    CrlsNotADirectory { path: PathBuf },

    /// The CRL directory contained no loadable CRLs.
    #[error("no CRLs found in CRL directory '{}'", .path.display())]
    CrlsEmpty { path: PathBuf },

    /// Two different CRLs of the same scope, neither newer than the other
    /// by CRL number or, where either has none, by thisUpdate.
    #[error(
        "'{}' and '{}' hold different CRLs of the same scope, and neither is newer",
        .path.display(),
        .other.display()
    )]
    AmbiguousCrls { path: PathBuf, other: PathBuf },
}
