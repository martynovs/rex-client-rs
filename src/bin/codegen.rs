use rex_native_client::{Client, Endpoint};
use rex_schema::Snapshot;
use std::{error::Error, fs, path::Path};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn arg(args: &[String], key: &str) -> Result<String> {
    let index = args
        .iter()
        .position(|s| s == key)
        .ok_or_else(|| format!("missing {key}"))?;
    args.get(index + 1)
        .filter(|v| !v.starts_with("--"))
        .cloned()
        .ok_or_else(|| format!("missing value for {key}").into())
}

fn read(path: &str) -> Result<Snapshot> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn atomic_write(path: &str, data: impl AsRef<[u8]>) -> Result<()> {
    let path = Path::new(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(format!(".{}.tmp", std::process::id()));
    fs::write(&temp, data)?;
    fs::rename(temp, path)?;
    Ok(())
}

fn endpoint(args: &[String]) -> Result<Endpoint> {
    if args.iter().any(|a| a == "--socket") {
        return Ok(Endpoint::Unix(arg(args, "--socket")?.into()));
    }
    if args.iter().any(|a| a == "--url") {
        return Ok(Endpoint::parse(&arg(args, "--url")?)?);
    }
    Ok(Endpoint::local()?)
}

#[tokio::main]
async fn main() {
    match run().await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("ERROR: {e}");
            std::process::exit(1);
        }
    }
}

async fn run() -> Result<i32> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("capture") => {
            let out = arg(&args, "--out")?;
            // Never silently replace the baseline, even when the caller supplies its path.
            if Path::new(&out)
                .file_name()
                .is_some_and(|n| n == "snapshot.json")
            {
                return Err("capture to a candidate file, then use promote after review".into());
            }
            let snapshot = rex_native_client::capture(endpoint(&args)?).await?;
            let generated = rex_schema::generate(&snapshot)?;
            atomic_write(&out, serde_json::to_vec_pretty(&snapshot)?)?;
            println!("{}", serde_json::to_string_pretty(&generated.manifest)?);
            Ok(0)
        }
        Some("generate") => {
            let snapshot = read(&arg(&args, "--snapshot")?)?;
            let out = arg(&args, "--out")?;
            let generated = rex_schema::generate(&snapshot)?;
            atomic_write(&out, generated.source)?;
            atomic_write(
                &format!("{out}.manifest.json"),
                serde_json::to_vec_pretty(&generated.manifest)?,
            )?;
            println!("{}", serde_json::to_string_pretty(&generated.manifest)?);
            Ok(0)
        }
        Some("check") => {
            let diff =
                rex_schema::compare(&read(&arg(&args, "--old")?)?, &read(&arg(&args, "--new")?)?)?;
            println!("{}", serde_json::to_string_pretty(&diff)?);
            Ok(if diff.needs_review { 2 } else { 0 })
        }
        Some("promote") => {
            let candidate = read(&arg(&args, "--snapshot")?)?;
            let out = arg(&args, "--out")?;
            let generated = rex_schema::generate(&candidate)?;
            if Path::new(&out).exists() {
                let diff = rex_schema::compare(&read(&out)?, &candidate)?;
                if diff.needs_review && !args.iter().any(|a| a == "--accept-breaking") {
                    println!("{}", serde_json::to_string_pretty(&diff)?);
                    return Err("existing contracts changed/removed; review diff and pass --accept-breaking explicitly".into());
                }
            }
            atomic_write(&out, serde_json::to_vec_pretty(&candidate)?)?;
            println!(
                "Promoted API {} ({}); rebuild with cargo build",
                generated.manifest.api_revision, generated.manifest.fingerprint
            );
            Ok(0)
        }
        Some("verify") => {
            let client = Client::connect(endpoint(&args)?).await?;
            let version = client.server_version().await?;
            println!("{}", serde_json::to_string_pretty(&version)?);
            client.close().await?;
            Ok(0)
        }
        _ => {
            eprintln!(
                "rex-codegen capture --out schema/candidate.json [--socket PATH | --url URL]\nrex-codegen check --old schema/snapshot.json --new schema/candidate.json\nrex-codegen promote --snapshot schema/candidate.json --out schema/snapshot.json [--accept-breaking]\nrex-codegen generate --snapshot schema/snapshot.json --out generated.rs\nrex-codegen verify [--socket PATH | --url URL]"
            );
            Ok(1)
        }
    }
}
