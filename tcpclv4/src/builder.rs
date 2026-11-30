//! [`Tcpclv4Builder`]: the fluent constructor for a [`Tcpclv4`], and the
//! [`Tcpclv4Factory`] it produces.

use core::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener};
use std::sync::Arc;

use hardy_bpa::cla::{self, AddressType, Cla, ClaInit, Context, Factory};
use tracing::{debug, warn};

use crate::{
    ContactTimeout, KeepaliveInterval, Tcpclv4,
    error::{Error, Result},
    otel_metrics,
    tcpclv4::Settings,
    tls::{Tls, TlsBuilder},
};

/// Builder for a [`Tcpclv4`]. Obtain one from
/// [`Tcpclv4::builder`](crate::Tcpclv4::builder).
///
/// Every setting starts at the default documented on its method, so only deviations need to be chained before [`build()`](Self::build).
#[must_use = "a Tcpclv4Builder does nothing unless `build()` is called"]
pub struct Tcpclv4Builder {
    listeners: Vec<SocketAddr>,
    peers: Vec<String>,
    segment_mru: NonZeroU64,
    transfer_mru: NonZeroU64,
    max_idle_connections: usize,
    max_outstanding_transfers: NonZeroUsize,
    connection_rate_limit: NonZeroU32,
    contact_timeout: ContactTimeout,
    keepalive_interval: KeepaliveInterval,
    tls: Option<TlsBuilder>,
}

impl Tcpclv4Builder {
    // The private defaults applied by `new()`; each value is documented
    // on its setter, the single place it is part of the API.
    // `REGISTERED_LISTEN_ADDRESS` is the IANA-registered TCPCL address,
    // on all interfaces: port 4556 (RFC 9174 Section 4.1).
    const REGISTERED_LISTEN_ADDRESS: SocketAddr =
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 4556);
    const DEFAULT_SEGMENT_MRU: NonZeroU64 = NonZeroU64::new(16384).unwrap();
    const DEFAULT_TRANSFER_MRU: NonZeroU64 = NonZeroU64::new(0x4000_0000).unwrap();
    const DEFAULT_MAX_IDLE_CONNECTIONS: usize = 6;
    const DEFAULT_MAX_OUTSTANDING_TRANSFERS: NonZeroUsize = NonZeroUsize::new(16).unwrap();
    const DEFAULT_CONNECTION_RATE_LIMIT: NonZeroU32 = NonZeroU32::new(64).unwrap();
    const DEFAULT_CONTACT_TIMEOUT: ContactTimeout = ContactTimeout::new(15).unwrap();
    const DEFAULT_KEEPALIVE_INTERVAL: KeepaliveInterval = KeepaliveInterval::new(60);

    pub(crate) fn new() -> Self {
        Self {
            listeners: Vec::new(),
            peers: Vec::new(),
            segment_mru: Self::DEFAULT_SEGMENT_MRU,
            transfer_mru: Self::DEFAULT_TRANSFER_MRU,
            max_idle_connections: Self::DEFAULT_MAX_IDLE_CONNECTIONS,
            max_outstanding_transfers: Self::DEFAULT_MAX_OUTSTANDING_TRANSFERS,
            connection_rate_limit: Self::DEFAULT_CONNECTION_RATE_LIMIT,
            contact_timeout: Self::DEFAULT_CONTACT_TIMEOUT,
            keepalive_interval: Self::DEFAULT_KEEPALIVE_INTERVAL,
            tls: None,
        }
    }

    /// Adds a passive listening element accepting incoming sessions on `address` (RFC 9174 Section 2.1).
    ///
    /// An entity may support zero or more listening elements: chain this once per listener. Without any, the entity only dials out. The socket is bound during [`build()`](Self::build); [`listen_default`](Self::listen_default) is the IANA-registered choice.
    pub fn listen(mut self, address: SocketAddr) -> Self {
        self.listeners.push(address);
        self
    }

    /// Adds a passive listening element on the IANA-registered TCPCL address, `[::]:4556` on all interfaces (RFC 9174 Section 4.1).
    pub fn listen_default(self) -> Self {
        self.listen(Self::REGISTERED_LISTEN_ADDRESS)
    }

    /// Adds a peer the entity dials once a BPA has registered it (RFC 9174 Section 3): a `host:port` resolved when dialed.
    ///
    /// The entity keeps dialing a peer it cannot resolve or reach until a session is established or it is unregistered, so a peer that is not up yet is not an error. Chain this once per peer.
    pub fn peer(mut self, peer: impl Into<String>) -> Self {
        self.peers.push(peer.into());
        self
    }

    /// Largest acceptable single-segment payload advertised in SESS_INIT, in bytes (RFC 9174 Section 4.6).
    ///
    /// Default: 16384 bytes.
    pub fn segment_mru(mut self, mru: NonZeroU64) -> Self {
        self.segment_mru = mru;
        self
    }

    /// Largest acceptable total transfer (bundle) size advertised in SESS_INIT, in bytes (RFC 9174 Section 4.6).
    ///
    /// Default: 1 GiB.
    pub fn transfer_mru(mut self, mru: NonZeroU64) -> Self {
        self.transfer_mru = mru;
        self
    }

    /// Idle connections retained per remote address for reuse by later transfers; zero disables pooling.
    ///
    /// Default: 6.
    pub fn max_idle_connections(mut self, limit: usize) -> Self {
        self.max_idle_connections = limit;
        self
    }

    /// Transfers accepted from the BPA but not yet resolved with an outcome, per peer.
    ///
    /// Bounds the bundles held in memory by in-flight and queued transfers to each peer; at the limit, further forwards to that peer are held unanswered, which is the flow control back to the BPA. Default: 16.
    pub fn max_outstanding_transfers(mut self, limit: NonZeroUsize) -> Self {
        self.max_outstanding_transfers = limit;
        self
    }

    /// Inbound connections accepted per second; the listeners delay accepts beyond this rate.
    ///
    /// Default: 64.
    pub fn connection_rate_limit(mut self, per_second: NonZeroU32) -> Self {
        self.connection_rate_limit = per_second;
        self
    }

    /// Time to wait for the peer's contact header before giving up on a connection.
    ///
    /// [`ContactTimeout`] bounds the wait to RFC 9174 Section 4.2's recommended maximum. Default: 15 seconds.
    pub fn contact_timeout(mut self, timeout: ContactTimeout) -> Self {
        self.contact_timeout = timeout;
        self
    }

    /// Keepalive interval proposed during session negotiation (RFC 9174 Section 5.1.1).
    ///
    /// The negotiated value is the minimum of both peers' proposals. RFC 9174 recommends 30 to 600 seconds on shared networks, and values outside that range are accepted with a warning; zero ([`KeepaliveInterval::DISABLED`]) disables keepalives. Default: 60 seconds.
    pub fn keepalive_interval(mut self, interval: KeepaliveInterval) -> Self {
        if interval.is_disabled() {
            debug!("Session keepalive disabled");
        } else if interval.get() < 30 {
            warn!(
                "RFC9174 Section 5.1.1 specifies keepalive SHOULD be a minimum of 30 seconds for shared networks"
            );
        } else if interval.get() > 600 {
            warn!("RFC9174 specifies keepalive SHOULD be a maximum of 600 seconds");
        }
        self.keepalive_interval = interval;
        self
    }

    /// Disables session keepalives: the SESS_INIT proposal is the wire zero.
    pub fn no_keepalive(self) -> Self {
        self.keepalive_interval(KeepaliveInterval::DISABLED)
    }

    /// Enables TLS with the material [`build()`](Self::build) loads from `tls` (RFC 9174 Section 4.4): sessions negotiate TLS when the peer also advertises it, and plaintext peers are still accepted unless `tls` sets [`TlsBuilder::required`].
    ///
    /// Start one with [`Tls::builder`](crate::tls::Tls::builder); a loading error is returned by `build()`. Replaces any earlier TLS choice. Listeners offer TLS only when an identity is configured; combining listeners with an identity-less required-TLS policy is rejected by `build()`.
    pub fn tls(mut self, tls: TlsBuilder) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Loads the TLS material, binds the listeners, and assembles the factory a BPA builds the [`Tcpclv4`] from.
    ///
    /// The transport is opened here, never inside the factory: a socket
    /// that cannot be bound fails before the BPA is involved.
    ///
    /// # Errors
    ///
    /// Returns an [`enum@Error`] when the TLS material fails to load, when a listener socket cannot be bound, or when listeners are configured under a required-TLS policy without an identity to serve.
    pub fn build(self) -> Result<Tcpclv4Factory> {
        // Register metric descriptions with the global recorder
        otel_metrics::init();

        let tls = self.tls.map(TlsBuilder::build).transpose()?.map(Arc::new);
        if tls.is_none() {
            warn!(
                "No TLS configuration provided - connections will be unencrypted and TLS-requiring peers will refuse connection"
            );
        }

        // Listeners under a required-TLS policy need an identity to serve
        if let Some(tls) = &tls
            && tls.required_without_identity()
            && !self.listeners.is_empty()
        {
            return Err(Error::RequiredTlsWithoutIdentity);
        }

        // Bind the passive listening elements eagerly, so socket failures
        // (port in use, missing privileges) surface here rather than in a
        // background task; accepting starts when the BPA starts the entity
        let mut listeners = Vec::with_capacity(self.listeners.len());
        for address in self.listeners {
            let listener = TcpListener::bind(address)
                .and_then(|listener| {
                    // The runtime's reactor requires non-blocking sockets
                    listener.set_nonblocking(true).map(|()| listener)
                })
                .map_err(|source| Error::BindListener { address, source })?;
            listeners.push(listener);
        }

        Ok(Tcpclv4Factory {
            settings: Settings {
                peers: self.peers,
                contact_timeout: self.contact_timeout,
                keepalive_interval: self.keepalive_interval,
                connection_rate_limit: self.connection_rate_limit,
                segment_mru: self.segment_mru,
                transfer_mru: self.transfer_mru,
                max_idle_connections: self.max_idle_connections,
                max_outstanding_transfers: self.max_outstanding_transfers,
            },
            listeners,
            tls,
        })
    }
}

/// The factory [`Tcpclv4Builder::build`] returns: the validated settings,
/// the bound listeners and the loaded TLS material, waiting for the
/// context a BPA settles.
///
/// A BPA builds the entity through [`Factory`]. A caller that owns the
/// entity itself, rather than handing it over, mints a [`Context`] and
/// calls [`build`](Self::build).
pub struct Tcpclv4Factory {
    settings: Settings,
    listeners: Vec<TcpListener>,
    tls: Option<Arc<Tls>>,
}

impl Tcpclv4Factory {
    /// Builds the entity under the terms `cx` carries.
    pub fn build(self, cx: Context) -> Arc<Tcpclv4> {
        Tcpclv4::new(self.settings, self.listeners, self.tls, cx)
    }
}

impl Factory for Tcpclv4Factory {
    // The configured transfer MRU is this entity's receive limit; the BPA
    // folds it with its own and settles the effective cap.
    fn init(&self) -> ClaInit {
        ClaInit {
            address_type: Some(AddressType::Tcp),
            max_bundle_size: Some(self.settings.transfer_mru),
            ..Default::default()
        }
    }

    fn build(self: Box<Self>, cx: Context) -> cla::Result<Arc<dyn Cla>> {
        Ok((*self).build(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every default matches its defining const, no listener exists
    // until one is added, and a plaintext build cannot fail.
    #[test]
    fn defaults_are_applied() {
        let builder = Tcpclv4Builder::new();
        assert!(builder.listeners.is_empty());
        assert_eq!(builder.segment_mru, Tcpclv4Builder::DEFAULT_SEGMENT_MRU);
        assert_eq!(builder.transfer_mru, Tcpclv4Builder::DEFAULT_TRANSFER_MRU);
        assert_eq!(
            builder.max_idle_connections,
            Tcpclv4Builder::DEFAULT_MAX_IDLE_CONNECTIONS
        );
        assert_eq!(
            builder.connection_rate_limit,
            Tcpclv4Builder::DEFAULT_CONNECTION_RATE_LIMIT
        );
        assert_eq!(
            builder.contact_timeout,
            Tcpclv4Builder::DEFAULT_CONTACT_TIMEOUT
        );
        assert_eq!(
            builder.keepalive_interval,
            Tcpclv4Builder::DEFAULT_KEEPALIVE_INTERVAL
        );

        builder
            .build()
            .expect("a dial-only plaintext build cannot fail");
    }

    // listen_default() is sugar for the IANA-registered address, kept
    // private so the intention has exactly one public spelling.
    #[test]
    fn listen_default_is_the_registered_address() {
        let builder = Tcpclv4Builder::new().listen_default();
        assert_eq!(
            builder.listeners,
            vec![Tcpclv4Builder::REGISTERED_LISTEN_ADDRESS]
        );
    }
}
