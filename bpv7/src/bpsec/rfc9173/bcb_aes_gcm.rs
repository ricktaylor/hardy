use alloc::{boxed::Box, string::ToString, sync::Arc, vec::Vec};
use core::{
    fmt::{self, Debug, Formatter},
    ops::Range,
};

use aes_gcm::{
    AeadCore, AeadInOut, Aes128Gcm, Aes256Gcm, AesGcm, KeyInit, KeySizeUser,
    aead::{Aead, Nonce, Payload, Tag, array::typenum::Unsigned},
    aes::{
        Aes128, Aes256,
        cipher::{
            BlockCipherEncrypt, BlockSizeUser,
            consts::{U8, U9, U10, U11, U12, U13, U14, U15, U16},
        },
    },
};
use hardy_cbor::{
    decode::FromCbor,
    encode::{Array, Encoder, Raw, ToCbor},
};
use zeroize::Zeroizing;

use super::{
    ScopeFlags, canonical_primary, decode_wrapped_key,
    iv::Iv,
    key_wrap::{HeldKey, KeyWrap},
    rand_array, rand_bytes,
};
use crate::{
    HashMap,
    bpsec::{
        Context, Error,
        bcb::{self, OperationArgs},
        key::{self, Key, KeySource},
        parse,
    },
    eid::Eid,
};
/// The RFC 9173 §4.3.2 variant parameter. A foreign wire value is a
/// legitimate RFC 9172 pass-through state, carried as `Unrecognised`;
/// the encrypt key checks never produce it, so it cannot reach the
/// cipher dispatch.
#[allow(clippy::upper_case_acronyms)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AesVariant {
    A128GCM,
    #[default]
    A256GCM,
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

#[derive(Debug, PartialEq, Eq)]
pub struct Parameters {
    pub iv: Iv,
    pub aes_variant: AesVariant,
    pub wrapped_key: Option<Box<[u8]>>,
    pub aad_scope_flags: ScopeFlags,
}

impl Parameters {
    fn from_cbor(parameters: HashMap<u64, Range<usize>>, data: &[u8]) -> Result<Self, Error> {
        let mut iv = None;
        let mut aes_variant = None;
        let mut wrapped_key = None;
        let mut aad_scope_flags = None;
        for (id, range) in parameters {
            match id {
                1 => iv = Some(parse::decode_box(range, data)?),
                2 => {
                    aes_variant = Some(hardy_cbor::decode::parse(parse::bounded_slice(
                        data, range,
                    )?)?)
                }
                3 => wrapped_key = Some(decode_wrapped_key(range, data)?),
                4 => {
                    aad_scope_flags = Some(hardy_cbor::decode::parse(parse::bounded_slice(
                        data, range,
                    )?)?)
                }
                _ => return Err(Error::InvalidContextParameter(id)),
            }
        }

        // The RFC 9173 §4.3.1 length bound lives in `Iv::from_bytes`.
        let iv: Box<[u8]> = iv.ok_or(Error::MissingContextParameter(1))?;

        Ok(Self {
            iv: Iv::from_bytes(&iv)?,
            aes_variant: aes_variant.unwrap_or_default(),
            wrapped_key,
            aad_scope_flags: aad_scope_flags.unwrap_or_default(),
        })
    }
}

impl ToCbor for Parameters {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        let mut mask: u32 = 1 << 1;
        if self.aes_variant != AesVariant::default() {
            mask |= 1 << 2;
        }
        if self.wrapped_key.is_some() {
            mask |= 1 << 3;
        }
        if self.aad_scope_flags != ScopeFlags::default() {
            mask |= 1 << 4;
        }
        encoder.emit_array(Some(mask.count_ones() as usize), |a| {
            for b in 1..=4 {
                if mask & (1 << b) != 0 {
                    match b {
                        1 => a.emit(&(b, &hardy_cbor::encode::Bytes(self.iv.as_slice()))),
                        2 => a.emit(&(b, &self.aes_variant)),
                        3 => a.emit(&(
                            b,
                            &hardy_cbor::encode::Bytes(self.wrapped_key.as_ref().unwrap()),
                        )),
                        4 => a.emit(&(b, &self.aad_scope_flags)),
                        _ => unreachable!("loop range is 1..=4"),
                    }
                }
            }
        })
    }
}

#[derive(Debug)]
pub struct Results(pub Option<Box<[u8]>>);

impl Results {
    fn from_cbor(results: HashMap<u64, Range<usize>>, data: &[u8]) -> Result<Self, Error> {
        let mut r = None;
        for (id, range) in results {
            match id {
                1 => r = Some(parse::decode_box(range, data)?),
                _ => return Err(Error::InvalidContextResult(id)),
            }
        }

        Ok(Self(r))
    }
}

impl ToCbor for Results {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        if let Some(r) = self.0.as_ref() {
            encoder.emit(&[&(1, &hardy_cbor::encode::Bytes(r))]);
        } else {
            encoder.emit::<[u8; 0]>(&[])
        }
    }
}

fn build_data(flags: &ScopeFlags, args: &bcb::OperationArgs) -> Result<Vec<u8>, Error> {
    let mut encoder = Encoder::new();
    // RFC 9173 §4.7.2 step 1: the AAD starts with the scope flags with
    // reserved and unassigned bits set to 0, so only the named flags are
    // carried over.
    encoder.emit(&ScopeFlags {
        include_primary_block: flags.include_primary_block,
        include_target_header: flags.include_target_header,
        include_security_header: flags.include_security_header,
        ..Default::default()
    });

    if flags.include_primary_block {
        let raw = args
            .blocks
            .block(0)
            .and_then(|v| v.1.available())
            .expect("Missing primary block!");
        let raw = raw.as_ref();
        // RFC 9172 §4: AAD requires the canonical (deterministic) form.
        encoder.emit(&Raw(&canonical_primary(raw)?));
    }

    if flags.include_target_header {
        let target_block = args
            .blocks
            .block(args.target)
            .ok_or(Error::MissingSecurityTarget)?
            .0;
        encoder.emit(&target_block.block_type);
        encoder.emit(&args.target);
        encoder.emit(&target_block.flags);
    }

    if flags.include_security_header {
        let source_block = args
            .blocks
            .block(args.security_block)
            .ok_or(Error::MissingSecurityTarget)?
            .0;
        encoder.emit(&source_block.block_type);
        encoder.emit(&args.security_block);
        encoder.emit(&source_block.flags);
    }

    Ok(encoder.build())
}

// Deliberately generic over the cipher (and hence its nonce size) for the
// 8-16 byte IV round-trip test, so the slice-to-nonce conversion stays.
fn encrypt_inner<C: Aead>(
    cipher: C,
    iv: &[u8],
    aad: &[u8],
    msg: &[u8],
) -> Result<Box<[u8]>, Error> {
    let nonce = <&Nonce<C>>::try_from(iv).map_err(|_| Error::EncryptionFailed)?;
    cipher
        .encrypt(nonce, Payload { msg, aad })
        .map(Into::into)
        .map_err(|_| Error::EncryptionFailed)
}

/// The length of a BCB-AES-GCM authentication tag, whatever the variant
/// (RFC 9173 §4.3.2, §4.4.1): the 128 bits `aes-gcm` produces by default.
const TAG_LEN: usize = <Aes256Gcm as AeadCore>::TagSize::USIZE;

/// A BCB-AES-GCM decryption of a target whose data streams past.
///
/// AES-GCM's keyed state derives from the content-encryption key whatever
/// its shape, so the decryptor holds that key, zeroized on drop, across the
/// stream. It collects the ciphertext and decrypts it whole when finished,
/// the tag checked before any plaintext is returned.
pub struct Decryptor {
    operation: Operation,
    cek: Zeroizing<Box<[u8]>>,
    aad: Vec<u8>,
    ciphertext: Vec<u8>,
    target_len: u64,
    plaintext_len: u64,
    overrun: bool,
}

// By hand: lengths only, never the key.
impl Debug for Decryptor {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decryptor")
            .field("target_len", &self.target_len)
            .field("plaintext_len", &self.plaintext_len)
            .field("received", &self.ciphertext.len())
            .finish_non_exhaustive()
    }
}

impl Decryptor {
    /// The plaintext's length: the target's data, less the tag when it
    /// carries one.
    pub(crate) fn plaintext_len(&self) -> u64 {
        self.plaintext_len
    }

    /// Absorbs the next run of the target's data. A run that would carry it
    /// past its length is refused, and fails the decryption.
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        let new_len = (self.ciphertext.len() as u64).saturating_add(bytes.len() as u64);
        if self.overrun || new_len > self.target_len {
            self.overrun = true;
            return;
        }
        self.ciphertext.extend_from_slice(bytes);
    }

    /// Decrypts the target's data, every byte of it absorbed: the
    /// plaintext, once the tag has authenticated it (constant-time
    /// comparison). Fails with [`Error::DecryptionFailed`] when the tag
    /// does not authenticate or the data was not exactly its length.
    pub(crate) fn finish(self) -> Result<Zeroizing<Box<[u8]>>, Error> {
        if self.overrun || self.ciphertext.len() as u64 != self.target_len {
            return Err(Error::DecryptionFailed);
        }
        let (op, cek, aad, data) = (&self.operation, &self.cek, &self.aad, &self.ciphertext);
        match op.parameters.aes_variant {
            AesVariant::A128GCM => op.decrypt_gcm::<Aes128>(cek, aad, data),
            AesVariant::A256GCM => op.decrypt_gcm::<Aes256>(cek, aad, data),
            // `begin_decrypt` refuses it.
            AesVariant::Unrecognised(_) => Err(Error::UnsupportedOperation),
        }
    }
}

#[derive(Debug)]
pub struct Operation {
    pub parameters: Arc<Parameters>,
    pub results: Results,
}

impl Operation {
    pub(crate) fn is_unsupported(&self) -> bool {
        matches!(self.parameters.aes_variant, AesVariant::Unrecognised(_))
    }

    // Whether the AAD scope puts the primary block in this operation's
    // additional authenticated data (RFC 9173 §4.7.2).
    pub(crate) fn scope_includes_primary(&self) -> bool {
        self.parameters
            .aad_scope_flags
            .clone()
            .canonicalize()
            .include_primary_block
    }

    pub(crate) fn encrypt(
        jwk: &Key,
        scope_flags: ScopeFlags,
        args: bcb::OperationArgs,
    ) -> Result<(Self, Box<[u8]>), Error> {
        // The emitted parameter and the IPPT/AAD below must agree on what an
        // alias bit in `unrecognised` covers.
        let scope_flags = scope_flags.canonicalize();
        let payload = args
            .blocks
            .block(args.target)
            .ok_or(Error::MissingSecurityTarget)?
            .1
            .available()
            .ok_or(Error::MissingSecurityTarget)?;

        if let Some(ops) = &jwk.operations
            && !ops.contains(&key::Operation::Encrypt)
        {
            return Err(Error::InvalidKey(key::Operation::Encrypt, jwk.clone()));
        }

        // Bind the wrap algorithm once; the wrap step below dispatches
        // through it instead of re-matching `jwk.key_algorithm`. `None`
        // means direct use of the KEK.
        let key_wrap = match &jwk.key_algorithm {
            Some(key::KeyAlgorithm::Direct) | None => None,
            Some(alg) => Some(
                KeyWrap::from_bare_alg(*alg)
                    .ok_or_else(|| Error::InvalidKey(key::Operation::Encrypt, jwk.clone()))?,
            ),
        };

        if key_wrap.is_some()
            && let Some(ops) = &jwk.operations
            && !ops.contains(&key::Operation::WrapKey)
        {
            return Err(Error::InvalidKey(key::Operation::WrapKey, jwk.clone()));
        }

        let variant = match &jwk.enc_algorithm {
            Some(key::EncAlgorithm::A128GCM) => AesVariant::A128GCM,
            None | Some(key::EncAlgorithm::A256GCM) => AesVariant::A256GCM,
            _ => return Err(Error::InvalidKey(key::Operation::Encrypt, jwk.clone())),
        };

        let cek = if key_wrap.is_some() {
            Some(Zeroizing::from(match variant {
                AesVariant::A128GCM => rand_bytes::<16>()?,
                AesVariant::A256GCM => rand_bytes::<32>()?,
                // Dead in practice: the match above never yields it.
                AesVariant::Unrecognised(_) => {
                    return Err(Error::InvalidKey(key::Operation::Encrypt, jwk.clone()));
                }
            }))
        } else {
            None
        };

        let key::Type::OctetSequence { key: kek } = &jwk.key_type else {
            return Err(Error::InvalidKey(key::Operation::Encrypt, jwk.clone()));
        };

        let aad = build_data(&scope_flags, &args)?;

        let active_cek = cek
            .as_ref()
            .map_or(kek.expose_secret(), |cek: &Zeroizing<Box<[u8]>>| {
                cek.as_ref()
            });

        // 12-byte IV: the RFC 9173 §4.3.1 SHOULD.
        let iv = Iv::B12(rand_array::<12>()?);

        let ciphertext = match variant {
            AesVariant::A128GCM => Aes128Gcm::new_from_slice(active_cek)
                .map_err(|e| Error::Algorithm(e.to_string()))
                .and_then(|cipher| encrypt_inner(cipher, iv.as_slice(), &aad, payload.as_ref())),
            AesVariant::A256GCM => Aes256Gcm::new_from_slice(active_cek)
                .map_err(|e| Error::Algorithm(e.to_string()))
                .and_then(|cipher| encrypt_inner(cipher, iv.as_slice(), &aad, payload.as_ref())),
            // Dead in practice: the enc-algorithm match above never yields it.
            AesVariant::Unrecognised(_) => {
                Err(Error::InvalidKey(key::Operation::Encrypt, jwk.clone()))
            }
        }?;

        let key = if let (Some(cek), Some(key_wrap)) = (&cek, key_wrap) {
            Some(
                key_wrap
                    .wrap_key(kek.expose_secret(), cek)
                    .map_err(|e| Error::Algorithm(e.to_string()))?
                    .into(),
            )
        } else {
            None
        };

        Ok((
            Self {
                parameters: Arc::new(Parameters {
                    iv,
                    aes_variant: variant,
                    wrapped_key: key,
                    aad_scope_flags: scope_flags,
                }),
                results: Results(None),
            },
            ciphertext,
        ))
    }

    /// Begins decrypting a target whose block-type-specific data streams
    /// past: the key is resolved, and in key-wrap mode the CEK unwrapped,
    /// and the additional authenticated data built from the resident
    /// headers, so a missing or unusable key is known before the first
    /// byte. `target_len` is the length of the target's received data, its
    /// authentication tag included when the operation carries none.
    pub(crate) fn begin_decrypt<K>(
        &self,
        key_source: &K,
        args: &OperationArgs,
        target_len: u64,
    ) -> Result<Decryptor, Error>
    where
        K: KeySource + ?Sized,
    {
        let aad = build_data(&self.parameters.aad_scope_flags, args)?;
        // The decryptor owns its key, as it outlives the key source's borrow.
        let cek = match self.held_key(key_source, args.source)? {
            HeldKey::Direct(cek) => Zeroizing::new(Box::from(cek)),
            HeldKey::Wrapped {
                kek,
                key_wrap,
                wrapped_key,
            } => {
                let cek = key_wrap
                    .unwrap_key(kek, wrapped_key)
                    .map_err(|_| Error::DecryptionFailed)?;
                // An unwrapped key's length comes from the wire, so a wrong
                // one is a failed decryption, not an unusable key.
                if Some(cek.len()) != self.parameters.aes_variant.key_size() {
                    return Err(Error::DecryptionFailed);
                }
                cek
            }
        };
        // RFC 9173 §4.4: a tag not carried as the security result follows
        // the ciphertext in the target's data.
        let plaintext_len = if self.results.0.is_some() {
            target_len
        } else {
            target_len
                .checked_sub(TAG_LEN as u64)
                .ok_or(Error::DecryptionFailed)?
        };
        Ok(Decryptor {
            operation: Operation {
                parameters: self.parameters.clone(),
                results: Results(self.results.0.clone()),
            },
            cek,
            aad,
            ciphertext: Vec::new(),
            target_len,
            plaintext_len,
            overrun: false,
        })
    }

    /// Checks that `key_source` holds a key this operation can decrypt with,
    /// looked up and checked as [`decrypt`](Self::decrypt) does, without
    /// decrypting.
    ///
    /// # Errors
    ///
    /// [`Error::NoKey`] when it holds none, or holds one whose algorithm,
    /// type, length or `key_ops` does not fit the operation, and
    /// [`Error::UnsupportedOperation`] for a variant this node does not
    /// implement.
    pub(crate) fn require_key<K>(&self, key_source: &K, source: &Eid) -> Result<(), Error>
    where
        K: KeySource + ?Sized,
    {
        self.held_key(key_source, source).map(|_| ())
    }

    /// Looks up the key the security source keyed this operation with and
    /// checks that it fits the operation: in key-wrap mode a key-encryption
    /// key with the AES key wrap that unwraps the wrapped key parameter, in
    /// direct mode the content-encryption key itself. The one lookup and
    /// check `begin_decrypt` and `require_key` share.
    ///
    /// A variant this node does not implement is
    /// [`Error::UnsupportedOperation`] whatever the key source holds. A held
    /// key that does not fit is [`Error::NoKey`], as if it were not held: its
    /// `key_ops` does not list `unwrapKey` where the operation carries a
    /// wrapped key, its `enc` names another AES variant, its `alg` names no key
    /// wrap where the operation carries a wrapped key or one where it carries
    /// none, it is not an octet sequence, or it is not the length its `alg`
    /// takes.
    fn held_key<'a, K>(&'a self, key_source: &'a K, source: &Eid) -> Result<HeldKey<'a>, Error>
    where
        K: KeySource + ?Sized,
    {
        if self.is_unsupported() {
            return Err(Error::UnsupportedOperation);
        }
        let operations: &[key::Operation] = if self.parameters.wrapped_key.is_some() {
            &[key::Operation::UnwrapKey, key::Operation::Decrypt]
        } else {
            &[key::Operation::Decrypt]
        };
        let jwk = key_source.key(source, operations).ok_or(Error::NoKey)?;
        if self.parameters.wrapped_key.is_some()
            && let Some(ops) = &jwk.operations
            && !ops.contains(&key::Operation::UnwrapKey)
        {
            return Err(Error::NoKey);
        }
        match (self.parameters.aes_variant, jwk.enc_algorithm) {
            (AesVariant::A128GCM, Some(key::EncAlgorithm::A128GCM))
            | (AesVariant::A256GCM, Some(key::EncAlgorithm::A256GCM) | None) => {}
            _ => return Err(Error::NoKey),
        }
        let key::Type::OctetSequence { key } = &jwk.key_type else {
            return Err(Error::NoKey);
        };
        let key = key.expose_secret();
        let (held_key, key_size) = match (&self.parameters.wrapped_key, jwk.key_algorithm) {
            (Some(wrapped_key), key_algorithm) => {
                let key_wrap = key_algorithm
                    .and_then(KeyWrap::from_bare_alg)
                    .ok_or(Error::NoKey)?;
                let held_key = HeldKey::Wrapped {
                    kek: key,
                    key_wrap,
                    wrapped_key,
                };
                (held_key, Some(key_wrap.key_size()))
            }
            (None, None | Some(key::KeyAlgorithm::Direct)) => {
                (HeldKey::Direct(key), self.parameters.aes_variant.key_size())
            }
            (None, Some(_)) => return Err(Error::NoKey),
        };
        if Some(key.len()) != key_size {
            return Err(Error::NoKey);
        }
        Ok(held_key)
    }

    // AES-GCM decryption dispatched on the IV size. RFC 9173 §4.3.1 permits
    // any IV of 8-16 bytes; aes-gcm parameterises the cipher by its nonce
    // size, so each `Iv` arm hands its exact-size array to the corresponding
    // `AesGcm<Aes, Un>` type. Encrypt always emits 12-byte IVs (the RFC's
    // SHOULD); this only widens acceptance on decrypt.
    fn decrypt_gcm<Aes>(
        &self,
        cek: &[u8],
        aad: &[u8],
        data: &[u8],
    ) -> Result<Zeroizing<Box<[u8]>>, Error>
    where
        Aes: BlockSizeUser<BlockSize = U16> + BlockCipherEncrypt + KeyInit,
    {
        macro_rules! decrypt_sized {
            ($n:ty, $iv:expr) => {{
                let cipher =
                    AesGcm::<Aes, $n>::new_from_slice(cek).map_err(|_| Error::DecryptionFailed)?;
                // `From<[u8; N]>` is infallible: the arm proves the size.
                self.decrypt_inner(cipher, Nonce::<AesGcm<Aes, $n>>::from(*$iv), aad, data)
                    .ok_or(Error::DecryptionFailed)
            }};
        }

        // Exhaustive: an out-of-range IV is not a value of the type.
        match &self.parameters.iv {
            Iv::B8(iv) => decrypt_sized!(U8, iv),
            Iv::B9(iv) => decrypt_sized!(U9, iv),
            Iv::B10(iv) => decrypt_sized!(U10, iv),
            Iv::B11(iv) => decrypt_sized!(U11, iv),
            Iv::B12(iv) => decrypt_sized!(U12, iv),
            Iv::B13(iv) => decrypt_sized!(U13, iv),
            Iv::B14(iv) => decrypt_sized!(U14, iv),
            Iv::B15(iv) => decrypt_sized!(U15, iv),
            Iv::B16(iv) => decrypt_sized!(U16, iv),
        }
    }

    fn decrypt_inner<C: Aead + AeadInOut>(
        &self,
        cipher: C,
        nonce: Nonce<C>,
        aad: &[u8],
        msg: &[u8],
    ) -> Option<Zeroizing<Box<[u8]>>> {
        // The tag is the security result, or follows the ciphertext in the
        // target's data (RFC 9173 §4.4). Decrypting in place into one wiped
        // buffer of exact length leaves no unwiped copy in spare capacity.
        let (ciphertext, tag) = match self.results.0.as_ref() {
            Some(tag) => (msg, tag.as_ref()),
            None => msg.split_at_checked(msg.len().checked_sub(TAG_LEN)?)?,
        };
        let tag = <&Tag<C>>::try_from(tag).ok()?;
        let mut plaintext = Zeroizing::new(Box::<[u8]>::from(ciphertext));
        cipher
            .decrypt_inout_detached(&nonce, aad, (&mut plaintext[..]).into(), tag)
            .ok()
            .map(|_| plaintext)
    }

    pub(crate) fn emit_context(&self, encoder: &mut Encoder, source: &Eid) {
        encoder.emit(&Context::BCB_AES_GCM);
        encoder.emit(&1);
        encoder.emit(source);
        encoder.emit(self.parameters.as_ref());
    }

    pub(crate) fn emit_result(&self, array: &mut Array) {
        array.emit(&self.results);
    }
}

pub fn parse(
    asb: parse::AbstractSyntaxBlock,
    data: &[u8],
) -> Result<(Eid, HashMap<u64, bcb::Operation>), Error> {
    asb.into_operations(
        data,
        "RFC9173 AES-GCM parameters",
        "RFC9173 AES-GCM results",
        Parameters::from_cbor,
        Results::from_cbor,
        |parameters, results| {
            bcb::Operation::AES_GCM(Operation {
                parameters,
                results,
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use aes_gcm::{AeadCore, KeyInit};
    use alloc::sync::Arc;
    use core::ops::Range;

    use super::*;
    use crate::HashMap;
    use crate::bpsec::Error;
    use crate::bpsec::key::{EncAlgorithm, KeyAlgorithm, KeySet, Type};
    use crate::bpsec::rfc9173::ScopeFlags;

    // RFC 9173 §4.3.1: decrypt must accept any IV of 8-16 bytes, not only 12.
    // Encrypt with a given nonce size via the crate's own encrypt_inner, then
    // decrypt through the size-dispatching decrypt_gcm and check the round trip.
    #[test]
    fn decrypt_accepts_8_to_16_byte_iv() {
        let key = rand_bytes::<32>().unwrap();
        let aad: &[u8] = b"associated data";
        let plaintext: &[u8] = b"confidential payload";

        macro_rules! roundtrip {
            ($n:ty, $len:expr) => {{
                let iv = Iv::from_bytes(&alloc::vec![0xAB; $len]).unwrap();
                let cipher =
                    AesGcm::<Aes256, $n>::new_from_slice(&key).unwrap();
                let ct = encrypt_inner(cipher, iv.as_slice(), aad, plaintext).unwrap();
                let (ciphertext, tag) = ct.split_at(ct.len() - 16);
                let op = Operation {
                    parameters: Arc::new(Parameters {
                        iv,
                        aes_variant: AesVariant::A256GCM,
                        wrapped_key: None,
                        aad_scope_flags: ScopeFlags::default(),
                    }),
                    results: Results(Some(tag.into())),
                };
                let out = op
                    .decrypt_gcm::<Aes256>(&key, aad, ciphertext)
                    .unwrap_or_else(|e| panic!("IV length {} should decrypt: {e}", $len));
                assert_eq!(out.as_ref(), plaintext, "IV length {} round trip", $len);
            }};
        }

        roundtrip!(U8, 8);
        roundtrip!(U9, 9);
        roundtrip!(U10, 10);
        roundtrip!(U11, 11);
        roundtrip!(U12, 12);
        roundtrip!(U13, 13);
        roundtrip!(U14, 14);
        roundtrip!(U15, 15);
        roundtrip!(U16, 16);
    }

    // A variant this node does not implement makes a key-wrap-mode
    // operation one it cannot process, whether or not the key source holds
    // a key for its source, and before any wrapped key is unwrapped.
    #[test]
    fn an_unrecognised_variant_in_key_wrap_mode_is_unsupported() {
        let operation = Operation {
            parameters: Arc::new(Parameters {
                iv: Iv::from_bytes(&rand_bytes::<12>().unwrap()).unwrap(),
                aes_variant: AesVariant::Unrecognised(99),
                // A 16-byte key wrapped: the key and the 8-byte RFC 3394
                // integrity check value.
                wrapped_key: Some(rand_bytes::<24>().unwrap()),
                aad_scope_flags: ScopeFlags::default(),
            }),
            results: Results(None),
        };
        let source = "ipn:2.1".parse().unwrap();
        let held = KeySet::new(alloc::vec![Key {
            key_type: Type::octet_sequence(rand_bytes::<16>().unwrap()),
            key_algorithm: Some(KeyAlgorithm::A128KW),
            enc_algorithm: Some(EncAlgorithm::A128GCM),
            operations: Some(
                [key::Operation::UnwrapKey, key::Operation::Decrypt]
                    .into_iter()
                    .collect(),
            ),
            ..Key::default()
        }]);
        let verdicts = [
            operation.require_key(&KeySet::EMPTY, &source),
            operation.require_key(&held, &source),
        ];
        assert!(
            matches!(
                verdicts,
                [
                    Err(Error::UnsupportedOperation),
                    Err(Error::UnsupportedOperation)
                ]
            ),
            "{verdicts:?}"
        );
    }

    // A wrapped key parameter is n + 1 64-bit blocks for n of at least two
    // (RFC 3394 §2), or the parameters are refused at parse.
    #[test]
    fn parameters_reject_a_wrapped_key_no_key_wrap_produces() {
        let iv =
            hardy_cbor::encode::emit(&hardy_cbor::encode::Bytes(&rand_bytes::<12>().unwrap())).0;
        let verdicts = [
            rand_bytes::<16>().unwrap(),
            rand_bytes::<28>().unwrap(),
            rand_bytes::<24>().unwrap(),
        ]
        .map(|wrapped_key| {
            let mut data = iv.clone();
            data.extend(hardy_cbor::encode::emit(&hardy_cbor::encode::Bytes(&wrapped_key)).0);
            let params: HashMap<u64, Range<usize>> = [(1, 0..iv.len()), (3, iv.len()..data.len())]
                .into_iter()
                .collect();
            Parameters::from_cbor(params, &data).map(|parameters| parameters.wrapped_key)
        });
        assert!(
            matches!(
                verdicts,
                [
                    Err(Error::InvalidWrappedKeyLength(16)),
                    Err(Error::InvalidWrappedKeyLength(28)),
                    Ok(Some(ref key)),
                ] if key.len() == 24
            ),
            "{verdicts:?}"
        );
    }

    // RFC 9173 §4.3.1: an IV outside the 8-16 byte range is rejected at
    // parse, the one remaining runtime check (`Iv::from_bytes`).
    #[test]
    fn parameters_reject_out_of_range_iv() {
        // Parameter 1 (IV) as a 20-byte CBOR byte string: 0x54 head + 20 bytes.
        let mut data = alloc::vec![0x54u8];
        data.extend_from_slice(&[0u8; 20]);
        let params: HashMap<u64, Range<usize>> = [(1, 0..data.len())].into_iter().collect();
        assert!(matches!(
            Parameters::from_cbor(params, &data),
            Err(Error::InvalidIvLength(20))
        ));

        // A 7-byte IV (0x47 head + 7 bytes) pins the lower boundary.
        let mut data = alloc::vec![0x47u8];
        data.extend_from_slice(&[0u8; 7]);
        let params: HashMap<u64, Range<usize>> = [(1, 0..data.len())].into_iter().collect();
        assert!(matches!(
            Parameters::from_cbor(params, &data),
            Err(Error::InvalidIvLength(7))
        ));

        // A 12-byte IV (0x4C head + 12 bytes) is accepted.
        let mut data = alloc::vec![0x4Cu8];
        data.extend_from_slice(&[0u8; 12]);
        let params: HashMap<u64, Range<usize>> = [(1, 0..data.len())].into_iter().collect();
        assert!(Parameters::from_cbor(params, &data).is_ok());
    }

    fn appended_tag_operation(iv: Iv) -> Operation {
        Operation {
            parameters: Arc::new(Parameters {
                iv,
                aes_variant: AesVariant::A256GCM,
                wrapped_key: None,
                aad_scope_flags: ScopeFlags::default(),
            }),
            results: Results(None),
        }
    }

    // A tag not carried as the security result follows the ciphertext in the
    // target's data (RFC 9173 §4.4.1). The data decrypts to the plaintext and
    // a lone tag to the empty plaintext; data shorter than a tag, a tag's
    // length that is not the tag, and a tampered tag fail.
    #[test]
    fn decrypt_accepts_appended_tag() {
        let tag_len = <Aes256Gcm as AeadCore>::TagSize::USIZE;
        let key = rand_bytes::<32>().unwrap();
        let aad: &[u8] = b"associated data";
        let plaintext: &[u8] = b"confidential payload";
        let iv = Iv::B12(rand_array::<12>().unwrap());
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let data = encrypt_inner(cipher, iv.as_slice(), aad, plaintext).unwrap();
        let op = appended_tag_operation(iv);

        let decrypted = op
            .decrypt_gcm::<Aes256>(&key, aad, &data)
            .expect("the data decrypts");
        assert_eq!(decrypted.as_ref(), plaintext, "the decrypted data");

        let short = op.decrypt_gcm::<Aes256>(&key, aad, &data[..tag_len - 1]);
        assert!(
            matches!(short, Err(Error::DecryptionFailed)),
            "data shorter than a tag: {short:?}"
        );

        let not_the_tag = op.decrypt_gcm::<Aes256>(&key, aad, &data[..tag_len]);
        assert!(
            matches!(not_the_tag, Err(Error::DecryptionFailed)),
            "a tag's length of data that is not the tag: {not_the_tag:?}"
        );

        let mut tampered = data.clone();
        *tampered.last_mut().unwrap() ^= 1;
        let tampered = op.decrypt_gcm::<Aes256>(&key, aad, &tampered);
        assert!(
            matches!(tampered, Err(Error::DecryptionFailed)),
            "a tampered tag: {tampered:?}"
        );

        let iv = Iv::B12(rand_array::<12>().unwrap());
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let tag = encrypt_inner(cipher, iv.as_slice(), aad, &[]).unwrap();
        let empty = appended_tag_operation(iv)
            .decrypt_gcm::<Aes256>(&key, aad, &tag)
            .expect("a lone tag decrypts");
        assert!(
            empty.is_empty(),
            "a lone tag decrypts to the empty plaintext"
        );
    }
}
