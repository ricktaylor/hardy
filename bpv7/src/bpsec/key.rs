use alloc::{boxed::Box, string::String, vec::Vec};
use core::fmt;

use zeroize::Zeroizing;

use crate::{HashSet, eid};

/// Resolves cryptographic keys for BPSec operations by source EID and required operations.
///
/// A key source is `Send + Sync`, so one source can serve every stage that
/// processes a bundle, across `await` points and threads.
pub trait KeySource: Send + Sync {
    /// Returns the keys for `operations` from the security source `source`,
    /// in the order a security context tries them, and none when this
    /// source has none.
    ///
    /// A security context passes over a returned key that does not fit its
    /// operation, by its algorithm, type or length, or under key wrap by a
    /// `key_ops` that does not list `unwrapKey`. In direct mode it uses the
    /// first key that fits; under key wrap it tries each key that fits until
    /// one unwraps the wrapped key. No key that fits is
    /// [`Error::NoKey`](crate::bpsec::Error::NoKey); a verification or
    /// decryption that fails with the keys that fit indicates corruption.
    fn keys<'a>(
        &'a self,
        source: &eid::Eid,
        operations: &'a [Operation],
    ) -> Box<dyn Iterator<Item = &'a Key> + 'a>;
}

/// A collection of cryptographic keys that implements [`KeySource`] alike
/// for every security source: it returns, in order, each key whose
/// `key_ops` lists one of the operations.
#[derive(Debug)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct KeySet {
    /// The keys available for BPSec operations.
    pub keys: Vec<Key>,
}

impl KeySet {
    pub const EMPTY: Self = Self { keys: Vec::new() };

    pub fn new(keys: Vec<Key>) -> Self {
        Self { keys }
    }
}

impl KeySource for KeySet {
    fn keys<'a>(
        &'a self,
        _source: &eid::Eid,
        operations: &'a [Operation],
    ) -> Box<dyn Iterator<Item = &'a Key> + 'a> {
        Box::new(self.keys.iter().filter(|k| {
            k.operations.as_ref().is_some_and(|key_operations| {
                operations.iter().any(|op| key_operations.contains(op))
            })
        }))
    }
}

/// A cryptographic key in JWK-like representation for BPSec operations.
#[derive(Default, Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct Key {
    /// The key type (e.g., symmetric octet sequence, elliptic curve, RSA).
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub key_type: Type,

    /// The key management algorithm, if applicable.
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub key_algorithm: Option<Algorithm>,

    /// The content encryption algorithm, if applicable.
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub enc_algorithm: Option<EncAlgorithm>,

    /// Permitted operations for this key (e.g., sign, verify, encrypt, decrypt).
    #[cfg_attr(feature = "serde", serde(rename = "key_ops"))]
    pub operations: Option<HashSet<Operation>>,

    /// Optional key identifier (JWK `kid`). Not used internally; available for crate users.
    #[cfg_attr(feature = "serde", serde(rename = "kid"))]
    pub id: Option<String>,

    /// Intended key usage (JWK `use`). Not used internally; available for crate users.
    #[cfg_attr(
        feature = "serde",
        serde(rename = "use", skip_serializing_if = "Option::is_none")
    )]
    pub key_use: Option<Use>,
}

/// Raw symmetric key bytes: zeroized on drop, length-only `Debug`, no
/// `Display`, base64url in serde (JWK `k`). The bytes are reachable only
/// through the deliberately named [`SecretBytes::expose_secret`].
#[derive(Clone)]
pub struct SecretBytes(Zeroizing<Box<[u8]>>);

impl SecretBytes {
    /// Builds the secret from raw bytes.
    ///
    /// The input is moved into a zeroize guard before any conversion, so
    /// no reallocation can strand an unwiped copy on the heap. Callers
    /// passing a borrowed slice should wipe their own source buffer.
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        let guarded = Zeroizing::new(bytes.into());
        let mut out = Zeroizing::new(alloc::vec![0u8; guarded.len()].into_boxed_slice());
        out.copy_from_slice(&guarded);
        Self(out)
    }

    /// Deliberate access to the raw bytes for cryptographic use.
    pub fn expose_secret(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "secret({} bytes)", self.0.len())
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for SecretBytes {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // Wiped temporary; the wire form is the JWK base64url string.
        let b64 = Zeroizing::new(BASE64_URL_SAFE_NO_PAD.encode(&*self.0));
        s.serialize_str(&b64)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for SecretBytes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s: Zeroizing<String> = Zeroizing::new(serde::Deserialize::deserialize(d)?);
        // Decode into a wiped buffer sized by the base64 estimate, then
        // copy into an exactly-sized buffer: no unwiped temporaries.
        let mut buf = Zeroizing::new(alloc::vec![0u8; decoded_len_estimate(s.len())]);
        let n = BASE64_URL_SAFE_NO_PAD
            .decode_slice(s.as_bytes(), &mut buf)
            .map_err(serde::de::Error::custom)?;
        let mut out = Zeroizing::new(alloc::vec![0u8; n].into_boxed_slice());
        out.copy_from_slice(&buf[..n]);
        Ok(Self(out))
    }
}

/// JWK key type (`kty`) as defined in RFC 7517.
// The `Debug` derive is safe: `SecretBytes` self-redacts.
#[derive(Default, Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(tag = "kty"))]
pub enum Type {
    /// Elliptic Curve key (`EC`).
    #[cfg_attr(feature = "serde", serde(rename = "EC"))]
    EllipticCurve,
    /// RSA key.
    RSA,
    /// Symmetric octet sequence (`oct`), used by HMAC-SHA2 and AES-GCM contexts.
    #[cfg_attr(feature = "serde", serde(rename = "oct"))]
    OctetSequence {
        /// The raw symmetric key bytes, base64url-encoded for serialization.
        #[cfg_attr(feature = "serde", serde(rename = "k"))]
        key: SecretBytes,
    },
    /// Unrecognized key type.
    #[default]
    #[cfg_attr(feature = "serde", serde(other))]
    Unknown,
}

impl Type {
    /// Builds a symmetric octet-sequence key (`kty: oct`) from raw bytes.
    ///
    /// The bytes are zeroized on drop; callers do not need to handle the
    /// [`SecretBytes`] wrapper themselves.
    pub fn octet_sequence(key: impl Into<Vec<u8>>) -> Self {
        Self::OctetSequence {
            key: SecretBytes::new(key),
        }
    }
}

#[cfg(feature = "serde")]
use base64::{decoded_len_estimate, prelude::*};

/// JWK public key use (`use`) as defined in RFC 7517 Section 4.2.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum Use {
    /// Key is intended for digital signatures or MACs.
    #[cfg_attr(feature = "serde", serde(rename = "sig"))]
    Signature,
    /// Key is intended for encryption.
    #[cfg_attr(feature = "serde", serde(rename = "enc"))]
    Encryption,
    /// Unrecognized use value.
    #[cfg_attr(feature = "serde", serde(other))]
    Unknown,
}

/// JWK key operation (`key_ops`) as defined in RFC 7517 Section 4.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum Operation {
    /// Compute digital signature or MAC.
    #[cfg_attr(feature = "serde", serde(rename = "sign"))]
    Sign,
    /// Verify digital signature or MAC.
    #[cfg_attr(feature = "serde", serde(rename = "verify"))]
    Verify,
    /// Encrypt content.
    #[cfg_attr(feature = "serde", serde(rename = "encrypt"))]
    Encrypt,
    /// Decrypt content and validate decryption, if applicable.
    #[cfg_attr(feature = "serde", serde(rename = "decrypt"))]
    Decrypt,
    /// Encrypt key.
    #[cfg_attr(feature = "serde", serde(rename = "wrapKey"))]
    WrapKey,
    /// Decrypt key.
    #[cfg_attr(feature = "serde", serde(rename = "unwrapKey"))]
    UnwrapKey,
    /// Derive key.
    #[cfg_attr(feature = "serde", serde(rename = "deriveKey"))]
    DeriveKey,
    /// Derive bits not to be used as a key.
    #[cfg_attr(feature = "serde", serde(rename = "deriveBits"))]
    DeriveBits,
    /// Unrecognized operation.
    #[cfg_attr(feature = "serde", serde(other))]
    Unknown,
}

/// Key management algorithm (`alg`) for BPSec key wrapping and HMAC operations.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(tag = "alg"))]
pub enum Algorithm {
    /// Direct use of a shared symmetric key (no key wrapping).
    #[cfg_attr(feature = "serde", serde(rename = "dir"))]
    Direct,
    /// AES-128 Key Wrap.
    A128KW,
    /// AES-192 Key Wrap.
    A192KW,
    /// AES-256 Key Wrap.
    A256KW,
    /// HMAC using SHA-256.
    HS256,
    /// HMAC using SHA-384.
    HS384,
    /// HMAC using SHA-512.
    HS512,
    /// HMAC-SHA256 key derivation with AES-128 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS256+A128KW"))]
    HS256_A128KW,
    /// HMAC-SHA256 key derivation with AES-192 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS256+A192KW"))]
    HS256_A192KW,
    /// HMAC-SHA256 key derivation with AES-256 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS256+A256KW"))]
    HS256_A256KW,
    /// HMAC-SHA384 key derivation with AES-128 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS384+A128KW"))]
    HS384_A128KW,
    /// HMAC-SHA384 key derivation with AES-192 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS384+A192KW"))]
    HS384_A192KW,
    /// HMAC-SHA384 key derivation with AES-256 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS384+A256KW"))]
    HS384_A256KW,
    /// HMAC-SHA512 key derivation with AES-128 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS512+A128KW"))]
    HS512_A128KW,
    /// HMAC-SHA512 key derivation with AES-192 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS512+A192KW"))]
    HS512_A192KW,
    /// HMAC-SHA512 key derivation with AES-256 Key Wrap.
    #[cfg_attr(feature = "serde", serde(rename = "HS512+A256KW"))]
    HS512_A256KW,
    /// Unrecognized algorithm.
    #[cfg_attr(feature = "serde", serde(other))]
    Unknown,
}

/// Content encryption algorithm (`enc`) for BPSec confidentiality operations.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(tag = "enc"))]
pub enum EncAlgorithm {
    /// AES-128 in Galois/Counter Mode.
    A128GCM,
    /// AES-256 in Galois/Counter Mode.
    A256GCM,
    /// Unrecognized encryption algorithm.
    #[cfg_attr(feature = "serde", serde(other))]
    Unknown,
}
