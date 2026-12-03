//! Offline generator executable; can run even when the main client won't build.
use std::{error::Error, fs};

fn read(path: &str) -> Result<rex_schema::Snapshot, Box<dyn Error>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn run() -> Result<i32, Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["generate", input, out] => generate(input, out).map(|()| 0),
        ["check", old, new] => check(old, new),
        _ => Err("usage: rex-schema generate SNAPSHOT OUTPUT.rs | rex-schema check OLD NEW".into()),
    }
}

fn generate(input: &str, out: &str) -> Result<(), Box<dyn Error>> {
    let generated = rex_schema::generate(&read(input)?)?;
    write_output(out, &generated)?;
    println!("{}", serde_json::to_string_pretty(&generated.manifest)?);
    Ok(())
}

fn write_output(out: &str, generated: &rex_schema::Generated) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = std::path::Path::new(out).parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(out, &generated.source)?;
    fs::write(
        format!("{out}.manifest.json"),
        serde_json::to_vec_pretty(&generated.manifest)?,
    )?;
    Ok(())
}

fn check(old: &str, new: &str) -> Result<i32, Box<dyn Error>> {
    let drift = rex_schema::compare(&read(old)?, &read(new)?)?;
    println!("{}", serde_json::to_string_pretty(&drift)?);
    Ok(if drift.needs_review { 2 } else { 0 })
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
