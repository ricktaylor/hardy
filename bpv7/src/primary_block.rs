//! The primary block (RFC 9171 §4.2).

use alloc::vec::Vec;
use core::{ops::Range, time::Duration};

// The crate's own `Error` keeps the bare name, so the CBOR one is aliased.
use hardy_cbor::{
    decode::{Error as CborError, FromCbor, Value, parse_array},
    encode::emit_array,
};

// Both flag sets are in play here: the bundle's in the primary block, the
// block's in the `Block` the primary is viewed as.
use crate::{
    Error,
    block::{Block, Flags as BlockFlags, Type},
    bundle::{Flags as BundleFlags, FragmentInfo, Id},
    crc::{self, CrcType, Digest, append_crc_value},
    creation_timestamp::CreationTimestamp,
    eid::Eid,
    error::{CaptureFieldErr as _, require_canonical},
    parse::parse_item,
};

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
/// The BPv7 primary block (RFC 9171 §4.2): the bundle's identifying header.
pub struct PrimaryBlock {
    pub flags: BundleFlags,
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub id: Id,
    pub crc_type: CrcType,
    pub destination: Eid,
    pub report_to: Eid,
    /// Bundle lifetime from creation, after which it may be deleted.
    pub lifetime: Duration,
}

impl PrimaryBlock {
    pub fn emit(&self) -> Result<Vec<u8>, Error> {
        append_crc_value(
            self.crc_type,
            emit_array(
                Some({
                    let mut count = if matches!(self.crc_type, CrcType::None) {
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

                    if let Some(fragment_info) = &self.id.fragment_info {
                        a.emit(&fragment_info.offset);
                        a.emit(&fragment_info.total_adu_length);
                    }

                    if !matches!(self.crc_type, CrcType::None) {
                        a.skip_value();
                    }
                },
            ),
        )
        .map_err(Into::into)
    }
}

impl FromCbor for PrimaryBlock {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        parse_array(data, |block, s, tags| {
            // RFC 9171 §4.1 allows an indefinite-length item in any field, but
            // no tag; the canonical flag accumulates so BPSec can re-emit
            // canonically (RFC 9172 §4).
            if !s || !tags.is_empty() {
                return Err(Error::NotCanonical);
            }
            // `s` reports a non-shortest definite length, not definiteness, so
            // `is_definite` seeds the flag.
            let mut canonical = block.is_definite();

            let version: u64 = require_canonical(block, "version", Error::NotCanonical)?;
            if version != 7 {
                return Err(Error::InvalidVersion(version));
            }

            let flags: BundleFlags = require_canonical(
                block,
                "bundle processing control flags",
                Error::NotCanonical,
            )?;
            let crc_type: CrcType = require_canonical(block, "crc type", Error::NotCanonical)?;

            let (destination, dest_s) = parse_item::<Eid>(block, "destination endpoint id")?;
            let (source, src_s) = parse_item::<Eid>(block, "source endpoint id")?;
            let (report_to, rpt_s) = parse_item::<Eid>(block, "report-to endpoint id")?;
            let (timestamp, ts_s) = parse_item::<CreationTimestamp>(block, "timestamp")?;
            canonical &= dest_s & src_s & rpt_s & ts_s;

            let lifetime =
                Duration::from_millis(require_canonical(block, "lifetime", Error::NotCanonical)?);

            let fragment_info = if !flags.is_fragment {
                None
            } else {
                let offset = require_canonical(block, "fragment offset", Error::NotCanonical)?;
                let total_adu_length =
                    require_canonical(block, "total adu length", Error::NotCanonical)?;
                if offset > total_adu_length {
                    return Err(Error::InvalidFragmentInfo(offset, total_adu_length));
                }
                Some(FragmentInfo {
                    offset,
                    total_adu_length,
                })
            };

            (|| -> Result<(), Error> {
                let crc_start = block.offset();
                let crc_value = block.try_parse_value(|value, s, tags| {
                    if !s || !tags.is_empty() {
                        return Err(Error::NotCanonical);
                    }
                    if let Value::Bytes(crc) = value {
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
                    (CrcType::None, None) => Ok(()),
                    (CrcType::None, Some(_)) => Err(crc::Error::UnexpectedCrcValue.into()),
                    (_, None) => Err(crc::Error::MissingCrc.into()),
                    (crc_type, Some(crc)) => {
                        let mut digest = Digest::new(crc_type)?;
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
                    id: Id {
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
    /// The [`Block`] entry for an emitted primary: `extent` is its range in
    /// the wire stream, after the outer `0x9F` head, and `data` spans the
    /// whole block, as the primary has no inner wrapper.
    pub fn as_block(crc_type: CrcType, extent: Range<usize>) -> Block {
        let len = extent.len() as u64;
        Block {
            block_type: Type::Primary,
            flags: BlockFlags::primary(),
            crc_type,
            data: 0..len,
            extent: extent.start as u64..extent.end as u64,
            ..Default::default()
        }
    }

    /// Returns `true` if the bundle forbids the `report_on_failure` block flag:
    /// RFC 9171 §4.2.3-4/-5 require it clear on an administrative-record or
    /// null-source bundle.
    ///
    /// The parser, the builder and both editors apply this one statement of the
    /// rule.
    #[must_use]
    pub fn forbids_report_on_failure(&self) -> bool {
        self.flags.is_admin_record || self.id.source.is_null()
    }
}
