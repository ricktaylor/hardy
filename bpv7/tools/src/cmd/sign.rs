use super::*;
use hardy_bpv7::{
    bpsec::{
        rfc9173::BibHmacSha2,
        signer::{Context, Signer},
    },
    eid::Eid,
};
mod rfc9173 {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
    pub enum ArgFlags {
        /// Include all flags (default)
        All,

        /// Clear all flags
        None,

        /// Include Primary Block
        #[value(name = "primary")]
        IncludePrimaryBlock,

        /// Include Target Header
        #[value(name = "target")]
        IncludeTargetHeader,

        /// Include Security Source Header
        #[value(name = "source")]
        IncludeSecurityHeader,
    }

    impl ArgFlags {
        pub fn to_scope_flags(args: &[ArgFlags]) -> hardy_bpv7::bpsec::rfc9173::ScopeFlags {
            // If no flags specified, use Default (all true)
            if args.is_empty() {
                return hardy_bpv7::bpsec::rfc9173::ScopeFlags::default();
            }

            // If individual flags specified, start from NONE and enable only specified ones
            let mut flags = hardy_bpv7::bpsec::rfc9173::ScopeFlags::NONE;

            for arg in args {
                match arg {
                    ArgFlags::None => flags = hardy_bpv7::bpsec::rfc9173::ScopeFlags::NONE,
                    ArgFlags::All => {
                        flags.include_primary_block = true;
                        flags.include_target_header = true;
                        flags.include_security_header = true;
                    }
                    ArgFlags::IncludePrimaryBlock => flags.include_primary_block = true,
                    ArgFlags::IncludeTargetHeader => flags.include_target_header = true,
                    ArgFlags::IncludeSecurityHeader => flags.include_security_header = true,
                }
            }
            flags
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    about = "Sign a block using BPSec Block Integrity Block (BIB)",
    long_about = "Sign a block using BPSec Block Integrity Block (BIB).\n\n\
        Adds integrity protection to the specified block using HMAC-SHA2 \
        (RFC 9173 Section 3). Creates a BIB that can protect one or more blocks. \
        If a BIB already exists from the same security source, the target is added \
        to that BIB's security target list.\n\n\
        Scope flags control what is included in the Additional Authenticated Data (AAD)."
)]
pub struct Command {
    /// The number of the block to sign
    #[arg(short, long, default_value = "1", value_name = "BLOCK_NUMBER")]
    block: u64,

    /// Path to the location to write the bundle to, or stdout if not supplied
    #[arg(short, long, required = false, default_value = "")]
    output: io::Output,

    /// The security source Endpoint ID (EID) to use for signing, uses the bundle source if omitted
    #[arg(short, long)]
    source: Option<Eid>,

    #[clap(flatten)]
    key_input: keys::KeyInput,

    /// One or more scope flags, separated by ','
    #[arg(short, long, value_delimiter = ',')]
    flags: Vec<rfc9173::ArgFlags>,

    /// The bundle file containing the block to sign, '-' to use stdin.
    input: io::Input,
}

impl Command {
    pub fn exec(self) -> anyhow::Result<()> {
        let (key_store, key) = self.key_input.try_into_keyset_and_key()?;
        let data = self.input.read_all()?;

        // Structural parse + keyed BPSec validation in one pass
        // (see `cmd::parse_with_keys` for the stage list).
        let parse::Parsed {
            data, bundle: raw, ..
        } = parse_with_keys(data, &key_store)
            .map_err(|e| anyhow::anyhow!("Failed to parse bundle: {e}"))?;

        let context = if keys::names_key_wrap(&key) {
            BibHmacSha2::wrapped(&key)
        } else {
            BibHmacSha2::direct(&key)
        }
        .integrity_scope_flags(rfc9173::ArgFlags::to_scope_flags(&self.flags));
        let mut signer = Signer::new(&raw, &data);
        signer
            .sign_block(
                self.block,
                Context::HMAC_SHA2(context),
                self.source.unwrap_or_else(|| raw.primary.id.source.clone()),
            )
            .map_err(|e| anyhow::anyhow!("Failed to sign block: {e}"))?;

        let data = signer
            .rebuild()
            .map_err(|e| anyhow::anyhow!("Failed to rebuild bundle: {e}"))?;

        self.output.write_all(&data)
    }
}
