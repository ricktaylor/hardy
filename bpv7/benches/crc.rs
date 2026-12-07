//! Criterion benchmarks for CRC-32C.
//!
//! Compares `Digest`, which uses the CPU's CRC instructions with the `std`
//! feature on x86-64 and aarch64, against the crc crate's default one-byte
//! table and its slice-by-16 table, which `Digest` uses in every other build.
//! Run with `cargo bench -p hardy-bpv7 --bench crc`.

use std::hint::black_box;

use crc::{CRC_32_ISCSI, Crc, Table};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use hardy_bpv7::crc::{CrcType, Digest};

/// Input length: large enough that per-call setup does not count.
const LEN: usize = 8 << 20;

static ONE_BYTE_TABLE: Crc<u32, Table<1>> = Crc::<u32, Table<1>>::new(&CRC_32_ISCSI);
static SLICE_BY_16: Crc<u32, Table<16>> = Crc::<u32, Table<16>>::new(&CRC_32_ISCSI);

fn bench_crc32c(c: &mut Criterion) {
    let data: Vec<u8> = (0..LEN).map(|i| i as u8).collect();

    let mut group = c.benchmark_group("crc32c");
    group.throughput(Throughput::BytesDecimal(LEN as u64));

    group.bench_function("one_byte_table", |b| {
        b.iter(|| ONE_BYTE_TABLE.checksum(black_box(&data)))
    });

    group.bench_function("slice_by_16", |b| {
        b.iter(|| SLICE_BY_16.checksum(black_box(&data)))
    });

    group.bench_function("digest", |b| {
        b.iter(|| {
            let mut digest = Digest::new(CrcType::CRC32_CASTAGNOLI).unwrap();
            digest.push(black_box(&data));
            digest.finalize()
        })
    });

    group.finish();
}

criterion_group!(benches, bench_crc32c);
criterion_main!(benches);
