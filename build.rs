use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=schema/snapshot.json");
    let path =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("schema/snapshot.json");
    let snapshot: rex_schema::Snapshot =
        serde_json::from_slice(&fs::read(&path).expect("read pinned schema snapshot"))
            .expect("parse snapshot");
    let generated = rex_schema::generate(&snapshot)
        .unwrap_or_else(|e| panic!("Rex schema incompatibility: {e}"));
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("api.rs"), generated.source).unwrap();
    fs::write(
        out.join("manifest.json"),
        serde_json::to_vec_pretty(&generated.manifest).unwrap(),
    )
    .unwrap();
}
