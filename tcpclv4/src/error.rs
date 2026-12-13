use std::{io, net::SocketAddr};

use crate::{codec, tls};

/// Convenience alias used throughout the crate so callers can write
/// `error::Result<T>` instead of `Result<T, error::Error>`.
pub type Result<T> = std::result::Result<T, Error>;

/// The generic error for everything related to TCPCLv4: assembling and
/// registering the entity, with each sub-concept's own error wrapped as a
/// variant ([`tls::Error`], [`ConnectError`]).
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum Error {
    /// Binding a passive listening element's socket failed at
    /// `Tcpclv4Builder::build`, so port conflicts and missing privileges
    /// surface as construction errors instead of background-task logs.
    #[error("failed to bind the listener on '{address}': {source}")]
    BindListener {
        address: SocketAddr,
        #[source]
        source: io::Error,
    },

    /// Listeners are configured with TLS required but no identity to
    /// serve: they could accept neither TLS nor plaintext sessions.
    #[error(
        "TLS is required but no identity (certificate and key) is configured: \
        the listeners could serve neither TLS nor plaintext"
    )]
    RequiredTlsWithoutIdentity,

    /// The entity is already registered with a BPA; the sink and the
    /// bound listener sockets were consumed by the first registration.
    #[error("the entity is already registered")]
    AlreadyRegistered,

    /// A TLS error surfaced at the crate boundary: loading or validating
    /// the TLS material built by `tls::Tls::builder()`.
    #[error("tls error: {0}")]
    Tls(#[from] tls::Error),

    /// A dial from [`Tcpclv4::connect`](crate::Tcpclv4::connect) failed.
    #[error(transparent)]
    Connect(#[from] ConnectError),
}

/// How a dial from [`Tcpclv4::connect`](crate::Tcpclv4::connect) failed.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum ConnectError {
    /// The TCP connection, the TLS handshake, the peer's contact header or
    /// its SESS_INIT did not arrive within the contact timeout.
    #[error("timed out waiting for the peer")]
    Timeout,

    /// The peer closed the connection before the session was established.
    #[error("peer closed the connection")]
    PeerHangup,

    /// The entity is shutting down.
    #[error("the entity is shutting down")]
    ShuttingDown,

    /// The peer did not speak TCPCLv4: a wrong contact header or protocol
    /// version, a TLS policy the two ends cannot both satisfy, or a
    /// SESS_INIT this entity cannot accept.
    #[error("the peer is not a TCPCLv4 speaker")]
    InvalidProtocol,

    /// The connection's I/O failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl From<codec::Error> for ConnectError {
    fn from(e: codec::Error) -> Self {
        match e {
            codec::Error::Io(e) => ConnectError::Io(e),
            _ => ConnectError::InvalidProtocol,
        }
    }
}
