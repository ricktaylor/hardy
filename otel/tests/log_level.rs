//! `LogLevel`: the `log-level` setting's parsing, defaults and spelling.

use hardy_otel::{LogLevel, ParseLogLevelError};
use tracing::Level;

const LEVELS: [(Level, &str); 5] = [
    (Level::ERROR, "error"),
    (Level::WARN, "warn"),
    (Level::INFO, "info"),
    (Level::DEBUG, "debug"),
    (Level::TRACE, "trace"),
];

#[test]
fn default_is_info() {
    assert_eq!(LogLevel::default(), Level::INFO);
}

#[test]
fn names_parse_in_any_case() {
    for (level, name) in LEVELS {
        assert_eq!(name.parse::<LogLevel>().unwrap(), level);
        assert_eq!(name.to_uppercase().parse::<LogLevel>().unwrap(), level);
    }
}

#[test]
fn numeric_forms_parse() {
    for (number, (level, _)) in (1..).zip(LEVELS) {
        assert_eq!(number.to_string().parse::<LogLevel>().unwrap(), level);
    }
}

#[test]
fn unknown_names_are_refused() {
    for input in ["banana", "", "0", "6", "warning"] {
        assert_eq!(
            input.parse::<LogLevel>().unwrap_err(),
            ParseLogLevelError::Unknown(input.to_owned())
        );
    }
}

#[test]
fn display_writes_the_lowercase_name() {
    for (level, name) in LEVELS {
        assert_eq!(LogLevel::from(level).to_string(), name);
    }
}

#[test]
fn converts_to_and_compares_with_a_level() {
    let level = LogLevel::from(Level::WARN);
    assert_eq!(Level::from(level), Level::WARN);
    assert_eq!(level, Level::WARN);
    assert_eq!(Level::WARN, level);
    assert_ne!(level, Level::ERROR);
    assert_ne!(Level::ERROR, level);
}

#[cfg(feature = "serde")]
mod serde {
    use serde_json::{Value, from_value, to_value};

    use super::*;

    #[test]
    fn deserializes_from_a_name() {
        let level: LogLevel = from_value(Value::from("debug")).unwrap();
        assert_eq!(level, Level::DEBUG);
    }

    #[test]
    fn serializes_the_lowercase_name_and_parses_back() {
        for (level, name) in LEVELS {
            let value = to_value(LogLevel::from(level)).unwrap();
            assert_eq!(value, Value::from(name));
            assert_eq!(from_value::<LogLevel>(value).unwrap(), level);
        }
    }

    #[test]
    fn an_unknown_name_is_refused() {
        let err = from_value::<LogLevel>(Value::from("banana")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid log level 'banana': expected error, warn, info, debug, trace, or a number 1-5"
        );
    }
}
