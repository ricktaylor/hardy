//! An implementation of the Bundle Protocol Version 7 ([RFC 9171]): parsing,
//! building, editing and BPSec handling of bundles, `no_std` with `alloc`.
//!
//! # Building a bundle
//!
//! ```rust,cfg(feature = "std")
//! use hardy_bpv7::builder::Builder;
//! use hardy_bpv7::block;
//! use hardy_bpv7::creation_timestamp::CreationTimestamp;
//! use hardy_bpv7::eid::Eid;
//!
//! let source: Eid = "ipn:1.0".parse().unwrap();
//! let destination: Eid = "ipn:2.0".parse().unwrap();
//!
//! let (bundle, cbor) = Builder::new(source.clone(), destination.clone())
//!     .with_report_to(source)
//!     .with_payload("Hello, world!".as_bytes().into())
//!     .build(CreationTimestamp::now())
//!     .unwrap();
//!
//! assert_eq!(bundle.primary.destination, destination);
//! assert!(!cbor.is_empty());
//! ```
//!
//! # Parsing a bundle
//!
//! ```rust,cfg(feature = "std")
//! use hardy_bpv7::builder::Builder;
//! use hardy_bpv7::parse;
//! use hardy_bpv7::creation_timestamp::CreationTimestamp;
//! use hardy_bpv7::eid::Eid;
//!
//! let source: Eid = "ipn:1.0".parse().unwrap();
//! let destination: Eid = "ipn:2.0".parse().unwrap();
//! let (original_bundle, cbor) = Builder::new(source, destination.clone())
//!     .with_payload("Hello, world!".as_bytes().into())
//!     .build(CreationTimestamp::now())
//!     .unwrap();
//!
//! // Keyed BPSec validation is layered on top with `hardy_bpv7::checks`.
//! let parsed = parse::parse(bytes::Bytes::copy_from_slice(&cbor)).unwrap();
//!
//! assert_eq!(parsed.bundle.primary.id, original_bundle.primary.id);
//! assert_eq!(parsed.bundle.primary.destination, original_bundle.primary.destination);
//! ```
//!
//! # `no_std` support
//!
//! Only a heap allocator is required. The feature flags:
//!
//! - **`std`**: system clock access; propagates `std` to dependencies.
//! - **`rfc9173`** (default): the RFC 9173 security contexts, which need
//!   random number generation.
//! - **`serde`**: serialization support; requires `std`.
//! - **`critical-section`**: the atomic fallback for targets without native
//!   CAS, such as Cortex-M0.
//!
//! ## Embedded targets
//!
//! Without OS-provided entropy the `rfc9173` feature needs a custom
//! [`getrandom`] v0.4 backend, selected as its documentation describes.
//!
//! [`getrandom`]: https://docs.rs/getrandom/0.4
//! [RFC 9171]: https://www.rfc-editor.org/rfc/rfc9171.html
#![cfg_attr(not(feature = "std"), no_std)]
extern crate alloc;

#[cfg(feature = "std")]
use std::collections::{HashMap, HashSet};

#[cfg(not(feature = "std"))]
use hashbrown::{HashMap, HashSet};

pub mod block;
pub mod bpsec;
pub mod builder;
pub mod bundle;
pub mod bundle_age;
pub mod checks;
pub mod crc;
pub mod creation_timestamp;
pub mod dtn_time;
pub mod editor;
pub mod eid;
pub mod extension_editor;
pub mod hop_info;
pub mod lifetime;
pub mod parse;
pub mod primary_block;
pub mod reader;
pub mod rewrite;
pub mod status_report;

mod error;
pub use self::error::{CaptureFieldErr, Error};

/// The structural bundle, re-exported for the short path `hardy_bpv7::Bundle`.
pub use self::bundle::Bundle;
