# Static Routes Design

File-based static routing for DTN bundle forwarding, inspired by IP routing table configuration.

## Design Goals

- **Familiar syntax.** Provide a routing file format that feels natural to network engineers familiar with IP routing configuration (`/etc/network/routes`, `ip route`, routing table entries).

- **Hot-reload.** Support live reconfiguration without restarting the BPA. Operators can update routing topology by editing a file, and changes take effect immediately.

- **Integration with RIB.** Feed routes into the BPA's Routing Information Base alongside dynamic routes from CLAs and future routing protocols.

## Architecture Overview

Static routes bridge a configuration file to the BPA's routing system:

```
                                   ┌─────────────────────────────────┐
  /etc/.../static_routes           │              BPA                │
  ─────────────────────            │                                 │
  ipn:2.*.* via ipn:2.1.0  ──────► │  ┌─────────────────────────┐    │
  ipn:3.*.* drop           ──────► │  │  Routing Information    │    │
  dtn://**/** reflect      ──────► │  │  Base (RIB)             │    │
                                   │  │                         │    │
  ┌──────────────────┐             │  │  ┌─────────────────┐    │    │
  │  File Watcher    │─────────────┼─►│  │ static_routes   │    │    │
  │  (notify)        │  add/remove │  │  │ protocol_id     │    │    │
  └──────────────────┘             │  │  └─────────────────┘    │    │
                                   │  │  ┌─────────────────┐    │    │
                                   │  │  │ CLA-discovered  │    │    │
                                   │  │  │ peers           │    │    │
                                   │  │  └─────────────────┘    │    │
                                   │  └─────────────────────────┘    │
                                   └─────────────────────────────────┘
```

Routes are identified by their `protocol_id` (default: `"static_routes"`), allowing the RIB to distinguish static routes from other sources.

## File Format

See the [User Documentation](https://ricktaylor.github.io/hardy/configuration/bpa-server/#static-routes-file-based-routing) for the complete file format reference, including pattern syntax, actions (`via`, `drop`, `reflect`), priority, and examples.

## Key Design Decisions

### IP Routing Analogy

The file format deliberately mirrors IP routing syntax. Network engineers intuitively understand:

- Pattern matching (like CIDR prefixes)
- Next-hop specification (`via`)
- Blackhole routes (`drop`)
- Priority/metric for route selection

This reduces the learning curve for operators already familiar with IP networking.

### Incremental Updates on Hot-Reload

When the routes file changes, the implementation calculates the diff:

1. Routes present before but missing/changed now → remove from RIB
2. Routes present now but missing/changed before → add to RIB

This minimises RIB churn and avoids removing routes that haven't changed.

### Debounced File Watching

File changes are debounced with a 1-second window to handle:

- Editors that write to temp files then rename
- Multiple rapid saves
- The several events of one file copy

Only after the debounce period does the reload trigger. A write that takes longer than the window can still be read part-way through, which is why the user guide advises renaming a new file over the old one.

### Protocol ID Isolation

All static routes are registered under a single `protocol_id`. This allows:

- The RIB to track route ownership
- Clean removal of all static routes if the protocol is disabled
- Future support for multiple static route files with different IDs

### Graceful Error Handling

Errors in the routes file don't crash the server:

- Missing file at startup: warn and install no routes. With `watch` enabled the file may be created later.
- Missing file on a reload: log an error and keep the routes already installed. An editor or a deploy can leave the file absent for longer than the watcher's debounce, and an empty file says "no routes" on purpose.
- Read or parse error at startup: log an error and install no routes.
- Read or parse error on a reload: log an error and keep the routes already installed.
- A parse error's log entry holds at most 20 diagnostics and a count of the rest, as tvr's does, so a large bad file cannot flood the log.
- A file with no routes (empty, blank, or every line commented out): withdraws every route this protocol installed, with a warning naming the file.
- A route's priority is resolved against the configured default as the file is parsed, so a route that names the default priority and one that leaves it out are the same route, and an edit from one to the other changes nothing.

## Future Work

- **Standalone package**: Static routes implement the BPA's `RoutingAgent` trait (`StaticRoutesAgent`) but are embedded in bpa-server; moving them into a standalone package would give cleaner separation.

- **Include directive**: Support `include /path/to/other/routes` for modular configuration.

- **Metrics export**: Expose route counts and reload events as OpenTelemetry metrics.

## Integration

### With hardy-bpa

The agent registers with the BPA as a `RoutingAgent` under its `protocol_id` and adds and removes routes through the `RoutingSink` it receives on registration. The BPA's RIB combines these with routes from other sources (CLA peer discovery, other routing agents such as hardy-tvr).

### With hardy-bpa-server

Currently embedded in bpa-server. Configuration is loaded from the server's config file. The file watcher task runs on the agent's own task pool, which is shut down when the agent is unregistered.
