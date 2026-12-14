//! Loading a [`PatternKeySource`] from the key file and the key bindings,
//! with the checks that refuse a binding whose keys do not support it at
//! load rather than at its first use.

use std::{collections::HashMap, fs, path::Path};

use hardy_bpv7::bpsec::{
    SecurityService,
    key::{Key, KeySet, Operation},
};
use tracing::warn;

use super::{KeyBinding, PatternKeySource, SecurityRole, jwk::index_keys, service_of};
use crate::config::bpsec::{BPSecConfig, KeyBindingConfig};

impl PatternKeySource {
    /// Loads the JWKS file named in `config` and builds a `PatternKeySource`.
    ///
    /// Every key must be a non-empty symmetric key (`kty: oct`) carrying a
    /// `key_ops` field and an `alg`, the one algorithm it is used with, that
    /// the BPSec implementation supports, and must be the length that `alg`
    /// fixes. Every binding must reference known key ids, each of a key
    /// whose `key_ops` lists an operation the binding releases keys for. A
    /// binding that lists a key-encryption key must name its security
    /// service, the same for every binding of that key
    /// ([RFC 9173 Section 6.2]).
    ///
    /// [RFC 9173 Section 6.2]: https://datatracker.ietf.org/doc/html/rfc9173#section-6.2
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

        let keys = index_keys(key_set)?;
        check_bindings(&config.bindings, &keys)?;

        let bindings = config
            .bindings
            .iter()
            .map(|b| KeyBinding {
                pattern: b.pattern.clone(),
                role: b.role,
                service: b.service,
                kids: b.keys.clone(),
            })
            .collect();

        Ok(Self::new(keys, bindings))
    }
}

// Refuses a binding without keys, that releases keys for no operation, or
// that lists an unknown key id or a key whose `key_ops` lists no operation
// the binding releases keys for, and a key-encryption key not bound for
// exactly one security service.
fn check_bindings(
    bindings: &[KeyBindingConfig],
    keys: &HashMap<String, Key>,
) -> anyhow::Result<()> {
    let mut kek_services = HashMap::new();
    for binding in bindings {
        if binding.keys.is_empty() {
            anyhow::bail!("Security binding for '{}' has no keys", binding.pattern);
        }
        let operations = released_operations(binding);
        if operations.is_empty() {
            anyhow::bail!(
                "Security binding for '{}' is a verifier for confidentiality, but a verifier \
                 releases keys only to verify BIBs",
                binding.pattern
            );
        }
        for kid in &binding.keys {
            // Every indexed key has `key_ops`, so a key id without them is unknown.
            let Some(key_ops) = keys.get(kid).and_then(|key| key.operations.as_ref()) else {
                anyhow::bail!("Security binding references unknown key id '{kid}'");
            };
            if !operations
                .iter()
                .any(|operation| key_ops.contains(operation))
            {
                anyhow::bail!(
                    "Security binding for '{}' lists key '{kid}', whose 'key_ops' name none of \
                     the operations the binding releases keys for: {}",
                    binding.pattern,
                    serde_json::to_string(&operations)?
                );
            }
            if key_ops.contains(&Operation::WrapKey) || key_ops.contains(&Operation::UnwrapKey) {
                check_key_encryption_key(binding, kid, &mut kek_services)?;
            }
        }
    }
    Ok(())
}

// The operations a request `binding` answers can name: each operation on the
// target's data that its role serves, of its security service if it names
// one, then the key wrap such a request names beside it.
fn released_operations(binding: &KeyBindingConfig) -> Vec<Operation> {
    let mut operations: Vec<_> = [
        Operation::Sign,
        Operation::Verify,
        Operation::Encrypt,
        Operation::Decrypt,
    ]
    .into_iter()
    .filter(|operation| {
        binding.role.serves(operation)
            && binding
                .service
                .is_none_or(|service| service_of(operation) == Some(service))
    })
    .collect();
    if !operations.is_empty() {
        operations.push(match binding.role {
            SecurityRole::Source => Operation::WrapKey,
            SecurityRole::Verifier | SecurityRole::Acceptor => Operation::UnwrapKey,
        });
    }
    operations
}

// Refuses a key-encryption key on a binding that does not name its security
// service, or for another service than an earlier binding names for it.
fn check_key_encryption_key<'a>(
    binding: &KeyBindingConfig,
    kid: &'a str,
    kek_services: &mut HashMap<&'a str, SecurityService>,
) -> anyhow::Result<()> {
    let Some(service) = binding.service else {
        anyhow::bail!(
            "Security binding for '{}' lists key-encryption key '{kid}', so must name its \
             service: RFC 9173 Section 6.2 forbids a KEK to encrypt keys for different \
             security contexts",
            binding.pattern
        );
    };
    if kek_services
        .insert(kid, service)
        .is_some_and(|other| other != service)
    {
        anyhow::bail!(
            "Key-encryption key '{kid}' is bound for both integrity and confidentiality: RFC \
             9173 Section 6.2 forbids a KEK to encrypt keys for different security contexts"
        );
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use hardy_bpv7::{
        bpsec::{
            SecurityService,
            key::{Algorithm, Key, KeySource, Operation, Type},
        },
        eid::Eid,
    };
    use rand::{TryRng, rngs::SysRng};
    use serde_json::{Value, json};

    use crate::bpsec::{PatternKeySource, SecurityRole};
    use crate::config::{
        Config, WatchConfig,
        bpsec::{BPSecConfig, KeyBindingConfig},
    };

    fn parse_eid(s: &str) -> Eid {
        s.parse().expect("valid EID")
    }

    const KEY_WRAP: &[Operation] = &[Operation::WrapKey, Operation::UnwrapKey];

    // A symmetric key under `alg` of `len` generated bytes, for `operations`,
    // as a JWK.
    fn octet_jwk(kid: &str, alg: Algorithm, len: usize, operations: &[Operation]) -> Value {
        let mut bytes = vec![0u8; len];
        SysRng.try_fill_bytes(&mut bytes).unwrap();
        jwk(Key {
            id: Some(kid.into()),
            key_type: Type::octet_sequence(bytes),
            key_algorithm: Some(alg),
            operations: Some(operations.iter().copied().collect()),
            ..Default::default()
        })
    }

    fn jwk(key: Key) -> Value {
        serde_json::to_value(key).unwrap()
    }

    fn write_keys(dir: &tempfile::TempDir, keys: Vec<Value>) -> PathBuf {
        let path = dir.path().join("keys.jwks");
        fs::write(&path, json!({ "keys": keys }).to_string()).unwrap();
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
            service: None,
            keys: keys.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn binding_for(service: SecurityService, pattern: &str, keys: &[&str]) -> KeyBindingConfig {
        KeyBindingConfig {
            service: Some(service),
            ..binding(pattern, SecurityRole::Acceptor, keys)
        }
    }

    fn load_keys(
        keys: Vec<Value>,
        bindings: Vec<KeyBindingConfig>,
    ) -> anyhow::Result<PatternKeySource> {
        let dir = tempfile::tempdir().unwrap();
        let keys_path = write_keys(&dir, keys);
        PatternKeySource::load(&config_with(&keys_path, bindings))
    }

    #[test]
    fn load_succeeds_with_valid_config() {
        let source = load_keys(
            vec![
                octet_jwk(
                    "hmac-key",
                    Algorithm::HS256,
                    32,
                    &[Operation::Sign, Operation::Verify],
                ),
                octet_jwk("kek", Algorithm::A256KW, 32, KEY_WRAP),
            ],
            vec![
                binding("ipn:*.*", SecurityRole::Acceptor, &["hmac-key"]),
                binding_for(SecurityService::Confidentiality, "ipn:*.*", &["kek"]),
            ],
        )
        .unwrap();

        let eid = parse_eid("ipn:0.42.0");
        assert_eq!(
            source
                .keys(&eid, &[Operation::Verify])
                .next()
                .and_then(|key| key.id.as_deref()),
            Some("hmac-key")
        );
        assert_eq!(
            source
                .keys(&eid, &[Operation::UnwrapKey, Operation::Decrypt])
                .next()
                .and_then(|key| key.id.as_deref()),
            Some("kek")
        );
    }

    #[test]
    fn the_shipped_keys_load_under_the_shipped_bindings() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let config = Config::load(Some(root.join("config.yaml"))).unwrap();
        let config = BPSecConfig {
            keys_file: root.join("examples/keys.jwks"),
            ..config
                .bpsec
                .expect("the shipped config.yaml configures BPSec")
        };

        let source = PatternKeySource::load(&config).unwrap();

        assert_eq!(
            source
                .keys(
                    &parse_eid("ipn:0.1.0"),
                    &[Operation::UnwrapKey, Operation::Decrypt]
                )
                .next()
                .and_then(|key| key.id.as_deref()),
            Some("test-aes")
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
        let error = load_keys(
            vec![octet_jwk(
                "k",
                Algorithm::HS256,
                32,
                &[Operation::Sign, Operation::Verify],
            )],
            vec![binding("ipn:*.*", SecurityRole::Verifier, &["nonexistent"])],
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Security binding references unknown key id 'nonexistent'"
        );
    }

    #[test]
    fn empty_binding_rejected() {
        let error = load_keys(
            vec![octet_jwk(
                "k",
                Algorithm::HS256,
                32,
                &[Operation::Sign, Operation::Verify],
            )],
            vec![binding("ipn:*.*", SecurityRole::Acceptor, &[])],
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Security binding for 'ipn:*.*' has no keys"
        );
    }

    #[test]
    fn no_bindings_is_valid() {
        load_keys(
            vec![octet_jwk(
                "k",
                Algorithm::HS256,
                32,
                &[Operation::Sign, Operation::Verify],
            )],
            vec![],
        )
        .unwrap();
    }

    #[test]
    fn a_verifier_for_confidentiality_is_rejected() {
        let error = load_keys(
            vec![octet_jwk("kek", Algorithm::A128KW, 16, KEY_WRAP)],
            vec![KeyBindingConfig {
                service: Some(SecurityService::Confidentiality),
                ..binding("ipn:*.*", SecurityRole::Verifier, &["kek"])
            }],
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Security binding for 'ipn:*.*' is a verifier for confidentiality, but a verifier \
             releases keys only to verify BIBs"
        );
    }

    #[test]
    fn a_binding_lists_only_keys_that_support_it() {
        let refusals = [
            (
                octet_jwk("k", Algorithm::HS256, 32, &[Operation::Verify]),
                binding("ipn:*.*", SecurityRole::Source, &["k"]),
                r#"["sign","encrypt","wrapKey"]"#,
            ),
            (
                octet_jwk(
                    "k",
                    Algorithm::A256GCM,
                    32,
                    &[Operation::Encrypt, Operation::Decrypt],
                ),
                binding("ipn:*.*", SecurityRole::Verifier, &["k"]),
                r#"["verify","unwrapKey"]"#,
            ),
            (
                octet_jwk(
                    "k",
                    Algorithm::HS256,
                    32,
                    &[Operation::Sign, Operation::Verify],
                ),
                binding_for(SecurityService::Confidentiality, "ipn:*.*", &["k"]),
                r#"["decrypt","unwrapKey"]"#,
            ),
            (
                octet_jwk("k", Algorithm::A128KW, 16, &[Operation::WrapKey]),
                binding_for(SecurityService::Integrity, "ipn:*.*", &["k"]),
                r#"["verify","unwrapKey"]"#,
            ),
        ];
        for (key, binding, operations) in refusals {
            assert_eq!(
                load_keys(vec![key], vec![binding]).unwrap_err().to_string(),
                format!(
                    "Security binding for 'ipn:*.*' lists key 'k', whose 'key_ops' name none \
                     of the operations the binding releases keys for: {operations}"
                )
            );
        }
        load_keys(
            vec![
                octet_jwk(
                    "hmac",
                    Algorithm::HS256,
                    32,
                    &[Operation::Sign, Operation::Verify],
                ),
                octet_jwk("aes", Algorithm::A256GCM, 32, &[Operation::Decrypt]),
                octet_jwk("kek", Algorithm::A128KW, 16, &[Operation::UnwrapKey]),
            ],
            vec![
                binding("ipn:1.*", SecurityRole::Verifier, &["hmac"]),
                binding("ipn:2.*", SecurityRole::Source, &["hmac"]),
                binding("ipn:3.*", SecurityRole::Acceptor, &["hmac", "aes"]),
                binding_for(SecurityService::Integrity, "ipn:4.*", &["kek"]),
            ],
        )
        .unwrap();
    }

    #[test]
    fn a_binding_of_a_key_encryption_key_names_its_service() {
        // Either key wrap operation makes a key a key-encryption key.
        for (operation, role) in [
            (Operation::WrapKey, SecurityRole::Source),
            (Operation::UnwrapKey, SecurityRole::Acceptor),
        ] {
            let kek = octet_jwk("kek", Algorithm::A128KW, 16, &[operation]);
            let error =
                load_keys(vec![kek.clone()], vec![binding("ipn:*.*", role, &["kek"])]).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Security binding for 'ipn:*.*' lists key-encryption key 'kek', so must name \
                 its service: RFC 9173 Section 6.2 forbids a KEK to encrypt keys for different \
                 security contexts"
            );
            load_keys(
                vec![kek],
                vec![KeyBindingConfig {
                    service: Some(SecurityService::Integrity),
                    ..binding("ipn:*.*", role, &["kek"])
                }],
            )
            .unwrap();
        }
    }

    #[test]
    fn a_key_encryption_key_serves_one_service() {
        let kek = octet_jwk("kek", Algorithm::A128KW, 16, KEY_WRAP);
        let error = load_keys(
            vec![kek.clone()],
            vec![
                binding_for(SecurityService::Integrity, "ipn:1.*", &["kek"]),
                binding_for(SecurityService::Confidentiality, "ipn:2.*", &["kek"]),
            ],
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Key-encryption key 'kek' is bound for both integrity and confidentiality: RFC \
             9173 Section 6.2 forbids a KEK to encrypt keys for different security contexts"
        );
        load_keys(
            vec![kek],
            vec![
                binding_for(SecurityService::Integrity, "ipn:1.*", &["kek"]),
                binding_for(SecurityService::Integrity, "ipn:2.*", &["kek"]),
            ],
        )
        .unwrap();
    }
}
