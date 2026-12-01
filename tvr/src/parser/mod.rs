use std::{fmt, mem, time::Duration};

use chumsky::prelude::*;
use hardy_bpa::routing::RouteAction;
use hardy_eid_patterns::EidPattern;
use thiserror::Error;
use time::OffsetDateTime;

use self::value::ValueError;
use crate::{
    contacts::{Contact, Schedule},
    cron::CronExpr,
};

mod value;

type Span = SimpleSpan<usize>;
type Extra<'a> = extra::Err<Rich<'a, char, Span>>;

// ── Shared primitives ───────────────────────────────────────────────

// A keyword matched whatever its case.
#[derive(Clone, Copy)]
struct AnyCase(&'static str);

// chumsky shows an expected keyword through `Debug`, so this prints the
// keyword itself rather than the wrapper.
impl fmt::Debug for AnyCase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl PartialEq<&str> for AnyCase {
    fn eq(&self, other: &&str) -> bool {
        self.0.eq_ignore_ascii_case(other)
    }
}

// A whole keyword, so `dropx` is not `drop` followed by `x`.
fn keyword<'a>(word: &'static str) -> impl Parser<'a, &'a str, (), Extra<'a>> {
    text::ascii::keyword(AnyCase(word)).ignored()
}

// Converts a parsed token into a field value. A token the conversion
// refuses still counts as parsed, so the line keeps its place and the
// refusal is reported at the token with the field's own message; the value
// is then `None`, and the emitted error refuses the plan.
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

// A non-whitespace token (used for EIDs, patterns, etc.)
fn non_ws_token<'a>() -> impl Parser<'a, &'a str, &'a str, Extra<'a>> {
    any()
        .filter(|c: &char| !c.is_whitespace())
        .repeated()
        .at_least(1)
        .to_slice()
}

// ── Pattern ─────────────────────────────────────────────────────────

fn pattern<'a>() -> impl Parser<'a, &'a str, Option<EidPattern>, Extra<'a>> {
    converted(non_ws_token(), value::pattern).labelled("EID pattern")
}

// ── Actions (via / drop — no reflect) ───────────────────────────────

// The action is `None` when its reason code was refused, as for a refused
// next hop; `Drop(None)` is a drop with no reason given.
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

// ── Named fields (keyword-value pairs) ──────────────────────────────

// A keyword-value field. Its keyword is the field's one spelling: matched
// here, and naming the field in a diagnostic.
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

// RFC 3339 timestamp (e.g. "2026-03-27T08:00:00Z"), converted to UTC.
fn rfc3339_timestamp<'a>() -> impl Parser<'a, &'a str, Option<OffsetDateTime>, Extra<'a>> {
    converted(non_ws_token(), value::timestamp).labelled("RFC 3339 timestamp")
}

// Ends at any line terminator the grammar ends a line on, so a quote left
// open cannot run into the next line.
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

// ── Contact fields (order-independent keyword fields) ───────────────

// One field's value on a contact line.
#[derive(Default)]
enum Slot<T> {
    #[default]
    Absent,
    // The value was refused, and its error emitted.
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

    // The value, if one was given and accepted.
    fn into_value(self) -> Option<T> {
        match self {
            Self::Set(value) => Some(value),
            Self::Absent | Self::Refused => None,
        }
    }

    // Fills the slot, refused or not, and reports whether it was filled
    // already.
    fn fill(&mut self, value: Option<T>) -> bool {
        let repeated = !self.is_absent();
        *self = value.map_or(Self::Refused, Self::Set);
        repeated
    }
}

// All optional fields that can appear after the action, in any order.
#[derive(Default)]
struct ContactFields {
    priority: Slot<u32>,
    start: Slot<OffsetDateTime>,
    end: Slot<OffsetDateTime>,
    cron: Slot<CronExpr>,
    duration: Slot<Duration>,
    until: Slot<OffsetDateTime>,
    bandwidth: Slot<u64>,
    delay: Slot<u32>,
}

impl ContactFields {
    // Whether a schedule field's value was refused: the schedule rules
    // would only report the gap it left.
    fn schedule_refused(&self) -> bool {
        self.start.is_refused()
            || self.end.is_refused()
            || self.cron.is_refused()
            || self.duration.is_refused()
            || self.until.is_refused()
    }
}

// A single optional field, parsed one at a time and accumulated into
// ContactFields. Each value is `None` when it was refused.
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

// A field and where it sits on the line.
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
    // Returns whether the field was given already on this line.
    fn insert(&mut self, field: Field) -> bool {
        match field {
            Field::Priority(v) => self.priority.fill(v),
            Field::Start(v) => self.start.fill(v),
            Field::End(v) => self.end.fill(v),
            Field::Cron(v) => self.cron.fill(v),
            Field::Duration(v) => self.duration.fill(v),
            Field::Until(v) => self.until.fill(v),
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
            let mut reported = Vec::new();
            for (name, field, span) in fields {
                if contact_fields.insert(field) && !reported.contains(&name) {
                    reported.push(name);
                    emitter.emit(Rich::custom(span, format!("duplicate '{name}' field")));
                }
            }
            contact_fields
        })
}

// ── Contact line ────────────────────────────────────────────────────

// A contact line, or `None` when any part of it was refused; every refusal
// has been emitted, so the plan as a whole is refused.
fn contact<'a>() -> impl Parser<'a, &'a str, Option<Contact>, Extra<'a>> {
    pattern()
        .then(
            text::inline_whitespace()
                .at_least(1)
                .ignore_then(action())
                .labelled("action"),
        )
        .then(contact_fields())
        .validate(|((pattern, action), mut fields), extra, emitter| {
            // A refused schedule field already has its error; checking the
            // schedule without it would only report the gap it left.
            let schedule = if fields.schedule_refused() {
                None
            } else {
                resolve_schedule(&mut fields)
                    .inspect_err(|e| emitter.emit(Rich::custom(extra.span(), e.to_string())))
                    .ok()
            };
            let refused = fields.priority.is_refused()
                || fields.bandwidth.is_refused()
                || fields.delay.is_refused();
            let contact = Contact {
                pattern: pattern?,
                action: action?,
                priority: fields.priority.into_value(),
                schedule: schedule?,
                bandwidth_bps: fields.bandwidth.into_value(),
                delay_us: fields.delay.into_value(),
            };
            (!refused).then_some(contact)
        })
        .labelled("contact")
}

// Why a contact line's schedule fields do not form a schedule.
#[derive(Debug, Error, PartialEq, Eq)]
enum ScheduleError {
    #[error("cannot mix one-shot (start/end) and recurring (cron/duration) fields")]
    MixedOneShotAndRecurring,

    #[error("'cron' requires a 'duration' field")]
    CronWithoutDuration,

    #[error("'duration' requires a 'cron' field")]
    DurationWithoutCron,

    #[error("'until' requires a 'cron' field")]
    UntilWithoutCron,

    #[error("'end' must be after 'start'")]
    EndBeforeStart,
}

// The schedule a line's fields describe: none, a one-shot window
// (start/end), or a recurrence (cron/duration/until). Called only when no
// schedule field was refused.
fn resolve_schedule(fields: &mut ContactFields) -> Result<Schedule, ScheduleError> {
    let start = mem::take(&mut fields.start).into_value();
    let end = mem::take(&mut fields.end).into_value();
    let cron = mem::take(&mut fields.cron).into_value();
    let duration = mem::take(&mut fields.duration).into_value();
    let until = mem::take(&mut fields.until).into_value();
    match (start, end, cron, duration, until) {
        (None, None, None, None, None) => Ok(Schedule::Permanent),
        (None, None, Some(cron), Some(duration), until) => Ok(Schedule::Recurring {
            cron,
            duration,
            until,
        }),
        (None, None, Some(_), None, _) => Err(ScheduleError::CronWithoutDuration),
        (None, None, None, Some(_), _) => Err(ScheduleError::DurationWithoutCron),
        // Before the one-shot arms, so `start` with `until` names the
        // rule it breaks rather than a mix the user never wrote
        (_, _, None, None, Some(_)) => Err(ScheduleError::UntilWithoutCron),
        (Some(start), Some(end), None, None, None) if end <= start => {
            Err(ScheduleError::EndBeforeStart)
        }
        (start, end, None, None, None) => Ok(Schedule::OneShot { start, end }),
        _ => Err(ScheduleError::MixedOneShotAndRecurring),
    }
}

// ── File structure ──────────────────────────────────────────────────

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

// ── Error formatting ────────────────────────────────────────────────

// The most diagnostics a plan reports; the rest are counted.
const MAX_DIAGNOSTICS: usize = 20;

// The characters of the source line shown either side of the caret.
const CONTEXT_CHARS: usize = 60;

// The characters `text::newline()` ends a line on.
fn is_line_terminator(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\x0B' | '\x0C' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

// The byte offset each line of `input` starts at, splitting on the same
// terminators as the grammar's `text::newline()`, CR LF counted once.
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

// Renders a diagnostic: the line number and message, then the source line,
// cut to a window around the error, with a caret under the error's first
// character.
fn format_error(input: &str, starts: &[usize], error: &Rich<'_, char, Span>) -> String {
    let offset = error.span().start;
    let line = starts.partition_point(|&start| start <= offset);
    let line_start = starts[line - 1];
    let line_end = starts
        .get(line)
        .map_or(input.len(), |&next| next)
        .max(line_start);
    let source_line = input[line_start..line_end].trim_end_matches(is_line_terminator);
    // An error on the line's terminator sits just past its last character
    let column = (offset - line_start).min(source_line.len());

    let before: Vec<char> = source_line[..column].chars().collect();
    let skip = before.len().saturating_sub(CONTEXT_CHARS);
    let shown_before: String = before[skip..].iter().collect();
    let shown_after: String = source_line[column..].chars().take(CONTEXT_CHARS).collect();
    let lead = if skip > 0 { "..." } else { "" };
    let caret = " ".repeat(lead.len() + before.len() - skip);

    format!("line {line}: {error}\n  {lead}{shown_before}{shown_after}\n  {caret}^")
}

// ── Public API ──────────────────────────────────────────────────────

// Parse a contact plan string into a list of contacts. On failure, the
// rendered diagnostics, at most `MAX_DIAGNOSTICS` of them, and a count of
// any more.
pub fn parse_contacts(input: &str) -> Result<Vec<Contact>, Vec<String>> {
    contacts().parse(input).into_result().map_err(|errors| {
        let starts = line_starts(input);
        let mut rendered: Vec<String> = errors
            .iter()
            .take(MAX_DIAGNOSTICS)
            .map(|e| format_error(input, &starts, e))
            .collect();
        if errors.len() > MAX_DIAGNOSTICS {
            rendered.push(format!("... and {} more", errors.len() - MAX_DIAGNOSTICS));
        }
        rendered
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
    // column (from 1) the caret points at. The diagnostic ends with the source
    // line and a caret line, so those are read from the end: a message can
    // span several lines of its own.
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

    // ── Static route compatibility ──────────────────────────────────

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

    // ── One-shot schedule ───────────────────────────────────────────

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
        parse_err("ipn:2.*.* via ipn:2.1.0 start 2026-03-27T09:30:00Z end 2026-03-27T08:00:00Z");
    }

    #[test]
    fn oneshot_with_bps() {
        let c = parse_ok(
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z end 2026-03-27T09:30:00Z bandwidth 256K",
        );
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].bandwidth_bps, Some(256000));
    }

    // ── Recurring schedule ──────────────────────────────────────────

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
        parse_err("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\"");
    }

    #[test]
    fn duration_without_cron() {
        parse_err("ipn:2.*.* via ipn:2.1.0 duration 90m");
    }

    #[test]
    fn mixed_oneshot_and_recurring() {
        parse_err(
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T08:00:00Z cron \"0 8 * * *\" duration 90m",
        );
    }

    #[test]
    fn until_without_cron() {
        parse_err("ipn:2.*.* via ipn:2.1.0 until 2026-06-30T00:00:00Z");
    }

    // ── Duration parsing ────────────────────────────────────────────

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

    // A zero duration is reported as such, at the value, with no follow-on
    // complaint that the cron has no duration.
    #[test]
    fn duration_zero() {
        let input = "ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 0m";
        let (message, column) = only_error(input);
        assert_eq!(message, value::ValueError::DurationZero.to_string());
        assert_eq!(column, column_of(input, "0m"));
    }

    // ── Link properties ─────────────────────────────────────────────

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

    // ── Field ordering ──────────────────────────────────────────────

    #[test]
    fn fields_any_order() {
        // priority before schedule
        let c = parse_ok(
            "ipn:2.*.* via ipn:2.1.0 priority 10 start 2026-03-27T08:00:00Z end 2026-03-27T09:30:00Z",
        );
        assert_eq!(c[0].priority, Some(10));
        assert!(matches!(c[0].schedule, Schedule::OneShot { .. }));

        // bandwidth before cron
        let c = parse_ok("ipn:2.*.* via ipn:2.1.0 bandwidth 256K cron \"0 8 * * *\" duration 90m");
        assert_eq!(c[0].bandwidth_bps, Some(256000));
        assert!(matches!(c[0].schedule, Schedule::Recurring { .. }));
    }

    // ── Comments and blank lines ────────────────────────────────────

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

    // ── Multiple contacts ───────────────────────────────────────────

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

    // ── Duplicate fields ────────────────────────────────────────────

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

    // A repeat is reported whether or not either value was refused, and a
    // field repeated several times on one line is reported once.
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

        let (message, _) = only_error("ipn:2.*.* via ipn:2.1.0 priority 1 priority 2 priority 3");
        assert_eq!(message, "duplicate 'priority' field");
    }

    // ── Scheduled drop ──────────────────────────────────────────────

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

    // ── Invalid inputs ──────────────────────────────────────────────

    #[test]
    fn invalid_inputs() {
        parse_err("Broken");
        parse_err("ipn:*.*.* Broken");
        parse_err("ipn:*.*.* via Broken");
    }

    // ── Field diagnostics ───────────────────────────────────────────

    // Each refused value is reported with its field's own message, with the
    // caret on the value rather than at the start of the line.
    #[test]
    fn refused_values_report_their_own_message() {
        let cases = [
            (
                "notapattern via ipn:2.1.0",
                "notapattern",
                value::pattern("notapattern").err(),
            ),
            (
                "ipn:2.*.* via notaneid",
                "notaneid",
                value::next_hop("notaneid").err(),
            ),
            ("ipn:2.*.* drop 255", "255", value::reason_code("255").err()),
            (
                "ipn:2.*.* via ipn:2.1.0 priority 99999999999",
                "99999999999",
                value::priority("99999999999").err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 start notatime",
                "notatime",
                value::timestamp("notatime").err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 cron \"bogus\" duration 1h",
                "\"bogus\"",
                value::cron("bogus").err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\" duration 1month",
                "1month",
                value::duration("1month").err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 bandwidth 10X",
                "10X",
                value::bandwidth("10X").err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 delay 30",
                "30",
                value::delay("30").err(),
            ),
            (
                "ipn:2.*.* via ipn:2.1.0 delay 2h",
                "2h",
                value::delay("2h").err(),
            ),
        ];
        for (input, token, expected) in cases {
            let (message, column) = only_error(input);
            assert_eq!(message, expected.unwrap().to_string(), "{input:?}");
            assert_eq!(column, column_of(input, token), "{input:?}");
        }
    }

    // Every refused value in a plan is reported, across fields and lines.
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

    // A refused value that is not a schedule field leaves the schedule rules
    // to run: a broken schedule on the same line is still reported.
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

    // A refused reason code makes the action, and so the contact, refused:
    // the plan is refused rather than holding a drop with no reason.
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

    // A schedule rule broken by values that all parsed is still reported.
    #[test]
    fn schedule_rules_are_reported() {
        let (message, _) = only_error("ipn:2.*.* via ipn:2.1.0 cron \"0 8 * * *\"");
        assert_eq!(message, "'cron' requires a 'duration' field");
        let (message, _) = only_error(
            "ipn:2.*.* via ipn:2.1.0 start 2026-03-27T09:30:00Z end 2026-03-27T08:00:00Z",
        );
        assert_eq!(message, "'end' must be after 'start'");
    }

    // ── Error formatting ────────────────────────────────────────────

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

    // An error past column 65,535, which a format width cannot reach, is
    // still reported: the source line is cut to a window around the caret.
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

    // The caret counts characters, so a multibyte character before the
    // error does not move it.
    #[test]
    fn the_caret_counts_characters() {
        let input = "ipn:2.*.* via ipn:2.1.0 bandwidth é10 delay 1X";
        let errors = parse_contacts(input).unwrap_err();
        let lines: Vec<_> = errors[1].lines().collect();
        let caret = lines[2].chars().count() - "  ".len();
        assert_eq!(caret, column_of(input, "1X"), "{errors:#?}");
    }

    // Lines end where the grammar ends them: a CR-only plan reports the
    // line the error is on, and shows that line alone.
    #[test]
    fn a_cr_only_plan_reports_the_right_line() {
        let input = "ipn:1.*.* via ipn:2.1.0\ripn:3.*.* via ipn:3.1.0 bandwidth 10X\r";
        let errors = parse_contacts(input).unwrap_err();
        let lines: Vec<_> = errors[0].lines().collect();
        assert_eq!(
            lines[0],
            "line 2: invalid bandwidth: not a number with an optional SI suffix"
        );
        assert_eq!(lines[1], "  ipn:3.*.* via ipn:3.1.0 bandwidth 10X");
    }

    // A plan reports at most `MAX_DIAGNOSTICS` diagnostics, then counts the
    // rest.
    #[test]
    fn diagnostics_are_capped() {
        let input = "ipn:2.*.* via ipn:2.1.0 bandwidth 10X\n".repeat(MAX_DIAGNOSTICS + 5);
        let errors = parse_contacts(&input).unwrap_err();
        assert_eq!(errors.len(), MAX_DIAGNOSTICS + 1);
        assert_eq!(errors[MAX_DIAGNOSTICS], "... and 5 more");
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

    // The schedule rules, without a parser: each combination of schedule
    // fields gives its schedule or the rule it breaks.
    #[test]
    fn schedule_rules() {
        let at = |s: &str| value::timestamp(s).unwrap();
        let cron = || Slot::Set(value::cron("0 8 * * *").unwrap());
        let hour = || Slot::Set(Duration::from_secs(3600));
        let resolve = |fields: ContactFields| resolve_schedule(&mut { fields });

        assert_eq!(resolve(ContactFields::default()), Ok(Schedule::Permanent));
        assert_eq!(
            resolve(ContactFields {
                cron: cron(),
                ..Default::default()
            }),
            Err(ScheduleError::CronWithoutDuration)
        );
        assert_eq!(
            resolve(ContactFields {
                duration: hour(),
                ..Default::default()
            }),
            Err(ScheduleError::DurationWithoutCron)
        );
        assert_eq!(
            resolve(ContactFields {
                until: Slot::Set(at("2026-06-30T00:00:00Z")),
                ..Default::default()
            }),
            Err(ScheduleError::UntilWithoutCron)
        );
        assert_eq!(
            resolve(ContactFields {
                start: Slot::Set(at("2026-03-27T09:30:00Z")),
                end: Slot::Set(at("2026-03-27T08:00:00Z")),
                ..Default::default()
            }),
            Err(ScheduleError::EndBeforeStart)
        );
        assert_eq!(
            resolve(ContactFields {
                start: Slot::Set(at("2026-03-27T08:00:00Z")),
                cron: cron(),
                duration: hour(),
                ..Default::default()
            }),
            Err(ScheduleError::MixedOneShotAndRecurring)
        );
        assert!(matches!(
            resolve(ContactFields {
                cron: cron(),
                duration: hour(),
                ..Default::default()
            }),
            Ok(Schedule::Recurring { .. })
        ));
    }

    // A keyword is matched whole: a longer word is reported as the word it
    // is, not as `drop` with a stray tail.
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

    // An EID's own diagnostic is cut to its first line, so the diagnostic
    // shows one caret, on the plan line.
    #[test]
    fn an_eid_diagnostic_has_one_caret() {
        let errors = parse_contacts("notapattern via ipn:2.1.0").unwrap_err();
        assert_eq!(errors[0].matches('^').count(), 1, "{}", errors[0]);
        assert_eq!(errors[0].lines().count(), 3, "{}", errors[0]);
    }

    // Every keyword here is labelled, so this shows the keyword's own text
    // reaching a diagnostic should a label ever go.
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
        let errors = parse_contacts(input).unwrap_err();
        let first = errors[0].lines().next().unwrap();
        assert_eq!(first, "line 1: found '\r' expected something else, or '\"'");
    }
}
