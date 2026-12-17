//! Plaintext that BCB decryption leaves in freed memory, found with a
//! global allocator that scans each block it frees.  A binary of its own,
//! so the allocator serves nothing of the other integration tests.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    slice,
};

use bytes::Bytes;
use hardy_bpv7::{
    block::Payload,
    bpsec::{
        DecryptingReader,
        encryptor::{Context, Encryptor},
        key::{Key, KeySet},
        rfc9173::ScopeFlags,
    },
    builder::Builder,
    creation_timestamp::CreationTimestamp,
    parse::{Parsed, parse},
};
use rand::{TryRng as _, rngs::SysRng};

mod common;
use self::common::rand_k;

thread_local! {
    // The plaintext to look for in each block this thread frees, while
    // set.  Per thread, so that the test harness's frees are not scanned.
    // Const initialised and without a destructor, so reading it never
    // allocates.
    static PLAINTEXT: Cell<Option<[u8; 32]>> = const { Cell::new(None) };
    // The blocks this thread freed that held the plaintext.
    static FOUND: Cell<u64> = const { Cell::new(0) };
}

// The system allocator, zeroing each block it allocates and scanning each
// block of alignment 1 it frees for the plaintext.  `realloc` keeps
// `GlobalAlloc`'s default, which allocates, copies and frees, so every
// reallocation moves and the block it leaves is scanned.
struct Scanning;

// SAFETY: every call is forwarded to `System`, which upholds the
// `GlobalAlloc` contract; a zeroed block is a valid result of `alloc`, and
// the scan only reads a block before it is freed.
unsafe impl GlobalAlloc for Scanning {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract, which
        // is `alloc_zeroed`'s.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.align() == 1
            && let Ok(Some(plaintext)) = PLAINTEXT.try_with(Cell::get)
        {
            // SAFETY: the block is live until it is freed below and is
            // `layout.size()` bytes long; `alloc` zeroed it, and at an
            // alignment of 1 it holds no padding, so every byte is
            // initialised.
            let block = unsafe { slice::from_raw_parts(ptr, layout.size()) };
            if block
                .windows(plaintext.len())
                .any(|window| *window == plaintext)
            {
                let _ = FOUND.try_with(|found| found.set(found.get() + 1));
            }
        }
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Scanning = Scanning;

// The blocks holding `plaintext` that this thread frees while `f` runs.
fn freed_copies<R>(plaintext: [u8; 32], f: impl FnOnce() -> R) -> (u64, R) {
    FOUND.set(0);
    PLAINTEXT.set(Some(plaintext));
    let result = f();
    PLAINTEXT.set(None);
    (FOUND.get(), result)
}

// RFC 9173 §4.4.1: a target whose tag follows its ciphertext, the form the
// crate's encryptor emits, decrypts into a zeroized buffer that nothing
// copies out of first.
#[test]
fn decrypting_a_target_frees_no_unzeroized_plaintext() {
    let mut plaintext = [0; 32];
    SysRng.try_fill_bytes(&mut plaintext).unwrap();

    // The scan finds a copy freed without zeroization.
    let (found, ()) = freed_copies(plaintext, || drop(plaintext.to_vec()));
    assert_eq!(found, 1, "the scan finds a freed copy");

    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(plaintext.as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let enc_key: Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A256KW",
        "enc": "A256GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(32)
    }))
    .unwrap();
    let raw = parse(Bytes::copy_from_slice(&bundle_bytes)).unwrap().bundle;
    let mut encryptor = Encryptor::new(&raw, &bundle_bytes);
    encryptor
        .encrypt_block(
            1,
            Context::AES_GCM(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .unwrap();
    let encrypted_bytes = encryptor.rebuild().unwrap();
    let Parsed {
        data, bundle, bcbs, ..
    } = parse(Bytes::from(encrypted_bytes)).unwrap();
    let keys = KeySet::new(vec![enc_key]);

    let (found, ()) = freed_copies(plaintext, || {
        let payload = DecryptingReader::new(&bundle.blocks, &data, &bcbs, &keys)
            .into_block_data(1)
            .unwrap();
        let Some(Payload::Decrypted(decrypted)) = payload else {
            panic!("the payload decrypts");
        };
        assert_eq!(**decrypted, plaintext, "the decrypted payload");
    });
    assert_eq!(found, 0, "unzeroized copies of the plaintext freed");
}
