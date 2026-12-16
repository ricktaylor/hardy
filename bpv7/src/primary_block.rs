/*!
The BPv7 primary block ([RFC 9171] §4.2). Defines the [`PrimaryBlock`]
type — the bundle's identifying header (source/destination/report-to EIDs,
creation timestamp, lifetime, fragment info, CRC) — together with its CBOR
decode and emit. Reachable from [`Bundle::primary`](crate::bundle::Bundle).

[RFC 9171]: https://www.rfc-editor.org/rfc/rfc9171.html
*/

use super::*;
use crate::error::{CaptureFieldErr, require_canonical};
use hardy_cbor::decode::Error as CborError;

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
/// The BPv7 primary block (RFC 9171 §4.2): the bundle's identifying header.
pub struct PrimaryBlock {
    /// Bundle processing control flags.
    pub flags: bundle::Flags,
    /// Bundle identity: source EID, creation timestamp, and fragment info.
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub id: bundle::Id,
    /// CRC type protecting the primary block.
    pub crc_type: crc::CrcType,
    /// Destination EID.
    pub destination: eid::Eid,
    /// Report-to EID for status reports.
    pub report_to: eid::Eid,
    /// Bundle lifetime from creation, after which it may be deleted.
    pub lifetime: core::time::Duration,
}

impl PrimaryBlock {
    /// Emit a primary block as a CBOR-encoded `Vec<u8>`. Method on
    /// `PrimaryBlock` — callers that have a `Bundle` pass
    /// `bundle.primary.emit()`; builder constructs a `PrimaryBlock`
    /// from its fields.
    pub fn emit(&self) -> Result<Vec<u8>, Error> {
        crc::append_crc_value(
            self.crc_type,
            hardy_cbor::encode::emit_array(
                Some({
                    let mut count = if matches!(self.crc_type, crc::CrcType::None) {
                        8
                    } else {
                        9
                    };
                    if self.id.fragment_info.is_some() {
                        count += 2;
                    }
                    count
                }),
                |a| {
                    a.emit(&7);
                    a.emit(&self.flags);
                    a.emit(&self.crc_type);
                    a.emit(&self.destination);
                    a.emit(&self.id.source);
                    a.emit(&self.report_to);
                    a.emit(&self.id.timestamp);
                    a.emit(&(self.lifetime.as_millis() as u64));

                    // Fragment info
                    if let Some(fragment_info) = &self.id.fragment_info {
                        a.emit(&fragment_info.offset);
                        a.emit(&fragment_info.total_adu_length);
                    }

                    // CRC
                    if !matches!(self.crc_type, crc::CrcType::None) {
                        a.skip_value();
                    }
                },
            ),
        )
        .map_err(Into::into)
    }
}

impl hardy_cbor::decode::FromCbor for PrimaryBlock {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        hardy_cbor::decode::parse_array(data, |block, s, tags| {
            // RFC 9171 §4.1: indefinite-length items are not prohibited for
            // any field. Tags are still rejected (no RFC carve-out for those).
            // The canonical flag accumulates across all fields so BPSec callers
            // can detect and re-emit a canonical form when needed (RFC 9172 §4).
            if !s || !tags.is_empty() {
                return Err(Error::NotCanonical);
            }
            // `s` tracks non-shortest-length definite encodings (rejected above),
            // not definiteness. Use is_definite() to seed canonical so indefinite
            // outer arrays are flagged; AND'd with array-type fields below.
            let mut canonical = block.is_definite();

            // Version: always 7; enforce canonical encoding of the integer.
            let version: u64 = require_canonical(block, "version", Error::NotCanonical)?;
            if version != 7 {
                return Err(Error::InvalidVersion(version));
            }

            // Newtypes (Flags, CrcType) self-enforce canonical in their own from_cbor.
            let flags: bundle::Flags = require_canonical(
                block,
                "bundle processing control flags",
                Error::NotCanonical,
            )?;
            let crc_type: crc::CrcType = require_canonical(block, "crc type", Error::NotCanonical)?;

            // EIDs and timestamp are CBOR arrays; RFC 9171 §4.1 permits
            // indefinite-length encoding. Use parse_item and accumulate the flag.
            let (destination, dest_s) =
                parse::parse_item::<eid::Eid>(block, "destination endpoint id")?;
            let (source, src_s) = parse::parse_item::<eid::Eid>(block, "source endpoint id")?;
            let (report_to, rpt_s) = parse::parse_item::<eid::Eid>(block, "report-to endpoint id")?;
            let (timestamp, ts_s) =
                parse::parse_item::<creation_timestamp::CreationTimestamp>(block, "timestamp")?;
            canonical &= dest_s & src_s & rpt_s & ts_s;

            let lifetime = core::time::Duration::from_millis(require_canonical(
                block,
                "lifetime",
                Error::NotCanonical,
            )?);

            // Parse fragment parts
            let fragment_info = if !flags.is_fragment {
                None
            } else {
                let offset = require_canonical(block, "fragment offset", Error::NotCanonical)?;
                let total_adu_length =
                    require_canonical(block, "total adu length", Error::NotCanonical)?;
                if offset > total_adu_length {
                    return Err(Error::InvalidFragmentInfo(offset, total_adu_length));
                }
                Some(bundle::FragmentInfo {
                    offset,
                    total_adu_length,
                })
            };

            // Parse the CRC value (or its absence) out of the block array,
            // then drive a Digest over the block bytes to verify it.
            (|| -> Result<(), Error> {
                let crc_start = block.offset();
                let crc_value = block.try_parse_value(|value, s, tags| {
                    if !s || !tags.is_empty() {
                        return Err(Error::NotCanonical);
                    }
                    if let hardy_cbor::decode::Value::Bytes(crc) = value {
                        Ok(crc.start + crc_start..crc.end + crc_start)
                    } else {
                        Err(Error::InvalidCBOR(CborError::IncorrectType(
                            "Definite-length Byte String",
                            value.item_type(tags),
                        )))
                    }
                })?;
                block.at_end()?;
                let crc_end = block.offset();

                match (crc_type, crc_value) {
                    (crc::CrcType::None, None) => Ok(()),
                    (crc::CrcType::None, Some(_)) => Err(crc::Error::UnexpectedCrcValue.into()),
                    (_, None) => Err(crc::Error::MissingCrc.into()),
                    (crc_type, Some(crc)) => {
                        let mut digest = crc::Digest::new(crc_type)?;
                        digest.push(&data[0..crc.start]);
                        digest.push_zeros();
                        digest.push(&data[crc.end..crc_end]);
                        if !digest.verify(&data[crc.start..crc.end]) {
                            return Err(crc::Error::IncorrectCrc.into());
                        }
                        Ok(())
                    }
                }
            })()
            .map_field_err::<Error>("CRC value")?;

            Ok((
                PrimaryBlock {
                    flags,
                    id: bundle::Id {
                        source,
                        timestamp,
                        fragment_info,
                    },
                    crc_type,
                    destination,
                    report_to,
                    lifetime,
                },
                canonical,
            ))
        })
        .map(|((v, s), len)| (v, s, len))
    }
}

impl PrimaryBlock {
    /// Build a [`block::Block`] entry for a freshly-emitted primary
    /// block. `extent` is the absolute byte range in the bundle's wire
    /// stream — caller must pass the `Range` returned by the CBOR
    /// encoder's `emit` call (the primary block sits after the outer
    /// `0x9F` array head, so it's NOT at offset 0).
    ///
    /// `data` is set to `0..extent.len()` per the primary-block
    /// convention (no inner CBOR wrapper — the whole primary block IS
    /// the data, head byte included).
    pub fn as_block(crc_type: crc::CrcType, extent: core::ops::Range<usize>) -> block::Block {
        let len = extent.len() as u64;
        block::Block {
            block_type: block::Type::Primary,
            flags: block::Flags::primary(),
            crc_type,
            data: 0..len,
            extent: extent.start as u64..extent.end as u64,
            ..Default::default()
        }
    }

    /// Whether this bundle forbids the `report_on_failure` block flag.
    ///
    /// RFC 9171 §4.2.3-4/-5 require the flag clear on every block of an
    /// administrative-record or null-source bundle, since the receiver has
    /// nowhere meaningful to report to. This is the crate's one statement of
    /// that block-flag rule: the parser rejects the combination,
    /// [`Builder`](crate::builder::Builder) clears the flag,
    /// [`ExtensionEditor`](crate::extension_editor::ExtensionEditor) refuses
    /// it at call time, and the owner [`Editor`](crate::editor::Editor)
    /// refuses it when it rebuilds — there, not at its setters, since the
    /// primary can change after a block flag is set.
    #[must_use]
    pub fn forbids_report_on_failure(&self) -> bool {
        self.flags.is_admin_record || self.id.source.is_null()
    }

    /// Whether this bundle must carry a Bundle Age block.
    ///
    /// RFC 9171 §4.4.2 requires exactly one of a bundle whose creation time
    /// is zero, the unknown time, since its lifetime can then be measured
    /// only from the block. This is the crate's one statement of that rule:
    /// [`Builder`](crate::builder::Builder) adds the block,
    /// [`ExtensionEditor`](crate::extension_editor::ExtensionEditor) refuses
    /// to remove it, and the owner [`Editor`](crate::editor::Editor) refuses
    /// to rebuild a bundle without it.
    #[must_use]
    pub fn requires_bundle_age(&self) -> bool {
        !self.id.timestamp.is_clocked()
    }
}
