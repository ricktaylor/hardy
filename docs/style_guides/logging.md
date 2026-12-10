# Logging Style Guide

**Scope.** What Hardy logs, at which level, and in what shape; read before adding or changing a `tracing` event or span in library or server code. A log has two readers: an operator running a node at the default `info` level, who needs to tell what the node did and why without reading the source, and a developer at `debug`, who needs to follow one bundle or one session through the node. A rule names its source or says "project rule"; a `**Check.**` line is its mechanical check, and a rule without one is verified by reading. A check runs over the Rust files the change adds or modifies, committed or not, listed, from the repository root, by `CHANGED=$(git diff --name-only --diff-filter=d "$(git merge-base origin/HEAD HEAD)" -- '*.rs'; git ls-files --others --exclude-standard -- '*.rs')`; run `git remote set-head origin -a` first if `origin/HEAD` is not set. Apply the rules to the events you are adding or changing; never sweep a crate's logging. Secrets are covered by C49 in the [code style guide](code.md).

## Levels

| Level | Question it answers | Reader | Examples |
|-------|---------------------|--------|----------|
| `error` | What does an operator have to fix now? | operator, alerting | a storage write failed; the gRPC server stopped; a routes file was refused and no routes are installed |
| `warn` | What is degraded, while the node keeps running? | operator | a session this node dialled was lost; a routes file was refused and the previous routes kept; a peer is unreachable |
| `info` | What state is the node in? | operator | started; ready; stopping, and each component stopped; peer added or removed; CLA registered; recovery finished |
| `debug` | What happened to this bundle or this session? | developer, operator diagnosing | bundle received, forwarded, stored, deleted; session established or closed; contact header refused; transfer refused |
| `trace` | How did the code get there? | developer | a task exited; a frame was written; a message was decoded |

### L1 MUST log at `error!` only a fault that stops the node doing something it has to do, and that needs an operator to act

The OpenTelemetry log data model defines ERROR as "something went wrong". An operator alerts on `error!`, so an `error!` that needs no action is an alert nobody can act on. A failure the node recovers from by itself, or one caused by a peer's input, is not an `error!`.

**Do.** `error!(path = %dir.display(), error = %ErrorReport(&*e), "bundle storage write failed")`

**Don't.** `error!("connect called before on_register!")` for a programming fault that no operator can fix. Return the error (`Error::Disconnected`) and let the caller decide; the log line goes.

### L2 MUST log at `warn!` a condition in which the node degrades but continues

OpenTelemetry WARN: "not an error but is likely more important than an informational event". Typical cases: a session this node dialled lost without a clean termination, a configuration or routes file refused with the previous one kept, a peer unreachable, storage nearing capacity, a setting that is valid but removes a guarantee an operator would otherwise assume (no TLS, certificate verification off, storage that does not survive a restart). Such a setting is warned once per start, by the component that applies it.

### L3 MUST log at `info!` only changes of node state, never one line per bundle

Project rule. The node's state is its lifecycle (start, ready, stopping, stopped), its configuration (loaded, reloaded), its registrations (CLA, service, routing agent), its peers (added, removed), and the outcome of store recovery. A line per bundle at `info!` makes the log grow with traffic and hides those changes. One change is one line; L25 says which layer writes it.

**Don't.** `Inserted CLA: tcp-a` followed by `Registered CLA: tcp-a` at the same start-up, which reports one change twice.

### L4 MUST log per-bundle events, and per-session events other than those in L7, at `debug!`, and implementation mechanics at `trace!`

Project rule. A per-bundle event is something that happened to a bundle (received, stored, forwarded, delivered, deleted); a per-session event is something that happened inside a session (contact header refused, transfer refused); the session's own lifecycle is L7. Mechanics are the code's own steps: a task exiting, a writer receiving a command, a frame read or written, a lock taken.

**Don't.** `debug!("Writer received close command")`, `debug!("Reaper task complete")`, `debug!("Poll waiting task complete")`

### L5 MUST NOT log at `warn!` a valid, intended setting that removes no guarantee

Project rule. A setting the operator chose on purpose, and that removes no guarantee (L2), is stated once at `info!` or not at all. A `warn!` on every start teaches the operator to ignore `warn!`.

**Don't.** `warn!("Bundle status reports are enabled")`

## Events that must be logged

The OWASP Logging Cheat Sheet lists the events an application always logs: start-up and shutdown, configuration changes, input validation failures, connectivity problems. The rules below are that list for a bundle node.

### L6 MUST log every bundle deletion with its `bundle.id` and the reason for it

Project rule, after RFC 9171 §5.10 and §6.1.1. The reason is the RFC 9171 status report reason code; a bundle dropped by a filter also records the filter in `filter`. A deletion that only a status report records is invisible on the node that made it.

The deletion is logged at `debug!`. A local fault behind it is logged once, where it is handled (L23), with its `error`, at the level L1 or L2 sets, as a storage write failure at `error!`; the deletion line does not repeat it, because the site that deletes a bundle usually holds only the reason code. A deletion with no reason code (a drop route that names none, a duplicate, a failed reassembly) omits `reason` and says why in the message. One with no bundle ID (a storage record that does not parse) records what does identify it, such as `storage.name`. During store recovery each deletion is `debug!` and the totals go in the L9 line, so a crash does not produce one `warn!` per bundle.

**Do.** `debug!(bundle.id = %id, reason = ?code, "bundle deleted")`

**Don't.** A bundle deleted for `LifetimeExpired` that appears in the node's log only as `Reporting bundle deletion to ipn:2628.0`.

### L7 MUST log a session coming up, closing, and being lost, with `peer.addr` and `peer.node`

Project rule. The CLA logs a session coming up, and closing by a TCPCLv4 `SESS_TERM` or by local shutdown, at `debug!`; the BPA's `peer added` and `peer removed` lines carry the change at `info!` (L25). A session lost without `SESS_TERM` (an I/O error, the peer process ending) is `warn!` under L2 on the node that dialled it, because bundles for that peer now wait in storage, unless the session was lost less than 30 seconds after it came up, which is `debug!` because the peer is reconnecting in a loop (L22); it is `debug!` on the node that accepted it, because a listener cannot tell a client that has finished from one that failed. A keepalive timeout is `warn!` on either side. A transfer cut off by the loss, and a protocol violation that ends the session, are part of this event, recorded in its `error`, not separate L11 events.

**Do.** `warn!(peer.addr = %addr, peer.node = %NodeIdList(&node_ids), error = %ErrorReport(&e), "session lost")` in a session this node dialled.

**Don't.** A lost session to the node's only next hop that appears only at `debug!` as `Peer hung up, ending session`; a `warn!` for every command-line client that disconnects from a listener.

### L8 MUST log start-up in order, ending in one ready line, and every step of shutdown at `info!`

Project rule. Start-up logs the version, the configuration source, and each component as it starts, and ends with exactly one ready line once every listener is bound. Shutdown logs its start, each component it waits for as that component stops, and its end, all at `info!`: shutdown happens once, and an operator at `info` sees which component a shutdown that never finishes is waiting for. The binary logs the start, ready, stopping and stopped lines; a library logs the steps inside its own `start` and `shutdown`.

**Don't.** `Started successfully` logged before `TCP server listening on 127.0.0.1:4556`; a shutdown whose last line is `Received CTRL+C, stopping...` while the process keeps running.

### L9 MUST log the outcome of store recovery at `info!`, with counts

Project rule. After a restart the operator needs to know how many bundles were recovered, how many were deleted as corrupt or orphaned, and that recovery finished.

**Do.** `info!(bundles.recovered = counts.recovered, bundles.deleted = counts.deleted, "store recovery finished")`

### L10 MUST log a refused configuration or routes file with its path, the location of the fault, and what the node does instead

Project rule. What the node does instead sets the level: keeps the previous file, `warn!` (L2); runs with none, `error!` (L1); exits, L12. The operator does not have to infer it.

**Do.** `warn!(path = %path.display(), line, error = %ErrorReport(&e), "static routes refused, previous routes kept")`

### L11 MUST log a refused contact header, a refused transfer, or a protocol violation by a peer at `debug!`, with the peer

Project rule, after the OWASP entry for input validation failures. A refused transfer is one ended by `XFER_REFUSE` or by the peer while the session stays up; a transfer cut off because the session was lost, and a violation that ends the session, are L7. These events are frequent on a public listener, so they stay at `debug!`. The CLA logs them, as the layer that knows the peer's address; a bundle the BPA refuses after the CLA has handed it over is logged by the BPA with `bundle.id`, without the peer.

**Do.** `debug!(peer.addr = %addr, "contact header refused, bad magic")`

**Don't.** A malformed contact header, or a transfer refused mid-session, that leaves no line at any level.

### L12 MUST log a fatal error once, through `error!` in `main`, with its context, and exit by returning from `main`

Project rule. The site that fails adds its context to the error (`anyhow::Context::context`) and returns it; `main` logs it once with its causes (L18), drops the `hardy-otel` guard so the event is exported, and returns `ExitCode::FAILURE`. An error returned from `main` and printed by the runtime has no timestamp and bypasses the subscriber; `std::process::exit` at the failing site skips the guard's flush. A configuration that fails to load is the one fatal error that comes before the subscriber, whose level the configuration sets: `main` writes it to standard error once with its causes (L18), as `eprintln!("{}", ErrorReport(&e))`, or `ErrorReport(e.as_ref())` for an `anyhow::Error` (L18), and returns `ExitCode::FAILURE`.

**Don't.** `Error: No DTN node ID configured`, printed when a built-in service named `echo` needs a `dtn` node ID, without naming the service or the missing scheme.

## Fields

### L13 MUST record values as fields, never interpolate them into the message

The `tracing` docs: fields are recorded as `name = value` before the message, and a backend can index, filter, and aggregate them; a value inside the message is only text. The OpenTelemetry data model carries them as the record's attributes.

**Do.** `debug!(bundle.id = %id, "bundle received")`

**Don't.** `debug!("Bundle {id} received")`

### L14 MUST name a field from the vocabulary below or under one of its prefixes, and add a new top-level name to it in the same change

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
| `error` | the error's message, then its causes (L18) | `%ErrorReport(&e)` (`hardy_bpv7::ErrorReport`) |
| `path` | a file or directory path | `%` with `.display()` |
| `line`, `column` | a position in `path`, from 1 | the integer |
| `mode` | the Unix permission bits of `path`, in octal (`0640`) | `%format_args!("{mode:04o}")` |
| `version` | the running software's version | `%` |

A field that belongs to one concept takes that concept's prefix, and needs no row: `bundle.*`, `bundles.*` (counts), `peer.*`, `local.*`, `route.*` (`route.action`, `route.priority`, `route.source`), `routes.*` (counts, as `routes.added`), `storage.*`, `transfer.*`, `cla.*` (`cla.type`), `service.*` (`service.id`, the service number), `filter.*` (`filter.hook`), `bpsec.*` (`bpsec.source`, the security source), `tls.*` (`tls.ca_certs`), and `grpc.*` for the gRPC transport (`grpc.addr`, `grpc.service`). A field of one convergence layer protocol takes the protocol's name: `tcpcl.reason` for a TCPCLv4 reason code, `tcpcl.keepalive`, `tcpcl.version` for the version in a contact header, which `version` is not. A new prefix, a new convergence layer protocol name, or a name with no prefix, is added to this table or to this list in the same change. `reason` is the RFC 9171 code only, and `service` the service EID only.

A CLA crate that holds a `SocketAddr` records `peer.addr = %ClaAddress::Tcp(addr)`, so the field has one format on every node. The `remote_addr` and `local_addr` fields in `hardy-tcpclv4` become `peer.addr` and `local.addr` when their file is next changed.

### L15 MUST record `bundle.id` on every event about one bundle

Project rule. Without it, no reader can tell which bundle a line is about, and the lines of two bundles in flight cannot be told apart. The field is on the event itself, or on an enclosing span that is compiled in under every feature set and enabled at the event's level, for a `debug!` or `trace!` event (L19). An event about bytes not yet parsed as a bundle records what is known instead, such as the peer and `transfer.id`.

**Do.** `debug!(bundle.id = %id, bundle.destination = %dest, "bundle stored, no route")`

**Don't.** `debug!("Storing bundle until a forwarding opportunity arises")`

### L16 MUST identify a peer by `peer.addr`, or by `peer.host` before it resolves (L22), and by `peer.node` once the peer has presented it, never only by an internal index

Project rule. A peer index exists only inside one process; an operator cannot match it to a host. A TCPCLv4 peer presents its node ID in `SESS_INIT`, so events before that carry `peer.addr` alone. A layer that holds only the index records the address where it can reach it, or leaves the event to the layer that has it and logs its own at `trace!`.

**Don't.** `debug!("Queuing bundle for forwarding to CLA peer {peer}")`

### L17 MUST record a domain value with `%` (`Display`), and use `?` (`Debug`) only at `trace!`

The `tracing` docs: `%` records through `fmt::Display`, `?` through `fmt::Debug`. `Debug` output is the type's internal layout, written for a developer at a debugger. Two exceptions: a type without `Display` whose `Debug` is only the value's name, such as a fieldless enum or `ReasonCode`, whose one variant with a field, `Unassigned(u64)`, prints as `Unassigned(42)`; and untrusted text, whose `Debug` escapes control characters (L21). A type with fields and no `Display` gets a `Display` impl before it is logged above `trace!`.

**Don't.** `Added new peer 1: [[Ipn(IpnNodeId { allocator_id: 0, node_number: 2 })]]`; `Received SESS_INIT SessionInitMessage { keepalive_interval: 60, … }` at `debug!`.

**Check.** `echo "$CHANGED" | xargs -r rg -nUP '\b(?:(?:debug|info|warn|error)(?:_span)?!\s*\(?|(?:tracing::)?(?:event|span)!\(\s*(?:tracing::)?Level::(?:DEBUG|INFO|WARN|ERROR)\s*(?=,))(?:[^;"()]|\((?:[^;"()]|\((?:[^;"()]|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*?(?:=\s*\?|(?:\(|,)\s*\?[A-Za-z_]|"(?:[^"\\\n]|\\.)*?\{[^}":]*:[^}"]*\?\})'` prints nothing but fields under the exceptions above. It does not look inside a nested `format_args!`, whose `{:?}` is found only by reading.

### L18 MUST record an error with its causes, as `error = %ErrorReport(&e)`, in a crate that depends on `hardy-bpv7`

Project rule. `Debug` of a nested error prints every wrapped type's layout on one line, which no operator can read. An error that follows C76 displays only its own message, so its causes are recorded with it, joined by `: `, through `pub struct ErrorReport<'a>(pub &'a (dyn core::error::Error + 'static))` in `hardy-bpv7`, which is `no_std` and which every crate that logs, other than `hardy-async` and `hardy-otel`, depends on, directly or through `hardy-bpa`: its `Display` writes the error's message, then, for each `source()` in turn, `: ` and the cause's message, so that every crate writes one format. `ErrorReport` takes the error itself: `ErrorReport(&e)` for an owned error, `ErrorReport(e)` where `e` is already a reference (an `|e|` closure, a `ref` binding, a `match` on `&result`), `ErrorReport(&*e)` for a boxed error such as `hardy_bpa::Error`, `ErrorReport(&**e)` for a reference to one, and `ErrorReport(e.as_ref())` for an `anyhow::Error`, whose `{:#}` repeats a cause that an inner error writes into its message. A generic error type that is logged is bounded by `Error + 'static`, not `Display`, and a function that logs an error it is passed takes it as `impl Error + 'static` or `&(dyn Error + 'static)`, never as `impl Display`, which keeps only the outer message. `{:#}` on a `thiserror` type is its plain message, and `%e` alone drops every cause. `hardy-async` and `hardy-otel`, which `hardy-bpv7` does not sit below, record `error = %e`. Until every error type in a chain follows C76, `ErrorReport` skips a cause whose `Display` text is a substring of the text it has already written, so that no cause prints twice. `ErrorReport` and `NodeIdList` (L14) are added to `hardy-bpv7` by the first change that logs through them; until then an error is recorded as `error = %e` and a node ID list is formatted at the site by the rule in L14.

A third-party error whose `Display` writes its own source with `Debug`, as `tonic::Status` does (`…, source: hyper::Error(…)`), is recorded through its parts: `grpc.code = %s.code()`, `grpc.message = ?` the message cut to 256 bytes at a character boundary (text from the peer, L21), and `error = %ErrorReport(src)` when `s.source()` is `Some(src)`.

**Don't.** `error!("gRPC connection failed: {e}")` on a `tonic::Status`, which printed `… source: hyper::Error(Body, Error { kind: Io(Custom { kind: BrokenPipe, … }) })`.

### L19 SHOULD attach the context of a session or a request through a span, not by repeating fields on every event

The `tracing` docs: a span covers "a period of time with a beginning and an end", and every event inside it carries the span's fields in the formatted log. Opening `info_span!("session", peer.addr = %addr)` once replaces the `local_addr=… remote_addr=…` pair on every line of the session. A span held across an `.await` is attached with `Instrument::instrument`, never with `Span::enter`.

Three limits keep a field that L15 or L16 requires on the event itself. A task started with `hardy_async::spawn!` runs, with the `instrument` feature, in a new `trace_span!` with `parent: None`, and without it in no span; either way it carries the caller's context only through a span created before the call and attached inside the task's `async` block with `.instrument(span)`, since `.in_current_span()` there captures the spawn's span or none. The OpenTelemetry log bridge exports an event's own fields, not its spans'. And a span is filtered by its own level, so an `info_span!` is gone under `RUST_LOG=warn`. An event at `info!` or above therefore carries its identifying fields itself, and the span adds context to the `debug!` and `trace!` events inside it. The formatted log then shows such a field twice, once in the span and once in the event; that is the cost of an event that stands on its own in every exporter.

**Do.**

```rust
let span = info_span!("session", peer.addr = %ClaAddress::Tcp(addr));
hardy_async::spawn!(tasks, "session", async move { run_session(stream).instrument(span).await });
```

## Messages

### L20 MUST write the message as a constant string that names the event in the code's terms

The message names what happened, in the words of the RFC, std, or the crate (C13, C67, C74); every value is a field (L13). The message starts in lower case, except for an acronym or a name (`CLA registered`, `TLS handshake failed`), so that one event is spelled one way. No `successfully`, no exclamation mark, no trailing punctuation. The OWASP cheat sheet asks for message templates to stay constant; a constant message can be counted and searched.

**Do.** `info!(cla = %name, "CLA registered")`

**Don't.** `info!("Started successfully")`, `info!("{} version {} starting...", PKG_NAME, PKG_VERSION)`

**Check.** `echo "$CHANGED" | xargs -r rg -nUP '\b(?:(?:trace|debug|info|warn|error)!\(|(?:tracing::)?event!\(\s*(?:tracing::)?Level::\w+\s*(?=,))(?:[^;"()]|\((?:[^;"()]|\((?:[^;"()]|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*?"(?=(?:[^"\\]|\\.)*?(?:[Ss]uccessfully|\{)|(?:[^"\\]|\\.)*[.!]")'` prints nothing. It tests every string literal among the event's own arguments, which is its message, or, rarely, a literal field value.

### L21 MUST keep an event on one line, and never log raw wire bytes

The OWASP cheat sheet: sanitise carriage return, line feed, and delimiter characters, and cap the size of untrusted input included in a log. A newline splits one event into several records in every line-based collector, and lets a peer forge a log line. A multi-line diagnostic (a parser's caret display) goes into an error's `Display` for the CLI, and the log records only its first line and location. Untrusted text is recorded with `?`, whose `Debug` escapes control characters, and truncated to 256 bytes at a character boundary; bytes are recorded as a length.

**Don't.** A routes-file error logged as four lines, with the source line and a caret under it.

**Check.** `echo "$CHANGED" | xargs -r rg -nUP '\b(?:(?:trace|debug|info|warn|error)!\(|(?:tracing::)?event!\(\s*(?:tracing::)?Level::\w+\s*(?=,))(?:[^;"()]|\((?:[^;"()]|\((?:[^;"()]|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*?"(?:[^"\\\n]|\\[^nr])*(?:\\[nr]|\n)'` prints nothing. A newline that reaches the log through an error's `Display` is found only by reading.

### L22 MUST log a repeated failure once at its level, then at `debug!` until it recovers, and the recovery at `info!`

Project rule. A peer that stays unreachable, or storage that stays near capacity, does not fill the log with one line per attempt or check. The site keeps the count of failures since the last success, as `tcpclv4-server`'s `DialFailures` does, and logs the first at its level. A configured peer is named by `peer.host`, since a dial can fail at name resolution, before any address exists, and `peer.addr` is added once one is known.

A peer that reconnects in a loop is a repeated failure too, and its `peer added` and `peer removed` lines are the attempts. The BPA keeps this state per peer, keyed on its `cla` and its `peer.node`, so that a node reached through two CLAs is tracked twice, or on its `cla` and `peer.addr` when it presented no node ID; never on `peer.addr` for a peer that presented one, because the port changes with every session a peer dials in. It logs `peer removed` at `info!`, or at `debug!` while the peer is in a reconnect loop, and a peer that leaves because its CLA unregisters is removed the same way. It logs `peer added` at `info!` when the peer returns 30 seconds or more after its previous return, because one restart is a change of state; a return less than 30 seconds after the previous one starts or continues a reconnect loop and is logged at `debug!`, and once the peer has then stayed up for 30 seconds the BPA logs one `peer added` at `info!` with `peer.reconnects`, the number of returns since its last `info!` line. The last `info!` line about a peer therefore matches its state, or lags it by at most 30 seconds while it reconnects in a loop. A session that never completes contact negotiation adds no peer and logs nothing above `debug!` (L11).

**Do.**

```rust
warn!(peer.host = %host, error = %ErrorReport(&e), "peer unreachable");
// On each later failed dial, until a dial succeeds.
debug!(peer.host = %host, error = %ErrorReport(&e), "peer still unreachable");
// On the first dial that succeeds.
info!(peer.host = %host, peer.addr = %addr, "peer reachable");
```

### L23 MUST either log a failure where it is handled or return it, not both

Project rule. A failure logged at every layer it passes through appears as several faults. The layer that decides what to do about it logs it, with the context it has. A returned error carries what the log needs: its own message says what failed, and its cause is returned from `source()` (C76), where the logging site's `ErrorReport` prints it (L18). An error sent to a peer, rather than returned to a local caller, is also logged at `debug!`.

## Output

### L24 MUST write diagnostics only through `tracing`, and apply the `hardy-otel` crate filter in every subscriber

12-factor app, "Logs": an application writes its log as an event stream and leaves routing to the environment. `println!`, `eprintln!`, and `dbg!` bypass the level filter, the timestamp, and the OpenTelemetry export (Clippy `print_stdout`, `print_stderr`, `dbg_macro`). Every subscriber a binary installs, with the `otel` feature on or off, turns off by default the crates `hardy-otel` lists in `SUPPRESSED_CRATES` (`reqwest`, `tonic`, `tower`, `h2`, `hyper_util`, and the OpenTelemetry SDK crates), and its formatted output also `opentelemetry`, so that transport internals stay out of every Hardy log alike. A target that `RUST_LOG` names keeps the level given there in the formatted output, so that an operator can still turn on `tonic=debug` to diagnose a transport; only the OpenTelemetry export layer keeps them off regardless, because the exporter's own events would otherwise feed back into it. A subscriber built without `hardy-otel` repeats the list, with a comment naming it. A message produced before the subscriber exists, such as which configuration file sets the level, is logged once the subscriber is installed.

**Exceptions.** The CLI tools (`tools/`, `bpv7/tools/`, `cbor/tools/`), whose standard output is their result, from both the print rule and the crate filter; tests, benches, fuzz targets, and build scripts; a configuration that fails to load before the subscriber exists (L12); and a failure of the subscriber itself in `hardy-otel`, which cannot be logged through it.

**Check.** `echo "$CHANGED" | grep -vE '(^|/)(tools|tests|benches|fuzz)/|build\.rs$' | xargs -r grep -HnE '\b(e?print(ln)?|dbg)!\(' | grep -vE '^[^:]+:[0-9]+:\s*//'` prints nothing outside a `#[cfg(test)]` module, except the one `eprintln!` in a binary's `main` that L12 allows and a subscriber failure in `otel/`.

### L25 MUST log one change of state once in a process, from the layer that owns it

Project rule. A change seen by two layers in one process, such as a TCPCLv4 session that makes the BPA add a peer, is two lines for one change (L3). The BPA owns the node's state (peers, registrations, routes, storage) and logs it at the level L3 sets; a CLA owns its sessions and logs their lifecycle at `debug!`, raising only what the BPA cannot know, the cause of a loss, under L7. Two processes each log their own view: a remote CLA logs that it registered, and the BPA logs that a CLA registered.

**Don't.** `session established` at `info!` from `hardy-tcpclv4`, followed by `peer added` at `info!` from `hardy-bpa`, for one session.

## Checklist

- [ ] Is every `error!` a fault an operator has to act on, every `warn!` a degradation, every `info!` a change of node state logged once by the layer that owns it, and every per-bundle line at `debug!` or below? (L1, L2, L3, L4, L5, L25)
- [ ] Does every bundle deletion, session change, start-up and shutdown step, recovery, refused configuration, refused transfer, and fatal error produce a line at the level its rule sets? (L6, L7, L8, L9, L10, L11, L12)
- [ ] Is every value a field named from the vocabulary or under one of its prefixes, every bundle event carrying `bundle.id`, every peer named by address and node ID, every value recorded with `%`, and every error with its causes? (L13, L14, L15, L16, L17, L18)
- [ ] Does session or request context come from a span, passed into spawned tasks, with every `info!` and higher event carrying its own identifying fields? (L19)
- [ ] Is every message a constant, single-line string, with no raw wire bytes, each repeated failure logged once at its level and then at `debug!` until it recovers, and each failure logged once where it is handled? (L20, L21, L22, L23)
- [ ] Does every diagnostic go through `tracing`, and does every subscriber apply the `hardy-otel` crate filter? (L24)
- [ ] Does no secret reach a log? (C49)
