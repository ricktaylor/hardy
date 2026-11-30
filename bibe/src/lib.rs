/*!
Bundle-in-Bundle Encapsulation (BIBE) for the Hardy BPA.

This crate implements Bundle-in-Bundle Encapsulation (draft-ietf-dtn-bibect),
enabling bundles to be tunneled through intermediate DTN networks by wrapping an
inner bundle inside the payload of an outer bundle. It uses a hybrid CLA/Service
architecture: encapsulation is performed by a [`Cla`](hardy_bpa::cla::Cla)
implementation that intercepts `forward()` calls, while decapsulation is handled by
a [`Service`](hardy_bpa::service::Service) that receives outer bundles, extracts
the inner bundle, and re-injects it into the BPA. Tunnel destinations are registered
as virtual peers, making them routable via standard BPA forwarding. [`register`]
hands the BPA the CLA, which stands the rest up as the BPA registers it.
*/

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc};

use hardy_bpa::bpa::BpaRegistration;
use thiserror::Error as ThisError;

use crate::cla::BibeCla;

mod cla;
mod config;
mod pdu;
mod service;

pub use config::{Config, Tunnel};

/// Registers the BIBE CLA `config` describes with `bpa`.
///
/// The BPA owns the CLA from here on. As the BPA registers it, the CLA
/// adds every tunnel `config` lists as a virtual peer and registers the
/// decapsulation service that re-injects what it decapsulates, so the
/// two halves come up together or not at all.
///
/// # Example
/// ```ignore
/// let config = bibe::Config::new(Eid::new("ipn:1.0"))
///     .with_decap_service_id(Service::Ipn(12))
///     .with_tunnel(NodeId::new("dtn://tunnel1"), Eid::new("ipn:100.12"));
///
/// bibe::register(&config, bpa.clone()).await?;
/// ```
///
/// # Errors
///
/// Returns an error if the registration is refused, if a configured
/// tunnel destination cannot be added as a peer, or if the
/// decapsulation service cannot be registered.
pub async fn register<B>(config: &Config, bpa: Arc<B>) -> Result<(), Error>
where
    B: BpaRegistration + 'static,
{
    // The CLA needs the BPA to register its decapsulation half, and
    // takes it as the trait object so nothing downstream is generic.
    let registration: Arc<dyn BpaRegistration> = bpa.clone();

    bpa.register_cla("bibe", Box::new(BibeCla::factory(config, registration)))
        .await?;

    Ok(())
}

/// Errors from BIBE operations.
///
/// The wrapped source types are named by path: every one of them is called
/// `Error`, so importing them would collide with each other and with this
/// enum.
#[derive(Debug, ThisError)]
pub enum Error {
    /// Invalid CLA address format.
    #[error("Invalid CLA address format")]
    InvalidAddress,
    /// The BIBE-PDU is a segment of a larger bundle; segmentation is not supported.
    #[error("Segmented BIBE-PDUs are not supported")]
    SegmentedPdu,
    /// Failed to parse bundle.
    #[error(transparent)]
    BundleParse(#[from] hardy_bpv7::Error),
    /// Failed to build bundle.
    #[error(transparent)]
    BundleBuild(#[from] hardy_bpv7::builder::Error),
    /// Failed to encode/decode CBOR.
    #[error(transparent)]
    Cbor(#[from] hardy_cbor::decode::Error),
    /// The BPA refused the encapsulated bundle.
    #[error("the BPA refused the encapsulated bundle")]
    Refused,
    /// The CLA half failed: registering it, or dispatching through it.
    #[error(transparent)]
    Cla(#[from] hardy_bpa::cla::Error),
}
