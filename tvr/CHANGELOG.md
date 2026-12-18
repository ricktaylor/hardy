# Changelog

All notable changes to `hardy-tvr` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- With the `otel` feature, the OTLP exporters reach an `https` collector over TLS. They trust the certificates in the PEM file named by `OTEL_EXPORTER_OTLP_CERTIFICATE` (or, for one signal, `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_CERTIFICATE`), and otherwise the platform's root certificates. A certificate file that cannot be loaded is a startup error naming the variable.

### Changed
- The `otel` feature is on by default, as it is for `hardy-bpa-server`: the agent exports traces, metrics, and logs over OTLP/gRPC to `OTEL_EXPORTER_OTLP_ENDPOINT`, or to `localhost:4317` when that is unset, and the `metrics` macros record through OTLP instead of being discarded. Without a collector, export failures during the run are not logged; a failed final metrics export at exit is logged only when an `OTEL_EXPORTER_OTLP_*ENDPOINT` variable is set. Exit waits while the final exports are retried, or until they time out against a collector that never answers. A malformed endpoint variable, such as one that is not a URI, is a startup error naming the setting. Build with `--no-default-features` for console logging only.
- Contact-plan `duration` and `delay` values are parsed with `jiff`, replacing the unmaintained `humantime`. Days and weeks count as 24-hour multiples; months and years, which have no fixed length, are refused.
- A watched contact plan that is deleted keeps the current contacts. A deletion used to withdraw every contact, and so did a file absent for longer than the watcher's debounce. To withdraw them, leave the plan with no contacts: empty, blank, or with every line commented out. A plan missing at startup is logged as a warning, not an error.
- A reload that withdraws every contact because the plan contains none logs a warning naming the file.
- A contact-plan timestamp with an offset other than UTC is converted to UTC without a warning. The conversion keeps the instant.
- Logging is set up by `hardy-otel` in every build: `log-level` is parsed by its `LogLevel`, and the console-only subscriber used without the `otel` feature is its `init`. Configuration files are unchanged. A refused `log-level` is reported as `invalid log level '<value>'` followed by the accepted values, and a serialized `log-level` is the lowercase name (`info` where it was `INFO`). In every build, the console turns off `reqwest`, `tonic`, `tower`, `h2` and `hyper_util` unless `RUST_LOG` names them.

### Fixed
- A watched contact plan that fails to read or parse on reload keeps the current contacts. Previously the error became an empty plan, so one bad edit withdrew every contact.
- An edit that only names the default priority on a contact, or drops it, no longer withdraws and re-adds the contact's route.
- A reload that finds the scheduler stopped is not counted as a success.
- A refused contact-plan value is reported with the field's own message. For a next hop, priority, timestamp, cron expression, bandwidth or delay the caret was already on the value, but the message was the parser's generic `expected <field> value`. A bad EID pattern or duration, and a broken schedule rule such as `'end' must be after 'start'`, were reported as `found '…' expected contact` at the start of the line. A repeated field is now reported at the repeat rather than at the start of the field list, and a repeated bandwidth is named `'bandwidth'` (it was `'bps'`). Each line's refused values are all reported, until the parser meets a line it cannot read at all. A message is cut to 200 characters, and an EID parser's message to its first line.
- A contact-plan diagnostic shows its line cut to a window around the caret, and counts the caret in characters, so a multibyte character earlier on the line no longer shifts it. An error past column 65,535 used to panic while its caret was built, and the panic aborted the process. A plan whose lines end in a carriage return alone, or another line separator the parser accepts, reports the right line number, where it used to show the whole file as line 1. A plan reports at most 20 diagnostics and counts the rest. A refused bandwidth, delay or priority no longer hides a broken schedule rule on the same line, and a field repeated with a refused value is reported as repeated. A quoted cron expression stops at any line terminator the parser accepts, so an unclosed quote is reported on its own line. A plan with a carriage return or another line terminator inside a quoted cron expression used to parse and is now refused; edit the expression onto one line. A line terminator or other control character in a diagnostic is shown escaped, as `\r` for a carriage return, so each diagnostic is three lines, and a tab on the shown line is a space, so the caret stays under its character.
- A contact-plan timestamp that is past year 9999 once converted to UTC, such as `9999-12-31T23:00:00-05:00`, is refused with its own message. It used to panic, and the panic stopped the process.
- A word that starts with a keyword, such as `dropped`, is reported where the word starts. The schedule rules read `'cron' requires a 'duration' field`, `'duration' requires a 'cron' field` and `'until' requires a 'cron' field`.

## [0.2.0]

### Changed
- Use the shared `hardy-async` file watcher and decouple the watch config from the runtime watch mode.
- Track the `hardy-bpa` routing module restructure (dedicated routing table + fine-grained route actions).
- Raised all internal `hardy-*` dependency requirements to the v0.2.0 release line.
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
