#[cfg(feature = "grpc")]
use std::{io, net::SocketAddr};

use config::ConfigError;
#[cfg(feature = "grpc")]
use tonic::transport;

use crate::config::KeyFileError;

/// An error from the BPA server's startup.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The configuration could not be read or parsed.
    #[error("failed to read configuration")]
    ConfigRead(#[from] ConfigError),

    /// A key file fails the owner-only permission policy.
    #[error("insecure key file")]
    KeyFile(#[from] KeyFileError),

    /// The gRPC listener could not be bound.
    #[cfg(feature = "grpc")]
    #[error("failed to bind gRPC listener on {address}")]
    Bind {
        address: SocketAddr,
        #[source]
        source: io::Error,
    },

    /// The gRPC transport failed while serving.
    #[cfg(feature = "grpc")]
    #[error("gRPC server failed while serving")]
    Serve(#[source] transport::Error),
}
