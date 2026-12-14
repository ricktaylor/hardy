use alloc::{borrow::Cow, boxed::Box, string::ToString, sync::Arc};
use core::{
    fmt::{self, Debug, Formatter},
    ops::Range,
    ptr::from_ref,
};

use hardy_cbor::encode::{Array, BytesHeader, Encoder, ToCbor, emit};
use hmac::{KeyInit, Mac};
use zeroize::Zeroizing;

use super::{
    BibHmacSha2, Keying, ScopeFlags, ShaVariant, canonical_primary, decode_wrapped_key,
    key_wrap::{HeldKey, KeyWrap},
    mac_tag::MacTag,
    operation_key, rand_bytes,
};
use crate::{
    HashMap, block,
    bpsec::{
        Context, Error,
        bib::{self, OperationArgs},
        key::{self, Key, KeySource},
        parse,
    },
    eid::Eid,
    reader::Reader,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parameters {
    pub sha_variant: ShaVariant,
    pub wrapped_key: Option<Box<[u8]>>,
    pub integrity_scope_flags: ScopeFlags,
}

impl Parameters {
    fn from_cbor(parameters: HashMap<u64, Range<usize>>, data: &[u8]) -> Result<Self, Error> {
        let mut result = Self::default();
        for (id, range) in parameters {
            match id {
                1 => {
                    result.sha_variant =
                        hardy_cbor::decode::parse(parse::bounded_slice(data, range)?)?
                }
                2 => result.wrapped_key = Some(decode_wrapped_key(range, data)?),
                3 => {
                    result.integrity_scope_flags =
                        hardy_cbor::decode::parse(parse::bounded_slice(data, range)?)?
                }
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
        if self.sha_variant != ShaVariant::default() {
            mask |= 1 << 1;
        }
        if self.wrapped_key.is_some() {
            mask |= 1 << 2;
        }
        if self.integrity_scope_flags != ScopeFlags::default() {
            mask |= 1 << 3;
        }
        encoder.emit_array(Some(mask.count_ones() as usize), |a| {
            for b in 1..=3 {
                if mask & (1 << b) != 0 {
                    match b {
                        1 => a.emit(&(b, &self.sha_variant)),
                        2 => a.emit(&(
                            b,
                            &hardy_cbor::encode::Bytes(self.wrapped_key.as_ref().unwrap()),
                        )),
                        3 => a.emit(&(b, &self.integrity_scope_flags)),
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

/// Incremental verifier for one HMAC-SHA2 payload-target operation.
///
/// Created by [`bib::Operation::begin_verify`] with every
/// header-resident IPPT part already absorbed; the caller feeds the target's
/// block-type-specific data through [`update`](Self::update) as it streams
/// past, then settles the operation with [`finish`](Self::finish).
///
/// The verifier owns everything it needs — the MAC state keyed with the
/// resolved HMAC key — so it is deliberately `Send` and may cross `await`
/// points and task boundaries: the streamed target's bytes are not
/// resident, so the keyed state must live for the duration of the drain.
/// An HMAC key `begin_verify` unwraps is zeroized once the MAC is keyed,
/// and the MAC state, derived from the key, is zeroized when the verifier
/// drops.
#[must_use = "an unfinished verifier is an unchecked integrity statement — call finish()"]
pub struct Verifier {
    mac: MacInner,
    expected: MacTag,
}

// By hand: the MAC state derives from the key.
impl Debug for Verifier {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Verifier").finish_non_exhaustive()
    }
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

    // Constant-time comparison against an expected tag.
    fn verify_tag(self, expected: &MacTag) -> bool {
        match self {
            Self::S256(mac) => expected.verify(mac),
            Self::S384(mac) => expected.verify(mac),
            Self::S512(mac) => expected.verify(mac),
        }
    }

    // The finished tag, for signing.
    fn finalize_tag(self) -> MacTag {
        match self {
            Self::S256(mac) => MacTag::from_mac(mac),
            Self::S384(mac) => MacTag::from_mac(mac),
            Self::S512(mac) => MacTag::from_mac(mac),
        }
    }
}

impl Verifier {
    /// Absorb the next run of the target's block-type-specific data.
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.mac.update(bytes);
    }

    /// Settle the operation: every byte of the target's data has been
    /// absorbed. Fails with [`Error::IntegrityCheckFailed`] on tag mismatch
    /// (constant-time comparison).
    pub(crate) fn finish(self) -> Result<(), Error> {
        if self.mac.verify_tag(&self.expected) {
            Ok(())
        } else {
            Err(Error::IntegrityCheckFailed)
        }
    }
}

// Absorb a fully-resident target's byte-string head and body: the target's
// canonical form for a primary-block target (RFC 9172 §4), its
// block-type-specific data otherwise. The head is sized from the resident
// payload's own length, not the block's parsed extent — the editor's
// in-flight template carries a placeholder `Block.data` range. Shared by
// `sign` and the resident path of `Operation::verify`.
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

// Absorb the IPPT parts that precede the target's byte-string: the scope
// flags and the optional header parts (which RFC 9173 §3.7 omits for a
// primary-block target). The single source of the IPPT header rules; each
// caller then emits the target's byte-string head + body — the resident
// path in one step (`absorb_resident_target`), the streaming `begin_verify`
// path by emitting the head then feeding the body through `Verifier::update`.
fn ippt_prefix(
    mac: &mut MacInner,
    flags: &ScopeFlags,
    args: &bib::OperationArgs,
) -> Result<(), Error> {
    // RFC 9173 §3.7 step 1: the IPPT starts with the scope flags with
    // reserved and unassigned bits set to 0, so only the named flags are
    // carried over.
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
            .block_header(args.security_block)
            .ok_or(Error::MissingSecurityTarget)?;
        let mut encoder = Encoder::new();
        encoder.emit(&source_block.block_type);
        encoder.emit(&args.security_block);
        encoder.emit(&source_block.flags);
        mac.update(&encoder.build());
    }

    Ok(())
}

// The SHA variant a key's `alg` names: an HMAC's, alone or with a key wrap,
// and none for a bare key wrap or no `alg`.
fn named_variant(alg: Option<key::Algorithm>) -> Option<ShaVariant> {
    match alg {
        Some(key::Algorithm::HS256)
        | Some(key::Algorithm::HS256_A128KW)
        | Some(key::Algorithm::HS256_A192KW)
        | Some(key::Algorithm::HS256_A256KW) => Some(ShaVariant::HMAC_256_256),
        Some(key::Algorithm::HS384)
        | Some(key::Algorithm::HS384_A128KW)
        | Some(key::Algorithm::HS384_A192KW)
        | Some(key::Algorithm::HS384_A256KW) => Some(ShaVariant::HMAC_384_384),
        Some(key::Algorithm::HS512)
        | Some(key::Algorithm::HS512_A128KW)
        | Some(key::Algorithm::HS512_A192KW)
        | Some(key::Algorithm::HS512_A256KW) => Some(ShaVariant::HMAC_512_512),
        _ => None,
    }
}

// The SHA variant a key verifies under: the one its `alg` names, else RFC
// 9173's default for a key without an `alg` or with a bare key wrap.
fn as_variant(alg: Option<key::Algorithm>) -> Option<ShaVariant> {
    match alg {
        None
        | Some(key::Algorithm::A128KW)
        | Some(key::Algorithm::A192KW)
        | Some(key::Algorithm::A256KW) => Some(ShaVariant::default()),
        alg => named_variant(alg),
    }
}

// Whether operations under `flags` can share one BIB. A BIB carries one
// parameter set, its wrapped key included, for every target (RFC 9173
// §3.3.2, §3.8.2), so sharing costs nothing in keying; but a scope that
// includes the security header binds each result to the BIB's own block
// number, which an RFC 9172 §3.9 split at a waypoint changes, breaking the
// moved results (RFC 9172 erratum 8723).
pub fn can_share(flags: &ScopeFlags) -> bool {
    !flags.clone().canonicalize().include_security_header
}

// The key one BIB's operations share. The BIB carries one parameter set, so
// under key wrap one HMAC key, generated for the BIB and wrapped once into
// those parameters, keys every target's HMAC (RFC 9173 §3.8.2); a direct key
// keys them all itself. No `Debug`: it holds key material.
struct BlockKey<'k> {
    sha_variant: ShaVariant,
    key: &'k [u8],
    hmac_key: Option<Zeroizing<Box<[u8]>>>,
    wrapped_key: Option<Box<[u8]>>,
}

impl<'k> BlockKey<'k> {
    fn new(
        sha_variant: ShaVariant,
        key: &'k [u8],
        key_wrap: Option<KeyWrap>,
    ) -> Result<Self, Error> {
        let (hmac_key, wrapped_key) = match key_wrap {
            Some(key_wrap) => {
                // RFC 9173 §3.5: an HMAC key is as long as the HMAC's output,
                // whichever key wrap carries it.
                let hmac_key = Zeroizing::from(match sha_variant {
                    ShaVariant::HMAC_256_256 => rand_bytes::<32>()?,
                    ShaVariant::HMAC_384_384 => rand_bytes::<48>()?,
                    ShaVariant::HMAC_512_512 => rand_bytes::<64>()?,
                    ShaVariant::Unrecognised(_) => return Err(Error::UnsupportedOperation),
                });
                let wrapped_key = key_wrap
                    .wrap_key(key, &hmac_key)
                    .map_err(|e| Error::Algorithm(e.to_string()))?
                    .into();
                (Some(hmac_key), Some(wrapped_key))
            }
            None => (None, None),
        };
        Ok(Self {
            sha_variant,
            key,
            hmac_key,
            wrapped_key,
        })
    }

    fn active_key(&self) -> &[u8] {
        self.hmac_key
            .as_deref()
            .map_or(self.key, |hmac_key| hmac_key)
    }
}

// What targets under BIB-HMAC-SHA2 hold in common to share a BIB, which
// carries one parameter set: one key used one way, one SHA variant and its
// wrapped key (RFC 9173 §3.8.2), and one integrity scope.
#[derive(PartialEq, Eq, Hash)]
pub(crate) struct Grouping {
    key: *const Key,
    wrapped: bool,
    sha_variant: Option<ShaVariant>,
    integrity_scope_flags: ScopeFlags,
}

impl<'k> BibHmacSha2<'k> {
    pub(crate) fn can_share(&self) -> bool {
        can_share(&self.integrity_scope_flags)
    }

    pub(crate) fn grouping(&self) -> Grouping {
        let (key, wrapped) = match self.keying {
            Keying::Direct(key) => (key, false),
            Keying::Wrapped(kek) => (kek, true),
        };
        Grouping {
            key: from_ref(key),
            wrapped,
            sha_variant: self.sha_variant,
            integrity_scope_flags: self.integrity_scope_flags.clone(),
        }
    }

    // Checks the key as `sign_targets` does, signing nothing.
    pub(crate) fn check(&self) -> Result<(), Error> {
        self.key_and_variant().map(|_| ())
    }

    // Signs every target of one BIB under one block key.
    pub(crate) fn sign_targets<'b>(
        &self,
        source: &'b Eid,
        targets: &[u64],
        security_block: u64,
        blocks: &'b dyn Reader<'b>,
    ) -> Result<HashMap<u64, bib::Operation>, Error> {
        let (sha_variant, key, key_wrap) = self.key_and_variant()?;
        let block_key = BlockKey::new(sha_variant, key, key_wrap)?;
        targets
            .iter()
            .map(|&target| {
                let operation = Operation::sign(
                    &block_key,
                    self.integrity_scope_flags.clone(),
                    OperationArgs {
                        source,
                        target,
                        security_block,
                        blocks,
                    },
                )?;
                Ok((target, bib::Operation::HMAC_SHA2(operation)))
            })
            .collect()
    }

    // The SHA variant, the key and, under key wrap, its AES key wrap, or the
    // key's refusal (`InvalidKey`): a `key_ops` that does not list the
    // operation the keying needs (`sign` direct, `wrapKey` wrapped), a key
    // that is not an octet sequence, a direct key whose `alg` names a key
    // wrap or no HMAC, a key-encryption key that is not the length its key
    // wrap takes, or a variant other than the one the key's `alg` names.
    fn key_and_variant(&self) -> Result<(ShaVariant, &'k [u8], Option<KeyWrap>), Error> {
        let (jwk, operation) = match self.keying {
            Keying::Direct(key) => (key, key::Operation::Sign),
            Keying::Wrapped(kek) => (kek, key::Operation::WrapKey),
        };
        let invalid = || Error::InvalidKey(operation, jwk.clone());
        if let Some(ops) = &jwk.operations
            && !ops.contains(&operation)
        {
            return Err(invalid());
        }
        let key::Type::OctetSequence { key } = &jwk.key_type else {
            return Err(invalid());
        };
        let key = key.expose_secret();
        let named = named_variant(jwk.key_algorithm);
        let sha_variant = match (self.sha_variant, named) {
            (Some(ShaVariant::Unrecognised(_)), _) => return Err(Error::UnsupportedOperation),
            (Some(supplied), Some(named)) if supplied != named => return Err(invalid()),
            (Some(supplied), _) => supplied,
            (None, named) => named.unwrap_or_default(),
        };
        let key_wrap = match self.keying {
            Keying::Direct(_) => {
                if jwk.key_algorithm.is_some_and(|alg| {
                    KeyWrap::from_alg(alg).is_some() || named_variant(Some(alg)).is_none()
                }) {
                    return Err(invalid());
                }
                None
            }
            Keying::Wrapped(_) => Some(
                match jwk.key_algorithm {
                    None => KeyWrap::from_len(key.len()),
                    Some(alg) => KeyWrap::from_alg(alg).filter(|w| w.key_size() == key.len()),
                }
                .ok_or_else(invalid)?,
            ),
        };
        Ok((sha_variant, key, key_wrap))
    }
}

#[derive(Debug)]
pub struct Operation {
    pub parameters: Arc<Parameters>,
    pub results: Results,
}

impl Operation {
    pub(crate) fn is_unsupported(&self) -> bool {
        matches!(self.parameters.sha_variant, ShaVariant::Unrecognised(_))
    }

    // Whether the integrity scope puts the primary block in this
    // operation's IPPT (RFC 9173 §3.7 step 2).
    pub(crate) fn scope_includes_primary(&self) -> bool {
        self.parameters
            .integrity_scope_flags
            .clone()
            .canonicalize()
            .include_primary_block
    }

    // One target's operation under `keying`, the keying its BIB's
    // operations share.
    fn sign(
        block_key: &BlockKey,
        scope_flags: ScopeFlags,
        args: bib::OperationArgs,
    ) -> Result<Self, Error> {
        // The emitted parameter and the IPPT/AAD below must agree on what an
        // alias bit in `unrecognised` covers.
        let scope_flags = scope_flags.canonicalize();
        let mut mac = MacInner::new(block_key.sha_variant, block_key.active_key())?;
        ippt_prefix(&mut mac, &scope_flags, &args)?;
        absorb_resident_target(&mut mac, &args)?;
        let results = Results(mac.finalize_tag());

        Ok(Self {
            parameters: Arc::new(Parameters {
                sha_variant: block_key.sha_variant,
                wrapped_key: block_key.wrapped_key.clone(),
                integrity_scope_flags: scope_flags,
            }),
            results,
        })
    }

    /// Begin incremental verification of this operation against a target
    /// whose block-type-specific data is not resident (the streaming
    /// ingress drain). Absorbs every header-resident IPPT part and the head
    /// of the target's byte string, sized `target_len`, and returns the
    /// [`Verifier`] the caller feeds exactly `target_len` bytes as the data
    /// streams past: the received data's parsed extent, or the plaintext of
    /// a target this node decrypted.
    ///
    /// The resolved key material is copied into the returned MAC state,
    /// which is zeroized when the [`Verifier`] drops.
    /// [`Error::NoKey`] means no usable key: the caller's policy skip.
    pub(crate) fn begin_verify<K>(
        &self,
        key_source: &K,
        args: &bib::OperationArgs,
        target_len: u64,
    ) -> Result<Verifier, Error>
    where
        K: KeySource + ?Sized,
    {
        let mut mac = self.prepared_mac(key_source, args)?;

        // The streamed target's bytes are not resident, so the byte-string
        // head sizes from the length the caller will feed. (The resident
        // `verify` path sizes its head from the payload's own length in
        // `absorb_resident_target`, because the editor's in-flight template
        // carries a placeholder `Block.data` range.)
        mac.update(&emit(&BytesHeader(target_len)).0);

        Ok(Verifier {
            mac,
            expected: self.results.0.clone(),
        })
    }

    /// Verify a fully-resident target block. The all-in-one counterpart to
    /// the crate's streaming `begin_verify`: it can't reuse that path
    /// (which sizes the byte-string head from the parsed extent and streams
    /// raw bytes — wrong for a primary-block target's canonical form, and
    /// for the editor's placeholder extent during signing), but it shares
    /// every other primitive — [`prepared_mac`](Self::prepared_mac) for the
    /// IPPT header, `absorb_resident_target` for the resident head + body,
    /// and [`Verifier::finish`] for the constant-time settle.
    pub(crate) fn verify<K>(&self, key_source: &K, args: &OperationArgs) -> Result<(), Error>
    where
        K: KeySource + ?Sized,
    {
        let mut verifier = Verifier {
            mac: self.prepared_mac(key_source, args)?,
            expected: self.results.0.clone(),
        };
        absorb_resident_target(&mut verifier.mac, args)?;
        verifier.finish()
    }

    // The setup both verification paths share: resolve the key, build the
    // MAC, and absorb the IPPT header parts (`ippt_prefix`). Each path then
    // emits the target's byte-string head + body its own way — the one step
    // that legitimately differs (resident length vs streamed extent).
    fn prepared_mac<K>(&self, key_source: &K, args: &bib::OperationArgs) -> Result<MacInner, Error>
    where
        K: KeySource + ?Sized,
    {
        // RFC 9173 §3.5: an HMAC key is as long as the HMAC's output, so an
        // unwrapped key of another length fails the check.
        let hmac_key = operation_key(
            self.held_keys(key_source, args.source)?,
            self.parameters.sha_variant.key_size(),
            Error::IntegrityCheckFailed,
        )?;
        let mut mac = MacInner::new(self.parameters.sha_variant, &hmac_key)?;
        ippt_prefix(&mut mac, &self.parameters.integrity_scope_flags, args)?;
        Ok(mac)
    }

    /// Checks that `key_source` holds a key this operation can verify with,
    /// looked up and checked as [`verify`](Self::verify) does, without
    /// verifying: under key wrap, a key that fits, unwrapping nothing.
    ///
    /// # Errors
    ///
    /// [`Error::NoKey`] when it holds none, or none whose algorithm, type,
    /// length and `key_ops` fit the operation, and
    /// [`Error::UnsupportedOperation`] for a variant this node does not
    /// implement.
    pub(crate) fn require_key<K>(&self, key_source: &K, source: &Eid) -> Result<(), Error>
    where
        K: KeySource + ?Sized,
    {
        self.held_keys(key_source, source)?
            .next()
            .map(|_| ())
            .ok_or(Error::NoKey)
    }

    /// Returns the keys `key_source` holds for this operation from the
    /// security source `source` that fit it, in the key source's order: the
    /// one lookup and check `prepared_mac` and `require_key` share.
    ///
    /// A variant this node does not implement is
    /// [`Error::UnsupportedOperation`] whatever the key source holds.
    fn held_keys<'a, K>(
        &'a self,
        key_source: &'a K,
        source: &Eid,
    ) -> Result<impl Iterator<Item = HeldKey<'a>>, Error>
    where
        K: KeySource + ?Sized,
    {
        if self.is_unsupported() {
            return Err(Error::UnsupportedOperation);
        }
        let operations: &[key::Operation] = if self.parameters.wrapped_key.is_some() {
            &[key::Operation::UnwrapKey, key::Operation::Verify]
        } else {
            &[key::Operation::Verify]
        };
        Ok(key_source
            .keys(source, operations)
            .filter_map(|jwk| self.held_key(jwk)))
    }

    /// Returns the key `jwk` holds for this operation, in key-wrap mode a
    /// key-encryption key with the AES key wrap that unwraps the wrapped key
    /// parameter, in direct mode the HMAC key itself, or `None` when it does
    /// not fit: its `key_ops` does not list `unwrapKey` where the operation
    /// carries a wrapped key, its `alg` names another SHA variant, names a
    /// key wrap where the operation carries no wrapped key or none where it
    /// carries one, it is not an octet sequence, or a key-encryption key is
    /// not the length its key wrap takes.
    fn held_key<'a>(&'a self, jwk: &'a Key) -> Option<HeldKey<'a>> {
        if self.parameters.wrapped_key.is_some()
            && let Some(ops) = &jwk.operations
            && !ops.contains(&key::Operation::UnwrapKey)
        {
            return None;
        }
        if Some(self.parameters.sha_variant) != as_variant(jwk.key_algorithm) {
            return None;
        }
        let key::Type::OctetSequence { key } = &jwk.key_type else {
            return None;
        };
        let key = key.expose_secret();
        match (
            &self.parameters.wrapped_key,
            jwk.key_algorithm.and_then(KeyWrap::from_alg),
        ) {
            (Some(wrapped_key), Some(key_wrap)) if key.len() == key_wrap.key_size() => {
                Some(HeldKey::Wrapped {
                    kek: key,
                    key_wrap,
                    wrapped_key,
                })
            }
            (None, None) => Some(HeldKey::Direct(key)),
            _ => None,
        }
    }

    pub(crate) fn emit_context(&self, encoder: &mut Encoder, source: &Eid) {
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

    pub(crate) fn emit_result(&self, array: &mut Array) {
        array.emit(&self.results);
    }
}

pub fn parse(
    asb: parse::AbstractSyntaxBlock,
    data: &[u8],
) -> Result<(Eid, HashMap<u64, bib::Operation>), Error> {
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

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::{
        bpsec::key::{Algorithm, KeySet, Type},
        builder::Builder,
        creation_timestamp::CreationTimestamp,
        reader::PlainReader,
    };

    // RFC 9173 §3.5: an HMAC key is as long as the HMAC's output, so a
    // wrapped key that unwraps to a shorter or a longer key fails the check,
    // even where the tag was computed with that key.
    #[test]
    fn an_unwrapped_hmac_key_of_another_length_fails_the_check() {
        let (_, bundle) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"hmac key length".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        let parsed = crate::parse::parse(bundle.into()).unwrap();
        let reader = PlainReader {
            blocks: &parsed.bundle.blocks,
            source_data: &parsed.data,
        };
        let source = "ipn:2.1".parse().unwrap();
        let args = || bib::OperationArgs {
            source: &source,
            target: 1,
            security_block: 2,
            blocks: &reader,
        };
        let kek = rand_bytes::<16>().unwrap();
        let random = rand_bytes::<64>().unwrap();
        let verdicts = [
            (
                ShaVariant::HMAC_256_256,
                Algorithm::HS256_A128KW,
                &random[..],
            ),
            (
                ShaVariant::HMAC_512_512,
                Algorithm::HS512_A128KW,
                &random[..32],
            ),
            (
                ShaVariant::HMAC_512_512,
                Algorithm::HS512_A128KW,
                &random[..],
            ),
        ]
        .map(|(variant, key_algorithm, hmac_key)| {
            let block_key = BlockKey {
                sha_variant: variant,
                key: &kek,
                hmac_key: Some(Zeroizing::from(Box::from(hmac_key))),
                wrapped_key: Some(KeyWrap::Aes128.wrap_key(&kek, hmac_key).unwrap().into()),
            };
            let operation = Operation::sign(&block_key, ScopeFlags::NONE, args()).unwrap();
            let keys = KeySet::new(vec![Key {
                key_type: Type::octet_sequence(kek.clone()),
                key_algorithm: Some(key_algorithm),
                operations: Some(
                    [key::Operation::UnwrapKey, key::Operation::Verify]
                        .into_iter()
                        .collect(),
                ),
                ..Key::default()
            }]);
            operation.verify(&keys, &args())
        });
        assert!(
            matches!(
                verdicts,
                [
                    Err(Error::IntegrityCheckFailed),
                    Err(Error::IntegrityCheckFailed),
                    Ok(()),
                ]
            ),
            "{verdicts:?}"
        );
    }

    // A wrapped key parameter is n + 1 64-bit blocks for n of at least two
    // (RFC 3394 §2), or the parameters are refused at parse.
    #[test]
    fn parameters_reject_a_wrapped_key_no_key_wrap_produces() {
        let verdicts = [
            rand_bytes::<16>().unwrap(),
            rand_bytes::<28>().unwrap(),
            rand_bytes::<24>().unwrap(),
        ]
        .map(|wrapped_key| {
            let data = emit(&hardy_cbor::encode::Bytes(&wrapped_key)).0;
            let params: HashMap<u64, Range<usize>> = [(2, 0..data.len())].into_iter().collect();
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

    // A variant this node does not implement makes a direct-mode operation
    // one it cannot process, whether or not the key source holds a key for
    // its source.
    #[test]
    fn an_unrecognised_variant_in_direct_mode_is_unsupported() {
        let operation = Operation {
            parameters: Arc::new(Parameters {
                sha_variant: ShaVariant::Unrecognised(99),
                ..Parameters::default()
            }),
            results: Results(MacTag::from_bytes(rand_bytes::<32>().unwrap())),
        };
        let source = "ipn:2.1".parse().unwrap();
        let held = KeySet::new(vec![Key {
            key_type: Type::octet_sequence(rand_bytes::<32>().unwrap()),
            key_algorithm: Some(Algorithm::HS256),
            operations: Some([key::Operation::Verify].into_iter().collect()),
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
}
