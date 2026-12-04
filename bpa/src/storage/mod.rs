//! BPA storage subsystem.
//!
//! The backend contract — what an external storage backend implements
//! against — lives in [`backend`] and is re-exported here for convenience.
//! Streaming primitives used by the contract live in [`crate::stream`].
//! Everything else in this module (the in-process `Store`, the dispatcher
//! channel, the reaper, the recover/reassembly helpers) is BPA-internal
//! infrastructure.

pub mod backend;

mod bundle_cache;
mod bundle_mem;
mod metadata_mem;
mod reaper;

pub(crate) mod adu_reassembly;
pub(crate) mod channel;
pub(crate) mod recover;
pub(crate) mod store;

pub use self::{
    backend::*, bundle_cache::CachedBundleStorage, bundle_mem::BundleMemStorage,
    metadata_mem::MetadataMemStorage,
};
