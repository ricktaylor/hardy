use hardy_otel::LogFormat;
use serde_json::{from_str, to_string};

#[test]
fn log_format_reads_lowercase_names() {
    assert_eq!(
        from_str::<LogFormat>("\"pretty\"").unwrap(),
        LogFormat::Pretty
    );
    assert_eq!(from_str::<LogFormat>("\"json\"").unwrap(), LogFormat::Json);
    assert_eq!(to_string(&LogFormat::Json).unwrap(), "\"json\"");
}

#[test]
fn log_format_defaults_to_pretty() {
    assert_eq!(LogFormat::default(), LogFormat::Pretty);
}
