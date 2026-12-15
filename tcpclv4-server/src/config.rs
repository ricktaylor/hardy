use std::{env, path::PathBuf};

#[cfg(feature = "otel")]
use hardy_otel::LogFormat;
use hardy_tcpclv4::config::Config as ClaConfig;
use serde::{Deserialize, Serialize};
use tracing::Level;

mod log_level_serde {
    use std::str::FromStr;

    use serde::{Deserialize, Deserializer, Serializer};
    use tracing::Level;

    pub fn serialize<S>(level: &Level, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(level.as_str())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Level, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Level::from_str(&s).map_err(serde::de::Error::custom)
    }
}

fn default_config_dir() -> PathBuf {
    #[cfg(unix)]
    return PathBuf::from("/etc/hardy");

    #[cfg(windows)]
    return directories::BaseDirs::new()
        .map(|dirs| dirs.data_local_dir().join("hardy"))
        .unwrap_or_else(|| {
            env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()))
                .unwrap_or_else(|| PathBuf::from("."))
        });
}

fn default_config_path() -> PathBuf {
    default_config_dir().join("tcpclv4")
}

const CONFIG_FILE_VAR: &str = "HARDY_TCPCLV4_CONFIG_FILE";

/// Returns `config_file`, else the path in `HARDY_TCPCLV4_CONFIG_FILE`, else
/// the platform default.
pub fn config_file(config_file: Option<PathBuf>) -> PathBuf {
    config_file
        .or_else(|| env::var(CONFIG_FILE_VAR).ok().map(PathBuf::from))
        .unwrap_or_else(default_config_path)
}

fn default_log_level() -> Level {
    Level::INFO
}

fn default_bpa_address() -> String {
    "http://[::1]:50051".to_string()
}

fn default_cla_name() -> String {
    env!("CARGO_PKG_NAME").to_string()
}

/// The server's own keys sit at the top level and the TCPCLv4 settings in a
/// `cla` table (`HARDY_TCPCLV4_CLA__…` in the environment).
///
/// Both levels refuse unknown keys.
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// Defaults to `INFO`.
    #[serde(default = "default_log_level", with = "log_level_serde")]
    pub log_level: Level,

    /// Defaults to `pretty`.
    ///
    /// Present only in builds with the `otel` feature.
    #[cfg(feature = "otel")]
    #[serde(default)]
    pub log_format: LogFormat,

    /// Defaults to `http://[::1]:50051`.
    #[serde(default = "default_bpa_address")]
    pub bpa_address: String,

    /// Defaults to the crate package name.
    #[serde(default = "default_cla_name")]
    pub cla_name: String,

    /// Resolved via DNS and dialled at startup, and again whenever no session
    /// to one remains, at most once every 5 seconds.
    #[serde(default)]
    pub peers: Vec<String>,

    /// The shared schema of `hardy_tcpclv4::config`, also read by
    /// `hardy-bpa-server`'s `clas:` entries.
    #[serde(default)]
    pub cla: ClaConfig,
}

impl Config {
    /// Reads the file [`config_file`] resolves.
    ///
    /// Environment variables prefixed `HARDY_TCPCLV4_` override the file.
    pub fn load(config_file: Option<PathBuf>) -> anyhow::Result<Config> {
        let config_file = self::config_file(config_file);

        let source_file = config::File::with_name(&config_file.to_string_lossy());
        // `CONFIG_FILE_VAR` is excluded so the strict schema does not refuse
        // it; `vars_os` skips non-Unicode variables instead of panicking.
        let overrides: config::Map<String, String> = env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(key, _)| key != CONFIG_FILE_VAR)
            .collect();
        let source_env = config::Environment::with_prefix("HARDY_TCPCLV4")
            .prefix_separator("_")
            .separator("__")
            .convert_case(config::Case::Kebab)
            .try_parsing(true)
            .source(Some(overrides));

        let config = config::Config::builder()
            .add_source(source_file)
            .add_source(source_env)
            .build()?
            .try_deserialize()?;

        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;
    use std::{
        env::{remove_var, set_var},
        ffi::OsStr,
        fs,
        io::Write,
        net::SocketAddr,
    };

    use hardy_async::TaskPool;
    use hardy_tcpclv4::{
        Error as Tcpclv4Error, KeepaliveInterval,
        tls::{ClientAuth, Error as TlsError},
    };
    use serial_test::serial;

    use super::*;
    use crate::server::Tcpclv4Server;

    fn write_and_load(name: &str, content: &str) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        fs::write(&path, content).unwrap();
        Config::load(Some(path)).unwrap()
    }

    // Removes the vars on drop, so a failed assertion cannot leak them (T9).
    struct EnvGuard(Vec<&'static str>);

    impl EnvGuard {
        fn set<V: AsRef<OsStr>>(vars: &[(&'static str, V)]) -> Self {
            for (name, value) in vars {
                // SAFETY: every test in this binary that reads or writes the
                // environment is #[serial], so no other thread touches it.
                unsafe { set_var(name, value) };
            }
            Self(vars.iter().map(|(name, _)| *name).collect())
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for name in &self.0 {
                // SAFETY: every test in this binary that reads or writes the
                // environment is #[serial], so no other thread touches it.
                unsafe { remove_var(name) };
            }
        }
    }

    #[test]
    #[serial]
    fn empty_config_has_defaults() {
        let config = write_and_load("empty.toml", "");
        assert_eq!(config.bpa_address, "http://[::1]:50051");
        assert_eq!(config.cla_name, env!("CARGO_PKG_NAME"));
        assert_eq!(config.log_level, Level::INFO);
        assert!(
            config.cla.listeners.is_none(),
            "absent maps to the registered default listener"
        );
        assert!(
            config.cla.segment_mru.is_none(),
            "absent keys defer to the builder defaults"
        );
        assert!(config.cla.tls.is_none(), "plaintext by default");
        // The all-defaults build would bind the IANA-registered [::]:4556.
    }

    #[test]
    #[serial]
    fn toml_overrides_defaults() {
        let config = write_and_load(
            "test.toml",
            r#"
bpa-address = "http://10.0.0.1:50051"
cla-name = "test-cla"
log-level = "debug"

[cla]
listeners = ["0.0.0.0:9999"]
segment-mru = 8192
keepalive-interval = 30
"#,
        );
        assert_eq!(config.bpa_address, "http://10.0.0.1:50051");
        assert_eq!(config.cla_name, "test-cla");
        assert_eq!(config.log_level, Level::DEBUG);
        assert_eq!(
            config.cla.listeners.unwrap(),
            vec![SocketAddr::from(([0, 0, 0, 0], 9999))]
        );
        assert_eq!(config.cla.segment_mru, Some(NonZeroU64::new(8192).unwrap()));
        assert_eq!(
            config.cla.keepalive_interval,
            Some(KeepaliveInterval::new(30))
        );
    }

    #[test]
    #[serial]
    fn yaml_config() {
        let config = write_and_load(
            "test.yaml",
            r#"
bpa-address: "http://10.0.0.2:50051"
cla-name: "yaml-cla"
log-level: "warn"
cla:
  segment-mru: 4096
"#,
        );
        assert_eq!(config.bpa_address, "http://10.0.0.2:50051");
        assert_eq!(config.cla_name, "yaml-cla");
        assert_eq!(config.log_level, Level::WARN);
        assert_eq!(config.cla.segment_mru, Some(NonZeroU64::new(4096).unwrap()));
    }

    #[test]
    #[serial]
    fn json_config() {
        let config = write_and_load(
            "test.json",
            r#"{
    "bpa-address": "http://10.0.0.3:50051",
    "cla-name": "json-cla",
    "log-level": "error"
}"#,
        );
        assert_eq!(config.bpa_address, "http://10.0.0.3:50051");
        assert_eq!(config.cla_name, "json-cla");
        assert_eq!(config.log_level, Level::ERROR);
    }

    #[test]
    #[serial]
    fn env_overrides_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.toml");
        let mut f = fs::File::create(&path).unwrap();
        writeln!(
            f,
            r#"
bpa-address = "http://file-value:50051"
cla-name = "file-cla"
log-level = "warn"
"#
        )
        .unwrap();

        let _env = EnvGuard::set(&[
            ("HARDY_TCPCLV4_BPA_ADDRESS", "http://env-value:50051"),
            ("HARDY_TCPCLV4_LOG_LEVEL", "error"),
        ]);
        let config = Config::load(Some(path)).unwrap();

        assert_eq!(
            config.bpa_address, "http://env-value:50051",
            "env var should override file"
        );
        assert_eq!(
            config.cla_name, "file-cla",
            "non-overridden value should come from file"
        );
        assert_eq!(
            config.log_level,
            Level::ERROR,
            "env var should override log level"
        );
    }

    #[test]
    #[serial]
    fn env_overrides_nested_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.toml");
        fs::write(&path, "").unwrap();

        let _env = EnvGuard::set(&[("HARDY_TCPCLV4_CLA__SEGMENT_MRU", "32768")]);
        let config = Config::load(Some(path)).unwrap();

        assert_eq!(
            config.cla.segment_mru,
            Some(NonZeroU64::new(32768).unwrap())
        );
    }

    #[test]
    #[serial]
    fn config_file_env_var_is_not_a_schema_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("via-env.toml");
        fs::write(&path, "log-level = \"warn\"\n").unwrap();

        let _env = EnvGuard::set(&[("HARDY_TCPCLV4_CONFIG_FILE", &path)]);
        let result = Config::load(None);

        let config = result.expect("the loader's own env var must not be a schema error");
        assert_eq!(config.log_level, Level::WARN);
    }

    #[test]
    #[serial]
    fn missing_config_file_errors() {
        let result = Config::load(Some(PathBuf::from("/nonexistent/path/config")));
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn config_file_prefers_argument_then_env() {
        let explicit = PathBuf::from("/explicit/tcpclv4.toml");
        {
            let _env = EnvGuard::set(&[("HARDY_TCPCLV4_CONFIG_FILE", "/from-env/tcpclv4.toml")]);
            assert_eq!(config_file(Some(explicit.clone())), explicit);
            assert_eq!(config_file(None), PathBuf::from("/from-env/tcpclv4.toml"));
        }
        assert_eq!(config_file(None), default_config_path());
    }

    #[cfg(feature = "otel")]
    #[test]
    #[serial]
    fn log_format_from_file_and_env() {
        let config = write_and_load("format.toml", "log-format = \"json\"\n");
        assert_eq!(config.log_format, LogFormat::Json);

        let config = write_and_load("default.toml", "log-level = \"info\"\n");
        assert_eq!(config.log_format, LogFormat::Pretty);

        let _env = EnvGuard::set(&[("HARDY_TCPCLV4_LOG_FORMAT", "pretty")]);
        let config = write_and_load("override.toml", "log-format = \"json\"\n");
        assert_eq!(config.log_format, LogFormat::Pretty);
    }

    #[cfg(feature = "otel")]
    #[test]
    #[serial]
    fn invalid_log_format_errors() {
        for value in ["yaml", "JSON"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bad.toml");
            fs::write(&path, format!("log-format = \"{value}\"\n")).unwrap();
            let Err(err) = Config::load(Some(path)) else {
                panic!("log-format = {value} should be refused");
            };
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "enum LogFormat does not have variant constructor {value} for key `log-format`"
                )
            );
        }
    }

    #[cfg(not(feature = "otel"))]
    #[test]
    #[serial]
    fn log_format_refused_without_otel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("format.toml");
        fs::write(&path, "log-format = \"json\"\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("log-format should be refused without the otel feature");
        };
        assert_eq!(
            format!("{err:#}"),
            "unknown field `log-format`, expected one of `log-level`, `bpa-address`, `cla-name`, `peers`, `cla`"
        );
    }

    #[test]
    #[serial]
    fn invalid_log_level_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        fs::write(&path, "log-level = \"banana\"").unwrap();
        let result = Config::load(Some(path));
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn negative_segment_mru_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        fs::write(&path, "[cla]\nsegment-mru = -1").unwrap();
        let result = Config::load(Some(path));
        assert!(result.is_err());
    }

    // The schema carries the invariants as `NonZero` types and the
    // `ContactTimeout` adapter.
    #[test]
    #[serial]
    fn parse_rejects_invalid_scalars() {
        for (name, content, message) in [
            ("zero-segment-mru.toml", "segment-mru = 0\n", "nonzero"),
            ("zero-transfer-mru.toml", "transfer-mru = 0\n", "nonzero"),
            (
                "zero-rate-limit.toml",
                "connection-rate-limit = 0\n",
                "nonzero",
            ),
            (
                "zero-outstanding-transfers.toml",
                "max-outstanding-transfers = 0\n",
                "nonzero",
            ),
            (
                "contact-timeout-zero.toml",
                "contact-timeout = 0\n",
                "between 1 and 60",
            ),
            (
                "contact-timeout-oob.toml",
                "contact-timeout = 61\n",
                "between 1 and 60",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            fs::write(&path, format!("[cla]\n{content}")).unwrap();
            let Err(err) = Config::load(Some(path)) else {
                panic!("{name}: expected a parse error");
            };
            let err = err.to_string();
            assert!(err.contains(message), "{name}: {err}");
        }
    }

    #[test]
    #[serial]
    fn invalid_listener_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        fs::write(&path, "[cla]\nlisteners = [\"not-an-address\"]").unwrap();
        let result = Config::load(Some(path));
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn tls_full_config() {
        let config = write_and_load(
            "tls.yaml",
            r#"
cla:
  tls:
    required: true
    ca-certs: "/etc/hardy/ca"
    identity:
      cert-file: "/etc/hardy/certs/server.crt"
      key-file: "/etc/hardy/private/server.key"
    client-auth: "required"
"#,
        );
        let tls = config.cla.tls.unwrap();
        assert!(tls.required);
        assert_eq!(tls.ca_certs, Some(PathBuf::from("/etc/hardy/ca")));
        assert!(!tls.insecure_skip_verify);
        let identity = tls.identity.unwrap();
        assert_eq!(
            identity.cert_file,
            PathBuf::from("/etc/hardy/certs/server.crt")
        );
        assert_eq!(
            identity.key_file,
            PathBuf::from("/etc/hardy/private/server.key")
        );
        assert_eq!(tls.client_auth, ClientAuth::Required);
    }

    #[test]
    #[serial]
    fn private_key_file_alias() {
        let config = write_and_load(
            "alias.yaml",
            r#"
cla:
  tls:
    insecure-skip-verify: true
    identity:
      cert-file: "/etc/hardy/certs/server.crt"
      private-key-file: "/etc/hardy/private/server.key"
"#,
        );
        assert_eq!(
            config.cla.tls.unwrap().identity.unwrap().key_file,
            PathBuf::from("/etc/hardy/private/server.key")
        );
    }

    #[test]
    #[serial]
    fn lone_identity_half_rejected_at_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lone-cert-half.toml");
        fs::write(
            &path,
            "[cla.tls]\ninsecure-skip-verify = true\n\n[cla.tls.identity]\ncert-file = \"c.pem\"\n",
        )
        .unwrap();
        assert!(
            Config::load(Some(path)).is_err(),
            "expected a parse error for an identity missing its key-file"
        );
    }

    #[test]
    #[serial]
    fn malformed_toml_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        fs::write(&path, "bpa-address = \n").unwrap();
        let result = Config::load(Some(path));
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn malformed_yaml_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.yaml");
        fs::write(&path, "bpa-address: [broken\n").unwrap();
        let result = Config::load(Some(path));
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn unknown_fields_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extra.toml");
        fs::write(&path, "log-level = \"warn\"\nthis-does-not-exist = 42\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("expected a parse error");
        };
        let err = err.to_string();
        assert!(
            err.contains("this-does-not-exist") && err.contains("bpa-address"),
            "{err}"
        );

        // The removed single-listener key names its replacement, the hint a
        // migrating operator needs.
        let path = dir.path().join("address.toml");
        fs::write(&path, "[cla]\naddress = \"127.0.0.1:4556\"\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("expected a parse error");
        };
        let err = err.to_string();
        assert!(
            err.contains("address") && err.contains("listeners"),
            "{err}"
        );

        // `tls.insecure` is refused with the deliberately loud key named, not
        // ignored.
        let path = dir.path().join("bare-insecure.toml");
        fs::write(&path, "[cla.tls]\ninsecure = true\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("expected a parse error");
        };
        let err = err.to_string();
        assert!(err.contains("insecure-skip-verify"), "{err}");
    }

    #[test]
    #[serial]
    fn a_flat_tcpclv4_key_points_at_cla() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flat.toml");
        fs::write(&path, "segment-mru = 8192\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("a top-level TCPCLv4 key must be refused");
        };
        let err = err.to_string();
        assert!(err.contains("segment-mru") && err.contains("cla"), "{err}");

        let path = dir.path().join("flat-env.toml");
        fs::write(&path, "").unwrap();
        let result = {
            let _env = EnvGuard::set(&[("HARDY_TCPCLV4_SEGMENT_MRU", "8192")]);
            Config::load(Some(path))
        };
        let Err(err) = result else {
            panic!("a flat TCPCLv4 env var must be refused");
        };
        let err = err.to_string();
        assert!(err.contains("segment-mru") && err.contains("cla"), "{err}");
    }

    #[test]
    #[serial]
    fn tcpclv4_scalars_are_coerced() {
        let config = write_and_load(
            "coerce.yaml",
            "cla:\n  segment-mru: \"8192\"\n  tls:\n    insecure-skip-verify: true\n    required: yes\n",
        );
        assert_eq!(config.cla.segment_mru, NonZeroU64::new(8192));
        assert!(config.cla.tls.unwrap().required);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coerce-env.toml");
        fs::write(&path, "[cla.tls]\ninsecure-skip-verify = true\n").unwrap();
        let _env = EnvGuard::set(&[("HARDY_TCPCLV4_CLA__TLS__REQUIRED", "1")]);
        let result = Config::load(Some(path));

        assert!(result.unwrap().cla.tls.unwrap().required);
    }

    #[test]
    #[serial]
    fn example_configs_parse() {
        let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for name in ["example_config.toml", "example_config.yaml"] {
            Config::load(Some(crate_dir.join(name)))
                .unwrap_or_else(|e| panic!("{name} must parse: {e}"));
        }
    }

    #[test]
    #[serial]
    fn large_segment_mru() {
        let config = write_and_load("large.toml", "[cla]\nsegment-mru = 1073741824\n");
        assert_eq!(
            config.cla.segment_mru,
            Some(NonZeroU64::new(1073741824).unwrap())
        );
    }

    #[test]
    #[serial]
    fn empty_listeners_is_dial_only() {
        let config = write_and_load("dial_only.yaml", "cla:\n  listeners: []\n");
        assert_eq!(config.cla.listeners, Some(vec![]));
        Tcpclv4Server::new(config, TaskPool::new()).expect("a dial-only build binds nothing");
    }

    // An earlier schema used `null` to disable keepalives.
    #[test]
    #[serial]
    fn keepalive_null_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("null-keepalive.yaml");
        fs::write(&path, "cla:\n  keepalive-interval: null\n").unwrap();
        let Err(err) = Config::load(Some(path)) else {
            panic!("expected a parse error");
        };
        let err = err.to_string();
        assert!(err.contains("keepalive"), "{err}");
    }

    #[test]
    #[serial]
    fn keepalive_zero() {
        let config = write_and_load(
            "keepalive.toml",
            "[cla]\nlisteners = [\"127.0.0.1:0\"]\nkeepalive-interval = 0\n",
        );
        assert_eq!(
            config.cla.keepalive_interval,
            Some(KeepaliveInterval::DISABLED)
        );
        Tcpclv4Server::new(config, TaskPool::new()).expect("0 disables keepalives");
    }

    #[test]
    #[serial]
    fn building_delegates_to_the_library() {
        let config = write_and_load(
            "no-anchor.toml",
            "[cla]\nlisteners = []\n\n[cla.tls]\nrequired = true\n",
        );
        let Err(err) = Tcpclv4Server::new(config, TaskPool::new()) else {
            panic!("TLS without a trust anchor must fail to build");
        };
        assert!(
            matches!(
                err.downcast_ref::<Tcpclv4Error>(),
                Some(Tcpclv4Error::Tls(TlsError::NoTrustAnchor))
            ),
            "{err:?}"
        );
    }
}
