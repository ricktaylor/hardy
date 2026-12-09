//! TCPCLv4 Convergence Layer Adapter for the Bundle Protocol.
//!
//! This crate implements the TCP Convergence-Layer Protocol Version 4 (TCPCLv4)
//! as defined in [RFC 9174](https://www.rfc-editor.org/rfc/rfc9174). It provides
//! a [`Tcpclv4`] CLA that registers with the BPA to send and receive bundles
//! over TCP connections, with optional TLS encryption.
//!
//! # Key types
//!
//! - [`Tcpclv4`] — the convergence layer adapter, created via
//!   [`Tcpclv4::builder`] and registered with a BPA instance through
//!   `hardy_bpa`'s CLA registration.
//! - [`builder::Tcpclv4Builder`] — the fluent constructor; every setting has a
//!   default documented on its method.
//! - [`tls::Tls`] — TLS material (trust anchor, node identity, mutual-TLS
//!   policy), chained from [`tls::Tls::builder`] and loaded by
//!   [`builder::Tcpclv4Builder::build`].
//! - [`config::Config`] — the builder inputs as plain data, for
//!   configuration files; converts with `Tcpclv4::try_from`.
//! - [`enum@Error`] — the generic error for everything TCPCLv4: assembling
//!   and registering the entity, with each sub-concept's error wrapped as a
//!   variant ([`tls::Error`], [`ConnectError`]).
//!
//! # Feature flags
//!
//! - `instrument` — adds `tracing` spans to the async internals.
//! - `serde` — adds `Serialize`/`Deserialize` impls to [`config::Config`]
//!   (the strict kebab-case schema the Hardy servers read),
//!   [`tls::ClientAuth`], and the invariant newtypes ([`ContactTimeout`],
//!   [`KeepaliveInterval`]), so invalid values are rejected at
//!   deserialization.

use core::time::Duration;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

mod codec;
mod connection;
mod error;
mod otel_metrics;
mod session;
mod tcpclv4;
mod transport;
mod writer;

pub mod builder;
pub mod config;
pub mod tls;

pub use self::error::{ConnectError, Error};
pub use self::tcpclv4::Tcpclv4;

/// Seconds to wait for a peer's contact header, bounded so that a value
/// outside RFC 9174 Section 4.2's recommendation (at most 60 seconds, and
/// never the instant timeout of zero) is unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(try_from = "u16", into = "u16")
)]
pub struct ContactTimeout(u16);

/// The error of [`ContactTimeout::try_from`].
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactTimeoutError {
    /// The value is zero or above [`ContactTimeout::MAX`].
    #[error("a contact timeout must be between 1 and 60 seconds (RFC 9174 Section 4.2)")]
    OutOfRange,
}

impl ContactTimeout {
    /// The RFC 9174 Section 4.2 recommended maximum: 60 seconds.
    pub const MAX: ContactTimeout = ContactTimeout(60);

    /// Creates a contact timeout; `None` when `seconds` is zero or above
    /// [`MAX`](Self::MAX).
    pub const fn new(seconds: u16) -> Option<Self> {
        if seconds == 0 || seconds > Self::MAX.0 {
            None
        } else {
            Some(Self(seconds))
        }
    }

    /// The timeout in whole seconds.
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for ContactTimeout {
    type Error = ContactTimeoutError;

    fn try_from(seconds: u16) -> Result<Self, Self::Error> {
        Self::new(seconds).ok_or(ContactTimeoutError::OutOfRange)
    }
}

impl From<ContactTimeout> for u16 {
    fn from(timeout: ContactTimeout) -> Self {
        timeout.0
    }
}

impl From<ContactTimeout> for Duration {
    fn from(timeout: ContactTimeout) -> Self {
        Duration::from_secs(u64::from(timeout.0))
    }
}

/// Keepalive interval proposed during session negotiation, in seconds.
///
/// Zero is a first-class value ([`DISABLED`](Self::DISABLED)): RFC 9174
/// Section 4.7 encodes "KEEPALIVEs are disabled" as a zero interval on
/// the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize), serde(transparent))]
pub struct KeepaliveInterval(u16);

impl KeepaliveInterval {
    /// Keepalives disabled: the wire's zero encoding (RFC 9174 Section 4.7).
    pub const DISABLED: KeepaliveInterval = KeepaliveInterval(0);

    /// Creates a keepalive interval; `0` is [`DISABLED`](Self::DISABLED).
    pub const fn new(seconds: u16) -> Self {
        Self(seconds)
    }

    /// The interval in whole seconds; `0` means keepalives are disabled.
    pub const fn get(self) -> u16 {
        self.0
    }

    /// Whether keepalives are disabled.
    pub const fn is_disabled(self) -> bool {
        self.0 == 0
    }

    /// The interval as a duration; `None` when keepalives are disabled.
    pub const fn duration(self) -> Option<Duration> {
        if self.0 == 0 {
            None
        } else {
            Some(Duration::from_secs(self.0 as u64))
        }
    }

    /// Negotiates the session keepalive against the peer's SESS_INIT
    /// proposal: the minimum of the two (RFC 9174 Section 4.7), where
    /// disabled (zero, on either side) wins.
    pub fn negotiate(self, peer_keepalive: u16) -> KeepaliveInterval {
        KeepaliveInterval(self.0.min(peer_keepalive))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 9174 Section 4.2: 60 seconds is the recommended maximum, so it is
    // in; zero and 61 are out.
    #[test]
    fn contact_timeout_bounds() {
        assert_eq!(ContactTimeout::new(60), Some(ContactTimeout::MAX));
        assert_eq!(ContactTimeout::new(61), None);
        assert_eq!(ContactTimeout::new(0), None);
        assert_eq!(
            ContactTimeout::try_from(0),
            Err(ContactTimeoutError::OutOfRange)
        );
        assert_eq!(ContactTimeout::try_from(1).map(u16::from), Ok(1));
        assert_eq!(u16::from(ContactTimeout::MAX), 60);
        assert_eq!(Duration::from(ContactTimeout::MAX), Duration::from_secs(60));
    }

    // Zero is the wire's own "disabled" encoding (RFC 9174 Section 4.7),
    // not an instant keepalive.
    #[test]
    fn keepalive_interval_zero_is_disabled() {
        assert_eq!(KeepaliveInterval::DISABLED.duration(), None);
        assert_eq!(
            KeepaliveInterval::new(30).duration(),
            Some(Duration::from_secs(30))
        );
    }
}
