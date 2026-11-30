use core::{num::ParseIntError, time::Duration};

use chumsky::prelude::*;
use hardy_bpv7::{eid, status_report};
use hardy_eid_patterns::EidPattern;
use thiserror::Error;
use time::{OffsetDateTime, UtcOffset, error::Parse, format_description::well_known::Rfc3339};
use tracing::warn;

use super::Extra;
use crate::{
    cron::CronExpr,
    duration::{DurationError, parse_duration},
};

// Why a contact-plan field value was refused. Each message names the
// field, so the diagnostic says which value on the line is wrong; the
// cause is kept as the error's source.
#[derive(Debug, Error)]
pub enum ValueError {
    #[error("invalid EID pattern: {}", first_line(.0))]
    Pattern(#[source] hardy_eid_patterns::Error),

    #[error("invalid next-hop EID: {}", first_line(.0))]
    NextHop(#[source] eid::Error),

    #[error("invalid reason code: {0}")]
    ReasonCodeNumber(#[source] ParseIntError),

    #[error("invalid reason code: {0}")]
    ReasonCode(#[source] status_report::Error),

    #[error("invalid priority: {0}")]
    Priority(#[source] ParseIntError),

    #[error("invalid RFC 3339 timestamp: {0}")]
    Timestamp(#[source] Parse),

    #[error("invalid cron expression: {0}")]
    Cron(String),

    #[error("invalid duration: {0}")]
    Duration(#[source] DurationError),

    #[error("duration must be greater than zero")]
    ZeroDuration,

    #[error("invalid bandwidth: {0}")]
    Bandwidth(#[source] BandwidthError),

    #[error("invalid delay: {0}")]
    Delay(#[source] DurationError),

    #[error("delay too large: {0}us exceeds u32 range")]
    DelayTooLarge(u128),
}

// The first line of an error's text. An EID parser's error renders its own
// caret under the token on the lines after; the diagnostic draws its own.
fn first_line(e: &impl ToString) -> String {
    let text = e.to_string();
    text.lines()
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_owned()
}

// Why a bandwidth value was refused.
#[derive(Debug, Error)]
pub enum BandwidthError {
    #[error("'{0}' is not a valid bandwidth")]
    Invalid(String),

    #[error("'{0}' overflows u64")]
    Overflow(String),
}

// Converts a parsed token into a field value. A token the conversion refuses
// still counts as parsed, so the parser keeps its place on the line and the
// refusal reaches the user with the field's own message; the value is then
// `None`, and the emitted error means the plan is refused.
pub fn validated<'a, P, T>(
    parser: P,
    convert: fn(&str) -> Result<T, ValueError>,
) -> impl Parser<'a, &'a str, Option<T>, Extra<'a>>
where
    P: Parser<'a, &'a str, &'a str, Extra<'a>>,
{
    parser.validate(move |token, extra, emitter| {
        convert(token)
            .map_err(|e| emitter.emit(Rich::custom(extra.span(), e.to_string())))
            .ok()
    })
}

pub fn pattern(token: &str) -> Result<EidPattern, ValueError> {
    token.parse().map_err(ValueError::Pattern)
}

pub fn next_hop(token: &str) -> Result<eid::Eid, ValueError> {
    token.parse().map_err(ValueError::NextHop)
}

pub fn reason_code(token: &str) -> Result<status_report::ReasonCode, ValueError> {
    let code: u64 = token.parse().map_err(ValueError::ReasonCodeNumber)?;
    code.try_into().map_err(ValueError::ReasonCode)
}

pub fn priority(token: &str) -> Result<u32, ValueError> {
    token.parse().map_err(ValueError::Priority)
}

// An RFC 3339 timestamp, converted to UTC (schedule evaluation uses UTC).
pub fn timestamp(token: &str) -> Result<OffsetDateTime, ValueError> {
    let dt = OffsetDateTime::parse(token, &Rfc3339).map_err(ValueError::Timestamp)?;
    if dt.offset() != UtcOffset::UTC {
        warn!("timestamp '{token}' is not UTC — converting to UTC (schedule evaluation uses UTC)");
    }
    Ok(dt.to_offset(UtcOffset::UTC))
}

pub fn cron(token: &str) -> Result<CronExpr, ValueError> {
    CronExpr::parse(token).map_err(ValueError::Cron)
}

pub fn duration(token: &str) -> Result<Duration, ValueError> {
    let d = parse_duration(token).map_err(ValueError::Duration)?;
    if d.is_zero() {
        return Err(ValueError::ZeroDuration);
    }
    Ok(d)
}

pub fn bandwidth(token: &str) -> Result<u64, ValueError> {
    parse_bandwidth(token).map_err(ValueError::Bandwidth)
}

// A one-way delay in microseconds.
pub fn delay(token: &str) -> Result<u32, ValueError> {
    let us = parse_duration(token)
        .map_err(ValueError::Delay)?
        .as_micros();
    u32::try_from(us).map_err(|_| ValueError::DelayTooLarge(us))
}

// The SI multiplier for each unit suffix, longest first so `KBPS` is tried
// before `K`.
const BANDWIDTH_UNITS: [(&str, u64); 9] = [
    ("TBPS", 1_000_000_000_000),
    ("GBPS", 1_000_000_000),
    ("MBPS", 1_000_000),
    ("KBPS", 1_000),
    ("BPS", 1),
    ("T", 1_000_000_000_000),
    ("G", 1_000_000_000),
    ("M", 1_000_000),
    ("K", 1_000),
];

// Parse a bandwidth value in bits per second, with an optional SI suffix.
//
// Accepts: `10G`, `256K`, `1M`, `9600` (bare = bps), and the same with `bps`
// (`256Kbps`). Suffixes are case-insensitive.
fn parse_bandwidth(s: &str) -> Result<u64, BandwidthError> {
    let upper = s.to_ascii_uppercase();
    let (number, multiplier) = BANDWIDTH_UNITS
        .iter()
        .find_map(|&(unit, multiplier)| Some((upper.strip_suffix(unit)?, multiplier)))
        .unwrap_or((upper.as_str(), 1));

    let n: u64 = number
        .parse()
        .map_err(|_| BandwidthError::Invalid(s.to_owned()))?;
    n.checked_mul(multiplier)
        .ok_or_else(|| BandwidthError::Overflow(s.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each refused value maps to the variant naming its field.
    #[test]
    fn refused_values_name_their_field() {
        assert!(matches!(
            pattern("not-a-pattern"),
            Err(ValueError::Pattern(_))
        ));
        assert!(matches!(
            next_hop("not-an-eid"),
            Err(ValueError::NextHop(_))
        ));
        assert!(matches!(reason_code("255"), Err(ValueError::ReasonCode(_))));
        assert!(matches!(
            priority("99999999999"),
            Err(ValueError::Priority(_))
        ));
        assert!(matches!(
            timestamp("yesterday"),
            Err(ValueError::Timestamp(_))
        ));
        assert!(matches!(cron("0 8 *"), Err(ValueError::Cron(_))));
        assert!(matches!(duration("1month"), Err(ValueError::Duration(_))));
        assert!(matches!(duration("0m"), Err(ValueError::ZeroDuration)));
        assert!(matches!(bandwidth("10X"), Err(ValueError::Bandwidth(_))));
        assert!(matches!(delay("30"), Err(ValueError::Delay(_))));
        assert!(matches!(
            delay("2h"),
            Err(ValueError::DelayTooLarge(7_200_000_000))
        ));
    }

    // A non-UTC timestamp is accepted and converted to UTC.
    #[test]
    fn timestamps_convert_to_utc() {
        let dt = timestamp("2026-03-27T10:00:00+02:00").unwrap();
        assert_eq!(dt, timestamp("2026-03-27T08:00:00Z").unwrap());
        assert_eq!(dt.offset(), UtcOffset::UTC);
    }
}
