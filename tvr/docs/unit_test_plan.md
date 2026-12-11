# Unit Test Plan: Time-Variant Routing (TVR)

| Document Info | Details |
| ----- | ----- |
| **Functional Area** | Contact Scheduling (Cron, Parser, Scheduler) |
| **Module** | `hardy-tvr` |
| **Requirements Ref** | [REQ-6](../../docs/requirements.md#req-6-time-variant-routing-api) |
| **Test Suite ID** | UTP-TVR-01 |
| **Version** | 1.0 |

## 1. Introduction

This document details the unit testing strategy for the `hardy-tvr` functional area. This module is responsible for ingesting contact schedules (from files and gRPC sessions), evaluating recurring schedules, and projecting time-variant routes into the BPA.

**Scope:**

* Cron expression parsing, matching, and occurrence finding.

* Contact plan file parsing (actions, schedule types, link properties, validation).

* Scheduler logic: activation, deactivation, event ordering, lazy recurrence, replace diffing, source isolation, and route refcounting.

* **Note:** gRPC session handling and BPA integration are not covered by unit tests. The gRPC service is exercised by the end-to-end integration test (`tests/test_tvr.sh`).

## 2. Requirements Mapping

The following requirements from **[requirements.md](../../docs/requirements.md)** are verified by this plan:

| REQ ID | Description | Mechanism |
| ----- | ----- | ----- |
| **6.1** | Specify start of contact period | `start` field or cron expression |
| **6.2** | Specify duration of contact period | `end` field or `duration` with cron |
| **6.3** | Specify expected bandwidth | `bandwidth` field parsed (not enforced; PeerLinkInfo pending) |
| **6.4** | Specify expected periodicity | Cron expression |
| **6.6** | Updatable without restart | File hot-reload + TVR gRPC service |

## 3. Unit Test Cases

### 3.1 Cron Parsing — 5-Field (REQ-6.4)

*Objective: Verify parsing of standard 5-field cron expressions into correct bitsets.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Every Minute** | Wildcard in all fields. | `src/cron.rs` | `* * * * *` | All minute bits set; second defaults to bit 0. |
| **Specific Values** | Fixed minute and hour. | `src/cron.rs` | `0 8 * * *` | minute = bit 0, hour = bit 8. |
| **Range** | Weekday business hours. | `src/cron.rs` | `0 9-17 * * 1-5` | hour bits 9–17, dow bits 1–5. |
| **Step** | Every 15 minutes. | `src/cron.rs` | `*/15 * * * *` | minute bits 0, 15, 30, 45. |
| **Range with Step** | Even hours 8–18. | `src/cron.rs` | `0 8-18/2 * * *` | hour bits 8, 10, 12, 14, 16, 18. |
| **List** | Two specific minutes. | `src/cron.rs` | `0,30 * * * *` | minute bits 0 and 30. |

### 3.2 Cron Parsing — 6-Field with Seconds (REQ-6.1)

*Objective: Verify parsing of 6-field cron expressions with second granularity.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Seconds Field** | Specific second, minute, hour. | `src/cron.rs` | `30 0 8 * * *` | second = bit 30, minute = bit 0, hour = bit 8. |
| **Every 10 Seconds** | Step in seconds field. | `src/cron.rs` | `*/10 * * * * *` | second bits 0, 10, 20, 30, 40, 50. |

### 3.3 Cron Parsing — Named Values (REQ-6.4)

*Objective: Verify named weekday and month aliases.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Named Weekdays** | Range of named days. | `src/cron.rs` | `0 9 * * MON-FRI` | dow bits 1–5. |
| **Named Weekday List** | Comma-separated days. | `src/cron.rs` | `0 9 * * MON,WED,FRI` | dow bits 1, 3, 5. |
| **Case Insensitive** | Lowercase vs uppercase. | `src/cron.rs` | `mon-fri` vs `MON-FRI` | Identical dow bits. |
| **Named Sunday** | SUN maps to bit 0. | `src/cron.rs` | `0 0 * * SUN` | dow = bit 0. |
| **Named Months** | Range of named months. | `src/cron.rs` | `0 8 * MAR-OCT *` | month bits 3–10. |
| **Named Month List** | Comma-separated months. | `src/cron.rs` | `0 8 * JAN,JUN,DEC *` | month bits 1, 6, 12. |
| **Sunday Alias (7)** | Numeric 7 folds to bit 0. | `src/cron.rs` | `0 0 * * 7` | Same as `0 0 * * 0`. |

### 3.4 Cron Parsing — Shortcuts (REQ-6.4)

*Objective: Verify `@` shortcut expansion.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **@daily** | Midnight every day. | `src/cron.rs` | `@daily` | second=0, minute=0, hour=0, all dom/month/dow. |
| **@midnight** | Alias for @daily. | `src/cron.rs` | `@midnight` | Identical to `@daily`. |
| **@hourly** | Top of every hour. | `src/cron.rs` | `@hourly` | minute=0, all hours. |
| **@weekly** | Sunday midnight. | `src/cron.rs` | `@weekly` | dow = Sunday only. |
| **@monthly** | 1st of every month. | `src/cron.rs` | `@monthly` | dom = bit 1, all months. |
| **@yearly** | Jan 1st midnight. | `src/cron.rs` | `@yearly` | dom = bit 1, month = January. |
| **@annually** | Alias for @yearly. | `src/cron.rs` | `@annually` | Identical to `@yearly`. |
| **Unknown Shortcut** | Reject invalid shortcut. | `src/cron.rs` | `@every`, `@secondly` | Error. |

### 3.5 Cron Parsing — Validation

*Objective: Verify rejection of malformed cron expressions.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Invalid Field Count** | Too few or too many fields. | `src/cron.rs` | `* * *`, `* * * * * * *` | Error. |
| **Out of Range** | Values exceeding field bounds. | `src/cron.rs` | `60 * * * *`, `* 24 * * *`, etc. | Error. |
| **Empty Range** | End < start. | `src/cron.rs` | `* * * * 5-3` | Error. |
| **Zero Step** | Step of 0. | `src/cron.rs` | `*/0 * * * *` | Error. |

### 3.6 Cron Matching

*Objective: Verify O(1) bitset matching against specific datetimes.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Matches Specific** | Exact match and non-match. | `src/cron.rs` | `0 8 * * *` vs 08:00, 08:01, 07:00 | true, false, false. |
| **Matches with Seconds** | 6-field match at :30. | `src/cron.rs` | `30 0 8 * * *` vs 08:00:30, 08:00:00 | true, false. |
| **Matches Weekday** | Weekday filter. | `src/cron.rs` | `0 9 * * MON-FRI` vs Friday, Saturday | true, false. |

### 3.7 Cron next_after / prev_before

*Objective: Verify lazy occurrence finding for scheduler integration.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Same Minute** | At exact match time. | `src/cron.rs` | `0 8` at 08:00 | 08:00 (same). |
| **Later Today** | Next match later in day. | `src/cron.rs` | `30 8` at 08:00 | 08:30. |
| **Tomorrow** | Wraps to next day. | `src/cron.rs` | `0 8` at 09:00 | Next day 08:00. |
| **Skips Weekend** | Weekday-only expression. | `src/cron.rs` | `0 9 * * 1-5` on Friday after 09:00 | Monday 09:00. |
| **Month Rollover** | Wraps to next month. | `src/cron.rs` | `0 0 1 * *` on Mar 2 | Apr 1. |
| **With Seconds** | Second-granularity. | `src/cron.rs` | `*/30 * * * * *` at 08:00:01 | 08:00:30. |
| **Prev Same Minute** | At exact match time. | `src/cron.rs` | `0 8` at 08:00 | 08:00 (same). |
| **Prev Earlier Today** | Previous match earlier in day. | `src/cron.rs` | `0 8` at 09:00 | 08:00. |
| **Prev Yesterday** | Wraps to previous day. | `src/cron.rs` | `0 8` at 07:00 | Previous day 08:00. |
| **Prev Skips Weekend** | Weekday-only backwards. | `src/cron.rs` | `0 17 * * MON-FRI` on Sunday | Previous Friday 17:00. |
| **Prev With Seconds** | Second-granularity backwards. | `src/cron.rs` | `*/30 * * * * *` at 08:00:29 | 08:00:00. |

### 3.8 Cron Display

*Objective: Verify original expression is preserved for display.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Preserves Source** | Display round-trips. | `src/cron.rs` | `*/15 8-17 * * MON-FRI` | Same string. |
| **Preserves Shortcut** | Shortcut round-trips. | `src/cron.rs` | `@daily` | `@daily`. |

### 3.9 Contact Plan Parser — Actions (REQ-6.1)

*Objective: Verify parsing of contact actions and basic syntax.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Simple Via** | Forward to next-hop. | `src/parser/mod.rs` | `ipn:2.*.* via ipn:2.1.0` | `Action::Via(ipn:2.1.0)`. |
| **Simple Drop** | Discard with default reason. | `src/parser/mod.rs` | `ipn:2.*.* drop` | `Action::Drop(None)`. |
| **Drop with Reason** | Discard with explicit reason. | `src/parser/mod.rs` | `ipn:2.*.* drop 6` | `Action::Drop(Some(6))`. |
| **Via with Priority** | Action with priority field. | `src/parser/mod.rs` | `ipn:2.*.* via ipn:2.1.0 priority 50` | Priority = 50. |
| **Reflect Not Supported** | Reject reflect action. | `src/parser/mod.rs` | `ipn:2.*.* reflect` | Error. |

### 3.10 Contact Plan Parser — One-Shot Schedule (REQ-6.1, 6.2)

*Objective: Verify parsing of fixed time window contacts.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Start and End** | Full time window. | `src/parser/mod.rs` | `... start <t1> end <t2>` | `Schedule::OneShot { start, end }`. |
| **Start Only** | Open-ended start. | `src/parser/mod.rs` | `... start <t1>` | `Schedule::OneShot { start, end: None }`. |
| **End Only** | Open-ended end. | `src/parser/mod.rs` | `... end <t2>` | `Schedule::OneShot { start: None, end }`. |
| **End Before Start** | Invalid window. | `src/parser/mod.rs` | `... start <t2> end <t1>` | `'end' must be after 'start'`. |
| **End Equal to Start** | Empty window. | `src/parser/mod.rs` | `... start <t> end <t>` | `'end' must be after 'start'`. |
| **With Bandwidth** | One-shot with link properties. | `src/parser/mod.rs` | `... start <t> end <t> bandwidth 256K` | Parsed bandwidth. |
| **Scheduled Drop** | Drop action with time window. | `src/parser/mod.rs` | `... drop start <t1> end <t2>` | `Action::Drop` + `Schedule::OneShot`. |
| **Drop with Reason and Schedule** | Full drop specification. | `src/parser/mod.rs` | `... drop 6 start <t1> end <t2>` | Both reason and schedule. |

### 3.11 Contact Plan Parser — Recurring Schedule (REQ-6.1, 6.2, 6.4)

*Objective: Verify parsing of cron-based recurring contacts.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Cron + Duration** | Basic recurring contact. | `src/parser/mod.rs` | `... cron "0 8 * * *" duration 90m` | `Schedule::Recurring { cron, duration }`. |
| **With Until** | Bounded recurrence. | `src/parser/mod.rs` | `... cron "..." duration 90m until <t>` | `until` field set. |
| **With Bandwidth and Priority** | Full recurring specification. | `src/parser/mod.rs` | `... cron "..." duration 90m bandwidth 1G priority 50` | All fields parsed. |
| **Invalid Cron** | Malformed cron expression. | `src/parser/mod.rs` | `... cron "bad"` | Error. |
| **Cron Without Duration** | Missing required duration. | `src/parser/mod.rs` | `... cron "0 8 * * *"` | `'cron' requires a 'duration' field`. |
| **Duration Without Cron** | Orphaned duration field. | `src/parser/mod.rs` | `... duration 90m` | `'duration' requires a 'cron' field`. |
| **Mixed Oneshot/Recurring** | Conflicting schedule types. | `src/parser/mod.rs` | `... start <t> cron "..." duration 90m` | `cannot mix one-shot (start/end) and recurring (cron/duration) fields`. |
| **Until Without Cron** | Orphaned until field, alone or beside `start` or `end`. | `src/parser/mod.rs` | `... until <t>`; `... start <t> until <t>`; `... end <t> until <t>` | `'until' requires a 'cron' field` each time. |

### 3.12 Contact Plan Parser — Duration Formats (REQ-6.2)

*Objective: Verify duration-string parsing.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Minutes** | Plain minutes. | `src/parser/mod.rs` | `duration 90m` | 90 minutes. |
| **Hours** | Plain hours. | `src/parser/mod.rs` | `duration 2h` | 2 hours. |
| **Compound** | Mixed units. | `src/parser/mod.rs` | `duration 1h30m` | 90 minutes. |
| **HMS** | Hours, minutes, seconds. | `src/parser/mod.rs` | `duration 2h30m15s` | 2h 30m 15s. |
| **Invalid (No Unit)** | Bare number. | `src/parser/mod.rs` | `duration 90` | Error. |
| **Zero Duration** | Logically invalid. | `src/parser/mod.rs` | `duration 0s` | Error. |

### 3.13 Contact Plan Parser — Link Properties (REQ-6.3)

*Objective: Verify bandwidth and delay parsing with SI and duration units.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Bandwidth Bare Number** | Raw bps value. | `src/parser/mod.rs` | `bandwidth 1000000` | 1,000,000 bps. |
| **Bandwidth SI Suffixes** | K, M, G, T. | `src/parser/mod.rs` | `256K`, `1M`, `10G`, `1T` | Correct bps values. |
| **Bandwidth Long Suffixes** | Kbps, Mbps, etc. | `src/parser/mod.rs` | `256Kbps`, `10Gbps` | Same as short form. |
| **Bandwidth Case Insensitive** | Mixed case. | `src/parser/mod.rs` | `256k`, `10g`, `1GBPS` | Correct bps values. |
| **Delay Duration Units** | Various delay units. | `src/parser/mod.rs` | `500ms`, `1s`, `250us`, `4m` | Correct microsecond values. |
| **All Link Properties** | Combined bandwidth + delay. | `src/parser/mod.rs` | `... bandwidth 10G delay 500ms` | Both fields set. |

### 3.14 Contact Plan Parser — File Format and Diagnostics

*Objective: Verify multi-line file parsing, comments, field ordering, and the diagnostics a refused plan produces.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Fields Any Order** | Priority before action args. | `src/parser/mod.rs` | Various orderings | Identical parsed contact. |
| **Comments** | Lines starting with `#`. | `src/parser/mod.rs` | `# comment\n<contact>` | Comment skipped. |
| **Blank Lines** | Empty and whitespace-only lines. | `src/parser/mod.rs` | Mixed blanks + contacts | Blanks skipped. |
| **Multiple Contacts** | Multi-line file. | `src/parser/mod.rs` | Two contact lines | Two parsed contacts. |
| **Mixed with Comments** | Realistic file layout. | `src/parser/mod.rs` | Comments, blanks, contacts | Only contacts parsed. |
| **Duplicate Priority** | Repeated field. | `src/parser/mod.rs` | `... priority 10 priority 20` | `duplicate 'priority' field`, caret on the second. |
| **Duplicate Start** | Repeated field. | `src/parser/mod.rs` | `... start <t1> start <t2>` | `duplicate 'start' field`, caret on the second. |
| **Duplicate Bandwidth** | Repeated field named by its keyword. | `src/parser/mod.rs` | `... bandwidth 1M bandwidth 2M` | `duplicate 'bandwidth' field`. |
| **Repeat Reported Once** | Repeats with a refused value, either first, and three repeats. | `src/parser/mod.rs` | `priority 10 priority 99999999999`; `priority 99999999999 priority 10`; `priority 1 priority 2 priority 3` | The refusal and one duplicate, each time; one duplicate. |
| **Invalid Inputs** | Various malformed lines. | `src/parser/mod.rs` | Empty pattern, bad EID, etc. | Error. |
| **Useful Error Messages** | Error includes line:column. | `src/parser/mod.rs` | Various invalid inputs | Caret-annotated error. |
| **Multiline Error Location** | Error on line > 1. | `src/parser/mod.rs` | Error on second line | Correct line number. |
| **Field Value Diagnostics** | Each refused value names its field. | `src/parser/mod.rs` | Bad pattern, next hop, reason code, priority, timestamp, timestamp past year 9999 in UTC, cron, duration, bandwidth, delay | The field's own message, caret on the value. |
| **Every Refusal Reported** | Several bad values in one plan. | `src/parser/mod.rs` | Two bad fields on line 1, one on line 2 | One error per value, in order. |
| **Schedule Rule Diagnostics** | Rules broken by valid values. | `src/parser/mod.rs` | `cron` without `duration`; `end` before `start` | The rule's own message. |
| **Link Refusal Keeps Schedule Rules** | A refused bandwidth beside a broken schedule. | `src/parser/mod.rs` | `bandwidth 10X cron "…"` | The refusal and the schedule rule. |
| **Refused Schedule Value** | A refused schedule field beside fields the schedule rules would refuse without it. | `src/parser/mod.rs` | `start notatime` with `end`, `cron` and `duration`; `start notatime` with `until` | The refusal alone. |
| **Value Labels** | A value the grammar cannot read. | `src/parser/mod.rs` | `priority x`; an unquoted cron expression | `expected inline whitespace, or priority value`; `… or cron expression`. |
| **Refused Reason Code** | The drop action with a refused reason. | `src/parser/mod.rs` | `drop 255`; `drop` | No action; `Drop(None)`. |
| **Message Texts** | The field messages as literals. | `src/parser/mod.rs` | One bad value for six fields | Each message names its field. |
| **Long Line** | An error past column 65,535. | `src/parser/mod.rs` | A 70,000-character line with a bad bandwidth | One diagnostic, the line cut to a window, the caret on the value. |
| **Caret in Characters** | A multibyte character before the error. | `src/parser/mod.rs` | `bandwidth é10 delay 1X` | The caret under the delay's value. |
| **CR-Only Plan** | Lines ended by CR alone. | `src/parser/mod.rs` | Two CR-ended lines, the second bad | The whole diagnostic: `line 2`, that line alone, the caret. |
| **CR LF Plan** | Lines ended by CR LF. | `src/parser/mod.rs` | Three CR LF-ended lines, the third bad | The whole diagnostic, `line 3`. |
| **Line Terminators** | Each terminator the grammar ends a line on. | `src/parser/mod.rs` | `line_starts` on LF, CR, CR LF, VT, FF, NEL, LS and PS; LF CR; CR CR LF | One line break each, CR LF counted once. |
| **Message Cut** | A message at and past the cut. | `src/parser/mod.rs` | 200 and 201 characters; 201 two-byte characters | Whole; the first 200 characters and `...`. |
| **Long Token** | A cron, duration and delay token of 5,000 characters. | `src/parser/mod.rs` | `cron "@x…"`; `duration 1hx…`; `delay 1hx…` | The message cut to 200 characters and `...`. |
| **Diagnostics Capped** | Refusals at and past the cap. | `src/parser/mod.rs` | 20 bad lines; 21 bad lines | 20 diagnostics; 20 diagnostics and `... and 1 more`. |
| **Schedule Rules** | Each broken combination of schedule fields, without a parser. | `src/contacts.rs` | None; cron alone; duration alone; until alone, with start, with end; end before start; start with cron | `Permanent`, then each rule's `ScheduleError`. |
| **Schedules Within the Rules** | Fields that form a schedule, without a parser. | `src/contacts.rs` | start and end; cron and duration | `OneShot`; `Recurring`. |
| **Whole Keyword** | A word that starts with a keyword. | `src/parser/mod.rs` | `ipn:1.*.* dropped`; `DROP` | The caret on the word's start; the keyword in any case. |
| **One Caret per EID Diagnostic** | A bad EID pattern. | `src/parser/mod.rs` | `notapattern via ipn:2.1.0` | Three lines, one caret. |
| **Value Variants** | Typed refusal per field. | `src/parser/value.rs` | One bad value per field, and a timestamp past year 9999 in UTC | The field's `ValueError` variant. |
| **Value Message Texts** | Every `ValueError` text. | `src/parser/value.rs` | One refusal per variant, both `BandwidthError`s | Each text as a literal. |
| **UTC Timestamps** | A timestamp with an offset. | `src/parser/value.rs` | `2026-03-27T10:00:00+02:00` | The same instant, in UTC. |
| **Bandwidth Message** | A bandwidth refusal. | `src/parser/value.rs` | `10X`; a value that overflows | `Invalid` and `Overflow`, without the token. |
| **Unlabelled Keyword** | A keyword parser with no label. | `src/parser/mod.rs` | `xyz` for `drop` | `found end of input expected 'drop'`. |
| **Quoted String Line End** | A cron string with a CR inside it. | `src/parser/mod.rs` | `cron "0 8\r* * *"` | The whole diagnostic: a parse error at the CR, shown as `\r`, not a cron error. |
| **Escaped Line Terminator** | A found line terminator. | `src/parser/mod.rs` | `via` then LF; LS inside a quoted cron expression | `found '\n'` in three lines; `found '\u{2028}'`. |
| **Escaped Control Character** | ESC in a next hop. | `src/parser/mod.rs` | `via ipn:2.1.0<ESC> bandwidth 10X` | `\u{1b}` in the message and on the line; the next caret on its character. |
| **Tab on the Line** | Tabs before the caret. | `src/parser/mod.rs` | Fields separated by tabs | Each tab shown as a space, the caret under the value. |
| **Rendered Diagnostic** | The whole rendering of one diagnostic. | `src/parser/mod.rs` | A line whose bad value is past the window | Three lines: the message, the line cut on the left with `...`, the caret. |

### 3.15 Scheduler — Permanent Contacts (REQ-6.1)

*Objective: Verify immediate activation of contacts with no schedule.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Activates Immediately** | Permanent contact → route op. | `src/scheduler.rs` | Permanent contact | `AddRoute` emitted. |
| **Explicit Priority** | Priority override applied. | `src/scheduler.rs` | Permanent, priority 50 | Route uses priority 50. |

### 3.16 Scheduler — One-Shot Contacts (REQ-6.1, 6.2)

*Objective: Verify event scheduling for fixed time windows.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Future Schedules Events** | Start in future → two events. | `src/scheduler.rs` | start > now | Activate + Deactivate events in timeline. |
| **Active Now** | Window spans now → immediate. | `src/scheduler.rs` | start < now < end | `AddRoute` emitted; Deactivate scheduled. |
| **Past Skipped** | Expired window → skipped. | `src/scheduler.rs` | end < now | No events, skipped count incremented. |
| **No Start** | Open-ended start → immediate. | `src/scheduler.rs` | start = None, end set | `AddRoute` emitted; Deactivate at end. |
| **No End** | Open-ended end → no deactivate. | `src/scheduler.rs` | start = None, end = None | `AddRoute` emitted; no Deactivate. |

### 3.17 Scheduler — Event Ordering (REQ-6.1)

*Objective: Verify correct temporal ordering of events.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Events Fire in Order** | Multiple contacts, ordered. | `src/scheduler.rs` | Two one-shot contacts | Events fire by timestamp. |
| **Deactivate Before Activate** | Same-time tie-breaking. | `src/scheduler.rs` | End of A = Start of B | Deactivate A fires before Activate B. |

### 3.18 Scheduler — Recurring Contacts (REQ-6.1, 6.2, 6.4)

*Objective: Verify lazy recurrence expansion and re-scheduling.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Schedules Next Occurrence** | Future cron match. | `src/scheduler.rs` | Recurring, now before first match | Activate event at next cron match. |
| **Active at Startup** | Currently in active window. | `src/scheduler.rs` | prev_before(now) + duration > now | `AddRoute` emitted; Deactivate for remainder. |
| **Reschedules After Deactivate** | Next pair after window ends. | `src/scheduler.rs` | Process deactivate event | New Activate + Deactivate scheduled. |
| **Respects Until** | No rescheduling past until. | `src/scheduler.rs` | until < next occurrence | No further events after until. |

### 3.19 Scheduler — Replace and Diff (REQ-6.6)

*Objective: Verify content-based diffing for hot-reload.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Replace Computes Diff** | Add new, keep unchanged, remove old. | `src/scheduler.rs` | Replace with overlapping set | Correct added/removed/unchanged counts. |

### 3.20 Scheduler — Source Isolation and Cleanup

*Objective: Verify per-source contact management and crash cleanup.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Withdraw Removes All** | Source withdrawal. | `src/scheduler.rs` | Withdraw source | All contacts from source removed. |
| **Sources Are Isolated** | Cross-source independence. | `src/scheduler.rs` | Withdraw source A | Source B contacts unaffected. |

### 3.21 Scheduler — Route Refcounting

*Objective: Verify deduplication of identical routes from multiple sources.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Dedup Same Route** | Two sources, same route identity. | `src/scheduler.rs` | Two identical permanent contacts | Single `AddRoute`; `RemoveRoute` only after both withdrawn. |
| **Remove Matches by Content** | Content-based (not identity-based) matching. | `src/scheduler.rs` | Remove by contact value | Correct contact removed. |

### 3.22 Proto Conversion — Timestamps

*Objective: Verify conversion from `prost_types::Timestamp` to `time::OffsetDateTime`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Valid UTC Timestamp** | Standard Unix epoch seconds. | `src/server.rs` | `{ seconds: 1774857600, nanos: 0 }` | `2026-03-27T08:00:00Z`. |
| **With Nanoseconds** | Sub-second precision preserved. | `src/server.rs` | `{ seconds: 0, nanos: 500_000_000 }` | 500ms after epoch. |
| **Negative Seconds** | Pre-epoch timestamp. | `src/server.rs` | `{ seconds: -1, nanos: 0 }` | `1969-12-31T23:59:59Z`. |
| **Out-of-Range** | Beyond representable range. | `src/server.rs` | `{ seconds: i64::MAX, nanos: 0 }` | `Err(InvalidArgument)`. |

### 3.23 Proto Conversion — Durations

*Objective: Verify conversion from `prost_types::Duration` to `std::time::Duration`.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Valid Duration** | Simple positive duration. | `src/server.rs` | `{ seconds: 90, nanos: 0 }` | 90s. |
| **With Nanoseconds** | Sub-second precision. | `src/server.rs` | `{ seconds: 1, nanos: 500_000_000 }` | 1.5s. |
| **Negative Seconds** | Reject negative seconds. | `src/server.rs` | `{ seconds: -1, nanos: 0 }` | `Err(InvalidArgument)`. |
| **Negative Nanos** | Reject negative nanos. | `src/server.rs` | `{ seconds: 0, nanos: -1 }` | `Err(InvalidArgument)`. |
| **Nanos Overflow** | Reject nanos > 999_999_999. | `src/server.rs` | `{ seconds: 0, nanos: 1_000_000_000 }` | `Err(InvalidArgument)`. |

### 3.24 Proto Conversion — Contacts

*Objective: Verify conversion from proto `Contact` messages to internal `Contact` structs.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Valid Via** | Forward action with EID. | `src/server.rs` | `{ eid_pattern: "ipn:2.*.*", via: "ipn:2.1.0" }` | `Action::Via(ipn:2.1.0)`. |
| **Valid Drop** | Drop with reason code. | `src/server.rs` | `{ eid_pattern: "ipn:2.*.*", drop: { reason_code: 6 } }` | `Action::Drop(Some(6))`. |
| **Drop Zero Reason** | Zero reason = no reason. | `src/server.rs` | `{ drop: { reason_code: 0 } }` | `Action::Drop(None)`. |
| **Missing Action** | No action oneof set. | `src/server.rs` | `{ eid_pattern: "ipn:2.*.*" }` | `Err(InvalidArgument)`. |
| **Invalid EID Pattern** | Malformed pattern string. | `src/server.rs` | `{ eid_pattern: "bad" }` | `Err(InvalidArgument)`. |
| **Invalid Next-Hop EID** | Malformed via EID. | `src/server.rs` | `{ eid_pattern: "ipn:2.*.*", via: "bad" }` | `Err(InvalidArgument)`. |
| **Permanent (No Schedule)** | No schedule oneof set. | `src/server.rs` | `{ ..., no schedule }` | `Schedule::Permanent`. |
| **OneShot** | Start and end timestamps. | `src/server.rs` | `{ ..., one_shot: { start, end } }` | `Schedule::OneShot { start, end }`. |
| **OneShot End Before Start** | Invalid window. | `src/server.rs` | `{ ..., one_shot: { start: t2, end: t1 } }` | `Err(InvalidArgument)`. |
| **Recurring** | Cron + duration. | `src/server.rs` | `{ ..., recurring: { cron, duration } }` | `Schedule::Recurring { ... }`. |
| **Recurring Invalid Cron** | Malformed cron expression. | `src/server.rs` | `{ ..., recurring: { cron: "bad" } }` | `Err(InvalidArgument)`. |
| **Recurring Missing Duration** | Cron without duration. | `src/server.rs` | `{ ..., recurring: { cron: "0 8 * * *" } }` | `Err(InvalidArgument)`. |
| **Recurring Zero Duration** | Duration = 0. | `src/server.rs` | `{ ..., recurring: { cron: "...", duration: 0 } }` | `Err(InvalidArgument)`. |
| **With Priority** | Priority override set. | `src/server.rs` | `{ ..., priority: 50 }` | `priority = Some(50)`. |
| **With Link Properties** | Bandwidth and delay. | `src/server.rs` | `{ ..., bandwidth_bps: 10G, delay_us: 500000 }` | Fields set. |

### 3.25 Configuration Loading

*Objective: Verify config loading, multi-format support, env override, and validation.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Default Config (CFG-01)** | Verify valid defaults when no config provided. | `src/config.rs` | Empty config file. | Valid config: `bpa_address = "http://[::1]:50051"`, `agent_name = "hardy-tvr"`, `priority = 100`. |
| **Multi-Format Parsing (CFG-02)** | Verify that YAML, TOML, and JSON config files all override defaults correctly. | `src/config.rs` | Valid config in each format. | Config struct matches file values. |
| **Env Override (CFG-03)** | Verify environment variables take precedence over config file values. | `src/config.rs` | File + env `HARDY_TVR_LOG_LEVEL`. | Env var wins. |

Additional validation tests cover: missing config file → error, invalid log level, malformed YAML/TOML, unknown fields ignored, contact plan path, watch disabled, and priority zero.

### 3.26 Contact Plan Reload (REQ-6.6)

*Objective: Verify that a watched reload never withdraws contacts on a missing or bad file, that an empty file withdraws them, and that a load at startup with a missing or bad file installs nothing.*

| Test Scenario | Description | Source File | Input | Expected Output |
| ----- | ----- | ----- | ----- | ----- |
| **Parse Error Keeps Contacts** | Reload a plan that fails to parse. | `src/contact_plan.rs` | Installed contact, then `via Broken` | No route withdrawn. |
| **Read Error Keeps Contacts** | Reload a plan that cannot be read. | `src/contact_plan.rs` | Installed contact, then non-UTF-8 bytes | No route withdrawn. |
| **Deleted Plan Keeps Contacts** | Reload after the file is deleted. | `src/contact_plan.rs` | Installed contact, then file removed | No route withdrawn. |
| **Empty Plan Withdraws** | Reload an empty file. | `src/contact_plan.rs` | Installed contact, then an empty file | Route withdrawn; restoring the file re-installs it. |
| **Default Priority Named** | Reload a plan that names the default priority the contact used. | `src/contact_plan.rs` | Installed contact, then the same contact with `priority` set to the default | No route withdrawn or re-added. |
| **Missing Plan At Startup** | Load at startup with no file. | `src/contact_plan.rs` | No file | No route installed. |
| **Parse Error At Startup** | Load at startup a plan that fails to parse. | `src/contact_plan.rs` | `via Broken` | No route installed. |

## 4. Execution & Pass Criteria

* **Command:** `cargo test -p hardy-tvr`

* **Pass Criteria:** All tests listed above must return `ok`.

* **Coverage Target:** > 80% line coverage for `src/cron.rs`, `src/parser/`, and `src/scheduler.rs`.
