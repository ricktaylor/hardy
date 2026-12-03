//! Annotation slots: embedder-private metadata carried with the bundle.
//!
//! A filter pair declares a slot with [`slot!`](crate::slot): a `static`
//! [`Slot`] whose at-rest name is its declaring path, so no two declarations
//! share a name and nothing is registered at run time. Access is Rust
//! visibility on the static. The BPA stores a value as canonically-encoded
//! CBOR, in the clear and unchecked: a slot never carries BPSec-decrypted
//! plaintext or another secret, and a Classifier bounds what it derives
//! from sender-chosen data. See `bpa/docs/filter_subsystem_design.md`.

use core::{
    fmt::{self, Debug, Formatter},
    marker::PhantomData,
};

use hardy_bpv7::eid::Eid;
// `encode::Bytes` is aliased: in this crate a bare `Bytes` is the
// `bytes::Bytes` buffer, not the CBOR byte-string wrapper.
use hardy_cbor::{
    decode::{Error as DecodeError, FromCbor},
    encode::{Bytes as CborBytes, Encoder, ToCbor, emit},
};

use self::state::SlotWrite;
use crate::routing::TableId;

pub(crate) mod state;

/// Declares an annotation slot: a `static` [`Slot`] named, at rest, by its
/// declaring path.
///
/// Declare slots at module scope: the name records the module, not the
/// function. Moving or renaming the declaration renames the slot, so values
/// stored under the old name become unreadable.
///
/// ```
/// use hardy_bpa::filter::slots::MetadataDelta;
///
/// hardy_bpa::slot!(static MARK: u32);
///
/// fn main() {
///     let mut delta = MetadataDelta::default();
///     delta.set(&MARK, &7);
/// }
/// ```
#[macro_export]
macro_rules! slot {
    ($(#[$meta:meta])* $vis:vis static $name:ident: $value:ty $(;)?) => {
        $(#[$meta])*
        $vis static $name: $crate::filter::slots::Slot<$value> =
            $crate::filter::slots::Slot::__declare(
                ::core::concat!(::core::module_path!(), "::", ::core::stringify!($name)),
            );
    };
}

/// A value type storable in an annotation slot: every type that round-trips
/// through the canonical CBOR codec. Implement [`ToCbor`] and [`FromCbor`]
/// rather than this trait.
pub trait SlotValue: ToCbor + FromCbor<Error: From<DecodeError>> {}

impl<T> SlotValue for T
where
    T: ToCbor + FromCbor,
    T::Error: From<DecodeError>,
{
}

/// An owned byte-string slot value.
///
/// Bare byte containers are not [`SlotValue`]s: `hardy-cbor` encodes `[u8]`
/// as an array and reserves the byte string for a borrowing wrapper, which
/// cannot round-trip as a stored value.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Blob(pub Box<[u8]>);

impl ToCbor for Blob {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) {
        CborBytes(&self.0).to_cbor(encoder);
    }
}

impl FromCbor for Blob {
    type Error = DecodeError;

    fn from_cbor(data: &[u8]) -> core::result::Result<(Self, bool, usize), Self::Error> {
        Box::<[u8]>::from_cbor(data).map(|(value, shortest, len)| (Self(value), shortest, len))
    }
}

/// One annotation slot holding a `T`, declared with [`slot!`](crate::slot).
pub struct Slot<T> {
    name: &'static str,
    _value: PhantomData<fn() -> T>,
}

// A derived Debug would needlessly bound `T: Debug`.
impl<T> Debug for Slot<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Slot").field("name", &self.name).finish()
    }
}

impl<T> Slot<T> {
    /// The constructor behind [`slot!`](crate::slot); declare slots with the
    /// macro.
    #[doc(hidden)]
    #[must_use]
    pub const fn __declare(name: &'static str) -> Self {
        Self {
            name,
            _value: PhantomData,
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        self.name
    }
}

/// A Classifier's requested metadata changes, applied by the engine after
/// the invocation returns.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MetadataDelta {
    pub(crate) slots: Vec<SlotWrite>,
    /// The table half of the bundle's `{table, key}` routing inputs. `Some`
    /// writes the persisted value, last writer wins across the chain; `None`
    /// preserves it.
    pub route_table: Option<TableId>,
    /// The key half: the EID the RIB walk looks up in place of the
    /// destination, with the same write semantics as `route_table`. A key
    /// that resolves locally must never be emitted for a bundle that must
    /// forward.
    pub route_key: Option<Eid>,
}

impl MetadataDelta {
    /// Stages a slot write; within one delta the last write to a slot wins.
    pub fn set<T: SlotValue>(&mut self, slot: &Slot<T>, value: &T) {
        self.slots.push(SlotWrite {
            name: slot.name,
            value: emit(value).0.into(),
        });
    }
}

#[cfg(test)]
mod tests {
    mod first {
        crate::slot!(pub static MARK: u32);
    }

    mod second {
        crate::slot!(pub static MARK: u32);
    }

    #[test]
    fn same_named_slots_in_different_modules_are_distinct() {
        assert_eq!(
            first::MARK.name(),
            "hardy_bpa::filter::slots::tests::first::MARK"
        );
        assert_ne!(first::MARK.name(), second::MARK.name());
    }
}
