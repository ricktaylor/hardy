use alloc::string::ToString;
use alloc::vec::Vec;

use core::ops::RangeInclusive;
use hardy_cbor::encode::{Encoder, Raw};
use thiserror::Error;

#[cfg(feature = "dtn-pat-item")]
use crate::DtnPatternItem;
use crate::{
    EidPattern, EidPatternItem, IpnPatternItem, Repr,
    ipn_pattern::{IpnInterval, IpnPattern, canonicalize_ipn_range},
};

// Implementation of CBOR serialization/parsing for EID patterns (currently only for IPN scheme).
// Follows the format from: https://datatracker.ietf.org/doc/html/draft-ietf-dtn-eid-pattern-11#section-2.4.4

// Errors produced by parsing EID patterns from CBOR.
#[derive(Error, Debug)]
pub enum PatternDecodeError {
    #[error(transparent)]
    InvalidCBOR(#[from] hardy_cbor::decode::Error),
    #[error("Unexpected scheme number: {0}")]
    UnexpectedSchemeNumber(u64),
    #[error("Encountered indefinite or empty array while trying to parse IPN range.")]
    IndefiniteOrEmptyArray,
    #[error("u32 overflow while trying to parse IPN range.")]
    RangeDecodeOverflow,
    #[error("Value is out of range while trying to parse IPN range.")]
    ValueOutOfRange,
}

impl hardy_cbor::encode::ToCbor for EidPattern {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        match &self.0 {
            Repr::Any => encoder.emit(&true),
            Repr::Set(n) => {
                // Count first: the array length must be known before emitting.
                let l = n.iter().filter(|i| i.is_encodable()).count();
                encoder.emit_array(Some(l), |arr| {
                    for eid in n {
                        arr.emit(eid);
                    }
                });
            }
        }
    }
}

impl hardy_cbor::decode::FromCbor for EidPattern {
    type Error = PatternDecodeError;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        hardy_cbor::decode::parse_value(data, |v, s, t| match v {
            hardy_cbor::decode::Value::True => Ok((EidPattern(Repr::Any), s)),
            hardy_cbor::decode::Value::Array(arr) => {
                // TODO: Add test for checking this case.
                if arr.at_end()? {
                    return Err(PatternDecodeError::IndefiniteOrEmptyArray);
                }
                let mut parsed_patterns: Vec<EidPatternItem> = Vec::from([]);
                while !arr.at_end()? {
                    let single_eid: EidPatternItem = arr.parse()?;
                    parsed_patterns.push(single_eid);
                }
                Ok((EidPattern(Repr::Set(parsed_patterns.into_boxed_slice())), s))
            }
            _ => Err(PatternDecodeError::InvalidCBOR(
                hardy_cbor::decode::Error::IncorrectType("True, Array", v.item_type(t)),
            )),
        })
        .map(|((value, shortest), len)| (value, shortest, len))
    }
}

impl EidPatternItem {
    // False for for dtn items where the encoding has not been specified.
    fn is_encodable(&self) -> bool {
        match self {
            #[cfg(feature = "dtn-pat-item")]
            Self::DtnPatternItem(d) => matches!(d, DtnPatternItem::Any),
            _ => true,
        }
    }
}

impl hardy_cbor::encode::ToCbor for EidPatternItem {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        match self {
            EidPatternItem::AnyNumericScheme(n) => {
                encoder.emit_array(Some(2), |arr| {
                    // CBOR null value.
                    arr.emit(&Raw(&[0xF6u8]));
                    arr.emit(&n);
                });
            }
            EidPatternItem::AnyTextScheme(s) => {
                encoder.emit_array(Some(2), |arr| {
                    // CBOR null value.
                    arr.emit(&Raw(&[0xF6u8]));
                    arr.emit(&s);
                });
            }
            EidPatternItem::IpnPatternItem(ipi) => {
                encoder.emit_array(Some(2), |arr| {
                    arr.emit(&2);
                    arr.emit(&ipi);
                });
            }
            // dtn:** any-SSP item.
            #[cfg(feature = "dtn-pat-item")]
            EidPatternItem::DtnPatternItem(DtnPatternItem::Any) => {
                encoder.emit_array(Some(2), |arr| {
                    // CBOR null value.
                    arr.emit(&Raw(&[0xF6u8]));
                    //arr.emit(&"dtn".to_string());
                    arr.emit(&1u64);
                });
            }
            // NOTE: Other patterns are ignored and not encoded.
            // The encoding for DTN-Scheme has not been specified yet.
            #[cfg(feature = "dtn-pat-item")]
            EidPatternItem::DtnPatternItem(_) => {}
        }
    }
}

impl hardy_cbor::decode::FromCbor for EidPatternItem {
    type Error = PatternDecodeError;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        hardy_cbor::decode::parse_array(data, |arr, s, _| {
            let mut shortest = s;
            let (scheme_id, hs): (Option<u64>, bool) = arr.parse_value(|v, hs, t| match v {
                hardy_cbor::decode::Value::Null => Ok((None, hs)),
                hardy_cbor::decode::Value::UnsignedInteger(u) => Ok((Some(u), hs)),
                _ => Err(PatternDecodeError::InvalidCBOR(
                    hardy_cbor::decode::Error::IncorrectType(
                        "Null, Unsigned Integer",
                        v.item_type(t),
                    ),
                )),
            })?;
            shortest &= hs;

            let item = match scheme_id {
                Some(2) => EidPatternItem::IpnPatternItem(arr.parse()?),
                Some(n) => return Err(PatternDecodeError::UnexpectedSchemeNumber(n)),
                None => {
                    let (item, is) = arr.parse_value(|v, is, t| match v {
                        hardy_cbor::decode::Value::UnsignedInteger(u) => {
                            Ok((EidPatternItem::AnyNumericScheme(u), is))
                        }
                        hardy_cbor::decode::Value::Text(txt) => {
                            Ok((EidPatternItem::AnyTextScheme(txt.to_string()), is))
                        }
                        _ => Err(PatternDecodeError::InvalidCBOR(
                            hardy_cbor::decode::Error::IncorrectType(
                                "Unsigned Integer, Text",
                                v.item_type(t),
                            ),
                        )),
                    })?;
                    shortest &= is;
                    item
                }
            };
            Ok((item, shortest))
        })
        .map(|((value, shortest), len)| (value, shortest, len))
    }
}

impl hardy_cbor::encode::ToCbor for IpnPatternItem {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit_array(Some(3), |arr| {
            arr.emit(&self.allocator_id);
            arr.emit(&self.node_number);
            arr.emit(&self.service_number);
        });
    }
}

impl hardy_cbor::decode::FromCbor for IpnPatternItem {
    type Error = PatternDecodeError;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        hardy_cbor::decode::parse_array(data, |arr, s, _| {
            Ok((
                IpnPatternItem {
                    allocator_id: arr.parse()?,
                    node_number: arr.parse()?,
                    service_number: arr.parse()?,
                },
                s,
            ))
        })
        .map(|((value, shortest), len)| (value, shortest, len))
    }
}

impl hardy_cbor::encode::ToCbor for IpnPattern {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        match self {
            Self::Wildcard => {
                encoder.emit(&true);
            }
            Self::Single(uint) => {
                encoder.emit(&uint);
            }
            Self::Range(intervals) => {
                // NOTE: Closure, converts interval into a range tuple.
                let bounds = |i: &IpnInterval| match i {
                    IpnInterval::Number(x) => (*x, *x),
                    IpnInterval::Range(r) => (*r.start(), *r.end()),
                };

                // NOTE: Encoded ranges layout: [start, width, gap, width, gap, width, ...]
                let mut encoded_values: Vec<u32> = Vec::with_capacity(2 * intervals.len());
                let mut prev_end: Option<u32> = None;

                for (start, end) in intervals.iter().map(bounds) {
                    encoded_values.push(match prev_end {
                        // first interval: absolute start
                        None => start,
                        // width of the excluded range x+1..= start-1
                        Some(x) => start - x - 2,
                    });
                    // width of the included stretch
                    encoded_values.push(end - start);
                    prev_end = Some(end);
                }

                // NOTE: If the last included interval reaches the end of the domain, in canonical
                // form the interval is encoded as open. Closing value is omitted.
                if prev_end == Some(u32::MAX) {
                    encoded_values.pop();
                }

                encoder.emit_array(Some(encoded_values.len()), |arr| {
                    for v in &encoded_values {
                        arr.emit(v);
                    }
                });
            }
        }
    }
}

impl hardy_cbor::decode::FromCbor for IpnPattern {
    type Error = PatternDecodeError;

    fn from_cbor(data: &[u8]) -> Result<(IpnPattern, bool, usize), Self::Error> {
        hardy_cbor::decode::parse_value(data, |v, s, t| match v {
            hardy_cbor::decode::Value::True => Ok((IpnPattern::Wildcard, s)),
            hardy_cbor::decode::Value::UnsignedInteger(uint) => {
                // TODO: Add test to check if it works.
                Ok((
                    IpnPattern::Single(
                        u32::try_from(uint).map_err(|_| PatternDecodeError::ValueOutOfRange)?,
                    ),
                    s,
                ))
            }
            hardy_cbor::decode::Value::Array(arr) => {
                let arr_len = arr
                    .count()
                    .ok_or(PatternDecodeError::IndefiniteOrEmptyArray)?;
                if arr_len == 0 {
                    return Err(PatternDecodeError::IndefiniteOrEmptyArray);
                }
                if arr_len == 1 {
                    let first_v: u32 = arr.parse()?;
                    return Ok((
                        IpnPattern::Range(Vec::from([IpnInterval::Range(first_v..=u32::MAX)])),
                        s,
                    ));
                }
                if arr_len == 2 {
                    let first_v: u32 = arr.parse()?;
                    let second_v: u32 = arr.parse()?;
                    // TODO: Add tests checking it works.
                    return Ok((
                        canonicalize_ipn_range(Vec::from([first_v
                            ..=first_v
                                .checked_add(second_v)
                                .ok_or(PatternDecodeError::RangeDecodeOverflow)?])),
                        s,
                    ));
                }
                // NOTE: Decoding each interval depends on the offset and previously decoded interval.
                // The code could be cosmetically refined and simplified.
                // arr_len > 2
                let mut parsed_ranges: Vec<RangeInclusive<u32>> = Vec::from([]);

                let first_v: u32 = arr.parse()?;
                let second_v: u32 = arr.parse()?;
                let mut shift: u32;

                if second_v == 0 {
                    parsed_ranges.push(first_v..=first_v);
                    shift = first_v;
                } else {
                    // TODO: Add tests for range decode overflow.
                    parsed_ranges.push(
                        first_v
                            ..=first_v
                                .checked_add(second_v)
                                .ok_or(PatternDecodeError::RangeDecodeOverflow)?,
                    );
                    shift = first_v
                        .checked_add(second_v)
                        .ok_or(PatternDecodeError::RangeDecodeOverflow)?;
                }

                while !arr.at_end()? {
                    let first_v: u32 = arr.parse()?;
                    if arr.at_end()? {
                        parsed_ranges.push(
                            first_v
                                .checked_add(shift + 2)
                                .ok_or(PatternDecodeError::RangeDecodeOverflow)?
                                ..=u32::MAX,
                        );

                        break;
                    }
                    let second_v: u32 = arr.parse()?;

                    if second_v == 0 {
                        let x = first_v
                            .checked_add(shift + 2)
                            .ok_or(PatternDecodeError::RangeDecodeOverflow)?;
                        parsed_ranges.push(x..=x);

                        shift = shift
                            .checked_add(first_v + 2)
                            .ok_or(PatternDecodeError::RangeDecodeOverflow)?;
                    } else {
                        parsed_ranges.push(
                            first_v
                                .checked_add(2 + shift)
                                .ok_or(PatternDecodeError::RangeDecodeOverflow)?
                                ..=first_v
                                    .checked_add(2 + shift + second_v)
                                    .ok_or(PatternDecodeError::RangeDecodeOverflow)?,
                        );

                        shift = shift
                            .checked_add(first_v + 2 + second_v)
                            .ok_or(PatternDecodeError::RangeDecodeOverflow)?;
                    }
                }
                Ok((canonicalize_ipn_range(parsed_ranges), s))
            }
            _ => Err(PatternDecodeError::InvalidCBOR(
                hardy_cbor::decode::Error::IncorrectType(
                    "True, UnsignedInteger, Array",
                    v.item_type(t),
                ),
            )),
        })
        .map(|((value, shortest), len)| (value, shortest, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ranges_encoding() {
        let ipn_range_1 = IpnPattern::Range(Vec::from([IpnInterval::Range(0..=1)]));
        let ipn_range_2 = IpnPattern::Range(Vec::from([IpnInterval::Range(0..=4294967295)]));
        let ipn_range_3 = IpnPattern::Range(Vec::from([IpnInterval::Range(7..=4294967295)]));
        let ipn_range_4 = IpnPattern::Range(Vec::from([
            IpnInterval::Range(8..=9),
            IpnInterval::Number(11),
            IpnInterval::Range(23..=25),
        ]));
        let ipn_range_5 = IpnPattern::Range(Vec::from([
            IpnInterval::Number(1),
            IpnInterval::Range(7..=9),
            IpnInterval::Number(15),
        ]));
        let ipn_range_6 = IpnPattern::Range(Vec::from([
            IpnInterval::Number(1),
            IpnInterval::Range(7..=9),
            IpnInterval::Range(15..=4294967295),
        ]));
        let ipn_range_7 = IpnPattern::Range(Vec::from([
            IpnInterval::Number(1),
            IpnInterval::Range(7..=9),
            IpnInterval::Range(15..=19),
        ]));
        let ipn_range_8 = IpnPattern::Range(Vec::from([
            IpnInterval::Range(1..=2),
            IpnInterval::Range(7..=9),
            IpnInterval::Number(15),
        ]));
        let ipn_range_9 = IpnPattern::Range(Vec::from([
            IpnInterval::Range(1..=2),
            IpnInterval::Range(7..=9),
            IpnInterval::Range(15..=4294967295),
        ]));
        let ipn_range_10 = IpnPattern::Range(Vec::from([
            IpnInterval::Range(1..=2),
            IpnInterval::Range(7..=9),
            IpnInterval::Range(15..=19),
        ]));
        let ipn_range_11 = IpnPattern::Range(Vec::from([
            IpnInterval::Range(0..=10),
            IpnInterval::Range(20..=40),
        ]));

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_1);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x82, 0x00, 0x01]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_1, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_2);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x81, 0x00]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_2, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_3);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x81, 0x07]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_3, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_4);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x08, 0x01, 0x00, 0x00, 0x0A, 0x02]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_4, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_5);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x01, 0x00, 0x04, 0x02, 0x04, 0x00]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_5, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_6);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x85, 0x01, 0x00, 0x04, 0x02, 0x04]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_6, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_7);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x01, 0x00, 0x04, 0x02, 0x04, 0x04]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_7, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_8);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x01, 0x01, 0x03, 0x02, 0x04, 0x00]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_8, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_9);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x85, 0x01, 0x01, 0x03, 0x02, 0x04]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_9, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_10);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x01, 0x01, 0x03, 0x02, 0x04, 0x04]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_10, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_11);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x84, 0x00, 0x0A, 0x08, 0x14]);
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPattern>(&serialized)
            .expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_11, parsed_ipn);
    }

    #[test]
    fn test_ipn_pattern_roundtrip() {
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Wildcard,
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Wildcard,
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Wildcard,
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Wildcard,
            node_number: IpnPattern::Wildcard,
            service_number: IpnPattern::Wildcard,
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            node_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            service_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Wildcard,
            node_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);

        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(0),
            node_number: IpnPattern::Single(0),
            service_number: IpnPattern::Single(0),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(4294967295),
            node_number: IpnPattern::Single(4294967295),
            service_number: IpnPattern::Single(0),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Single(4294967295),
            // service_number: IpnPattern::Single(18446744073709551615),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn = hardy_cbor::decode::parse::<IpnPatternItem>(&serialized)
            .expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
    }

    #[test]
    fn test_eid_pattern_roundtrip() {
        let eid_pattern: EidPattern = "ipn:[5].[5-9].[5+]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[1,5].[1-2,5-9].[1,5-9]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[1-2,5].[1,5,9].[1-2,5-9,12+]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:1.[1,5+].[1-2,5+]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[0,2].[0-1,3-4].[0-5,10]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[0,2,4,6,8,10,12,14,16,18,20].2.2".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:1.2.3|ipn:4.5.6".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:1.2.3|ipn:4.5.6|ipn:7.8.9".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:1.2.[1-5]|ipn:*.*.*|ipn:7.8.9".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[1,5-9].[0,3+].[2-4,10,20+]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);
    }

    // #[test]
    fn _test_any_ssp_roundtrip() {
        let eid_pattern: EidPattern = "dtn:**".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern = hardy_cbor::decode::parse::<EidPattern>(&serialized)
            .expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);
    }
}
