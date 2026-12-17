use std::path::PathBuf;

use hardy_bpv7::bpsec::SecurityService;
use hardy_eid_patterns::EidPattern;
use serde::{Deserialize, Serialize};

use super::WatchConfig;
use crate::bpsec::SecurityRole;

/// BPSec configuration: the JWKS key file and its EID-pattern key bindings.
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct BPSecConfig {
    /// Path to a JWK Set file (RFC 7517 Section 5).
    /// The file SHOULD have restrictive permissions (0600 on Unix).
    pub keys_file: PathBuf,

    /// Watch the key file for changes and reload automatically.
    /// Values: "native" (default), "poll" (works in Docker), "none" to disable.
    #[serde(default)]
    pub watch: WatchConfig,

    /// Key bindings: map EID patterns to keys and roles.
    /// Evaluated by specificity (most specific match wins).
    #[serde(default)]
    pub bindings: Vec<KeyBindingConfig>,
}

/// A single key binding: an EID pattern, a security role, the security
/// service it is for, and the bound key ids.
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct KeyBindingConfig {
    /// EID pattern to match against the security source EID.
    #[serde(rename = "match")]
    pub pattern: EidPattern,

    /// Security role: "verifier" (default), "acceptor", or "source".
    /// The role decides which operations keys are released for: a verifier
    /// releases keys only to verify BIBs, so BCBs ride through encrypted;
    /// an acceptor additionally releases decrypt keys.
    #[serde(default)]
    pub role: SecurityRole,

    /// Security service: "integrity" (BIBs) or "confidentiality" (BCBs),
    /// both if absent. A binding that lists a key-encryption key names
    /// one, since RFC 9173 Section 6.2 forbids a KEK to encrypt keys for
    /// different security contexts.
    #[serde(default)]
    pub service: Option<SecurityService>,

    /// Key IDs (kids) bound to this pattern, released in this order for
    /// the operations each key's `key_ops` lists. Each key's `key_ops`
    /// lists an operation the binding releases keys for.
    #[serde(default)]
    pub keys: Vec<String>,
}
