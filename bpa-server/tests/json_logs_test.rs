#![cfg(feature = "otel")]

use std::{fs::write, process::Command};

use serde_json::{Value, from_str};
use tempfile::tempdir;

#[test]
fn startup_error_is_a_json_record() {
    let dir = tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    write(&blocker, "").unwrap();
    let routes_file = blocker.join("routes");
    let config_file = dir.path().join("config.yaml");
    write(
        &config_file,
        format!(
            "log-format: json\n\
             storage:\n  metadata:\n    type: memory\n  bundle:\n    type: memory\n\
             static-routes:\n  routes-file: \"{}\"\n",
            routes_file.display()
        ),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_hardy-bpa-server"))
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
        last["message"],
        format!(
            "Failed to canonicalise routes_file '{}': Not a directory (os error 20)",
            routes_file.display()
        ),
        "{stderr}"
    );
}
