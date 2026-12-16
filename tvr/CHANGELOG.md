# Changelog

All notable changes to `hardy-tvr` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- The `log-format` config key (`HARDY_TVR_LOG_FORMAT`) selects the console log layout: `pretty` (default), the existing coloured text on stdout, or `json`, one JSON object per event on stderr with `timestamp`, `level`, `target`, `message` and the event's fields as top-level keys. The key exists in builds with the `otel` feature; without it the key is ignored, as any unknown key is.

### Changed
- The configuration file in use is logged at info, as `loaded configuration` with a `config_file` field, once logging is set up, instead of being printed to stderr before it; with `log-format: json` it is a JSON record like every other line.
- An error that stops the agent after logging is set up is logged at error and the process exits with status 1, instead of the error being returned from `main` and printed to stderr as `Error: …`; with `log-format: json` it is a JSON record like every other line.
- Contact-plan `duration` and `delay` values are parsed with `jiff`, replacing the unmaintained `humantime`. Days and weeks count as 24-hour multiples; months and years, which have no fixed length, are refused.
- A watched contact plan that is deleted keeps the current contacts. A deletion used to withdraw every contact, and so did a file absent for longer than the watcher's debounce. To withdraw them, leave the plan with no contacts: empty, blank, or with every line commented out. A plan missing at startup is logged as a warning, not an error.
- A reload that withdraws every contact because the plan contains none logs a warning naming the file.
- A contact-plan timestamp with an offset other than UTC is converted to UTC without a warning. The conversion keeps the instant.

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
