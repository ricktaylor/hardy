# hardy-echo-service

DTN Bundle Echo Service implementing [draft-ietf-dtn-echo-service](https://datatracker.ietf.org/doc/html/draft-ietf-dtn-echo-service-00).

Part of the [Hardy](https://github.com/ricktaylor/hardy) DTN Bundle Protocol implementation.
Implements the `Service` trait from hardy-bpa. Parses each request bundle and builds a response bundle with the bpv7 `Builder`, from the service's endpoint back to the request's source, carrying the request's payload. Used by `bp ping` and interoperability testing.

## Installation

```toml
[dependencies]
hardy-echo-service = "0.2"
```

Published on [crates.io](https://crates.io/crates/hardy-echo-service).

## Documentation

- [Design](docs/design.md)
- [Test Coverage](docs/test_coverage_report.md)
- [Changelog](CHANGELOG.md)

## Licence

Apache 2.0 -- see [LICENSE](../LICENSE)
