//! BPSec key policy: EID-pattern key bindings with role-gated key release.
//!
//! Implements [`hardy_bpa::keys::KeyProvider`] over an atomically swappable
//! [`PatternKeySource`], so the key configuration can be hot-reloaded while
//! bundles are being processed.

use crate::config::bpsec::BPSecConfig;
use arc_swap::ArcSwap;
use hardy_async::{TaskPool, watcher};
use hardy_bpa::keys::KeyProvider;
use hardy_bpv7::{
    bpsec::key::{Key, KeySet, KeySource, Operation, Type},
    eid::Eid,
};
use hardy_eid_patterns::EidPattern;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, iter::empty, path::Path, sync::Arc};
use tracing::{debug, error, info, warn};
/// The BPA's role with respect to a security block (RFC 9172 Section 2.5).
///
/// A role is expressed entirely through which operations keys are released
/// for: releasing a key that fits the operation claims responsibility for it
/// (a failure with such a key indicates corruption, RFC 9172 Section 5.1.1),
/// while withholding one, or releasing one that does not fit, produces
/// `NoKey` and the security block is forwarded intact for a downstream node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SecurityRole {
    /// Verify BIBs in transit but keep them; BCBs ride through encrypted.
    #[default]
    Verifier,
    /// Verify BIBs and decrypt BCBs (decrypted targets are rewritten as
    /// plaintext and the BCB removed).
    Acceptor,
    /// Release keys only for adding protection at egress.
    Source,
}

impl SecurityRole {
    /// Whether this role releases keys for a request that names `operation`
    /// as the operation on the target's data (sign, verify, encrypt,
    /// decrypt). A request names that operation beside any key wrap it
    /// needs, and the role decides on it alone, so a key-encryption key goes
    /// to the role that verifies or decrypts with the key it unwraps.
    fn serves(&self, operation: &Operation) -> bool {
        match self {
            SecurityRole::Verifier => matches!(operation, Operation::Verify),
            SecurityRole::Acceptor => matches!(operation, Operation::Verify | Operation::Decrypt),
            SecurityRole::Source => matches!(operation, Operation::Sign | Operation::Encrypt),
        }
    }
}

/// Binds an EID pattern to a set of key identifiers and a security role.
///
/// Keys are not split by integrity/confidentiality: the BPSec backend
/// selects the right key by matching the required operation against each
/// key's `key_ops` field.
#[derive(Debug, Clone)]
struct KeyBinding {
    pattern: EidPattern,
    role: SecurityRole,
    kids: Vec<String>,
}

/// A [`KeySource`] that selects keys by matching security source EIDs
/// against EID patterns.
///
/// Bindings are sorted by specificity (most specific first). On lookup, the
/// first matching binding wins; its [`SecurityRole`] decides whether it
/// releases keys for the request at all, and then it returns, in the
/// binding's order, each of its keys whose `key_ops` lists one of the
/// requested operations.
#[derive(Debug, Clone)]
pub struct PatternKeySource {
    keys: HashMap<String, Key>,
    bindings: Vec<KeyBinding>,
}

impl PatternKeySource {
    /// Creates a new `PatternKeySource` from pre-loaded keys and bindings.
    ///
    /// - `keys`: keys indexed by `kid`
    /// - `bindings`: `(pattern, role, key_ids)` tuples,
    ///   sorted by specificity (highest first)
    pub fn new(
        keys: HashMap<String, Key>,
        mut bindings: Vec<(EidPattern, SecurityRole, Vec<String>)>,
    ) -> Self {
        bindings.sort_by(|a, b| {
            let score_a = a.0.specificity_score().unwrap_or(0);
            let score_b = b.0.specificity_score().unwrap_or(0);
            score_b.cmp(&score_a)
        });

        let bindings = bindings
            .into_iter()
            .map(|(pattern, role, kids)| KeyBinding {
                pattern,
                role,
                kids,
            })
            .collect();

        Self { keys, bindings }
    }

    /// Creates an empty source with no keys or bindings.
    pub fn empty() -> Self {
        Self {
            keys: HashMap::new(),
            bindings: Vec::new(),
        }
    }

    /// Loads the JWKS file named in `config` and builds a `PatternKeySource`.
    ///
    /// Every key must be a non-empty symmetric key (`kty: oct`) carrying a
    /// `key_ops` field, and every binding must reference a known key id.
    pub fn load(config: &BPSecConfig) -> anyhow::Result<Self> {
        check_permissions(&config.keys_file);

        let file = fs::File::open(&config.keys_file).map_err(|e| {
            anyhow::anyhow!(
                "Failed to open key file '{}': {e}",
                config.keys_file.display()
            )
        })?;

        let key_set: KeySet = serde_json::from_reader(file).map_err(|e| {
            anyhow::anyhow!(
                "Failed to parse key file '{}': {e}",
                config.keys_file.display()
            )
        })?;

        // Index keys by kid with validation
        let mut keys = HashMap::new();
        for key in key_set.keys {
            let Some(kid) = key.id.clone() else {
                warn!("Key file contains a key without a 'kid' field, skipping");
                continue;
            };

            if !matches!(key.key_type, Type::OctetSequence { ref key } if !key.is_empty()) {
                anyhow::bail!("Key '{kid}' must be a non-empty symmetric key (kty: oct)");
            }

            if key.operations.is_none() {
                anyhow::bail!("Key '{kid}' has no 'key_ops' field, cannot match any operation");
            }

            if keys.insert(kid.clone(), key).is_some() {
                anyhow::bail!("Key file contains duplicate kid '{kid}'");
            }
        }

        // Validate bindings
        for binding in &config.bindings {
            if binding.keys.is_empty() {
                anyhow::bail!("Security binding for '{}' has no keys", binding.pattern);
            }

            for kid in &binding.keys {
                if !keys.contains_key(kid) {
                    anyhow::bail!("Security binding references unknown key id '{kid}'");
                }
            }
        }

        let bindings = config
            .bindings
            .iter()
            .map(|b| (b.pattern.clone(), b.role, b.keys.clone()))
            .collect();

        Ok(Self::new(keys, bindings))
    }
}

#[cfg(unix)]
fn check_permissions(path: &Path) {
    use std::os::unix::fs::MetadataExt;

    if let Ok(meta) = fs::metadata(path) {
        let mode = meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            warn!(
                "Key file '{}' has group/other permissions (mode {:04o}). \
                 Restrict to owner-only (chmod 0600).",
                path.display(),
                mode
            );
        }
    }
}

#[cfg(not(unix))]
fn check_permissions(_path: &Path) {}

impl KeySource for PatternKeySource {
    fn keys<'a>(
        &'a self,
        source: &Eid,
        operations: &'a [Operation],
    ) -> Box<dyn Iterator<Item = &'a Key> + 'a> {
        let Some(binding) = self.bindings.iter().find(|b| b.pattern.matches(source)) else {
            return Box::new(empty());
        };
        if !operations.iter().any(|op| binding.role.serves(op)) {
            debug!(
                "Role {:?} for {source} withholds keys for {operations:?}",
                binding.role
            );
            return Box::new(empty());
        }
        Box::new(
            binding
                .kids
                .iter()
                .filter_map(|kid| self.keys.get(kid))
                .filter(|key| {
                    key.operations
                        .as_ref()
                        .is_some_and(|key_ops| operations.iter().any(|op| key_ops.contains(op)))
                }),
        )
    }
}

/// A [`hardy_bpa::keys::KeyProvider`] backed by an atomically swappable
/// [`PatternKeySource`].
///
/// [`set`](Self::set) replaces the source without locking, so configuration
/// can be hot-reloaded while bundles are being processed.
pub struct PatternKeyProvider {
    source: ArcSwap<PatternKeySource>,
}

impl PatternKeyProvider {
    pub fn new(source: PatternKeySource) -> Self {
        Self {
            source: ArcSwap::from_pointee(source),
        }
    }

    /// Replace the current key source.
    pub fn set(&self, source: PatternKeySource) {
        self.source.store(Arc::new(source));
    }
}

impl Default for PatternKeyProvider {
    fn default() -> Self {
        Self::new(PatternKeySource::empty())
    }
}

impl KeyProvider for PatternKeyProvider {
    fn key_source(&self, _bundle: &hardy_bpv7::Bundle, _data: &[u8]) -> Box<dyn KeySource> {
        Box::new(CurrentKeys(self.source.load_full()))
    }
}

/// A point-in-time snapshot of a [`PatternKeyProvider`]'s source.
///
/// This provider keys off a single global table, so its snapshot shares the
/// current table via `Arc` rather than building a per-flow subset: that keeps
/// `key_source` O(1) on the per-bundle parse path and gives each bundle a view
/// stable across a hot-reload. The newtype only exists to impl [`KeySource`]
/// for the `Arc` (orphan rule).
struct CurrentKeys(Arc<PatternKeySource>);

impl KeySource for CurrentKeys {
    fn keys<'a>(
        &'a self,
        source: &Eid,
        operations: &'a [Operation],
    ) -> Box<dyn Iterator<Item = &'a Key> + 'a> {
        self.0.keys(source, operations)
    }
}

/// Spawn a task that watches the configured key file and reloads it into
/// `provider` on change. A reload failure keeps the previous keys.
/// No-op if watching is disabled in the config.
pub fn watch_keys(tasks: &TaskPool, config: BPSecConfig, provider: Arc<PatternKeyProvider>) {
    let Some(watch_mode) = config.watch.into() else {
        return;
    };

    let keys_file = config.keys_file.clone();
    let cancel = tasks.cancel_token().clone();
    hardy_async::spawn!(tasks, "key_file_watcher", async move {
        watcher::watch(&keys_file, watch_mode, cancel, move || {
            let config = config.clone();
            let provider = provider.clone();
            async move {
                info!("Key file changed, reloading");
                match PatternKeySource::load(&config) {
                    Ok(source) => {
                        provider.set(source);
                        info!("Keys reloaded successfully");
                    }
                    Err(e) => {
                        error!("Failed to reload keys: {e}. Keeping previous keys.");
                    }
                }
            }
        })
        .await;
    });
}

#[cfg(test)]
mod tests {
    use hardy_bpa::{Bytes, keys::KeyProvider};
    use hardy_bpv7::{
        block,
        bpsec::{
            DecryptingReader, Role, Roles, SecurityServices,
            checks::Checked,
            key::{Algorithm, EncAlgorithm, Type, Use},
        },
        parse::{Parsed, parse},
    };
    use rand::{TryRng, rngs::SysRng};

    use super::*;

    // Immaterial key bytes (the lookup/priority tests never read them),
    // generated per the no-literal-keys rule.
    fn rand_key_bytes(len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        SysRng.try_fill_bytes(&mut buf).unwrap();
        buf
    }

    fn hmac_key(kid: &str) -> Key {
        Key {
            id: Some(kid.into()),
            key_type: Type::octet_sequence(rand_key_bytes(32)),
            key_algorithm: Some(Algorithm::HS256),
            operations: Some([Operation::Sign, Operation::Verify].into()),
            key_use: Some(Use::Signature),
            ..Default::default()
        }
    }

    fn aes_key(kid: &str) -> Key {
        Key {
            id: Some(kid.into()),
            key_type: Type::octet_sequence(rand_key_bytes(32)),
            key_algorithm: Some(Algorithm::A256KW),
            enc_algorithm: Some(EncAlgorithm::A256GCM),
            operations: Some(
                [
                    Operation::Encrypt,
                    Operation::Decrypt,
                    Operation::WrapKey,
                    Operation::UnwrapKey,
                ]
                .into(),
            ),
            key_use: Some(Use::Encryption),
        }
    }

    fn keys(entries: &[(&str, Key)]) -> HashMap<String, Key> {
        entries
            .iter()
            .map(|(kid, key)| (kid.to_string(), key.clone()))
            .collect()
    }

    fn parse_eid(s: &str) -> Eid {
        s.parse().expect("valid EID")
    }

    fn parse_pattern(s: &str) -> EidPattern {
        s.parse().expect("valid EID pattern")
    }

    #[test]
    fn no_policies_returns_none() {
        let source = PatternKeySource::new(keys(&[("k", hmac_key("k"))]), vec![]);

        assert!(
            source
                .keys(&parse_eid("ipn:1.0"), &[Operation::Verify])
                .next()
                .is_none()
        );
    }

    #[test]
    fn no_matching_policy_returns_none() {
        let source = PatternKeySource::new(
            keys(&[("k", hmac_key("k"))]),
            vec![(
                parse_pattern("ipn:0.99.*"),
                SecurityRole::Acceptor,
                vec!["k".into()],
            )],
        );

        assert!(
            source
                .keys(&parse_eid("ipn:0.1.0"), &[Operation::Verify])
                .next()
                .is_none()
        );
    }

    #[test]
    fn wildcard_matches_any() {
        let source = PatternKeySource::new(
            keys(&[("fleet", hmac_key("fleet"))]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Acceptor,
                vec!["fleet".into()],
            )],
        );

        let key = source
            .keys(&parse_eid("ipn:0.42.0"), &[Operation::Verify])
            .next()
            .expect("should match wildcard");
        assert_eq!(key.id.as_deref(), Some("fleet"));
    }

    #[test]
    fn specific_pattern_overrides_wildcard() {
        let source = PatternKeySource::new(
            keys(&[("fleet", hmac_key("fleet")), ("node42", hmac_key("node42"))]),
            vec![
                (
                    parse_pattern("ipn:*.*"),
                    SecurityRole::Acceptor,
                    vec!["fleet".into()],
                ),
                (
                    parse_pattern("ipn:0.42.*"),
                    SecurityRole::Acceptor,
                    vec!["node42".into()],
                ),
            ],
        );

        let key = source
            .keys(&parse_eid("ipn:0.42.0"), &[Operation::Verify])
            .next()
            .expect("should match node42");
        assert_eq!(key.id.as_deref(), Some("node42"));

        let key = source
            .keys(&parse_eid("ipn:0.1.0"), &[Operation::Verify])
            .next()
            .expect("should match fleet");
        assert_eq!(key.id.as_deref(), Some("fleet"));
    }

    #[test]
    fn operation_routing_via_key_ops() {
        // Both keys bound to the same pattern; key_ops determines selection
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac")), ("aes", aes_key("aes"))]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Acceptor,
                vec!["hmac".into(), "aes".into()],
            )],
        );

        let eid = parse_eid("ipn:0.1.0");

        // Verify -> hmac (key_ops: sign, verify)
        let key = source.keys(&eid, &[Operation::Verify]).next().unwrap();
        assert_eq!(key.id.as_deref(), Some("hmac"));

        // Decrypt -> aes (key_ops: encrypt, decrypt, wrapKey, unwrapKey)
        let key = source.keys(&eid, &[Operation::Decrypt]).next().unwrap();
        assert_eq!(key.id.as_deref(), Some("aes"));

        // A wrapped BCB's request, UnwrapKey and Decrypt -> aes
        let key = source
            .keys(&eid, &[Operation::UnwrapKey, Operation::Decrypt])
            .next()
            .unwrap();
        assert_eq!(key.id.as_deref(), Some("aes"));
    }

    #[test]
    fn verifier_role_withholds_decrypt_keys() {
        // A verifier releases keys only to verify: BCBs ride through encrypted
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac")), ("aes", aes_key("aes"))]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Verifier,
                vec!["hmac".into(), "aes".into()],
            )],
        );

        let eid = parse_eid("ipn:0.1.0");

        assert!(source.keys(&eid, &[Operation::Verify]).next().is_some());
        assert!(source.keys(&eid, &[Operation::Decrypt]).next().is_none());
        assert!(
            source
                .keys(&eid, &[Operation::UnwrapKey, Operation::Decrypt])
                .next()
                .is_none()
        );
        assert!(source.keys(&eid, &[Operation::Sign]).next().is_none());
    }

    #[test]
    fn verifier_role_releases_a_key_encryption_key_to_verify() {
        // A wrapped BIB's request names unwrapKey beside verify, and the role
        // decides on verify: a verifier releases a key-encryption key whose
        // key_ops lists only unwrapKey, and withholds it from a wrapped BCB.
        let kek = Key {
            id: Some("kek".into()),
            key_type: Type::octet_sequence(rand_key_bytes(16)),
            key_algorithm: Some(Algorithm::HS256_A128KW),
            operations: Some([Operation::UnwrapKey].into()),
            ..Default::default()
        };
        let source = PatternKeySource::new(
            keys(&[("kek", kek)]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Verifier,
                vec!["kek".into()],
            )],
        );

        let eid = parse_eid("ipn:0.1.0");

        assert_eq!(
            source
                .keys(&eid, &[Operation::UnwrapKey, Operation::Verify])
                .next()
                .and_then(|k| k.id.as_deref()),
            Some("kek")
        );
        assert!(
            source
                .keys(&eid, &[Operation::UnwrapKey, Operation::Decrypt])
                .next()
                .is_none()
        );
    }

    #[test]
    fn source_role_releases_only_protection_keys() {
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac")), ("aes", aes_key("aes"))]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Source,
                vec!["hmac".into(), "aes".into()],
            )],
        );

        let eid = parse_eid("ipn:0.1.0");

        assert_eq!(
            source
                .keys(&eid, &[Operation::Sign])
                .next()
                .and_then(|k| k.id.as_deref()),
            Some("hmac")
        );
        assert_eq!(
            source
                .keys(&eid, &[Operation::Encrypt])
                .next()
                .and_then(|k| k.id.as_deref()),
            Some("aes")
        );
        assert!(source.keys(&eid, &[Operation::Verify]).next().is_none());
        assert!(source.keys(&eid, &[Operation::Decrypt]).next().is_none());
    }

    #[test]
    fn a_binding_returns_every_key_that_fits_in_its_order() {
        // A security context tries the keys in this order, so a binding can
        // hold more than one key-encryption key for a security source, as
        // across a key rollover.
        let source = PatternKeySource::new(
            keys(&[
                ("old", hmac_key("old")),
                ("aes", aes_key("aes")),
                ("new", hmac_key("new")),
            ]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Verifier,
                vec!["new".into(), "aes".into(), "old".into()],
            )],
        );

        let kids: Vec<_> = source
            .keys(&parse_eid("ipn:0.1.0"), &[Operation::Verify])
            .map(|k| k.id.as_deref())
            .collect();
        assert_eq!(kids, [Some("new"), Some("old")]);
    }

    #[test]
    fn most_specific_role_wins() {
        // A specific verifier binding shadows the wildcard acceptor for its
        // EIDs: decrypt keys are withheld even though the wildcard would
        // release them
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac")), ("aes", aes_key("aes"))]),
            vec![
                (
                    parse_pattern("ipn:*.*"),
                    SecurityRole::Acceptor,
                    vec!["hmac".into(), "aes".into()],
                ),
                (
                    parse_pattern("ipn:0.42.*"),
                    SecurityRole::Verifier,
                    vec!["hmac".into(), "aes".into()],
                ),
            ],
        );

        assert!(
            source
                .keys(&parse_eid("ipn:0.42.0"), &[Operation::Decrypt])
                .next()
                .is_none()
        );
        assert!(
            source
                .keys(&parse_eid("ipn:0.1.0"), &[Operation::Decrypt])
                .next()
                .is_some()
        );
    }

    #[test]
    fn integrity_only_binding() {
        // Only an HMAC key bound: no confidentiality key available
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac"))]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Acceptor,
                vec!["hmac".into()],
            )],
        );

        let eid = parse_eid("ipn:0.1.0");

        assert!(source.keys(&eid, &[Operation::Verify]).next().is_some());
        assert!(source.keys(&eid, &[Operation::Decrypt]).next().is_none());
    }

    #[test]
    fn missing_kid_reference_returns_none() {
        let source = PatternKeySource::new(
            keys(&[("real-key", hmac_key("real-key"))]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Acceptor,
                vec!["nonexistent".into()],
            )],
        );

        assert!(
            source
                .keys(&parse_eid("ipn:0.1.0"), &[Operation::Verify])
                .next()
                .is_none()
        );
    }

    #[test]
    fn key_order_determines_priority() {
        // Both keys support Verify, but hmac is listed first
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac")), ("aes", aes_key("aes"))]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Acceptor,
                vec!["hmac".into(), "aes".into()],
            )],
        );

        let eid = parse_eid("ipn:0.1.0");

        // Verify matches hmac first (listed first, has Verify in key_ops)
        let key = source.keys(&eid, &[Operation::Verify]).next().unwrap();
        assert_eq!(key.id.as_deref(), Some("hmac"));
    }

    // The RFC 9173 Appendix A.2 key source for security source ipn:2.1. The
    // role decides whether the payload BCB's decrypt key is released at
    // delivery: a verifier gets NoKey, an acceptor gets the plaintext.
    fn a2_source(role: SecurityRole) -> PatternKeySource {
        let key = Key {
            id: Some("a2-key".into()),
            key_type: Type::octet_sequence(b"abcdefghijklmnop".to_vec()),
            key_algorithm: Some(Algorithm::A128KW),
            enc_algorithm: Some(EncAlgorithm::A128GCM),
            operations: Some([Operation::UnwrapKey, Operation::Decrypt].into()),
            ..Default::default()
        };
        PatternKeySource::new(
            keys(&[("a2-key", key)]),
            vec![(parse_pattern("ipn:2.*"), role, vec!["a2-key".into()])],
        )
    }

    // RFC 9173 Appendix A.2.4's final bundle, as erratum 9291 corrects it
    // with the Bundle Age block (block 3) its zero creation time requires.
    const A2_BUNDLE: [u8; 168] = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850c0201
                0058508101020182028202018482014c5477656c7665313231323132820201820358
                1869c411276fecddc4780df42c8a2af89296fabf34d7fae7008204008181820150ef
                a4b5ac0108e3816c5606479801bc0485070300004319012c850101000058233a09c1
                e63fe23a7f66a59c7303837241e070b02619fc59c5214a22f08cd70795e73e9aff"
    );

    fn count_bcbs(bundle: &hardy_bpv7::Bundle) -> usize {
        bundle
            .blocks
            .values()
            .filter(|b| b.block_type == block::Type::BlockSecurity)
            .count()
    }

    // The keyed BPSec pipeline a BPA runs at ingress: §A classify, then the
    // composed keyed verification. Passing without error means nothing
    // needed rewriting for this vector.
    #[allow(clippy::type_complexity)]
    fn a2_checked(
        source: &PatternKeySource,
    ) -> (
        hardy_bpa::Bytes,
        hardy_bpv7::Bundle,
        HashMap<u64, hardy_bpv7::bpsec::bcb::OperationSet>,
    ) {
        let mut parsed = parse(Bytes::copy_from_slice(&A2_BUNDLE)).expect("parse failed");

        if let Some(error) = &parsed.classification.delete_bundle {
            panic!("classify failed: {error}");
        }
        let facts = parsed
            .check(
                source,
                &HashMap::new(),
                Roles::each(Role::Verifier, SecurityServices::INTEGRITY),
            )
            .expect("keyed verification failed");
        assert!(
            !facts.any(Checked::Deferred),
            "a complete buffer defers nothing"
        );

        let Parsed {
            data, bundle, bcbs, ..
        } = parsed;
        (data, bundle, bcbs)
    }

    #[test]
    fn verifier_forwards_bcb_intact() {
        let source = a2_source(SecurityRole::Verifier);
        let (data, bundle, bcbs) = a2_checked(&source);

        assert_eq!(count_bcbs(&bundle), 1);

        // The decrypt key is withheld at delivery: NoKey, payload stays encrypted
        assert!(matches!(
            DecryptingReader::new(&bundle.blocks, &data, &bcbs, &source).block_data(1),
            Err(hardy_bpv7::Error::InvalidBPSec(
                hardy_bpv7::bpsec::Error::NoKey
            ))
        ));
    }

    #[test]
    fn acceptor_decrypts_payload_at_delivery() {
        let source = a2_source(SecurityRole::Acceptor);
        let (data, bundle, bcbs) = a2_checked(&source);

        assert_eq!(count_bcbs(&bundle), 1);

        let payload = DecryptingReader::new(&bundle.blocks, &data, &bcbs, &source)
            .block_data(1)
            .expect("acceptor must decrypt the payload")
            .expect("the payload is resident");
        assert_eq!(payload.as_ref(), b"Ready to generate a 32-byte payload");
    }

    fn make_source(kid: &str) -> PatternKeySource {
        let key = Key {
            id: Some(kid.into()),
            key_type: Type::octet_sequence(rand_key_bytes(3)),
            operations: Some([Operation::Verify].into()),
            ..Default::default()
        };
        PatternKeySource::new(
            keys(&[(kid, key)]),
            vec![(
                parse_pattern("ipn:*.*"),
                SecurityRole::Acceptor,
                vec![kid.into()],
            )],
        )
    }

    // `key_source` ignores the bundle for this provider; any parsed bundle do.
    fn any_bundle() -> hardy_bpv7::Bundle {
        parse(hardy_bpa::Bytes::copy_from_slice(&A2_BUNDLE))
            .expect("parse failed")
            .bundle
    }

    #[test]
    fn empty_provider_returns_none() {
        let provider = PatternKeyProvider::default();
        let keys = provider.key_source(&any_bundle(), &[]);
        assert!(
            keys.keys(&Eid::default(), &[Operation::Verify])
                .next()
                .is_none()
        );
    }

    #[test]
    fn set_replaces_previous() {
        let provider = PatternKeyProvider::new(make_source("key-1"));
        provider.set(make_source("key-2"));

        let keys = provider.key_source(&any_bundle(), &[]);
        let key = keys
            .keys(&parse_eid("ipn:0.1.0"), &[Operation::Verify])
            .next()
            .unwrap();
        assert_eq!(key.id.as_deref(), Some("key-2"));
    }

    #[test]
    fn snapshot_isolation() {
        let provider = PatternKeyProvider::new(make_source("key-1"));

        // The KeySource handed out for a bundle is a point-in-time snapshot
        let snapshot = provider.key_source(&any_bundle(), &[]);

        provider.set(make_source("key-2"));

        let eid = parse_eid("ipn:0.1.0");

        // Old snapshot still returns key-1
        let key = snapshot.keys(&eid, &[Operation::Verify]).next().unwrap();
        assert_eq!(key.id.as_deref(), Some("key-1"));

        // A fresh snapshot returns key-2
        let new_snapshot = provider.key_source(&any_bundle(), &[]);
        let key = new_snapshot
            .keys(&eid, &[Operation::Verify])
            .next()
            .unwrap();
        assert_eq!(key.id.as_deref(), Some("key-2"));
    }
}

#[cfg(test)]
mod load_tests {
    use std::path::{Path, PathBuf};

    use hardy_bpv7::{
        bpsec::key::{KeySource, Operation},
        eid::Eid,
    };

    use std::fs;

    use super::{PatternKeySource, SecurityRole};
    use crate::config::WatchConfig;
    use crate::config::bpsec::{BPSecConfig, KeyBindingConfig};

    fn parse_eid(s: &str) -> Eid {
        s.parse().expect("valid EID")
    }

    fn write_keys(dir: &tempfile::TempDir, json: &str) -> PathBuf {
        let path = dir.path().join("keys.jwks");
        fs::write(&path, json).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    fn config_with(keys_path: &Path, bindings: Vec<KeyBindingConfig>) -> BPSecConfig {
        BPSecConfig {
            keys_file: keys_path.to_path_buf(),
            watch: WatchConfig::None,
            bindings,
        }
    }

    fn binding(pattern: &str, role: SecurityRole, keys: &[&str]) -> KeyBindingConfig {
        KeyBindingConfig {
            pattern: pattern.parse().unwrap(),
            role,
            keys: keys.iter().map(|s| s.to_string()).collect(),
        }
    }

    const VALID_KEYS: &str = r#"{
        "keys": [
            {
                "kid": "hmac-key",
                "kty": "oct",
                "k": "hJtXIZ2uSN5kbQfbtTNWbpdmhkV8FJG-Onbc6mxCcYg",
                "alg": "HS256",
                "key_ops": ["sign", "verify"]
            },
            {
                "kid": "aes-key",
                "kty": "oct",
                "k": "hJtXIZ2uSN5kbQfbtTNWbpdmhkV8FJG-Onbc6mxCcYg",
                "alg": "A256KW",
                "enc": "A256GCM",
                "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"]
            }
        ]
    }"#;

    #[test]
    fn load_succeeds_with_valid_config() {
        let dir = tempfile::tempdir().unwrap();
        let keys_path = write_keys(&dir, VALID_KEYS);
        let config = config_with(
            &keys_path,
            vec![binding(
                "ipn:*.*",
                SecurityRole::Acceptor,
                &["hmac-key", "aes-key"],
            )],
        );

        let source = PatternKeySource::load(&config).unwrap();

        let eid = parse_eid("ipn:0.42.0");
        assert_eq!(
            source
                .keys(&eid, &[Operation::Verify])
                .next()
                .unwrap()
                .id
                .as_deref(),
            Some("hmac-key")
        );
        assert_eq!(
            source
                .keys(&eid, &[Operation::Decrypt])
                .next()
                .unwrap()
                .id
                .as_deref(),
            Some("aes-key")
        );
    }

    #[test]
    fn missing_key_file() {
        let config = BPSecConfig {
            keys_file: PathBuf::from("/nonexistent/keys.jwks"),
            watch: WatchConfig::None,
            bindings: vec![],
        };
        assert!(PatternKeySource::load(&config).is_err());
    }

    #[test]
    fn unknown_kid_reference() {
        let dir = tempfile::tempdir().unwrap();
        let keys_path = write_keys(&dir, VALID_KEYS);
        let config = config_with(
            &keys_path,
            vec![binding("ipn:*.*", SecurityRole::Verifier, &["nonexistent"])],
        );
        let err = PatternKeySource::load(&config).unwrap_err();
        assert!(err.to_string().contains("nonexistent"));
    }

    #[test]
    fn duplicate_kid() {
        let dir = tempfile::tempdir().unwrap();
        let keys_path = write_keys(
            &dir,
            r#"{ "keys": [
                { "kid": "dup", "kty": "oct", "k": "AAAA", "key_ops": ["verify"] },
                { "kid": "dup", "kty": "oct", "k": "BBBB", "key_ops": ["verify"] }
            ] }"#,
        );
        let config = config_with(
            &keys_path,
            vec![binding("ipn:*.*", SecurityRole::Verifier, &["dup"])],
        );
        let err = PatternKeySource::load(&config).unwrap_err();
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn empty_binding_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let keys_path = write_keys(&dir, VALID_KEYS);
        let config = config_with(
            &keys_path,
            vec![binding("ipn:*.*", SecurityRole::Acceptor, &[])],
        );
        let err = PatternKeySource::load(&config).unwrap_err();
        assert!(err.to_string().contains("no keys"));
    }

    #[test]
    fn key_without_ops_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let keys_path = write_keys(
            &dir,
            r#"{ "keys": [{ "kid": "no-ops", "kty": "oct", "k": "AAAA" }] }"#,
        );
        let config = config_with(
            &keys_path,
            vec![binding("ipn:*.*", SecurityRole::Verifier, &["no-ops"])],
        );
        let err = PatternKeySource::load(&config).unwrap_err();
        assert!(err.to_string().contains("key_ops"));
    }

    #[test]
    fn non_symmetric_key_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let keys_path = write_keys(
            &dir,
            r#"{ "keys": [{ "kid": "ec", "kty": "EC", "key_ops": ["verify"] }] }"#,
        );
        let config = config_with(
            &keys_path,
            vec![binding("ipn:*.*", SecurityRole::Verifier, &["ec"])],
        );
        let err = PatternKeySource::load(&config).unwrap_err();
        assert!(err.to_string().contains("symmetric"));
    }

    #[test]
    fn no_bindings_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let keys_path = write_keys(&dir, VALID_KEYS);
        let config = config_with(&keys_path, vec![]);
        assert!(PatternKeySource::load(&config).is_ok());
    }
}
