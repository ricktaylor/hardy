use alloc::{borrow::Cow, boxed::Box, string::ToString, sync::Arc};
use core::ops::Range;

use hardy_cbor::{
    decode::FromCbor,
    encode::{Array, Encoder, ToCbor, emit},
};
use hmac::{KeyInit, Mac};

use super::{ScopeFlags, canonical_primary, key_wrap::KeyWrap, mac_tag::MacTag, rand_bytes};
use crate::{
    HashMap, block,
    bpsec::{Context, Error, bib, key, parse},
    eid,
};

/// The RFC 9173 §3.3.1 variant parameter.
///
/// A foreign wire value is carried as `Unrecognised`.
#[allow(clippy::upper_case_acronyms)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShaVariant {
    HMAC_256_256,
    #[default]
    HMAC_384_384,
    HMAC_512_512,
    Unrecognised(u64),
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

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parameters {
    pub variant: ShaVariant,
    pub key: Option<Box<[u8]>>,
    pub flags: ScopeFlags,
}

impl Parameters {
    fn from_cbor(parameters: HashMap<u64, Range<usize>>, data: &[u8]) -> Result<Self, Error> {
        let mut result = Self::default();
        for (id, range) in parameters {
            match id {
                1 => {
                    result.variant = hardy_cbor::decode::parse(parse::bounded_slice(data, range)?)?
                }
                2 => result.key = Some(parse::decode_box(range, data)?),
                3 => result.flags = hardy_cbor::decode::parse(parse::bounded_slice(data, range)?)?,
                _ => return Err(Error::InvalidContextParameter(id)),
            }
        }
        Ok(result)
    }
}

impl ToCbor for Parameters {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        let mut mask: u32 = 0;
        if self.variant != ShaVariant::default() {
            mask |= 1 << 1;
        }
        if self.key.is_some() {
            mask |= 1 << 2;
        }
        if self.flags != ScopeFlags::default() {
            mask |= 1 << 3;
        }
        encoder.emit_array(Some(mask.count_ones() as usize), |a| {
            for b in 1..=3 {
                if mask & (1 << b) != 0 {
                    match b {
                        1 => a.emit(&(b, &self.variant)),
                        2 => a.emit(&(b, &hardy_cbor::encode::Bytes(self.key.as_ref().unwrap()))),
                        3 => a.emit(&(b, &self.flags)),
                        _ => unreachable!("loop range is 1..=3"),
                    }
                }
            }
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Results(pub MacTag);

impl Results {
    fn from_cbor(results: HashMap<u64, Range<usize>>, data: &[u8]) -> Result<Self, Error> {
        let mut r = None;
        for (id, range) in results {
            match id {
                1 => r = Some(parse::decode_box(range, data)?),
                _ => return Err(Error::InvalidContextResult(id)),
            }
        }

        Ok(Self(MacTag::from_bytes(
            r.ok_or(Error::InvalidContextResult(1))?,
        )))
    }
}

impl ToCbor for Results {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&[&(1, &self.0)]);
    }
}

/// An incremental verifier for one HMAC-SHA2 payload-target operation,
/// created by `begin_verify` with the header parts absorbed.
///
/// It owns the keyed MAC state so it can cross `await` points during the
/// drain; the `hmac` pads are not zeroized on drop, as the crate's zeroize
/// support is off.
#[must_use = "an unfinished verifier is an unchecked integrity statement — call finish()"]
pub struct Verifier {
    mac: MacInner,
    expected: MacTag,
}

enum MacInner {
    S256(hmac::Hmac<sha2::Sha256>),
    S384(hmac::Hmac<sha2::Sha384>),
    S512(hmac::Hmac<sha2::Sha512>),
}

impl MacInner {
    fn new(variant: ShaVariant, key: &[u8]) -> Result<Self, Error> {
        match variant {
            ShaVariant::HMAC_256_256 => Ok(Self::S256(
                hmac::Hmac::new_from_slice(key).map_err(|e| Error::Algorithm(e.to_string()))?,
            )),
            ShaVariant::HMAC_384_384 => Ok(Self::S384(
                hmac::Hmac::new_from_slice(key).map_err(|e| Error::Algorithm(e.to_string()))?,
            )),
            ShaVariant::HMAC_512_512 => Ok(Self::S512(
                hmac::Hmac::new_from_slice(key).map_err(|e| Error::Algorithm(e.to_string()))?,
            )),
            ShaVariant::Unrecognised(_) => Err(Error::UnsupportedOperation),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::S256(mac) => mac.update(bytes),
            Self::S384(mac) => mac.update(bytes),
            Self::S512(mac) => mac.update(bytes),
        }
    }

    /// Compared in constant time.
    fn verify_tag(self, expected: &MacTag) -> bool {
        match self {
            Self::S256(mac) => expected.verify(mac),
            Self::S384(mac) => expected.verify(mac),
            Self::S512(mac) => expected.verify(mac),
        }
    }

    fn finalize_tag(self) -> MacTag {
        match self {
            Self::S256(mac) => MacTag::from_mac(mac),
            Self::S384(mac) => MacTag::from_mac(mac),
            Self::S512(mac) => MacTag::from_mac(mac),
        }
    }
}

impl Verifier {
    /// Absorbs the next run of the target's block-type-specific data.
    pub fn update(&mut self, bytes: &[u8]) {
        self.mac.update(bytes);
    }

    /// Fails with [`Error::IntegrityCheckFailed`] on a tag mismatch.
    pub fn finish(self) -> Result<(), Error> {
        if self.mac.verify_tag(&self.expected) {
            Ok(())
        } else {
            Err(Error::IntegrityCheckFailed)
        }
    }
}

/// The head is sized from the resident payload, not the parsed extent, as the
/// editor's in-flight template carries a placeholder `data` range.
fn absorb_resident_target(mac: &mut MacInner, args: &bib::OperationArgs) -> Result<(), Error> {
    let (target_block, payload) = args
        .blocks
        .block(args.target)
        .ok_or(Error::MissingSecurityTarget)?;
    let payload = payload.available().ok_or(Error::MissingSecurityTarget)?;
    let bytes: Cow<[u8]> = if matches!(target_block.block_type, block::Type::Primary) {
        canonical_primary(payload.as_ref())?
    } else {
        Cow::Borrowed(payload.as_ref())
    };
    mac.update(&emit(&hardy_cbor::encode::BytesHeader(bytes.len() as u64)).0);
    mac.update(&bytes);
    Ok(())
}

/// The IPPT parts before the target's byte string.
///
/// RFC 9173 §3.7 omits the header parts for a primary-block target.
fn ippt_prefix(
    mac: &mut MacInner,
    flags: &ScopeFlags,
    args: &bib::OperationArgs,
) -> Result<(), Error> {
    // RFC 9173 §3.7 step 1: reserved and unassigned scope bits are 0.
    mac.update(
        &emit(&ScopeFlags {
            include_primary_block: flags.include_primary_block,
            include_target_header: flags.include_target_header,
            include_security_header: flags.include_security_header,
            ..Default::default()
        })
        .0,
    );

    let target_block = args
        .blocks
        .block_header(args.target)
        .ok_or(Error::MissingSecurityTarget)?;

    if !matches!(target_block.block_type, block::Type::Primary) {
        if flags.include_primary_block {
            let raw = args
                .blocks
                .block(0)
                .and_then(|v| v.1.available())
                .expect("Missing primary block!");
            // RFC 9172 §4: IPPT requires the canonical (deterministic) form.
            mac.update(&canonical_primary(raw.as_ref())?);
        }

        if flags.include_target_header {
            let mut encoder = Encoder::new();
            encoder.emit(&target_block.block_type);
            encoder.emit(&args.target);
            encoder.emit(&target_block.flags);
            mac.update(&encoder.build());
        }
    }

    if flags.include_security_header {
        let source_block = args
            .blocks
            .block_header(args.source)
            .ok_or(Error::MissingSecurityTarget)?;
        let mut encoder = Encoder::new();
        encoder.emit(&source_block.block_type);
        encoder.emit(&args.source);
        encoder.emit(&source_block.flags);
        mac.update(&encoder.build());
    }

    Ok(())
}

fn as_variant(alg: Option<key::KeyAlgorithm>) -> Option<ShaVariant> {
    match alg {
        Some(key::KeyAlgorithm::HS256)
        | Some(key::KeyAlgorithm::HS256_A128KW)
        | Some(key::KeyAlgorithm::HS256_A192KW)
        | Some(key::KeyAlgorithm::HS256_A256KW) => Some(ShaVariant::HMAC_256_256),

        None
        | Some(key::KeyAlgorithm::HS384)
        | Some(key::KeyAlgorithm::HS384_A128KW)
        | Some(key::KeyAlgorithm::HS384_A192KW)
        | Some(key::KeyAlgorithm::HS384_A256KW)
        | Some(key::KeyAlgorithm::A128KW)
        | Some(key::KeyAlgorithm::A192KW)
        | Some(key::KeyAlgorithm::A256KW) => Some(ShaVariant::HMAC_384_384),

        Some(key::KeyAlgorithm::HS512)
        | Some(key::KeyAlgorithm::HS512_A128KW)
        | Some(key::KeyAlgorithm::HS512_A192KW)
        | Some(key::KeyAlgorithm::HS512_A256KW) => Some(ShaVariant::HMAC_512_512),

        _ => None,
    }
}

/// Returns `true` if operations under `flags` can share one BIB: a scope that
/// includes the security header binds each result to the BIB's block number,
/// which an RFC 9172 §3.9 split changes (erratum 8723).
pub fn can_share(flags: &ScopeFlags) -> bool {
    !flags.clone().canonicalize().include_security_header
}

/// The keying one BIB's operations share: one wrapped CEK or one direct key
/// (RFC 9173 §3.8.2).
///
/// No `Debug`: it holds key material.
pub struct Keying<'k> {
    variant: ShaVariant,
    key: &'k [u8],
    cek: Option<zeroize::Zeroizing<Box<[u8]>>>,
    wrapped: Option<Box<[u8]>>,
}

impl<'k> Keying<'k> {
    pub fn new(jwk: &'k key::Key) -> Result<Self, Error> {
        if let Some(ops) = &jwk.operations
            && !ops.contains(&key::Operation::Sign)
        {
            return Err(Error::InvalidKey(key::Operation::Sign, jwk.clone()));
        }

        let variant = as_variant(jwk.key_algorithm)
            .ok_or_else(|| Error::InvalidKey(key::Operation::Sign, jwk.clone()))?;
        let key_wrap = jwk.key_algorithm.and_then(KeyWrap::from_alg);
        let key::Type::OctetSequence { key } = &jwk.key_type else {
            return Err(Error::InvalidKey(key::Operation::Sign, jwk.clone()));
        };

        let (cek, wrapped) = match key_wrap {
            Some(key_wrap) => {
                if let Some(ops) = &jwk.operations
                    && !ops.contains(&key::Operation::WrapKey)
                {
                    return Err(Error::InvalidKey(key::Operation::WrapKey, jwk.clone()));
                }
                let cek = zeroize::Zeroizing::from(match key_wrap {
                    KeyWrap::Aes128 => rand_bytes::<32>()?,
                    KeyWrap::Aes192 => rand_bytes::<48>()?,
                    KeyWrap::Aes256 => rand_bytes::<64>()?,
                });
                let wrapped = key_wrap
                    .wrap_key(key.expose_secret(), &cek)
                    .map_err(Error::Algorithm)?
                    .into();
                (Some(cek), Some(wrapped))
            }
            None => (None, None),
        };

        Ok(Self {
            variant,
            key: key.expose_secret(),
            cek,
            wrapped,
        })
    }

    fn active_key(&self) -> &[u8] {
        self.cek.as_deref().map_or(self.key, |cek| cek)
    }
}

#[derive(Debug)]
pub struct Operation {
    pub parameters: Arc<Parameters>,
    pub results: Results,
}

impl Operation {
    pub fn is_unsupported(&self) -> bool {
        matches!(self.parameters.variant, ShaVariant::Unrecognised(_))
    }

    /// Returns `true` if the scope puts the primary block in the IPPT (RFC
    /// 9173 §3.7 step 2).
    pub fn scope_includes_primary(&self) -> bool {
        self.parameters
            .flags
            .clone()
            .canonicalize()
            .include_primary_block
    }

    /// Signs one target under the keying its BIB's operations share.
    pub fn sign(
        keying: &Keying,
        scope_flags: ScopeFlags,
        args: bib::OperationArgs,
    ) -> Result<Self, Error> {
        // The emitted parameter and the IPPT/AAD below must agree on what an
        // alias bit in `unrecognised` covers.
        let scope_flags = scope_flags.canonicalize();
        let mut mac = MacInner::new(keying.variant, keying.active_key())?;
        ippt_prefix(&mut mac, &scope_flags, &args)?;
        absorb_resident_target(&mut mac, &args)?;
        let results = Results(mac.finalize_tag());

        Ok(Self {
            parameters: Arc::new(Parameters {
                variant: keying.variant,
                key: keying.wrapped.clone(),
                flags: scope_flags,
            }),
            results,
        })
    }

    /// For a target whose data is not resident: the header-resident IPPT parts
    /// are absorbed here and the [`Verifier`] is fed the rest.
    ///
    /// [`Error::NoKey`] is the caller's policy skip.
    pub(crate) fn begin_verify<K>(
        &self,
        key_source: &K,
        args: &bib::OperationArgs,
    ) -> Result<Verifier, Error>
    where
        K: key::KeySource + ?Sized,
    {
        let mut mac = self.prepared_mac(key_source, args)?;

        // The head is sized from the parsed extent, as the bytes are not
        // resident; the drain feeds exactly that many.
        let target_block = args
            .blocks
            .block_header(args.target)
            .ok_or(Error::MissingSecurityTarget)?;
        let extent_len = target_block.data.end - target_block.data.start;
        mac.update(&emit(&hardy_cbor::encode::BytesHeader(extent_len)).0);

        Ok(Verifier {
            mac,
            expected: self.results.0.clone(),
        })
    }

    /// For a resident target.
    ///
    /// It cannot ride `begin_verify`, whose streamed head is wrong for the
    /// primary block's canonical form and the editor's placeholder extent.
    pub fn verify<K>(&self, key_source: &K, args: &bib::OperationArgs) -> Result<(), Error>
    where
        K: key::KeySource + ?Sized,
    {
        let mut verifier = Verifier {
            mac: self.prepared_mac(key_source, args)?,
            expected: self.results.0.clone(),
        };
        absorb_resident_target(&mut verifier.mac, args)?;
        verifier.finish()
    }

    /// The MAC both paths share, with the IPPT header absorbed.
    fn prepared_mac<K>(&self, key_source: &K, args: &bib::OperationArgs) -> Result<MacInner, Error>
    where
        K: key::KeySource + ?Sized,
    {
        let cek = self.resolve_cek_owned(key_source, args.bpsec_source)?;
        let mut mac = MacInner::new(self.parameters.variant, &cek)?;
        ippt_prefix(&mut mac, &self.parameters.flags, args)?;
        Ok(mac)
    }

    /// Owned, as a streaming verifier outlives the `KeySource` borrow.
    fn resolve_cek_owned<K>(
        &self,
        key_source: &K,
        bpsec_source: &eid::Eid,
    ) -> Result<zeroize::Zeroizing<Box<[u8]>>, Error>
    where
        K: key::KeySource + ?Sized,
    {
        if let Some(wrapped_cek) = &self.parameters.key {
            let jwk = key_source
                .key(
                    bpsec_source,
                    &[key::Operation::UnwrapKey, key::Operation::Verify],
                )
                .ok_or(Error::NoKey)?;

            if Some(self.parameters.variant) != as_variant(jwk.key_algorithm) {
                return Err(Error::IntegrityCheckFailed);
            }

            let key::Type::OctetSequence { key } = &jwk.key_type else {
                return Err(Error::IntegrityCheckFailed);
            };

            jwk.key_algorithm
                .and_then(KeyWrap::from_alg)
                .ok_or(Error::IntegrityCheckFailed)?
                .unwrap_key(key.expose_secret(), wrapped_cek)
                .map_err(|_| Error::IntegrityCheckFailed)
        } else {
            let jwk = key_source
                .key(bpsec_source, &[key::Operation::Verify])
                .ok_or(Error::NoKey)?;

            if Some(self.parameters.variant) != as_variant(jwk.key_algorithm) {
                return Err(Error::IntegrityCheckFailed);
            }

            let key::Type::OctetSequence { key } = &jwk.key_type else {
                return Err(Error::IntegrityCheckFailed);
            };

            Ok(zeroize::Zeroizing::from(Box::from(key.expose_secret())))
        }
    }

    pub fn emit_context(&self, encoder: &mut Encoder, source: &eid::Eid) {
        encoder.emit(&Context::BIB_HMAC_SHA2);
        if self.parameters.as_ref() == &Parameters::default() {
            encoder.emit(&0);
            encoder.emit(source);
        } else {
            encoder.emit(&1);
            encoder.emit(source);
            encoder.emit(self.parameters.as_ref());
        }
    }

    pub fn emit_result(&self, array: &mut Array) {
        array.emit(&self.results);
    }
}

pub fn parse(
    asb: parse::AbstractSyntaxBlock,
    data: &[u8],
) -> Result<(eid::Eid, HashMap<u64, bib::Operation>), Error> {
    asb.into_operations(
        data,
        "RFC9173 HMAC-SHA2 parameters",
        "RFC9173 HMAC-SHA2 results",
        Parameters::from_cbor,
        Results::from_cbor,
        |parameters, results| {
            bib::Operation::HMAC_SHA2(Operation {
                parameters,
                results,
            })
        },
    )
}
