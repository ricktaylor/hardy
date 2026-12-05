use super::*;

use alloc::{boxed::Box, string::ToString};

use hardy_cbor::decode::Untagged;
use percent_encoding::percent_decode_str;
use winnow::{
    ModalResult, Parser,
    ascii::dec_uint,
    combinator::{alt, opt, preceded, terminated},
    stream::AsChar,
    token::take_while,
};

use crate::error::{CaptureFieldErr, HasInvalidField};

fn parse_ipn_parts(input: &mut &str) -> ModalResult<Eid> {
    (
        dec_uint,
        preceded(".", dec_uint),
        opt(preceded(".", dec_uint)),
    )
        .try_map(|(a, b, c)| match (a, b, c) {
            (0, 0, Some(0)) | (0, 0, None) => Ok(Eid::Null),
            (0, 0, Some(service_number)) | (0, service_number, None) => {
                Err(Error::IpnInvalidServiceNumber(service_number as u64))
            }
            (0, u32::MAX, Some(service_number)) | (u32::MAX, service_number, None) => {
                Ok(Eid::LocalNode(service_number))
            }
            (allocator_id, node_number, Some(service_number)) => Ok(Eid::Ipn {
                fqnn: IpnNodeId {
                    allocator_id,
                    node_number,
                },
                service_number,
            }),
            (node_number, service_number, None) => Ok(Eid::Ipn {
                fqnn: IpnNodeId {
                    allocator_id: 0,
                    node_number,
                },
                service_number,
            }),
        })
        .parse_next(input)
}

fn parse_local_node(input: &mut &str) -> ModalResult<Eid> {
    preceded("!.", dec_uint)
        .map(Eid::LocalNode)
        .parse_next(input)
}

fn parse_ipn(input: &mut &str) -> ModalResult<Eid> {
    (alt((parse_local_node, parse_ipn_parts))).parse_next(input)
}

fn parse_regname(input: &mut &str) -> ModalResult<DtnNodeId> {
    take_while(0.., |c: char| {
        c.is_alphanum()
            || matches!(
                c,
                '-' | '.'
                    | '_'
                    | '~'
                    | '!'
                    | '$'
                    | '&'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | '+'
                    | ','
                    | ';'
                    | '='
                    | '%'
            )
    })
    .try_map(|v| {
        percent_decode_str(v).decode_utf8().map(|s| DtnNodeId {
            node_name: s.into_owned().into(),
        })
    })
    .parse_next(input)
}

fn parse_dtn_service_name(input: &mut &str) -> ModalResult<Box<str>> {
    take_while(0.., '\x21'..='\x7e')
        .map(Box::from)
        .parse_next(input)
}

impl DtnNodeId {
    pub fn is_valid_service_name(mut service_name: &str) -> bool {
        parse_dtn_service_name(&mut service_name).is_ok()
    }
}

fn parse_dtn_parts(input: &mut &str) -> ModalResult<Eid> {
    (terminated(parse_regname, "/"), parse_dtn_service_name)
        .map(|(node_name, service_name)| Eid::Dtn {
            node_name,
            service_name,
        })
        .parse_next(input)
}

fn parse_dtn(input: &mut &str) -> ModalResult<Eid> {
    alt(("none".map(|_| Eid::Null), preceded("//", parse_dtn_parts))).parse_next(input)
}

pub fn parse_eid(input: &mut &str) -> ModalResult<Eid> {
    alt((preceded("dtn:", parse_dtn), preceded("ipn:", parse_ipn))).parse_next(input)
}

impl core::str::FromStr for NodeId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Eid::from_str(s)?.try_into()
    }
}

impl core::str::FromStr for Eid {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.strip_prefix("unknown(") {
            Some(rest) => parse_unknown(rest),
            None => parse_eid
                .parse(s)
                .map_err(|e| Error::ParseError(e.to_string())),
        }
    }
}

/// Schemes 1 and 2 are refused: `dtn` and `ipn` have their own text form.
fn parse_unknown(rest: &str) -> Result<Eid, Error> {
    let malformed = || Error::ParseError(format!("not an unknown-scheme EID: unknown({rest}"));
    let (scheme, hex) = rest.split_once("):h'").ok_or_else(malformed)?;
    let hex = hex.strip_suffix('\'').ok_or_else(malformed)?;
    if scheme.is_empty() || !scheme.bytes().all(|b| b.is_ascii_digit()) {
        return Err(malformed());
    }
    let scheme = scheme.parse().map_err(|_| malformed())?;
    match scheme {
        0 => return Err(Error::UnsupportedScheme(0)),
        1 | 2 => return Err(Error::KnownSchemeAsUnknown(scheme)),
        _ => {}
    }
    Ok(Eid::Unknown {
        scheme,
        ssp: UnknownSsp::new(decode_hex(hex).ok_or(Error::InvalidSspHex)?)?,
    })
}

fn decode_hex(hex: &str) -> Option<Box<[u8]>> {
    let (pairs, odd) = hex.as_bytes().as_chunks::<2>();
    if !odd.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[high, low]| Some((hex_digit(high)? << 4) | hex_digit(low)?))
        .collect()
}

fn hex_digit(digit: u8) -> Option<u8> {
    char::from(digit).to_digit(16).map(|d| d as u8)
}

impl TryFrom<&str> for NodeId {
    type Error = Error;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl TryFrom<&str> for Eid {
    type Error = Error;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl TryFrom<Cow<'_, str>> for NodeId {
    type Error = Error;

    fn try_from(value: Cow<'_, str>) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl TryFrom<Cow<'_, str>> for Eid {
    type Error = Error;

    fn try_from(value: Cow<'_, str>) -> Result<Self, Self::Error> {
        value.parse()
    }
}

/// The returned flag is `canonical` and the form's own: a 3-element array with
/// `allocator_id` 0 is valid but not RFC 9758 §6.1.2's recommended form, so it
/// reads as not canonical and is rewritten.
fn ipn_from_cbor(
    value: &mut hardy_cbor::decode::Array,
    canonical: bool,
) -> Result<(Eid, bool), Error> {
    let (Untagged(a), s1): (Untagged<u64>, bool) = value.parse()?;
    if !s1 {
        return Err(Error::NotCanonical);
    }
    let (Untagged(b), s2): (Untagged<u64>, bool) = value.parse()?;
    if !s2 {
        return Err(Error::NotCanonical);
    }
    let c: Option<u64> =
        if let Some((Untagged(c), s3, _)) = value.try_parse::<(Untagged<u64>, bool, usize)>()? {
            if !s3 {
                return Err(Error::NotCanonical);
            }
            Some(c)
        } else {
            None
        };

    const U32_MAX: u64 = u32::MAX as u64;

    match (a, b, c) {
        (0, 0, Some(0)) | (0, 0, None) => Ok((Eid::Null, canonical)),
        (0, 0, Some(_)) | (0, _, None) => Ok((Eid::Null, false)),
        (a, _, Some(_)) if a > U32_MAX => Err(Error::IpnInvalidAllocatorId(a)),
        (_, n, Some(_)) if n > U32_MAX => Err(Error::IpnInvalidNodeNumber(n)),
        (_, _, Some(s)) | (_, s, None) if s > U32_MAX => Err(Error::IpnInvalidServiceNumber(s)),
        (0, U32_MAX, Some(s)) | (U32_MAX, s, None) => Ok((Eid::LocalNode(s as u32), canonical)),
        // RFC 9758 §6.1.2 recommends the 2-element form here.
        (0, n, Some(s)) => Ok((
            Eid::Ipn {
                fqnn: IpnNodeId {
                    allocator_id: 0,
                    node_number: n as u32,
                },
                service_number: s as u32,
            },
            false,
        )),
        (a, n, Some(s)) => Ok((
            Eid::Ipn {
                fqnn: IpnNodeId {
                    allocator_id: a as u32,
                    node_number: n as u32,
                },
                service_number: s as u32,
            },
            canonical,
        )),
        (n, s, None) if n <= U32_MAX => Ok((
            Eid::Ipn {
                fqnn: IpnNodeId {
                    allocator_id: 0,
                    node_number: n as u32,
                },
                service_number: s as u32,
            },
            canonical,
        )),
        (fqnn, s, None) => Ok((
            Eid::LegacyIpn {
                fqnn: IpnNodeId {
                    allocator_id: (fqnn >> 32) as u32,
                    node_number: (fqnn & U32_MAX) as u32,
                },
                service_number: s as u32,
            },
            canonical,
        )),
    }
}

impl hardy_cbor::decode::FromCbor for Eid {
    type Error = error::Error;

    /// RFC 9171 §4.1 with its indefinite-length carve-out: a non-shortest head
    /// or scalar and any tag are `NotCanonical`.
    ///
    /// An indefinite-length array or text, a `dtn` null spelt `Text("none")`
    /// and a 3-element `ipn` with `allocator_id` 0 are accepted and reported as
    /// not shortest.
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        hardy_cbor::decode::parse_array(data, |a, s, tags| {
            if !s || !tags.is_empty() {
                return Err(Error::NotCanonical);
            }
            let canonical = a.is_definite();

            // `Error::from` first, so a refused tag is this domain's
            // `NotCanonical`.
            let (Untagged(scheme), s): (Untagged<u64>, bool) =
                a.parse()
                    .map_err(Error::from)
                    .map_field_err::<Error>("EID scheme")?;
            if !s {
                return Err(Error::invalid_field("EID scheme", Error::NotCanonical));
            }

            match scheme {
                0 => Err(Error::UnsupportedScheme(0)),
                1 => a
                    .parse_value(|value, s, tags| {
                        if !tags.is_empty() {
                            return Err(Error::NotCanonical);
                        }
                        match value {
                            hardy_cbor::decode::Value::UnsignedInteger(0) => {
                                if !s {
                                    return Err(Error::NotCanonical);
                                }
                                Ok((Eid::Null, canonical))
                            }
                            hardy_cbor::decode::Value::Text("none") => {
                                if !s {
                                    return Err(Error::NotCanonical);
                                }
                                // §4.2.5.1.1 mandates uint 0.
                                Ok((Eid::Null, false))
                            }
                            hardy_cbor::decode::Value::Text(text) => {
                                if !s {
                                    return Err(Error::NotCanonical);
                                }
                                parse_dtn
                                    .parse(text)
                                    .map(|e| (e, canonical))
                                    .map_err(|e| Error::ParseError(e.to_string()))
                            }
                            hardy_cbor::decode::Value::TextStream(parts) => {
                                let combined = parts.concat();
                                parse_dtn
                                    .parse(&combined)
                                    .map(|e| (e, false))
                                    .map_err(|e| Error::ParseError(e.to_string()))
                            }
                            value => Err(hardy_cbor::decode::Error::IncorrectType(
                                "Untagged Text String or Unsigned Integer 0",
                                value.item_type(tags),
                            )
                            .into()),
                        }
                    })
                    .map_field_err::<Error>("'dtn' scheme-specific part"),
                2 => match a.parse_value(|value, s, tags| match value {
                    hardy_cbor::decode::Value::Array(arr) => {
                        if !s || !tags.is_empty() {
                            return Err(Error::NotCanonical);
                        }
                        ipn_from_cbor(arr, canonical && arr.is_definite())
                    }
                    value => Err(hardy_cbor::decode::Error::IncorrectType(
                        "Untagged Array",
                        value.item_type(tags),
                    )
                    .into()),
                }) {
                    Err(Error::InvalidCBOR(e)) => {
                        Err(e).map_field_err::<Error>("'ipn' scheme-specific part")
                    }
                    r => r,
                },
                scheme => {
                    // The content cannot be validated, so the raw bytes are
                    // kept for the round trip.
                    let start = a.offset();
                    a.skip_value(16)?;
                    Ok((
                        Eid::Unknown {
                            scheme,
                            // Infallible: `skip_value` consumed exactly this
                            // extent.
                            ssp: UnknownSsp::new(data[start..a.offset()].into())?,
                        },
                        canonical,
                    ))
                }
            }
        })
        .map(|((v, s), len)| (v, s, len))
    }
}
