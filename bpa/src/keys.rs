use alloc::boxed::Box;

use hardy_bpv7::{
    Bundle,
    bpsec::key::{KeySet, KeySource},
};

/// Selects the key material for a bundle: the flow-level choice of a
/// [`KeySource`], which then resolves individual keys per security block
/// from the security source EID.
pub trait KeyProvider: Send + Sync {
    /// Returns the [`KeySource`] for `bundle`, whose resident bytes are
    /// `data`.
    ///
    /// At an input door `data` may be only a prefix of the bundle, and the
    /// decoded extension fields are not yet available.
    fn key_source(&self, bundle: &Bundle, data: &[u8]) -> Box<dyn KeySource>;
}

/// The default [`KeyProvider`]: no keys.
pub(crate) struct NullKeyProvider;

impl KeyProvider for NullKeyProvider {
    fn key_source(&self, _bundle: &Bundle, _data: &[u8]) -> Box<dyn KeySource> {
        Box::new(KeySet::EMPTY)
    }
}
