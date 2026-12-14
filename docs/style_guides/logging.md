# Logging Style Guide

**Scope.** What Hardy logs, at which level, and in what shape; read before adding or changing a `tracing` event or span in library or server code. A log has two readers: an operator running a node at the default `info` level, who needs to tell what the node did and why without reading the source, and a developer at `debug`, who needs to follow one bundle or one session through the node. A rule names its source or says "project rule"; a `**Check.**` line is its mechanical check, and a rule without one is verified by reading. A check runs over the Rust files the change adds or modifies, committed or not, listed, from the repository root, by `CHANGED=$(git diff --name-only --diff-filter=d "$(git merge-base origin/HEAD HEAD)" -- '*.rs'; git ls-files --others --exclude-standard -- '*.rs')`; run `git remote set-head origin -a` first if `origin/HEAD` is not set. Apply the rules to the events you are adding or changing; never sweep a crate's logging. Secrets are covered by C49 in the [code style guide](code.md).

## Levels

| Level | Question it answers | Reader | Examples |
|-------|---------------------|--------|----------|
| `error` | What does an operator have to fix now? | operator, alerting | a storage write failed; the gRPC server stopped; a routes file was refused and no routes are installed |
| `warn` | What is degraded, while the node keeps running? | operator | a routes file was refused and the previous routes kept; a peer is unreachable; a remote CLA sent an unexpected gRPC message |
| `info` | What state is the node in? | operator | started; ready; stopping, and each component stopped; peer added or removed; CLA registered; recovery finished |
| `debug` | What happened to this bundle or this session? | developer, operator diagnosing | bundle received, forwarded, stored, deleted; session established, closed or lost; contact header refused; transfer refused |
| `trace` | How did the code get there? | developer | a task exited; a frame was written; a message was decoded |

### L1 MUST log at `error!` only a fault that stops the node doing something it has to do, and that needs an operator to act

The OpenTelemetry log data model defines ERROR as "something went wrong". An operator alerts on `error!`, so an `error!` that needs no action is an alert nobody can act on. A failure the node recovers from by itself, or one caused by a peer's input, is not an `error!`.

**Do.** `error!(path = %path.display(), line, error = &e as &dyn Error, "static routes refused, no routes installed")`

**Don't.** `error!("connect called before on_register!")` for a programming fault that no operator can fix. Return the error (`Error::Disconnected`) and let the caller decide; the log line goes.

### L2 MUST log at `warn!` a condition in which the node degrades but continues

OpenTelemetry WARN: "not an error but is likely more important than an informational event". Typical cases: a configuration or routes file refused with the previous one kept, a peer unreachable, storage nearing capacity, a setting that is valid but removes a guarantee an operator would otherwise assume (no TLS, certificate verification off, storage that does not survive a restart). Such a setting is warned once per start, by the component that applies it.

### L3 MUST log at `info!` only changes of node state, never one line per bundle

Project rule. The node's state is its lifecycle (start, ready, stopping, stopped), its configuration (loaded, reloaded), its registrations (CLA, service, routing agent), its peers (added, removed), and the outcome of store recovery. A line per bundle at `info!` makes the log grow with traffic and hides those changes. One change is one line; L22 says which layer writes it.

**Don't.** `Inserted CLA: tcp-a` followed by `Registered CLA: tcp-a` at the same start-up, which reports one change twice.

### L4 MUST log per-bundle and per-session events at `debug!`, and implementation mechanics at `trace!`

Project rule. A per-bundle event is something that happened to a bundle (received, stored, forwarded, delivered, deleted); a per-session event is something that happened to a session or inside it (established, closed, contact header refused, transfer refused). Mechanics are the code's own steps: a task exiting, a writer receiving a command, a frame read or written, a lock taken.

**Don't.** `debug!("Writer received close command")`, `debug!("Reaper task complete")`, `debug!("Poll waiting task complete")`

### L5 MUST NOT log at `warn!` a valid, intended setting that removes no guarantee

Project rule. A setting the operator chose on purpose, and that removes no guarantee (L2), is stated once at `info!` or not at all. A `warn!` on every start teaches the operator to ignore `warn!`.

**Don't.** `warn!("Bundle status reports are enabled")`

## Events that must be logged

The OWASP Logging Cheat Sheet lists the events an application always logs: start-up and shutdown, configuration changes, input validation failures, connectivity problems. The rules below are that list for a bundle node.

### L6 MUST log every piece of discarded work with its ID and the reason for it

Project rule, after RFC 9171 §5.10 and §6.1.1. Work the node accepted and then discards is logged with the ID an operator can match (L13) and the reason, since a discard that only a report to another node records is invisible on the node that made it. For a bundle deletion the ID is `bundle.id` and the reason the RFC 9171 status report reason code; a bundle dropped by a filter also records the filter in `filter`.

The discard is logged at `debug!`. A local fault behind it is logged once, where it is handled (L20), with its `error`, at the level L1 or L2 sets, as a storage write failure at `error!`; the discard line does not repeat it, because the site that discards the work usually holds only the reason. A discard with no reason code (a drop route that names none, a duplicate, a failed reassembly) omits `reason` and says why in the message. One with no ID (a storage record that does not parse) records what does identify it, such as `storage.name`. During store recovery each deletion is `debug!` and the totals go in the line that reports the outcome of recovery (L3), so a crash does not produce one `warn!` per bundle.

**Do.** `debug!(bundle.id = %id, reason = ?code, "bundle deleted")`

**Don't.** A bundle deleted for `LifetimeExpired` that appears in the node's log only as `Reporting bundle deletion to ipn:2628.0`.

### L7 MUST log an event caused by a party outside the operator's control at `debug!`, and count refused input

Project rule, after the OWASP entry for input validation failures. A peer that disconnects, restarts or stops answering, and input that is refused, such as a malformed header or a transfer the node does not take, are nothing an operator can act on, because the party is outside their control; at `warn!` they would fire for every client that leaves a public listener. They are logged at `debug!`, with the party (L13) and, for a failure, its cause in `error` (L15). A change of node state that such an event causes, such as a peer removed, is logged by the layer that owns it, at the level L3 sets (L22). Refused input is frequent on a public listener, so at the default `info` level only a metric shows an operator a party that keeps sending it: each refusal also increments a counter.

**Do.** `debug!(peer.addr = %addr, error = &e as &dyn Error, "session lost")`

**Don't.** A `warn!` for every command-line client that disconnects from a listener; a malformed header that leaves no line at any level and no count.

### L8 MUST log start-up in order, ending in one ready line, and every step of shutdown at `info!`

Project rule. Start-up logs the version, the configuration source, and each component as it starts, and ends with exactly one ready line once every listener is bound. Shutdown logs its start, each component it waits for as that component stops, and its end, all at `info!`: shutdown happens once, and an operator at `info` sees which component a shutdown that never finishes is waiting for. The binary logs the start, ready, stopping and stopped lines; a library logs the steps inside its own `start` and `shutdown`.

**Don't.** `Started successfully` logged before `TCP server listening on 127.0.0.1:4556`; a shutdown whose last line is `Received CTRL+C, stopping...` while the process keeps running.

### L9 MUST log a refused configuration or routes file with its path, the location of the fault, and what the node does instead

Project rule. What the node does instead sets the level: keeps the previous file, `warn!` (L2); runs with none, `error!` (L1); exits, L10. The operator does not have to infer it.

**Do.** `warn!(path = %path.display(), line, error = &e as &dyn Error, "static routes refused, previous routes kept")`

### L10 MUST log a fatal error once: through `error!` in `main`, which then returns, or through `trace_expect` on a storage error or a broken invariant

Project rule. The site that fails adds its context to the error (`anyhow::Context::context`) and returns it; `main` logs it once with its causes (L15), drops the `hardy-otel` guard so the event is exported, and returns `ExitCode::FAILURE`. An error returned from `main` and printed by the runtime has no timestamp and bypasses the subscriber; `std::process::exit` at the failing site skips the guard's flush. A configuration that fails to load is the one fatal error that comes before the subscriber, whose level the configuration sets: `main` writes it to standard error once with its causes (L15), as `eprintln!("{e:#}")` of an `anyhow::Error`, which writes each cause after `: `, and returns `ExitCode::FAILURE`.

On a storage error, or an invariant that does not hold, the process stops through `trace_expect`, and the site that calls it logs nothing (L20).

**Don't.** `Error: No DTN node ID configured`, printed when a built-in service named `echo` needs a `dtn` node ID, without naming the service or the missing scheme.

## Fields

### L11 MUST record values as fields, never interpolate them into the message

The `tracing` docs: fields are recorded as `name = value` before the message, and a backend can index, filter, and aggregate them; a value inside the message is only text. The OpenTelemetry data model carries them as the record's attributes.

**Do.** `debug!(bundle.id = %id, "bundle received")`

**Don't.** `debug!("Bundle {id} received")`

### L12 MUST name a field from the vocabulary below or under one of its prefixes, and add a new top-level name to it in the same change

Project rule. One name per concept, with one format per name, lets an operator filter a whole node on one field. Dotted names group related fields, as the `tracing` docs allow.

| Field | Value | Recorded with |
|-------|-------|---------------|
| `bundle.id` | the bundle's ID: source, creation timestamp, sequence number, and, for a fragment, its offset and the total application data unit length | `%` |
| `bundle.source` | the bundle's source EID | `%` |
| `bundle.destination` | the bundle's destination EID | `%` |
| `bundles.recovered`, `bundles.deleted` | a count of bundles | the integer |
| `peer.addr` | the peer's CLA address, as `ClaAddress` displays it (`tcp:127.0.0.1:4556`) | `%` |
| `peer.node` | the node IDs the peer presented, each as `NodeId` displays it, separated by one space, empty when there are none | `%NodeIdList(&ids)`, with `pub struct NodeIdList<'a>(pub &'a [NodeId])` in `hardy_bpv7::eid` |
| `peer.host` | a configured peer as written, before name resolution (`relay.example:4556`) | `%` |
| `local.addr` | the local socket or listener address | `%` |
| `cla` | the CLA instance name from the configuration | `%` |
| `agent` | the routing agent's name, which its routes carry as `route.source` | `%` |
| `policy` | the flow control policy name from the configuration | `%` |
| `service` | the service EID | `%` |
| `route` | the route pattern that matched | `%` |
| `filter` | the label of the filter that acted | `%` |
| `reason` | the RFC 9171 status report reason code | `?` (`ReasonCode` has no `Display`, and its `Debug` names the code) |
| `error` | the error, with its causes (L15) | the error as `&dyn Error` (L15) |
| `path` | a file or directory path | `%` with `.display()` |
| `line`, `column` | a position in `path`, from 1 | the integer |
| `mode` | the Unix permission bits of `path`, in octal (`0640`) | `%format_args!("{mode:04o}")` |
| `version` | the running software's version | `%` |

A field that belongs to one concept takes that concept's name as its prefix, and needs no row, as `transfer.id` and `grpc.code` do. A new name with no prefix is added to this table in the same change. `reason` is the RFC 9171 code only, and `service` the service EID only.

A CLA crate that holds a `SocketAddr` records `peer.addr = %ClaAddress::Tcp(addr)`, so the field has one format on every node.

### L13 MUST identify the work, and any outside party, by an ID an operator can match, never by an internal index

Project rule. Without an ID, no reader can tell which bundle or which peer a line is about, and the lines of two bundles in flight cannot be told apart; an internal index, such as a peer index, exists only inside one process, and an operator cannot match it to a host. An event about one bundle records `bundle.id`; one about a peer records `peer.addr`, or `peer.host` before it resolves (L19), and `peer.node` once the peer has presented it. The field is on the event itself, or on an enclosing span that is compiled in under every feature set and enabled at the event's level, for a `debug!` or `trace!` event (L16). An event about bytes not yet parsed as a bundle records what is known instead, such as the peer and `transfer.id`. A layer that holds only an index records the ID where it can reach it, or leaves the event to the layer that has it and logs its own at `trace!`.

**Do.** `debug!(bundle.id = %id, bundle.destination = %dest, "bundle stored, no route")`

**Don't.** `debug!("Storing bundle until a forwarding opportunity arises")`; `debug!("Queuing bundle for forwarding to CLA peer {peer}")`

### L14 MUST record a domain value with `%` (`Display`), and use `?` (`Debug`) only at `trace!`

The `tracing` docs: `%` records through `fmt::Display`, `?` through `fmt::Debug`. `Debug` output is the type's internal layout, written for a developer at a debugger. Two exceptions: a type without `Display` whose `Debug` is only the value's name, such as a fieldless enum or `ReasonCode`, whose one variant with a field, `Unassigned(u64)`, prints as `Unassigned(42)`; and untrusted text, whose `Debug` escapes control characters (L18). A type with fields and no `Display` gets a `Display` impl before it is logged above `trace!`. An error is recorded as an error, with neither (L15).

**Don't.** `Added new peer 1: [[Ipn(IpnNodeId { allocator_id: 0, node_number: 2 })]]`; `Received SESS_INIT SessionInitMessage { keepalive_interval: 60, … }` at `debug!`.

**Check.** `echo "$CHANGED" | xargs -r rg -nUP '\b(?:(?:debug|info|warn|error)(?:_span)?!\s*\(?|(?:tracing::)?(?:event|span)!\(\s*(?:tracing::)?Level::(?:DEBUG|INFO|WARN|ERROR)\s*(?=,))(?:[^;"()]|\((?:[^;"()]|\((?:[^;"()]|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*?(?:=\s*\?|(?:\(|,)\s*\?[A-Za-z_]|"(?:[^"\\\n]|\\.)*?\{[^}":]*:[^}"]*\?\})'` prints nothing but fields under the exceptions above. It does not look inside a nested `format_args!`, whose `{:?}` is found only by reading.

### L15 MUST record an error as an error, `error = &e as &dyn Error`, so that its causes are recorded with it

The `tracing` docs: a field whose value is a `dyn std::error::Error + 'static` is recorded through `Visit::record_error`, and the subscriber walks its `source()` chain. The `fmt` layer writes `error=… error.sources=[…]`, and `tracing-opentelemetry` adds the causes to a span event as `error.chain`. `%e` records only the error's own message, which under C76 leaves out its causes, and `?e` prints every wrapped type's layout on one line, which no operator can read. The OpenTelemetry log bridge, `opentelemetry-appender-tracing`, records only the error's own message, as `exception.message`; that limit is accepted rather than worked around with a formatter of our own, until the bridge records the chain. The value is a reference to a trait object, so its form depends on what the site holds: `&e as &dyn Error` for an owned error, `e as &dyn Error` where `e` is already a reference (an `|e|` closure, a `ref` binding, a `match` on `&result`), `&*e` for a boxed error such as `hardy_bpa::Error` or for an `anyhow::Error`, and `&**e` for a reference to one. A generic error type that is logged is bounded by `Error + 'static`, and a function that logs an error it is passed takes it as `&(dyn Error + 'static)`, never as `impl Display`, which keeps only the outer message. The `dyn Error` value exists only with `tracing`'s `std` feature, which a crate that logs an error enables, under its own `std` feature in a crate that also builds without `std`. A subscriber does not skip a repeated cause, so the change that logs an error fixes, under C76, each error type in its chain that writes its source into its message.

A third-party error whose `Display` writes its own source with `Debug`, as `tonic::Status` does (`…, source: hyper::Error(…)`), is recorded through its parts: `grpc.code = %s.code()`, `grpc.message = ?` the message cut to 256 bytes at a character boundary (text from the peer, L18), and `error = Error::source(&s)`, which records nothing when the status has no source.

**Don't.** `error!("gRPC connection failed: {e}")` on a `tonic::Status`, which printed `… source: hyper::Error(Body, Error { kind: Io(Custom { kind: BrokenPipe, … }) })`.

### L16 SHOULD attach the context of a session or a request through a span, not by repeating fields on every event

The `tracing` docs: a span covers "a period of time with a beginning and an end", and every event inside it carries the span's fields in the formatted log. Opening `info_span!("session", peer.addr = %addr)` once replaces the `local_addr=… remote_addr=…` pair on every line of the session. A span held across an `.await` is attached with `Instrument::instrument`, never with `Span::enter`.

Three limits keep a field that L13 requires on the event itself. A task started with `hardy_async::spawn!` runs, with the `instrument` feature, in a new `trace_span!` with `parent: None`, and without it in no span; either way it carries the caller's context only through a span created before the call and attached inside the task's `async` block with `.instrument(span)`, since `.in_current_span()` there captures the spawn's span or none. The OpenTelemetry log bridge exports an event's own fields, not its spans'. And a span is filtered by its own level, so an `info_span!` is gone under `RUST_LOG=warn`. An event at `info!` or above therefore carries its identifying fields itself, and the span adds context to the `debug!` and `trace!` events inside it. The formatted log then shows such a field twice, once in the span and once in the event; that is the cost of an event that stands on its own in every exporter.

**Do.**

```rust
let span = info_span!("session", peer.addr = %ClaAddress::Tcp(addr));
hardy_async::spawn!(tasks, "session", async move { run_session(stream).instrument(span).await });
```

## Messages

### L17 MUST write the message as a constant string that names the event in the code's terms

The message names what happened, in the words of the RFC, std, or the crate (C13, C67, C74); every value is a field (L11). The message starts in lower case, except for an acronym or a name (`CLA registered`, `TLS handshake failed`), so that one event is spelled one way. No `successfully`, no exclamation mark, no trailing punctuation. The OWASP cheat sheet asks for message templates to stay constant; a constant message can be counted and searched.

**Do.** `info!(cla = %name, "CLA registered")`

**Don't.** `info!("Started successfully")`, `info!("{} version {} starting...", PKG_NAME, PKG_VERSION)`

**Check.** `echo "$CHANGED" | xargs -r rg -nUP '\b(?:(?:trace|debug|info|warn|error)!\(|(?:tracing::)?event!\(\s*(?:tracing::)?Level::\w+\s*(?=,))(?:[^;"()]|\((?:[^;"()]|\((?:[^;"()]|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*?"(?=(?:[^"\\]|\\.)*?(?:[Ss]uccessfully|\{)|(?:[^"\\]|\\.)*[.!]")'` prints nothing. It tests every string literal among the event's own arguments, which is its message, or, rarely, a literal field value.

### L18 MUST keep an event on one line, and never log raw wire bytes

The OWASP cheat sheet: sanitise carriage return, line feed, and delimiter characters, and cap the size of untrusted input included in a log. A newline splits one event into several records in every line-based collector, and lets a peer forge a log line. A multi-line diagnostic (a parser's caret display) goes into an error's `Display` for the CLI, and the log records only its first line and location. Untrusted text is recorded with `?`, whose `Debug` escapes control characters, and truncated to 256 bytes at a character boundary; bytes are recorded as a length.

**Don't.** A routes-file error logged as four lines, with the source line and a caret under it.

**Check.** `echo "$CHANGED" | xargs -r rg -nUP '\b(?:(?:trace|debug|info|warn|error)!\(|(?:tracing::)?event!\(\s*(?:tracing::)?Level::\w+\s*(?=,))(?:[^;"()]|\((?:[^;"()]|\((?:[^;"()]|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*?"(?:[^"\\\n]|\\[^nr])*(?:\\[nr]|\n)'` prints nothing. A newline that reaches the log through an error's `Display` is found only by reading.

### L19 MUST log a repeated failure once at its level, then at `debug!` until it recovers, and the recovery at `info!`

Project rule. A peer that stays unreachable, or storage that stays near capacity, does not fill the log with one line per attempt or check. The site keeps the count of failures since the last success, as `tcpclv4-server`'s `DialFailures` does, and logs the first at its level. A configured peer is named by `peer.host`, since a dial can fail at name resolution, before any address exists, and `peer.addr` is added once one is known.

**Do.**

```rust
warn!(peer.host = %host, error = &e as &dyn Error, "peer unreachable");
// On each later failed dial, until a dial succeeds.
debug!(peer.host = %host, error = &e as &dyn Error, "peer still unreachable");
// On the first dial that succeeds.
info!(peer.host = %host, peer.addr = %addr, "peer reachable");
```

### L20 MUST either log a failure where it is handled or return it, not both

Project rule. A failure logged at every layer it passes through appears as several faults. The layer that decides what to do about it logs it, with the context it has. A returned error carries what the log needs: its own message says what failed, and its cause is returned from `source()` (C76), where the subscriber records it (L15). An error sent to a peer, rather than returned to a local caller, is also logged at `debug!`.

**Don't.** `error!` in `localdisk-storage` for a write that fails, followed by the same failure returned and logged again by the BPA as it stops the node: one fault, two `error!` lines.

## Output

### L21 MUST write diagnostics only through `tracing`, and apply the `hardy-otel` crate filter in every subscriber

12-factor app, "Logs": an application writes its log as an event stream and leaves routing to the environment. `println!`, `eprintln!`, and `dbg!` bypass the level filter, the timestamp, and the OpenTelemetry export (Clippy `print_stdout`, `print_stderr`, `dbg_macro`). Every subscriber a binary installs, with the `otel` feature on or off, turns off by default the crates `hardy-otel` lists in `SUPPRESSED_CRATES` (`reqwest`, `tonic`, `tower`, `h2`, `hyper_util`, and the OpenTelemetry SDK crates), and its formatted output also `opentelemetry`, so that transport internals stay out of every Hardy log alike. A target that `RUST_LOG` names keeps the level given there in the formatted output, so that an operator can still turn on `tonic=debug` to diagnose a transport; only the OpenTelemetry export layer keeps them off regardless, because the exporter's own events would otherwise feed back into it. A subscriber built without `hardy-otel` repeats the list, with a comment naming it. A message produced before the subscriber exists, such as which configuration file sets the level, is logged once the subscriber is installed.

**Exceptions.** The CLI tools (`tools/`, `bpv7/tools/`, `cbor/tools/`), whose standard output is their result, from both the print rule and the crate filter; tests, benches, fuzz targets, and build scripts; a configuration that fails to load before the subscriber exists (L10); and a failure of the subscriber itself in `hardy-otel`, which cannot be logged through it.

**Check.** `echo "$CHANGED" | grep -vE '(^|/)(tools|tests|benches|fuzz)/|build\.rs$' | xargs -r grep -HnE '\b(e?print(ln)?|dbg)!\(' | grep -vE '^[^:]+:[0-9]+:\s*//'` prints nothing outside a `#[cfg(test)]` module, except the one `eprintln!` in a binary's `main` that L10 allows and a subscriber failure in `otel/`.

### L22 MUST log one change of state once in a process, from the layer that owns it

Project rule. A change seen by two layers in one process, such as a TCPCLv4 session that makes the BPA add a peer, is two lines for one change (L3). The BPA owns the node's state (peers, registrations, routes, storage) and logs it at the level L3 sets; a CLA owns its sessions and logs their lifecycle at `debug!` (L4). Two processes each log their own view: a remote CLA logs that it registered, and the BPA logs that a CLA registered.

**Don't.** `session established` at `info!` from `hardy-tcpclv4`, followed by `peer added` at `info!` from `hardy-bpa`, for one session.

## Checklist

- [ ] Is every `error!` a fault an operator has to act on, every `warn!` a degradation, every `info!` a change of node state logged once by the layer that owns it, and every per-bundle line at `debug!` or below? (L1, L2, L3, L4, L5, L22)
- [ ] Does every piece of discarded work, start-up and shutdown step, refused configuration, and fatal error produce a line at the level its rule sets, and every event caused by an outside party a line at `debug!` and, for refused input, a count? (L6, L7, L8, L9, L10)
- [ ] Is every value a field named from the vocabulary or under one of its prefixes, every piece of work and outside party identified by an ID an operator can match, every value recorded with `%`, and every error with its causes? (L11, L12, L13, L14, L15)
- [ ] Does session or request context come from a span, passed into spawned tasks, with every `info!` and higher event carrying its own identifying fields? (L16)
- [ ] Is every message a constant, single-line string, with no raw wire bytes, each repeated failure logged once at its level and then at `debug!` until it recovers, and each failure logged once where it is handled? (L17, L18, L19, L20)
- [ ] Does every diagnostic go through `tracing`, and does every subscriber apply the `hardy-otel` crate filter? (L21)
- [ ] Does no secret reach a log? (C49)
