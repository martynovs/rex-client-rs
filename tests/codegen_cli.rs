use rex_native_client::SNAPSHOT;
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rex-codegen-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn method(snapshot: &mut Value) -> &mut Value {
    snapshot["help"]["methods"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m["name"] == "server.version")
        .unwrap()
}

#[test]
fn unsupported_schema_does_not_overwrite_output() {
    let t = Temp::new();
    let input = t.0.join("bad.json");
    let out = t.0.join("api.rs");
    let mut s: Value = serde_json::from_str(SNAPSHOT).unwrap();
    method(&mut s)["output_schema"]["properties"]["rex_version"]["pattern"] = ".*".into();
    fs::write(&input, s.to_string()).unwrap();
    fs::write(&out, "KEEP").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_rex-codegen"))
        .args(["generate", "--snapshot"])
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("unsupported JSON Schema keyword `pattern`")
    );
    assert_eq!(fs::read_to_string(&out).unwrap(), "KEEP");
}

#[test]
fn drift_exit_code_and_promotion_gate() {
    let t = Temp::new();
    let old = t.0.join("snapshot.json");
    let new = t.0.join("candidate.json");
    fs::write(&old, SNAPSHOT).unwrap();
    let mut s: Value = serde_json::from_str(SNAPSHOT).unwrap();
    method(&mut s)["output_schema"]["properties"]["rex_version"]["type"] = "boolean".into();
    fs::write(&new, s.to_string()).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_rex-codegen"))
        .arg("check")
        .arg("--old")
        .arg(&old)
        .arg("--new")
        .arg(&new)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    let drift: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(drift["needs_review"], true);
    let result = Command::new(env!("CARGO_BIN_EXE_rex-codegen"))
        .arg("promote")
        .arg("--snapshot")
        .arg(&new)
        .arg("--out")
        .arg(&old)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&old).unwrap(), SNAPSHOT);
    let result = Command::new(env!("CARGO_BIN_EXE_rex-codegen"))
        .arg("promote")
        .arg("--snapshot")
        .arg(&new)
        .arg("--out")
        .arg(&old)
        .arg("--accept-breaking")
        .output()
        .unwrap();
    assert!(result.status.success());
    let accepted: Value = serde_json::from_slice(&fs::read(&old).unwrap()).unwrap();
    assert_eq!(accepted, s);
}
