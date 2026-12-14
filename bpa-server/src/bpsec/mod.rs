//! BPSec key policy: key bindings by EID pattern and security service,
//! each releasing keys by its security role.
//!
//! Implements [`hardy_bpa::keys::KeyProvider`] over an atomically swappable
//! [`PatternKeySource`], so the key configuration can be hot-reloaded while
//! bundles are being processed.

use std::{cmp::Reverse, collections::HashMap, iter::empty, sync::Arc};

use arc_swap::ArcSwap;
use hardy_async::{TaskPool, watcher};
use hardy_bpa::keys::KeyProvider;
use hardy_bpv7::{
    bpsec::{
        SecurityService,
        key::{Key, KeySource, Operation},
    },
    eid::Eid,
};
use hardy_eid_patterns::EidPattern;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info};

use crate::config::bpsec::BPSecConfig;

mod jwk;
mod load;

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

/// Binds an EID pattern to a set of key identifiers, a security role, and
/// the security service it is for, both if `None`.
///
/// A security context selects, from the keys a binding releases, the one
/// that fits its operation by its `key_ops`, algorithm and length.
#[derive(Debug, Clone)]
struct KeyBinding {
    pattern: EidPattern,
    role: SecurityRole,
    service: Option<SecurityService>,
    kids: Vec<String>,
}

impl KeyBinding {
    /// Whether this binding applies to a request from the security source
    /// `source` that names `operations`: its pattern matches `source`, and
    /// it is for the security service of the operation the request names
    /// on the target's data.
    fn matches(&self, source: &Eid, operations: &[Operation]) -> bool {
        self.pattern.matches(source)
            && self.service.is_none_or(|service| {
                operations
                    .iter()
                    .any(|operation| service_of(operation) == Some(service))
            })
    }
}

// The security service of the operation a request names on the target's
// data; a key wrap names none.
fn service_of(operation: &Operation) -> Option<SecurityService> {
    match operation {
        Operation::Sign | Operation::Verify => Some(SecurityService::Integrity),
        Operation::Encrypt | Operation::Decrypt => Some(SecurityService::Confidentiality),
        Operation::WrapKey
        | Operation::UnwrapKey
        | Operation::DeriveKey
        | Operation::DeriveBits
        | Operation::Unknown => None,
    }
}

/// A [`KeySource`] that selects keys by matching security source EIDs
/// against EID patterns.
///
/// Bindings are sorted most specific first, a binding that names its
/// security service before an equally specific one that does not. On
/// lookup, the first binding whose pattern matches the security source and
/// that is for the request's security service wins; its [`SecurityRole`]
/// decides whether it releases keys for the request at all, and then it
/// returns, in the binding's order, each of its keys whose `key_ops` lists
/// one of the requested operations.
#[derive(Debug, Clone)]
pub struct PatternKeySource {
    keys: HashMap<String, Key>,
    bindings: Vec<KeyBinding>,
}

impl PatternKeySource {
    /// Creates a source from keys indexed by `kid`, sorting `bindings`
    /// most specific first.
    fn new(keys: HashMap<String, Key>, mut bindings: Vec<KeyBinding>) -> Self {
        bindings.sort_by_key(|binding| {
            (
                Reverse(binding.pattern.specificity_score().unwrap_or(0)),
                binding.service.is_none(),
            )
        });
        Self { keys, bindings }
    }

    /// Creates an empty source with no keys or bindings.
    pub fn empty() -> Self {
        Self {
            keys: HashMap::new(),
            bindings: Vec::new(),
        }
    }
}

impl KeySource for PatternKeySource {
    fn keys<'a>(
        &'a self,
        source: &Eid,
        operations: &'a [Operation],
    ) -> Box<dyn Iterator<Item = &'a Key> + 'a> {
        let Some(binding) = self
            .bindings
            .iter()
            .find(|binding| binding.matches(source, operations))
        else {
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
            key::{Algorithm, Type, Use},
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

    fn octet_key(kid: &str, alg: Algorithm, len: usize, operations: &[Operation]) -> Key {
        Key {
            id: Some(kid.into()),
            key_type: Type::octet_sequence(rand_key_bytes(len)),
            key_algorithm: Some(alg),
            operations: Some(operations.iter().copied().collect()),
            ..Default::default()
        }
    }

    fn hmac_key(kid: &str) -> Key {
        octet_key(
            kid,
            Algorithm::HS256,
            32,
            &[Operation::Sign, Operation::Verify],
        )
    }

    fn aes_key(kid: &str) -> Key {
        octet_key(
            kid,
            Algorithm::A256GCM,
            32,
            &[Operation::Encrypt, Operation::Decrypt],
        )
    }

    fn key_encryption_key(kid: &str) -> Key {
        octet_key(
            kid,
            Algorithm::A128KW,
            16,
            &[Operation::WrapKey, Operation::UnwrapKey],
        )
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

    fn binding(pattern: &str, role: SecurityRole, kids: &[&str]) -> KeyBinding {
        KeyBinding {
            pattern: pattern.parse().expect("valid EID pattern"),
            role,
            service: None,
            kids: kids.iter().map(|kid| kid.to_string()).collect(),
        }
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
            vec![binding("ipn:0.99.*", SecurityRole::Acceptor, &["k"])],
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
            vec![binding("ipn:*.*", SecurityRole::Acceptor, &["fleet"])],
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
                binding("ipn:*.*", SecurityRole::Acceptor, &["fleet"]),
                binding("ipn:0.42.*", SecurityRole::Acceptor, &["node42"]),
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
        let source = PatternKeySource::new(
            keys(&[
                ("hmac", hmac_key("hmac")),
                ("aes", aes_key("aes")),
                ("kek", key_encryption_key("kek")),
            ]),
            vec![binding(
                "ipn:*.*",
                SecurityRole::Acceptor,
                &["hmac", "aes", "kek"],
            )],
        );

        assert_eq!(
            released_kids(&source, "ipn:0.1.0", &[Operation::Verify]),
            ["hmac"]
        );
        assert_eq!(
            released_kids(&source, "ipn:0.1.0", &[Operation::Decrypt]),
            ["aes"]
        );
        // A wrapped BCB's request names both operations, and the security
        // context picks the key that fits.
        assert_eq!(
            released_kids(
                &source,
                "ipn:0.1.0",
                &[Operation::UnwrapKey, Operation::Decrypt]
            ),
            ["aes", "kek"]
        );
    }

    #[test]
    fn verifier_role_withholds_decrypt_keys() {
        // A verifier releases keys only to verify: BCBs ride through encrypted
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac")), ("aes", aes_key("aes"))]),
            vec![binding("ipn:*.*", SecurityRole::Verifier, &["hmac", "aes"])],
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
        // decides on verify: a verifier releases a key-encryption key, and
        // withholds it from a wrapped BCB.
        let source = PatternKeySource::new(
            keys(&[("kek", key_encryption_key("kek"))]),
            vec![binding("ipn:*.*", SecurityRole::Verifier, &["kek"])],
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
            vec![binding("ipn:*.*", SecurityRole::Source, &["hmac", "aes"])],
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
            vec![binding(
                "ipn:*.*",
                SecurityRole::Verifier,
                &["new", "aes", "old"],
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
                binding("ipn:*.*", SecurityRole::Acceptor, &["hmac", "aes"]),
                binding("ipn:0.42.*", SecurityRole::Verifier, &["hmac", "aes"]),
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
            vec![binding("ipn:*.*", SecurityRole::Acceptor, &["hmac"])],
        );

        let eid = parse_eid("ipn:0.1.0");

        assert!(source.keys(&eid, &[Operation::Verify]).next().is_some());
        assert!(source.keys(&eid, &[Operation::Decrypt]).next().is_none());
    }

    #[test]
    fn missing_kid_reference_returns_none() {
        let source = PatternKeySource::new(
            keys(&[("real-key", hmac_key("real-key"))]),
            vec![binding("ipn:*.*", SecurityRole::Acceptor, &["nonexistent"])],
        );

        assert!(
            source
                .keys(&parse_eid("ipn:0.1.0"), &[Operation::Verify])
                .next()
                .is_none()
        );
    }

    #[test]
    fn a_key_is_released_by_its_key_ops_alone() {
        // Neither the key's `use` nor its `alg` takes part: the security
        // context refuses a released key whose `alg` does not fit.
        let narrow = Key {
            key_use: Some(Use::Encryption),
            ..octet_key("narrow", Algorithm::HS256, 32, &[Operation::Verify])
        };
        let mislabelled = octet_key("mislabelled", Algorithm::A256GCM, 32, &[Operation::Verify]);
        let no_ops = Key {
            operations: None,
            ..hmac_key("no-ops")
        };
        let source = PatternKeySource::new(
            keys(&[
                ("narrow", narrow),
                ("mislabelled", mislabelled),
                ("no-ops", no_ops),
            ]),
            vec![binding(
                "ipn:*.*",
                SecurityRole::Acceptor,
                &["narrow", "mislabelled", "no-ops"],
            )],
        );

        assert_eq!(
            released_kids(&source, "ipn:0.1.0", &[Operation::Verify]),
            ["narrow", "mislabelled"]
        );
        assert!(
            released_kids(
                &source,
                "ipn:0.1.0",
                &[Operation::UnwrapKey, Operation::Decrypt]
            )
            .is_empty()
        );
    }

    fn released_kids<'a>(
        source: &'a PatternKeySource,
        eid: &str,
        operations: &'a [Operation],
    ) -> Vec<&'a str> {
        source
            .keys(&parse_eid(eid), operations)
            .filter_map(|key| key.id.as_deref())
            .collect()
    }

    #[test]
    fn a_binding_releases_keys_only_for_its_service() {
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac")), ("aes", aes_key("aes"))]),
            vec![
                KeyBinding {
                    service: Some(SecurityService::Integrity),
                    ..binding("ipn:0.1.*", SecurityRole::Acceptor, &["hmac", "aes"])
                },
                KeyBinding {
                    service: Some(SecurityService::Confidentiality),
                    ..binding("ipn:0.2.*", SecurityRole::Source, &["hmac", "aes"])
                },
            ],
        );

        assert_eq!(
            released_kids(&source, "ipn:0.1.0", &[Operation::Verify]),
            ["hmac"]
        );
        assert!(released_kids(&source, "ipn:0.1.0", &[Operation::Decrypt]).is_empty());
        assert_eq!(
            released_kids(&source, "ipn:0.2.0", &[Operation::Encrypt]),
            ["aes"]
        );
        assert!(released_kids(&source, "ipn:0.2.0", &[Operation::Sign]).is_empty());
    }

    #[test]
    fn a_binding_for_another_service_does_not_shadow_a_wider_one() {
        // The specific binding is for integrity alone, so a decrypt request
        // from its EIDs goes on to the wildcard.
        let source = PatternKeySource::new(
            keys(&[("hmac", hmac_key("hmac")), ("aes", aes_key("aes"))]),
            vec![
                binding("ipn:*.*", SecurityRole::Acceptor, &["aes"]),
                KeyBinding {
                    service: Some(SecurityService::Integrity),
                    ..binding("ipn:0.42.*", SecurityRole::Verifier, &["hmac"])
                },
            ],
        );

        assert_eq!(
            released_kids(&source, "ipn:0.42.0", &[Operation::Decrypt]),
            ["aes"]
        );
        assert_eq!(
            released_kids(&source, "ipn:0.42.0", &[Operation::Verify]),
            ["hmac"]
        );
    }

    #[test]
    fn a_binding_that_names_its_service_outranks_an_equally_specific_one() {
        // Listed first, the binding without a service would otherwise take
        // the decrypt request and release nothing for it.
        let source = PatternKeySource::new(
            keys(&[
                ("hmac", hmac_key("hmac")),
                ("kek", key_encryption_key("kek")),
            ]),
            vec![
                binding("ipn:*.*", SecurityRole::Acceptor, &["hmac"]),
                KeyBinding {
                    service: Some(SecurityService::Confidentiality),
                    ..binding("ipn:*.*", SecurityRole::Acceptor, &["kek"])
                },
            ],
        );

        assert_eq!(
            released_kids(
                &source,
                "ipn:0.1.0",
                &[Operation::UnwrapKey, Operation::Decrypt]
            ),
            ["kek"]
        );
        assert_eq!(
            released_kids(&source, "ipn:0.1.0", &[Operation::Verify]),
            ["hmac"]
        );
    }

    // The RFC 9173 Appendix A.2 key source for security source ipn:2.1. The
    // role decides whether the payload BCB's decrypt key is released at
    // delivery: a verifier gets NoKey, an acceptor gets the plaintext.
    fn a2_source(role: SecurityRole) -> PatternKeySource {
        let key = Key {
            id: Some("a2-key".into()),
            key_type: Type::octet_sequence(b"abcdefghijklmnop".to_vec()),
            key_algorithm: Some(Algorithm::A128KW),
            operations: Some([Operation::UnwrapKey].into()),
            ..Default::default()
        };
        PatternKeySource::new(
            keys(&[("a2-key", key)]),
            vec![binding("ipn:2.*", role, &["a2-key"])],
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
        PatternKeySource::new(
            keys(&[(kid, hmac_key(kid))]),
            vec![binding("ipn:*.*", SecurityRole::Acceptor, &[kid])],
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
