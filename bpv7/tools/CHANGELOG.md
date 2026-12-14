# Changelog

All notable changes to `hardy-bpv7-tools` (the `bundle` CLI) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `sign --alg` and `encrypt --alg` name, under key wrap, the HMAC (`HS256`, `HS384`, `HS512`) or the AES-GCM variant (`A128GCM`, `A256GCM`) of the key generated for the security block, RFC 9173's default (HMAC 384/384, A256GCM) without one. A direct key computes the HMAC, or encrypts under the variant, its own `alg` names, and `--alg` must name that one.

### Changed
- **BREAKING:** keys name one standard JWK algorithm each: `HS256`, `HS384` or `HS512` for an HMAC key, `A128GCM` or `A256GCM` for an AES-GCM key, and `A128KW`, `A192KW` or `A256KW` for a key-encryption key. A key with `"alg": "dir"` and an `enc` becomes `"alg"` with the `enc` value, and an `HS*+A*KW` key becomes its `A*KW` key with the HMAC given by `--alg`. `sign` and `encrypt` wrap a key generated for each security block when the key's `alg` names a key wrap, and key the operation with the key itself otherwise.
- `rewrite` reports its errors as "Failed to rewrite bundle", where it called every error, those after the parse included, "Failed to parse bundle".
- `create --lifetime` and `update-primary --lifetime` are parsed with `jiff`, replacing the unmaintained `humantime`. Days and weeks count as 24-hour multiples; months and years, which have no fixed length, are refused (`--lifetime 1year` is now an error; write `365d`). `inspect` prints the lifetime and bundle age as whole days plus the rest balanced up to hours (`1d`, `30d`, `2d 16m 40s`), not humantime's `1day`, `30days` or `1month`.

### Fixed
- `create` on a host whose clock reads before the DTN epoch builds a bundle without a creation time, and gives it the Bundle Age block RFC 9171 §4.4.2 requires of one. It gave the bundle a creation time of zero that the library took as a clock, and no Bundle Age block.
- `rewrite` refuses a bundle without a creation time whose Bundle Age block fails to decrypt, with the decryption failure, as the BPA refuses it. It removed the block, as RFC 9172 §5.1.1 has it remove any other non-payload target that fails to decrypt, and wrote a bundle without the block RFC 9171 §4.4.2 requires.
- `remove-block` refuses to remove the Bundle Age block of a bundle without a creation time, and `update-primary --reset-timestamp` on a clock that reads before the DTN epoch refuses to make a bundle without a Bundle Age block clockless, both with "Bundle has no creation time and no Bundle Age block". They wrote a bundle without the block RFC 9171 §4.4.2 requires.
- `verify`, `validate` and `inspect` read a bundle as its destination would: on a copy, they remove the encryption of every block the supplied keys decrypt, with the encrypted BIB coupled to each, and verify every BIB over the plaintext; a block whose key is missing stays encrypted, and any other failure is reported. The editing commands resolve a block an encrypted BIB may cover on demand, with the same keys, and no command decrypts an encrypted BIB it does not need.
- `inspect` lists a non-fragment bundle's primary flags: every flag after "Is a fragment", and the report-to note, sat inside the fragment check, so only a fragment's flags were printed. The note that status time is requested without reports now appears only when the bundle requests no status report at all, not whenever one of the four is unrequested.

### Removed
- `add-block` no longer accepts `block-integrity` (`bib`) or `block-security` (`bcb`) as `--type` values, and its help no longer advertises them: with every editor method refusing the reserved wire codes, no `add-block` invocation can craft a BIB/BCB — a numeric `--type 11`/`12` now surfaces the editor's typed `SecurityBlock` refusal. Properly-formed security blocks come from the signing and encryption commands.

## [0.2.0]

### Added
- `compare` subcommand: check two bundles for semantic equivalence, backed by the new `hardy_bpv7::cmp` module.

### Changed
- Raised all internal `hardy-*` dependency requirements to the v0.2.0 release line.
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
