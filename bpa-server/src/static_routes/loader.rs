use std::{
    fmt::{self, Debug, Display, Formatter},
    io::{self, ErrorKind},
    num::ParseIntError,
    path::{Path, PathBuf},
};

use chumsky::prelude::*;
use hardy_bpa::routing::RouteAction;
use hardy_bpv7::{
    eid::{self, Eid},
    status_report::{self, ReasonCode},
};
use hardy_eid_patterns::EidPattern;
use thiserror::Error;
use tokio::fs::read_to_string;

use super::agent::StaticRoute;

type Span = SimpleSpan<usize>;
type Extra<'a> = extra::Err<Rich<'a, char, Span>>;

/// The reason a static-routes value was refused.
///
/// Each message names the value, so the diagnostic says which value on the
/// line is wrong.
#[derive(Debug, Error)]
enum ValueError {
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

/// Converts a parsed token into a value.
///
/// A token the conversion refuses still counts as parsed: the error is
/// emitted at the token with the value's own message, and the rest of the
/// line is still parsed. The value is then `None`, and the emitted error
/// refuses the file.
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
    converted(non_ws_token(), |token| {
        token.parse().map_err(ValueError::Pattern)
    })
    .labelled("EID pattern")
}

/// A keyword that matches a word whatever its ASCII case.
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

/// Matches a whole keyword, so `dropped` is not `drop` followed by `ped`.
fn keyword<'a>(word: &'static str) -> impl Parser<'a, &'a str, (), Extra<'a>> {
    text::ascii::keyword(AnyCase(word)).ignored()
}

fn reason_code(token: &str) -> Result<ReasonCode, ValueError> {
    let code: u64 = token.parse().map_err(ValueError::ReasonCodeNumber)?;
    code.try_into().map_err(ValueError::ReasonCode)
}

/// Parses a drop action.
///
/// `Drop(None)` is a drop with no reason given, not a refused one.
fn drop_action<'a>() -> impl Parser<'a, &'a str, Option<RouteAction>, Extra<'a>> {
    keyword("drop")
        .ignore_then(
            text::inline_whitespace()
                .at_least(1)
                .ignore_then(converted(text::int(10), reason_code))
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
        .ignore_then(
            converted(non_ws_token(), |token| {
                token.parse::<Eid>().map_err(ValueError::NextHop)
            })
            .labelled("next-hop EID"),
        )
        .map(|eid| eid.map(RouteAction::Via))
        .labelled("via action")
}

fn reflect_action<'a>() -> impl Parser<'a, &'a str, Option<RouteAction>, Extra<'a>> {
    keyword("reflect")
        .to(Some(RouteAction::Reflect))
        .labelled("reflect action")
}

fn action<'a>() -> impl Parser<'a, &'a str, Option<RouteAction>, Extra<'a>> {
    choice((drop_action(), via_action(), reflect_action())).labelled("action")
}

fn priority<'a>() -> impl Parser<'a, &'a str, Option<u32>, Extra<'a>> {
    keyword("priority")
        .then(text::inline_whitespace().at_least(1))
        .ignore_then(
            converted(text::int(10), |token| {
                token.parse().map_err(ValueError::Priority)
            })
            .labelled("priority value"),
        )
        .labelled("priority")
}

/// Parses a route, or `None` when one of its values was refused.
fn route<'a>(default_priority: u32) -> impl Parser<'a, &'a str, Option<StaticRoute>, Extra<'a>> {
    pattern()
        .then(
            text::inline_whitespace()
                .at_least(1)
                .ignore_then(action())
                .labelled("action"),
        )
        .then(
            text::inline_whitespace()
                .at_least(1)
                .ignore_then(priority())
                .or_not(),
        )
        .map(move |((pattern, action), priority)| {
            Some(StaticRoute {
                pattern: pattern?,
                action: action?,
                priority: priority.unwrap_or(Some(default_priority))?,
            })
        })
        .labelled("route")
}

fn line<'a>(default_priority: u32) -> impl Parser<'a, &'a str, Option<StaticRoute>, Extra<'a>> {
    text::inline_whitespace()
        .ignore_then(choice((
            just('#')
                .then(any().and_is(text::newline().not()).repeated())
                .ignored()
                .to(None),
            route(default_priority),
            empty().to(None),
        )))
        .then_ignore(text::inline_whitespace())
}

fn routes<'a>(default_priority: u32) -> impl Parser<'a, &'a str, Vec<StaticRoute>, Extra<'a>> {
    line(default_priority)
        .separated_by(text::newline())
        .allow_trailing()
        .collect::<Vec<_>>()
        .map(|v| v.into_iter().flatten().collect())
        .then_ignore(end())
}

/// The most diagnostics a load reports before it counts the rest.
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

/// Returns `message` cut to `MESSAGE_CHARS`, with `...` after a cut.
fn cut_message(message: String) -> String {
    match message.char_indices().nth(MESSAGE_CHARS) {
        Some((end, _)) => format!("{}...", &message[..end]),
        None => message,
    }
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
    // The caret takes one column per `char`, so a wide character or a
    // combining mark before it moves it a column off its token.
    let caret = " ".repeat(lead.len() + shown_before.chars().count());

    let message = cut_message(escaped(error.to_string().chars()));
    format!("line {line}: {message}\n  {lead}{shown_before}{shown_after}\n  {caret}^")
}

#[derive(Debug, Error)]
pub enum LoadError {
    /// The file does not exist.
    #[error("'{path}' not found")]
    NotFound { path: PathBuf },

    /// The file could not be read.
    ///
    /// The cause is in the message, which is what the logs print, so it is
    /// not also a `#[source]`, which would print it twice in a chain.
    #[error("failed to read '{path}': {error}")]
    Io { path: PathBuf, error: io::Error },

    /// The file does not parse.
    ///
    /// `errors` holds the rendered diagnostics.
    #[error("failed to parse '{path}':\n{errors}")]
    Parse { path: PathBuf, errors: String },
}

/// Reads and parses the routes file, giving a route that names no priority
/// `default_priority`.
///
/// What a missing or bad file means is the caller's to decide.
pub async fn load_routes(
    routes_file: &Path,
    default_priority: u32,
) -> Result<Vec<StaticRoute>, LoadError> {
    let input = read_to_string(routes_file)
        .await
        .map_err(|error| match error.kind() {
            ErrorKind::NotFound => LoadError::NotFound {
                path: routes_file.to_path_buf(),
            },
            _ => LoadError::Io {
                path: routes_file.to_path_buf(),
                error,
            },
        })?;
    parse_routes(&input, default_priority).map_err(|diagnostics| LoadError::Parse {
        path: routes_file.to_path_buf(),
        errors: diagnostics.join("\n"),
    })
}

/// Parses the routes in `input`, giving a route that names no priority
/// `default_priority`.
///
/// On failure, returns the rendered diagnostics, at most `MAX_DIAGNOSTICS` of
/// them, and a count of any more.
fn parse_routes(input: &str, default_priority: u32) -> Result<Vec<StaticRoute>, Vec<String>> {
    routes(default_priority)
        .parse(input)
        .into_result()
        .map_err(|errors| {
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

    // Not the agent's built-in default, so a test can tell that a route which
    // names no priority took this one.
    const DEFAULT_PRIORITY: u32 = 7;

    fn parse_ok(input: &str) -> Vec<StaticRoute> {
        routes(DEFAULT_PRIORITY)
            .parse(input)
            .into_result()
            .unwrap_or_else(|errors| {
                panic!(
                    "Should parse '{input}', got errors: {:?}",
                    errors.iter().map(|e| format!("{e}")).collect::<Vec<_>>()
                )
            })
    }

    fn diagnostics(input: &str) -> Vec<String> {
        parse_routes(input, DEFAULT_PRIORITY).unwrap_err()
    }

    fn parse_err(input: &str) {
        assert!(
            routes(DEFAULT_PRIORITY).parse(input).into_result().is_err(),
            "Parsing '{input}' should have failed"
        );
    }

    #[test]
    fn simple_route() {
        let routes = parse_ok("ipn:*.*.* via ipn:0.1.0");
        assert_eq!(routes.len(), 1);
        assert!(matches!(routes[0].action, RouteAction::Via(_)));
        assert_eq!(routes[0].priority, DEFAULT_PRIORITY);
    }

    #[test]
    fn route_with_priority() {
        let routes = parse_ok("dtn://**/** reflect priority 1200");
        assert_eq!(routes.len(), 1);
        assert!(matches!(routes[0].action, RouteAction::Reflect));
        assert_eq!(routes[0].priority, 1200);
    }

    #[test]
    fn drop_action() {
        let routes = parse_ok("ipn:99.*.* drop");
        assert_eq!(routes.len(), 1);
        assert!(matches!(routes[0].action, RouteAction::Drop(None)));
    }

    #[test]
    fn drop_with_reason() {
        let routes = parse_ok("ipn:99.*.* drop 3");
        assert_eq!(routes.len(), 1);
        assert!(matches!(routes[0].action, RouteAction::Drop(Some(_))));
    }

    #[test]
    fn drop_with_priority() {
        let routes = parse_ok("ipn:99.*.* drop priority 5");
        assert_eq!(routes.len(), 1);
        assert!(matches!(routes[0].action, RouteAction::Drop(None)));
        assert_eq!(routes[0].priority, 5);
    }

    #[test]
    fn drop_with_reason_and_priority() {
        let routes = parse_ok("ipn:99.*.* drop 3 priority 5");
        assert_eq!(routes.len(), 1);
        assert!(matches!(routes[0].action, RouteAction::Drop(Some(_))));
        assert_eq!(routes[0].priority, 5);
    }

    #[test]
    fn via_with_priority() {
        let routes = parse_ok("ipn:*.*.* via ipn:0.1.0 priority 42");
        assert_eq!(routes.len(), 1);
        assert!(matches!(routes[0].action, RouteAction::Via(_)));
        assert_eq!(routes[0].priority, 42);
    }

    #[test]
    fn case_insensitive_keywords() {
        let routes = parse_ok("ipn:*.*.* VIA ipn:0.1.0");
        assert!(matches!(routes[0].action, RouteAction::Via(_)));

        let routes = parse_ok("ipn:99.*.* DROP");
        assert!(matches!(routes[0].action, RouteAction::Drop(None)));

        let routes = parse_ok("dtn://**/** REFLECT");
        assert!(matches!(routes[0].action, RouteAction::Reflect));

        let routes = parse_ok("ipn:*.*.* via ipn:0.1.0 PRIORITY 42");
        assert_eq!(routes[0].priority, 42);

        let routes = parse_ok("ipn:*.*.* Via ipn:0.1.0");
        assert!(matches!(routes[0].action, RouteAction::Via(_)));

        let routes = parse_ok("ipn:99.*.* Drop 3 Priority 5");
        assert!(matches!(routes[0].action, RouteAction::Drop(Some(_))));
        assert_eq!(routes[0].priority, 5);
    }

    #[test]
    fn invalid_inputs() {
        parse_err("Broken");
        parse_err("ipn:*.*.* Broken");
        parse_err("ipn:*.*.* via Broken");
    }

    #[test]
    fn comments() {
        assert_eq!(parse_ok("#"), vec![]);
        assert_eq!(parse_ok("#\n"), vec![]);
        assert_eq!(parse_ok("#      "), vec![]);
        assert_eq!(parse_ok("#      \n"), vec![]);
    }

    #[test]
    fn blank_lines() {
        assert_eq!(parse_ok(""), vec![]);
        assert_eq!(parse_ok("\n"), vec![]);
        assert_eq!(parse_ok("      "), vec![]);
        assert_eq!(parse_ok("      \n"), vec![]);
        assert_eq!(parse_ok("   \n   \n   "), vec![]);
    }

    #[test]
    fn crlf_line_endings() {
        let routes = parse_ok("ipn:*.*.* via ipn:0.1.0\r\ndtn://**/** reflect priority 1200");
        assert_eq!(routes.len(), 2);

        parse_ok("# comment\r\nipn:99.*.* drop");
        parse_ok("\r\n\r\n");
    }

    #[test]
    fn multiple_routes() {
        let routes = parse_ok("ipn:*.*.* via ipn:0.1.0\ndtn://**/** reflect priority 1200");
        assert_eq!(routes.len(), 2);
    }

    #[test]
    fn error_messages_are_useful() {
        let input = "ipn:*.*.* Broken";
        let result = routes(DEFAULT_PRIORITY).parse(input).into_result();
        let errors = result.unwrap_err();
        let diagnostic = format_error(input, &line_starts(input), &errors[0]);

        assert!(
            diagnostic.contains("line 1"),
            "Should include line number, got: {diagnostic}"
        );
        assert!(
            diagnostic.contains("Broken"),
            "Should include source context, got: {diagnostic}"
        );
        assert!(
            diagnostic.contains('^'),
            "Should include caret indicator, got: {diagnostic}"
        );
    }

    #[test]
    fn multiline_error_shows_correct_line() {
        let input = "ipn:*.*.* via ipn:0.1.0\nBroken line here\nipn:2.*.* drop";
        let result = routes(DEFAULT_PRIORITY).parse(input).into_result();
        let errors = result.unwrap_err();
        let diagnostic = format_error(input, &line_starts(input), &errors[0]);

        assert!(
            diagnostic.contains("line 2"),
            "Should point to line 2, got: {diagnostic}"
        );
        assert!(
            diagnostic.contains("Broken line here"),
            "Should show the offending line, got: {diagnostic}"
        );
    }

    // Column 65,535 is as far as a format width reaches.
    #[test]
    fn an_error_far_along_a_long_line_is_rendered() {
        let input = format!("ipn:*.*.* via ipn:0.1.0{}priority x", " ".repeat(70_000));
        let errors = routes(DEFAULT_PRIORITY)
            .parse(input.as_str())
            .into_result()
            .unwrap_err();
        assert!(errors[0].span().start > 65_535);
        let diagnostic = format_error(&input, &line_starts(&input), &errors[0]);
        let lines: Vec<_> = diagnostic.lines().collect();
        let caret = lines[2].chars().count() - 1;
        assert_eq!(
            lines[1].chars().nth(caret),
            input[errors[0].span().start..].chars().next(),
            "{diagnostic}"
        );
        assert!(lines[1].len() < 200, "{}", lines[1].len());
    }

    // Lines end where the grammar ends them.
    #[test]
    fn a_cr_only_file_reports_the_right_line() {
        let input = "ipn:*.*.* via ipn:0.1.0\ripn:*.*.* Broken\r";
        let errors = routes(DEFAULT_PRIORITY)
            .parse(input)
            .into_result()
            .unwrap_err();
        assert_eq!(
            format_error(input, &line_starts(input), &errors[0]),
            concat!(
                "line 2: found 'B' expected inline whitespace, or action\n",
                "  ipn:*.*.* Broken\n",
                "            ^",
            )
        );
    }

    #[test]
    fn a_cr_lf_file_counts_each_line_once() {
        let input = "ipn:1.*.* via ipn:1.1.0\r\nipn:2.*.* via ipn:2.1.0\r\nipn:3.*.* via ipn:3.1.0 priority 99999999999\r\n";
        assert_eq!(
            diagnostics(input),
            [concat!(
                "line 3: invalid priority: number too large to fit in target type\n",
                "  ipn:3.*.* via ipn:3.1.0 priority 99999999999\n",
                "                                   ^",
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
    fn the_caret_counts_characters() {
        let input = "é*.*.* via ipn:0.1.0 priority 99999999999";
        let diagnostics = diagnostics(input);
        let caret = diagnostics[1].lines().nth(2).unwrap().chars().count() - "  ".len();
        let column = input[..input.find("99999999999").unwrap()].chars().count() + 1;
        assert_eq!(caret, column, "{diagnostics:#?}");
    }

    #[test]
    fn a_diagnostic_renders_as_three_lines() {
        let input = "dtn://ground-station-alpha.example.org/** via dtn://relay-satellite-one.example.org/ priority 99999999999";
        assert_eq!(
            diagnostics(input),
            [concat!(
                "line 1: invalid priority: number too large to fit in target type\n",
                "  ....org/** via dtn://relay-satellite-one.example.org/ priority 99999999999\n",
                "                                                                 ^",
            )]
        );
    }

    // The caret is on the value, not at the start of the line.
    #[test]
    fn refused_values_report_their_own_message() {
        let cases = [
            (
                "notapattern via ipn:0.1.0",
                "notapattern",
                "invalid EID pattern: Parse error: notapattern",
            ),
            (
                "ipn:*.*.* via notaneid",
                "notaneid",
                "invalid next-hop EID: Parse error: notaneid",
            ),
            (
                "ipn:99.*.* drop 255",
                "255",
                "invalid reason code: Reserved Status Report Reason Code (255)",
            ),
            (
                "ipn:99.*.* drop 99999999999999999999",
                "99999999999999999999",
                "invalid reason code: number too large to fit in target type",
            ),
            (
                "ipn:*.*.* via ipn:0.1.0 priority 99999999999",
                "99999999999",
                "invalid priority: number too large to fit in target type",
            ),
        ];
        for (input, token, message) in cases {
            let caret = " ".repeat(input.find(token).unwrap());
            assert_eq!(
                diagnostics(input),
                [format!("line 1: {message}\n  {input}\n  {caret}^")],
                "{input:?}"
            );
        }
    }

    #[test]
    fn every_refused_value_is_reported() {
        let firsts: Vec<_> = diagnostics("ipn:*.*.* via notaneid priority 99999999999")
            .iter()
            .map(|d| d.lines().next().unwrap().to_owned())
            .collect();
        assert_eq!(
            firsts,
            [
                "line 1: invalid next-hop EID: Parse error: notaneid",
                "line 1: invalid priority: number too large to fit in target type",
            ]
        );
    }

    #[test]
    fn diagnostics_are_capped() {
        let line = "ipn:1.*.* drop 255\n";
        let at_limit = diagnostics(&line.repeat(20));
        assert_eq!(at_limit.len(), 20);
        assert_eq!(
            at_limit[19].lines().next(),
            Some("line 20: invalid reason code: Reserved Status Report Reason Code (255)")
        );

        let over_limit = diagnostics(&line.repeat(21));
        assert_eq!(over_limit.len(), 21);
        assert_eq!(over_limit[20], "... and 1 more");
    }

    #[test]
    fn an_eid_diagnostic_has_one_caret() {
        let diagnostics = diagnostics("notapattern via ipn:0.1.0");
        assert_eq!(diagnostics[0].matches('^').count(), 1, "{}", diagnostics[0]);
        assert_eq!(diagnostics[0].lines().count(), 3, "{}", diagnostics[0]);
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

    // The EID parser's message quotes the token whole.
    #[test]
    fn a_long_token_is_not_repeated_whole() {
        let input = format!("ipn:{} via ipn:0.1.0", "x".repeat(5_000));
        let diagnostics = diagnostics(&input);
        let first = diagnostics[0].lines().next().unwrap();
        assert_eq!(first.chars().count(), "line 1: ".len() + 200 + 3, "{first}");
        assert!(first.ends_with("xxx..."), "{first}");
    }

    #[test]
    fn a_line_terminator_in_a_message_is_escaped() {
        assert_eq!(
            diagnostics("ipn:1.*.* via\nipn:2.*.* drop"),
            [concat!(
                "line 1: found '\\n' expected something else, or inline whitespace\n",
                "  ipn:1.*.* via\n",
                "               ^",
            )]
        );
    }

    // The EID parser's message quotes the token, ESC included.
    #[test]
    fn a_control_character_is_shown_escaped() {
        let diagnostics = diagnostics("ipn:*.*.* via ipn:0.1.0\u{1b} priority 99999999999");
        assert_eq!(
            diagnostics[0],
            concat!(
                "line 1: invalid next-hop EID: Parse error: ipn:0.1.0\\u{1b}\n",
                "  ipn:*.*.* via ipn:0.1.0\\u{1b} priority 99999999999\n",
                "                ^",
            )
        );
        let lines: Vec<_> = diagnostics[1].lines().collect();
        let caret = lines[2].chars().count() - 1;
        assert_eq!(lines[1].chars().nth(caret), Some('9'), "{}", diagnostics[1]);
    }

    #[test]
    fn a_tab_is_shown_as_a_space() {
        assert_eq!(
            diagnostics("ipn:*.*.*\tvia ipn:0.1.0\tpriority 99999999999"),
            [concat!(
                "line 1: invalid priority: number too large to fit in target type\n",
                "  ipn:*.*.* via ipn:0.1.0 priority 99999999999\n",
                "                                   ^",
            )]
        );
    }

    // A word that starts with `drop` is reported where it starts, not as
    // `drop` followed by `ped`.
    #[test]
    fn a_keyword_is_matched_whole() {
        let input = "ipn:1.*.* dropped";
        let errors = routes(DEFAULT_PRIORITY)
            .parse(input)
            .into_result()
            .unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            format_error(input, &line_starts(input), &errors[0]),
            "line 1: found 'd' expected inline whitespace, or action\n  ipn:1.*.* dropped\n            ^"
        );
    }
}
