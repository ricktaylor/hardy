use std::path::PathBuf;

use hardy_eid_patterns::EidPattern;
use serde::{Deserialize, Serialize};

use super::{WatchConfig, owner_only_key_file};
use crate::bpsec::SecurityRole;

/// BPSec configuration: the JWKS key file and its EID-pattern key bindings.
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct BPSecConfig {
    /// Path to a JWK Set file (RFC 7517 Section 5).
    /// The file must be accessible by its owner alone (mode 0600 on Unix). A
    /// file accessible by group or other is refused at parse and on reload.
    #[serde(deserialize_with = "owner_only_key_file")]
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

/// A single key binding: an EID pattern, a security role, and the bound key ids.
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct KeyBindingConfig {
    /// EID pattern to match against the security source EID.
    #[serde(rename = "match")]
    pub pattern: EidPattern,

    /// Security role: "verifier" (default), "acceptor", or "source".
    /// The role gates which operations keys are released for: a verifier
    /// releases keys only to verify BIBs, so BCBs ride through encrypted;
    /// an acceptor additionally releases decrypt keys.
    #[serde(default)]
    pub role: SecurityRole,

    /// Key IDs (kids) bound to this pattern.
    /// The BPSec backend selects the right key by matching the
    /// required operation against each key's `key_ops` field.
    #[serde(default)]
    pub keys: Vec<String>,
}
