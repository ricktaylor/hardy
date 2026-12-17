use core::time::Duration;

use hardy_bpv7::{
    bpsec::key::KeySet,
    creation_timestamp::CreationTimestamp,
    editor::{Chunk, Editor},
    eid::Eid,
};

use super::*;
use crate::duration::parse_duration;

#[derive(Parser, Debug)]
#[command(
    about = "Update the primary block of a bundle",
    long_about = "Update the primary block of a bundle.\n\n\
        Modifies primary block fields such as lifetime, creation timestamp, \
        source, destination, or report-to EID. At least one update option \
        must be specified.\n\n\
        Note: Updating the primary block will invalidate any BIB signatures \
        that cover it. Use remove-integrity first if needed."
)]
pub struct Command {
    #[clap(flatten)]
    key_args: keys::KeySetLoaderArgs,

    /// New lifetime duration (e.g., "365d", "30days", "24h")
    #[arg(short, long, value_parser = parse_duration)]
    lifetime: Option<Duration>,

    /// Reset creation timestamp to now (updates both time and sequence number)
    #[arg(short = 't', long = "reset-timestamp")]
    reset_timestamp: bool,

    /// New source EID
    #[arg(short, long)]
    source: Option<Eid>,

    /// New destination EID
    #[arg(short, long)]
    destination: Option<Eid>,

    /// New report-to EID
    #[arg(short, long = "report-to")]
    report_to: Option<Eid>,

    /// Bundle processing flags (comma-separated, replaces existing flags)
    #[arg(short, long, value_delimiter = ',')]
    flags: Vec<flags::ArgBundleFlags>,

    /// CRC type for the primary block
    #[arg(short, long)]
    crc_type: Option<flags::ArgCrcType>,

    /// Path to the location to write the bundle to, or stdout if not supplied
    #[arg(short, long, required = false, default_value = "")]
    output: io::Output,

    /// The bundle file to update, '-' to use stdin
    input: io::Input,
}

impl Command {
    pub fn exec(self) -> anyhow::Result<()> {
        // Validate that at least one update option is provided
        if self.lifetime.is_none()
            && !self.reset_timestamp
            && self.source.is_none()
            && self.destination.is_none()
            && self.report_to.is_none()
            && self.flags.is_empty()
            && self.crc_type.is_none()
        {
            return Err(anyhow::anyhow!(
                "At least one update option must be specified"
            ));
        }

        let key_store: KeySet = self.key_args.try_into()?;
        let data = self.input.read_all()?;

        // Structural parse + keyed BPSec validation in one pass
        // (see `cmd::parse_with_keys` for the stage list).
        let parse::Parsed {
            data, bundle: raw, ..
        } = parse_with_keys(data, &key_store)
            .map_err(|e| anyhow::anyhow!("Failed to parse bundle: {e}"))?;

        let mut editor = Editor::new(&raw, &data).with_key_source(&key_store);

        // Update lifetime if provided
        if let Some(lifetime) = self.lifetime {
            editor = editor
                .with_lifetime(lifetime)
                .map_err(|(_, e)| anyhow::anyhow!("Failed to update lifetime: {e}"))?;
        }

        // Reset timestamp if requested
        if self.reset_timestamp {
            editor = editor
                .with_timestamp(CreationTimestamp::now())
                .map_err(|(_, e)| anyhow::anyhow!("Failed to update timestamp: {e}"))?;
        }

        // Update source if provided
        if let Some(source) = self.source {
            editor = editor
                .with_source(source)
                .map_err(|(_, e)| anyhow::anyhow!("Failed to update source: {e}"))?;
        }

        // Update destination if provided
        if let Some(destination) = self.destination {
            editor = editor
                .with_destination(destination)
                .map_err(|(_, e)| anyhow::anyhow!("Failed to update destination: {e}"))?;
        }

        // Update report-to if provided
        if let Some(report_to) = self.report_to {
            editor = editor
                .with_report_to(report_to)
                .map_err(|(_, e)| anyhow::anyhow!("Failed to update report-to: {e}"))?;
        }

        // Update flags if provided
        if let Some(new_flags) = flags::ArgBundleFlags::to_bundle_flags(&self.flags) {
            editor = editor
                .with_bundle_flags(new_flags)
                .map_err(|(_, e)| anyhow::anyhow!("Failed to update flags: {e}"))?;
        }

        // Update CRC type if provided
        if let Some(crc_type) = self.crc_type {
            editor = editor
                .with_bundle_crc_type(crc_type.into())
                .map_err(|(_, e)| anyhow::anyhow!("Failed to update CRC type: {e}"))?;
        }

        let chunks = editor
            .rebuild()
            .map_err(|e| anyhow::anyhow!("Failed to rebuild bundle: {e}"))?;

        let out = Chunk::flatten_bytes(chunks, data);
        self.output.write_all(&out)
    }
}
