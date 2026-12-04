use core::num::NonZeroUsize;
use std::{net::SocketAddr, time::Duration};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, IntoDeserializer, value},
};

fn default_drain_timeout() -> Duration {
    Duration::from_secs(5)
}

/// A duration field, read as jiff's ISO 8601 or friendly string (`5s`,
/// `1m 30s`, `PT30S`) and written in the friendly format.
mod duration {
    use std::time::Duration;

    use jiff::{SignedDuration, fmt::serde::duration::friendly::compact};
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _, ser::Error as _};

    fn parse(text: &str) -> Result<Duration, String> {
        let duration: SignedDuration =
            text.parse().map_err(|e| format!("invalid duration: {e}"))?;
        Duration::try_from(duration).map_err(|_| "a duration must not be negative".to_owned())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        parse(&text).map_err(D::Error::custom)
    }

    pub fn serialize<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let duration = SignedDuration::try_from(*duration).map_err(S::Error::custom)?;
        compact::required(&duration, serializer)
    }

    pub mod option {
        use std::time::Duration;

        use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

        pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let Some(text) = Option::<String>::deserialize(deserializer)? else {
                return Ok(None);
            };
            super::parse(&text).map(Some).map_err(D::Error::custom)
        }

        pub fn serialize<S>(duration: &Option<Duration>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            match duration {
                Some(duration) => super::serialize(duration, serializer),
                None => serializer.serialize_none(),
            }
        }
    }

    /// An optional duration that must not be zero.
    ///
    /// Every field read through it is a bound on a wait, and a zero bound has
    /// already passed when the first wait it covers begins, so zero is
    /// refused. An absent key takes the default.
    pub mod nonzero_option {
        use std::time::Duration;

        use serde::{Deserializer, Serializer, de::Error as _};

        pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let duration = super::option::deserialize(deserializer)?;
            if duration == Some(Duration::ZERO) {
                return Err(D::Error::custom("duration must not be zero"));
            }
            Ok(duration)
        }

        pub fn serialize<S>(duration: &Option<Duration>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            super::option::serialize(duration, serializer)
        }
    }
}

/// A `hardy-proto` API the gRPC server can serve, named in `grpc.services`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum GrpcService {
    /// The API remote convergence-layer adapters register through.
    Cla,
    /// The API remote services register through to exchange whole bundles.
    Service,
    /// The API remote applications register through to exchange ADUs.
    Application,
    /// The API remote routing agents register through.
    Routing,
}

// Each name is parsed by the derived `GrpcService` deserializer, the one
// source of the kebab-case mapping, so an unknown name is refused with the
// known ones listed.
fn at_least_one_service<'de, D>(deserializer: D) -> Result<Vec<GrpcService>, D::Error>
where
    D: Deserializer<'de>,
{
    let names = Vec::<String>::deserialize(deserializer)?;
    if names.is_empty() {
        return Err(D::Error::custom(
            "grpc.services must list at least one service",
        ));
    }
    let mut services = Vec::with_capacity(names.len());
    for name in names {
        let service = GrpcService::deserialize(name.as_str().into_deserializer())
            .map_err(|e: value::Error| D::Error::custom(format_args!("grpc.services: {e}")))?;
        if services.contains(&service) {
            return Err(D::Error::custom(format!(
                "grpc.services lists {service:?} more than once"
            )));
        }
        services.push(service);
    }
    Ok(services)
}

/// The `grpc.limits` section: the [`hardy_proto::server::Limits`] of every
/// served API.
///
/// An absent field takes the default documented on the matching `Limits`
/// field.
#[derive(Default, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct LimitsConfig {
    /// The longest a call may take to send its first message. Default: `10s`.
    #[serde(with = "duration::nonzero_option")]
    pub handshake: Option<Duration>,

    /// The longest a client may leave any single wait in a live session
    /// unanswered. Default: `30s`.
    #[serde(with = "duration::nonzero_option")]
    pub idle: Option<Duration>,

    /// The longest an announced delivery or forwarding may wait for the call
    /// that collects it. Default: `30s`.
    #[serde(with = "duration::nonzero_option")]
    pub claim: Option<Duration>,

    /// The time a transfer may spend waiting for its client before
    /// `min-rate` applies. Default: `30s`.
    #[serde(with = "duration::nonzero_option")]
    pub grace: Option<Duration>,

    /// The rate, in bytes per second, a transfer must sustain once its grace
    /// is spent. Default: `1024`.
    ///
    /// Zero disables the rate rule and leaves only `idle`.
    pub min_rate: Option<u64>,

    /// The number of sessions each API serves at once. Default: `64`.
    pub max_sessions: Option<NonZeroUsize>,
}

/// The `grpc` section: the gRPC server remote CLAs, services, applications
/// and routing agents register through.
///
/// An absent section runs no gRPC server.
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct GrpcConfig {
    /// The listen address. Default: `[::1]:50051`.
    #[serde(default)]
    pub address: Option<SocketAddr>,

    /// The APIs to serve, at least one of `application`, `cla`, `service`
    /// and `routing`, each at most once. Required.
    #[serde(deserialize_with = "at_least_one_service")]
    pub services: Vec<GrpcService>,

    /// The time a graceful shutdown waits for open connections to drain
    /// before closing them, as a duration string. Default: `5s`.
    ///
    /// A client holding an unread response stream keeps its connection open
    /// indefinitely, so the drain has a deadline. `0s` closes connections at
    /// once.
    #[serde(default = "default_drain_timeout", with = "duration")]
    pub drain_timeout: Duration,

    /// The limits of every served API, documented on [`LimitsConfig`].
    #[serde(default)]
    pub limits: LimitsConfig,
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::config::{Config, tests::error_chain};

    #[test]
    #[serial]
    fn grpc_no_services_is_refused() {
        let dir = tempdir().unwrap();

        let path = dir.path().join("all-off.yaml");
        fs::write(&path, "grpc:\n  services: []\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("expected a parse error");
        };
        let err = error_chain(&err);
        assert!(err.contains("at least one"), "{err}");

        let path = dir.path().join("missing.yaml");
        fs::write(&path, "grpc:\n  address: \"[::1]:50051\"\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("expected a parse error");
        };
        let err = error_chain(&err);
        assert!(
            err.contains(r#"missing configuration field "grpc.services""#),
            "{err}"
        );
    }

    #[test]
    #[serial]
    fn grpc_unknown_service_is_refused() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("grpc.yaml");
        fs::write(&path, "grpc:\n  services: [\"clas\"]\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("expected a parse error");
        };
        // The known names are listed with the refusal.
        let err = error_chain(&err);
        assert!(err.contains("application"), "{err}");
    }

    #[test]
    #[serial]
    fn grpc_services_list() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("list.yaml");
        fs::write(&path, "grpc:\n  services: [\"application\", \"routing\"]\n").unwrap();

        let config = Config::load(Some(path)).expect("the service list must parse");
        let services = config.grpc.expect("grpc section must be present").services;
        assert_eq!(
            services,
            vec![GrpcService::Application, GrpcService::Routing]
        );
    }

    #[test]
    #[serial]
    fn grpc_drain_timeout_parses_as_a_duration() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.yaml");

        fs::write(&path, "grpc:\n  services: [\"application\"]\n").unwrap();
        let config = Config::load(Some(path.clone())).unwrap();
        assert_eq!(config.grpc.unwrap().drain_timeout, Duration::from_secs(5));

        fs::write(
            &path,
            "grpc:\n  services: [\"application\"]\n  drain-timeout: 0s\n",
        )
        .unwrap();
        let config = Config::load(Some(path.clone())).unwrap();
        assert_eq!(config.grpc.unwrap().drain_timeout, Duration::ZERO);

        fs::write(
            &path,
            "grpc:\n  services: [\"application\"]\n  drain-timeout: eventually\n",
        )
        .unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("a drain-timeout that is not a duration must be refused");
        };
        let err = error_chain(&err);
        assert!(err.contains("invalid duration"), "{err}");
    }

    #[test]
    #[serial]
    fn grpc_limits_parse_as_durations() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.yaml");

        fs::write(&path, "grpc:\n  services: [\"application\"]\n").unwrap();
        let config = Config::load(Some(path.clone())).unwrap();
        let limits = config.grpc.unwrap().limits;
        assert_eq!(limits.handshake, None);
        assert_eq!(limits.idle, None);
        assert_eq!(limits.claim, None);
        assert_eq!(limits.grace, None);
        assert_eq!(limits.min_rate, None);
        assert_eq!(limits.max_sessions, None);

        fs::write(
            &path,
            "grpc:\n  services: [\"application\"]\n  limits:\n    handshake: 11s\n    idle: 1m 12s\n    claim: 13s\n    grace: 14s\n    min-rate: 4096\n    max-sessions: 17\n",
        )
        .unwrap();
        let config = Config::load(Some(path.clone())).unwrap();
        let limits = config.grpc.unwrap().limits;
        assert_eq!(limits.handshake, Some(Duration::from_secs(11)));
        assert_eq!(limits.idle, Some(Duration::from_secs(72)));
        assert_eq!(limits.claim, Some(Duration::from_secs(13)));
        assert_eq!(limits.grace, Some(Duration::from_secs(14)));
        assert_eq!(limits.min_rate, Some(4096));
        assert_eq!(limits.max_sessions, NonZeroUsize::new(17));

        fs::write(
            &path,
            "grpc:\n  services: [\"application\"]\n  limits:\n    idle: 2m\n",
        )
        .unwrap();
        let config = Config::load(Some(path.clone())).unwrap();
        let limits = config.grpc.unwrap().limits;
        assert_eq!(limits.idle, Some(Duration::from_secs(120)));
        assert_eq!(limits.handshake, None);

        fs::write(
            &path,
            "grpc:\n  services: [\"application\"]\n  limits:\n    min-rate: 0\n",
        )
        .unwrap();
        let config = Config::load(Some(path.clone())).unwrap();
        let limits = config.grpc.unwrap().limits;
        assert_eq!(limits.min_rate, Some(0));

        fs::write(
            &path,
            "grpc:\n  services: [\"application\"]\n  limits:\n    idle: forever\n",
        )
        .unwrap();
        let Err(err) = Config::load(Some(path.clone())) else {
            panic!("an idle that is not a duration must be refused");
        };
        let err = error_chain(&err);
        assert!(err.contains("invalid duration"), "{err}");

        fs::write(
            &path,
            "grpc:\n  services: [\"application\"]\n  limits:\n    max-sessions: 0\n",
        )
        .unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("a zero max-sessions must be refused");
        };
        let err = error_chain(&err);
        assert!(err.contains("expected a nonzero usize"), "{err}");
    }

    #[test]
    #[serial]
    fn a_zero_stall_bound_is_refused() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.yaml");

        for key in ["handshake", "idle", "claim", "grace"] {
            fs::write(
                &path,
                format!("grpc:\n  services: [\"application\"]\n  limits:\n    {key}: 0s\n"),
            )
            .unwrap();
            let Err(err) = Config::load(Some(path.clone())) else {
                panic!("{key} must refuse a zero duration");
            };
            let err = error_chain(&err);
            assert!(err.contains("duration must not be zero"), "{key}: {err}");
        }
    }

    #[test]
    #[serial]
    fn grpc_duplicate_service_is_refused() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("dup.yaml");
        fs::write(&path, "grpc:\n  services: [\"cla\", \"cla\"]\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("expected a parse error");
        };
        let err = error_chain(&err);
        assert!(err.contains("more than once"), "{err}");
    }
}
