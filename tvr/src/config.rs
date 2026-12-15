use std::path::PathBuf;

use hardy_async::watcher::WatchMode;
#[cfg(feature = "otel")]
use hardy_otel::LogFormat;
use serde::{Deserialize, Serialize};
use tracing::Level;

/// File watch configuration.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WatchConfig {
    /// Watching disabled.
    None,
    /// OS-native events (inotify/kqueue).
    #[default]
    Native,
    /// Periodic polling (~2s). Works in Docker.
    Poll,
}

impl From<WatchConfig> for Option<WatchMode> {
    fn from(config: WatchConfig) -> Self {
        match config {
            WatchConfig::None => Option::None,
            WatchConfig::Native => Some(WatchMode::Native),
            WatchConfig::Poll => Some(WatchMode::Poll),
        }
    }
}

mod log_level_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::str::FromStr;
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

// Returns the default config directory, platform-specific:
// - Linux: /etc/hardy/
// - macOS: /etc/hardy/
// - Windows: %ProgramData%\hardy\ (via `directories` crate), or exe directory as fallback
fn default_config_dir() -> PathBuf {
    #[cfg(unix)]
    return PathBuf::from("/etc/hardy");

    #[cfg(windows)]
    return directories::BaseDirs::new()
        .map(|dirs| dirs.data_local_dir().join("hardy"))
        .unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()))
                .unwrap_or_else(|| PathBuf::from("."))
        });
}

fn default_config_path() -> PathBuf {
    default_config_dir().join("tvr")
}

// Returns `config_file`, else the path in `HARDY_TVR_CONFIG_FILE`, else the
// platform default.
pub fn config_file(config_file: Option<PathBuf>) -> PathBuf {
    config_file
        .or_else(|| {
            std::env::var("HARDY_TVR_CONFIG_FILE")
                .ok()
                .map(PathBuf::from)
        })
        .unwrap_or_else(default_config_path)
}

fn default_log_level() -> Level {
    Level::INFO
}

fn default_bpa_address() -> String {
    "http://[::1]:50051".to_string()
}

fn default_agent_name() -> String {
    "hardy-tvr".to_string()
}

fn default_priority() -> u32 {
    100
}

fn default_grpc_listen() -> std::net::SocketAddr {
    std::net::SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 50052)
}

// TVR agent configuration, loaded from a TOML/YAML/JSON config file
// with environment variable overrides (`HARDY_TVR_` prefix).
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "kebab-case")]
pub struct Config {
    // Logging level. Default: `INFO`.
    #[serde(default = "default_log_level", with = "log_level_serde")]
    pub log_level: Level,

    /// Defaults to [`LogFormat::Pretty`].
    ///
    /// Present only in builds with the `otel` feature.
    #[cfg(feature = "otel")]
    #[serde(default)]
    pub log_format: LogFormat,

    // The address of the BPA gRPC server. Default: `"http://[::1]:50051"`.
    #[serde(default = "default_bpa_address")]
    pub bpa_address: String,

    // Agent name registered with BPA (used as the route source in the FIB).
    // Default: `"hardy-tvr"`.
    #[serde(default = "default_agent_name")]
    pub agent_name: String,

    // Default priority for contacts that do not specify an explicit priority.
    // Default: `100`.
    #[serde(default = "default_priority")]
    pub priority: u32,

    // Path to a contact plan file. Default: `None` (no file source).
    #[serde(default)]
    pub contact_plan: Option<PathBuf>,

    // Watch the contact plan file for changes and auto-reload.
    // Values: "native" (default), "poll" (works in Docker), "none" to disable.
    #[serde(default)]
    pub watch: WatchConfig,

    // Socket address for the TVR gRPC session service.
    // Default: `[::1]:50052`.
    #[serde(default = "default_grpc_listen")]
    pub grpc_listen: std::net::SocketAddr,
}

impl Config {
    // Load configuration from file and environment variables.
    //
    // Resolution order (highest priority first):
    // 1. Environment variables (`HARDY_TVR_<FIELD>`)
    // 2. Config file (the path `config_file` resolves)
    //
    // Supports TOML, YAML, and JSON formats (detected by file extension).
    pub fn load(config_file: Option<PathBuf>) -> anyhow::Result<Config> {
        let config_file = self::config_file(config_file);

        let source_file = config::File::with_name(&config_file.to_string_lossy());
        let source_env = config::Environment::with_prefix("HARDY_TVR")
            .prefix_separator("_")
            .separator("__")
            .convert_case(config::Case::Kebab)
            .try_parsing(true);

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
    use super::*;
    use serial_test::serial;

    // Helper: write a config file and load it.
    fn write_and_load(name: &str, content: &str) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        Config::load(Some(path)).unwrap()
    }

    // Sets env vars for its lifetime and removes them on drop, so a
    // panicking assertion cannot leak them into the other #[serial] tests.
    // Removal (rather than restoring a prior value) is deliberate: an
    // ambient HARDY_TVR_* would corrupt the unguarded config tests anyway,
    // so clearing it is the safer disposition.
    struct EnvGuard(Vec<&'static str>);

    impl EnvGuard {
        fn set<V: AsRef<std::ffi::OsStr>>(vars: &[(&'static str, V)]) -> Self {
            for (name, value) in vars {
                unsafe { std::env::set_var(name, value) };
            }
            Self(vars.iter().map(|(name, _)| *name).collect())
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for name in &self.0 {
                unsafe { std::env::remove_var(name) };
            }
        }
    }

    // Empty config file produces sensible defaults.
    #[test]
    #[serial]
    fn empty_config_has_defaults() {
        let config = write_and_load("empty.yaml", "");
        assert_eq!(config.log_level, Level::INFO);
        assert_eq!(config.bpa_address, "http://[::1]:50051");
        assert_eq!(config.agent_name, "hardy-tvr");
        assert_eq!(config.priority, 100);
        assert!(config.contact_plan.is_none());
        assert!(matches!(config.watch, WatchConfig::Native));
        assert_eq!(
            config.grpc_listen,
            std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], 50052))
        );
    }

    // YAML config file overrides defaults.
    #[test]
    #[serial]
    fn yaml_overrides_defaults() {
        let config = write_and_load(
            "test.yaml",
            r#"
log-level: debug
bpa-address: "http://10.0.0.1:50051"
agent-name: "my-tvr"
priority: 200
contact-plan: "/etc/hardy/contacts"
watch: poll
grpc-listen: "[::]:9999"
"#,
        );
        assert_eq!(config.log_level, Level::DEBUG);
        assert_eq!(config.bpa_address, "http://10.0.0.1:50051");
        assert_eq!(config.agent_name, "my-tvr");
        assert_eq!(config.priority, 200);
        assert_eq!(
            config.contact_plan.unwrap(),
            PathBuf::from("/etc/hardy/contacts")
        );
        assert!(matches!(config.watch, WatchConfig::Poll));
    }

    // TOML config file works identically to YAML.
    #[test]
    #[serial]
    fn toml_config() {
        let config = write_and_load(
            "test.toml",
            r#"
log-level = "warn"
bpa-address = "http://10.0.0.2:50051"
agent-name = "toml-tvr"
priority = 50
"#,
        );
        assert_eq!(config.log_level, Level::WARN);
        assert_eq!(config.bpa_address, "http://10.0.0.2:50051");
        assert_eq!(config.agent_name, "toml-tvr");
        assert_eq!(config.priority, 50);
    }

    // JSON config file works identically to YAML.
    #[test]
    #[serial]
    fn json_config() {
        let config = write_and_load(
            "test.json",
            r#"{
    "log-level": "error",
    "agent-name": "json-tvr",
    "priority": 1
}"#,
        );
        assert_eq!(config.log_level, Level::ERROR);
        assert_eq!(config.agent_name, "json-tvr");
        assert_eq!(config.priority, 1);
    }

    // Environment variables override config file values.
    #[test]
    #[serial]
    fn env_overrides_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.yaml");
        std::fs::write(&path, "log-level: info\nagent-name: file-tvr\n").unwrap();

        let _env = EnvGuard::set(&[
            ("HARDY_TVR_LOG_LEVEL", "debug"),
            ("HARDY_TVR_AGENT_NAME", "env-tvr"),
        ]);
        let config = Config::load(Some(path)).unwrap();

        assert_eq!(
            config.log_level,
            Level::DEBUG,
            "env var should override log level"
        );
        assert_eq!(
            config.agent_name, "env-tvr",
            "env var should override agent name"
        );
    }

    // Missing config file returns an error.
    #[test]
    #[serial]
    fn missing_config_file_errors() {
        let result = Config::load(Some(PathBuf::from("/nonexistent/path/config")));
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn config_file_prefers_argument_then_env() {
        let explicit = PathBuf::from("/explicit/tvr.yaml");
        {
            let _env = EnvGuard::set(&[("HARDY_TVR_CONFIG_FILE", "/from-env/tvr.yaml")]);
            assert_eq!(config_file(Some(explicit.clone())), explicit);
            assert_eq!(config_file(None), PathBuf::from("/from-env/tvr.yaml"));
        }
        assert_eq!(config_file(None), default_config_path());
    }

    #[cfg(feature = "otel")]
    #[test]
    #[serial]
    fn log_format_from_file_and_env() {
        let config = write_and_load("format.yaml", "log-format: json\n");
        assert_eq!(config.log_format, LogFormat::Json);

        let config = write_and_load("default.yaml", "log-level: info\n");
        assert_eq!(config.log_format, LogFormat::Pretty);

        let _env = EnvGuard::set(&[("HARDY_TVR_LOG_FORMAT", "pretty")]);
        let config = write_and_load("override.yaml", "log-format: json\n");
        assert_eq!(config.log_format, LogFormat::Pretty);
    }

    #[cfg(feature = "otel")]
    #[test]
    #[serial]
    fn invalid_log_format_errors() {
        for value in ["yaml", "JSON"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bad.yaml");
            std::fs::write(&path, format!("log-format: {value}\n")).unwrap();
            let Err(err) = Config::load(Some(path)) else {
                panic!("log-format: {value} should be refused");
            };
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "enum LogFormat does not have variant constructor {value} for key `log-format`"
                )
            );
        }
    }

    // Invalid log level in config file returns an error.
    #[test]
    #[serial]
    fn invalid_log_level_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.yaml");
        std::fs::write(&path, "log-level: banana\n").unwrap();
        let result = Config::load(Some(path));
        assert!(result.is_err());
    }

    // Malformed YAML returns an error.
    #[test]
    #[serial]
    fn malformed_yaml_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.yaml");
        std::fs::write(&path, "agent-name: [broken\n").unwrap();
        let result = Config::load(Some(path));
        assert!(result.is_err());
    }

    // Malformed TOML returns an error.
    #[test]
    #[serial]
    fn malformed_toml_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        std::fs::write(&path, "log-level = \n").unwrap();
        let result = Config::load(Some(path));
        assert!(result.is_err());
    }

    // Unknown fields are silently ignored.
    #[test]
    #[serial]
    fn unknown_fields_ignored() {
        let config = write_and_load(
            "extra.yaml",
            r#"
log-level: warn
this-field-does-not-exist: 42
"#,
        );
        assert_eq!(config.log_level, Level::WARN);
    }

    // Contact plan path is preserved.
    #[test]
    #[serial]
    fn contact_plan_path() {
        let config = write_and_load("plan.yaml", "contact-plan: /tmp/contacts.txt\n");
        assert_eq!(
            config.contact_plan.unwrap(),
            PathBuf::from("/tmp/contacts.txt")
        );
    }

    // Watch disabled explicitly.
    #[test]
    #[serial]
    fn watch_disabled() {
        let config = write_and_load("nowatch.yaml", "watch: none\n");
        assert!(matches!(config.watch, WatchConfig::None));
    }

    // Priority zero is valid.
    #[test]
    #[serial]
    fn priority_zero() {
        let config = write_and_load("prio.yaml", "priority: 0\n");
        assert_eq!(config.priority, 0);
    }
}
