use paperforge_fetch::ledger::Ledger;
use std::process::Command;
use tempfile::tempdir;

#[test]
fn ledger_open_creates_missing_nested_data_directory() {
    let root = tempdir().unwrap();
    let ledger_path = root
        .path()
        .join("nested")
        .join("data")
        .join("ledger.sqlite");
    let ledger =
        Ledger::open(&ledger_path).expect("ledger should create missing parent directories");
    assert!(ledger_path.is_file());
    drop(ledger);
}

#[test]
fn doctor_json_passes_on_a_fresh_data_directory() {
    let root = tempdir().unwrap();
    let data_dir = root.path().join("fresh").join("data");
    let output_dir = root.path().join("output");
    let output = Command::new(env!("CARGO_BIN_EXE_paperforge-fetch"))
        .arg("--no-config")
        .arg("doctor")
        .arg("--json")
        .env("PAPERFORGE_FETCH_DATA_DIR", &data_dir)
        .env("PAPERFORGE_FETCH_OUTPUT_DIR", &output_dir)
        .output()
        .expect("run paperforge-fetch doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!(
            "doctor --json must emit JSON (exit {:?}): {error}\nstdout: {stdout}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(
        report["data_dir_ok"],
        serde_json::Value::Bool(true),
        "doctor report: {report}"
    );
    assert_eq!(
        report["ledger_ok"],
        serde_json::Value::Bool(true),
        "doctor report: {report}"
    );
    assert_eq!(
        report["ok"],
        serde_json::Value::Bool(true),
        "doctor report: {report}"
    );
    assert!(
        output.status.success(),
        "doctor should exit 0 on a healthy fresh install"
    );
    assert!(data_dir.join("ledger.sqlite").is_file());
}
