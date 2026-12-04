use alloc::string::ToString;
use alloc::vec::Vec;

use core::ops::RangeInclusive;
use hardy_cbor::decode::{Error, FromCbor, Value, parse_array, parse_value};
use hardy_cbor::encode::{Encoder, Raw, ToCbor};
use thiserror::Error;

#[cfg(feature = "dtn-pat-item")]
use crate::DtnPatternItem;
use crate::{
    EidPattern, EidPatternItem, IpnPatternItem, Repr,
    ipn_pattern::{IpnInterval, IpnPattern, canonicalize_ipn_range},
};

// Implementation of CBOR serialization/parsing for EID patterns (currently only for IPN scheme).
// Follows the format from: https://datatracker.ietf.org/doc/html/draft-ietf-dtn-eid-pattern-11#section-2.4.4

/// Errors produced by parsing EID patterns from CBOR.
#[derive(Error, Debug)]
pub enum PatternDecodeError {
    #[error(transparent)]
    InvalidCBOR(#[from] Error),
    #[error("Unexpected scheme number: {0}")]
    UnexpectedSchemeNumber(u64),
    #[error("Encountered indefinite or empty array while trying to parse IPN range.")]
    IndefiniteOrEmptyArray,
    #[error("u32 overflow while trying to parse IPN range.")]
    RangeDecodeOverflow,
    #[error("Value is out of range while trying to parse IPN range.")]
    ValueOutOfRange,
}

pub type Result<T, E = PatternDecodeError> = core::result::Result<T, E>;

impl ToCbor for EidPattern {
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

impl FromCbor for EidPattern {
    type Error = PatternDecodeError;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        parse_value(data, |v, s, t| match v {
            Value::True => Ok((EidPattern(Repr::Any), s)),
            Value::Array(arr) => {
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
            _ => Err(PatternDecodeError::InvalidCBOR(Error::IncorrectType(
                "True, Array",
                v.item_type(t),
            ))),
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

impl ToCbor for EidPatternItem {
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

impl FromCbor for EidPatternItem {
    type Error = PatternDecodeError;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        parse_array(data, |arr, s, _| {
            if arr.at_end()? {
                return Err(PatternDecodeError::IndefiniteOrEmptyArray);
            }
            let mut shortest = s;
            // NOTE: There are two cases:
            // Any-SSP schemes start with [null, ..., ].
            // Scheme-specific items: [scheme_id, ..., ] for concretely defined schemes.
            let (scheme_id, hs): (Option<u64>, bool) = arr.parse_value(|v, hs, t| match v {
                Value::Null => Ok((None, hs)),
                Value::UnsignedInteger(u) => Ok((Some(u), hs)),
                _ => Err(PatternDecodeError::InvalidCBOR(Error::IncorrectType(
                    "Null, Unsigned Integer",
                    v.item_type(t),
                ))),
            })?;
            shortest &= hs;

            let item = match scheme_id {
                Some(2) => EidPatternItem::IpnPatternItem(arr.parse()?),
                Some(n) => return Err(PatternDecodeError::UnexpectedSchemeNumber(n)),
                None => {
                    let (item, is) = arr.parse_value(|v, is, t| match v {
                        Value::UnsignedInteger(u) => match u {
                            #[cfg(feature = "dtn-pat-item")]
                            1 => Ok((EidPatternItem::DtnPatternItem(DtnPatternItem::Any), is)),
                            2 => Ok((
                                EidPatternItem::IpnPatternItem(IpnPatternItem {
                                    allocator_id: IpnPattern::Wildcard,
                                    node_number: IpnPattern::Wildcard,
                                    service_number: IpnPattern::Wildcard,
                                }),
                                is,
                            )),
                            n => Ok((EidPatternItem::AnyNumericScheme(n), is)),
                        },
                        Value::Text(txt) => {
                            Ok((EidPatternItem::AnyTextScheme(txt.to_string()), is))
                        }
                        _ => Err(PatternDecodeError::InvalidCBOR(Error::IncorrectType(
                            "Unsigned Integer, Text",
                            v.item_type(t),
                        ))),
                    })?;

                    // NOTE: If the encoded Any-SSP item has multiple scheme ids or specifies
                    // different variants of same scheme, the first item is decoded
                    // and the rest are skipped.
                    arr.skip_to_end(32)?;
                    shortest &= is;
                    item
                }
            };
            Ok((item, shortest))
        })
        .map(|((value, shortest), len)| (value, shortest, len))
    }
}

impl ToCbor for IpnPatternItem {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit_array(Some(3), |arr| {
            arr.emit(&self.allocator_id);
            arr.emit(&self.node_number);
            arr.emit(&self.service_number);
        });
    }
}

impl FromCbor for IpnPatternItem {
    type Error = PatternDecodeError;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        parse_array(data, |arr, s, _| {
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

impl ToCbor for IpnPattern {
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

impl FromCbor for IpnPattern {
    type Error = PatternDecodeError;

    fn from_cbor(data: &[u8]) -> Result<(IpnPattern, bool, usize), Self::Error> {
        parse_value(data, |v, s, t| match v {
            Value::True => Ok((IpnPattern::Wildcard, s)),
            Value::UnsignedInteger(uint) => Ok((
                IpnPattern::Single(
                    u32::try_from(uint).map_err(|_| PatternDecodeError::ValueOutOfRange)?,
                ),
                s,
            )),
            Value::Array(arr) => {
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
                    let last_v = first_v
                        .checked_add(second_v)
                        .ok_or(PatternDecodeError::RangeDecodeOverflow)?;
                    let range = first_v..=last_v;
                    return Ok((canonicalize_ipn_range(Vec::from([range])), s));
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
                                .checked_add(2)
                                .and_then(|v| v.checked_add(shift))
                                .ok_or(PatternDecodeError::RangeDecodeOverflow)?
                                ..=u32::MAX,
                        );

                        break;
                    }
                    let second_v: u32 = arr.parse()?;

                    if second_v == 0 {
                        let x = first_v
                            .checked_add(2)
                            .and_then(|v| v.checked_add(shift))
                            .ok_or(PatternDecodeError::RangeDecodeOverflow)?;
                        parsed_ranges.push(x..=x);

                        shift = shift
                            .checked_add(2)
                            .and_then(|v| v.checked_add(first_v))
                            .ok_or(PatternDecodeError::RangeDecodeOverflow)?;
                    } else {
                        parsed_ranges.push(
                            first_v
                                .checked_add(2)
                                .and_then(|v| v.checked_add(shift))
                                .ok_or(PatternDecodeError::RangeDecodeOverflow)?
                                ..=first_v
                                    .checked_add(2)
                                    .and_then(|v| v.checked_add(shift))
                                    .and_then(|v| v.checked_add(second_v))
                                    .ok_or(PatternDecodeError::RangeDecodeOverflow)?,
                        );

                        shift = shift
                            .checked_add(2)
                            .and_then(|v| v.checked_add(first_v))
                            .and_then(|v| v.checked_add(second_v))
                            .ok_or(PatternDecodeError::RangeDecodeOverflow)?;
                    }
                }
                Ok((canonicalize_ipn_range(parsed_ranges), s))
            }
            _ => Err(PatternDecodeError::InvalidCBOR(Error::IncorrectType(
                "True, UnsignedInteger, Array",
                v.item_type(t),
            ))),
        })
        .map(|((value, shortest), len)| (value, shortest, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hardy_cbor::decode::parse;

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
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_1, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_2);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x81, 0x00]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_2, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_3);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x81, 0x07]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_3, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_4);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x08, 0x01, 0x00, 0x00, 0x0A, 0x02]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_4, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_5);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x01, 0x00, 0x04, 0x02, 0x04, 0x00]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_5, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_6);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x85, 0x01, 0x00, 0x04, 0x02, 0x04]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_6, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_7);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x01, 0x00, 0x04, 0x02, 0x04, 0x04]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_7, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_8);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x01, 0x01, 0x03, 0x02, 0x04, 0x00]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_8, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_9);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x85, 0x01, 0x01, 0x03, 0x02, 0x04]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_9, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_10);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x86, 0x01, 0x01, 0x03, 0x02, 0x04, 0x04]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
        assert_eq!(ipn_range_10, parsed_ipn);

        let mut encoder = Encoder::new();
        encoder.emit(&ipn_range_11);
        let serialized = encoder.build();
        assert_eq!(serialized, [0x84, 0x00, 0x0A, 0x08, 0x14]);
        let parsed_ipn = parse::<IpnPattern>(&serialized).expect("Failed while parsing IpnRange");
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
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Wildcard,
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Wildcard,
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Wildcard,
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Wildcard,
            node_number: IpnPattern::Wildcard,
            service_number: IpnPattern::Wildcard,
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            node_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            service_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Wildcard,
            node_number: IpnPattern::Range(Vec::from([IpnInterval::Range(1..=5)])),
            service_number: IpnPattern::Single(3),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);

        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(0),
            node_number: IpnPattern::Single(0),
            service_number: IpnPattern::Single(0),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(4294967295),
            node_number: IpnPattern::Single(4294967295),
            service_number: IpnPattern::Single(0),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
        let ipn_item = IpnPatternItem {
            allocator_id: IpnPattern::Single(1),
            node_number: IpnPattern::Single(2),
            service_number: IpnPattern::Single(4294967295),
            // NOTE: The specification specifies Service Number, with domain 0 to 2^64-1 inclusive.
            // service_number: IpnPattern::Single(18446744073709551615),
        };
        let mut encoder = Encoder::new();
        encoder.emit(&ipn_item);
        let serialized = encoder.build();
        let parsed_ipn =
            parse::<IpnPatternItem>(&serialized).expect("Failed while parsing IpnItem");
        assert_eq!(parsed_ipn, ipn_item);
    }

    #[test]
    fn test_eid_pattern_roundtrip() {
        let eid_pattern: EidPattern = "ipn:[5].[5-9].[5+]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[1,5].[1-2,5-9].[1,5-9]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[1-2,5].[1,5,9].[1-2,5-9,12+]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:1.[1,5+].[1-2,5+]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[0,2].[0-1,3-4].[0-5,10]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[0,2,4,6,8,10,12,14,16,18,20].2.2".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:1.2.3|ipn:4.5.6".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:1.2.3|ipn:4.5.6|ipn:7.8.9".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:1.2.[1-5]|ipn:*.*.*|ipn:7.8.9".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);

        let eid_pattern: EidPattern = "ipn:[1,5-9].[0,3+].[2-4,10,20+]".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);
    }

    #[test]
    fn test_any_ssp_roundtrip() {
        let eid_pattern: EidPattern = "dtn:**".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&eid_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, eid_pattern);
    }

    // NOTE: Uses work-around at line 185 for skipping to the end of the array.
    #[test]
    fn test_decode_any_ssp_multiple_ids() {
        let serialized = [0x81, 0x83, 0xF6, 0x02, 0x63, b'i', b'p', b'n'];
        assert_eq!(
            parse::<EidPattern>(&serialized).unwrap(),
            "ipn:**".parse().unwrap()
        );
    }

    // EidPatternItem variants.

    #[test]
    fn test_any_scheme_roundtrip() {
        let any_pattern = EidPattern(Repr::Any);
        let mut encoder = Encoder::new();
        encoder.emit(&any_pattern);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, any_pattern);
    }

    #[test]
    fn test_any_numeric_scheme_roundtrip() {
        let any_numeric_scheme =
            EidPattern(Repr::Set(Box::new([EidPatternItem::AnyNumericScheme(
                65536,
            )])));
        let mut encoder = Encoder::new();
        encoder.emit(&any_numeric_scheme);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, any_numeric_scheme);
    }

    #[test]
    fn test_any_text_scheme_roundtrip() {
        let any_text_scheme = EidPattern(Repr::Set(Box::new([EidPatternItem::AnyTextScheme(
            "example-scheme".to_string(),
        )])));
        let mut encoder = Encoder::new();
        encoder.emit(&any_text_scheme);
        let serialized = encoder.build();
        let parsed_pattern =
            parse::<EidPattern>(&serialized).expect("Failed while parsing EidPattern");
        assert_eq!(parsed_pattern, any_text_scheme);
    }

    #[test]
    fn test_any_ssp_ipn_normalizes() {
        // [null, 2] must decode to the same value as "ipn:**".
        let serialized = [0x81, 0x82, 0xF6, 0x02];
        let parsed = parse::<EidPattern>(&serialized).unwrap();
        let expected: EidPattern = "ipn:**".parse().unwrap();
        assert_eq!(parsed, expected);
    }

    #[test]
    fn test_any_ssp_dtn_roundtrip() {
        // Must work with and without dtn-pat-item.
        let any_dtn_scheme: EidPattern = "dtn:**".parse().unwrap();
        let mut encoder = Encoder::new();
        encoder.emit(&any_dtn_scheme);
        let serialized = encoder.build();
        #[cfg(feature = "dtn-pat-item")]
        assert_eq!(serialized, [0x81, 0x82, 0xF6, 0x01]);
        #[cfg(not(feature = "dtn-pat-item"))]
        assert_eq!(serialized, [0x81, 0x82, 0xF6, 0x63, b'd', b't', b'n']);
    }

    // Decoding errors.

    #[test]
    fn test_decode_unexpected_scheme_number() {
        let serialized = [0x81, 0x82, 0x05, 0x01];
        let res = parse::<EidPattern>(&serialized);
        assert!(matches!(
            res,
            Err(PatternDecodeError::UnexpectedSchemeNumber(5))
        ));
    }

    #[test]
    fn test_decode_ipn_field_overflow() {
        // [2, [4294967296, 0, 0]]: allocator one above u32::MAX.
        let serialized = [
            0x81, 0x82, 0x02, 0x83, 0x1B, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        let res = parse::<EidPattern>(&serialized);
        assert!(matches!(res, Err(PatternDecodeError::ValueOutOfRange)));
    }

    // TODO: Adjust after Match None pattern is implemented accodring to the specification.
    #[test]
    fn test_decode_empty_array() {
        // []: an array with no elements.
        let err = parse::<EidPattern>(&[0x80]).unwrap_err();
        assert!(
            matches!(err, PatternDecodeError::IndefiniteOrEmptyArray),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn test_decode_empty_item_array() {
        // [[]]: an element array with no elements.
        let err = parse::<EidPattern>(&[0x81, 0x80]).unwrap_err();
        assert!(
            matches!(err, PatternDecodeError::IndefiniteOrEmptyArray),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn test_decode_empty_range_array() {
        // [[2, [1, 2, []]]]: a range with no least value.
        let err = parse::<EidPattern>(&[0x81, 0x82, 0x02, 0x83, 0x01, 0x02, 0x80]).unwrap_err();
        assert!(
            matches!(err, PatternDecodeError::IndefiniteOrEmptyArray),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn test_decode_allocator_above_u32() {
        // [[2, [4294967296, 0, 0]]]
        let bytes = [
            0x81, 0x82, 0x02, 0x83, 0x1B, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        let err = parse::<EidPattern>(&bytes).unwrap_err();
        assert!(
            matches!(err, PatternDecodeError::ValueOutOfRange),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn test_decode_node_above_u32() {
        // [[2, [0, 4294967296, 0]]]
        let bytes = [
            0x81, 0x82, 0x02, 0x83, 0x00, 0x1B, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        let err = parse::<EidPattern>(&bytes).unwrap_err();
        assert!(
            matches!(err, PatternDecodeError::ValueOutOfRange),
            "unexpected error: {err:?}"
        );
    }

    // Decoding to canonical form.

    #[test]
    fn test_decode_single_value_range_is_single() {
        // [[2, [1, 2, [10, 0]]]] must equal "ipn:1.2.10" (Single(10))
        let parsed =
            parse::<EidPattern>(&[0x81, 0x82, 0x02, 0x83, 0x01, 0x02, 0x82, 0x0A, 0x00]).unwrap();
        let expected: EidPattern = "ipn:1.2.10".parse().unwrap();
        assert_eq!(parsed, expected);
    }

    // Overflowing ranges.
    #[test]
    fn test_decode_range_end_overflows() {
        // [[2, [1, [u32::MAX, 1], 2]]]: start + width = 4294967296, which exceeds u32::MAX
        let bytes = [
            0x81, 0x82, 0x02, 0x83, 0x01, 0x82, 0x1A, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x02,
        ];
        let err = parse::<EidPattern>(&bytes).unwrap_err();
        assert!(
            matches!(err, PatternDecodeError::RangeDecodeOverflow),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn test_decode_next_interval_start_overflows() {
        // [[2, [1, [0, u32::MAX, 0, 0], 2]]]: the first interval is 0..=u32::MAX,
        // so the excluded stretch after it would start at u32::MAX + 1.
        let bytes = [
            0x81, 0x82, 0x02, 0x83, 0x01, 0x84, 0x00, 0x1A, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00,
            0x02,
        ];
        let err = parse::<EidPattern>(&bytes).unwrap_err();
        println!("{:?}", err);
        assert!(
            matches!(err, PatternDecodeError::RangeDecodeOverflow),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn test_decode_range_ending_exactly_at_u32_max_is_ok() {
        // [[2, [1, [u32::MAX - 1, 1], 2]]]: ends exactly at u32::MAX must not overflow.
        let bytes = [
            0x81, 0x82, 0x02, 0x83, 0x01, 0x82, 0x1A, 0xFF, 0xFF, 0xFF, 0xFE, 0x01, 0x02,
        ];
        assert!(parse::<EidPattern>(&bytes).is_ok());
    }
}
