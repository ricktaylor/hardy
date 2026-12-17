use alloc::{boxed::Box, vec, vec::Vec};

use aes_kw::{
    AesKw,
    aes::{Aes128, Aes192, Aes256},
    cipher::{
        BlockCipherDecrypt, BlockCipherEncrypt, BlockSizeUser, InvalidLength, KeyInit, KeySizeUser,
        consts::U16,
    },
};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::bpsec::key::Algorithm;

/// An AES key wrap (RFC 3394) failure.
#[derive(Debug, Error)]
pub enum Error {
    /// The key-encryption key is not the length its cipher takes.
    #[error("invalid key-encryption key length")]
    InvalidKekLength(#[from] InvalidLength),
    /// The key to wrap is not a whole number of 64-bit blocks, or the
    /// wrapped key fails the RFC 3394 integrity check.
    #[error(transparent)]
    KeyWrap(#[from] aes_kw::Error),
}

pub type Result<T> = core::result::Result<T, Error>;

/// An AES key-wrap (RFC 3394) algorithm, selected by the security contexts
/// from a key-encryption key's JWK `alg`, or its length. Owns the per-cipher dispatch for both
/// directions, so the contexts never name the cipher types themselves.
#[derive(Clone, Copy)]
pub enum KeyWrap {
    Aes128,
    Aes192,
    Aes256,
}

impl KeyWrap {
    /// The wrap a key-encryption key `len` bytes long takes: the one its
    /// `alg` names where that wrap takes a key this long, and the one its
    /// length names where it has no `alg`.
    pub fn from_kek(alg: Option<Algorithm>, len: usize) -> Option<Self> {
        let candidates: &[Self] = match alg {
            None => &[Self::Aes128, Self::Aes192, Self::Aes256],
            Some(Algorithm::A128KW) => &[Self::Aes128],
            Some(Algorithm::A192KW) => &[Self::Aes192],
            Some(Algorithm::A256KW) => &[Self::Aes256],
            Some(_) => &[],
        };
        candidates
            .iter()
            .copied()
            .find(|key_wrap| key_wrap.key_size() == len)
    }

    /// The length in bytes of the key-encryption key the wrap takes.
    pub fn key_size(self) -> usize {
        match self {
            Self::Aes128 => Aes128::key_size(),
            Self::Aes192 => Aes192::key_size(),
            Self::Aes256 => Aes256::key_size(),
        }
    }

    pub fn wrap_key(self, kek: &[u8], key: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::Aes128 => wrap::<Aes128>(kek, key),
            Self::Aes192 => wrap::<Aes192>(kek, key),
            Self::Aes256 => wrap::<Aes256>(kek, key),
        }
    }

    pub fn unwrap_key(self, kek: &[u8], wrapped_key: &[u8]) -> Result<Zeroizing<Box<[u8]>>> {
        match self {
            Self::Aes128 => unwrap::<Aes128>(kek, wrapped_key),
            Self::Aes192 => unwrap::<Aes192>(kek, wrapped_key),
            Self::Aes256 => unwrap::<Aes256>(kek, wrapped_key),
        }
    }
}

/// The key a key source holds for an operation, in the operation's mode:
/// in direct mode the key itself, in key-wrap mode the key-encryption key
/// and its AES key wrap, beside the operation's wrapped key. No `Debug`:
/// it holds key material.
pub enum HeldKey<'a> {
    Direct(&'a [u8]),
    Wrapped {
        kek: &'a [u8],
        key_wrap: KeyWrap,
        wrapped_key: &'a [u8],
    },
}

fn wrap<C>(kek: &[u8], key: &[u8]) -> Result<Vec<u8>>
where
    C: BlockCipherEncrypt + BlockSizeUser<BlockSize = U16>,
    AesKw<C>: KeyInit,
{
    let kw = AesKw::<C>::new_from_slice(kek)?;
    let mut buf = vec![0u8; key.len() + 8];
    kw.wrap_key(key, &mut buf)?;
    Ok(buf)
}

// Unwraps an AES-KW wrapped key. The plaintext buffer is owned by
// `Zeroizing` while still all-zero, so every exit path, including `?`,
// wipes it on drop.
fn unwrap<C>(kek: &[u8], wrapped_key: &[u8]) -> Result<Zeroizing<Box<[u8]>>>
where
    C: BlockCipherDecrypt + BlockSizeUser<BlockSize = U16>,
    AesKw<C>: KeyInit,
{
    let kw = AesKw::<C>::new_from_slice(kek)?;
    let mut buf: Zeroizing<Box<[u8]>> =
        Zeroizing::new(vec![0u8; wrapped_key.len().saturating_sub(8)].into_boxed_slice());
    kw.unwrap_key(wrapped_key, &mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each wrap takes a key-encryption key of its AES cipher's key size.
    #[test]
    fn a_key_wrap_takes_its_cipher_key_size() {
        let sizes = [
            KeyWrap::Aes128.key_size(),
            KeyWrap::Aes192.key_size(),
            KeyWrap::Aes256.key_size(),
        ];
        assert_eq!(sizes, [16, 24, 32]);
    }
}
