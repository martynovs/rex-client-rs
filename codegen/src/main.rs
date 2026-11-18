//! Offline generator executable; can run even when the main client won't build.
use std::{error::Error, fs};

fn read(path: &str) -> Result<rex_schema::Snapshot, Box<dyn Error>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn run() -> Result<i32, Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [command, input, out] if command == "generate" => {
            let generated = rex_schema::generate(&read(input)?)?;
            if let Some(parent) = std::path::Path::new(out).parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(out, generated.source)?;
            fs::write(
                format!("{out}.manifest.json"),
                serde_json::to_vec_pretty(&generated.manifest)?,
            )?;
            println!("{}", serde_json::to_string_pretty(&generated.manifest)?);
            Ok(0)
        }
        [command, old, new] if command == "check" => {
            let drift = rex_schema::compare(&read(old)?, &read(new)?)?;
            println!("{}", serde_json::to_string_pretty(&drift)?);
            Ok(if drift.needs_review { 2 } else { 0 })
        }
        _ => Err("usage: rex-schema generate SNAPSHOT OUTPUT.rs | rex-schema check OLD NEW".into()),
    }
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("ERROR: {e}");
            std::process::exit(1);
        }
    }
}
