// Fixtures shared by the bpa integration-test binaries: under `tests/common/`
// cargo builds this as a module, not a test binary of its own. Each binary
// uses a different subset, so any one of them leaves some fixtures unused.
#![allow(dead_code)]

use std::collections::HashMap;

use hardy_bpa::Bytes;
use hardy_bpv7::{
    bpsec::{self, Role, Roles, SecurityService, SecurityServices, checks::Checked, key::KeySet},
    parse::parse,
};

pub fn verify_all_bibs(data: &[u8], keys: &KeySet) -> Result<(), hardy_bpv7::Error> {
    let facts = parse(Bytes::copy_from_slice(data))?.check(
        keys,
        &HashMap::new(),
        Roles::each(Role::Verifier, SecurityServices::INTEGRITY),
    )?;
    if facts
        .targets_of(SecurityService::Integrity, Checked::Failed)
        .next()
        .is_some()
    {
        return Err(bpsec::Error::IntegrityCheckFailed.into());
    }
    assert!(
        !facts.any(Checked::Deferred),
        "a complete buffer defers nothing"
    );
    Ok(())
}
