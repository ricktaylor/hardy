use std::{
    fmt::{self, Debug, Formatter},
    time::Duration,
};

use chumsky::prelude::*;
use hardy_bpa::routing::RouteAction;
use hardy_eid_patterns::EidPattern;
use time::OffsetDateTime;

use self::value::ValueError;
use crate::{
    contacts::{Contact, Schedule, ScheduleFields},
    cron::CronExpr,
};

mod value;

type Span = SimpleSpan<usize>;
type Extra<'a> = extra::Err<Rich<'a, char, Span>>;

#[derive(Clone, Copy)]
struct AnyCase(&'static str);

/// Prints the keyword itself rather than the wrapper: chumsky shows an
/// expected keyword through `Debug`.
impl Debug for AnyCase {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl PartialEq<&str> for AnyCase {
    fn eq(&self, other: &&str) -> bool {
        self.0.eq_ignore_ascii_case(other)
    }
}

/// Matches a whole keyword, so `dropx` is not `drop` followed by `x`.
fn keyword<'a>(word: &'static str) -> impl Parser<'a, &'a str, (), Extra<'a>> {
    text::ascii::keyword(AnyCase(word)).ignored()
}

/// Converts a parsed token into a field value.
///
/// A token the conversion refuses still counts as parsed: the error is
/// emitted at the token with the field's own message, and the rest of the
/// line is still parsed. The value is then `None`, and the emitted error
/// refuses the plan. Every `None` field value below means this.
fn converted<'a, P, T>(
    parser: P,
    convert: impl Fn(&str) -> Result<T, ValueError>,
) -> impl Parser<'a, &'a str, Option<T>, Extra<'a>>
where
    P: Parser<'a, &'a str, &'a str, Extra<'a>>,
{
    parser.validate(move |token, extra, emitter| {
        convert(token)
            .inspect_err(|e| emitter.emit(Rich::custom(extra.span(), e.to_string())))
            .ok()
    })
}

fn non_ws_token<'a>() -> impl Parser<'a, &'a str, &'a str, Extra<'a>> {
    any()
        .filter(|c: &char| !c.is_whitespace())
        .repeated()
        .at_least(1)
        .to_slice()
}

fn pattern<'a>() -> impl Parser<'a, &'a str, Option<EidPattern>, Extra<'a>> {
    converted(non_ws_token(), value::pattern).labelled("EID pattern")
}

/// Parses a drop action.
///
/// `Drop(None)` is a drop with no reason given, not a refused one.
fn drop_action<'a>() -> impl Parser<'a, &'a str, Option<RouteAction>, Extra<'a>> {
    keyword("drop")
        .ignore_then(
            text::inline_whitespace()
                .at_least(1)
                .ignore_then(converted(text::int(10), value::reason_code))
                .or_not(),
        )
        .map(|reason| match reason {
            None => Some(RouteAction::Drop(None)),
            Some(code) => code.map(|code| RouteAction::Drop(Some(code))),
        })
        .labelled("drop action")
}

fn via_action<'a>() -> impl Parser<'a, &'a str, Option<RouteAction>, Extra<'a>> {
    keyword("via")
        .then(text::inline_whitespace().at_least(1))
        .ignore_then(converted(non_ws_token(), value::next_hop).labelled("next-hop EID"))
        .map(|eid| eid.map(RouteAction::Via))
        .labelled("via action")
}

fn action<'a>() -> impl Parser<'a, &'a str, Option<RouteAction>, Extra<'a>> {
    choice((drop_action(), via_action())).labelled("action")
}

/// Parses a keyword-value field.
///
/// Its keyword is the field's one spelling: matched here, and naming the
/// field in a diagnostic.
fn named_field<'a, T>(
    name: &'static str,
    value: impl Parser<'a, &'a str, Option<T>, Extra<'a>>,
    field: impl Fn(Option<T>) -> Field,
) -> impl Parser<'a, &'a str, (&'static str, Field), Extra<'a>> {
    keyword(name)
        .then(text::inline_whitespace().at_least(1))
        .ignore_then(value)
        .map(move |value| (name, field(value)))
        .labelled(name)
}

fn rfc3339_timestamp<'a>() -> impl Parser<'a, &'a str, Option<OffsetDateTime>, Extra<'a>> {
    converted(non_ws_token(), value::timestamp).labelled("RFC 3339 timestamp")
}

/// Parses a double-quoted string on one line.
///
/// The string stops at any line terminator `text::newline()` accepts, so an
/// unclosed quote is reported on its own line.
fn quoted_string<'a>() -> impl Parser<'a, &'a str, &'a str, Extra<'a>> {
    just('"')
        .ignore_then(
            any()
                .filter(|&c: &char| c != '"' && !is_line_terminator(c))
                .repeated()
                .to_slice(),
        )
        .then_ignore(just('"'))
        .labelled("quoted string")
}

#[derive(Default)]
enum Slot<T> {
    #[default]
    Absent,
    Refused,
    Set(T),
}

impl<T> Slot<T> {
    fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    fn is_refused(&self) -> bool {
        matches!(self, Self::Refused)
    }

    fn into_value(self) -> Option<T> {
        match self {
            Self::Set(value) => Some(value),
            Self::Absent | Self::Refused => None,
        }
    }

    /// Fills the slot and returns `true` if it was filled already.
    fn fill(&mut self, value: Option<T>) -> bool {
        let repeat = !self.is_absent();
        *self = value.map_or(Self::Refused, Self::Set);
        repeat
    }
}

#[derive(Default)]
struct ScheduleSlots {
    start: Slot<OffsetDateTime>,
    end: Slot<OffsetDateTime>,
    cron: Slot<CronExpr>,
    duration: Slot<Duration>,
    until: Slot<OffsetDateTime>,
}

impl ScheduleSlots {
    /// Returns the schedule fields, or `None` when a value was refused.
    ///
    /// The refused value is already reported, and the schedule rules would
    /// only report its field as missing.
    fn into_fields(self) -> Option<ScheduleFields> {
        if self.start.is_refused()
            || self.end.is_refused()
            || self.cron.is_refused()
            || self.duration.is_refused()
            || self.until.is_refused()
        {
            return None;
        }
        Some(ScheduleFields {
            start: self.start.into_value(),
            end: self.end.into_value(),
            cron: self.cron.into_value(),
            duration: self.duration.into_value(),
            until: self.until.into_value(),
        })
    }
}

#[derive(Default)]
struct ContactFields {
    priority: Slot<u32>,
    schedule: ScheduleSlots,
    bandwidth: Slot<u64>,
    delay: Slot<u32>,
}

enum Field {
    Priority(Option<u32>),
    Start(Option<OffsetDateTime>),
    End(Option<OffsetDateTime>),
    Cron(Option<CronExpr>),
    Duration(Option<Duration>),
    Until(Option<OffsetDateTime>),
    Bandwidth(Option<u64>),
    Delay(Option<u32>),
}

fn field<'a>() -> impl Parser<'a, &'a str, (&'static str, Field, Span), Extra<'a>> {
    choice((
        named_field(
            "priority",
            converted(text::int(10), value::priority).labelled("priority value"),
            Field::Priority,
        ),
        named_field("start", rfc3339_timestamp(), Field::Start),
        named_field("end", rfc3339_timestamp(), Field::End),
        named_field(
            "cron",
            converted(quoted_string(), value::cron).labelled("cron expression"),
            Field::Cron,
        ),
        named_field(
            "duration",
            converted(non_ws_token(), value::duration).labelled("duration"),
            Field::Duration,
        ),
        named_field("until", rfc3339_timestamp(), Field::Until),
        named_field(
            "bandwidth",
            converted(non_ws_token(), value::bandwidth).labelled("bandwidth value"),
            Field::Bandwidth,
        ),
        named_field(
            "delay",
            converted(non_ws_token(), value::delay).labelled("delay value"),
            Field::Delay,
        ),
    ))
    .map_with(|(name, field), extra| (name, field, extra.span()))
    .labelled("field")
}

impl ContactFields {
    /// Stores a field's value and returns whether the field was given
    /// already on this line.
    fn insert(&mut self, field: Field) -> bool {
        match field {
            Field::Priority(v) => self.priority.fill(v),
            Field::Start(v) => self.schedule.start.fill(v),
            Field::End(v) => self.schedule.end.fill(v),
            Field::Cron(v) => self.schedule.cron.fill(v),
            Field::Duration(v) => self.schedule.duration.fill(v),
            Field::Until(v) => self.schedule.until.fill(v),
            Field::Bandwidth(v) => self.bandwidth.fill(v),
            Field::Delay(v) => self.delay.fill(v),
        }
    }
}

fn contact_fields<'a>() -> impl Parser<'a, &'a str, ContactFields, Extra<'a>> {
    text::inline_whitespace()
        .at_least(1)
        .ignore_then(field())
        .repeated()
        .collect::<Vec<_>>()
        .validate(|fields, _, emitter| {
            let mut contact_fields = ContactFields::default();
            let mut duplicates = Vec::new();
            for (name, field, span) in fields {
                if contact_fields.insert(field) && !duplicates.contains(&name) {
                    duplicates.push(name);
                    emitter.emit(Rich::custom(span, format!("duplicate '{name}' field")));
                }
            }
            contact_fields
        })
}

fn contact<'a>() -> impl Parser<'a, &'a str, Option<Contact>, Extra<'a>> {
    pattern()
        .then(
            text::inline_whitespace()
                .at_least(1)
                .ignore_then(action())
                .labelled("action"),
        )
        .then(contact_fields())
        .validate(|((pattern, action), fields), extra, emitter| {
            let ContactFields {
                priority,
                schedule,
                bandwidth,
                delay,
            } = fields;
            let schedule = schedule.into_fields().and_then(|fields| {
                Schedule::try_from(fields)
                    .inspect_err(|e| emitter.emit(Rich::custom(extra.span(), e.to_string())))
                    .ok()
            });
            if priority.is_refused() || bandwidth.is_refused() || delay.is_refused() {
                return None;
            }
            Some(Contact {
                pattern: pattern?,
                action: action?,
                priority: priority.into_value(),
                schedule: schedule?,
                bandwidth_bps: bandwidth.into_value(),
                delay_us: delay.into_value(),
            })
        })
        .labelled("contact")
}

fn line<'a>() -> impl Parser<'a, &'a str, Option<Contact>, Extra<'a>> {
    text::inline_whitespace()
        .ignore_then(choice((
            just('#')
                .then(any().and_is(text::newline().not()).repeated())
                .ignored()
                .to(None),
            contact(),
            empty().to(None),
        )))
        .then_ignore(text::inline_whitespace())
}

fn contacts<'a>() -> impl Parser<'a, &'a str, Vec<Contact>, Extra<'a>> {
    line()
        .separated_by(text::newline())
        .allow_trailing()
        .collect::<Vec<_>>()
        .map(|v| v.into_iter().flatten().collect())
        .then_ignore(end())
}

/// The most diagnostics a plan reports before it counts the rest.
const MAX_DIAGNOSTICS: usize = 20;

/// The characters of the source line shown either side of the caret.
const CONTEXT_CHARS: usize = 60;

/// The most characters of a message a diagnostic shows: a message can quote
/// its token, and a token can be any length.
const MESSAGE_CHARS: usize = 200;

/// Returns `true` if `c` is a character `text::newline()` ends a line on.
fn is_line_terminator(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\x0B' | '\x0C' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Returns `true` if a diagnostic shows `c` escaped: printed as itself, a
/// control character or line terminator would break the diagnostic's lines.
fn is_escaped(c: char) -> bool {
    c.is_control() || is_line_terminator(c)
}

/// Returns `chars` with each character `is_escaped` selects escaped.
fn escaped(chars: impl Iterator<Item = char>) -> String {
    let mut text = String::new();
    for c in chars {
        if is_escaped(c) {
            text.extend(c.escape_debug());
        } else {
            text.push(c);
        }
    }
    text
}

/// Returns part of a source line as a diagnostic shows it, escaped.
///
/// A tab is a space, so the caret stays under its character.
fn shown(chars: impl Iterator<Item = char>) -> String {
    escaped(chars.map(|c| if c == '\t' { ' ' } else { c }))
}

/// Returns the byte offset each line of `input` starts at, splitting on the
/// same terminators as the grammar's `text::newline()`, CR LF counted once.
fn line_starts(input: &str) -> Vec<usize> {
    let mut starts = vec![0];
    let mut chars = input.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let end = match c {
            '\r' => match chars.next_if(|&(_, c)| c == '\n') {
                Some((j, _)) => j + 1,
                None => i + 1,
            },
            c if is_line_terminator(c) => i + c.len_utf8(),
            _ => continue,
        };
        starts.push(end);
    }
    starts
}

/// Returns `message` cut to `MESSAGE_CHARS`, with `...` after a cut.
fn cut_message(message: String) -> String {
    match message.char_indices().nth(MESSAGE_CHARS) {
        Some((end, _)) => format!("{}...", &message[..end]),
        None => message,
    }
}

fn format_error(input: &str, starts: &[usize], error: &Rich<'_, char, Span>) -> String {
    let offset = error.span().start;
    let line = starts.partition_point(|&start| start <= offset);
    let line_start = starts[line - 1];
    let line_end = starts
        .get(line)
        .map_or(input.len(), |&next| next)
        .max(line_start);
    let source_line = input[line_start..line_end].trim_end_matches(is_line_terminator);
    // An error on the line's terminator sits just past its last character.
    let column = (offset - line_start).min(source_line.len());

    let before: Vec<char> = source_line[..column].chars().collect();
    let skip = before.len().saturating_sub(CONTEXT_CHARS);
    let shown_before = shown(before[skip..].iter().copied());
    let shown_after = shown(source_line[column..].chars().take(CONTEXT_CHARS));
    let lead = if skip > 0 { "..." } else { "" };
    let caret = " ".repeat(lead.len() + shown_before.chars().count());

    let message = cut_message(escaped(error.to_string().chars()));
    format!("line {line}: {message}\n  {lead}{shown_before}{shown_after}\n  {caret}^")
}

/// Parses a contact plan.
///
/// On failure, returns the rendered diagnostics, at most `MAX_DIAGNOSTICS` of
/// them, and a count of any more.
pub fn parse_contacts(input: &str) -> Result<Vec<Contact>, Vec<String>> {
    contacts().parse(input).into_result().map_err(|errors| {
        let starts = line_starts(input);
        let mut diagnostics: Vec<String> = errors
            .iter()
            .take(MAX_DIAGNOSTICS)
            .map(|e| format_error(input, &starts, e))
            .collect();
        if errors.len() > MAX_DIAGNOSTICS {
            diagnostics.push(format!("... and {} more", errors.len() - MAX_DIAGNOSTICS));
        }
        diagnostics
    })
}

#[cfg(test)]
mod test {
    use super::*;

    fn parse_ok(input: &str) -> Vec<Contact> {
        parse_contacts(input).unwrap_or_else(|errors| {
            panic!("Should parse '{input}', got errors:\n{}", errors.join("\n"))
        })
    }

    fn parse_err(input: &str) {
        assert!(
            parse_contacts(input).is_err(),
            "Parsing '{input}' should have failed"
        );
    }

    // The single diagnostic for a one-line plan: its message, and the
    // column (from 1) the caret points at.
    fn only_error(input: &str) -> (String, usize) {
        let errors = parse_contacts(input).unwrap_err();
        assert_eq!(
            errors.len(),
            1,
            "expected one error for {input:?}, got {errors:#?}"
        );
        let (body, caret) = errors[0].rsplit_once('\n').unwrap();
        let (message, _source) = body.rsplit_once('\n').unwrap();
        let message = message.strip_prefix("line 1: ").unwrap().to_string();
        (message, caret.chars().count() - "  ".len())
    }

    // The column (from 1, in characters) where `needle` starts in `input`,
    // which must hold it once.
    fn column_of(input: &str, needle: &str) -> usize {
        assert_eq!(input.matches(needle).count(), 1, "{needle:?} in {input:?}");
        input[..input.find(needle).unwrap()].chars().count() + 1
    }

    #[test]
    fn simple_via() {
        let c = parse_ok("ipn:*.*.* via ipn:0.1.0");
        assert_eq!(c.len(), 1);
        assert!(matches!(c[0].action, RouteAction::Via(_)));
        assert_eq!(c[0].priority, None);
        assert_eq!(c[0].schedule, Schedule::Permanent);
    }

    #[test]
    fn simple_drop() {
        let c = parse_ok("ipn:99.*.* drop");
        assert_eq!(c.len(), 1);
        assert!(matches!(c[0].action, RouteAction::Drop(None)));
        assert_eq!(c[0].schedule, Schedule::Permanent);
    }

    #[test]
    fn drop_with_reason() {
        let c = parse_ok("ipn:99.*.* drop 3");
        assert_eq!(c.len(), 1);
        assert!(matches!(c[0].action, RouteAction::Drop(Some(_))));
    }

    #[test]
    fn via_with_priority() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 priority 10");
        assert_eq!(c.len(), 1);
        assert!(matches!(c[0].action, RouteAction::Via(_)));
        assert_eq!(c[0].priority, Some(10));
        assert_eq!(c[0].schedule, Schedule::Permanent);
    }

    #[test]
    fn reflect_not_supported() {
        parse_err("dtn://**/** reflect");
    }

    #[test]
    fn oneshot_start_end() {
        let c =
            parse_ok("ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z end 2026-03-27T09:30:00Z");
        assert_eq!(c.len(), 1);
        match &c[0].schedule {
            Schedule::OneShot { start, end } => {
                assert!(start.is_some());
                assert!(end.is_some());
            }
            _ => panic!("expected OneShot schedule"),
        }
    }

    #[test]
    fn oneshot_start_only() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z");
        assert_eq!(c.len(), 1);
        match &c[0].schedule {
            Schedule::OneShot { start, end } => {
                assert!(start.is_some());
                assert!(end.is_none());
            }
            _ => panic!("expected OneShot schedule"),
        }
    }

    #[test]
    fn oneshot_end_only() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 end 2026-03-27T09:30:00Z");
        assert_eq!(c.len(), 1);
        match &c[0].schedule {
            Schedule::OneShot { start, end } => {
                assert!(start.is_none());
                assert!(end.is_some());
            }
            _ => panic!("expected OneShot schedule"),
        }
    }

    #[test]
    fn oneshot_end_before_start() {
        let (message, _) = only_error(
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T09:30:00Z end 2026-03-27T08:00:00Z",
        );
        assert_eq!(message, "'end' must be after 'start'");
    }

    #[test]
    fn oneshot_end_equal_to_start() {
        let (message, _) = only_error(
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z end 2026-03-27T08:00:00Z",
        );
        assert_eq!(message, "'end' must be after 'start'");
    }

    #[test]
    fn oneshot_with_bps() {
        let c = parse_ok(
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z end 2026-03-27T09:30:00Z bandwidth 256K",
        );
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].bandwidth_bps, Some(256000));
    }

    #[test]
    fn recurring_cron_duration() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 90m");
        assert_eq!(c.len(), 1);
        match &c[0].schedule {
            Schedule::Recurring {
                cron,
                duration,
                until,
            } => {
                assert_eq!(cron.to_string(), "0 8 * * *");
                assert_eq!(*duration, Duration::from_secs(90 * 60));
                assert!(until.is_none());
            }
            _ => panic!("expected Recurring schedule"),
        }
    }

    #[test]
    fn recurring_with_until() {
        let c = parse_ok(
            "ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 90m until 2026-06-30T00:00:00Z",
        );
        assert_eq!(c.len(), 1);
        match &c[0].schedule {
            Schedule::Recurring { until, .. } => {
                assert!(until.is_some());
            }
            _ => panic!("expected Recurring schedule"),
        }
    }

    #[test]
    fn recurring_with_bps_and_priority() {
        let c = parse_ok(
            "ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 90m bandwidth 256K priority 10",
        );
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].bandwidth_bps, Some(256000));
        assert_eq!(c[0].priority, Some(10));
    }

    #[test]
    fn invalid_cron_expression() {
        parse_err("ipn:2.*.* via ipn:2.1.0 cron \"0 8 *\" duration 90m");
        parse_err("ipn:2.*.* via ipn:2.1.0 cron \"60 8 * * *\" duration 90m");
    }

    #[test]
    fn cron_without_duration() {
        let (message, _) = only_error("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\"");
        assert_eq!(message, "'cron' requires a 'duration' field");
    }

    #[test]
    fn duration_without_cron() {
        let (message, _) = only_error("ipn:2.*.* via ipn:2.1.0 duration 90m");
        assert_eq!(message, "'duration' requires a 'cron' field");
    }

    #[test]
    fn mixed_oneshot_and_recurring() {
        let (message, _) = only_error(
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z cron \"0 8 * * *\" duration 90m",
        );
        assert_eq!(
            message,
            "cannot mix one-shot (start/end) and recurring (cron/duration) fields"
        );
    }

    // With `start` or `end` beside it, `until` still names the rule it
    // breaks, not a mix of schedules.
    #[test]
    fn until_without_cron() {
        for input in [
            "ipn:2.*.* via ipn:2.1.0 until 2026-06-30T00:00:00Z",
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z until 2026-06-30T00:00:00Z",
            "ipn:2.*.* via ipn:2.1.0 end 2026-03-27T08:00:00Z until 2026-06-30T00:00:00Z",
        ] {
            let (message, _) = only_error(input);
            assert_eq!(message, "'until' requires a 'cron' field", "{input:?}");
        }
    }

    #[test]
    fn duration_minutes() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 90m");
        match &c[0].schedule {
            Schedule::Recurring { duration, .. } => {
                assert_eq!(*duration, Duration::from_secs(5400));
            }
            _ => panic!("expected Recurring"),
        }
    }

    #[test]
    fn duration_hours() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 2h");
        match &c[0].schedule {
            Schedule::Recurring { duration, .. } => {
                assert_eq!(*duration, Duration::from_secs(7200));
            }
            _ => panic!("expected Recurring"),
        }
    }

    #[test]
    fn duration_compound() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 4h30m");
        match &c[0].schedule {
            Schedule::Recurring { duration, .. } => {
                assert_eq!(*duration, Duration::from_secs(4 * 3600 + 30 * 60));
            }
            _ => panic!("expected Recurring"),
        }
    }

    #[test]
    fn duration_hms() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 1h15m30s");
        match &c[0].schedule {
            Schedule::Recurring { duration, .. } => {
                assert_eq!(*duration, Duration::from_secs(3600 + 15 * 60 + 30));
            }
            _ => panic!("expected Recurring"),
        }
    }

    #[test]
    fn duration_invalid_no_unit() {
        parse_err("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 90");
    }

    // A zero duration is reported once, at the value. No second diagnostic
    // says the cron has no duration.
    #[test]
    fn duration_zero() {
        let input = "ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 0m";
        let (message, column) = only_error(input);
        assert_eq!(message, ValueError::DurationZero.to_string());
        assert_eq!(column, column_of(input, "0m"));
    }

    #[test]
    fn bandwidth_bare_number() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 9600");
        assert_eq!(c[0].bandwidth_bps, Some(9600));
    }

    #[test]
    fn bandwidth_si_suffixes() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 256K");
        assert_eq!(c[0].bandwidth_bps, Some(256_000));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 1M");
        assert_eq!(c[0].bandwidth_bps, Some(1_000_000));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 10G");
        assert_eq!(c[0].bandwidth_bps, Some(10_000_000_000));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 1T");
        assert_eq!(c[0].bandwidth_bps, Some(1_000_000_000_000));
    }

    #[test]
    fn bandwidth_long_suffixes() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 256Kbps");
        assert_eq!(c[0].bandwidth_bps, Some(256_000));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 10Gbps");
        assert_eq!(c[0].bandwidth_bps, Some(10_000_000_000));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 100bps");
        assert_eq!(c[0].bandwidth_bps, Some(100));
    }

    #[test]
    fn bandwidth_case_insensitive() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 10g");
        assert_eq!(c[0].bandwidth_bps, Some(10_000_000_000));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 256kbps");
        assert_eq!(c[0].bandwidth_bps, Some(256_000));
    }

    #[test]
    fn delay_duration_units() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 delay 500ms");
        assert_eq!(c[0].delay_us, Some(500_000));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 delay 1s");
        assert_eq!(c[0].delay_us, Some(1_000_000));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 delay 250us");
        assert_eq!(c[0].delay_us, Some(250));
    }

    #[test]
    fn all_link_properties() {
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 256K delay 500ms priority 10");
        assert_eq!(c[0].bandwidth_bps, Some(256_000));
        assert_eq!(c[0].delay_us, Some(500_000));
        assert_eq!(c[0].priority, Some(10));
    }

    #[test]
    fn fields_any_order() {
        let c = parse_ok(
            "ipn:2.*.* via ipn:2.1.0 priority 10 start 2026-03-27T08:00:00Z end 2026-03-27T09:30:00Z",
        );
        assert_eq!(c[0].priority, Some(10));
        assert!(matches!(c[0].schedule, Schedule::OneShot { .. }));

        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 256K cron \"0 8 * * *\" duration 90m");
        assert_eq!(c[0].bandwidth_bps, Some(256000));
        assert!(matches!(c[0].schedule, Schedule::Recurring { .. }));
    }

    #[test]
    fn comments() {
        parse_ok("#");
        parse_ok("#\n");
        parse_ok("# This is a comment");
        parse_ok("# Single Mars relay pass");
    }

    #[test]
    fn blank_lines() {
        parse_ok("");
        parse_ok("\n");
        parse_ok("      ");
        parse_ok("      \n");
        parse_ok("   \n   \n   ");
    }

    #[test]
    fn multiple_contacts() {
        let c = parse_ok(
            "ipn:2.*.* via ipn:2.1.0 priority 10\nipn:3.*.* via ipn:3.1.0\nipn:99.*.* drop",
        );
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn mixed_with_comments_and_blanks() {
        let input = "\
# Mars relay
ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z end 2026-03-27T09:30:00Z bandwidth 256K

# Daily pass
ipn:4.*.* via ipn:4.1.0 cron \"*/93 * * * *\" duration 12m bandwidth 1M

# Permanent ground link
ipn:3.*.* via ipn:3.1.0 priority 10
";
        let c = parse_ok(input);
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn duplicate_priority() {
        let input = "ipn:2.*.* via ipn:2.1.0 priority 10 priority 20";
        let (message, column) = only_error(input);
        assert_eq!(message, "duplicate 'priority' field");
        assert_eq!(column, column_of(input, "priority 20"));
    }

    #[test]
    fn duplicate_start() {
        let input = "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z start 2026-03-27T09:00:00Z";
        let (message, column) = only_error(input);
        assert_eq!(message, "duplicate 'start' field");
        assert_eq!(column, column_of(input, "start 2026-03-27T09"));
    }

    #[test]
    fn duplicate_bandwidth_is_named_bandwidth() {
        let input = "ipn:2.*.* via ipn:2.1.0 bandwidth 1M bandwidth 2M";
        let (message, column) = only_error(input);
        assert_eq!(message, "duplicate 'bandwidth' field");
        assert_eq!(column, column_of(input, "bandwidth 2M"));
    }

    #[test]
    fn a_repeated_field_is_reported_once_whatever_its_values() {
        let input = "ipn:2.*.* via ipn:2.1.0 priority 10 priority 99999999999";
        let errors = parse_contacts(input).unwrap_err();
        let firsts: Vec<_> = errors.iter().map(|e| e.lines().next().unwrap()).collect();
        assert_eq!(
            firsts,
            [
                "line 1: invalid priority: number too large to fit in target type",
                "line 1: duplicate 'priority' field",
            ]
        );

        let input = "ipn:2.*.* via ipn:2.1.0 priority 99999999999 priority 10";
        let errors = parse_contacts(input).unwrap_err();
        let firsts: Vec<_> = errors.iter().map(|e| e.lines().next().unwrap()).collect();
        assert_eq!(
            firsts,
            [
                "line 1: invalid priority: number too large to fit in target type",
                "line 1: duplicate 'priority' field",
            ]
        );

        let (message, _) = only_error("ipn:2.*.* via ipn:2.1.0 priority 1 priority 2 priority 3");
        assert_eq!(message, "duplicate 'priority' field");
    }

    #[test]
    fn scheduled_drop() {
        let c = parse_ok("ipn:6.*.* drop cron \"0 2 * * 0\" duration 4h priority 0");
        assert_eq!(c.len(), 1);
        assert!(matches!(c[0].action, RouteAction::Drop(None)));
        assert_eq!(c[0].priority, Some(0));
        assert!(matches!(c[0].schedule, Schedule::Recurring { .. }));
    }

    #[test]
    fn drop_with_reason_and_schedule() {
        let c = parse_ok(
            "ipn:7.*.* drop 3 start 2026-04-01T00:00:00Z end 2026-04-02T00:00:00Z priority 0",
        );
        assert_eq!(c.len(), 1);
        assert!(matches!(c[0].action, RouteAction::Drop(Some(_))));
        assert!(matches!(c[0].schedule, Schedule::OneShot { .. }));
    }

    #[test]
    fn invalid_inputs() {
        parse_err("Broken");
        parse_err("ipn:*.*.* Broken");
        parse_err("ipn:*.*.* via Broken");
    }

    // The caret is on the value, not at the start of the line.
    #[test]
    fn refused_values_report_their_own_message() {
        let cases = [
            (
                "notapattern via ipn:2.1.0",
                "notapattern",
                value::pattern("notapattern").unwrap_err(),
            ),
            (
                "ipn:2.*.* via notaneid",
                "notaneid",
                value::next_hop("notaneid").unwrap_err(),
            ),
            (
                "ipn:2.*.* drop 255",
                "255",
                value::reason_code("255").unwrap_err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 priority 99999999999",
                "99999999999",
                value::priority("99999999999").unwrap_err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 start notatime",
                "notatime",
                value::timestamp("notatime").unwrap_err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 start 9999-12-31T23:00:00-05:00",
                "9999-12-31T23:00:00-05:00",
                value::timestamp("9999-12-31T23:00:00-05:00").unwrap_err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 cron \"bogus\" duration 1h",
                "\"bogus\"",
                value::cron("bogus").unwrap_err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 1month",
                "1month",
                value::duration("1month").unwrap_err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 bandwidth 10X",
                "10X",
                value::bandwidth("10X").unwrap_err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 delay 30",
                "30",
                value::delay("30").unwrap_err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 delay 2h",
                "2h",
                value::delay("2h").unwrap_err(),
            ),
        ];
        for (input, token, expected) in cases {
            let (message, column) = only_error(input);
            assert_eq!(message, expected.to_string(), "{input:?}");
            assert_eq!(column, column_of(input, token), "{input:?}");
        }
    }

    #[test]
    fn every_refused_value_is_reported() {
        let input = "ipn:2.*.* via ipn:2.1.0 bandwidth 10X delay 30\nipn:3.*.* drop 255";
        let errors = parse_contacts(input).unwrap_err();
        let firsts: Vec<_> = errors.iter().map(|e| e.lines().next().unwrap()).collect();
        assert_eq!(
            firsts,
            [
                format!("line 1: {}", value::bandwidth("10X").unwrap_err()),
                format!("line 1: {}", value::delay("30").unwrap_err()),
                format!("line 2: {}", value::reason_code("255").unwrap_err()),
            ]
        );
    }

    #[test]
    fn a_refused_link_value_does_not_hide_a_schedule_rule() {
        let input = "ipn:2.*.* via ipn:2.1.0 bandwidth 10X cron \"0 8 * * *\"";
        let errors = parse_contacts(input).unwrap_err();
        let firsts: Vec<_> = errors.iter().map(|e| e.lines().next().unwrap()).collect();
        assert_eq!(
            firsts,
            [
                "line 1: invalid bandwidth: not a number with an optional SI suffix",
                "line 1: 'cron' requires a 'duration' field",
            ]
        );
    }

    // Without the guard, the schedule rules would also report the refused
    // field as missing.
    #[test]
    fn a_refused_schedule_value_skips_the_schedule_rules() {
        for input in [
            "ipn:2.*.* via ipn:2.1.0 start notatime end 2026-03-27T09:30:00Z cron \"0 8 * * *\" duration 1h",
            "ipn:2.*.* via ipn:2.1.0 start notatime until 2026-06-30T00:00:00Z",
        ] {
            let (message, _) = only_error(input);
            assert_eq!(
                message, "invalid RFC 3339 timestamp: the 'year' component could not be parsed",
                "{input:?}"
            );
        }
    }

    #[test]
    fn a_value_the_grammar_refuses_is_named() {
        let (message, _) = only_error("ipn:2.*.* via ipn:2.1.0 priority x");
        assert_eq!(
            message,
            "found 'x' expected inline whitespace, or priority value"
        );
        let (message, _) = only_error("ipn:2.*.* via ipn:2.1.0 cron 0 8 * * * duration 1h");
        assert_eq!(
            message,
            "found '0' expected inline whitespace, or cron expression"
        );
    }

    #[test]
    fn a_refused_reason_code_refuses_the_action() {
        assert_eq!(drop_action().parse("drop 255").into_output(), Some(None));
        assert_eq!(
            drop_action().parse("drop").into_output(),
            Some(Some(RouteAction::Drop(None)))
        );
    }

    // The messages the user sees, as text: the table test above compares
    // each against the conversion's own error, so it would pass whatever
    // the messages said.
    #[test]
    fn field_messages_name_the_field() {
        let cases = [
            ("ipn:2.*.* drop 255", "invalid reason code: "),
            (
                "ipn:2.*.* via ipn:2.1.0 priority 99999999999",
                "invalid priority: ",
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 start notatime",
                "invalid RFC 3339 timestamp: ",
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 bandwidth 10X",
                "invalid bandwidth: not a number with an optional SI suffix",
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 delay 2h",
                "delay too large: 7200000000us exceeds u32 range",
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 0m",
                "duration must be greater than zero",
            ),
        ];
        for (input, expected) in cases {
            let (message, _) = only_error(input);
            assert!(message.starts_with(expected), "{input:?}: {message:?}");
        }
    }

    #[test]
    fn schedule_rules_are_reported() {
        let (message, _) = only_error("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\"");
        assert_eq!(message, "'cron' requires a 'duration' field");
        let (message, _) = only_error(
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T09:30:00Z end 2026-03-27T08:00:00Z",
        );
        assert_eq!(message, "'end' must be after 'start'");
    }

    #[test]
    fn error_messages_are_useful() {
        let input = "ipn:*.*.* Broken";
        let errors = parse_contacts(input).unwrap_err();

        assert!(
            errors[0].contains("line 1"),
            "Should include line number, got: {}",
            errors[0]
        );
        assert!(
            errors[0].contains("Broken"),
            "Should include source context, got: {}",
            errors[0]
        );
        assert!(
            errors[0].contains('^'),
            "Should include caret indicator, got: {}",
            errors[0]
        );
    }

    // Column 65,535 is as far as a format width reaches.
    #[test]
    fn an_error_far_along_a_long_line_is_reported() {
        let input = format!(
            "ipn:2.*.* via ipn:2.1.0{} bandwidth 10X",
            " ".repeat(70_000)
        );
        let errors = parse_contacts(&input).unwrap_err();
        assert_eq!(errors.len(), 1);
        let lines: Vec<_> = errors[0].lines().collect();
        assert_eq!(
            lines[0],
            "line 1: invalid bandwidth: not a number with an optional SI suffix"
        );
        let caret = lines[2].chars().count() - 1;
        assert_eq!(lines[1].chars().nth(caret), Some('1'));
        assert!(lines[1].len() < 200, "{}", lines[1].len());
    }

    #[test]
    fn the_caret_counts_characters() {
        let input = "ipn:2.*.* via ipn:2.1.0 bandwidth é10 delay 1X";
        let errors = parse_contacts(input).unwrap_err();
        let lines: Vec<_> = errors[1].lines().collect();
        let caret = lines[2].chars().count() - "  ".len();
        assert_eq!(caret, column_of(input, "1X"), "{errors:#?}");
    }

    // Lines end where the grammar ends them.
    #[test]
    fn a_cr_only_plan_reports_the_right_line() {
        let input = "ipn:1.*.* via ipn:2.1.0\ripn:3.*.* via ipn:3.1.0 bandwidth 10X\r";
        assert_eq!(
            parse_contacts(input).unwrap_err(),
            [concat!(
                "line 2: invalid bandwidth: not a number with an optional SI suffix\n",
                "  ipn:3.*.* via ipn:3.1.0 bandwidth 10X\n",
                "                                    ^",
            )]
        );
    }

    #[test]
    fn a_cr_lf_plan_counts_each_line_once() {
        let input = "ipn:1.*.* via ipn:1.1.0\r\nipn:2.*.* via ipn:2.1.0\r\nipn:3.*.* via ipn:3.1.0 bandwidth 10X\r\n";
        assert_eq!(
            parse_contacts(input).unwrap_err(),
            [concat!(
                "line 3: invalid bandwidth: not a number with an optional SI suffix\n",
                "  ipn:3.*.* via ipn:3.1.0 bandwidth 10X\n",
                "                                    ^",
            )]
        );
    }

    #[test]
    fn line_starts_splits_on_each_terminator() {
        for terminator in [
            "\n", "\r", "\r\n", "\x0B", "\x0C", "\u{85}", "\u{2028}", "\u{2029}",
        ] {
            let input = format!("a{terminator}b");
            assert_eq!(
                line_starts(&input),
                [0, 1 + terminator.len()],
                "{terminator:?}"
            );
        }
        assert_eq!(line_starts("a\n\rb"), [0, 2, 3]);
        assert_eq!(line_starts("a\r\r\nb"), [0, 2, 4]);
    }

    #[test]
    fn a_message_is_cut_after_200_characters() {
        assert_eq!(cut_message("x".repeat(200)), "x".repeat(200));
        assert_eq!(
            cut_message("x".repeat(201)),
            format!("{}...", "x".repeat(200))
        );
        assert_eq!(
            cut_message("é".repeat(201)),
            format!("{}...", "é".repeat(200))
        );
    }

    // Each of these messages quotes the token whole.
    #[test]
    fn a_long_token_is_not_repeated_whole() {
        let junk = "x".repeat(5_000);
        for input in [
            format!("ipn:2.*.* via ipn:2.1.0 cron \"@{junk}\" duration 1h"),
            format!("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 1h{junk}"),
            format!("ipn:2.*.* via ipn:2.1.0 delay 1h{junk}"),
        ] {
            let errors = parse_contacts(&input).unwrap_err();
            let first = errors[0].lines().next().unwrap();
            assert_eq!(first.chars().count(), "line 1: ".len() + 200 + 3, "{first}");
            assert!(first.ends_with("xxx..."), "{first}");
        }
    }

    #[test]
    fn diagnostics_are_capped() {
        let line = "ipn:2.*.* via ipn:2.1.0 bandwidth 10X\n";
        let errors = parse_contacts(&line.repeat(20)).unwrap_err();
        assert_eq!(errors.len(), 20);
        assert!(errors[19].starts_with("line 20: "), "{}", errors[19]);

        let errors = parse_contacts(&line.repeat(21)).unwrap_err();
        assert_eq!(errors.len(), 21);
        assert_eq!(errors[20], "... and 1 more");
    }

    #[test]
    fn multiline_error_shows_correct_line() {
        let input = "ipn:*.*.* via ipn:0.1.0\nBroken line here\nipn:2.*.* drop";
        let errors = parse_contacts(input).unwrap_err();

        assert!(
            errors[0].contains("line 2"),
            "Should point to line 2, got: {}",
            errors[0]
        );
        assert!(
            errors[0].contains("Broken line here"),
            "Should show the offending line, got: {}",
            errors[0]
        );
    }

    #[test]
    fn a_keyword_is_matched_whole() {
        let (message, column) = only_error("ipn:1.*.* dropped");
        assert_eq!(
            column,
            column_of("ipn:1.*.* dropped", "dropped"),
            "{message}"
        );
        assert_eq!(
            drop_action().parse("DROP").into_output(),
            Some(Some(RouteAction::Drop(None)))
        );
    }

    #[test]
    fn an_eid_diagnostic_has_one_caret() {
        let errors = parse_contacts("notapattern via ipn:2.1.0").unwrap_err();
        assert_eq!(errors[0].matches('^').count(), 1, "{}", errors[0]);
        assert_eq!(errors[0].lines().count(), 3, "{}", errors[0]);
    }

    // Every keyword in the grammar is labelled. This test checks that an
    // unlabelled keyword's error still names the keyword.
    #[test]
    fn an_unlabelled_keyword_error_names_the_keyword() {
        let errors = keyword("drop")
            .then_ignore(end())
            .parse("xyz")
            .into_errors();
        assert_eq!(errors[0].to_string(), "found end of input expected 'drop'");
    }

    #[test]
    fn a_quoted_string_ends_at_any_line_terminator() {
        let input = "ipn:2.*.* via ipn:2.1.0 cron \"0 8\r* * *\" duration 1h";
        assert_eq!(
            parse_contacts(input).unwrap_err(),
            [concat!(
                "line 1: found '\\r' expected something else, or '\"'\n",
                "  ipn:2.*.* via ipn:2.1.0 cron \"0 8\n",
                "                                   ^",
            )]
        );
    }

    #[test]
    fn a_line_terminator_in_a_message_is_escaped() {
        assert_eq!(
            parse_contacts("ipn:1.*.* via\nipn:2.*.* drop").unwrap_err(),
            [concat!(
                "line 1: found '\\n' expected something else, or inline whitespace\n",
                "  ipn:1.*.* via\n",
                "               ^",
            )]
        );
        let input = "ipn:2.*.* via ipn:2.1.0 cron \"0 8\u{2028}* * *\" duration 1h";
        let errors = parse_contacts(input).unwrap_err();
        assert_eq!(
            errors[0].lines().next().unwrap(),
            "line 1: found '\\u{2028}' expected something else, or '\"'"
        );
    }

    // The EID parser's message quotes the token, ESC included.
    #[test]
    fn a_control_character_is_shown_escaped() {
        let input = "ipn:2.*.* via ipn:2.1.0\u{1b} bandwidth 10X";
        let errors = parse_contacts(input).unwrap_err();
        assert_eq!(
            errors[0],
            concat!(
                "line 1: invalid next-hop EID: Parse error: ipn:2.1.0\\u{1b}\n",
                "  ipn:2.*.* via ipn:2.1.0\\u{1b} bandwidth 10X\n",
                "                ^",
            )
        );
        let lines: Vec<_> = errors[1].lines().collect();
        let caret = lines[2].chars().count() - 1;
        assert_eq!(lines[1].chars().nth(caret), Some('1'), "{}", errors[1]);
    }

    #[test]
    fn a_tab_is_shown_as_a_space() {
        let input = "ipn:2.*.*\tvia ipn:2.1.0\tbandwidth 10X";
        assert_eq!(
            parse_contacts(input).unwrap_err(),
            [concat!(
                "line 1: invalid bandwidth: not a number with an optional SI suffix\n",
                "  ipn:2.*.* via ipn:2.1.0 bandwidth 10X\n",
                "                                    ^",
            )]
        );
    }

    #[test]
    fn a_diagnostic_renders_as_three_lines() {
        let input = "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z end 2026-03-27T09:30:00Z bandwidth 10X priority 1";
        assert_eq!(
            parse_contacts(input).unwrap_err(),
            [concat!(
                "line 1: invalid bandwidth: not a number with an optional SI suffix\n",
                "  ...art 2026-03-27T08:00:00Z end 2026-03-27T09:30:00Z bandwidth 10X priority 1\n",
                "                                                                 ^",
            )]
        );
    }
}
