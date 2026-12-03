use std::{fs, path::PathBuf, process::Command};

const SNAPSHOT: &str = include_str!("../../schema/snapshot.json");

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn offline_cli_generates_from_the_pinned_snapshot_and_reports_revision_drift() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("rex-schema-cli-{}", std::process::id())));
    fs::create_dir_all(&scratch.0).unwrap();
    let input = scratch.0.join("snapshot.json");
    let output = scratch.0.join("nested/api.rs");
    fs::write(&input, SNAPSHOT).unwrap();
    let generated = Command::new(env!("CARGO_BIN_EXE_rex-schema"))
        .arg("generate")
        .arg(&input)
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let snapshot: rex_schema::Snapshot = serde_json::from_str(SNAPSHOT).unwrap();
    let expected = rex_schema::generate(&snapshot).unwrap();
    assert_eq!(fs::read_to_string(&output).unwrap(), expected.source);
    assert_eq!(
        fs::read_to_string(output.with_extension("rs.manifest.json")).unwrap(),
        serde_json::to_string_pretty(&expected.manifest).unwrap()
    );

    let candidate = scratch.0.join("candidate.json");
    let mut snapshot = snapshot;
    snapshot.version["api_revision"] = serde_json::json!(snapshot.revision().unwrap() + 1);
    fs::write(&candidate, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let drift = Command::new(env!("CARGO_BIN_EXE_rex-schema"))
        .arg("check")
        .arg(&input)
        .arg(&candidate)
        .output()
        .unwrap();
    assert_eq!(drift.status.code(), Some(2));
    let report: serde_json::Value = serde_json::from_slice(&drift.stdout).unwrap();
    assert_eq!(report["needs_review"], true);
}
