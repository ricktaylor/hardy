//! Bundle Processing Agent library implementing RFC 9171.
//!
//! The crate is the core of a DTN node: bundle processing ([`bpa`]), the
//! storage abstractions ([`storage`]), the routing infrastructure
//! ([`routing`]), the filter subsystem ([`filter`]), which is the embedder's
//! extension point on the pipeline, and the registries for services
//! ([`services`]) and convergence-layer adapters ([`cla`]). `no_std`
//! support is aspirational: the code is written for `no_std` plus `alloc`,
//! but the default build requires Tokio, and therefore `std`, and the
//! `metrics` crate is `std`-only until a `hardy-metrics` facade provides
//! no-op shims. An embedded target without OS-provided entropy supplies a
//! `getrandom` custom backend; one without native 64-bit atomics enables
//! `critical-section` and provides a critical-section implementation from
//! its HAL. The [`hardy_bpv7`] documentation gives the detailed
//! instructions.
//!
//! # Key types
//!
//! - [`bpa::Bpa`] — the agent, built by [`builder::BpaBuilder`] and
//!   registered against through [`bpa::BpaRegistration`]
//! - [`cla::Cla`] and [`cla::Sink`] — a convergence-layer adapter and its
//!   channel back to the agent
//! - [`services::Service`] and [`services::Application`] — a bundle-level
//!   and a payload-level endpoint
//! - [`routing::RoutingAgent`] — a source of routes for the RIB
//! - [`filter`] — the filter subsystem
//! - [`storage::MetadataStorage`] and [`storage::BundleStorage`] — the
//!   pluggable storage backends
//! - [`stream`] — the streaming primitives the trait surfaces share
//!
//! # Feature flags
//!
//! - `std` — standard library support, propagated to the dependencies
//! - `tokio` (default) — the Tokio runtime; implies `std`
//! - `rfc9173` (default) — the RFC 9173 security contexts, via `hardy-bpv7`
//! - `serde` — `Serialize` and `Deserialize` for the metadata types
//! - `instrument` — `tracing` spans on the async internals
//! - `critical-section` — forwarded to `hardy-bpv7`; required on a target
//!   without native 64-bit atomics, such as thumbv6m
#![cfg_attr(not(feature = "std"), no_std)]
extern crate alloc;

mod dispatcher;
mod otel_metrics;

/// The agent itself: its construction, start and shutdown, and the
/// registration surface components attach through.
pub mod bpa;
/// The fluent constructor of a [`bpa::Bpa`].
pub mod builder;
/// A bundle in the agent's custody: the wire bundle with its processing
/// metadata and status.
pub mod bundle;
/// The convergence-layer adapter surface: the [`cla::Cla`] trait, its
/// [`cla::Sink`], and the address, transfer and registration types.
pub mod cla;
pub mod filter;
/// BPSec key material: the [`keys::KeyProvider`] trait.
pub mod keys;
/// The node's administrative endpoints, which are its configured identity.
pub mod node_ids;
/// Egress flow control: the traits a CLA peer's queues are shaped by.
pub mod policy;
/// Routing: the RIB's tables and actions, and the routing agent surface.
pub mod routing;
/// The service surface: the [`services::Service`] and
/// [`services::Application`] traits and their sinks.
pub mod services;
pub mod storage;
pub mod stream;

/// The generic error type: a boxed error from any subsystem.
pub type Error = Box<dyn core::error::Error + Send + Sync>;

#[cfg(not(feature = "std"))]
use alloc::collections::{BTreeMap, BTreeSet, btree_map};
use alloc::sync::{Arc, Weak};
// The collections are named once here so the `no_std` build swaps in
// hashbrown's maps for every module at once.
#[cfg(feature = "std")]
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map, hash_map};

#[cfg(not(feature = "std"))]
use hashbrown::{HashMap, HashSet, hash_map};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error, info, warn};

// Dependency types that appear in the public API (C24).
pub use bytes::{Bytes, BytesMut};
pub use hardy_async::async_trait;
