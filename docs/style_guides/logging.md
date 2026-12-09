# Logging Style Guide

**Scope.** What Hardy logs, at which level, and in what shape; read before adding or changing a `tracing` event or span in library or server code. A log has two readers: an operator running a node at the default `info` level, who needs to tell what the node did and why without reading the source, and a developer at `debug`, who needs to follow one bundle or one session through the node. A rule names its source or says "project rule"; a `**Check.**` line is its mechanical check, and a rule without one is verified by reading. Apply the rules to the events you are adding or changing; never sweep a crate's logging. Secrets are covered by C49 in the [code style guide](code.md).

## Levels

| Level | Question it answers | Reader | Examples |
|-------|---------------------|--------|----------|
| `error` | What does an operator have to fix now? | operator, alerting | a storage write failed; the gRPC server stopped; a routes file was refused and no routes are installed |
| `warn` | What is degraded, while the node keeps running? | operator | a session was lost; a routes file was refused and the previous routes kept; a peer is unreachable |
| `info` | What state is the node in? | operator | started; ready; stopping, and each component stopped; session up or closed; CLA registered; recovery finished |
| `debug` | What happened to this bundle or this session? | developer, operator diagnosing | bundle received, forwarded, stored, deleted; contact header refused; transfer refused |
| `trace` | How did the code get there? | developer | a task exited; a frame was written; a message was decoded |

### L1 MUST log at `error!` only a fault that stops the node doing something it has to do, and that needs an operator to act

The OpenTelemetry log data model defines ERROR as "something went wrong". An operator alerts on `error!`, so an `error!` that needs no action is an alert nobody can act on. A failure the node recovers from by itself, or one caused by a peer's input, is not an `error!`.

**Do.** `error!(path = %dir.display(), error = %e, "bundle storage write failed")`

**Don't.** `error!("connect called before on_register!")` for a programming fault that no operator can fix; that is a `debug_assert!` or a returned error.

### L2 MUST log at `warn!` a condition in which the node degrades but continues

OpenTelemetry WARN: "not an error but is likely more important than an informational event". Typical cases: a session lost without a clean termination, a configuration or routes file refused with the previous one kept, a peer unreachable, storage nearing capacity, a setting that is valid but removes a guarantee an operator would otherwise assume (no TLS, storage that does not survive a restart).

### L3 MUST log at `info!` only changes of node state, never one line per bundle

Project rule. The node's state is its lifecycle (start, ready, stopping, stopped), its configuration (loaded, reloaded), its registrations (CLA, service, routing agent), its sessions (up, closed, lost), and the outcome of store recovery. A line per bundle at `info!` makes the log grow with traffic and hides those changes.

**Don't.** `Inserted CLA: tcp-a` followed by `Registered CLA: tcp-a` at the same start-up, which reports one change twice.

### L4 MUST log per-bundle events, and per-session events other than those in L7, at `debug!`, and implementation mechanics at `trace!`

Project rule. A per-bundle event is something that happened to a bundle (received, stored, forwarded, delivered, deleted); a per-session event is something that happened inside a session (contact header refused, transfer refused); a session coming up, closing, or being lost is L7. Mechanics are the code's own steps: a task exiting, a writer receiving a command, a frame read or written, a lock taken.

**Don't.** `debug!("Writer received close command")`, `debug!("Reaper task complete")`, `debug!("Poll waiting task complete")`

### L5 MUST NOT log valid, intended configuration at `warn!`

Project rule. A setting the operator chose on purpose, and that removes no guarantee (L2), is stated once at `info!` or not at all. A `warn!` on every start teaches the operator to ignore `warn!`.

**Don't.** `warn!("Bundle status reports are enabled")`

## Events that must be logged

The OWASP Logging Cheat Sheet lists the events an application always logs: start-up and shutdown, configuration changes, input validation failures, connectivity problems. The rules below are that list for a bundle node.

### L6 MUST log every bundle deletion with its `bundle.id` and the reason for it

Project rule, after RFC 9171 §5.10 and §6.1.1. The reason is the RFC 9171 status report reason code; a bundle dropped by a filter also records the filter in `filter`. Log at `debug!`, and at `warn!` when the cause is a local fault: a storage error, a filter that fails with an error, an internal error. A filter that drops a bundle by its policy is not a fault. A deletion that only a status report records is invisible on the node that made it.

**Do.** `debug!(bundle.id = %id, reason = ?code, "bundle deleted")`

**Don't.** A bundle deleted for `LifetimeExpired` that appears in the node's log only as `Reporting bundle deletion to ipn:2628.0`.

### L7 MUST log a session coming up, closing, and being lost, with `peer.addr` and `peer.node`

Project rule. A session coming up, or closing by a TCPCLv4 `SESS_TERM` or by local shutdown, is `info!`. A session lost without one (an I/O error, a keepalive timeout, the peer process ending) is `warn!` under L2, because bundles for that peer now wait in storage; a transfer cut off by the loss is part of this event, not a separate L11 event.

**Do.** `warn!(peer.addr = %addr, peer.node = %node, error = %e, "session lost")`

**Don't.** A lost session to the node's only next hop that appears only at `debug!` as `Peer hung up, ending session`.

### L8 MUST log start-up in order, ending in one ready line, and every step of shutdown at `info!`

Project rule. Start-up logs the version, the configuration source, and each component as it starts, and ends with exactly one ready line once every listener is bound. Shutdown logs its start, each component it waits for as that component stops, and its end, all at `info!`: shutdown happens once, and an operator at `info` sees which component a shutdown that never finishes is waiting for.

**Don't.** `Started successfully` logged before `TCP server listening on 127.0.0.1:4556`; a shutdown whose last line is `Received CTRL+C, stopping...` while the process keeps running.

### L9 MUST log the outcome of store recovery at `info!`, with counts

Project rule. After a restart the operator needs to know how many bundles were recovered, how many were deleted as corrupt or orphaned, and that recovery finished.

**Do.** `info!(bundles.recovered = recovered, bundles.deleted = deleted, "store recovery finished")`

### L10 MUST log a refused configuration or routes file with its path, the location of the fault, and what the node does instead

Project rule. What the node does instead sets the level: keeps the previous file, `warn!` (L2); runs with none, `error!` (L1); exits, L12. The operator does not have to infer it.

**Do.** `warn!(path = %path.display(), line, error = %e, "static routes refused, previous routes kept")`

### L11 MUST log a refused contact header, a refused transfer, or a protocol violation by a peer at `debug!`, with the peer

Project rule, after the OWASP entry for input validation failures. A refused transfer is one ended by `XFER_REFUSE` or by the peer while the session stays up; a transfer cut off because the session was lost is L7. These events are frequent on a public listener, so they stay at `debug!`.

**Do.** `debug!(peer.addr = %addr, "contact header refused, bad magic")`

**Don't.** A malformed contact header, or a transfer refused mid-session, that leaves no line at any level.

### L12 MUST log a fatal error once, through `error!` in `main`, with its context, and exit by returning from `main`

Project rule. The site that fails adds its context to the error (`anyhow::Context::context`) and returns it; `main` logs it once with `error = %format_args!("{e:#}")`, drops the `hardy-otel` guard so the event is exported, and returns `ExitCode::FAILURE`. An error returned from `main` and printed by the runtime has no timestamp and bypasses the subscriber; `std::process::exit` at the failing site skips the guard's flush.

**Don't.** `Error: No DTN node ID configured`, printed when a built-in service named `echo` needs a `dtn` node ID, without naming the service or the missing scheme.

## Fields

### L13 MUST record values as fields, never interpolate them into the message

The `tracing` docs: fields are recorded as `name = value` before the message, and a backend can index, filter, and aggregate them; a value inside the message is only text. The OpenTelemetry data model carries them as the record's attributes.

**Do.** `debug!(bundle.id = %id, "bundle received")`

**Don't.** `debug!("Bundle {id} received")`

### L14 MUST name a field from the vocabulary below, and add a new name to it in the same change

Project rule. One name per concept, with one format per name, lets an operator filter a whole node on one field. Dotted names group related fields, as the `tracing` docs allow.

| Field | Value | Recorded with |
|-------|-------|---------------|
| `bundle.id` | the bundle's ID: source, creation timestamp, sequence number | `%` |
| `bundle.source` | the bundle's source EID | `%` |
| `bundle.destination` | the bundle's destination EID | `%` |
| `bundles.recovered`, `bundles.deleted` | a count of bundles | the integer |
| `peer.addr` | the peer's CLA address, as `ClaAddress` displays it (`tcp:127.0.0.1:4556`) | `%` |
| `peer.node` | the node ID the peer presented | `%` |
| `local.addr` | the local socket or listener address | `%` |
| `cla` | the CLA instance name from the configuration | `%` |
| `service` | the service EID | `%` |
| `route` | the route pattern that matched | `%` |
| `filter` | the label of the filter that acted | `%` |
| `reason` | the RFC 9171 status report reason code | `?` (`ReasonCode` has no `Display`, and its `Debug` names the code) |
| `error` | the error's message | `%`, or `%format_args!("{e:#}")` for `anyhow::Error` (L18) |
| `path` | a file or directory path | `%` with `.display()` |
| `line` | a line number in `path` | the integer |

A CLA crate that holds a `SocketAddr` records `peer.addr = %ClaAddress::Tcp(addr)`, so the field has one format on every node. The `remote_addr` and `local_addr` fields in `hardy-tcpclv4` become `peer.addr` and `local.addr` when their file is next changed.

### L15 MUST record `bundle.id` on every event about one bundle

Project rule. Without it, no reader can tell which bundle a line is about, and the lines of two bundles in flight cannot be told apart. The field is on the event itself, or on an enclosing span that is compiled in under every feature set and enabled at the event's level (L19).

**Do.** `debug!(bundle.id = %id, bundle.destination = %dest, "bundle stored, no route")`

**Don't.** `debug!("Storing bundle until a forwarding opportunity arises")`

### L16 MUST identify a peer by `peer.addr`, and by `peer.node` once the peer has presented it, never only by an internal index

Project rule. A peer index exists only inside one process; an operator cannot match it to a host. A TCPCLv4 peer presents its node ID in `SESS_INIT`, so events before that carry `peer.addr` alone.

**Don't.** `debug!("Queuing bundle for forwarding to CLA peer {peer}")`

### L17 MUST record a domain value with `%` (`Display`), and use `?` (`Debug`) only at `trace!`

The `tracing` docs: `%` records through `fmt::Display`, `?` through `fmt::Debug`. `Debug` output is the type's internal layout, written for a developer at a debugger. Two exceptions: an enum without `Display` whose `Debug` names the value, such as `ReasonCode`; and untrusted text, whose `Debug` escapes control characters (L21).

**Don't.** `Added new peer 1: [[Ipn(IpnNodeId { allocator_id: 0, node_number: 2 })]]`; `Received SESS_INIT SessionInitMessage { keepalive_interval: 60, … }` at `debug!`.

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r rg -nU '\b(debug|info|warn|error)(_span)?!\([^;]*?(\{[^}]*:\?\}|= *\?|[(,]\s*\?)'` prints nothing but `reason` and untrusted-text fields.

### L18 MUST record an error as `error = %e`, with its causes when `Display` omits them

Project rule. `Debug` of a nested error prints every wrapped type's layout on one line, which no operator can read. An `anyhow::Error` displays only its outermost context with `{}` and its whole chain with `{:#}`, so it is recorded as `error = %format_args!("{e:#}")`. A `thiserror` error whose message does not include its source also records the source, as `source = %src`.

**Don't.** `error!("gRPC connection failed: {e:?}")`, which printed `hyper::Error(Body, Error { kind: Io(Custom { kind: BrokenPipe, … }) })`.

### L19 SHOULD attach the context of a session or a request through a span, not by repeating fields on every event

The `tracing` docs: a span covers "a period of time with a beginning and an end", and every event inside it carries the span's fields in the formatted log. Opening `info_span!("session", peer.addr = %addr)` once replaces the `local_addr=… remote_addr=…` pair on every line of the session. A span held across an `.await` is attached with `Instrument::instrument`, never with `Span::enter`. Two limits keep a field that L15 or L16 requires on the event itself: a task started with `hardy_async::spawn!` runs in a new `trace_span!` with `parent: None`, so it does not inherit the caller's span fields; and the OpenTelemetry log bridge exports an event's own fields, not its spans'.

## Messages

### L20 MUST write the message as a constant string that names the event in the code's terms

The message names what happened, in the words of the RFC, std, or the crate (C13, C67, C74); every value is a field (L13). No `successfully`, no exclamation mark, no trailing punctuation. The OWASP cheat sheet asks for message templates to stay constant; a constant message can be counted and searched.

**Do.** `info!(cla = %name, "CLA registered")`

**Don't.** `info!("Started successfully")`, `info!("{} version {} starting...", PKG_NAME, PKG_VERSION)`

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r rg -nU '\b(trace|debug|info|warn|error)!\([^;]*?"[^"]*([Ss]uccessfully|\{[^}]*\}|[.!]")'` prints nothing.

### L21 MUST keep an event on one line, and never log raw wire bytes

The OWASP cheat sheet: sanitise carriage return, line feed, and delimiter characters, and cap the size of untrusted input included in a log. A newline splits one event into several records in every line-based collector, and lets a peer forge a log line. A multi-line diagnostic (a parser's caret display) goes into an error's `Display` for the CLI, and the log records only its first line and location. Untrusted text is recorded with `?`, whose `Debug` escapes control characters, and truncated; bytes are recorded as a length.

**Don't.** A routes-file error logged as four lines, with the source line and a caret under it.

**Check.** `git diff --name-only HEAD -- '*.rs' | xargs -r rg -nU '\b(trace|debug|info|warn|error)!\([^;]*?"[^"]*\\n'` prints nothing. A newline that reaches the log through an error's `Display` is found only by reading.

### L22 MUST log a repeated failure once at its level, then at `debug!` until it recovers, and the recovery at `info!`

Project rule. A peer that stays unreachable, or storage that stays near capacity, does not fill the log with one line per attempt or check.

**Do.**

```rust
warn!(peer.addr = %addr, error = %e, "peer unreachable");
// On each later failed dial, until a dial succeeds.
debug!(peer.addr = %addr, error = %e, "peer still unreachable");
// On the first dial that succeeds.
info!(peer.addr = %addr, "peer reachable");
```

### L23 MUST either log a failure where it is handled or return it, not both

Project rule. A failure logged at every layer it passes through appears as several faults. The layer that decides what to do about it logs it, with the context it has.

## Output

### L24 MUST write diagnostics only through `tracing`, and apply the `hardy-otel` crate filter in every subscriber

12-factor app, "Logs": an application writes its log as an event stream and leaves routing to the environment. `println!`, `eprintln!`, and `dbg!` bypass the level filter, the timestamp, and the OpenTelemetry export (Clippy `print_stdout`, `print_stderr`, `dbg_macro`). Every subscriber a binary installs, with the `otel` feature on or off, applies the crate filter `hardy-otel` defines (`SUPPRESSED_CRATES`: `reqwest`, `tonic`, `tower`, `h2`, `hyper_util`, and the OpenTelemetry SDK crates), so that transport internals stay out of every Hardy log alike. A message produced before the subscriber exists, such as which configuration file sets the level, is logged once the subscriber is installed.

**Exceptions.** The CLI tools (`tools/`, `bpv7/tools/`, `cbor/tools/`), whose standard output is their result; tests, benches, fuzz targets, and build scripts; and a failure of the subscriber itself in `hardy-otel`, which cannot be logged through it.

**Check.** `git diff --name-only HEAD -- '*.rs' | grep -vE '(^|/)(tools|tests|benches|fuzz)/|build\.rs$|^otel/' | xargs -r grep -nE '\b(e?print(ln)?|dbg)!\(' | grep -vE '^[^:]+:[0-9]+:\s*//'` prints nothing outside a `#[cfg(test)]` module.

## Checklist

- [ ] Is every `error!` a fault an operator has to act on, every `warn!` a degradation, every `info!` a change of node state, and every per-bundle line at `debug!` or below? (L1, L2, L3, L4, L5)
- [ ] Does every bundle deletion, session change, start-up and shutdown step, recovery, refused configuration, refused transfer, and fatal error produce a line at the level its rule sets? (L6, L7, L8, L9, L10, L11, L12)
- [ ] Is every value a field named from the vocabulary, every bundle event carrying `bundle.id`, every peer named by address and node ID, every value recorded with `%`, and every error with its causes? (L13, L14, L15, L16, L17, L18)
- [ ] Does session or request context come from a span, with the fields L15 and L16 require still on the event where the span does not reach? (L19)
- [ ] Is every message a constant, single-line string, with no raw wire bytes and each failure logged once where it is handled? (L20, L21, L22, L23)
- [ ] Does every diagnostic go through `tracing`, and does every subscriber apply the `hardy-otel` crate filter? (L24)
- [ ] Does no secret reach a log? (C49)
