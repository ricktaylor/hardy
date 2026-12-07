use core::{fmt::Display, num::ParseIntError, time::Duration};

use hardy_bpv7::{
    eid::{self, Eid},
    status_report::{self, ReasonCode},
};
use hardy_eid_patterns::EidPattern;
use thiserror::Error;
use time::{OffsetDateTime, UtcOffset, error::Parse, format_description::well_known::Rfc3339};

use crate::{
    cron::CronExpr,
    duration::{DurationError, parse_duration},
};

/// The reason a contact-plan field value was refused.
///
/// Each message names the field, so the diagnostic says which value on the
/// line is wrong. Some messages quote the token, which can be any length, so
/// the diagnostic cuts every message to a fixed number of characters.
#[derive(Debug, Error)]
pub enum ValueError {
    /// The EID pattern does not parse.
    #[error("invalid EID pattern: {}", first_line(.0))]
    Pattern(#[source] hardy_eid_patterns::Error),

    /// The next hop is not an EID.
    #[error("invalid next-hop EID: {}", first_line(.0))]
    NextHop(#[source] eid::Error),

    /// The reason code is not a number.
    #[error("invalid reason code: {0}")]
    ReasonCodeNumber(#[source] ParseIntError),

    /// The number is not a status report reason code.
    #[error("invalid reason code: {0}")]
    ReasonCode(#[source] status_report::Error),

    /// The priority is not a `u32`.
    #[error("invalid priority: {0}")]
    Priority(#[source] ParseIntError),

    /// The timestamp is not RFC 3339.
    #[error("invalid RFC 3339 timestamp: {0}")]
    Timestamp(#[source] Parse),

    /// The timestamp in UTC is past the last year `time` represents.
    #[error("invalid RFC 3339 timestamp: past year 9999 in UTC")]
    TimestampOutOfRange,

    /// The cron expression does not parse.
    #[error("invalid cron expression: {0}")]
    Cron(String),

    /// The duration does not parse.
    #[error("invalid duration: {0}")]
    Duration(#[source] DurationError),

    /// The duration is zero.
    #[error("duration must be greater than zero")]
    DurationZero,

    /// The bandwidth does not parse.
    #[error("invalid bandwidth: {0}")]
    Bandwidth(#[source] BandwidthError),

    /// The delay does not parse as a duration.
    #[error("invalid delay: {0}")]
    Delay(#[source] DurationError),

    /// The delay in microseconds does not fit a `u32`.
    #[error("delay too large: {0}us exceeds u32 range")]
    DelayTooLarge(u128),
}

/// Returns the first line of an error's text.
///
/// An EID parser's error renders its own caret under the token on the lines
/// after the first, and the diagnostic draws its own.
fn first_line(e: &impl Display) -> String {
    let text = e.to_string();
    text.lines()
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_owned()
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum BandwidthError {
    /// The value is not a number with an optional SI suffix.
    #[error("not a number with an optional SI suffix")]
    Invalid,

    /// The value in bits per second does not fit a `u64`.
    #[error("overflows u64")]
    Overflow,
}

pub fn pattern(token: &str) -> Result<EidPattern, ValueError> {
    token.parse().map_err(ValueError::Pattern)
}

pub fn next_hop(token: &str) -> Result<Eid, ValueError> {
    token.parse().map_err(ValueError::NextHop)
}

pub fn reason_code(token: &str) -> Result<ReasonCode, ValueError> {
    let code: u64 = token.parse().map_err(ValueError::ReasonCodeNumber)?;
    code.try_into().map_err(ValueError::ReasonCode)
}

pub fn priority(token: &str) -> Result<u32, ValueError> {
    token.parse().map_err(ValueError::Priority)
}

/// Parses an RFC 3339 timestamp and converts it to UTC: schedule evaluation
/// uses UTC, and the conversion keeps the instant.
pub fn timestamp(token: &str) -> Result<OffsetDateTime, ValueError> {
    OffsetDateTime::parse(token, &Rfc3339)
        .map_err(ValueError::Timestamp)?
        .checked_to_offset(UtcOffset::UTC)
        .ok_or(ValueError::TimestampOutOfRange)
}

pub fn cron(token: &str) -> Result<CronExpr, ValueError> {
    CronExpr::parse(token).map_err(ValueError::Cron)
}

pub fn duration(token: &str) -> Result<Duration, ValueError> {
    let d = parse_duration(token).map_err(ValueError::Duration)?;
    if d.is_zero() {
        return Err(ValueError::DurationZero);
    }
    Ok(d)
}

pub fn bandwidth(token: &str) -> Result<u64, ValueError> {
    parse_bandwidth(token).map_err(ValueError::Bandwidth)
}

/// Parses a one-way delay, in microseconds.
pub fn delay(token: &str) -> Result<u32, ValueError> {
    let us = parse_duration(token)
        .map_err(ValueError::Delay)?
        .as_micros();
    u32::try_from(us).map_err(|_| ValueError::DelayTooLarge(us))
}

/// The SI multiplier for each unit suffix, each prefixed `bps` unit before
/// `BPS`, which would match `256KBPS` and leave `256K`.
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

/// Parses a bandwidth in bits per second, with an optional SI suffix in any
/// case, with or without `bps`: `10G`, `256Kbps`, `9600`.
fn parse_bandwidth(s: &str) -> Result<u64, BandwidthError> {
    let upper = s.to_ascii_uppercase();
    let (number, multiplier) = BANDWIDTH_UNITS
        .iter()
        .find_map(|&(unit, multiplier)| Some((upper.strip_suffix(unit)?, multiplier)))
        .unwrap_or((upper.as_str(), 1));

    let n: u64 = number.parse().map_err(|_| BandwidthError::Invalid)?;
    n.checked_mul(multiplier).ok_or(BandwidthError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(matches!(
            timestamp("9999-12-31T23:00:00-05:00"),
            Err(ValueError::TimestampOutOfRange)
        ));
        assert!(matches!(cron("0 8 *"), Err(ValueError::Cron(_))));
        assert!(matches!(duration("1month"), Err(ValueError::Duration(_))));
        assert!(matches!(duration("0m"), Err(ValueError::DurationZero)));
        assert!(matches!(bandwidth("10X"), Err(ValueError::Bandwidth(_))));
        assert!(matches!(delay("30"), Err(ValueError::Delay(_))));
        assert!(matches!(
            delay("2h"),
            Err(ValueError::DelayTooLarge(7_200_000_000))
        ));
    }

    #[test]
    fn each_message_as_text() {
        let cases = [
            (
                pattern("notapattern").unwrap_err(),
                "invalid EID pattern: Parse error: notapattern",
            ),
            (
                next_hop("notaneid").unwrap_err(),
                "invalid next-hop EID: Parse error: notaneid",
            ),
            (
                reason_code("99999999999999999999").unwrap_err(),
                "invalid reason code: number too large to fit in target type",
            ),
            (
                reason_code("255").unwrap_err(),
                "invalid reason code: Reserved Status Report Reason Code (255)",
            ),
            (
                priority("99999999999").unwrap_err(),
                "invalid priority: number too large to fit in target type",
            ),
            (
                timestamp("yesterday").unwrap_err(),
                "invalid RFC 3339 timestamp: the 'year' component could not be parsed",
            ),
            (
                timestamp("9999-12-31T23:00:00-05:00").unwrap_err(),
                "invalid RFC 3339 timestamp: past year 9999 in UTC",
            ),
            (
                cron("0 8 *").unwrap_err(),
                "invalid cron expression: expected 5 or 6 fields (or @shortcut), got 3",
            ),
            (
                duration("1month").unwrap_err(),
                "invalid duration: months and years have no fixed length; use a unit from nanoseconds to weeks (e.g. `500ms`, `90m`, `4h30m`, `2d`)",
            ),
            (
                duration("0m").unwrap_err(),
                "duration must be greater than zero",
            ),
            (
                bandwidth("10X").unwrap_err(),
                "invalid bandwidth: not a number with an optional SI suffix",
            ),
            (
                bandwidth("18446744073709551615K").unwrap_err(),
                "invalid bandwidth: overflows u64",
            ),
            (
                delay("1month").unwrap_err(),
                "invalid delay: months and years have no fixed length; use a unit from nanoseconds to weeks (e.g. `500ms`, `90m`, `4h30m`, `2d`)",
            ),
            (
                delay("2h").unwrap_err(),
                "delay too large: 7200000000us exceeds u32 range",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn timestamps_convert_to_utc() {
        let dt = timestamp("2026-03-27T10:00:00+02:00").unwrap();
        assert_eq!(dt, timestamp("2026-03-27T08:00:00Z").unwrap());
        assert_eq!(dt.offset(), UtcOffset::UTC);
    }

    #[test]
    fn a_bandwidth_error_does_not_repeat_the_token() {
        assert_eq!(parse_bandwidth("10X"), Err(BandwidthError::Invalid));
        assert_eq!(
            parse_bandwidth("18446744073709551615K"),
            Err(BandwidthError::Overflow)
        );
    }
}
