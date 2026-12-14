use alloc::{borrow::Cow, boxed::Box, string::ToString, vec};
use core::{
    hash::{Hash, Hasher},
    ops::Range,
};

use aes_gcm::{
    KeySizeUser,
    aes::{Aes128, Aes256},
};
use hardy_cbor::{
    decode::{FromCbor, parse_exact},
    encode::{Encoder, ToCbor},
};
use rand::TryRng;
use sha2::digest::OutputSizeUser as _;
use zeroize::Zeroizing;

use crate::{
    bpsec::{Error, key::Key, parse},
    primary_block,
};
use key_wrap::HeldKey;
pub(crate) mod bcb_aes_gcm;
pub(crate) mod bib_hmac_sha2;

mod iv;
mod key_wrap;
mod mac_tag;

// The key an operation is computed with, from `held_keys`, the keys held for
// it that fit it, in the key source's order: in direct mode the first; under
// key wrap the key that the first key-encryption key to unwrap the wrapped
// key yields, since a key source may hold several for one security source.
// An unwrapped key's length comes from the wire, so a key other than
// `unwrapped_len` bytes long is `failure`, not a reason to try the next.
fn operation_key<'a>(
    held_keys: impl Iterator<Item = HeldKey<'a>>,
    unwrapped_len: Option<usize>,
    failure: Error,
) -> Result<Zeroizing<Box<[u8]>>, Error> {
    let mut held_keys = held_keys.peekable();
    if held_keys.peek().is_none() {
        return Err(Error::NoKey);
    }
    for held_key in held_keys {
        match held_key {
            HeldKey::Direct(key) => return Ok(Zeroizing::new(Box::from(key))),
            HeldKey::Wrapped {
                kek,
                key_wrap,
                wrapped_key,
            } => {
                if let Ok(key) = key_wrap.unwrap_key(kek, wrapped_key) {
                    return if Some(key.len()) == unwrapped_len {
                        Ok(key)
                    } else {
                        Err(failure)
                    };
                }
            }
        }
    }
    Err(failure)
}

/// Return the bytes to feed into BPSec IPPT/AAD for the primary block.
///
/// - Already canonical (`bool = true`): borrows `raw` — zero copy.
/// - Non-canonical (`bool = false`): re-emits to canonical form (owned).
///   Errors if re-encoding fails — once non-canonical is confirmed we
///   cannot silently fall back to raw bytes and produce a wrong IPPT/AAD.
/// - Parse fails: errors — we cannot verify or produce a canonical form.
pub(super) fn canonical_primary(raw: &[u8]) -> Result<Cow<'_, [u8]>, Error> {
    match parse_exact::<(primary_block::PrimaryBlock, bool)>(raw) {
        Ok((_, true)) => Ok(Cow::Borrowed(raw)),
        Ok((pb, false)) => pb.emit().map(Cow::Owned).map_err(|_| Error::NotCanonical),
        Err(_) => Err(Error::NotCanonical),
    }
}

// Decodes a wrapped key parameter. A length no AES key wrap produces, other
// than n + 1 64-bit blocks for n of at least two (RFC 3394 Section 2), is
// `InvalidWrappedKeyLength`.
fn decode_wrapped_key(range: Range<usize>, data: &[u8]) -> Result<Box<[u8]>, Error> {
    let wrapped_key = parse::decode_box(range, data)?;
    if wrapped_key.len() < 24 || !wrapped_key.len().is_multiple_of(8) {
        return Err(Error::InvalidWrappedKeyLength(wrapped_key.len()));
    }
    Ok(wrapped_key)
}

fn rand_bytes<const N: usize>() -> Result<Box<[u8]>, Error> {
    let mut buf = vec![0u8; N].into_boxed_slice();
    rand::rngs::SysRng
        .try_fill_bytes(&mut buf)
        .map_err(|e| Error::Algorithm(e.to_string()))?;
    Ok(buf)
}

fn rand_array<const N: usize>() -> Result<[u8; N], Error> {
    let mut buf = [0u8; N];
    rand::rngs::SysRng
        .try_fill_bytes(&mut buf)
        .map_err(|e| Error::Algorithm(e.to_string()))?;
    Ok(buf)
}

// Tests live in `bpv7/tests/rfc9173.rs` (integration tests using the
// public API — keys, Signer/Encryptor/Editor — per the
// inline-tests-vs-tests/ split convention).

/// Scope flags controlling which bundle fields are included in the IPPT (RFC 9173 Section 3.3/4.3).
///
/// A bit carried in [`unrecognised`](Self::unrecognised) that names a flag
/// is an alias of that flag: it encodes as the flag's bit, so the verifier
/// includes what the bit names. Equality and hashing compare what the value
/// encodes, so an alias equals its named flag. Signing and encryption
/// [`canonicalize`](Self::canonicalize) the scope before computing the
/// IPPT or AAD, so both sides agree on what it covers. Direct field writes
/// are not canonicalized.
#[derive(Debug, Clone)]
pub struct ScopeFlags {
    /// Include the primary block in the Integrity-Protected Plaintext (bit 0).
    pub include_primary_block: bool,
    /// Include the target block header in the IPPT (bit 1).
    pub include_target_header: bool,
    /// Include the security block header in the IPPT (bit 2).
    pub include_security_header: bool,
    /// Any unrecognised scope flag bits, preserved for forward
    /// compatibility; zero when there are none.
    pub unrecognised: u64,
}

impl ScopeFlags {
    /// The empty scope: every flag clear, no unrecognised bits. The
    /// [`Default`] scope is RFC 9173's, all three flags set.
    pub const NONE: Self = Self {
        include_primary_block: false,
        include_target_header: false,
        include_security_header: false,
        unrecognised: 0,
    };

    /// Folds every bit of [`unrecognised`](Self::unrecognised) that names a
    /// flag into its named field; genuinely unrecognised bits are kept.
    ///
    /// A hand-built `unrecognised` encodes bit for bit, so `1 << 0`
    /// *is* `include_primary_block` to the verifier. Code that reads the
    /// named fields must canonicalize first, or it misreads the scope the
    /// bytes carry.
    #[must_use]
    pub fn canonicalize(self) -> Self {
        Self::from(u64::from(&self))
    }

    /// Whether no bit of [`unrecognised`](Self::unrecognised) names a flag —
    /// the form [`canonicalize`](Self::canonicalize) returns. Equality
    /// cannot tell an alias from its canonical form; this can.
    #[must_use]
    pub fn is_canonical(&self) -> bool {
        Self::from(self.unrecognised).unrecognised == self.unrecognised
    }
}

impl PartialEq for ScopeFlags {
    fn eq(&self, other: &Self) -> bool {
        u64::from(self) == u64::from(other)
    }
}

impl Eq for ScopeFlags {}

impl Hash for ScopeFlags {
    fn hash<H: Hasher>(&self, state: &mut H) {
        u64::from(self).hash(state);
    }
}

impl Default for ScopeFlags {
    fn default() -> Self {
        Self {
            include_primary_block: true,
            include_target_header: true,
            include_security_header: true,
            unrecognised: 0,
        }
    }
}

impl From<u64> for ScopeFlags {
    fn from(value: u64) -> Self {
        let mut flags = Self::NONE;
        let mut unrecognised = value;

        if (value & (1 << 0)) != 0 {
            flags.include_primary_block = true;
            unrecognised &= !(1 << 0);
        }
        if (value & (1 << 1)) != 0 {
            flags.include_target_header = true;
            unrecognised &= !(1 << 1);
        }
        if (value & (1 << 2)) != 0 {
            flags.include_security_header = true;
            unrecognised &= !(1 << 2);
        }

        flags.unrecognised = unrecognised;
        flags
    }
}

impl From<&ScopeFlags> for u64 {
    fn from(value: &ScopeFlags) -> Self {
        let mut flags = value.unrecognised;
        if value.include_primary_block {
            flags |= 1 << 0;
        }
        if value.include_target_header {
            flags |= 1 << 1;
        }
        if value.include_security_header {
            flags |= 1 << 2;
        }
        flags
    }
}

impl FromCbor for ScopeFlags {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (value, len) = crate::error::parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((Self::from(value), true, len))
    }
}

impl ToCbor for ScopeFlags {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&u64::from(self));
    }
}

/// The RFC 9173 §3.3.1 SHA variant parameter. A foreign wire value is a
/// legitimate RFC 9172 pass-through state, carried as `Unrecognised`,
/// which a signer refuses.
#[allow(clippy::upper_case_acronyms)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShaVariant {
    /// HMAC 256/256, value 5.
    HMAC_256_256,
    /// HMAC 384/384, value 6.
    #[default]
    HMAC_384_384,
    /// HMAC 512/512, value 7.
    HMAC_512_512,
    /// A value RFC 9173 does not assign.
    Unrecognised(u64),
}

impl ShaVariant {
    // The HMAC key's length in bytes, the HMAC's output (RFC 9173 §3.5),
    // `None` for an unrecognised variant.
    fn key_size(self) -> Option<usize> {
        match self {
            Self::HMAC_256_256 => Some(sha2::Sha256::output_size()),
            Self::HMAC_384_384 => Some(sha2::Sha384::output_size()),
            Self::HMAC_512_512 => Some(sha2::Sha512::output_size()),
            Self::Unrecognised(_) => None,
        }
    }
}

impl ToCbor for ShaVariant {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        match self {
            Self::HMAC_256_256 => encoder.emit(&5),
            Self::HMAC_384_384 => encoder.emit(&6),
            Self::HMAC_512_512 => encoder.emit(&7),
            Self::Unrecognised(v) => encoder.emit(v),
        }
    }
}

impl FromCbor for ShaVariant {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (value, len) = crate::error::parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((
            match value {
                5 => Self::HMAC_256_256,
                6 => Self::HMAC_384_384,
                7 => Self::HMAC_512_512,
                v => Self::Unrecognised(v),
            },
            true,
            len,
        ))
    }
}

/// The RFC 9173 §4.3.2 AES variant parameter. A foreign wire value is a
/// legitimate RFC 9172 pass-through state, carried as `Unrecognised`,
/// which an encryptor refuses.
#[allow(clippy::upper_case_acronyms)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AesVariant {
    /// A128GCM, value 1.
    A128GCM,
    /// A256GCM, value 3.
    #[default]
    A256GCM,
    /// A value RFC 9173 does not assign.
    Unrecognised(u64),
}

impl AesVariant {
    // The content-encryption key's length in bytes, `None` for a foreign
    // variant.
    fn key_size(self) -> Option<usize> {
        match self {
            Self::A128GCM => Some(Aes128::key_size()),
            Self::A256GCM => Some(Aes256::key_size()),
            Self::Unrecognised(_) => None,
        }
    }
}

impl ToCbor for AesVariant {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        match self {
            Self::A128GCM => encoder.emit(&1),
            Self::A256GCM => encoder.emit(&3),
            Self::Unrecognised(v) => encoder.emit(v),
        }
    }
}

impl FromCbor for AesVariant {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (value, len) = crate::error::parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((
            match value {
                1 => Self::A128GCM,
                3 => Self::A256GCM,
                v => Self::Unrecognised(v),
            },
            true,
            len,
        ))
    }
}

// How an RFC 9173 security context keys a security block's operations: with
// the key itself, or with a key generated for the block and wrapped with the
// key-encryption key into the block's wrapped key parameter (RFC 9173 §3.8.2,
// §4.8.2).
#[derive(Clone, Copy)]
enum Keying<'k> {
    Direct(&'k Key),
    Wrapped(&'k Key),
}

/// The BIB-HMAC-SHA2 security context (RFC 9173 §3) a
/// [`Signer`](crate::bpsec::signer::Signer) applies: the key, how it keys each
/// BIB's HMAC, the SHA variant and the integrity scope flags.
#[derive(Clone)]
pub struct BibHmacSha2<'k> {
    keying: Keying<'k>,
    sha_variant: Option<ShaVariant>,
    integrity_scope_flags: ScopeFlags,
}

impl<'k> BibHmacSha2<'k> {
    /// Keys each BIB's HMAC with `key` itself.
    ///
    /// The signer refuses a key whose `key_ops` does not list `sign`, or
    /// whose `alg` names an algorithm other than an HMAC.
    pub fn direct(key: &'k Key) -> Self {
        Self::new(Keying::Direct(key))
    }

    /// Keys each BIB's HMAC with a key generated for that BIB, as long as the
    /// HMAC's output (RFC 9173 §3.5), and wrapped with `kek` into the BIB's
    /// wrapped key parameter (RFC 9173 §3.8.2).
    ///
    /// The signer refuses a key-encryption key whose `key_ops` does not list
    /// `wrapKey`, whose `alg` names an algorithm other than a key wrap, or
    /// that is not the length its key wrap takes; without an `alg`, the key
    /// wrap is the one its length takes.
    pub fn wrapped(kek: &'k Key) -> Self {
        Self::new(Keying::Wrapped(kek))
    }

    /// Sets the SHA variant. Without one, it is the variant a direct key's
    /// `alg` names, else HMAC 384/384, RFC 9173's default (§3.3.1); a direct
    /// key computes only that variant, so the signer refuses another.
    #[must_use]
    pub fn sha_variant(self, sha_variant: ShaVariant) -> Self {
        Self {
            sha_variant: Some(sha_variant),
            ..self
        }
    }

    /// Sets the integrity scope flags, RFC 9173's default (§3.3.3) without
    /// them.
    #[must_use]
    pub fn integrity_scope_flags(self, integrity_scope_flags: ScopeFlags) -> Self {
        Self {
            integrity_scope_flags,
            ..self
        }
    }

    fn new(keying: Keying<'k>) -> Self {
        Self {
            keying,
            sha_variant: None,
            integrity_scope_flags: ScopeFlags::default(),
        }
    }
}

/// The BCB-AES-GCM security context (RFC 9173 §4) an
/// [`Encryptor`](crate::bpsec::encryptor::Encryptor) applies: the key, how it
/// keys each BCB's cipher, the AES variant and the AAD scope flags.
#[derive(Clone)]
pub struct BcbAesGcm<'k> {
    keying: Keying<'k>,
    aes_variant: Option<AesVariant>,
    aad_scope_flags: ScopeFlags,
}

impl<'k> BcbAesGcm<'k> {
    /// Encrypts each target with `key` itself, a content-encryption key.
    ///
    /// The encryptor refuses a key whose `key_ops` does not list `encrypt`,
    /// whose `alg` names an algorithm other than an AES-GCM variant, or that
    /// is not the length the AES variant takes.
    pub fn direct(key: &'k Key) -> Self {
        Self::new(Keying::Direct(key))
    }

    /// Encrypts each target with a content-encryption key generated for its
    /// BCB and wrapped with `kek` into the BCB's wrapped key parameter (RFC
    /// 9173 §4.8.2).
    ///
    /// The encryptor refuses a key-encryption key whose `key_ops` does not
    /// list `wrapKey`, whose `alg` names an algorithm other than a key wrap,
    /// or that is not the length its key wrap takes; without an `alg`, the
    /// key wrap is the one its length takes.
    pub fn wrapped(kek: &'k Key) -> Self {
        Self::new(Keying::Wrapped(kek))
    }

    /// Sets the AES variant. Without one, it is the variant a direct key's
    /// `alg` names, else A256GCM, RFC 9173's default (§4.3.2); a direct key
    /// encrypts only under that variant, so the encryptor refuses another.
    #[must_use]
    pub fn aes_variant(self, aes_variant: AesVariant) -> Self {
        Self {
            aes_variant: Some(aes_variant),
            ..self
        }
    }

    /// Sets the AAD scope flags, RFC 9173's default (§4.3.4) without them.
    #[must_use]
    pub fn aad_scope_flags(self, aad_scope_flags: ScopeFlags) -> Self {
        Self {
            aad_scope_flags,
            ..self
        }
    }

    fn new(keying: Keying<'k>) -> Self {
        Self {
            keying,
            aes_variant: None,
            aad_scope_flags: ScopeFlags::default(),
        }
    }
}
