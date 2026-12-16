#![cfg(feature = "otel")]

use std::{fs::write, process::Command};

use serde_json::{Value, from_str};
use tempfile::tempdir;

#[test]
fn registration_error_is_a_json_record() {
    let dir = tempdir().unwrap();
    let config_file = dir.path().join("config.toml");
    write(
        &config_file,
        "log-format = \"json\"\nbpa-address = \"http://127.0.0.1:1\"\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_hardy-tvr"))
        .arg("--config")
        .arg(&config_file)
        .env_remove("RUST_LOG")
        .output()
        .unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(output.stdout, b"");
    let records: Vec<Value> = stderr.lines().map(|line| from_str(line).unwrap()).collect();
    let last = records.last().unwrap();
    assert_eq!(last["level"], "ERROR", "{stderr}");
    assert_eq!(
        last["message"], "RoutingAgent registration failed: transport error",
        "{stderr}"
    );
}
