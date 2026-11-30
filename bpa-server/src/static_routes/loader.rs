use std::{
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use chumsky::prelude::*;
use hardy_bpa::routing::RouteAction;
use hardy_eid_patterns::EidPattern;
use thiserror::Error;
use tokio::fs::read_to_string;

use super::agent::StaticRoute;

type Span = SimpleSpan<usize>;
type Extra<'a> = extra::Err<Rich<'a, char, Span>>;

fn pattern<'a>() -> impl Parser<'a, &'a str, EidPattern, Extra<'a>> {
    any()
        .filter(|c: &char| !c.is_whitespace())
        .repeated()
        .at_least(1)
        .to_slice()
        .try_map(|s: &str, span| {
            s.parse()
                .map_err(|e| Rich::custom(span, format!("invalid EID pattern: {e}")))
        })
        .labelled("EID pattern")
}

fn keyword<'a>(word: &'a str) -> impl Parser<'a, &'a str, (), Extra<'a>> {
    any()
        .filter(|c: &char| c.is_ascii_alphabetic())
        .repeated()
        .exactly(word.len())
        .to_slice()
        .try_map(move |s: &str, span| {
            if s.eq_ignore_ascii_case(word) {
                Ok(())
            } else {
                Err(Rich::custom(span, format!("expected '{word}'")))
            }
        })
}

fn drop_action<'a>() -> impl Parser<'a, &'a str, RouteAction, Extra<'a>> {
    keyword("drop")
        .then(
            text::inline_whitespace()
                .at_least(1)
                .ignore_then(text::int(10))
                .try_map(|s: &str, span| {
                    let code: u64 = s
                        .parse()
                        .map_err(|e| Rich::custom(span, format!("invalid reason code: {e}")))?;
                    code.try_into()
                        .map_err(|e| Rich::custom(span, format!("invalid reason code: {e}")))
                })
                .or_not(),
        )
        .map(|(_, reason)| RouteAction::Drop(reason))
        .labelled("drop action")
}

fn via_action<'a>() -> impl Parser<'a, &'a str, RouteAction, Extra<'a>> {
    keyword("via")
        .then(text::inline_whitespace().at_least(1))
        .ignore_then(
            any()
                .filter(|c: &char| !c.is_whitespace())
                .repeated()
                .at_least(1)
                .to_slice()
                .try_map(|s: &str, span| {
                    s.parse()
                        .map_err(|e| Rich::custom(span, format!("invalid next-hop EID: {e}")))
                })
                .labelled("next-hop EID"),
        )
        .map(RouteAction::Via)
        .labelled("via action")
}

fn reflect_action<'a>() -> impl Parser<'a, &'a str, RouteAction, Extra<'a>> {
    keyword("reflect")
        .to(RouteAction::Reflect)
        .labelled("reflect action")
}

fn action<'a>() -> impl Parser<'a, &'a str, RouteAction, Extra<'a>> {
    choice((drop_action(), via_action(), reflect_action())).labelled("action")
}

fn priority<'a>() -> impl Parser<'a, &'a str, u32, Extra<'a>> {
    keyword("priority")
        .then(text::inline_whitespace().at_least(1))
        .ignore_then(
            text::int(10)
                .try_map(|s: &str, span| {
                    s.parse()
                        .map_err(|e| Rich::custom(span, format!("invalid priority: {e}")))
                })
                .labelled("priority value"),
        )
        .labelled("priority")
}

fn route<'a>(default_priority: u32) -> impl Parser<'a, &'a str, StaticRoute, Extra<'a>> {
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
        .map(move |((pattern, action), priority)| StaticRoute {
            pattern,
            action,
            priority: priority.unwrap_or(default_priority),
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
            route(default_priority).map(Some),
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

// Renders a parse error: the line number and message, then the source line,
// cut to a window around the error, with a caret under the error's first
// character.
//
// Example output:
//   line 3: expected action
//     ipn:*.*.* Broken
//               ^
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
    routes(default_priority)
        .parse(&input)
        .into_result()
        .map_err(|errors| {
            let starts = line_starts(&input);
            LoadError::Parse {
                path: routes_file.to_path_buf(),
                errors: errors
                    .iter()
                    .map(|e| format_error(&input, &starts, e))
                    .collect::<Vec<_>>()
                    .join("\n"),
            }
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
        // All-caps
        let routes = parse_ok("ipn:*.*.* VIA ipn:0.1.0");
        assert!(matches!(routes[0].action, RouteAction::Via(_)));

        let routes = parse_ok("ipn:99.*.* DROP");
        assert!(matches!(routes[0].action, RouteAction::Drop(None)));

        let routes = parse_ok("dtn://**/** REFLECT");
        assert!(matches!(routes[0].action, RouteAction::Reflect));

        let routes = parse_ok("ipn:*.*.* via ipn:0.1.0 PRIORITY 42");
        assert_eq!(routes[0].priority, 42);

        // Mixed case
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
        let formatted = format_error(input, &line_starts(input), &errors[0]);

        // Should include line number, source context, and caret
        assert!(
            formatted.contains("line 1"),
            "Should include line number, got: {formatted}"
        );
        assert!(
            formatted.contains("Broken"),
            "Should include source context, got: {formatted}"
        );
        assert!(
            formatted.contains('^'),
            "Should include caret indicator, got: {formatted}"
        );
    }

    #[test]
    fn multiline_error_shows_correct_line() {
        let input = "ipn:*.*.* via ipn:0.1.0\nBroken line here\nipn:2.*.* drop";
        let result = routes(DEFAULT_PRIORITY).parse(input).into_result();
        let errors = result.unwrap_err();
        let formatted = format_error(input, &line_starts(input), &errors[0]);

        assert!(
            formatted.contains("line 2"),
            "Should point to line 2, got: {formatted}"
        );
        assert!(
            formatted.contains("Broken line here"),
            "Should show the offending line, got: {formatted}"
        );
    }

    // An error past column 65,535, which a format width cannot reach, is
    // rendered with the source line cut to a window around the caret.
    #[test]
    fn an_error_far_along_a_long_line_is_rendered() {
        let input = format!("ipn:*.*.* via ipn:0.1.0{}priority x", " ".repeat(70_000));
        let errors = routes(DEFAULT_PRIORITY)
            .parse(input.as_str())
            .into_result()
            .unwrap_err();
        assert!(errors[0].span().start > 65_535);
        let formatted = format_error(&input, &line_starts(&input), &errors[0]);
        let lines: Vec<_> = formatted.lines().collect();
        let caret = lines[2].chars().count() - 1;
        assert_eq!(
            lines[1].chars().nth(caret),
            input[errors[0].span().start..].chars().next(),
            "{formatted}"
        );
        assert!(lines[1].len() < 200, "{}", lines[1].len());
    }

    // Lines end where the grammar ends them, so a CR-only file reports the
    // line the error is on.
    #[test]
    fn a_cr_only_file_reports_the_right_line() {
        let input = "ipn:*.*.* via ipn:0.1.0\ripn:*.*.* Broken\r";
        let errors = routes(DEFAULT_PRIORITY)
            .parse(input)
            .into_result()
            .unwrap_err();
        let formatted = format_error(input, &line_starts(input), &errors[0]);
        let lines: Vec<_> = formatted.lines().collect();
        assert_eq!(lines[1], "  ipn:*.*.* Broken", "{formatted}");
        assert!(lines[0].starts_with("line 2: "), "{formatted}");
    }
}
